use crate::algorithms::{MatchOrders, PayAsClearPricing};
use crate::models::{Attributes, BidOfferMatch, MatchType, MatchingData, Order, Requirements};
use anyhow::{anyhow, Context, Error, Result};
use chrono::{DateTime, Utc};
use ethers::prelude::*;
use primitives::db_api_schema::orders::{
    order_metadata_to_contract, DbOrderSchema, OrderEnum, OrderStatus,
};
use primitives::db_api_schema::trades::ClearingStatus;
use primitives::ewds::dto::{order_status_from_ewds, EwdsOrderDto};
use primitives::ewds::{EwdsClient, EwdsOperation};
use primitives::matching::{current_unix_time, matching_block_interval, ClearingSchedule};
use primitives::offchain_storage::OffchainStorageClient;
use primitives::recovery::{
    transaction::{ChainSigner, SignedTransaction},
    Journal,
};
use primitives::utils::{
    bytes16_to_uuid_string, datetime_to_epoch, derive_onchain_id, hex_to_bytes16, normalize_uuid,
    rfc3339_to_datetime, uuid_v4_to_bytes16, validate_offchain_actor_id, NODE_FLOAT_SCALING_FACTOR,
};
use primitives::MatchingAlgorithm;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::env;
use tokio::time::{sleep, Duration};
use tracing::{debug, error, info, warn};
use uuid::Uuid;

abigen!(
    SubmitMatchesContract,
    "src/connectors/abi/submit_matches.json"
);

// The contract's ClearingResult struct collides with the local ClearingResult model.
use submit_matches_contract::ClearingResult as EvmClearingResult;

struct PreparedOrders {
    incomplete_markets: HashSet<String>,
    open_bids: Vec<Order>,
    open_offers: Vec<Order>,
    by_order_id: HashMap<String, DbOrderSchema>,
}

impl PreparedOrders {
    fn retain_open_markets(
        &mut self,
        mut due_markets: HashSet<String>,
        markets: &HashMap<String, TrackedMarket>,
        now: u64,
    ) -> HashSet<String> {
        // Never advance an incomplete book or submit a market that closed during the read.
        due_markets.retain(|id| {
            !self.incomplete_markets.contains(id)
                && markets.get(id).is_some_and(|market| now < market.closing_time)
        });
        self.open_bids
            .retain(|order| due_markets.contains(&order.market_id));
        self.open_offers
            .retain(|order| due_markets.contains(&order.market_id));
        self.by_order_id
            .retain(|_, order| due_markets.contains(&order.market_id));
        due_markets
    }
}

#[derive(Default)]
pub struct ClearingResult {
    pub market_id: Option<String>,
    pub clearing_status: ClearingStatus,
    pub clearing_price: Option<u64>,
    pub total_supply: Option<u64>,
    pub total_demand: Option<u64>,
    pub traded_quantity: Option<u64>,
    pub num_trades: Option<u32>,
}

pub struct MarketMatches {
    pub bid_offer_matches: Vec<BidOfferMatch>,
    pub clearing_result: ClearingResult,
}

/// Matches every order book with the matching algorithm of its market and
/// submits all matches in one `submitMatches` transaction.
async fn match_and_submit(
    prepared_orders: PreparedOrders,
    submitter: &mut MatchSubmitter,
    rounds: HashMap<String, u64>,
    markets: &HashMap<String, TrackedMarket>,
    pay_as_clear_pricing: PayAsClearPricing,
) -> Result<()> {
    info!(
        "Prepared open orders: bids={}, offers={}",
        prepared_orders.open_bids.len(),
        prepared_orders.open_offers.len()
    );
    if prepared_orders.open_bids.is_empty() || prepared_orders.open_offers.is_empty() {
        info!("No open bid/offer pairs to match");
        return submitter.finish_rounds(rounds).await;
    }

    let PreparedOrders {
        open_bids,
        open_offers,
        by_order_id,
        ..
    } = prepared_orders;
    let order_books = partition_orders_by_market_slot(open_bids, open_offers)?;
    info!(
        "Partitioned open orders into {} market/time-slot order books",
        order_books.len()
    );

    let matches_per_market = match_markets(order_books, markets, pay_as_clear_pricing)?;
    if matches_per_market.is_empty() {
        info!("No matches generated");
        return submitter.finish_rounds(rounds).await;
    }

    submitter
        .submit(matches_per_market, by_order_id, rounds)
        .await
}

/// How often the open orders are read to find markets that are not known yet.
const MARKET_DISCOVERY_INTERVAL_SECONDS: u64 = 5;

/// A market with open orders, as its market record describes it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct TrackedMarket {
    pub matching_algorithm: MatchingAlgorithm,
    pub opening_time: u64,
    pub closing_time: u64,
    /// Clearing times up to this time were already handled.
    pub checked_until: u64,
}

/// The open markets that are due at `now`. A pay-as-bid market is due when
/// `block_interval_reached`. A pay-as-clear market is due when it has a
/// clearing time in `(checked_until, now]`. Markets that use `amm` are never
/// due, because the engine does not implement that algorithm.
pub fn markets_due_for_clearing(
    markets: &HashMap<String, TrackedMarket>,
    clearing_schedule: &ClearingSchedule,
    now: u64,
    block_interval_reached: bool,
) -> HashSet<String> {
    markets
        .iter()
        .filter(|(_, market)| {
            market.opening_time <= now
                && now < market.closing_time
                && match market.matching_algorithm {
                    MatchingAlgorithm::PayAsBid => block_interval_reached,
                    MatchingAlgorithm::PayAsClear => clearing_schedule.is_clearing_due(
                        market.opening_time,
                        market.closing_time,
                        market.checked_until,
                        now,
                    ),
                    MatchingAlgorithm::AMM => false,
                }
        })
        .map(|(market_id, _)| market_id.clone())
        .collect()
}

/// Match each market with its own algorithm, leaving untracked and AMM markets out.
pub fn match_markets(
    order_books: Vec<MatchingData>,
    markets: &HashMap<String, TrackedMarket>,
    pay_as_clear_pricing: PayAsClearPricing,
) -> Result<Vec<MarketMatches>> {
    let mut groups: HashMap<MatchingAlgorithm, Vec<MatchingData>> = HashMap::new();
    for order_book in order_books {
        match markets.get(order_book.market_id()) {
            Some(market) if market.matching_algorithm == MatchingAlgorithm::AMM => continue,
            Some(market) => groups
                .entry(market.matching_algorithm)
                .or_default()
                .push(order_book),
            None => warn!(
                "Skipping the order book of market {}, which is not tracked",
                order_book.market_id()
            ),
        }
    }
    let mut matches = Vec::new();
    for (algorithm, books) in groups {
        let results = match_order_books(books, &algorithm, pay_as_clear_pricing)?;
        info!(
            "Generated matches for {} markets using {}",
            results.len(),
            algorithm
        );
        matches.extend(results);
    }
    Ok(matches)
}

/// Matches each market with the matching algorithm of its market record:
/// the pay-as-bid markets once every `MATCHING_ENGINE_BLOCK_INTERVAL` blocks,
/// and each pay-as-clear market at the times `clearing_schedule` derives from
/// its opening and closing time.
///
/// On reconnect, reconcile any pending transaction before evaluating the
/// current block bucket and the last completed pay-as-clear rounds.
pub async fn evm_subscribe(
    orderbook_url: String,
    node_url: String,
    trade_matching_address: String,
    matching_engine_private_key: String,
    pay_as_clear_pricing: PayAsClearPricing,
    clearing_schedule: ClearingSchedule,
) -> Result<(), Error> {
    info!("Connecting to EVM node {}", node_url);
    let provider = Provider::<Ws>::connect(node_url.as_str()).await?;
    let storage = || {
        OffchainStorageClient::new(
            primitives::offchain_storage::OffchainStorageTransport::from_env(),
            orderbook_url.trim_end_matches("/orders"),
            "EWDS_MATCHING_ENGINE_CLIENT_ID",
            "gsymatchingengine",
        )
    };
    let mut submitter = MatchSubmitter::init(
        provider.clone(),
        &trade_matching_address,
        &matching_engine_private_key,
        storage(),
    )
    .await?;
    let offchain_storage_client = storage();
    let block_interval = matching_block_interval();
    info!("Matching the pay-as-bid markets every {block_interval} blocks");
    // Check the current book once on reconnect, not once for every missed block.
    let mut last_block_bucket = None;
    let mut markets = submitter.state.markets.clone();
    let mut pending_lookups = HashMap::new();
    let mut last_discovery = 0;
    let mut next_discovery = 0;

    loop {
        let block_bucket = provider.get_block_number().await?.as_u64() / block_interval;
        let new_block_bucket = last_block_bucket != Some(block_bucket);
        let now = current_unix_time();
        let mut prepared_orders = None;

        if now >= next_discovery || new_block_bucket {
            next_discovery = now + MARKET_DISCOVERY_INTERVAL_SECONDS;
            match fetch_open_orders_from_orderbook_service(orderbook_url.clone()).await {
                Ok(orders) => {
                    discover_markets(
                        &offchain_storage_client,
                        &orders,
                        &mut markets,
                        &mut pending_lookups,
                        last_discovery,
                        now,
                    )
                    .await;
                    submitter
                        .sync_clearing_windows_to_journal(&markets, &clearing_schedule, now)
                        .await?;
                    last_discovery = now;
                    last_block_bucket = Some(block_bucket);
                    prepared_orders = Some(orders);
                }
                Err(error) => error!("Failed to fetch open orders: {error:#}"),
            }
        }

        let block_interval_reached = new_block_bucket && prepared_orders.is_some();
        let due_markets =
            markets_due_for_clearing(&markets, &clearing_schedule, now, block_interval_reached);
        if !due_markets.is_empty() {
            let prepared_orders = match prepared_orders {
                Some(orders) => Ok(orders),
                None => fetch_open_orders_from_orderbook_service(orderbook_url.clone()).await,
            };
            match prepared_orders {
                Ok(mut orders) => {
                    let due_markets =
                        orders.retain_open_markets(due_markets, &markets, current_unix_time());
                    if !due_markets.is_empty() {
                        info!("Clearing {} market(s): {due_markets:?}", due_markets.len());
                        let rounds = due_markets
                            .iter()
                            .filter(|id| submitter.state.markets.contains_key(*id))
                            .map(|id| (id.clone(), now))
                            .collect();
                        match_and_submit(
                            orders,
                            &mut submitter,
                            rounds,
                            &markets,
                            pay_as_clear_pricing,
                        )
                        .await?;
                        for id in due_markets {
                            if let Some(window) = submitter.state.markets.get(&id) {
                                markets.insert(id, *window);
                            }
                        }
                    }
                }
                // The markets stay due and are retried on the next second.
                Err(error) => error!("Failed to fetch the orders to clear: {:?}", error),
            }
        }

        sleep(Duration::from_secs(1)).await;
    }
}

fn market_cursors(
    orders: &PreparedOrders,
    last_discovery: u64,
    now: u64,
) -> HashMap<&str, u64> {
    let mut cursors = HashMap::new();
    for order in orders.by_order_id.values() {
        // For a Submitted order, updated_at is the placement block time, unlike
        // the client-supplied creation time. Without it, use first observation.
        let placed_at = order.status_updated_at.as_ref()
            .and_then(|time| datetime_to_epoch(time).ok())
            .unwrap_or(now)
            .min(now);
        // The lower bound is exclusive: an order placed on the boundary counts.
        let cursor = last_discovery.max(placed_at.saturating_sub(1));
        let earliest = cursors.entry(order.market_id.as_str()).or_insert(cursor);
        *earliest = (*earliest).min(cursor);
    }
    cursors
}

/// Tracks the markets of the open `orders`. Markets that no open order refers
/// to any more are dropped. Markets that are not tracked yet are added from
/// their record in the off-chain storage; a market whose record cannot be read
/// is left out and fetched again at the next discovery. A closed market stays
/// tracked while it has open orders, so that it is not fetched again.
async fn discover_markets(
    offchain_storage_client: &OffchainStorageClient,
    orders: &PreparedOrders,
    markets: &mut HashMap<String, TrackedMarket>,
    pending_lookups: &mut HashMap<String, u64>,
    last_discovery: u64,
    now: u64,
) {
    let cursors = market_cursors(orders, last_discovery, now);
    let active = |id: &String| {
        cursors.contains_key(id.as_str()) || orders.incomplete_markets.contains(id)
    };
    markets.retain(|id, _| active(id));
    pending_lookups.retain(|id, _| active(id));

    for (market_id, checked_until) in cursors {
        if markets.contains_key(market_id) {
            continue;
        }
        // A failed lookup must not move this market's cursor past a clearing.
        let checked_until = *pending_lookups
            .entry(market_id.to_owned())
            .or_insert(checked_until);
        let market = match offchain_storage_client.fetch_market(market_id).await {
            Ok(Some(market)) => market,
            Ok(None) => {
                warn!("Market {} of an open order is not in the storage", market_id);
                continue;
            }
            Err(error) => {
                error!("Failed to fetch market {}: {:?}", market_id, error);
                continue;
            }
        };
        if market.matching_algorithm == MatchingAlgorithm::AMM {
            warn!(
                "Market {} uses the matching algorithm {}, which is not implemented; its orders are not matched",
                market_id, market.matching_algorithm
            );
        }
        match (
            datetime_to_epoch(&market.opening_time),
            datetime_to_epoch(&market.closing_time),
        ) {
            (Ok(opening_time), Ok(closing_time)) => {
                pending_lookups.remove(market_id);
                info!(
                    "Market {} ({}) is open from {} to {}",
                    market_id, market.matching_algorithm, opening_time, closing_time
                );
                markets.insert(
                    market_id.to_owned(),
                    TrackedMarket {
                        matching_algorithm: market.matching_algorithm,
                        opening_time,
                        closing_time,
                        checked_until,
                    },
                );
            }
            _ => error!(
                "Market {} has an invalid opening or closing time: {} / {}",
                market_id, market.opening_time, market.closing_time
            ),
        }
    }
}

pub fn match_order_books(
    order_books: Vec<MatchingData>,
    matching_algorithm: &MatchingAlgorithm,
    pay_as_clear_pricing: PayAsClearPricing,
) -> Result<Vec<MarketMatches>> {
    let mut all_matches = Vec::new();
    for mut market_matching_data in order_books {
        if market_matching_data.bids().is_empty() || market_matching_data.offers().is_empty() {
            info!(
                "Skipping market {} timeslot {} without an open bid/offer pair",
                market_matching_data.market_id(),
                market_matching_data.time_slot()
            );
            continue;
        }
        let market_matches: Vec<BidOfferMatch> = matching_algorithm
            .match_orders_with_pricing(&mut market_matching_data, pay_as_clear_pricing)
            .map_err(|error| anyhow!(error))?;

        let clearing_result = compute_clearing_result(&market_matching_data, &market_matches);

        all_matches.push(MarketMatches {
            bid_offer_matches: market_matches,
            clearing_result,
        });
    }
    Ok(all_matches)
}

fn compute_clearing_result(
    market_matching_data: &MatchingData,
    matches: &[BidOfferMatch],
) -> ClearingResult {
    let total_supply: u64 = market_matching_data
        .offers()
        .iter()
        .map(|offer| offer.energy)
        .sum();
    let total_demand: u64 = market_matching_data
        .bids()
        .iter()
        .map(|bid| bid.energy)
        .sum();
    let traded_quantity: u64 = matches.iter().map(|m| m.selected_energy).sum();

    // * FINAL: the whole bid energy or the whole offer energy was matched
    // * PARTIAL: some bids and offers were matched, others were still not matched
    // * REJECTED: no bid and no offer were matched, obviously due to unmatched prices
    // * NO_BID: there is neither a bid nor an offer in the order book todo in DD-434
    let clearing_status = if matches.is_empty() {
        ClearingStatus::Rejected
    } else if traded_quantity == total_demand || traded_quantity == total_supply {
        ClearingStatus::Final
    } else {
        ClearingStatus::Partial
    };

    let mut clearing_result = ClearingResult {
        market_id: Some(market_matching_data.market_id().to_string()),
        clearing_status,
        total_supply: Some(total_supply),
        total_demand: Some(total_demand),
        ..Default::default()
    };

    if !matches.is_empty() {
        let num_trades = matches.len() as u32;
        let clearing_price = matches.iter().map(|m| m.energy_rate).sum::<u64>() / num_trades as u64;

        clearing_result.clearing_price = Some(clearing_price);
        clearing_result.traded_quantity = Some(traded_quantity);
        clearing_result.num_trades = Some(num_trades);
    }

    clearing_result
}

pub fn partition_orders_by_market_slot(
    bids: Vec<Order>,
    offers: Vec<Order>,
) -> Result<Vec<MatchingData>> {
    let mut order_books: BTreeMap<(String, u64), (Vec<Order>, Vec<Order>)> = BTreeMap::new();

    for bid in bids {
        order_books
            .entry((bid.market_id.clone(), bid.time_slot))
            .or_default()
            .0
            .push(bid);
    }
    for offer in offers {
        order_books
            .entry((offer.market_id.clone(), offer.time_slot))
            .or_default()
            .1
            .push(offer);
    }

    order_books
        .into_iter()
        .map(|((market_id, time_slot), (bids, offers))| {
            MatchingData::new(market_id, time_slot, bids, offers).map_err(|error| anyhow!(error))
        })
        .collect()
}

#[derive(Default, Deserialize, Serialize)]
struct MatchState {
    markets: HashMap<String, TrackedMarket>,
    pending: Option<(SignedTransaction, HashMap<String, u64>)>,
}

pub struct MatchSubmitter {
    contract: SubmitMatchesContract<ChainSigner>,
    journal: Journal,
    revision: i64,
    state: MatchState,
}

impl MatchSubmitter {
    pub async fn init(
        provider: Provider<Ws>,
        address: &str,
        key: &str,
        storage: OffchainStorageClient,
    ) -> Result<Self> {
        let chain = provider.get_chainid().await?.as_u64();
        let wallet = key.parse::<LocalWallet>()?.with_chain_id(chain);
        let address: Address = address.parse()?;
        let journal = Journal::new(
            storage,
            format!("matches:{chain}:{address:x}:{:x}", wallet.address()),
        )?;
        let (revision, state) = journal.read::<MatchState>().await?;
        let contract = SubmitMatchesContract::new(
            address,
            std::sync::Arc::new(SignerMiddleware::new(provider, wallet)),
        );
        let mut me = Self {
            contract,
            journal,
            revision,
            state: state.unwrap_or_default(),
        };
        me.finish_pending_submission().await?;
        Ok(me)
    }

    async fn save_state_to_journal(&mut self) -> Result<()> {
        self.revision = self.journal.write(self.revision, Some(&self.state)).await?;
        Ok(())
    }

    // Only pay-as-clear needs a durable cursor. Keep closed markets in the
    // discovery cache, but retire their checkpoints and report missed rounds once.
    async fn sync_clearing_windows_to_journal(
        &mut self,
        markets: &HashMap<String, TrackedMarket>,
        schedule: &ClearingSchedule,
        now: u64,
    ) -> Result<()> {
        let windows = markets
            .iter()
            .filter(|(_, market)| {
                market.matching_algorithm == MatchingAlgorithm::PayAsClear
                    && now < market.closing_time
            })
            .map(|(id, market)| (id.clone(), *market))
            .collect();
        if self.state.markets == windows {
            return Ok(());
        }
        for (id, market) in &self.state.markets {
            if now >= market.closing_time
                && schedule.is_clearing_due(
                    market.opening_time,
                    market.closing_time,
                    market.checked_until,
                    now,
                )
            {
                warn!(market_id = %id, "Missed clearing while market was open; not clearing a closed market");
            }
        }
        self.state.markets = windows;
        self.save_state_to_journal().await
    }

    fn advance(&mut self, rounds: HashMap<String, u64>) {
        for (id, until) in rounds {
            if let Some(window) = self.state.markets.get_mut(&id) {
                window.checked_until = until;
            }
        }
    }

    async fn finish_rounds(&mut self, rounds: HashMap<String, u64>) -> Result<()> {
        if rounds.is_empty() {
            return Ok(());
        }
        self.advance(rounds);
        self.save_state_to_journal().await
    }

    async fn finish_pending_submission(&mut self) -> Result<()> {
        let receipt = loop {
            let Some((signed, _)) = &mut self.state.pending else { return Ok(()) };
            match signed.reconcile(&self.contract.client()).await? {
                primitives::recovery::transaction::Progress::Mined(receipt) => break receipt,
                primitives::recovery::transaction::Progress::Displaced(replacement) => {
                    *signed = replacement;
                    self.save_state_to_journal().await?;
                }
            }
        };
        let success = match receipt.status.map(|s| s.as_u64()) {
            Some(1) => true,
            Some(0) => false,
            status => anyhow::bail!(
                "Unknown receipt status {status:?} for {:?}",
                receipt.transaction_hash
            ),
        };
        let (_, rounds) = self.state.pending.take().unwrap();
        if success {
            self.advance(rounds);
        }
        self.save_state_to_journal().await?;
        anyhow::ensure!(
            success,
            "submitMatches transaction {:?} reverted",
            receipt.transaction_hash
        );
        info!(
            "submitMatches successful. tx={:?}",
            receipt.transaction_hash
        );
        Ok(())
    }

    pub async fn submit(
        &mut self,
        matches: Vec<MarketMatches>,
        orders: HashMap<String, DbOrderSchema>,
        rounds: HashMap<String, u64>,
    ) -> Result<()> {
        anyhow::ensure!(self.state.pending.is_none(), "Unresolved match submission");
        let matches = to_evm_matches(matches, &orders)?;
        let tx = self.contract.submit_matches(matches).tx;
        let signed = SignedTransaction::prepare(&self.contract.client(), tx).await?;
        self.state.pending = Some((signed, rounds));
        self.save_state_to_journal().await?;
        self.finish_pending_submission().await
    }
}

async fn fetch_market_orders(body: Vec<EwdsOrderDto>) -> Result<PreparedOrders> {
    prepare_market_orders(body).await
}

async fn prepare_market_orders(body: Vec<EwdsOrderDto>) -> Result<PreparedOrders> {
    let mut open_bids: Vec<Order> = Vec::new();
    let mut open_offers: Vec<Order> = Vec::new();
    let mut books: BTreeMap<(String, DateTime<Utc>), Vec<DbOrderSchema>> = BTreeMap::new();
    let mut excluded = HashSet::new();
    for dto in body {
        if matches!(order_status_from_ewds(&dto.order_status), Ok(status) if status != OrderStatus::Submitted)
        {
            continue;
        }
        // An unknown market cannot safely be isolated from the other books.
        let market_id = uuid_v4_to_bytes16(&dto.market_id)
            .map(bytes16_to_uuid_string)
            .map_err(|_| {
                anyhow!(
                    "Cannot identify market for order {}: {}",
                    dto.order_id,
                    dto.market_id
                )
            })?;
        let time_slot = rfc3339_to_datetime(&dto.time_slot).ok();
        let order_id = dto.order_id.clone();
        match DbOrderSchema::try_from(dto) {
            Ok(mut order) => {
                order.market_id = market_id.clone();
                books
                    .entry((market_id, order.time_slot))
                    .or_default()
                    .push(order);
            }
            Err(error) => {
                error!(%order_id, %market_id, ?time_slot, %error, "Excluding invalid order's book; unreadable slot excludes the entire market");
                excluded.insert((market_id, time_slot));
            }
        }
    }
    let mut by_order_id: HashMap<String, DbOrderSchema> = HashMap::new();

    let mut incomplete_markets: HashSet<_> =
        excluded.iter().map(|(market, _)| market.clone()).collect();
    for ((market_id, time_slot), orders) in books {
        if excluded.contains(&(market_id.clone(), None))
            || excluded.contains(&(market_id.clone(), Some(time_slot)))
        {
            continue;
        }
        // Publish a book only after every active order has converted successfully.
        let mut converted = Vec::with_capacity(orders.len());
        for db_order in orders {
            match convert_db_order_to_canonical(&db_order) {
                Ok(order) => converted.push((order, db_order)),
                Err(error) => {
                    error!(order_id = %db_order.order_id, %market_id, %time_slot, %error, "Excluding book with invalid canonical order");
                    converted.clear();
                    incomplete_markets.insert(market_id.clone());
                    break;
                }
            }
        }
        for (order, db_order) in converted {
            by_order_id.insert(order.order_id.clone(), db_order);
            match order.order_type {
                OrderEnum::Bid => open_bids.push(order),
                OrderEnum::Offer => open_offers.push(order),
            }
        }
    }

    Ok(PreparedOrders {
        incomplete_markets,
        open_bids,
        open_offers,
        by_order_id,
    })
}

async fn fetch_open_orders_from_orderbook_service(url: String) -> Result<PreparedOrders, Error> {
    if env::var("OFFCHAIN_STORAGE_TRANSPORT")
        .map(|value| value.eq_ignore_ascii_case("ewds"))
        .unwrap_or(false)
    {
        info!("Fetching orders via EWDS transport");
        return fetch_open_orders_via_ewds(url).await;
    }

    let res = reqwest::Client::new()
        .get(url)
        .query(&[("chain_only", true)])
        .send()
        .await?
        .error_for_status()?;
    debug!("Response: {:?} {}", res.version(), res.status());
    debug!("Headers: {:#?}\n", res.headers());

    let body = res.json::<Vec<EwdsOrderDto>>().await?;
    info!("Fetched {} total orders from orderbook", body.len());
    fetch_market_orders(body).await
}

async fn fetch_open_orders_via_ewds(fallback_url: String) -> Result<PreparedOrders, Error> {
    fetch_open_orders_via_ewds_query(fallback_url).await
}

async fn fetch_open_orders_via_ewds_query(fallback_url: String) -> Result<PreparedOrders, Error> {
    let mut query_payload = parse_query_params_from_url(&fallback_url);
    query_payload["chainOnly"] = true.into();
    info!("Publishing EWDS orders.query request");
    let ewds_client = EwdsClient::from_env(
        "EWDS_MATCHING_ENGINE_CLIENT_ID",
        "gsymatchingengine",
        60_000,
    );
    let orders: Vec<EwdsOrderDto> = ewds_client
        .query(EwdsOperation::OrdersQuery, query_payload)
        .await?
        .into_iter()
        .map(serde_json::from_value)
        .collect::<Result<Vec<_>, _>>()?;
    info!("Fetched {} total orders from EWDS", orders.len());
    fetch_market_orders(orders).await
}

fn parse_query_params_from_url(url: &str) -> serde_json::Value {
    if let Ok(parsed_url) = reqwest::Url::parse(url) {
        let mut map = serde_json::Map::new();
        for (key, value) in parsed_url.query_pairs() {
            map.insert(
                key.to_string(),
                serde_json::Value::String(value.to_string()),
            );
        }
        return serde_json::Value::Object(map);
    }
    serde_json::json!({})
}

fn parse_bytes16_field(field_name: &str, value: &str) -> Result<[u8; 16]> {
    uuid_v4_to_bytes16(value).with_context(|| format!("{} must be a UUIDv4", field_name))
}

fn normalize_entity_id(field_name: &str, value: &str) -> Result<String> {
    normalize_uuid(value).with_context(|| format!("Invalid {}", field_name))
}

fn convert_requirements(
    requirements: Option<&primitives::db_api_schema::orders::DbRequirements>,
) -> Result<Option<Requirements>> {
    requirements
        .map(|requirements| -> Result<Requirements> {
            Ok(Requirements {
                trading_partner_id: requirements
                    .trading_partner_id
                    .as_deref()
                    .map(validate_offchain_actor_id)
                    .transpose()?,
                energy_type: requirements.energy_type.clone(),
                preferred_energy_rate: requirements
                    .preferred_energy_rate
                    .map(|rate| (rate * NODE_FLOAT_SCALING_FACTOR).round() as u64),
            })
        })
        .transpose()
}

fn convert_attributes(
    attributes: Option<&primitives::db_api_schema::orders::DbAttributes>,
) -> Result<Option<Attributes>> {
    attributes
        .map(|attributes| -> Result<Attributes> {
            Ok(Attributes {
                energy_type: attributes.energy_type.clone(),
            })
        })
        .transpose()
}

fn convert_db_order_to_canonical(order: &DbOrderSchema) -> Result<Order> {
    let order_id = normalize_entity_id("order_id", &order.order_id)?;
    let market_id = normalize_entity_id("market_id", &order.market_id)?;
    let created_by = validate_offchain_actor_id(&order.created_by)?;
    let time_slot = datetime_to_epoch(&order.time_slot)?;
    let creation_time = datetime_to_epoch(&order.creation_time)?;
    Ok(match order.order_type {
        OrderEnum::Bid => Order {
            created_by,
            order_id,
            order_type: OrderEnum::Bid,
            status: order.status.clone(),
            market_id,
            time_slot,
            creation_time,
            energy: (order.energy_kWh * NODE_FLOAT_SCALING_FACTOR).round() as u64,
            energy_rate: (order.energy_rate * NODE_FLOAT_SCALING_FACTOR).round() as u64,
            requirements: convert_requirements(order.requirements.as_ref())?,
            attributes: None,
        },
        OrderEnum::Offer => Order {
            order_id,
            order_type: order.order_type.clone(),
            status: order.status.clone(),
            created_by,
            market_id,
            time_slot,
            creation_time,
            energy: (order.energy_kWh * NODE_FLOAT_SCALING_FACTOR).round() as u64,
            energy_rate: (order.energy_rate * NODE_FLOAT_SCALING_FACTOR).round() as u64,
            requirements: convert_requirements(order.requirements.as_ref())?,
            attributes: convert_attributes(order.attributes.as_ref())?,
        },
    })
}

fn to_evm_order_data(order: &DbOrderSchema, expected_type: OrderEnum) -> Result<OrderParams> {
    if order.order_type != expected_type {
        return Err(anyhow!(
            "Order {} type mismatch. Expected {:?}, got {:?}",
            order.order_id,
            expected_type,
            order.order_type
        ));
    }

    // Actor IDs remain off-chain throughout matching; derive pseudonyms only here.
    let mut requirements = order.requirements.clone();
    if let Some(partner) = requirements
        .as_mut()
        .and_then(|r| r.trading_partner_id.as_mut())
    {
        *partner = derive_onchain_id(&validate_offchain_actor_id(partner)?);
    }
    let metadata = order_metadata_to_contract(requirements.as_ref(), order.attributes.as_ref())?;

    Ok(OrderParams {
        order_id: parse_bytes16_field("order_id", order.order_id.as_str())?,
        created_by: hex_to_bytes16(&derive_onchain_id(&validate_offchain_actor_id(&order.created_by)?)).expect("actor hash is bytes16"),
        market_id: parse_bytes16_field("market_id", order.market_id.as_str())?,
        time_slot: datetime_to_epoch(&order.time_slot)?,
        creation_time: datetime_to_epoch(&order.creation_time)?,
        energy: (order.energy_kWh * NODE_FLOAT_SCALING_FACTOR).round() as u64,
        energy_rate: (order.energy_rate * NODE_FLOAT_SCALING_FACTOR).round() as u64,
        energy_source_preference: metadata.energy_source_preference,
        energy_type: metadata.energy_type,
        is_bid: order.order_type == OrderEnum::Bid,
        preferred_trading_partner: metadata.preferred_trading_partner,
        preferred_energy_rate: metadata.preferred_energy_rate,
    })
}

fn optional_order_id_to_bytes16(order: Option<&Order>) -> Result<[u8; 16]> {
    order
        .map(|order| parse_bytes16_field("residual_order_id", &order.order_id))
        .transpose()
        .map(|value| value.unwrap_or([0u8; 16]))
}

fn derive_trade_id() -> [u8; 16] {
    *Uuid::new_v4().as_bytes()
}

fn to_evm_clearing_result(clearing_result: &ClearingResult) -> Result<EvmClearingResult> {
    let market_id = match clearing_result.market_id.as_deref() {
        Some(market_id) => parse_bytes16_field("clearing_result.market_id", market_id)?,
        None => [0u8; 16],
    };
    Ok(EvmClearingResult {
        market_id,
        clearing_status: clearing_result.clearing_status.to_evm(),
        clearing_price: U256::from(clearing_result.clearing_price.unwrap_or_default()),
        total_supply: U256::from(clearing_result.total_supply.unwrap_or_default()),
        total_demand: U256::from(clearing_result.total_demand.unwrap_or_default()),
        traded_quantity: U256::from(clearing_result.traded_quantity.unwrap_or_default()),
        num_trades: clearing_result.num_trades.unwrap_or_default(),
    })
}

fn to_evm_match(
    item: &BidOfferMatch,
    available_orders: &mut HashMap<[u8; 16], OrderParams>,
    known_ids: &mut HashSet<[u8; 16]>,
) -> Result<Match> {
    if item.bid.market_id != item.offer.market_id
        || item.bid.time_slot != item.offer.time_slot
        || item.market_id != item.bid.market_id
        || item.time_slot != item.bid.time_slot
    {
        return Err(anyhow!(
            "Refusing cross-market/time-slot match between bid {}/{} and offer {}/{}",
            item.bid.market_id,
            item.bid.time_slot,
            item.offer.market_id,
            item.offer.time_slot
        ));
    }

    let bid_id = parse_bytes16_field("bid.order_id", &item.bid.order_id)?;
    let offer_id = parse_bytes16_field("offer.order_id", &item.offer.order_id)?;
    let bid = available_orders
        .remove(&bid_id)
        .ok_or_else(|| anyhow!("Bid {} is unknown or already consumed", item.bid.order_id))?;
    let offer = available_orders.remove(&offer_id).ok_or_else(|| {
        anyhow!(
            "Offer {} is unknown or already consumed",
            item.offer.order_id
        )
    })?;
    if !bid.is_bid
        || offer.is_bid
        || bid.market_id != offer.market_id
        || bid.time_slot != offer.time_slot
        || bid.market_id != parse_bytes16_field("match.market_id", &item.market_id)?
        || bid.time_slot != item.time_slot
    {
        return Err(anyhow!(
            "Invalid order types or market/time-slot boundaries"
        ));
    }
    if item.selected_energy == 0
        || item.selected_energy > bid.energy
        || item.selected_energy > offer.energy
    {
        return Err(anyhow!("Invalid selected energy for match"));
    }
    let residual_bid_id = register_residual(
        &bid,
        item.residual_bid.as_ref(),
        item.selected_energy,
        available_orders,
        known_ids,
    )?;
    let residual_offer_id = register_residual(
        &offer,
        item.residual_offer.as_ref(),
        item.selected_energy,
        available_orders,
        known_ids,
    )?;

    Ok(Match {
        trade_id: derive_trade_id(),
        bid,
        offer,
        residual_bid_id,
        residual_offer_id,
        selected_energy: U256::from(item.selected_energy),
        clearing_price: U256::from(item.energy_rate),
        match_type: match item.match_type {
            MatchType::Standard => 0,
            MatchType::Preferred => 1,
        },
    })
}

fn to_evm_matches(
    matches: Vec<MarketMatches>,
    order_lookup: &HashMap<String, DbOrderSchema>,
) -> Result<Vec<MarketMatchBatch>> {
    let mut available_orders = order_lookup
        .values()
        .map(|order| {
            to_evm_order_data(order, order.order_type.clone())
                .map(|params| (params.order_id, params))
        })
        .collect::<Result<HashMap<_, _>>>()?;
    let mut known_ids = available_orders.keys().copied().collect::<HashSet<_>>();
    matches
        .into_iter()
        .map(|market| {
            let bid_offer_matches = market
                .bid_offer_matches
                .iter()
                .map(|item| to_evm_match(item, &mut available_orders, &mut known_ids))
                .collect::<Result<Vec<_>>>()?;
            Ok(MarketMatchBatch {
                matches: bid_offer_matches,
                clearing_result: to_evm_clearing_result(&market.clearing_result)?,
            })
        })
        .collect()
}

fn register_residual(
    parent: &OrderParams,
    residual: Option<&Order>,
    selected_energy: u64,
    available_orders: &mut HashMap<[u8; 16], OrderParams>,
    known_ids: &mut HashSet<[u8; 16]>,
) -> Result<[u8; 16]> {
    let remaining_energy = parent.energy - selected_energy;
    let residual_id = optional_order_id_to_bytes16(residual)?;
    if (remaining_energy == 0) != residual.is_none()
        || residual.is_some_and(|order| order.energy != remaining_energy || residual_id == [0; 16])
    {
        return Err(anyhow!("Residual must contain exactly the unfilled energy"));
    }
    if residual.is_some() {
        if !known_ids.insert(residual_id) {
            return Err(anyhow!("Residual order ID has already been used"));
        }
        // Mirror OrderRegistry::fillOrder without a floating-point round trip.
        let mut params = parent.clone();
        params.order_id = residual_id;
        params.energy = remaining_energy;
        available_orders.insert(residual_id, params);
    }
    Ok(residual_id)
}

#[cfg(test)]
#[path = "../../tests/connectors/residual_conversion.rs"]
mod residual_conversion_tests;

#[cfg(test)]
#[path = "../../tests/connectors/order_books.rs"]
mod order_book_tests;

#[cfg(test)]
#[path = "../../tests/connectors/markets.rs"]
mod market_tests;
