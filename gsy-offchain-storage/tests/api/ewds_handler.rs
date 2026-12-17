use chrono::{DateTime, Utc};
use crate::guarantees_of_origin::{
    seed_certifiable_trade, SELLER_FACILITY as GOO_SELLER_FACILITY, SLOT as GOO_SLOT,
    VERDICT_AT as GOO_VERDICT_AT,
};
use crate::helpers::{init_app, stop_app, ts};
use gsy_offchain_storage::ewds_handler::{
    handle_request, start_ewds_inbox, validate_trades_query_range, EwdsHandlerConfig,
    INVALID_TIME_RANGE, MAX_TRADES_QUERY_RANGE_SECS, OPERATION_TOPIC_MISMATCH,
    TIME_RANGE_TOO_LARGE,
};
use primitives::db_api_schema::grid_topology::{EnergyCommunitySchema, FacilitySchema};
use primitives::db_api_schema::market::{MarketSchema, MarketType, MatchingAlgorithm};
use primitives::db_api_schema::orders::{DbOrderSchema, OrderEnum, OrderStatus};
use primitives::db_api_schema::profiles::{
    FlowDirection, MeasurementPointSchema, MeasurementPointType, MeasurementSchema,
    TimeseriesSchema,
};
use primitives::db_api_schema::trades::{
    ClearingResultSchema, ClearingStatus, DbTradeSchema, TradeParameters, TradeStatus,
};
use primitives::ewds::dto::{EwdsMeasurementDto, EwdsRequestEnvelope, EwdsSendMessageDto};
use primitives::ewds::layout::EwdsChannelLayout;
use primitives::ewds::{EwdsEventTopicConfig, EwdsOperation, EwdsTopicConfig};
use primitives::offchain_storage::{OffchainStorageClient, OffchainStorageTransport};
use primitives::utils::{
    bytes16_to_uuid_string, epoch_to_rfc3339, rfc3339_to_datetime,
};
use serde_json::json;
use std::time::Duration;
use wiremock::matchers::{method, path, query_param, query_param_is_missing};
use wiremock::{Mock, MockServer, ResponseTemplate};
// --- Test helpers ---------------------------------------------------

pub(crate) fn test_config(gateway_url: String) -> EwdsHandlerConfig {
    EwdsHandlerConfig {
        enabled: true,
        gateway_url,
        event_topics: EwdsEventTopicConfig::default(),
        topic_owner: "test.owner".to_string(),
        topic_version: "1.0.0".to_string(),
        request_client_id: "gsyoffchainstorage".to_string(),
        topics: EwdsTopicConfig::from_env(),
        request_batch_size: 100,
        response_send_timeout_ms: 1_000,
        request_max_age_ms: 60_000,
    }
}

/// A partner's channels as the gateway lists them: `X.sub` with what the partner sends,
/// `X.pub` with what it receives.
fn partner_channels(
    partner: &str,
    sub_topics: &[&str],
    pub_topics: &[&str],
) -> [serde_json::Value; 2] {
    let channel = |channel_type: &str, topics: &[&str]| {
        let topics = topics
            .iter()
            .map(|topic| json!({"topicName": topic, "owner": "test.owner"}))
            .collect::<Vec<_>>();
        json!({
            "fqcn": format!("{}.{}", partner, channel_type),
            "type": channel_type,
            "conditions": {
                "dids": ["did:ethr:ewc:0x1111111111111111111111111111111111111111"],
                "topics": topics,
            },
        })
    };
    [channel("sub", sub_topics), channel("pub", pub_topics)]
}

/// GSY's own pair carries every request and response, TUM and R2M ask for orders, BLOOO for
/// trades, and HSLU and AEM send their topology.
pub(crate) fn test_layout() -> EwdsChannelLayout {
    let topics = EwdsTopicConfig::from_env();
    let all = EwdsOperation::ALL
        .iter()
        .flat_map(|operation| {
            let pair = topics.for_operation(*operation);
            [pair.request.clone(), pair.response.clone()]
        })
        .collect::<Vec<_>>();
    let all = all.iter().map(String::as_str).collect::<Vec<_>>();
    let topology = ["communityEvent", "facilityEvent", "siteEvent"];
    let channels = [
        partner_channels("gsy", &all, &all),
        partner_channels(
            "fos",
            &["measurementsQuery", "ordersQuery", "facilitiesQuery"],
            &[
                "measurementsQueryResponse",
                "ordersQueryResponse",
                "facilitiesQueryResponse",
                "tradesQueryResponse",
            ],
        ),
        partner_channels("r2m", &["ordersQuery"], &["ordersQueryResponse"]),
        partner_channels("blooo", &["tradesQuery"], &["tradesQueryResponse"]),
        partner_channels("hslu", &topology, &[]),
        partner_channels("aem", &topology, &[]),
    ];
    EwdsChannelLayout::new(
        serde_json::from_value(json!(channels.concat())).unwrap(),
        "test.owner",
    )
}

/// Runs the inbox of `config` on the channels of [`test_layout`].
pub(crate) fn spawn_inbox(
    db: &gsy_offchain_storage::db::DatabaseWrapper,
    config: EwdsHandlerConfig,
) -> tokio::task::JoinHandle<()> {
    let client = config.ewds_client().with_layout(test_layout());
    tokio::spawn(start_ewds_inbox(db.clone(), config, client))
}

fn envelope(
    operation: EwdsOperation,
    request_id: &str,
    payload: serde_json::Value,
) -> EwdsRequestEnvelope {
    EwdsRequestEnvelope {
        request_id: request_id.to_string(),
        operation,
        payload,
    }
}

pub(crate) async fn mock_gateway() -> MockServer {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/api/v2/messages"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "recipients": {"failed": 0, "sent": 1, "total": 1}
        })))
        .mount(&server)
        .await;
    server
}

/// Parse the single captured POST body into the response envelope.
async fn captured_envelope(server: &MockServer) -> serde_json::Value {
    let requests = server.received_requests().await.unwrap();
    assert_eq!(requests.len(), 1, "expected exactly one gateway POST");
    let send_dto: EwdsSendMessageDto = serde_json::from_slice(&requests[0].body).unwrap();
    serde_json::from_str(&send_dto.payload).unwrap()
}

/// Parse the single captured POST body into the response envelope's data array.
async fn captured_data(server: &MockServer) -> Vec<serde_json::Value> {
    let envelope = captured_envelope(server).await;
    assert_eq!(envelope["success"], json!(true));
    envelope["data"].as_array().unwrap().clone()
}

async fn assert_invalid_request(server: &MockServer, request_id: &str) {
    let response = captured_envelope(server).await;
    assert_eq!(response["requestId"], request_id);
    assert_eq!(response["success"], false);
    assert_eq!(response["data"], json!([]));
    assert_eq!(response["error"]["code"], "invalid_request");
}

#[tokio::test]
async fn invalid_request_does_not_discard_the_rest_of_a_polled_batch() {
    let app = init_app().await;
    let server = mock_gateway().await;
    let config = test_config(server.uri());
    let requests = [
        envelope(EwdsOperation::IdsQuery, "invalid", json!({})),
        envelope(
            EwdsOperation::IdsQuery,
            "valid",
            json!({"offchainId": "facility-a"}),
        ),
    ];
    Mock::given(method("GET"))
        .and(path("/api/v2/messages"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!([])))
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/api/v2/messages"))
        .and(query_param("fqcn", "gsy.sub"))
        .and(query_param_is_missing("topicName"))
        .respond_with(
            ResponseTemplate::new(200).set_body_json(
                requests
                    .iter()
                    .map(|request| {
                        request_message(
                            config.topics.for_operation(EwdsOperation::IdsQuery).request.as_str(),
                            request,
                        )
                    })
                    .collect::<Vec<_>>(),
            ),
        )
        .up_to_n_times(1)
        .with_priority(1)
        .mount(&server)
        .await;
    let worker = spawn_inbox(&app.db_wrapper, config);
    let responses = tokio::time::timeout(std::time::Duration::from_secs(5), async {
        loop {
            let responses: Vec<serde_json::Value> = server
                .received_requests()
                .await
                .unwrap()
                .iter()
                .filter(|request| request.method == "POST")
                .map(|request| {
                    let send: EwdsSendMessageDto = serde_json::from_slice(&request.body).unwrap();
                    serde_json::from_str(&send.payload).unwrap()
                })
                .collect();
            if responses.len() == 2 {
                break responses;
            }
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
    })
    .await;
    worker.abort();
    let _ = worker.await;
    let responses = responses.expect("both requests must receive a response");
    assert_eq!(responses[0]["requestId"], "invalid");
    assert_eq!(responses[0]["error"]["code"], "invalid_request");
    assert_eq!(responses[1]["requestId"], "valid");
    assert_eq!(responses[1]["success"], true);
    stop_app(app).await;
}

// --- OrdersQuery ----------------------------------------------------

#[tokio::test]
async fn orders_query_allows_an_open_ended_range() {
    let app = init_app().await;
    let server = mock_gateway().await;
    let config = test_config(server.uri());

    let env = envelope(
        EwdsOperation::OrdersQuery,
        "req-orders-1",
        json!({ "start_time": trades_time(0) }),
    );

    handle_request(
        &app.db_wrapper,
        &config.ewds_client(),
        &config,
        "gsy.pub",
        env,
    )
    .await
    .unwrap();

    assert!(captured_data(&server).await.is_empty());

    stop_app(app).await;
}

#[tokio::test]
async fn orders_and_trades_reject_malformed_time_filters() {
    let app = init_app().await;
    for operation in [EwdsOperation::OrdersQuery, EwdsOperation::TradesQuery] {
        for payload in [
            json!({ "startTime": 0 }),
            json!({ "endTime": 9_999_999_999u64 }),
            json!({ "start_time": "invalid" }),
            json!({ "end_time": "invalid" }),
        ] {
            let server = mock_gateway().await;
            let config = test_config(server.uri());
            let env = envelope(operation, "bad-time", payload);
            handle_request(
                &app.db_wrapper,
                &config.ewds_client(),
                &config,
                "gsy.pub",
                env,
            )
            .await
            .unwrap();
            assert_invalid_request(&server, "bad-time").await;
        }
    }

    stop_app(app).await;
}

// --- TradesQuery ----------------------------------------------------

const TRADES_BASE_TIME: u64 = 1_767_225_600;

fn trades_time(offset: u64) -> String {
    epoch_to_rfc3339(TRADES_BASE_TIME + offset)
}

fn make_trade(trade_uuid: &str, market_id: &str) -> DbTradeSchema {
    DbTradeSchema {
        trade_uuid: trade_uuid.to_string(),
        status: TradeStatus::Settled,
        seller: "seller-1".to_string(),
        buyer: "buyer-1".to_string(),
        market_id: market_id.to_string(),
        creation_time: ts(TRADES_BASE_TIME),
        offer_hash: format!("{trade_uuid}-offer"),
        bid_hash: format!("{trade_uuid}-bid"),
        residual_offer_id: None,
        residual_bid_id: None,
        parameters: TradeParameters {
            selected_energy_kWh: 1.0,
            energy_rate: 10.0,
        },
        status_updated_at: None,
    }
}

#[tokio::test]
async fn market_queries_accept_uuid_case_variants_over_http_and_ewds() {
    let app = init_app().await;
    let client = reqwest::Client::new();
    let market_id = bytes16_to_uuid_string(crate::helpers::entity_bytes(0xab));
    for id in [&market_id, &bytes16_to_uuid_string(crate::helpers::entity_bytes(0xcd))] {
        app.db_wrapper
            .orders()
            .insert_orders(vec![DbOrderSchema {
                order_id: format!("order-{id}"),
                status: OrderStatus::Submitted,
                status_updated_at: None,
                order_type: OrderEnum::Bid,
                created_by: "buyer".to_string(),
                energy_kWh: 1.0,
                energy_rate: 10.0,
                market_id: id.clone(),
                time_slot: ts(TRADES_BASE_TIME),
                creation_time: ts(TRADES_BASE_TIME),
                requirements: None,
                attributes: None,
            }])
            .await
            .unwrap();
        app.db_wrapper
            .trades()
            .insert_trades(vec![make_trade(&format!("trade-{id}"), id)])
            .await
            .unwrap();
        app.db_wrapper
            .clearing_results()
            .insert(ClearingResultSchema {
                market_id: id.clone(),
                clearing_status: ClearingStatus::Final,
                no_bid_reason: None,
                clearing_price: 10.0,
                total_supply: 1.0,
                total_demand: 1.0,
                traded_quantity: 1.0,
                num_trades: 1,
                tx_hash: "0xabc".to_string(),
                clearing_time: ts(TRADES_BASE_TIME),
            })
            .await
            .unwrap();
    }

    for (endpoint, operation) in [
        ("orders", EwdsOperation::OrdersQuery),
        ("trades", EwdsOperation::TradesQuery),
        ("clearing-results", EwdsOperation::ClearingResultsQuery),
    ] {
        let mut expected = None;
        for query_id in [
            market_id.clone(),
            market_id.to_uppercase(),
        ] {
            let response = client
                .get(format!("{}/{endpoint}", app.address))
                .query(&[("market_id", &query_id)])
                .send()
                .await
                .unwrap();
            assert_eq!(response.status(), reqwest::StatusCode::OK);
            let http_data: Vec<serde_json::Value> = response.json().await.unwrap();
            assert_eq!(http_data.len(), 1, "{endpoint}: {query_id}");
            assert_eq!(http_data[0]["marketId"], market_id);
            if let Some(ref expected) = expected {
                assert_eq!(&http_data, expected);
            }
            expected = Some(http_data.clone());

            let server = mock_gateway().await;
            let config = test_config(server.uri());
            handle_request(
                &app.db_wrapper,
                &config.ewds_client(),
                &config,
                "gsy.pub",
                envelope(operation, "market-format", json!({"marketId": query_id})),
            )
            .await
            .unwrap();
            assert_eq!(captured_data(&server).await, http_data);
        }
        for query_id in [
            "garbage",
            "0xabababababab4bab8bababababababab",
            "abababababab4bab8bababababababab",
            "abababab-abab-1bab-8bab-abababababab",
            "0x1234",
            "0x1111111111111111111111111111111111111111111111111111111111111111",
        ] {
            let response = client
                .get(format!("{}/{endpoint}", app.address))
                .query(&[("market_id", query_id)])
                .send()
                .await
                .unwrap();
            assert_eq!(response.status(), reqwest::StatusCode::BAD_REQUEST);
            let server = mock_gateway().await;
            let config = test_config(server.uri());
            handle_request(
                &app.db_wrapper,
                &config.ewds_client(),
                &config,
                "gsy.pub",
                envelope(operation, "invalid-market", json!({"marketId": query_id})),
            )
            .await
            .unwrap();
            let response = captured_envelope(&server).await;
            assert_eq!(response["requestId"], "invalid-market");
            assert_eq!(response["success"], false);
            assert_eq!(response["data"], json!([]));
            assert_eq!(response["error"]["code"], "invalid_request");
        }
    }
    stop_app(app).await;
}

#[tokio::test]
async fn each_read_query_answers_storage_failures() {
    let market_id = "11111111-1111-4111-8111-111111111111";
    for (operation, collection) in [
        (EwdsOperation::OrdersQuery, "orders"),
        (EwdsOperation::TradesQuery, "trades"),
        (EwdsOperation::ClearingResultsQuery, "clearing_results"),
        (EwdsOperation::MarketsQuery, "markets"),
        (EwdsOperation::MeasurementsQuery, "measurement_points"),
        (EwdsOperation::CommunitiesQuery, "communities"),
        (EwdsOperation::FacilitiesQuery, "facilities"),
        (EwdsOperation::IdsQuery, "id_mapping"),
        (EwdsOperation::GuaranteesOfOriginQuery, "trades"),
    ] {
        let app = init_app().await;
        // Selectable by the query, but missing fields required for deserialization.
        app.db_wrapper
            .collection::<mongodb::bson::Document>(collection)
            .insert_one(mongodb::bson::doc! {
                "market_id": market_id,
                "type": "Measurement",
                "status": "executed",
                "status_updated_at": mongodb::bson::DateTime::from_millis(
                    TRADES_BASE_TIME as i64 * 1000
                ),
                "offchain_id": "facility-a",
            })
            .await
            .unwrap();
        let payload = if operation == EwdsOperation::IdsQuery {
            json!({"offchainId": "facility-a"})
        } else if operation == EwdsOperation::GuaranteesOfOriginQuery {
            json!({"startTime": TRADES_BASE_TIME, "endTime": TRADES_BASE_TIME + 1})
        } else {
            json!({"marketId": market_id})
        };
        let server = mock_gateway().await;
        let config = test_config(server.uri());
        handle_request(
            &app.db_wrapper,
            &config.ewds_client(),
            &config,
            "gsy.pub",
            envelope(operation, "storage-error", payload),
        )
        .await
        .unwrap();
        let response = captured_envelope(&server).await;
        assert_eq!(response["requestId"], "storage-error");
        assert_eq!(response["success"], false, "{operation:?}");
        assert_eq!(response["data"], json!([]));
        assert_eq!(response["error"]["code"], "STORAGE_UNAVAILABLE");
        stop_app(app).await;
    }
}

#[tokio::test]
async fn malformed_trade_returns_http_and_ewds_errors_instead_of_partial_results() {
    let app = init_app().await;
    let market_id = "11111111-1111-4111-8111-111111111111";
    app.db_wrapper
        .trades()
        .insert_trades(vec![make_trade("valid", market_id)])
        .await
        .unwrap();
    app.db_wrapper
        .collection::<mongodb::bson::Document>("trades")
        .insert_one(mongodb::bson::doc! {"trade_uuid": "invalid", "market_id": market_id})
        .await
        .unwrap();

    let client = reqwest::Client::new();
    let response = client
        .get(format!("{}/trades", app.address))
        .query(&[("market_id", market_id)])
        .send()
        .await
        .unwrap();
    assert_eq!(
        response.status(),
        reqwest::StatusCode::INTERNAL_SERVER_ERROR
    );
    assert!(app.db_wrapper.trades().get_all_trades().await.is_err());

    let server = mock_gateway().await;
    let config = test_config(server.uri());
    handle_request(
        &app.db_wrapper,
        &config.ewds_client(),
        &config,
        "gsy.pub",
        envelope(
            EwdsOperation::TradesQuery,
            "malformed-trade",
            json!({"marketId": market_id}),
        ),
    )
    .await
    .unwrap();
    let response = captured_envelope(&server).await;
    assert_eq!(response["requestId"], "malformed-trade");
    assert_eq!(response["success"], false);
    assert_eq!(response["data"], json!([]));
    assert_eq!(response["error"]["code"], "STORAGE_UNAVAILABLE");
    stop_app(app).await;
}

fn make_delivery_market(market_id: &str, delivery_offset: u64) -> MarketSchema {
    let delivery_start_time = TRADES_BASE_TIME + delivery_offset;
    MarketSchema {
        market_id: market_id.to_string(),
        community_id: COMMUNITY_1.to_string(),
        opening_time: ts(delivery_start_time - 900),
        closing_time: ts(delivery_start_time),
        delivery_start_time: ts(delivery_start_time),
        delivery_end_time: ts(delivery_start_time + 900),
        market_type: MarketType::Spot,
        matching_algorithm: MatchingAlgorithm::PayAsBid,
        created_at: ts(delivery_start_time - 900),
    }
}

/// Run a trades.query with the given payload against a DB holding one trade
/// in a market delivering at the start of the day and one in a market
/// delivering on the next day, returning the response.
async fn run_trades_query(request_id: &str, payload: serde_json::Value) -> serde_json::Value {
    let app = init_app().await;
    let server = mock_gateway().await;
    let config = test_config(server.uri());

    for market in [
        make_delivery_market("00000000-0000-4000-8000-000000000001", 0),
        make_delivery_market(
            "00000000-0000-4000-8000-000000000002",
            MAX_TRADES_QUERY_RANGE_SECS,
        ),
    ] {
        app.db_wrapper.markets().upsert(market).await.unwrap();
    }
    app.db_wrapper
        .trades()
        .insert_trades(vec![
            make_trade("trade-day-start", "00000000-0000-4000-8000-000000000001"),
            make_trade("trade-next-day", "00000000-0000-4000-8000-000000000002"),
        ])
        .await
        .unwrap();

    let env = envelope(EwdsOperation::TradesQuery, request_id, payload);
    handle_request(
        &app.db_wrapper,
        &config.ewds_client(),
        &config,
        "gsy.pub",
        env,
    )
    .await
    .unwrap();
    let response = captured_envelope(&server).await;

    stop_app(app).await;
    response
}

fn assert_trades_query_rejected(response: &serde_json::Value, request_id: &str, code: &str) {
    assert_eq!(response["requestId"], json!(request_id));
    assert_eq!(response["success"], json!(false));
    assert_eq!(response["data"], json!([]));
    assert_eq!(response["error"]["code"], json!(code));
    assert!(response["error"]["message"]
        .as_str()
        .unwrap()
        .contains("trades.query"));
}

#[tokio::test]
async fn trades_query_success() {
    // Exactly one day is the largest allowed range; endTime is exclusive.
    let response = run_trades_query(
        "req-trades-1",
        json!({ "startTime": trades_time(0), "endTime": trades_time(MAX_TRADES_QUERY_RANGE_SECS) }),
    )
    .await;

    assert_eq!(response["success"], json!(true));
    let ids: Vec<&str> = response["data"]
        .as_array()
        .unwrap()
        .iter()
        .map(|trade| trade["tradeId"].as_str().unwrap())
        .collect();
    assert_eq!(ids, vec!["trade-day-start"]);
}

#[tokio::test]
async fn trades_query_range_over_one_day_publishes_error() {
    let response = run_trades_query(
        "req-trades-too-large",
        json!({ "startTime": trades_time(0), "endTime": trades_time(MAX_TRADES_QUERY_RANGE_SECS + 1) }),
    )
    .await;

    assert_trades_query_rejected(&response, "req-trades-too-large", TIME_RANGE_TOO_LARGE);
}

#[tokio::test]
async fn trades_query_missing_start_time_publishes_error() {
    let response = run_trades_query(
        "req-trades-no-start",
        json!({ "endTime": trades_time(3_600) }),
    )
    .await;

    assert_trades_query_rejected(&response, "req-trades-no-start", INVALID_TIME_RANGE);
}

#[tokio::test]
async fn trades_query_inverted_range_publishes_error() {
    let response = run_trades_query(
        "req-trades-inverted",
        json!({ "startTime": trades_time(3_600), "endTime": trades_time(0) }),
    )
    .await;

    assert_trades_query_rejected(&response, "req-trades-inverted", INVALID_TIME_RANGE);
}

#[test]
fn validate_trades_query_range_boundaries() {
    let day = MAX_TRADES_QUERY_RANGE_SECS;
    assert_eq!(
        validate_trades_query_range(None, Some(ts(0)), Some(ts(0))).unwrap(),
        Some(ts(0)..ts(0))
    );
    assert_eq!(
        validate_trades_query_range(None, Some(ts(10)), Some(ts(10 + day - 1))).unwrap(),
        Some(ts(10)..ts(10 + day - 1))
    );
    assert_eq!(
        validate_trades_query_range(None, Some(ts(10)), Some(ts(10 + day))).unwrap(),
        Some(ts(10)..ts(10 + day))
    );

    let too_large =
        validate_trades_query_range(None, Some(ts(10)), Some(ts(10 + day + 1))).unwrap_err();
    assert_eq!(too_large.code, TIME_RANGE_TOO_LARGE);
    assert!(too_large.message.contains("86401s"));

    for (start, end) in [
        (Some(ts(11)), Some(ts(10))),
        (None, Some(ts(10))),
        (Some(ts(10)), None),
        (None, None),
    ] {
        let error = validate_trades_query_range(None, start, end).unwrap_err();
        assert_eq!(
            error.code, INVALID_TIME_RANGE,
            "start={:?} end={:?}",
            start, end
        );
    }
}

#[test]
fn validate_trades_query_range_needs_no_range_for_a_market() {
    let market_id = Some("aaaaaaaa-aaaa-4aaa-8aaa-aaaaaaaaaaaa");
    assert_eq!(
        validate_trades_query_range(market_id, None, None).unwrap(),
        None
    );
    // A range sent with a market is still checked.
    assert_eq!(
        validate_trades_query_range(market_id, Some(ts(10)), Some(ts(20))).unwrap(),
        Some(ts(10)..ts(20))
    );
    for (start, end) in [
        (Some(ts(11)), Some(ts(10))),
        (None, Some(ts(10))),
        (Some(ts(10)), None),
    ] {
        let error = validate_trades_query_range(market_id, start, end).unwrap_err();
        assert_eq!(
            error.code, INVALID_TIME_RANGE,
            "start={:?} end={:?}",
            start, end
        );
    }
}

#[tokio::test]
async fn trades_query_filters_by_market_id() {
    let app = init_app().await;

    for market_id in [
        "aaaaaaaa-aaaa-4aaa-8aaa-aaaaaaaaaaaa",
        "bbbbbbbb-bbbb-4bbb-8bbb-bbbbbbbbbbbb",
    ] {
        app.db_wrapper
            .markets()
            .upsert(make_delivery_market(market_id, 0))
            .await
            .unwrap();
    }
    app.db_wrapper
        .trades()
        .insert_trades(vec![
            make_trade("TRADE-EWDS-A", "aaaaaaaa-aaaa-4aaa-8aaa-aaaaaaaaaaaa"),
            make_trade("TRADE-EWDS-B", "bbbbbbbb-bbbb-4bbb-8bbb-bbbbbbbbbbbb"),
        ])
        .await
        .unwrap();

    // The time range is optional when a market is given.
    for payload in [
        json!({
            "marketId": "aaaaaaaa-aaaa-4aaa-8aaa-aaaaaaaaaaaa",
            "startTime": trades_time(0),
            "endTime": trades_time(3_600),
        }),
        json!({ "marketId": "aaaaaaaa-aaaa-4aaa-8aaa-aaaaaaaaaaaa" }),
        json!({ "market_id": "AAAAAAAA-AAAA-4AAA-8AAA-AAAAAAAAAAAA" }),
    ] {
        let server = mock_gateway().await;
        let config = test_config(server.uri());
        let env = envelope(
            EwdsOperation::TradesQuery,
            "req-trades-market",
            payload.clone(),
        );

        handle_request(
            &app.db_wrapper,
            &config.ewds_client(),
            &config,
            "gsy.pub",
            env,
        )
        .await
        .unwrap();
        let data = captured_data(&server).await;
        assert_eq!(data.len(), 1, "{payload}");
        assert_eq!(data[0]["tradeId"], json!("TRADE-EWDS-A"), "{payload}");
    }

    stop_app(app).await;
}

// --- MeasurementsQuery ----------------------------------------------

#[tokio::test]
async fn measurements_query_success() {
    let app = init_app().await;
    let server = mock_gateway().await;
    let config = test_config(server.uri());

    let env = envelope(
        EwdsOperation::MeasurementsQuery,
        "req-meas-1",
        json!({ "startTime": "1970-01-01T00:00:00Z", "endTime": "2286-11-20T17:46:39Z", "areaUuid": "facility-1" }),
    );

    handle_request(
        &app.db_wrapper,
        &config.ewds_client(),
        &config,
        "gsy.pub",
        env,
    )
    .await
    .unwrap();
    let _data = captured_data(&server).await;

    stop_app(app).await;
}

#[tokio::test]
async fn measurement_queries_preserve_signed_energy_over_http_and_ewds() {
    let app = init_app().await;
    let server = mock_gateway().await;
    let cases = [
        ("active_energy", FlowDirection::Import, 1.5, 1.5),
        ("active_energy", FlowDirection::Export, 1.5, -1.5),
        ("active_energy", FlowDirection::Export, -1.5, -1.5),
        ("active_energy", FlowDirection::Import, -1.5, -1.5),
        ("energy_measured", FlowDirection::Import, 1.5, 1.5),
        ("energy_measured", FlowDirection::Export, -1.5, -1.5),
        // A compatibility point's direction may have changed since this slot.
        ("energy_measured", FlowDirection::Export, 1.5, 1.5),
        ("energy_measured", FlowDirection::Import, -1.5, -1.5),
    ];
    for (index, (property, direction, value, _)) in cases.iter().enumerate() {
        let id = format!("meter-{index}");
        app.db_wrapper
            .measurement_points()
            .insert_points(vec![MeasurementPointSchema {
                point_type: MeasurementPointType::Measurement,
                measurement_id: id.clone(),
                property_measured: (*property).into(),
                unit: "kWh".into(),
                direction: direction.clone(),
                energy_accumulated: false,
                time_resolution: "PT15M".into(),
                phase: 0,
                asset_name: id.clone(),
                datasource_name: Some("community".into()),
            }])
            .await
            .unwrap();
        app.db_wrapper
            .timeseries()
            .insert_values(vec![TimeseriesSchema {
                measurement_point: id,
                timestamp: ts(TRADES_BASE_TIME),
                value: *value,
            }])
            .await
            .unwrap();
    }
    let http = OffchainStorageClient::new(
        OffchainStorageTransport::Http,
        &app.address,
        "TEST_CLIENT_ID",
        "test",
    )
    .fetch_measurements(ts(TRADES_BASE_TIME), ts(TRADES_BASE_TIME + 900))
    .await
    .unwrap();
    let config = test_config(server.uri());
    handle_request(
        &app.db_wrapper,
        &config.ewds_client(),
        &config,
        "gsy.pub",
        envelope(
            EwdsOperation::MeasurementsQuery,
            "signed-measurements",
            json!({
                "startTime": trades_time(0), "endTime": trades_time(900)
            }),
        ),
    )
    .await
    .unwrap();
    let ewds = captured_data(&server)
        .await
        .into_iter()
        .map(|value| {
            MeasurementSchema::try_from(
                serde_json::from_value::<EwdsMeasurementDto>(value).unwrap(),
            )
            .unwrap()
        })
        .collect::<Vec<_>>();
    for measurements in [http, ewds] {
        assert_eq!(measurements.len(), cases.len());
        for (index, (_, _, _, expected)) in cases.iter().enumerate() {
            let measurement = measurements
                .iter()
                .find(|m| m.facility_id == format!("meter-{index}"))
                .unwrap();
            assert_eq!(measurement.energy_kwh, *expected);
            assert_eq!(measurement.time_slot, ts(TRADES_BASE_TIME));
        }
    }
    stop_app(app).await;
}

#[tokio::test]
async fn measurements_query_bad_payload_errors() {
    let app = init_app().await;
    let server = mock_gateway().await;
    let config = test_config(server.uri());

    let env = envelope(
        EwdsOperation::MeasurementsQuery,
        "req-meas-bad",
        json!({ "startTime": 0 }),
    );

    handle_request(
        &app.db_wrapper,
        &config.ewds_client(),
        &config,
        "gsy.pub",
        env,
    )
    .await
    .unwrap();
    assert_invalid_request(&server, "req-meas-bad").await;

    stop_app(app).await;
}

// --- ClearingResultsQuery -------------------------------------------

#[tokio::test]
async fn clearing_results_query_success() {
    let app = init_app().await;
    let server = mock_gateway().await;
    let config = test_config(server.uri());

    let env = envelope(
        EwdsOperation::ClearingResultsQuery,
        "req-clearing-1",
        json!({ "marketId": "11111111-1111-4111-8111-111111111111" }),
    );

    handle_request(
        &app.db_wrapper,
        &config.ewds_client(),
        &config,
        "gsy.pub",
        env,
    )
    .await
    .unwrap();
    let _data = captured_data(&server).await;

    stop_app(app).await;
}

#[tokio::test]
async fn clearing_results_query_bad_payload_errors() {
    let app = init_app().await;
    let server = mock_gateway().await;
    let config = test_config(server.uri());

    // market_id is required -> missing field errors
    let env = envelope(
        EwdsOperation::ClearingResultsQuery,
        "req-clearing-bad",
        json!({}),
    );

    handle_request(
        &app.db_wrapper,
        &config.ewds_client(),
        &config,
        "gsy.pub",
        env,
    )
    .await
    .unwrap();
    let response = captured_envelope(&server).await;
    assert_eq!(response["success"], false);
    assert_eq!(response["error"]["code"], "invalid_request");

    stop_app(app).await;
}

/// A market as stored from `NewMarketCreated`: `0x…` ID and dates, delivering on
/// 2026-03-28 at 10:00 UTC.
const COMMUNITY_1: &str = "3f2504e0-4f89-41d3-9a0c-0305e82c3301";
const COMMUNITY_2: &str = "9b2c1f7a-5d3e-4c8b-a6f1-2e7d0c4b8a91";

fn make_market(id_byte: u8, community_id: &str, opening_time: &str) -> MarketSchema {
    let epoch = |time: &str| rfc3339_to_datetime(time).unwrap();
    MarketSchema {
        market_id: bytes16_to_uuid_string(crate::helpers::entity_bytes(id_byte)),
        community_id: community_id.to_string(),
        opening_time: epoch(opening_time),
        closing_time: epoch("2026-03-28T09:45:00Z"),
        delivery_start_time: epoch("2026-03-28T10:00:00Z"),
        delivery_end_time: epoch("2026-03-28T10:15:00Z"),
        market_type: MarketType::Spot,
        matching_algorithm: MatchingAlgorithm::PayAsBid,
        created_at: epoch(opening_time),
    }
}

/// Stores the markets and returns the data of a markets.query with the payload.
async fn run_markets_query(
    markets: Vec<MarketSchema>,
    payload: serde_json::Value,
) -> Vec<serde_json::Value> {
    let app = init_app().await;
    let server = mock_gateway().await;
    let config = test_config(server.uri());
    for market in markets {
        app.db_wrapper.markets().upsert(market).await.unwrap();
    }

    let env = envelope(EwdsOperation::MarketsQuery, "req-markets", payload);
    handle_request(
        &app.db_wrapper,
        &config.ewds_client(),
        &config,
        "gsy.pub",
        env,
    )
    .await
    .unwrap();
    let data = captured_data(&server).await;

    stop_app(app).await;
    data
}

#[tokio::test]
async fn markets_query_filters_by_community_and_serialises_camel_case() {
    let data = run_markets_query(
        vec![
            make_market(0x01, COMMUNITY_1, "2026-03-27T18:00:00Z"),
            make_market(0x02, COMMUNITY_2, "2026-03-27T19:00:00Z"),
        ],
        json!({ "communityId": COMMUNITY_1 }),
    )
    .await;

    assert_eq!(data.len(), 1);
    assert_eq!(
        data[0],
        json!({
            "marketId": bytes16_to_uuid_string(crate::helpers::entity_bytes(0x01)),
            "communityId": COMMUNITY_1,
            "openingTime": "2026-03-27T18:00:00+00:00",
            "closingTime": "2026-03-28T09:45:00+00:00",
            "deliveryStartTime": "2026-03-28T10:00:00+00:00",
            "deliveryEndTime": "2026-03-28T10:15:00+00:00",
            "marketType": "spot",
            "matchingAlgorithm": "pay_as_bid",
            "createdAt": "2026-03-27T18:00:00+00:00",
        })
    );
}

#[tokio::test]
async fn markets_query_filters_by_opening_time_window() {
    let data = run_markets_query(
        vec![
            make_market(0x01, COMMUNITY_1, "2026-03-27T18:00:00Z"),
            make_market(0x02, COMMUNITY_1, "2026-03-27T22:00:00Z"),
        ],
        json!({ "startTime": "2026-03-27T20:00:00Z", "endTime": "2026-03-27T23:00:00Z" }),
    )
    .await;

    assert_eq!(data.len(), 1);
    assert_eq!(
        data[0]["marketId"],
        json!(bytes16_to_uuid_string(crate::helpers::entity_bytes(0x02)))
    );
}

#[tokio::test]
async fn markets_query_filters_by_market_uuid_in_either_case() {
    for market_id in [
        bytes16_to_uuid_string(crate::helpers::entity_bytes(0xab)).to_uppercase(),
        bytes16_to_uuid_string(crate::helpers::entity_bytes(0xab)),
    ] {
        let data = run_markets_query(
            vec![
                make_market(0x01, COMMUNITY_1, "2026-03-27T18:00:00Z"),
                make_market(0xab, COMMUNITY_1, "2026-03-27T19:00:00Z"),
            ],
            json!({ "marketId": market_id }),
        )
        .await;

        assert_eq!(data.len(), 1, "{market_id}");
        assert_eq!(
            data[0]["marketId"],
            json!(bytes16_to_uuid_string(crate::helpers::entity_bytes(0xab)))
        );
    }
}

#[tokio::test]
async fn markets_query_filters_by_exact_opaque_community_id() {
    let communities = [
        COMMUNITY_1,
        "3F2504E0-4F89-41D3-9A0C-0305E82C3301",
        "3f2504e0-4f89-41d3-8a0c-0305e82c3301",
        "Community-MiXeD/LIC01",
        "community-mixed/lic01",
        "00000000-0000-0000-0000-000000000000",
    ];
    for query_id in communities {
        let data = run_markets_query(
            communities
                .iter()
                .enumerate()
                .map(|(index, id)| make_market(index as u8 + 1, id, "2026-03-27T18:00:00Z"))
                .collect(),
            json!({ "communityId": query_id }),
        )
        .await;

        assert_eq!(data.len(), 1, "{query_id}");
        assert_eq!(data[0]["communityId"], json!(query_id));
    }
}

#[tokio::test]
async fn markets_query_rejects_a_padded_community_id() {
    let app = init_app().await;
    let server = mock_gateway().await;
    let config = test_config(server.uri());

    let env = envelope(
        EwdsOperation::MarketsQuery,
        "req-markets-bad",
        json!({ "communityId": " community1 " }),
    );

    handle_request(
        &app.db_wrapper,
        &config.ewds_client(),
        &config,
        "gsy.pub",
        env,
    )
    .await
    .unwrap();
    assert_invalid_request(&server, "req-markets-bad").await;

    stop_app(app).await;
}

#[tokio::test]
async fn markets_query_without_filters_returns_all() {
    let data = run_markets_query(
        vec![
            make_market(0x01, COMMUNITY_1, "2026-03-27T18:00:00Z"),
            make_market(0x02, COMMUNITY_2, "2026-03-27T19:00:00Z"),
        ],
        json!({}),
    )
    .await;

    assert_eq!(data.len(), 2);
}

#[tokio::test]
async fn markets_query_bad_payload_errors() {
    for (_name, payload) in [
        // market_id is a string field -> a number errors
        ("number market id", json!({ "marketId": 5 })),
        ("invalid market id", json!({ "marketId": "market-1" })),
        (
            "nil market id",
            json!({ "marketId": "00000000-0000-0000-0000-000000000000" }),
        ),
        ("empty community id", json!({ "communityId": "" })),
        (
            "epoch start time",
            json!({ "startTime": "00000000001774605600" }),
        ),
    ] {
        let app = init_app().await;
        let server = mock_gateway().await;
        let config = test_config(server.uri());

        let env = envelope(EwdsOperation::MarketsQuery, "req-markets-bad", payload);

        handle_request(
            &app.db_wrapper,
            &config.ewds_client(),
            &config,
            "gsy.pub",
            env,
        )
        .await
        .unwrap();
        assert_invalid_request(&server, "req-markets-bad").await;

        stop_app(app).await;
    }
}

// --- FacilitiesQuery ------------------------------------------------

fn make_facility(facility_id: &str, facility_name: &str) -> FacilitySchema {
    FacilitySchema {
        facility_id: facility_id.to_string(),
        facility_name: facility_name.to_string(),
        site_id: "site-1".to_string(),
        owner_id: "owner-1".to_string(),
        valid_from: DateTime::UNIX_EPOCH,
        valid_until: None,
    }
}

#[tokio::test]
async fn facilities_query_returns_all() {
    let app = init_app().await;
    let server = mock_gateway().await;
    let config = test_config(server.uri());

    let facilities = app.db_wrapper.facilities();
    facilities
        .insert_one(make_facility("f1", "facility-1"))
        .await
        .unwrap();
    facilities
        .insert_one(make_facility("f2", "facility-2"))
        .await
        .unwrap();

    let env = envelope(
        EwdsOperation::FacilitiesQuery,
        "req-facilities-1",
        json!({}),
    );

    handle_request(
        &app.db_wrapper,
        &config.ewds_client(),
        &config,
        "gsy.pub",
        env,
    )
    .await
    .unwrap();

    let data = captured_data(&server).await;
    assert_eq!(data.len(), 2);

    let ids: Vec<&str> = data
        .iter()
        .map(|f| f["facility_id"].as_str().unwrap())
        .collect();
    assert!(ids.contains(&"f1"));
    assert!(ids.contains(&"f2"));

    stop_app(app).await;
}

#[tokio::test]
async fn facilities_query_empty_returns_empty() {
    let app = init_app().await;
    let server = mock_gateway().await;
    let config = test_config(server.uri());

    let env = envelope(
        EwdsOperation::FacilitiesQuery,
        "req-facilities-empty",
        json!({}),
    );

    handle_request(
        &app.db_wrapper,
        &config.ewds_client(),
        &config,
        "gsy.pub",
        env,
    )
    .await
    .unwrap();

    let data = captured_data(&server).await;
    assert!(data.is_empty());

    stop_app(app).await;
}

#[tokio::test]
async fn facilities_query_returns_only_the_latest_entries() {
    let app = init_app().await;
    let server = mock_gateway().await;
    let config = test_config(server.uri());

    let facilities = app.db_wrapper.facilities();
    facilities
        .store(vec![
            make_facility("f1", "facility-1"),
            make_facility("f2", "facility-2"),
        ])
        .await
        .unwrap();
    // f1 gets another owner, f2 is deleted.
    let mut changed = make_facility("f1", "facility-1");
    changed.owner_id = "owner-2".to_string();
    let mut gone = make_facility("f2", "facility-2");
    gone.valid_until = Some(Utc::now());
    facilities.store(vec![changed, gone]).await.unwrap();

    let env = envelope(
        EwdsOperation::FacilitiesQuery,
        "req-facilities-latest",
        json!({}),
    );
    handle_request(
        &app.db_wrapper,
        &config.ewds_client(),
        &config,
        "gsy.pub",
        env,
    )
    .await
    .unwrap();

    let data = captured_data(&server).await;
    assert_eq!(data.len(), 1, "{data:?}");
    assert_eq!(data[0]["facility_id"], "f1");
    assert_eq!(data[0]["owner_id"], "owner-2");

    stop_app(app).await;
}

// --- CommunitiesQuery -----------------------------------------------

fn make_community(community_id: &str, community_name: &str) -> EnergyCommunitySchema {
    EnergyCommunitySchema {
        community_id: community_id.to_string(),
        community_name: community_name.to_string(),
        sites: vec!["site-1".to_string()],
        valid_from: DateTime::UNIX_EPOCH,
        valid_until: None,
    }
}

#[tokio::test]
async fn communities_query_returns_only_the_latest_entries() {
    let app = init_app().await;
    let server = mock_gateway().await;
    let config = test_config(server.uri());
    let first = "70070070-0000-4000-8000-000000000001";
    let second = "70070070-0000-4000-8000-000000000002";

    let communities = app.db_wrapper.communities();
    communities
        .store(vec![
            make_community(first, "Community 1"),
            make_community(second, "Community 2"),
        ])
        .await
        .unwrap();
    // The first is renamed, the second is deleted.
    let mut gone = make_community(second, "Community 2");
    gone.valid_until = Some(Utc::now());
    communities
        .store(vec![make_community(first, "Community 1 renamed"), gone])
        .await
        .unwrap();

    let env = envelope(
        EwdsOperation::CommunitiesQuery,
        "req-communities-latest",
        json!({}),
    );
    handle_request(
        &app.db_wrapper,
        &config.ewds_client(),
        &config,
        "gsy.pub",
        env,
    )
    .await
    .unwrap();

    let data = captured_data(&server).await;
    assert_eq!(data.len(), 1, "{data:?}");
    assert_eq!(data[0]["communityId"], first);
    assert_eq!(data[0]["communityName"], "Community 1 renamed");

    stop_app(app).await;
}

// --- GuaranteesOfOriginQuery ----------------------------------------

/// Parse the single captured POST body into the full response envelope, asserting the GoO response topic.
async fn captured_goo_envelope(server: &MockServer) -> serde_json::Value {
    let requests = server.received_requests().await.unwrap();
    assert_eq!(requests.len(), 1, "expected exactly one gateway POST");
    let send_dto: EwdsSendMessageDto = serde_json::from_slice(&requests[0].body).unwrap();
    assert_eq!(send_dto.topic_name, "guaranteesOfOriginQueryResponse");
    serde_json::from_str(&send_dto.payload).unwrap()
}

#[tokio::test]
async fn guarantees_of_origin_query_success() {
    let app = init_app().await;
    let server = mock_gateway().await;
    let config = test_config(server.uri());
    seed_certifiable_trade(&app.db_wrapper, "goo-ewds-trade-1").await;

    let env = envelope(
        EwdsOperation::GuaranteesOfOriginQuery,
        "req-goo-1",
        json!({ "startTime": GOO_VERDICT_AT - 450, "endTime": GOO_VERDICT_AT + 450 }),
    );
    handle_request(
        &app.db_wrapper,
        &config.ewds_client(),
        &config,
        "gsy.pub",
        env,
    )
    .await
    .unwrap();

    let data = captured_data(&server).await;
    assert_eq!(data.len(), 1);
    assert_eq!(
        data[0]["identity"]["record_type"],
        json!("local_origin_record")
    );
    assert_eq!(
        data[0]["trade_and_delivery"]["trade_reference"],
        json!(["goo-ewds-trade-1"])
    );
    assert_eq!(
        data[0]["trade_and_delivery"]["trade_status_at_issuance"],
        json!("delivery_verified")
    );
    assert_eq!(
        data[0]["production_asset"]["production_asset_id"],
        json!(GOO_SELLER_FACILITY)
    );
    assert_eq!(
        data[0]["time_and_quantity"]["source_slot_timestamp"],
        json!(GOO_SLOT)
    );
    assert!(data[0]["production_asset"]["rated_power"].is_null());

    stop_app(app).await;
}

#[tokio::test]
async fn guarantees_of_origin_query_accepts_snake_case_and_default_end() {
    let app = init_app().await;
    let server = mock_gateway().await;
    let config = test_config(server.uri());
    seed_certifiable_trade(&app.db_wrapper, "goo-ewds-trade-2").await;

    // end_time defaults to start_time + 900.
    let env = envelope(
        EwdsOperation::GuaranteesOfOriginQuery,
        "req-goo-snake",
        json!({ "start_time": GOO_VERDICT_AT - 450 }),
    );
    handle_request(
        &app.db_wrapper,
        &config.ewds_client(),
        &config,
        "gsy.pub",
        env,
    )
    .await
    .unwrap();

    let data = captured_data(&server).await;
    assert_eq!(data.len(), 1);

    stop_app(app).await;
}

#[tokio::test]
async fn guarantees_of_origin_query_empty_returns_empty() {
    let app = init_app().await;
    let server = mock_gateway().await;
    let config = test_config(server.uri());

    let env = envelope(
        EwdsOperation::GuaranteesOfOriginQuery,
        "req-goo-empty",
        json!({ "startTime": 1_000 }),
    );
    handle_request(
        &app.db_wrapper,
        &config.ewds_client(),
        &config,
        "gsy.pub",
        env,
    )
    .await
    .unwrap();

    let data = captured_data(&server).await;
    assert!(data.is_empty());

    stop_app(app).await;
}

#[tokio::test]
async fn guarantees_of_origin_query_invalid_window_replies_with_an_error() {
    let app = init_app().await;

    for (request_id, payload) in [
        ("req-goo-no-start", json!({})),
        (
            "req-goo-reversed",
            json!({ "startTime": 1_000, "endTime": 999 }),
        ),
        (
            "req-goo-too-wide",
            json!({ "startTime": 1_000, "endTime": 1_901 }),
        ),
        ("req-goo-bad-type", json!({ "startTime": "soon" })),
    ] {
        let server = mock_gateway().await;
        let config = test_config(server.uri());
        let env = envelope(EwdsOperation::GuaranteesOfOriginQuery, request_id, payload);

        // Answered, not errored: an erroring worker would re-poll the message forever.
        handle_request(
            &app.db_wrapper,
            &config.ewds_client(),
            &config,
            "gsy.pub",
            env,
        )
        .await
        .unwrap();

        let envelope = captured_goo_envelope(&server).await;
        assert_eq!(envelope["requestId"], json!(request_id));
        assert_eq!(envelope["success"], json!(false), "{request_id}");
        assert_eq!(envelope["data"], json!([]));
        assert_eq!(envelope["error"]["code"], json!("invalid_request"));
        assert!(!envelope["error"]["message"].as_str().unwrap().is_empty());
    }

    stop_app(app).await;
}

// --- IdsQuery -------------------------------------------------------

#[tokio::test]
async fn ids_query_success() {
    let app = init_app().await;
    let server = mock_gateway().await;
    let config = test_config(server.uri());

    let env = envelope(
        EwdsOperation::IdsQuery,
        "req-ids-1",
        json!({ "offchainId": "offchain-abc" }),
    );

    handle_request(
        &app.db_wrapper,
        &config.ewds_client(),
        &config,
        "gsy.pub",
        env,
    )
    .await
    .unwrap();

    let data = captured_data(&server).await;
    // get_or_create returns exactly one mapping, sent as vec![data]
    assert_eq!(data.len(), 1);
    rfc3339_to_datetime(data[0]["creation_time"].as_str().unwrap())
        .expect("creation_time is RFC 3339");
    assert_eq!(
        data[0]["onchain_id"],
        json!(primitives::utils::derive_onchain_id("offchain-abc"))
    );

    stop_app(app).await;
}

#[tokio::test]
async fn ids_query_get_or_create_is_idempotent() {
    let app = init_app().await;
    let server = mock_gateway().await;
    let config = test_config(server.uri());

    // First request creates the mapping.
    handle_request(
        &app.db_wrapper,
        &config.ewds_client(),
        &config,
        "gsy.pub",
        envelope(
            EwdsOperation::IdsQuery,
            "req-ids-create",
            json!({ "offchainId": "00112233-4455-6677-8899-AABBCCDDEEFF" }),
        ),
    )
    .await
    .unwrap();
    let first = captured_data(&server).await;
    assert_eq!(first.len(), 1);
    assert!(
        !first[0]["onchain_id"].is_null(),
        "expected an onchain_id in the first response"
    );
    let first_onchain = first[0]["onchain_id"].clone();
    assert_eq!(
        first[0]["offchain_id"],
        "00112233-4455-6677-8899-AABBCCDDEEFF"
    );

    // A fresh server, so received_requests() counts only the second call.
    let server2 = mock_gateway().await;
    let config2 = test_config(server2.uri());

    // Second request for the same offchain id returns the same mapping.
    handle_request(
        &app.db_wrapper,
        &config2.ewds_client(),
        &config2,
        "gsy.pub",
        envelope(
            EwdsOperation::IdsQuery,
            "req-ids-again",
            json!({ "offchainId": "00112233-4455-6677-8899-AABBCCDDEEFF" }),
        ),
    )
    .await
    .unwrap();
    let second = captured_data(&server2).await;
    assert_eq!(second.len(), 1);
    assert_eq!(second[0]["onchain_id"], first_onchain);

    stop_app(app).await;
}

#[tokio::test]
async fn ids_query_bad_payload_errors() {
    let app = init_app().await;
    for payload in [
        json!({}),
        json!({"offchainId": ""}),
        json!({"offchainId": " padded "}),
    ] {
        let server = mock_gateway().await;
        let config = test_config(server.uri());
        let env = envelope(EwdsOperation::IdsQuery, "req-ids-bad", payload);
        handle_request(
            &app.db_wrapper,
            &config.ewds_client(),
            &config,
            "gsy.pub",
            env,
        )
        .await
        .unwrap();
        assert_invalid_request(&server, "req-ids-bad").await;
    }

    stop_app(app).await;
}

// --- Request polling ----------------------------------------------------

fn request_message(topic_name: &str, request: &EwdsRequestEnvelope) -> serde_json::Value {
    request_message_published_secs_ago(topic_name, request, 1)
}

fn request_message_published_secs_ago(
    topic_name: &str,
    request: &EwdsRequestEnvelope,
    secs_ago: u64,
) -> serde_json::Value {
    let published = std::time::SystemTime::now() - Duration::from_secs(secs_ago);
    let timestamp_nanos = published
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_nanos() as u64;
    json!({
        "topicName": topic_name,
        "topicOwner": "test.owner",
        "timestampNanos": timestamp_nanos,
        "payload": serde_json::to_string(request).unwrap(),
    })
}

async fn posted_messages(server: &MockServer) -> Vec<EwdsSendMessageDto> {
    server
        .received_requests()
        .await
        .unwrap()
        .into_iter()
        .filter(|request| request.method.as_str() == "POST")
        .map(|request| serde_json::from_slice(&request.body).unwrap())
        .collect()
}

#[tokio::test]
async fn request_handler_answers_every_request_of_one_channel_poll() {
    let app = init_app().await;
    let server = mock_gateway().await;
    Mock::given(method("GET"))
        .and(path("/api/v2/messages"))
        .and(query_param("fqcn", "fos.sub"))
        .and(query_param("clientId", "gsyoffchainstoragefossub"))
        .and(query_param_is_missing("topicName"))
        .and(query_param_is_missing("topicOwner"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!([
            // A request that fails must not take the rest of the poll down with it.
            request_message(
                "measurementsQuery",
                &envelope(
                    EwdsOperation::MeasurementsQuery,
                    "req-bad",
                    json!({ "startTime": 0 }),
                ),
            ),
            request_message(
                "ordersQuery",
                &envelope(EwdsOperation::OrdersQuery, "req-orders", json!({})),
            ),
            request_message(
                "facilitiesQuery",
                &envelope(EwdsOperation::FacilitiesQuery, "req-facilities", json!({})),
            ),
            // Its sender stopped waiting long ago, so it gets no response.
            request_message_published_secs_ago(
                "ordersQuery",
                &envelope(EwdsOperation::OrdersQuery, "req-stale", json!({})),
                3_600,
            ),
            request_message(
                "ordersQuery",
                &envelope(EwdsOperation::TradesQuery, "req-mismatch", json!({})),
            ),
            request_message("communityUpsert", &envelope(EwdsOperation::OrdersQuery, "req-unrouted", json!({}))),
            {"topicName": "ordersQuery", "topicOwner": "test.owner", "payload": "not a request"},
        ])))
        .up_to_n_times(1)
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/api/v2/messages"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!([])))
        .with_priority(10)
        .mount(&server)
        .await;

    let handler = spawn_inbox(&app.db_wrapper, test_config(server.uri()));
    for _ in 0..100 {
        if posted_messages(&server).await.len() >= 4 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    // Give a wrongly answered request the chance to show up.
    tokio::time::sleep(Duration::from_millis(200)).await;
    handler.abort();
    let responses = posted_messages(&server).await;
    assert!(responses.iter().all(|response| response.fqcn == "fos.pub"));

    let mut answered = responses
        .iter()
        .map(|response| {
            let payload: serde_json::Value = serde_json::from_str(&response.payload).unwrap();
            (
                response.topic_name.clone(),
                payload["requestId"].as_str().unwrap().to_string(),
                payload["success"].as_bool().unwrap(),
                payload["error"]["code"].as_str().map(str::to_string),
            )
        })
        .collect::<Vec<_>>();
    answered.sort();
    assert_eq!(
        answered,
        vec![
            (
                "facilitiesQueryResponse".to_string(),
                "req-facilities".to_string(),
                true,
                None
            ),
            (
                "measurementsQueryResponse".to_string(),
                "req-bad".to_string(),
                false,
                Some("invalid_request".to_string())
            ),
            (
                "ordersQueryResponse".to_string(),
                "req-orders".to_string(),
                true,
                None
            ),
            (
                "tradesQueryResponse".to_string(),
                "req-mismatch".to_string(),
                false,
                Some(OPERATION_TOPIC_MISMATCH.to_string())
            ),
        ]
    );

    stop_app(app).await;
}

/// Serves `requests` once on the subscribe channel `fqcn`, and nothing on any other poll.
async fn serve_requests_once(server: &MockServer, fqcn: &str, requests: serde_json::Value) {
    Mock::given(method("GET"))
        .and(path("/api/v2/messages"))
        .and(query_param("fqcn", fqcn))
        .respond_with(ResponseTemplate::new(200).set_body_json(requests))
        .up_to_n_times(1)
        .mount(server)
        .await;
}

async fn serve_nothing_else(server: &MockServer) {
    Mock::given(method("GET"))
        .and(path("/api/v2/messages"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!([])))
        .with_priority(10)
        .mount(server)
        .await;
}

/// Runs the inbox until the gateway received `expected` messages, gives a wrong extra message
/// the chance to show up, and returns the channel, topic and request ID of each.
async fn answers(
    app: &crate::helpers::TestApp,
    server: &MockServer,
    expected: usize,
) -> Vec<(String, String, String)> {
    let inbox = spawn_inbox(&app.db_wrapper, test_config(server.uri()));
    for _ in 0..100 {
        if posted_messages(server).await.len() >= expected {
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    tokio::time::sleep(Duration::from_millis(200)).await;
    inbox.abort();
    let mut answers = posted_messages(server)
        .await
        .into_iter()
        .map(|message| {
            let payload: serde_json::Value = serde_json::from_str(&message.payload).unwrap();
            (
                message.fqcn,
                message.topic_name,
                payload["requestId"].as_str().unwrap().to_string(),
            )
        })
        .collect::<Vec<_>>();
    answers.sort();
    answers
}

#[tokio::test]
async fn a_request_is_answered_only_on_the_channel_of_the_partner_that_sent_it() {
    let app = init_app().await;
    let server = mock_gateway().await;
    for (partner, request_id) in [("fos", "req-fos"), ("r2m", "req-r2m")] {
        serve_requests_once(
            &server,
            &format!("{}.sub", partner),
            json!([request_message(
                "ordersQuery",
                &envelope(EwdsOperation::OrdersQuery, request_id, json!({})),
            )]),
        )
        .await;
    }
    serve_nothing_else(&server).await;

    let answers = answers(&app, &server, 2).await;

    assert_eq!(
        answers,
        [
            ("fos.pub", "ordersQueryResponse", "req-fos"),
            ("r2m.pub", "ordersQueryResponse", "req-r2m"),
        ]
        .map(|(fqcn, topic, request_id)| (
            fqcn.to_string(),
            topic.to_string(),
            request_id.to_string()
        ))
    );
    stop_app(app).await;
}

#[tokio::test]
async fn a_request_for_another_operation_is_dropped_when_its_channel_cannot_carry_the_answer() {
    let app = init_app().await;
    let server = mock_gateway().await;
    serve_requests_once(
        &server,
        "blooo.sub",
        json!([
            // Its answer would go on ordersQueryResponse, which blooo.pub does not carry.
            request_message(
                "tradesQuery",
                &envelope(EwdsOperation::OrdersQuery, "req-mismatch", json!({})),
            ),
            request_message(
                "tradesQuery",
                &envelope(EwdsOperation::TradesQuery, "req-trades", json!({})),
            ),
        ]),
    )
    .await;
    serve_nothing_else(&server).await;

    let answers = answers(&app, &server, 1).await;

    assert_eq!(
        answers,
        [(
            "blooo.pub".to_string(),
            "tradesQueryResponse".to_string(),
            "req-trades".to_string()
        )]
    );
    stop_app(app).await;
}

#[tokio::test]
async fn internal_requests_are_answered_on_gsy_pub_and_the_responses_on_gsy_sub_ignored() {
    let app = init_app().await;
    let server = mock_gateway().await;
    // gsy.sub carries GSY's requests and the responses to them, the storage's own included.
    let response = json!({"requestId": "req-earlier", "success": true, "data": []});
    serve_requests_once(
        &server,
        "gsy.sub",
        json!([
            {
                "topicName": "ordersQueryResponse",
                "topicOwner": "test.owner",
                "payload": response.to_string(),
            },
            // Without a topic, a response is routed by its payload, where it has no operation.
            {"topicOwner": "test.owner", "payload": response.to_string()},
            request_message(
                "ordersQuery",
                &envelope(EwdsOperation::OrdersQuery, "req-internal", json!({})),
            ),
        ]),
    )
    .await;
    serve_nothing_else(&server).await;

    let answers = answers(&app, &server, 1).await;

    assert_eq!(
        answers,
        [(
            "gsy.pub".to_string(),
            "ordersQueryResponse".to_string(),
            "req-internal".to_string()
        )]
    );
    stop_app(app).await;
}
