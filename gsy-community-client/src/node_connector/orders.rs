use crate::node_connector::orders::gsy_node::runtime_types::gsy_primitives::orders::{
    InputBid, InputOffer, InputOrder, OrderComponent,
};
use crate::time_utils::get_current_timestamp_in_secs;
use anyhow::{Context, Error, Result, anyhow, bail};
use gsy_offchain_primitives::aggregation::{
    OrderType, RESIDUAL_ENERGY_TOLERANCE_KWH, net_to_order_type,
};
use gsy_offchain_primitives::db_api_schema::market::{AreaTopologySchema, MarketTopologySchema};
use gsy_offchain_primitives::db_api_schema::profiles::ForecastSchema;
use gsy_offchain_primitives::utils::{NODE_FLOAT_SCALING_FACTOR, string_to_h256};
use subxt::utils::H256;
use subxt::backend::{legacy::LegacyRpcMethods, rpc::RpcClient};
use subxt::config::DefaultExtrinsicParamsBuilder;
use subxt::tx::{TxProgress, TxStatus};
use subxt::{OnlineClient, SubstrateConfig, utils::AccountId32};
use subxt_signer::sr25519::Keypair;
use tracing::{info, warn};

#[subxt::subxt(runtime_metadata_path = "../offchain-primitives/metadata.scale")]
pub mod gsy_node {}

/// Linearly interpolate an order price (currency units per kWh) within the
/// `[min_rate, max_rate]` range based on how far `now` has progressed through the
/// market's `[open_time, close_time]` window.
///
/// When `increasing` is `true` (bids) the rate ramps from `min_rate` at market open
/// up to `max_rate` at market close; when `false` (offers) it ramps the other way,
/// from `max_rate` down to `min_rate`. Outside the window the rate is clamped to the
/// respective endpoint.
pub fn calculate_order_rate(
    min_rate: f64,
    max_rate: f64,
    now: u64,
    open_time: u64,
    close_time: u64,
    increasing: bool,
) -> f64 {
    let progress = if close_time <= open_time {
        1.0
    } else {
        (now.saturating_sub(open_time) as f64 / (close_time - open_time) as f64).clamp(0.0, 1.0)
    };
    if increasing {
        min_rate + progress * (max_rate - min_rate)
    } else {
        max_rate - progress * (max_rate - min_rate)
    }
}

pub async fn publish_orders(
    url: String,
    forecasts: Vec<ForecastSchema>,
    market: MarketTopologySchema,
    bid_rate: f64,
    offer_rate: f64,
    signer: &Keypair,
) -> Result<(), Error> {
    let input_orders = create_input_orders(forecasts, market, bid_rate, offer_rate, signer);
    publish_input_orders(url, input_orders, signer).await
}

/// Sign and submit prebuilt input orders through `orderbook_worker.insert_orders`.
pub async fn publish_input_orders(
    url: String,
    input_orders: Vec<InputOrder<AccountId32>>,
    signer: &Keypair,
) -> Result<(), Error> {
    if input_orders.is_empty() {
        return Ok(());
    }
    let api = OnlineClient::<SubstrateConfig>::from_insecure_url(url).await?;

    let register_order_tx = gsy_node::tx()
        .orderbook_worker()
        .insert_orders(input_orders);

    let order_submit_and_watch = api
        .tx()
        .sign_and_submit_then_watch_default(&register_order_tx, signer)
        .await?
        .wait_for_finalized_success()
        .await?;

    let transfer_event = order_submit_and_watch
        .find_first::<gsy_node::orderbook_registry::events::AllOrdersInserted>()?;

    if let Some(event) = transfer_event {
        info!("Orders publishing success: {event:?}");
    } else {
        info!("Failed to find AllOrdersInserted Event");
    }

    Ok(())
}

/// On-chain `energy_rate`: the price per kWh, scaled. The matching engine compares it
/// between orders and the node multiplies it by the traded energy, so it must not depend on
/// the order's own energy.
fn scaled_rate(rate_per_kwh: f64) -> u64 {
    (rate_per_kwh * NODE_FLOAT_SCALING_FACTOR).round() as u64
}

fn _create_bid_object(
    forecast: ForecastSchema,
    area_info: AreaTopologySchema,
    market: MarketTopologySchema,
    energy_rate: f64,
    now: u64,
    signer: &Keypair,
) -> InputOrder<AccountId32> {
    InputOrder::Bid {
        0: InputBid {
            buyer: AccountId32::from(signer.public_key()),
            bid_component: OrderComponent {
                area_uuid: string_to_h256(area_info.area_hash.clone()),
                energy: (forecast.energy_kwh.abs() * NODE_FLOAT_SCALING_FACTOR) as u64,
                energy_rate: scaled_rate(energy_rate),
                market_id: string_to_h256(market.market_id.clone()),
                creation_time: now,
                time_slot: market.time_slot as u64,
            },
        },
    }
}

fn _create_offer_object(
    forecast: ForecastSchema,
    area_info: AreaTopologySchema,
    market: MarketTopologySchema,
    energy_rate: f64,
    now: u64,
    signer: &Keypair,
) -> InputOrder<AccountId32> {
    InputOrder::Offer {
        0: InputOffer {
            seller: AccountId32::from(signer.public_key()),
            offer_component: OrderComponent {
                area_uuid: string_to_h256(area_info.area_hash.clone()),
                // `forecast.energy_kwh.abs()` is the committed offer quantity: the
                // on-chain, penalty-validated number (already the conservative,
                // p5-based commitment from the PV ingestion path), not a raw point
                // forecast. There is no separate quantity stored anywhere on-chain.
                energy: (forecast.energy_kwh.abs() * NODE_FLOAT_SCALING_FACTOR) as u64,
                energy_rate: scaled_rate(energy_rate),
                market_id: string_to_h256(market.market_id.clone()),
                creation_time: now,
                time_slot: market.time_slot as u64,
            },
        },
    }
}

/// Build at most one aggregated inter-community order from a community's net import.
/// `net_import_kwh > 0` (deficit) yields a Bid, `< 0` (surplus) an Offer, a tie none.
/// `area_uuid` carries the `community_id` hash; `market_id` is the reserved
/// inter-community market id for the timeslot.
pub fn create_inter_community_order(
    net_import_kwh: f64,
    community_id: H256,
    market_id: H256,
    time_slot: u64,
    rate: f64,
    signer: &Keypair,
) -> Option<InputOrder<AccountId32>> {
    let component = OrderComponent {
        area_uuid: community_id,
        energy: (net_import_kwh.abs() * NODE_FLOAT_SCALING_FACTOR) as u64,
        energy_rate: scaled_rate(rate),
        market_id,
        creation_time: get_current_timestamp_in_secs(),
        time_slot,
    };
    match net_to_order_type(net_import_kwh, RESIDUAL_ENERGY_TOLERANCE_KWH) {
        OrderType::Bid => Some(InputOrder::Bid(InputBid {
            buyer: AccountId32::from(signer.public_key()),
            bid_component: component,
        })),
        OrderType::Offer => Some(InputOrder::Offer(InputOffer {
            seller: AccountId32::from(signer.public_key()),
            offer_component: component,
        })),
        OrderType::None => None,
    }
}

/// Turn forecasts into signed input orders.
///
/// `bid_rate` and `offer_rate` are the two ends of the same time ramp, precomputed once
/// per market slot by the caller (see [`calculate_order_rate`]): bids ramp from the
/// market's price floor up to its ceiling and offers the other way.
/// Both are prices per kWh and reach the chain as such in `energy_rate`.
pub fn create_input_orders(
    forecasts: Vec<ForecastSchema>,
    market: MarketTopologySchema,
    bid_rate: f64,
    offer_rate: f64,
    signer: &Keypair,
) -> Vec<InputOrder<AccountId32>> {
    let now: u64 = get_current_timestamp_in_secs();

    let mut input_orders: Vec<InputOrder<AccountId32>> = Vec::new();

    for forecast in forecasts {
        let area_info = market
            .community_areas
            .iter()
            .find(|area| area.area_hash == forecast.area_hash);
        if area_info.is_none() {
            continue;
        }

        if forecast.energy_kwh > 0. {
            input_orders.push(_create_bid_object(
                forecast,
                area_info.unwrap().clone(),
                market.clone(),
                bid_rate,
                now,
                signer,
            ));
        } else if forecast.energy_kwh < 0. {
            input_orders.push(_create_offer_object(
                forecast,
                area_info.unwrap().clone(),
                market.clone(),
                offer_rate,
                now,
                signer,
            ));
        }
    }
    input_orders
}

/// One transaction of the order loop.
#[derive(Debug)]
pub enum OrderCall {
    Remove(Vec<H256>),
    Insert(Vec<InputOrder<AccountId32>>),
}

/// What the order loop wants done in one market: the open orders to take out and the orders
/// that replace them.
#[derive(Debug)]
pub struct MarketPlan {
    /// Names the market in the logs.
    pub label: String,
    pub removals: Vec<H256>,
    pub orders: Vec<InputOrder<AccountId32>>,
}

/// The transactions of a slot, in submission order. A market's removal comes before its
/// replacement; a market with nothing to remove or nothing to insert gets no such call.
pub fn slot_calls(plans: Vec<MarketPlan>) -> Vec<(String, OrderCall)> {
    let mut calls = Vec::new();
    for plan in plans {
        if !plan.removals.is_empty() {
            calls.push((plan.label.clone(), OrderCall::Remove(plan.removals)));
        }
        if !plan.orders.is_empty() {
            calls.push((plan.label, OrderCall::Insert(plan.orders)));
        }
    }
    calls
}

/// Whether a market closing at `close_time` is too close to closing for a transaction sent
/// at `now` to be included while it is still open.
pub fn closes_too_soon(now: u64, close_time: u64, cutoff_sec: u64) -> bool {
    now + cutoff_sec >= close_time
}

/// The chain as the order loop uses it. Behind a trait so the submission logic can be
/// exercised without a node.
#[allow(async_fn_in_trait)]
pub trait OrderChain {
    type Pending;

    /// The signer's next nonce, counting its transactions still in the pool.
    async fn next_nonce(&self) -> Result<u64>;
    /// Signs `call` with `nonce` and hands it to the node.
    async fn submit(&self, call: OrderCall, nonce: u64) -> Result<Self::Pending>;
    /// Waits until the transaction is in a block and reports whether it succeeded there.
    async fn included(&self, pending: Self::Pending) -> Result<()>;
}

/// The outcome of one slot's transactions.
#[derive(Debug)]
pub struct SlotOutcome {
    /// One entry per call, in submission order.
    pub results: Vec<(String, Result<()>)>,
    /// The node did not take every transaction, so the connection should not be reused.
    pub send_failed: bool,
}

/// Sends a slot's transactions with consecutive nonces without waiting in between, then
/// waits for each to be in a block.
///
/// A transaction the node refuses to take ends the slot: the ones after it would carry
/// nonces that can no longer be reached and would sit in the pool until they expire.
pub async fn submit_slot<C: OrderChain>(chain: &C, calls: Vec<(String, OrderCall)>) -> SlotOutcome {
    let mut results: Vec<(String, Result<()>)> = Vec::with_capacity(calls.len());
    if calls.is_empty() {
        return SlotOutcome { results, send_failed: false };
    }
    let first_nonce = match chain.next_nonce().await {
        Ok(nonce) => nonce,
        Err(error) => {
            let reason = format!("{error:#}");
            results.extend(calls.into_iter().map(|(label, _)| {
                (label, Err(anyhow!("not sent, reading the nonce failed: {reason}")))
            }));
            return SlotOutcome { results, send_failed: true };
        }
    };

    let mut pending = Vec::with_capacity(calls.len());
    let mut send_failed = false;
    for (index, (label, call)) in calls.into_iter().enumerate() {
        if send_failed {
            results.push((label, Err(anyhow!("not sent, an earlier transaction was refused"))));
            continue;
        }
        match chain.submit(call, first_nonce + index as u64).await {
            Ok(submitted) => pending.push((label, submitted)),
            Err(error) => {
                send_failed = true;
                results.push((label, Err(error.context("the node refused the transaction"))));
            }
        }
    }

    let mut included = Vec::with_capacity(pending.len());
    for (label, submitted) in pending {
        included.push((label, chain.included(submitted).await));
    }
    included.append(&mut results);
    SlotOutcome { results: included, send_failed }
}

/// [`OrderChain`] on a node connection.
pub struct NodeOrderChain<'a> {
    api: OnlineClient<SubstrateConfig>,
    rpc: LegacyRpcMethods<SubstrateConfig>,
    signer: &'a Keypair,
}

impl<'a> NodeOrderChain<'a> {
    pub async fn connect(url: &str, signer: &'a Keypair) -> Result<Self> {
        let rpc_client = RpcClient::from_insecure_url(url).await?;
        let api = OnlineClient::<SubstrateConfig>::from_rpc_client(rpc_client.clone()).await?;
        let rpc = LegacyRpcMethods::<SubstrateConfig>::new(rpc_client);
        Ok(Self { api, rpc, signer })
    }
}

impl OrderChain for NodeOrderChain<'_> {
    type Pending = TxProgress<SubstrateConfig, OnlineClient<SubstrateConfig>>;

    async fn next_nonce(&self) -> Result<u64> {
        let account = AccountId32::from(self.signer.public_key());
        Ok(self.rpc.system_account_next_index(&account).await?)
    }

    async fn submit(&self, call: OrderCall, nonce: u64) -> Result<Self::Pending> {
        let params = DefaultExtrinsicParamsBuilder::<SubstrateConfig>::new()
            .nonce(nonce)
            .build();
        let mut tx = self.api.tx();
        Ok(match call {
            OrderCall::Remove(hashes) => {
                let payload = gsy_node::tx().orderbook_worker().remove_orders(hashes);
                tx.sign_and_submit_then_watch(&payload, self.signer, params).await?
            }
            OrderCall::Insert(orders) => {
                let payload = gsy_node::tx().orderbook_worker().insert_orders(orders);
                tx.sign_and_submit_then_watch(&payload, self.signer, params).await?
            }
        })
    }

    async fn included(&self, mut pending: Self::Pending) -> Result<()> {
        while let Some(status) = pending.next().await {
            match status? {
                TxStatus::InBestBlock(in_block) | TxStatus::InFinalizedBlock(in_block) => {
                    in_block.wait_for_success().await?;
                    return Ok(());
                }
                TxStatus::Invalid { message } => bail!("invalid: {message}"),
                TxStatus::Dropped { message } => bail!("dropped: {message}"),
                TxStatus::Error { message } => bail!("failed: {message}"),
                TxStatus::NoLongerInBestBlock => warn!("A transaction left the best chain; waiting."),
                TxStatus::Validated | TxStatus::Broadcasted => {}
            }
        }
        bail!("the status stream ended before the transaction was in a block")
    }
}

/// Submits the order loop's transactions, keeping one node connection for as long as it
/// works. Building a connection downloads the chain metadata, so one per transaction is
/// what the loop cannot afford.
pub struct OrderSubmitter<'a> {
    url: String,
    signer: &'a Keypair,
    chain: Option<NodeOrderChain<'a>>,
}

impl<'a> OrderSubmitter<'a> {
    pub fn new(url: String, signer: &'a Keypair) -> Self {
        Self { url, signer, chain: None }
    }

    /// Submits a slot's plans and returns one result per transaction. A connection that
    /// would not take the transactions is dropped, so the next slot opens a new one.
    pub async fn submit(&mut self, plans: Vec<MarketPlan>) -> Vec<(String, Result<()>)> {
        let calls = slot_calls(plans);
        if calls.is_empty() {
            return Vec::new();
        }
        // A connection lost since the last slot is found here, before anything is sent, so
        // this slot goes out on a new one instead of being skipped.
        if let Some(chain) = &self.chain {
            if let Err(error) = chain.next_nonce().await {
                warn!("Connection to the node lost ({:#}); reconnecting.", error);
                self.chain = None;
            }
        }
        if self.chain.is_none() {
            match NodeOrderChain::connect(&self.url, self.signer).await.context("connecting to the node failed") {
                Ok(chain) => self.chain = Some(chain),
                Err(error) => {
                    let reason = format!("{error:#}");
                    return calls
                        .into_iter()
                        .map(|(label, _)| (label, Err(anyhow!("not sent: {reason}"))))
                        .collect();
                }
            }
        }
        let outcome = submit_slot(self.chain.as_ref().expect("set above"), calls).await;
        if outcome.send_failed {
            self.chain = None;
        }
        outcome.results
    }
}
