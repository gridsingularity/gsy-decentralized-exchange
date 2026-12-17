use crate::helpers::stored;
use crate::evm_integration::{
    expected_market, new_market_event, register_market_community, MARKET_COMMUNITY,
};
use crate::ewds_handler::{mock_gateway, spawn_inbox, test_config};
use crate::helpers::{stop_app, ts};
use chrono::{DateTime, Utc};
use ethers::contract::LogMeta;
use ethers::types::{Address, H256, U256, U64};
use gsy_ethers_listener::{
    DeliveryVerifiedFilter, GsyEventHandler, MarketClearingFilter, NewMarketCreatedFilter,
    OrderCancelledFilter, OrderPlacedFilter, PenaltyRecordedFilter, TradeMatchedFilter,
};
use gsy_offchain_storage::db::DatabaseWrapper;
use gsy_offchain_storage::evm_handler::OffchainStorageEvmHandler;
use gsy_offchain_storage::ewds_event_handler::{handle_event, EwdsEventPublisher};
use gsy_offchain_storage::ewds_handler::{handle_request, start_ewds_inbox, EwdsHandlerConfig};
use mongodb::bson::doc;
use primitives::db_api_schema::grid_topology::{EnergyCommunitySchema, FacilitySchema, SiteSchema};
use primitives::db_api_schema::orders::OrderStatus;
use primitives::db_api_schema::profiles::MeasurementPointType;
use primitives::db_api_schema::trades::{
    ClearingResultSchema, ClearingStatus, DbTradeSchema, TradeParameters, TradeStatus,
};
use primitives::ewds::dto::{
    EwdsEventEnvelope, EwdsFacilityDto, EwdsMarketDto, EwdsOrderDto, EwdsRequestEnvelope,
    EwdsSendMessageDto, EwdsTradeDto,
};
use primitives::ewds::layout::EwdsChannelLayout;
use primitives::ewds::{is_invalid_event, EwdsEventType, EwdsOperation};
use primitives::utils::{bytes16_to_uuid_string, epoch_to_rfc3339};
use serde_json::{json, Value};
use std::time::Duration;
use uuid::Uuid;
use wiremock::matchers::{method, path, query_param, query_param_is_missing};
use wiremock::{Mock, MockServer, ResponseTemplate};

fn actor_hash(owner: &str) -> [u8; 16] {
    primitives::utils::hex_to_bytes16(&primitives::utils::derive_onchain_id(owner))
        .unwrap()
}

async fn init_app() -> crate::helpers::TestApp {
    let app = crate::helpers::init_app().await;
    for owner in ["buyer-owner", "seller-owner"] {
        app.db_wrapper
            .ids()
            .get_or_create(owner.into())
            .await
            .unwrap();
    }
    app
}

// --- Test helpers ---------------------------------------------------

/// Waits until the gateway received `expected` messages. The EVM handler does not expose the
/// publish task, so its events can only be observed at the gateway.
async fn wait_for_gateway_messages(
    server: &MockServer,
    expected: usize,
) -> Vec<EwdsSendMessageDto> {
    for _ in 0..100 {
        let requests = server.received_requests().await.unwrap();
        if requests.len() >= expected {
            return requests
                .iter()
                .map(|request| serde_json::from_slice(&request.body).unwrap())
                .collect();
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    panic!("gateway did not receive {} message(s) in time", expected);
}

/// Gives a spawned publish task time to run, then asserts the gateway received nothing more.
async fn assert_no_further_gateway_messages(server: &MockServer, expected: usize) {
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert_eq!(server.received_requests().await.unwrap().len(), expected);
}

/// The only publish channel: it carries every topic the off-chain storage publishes.
const PUBLISH_CHANNEL: &str = "fos.pub";

/// A publisher whose client already knows the channels, so the gateway only sees messages.
fn publisher(server: &MockServer) -> EwdsEventPublisher {
    let topics = ["tradeEvent", "clearingResultEvent", "marketEvent", "orderEvent"];
    let topics = topics.map(|topic| json!({"topicName": topic, "owner": "test.owner"}));
    let channels = json!([{
        "fqcn": PUBLISH_CHANNEL,
        "type": "pub",
        "conditions": {"dids": ["did:ethr:ewc:0x1111111111111111111111111111111111111111"], "topics": topics},
    }]);
    let layout = EwdsChannelLayout::new(serde_json::from_value(channels).unwrap(), "test.owner");
    EwdsEventPublisher::new(test_config(server.uri()).ewds_client().with_layout(layout))
}

/// Every event gets a random UUID as its ID. Its DDHub transaction ID on a channel is the event
/// ID, a dash and the channel name.
fn assert_event_id(message: &EwdsSendMessageDto, event: &serde_json::Value) {
    let event_id = event["eventId"].as_str().unwrap();
    assert!(Uuid::parse_str(event_id).is_ok(), "{}", event_id);
    assert_eq!(
        message.transaction_id,
        format!("{}-{}", event_id, message.fqcn)
    );
}

fn event_payload(message: &EwdsSendMessageDto) -> serde_json::Value {
    serde_json::from_str(&message.payload).unwrap()
}

/// The `market.event` item for the market of `new_market_event()`.
fn market_event_dto() -> EwdsMarketDto {
    EwdsMarketDto::try_from(expected_market()).unwrap()
}

fn evm_handler(app: &crate::helpers::TestApp, server: &MockServer) -> OffchainStorageEvmHandler {
    OffchainStorageEvmHandler {
        db: app.db_wrapper.clone(),
        event_publisher: Some(publisher(server)),
    }
}

fn trade_matched_event() -> TradeMatchedFilter {
    TradeMatchedFilter {
        trade_id: crate::helpers::entity_bytes(0x01),
        bid_id: crate::helpers::entity_bytes(0x02),
        offer_id: crate::helpers::entity_bytes(0x03),
        buyer_id: actor_hash("buyer-owner"),
        seller_id: actor_hash("seller-owner"),
        market_id: crate::helpers::entity_bytes(0x06),
        time_slot: 1_000,
        residual_bid_id: [0; 16],
        residual_offer_id: [0; 16],
        energy: U256::from(20_000u64),
        price: U256::from(3_000u64),
    }
}

fn order_placed_event(order_id: [u8; 16], is_bid: bool) -> OrderPlacedFilter {
    OrderPlacedFilter {
        order_id,
        created_by: actor_hash(if is_bid {
            "buyer-owner"
        } else {
            "seller-owner"
        }),
        market_id: crate::helpers::entity_bytes(0x06),
        time_slot: 1_000,
        creation_time: 900,
        energy: 20_000,
        energy_rate: 3_000,
        energy_source_preference: 0,
        energy_type: 0,
        is_bid,
        preferred_trading_partner: [0; 16],
        preferred_energy_rate: 0,
    }
}

async fn seed_match_orders(app: &crate::helpers::TestApp) {
    let handler = OffchainStorageEvmHandler {
        db: app.db_wrapper.clone(),
        event_publisher: None,
    };
    for (id, is_bid) in [(crate::helpers::entity_bytes(0x02), true), (crate::helpers::entity_bytes(0x03), false)] {
        handler
            .handle_order_placed(order_placed_event(id, is_bid), 950)
            .await
            .unwrap();
    }
}

async fn assert_trade_status_event(
    app: &crate::helpers::TestApp,
    messages: &[EwdsSendMessageDto],
    status: TradeStatus,
    timestamp: u64,
) {
    let message = messages
        .iter()
        .find(|message| message.topic_name == "tradeEvent")
        .unwrap();
    let envelope = event_payload(message);
    assert_eq!(message.fqcn, PUBLISH_CHANNEL);
    assert_eq!(envelope["eventType"], EwdsEventType::Trade.as_str());
    assert_eq!(envelope["occurredAt"], epoch_to_rfc3339(timestamp));
    assert_event_id(message, &envelope);
    let stored = app.db_wrapper.trades().get_all_trades().await.unwrap();
    assert_eq!(stored.len(), 1);
    assert_eq!(stored[0].status, status);
    assert_eq!(stored[0].status_updated_at, Some(ts(timestamp)));
    let expected = json!([EwdsTradeDto::from(stored[0].clone())]);
    assert_eq!(envelope["data"], expected);
    let client = reqwest::Client::new();
    let http = client
        .get(format!("{}/trades", app.address))
        .query(&[("market_id", &stored[0].market_id)])
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json::<Value>()
        .await
        .unwrap();
    assert_eq!(http, expected);
    let server = mock_gateway().await;
    let config = test_config(server.uri());
    handle_request(
        &app.db_wrapper,
        &config.ewds_client(),
        &config,
        "gsy.pub",
        EwdsRequestEnvelope {
            request_id: "status-query".into(),
            operation: EwdsOperation::TradesQuery,
            payload: json!({"marketId": stored[0].market_id}),
        },
    )
    .await
    .unwrap();
    let replies = wait_for_gateway_messages(&server, 1).await;
    assert_eq!(event_payload(&replies[0])["data"], expected);
}

async fn assert_order_status_event(
    app: &crate::helpers::TestApp,
    messages: &[EwdsSendMessageDto],
    expected: &[([u8; 16], OrderStatus)],
    timestamp: u64,
) {
    let message = messages
        .iter()
        .find(|message| event_payload(message)["eventType"] == EwdsEventType::OrderStatus.as_str())
        .expect("missing order-status event");
    assert_eq!(message.topic_name, "orderEvent");
    assert_eq!(message.fqcn, PUBLISH_CHANNEL);
    let envelope = event_payload(message);
    assert_event_id(message, &envelope);
    assert_eq!(envelope["occurredAt"], epoch_to_rfc3339(timestamp));
    let data = envelope["data"].as_array().unwrap();
    assert_eq!(data.len(), expected.len());
    for (id, status) in expected {
        let id = bytes16_to_uuid_string(*id);
        let stored = app
            .db_wrapper
            .orders()
            .get_order_by_id(&id.clone().into())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(&stored.status, status);
        assert_eq!(stored.status_updated_at, Some(ts(timestamp)));
        let snapshot = data.iter().find(|order| order["orderId"] == id).unwrap();
        assert_eq!(
            *snapshot,
            serde_json::to_value(EwdsOrderDto::from(stored)).unwrap()
        );
    }
}

fn market_clearing_event(clearing_status: u8) -> MarketClearingFilter {
    MarketClearingFilter {
        market_id: crate::helpers::entity_bytes(0x07),
        clearing_status,
        clearing_price: U256::from(3_000u64),
        total_supply: U256::from(50_000u64),
        total_demand: U256::from(40_000u64),
        traded_quantity: U256::from(40_000u64),
        num_trades: 2,
    }
}

fn log_meta(transaction_hash: H256) -> LogMeta {
    LogMeta {
        address: Address::zero(),
        block_number: U64::from(1u64),
        block_hash: H256::zero(),
        transaction_hash,
        transaction_index: U64::zero(),
        log_index: U256::zero(),
    }
}

fn trade(trade_uuid: &str, creation_time: u64) -> DbTradeSchema {
    DbTradeSchema {
        trade_uuid: trade_uuid.to_string(),
        status: TradeStatus::Matched,
        seller: "seller-1".to_string(),
        buyer: "buyer-1".to_string(),
        market_id: "market-1".to_string(),
        creation_time: ts(creation_time),
        offer_hash: "offer-1".to_string(),
        bid_hash: "bid-1".to_string(),
        residual_offer_id: None,
        residual_bid_id: None,
        parameters: TradeParameters {
            selected_energy_kWh: 2.0,
            energy_rate: 0.3,
        },
        status_updated_at: None,
    }
}

#[tokio::test]
async fn publish_trade_event_sends_event_on_events_channel() {
    let server = mock_gateway().await;
    let publisher = publisher(&server);

    publisher
        .publish_trade_event(vec![trade("trade-1", 950)])
        .await
        .unwrap();

    let requests = server.received_requests().await.unwrap();
    assert_eq!(requests.len(), 1, "expected exactly one gateway POST");
    let send_dto: EwdsSendMessageDto = serde_json::from_slice(&requests[0].body).unwrap();
    assert_eq!(send_dto.fqcn, PUBLISH_CHANNEL);
    assert_eq!(send_dto.topic_name, "tradeEvent");

    let event: serde_json::Value = serde_json::from_str(&send_dto.payload).unwrap();
    assert_event_id(&send_dto, &event);
    assert_eq!(event["eventType"], json!(EwdsEventType::Trade.as_str()));
    assert_eq!(event["occurredAt"], json!(epoch_to_rfc3339(950)));
    assert_eq!(event["data"].as_array().unwrap().len(), 1);
    assert_eq!(event["data"][0]["tradeId"], json!("trade-1"));
    assert_eq!(event["data"][0]["marketId"], json!("market-1"));
}

#[tokio::test]
async fn publish_trade_event_sends_several_trades_in_one_event() {
    let server = mock_gateway().await;
    let publisher = publisher(&server);

    let mut updated = trade("trade-1", 950);
    updated.status_updated_at = Some(ts(1_100));
    publisher
        .publish_trade_event(vec![updated, trade("trade-2", 960)])
        .await
        .unwrap();

    let requests = server.received_requests().await.unwrap();
    assert_eq!(requests.len(), 1, "expected exactly one gateway POST");
    let send_dto: EwdsSendMessageDto = serde_json::from_slice(&requests[0].body).unwrap();
    let event: serde_json::Value = serde_json::from_str(&send_dto.payload).unwrap();
    assert_event_id(&send_dto, &event);
    // Use the latest status time, falling back to creation for legacy records.
    assert_eq!(event["occurredAt"], json!(epoch_to_rfc3339(1_100)));
    assert_eq!(event["data"][0]["timestamp"], epoch_to_rfc3339(950));
    assert_eq!(event["data"][0]["tradeId"], json!("trade-1"));
    assert_eq!(event["data"][1]["tradeId"], json!("trade-2"));
}

#[tokio::test]
async fn verification_notifications_preserve_penalized_status_and_match_query_responses() {
    for penalized in [false, true] {
        let app = init_app().await;
        let server = mock_gateway().await;
        let handler = evm_handler(&app, &server);
        seed_match_orders(&app).await;
        let matched_event = trade_matched_event();
        handler
            .handle_trade_matched(matched_event.clone(), 1_100)
            .await
            .unwrap();
        let messages = wait_for_gateway_messages(&server, 2).await;
        assert_trade_status_event(&app, &messages, TradeStatus::Matched, 1_100).await;
        let mut count = 2;
        let mut penalty = PenaltyRecordedFilter {
            trade_id: matched_event.trade_id,
            market_id: matched_event.market_id,
            penalized_actor_id: crate::helpers::entity_bytes(0xff),
            penalty_energy: 10,
        };
        assert!(handler
            .handle_penalty_recorded(penalty.clone(), 1_200)
            .await
            .is_err());
        if penalized {
            penalty.penalized_actor_id = matched_event.buyer_id;
            for timestamp in [1_200, 1_201] {
                handler
                    .handle_penalty_recorded(penalty.clone(), timestamp)
                    .await
                    .unwrap();
                let messages = wait_for_gateway_messages(&server, count + 1).await;
                assert_trade_status_event(&app, &messages[count..], TradeStatus::Penalized, 1_200)
                    .await;
                count += 1;
            }
        }
        for timestamp in [1_250, 1_300] {
            handler
                .handle_delivery_verified(
                    DeliveryVerifiedFilter {
                        trade_id: matched_event.trade_id,
                        bid_id: matched_event.bid_id,
                        offer_id: matched_event.offer_id,
                    },
                    timestamp,
                )
                .await
                .unwrap();
            let notification_count = if penalized { 1 } else { 2 };
            let messages = wait_for_gateway_messages(&server, count + notification_count).await;
            if penalized {
                let stored = app.db_wrapper.trades()
                    .find_one(mongodb::bson::doc! {"trade_uuid": bytes16_to_uuid_string(matched_event.trade_id)})
                    .await.unwrap().unwrap();
                assert_eq!(stored.status, TradeStatus::Penalized);
                assert_eq!(stored.status_updated_at, Some(ts(1_200)));
            } else {
                assert_trade_status_event(
                    &app,
                    &messages[count..],
                    TradeStatus::Executed,
                    1_250,
                )
                .await;
            }
            assert_order_status_event(
                &app,
                &messages[count..],
                &[
                    (matched_event.bid_id, OrderStatus::Executed),
                    (matched_event.offer_id, OrderStatus::Executed),
                ],
                1_250,
            )
            .await;
            count += notification_count;
        }
        assert_no_further_gateway_messages(&server, count).await;
        stop_app(app).await;
    }
}

#[tokio::test]
async fn every_event_gets_its_own_id() {
    let server = mock_gateway().await;
    let publisher = publisher(&server);

    for _ in 0..2 {
        publisher
            .publish_trade_event(vec![trade("trade-1", 950)])
            .await
            .unwrap();
    }

    let requests = server.received_requests().await.unwrap();
    let ids = requests
        .iter()
        .map(|request| {
            serde_json::from_slice::<EwdsSendMessageDto>(&request.body)
                .unwrap()
                .transaction_id
        })
        .collect::<Vec<_>>();
    assert_eq!(ids.len(), 2);
    assert_ne!(ids[0], ids[1]);
}

#[tokio::test]
async fn publish_clearing_result_event_sends_event_on_events_channel() {
    let server = mock_gateway().await;
    let publisher = publisher(&server);
    let clearing_result = ClearingResultSchema {
        market_id: "market-1".to_string(),
        clearing_status: ClearingStatus::Final,
        no_bid_reason: None,
        clearing_price: 0.3,
        total_supply: 5.0,
        total_demand: 4.0,
        traded_quantity: 4.0,
        num_trades: 2,
        tx_hash: "0xabc".to_string(),
        clearing_time: ts(1_100),
    };

    publisher
        .publish_clearing_result_event(vec![clearing_result])
        .await
        .unwrap();

    let requests = server.received_requests().await.unwrap();
    assert_eq!(requests.len(), 1, "expected exactly one gateway POST");
    let send_dto: EwdsSendMessageDto = serde_json::from_slice(&requests[0].body).unwrap();
    assert_eq!(send_dto.fqcn, PUBLISH_CHANNEL);
    assert_eq!(send_dto.topic_name, "clearingResultEvent");

    let event: serde_json::Value = serde_json::from_str(&send_dto.payload).unwrap();
    assert_event_id(&send_dto, &event);
    assert_eq!(
        event["eventType"],
        json!(EwdsEventType::ClearingResult.as_str())
    );
    assert_eq!(event["occurredAt"], json!(epoch_to_rfc3339(1_100)));
    assert_eq!(event["data"][0]["marketId"], json!("market-1"));
    assert_eq!(event["data"][0]["numTrades"], json!(2));
    assert_eq!(event["data"][0]["txHash"], json!("0xabc"));
}

#[tokio::test]
async fn publish_market_event_sends_event_on_events_channel() {
    let server = mock_gateway().await;
    let publisher = publisher(&server);

    publisher
        .publish_market_event(vec![market_event_dto()], ts(1_200))
        .await
        .unwrap();

    let requests = server.received_requests().await.unwrap();
    assert_eq!(requests.len(), 1, "expected exactly one gateway POST");
    let send_dto: EwdsSendMessageDto = serde_json::from_slice(&requests[0].body).unwrap();
    assert_eq!(send_dto.fqcn, PUBLISH_CHANNEL);
    assert_eq!(send_dto.topic_name, "marketEvent");

    let event: serde_json::Value = serde_json::from_str(&send_dto.payload).unwrap();
    assert_event_id(&send_dto, &event);
    assert_eq!(event["eventType"], json!(EwdsEventType::Market.as_str()));
    assert_eq!(event["occurredAt"], json!(epoch_to_rfc3339(1_200)));
    assert_eq!(
        event["data"],
        json!([{
            "marketId": "cccccccc-cccc-4ccc-8ccc-cccccccccccc",
            "communityId": MARKET_COMMUNITY,
            "openingTime": epoch_to_rfc3339(1_699_998_300),
            "closingTime": epoch_to_rfc3339(1_700_000_100),
            "deliveryStartTime": epoch_to_rfc3339(1_700_000_100),
            "deliveryEndTime": epoch_to_rfc3339(1_700_001_000),
            "marketType": "flex",
            "matchingAlgorithm": "pay_as_clear",
            "createdAt": epoch_to_rfc3339(1_699_998_301),
        }])
    );
}

#[tokio::test]
async fn publish_does_not_retry_or_panic_when_gateway_rejects_event() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/api/v2/messages"))
        .respond_with(ResponseTemplate::new(400).set_body_string("invalid topic"))
        .mount(&server)
        .await;
    let publisher = publisher(&server);

    // The send error is logged inside the task; the task itself must still finish cleanly.
    publisher
        .publish_market_event(vec![market_event_dto()], ts(1_200))
        .await
        .expect("publish task should not panic on gateway errors");

    assert_eq!(server.received_requests().await.unwrap().len(), 1);
}

#[test]
fn handler_config_defaults_to_the_event_topics() {
    let config = EwdsHandlerConfig::from_env();
    for (env_key, actual, expected) in [
        (
            "EWDS_TRADE_EVENT_TOPIC",
            config.event_topic(EwdsEventType::Trade),
            "tradeEvent",
        ),
        (
            "EWDS_CLEARING_RESULT_EVENT_TOPIC",
            config.event_topic(EwdsEventType::ClearingResult),
            "clearingResultEvent",
        ),
        (
            "EWDS_MARKET_EVENT_TOPIC",
            config.event_topic(EwdsEventType::Market),
            "marketEvent",
        ),
        (
            "EWDS_MEASUREMENTS_EVENT_TOPIC",
            config.event_topic(EwdsEventType::Measurements),
            "measurements",
        ),
        (
            "EWDS_FACILITY_EVENT_TOPIC",
            config.event_topic(EwdsEventType::Facility),
            "facilityEvent",
        ),
        (
            "EWDS_SITE_EVENT_TOPIC",
            config.event_topic(EwdsEventType::Site),
            "siteEvent",
        ),
        (
            "EWDS_COMMUNITY_EVENT_TOPIC",
            config.event_topic(EwdsEventType::Community),
            "communityEvent",
        ),
        (
            "EWDS_ORDER_EVENT_TOPIC",
            config.event_topic(EwdsEventType::Order),
            "newOrdersEvent",
        ),
        (
            "EWDS_ORDER_STATUS_EVENT_TOPIC",
            config.event_topic(EwdsEventType::OrderStatus),
            "orderEvent",
        ),
    ] {
        // Only the defaults are under test; an explicitly configured value is left alone.
        if std::env::var(env_key).is_err() {
            assert_eq!(actual, expected, "unexpected default for {}", env_key);
        }
    }
}

// --- EVM handler integration ----------------------------------------

#[tokio::test]
async fn trade_matched_publishes_trade_event() {
    let app = init_app().await;
    let server = mock_gateway().await;
    let handler = evm_handler(&app, &server);
    seed_match_orders(&app).await;

    handler
        .handle_trade_matched(trade_matched_event(), 1_100)
        .await
        .unwrap();

    let messages = wait_for_gateway_messages(&server, 2).await;
    assert_order_status_event(
        &app,
        &messages,
        &[
            (crate::helpers::entity_bytes(0x02), OrderStatus::Filled),
            (crate::helpers::entity_bytes(0x03), OrderStatus::Filled),
        ],
        1_100,
    )
    .await;
    let message = messages
        .iter()
        .find(|message| message.topic_name == "tradeEvent")
        .unwrap();
    let trade_id = bytes16_to_uuid_string(crate::helpers::entity_bytes(0x01));
    let event = event_payload(message);
    assert_eq!(event["eventType"], json!(EwdsEventType::Trade.as_str()));
    assert_event_id(message, &event);
    assert_eq!(event["data"].as_array().unwrap().len(), 1);
    assert_eq!(event["data"][0]["tradeId"], json!(trade_id));
    assert_eq!(event["data"][0]["bidId"], json!(bytes16_to_uuid_string(crate::helpers::entity_bytes(0x02))));
    assert_eq!(
        event["data"][0]["offerId"],
        json!(bytes16_to_uuid_string(crate::helpers::entity_bytes(0x03)))
    );
    assert_eq!(event["data"][0]["tradeStatus"], json!("matched"));
    assert_eq!(event["data"][0]["residualBidId"], json!(null));

    let stored = app.db_wrapper.trades().get_all_trades().await.unwrap();
    assert_eq!(stored[0].creation_time, ts(1_100));
    assert_eq!(
        event["occurredAt"],
        json!(stored[0].creation_time.to_rfc3339())
    );

    stop_app(app).await;
}

#[tokio::test]
async fn trade_matched_rejects_conflicting_details_without_publishing() {
    let app = init_app().await;
    let server = mock_gateway().await;
    let handler = evm_handler(&app, &server);
    seed_match_orders(&app).await;
    app.db_wrapper
        .ids()
        .get_or_create("other-owner".into())
        .await
        .unwrap();
    OffchainStorageEvmHandler {
        db: app.db_wrapper.clone(),
        event_publisher: None,
    }
    .handle_order_placed(order_placed_event(crate::helpers::entity_bytes(0xff), true), 950)
    .await
    .unwrap();

    handler
        .handle_trade_matched(trade_matched_event(), 1_100)
        .await
        .unwrap();
    wait_for_gateway_messages(&server, 2).await;

    let before =
        serde_json::to_value(app.db_wrapper.trades().get_all_trades().await.unwrap()).unwrap();
    let orders_before = app.db_wrapper.orders().get_all_orders().await.unwrap();
    for field in [
        "buyer",
        "seller",
        "market",
        "bid",
        "offer",
        "residual_bid",
        "residual_offer",
        "energy",
        "price",
    ] {
        let mut event = trade_matched_event();
        match field {
            "buyer" => event.buyer_id = actor_hash("other-owner"),
            "seller" => event.seller_id = actor_hash("other-owner"),
            "market" => event.market_id = crate::helpers::entity_bytes(0xff),
            "bid" => event.bid_id = crate::helpers::entity_bytes(0xff),
            "offer" => event.offer_id = crate::helpers::entity_bytes(0xff),
            "residual_bid" => event.residual_bid_id = crate::helpers::entity_bytes(0xff),
            "residual_offer" => event.residual_offer_id = crate::helpers::entity_bytes(0xff),
            "energy" => event.energy += U256::one(),
            "price" => event.price += U256::one(),
            _ => unreachable!(),
        }
        let error = handler
            .handle_trade_matched(event, 1_101)
            .await
            .unwrap_err();
        assert!(
            error.to_string().contains("Failed to index trade"),
            "{field}: {error:?}"
        );
    }
    assert_eq!(
        serde_json::to_value(app.db_wrapper.trades().get_all_trades().await.unwrap()).unwrap(),
        before
    );
    assert_eq!(
        app.db_wrapper.orders().get_all_orders().await.unwrap(),
        orders_before
    );
    assert_no_further_gateway_messages(&server, 2).await;

    stop_app(app).await;
}

#[tokio::test]
async fn trade_matched_preserves_replayed_statuses() {
    for (status, updated_at) in [
        (TradeStatus::Matched, Some(960)),
        (TradeStatus::Matched, None),
        (TradeStatus::Settled, Some(1_100)),
        (TradeStatus::Settled, None),
        (TradeStatus::Executed, Some(1_200)),
        (TradeStatus::Penalized, Some(1_200)),
    ] {
        let app = init_app().await;
        let server = mock_gateway().await;
        let handler = evm_handler(&app, &server);
        seed_match_orders(&app).await;
        let event = trade_matched_event();
        let expected = DbTradeSchema {
            status: status.clone(),
            status_updated_at: updated_at.map(ts),
            buyer: "buyer-owner".into(),
            seller: "seller-owner".into(),
            market_id: bytes16_to_uuid_string(event.market_id),
            bid_hash: bytes16_to_uuid_string(event.bid_id),
            offer_hash: bytes16_to_uuid_string(event.offer_id),
            ..trade(&bytes16_to_uuid_string(event.trade_id), 960)
        };
        app.db_wrapper
            .trades()
            .insert_one(expected.clone())
            .await
            .unwrap();
        let executed = matches!(status, TradeStatus::Executed | TradeStatus::Penalized);
        if executed {
            app.db_wrapper
                .orders()
                .update_many(
                    mongodb::bson::doc! {},
                    mongodb::bson::doc! {"$set": {
                        "status": "executed",
                        "status_updated_at": mongodb::bson::DateTime::from_millis(1_200_000),
                    }},
                )
                .await
                .unwrap();
        }
        for (index, timestamp) in [1_100, 1_300].into_iter().enumerate() {
            handler
                .handle_trade_matched(event.clone(), timestamp)
                .await
                .unwrap();
            let stored = app.db_wrapper.trades().get_all_trades().await.unwrap();
            assert_eq!(stored, vec![expected.clone()]);
            let messages = wait_for_gateway_messages(&server, (index + 1) * 2).await;
            let new_messages = &messages[index * 2..];
            let order_status = if executed {
                OrderStatus::Executed
            } else {
                OrderStatus::Filled
            };
            assert_order_status_event(
                &app,
                new_messages,
                &[
                    (event.bid_id, order_status.clone()),
                    (event.offer_id, order_status),
                ],
                if executed { 1_200 } else { 1_100 },
            )
            .await;
            let message = new_messages
                .iter()
                .find(|message| message.topic_name == "tradeEvent")
                .unwrap();
            assert_eq!(
                event_payload(message)["data"],
                json!([EwdsTradeDto::from(expected.clone())])
            );
            assert_eq!(
                event_payload(message)["occurredAt"],
                expected
                    .status_updated_at
                    .unwrap_or(expected.creation_time)
                    .to_rfc3339()
            );
        }
        stop_app(app).await;
    }
}

#[tokio::test]
async fn trade_matched_replay_completes_a_partially_persisted_fill() {
    let app = init_app().await;
    let server = mock_gateway().await;
    let handler = evm_handler(&app, &server);
    seed_match_orders(&app).await;
    let event = trade_matched_event();
    // Fail the offer update after the trade and bid writes have succeeded.
    app.db_wrapper
        .run_command(doc! {"collMod": "orders", "validator": {"$or": [
            {"order_id": {"$ne": bytes16_to_uuid_string(event.offer_id)}}, {"status": {"$ne": "filled"}}
        ]}})
        .await
        .unwrap();
    assert!(handler
        .handle_trade_matched(event.clone(), 1_100)
        .await
        .is_err());
    let trades = app.db_wrapper.trades().get_all_trades().await.unwrap();
    assert_eq!(trades.len(), 1);
    assert_eq!(trades[0].status, TradeStatus::Matched);
    assert_eq!(trades[0].status_updated_at, Some(ts(1_100)));
    assert_no_further_gateway_messages(&server, 0).await;
    app.db_wrapper
        .run_command(doc! {"collMod": "orders", "validator": {}})
        .await
        .unwrap();
    // Closure can be indexed before this delayed match is retried.
    app.db_wrapper
        .orders()
        .expire_market_orders(&bytes16_to_uuid_string(event.market_id), ts(1_150))
        .await
        .unwrap();
    for (index, timestamp) in [1_100, 1_101].into_iter().enumerate() {
        handler
            .handle_trade_matched(event.clone(), timestamp)
            .await
            .unwrap();
        let messages = wait_for_gateway_messages(&server, (index + 1) * 2).await;
        assert_order_status_event(
            &app,
            &messages[index * 2..],
            &[
                (event.bid_id, OrderStatus::Filled),
                (event.offer_id, OrderStatus::Filled),
            ],
            1_100,
        )
        .await;
        assert_eq!(
            serde_json::to_value(app.db_wrapper.trades().get_all_trades().await.unwrap()).unwrap(),
            json!(trades)
        );
    }
    stop_app(app).await;
}

#[tokio::test]
async fn market_clearing_publishes_clearing_result_event() {
    let app = init_app().await;
    let server = mock_gateway().await;
    let handler = evm_handler(&app, &server);
    let transaction_hash = H256::repeat_byte(0xab);

    handler
        .handle_market_clearing(market_clearing_event(1), log_meta(transaction_hash), 1_100)
        .await
        .unwrap();

    let messages = wait_for_gateway_messages(&server, 1).await;
    let market_id = bytes16_to_uuid_string(crate::helpers::entity_bytes(0x07));
    let tx_hash = format!("{:?}", transaction_hash);
    assert_eq!(messages[0].topic_name, "clearingResultEvent");
    let event = event_payload(&messages[0]);
    assert_eq!(
        event["eventType"],
        json!(EwdsEventType::ClearingResult.as_str())
    );
    assert_event_id(&messages[0], &event);
    assert_eq!(event["occurredAt"], json!(epoch_to_rfc3339(1_100)));
    assert_eq!(event["data"][0]["marketId"], json!(market_id));
    assert_eq!(event["data"][0]["clearingStatus"], json!("final"));
    assert_eq!(event["data"][0]["numTrades"], json!(2));
    assert_eq!(event["data"][0]["txHash"], json!(tx_hash));

    stop_app(app).await;
}

#[tokio::test]
async fn replay_resolves_missing_orders_without_rewinding_verified_orders() {
    let app = init_app().await;
    let handler = OffchainStorageEvmHandler {
        db: app.db_wrapper.clone(),
        event_publisher: None,
    };
    let event = trade_matched_event();
    let bid = order_placed_event(event.bid_id, true);
    handler.handle_order_placed(bid.clone(), 950).await.unwrap();
    // A missing offer defers the match before any trade/status write.
    assert!(handler
        .handle_trade_matched(event.clone(), 1_100)
        .await
        .is_err());
    assert_eq!(
        app.db_wrapper
            .trades()
            .count_documents(doc! {})
            .await
            .unwrap(),
        0
    );
    // Even if a legacy import has claimed that ID, its first chain placement is authoritative.
    let orders = app.db_wrapper.orders();
    let mut imported = orders
        .get_order_by_id(&bytes16_to_uuid_string(event.bid_id).into())
        .await
        .unwrap()
        .unwrap();
    imported.order_id = bytes16_to_uuid_string(event.offer_id);
    imported.status = OrderStatus::Cancelled;
    orders.insert_orders(vec![imported]).await.unwrap();
    handler
        .handle_order_placed(order_placed_event(event.offer_id, false), 950)
        .await
        .unwrap();
    handler
        .handle_trade_matched(event.clone(), 1_100)
        .await
        .unwrap();
    handler
        .handle_delivery_verified(
            DeliveryVerifiedFilter {
                trade_id: event.trade_id,
                bid_id: event.bid_id,
                offer_id: event.offer_id,
            },
            1_200,
        )
        .await
        .unwrap();
    handler.handle_order_placed(bid, 950).await.unwrap();
    handler.handle_trade_matched(event, 1_100).await.unwrap();
    let orders = app.db_wrapper.orders().get_all_orders().await.unwrap();
    assert_eq!(orders.len(), 2);
    assert!(orders
        .iter()
        .all(|o| o.status == OrderStatus::Executed && o.status_updated_at == Some(ts(1_200))));
    let trades = app.db_wrapper.trades().get_all_trades().await.unwrap();
    assert_eq!(trades.len(), 1);
    assert_eq!(trades[0].status, TradeStatus::Executed);
    assert_eq!(trades[0].status_updated_at, Some(ts(1_200)));
    stop_app(app).await;
}

#[tokio::test]
async fn clearing_replay_preserves_distinct_logs_from_one_transaction() {
    let app = init_app().await;
    let handler = OffchainStorageEvmHandler {
        db: app.db_wrapper.clone(),
        event_publisher: None,
    };
    for index in [0u64, 1, 0, 1] {
        let mut meta = log_meta(H256::repeat_byte(0xab));
        meta.log_index = index.into();
        handler
            .handle_market_clearing(market_clearing_event(1), meta, 1_100)
            .await
            .unwrap();
    }
    assert_eq!(
        app.db_wrapper
            .clearing_results()
            .count_documents(doc! {})
            .await
            .unwrap(),
        2
    );
    stop_app(app).await;
}

#[tokio::test]
async fn market_clearing_does_not_publish_for_invalid_clearing_status() {
    let app = init_app().await;
    let server = mock_gateway().await;
    let handler = evm_handler(&app, &server);

    assert!(handler
        .handle_market_clearing(market_clearing_event(99), log_meta(H256::zero()), 1_100)
        .await
        .is_err());
    assert_no_further_gateway_messages(&server, 0).await;

    stop_app(app).await;
}

#[tokio::test]
async fn new_market_publishes_market_event() {
    let app = init_app().await;
    register_market_community(&app).await;
    let server = mock_gateway().await;
    let handler = evm_handler(&app, &server);

    handler
        .handle_new_market_created(new_market_event())
        .await
        .unwrap();

    let messages = wait_for_gateway_messages(&server, 1).await;
    assert_eq!(messages[0].topic_name, "marketEvent");
    let event = event_payload(&messages[0]);
    assert_eq!(event["eventType"], json!(EwdsEventType::Market.as_str()));
    assert_event_id(&messages[0], &event);
    assert_eq!(event["data"], json!([market_event_dto()]));
    assert_eq!(
        event["occurredAt"],
        json!(epoch_to_rfc3339(new_market_event().created_at))
    );

    stop_app(app).await;
}

#[tokio::test]
async fn unmapped_market_event_is_not_stored_or_published_until_retry() {
    let app = init_app().await;
    let server = mock_gateway().await;
    let handler = evm_handler(&app, &server);
    let error = handler
        .handle_new_market_created(new_market_event())
        .await
        .unwrap_err();
    assert!(error.to_string().contains("No actor mapping"));
    assert!(app
        .db_wrapper
        .markets()
        .filter(None, None, None, None)
        .await
        .unwrap()
        .is_empty());
    assert_no_further_gateway_messages(&server, 0).await;

    register_market_community(&app).await;
    for count in 1..=2 {
        handler
            .handle_new_market_created(new_market_event())
            .await
            .unwrap();
        let messages = wait_for_gateway_messages(&server, count).await;
        assert_eq!(
            event_payload(&messages[count - 1])["data"],
            json!([market_event_dto()])
        );
        assert_eq!(
            app.db_wrapper
                .markets()
                .filter(None, None, None, None)
                .await
                .unwrap(),
            vec![expected_market()]
        );
    }
    stop_app(app).await;
}

#[test]
fn handler_config_maps_event_types_to_their_topics() {
    let config = test_config("http://gateway".to_string());
    for (event_type, topic) in [
        (EwdsEventType::Trade, "tradeEvent"),
        (EwdsEventType::ClearingResult, "clearingResultEvent"),
        (EwdsEventType::Market, "marketEvent"),
        (EwdsEventType::Measurements, "measurements"),
        (EwdsEventType::Facility, "facilityEvent"),
        (EwdsEventType::Site, "siteEvent"),
        (EwdsEventType::Community, "communityEvent"),
        (EwdsEventType::Order, "newOrdersEvent"),
        (EwdsEventType::OrderStatus, "orderEvent"),
    ] {
        assert_eq!(config.event_topic(event_type), topic);
    }
}

#[tokio::test]
async fn order_status_notifications_follow_consumed_orders_and_independent_residuals() {
    for residual_is_bid in [true, false] {
        let app = init_app().await;
        let server = mock_gateway().await;
        let handler = evm_handler(&app, &server);
        let parent_id = if residual_is_bid {
            crate::helpers::entity_bytes(0x02)
        } else {
            crate::helpers::entity_bytes(0x03)
        };
        let other_id = if residual_is_bid {
            crate::helpers::entity_bytes(0x03)
        } else {
            crate::helpers::entity_bytes(0x02)
        };
        let silent = OffchainStorageEvmHandler {
            db: app.db_wrapper.clone(),
            event_publisher: None,
        };
        silent
            .handle_order_placed(order_placed_event(other_id, !residual_is_bid), 950)
            .await
            .unwrap();
        let mut parent = order_placed_event(parent_id, residual_is_bid);
        parent.energy = 30_000;
        handler.handle_order_placed(parent, 960).await.unwrap();
        let messages = wait_for_gateway_messages(&server, 1).await;
        assert_order_status_event(&app, &messages, &[(parent_id, OrderStatus::Submitted)], 960)
            .await;

        let mut matched_event = trade_matched_event();
        if residual_is_bid {
            matched_event.residual_bid_id = crate::helpers::entity_bytes(0x07);
        } else {
            matched_event.residual_offer_id = crate::helpers::entity_bytes(0x07);
        }
        handler.handle_trade_matched(matched_event, 1_100).await.unwrap();
        let messages = wait_for_gateway_messages(&server, 3).await;
        let bid_status = if residual_is_bid {
            OrderStatus::PartiallyFilled
        } else {
            OrderStatus::Filled
        };
        let offer_status = if residual_is_bid {
            OrderStatus::Filled
        } else {
            OrderStatus::PartiallyFilled
        };
        assert_order_status_event(
            &app,
            &messages[1..],
            &[(crate::helpers::entity_bytes(0x02), bid_status), (crate::helpers::entity_bytes(0x03), offer_status)],
            1_100,
        )
        .await;

        let mut residual = order_placed_event(crate::helpers::entity_bytes(0x07), residual_is_bid);
        residual.energy = 10_000;
        handler.handle_order_placed(residual, 1_100).await.unwrap();
        let messages = wait_for_gateway_messages(&server, 4).await;
        assert_order_status_event(
            &app,
            &messages[3..],
            &[(crate::helpers::entity_bytes(0x07), OrderStatus::Submitted)],
            1_100,
        )
        .await;

        // A replay may notify again, but keeps the original persisted status timestamp.
        for (index, timestamp) in [1_200, 1_201].into_iter().enumerate() {
            handler
                .handle_delivery_verified(
                    DeliveryVerifiedFilter {
                        trade_id: crate::helpers::entity_bytes(0x01),
                        bid_id: crate::helpers::entity_bytes(0x02),
                        offer_id: crate::helpers::entity_bytes(0x03),
                    },
                    timestamp,
                )
                .await
                .unwrap();
            let messages = wait_for_gateway_messages(&server, 6 + index * 2).await;
            assert_order_status_event(
                &app,
                &messages[4 + index * 2..],
                &[
                    (crate::helpers::entity_bytes(0x02), OrderStatus::Executed),
                    (crate::helpers::entity_bytes(0x03), OrderStatus::Executed),
                ],
                1_200,
            )
            .await;
            let trades = app.db_wrapper.trades().get_all_trades().await.unwrap();
            assert_eq!(trades[0].status, TradeStatus::Executed);
            assert_eq!(trades[0].status_updated_at, Some(ts(1_200)));
            let residual = app
                .db_wrapper
                .orders()
                .get_order_by_id(&bytes16_to_uuid_string(crate::helpers::entity_bytes(0x07)).into())
                .await
                .unwrap()
                .unwrap();
            assert_eq!(residual.status, OrderStatus::Submitted);
            assert_eq!(residual.energy_kWh, 1.0);
        }

        handler
            .handle_order_cancelled(
                OrderCancelledFilter {
                    order_id: crate::helpers::entity_bytes(0x07),
                },
                1_300,
            )
            .await
            .unwrap();
        let messages = wait_for_gateway_messages(&server, 9).await;
        assert_order_status_event(
            &app,
            &messages[8..],
            &[(crate::helpers::entity_bytes(0x07), OrderStatus::Cancelled)],
            1_300,
        )
        .await;
        assert_no_further_gateway_messages(&server, 9).await;
        stop_app(app).await;
    }
}

#[tokio::test]
async fn market_closure_notifies_only_newly_expired_orders_in_that_market() {
    let app = init_app().await;
    register_market_community(&app).await;
    let server = mock_gateway().await;
    let handler = evm_handler(&app, &server);
    let quiet_handler = OffchainStorageEvmHandler {
        db: app.db_wrapper.clone(),
        event_publisher: None,
    };
    let statuses = [
        OrderStatus::Submitted,
        OrderStatus::Submitted,
        OrderStatus::Filled,
        OrderStatus::PartiallyFilled,
        OrderStatus::Cancelled,
        OrderStatus::Expired,
        OrderStatus::Executed,
    ];
    for (index, status) in statuses.iter().enumerate() {
        let id = crate::helpers::entity_bytes(index as u8 + 1);
        let mut placed = order_placed_event(id, true);
        if index == 1 {
            placed.market_id = crate::helpers::entity_bytes(0x09);
        }
        quiet_handler
            .handle_order_placed(placed, 950)
            .await
            .unwrap();
        app.db_wrapper
            .orders()
            .update_order_status_by_id(&bytes16_to_uuid_string(id).into(), status.clone(), ts(950))
            .await
            .unwrap();
    }

    quiet_handler
        .handle_new_market_created(NewMarketCreatedFilter {
            market_id: crate::helpers::entity_bytes(0x06),
            closing_time: 1_100,
            ..new_market_event()
        })
        .await
        .unwrap();
    handler.handle_block(1_099).await.unwrap();
    assert_no_further_gateway_messages(&server, 0).await;
    handler.handle_block(1_100).await.unwrap();
    let messages = wait_for_gateway_messages(&server, 1).await;
    assert_order_status_event(&app, &messages, &[(crate::helpers::entity_bytes(1), OrderStatus::Expired)], 1_100).await;
    handler.handle_block(1_101).await.unwrap();
    assert_no_further_gateway_messages(&server, 1).await;
    for (index, status) in statuses.iter().enumerate() {
        let stored = app
            .db_wrapper
            .orders()
            .get_order_by_id(&bytes16_to_uuid_string(crate::helpers::entity_bytes(index as u8 + 1)).into())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            &stored.status,
            if index == 0 {
                &OrderStatus::Expired
            } else {
                status
            }
        );
        assert_eq!(
            stored.status_updated_at,
            Some(ts(if index == 0 { 1_100 } else { 950 }))
        );
    }
    assert_no_further_gateway_messages(&server, 1).await;
    stop_app(app).await;
}

#[tokio::test]
async fn failed_order_indexing_does_not_publish_status_notifications() {
    let app = init_app().await;
    let server = mock_gateway().await;
    let handler = evm_handler(&app, &server);
    let mut placed = order_placed_event(crate::helpers::entity_bytes(0x02), true);
    placed.preferred_trading_partner = crate::helpers::entity_bytes(0x99);
    assert!(handler.handle_order_placed(placed, 950).await.is_err());
    assert!(handler
        .handle_order_cancelled(
            OrderCancelledFilter {
                order_id: crate::helpers::entity_bytes(0x02)
            },
            960
        )
        .await
        .is_err());
    assert!(app
        .db_wrapper
        .orders()
        .get_all_orders()
        .await
        .unwrap()
        .is_empty());
    assert_no_further_gateway_messages(&server, 0).await;
    stop_app(app).await;
}

// --- Event subscriber -----------------------------------------------

const TIMESLOT: u64 = 1_767_225_600;

fn event(event_type: EwdsEventType, event_id: &str, data: Value) -> EwdsEventEnvelope<Value> {
    EwdsEventEnvelope {
        event_id: event_id.to_string(),
        event_type,
        occurred_at: epoch_to_rfc3339(TIMESLOT),
        data,
    }
}

fn facility(facility_id: &str, owner_id: &str) -> FacilitySchema {
    FacilitySchema {
        facility_id: facility_id.to_string(),
        facility_name: format!("Facility {}", facility_id),
        site_id: "site-1".to_string(),
        owner_id: owner_id.to_string(),
        valid_from: DateTime::UNIX_EPOCH,
        valid_until: None,
    }
}

/// `facility` as a `facility.event` carries it.
fn facility_json(facility_id: &str, owner_id: &str) -> Value {
    json!(EwdsFacilityDto::from(facility(facility_id, owner_id)))
}

fn measurement_data(facility_id: &str, time_slot: u64, energy_kwh: f64) -> Value {
    json!({
        "facilityId": facility_id,
        "communityUuid": "abcdefab-1234-1234-1234-abcdefabcdef",
        "timeSlot": epoch_to_rfc3339(time_slot),
        "creationTime": epoch_to_rfc3339(time_slot + 10),
        "energyKwh": energy_kwh,
    })
}

/// The stored timeseries values as (measurement point, timestamp, value), sorted.
async fn stored_values(app: &crate::helpers::TestApp) -> Vec<(String, DateTime<Utc>, f64)> {
    let mut values = app
        .db_wrapper
        .timeseries()
        .filter_values(None, None, None)
        .await
        .unwrap()
        .into_iter()
        .map(|value| (value.measurement_point, value.timestamp, value.value))
        .collect::<Vec<_>>();
    values.sort_by(|a, b| (&a.0, &a.1).cmp(&(&b.0, &b.1)));
    values
}

fn value(facility_id: &str, time_slot: u64, energy_kwh: f64) -> (String, DateTime<Utc>, f64) {
    (
        format!(
            "measurement:abcdefab-1234-1234-1234-abcdefabcdef:{}",
            facility_id
        ),
        ts(time_slot),
        energy_kwh,
    )
}

#[tokio::test]
async fn measurement_events_preserve_actor_case_before_writing_the_batch() {
    let app = init_app().await;
    let canonical = "abcdefab-abcd-abcd-abcd-abcdefabcdef";
    let communities = [
        "ABCDEFAB-1234-1234-1234-ABCDEFABCDEF",
        "abcdefab-1234-1234-1234-abcdefabcdef",
        "0xabcdefab123412341234abcdefabcdef",
        "Community-MiXeD/LIC01",
        "community-mixed/lic01",
        "00000000-0000-0000-0000-000000000000",
    ];
    let mut expected = vec![];
    for id in [canonical.to_uppercase(), canonical.to_string()] {
        for community in communities {
            let mut measurement = measurement_data(&id, TIMESLOT, 2.0);
            measurement["communityUuid"] = json!(community);
            for _ in 0..2 {
                handle_event(
                    &app.db_wrapper,
                    event(
                        EwdsEventType::Measurements,
                        "case-test",
                        json!([measurement]),
                    ),
                )
                .await
                .unwrap();
            }
            expected.push((
                format!("measurement:{community}:{id}"),
                ts(TIMESLOT),
                2.0,
            ));
        }
    }
    expected.sort_by(|a, b| (&a.0, &a.1).cmp(&(&b.0, &b.1)));
    assert_eq!(stored_values(&app).await, expected);
    let points = app
        .db_wrapper
        .measurement_points()
        .filter_points(None, None)
        .await
        .unwrap();
    assert_eq!(points.len(), communities.len() * 2);
    assert!(points.iter().any(|point| point.asset_name == canonical));
    for community in communities {
        assert_eq!(
            points
                .iter()
                .filter(|point| point.datasource_name.as_deref() == Some(community))
                .count(),
            2
        );
    }
    let error = handle_event(
        &app.db_wrapper,
        event(
            EwdsEventType::Measurements,
            "invalid-test",
            json!([
                measurement_data("new-facility", TIMESLOT, 3.0),
                measurement_data(" padded ", TIMESLOT, 4.0)
            ]),
        ),
    )
    .await
    .unwrap_err();
    assert!(is_invalid_event(&error));
    assert_eq!(stored_values(&app).await, expected);
    stop_app(app).await;
}

#[tokio::test]
async fn handle_event_saves_facilities_sites_and_communities() {
    let app = init_app().await;
    let db = &app.db_wrapper;

    handle_event(
        db,
        event(
            EwdsEventType::Facility,
            "facility-event",
            json!([
                facility_json("facility-1", "owner-1"),
                facility_json("facility-2", "owner-2")
            ]),
        ),
    )
    .await
    .unwrap();
    handle_event(
        db,
        event(
            EwdsEventType::Site,
            "site-event",
            json!([{
                "site_id": "site-1",
                "site_name": "site-1",
                "site_description": "Main building",
                "facilities": ["facility-1", "facility-2"],
            }]),
        ),
    )
    .await
    .unwrap();
    handle_event(
        db,
        event(
            EwdsEventType::Community,
            "community-event",
            json!([{
                "communityId": "11111111-1111-4111-8111-111111111111",
                "communityName": "Community 1",
                "sites": ["site-1"],
            }]),
        ),
    )
    .await
    .unwrap();

    let mut facilities = stored(db.facilities()).await;
    facilities.sort_by(|a, b| a.facility_id.cmp(&b.facility_id));
    assert_eq!(
        facilities,
        vec![
            facility("facility-1", "owner-1"),
            facility("facility-2", "owner-2")
        ]
    );
    assert_eq!(
        stored(db.sites()).await,
        vec![SiteSchema {
            site_id: "site-1".to_string(),
            site_name: "site-1".to_string(),
            site_description: "Main building".to_string(),
            facilities: vec!["facility-1".to_string(), "facility-2".to_string()],
            valid_from: DateTime::UNIX_EPOCH,
            valid_until: None,
        }]
    );
    assert_eq!(
        stored(db.communities()).await,
        vec![EnergyCommunitySchema {
            community_id: "11111111-1111-4111-8111-111111111111".to_string(),
            community_name: "Community 1".to_string(),
            sites: vec!["site-1".to_string()],
            valid_from: DateTime::UNIX_EPOCH,
            valid_until: None,
        }]
    );

    stop_app(app).await;
}

/// Sends batches of `(id, name)` records as `event_type` events and checks the `(id, name)`
/// pairs stored afterwards. The first batch is stored. The next ones use the name of another
/// latest entry, or repeat an id or a name, so they must be rejected without writing anything.
/// Then a rename is stored, after which the old name is free for another id.
async fn assert_conflicting_batches_are_rejected<F, G>(
    event_type: EwdsEventType,
    record: F,
    stored: impl Fn(DatabaseWrapper) -> G,
) where
    F: Fn(&str, &str) -> Value,
    G: std::future::Future<Output = Vec<(String, String)>>,
{
    let app = init_app().await;
    let db = &app.db_wrapper;
    let batch = |records: &[(&str, &str)]| {
        Value::Array(records.iter().map(|(id, name)| record(id, name)).collect())
    };
    let initial = vec![(
        "00000000-0000-4000-8000-000000000001".to_string(),
        "name-1".to_string(),
    )];

    handle_event(
        db,
        event(
            event_type,
            "initial",
            batch(&[("00000000-0000-4000-8000-000000000001", "name-1")]),
        ),
    )
    .await
    .unwrap();

    let conflicting: [&[(&str, &str)]; 3] = [
        // A stored name under another id, after a valid record that must not be written.
        &[
            ("00000000-0000-4000-8000-000000000003", "name-3"),
            ("00000000-0000-4000-8000-000000000002", "name-1"),
        ],
        // The same ID with two names in the batch.
        &[
            ("ABCDEFAB-ABCD-ABCD-ABCD-ABCDEFABCDEF", "name-4"),
            ("ABCDEFAB-ABCD-ABCD-ABCD-ABCDEFABCDEF", "name-5"),
        ],
        // One name with two ids in the batch.
        &[
            ("00000000-0000-4000-8000-000000000005", "name-6"),
            ("00000000-0000-4000-8000-000000000006", "name-6"),
        ],
    ];
    for (index, records) in conflicting.into_iter().enumerate() {
        let error = handle_event(
            db,
            event(event_type, &format!("conflict-{index}"), batch(records)),
        )
        .await
        .expect_err("A conflicting batch must be rejected");
        assert!(is_invalid_event(&error), "{:#}", error);
        assert_eq!(stored(db.clone()).await, initial, "batch {:?}", records);
    }

    // Sending a stored record again is fine.
    handle_event(
        db,
        event(
            event_type,
            "repeat",
            batch(&[("00000000-0000-4000-8000-000000000001", "name-1")]),
        ),
    )
    .await
    .unwrap();
    assert_eq!(stored(db.clone()).await, initial);

    // A rename is fine, and frees the old name.
    handle_event(
        db,
        event(
            event_type,
            "rename",
            batch(&[("00000000-0000-4000-8000-000000000001", "name-1b")]),
        ),
    )
    .await
    .unwrap();
    handle_event(
        db,
        event(
            event_type,
            "reuse",
            batch(&[("00000000-0000-4000-8000-000000000002", "name-1")]),
        ),
    )
    .await
    .unwrap();
    assert_eq!(
        stored(db.clone()).await,
        vec![
            (
                "00000000-0000-4000-8000-000000000001".to_string(),
                "name-1b".to_string()
            ),
            (
                "00000000-0000-4000-8000-000000000002".to_string(),
                "name-1".to_string()
            ),
        ]
    );

    stop_app(app).await;
}

#[tokio::test]
async fn handle_event_rejects_facilities_with_names_of_other_entries_and_accepts_renames() {
    assert_conflicting_batches_are_rejected(
        EwdsEventType::Facility,
        |id, name| {
            json!(EwdsFacilityDto::from(FacilitySchema {
                facility_name: name.to_string(),
                ..facility(id, "owner-1")
            }))
        },
        |db| async move {
            let mut facilities = stored(db.facilities()).await;
            facilities.sort_by(|a, b| a.facility_id.cmp(&b.facility_id));
            facilities
                .into_iter()
                .map(|facility| (facility.facility_id, facility.facility_name))
                .collect()
        },
    )
    .await;
}

#[tokio::test]
async fn handle_event_rejects_communities_with_names_of_other_entries_and_accepts_renames() {
    assert_conflicting_batches_are_rejected(
        EwdsEventType::Community,
        |id, name| json!({"communityId": id, "communityName": name, "sites": []}),
        |db| async move {
            let mut communities = stored(db.communities()).await;
            communities.sort_by(|a, b| a.community_id.cmp(&b.community_id));
            communities
                .into_iter()
                .map(|community| (community.community_id, community.community_name))
                .collect()
        },
    )
    .await;
}

#[tokio::test]
async fn community_events_preserve_exact_ids_and_drop_invalid_batches() {
    let app = init_app().await;
    for id in [
        "ABCDEFAB-1234-1234-1234-ABCDEFABCDEF",
        "abcdefab-1234-1234-1234-abcdefabcdef",
        "0xabcdefab123412341234abcdefabcdef",
        "Community-MiXeD/LIC01",
        "community-mixed/lic01",
        "00000000-0000-0000-0000-000000000000",
    ] {
        handle_event(
            &app.db_wrapper,
            event(
                EwdsEventType::Community,
                "exact",
                json!([
                    {"communityId": id, "communityName": format!("Community {id}"), "sites": []}
                ]),
            ),
        )
        .await
        .unwrap();
    }
    let communities = app.db_wrapper.communities().get().await.unwrap();
    assert_eq!(communities.len(), 6);
    for community in &communities {
        assert_eq!(
            community.community_name,
            format!("Community {}", community.community_id)
        );
        let mappings = app
            .db_wrapper
            .ids()
            .filter(
                Some(primitives::utils::derive_onchain_id(
                    &community.community_id,
                )),
                None,
            )
            .await
            .unwrap();
        assert_eq!(mappings.len(), 1);
        assert_eq!(mappings[0].offchain_id, community.community_id);
    }
    for id in ["", " padded", "padded ", "\tcommunity", "community\n"] {
        let error = handle_event(&app.db_wrapper, event(EwdsEventType::Community, "invalid", json!([
        {"communityId": "22222222-2222-4222-8222-222222222222", "communityName": "Not stored", "sites": []},
        {"communityId": id, "communityName": "Invalid", "sites": []}
    ]))).await.unwrap_err();
        assert!(is_invalid_event(&error));
    }
    assert_eq!(
        app.db_wrapper.communities().get().await.unwrap(),
        communities
    );
    stop_app(app).await;
}

#[tokio::test]
async fn handle_event_saves_a_measurement_batch_across_facilities_and_slots() {
    let app = init_app().await;

    handle_event(
        &app.db_wrapper,
        event(
            EwdsEventType::Measurements,
            "measurements-event",
            json!([
                measurement_data("facility-1", TIMESLOT, 1.5),
                measurement_data("facility-1", TIMESLOT + 900, 2.0),
                measurement_data("facility-2", TIMESLOT, -0.5),
            ]),
        ),
    )
    .await
    .unwrap();

    let mut point_ids = app
        .db_wrapper
        .measurement_points()
        .filter_points(None, Some(MeasurementPointType::Measurement))
        .await
        .unwrap()
        .into_iter()
        .map(|point| point.measurement_id)
        .collect::<Vec<_>>();
    point_ids.sort();
    assert_eq!(
        point_ids,
        vec![
            "measurement:abcdefab-1234-1234-1234-abcdefabcdef:facility-1",
            "measurement:abcdefab-1234-1234-1234-abcdefabcdef:facility-2",
        ]
    );
    assert_eq!(
        stored_values(&app).await,
        vec![
            value("facility-1", TIMESLOT, 1.5),
            value("facility-1", TIMESLOT + 900, 2.0),
            value("facility-2", TIMESLOT, -0.5),
        ]
    );

    stop_app(app).await;
}

#[tokio::test]
async fn handle_event_stores_nothing_from_a_batch_with_an_invalid_measurement() {
    let app = init_app().await;
    for (field, invalid_value) in [
        ("timeSlot", json!(TIMESLOT + 900)),
        ("communityUuid", json!(" community-1")),
        ("communityUuid", json!("")),
        ("communityUuid", json!("community-1 ")),
    ] {
        let mut invalid = measurement_data("facility-1", TIMESLOT + 900, 2.0);
        invalid[field] = invalid_value;

        let error = handle_event(
            &app.db_wrapper,
            event(
                EwdsEventType::Measurements,
                "measurements-event",
                json!([measurement_data("facility-1", TIMESLOT, 1.5), invalid]),
            ),
        )
        .await
        .unwrap_err();

        assert!(format!("{error:#}").contains("index 1"), "{error:#}");
        // Invalid data is not retried by the event worker.
        assert!(is_invalid_event(&error));
        assert!(stored_values(&app).await.is_empty());
        assert!(app
            .db_wrapper
            .measurement_points()
            .filter_points(None, None)
            .await
            .unwrap()
            .is_empty());
    }

    stop_app(app).await;
}

#[tokio::test]
async fn handle_event_stores_nothing_from_a_batch_with_an_invalid_facility() {
    let app = init_app().await;

    let error = handle_event(
        &app.db_wrapper,
        event(
            EwdsEventType::Facility,
            "facility-event",
            json!([
                facility_json("facility-1", "owner-1"),
                {"facility_id": "facility-2"}
            ]),
        ),
    )
    .await
    .unwrap_err();

    assert!(format!("{error:#}").contains("index 1"), "{error:#}");
    assert!(is_invalid_event(&error));
    assert!(stored(app.db_wrapper.facilities()).await.is_empty());

    stop_app(app).await;
}

#[tokio::test]
async fn handle_event_updates_the_record_when_an_event_arrives_again() {
    let app = init_app().await;
    let db = &app.db_wrapper;

    for owner_id in ["owner-1", "owner-1", "owner-2"] {
        handle_event(
            db,
            event(
                EwdsEventType::Facility,
                "facility-event",
                json!([facility_json("facility-1", owner_id)]),
            ),
        )
        .await
        .unwrap();
    }
    for _ in 0..2 {
        handle_event(
            db,
            event(
                EwdsEventType::Measurements,
                "measurements-event",
                json!([measurement_data("facility-1", TIMESLOT, 1.5)]),
            ),
        )
        .await
        .unwrap();
    }

    assert_eq!(
        stored(db.facilities()).await,
        vec![facility("facility-1", "owner-2")]
    );
    assert_eq!(
        stored_values(&app).await,
        vec![value("facility-1", TIMESLOT, 1.5)]
    );

    stop_app(app).await;
}

#[tokio::test]
async fn handle_event_rejects_invalid_data_and_events_gsy_publishes() {
    let app = init_app().await;
    let db = &app.db_wrapper;

    assert!(handle_event(
        db,
        event(
            EwdsEventType::Facility,
            "facility-event",
            facility_json("facility-1", "owner-1"),
        ),
    )
    .await
    .is_err());
    assert!(handle_event(
        db,
        event(EwdsEventType::Measurements, "measurements-event", json!([]),),
    )
    .await
    .is_err());
    assert!(
        handle_event(db, event(EwdsEventType::Trade, "trade-event", json!([])),)
            .await
            .is_err()
    );
    assert!(stored(db.facilities()).await.is_empty());

    stop_app(app).await;
}

#[tokio::test]
async fn event_subscriber_skips_bad_messages_and_saves_the_next_one() {
    let app = init_app().await;
    let server = MockServer::start().await;
    // A site event on the facility topic must be skipped, not saved as a site.
    let wrong_topic_event = event(
        EwdsEventType::Site,
        "site-event",
        json!([{"site_id": "wrong-topic-site", "site_name": "wrong-topic-site", "site_description": "", "facilities": []}]),
    );
    let facility_event = event(
        EwdsEventType::Facility,
        "facility-event",
        json!([facility_json("facility-1", "owner-1")]),
    );
    Mock::given(method("GET"))
        .and(path("/api/v2/channels"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!([{
            "fqcn": "hslu.sub",
            "type": "sub",
            "conditions": {
                "dids": ["did:ethr:ewc:0x1111111111111111111111111111111111111111"],
                "topics": [
                    {"topicName": "facilityEvent", "owner": "test.owner"},
                    {"topicName": "siteEvent", "owner": "test.owner"},
                ],
            },
        }])))
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/api/v2/messages"))
        .and(query_param("fqcn", "hslu.sub"))
        .and(query_param("clientId", "gsyoffchainstoragehslusub"))
        .and(query_param_is_missing("topicName"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!([
            {"topicName": "facilityEvent", "payload": "not an event"},
            {"topicName": "facilityEvent", "payload": serde_json::to_string(&wrong_topic_event).unwrap()},
            {"topicName": "facilityEvent", "payload": serde_json::to_string(&facility_event).unwrap()},
        ])))
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/api/v2/messages"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!([])))
        .with_priority(10)
        .mount(&server)
        .await;

    // The inbox reads the channels from the gateway.
    let config = test_config(server.uri());
    let subscriber = tokio::spawn(start_ewds_inbox(
        app.db_wrapper.clone(),
        config.clone(),
        config.ewds_client(),
    ));
    let mut facilities = Vec::new();
    for _ in 0..100 {
        facilities = stored(app.db_wrapper.facilities()).await;
        if !facilities.is_empty() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    subscriber.abort();

    assert_eq!(facilities, vec![facility("facility-1", "owner-1")]);
    assert!(stored(app.db_wrapper.sites()).await.is_empty());

    stop_app(app).await;
}

#[tokio::test]
async fn a_pilot_channel_that_cannot_be_read_does_not_hold_up_the_others() {
    let app = init_app().await;
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/api/v2/messages"))
        .and(query_param("fqcn", "hslu.sub"))
        .respond_with(ResponseTemplate::new(500).set_body_string("broker unavailable"))
        .mount(&server)
        .await;
    let facility_event = event(
        EwdsEventType::Facility,
        "aem-event",
        json!([facility_json("aem-facility", "owner-1")]),
    );
    Mock::given(method("GET"))
        .and(path("/api/v2/messages"))
        .and(query_param("fqcn", "aem.sub"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!([{
            "topicName": "facilityEvent",
            "topicOwner": "test.owner",
            "payload": serde_json::to_string(&facility_event).unwrap(),
        }])))
        .up_to_n_times(1)
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/api/v2/messages"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!([])))
        .with_priority(10)
        .mount(&server)
        .await;

    let inbox = spawn_inbox(&app.db_wrapper, test_config(server.uri()));
    let mut facilities = Vec::new();
    for _ in 0..100 {
        facilities = stored(app.db_wrapper.facilities()).await;
        if !facilities.is_empty() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    inbox.abort();

    assert_eq!(facilities, vec![facility("aem-facility", "owner-1")]);
    let hslu_polls = server
        .received_requests()
        .await
        .unwrap()
        .iter()
        .filter(|request| {
            request
                .url
                .query_pairs()
                .any(|(key, value)| key == "fqcn" && value == "hslu.sub")
        })
        .count();
    assert!(hslu_polls >= 1, "hslu.sub was never polled");
    stop_app(app).await;
}

#[tokio::test]
async fn events_from_every_pilot_channel_are_stored() {
    let app = init_app().await;
    let server = MockServer::start().await;
    for (pilot, facility_id) in [("hslu", "hslu-facility"), ("aem", "aem-facility")] {
        let facility_event = event(
            EwdsEventType::Facility,
            &format!("{}-event", pilot),
            json!([facility_json(facility_id, "owner-1")]),
        );
        Mock::given(method("GET"))
            .and(path("/api/v2/messages"))
            .and(query_param("fqcn", format!("{}.sub", pilot)))
            .and(query_param(
                "clientId",
                format!("gsyoffchainstorage{}sub", pilot),
            ))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!([{
                "topicName": "facilityEvent",
                "topicOwner": "test.owner",
                "payload": serde_json::to_string(&facility_event).unwrap(),
            }])))
            .up_to_n_times(1)
            .mount(&server)
            .await;
    }
    Mock::given(method("GET"))
        .and(path("/api/v2/messages"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!([])))
        .with_priority(10)
        .mount(&server)
        .await;

    let inbox = spawn_inbox(&app.db_wrapper, test_config(server.uri()));
    let mut facilities = Vec::new();
    for _ in 0..100 {
        facilities = stored(app.db_wrapper.facilities()).await;
        if facilities.len() >= 2 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    inbox.abort();

    facilities.sort_by(|a, b| a.facility_id.cmp(&b.facility_id));
    assert_eq!(
        facilities,
        vec![
            facility("aem-facility", "owner-1"),
            facility("hslu-facility", "owner-1"),
        ]
    );
    stop_app(app).await;
}
