use crate::utils::indexed_bytes16_topic;
use crate::world::{CommunityMarketOrderPair, MyWorld, PayAsClearScenario};
use chrono::{DateTime, Utc};
use cucumber::{then, when};
use ethers::abi::AbiDecode;
use ethers::prelude::*;
use gsy_community_client::node_connector::orders::publish_orders;
use gsy_community_client::offchain_storage_connector::adapter::AreaMarketInfoAdapter;
use primitives::db_api_schema::market::MarketSchema;
use primitives::db_api_schema::orders::{
    energy_type_to_contract, order_metadata_to_contract, DbAttributes, DbOrderSchema, DbRequirements,
    EnergyType, OrderStatus,
};
use primitives::db_api_schema::profiles::MeasurementSchema;
use primitives::db_api_schema::trades::{DbTradeSchema, TradeStatus};
use primitives::constants::GLOBAL_CONSTANTS;
use primitives::ewds::dto::{EwdsMarketDto, FacilityMarketValidationRequest};
use primitives::matching::{current_unix_time, matching_block_interval, ClearingSchedule};
use primitives::offchain_storage::{OffchainStorageClient, OffchainStorageTransport};
use primitives::MatchingAlgorithm;
use primitives::utils::{
    bytes16_to_uuid_string, derive_onchain_id, epoch_to_datetime, rfc3339_to_epoch,
    uuid_v4_to_bytes16, NODE_FLOAT_SCALING_FACTOR,
};
use std::collections::HashSet;
use std::env;
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use tokio::time::sleep;
use tracing::info;
use uuid::Uuid;
const FLOAT_EPSILON: f64 = 0.000_001;
const COMMUNITY_TRADE_POLL_ATTEMPTS: usize = 180;
const COMMUNITY_MATCHING_RETRIGGER_INTERVAL: usize = 30;
const HTTP_PENALTY_POLL_ATTEMPTS: usize = 60;
const EWDS_PENALTY_POLL_ATTEMPTS: usize = 180;
const ORDER_STATUS_PARTIALLY_FILLED: u8 = 5;
const ORDER_STATUS_FILLED: u8 = 6;
const ORDER_STATUS_EXECUTED: u8 = 2;

type EvmOrderParamsTuple = (
    [u8; 16],
    [u8; 16],
    [u8; 16],
    u64,
    u64,
    u64,
    u64,
    u8,
    u8,
    bool,
    Vec<[u8; 16]>,
    u64,
);

type EvmMatchTuple = (
    [u8; 16],
    EvmOrderParamsTuple,
    EvmOrderParamsTuple,
    [u8; 16],
    [u8; 16],
    U256,
    U256,
    u8,
);

abigen!(
    OrderRegistryContract,
    r#"[
        {
            "type": "function",
            "name": "getOrder",
            "stateMutability": "view",
            "inputs": [{"name": "orderId", "type": "bytes16"}],
            "outputs": [{"name": "", "type": "tuple", "components": [
                {"name": "orderId", "type": "bytes16"},
                {"name": "createdBy", "type": "bytes16"},
                {"name": "marketId", "type": "bytes16"},
                {"name": "timeSlot", "type": "uint64"},
                {"name": "creationTime", "type": "uint64"},
                {"name": "energy", "type": "uint64"},
                {"name": "energyRate", "type": "uint64"},
                {"name": "energySourceMask", "type": "uint8"},
                {"name": "energyType", "type": "uint8"},
                {"name": "isBid", "type": "bool"},
                {"name": "preferredTradingPartners", "type": "bytes16[]"},
                {"name": "preferredEnergyRate", "type": "uint64"}
            ]}]
        },
        {
            "type": "function",
            "name": "getStatus",
            "stateMutability": "view",
            "inputs": [
                {"name": "orderId", "type": "bytes16"}
            ],
            "outputs": [{"name": "", "type": "uint8"}]
        },
        {
            "type": "function",
            "name": "placeOrder",
            "stateMutability": "nonpayable",
            "inputs": [
                {
                    "name": "params",
                    "type": "tuple",
                    "components": [
                        {"name": "orderId", "type": "bytes16"},
                        {"name": "createdBy", "type": "bytes16"},
                        {"name": "marketId", "type": "bytes16"},
                        {"name": "timeSlot", "type": "uint64"},
                        {"name": "creationTime", "type": "uint64"},
                        {"name": "energy", "type": "uint64"},
                        {"name": "energyRate", "type": "uint64"},
                        {"name": "energySourceMask", "type": "uint8"},
                        {"name": "energyType", "type": "uint8"},
                        {"name": "isBid", "type": "bool"},
                        {"name": "preferredTradingPartners", "type": "bytes16[]"},
                        {"name": "preferredEnergyRate", "type": "uint64"}
                    ]
                }
            ],
            "outputs": []
        }
    ]"#
);

abigen!(
    TradeMatchingContract,
    r#"[
        function penaltyEnergyByTrade(bytes16 tradeId) external view returns (uint256)
        event TradeMatched(bytes16 indexed tradeId, bytes16 indexed bidId, bytes16 indexed offerId, bytes16 buyerId, bytes16 sellerId, bytes16 marketId, uint64 timeSlot, bytes16 residualBidId, bytes16 residualOfferId, uint256 energy, uint256 price)
        event DeliveryVerified(bytes16 indexed tradeId, bytes16 indexed bidId, bytes16 indexed offerId)
        event PenaltyRecorded(bytes16 indexed penalizedActorId, bytes16 indexed marketId, bytes16 indexed tradeId, uint64 penaltyEnergy)
    ]"#
);

async fn mine_empty_blocks(world: &MyWorld, count: usize) {
    for _ in 0..count {
        world
            .provider
            .request::<_, U256>("evm_mine", None::<()>)
            .await
            .expect("Failed to mine an empty Anvil block");
    }
}

/// Seconds between two clearings of a pay-as-clear Spot market. The matching
/// engine clears the pay-as-clear markets on this schedule and not on block
/// boundaries.
///
/// The spot markets open on the quarter hours, so with an interval that
/// divides the market window and the quarter hour, every multiple of the
/// interval is a clearing time of every open market.
fn pay_as_clear_clearing_interval() -> u64 {
    let schedule = ClearingSchedule::from_env().expect("Invalid clearing schedule");
    let window_seconds = ((GLOBAL_CONSTANTS.spot_market_close_offset_min
        - GLOBAL_CONSTANTS.spot_market_open_offset_min)
        * 60) as u64;
    let interval = window_seconds / schedule.clearings_per_market;
    assert!(
        interval > 0
            && window_seconds % schedule.clearings_per_market == 0
            && GLOBAL_CONSTANTS.time_slot_sec % interval == 0,
        "{} clearings in a {} s spot market window do not fall on a regular wall-clock interval",
        schedule.clearings_per_market,
        window_seconds
    );
    interval
}

/// Seconds the matching engine gets to clear and submit matches after a clearing time.
const CLEARING_MARGIN_SECONDS: u64 = 5;
/// Per-order budget for placement and indexing on local Anvil.
const ORDER_SUBMISSION_SECONDS: u64 = 3;

fn submission_delay(now: u64, interval: u64, orders: u64) -> u64 {
    let budget = orders * ORDER_SUBMISSION_SECONDS;
    assert!(
        budget + CLEARING_MARGIN_SECONDS < interval,
        "A {orders}-order submission and clearing margin cannot fit in a {interval} s interval"
    );
    let elapsed = now % interval;
    if elapsed < CLEARING_MARGIN_SECONDS {
        CLEARING_MARGIN_SECONDS - elapsed
    } else if interval - elapsed <= budget {
        interval - elapsed + CLEARING_MARGIN_SECONDS
    } else {
        0
    }
}

#[cfg(test)]
mod clearing_window_tests {
    #[test]
    fn the_combined_book_fits_between_clearings_from_any_start_time() {
        let interval = 30;
        let orders = 8; // Six standard orders and one preferred pair.
        for now in 0..2 * interval {
            let delay = super::submission_delay(now, interval, orders);
            let start = (now + delay) % interval;
            assert!(start >= super::CLEARING_MARGIN_SECONDS);
            assert!(start + orders * super::ORDER_SUBMISSION_SECONDS < interval);
            assert!(delay <= interval);
        }
        assert_eq!(super::submission_delay(35, interval, orders), 0);
    }
}

async fn wait_for_next_clearing() {
    let interval = pay_as_clear_clearing_interval();
    let wait = interval - current_unix_time() % interval + CLEARING_MARGIN_SECONDS;
    info!("Waiting {} s for the next pay-as-clear clearing", wait);
    sleep(Duration::from_secs(wait)).await;
}

/// Triggers a matching run of the scenario's markets: mines up to the next
/// matching block for pay-as-bid, waits for the next clearing time for
/// pay-as-clear.
pub(crate) async fn mine_until_matching_block(world: &MyWorld, max_blocks: usize) {
    if world.matching_algorithm == MatchingAlgorithm::PayAsClear {
        wait_for_next_clearing().await;
        return;
    }

    let matching_block_interval = matching_block_interval();
    for _ in 0..max_blocks {
        mine_empty_blocks(world, 1).await;
        let latest_block = world
            .provider
            .get_block_number()
            .await
            .expect("Failed to read latest block after mining");
        if latest_block.as_u64() % matching_block_interval == 0 {
            info!(
                "Reached matching trigger block {} (mod {} == 0)",
                latest_block, matching_block_interval
            );
            return;
        }
    }

    panic!(
        "Could not reach a matching trigger block after mining {} blocks",
        max_blocks
    );
}

/// Makes sure that `order_count` orders (one block each) can be submitted
/// before the next matching run of the scenario's markets, so that one run
/// sees all of them.
pub(crate) async fn align_to_matching_window(world: &MyWorld, order_count: u64) {
    if world.matching_algorithm == MatchingAlgorithm::PayAsClear {
        let interval = pay_as_clear_clearing_interval();
        let delay = submission_delay(current_unix_time(), interval, order_count);
        if delay > 0 {
            info!("Waiting {delay} s for room to submit the full order book");
            sleep(Duration::from_secs(delay)).await;
        }
        return;
    }

    let matching_block_interval = matching_block_interval();
    assert!(
        order_count < matching_block_interval,
        "A {}-block order submission cannot fit in a {}-block matching interval",
        order_count,
        matching_block_interval
    );

    let latest_block = world
        .provider
        .get_block_number()
        .await
        .expect("Failed to read latest block before submitting the order book")
        .as_u64();
    let blocks_until_trigger = matching_block_interval - (latest_block % matching_block_interval);

    if blocks_until_trigger <= order_count {
        info!(
            "Only {} blocks remain in the current matching interval; advancing to the next boundary",
            blocks_until_trigger
        );
        mine_until_matching_block(world, matching_block_interval as usize + 1).await;
    }
}

fn approx_eq(left: f64, right: f64) -> bool {
    (left - right).abs() <= FLOAT_EPSILON
}

fn address_to_full_hex(address: Address) -> String {
    format!("0x{}", hex::encode(address.as_bytes()))
}

pub(crate) fn market_id_as_hex(world: &MyWorld) -> String {
    bytes16_to_uuid_string(world.last_market_id.expect("Missing market id"))
}

fn market_window(world: &MyWorld) -> (DateTime<Utc>, DateTime<Utc>) {
    (
        epoch_to_datetime(world.target_delivery_time).unwrap(),
        epoch_to_datetime(world.target_delivery_time + 900).unwrap(),
    )
}

async fn query_market_orders(world: &MyWorld) -> Vec<DbOrderSchema> {
    query_orders_for_market(world, market_id_as_hex(world).as_str()).await
}

fn offchain_storage_client(world: &MyWorld) -> OffchainStorageClient {
    OffchainStorageClient::new(
        OffchainStorageTransport::from_env(),
        world.offchain_storage_url.clone(),
        "EWDS_E2E_CLIENT_ID",
        "gsye2e",
    )
}

// Reads can fail briefly while a block is being projected. Do not mistake that
// for an empty book, and still fail with the real error if indexing stays blocked.
async fn read_projection<T, F, Fut>(mut read: F) -> T
where
    F: FnMut() -> Fut,
    Fut: std::future::Future<Output = anyhow::Result<T>>,
{
    for attempt in 0..10 {
        match read().await {
            Ok(value) => return value,
            Err(error) if attempt < 9 => {
                info!(%error, "Projection read unavailable; retrying");
                sleep(Duration::from_millis(500)).await;
            }
            Err(error) => panic!("Projection read failed after retries: {error:#}"),
        }
    }
    unreachable!()
}

#[cfg(test)]
mod projection_tests {
    #[tokio::test]
    async fn a_transient_read_error_is_retried_without_becoming_an_empty_result() {
        let calls = std::cell::Cell::new(0);
        let rows = super::read_projection(|| {
            let attempt = calls.replace(calls.get() + 1);
            async move {
                anyhow::ensure!(attempt > 0, "projection pending");
                Ok(vec![42])
            }
        })
        .await;
        assert_eq!(rows, vec![42]);
        assert_eq!(calls.get(), 2);
    }
}

pub(crate) async fn query_orders_for_market(world: &MyWorld, market_id: &str) -> Vec<DbOrderSchema> {
    let (start_time, end_time) = market_window(world);
    let client = offchain_storage_client(world);
    read_projection(|| client.fetch_orders(market_id, start_time, end_time)).await
}

async fn query_market(world: &MyWorld, market_id: &str) -> MarketSchema {
    read_projection(|| async {
        let market = world
            .http_client
            .get(format!("{}/market", world.offchain_storage_url))
            .query(&[("market_id", market_id)])
            .send()
            .await?
            .error_for_status()?
            .json::<EwdsMarketDto>()
            .await?;
        MarketSchema::try_from(market)
    })
    .await
}

pub(crate) async fn query_market_trades(world: &MyWorld) -> Vec<DbTradeSchema> {
    let client = offchain_storage_client(world);
    let market_id = market_id_as_hex(world);
    read_projection(|| client.fetch_trades(Some(&market_id), None, None)).await
}

async fn query_community_market_trades(world: &MyWorld) -> Vec<DbTradeSchema> {
    let (start_time, end_time) = market_window(world);
    let client = offchain_storage_client(world);
    read_projection(|| client.fetch_trades(None, Some(start_time), Some(end_time))).await
}

pub(crate) async fn wait_for_order_in_offchain_storage(
    world: &MyWorld,
    order_id: &str,
) -> DbOrderSchema {
    wait_for_order_in_market(world, market_id_as_hex(world).as_str(), order_id).await
}

async fn wait_for_order_in_market(
    world: &MyWorld,
    market_id: &str,
    order_id: &str,
) -> DbOrderSchema {
    let expected_id = uuid_v4_to_bytes16(order_id).expect("Invalid expected order ID");
    for _ in 0..40 {
        let orders = query_orders_for_market(world, market_id).await;
        if let Some(order) = orders
            .into_iter()
            .find(|order| uuid_v4_to_bytes16(&order.order_id).ok() == Some(expected_id))
        {
            assert_eq!(order.order_id, bytes16_to_uuid_string(expected_id));
            return order;
        }

        sleep(Duration::from_millis(500)).await;
    }

    panic!(
        "Timeout: order {} was not indexed in off-chain storage",
        order_id
    );
}

pub(crate) async fn place_custom_order(
    world: &MyWorld,
    user_name: &str,
    is_bid: bool,
    energy: f64,
    energy_rate: f64,
    requirements: Option<DbRequirements>,
    attributes: Option<DbAttributes>,
) -> String {
    place_custom_order_for_market(
        world,
        world.last_market_id.expect("Missing market id"),
        user_name,
        is_bid,
        energy,
        energy_rate,
        requirements,
        attributes,
    )
    .await
}

async fn place_custom_order_for_market(
    world: &MyWorld,
    market_id: [u8; 16],
    user_name: &str,
    is_bid: bool,
    energy: f64,
    energy_rate: f64,
    requirements: Option<DbRequirements>,
    attributes: Option<DbAttributes>,
) -> String {
    let order = prepare_order(
        world, market_id, user_name, is_bid, energy, energy_rate, requirements, attributes,
    )
    .await;
    order.submit(world).await;
    if order.requirements.is_some() || order.attributes.is_some() {
        order.wait_until_indexed(world).await;
    }
    order.id()
}

struct PreparedOrder {
    params: EvmOrderParamsTuple,
    requirements: Option<DbRequirements>,
    attributes: Option<DbAttributes>,
}

async fn prepare_order(
    world: &MyWorld,
    market_id: [u8; 16],
    user_name: &str,
    is_bid: bool,
    energy: f64,
    energy_rate: f64,
    requirements: Option<DbRequirements>,
    attributes: Option<DbAttributes>,
) -> PreparedOrder {
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .expect("System clock before UNIX_EPOCH");
    let creation_time = now.as_secs();

    let id_mapping_source = OffchainStorageClient::from_env("EWDS_E2E_CLIENT_ID", "gsye2e");
    let facility_id = world.facility_id_for_market_user(market_id, user_name);
    let validation = id_mapping_source
        .validate_facility_markets(&[FacilityMarketValidationRequest {
            facility_id: facility_id.clone(),
            market_id: bytes16_to_uuid_string(market_id),
        }])
        .await
        .expect("Facility validation unavailable");
    assert!(
        validation[0].eligible,
        "Ineligible E2E order: {:?}",
        validation[0]
    );
    let facility_owner_mapping = id_mapping_source
        .fetch_facility_owner_mapping()
        .await
        .unwrap();
    let owner_id = facility_owner_mapping
        .get(&facility_id)
        .expect("Missing facility owner");
    let actor_id = primitives::utils::hex_to_bytes16(&derive_onchain_id(owner_id)).unwrap();
    let order_id_bytes = *Uuid::new_v4().as_bytes();
    let mut requirements = requirements;
    for partner in requirements.iter_mut().flat_map(|r| &mut r.trading_partner_ids) {
        if world.users.contains_key(partner.as_str()) {
            let partner_facility = world.facility_id_for_market_user(market_id, partner);
            *partner = facility_owner_mapping
                .get(&partner_facility)
                .expect("Missing preferred facility owner")
                .clone();
        }
    }
    let mut resolved_requirements = requirements.clone();
    for partner in resolved_requirements.iter_mut().flat_map(|r| &mut r.trading_partner_ids) {
        assert!(
            facility_owner_mapping.values().any(|owner| owner == partner),
            "Unregistered preferred owner"
        );
        *partner = derive_onchain_id(partner);
    }
    let metadata = order_metadata_to_contract(resolved_requirements.as_ref(), attributes.as_ref())
        .expect("Invalid resolved order metadata");

    let params: EvmOrderParamsTuple = (
        order_id_bytes,
        actor_id,
        market_id,
        world.target_delivery_time,
        creation_time,
        (energy * NODE_FLOAT_SCALING_FACTOR).round() as u64,
        (energy_rate * NODE_FLOAT_SCALING_FACTOR).round() as u64,
        metadata.energy_source_mask,
        metadata.energy_type,
        is_bid,
        metadata.preferred_trading_partners,
        metadata.preferred_energy_rate,
    );

    PreparedOrder {
        params,
        requirements,
        attributes,
    }
}

impl PreparedOrder {
    fn id(&self) -> String {
        bytes16_to_uuid_string(self.params.0)
    }

    async fn submit(&self, world: &MyWorld) {
        let signer = Arc::new(SignerMiddleware::new(
            world.provider.clone(),
            world.community_client_wallet(),
        ));
        let registry = OrderRegistryContract::new(world.order_registry_address, signer);
        let call = registry.place_order(self.params.clone());
        let receipt = call
            .send()
            .await
            .expect("Failed to submit custom placeOrder transaction")
            .interval(ethers::providers::DEFAULT_LOCAL_POLL_INTERVAL)
            .await
            .expect("Failed to await custom placeOrder receipt")
            .expect("Custom placeOrder tx was dropped without receipt");
        assert_eq!(receipt.status, Some(1.into()), "Custom placeOrder reverted");
    }

    async fn wait_until_indexed(&self, world: &MyWorld) -> DbOrderSchema {
        let market = bytes16_to_uuid_string(self.params.2);
        let indexed_order = wait_for_order_in_market(world, &market, &self.id()).await;
        assert_indexed_requirements(indexed_order.requirements.clone(), self.requirements.clone());
        assert_eq!(
            indexed_order.attributes.as_ref(),
            self.attributes.as_ref(),
            "Listener-indexed attributes differ from the submitted on-chain attributes"
        );
        indexed_order
    }
}

pub(super) fn assert_indexed_requirements(
    actual: Option<DbRequirements>, expected: Option<DbRequirements>,
) {
    // The listener reconstructs these lists from sorted hashes and a bit mask, not input order.
    let sorted = |mut req: DbRequirements| {
        req.trading_partner_ids.sort_unstable();
        req.energy_sources.sort_by_key(energy_type_to_contract);
        req
    };
    assert_eq!(actual.map(sorted), expected.map(sorted), "Indexed order requirements changed");
}

#[when("compatible orders are submitted to different community markets")]
async fn submit_cross_community_orders(world: &mut MyWorld) {
    let market_ids = world
        .community_market_ids
        .expect("Missing community market ids");
    align_to_matching_window(world, 2).await;

    let primary_bid =
        place_custom_order_for_market(world, market_ids[0], "alice", true, 2.0, 20.0, None, None)
            .await;
    let secondary_offer =
        place_custom_order_for_market(world, market_ids[1], "charlie", false, 2.0, 5.0, None, None)
            .await;

    wait_for_order_in_market(
        world,
        bytes16_to_uuid_string(market_ids[0]).as_str(),
        primary_bid.as_str(),
    )
    .await;
    wait_for_order_in_market(
        world,
        bytes16_to_uuid_string(market_ids[1]).as_str(),
        secondary_offer.as_str(),
    )
    .await;

    world.cross_community_order_ids = Some((primary_bid, secondary_offer));
    mine_until_matching_block(world, matching_block_interval() as usize + 1).await;
}

#[then("no cross-community trade is matched")]
async fn verify_no_cross_community_trade(world: &mut MyWorld) {
    let (bid_id, offer_id) = world
        .cross_community_order_ids
        .as_ref()
        .expect("Missing cross-community order ids");

    // Allow the matching engine to observe and process the trigger block.
    sleep(Duration::from_secs(3)).await;

    let cross_trade = query_community_market_trades(world)
        .await
        .into_iter()
        .find(|trade| {
            trade.bid_hash.eq_ignore_ascii_case(bid_id)
                && trade.offer_hash.eq_ignore_ascii_case(offer_id)
        });
    assert!(
        cross_trade.is_none(),
        "Matching engine matched a bid and offer from different community markets"
    );

    let order_registry =
        OrderRegistryContract::new(world.order_registry_address, world.provider.clone());
    for order_id in [bid_id, offer_id] {
        let status = order_registry
            .get_status(
                uuid_v4_to_bytes16(order_id)
                    .expect("Custom order ID is not a UUID or bytes16 hex value"),
            )
            .call()
            .await
            .expect("Failed to read cross-community order status");
        assert_eq!(
            status, 1u8,
            "Cross-community order {} did not remain Open",
            order_id
        );
    }
}

#[when("matching counterpart orders are submitted within both community markets")]
async fn submit_community_market_counterparts(world: &mut MyWorld) {
    let market_ids = world
        .community_market_ids
        .expect("Missing community market ids");
    let (primary_bid, secondary_offer) = world
        .cross_community_order_ids
        .clone()
        .expect("Missing cross-community order ids");
    align_to_matching_window(world, 2).await;

    let primary_offer = place_custom_order_for_market(
        world,
        market_ids[0],
        "charlie",
        false,
        2.0,
        10.0,
        None,
        None,
    )
    .await;
    let secondary_bid =
        place_custom_order_for_market(world, market_ids[1], "bob", true, 2.0, 15.0, None, None)
            .await;

    wait_for_order_in_market(
        world,
        bytes16_to_uuid_string(market_ids[0]).as_str(),
        primary_offer.as_str(),
    )
    .await;
    wait_for_order_in_market(
        world,
        bytes16_to_uuid_string(market_ids[1]).as_str(),
        secondary_bid.as_str(),
    )
    .await;

    world.community_market_order_pairs = vec![
        CommunityMarketOrderPair {
            market_id: market_ids[0],
            bid_id: primary_bid,
            offer_id: primary_offer,
        },
        CommunityMarketOrderPair {
            market_id: market_ids[1],
            bid_id: secondary_bid,
            offer_id: secondary_offer,
        },
    ];
    mine_until_matching_block(world, matching_block_interval() as usize + 1).await;
}

#[then("each community market matches only its own bid and offer")]
async fn verify_community_market_matches(world: &mut MyWorld) {
    let order_pairs = world.community_market_order_pairs.clone();
    assert_eq!(order_pairs.len(), 2, "Missing community-market order pairs");

    let scenario_order_ids = order_pairs
        .iter()
        .flat_map(|pair| {
            [
                pair.bid_id.to_ascii_lowercase(),
                pair.offer_id.to_ascii_lowercase(),
            ]
        })
        .collect::<HashSet<_>>();

    for attempt in 0..COMMUNITY_TRADE_POLL_ATTEMPTS {
        if attempt > 0 && attempt % COMMUNITY_MATCHING_RETRIGGER_INTERVAL == 0 {
            info!(
                "Community-market trades are still pending; advancing to another matching boundary"
            );
            mine_until_matching_block(world, matching_block_interval() as usize + 1).await;
        }

        let scenario_trades = query_community_market_trades(world)
            .await
            .into_iter()
            .filter(|trade| {
                scenario_order_ids.contains(&trade.bid_hash.to_ascii_lowercase())
                    || scenario_order_ids.contains(&trade.offer_hash.to_ascii_lowercase())
            })
            .collect::<Vec<_>>();

        if scenario_trades.len() < order_pairs.len() {
            info!(
                "Community-market trades not available yet (attempt {}/{}). Retrying...",
                attempt + 1,
                COMMUNITY_TRADE_POLL_ATTEMPTS
            );
            sleep(Duration::from_secs(2)).await;
            continue;
        }

        assert_eq!(
            scenario_trades.len(),
            order_pairs.len(),
            "Unexpected number of trades involving the multi-community orders"
        );

        for pair in &order_pairs {
            let expected_market_id = bytes16_to_uuid_string(pair.market_id);
            let trade = scenario_trades
                .iter()
                .find(|trade| {
                    trade.bid_hash.eq_ignore_ascii_case(pair.bid_id.as_str())
                        && trade
                            .offer_hash
                            .eq_ignore_ascii_case(pair.offer_id.as_str())
                })
                .unwrap_or_else(|| {
                    panic!(
                        "No same-market trade found for bid {} and offer {}",
                        pair.bid_id, pair.offer_id
                    )
                });
            assert!(
                trade
                    .market_id
                    .eq_ignore_ascii_case(expected_market_id.as_str()),
                "Trade {} was indexed under the wrong community market",
                trade.trade_uuid
            );
            let market = query_market(world, trade.market_id.as_str()).await;
            assert_eq!(
                market.delivery_start_time,
                epoch_to_datetime(world.target_delivery_time).unwrap(),
                "Trade {} belongs to a market with the wrong delivery start time",
                trade.trade_uuid
            );
            assert_trade_matched_on_chain(world, trade).await;
        }

        world.last_trade = scenario_trades.first().cloned();
        world.community_market_trades = scenario_trades;
        return;
    }

    panic!("Timeout: community-market trades were not indexed in off-chain storage");
}

#[then("measurements for both community markets are submitted")]
async fn submit_community_market_measurements(world: &mut MyWorld) {
    let measurements = vec![
        MeasurementSchema {
            facility_id: world.facility_id_for_user("alice"),
            community_uuid: world.community_id.clone(),
            time_slot: epoch_to_datetime(world.target_delivery_time).unwrap(),
            creation_time: epoch_to_datetime(1).unwrap(),
            energy_kwh: 3.0,
        },
        MeasurementSchema {
            facility_id: "secondary-areabob".to_string(),
            community_uuid: world.secondary_community_id.clone(),
            time_slot: epoch_to_datetime(world.target_delivery_time).unwrap(),
            creation_time: epoch_to_datetime(1).unwrap(),
            energy_kwh: 3.0,
        },
        MeasurementSchema {
            facility_id: world.facility_id_for_user("charlie"),
            community_uuid: world.community_id.clone(),
            time_slot: epoch_to_datetime(world.target_delivery_time).unwrap(),
            creation_time: epoch_to_datetime(1).unwrap(),
            energy_kwh: -2.0,
        },
        MeasurementSchema {
            facility_id: "secondary-areacharlie".to_string(),
            community_uuid: world.secondary_community_id.clone(),
            time_slot: epoch_to_datetime(world.target_delivery_time).unwrap(),
            creation_time: epoch_to_datetime(1).unwrap(),
            energy_kwh: -2.0,
        },
    ];

    AreaMarketInfoAdapter::new(Some(world.offchain_storage_url.clone()))
        .forward_measurement(measurements)
        .await
        .expect("Failed to submit multi-community measurements");
}

#[when(expr = "{string} submits a bid")]
async fn submit_bid(world: &mut MyWorld, user_name: String) {
    assert_eq!(world.bid_forecast.as_ref().unwrap().facility_id, world.facility_id_for_user(&user_name));
    publish_orders(
        world.evm_node_url.clone(),
        vec![world.bid_forecast.clone().expect("Missing bid forecast")],
        world.market_schema.clone().expect("Missing market schema"),
        address_to_full_hex(world.order_registry_address),
        world.community_client_private_key(),
    )
    .await
    .expect("Failed to publish bid order");
}

#[when(
    expr = "{string} submits a bid for {float} energy with a preferred rate of {float} for partner {string}"
)]
async fn submit_preferred_partner_bid(
    world: &mut MyWorld,
    user_name: String,
    energy: f64,
    preferred_rate: f64,
    partner_name: String,
) {
    let requirements = DbRequirements {
        trading_partner_ids: vec![partner_name.clone()],
        energy_sources: vec![],
        preferred_energy_rate: Some(preferred_rate),
    };

    place_custom_order(
        world,
        user_name.as_str(),
        true,
        energy,
        preferred_rate,
        Some(requirements),
        None,
    )
    .await;
}

#[when(expr = "{string} submits an offer")]
async fn submit_offer(world: &mut MyWorld, user_name: String) {
    assert_eq!(world.offer_forecast.as_ref().unwrap().facility_id, world.facility_id_for_user(&user_name));
    publish_orders(
        world.evm_node_url.clone(),
        vec![world
            .offer_forecast
            .clone()
            .expect("Missing offer forecast")],
        world.market_schema.clone().expect("Missing market schema"),
        address_to_full_hex(world.order_registry_address),
        world.community_client_private_key(),
    )
    .await
    .expect("Failed to publish offer order");

    // Trigger matching after both orders are present in the registry.
    mine_until_matching_block(world, matching_block_interval() as usize + 1).await;
}

// Offers name their preferred partner the same way bids do: in requirements.
#[when(
    expr = "{string} submits an offer for {float} energy at a rate of {float} for the preferred partner {string}"
)]
async fn submit_preferred_partner_offer(
    world: &mut MyWorld,
    user_name: String,
    energy: f64,
    energy_rate: f64,
    partner_name: String,
) {
    let requirements = DbRequirements {
        trading_partner_ids: vec![partner_name.clone()],
        energy_sources: vec![],
        preferred_energy_rate: None,
    };
    let attributes = DbAttributes {
        energy_type: EnergyType::Green,
    };

    let order_id = place_custom_order(
        world,
        user_name.as_str(),
        false,
        energy,
        energy_rate,
        Some(requirements),
        Some(attributes),
    )
    .await;

    let stored = wait_for_order_in_offchain_storage(world, order_id.as_str()).await;
    assert_eq!(
        stored
            .requirements
            .as_ref()
            .map(|requirements| requirements.trading_partner_ids.as_slice()).unwrap_or_default(), [partner_name.as_str()],
        "Offer {} lost its preferred partner in requirements",
        order_id
    );
}

#[when(expr = "{string} submits an offer for {float} energy at a rate of {float}")]
async fn submit_green_offer(world: &mut MyWorld, user_name: String, energy: f64, energy_rate: f64) {
    let attributes = DbAttributes {
        energy_type: EnergyType::Green,
    };

    place_custom_order(
        world,
        user_name.as_str(),
        false,
        energy,
        energy_rate,
        None,
        Some(attributes),
    )
    .await;
}

#[when(
    expr = "{string} submits a cheaper open-market offer for {float} energy at a rate of {float}"
)]
async fn submit_cheaper_offer(world: &mut MyWorld, user_name: String, energy: f64, rate: f64) {
    let order_id =
        place_custom_order(world, user_name.as_str(), false, energy, rate, None, None).await;
    world.last_charlie_offer_order_id = Some(order_id);

    // Trigger matching after all preference/open-market orders were submitted.
    mine_until_matching_block(world, 12).await;
}

#[when("the pay-as-clear order book is submitted")]
async fn submit_pay_as_clear_order_book(world: &mut MyWorld) {
    submit_pay_as_clear_order_book_with(world, "price crossing".to_string()).await;
}

#[when(expr = "the pay-as-clear order book with {string} is submitted")]
async fn submit_pay_as_clear_order_book_with(world: &mut MyWorld, book: String) {
    submit_auction_book(world, &book, false).await;
}

#[when("the next matching cycle is triggered")]
async fn trigger_matching_cycle(world: &mut MyWorld) {
    mine_until_matching_block(world, matching_block_interval() as usize + 1).await;
}

#[when("a preferred bilateral pair and standard pay-as-clear order book are submitted")]
async fn submit_combined_pay_as_clear_order_book(world: &mut MyWorld) {
    submit_auction_book(world, "price crossing", true).await;
}

async fn submit_auction_book(world: &mut MyWorld, book: &str, with_preferred_pair: bool) {
    let (include_unmatched_bid, include_unmatched_offer) = match book {
        "price crossing" => (true, true),
        "supply scarcity" => (true, false),
        "demand scarcity" => (false, true),
        "simultaneous exhaustion" => (false, false),
        _ => panic!("Unknown pay-as-clear fixture: {book}"),
    };
    let market = world.last_market_id.expect("Missing market id");
    let prepare = |user, bid, energy, rate, requirements, attributes| {
        prepare_order(
            world, market, user, bid, energy, rate, requirements, attributes,
        )
    };
    let mut orders = Vec::new();
    let preferred_order_ids = if with_preferred_pair {
        let requirements = DbRequirements {
            trading_partner_ids: vec!["bob".to_string()],
            energy_sources: vec![],
            preferred_energy_rate: Some(11.0),
        };
        let bid = prepare("alice", true, 2.0, 20.0, Some(requirements), None).await;
        let attributes = DbAttributes {
            energy_type: EnergyType::Green,
        };
        let offer = prepare("bob", false, 2.0, 11.0, None, Some(attributes)).await;
        let ids = (bid.id(), offer.id());
        orders.extend([bid, offer]);
        Some(ids)
    } else {
        None
    };

    // Every standard fixture accepts 7 energy with marginal rates 10 (offer) and 17 (bid).
    let first_offer = prepare("charlie", false, 3.0, 8.0, None, None).await;
    let second_offer = prepare("charlie", false, 4.0, 10.0, None, None).await;
    let first_bid = prepare("alice", true, 3.0, 20.0, None, None).await;
    let second_bid = prepare("bob", true, 4.0, 17.0, None, None).await;
    let accepted_order_ids = vec![
        first_bid.id(),
        second_bid.id(),
        first_offer.id(),
        second_offer.id(),
    ];
    let mut unmatched_order_ids = Vec::new();
    orders.extend([first_offer, second_offer]);
    if include_unmatched_offer {
        let offer = prepare("charlie", false, 1.0, 12.0, None, None).await;
        unmatched_order_ids.push(offer.id());
        orders.push(offer);
    }
    orders.extend([first_bid, second_bid]);
    if include_unmatched_bid {
        let rate = if book == "supply scarcity" { 12.0 } else { 9.0 };
        let bid = prepare("alice", true, 1.0, rate, None, None).await;
        unmatched_order_ids.push(bid.id());
        orders.push(bid);
    }

    // Resolve eligibility before the window; do not interleave storage reads with placements.
    align_to_matching_window(world, orders.len() as u64).await;
    for order in &orders {
        order.submit(world).await;
    }
    for order in &orders {
        order.wait_until_indexed(world).await;
    }
    world.pay_as_clear_scenario = Some(PayAsClearScenario {
        accepted_order_ids,
        unmatched_order_ids,
        expected_match_count: 2,
        preferred_order_ids,
    });

    mine_until_matching_block(world, matching_block_interval() as usize + 1).await;
}

#[when(expr = "measurements for facilities are submitted")]
async fn submit_measurements(world: &mut MyWorld) {
    submit_measurements_with_energy(world, 12.0).await;
}

#[when(expr = "measurements of {float} energy for facilities are submitted")]
pub(crate) async fn submit_measurements_with_energy(world: &mut MyWorld, energy: f64) {
    let adapter = AreaMarketInfoAdapter::new(Some(world.offchain_storage_url.clone()));
    let buyer_facility = &world
        .bid_forecast
        .as_ref()
        .expect("Missing bid forecast")
        .facility_id;
    let mut measurements = vec![];
    for facility in world.facilities_topology.iter() {
        measurements.push(MeasurementSchema {
            facility_id: facility.facility_id.clone(),
            community_uuid: world.community_id.clone(),
            energy_kwh: if &facility.facility_id == buyer_facility {
                energy
            } else {
                -energy
            },
            time_slot: epoch_to_datetime(world.target_delivery_time).unwrap(),
            creation_time: epoch_to_datetime(1).unwrap(),
        })
    }

    // send measurements to offchain storage
    adapter
        .forward_measurement(measurements)
        .await
        .expect("Failed to submit measurements");
}

#[when(expr = "measurements of {float} energy for only {string}'s facility are submitted")]
async fn submit_single_facility_measurement(world: &mut MyWorld, energy: f64, user: String) {
    let facility_id = world.facility_id_for_user(&user);
    assert!(world
        .facilities_topology
        .iter()
        .any(|facility| facility.facility_id == facility_id));
    AreaMarketInfoAdapter::new(Some(world.offchain_storage_url.clone()))
        .forward_measurement(vec![MeasurementSchema {
            facility_id,
            community_uuid: world.community_id.clone(),
            energy_kwh: energy,
            time_slot: epoch_to_datetime(world.target_delivery_time).unwrap(),
            creation_time: epoch_to_datetime(1).unwrap(),
        }])
        .await
        .expect("Failed to submit the single-facility measurement");
}

pub(crate) async fn delivery_verification_timestamp(world: &MyWorld, trade: &DbTradeSchema) -> u64 {
    let trade_matching = TradeMatchingContract::new(world.trade_matching_address, world.provider.clone());
    let events = trade_matching.event::<DeliveryVerifiedFilter>()
        .from_block(0u64)
        .topic1(indexed_bytes16_topic(uuid_v4_to_bytes16(&trade.trade_uuid).unwrap()))
        .query_with_meta().await.expect("Failed to query delivery verification");
    assert_eq!(events.len(), 1, "Executed orders require exactly one verification event");
    assert_eq!(events[0].0.bid_id, uuid_v4_to_bytes16(&trade.bid_hash).unwrap());
    assert_eq!(events[0].0.offer_id, uuid_v4_to_bytes16(&trade.offer_hash).unwrap());
    world.provider.get_block(events[0].1.block_hash).await.unwrap().unwrap().timestamp.as_u64()
}

async fn assert_trade_matched_on_chain(world: &MyWorld, trade: &DbTradeSchema) {
    let order_registry =
        OrderRegistryContract::new(world.order_registry_address, world.provider.clone());
    let bid_id =
        uuid_v4_to_bytes16(trade.bid_hash.as_str()).expect("could not convert hex to bytes");
    let offer_id = uuid_v4_to_bytes16(trade.offer_hash.as_str())
        .expect("could not convert hex to bytes");
    let bid_status = order_registry
        .get_status(bid_id)
        .call()
        .await
        .expect("Failed to read bid status from contract");
    let offer_status = order_registry
        .get_status(offer_id)
        .call()
        .await
        .expect("Failed to read offer status from contract");

    assert!(
        bid_status == ORDER_STATUS_EXECUTED || bid_status == if trade.residual_bid_id.is_some() {
            ORDER_STATUS_PARTIALLY_FILLED
        } else {
            ORDER_STATUS_FILLED
        },
        "Unexpected matched bid status on-chain"
    );
    assert!(
        offer_status == ORDER_STATUS_EXECUTED || offer_status == if trade.residual_offer_id.is_some() {
            ORDER_STATUS_PARTIALLY_FILLED
        } else {
            ORDER_STATUS_FILLED
        },
        "Unexpected matched offer status on-chain"
    );
    if bid_status == ORDER_STATUS_EXECUTED || offer_status == ORDER_STATUS_EXECUTED {
        delivery_verification_timestamp(world, trade).await;
    }

    let expected_bid_status = if trade.residual_bid_id.is_some() {
        OrderStatus::PartiallyFilled
    } else {
        OrderStatus::Filled
    };
    let expected_offer_status = if trade.residual_offer_id.is_some() {
        OrderStatus::PartiallyFilled
    } else {
        OrderStatus::Filled
    };
    for attempt in 0..40 {
        let orders = query_orders_for_market(world, trade.market_id.as_str()).await;
        let bid_matched = orders.iter().any(|order| {
            order.order_id.eq_ignore_ascii_case(trade.bid_hash.as_str())
                && (order.status == expected_bid_status || order.status == OrderStatus::Executed)
        });
        let offer_matched = orders.iter().any(|order| {
            order
                .order_id
                .eq_ignore_ascii_case(trade.offer_hash.as_str())
                && (order.status == expected_offer_status || order.status == OrderStatus::Executed)
        });

        if bid_matched && offer_matched {
            for order in orders.iter().filter(|order| {
                order.status == OrderStatus::Executed
                    && (order.order_id.eq_ignore_ascii_case(&trade.bid_hash)
                        || order.order_id.eq_ignore_ascii_case(&trade.offer_hash))
            }) {
                assert_eq!(
                    order.status_updated_at,
                    Some(
                        epoch_to_datetime(delivery_verification_timestamp(world, trade).await)
                            .unwrap()
                    )
                );
            }
            return;
        }

        info!(
            "Off-chain order statuses not synchronized yet (attempt {}/40). Retrying...",
            attempt + 1
        );
        sleep(Duration::from_millis(500)).await;
    }

    panic!(
        "Timeout: off-chain order statuses were not updated for trade {}",
        trade.trade_uuid
    );
}

#[then("the matching engine matches the bid and offer on-chain")]
async fn verify_trade_on_chain(world: &mut MyWorld) {
    if !world.pay_as_clear_trades.is_empty() {
        let trades = world.pay_as_clear_trades.clone();
        for trade in &trades {
            assert_trade_matched_on_chain(world, trade).await;
        }

        info!(
            "Found {} matched pay-as-clear trades on-chain",
            trades.len()
        );
        world.last_trade = trades.first().cloned();
        return;
    }

    let expected_market_id = market_id_as_hex(world);

    for attempt in 0..60 {
        let trades = query_market_trades(world).await;

        if let Some(trade) = trades
            .into_iter()
            .find(|trade| trade.market_id == expected_market_id)
        {
            info!("Found matched trade {}", trade.trade_uuid);
            assert_trade_matched_on_chain(world, &trade).await;
            world.last_trade = Some(trade);
            return;
        }

        info!(
            "Trade not available yet (attempt {}/60). Retrying...",
            attempt + 1
        );
        sleep(Duration::from_secs(2)).await;
    }

    panic!("Timeout: no matched trade was indexed for the expected market");
}

#[then(expr = "the trade has {string} as buyer and {string} as seller")]
async fn verify_trade_parties(world: &mut MyWorld, buyer_name: String, seller_name: String) {
    let trade = world.last_trade.clone().expect("Missing matched trade");
    let expected_buyer = buyer_name.clone();
    let expected_seller = seller_name.clone();

    assert!(
        trade.buyer == expected_buyer,
        "Trade {} has buyer {}, expected {} ({})",
        trade.trade_uuid,
        trade.buyer,
        buyer_name,
        expected_buyer
    );
    assert!(
        trade.seller == expected_seller,
        "Trade {} has seller {}, expected {} ({})",
        trade.trade_uuid,
        trade.seller,
        seller_name,
        expected_seller
    );
}

#[then(expr = "a trade is matched on-chain between {string} and {string} for {float} energy")]
async fn verify_partner_trade(
    world: &mut MyWorld,
    buyer_name: String,
    seller_name: String,
    energy: f64,
) {
    let order_registry =
        OrderRegistryContract::new(world.order_registry_address, world.provider.clone());
    let expected_market_id = market_id_as_hex(world).to_lowercase();
    let expected_buyer = buyer_name.clone();
    let expected_seller = seller_name.clone();

    for attempt in 0..60 {
        let trades = query_market_trades(world).await;

        if let Some(trade) = trades.into_iter().find(|trade| {
            trade.market_id.to_lowercase() == expected_market_id
                && trade.buyer == expected_buyer
                && trade.seller == expected_seller
                && approx_eq(trade.parameters.selected_energy_kWh, energy)
        }) {
            world.last_trade = Some(trade.clone());

            let bid_id = uuid_v4_to_bytes16(trade.bid_hash.as_str())
                .expect("could not convert hex to bytes");
            let offer_id = uuid_v4_to_bytes16(trade.offer_hash.as_str())
                .expect("could not convert hex to bytes");

            let bid_status = order_registry
                .get_status(bid_id)
                .call()
                .await
                .expect("Failed to read bid status from contract");
            let offer_status = order_registry
                .get_status(offer_id)
                .call()
                .await
                .expect("Failed to read offer status from contract");

            assert_eq!(
                bid_status,
                if trade.residual_bid_id.is_some() {
                    ORDER_STATUS_PARTIALLY_FILLED
                } else {
                    ORDER_STATUS_FILLED
                },
                "Unexpected matched bid status on-chain"
            );
            assert_eq!(
                offer_status,
                if trade.residual_offer_id.is_some() {
                    ORDER_STATUS_PARTIALLY_FILLED
                } else {
                    ORDER_STATUS_FILLED
                },
                "Unexpected matched offer status on-chain"
            );
            return;
        }

        info!(
            "Preferred trade not available yet (attempt {}/60). Retrying...",
            attempt + 1
        );
        sleep(Duration::from_secs(2)).await;
    }

    panic!(
        "Timeout: no matched preferred trade found between {} and {}",
        buyer_name, seller_name
    );
}

#[then(expr = "the standard market clears {float} energy at the configured price: max_offer {float}, min_bid {float}, midpoint {float}")]
async fn verify_configured_pay_as_clear_result(
    world: &mut MyWorld,
    expected_energy: f64,
    max_offer: f64,
    min_bid: f64,
    midpoint: f64,
) {
    let pricing = env::var("PAY_AS_CLEAR_PRICING").unwrap_or_else(|_| "max_offer".to_string());
    // Expected prices are explicit fixture values, not calculated by the matcher.
    let expected_price = match pricing.trim().to_ascii_lowercase().as_str() {
        "max_offer" => max_offer,
        "min_bid" => min_bid,
        "midpoint" => midpoint,
        _ => panic!("Invalid PAY_AS_CLEAR_PRICING: {pricing}"),
    };
    info!("Checking pay-as-clear fixture with {pricing}: expected price {expected_price}");
    verify_pay_as_clear_result(world, expected_energy, expected_price).await;
}

async fn verify_pay_as_clear_result(
    world: &mut MyWorld,
    expected_energy: f64,
    expected_price: f64,
) {
    let scenario = world
        .pay_as_clear_scenario
        .clone()
        .expect("Missing pay-as-clear scenario state");
    let expected_market_id = market_id_as_hex(world).to_lowercase();
    let expected_order_ids = scenario
        .accepted_order_ids
        .iter()
        .map(|order_id| order_id.to_ascii_lowercase())
        .collect::<HashSet<_>>();

    for attempt in 0..60 {
        let matching_trades = query_market_trades(world)
            .await
            .into_iter()
            .filter(|trade| {
                trade.market_id.to_lowercase() == expected_market_id
                    && expected_order_ids.contains(&trade.bid_hash.to_ascii_lowercase())
                    && expected_order_ids.contains(&trade.offer_hash.to_ascii_lowercase())
            })
            .collect::<Vec<_>>();

        if matching_trades.len() < scenario.expected_match_count {
            info!(
                "Pay-as-clear trades not available yet (attempt {}/60). Retrying...",
                attempt + 1
            );
            sleep(Duration::from_secs(2)).await;
            continue;
        }

        assert_eq!(
            matching_trades.len(),
            scenario.expected_match_count,
            "Expected exactly {} pay-as-clear matches",
            scenario.expected_match_count
        );

        let matched_order_ids = matching_trades
            .iter()
            .flat_map(|trade| {
                [
                    trade.bid_hash.to_ascii_lowercase(),
                    trade.offer_hash.to_ascii_lowercase(),
                ]
            })
            .collect::<HashSet<_>>();
        assert_eq!(
            matched_order_ids, expected_order_ids,
            "Unexpected orders were included in the pay-as-clear result"
        );
        assert!(
            approx_eq(
                matching_trades
                    .iter()
                    .map(|trade| trade.parameters.selected_energy_kWh)
                    .sum(),
                expected_energy,
            ),
            "Pay-as-clear traded energy does not match the clearing volume"
        );
        assert!(
            matching_trades
                .iter()
                .all(|trade| approx_eq(trade.parameters.energy_rate, expected_price)),
            "Expected uniform price {}, got {:?}",
            expected_price,
            matching_trades
                .iter()
                .map(|trade| trade.parameters.energy_rate)
                .collect::<Vec<_>>()
        );

        let trade_matching =
            TradeMatchingContract::new(world.trade_matching_address, world.provider.clone());
        for trade in &matching_trades {
            let trade_id = uuid_v4_to_bytes16(&trade.trade_uuid).expect("Invalid trade ID");
            let topic = indexed_bytes16_topic(trade_id);
            let events = trade_matching
                .event::<TradeMatchedFilter>()
                .from_block(0u64)
                .topic1(topic)
                .query()
                .await
                .expect("Failed to query clearing match event");
            assert_eq!(events.len(), 1, "Expected one TradeMatched event per trade");
            let event = &events[0];
            assert_eq!(
                event.bid_id,
                uuid_v4_to_bytes16(&trade.bid_hash).unwrap()
            );
            assert_eq!(
                event.offer_id,
                uuid_v4_to_bytes16(&trade.offer_hash).unwrap()
            );
            assert_eq!(event.market_id, world.last_market_id.unwrap());
            assert_eq!(event.time_slot, world.target_delivery_time);
            assert_eq!(
                event.price,
                U256::from((expected_price * NODE_FLOAT_SCALING_FACTOR).round() as u64)
            );
            assert_eq!(
                event.energy,
                U256::from(
                    (trade.parameters.selected_energy_kWh * NODE_FLOAT_SCALING_FACTOR).round() as u64
                )
            );
        }

        world.last_trade = matching_trades.first().cloned();
        world.pay_as_clear_trades = matching_trades;
        return;
    }

    panic!("Timeout: pay-as-clear trades were not indexed in off-chain storage");
}

#[then(
    expr = "the preferred bilateral trade clears {float} energy at a negotiated price of {float}"
)]
async fn verify_combined_preferred_trade(
    world: &mut MyWorld,
    expected_energy: f64,
    expected_price: f64,
) {
    let scenario = world
        .pay_as_clear_scenario
        .as_ref()
        .expect("Missing pay-as-clear scenario state");
    let (preferred_bid_id, preferred_offer_id) = scenario
        .preferred_order_ids
        .as_ref()
        .expect("Missing preferred order ids for combined pay-as-clear scenario");

    for attempt in 0..60 {
        let preferred_trade = query_market_trades(world).await.into_iter().find(|trade| {
            trade.bid_hash.eq_ignore_ascii_case(preferred_bid_id)
                && trade.offer_hash.eq_ignore_ascii_case(preferred_offer_id)
        });

        if let Some(trade) = preferred_trade {
            assert!(
                approx_eq(trade.parameters.selected_energy_kWh, expected_energy),
                "Preferred trade energy mismatch: expected {}, got {}",
                expected_energy,
                trade.parameters.selected_energy_kWh
            );
            assert!(
                approx_eq(trade.parameters.energy_rate, expected_price),
                "Preferred trade price mismatch: expected {}, got {}",
                expected_price,
                trade.parameters.energy_rate
            );
            assert_trade_matched_on_chain(world, &trade).await;
            world.preferred_trade = Some(trade);
            return;
        }

        info!(
            "Combined preferred trade not available yet (attempt {}/60). Retrying...",
            attempt + 1
        );
        sleep(Duration::from_secs(2)).await;
    }

    panic!("Timeout: combined preferred trade was not indexed in off-chain storage");
}

#[then("unmatched orders remain open on-chain and in storage")]
async fn verify_pay_as_clear_unmatched_orders(world: &mut MyWorld) {
    let scenario = world
        .pay_as_clear_scenario
        .as_ref()
        .expect("Missing pay-as-clear scenario state");
    let market_orders = query_market_orders(world).await;
    let registry = OrderRegistryContract::new(world.order_registry_address, world.provider.clone());
    let trades = query_market_trades(world).await;
    for order_id in &scenario.unmatched_order_ids {
        let order = market_orders
            .iter()
            .find(|order| order.order_id.eq_ignore_ascii_case(order_id))
            .expect("Unmatched fixture order was not found in off-chain storage");
        assert_eq!(
            order.status,
            OrderStatus::Submitted,
            "Order {order_id} must remain open"
        );
        let status = registry
            .get_status(uuid_v4_to_bytes16(order_id).unwrap())
            .call()
            .await
            .expect("Failed to read unmatched order status");
        assert_eq!(status, 1u8, "Order {order_id} must remain open on-chain");
        assert!(
            !trades.iter().any(|trade| {
                trade.bid_hash.eq_ignore_ascii_case(order_id)
                    || trade.offer_hash.eq_ignore_ascii_case(order_id)
            }),
            "Unmatched order {order_id} must not appear in trades"
        );
    }
}

#[then(regex = r#"^the trade price is exactly (\d+), matching the preferred rate$"#)]
async fn verify_trade_price(world: &mut MyWorld, expected_price: f64) {
    let trade = world
        .last_trade
        .as_ref()
        .expect("No trade was recorded in the previous step");

    assert!(
        approx_eq(trade.parameters.energy_rate, expected_price),
        "Trade price mismatch: expected {}, got {}",
        expected_price,
        trade.parameters.energy_rate
    );
}

#[then(expr = "the preferred trade records a residual {word} of {float} energy")]
async fn verify_preferred_residual(
    world: &mut MyWorld,
    residual_side: String,
    expected_residual_energy: f64,
) {
    assert!(matches!(residual_side.as_str(), "bid" | "offer"));
    let trade = world
        .last_trade
        .as_ref()
        .expect("No trade was recorded in the previous step");

    let trade_id = uuid_v4_to_bytes16(&trade.trade_uuid).expect("Invalid trade ID");
    let trade_matching =
        TradeMatchingContract::new(world.trade_matching_address, world.provider.clone());
    let events = trade_matching
        .event::<TradeMatchedFilter>()
        .from_block(0u64)
        .topic1(indexed_bytes16_topic(trade_id))
        .query()
        .await
        .expect("Failed to query preferred match event");
    assert_eq!(events.len(), 1, "Expected one TradeMatched event for the trade");
    let event = &events[0];
    assert_eq!(event.bid_id, uuid_v4_to_bytes16(&trade.bid_hash).unwrap());
    assert_eq!(event.offer_id, uuid_v4_to_bytes16(&trade.offer_hash).unwrap());

    let orders = query_market_orders(world).await;
    for (side, order_id, indexed_residual, emitted_residual) in [
        ("bid", &trade.bid_hash, &trade.residual_bid_id, event.residual_bid_id),
        ("offer", &trade.offer_hash, &trade.residual_offer_id, event.residual_offer_id),
    ] {
        let order = orders.iter()
            .find(|order| order.order_id.eq_ignore_ascii_case(order_id))
            .unwrap_or_else(|| panic!("Missing original {side} order {order_id}"));
        let expected_energy = if side == residual_side { expected_residual_energy } else { 0.0 };
        assert!(
            approx_eq(order.energy_kWh - trade.parameters.selected_energy_kWh, expected_energy),
            "Unexpected remaining energy for {side}"
        );
        if side == residual_side {
            let indexed_id = indexed_residual.as_ref()
                .unwrap_or_else(|| panic!("Missing indexed residual {side} ID"));
            let indexed_id = uuid_v4_to_bytes16(indexed_id).expect("Invalid residual ID");
            assert_ne!(emitted_residual, [0u8; 16], "Missing on-chain residual {side} ID");
            assert_eq!(indexed_id, emitted_residual, "Residual {side} ID differs from event");
            assert_ne!(indexed_id, event.bid_id, "Residual must have a new ID");
            assert_ne!(indexed_id, event.offer_id, "Residual must have a new ID");
        } else {
            assert!(indexed_residual.is_none(), "Fully filled {side} has an indexed residual");
            assert_eq!(emitted_residual, [0u8; 16], "Fully filled {side} has an on-chain residual");
        }
    }
}

#[when("Bob offers biomass then hydro, Charlie offers cheaper PV, and Alice bids for PV or hydro from Charlie or Bob")]
async fn submit_competing_preferred_offers(world: &mut MyWorld) {
    let offer = |owner, rate, source| place_custom_order(
        world, owner, false, 2.0, rate, None, Some(DbAttributes { energy_type: source }),
    );
    offer("bob", 8.0, EnergyType::Biomass).await;
    let bob = offer("bob", 12.0, EnergyType::Hydro).await;
    let charlie = offer("charlie", 9.0, EnergyType::Pv).await;
    let bid = place_custom_order(world, "alice", true, 2.0, 20.0, Some(DbRequirements {
        trading_partner_ids: vec!["charlie".into(), "bob".into()],
        energy_sources: vec![EnergyType::Pv, EnergyType::Hydro],
        preferred_energy_rate: Some(15.0),
    }), None).await;
    world.last_charlie_offer_order_id = Some(charlie);
    world.preference_order_ids = Some((bid, bob));
    mine_until_matching_block(world, matching_block_interval() as usize + 1).await;
}

#[when(expr = "a bid at {float} preferring {string} at {float} and an offer at {float} preferring {string} at {float} are submitted")]
async fn submit_preference_policy_pair(
    world: &mut MyWorld,
    bid_rate: f64,
    bid_partner: String,
    bid_preferred: f64,
    offer_rate: f64,
    offer_partner: String,
    offer_preferred: f64,
) {
    let requirements = |partner: String, rate: f64| {
        (partner != "none" || rate != 0.0).then(|| DbRequirements {
            trading_partner_ids: (partner != "none").then_some(partner).into_iter().collect(),
            energy_sources: vec![],
            preferred_energy_rate: (rate != 0.0).then_some(rate),
        })
    };
    align_to_matching_window(world, 2).await;
    let bid_id = place_custom_order(
        world,
        "alice",
        true,
        2.0,
        bid_rate,
        requirements(bid_partner, bid_preferred),
        None,
    )
    .await;
    let offer_id = place_custom_order(
        world,
        "bob",
        false,
        2.0,
        offer_rate,
        requirements(offer_partner, offer_preferred),
        None,
    )
    .await;
    wait_for_order_in_offchain_storage(world, &bid_id).await;
    wait_for_order_in_offchain_storage(world, &offer_id).await;
    world.preference_order_ids = Some((bid_id, offer_id));
    mine_until_matching_block(world, matching_block_interval() as usize + 1).await;
}

#[then(expr = "the pair is matched as {string} at {float} for pay-as-bid or max_offer {float}, min_bid {float}, midpoint {float} for pay-as-clear")]
async fn verify_preference_policy_pair(
    world: &mut MyWorld,
    match_type: String,
    pay_as_bid: f64,
    max_offer: f64,
    min_bid: f64,
    midpoint: f64,
) {
    let expected_type = match match_type.as_str() {
        "standard" => 0,
        "preferred" => 1,
        _ => panic!("Unknown expected match type: {match_type}"),
    };
    let expected_price = match world.matching_algorithm {
        MatchingAlgorithm::PayAsBid => pay_as_bid,
        MatchingAlgorithm::PayAsClear => {
            match env::var("PAY_AS_CLEAR_PRICING").unwrap_or_else(|_| "max_offer".into())
                .trim().to_ascii_lowercase().as_str() {
                "max_offer" => max_offer,
                "min_bid" => min_bid,
                "midpoint" => midpoint,
                pricing => panic!("Invalid PAY_AS_CLEAR_PRICING: {pricing}"),
            }
        }
        _ => panic!("Unsupported matching algorithm for preference policy test"),
    };
    verify_partner_trade(world, "alice".into(), "bob".into(), 2.0).await;
    let trade = world.last_trade.as_ref().unwrap();
    let (bid_id, offer_id) = world.preference_order_ids.as_ref().unwrap();
    assert!(trade.bid_hash.eq_ignore_ascii_case(bid_id));
    assert!(trade.offer_hash.eq_ignore_ascii_case(offer_id));
    assert!(
        approx_eq(trade.parameters.energy_rate, expected_price),
        "Expected {match_type} price {expected_price}, got {}",
        trade.parameters.energy_rate
    );
    assert!(trade.residual_bid_id.is_none() && trade.residual_offer_id.is_none());
    assert_trade_matched_on_chain(world, trade).await;
    assert_onchain_match_type(world, trade, expected_type).await;
}

async fn assert_onchain_match_type(world: &MyWorld, trade: &DbTradeSchema, expected: u8) {
    let trade_id = uuid_v4_to_bytes16(&trade.trade_uuid).unwrap();
    let topic = indexed_bytes16_topic(trade_id);
    let trade_matching =
        TradeMatchingContract::new(world.trade_matching_address, world.provider.clone());
    let events = trade_matching.event::<TradeMatchedFilter>()
        .from_block(0u64)
        .topic1(topic)
        .query_with_meta()
        .await
        .unwrap();
    assert_eq!(events.len(), 1, "Expected exactly one TradeMatched event");
    let event = &events[0].0;
    assert_eq!(event.bid_id, uuid_v4_to_bytes16(&trade.bid_hash).unwrap());
    assert_eq!(event.offer_id, uuid_v4_to_bytes16(&trade.offer_hash).unwrap());
    assert_eq!(
        event.energy.as_u64(),
        (trade.parameters.selected_energy_kWh * NODE_FLOAT_SCALING_FACTOR).round() as u64
    );
    assert_eq!(
        event.price.as_u64(),
        (trade.parameters.energy_rate * NODE_FLOAT_SCALING_FACTOR).round() as u64
    );
    let transaction = world.provider.get_transaction(events[0].1.transaction_hash)
        .await.unwrap().expect("Missing submitMatches transaction");
    assert_eq!(transaction.to, Some(world.trade_matching_address));
    // Match type is calldata-only; checking the price alone cannot identify the phase.
    let (batches,) = <(Vec<(Vec<EvmMatchTuple>, ([u8; 16], u8, U256, U256, U256, U256, u32))>,)>::decode(
        transaction.input.as_ref().get(4..).expect("Missing function selector")
    ).expect("Failed to decode submitted matches");
    let matched = batches.iter().flat_map(|(matches, _)| matches.iter())
        .find(|item| item.0 == trade_id)
        .expect("Missing trade in calldata");
    assert_eq!(matched.7, expected, "Unexpected on-chain match type");
}

#[then(expr = "the preferred {word} residual lifecycle succeeds with {string} consumption")]
async fn verify_residual_lifecycle(world: &mut MyWorld, side: String, consumption: String) {
    assert!(matches!(side.as_str(), "bid" | "offer"));
    assert!(matches!(consumption.as_str(), "same-batch" | "later-cycle"));
    let is_bid = side == "bid";
    let later = consumption == "later-cycle";
    let market = world.last_market_id.expect("Missing market id");
    let bid = prepare_order(
        world,
        market,
        "alice",
        true,
        if is_bid { 6.0 } else { 2.0 },
        12.0,
        Some(DbRequirements {
            trading_partner_ids: vec!["bob".to_string()],
            energy_sources: vec![],
            preferred_energy_rate: Some(12.0),
        }),
        None,
    )
    .await;
    let offer = prepare_order(
        world,
        market,
        "bob",
        false,
        if is_bid { 2.0 } else { 6.0 },
        12.0,
        None,
        Some(DbAttributes {
            energy_type: EnergyType::Green,
        }),
    )
    .await;
    let counter = prepare_order(world, market, "charlie", !is_bid, 4.0, 12.0, None, None).await;
    let (parent_order, preferred) = if is_bid { (&bid, &offer) } else { (&offer, &bid) };
    let (bid_id, offer_id, counter_id) = (bid.id(), offer.id(), counter.id());

    // A previous block trigger can still be in flight. Keep the book one-sided
    // until every counterorder needed in the first batch is indexed.
    align_to_matching_window(world, if later { 2 } else { 3 }).await;
    preferred.submit(world).await;
    preferred.wait_until_indexed(world).await;
    if !later {
        counter.submit(world).await;
        counter.wait_until_indexed(world).await;
    }
    parent_order.submit(world).await;
    let parent = parent_order.wait_until_indexed(world).await;
    let registry = OrderRegistryContract::new(world.order_registry_address, world.provider.clone());
    let mut expected_params = registry
        .get_order(parent_order.params.0)
        .call()
        .await
        .expect("Failed to read original order");

    if later {
        mine_until_matching_block(world, matching_block_interval() as usize + 1).await;
        verify_partner_trade(world, "alice".into(), "bob".into(), 2.0).await;
        verify_preferred_residual(world, side.clone(), 4.0).await;
        let first = world.last_trade.as_ref().unwrap();
        let residual_id = if is_bid {
            &first.residual_bid_id
        } else {
            &first.residual_offer_id
        };
        let residual_id = residual_id.as_ref().expect("Missing residual ID");
        let residual = wait_for_order_in_offchain_storage(world, residual_id).await;
        assert_eq!(residual.status, OrderStatus::Submitted);
        assert_eq!(
            registry
                .get_status(uuid_v4_to_bytes16(residual_id).unwrap())
                .call()
                .await
                .unwrap(),
            1,
            "Residual must be open before its next fill"
        );
        counter.submit(world).await;
        counter.wait_until_indexed(world).await;
    }

    mine_until_matching_block(world, matching_block_interval() as usize + 1).await;

    let mut chain = None;
    for _ in 0..60 {
        let trades = query_market_trades(world).await;
        if let Some(first) = trades.iter().find(|trade| {
            trade.bid_hash.eq_ignore_ascii_case(&bid_id)
                && trade.offer_hash.eq_ignore_ascii_case(&offer_id)
        }) {
            let residual_id = if is_bid {
                &first.residual_bid_id
            } else {
                &first.residual_offer_id
            };
            if let Some(residual_id) = residual_id {
                if let Some(second) = trades.iter().find(|trade| {
                    let (consumed, counterpart) = if is_bid {
                        (&trade.bid_hash, &trade.offer_hash)
                    } else {
                        (&trade.offer_hash, &trade.bid_hash)
                    };
                    consumed.eq_ignore_ascii_case(residual_id)
                        && counterpart.eq_ignore_ascii_case(&counter_id)
                }) {
                    chain = Some((first.clone(), second.clone(), residual_id.clone()));
                    break;
                }
            }
        }
        sleep(Duration::from_secs(2)).await;
    }
    let (first, second, residual_id) = chain.expect("Residual match chain was not indexed");
    assert!(approx_eq(first.parameters.selected_energy_kWh, 2.0));
    assert!(approx_eq(second.parameters.selected_energy_kWh, 4.0));
    assert!(second.residual_bid_id.is_none() && second.residual_offer_id.is_none());
    assert_ne!(first.trade_uuid, second.trade_uuid);
    assert_trade_matched_on_chain(world, &first).await;
    assert_trade_matched_on_chain(world, &second).await;
    assert_onchain_match_type(world, &first, 1).await;
    assert_onchain_match_type(world, &second, 0).await;

    let residual = wait_for_order_in_offchain_storage(world, &residual_id).await;
    let mut expected = parent;
    expected.order_id = residual_id.clone();
    expected.energy_kWh = 4.0;
    expected.status = OrderStatus::Filled;
    let residual_bytes = uuid_v4_to_bytes16(&residual_id).unwrap();
    expected_params.0 = residual_bytes;
    expected_params.5 = (4.0 * NODE_FLOAT_SCALING_FACTOR) as u64;
    assert_eq!(
        registry.get_order(residual_bytes).call().await.unwrap(),
        expected_params,
        "On-chain residual metadata changed"
    );

    let trade_matching =
        TradeMatchingContract::new(world.trade_matching_address, world.provider.clone());
    let mut transaction_hashes = Vec::new();
    for trade in [&first, &second] {
        let topic = indexed_bytes16_topic(uuid_v4_to_bytes16(&trade.trade_uuid).unwrap());
        let events = trade_matching
            .event::<TradeMatchedFilter>()
            .from_block(0u64)
            .topic1(topic)
            .query_with_meta()
            .await
            .unwrap();
        assert_eq!(events.len(), 1, "Each trade must be matched exactly once");
        let event = &events[0].0;
        assert_eq!(
            event.bid_id,
            uuid_v4_to_bytes16(&trade.bid_hash).unwrap()
        );
        assert_eq!(
            event.offer_id,
            uuid_v4_to_bytes16(&trade.offer_hash).unwrap()
        );
        assert_eq!(
            event.energy.as_u64(),
            (trade.parameters.selected_energy_kWh * NODE_FLOAT_SCALING_FACTOR) as u64
        );
        assert_eq!(event.price.as_u64(), 12 * NODE_FLOAT_SCALING_FACTOR as u64);
        let (expected_bid, expected_offer) = if trade.trade_uuid == first.trade_uuid {
            if is_bid {
                (residual_bytes, [0; 16])
            } else {
                ([0; 16], residual_bytes)
            }
        } else {
            ([0; 16], [0; 16])
        };
        assert_eq!(event.residual_bid_id, expected_bid);
        assert_eq!(event.residual_offer_id, expected_offer);
        if trade.trade_uuid == second.trade_uuid {
            expected.status_updated_at = Some(
                epoch_to_datetime(
                    world.provider
                        .get_block(events[0].1.block_hash)
                        .await
                        .expect("Failed to fetch residual match block")
                        .expect("Missing residual match block")
                        .timestamp.as_u64(),
                )
                .unwrap(),
            );
        }
        transaction_hashes.push(events[0].1.transaction_hash);
    }
    if residual.status == OrderStatus::Executed {
        expected.status = OrderStatus::Executed;
        expected.status_updated_at =
            Some(epoch_to_datetime(delivery_verification_timestamp(world, &second).await).unwrap());
    }
    assert_eq!(
        residual, expected,
        "Residual metadata, indexed status or match timestamp changed"
    );
    assert_eq!(
        transaction_hashes[0] == transaction_hashes[1],
        !later,
        "Residual was not consumed in the expected match batch/cycle"
    );
}

#[then(expr = "Charlie's cheaper offer remains untouched in this phase")]
async fn verify_charlie_offer_untouched(world: &mut MyWorld) {
    let charlie_offer_order_id = world
        .last_charlie_offer_order_id
        .clone()
        .expect("Missing Charlie offer order id from previous step");

    let orders = query_market_orders(world).await;
    let charlie_offer = orders
        .iter()
        .find(|order| {
            order
                .order_id
                .eq_ignore_ascii_case(charlie_offer_order_id.as_str())
        })
        .expect("Charlie offer order was not found in off-chain storage");
    assert_eq!(
        charlie_offer.status,
        OrderStatus::Submitted,
        "Expected Charlie's cheaper offer to stay open after the preference match phase"
    );

    let trades = query_market_trades(world).await;
    let charlie_was_matched = trades.iter().any(|trade| {
        trade
            .offer_hash
            .eq_ignore_ascii_case(charlie_offer_order_id.as_str())
    });

    assert!(
        !charlie_was_matched,
        "Charlie offer from this scenario was unexpectedly matched in this phase"
    );
}

#[then("the execution engine submits penalties for the trade")]
async fn verify_penalties_on_chain(world: &mut MyWorld) {
    let mut trades = world.community_market_trades.clone();
    trades.extend(world.pay_as_clear_trades.clone());
    if let Some(preferred_trade) = world.preferred_trade.clone() {
        trades.push(preferred_trade);
    }
    if trades.is_empty() {
        trades.push(
            world
                .last_trade
                .clone()
                .expect("No trade captured in the previous step"),
        );
    }
    let trade_matching =
        TradeMatchingContract::new(world.trade_matching_address, world.provider.clone());
    let mut recorded_trade_ids = HashSet::new();
    let poll_attempts = if env::var("OFFCHAIN_STORAGE_TRANSPORT")
        .unwrap_or_else(|_| "http".to_string())
        .eq_ignore_ascii_case("ewds")
    {
        EWDS_PENALTY_POLL_ATTEMPTS
    } else {
        HTTP_PENALTY_POLL_ATTEMPTS
    };

    for attempt in 0..poll_attempts {
        for trade in &trades {
            if recorded_trade_ids.contains(trade.trade_uuid.as_str()) {
                continue;
            }

            let trade_id = uuid_v4_to_bytes16(trade.trade_uuid.as_str())
                .expect("Could not convert trade ID to bytes16");
            let penalty = trade_matching
                .penalty_energy_by_trade(trade_id)
                .call()
                .await
                .expect("Failed to read penaltyEnergyByTrade");

            if penalty > U256::zero() {
                info!(
                    "Penalty recorded for trade {} with amount {}",
                    trade.trade_uuid, penalty
                );
                recorded_trade_ids.insert(trade.trade_uuid.clone());
            }
        }

        if recorded_trade_ids.len() == trades.len() {
            for trade in &trades {
                super::lifecycle_steps::assert_trade_verified(world, trade, TradeStatus::Penalized)
                    .await;
            }
            return;
        }

        info!(
            "Penalties not submitted for {} of {} trade(s) yet (attempt {}/{}). Retrying...",
            trades.len() - recorded_trade_ids.len(),
            trades.len(),
            attempt + 1,
            poll_attempts,
        );
        sleep(Duration::from_secs(2)).await;
    }

    panic!(
        "Timeout: execution engine submitted penalties for only {} of {} trade(s)",
        recorded_trade_ids.len(),
        trades.len()
    );
}

#[then("corresponding clearing results are written to the DB")]
async fn verify_clearing_results(world: &mut MyWorld) {
    let clearing_results = OffchainStorageClient::from_env("EWDS_E2E_CLIENT_ID", "gsye2e")
        .fetch_clearing_results(&market_id_as_hex(world).to_lowercase())
        .await
        .expect("failed to fetch clearing results");

    eprintln!("{:?}", clearing_results);

    assert_eq!(
        clearing_results.len(),
        1,
        "expected exactly 1 clearing result, got {}",
        clearing_results.len()
    );

    let result = &clearing_results[0];
    assert_eq!(result.market_id, market_id_as_hex(world).to_lowercase());
    assert_eq!(result.clearing_status, "final");
    assert_eq!(result.no_bid_reason, None);
    assert_eq!(result.clearing_price, 3.0);
    assert_eq!(result.total_supply, 10.0);
    assert_eq!(result.total_demand, 10.0);
    assert_eq!(result.trade_quantity, 10.0);
    assert_eq!(result.num_trades, 1);
    assert!(!result.tx_hash.is_empty(), "tx_hash should not be empty");
    let created_at =
        rfc3339_to_epoch(&result.created_at).expect("created_at should be an RFC 3339 timestamp");
    assert!(created_at > 0, "created_at should be set");
}
