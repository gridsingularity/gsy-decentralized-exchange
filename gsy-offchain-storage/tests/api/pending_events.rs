use crate::ewds_handler::{mock_gateway, test_config};
use crate::helpers::{init_app, stop_app, ts, TestApp};
use ethers::{
    abi::{encode, Token},
    prelude::*,
};
use gsy_ethers_listener::{
    ChainEvent, DeliveryVerifiedFilter, GsyEventHandler, OrderCancelledFilter, OrderPlacedFilter,
    PenaltyRecordedFilter, TradeMatchedFilter,
};
use gsy_offchain_storage::evm_handler::OffchainStorageEvmHandler;
use gsy_offchain_storage::ewds_event_handler::EwdsEventPublisher;
use mongodb::bson::{doc, Document};
use primitives::ewds::dto::EwdsSendMessageDto;
use primitives::{
    db_api_schema::{orders::OrderStatus, trades::TradeStatus},
    utils::{bytes16_to_uuid_string, derive_onchain_id, hex_to_bytes16},
};
use wiremock::{matchers::method, Mock, ResponseTemplate};

const STREAM: &str = "test-chain-and-contracts";

fn hash(id: &str) -> [u8; 16] {
    hex_to_bytes16(&derive_onchain_id(id)).unwrap()
}

fn topic(id: [u8; 16]) -> H256 {
    let mut padded = [0; 32];
    padded[..16].copy_from_slice(&id);
    H256(padded)
}

fn event(number: u64, signature: H256, indexed: &[[u8; 16]], data: Vec<Token>) -> ChainEvent {
    ChainEvent {
        stream_id: STREAM.into(),
        block_timestamp: 900 + number,
        log: Log {
            topics: std::iter::once(signature)
                .chain(indexed.iter().copied().map(topic))
                .collect(),
            data: encode(&data).into(),
            block_hash: Some(H256::from_low_u64_be(number)),
            block_number: Some(number.into()),
            transaction_hash: Some(H256::from_low_u64_be(number)),
            transaction_index: Some(0.into()),
            log_index: Some(0.into()),
            ..Default::default()
        },
    }
}

fn uint(value: u64) -> Token {
    Token::Uint(value.into())
}
fn bytes(value: [u8; 16]) -> Token {
    Token::FixedBytes(value.to_vec())
}

fn placed(
    number: u64,
    id: u8,
    market: u8,
    owner: &str,
    partners: &[&str],
    bid: bool,
) -> ChainEvent {
    event(
        number,
        OrderPlacedFilter::signature(),
        &[crate::helpers::entity_bytes(id), hash(owner), crate::helpers::entity_bytes(market)],
        vec![
            uint(1000),
            uint(890),
            uint(10_000),
            uint(50_000),
            uint(0),
            uint(0),
            Token::Bool(bid),
            Token::Array(partners.iter().map(|id| bytes(hash(id))).collect()),
            uint(0),
        ],
    )
}

fn handler(app: &TestApp) -> OffchainStorageEvmHandler {
    OffchainStorageEvmHandler {
        db: app.db_wrapper.clone(),
        event_publisher: None,
    }
}

async fn register(app: &TestApp, id: &str) {
    app.db_wrapper.ids().get_or_create(id.into()).await.unwrap();
}

async fn pending(app: &TestApp) -> u64 {
    app.db_wrapper
        .collection::<Document>("evm_pending_events")
        .count_documents(doc! {})
        .await
        .unwrap()
}

#[tokio::test]
async fn restart_delivers_immutable_snapshots_in_order_without_reenqueuing_replayed_logs() {
    let app = init_app().await;
    let gateway = mock_gateway().await;
    let config = test_config(gateway.uri());
    let publisher = EwdsEventPublisher::new(app.db_wrapper.clone(), config);
    let first = OffchainStorageEvmHandler {
        event_publisher: Some(publisher.clone()),
        ..handler(&app)
    };
    let placement = placed(1, 1, 10, "owner", &[], true);
    first.start_block(STREAM, 1).await.unwrap();
    first.handle_event(placement.clone()).await.unwrap();
    first.finish_block(STREAM, 901).await.unwrap(); // Unresolved identity, no notification yet.
    assert!(!publisher.publish_next().await.unwrap());
    register(&app, "owner").await;
    first
        .handle_event(event(
            2,
            OrderCancelledFilter::signature(),
            &[crate::helpers::entity_bytes(1)],
            vec![],
        ))
        .await
        .unwrap();
    first.finish_block(STREAM, 902).await.unwrap();
    // Crash before the checkpoint: the replay must not replace the first snapshot with Cancelled.
    first.handle_event(placement.clone()).await.unwrap();
    first.finish_block(STREAM, 902).await.unwrap();
    first.checkpoint(STREAM, 3).await.unwrap();
    assert_eq!(first.start_block(STREAM, 99).await.unwrap(), 3);
    assert!(gateway.received_requests().await.unwrap().is_empty());

    gateway.reset().await;
    Mock::given(method("POST"))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_json(serde_json::json!({"recipients":{"sent":1,"failed":1,"total":2}})),
        )
        .mount(&gateway)
        .await;
    assert!(publisher.publish_next().await.is_err());
    let first_attempt = gateway.received_requests().await.unwrap()[0].body.clone();
    let healthy = mock_gateway().await;
    let restarted = EwdsEventPublisher::new(app.db_wrapper.clone(), test_config(healthy.uri()));
    assert!(restarted.publish_next().await.unwrap());
    assert!(restarted.publish_next().await.unwrap());
    first.handle_event(placement).await.unwrap(); // Even replay after delivery is a no-op.
    first.finish_block(STREAM, 902).await.unwrap();
    assert!(!restarted.publish_next().await.unwrap());
    let requests = healthy.received_requests().await.unwrap();
    assert_eq!(requests.len(), 2);
    assert_eq!(requests[0].body, first_attempt);
    for (request, status) in requests.iter().zip(["submitted", "cancelled"]) {
        let message: EwdsSendMessageDto = serde_json::from_slice(&request.body).unwrap();
        let event: serde_json::Value = serde_json::from_str(&message.payload).unwrap();
        assert_eq!(event["eventId"], message.transaction_id);
        assert_eq!(event["data"][0]["orderStatus"], status);
    }
    stop_app(app).await;
}

#[tokio::test]
async fn restart_recovers_expiry_when_no_submitted_orders_remain() {
    let app = init_app().await;
    register(&app, "owner").await;
    let quiet = handler(&app);
    quiet
        .handle_event(placed(1, 1, 10, "owner", &[], true))
        .await
        .unwrap();
    quiet.handle_event(placed(2, 2, 10, "owner", &[], false)).await.unwrap();
    quiet.finish_block(STREAM, 902).await.unwrap();
    let market = bytes16_to_uuid_string(crate::helpers::entity_bytes(10));
    app.db_wrapper
        .orders()
        .expire_market_orders(&market, ts(910), true)
        .await
        .unwrap();
    let batches = app.db_wrapper.orders().distinct("expiry_notification_batch", doc! {"market_id": &market}).await.unwrap();
    assert_eq!(batches.len(), 1);
    let gateway = mock_gateway().await;
    let publisher = EwdsEventPublisher::new(app.db_wrapper.clone(), test_config(gateway.uri()));
    let restarted = OffchainStorageEvmHandler {
        event_publisher: Some(publisher.clone()),
        ..handler(&app)
    };
    restarted.finish_block(STREAM, 920).await.unwrap();
    // Simulate a crash after only one of the two batch markers was removed.
    app.db_wrapper
        .orders()
        .update_one(
            doc! {"market_id": market},
            doc! {"$set":{"expiry_notification_batch": batches[0].as_str().unwrap()}},
        )
        .await
        .unwrap();
    restarted.finish_block(STREAM, 921).await.unwrap();
    assert!(publisher.publish_next().await.unwrap());
    assert!(!publisher.publish_next().await.unwrap());
    let message: EwdsSendMessageDto =
        serde_json::from_slice(&gateway.received_requests().await.unwrap()[0].body).unwrap();
    let event: serde_json::Value = serde_json::from_str(&message.payload).unwrap();
    let orders = event["data"].as_array().unwrap();
    assert_eq!(orders.len(), 2);
    for (order, id) in orders.iter().zip([1, 2]) {
        assert_eq!(order["orderStatus"], "expired");
        assert_eq!(order["orderId"], bytes16_to_uuid_string(crate::helpers::entity_bytes(id)));
    }
    assert_eq!(
        event["occurredAt"],
        primitives::utils::epoch_to_rfc3339(910)
    );
    stop_app(app).await;
}

#[tokio::test]
async fn catching_up_is_not_an_empty_order_book_or_trade_set() {
    let app = init_app().await;
    let listener = handler(&app);
    listener.set_catching_up(true).await.unwrap();
    assert!(app.db_wrapper.orders().get_all_orders().await.is_err());
    assert!(app.db_wrapper.trades().get_all_trades().await.is_err());
    listener.set_catching_up(false).await.unwrap();
    assert!(app
        .db_wrapper
        .orders()
        .get_all_orders()
        .await
        .unwrap()
        .is_empty());
    assert!(app
        .db_wrapper
        .trades()
        .get_all_trades()
        .await
        .unwrap()
        .is_empty());
    stop_app(app).await;
}

#[tokio::test]
async fn missing_actor_and_partner_survive_restart_without_blocking_unrelated_indexing() {
    let app = init_app().await;
    let first = handler(&app);
    assert_eq!(first.start_block(STREAM, 1).await.unwrap(), 1);
    register(&app, "other-owner").await;
    let placement = placed(1, 1, 10, "LIC01-owner", &["other-owner", "Partner-MiXeD"], true);
    first.handle_event(placement.clone()).await.unwrap();
    first
        .handle_event(event(
            2,
            OrderCancelledFilter::signature(),
            &[crate::helpers::entity_bytes(1)],
            vec![],
        ))
        .await
        .unwrap();
    first
        .handle_event(placed(3, 2, 20, "other-owner", &[], false))
        .await
        .unwrap();
    first.finish_block(STREAM, 903).await.unwrap();
    first.checkpoint(STREAM, 4).await.unwrap();
    assert_eq!(pending(&app).await, 2);
    assert!(app
        .db_wrapper
        .orders()
        .get_order_by_id(&bytes16_to_uuid_string(crate::helpers::entity_bytes(1)).into())
        .await
        .unwrap()
        .is_none());
    assert_eq!(
        app.db_wrapper
            .orders()
            .filter_orders(Some(bytes16_to_uuid_string(crate::helpers::entity_bytes(20))), None, None)
            .await
            .unwrap()
            .len(),
        1
    );
    assert!(app
        .db_wrapper
        .orders()
        .filter_orders(Some(bytes16_to_uuid_string(crate::helpers::entity_bytes(10))), None, None)
        .await
        .is_err());
    assert!(app.db_wrapper.trades().get_all_trades().await.is_err());
    let response = reqwest::get(format!("{}/orders", app.address))
        .await
        .unwrap();
    assert_eq!(response.status(), 500);
    let gateway = crate::ewds_handler::mock_gateway().await;
    let config = crate::ewds_handler::test_config(gateway.uri());
    gsy_offchain_storage::ewds_handler::handle_request(
        &app.db_wrapper,
        &config.ewds_client(),
        &config,
        primitives::ewds::dto::EwdsRequestEnvelope {
            request_id: "pending-book".into(),
            operation: primitives::ewds::EwdsOperation::OrdersQuery,
            payload: serde_json::json!({"marketId": bytes16_to_uuid_string(crate::helpers::entity_bytes(10))}),
        },
    )
    .await
    .unwrap();
    let requests = gateway.received_requests().await.unwrap();
    let sent: primitives::ewds::dto::EwdsSendMessageDto =
        serde_json::from_slice(&requests[0].body).unwrap();
    let reply: serde_json::Value = serde_json::from_str(&sent.payload).unwrap();
    assert_eq!(reply["requestId"], "pending-book");
    assert_eq!(reply["success"], false);
    assert_eq!(reply["error"]["code"], "STORAGE_UNAVAILABLE");
    let stored = app
        .db_wrapper
        .collection::<Document>("evm_pending_events")
        .find_one(doc! {"block_number": 1})
        .await
        .unwrap()
        .unwrap();
    let original: ChainEvent =
        mongodb::bson::from_bson(stored.get("event").unwrap().clone()).unwrap();
    assert_eq!(original.log, placement.log);
    assert_eq!(original.block_timestamp, 901);

    // A new handler resumes the checkpoint but also retries older durable events.
    let restarted = handler(&app);
    assert_eq!(restarted.start_block(STREAM, 100).await.unwrap(), 4);
    register(&app, "LIC01-owner").await;
    restarted.finish_block(STREAM, 904).await.unwrap();
    assert_eq!(pending(&app).await, 2); // The preferred partner is still unresolved.
    register(&app, "Partner-MiXeD").await;
    restarted.finish_block(STREAM, 905).await.unwrap();
    assert_eq!(pending(&app).await, 0);
    let order = app
        .db_wrapper
        .orders()
        .get_order_by_id(&bytes16_to_uuid_string(crate::helpers::entity_bytes(1)).into())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(order.created_by, "LIC01-owner");
    assert_eq!(
        order.requirements.unwrap().trading_partner_ids,
        ["other-owner", "Partner-MiXeD"]
    );
    assert_eq!(order.status, OrderStatus::Cancelled);
    assert_eq!(order.status_updated_at, Some(ts(902)));
    // Replaying placement must not reset cancellation or duplicate the record.
    restarted.handle_event(placement).await.unwrap();
    restarted.finish_block(STREAM, 906).await.unwrap();
    let orders = app.db_wrapper.orders().get_all_orders().await.unwrap();
    assert_eq!(orders.len(), 2);
    assert_eq!(
        orders
            .iter()
            .find(|o| o.created_by == "LIC01-owner")
            .unwrap()
            .status,
        OrderStatus::Cancelled
    );
    stop_app(app).await;
}

#[tokio::test]
async fn deferred_match_penalty_and_verification_keep_chain_order_and_timestamps() {
    let app = init_app().await;
    let handler = handler(&app);
    register(&app, "buyer").await;
    register(&app, "seller").await;
    for placement in [
        placed(1, 1, 10, "buyer", &["late-partner"], true),
        placed(2, 2, 10, "seller", &[], false),
    ] {
        handler.handle_event(placement).await.unwrap();
    }
    handler
        .handle_event(event(
            3,
            TradeMatchedFilter::signature(),
            &[crate::helpers::entity_bytes(3), crate::helpers::entity_bytes(1), crate::helpers::entity_bytes(2)],
            vec![
                bytes(hash("buyer")),
                bytes(hash("seller")),
                bytes(crate::helpers::entity_bytes(10)),
                uint(1000),
                bytes([0; 16]),
                bytes([0; 16]),
                uint(10_000),
                uint(50_000),
            ],
        ))
        .await
        .unwrap();
    handler
        .handle_event(event(
            4,
            PenaltyRecordedFilter::signature(),
            &[hash("seller"), crate::helpers::entity_bytes(10), crate::helpers::entity_bytes(3)],
            vec![uint(100)],
        ))
        .await
        .unwrap();
    handler
        .handle_event(event(
            5,
            DeliveryVerifiedFilter::signature(),
            &[crate::helpers::entity_bytes(3), crate::helpers::entity_bytes(1), crate::helpers::entity_bytes(2)],
            vec![],
        ))
        .await
        .unwrap();
    assert_eq!(pending(&app).await, 5);
    handler.finish_block(STREAM, 905).await.unwrap();
    assert_eq!(pending(&app).await, 5);
    assert_eq!(
        app.db_wrapper
            .trades()
            .count_documents(doc! {})
            .await
            .unwrap(),
        0
    );
    register(&app, "late-partner").await;
    handler.finish_block(STREAM, 2000).await.unwrap();
    assert_eq!(pending(&app).await, 0);
    let trade = app
        .db_wrapper
        .trades()
        .get_all_trades()
        .await
        .unwrap()
        .pop()
        .unwrap();
    assert_eq!(
        (trade.buyer.as_str(), trade.seller.as_str()),
        ("buyer", "seller")
    );
    assert_eq!(trade.status, TradeStatus::Penalized);
    assert_eq!(trade.creation_time, ts(903));
    assert_eq!(trade.status_updated_at, Some(ts(904)));
    for order in app.db_wrapper.orders().get_all_orders().await.unwrap() {
        assert_eq!(order.status, OrderStatus::Executed);
        assert_eq!(order.status_updated_at, Some(ts(905)));
    }
    stop_app(app).await;
}

#[tokio::test]
async fn persistence_errors_are_not_misclassified_as_missing_mappings() {
    let app = init_app().await;
    let handler = handler(&app);
    register(&app, "owner").await;
    handler.start_block(STREAM, 1).await.unwrap();
    app.db_wrapper
        .run_command(doc! {"collMod": "orders", "validator": {"$expr": false}})
        .await
        .unwrap();
    handler
        .handle_event(placed(1, 1, 10, "owner", &[], true))
        .await
        .unwrap();
    assert!(handler.finish_block(STREAM, 901).await.is_err());
    assert_eq!(pending(&app).await, 1);
    assert_eq!(handler.start_block(STREAM, 100).await.unwrap(), 1);
    app.db_wrapper
        .run_command(doc! {"collMod": "orders", "validator": {}})
        .await
        .unwrap();
    handler.finish_block(STREAM, 902).await.unwrap();
    assert_eq!(pending(&app).await, 0);
    assert_eq!(
        app.db_wrapper
            .orders()
            .get_all_orders()
            .await
            .unwrap()
            .len(),
        1
    );
    stop_app(app).await;
}

#[tokio::test]
async fn unresolved_market_mapping_defers_its_orders_and_expiry_only() {
    use gsy_ethers_listener::NewMarketCreatedFilter;
    let app = init_app().await;
    let handler = handler(&app);
    register(&app, "owner").await;
    handler
        .handle_event(event(
            1,
            NewMarketCreatedFilter::signature(),
            &[crate::helpers::entity_bytes(10), hash("Community-MiXeD")],
            vec![
                uint(800),
                uint(910),
                uint(1000),
                uint(1900),
                uint(0),
                uint(0),
                uint(901),
            ],
        ))
        .await
        .unwrap();
    handler
        .handle_event(placed(2, 1, 10, "owner", &[], true))
        .await
        .unwrap();
    handler.finish_block(STREAM, 920).await.unwrap();
    assert_eq!(pending(&app).await, 2);
    // UUID spelling cannot bypass the pending projection guard.
    assert!(app
        .db_wrapper
        .markets()
        .filter(
            Some(uuid::Uuid::from_bytes(crate::helpers::entity_bytes(10)).to_string()),
            None,
            None,
            None
        )
        .await
        .is_err());
    let response = reqwest::Client::new()
        .post(format!("{}/facilities/validate", app.address))
        .json(&serde_json::json!([{
            "facility_id": "facility",
            "market_id": uuid::Uuid::from_bytes(crate::helpers::entity_bytes(10)).to_string()
        }]))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 500); // Retry, not a definitive unknown_market rejection.
    assert!(app
        .db_wrapper
        .orders()
        .get_order_by_id(&bytes16_to_uuid_string(crate::helpers::entity_bytes(1)).into())
        .await
        .unwrap()
        .is_none());
    register(&app, "Community-MiXeD").await;
    handler.finish_block(STREAM, 921).await.unwrap();
    assert_eq!(pending(&app).await, 0);
    let market = app
        .db_wrapper
        .markets()
        .filter(None, None, None, None)
        .await
        .unwrap()
        .pop()
        .unwrap();
    assert_eq!(market.community_id, "Community-MiXeD");
    let order = app
        .db_wrapper
        .orders()
        .get_all_orders()
        .await
        .unwrap()
        .pop()
        .unwrap();
    assert_eq!(order.created_by, "owner");
    assert_eq!(order.status, OrderStatus::Expired);
    assert_eq!(order.status_updated_at, Some(ts(910)));
    stop_app(app).await;
}
