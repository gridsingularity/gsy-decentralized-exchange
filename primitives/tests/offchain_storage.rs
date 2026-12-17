use chrono::{DateTime, Utc};
use primitives::db_api_schema::grid_topology::{EnergyCommunitySchema, FacilitySchema};
use primitives::db_api_schema::market::{MarketSchema, MarketType, MatchingAlgorithm};
use primitives::db_api_schema::orders::{DbOrderSchema, OrderEnum, OrderStatus};
use primitives::db_api_schema::profiles::{
    FlowDirection, MeasurementPointSchema, MeasurementPointType, MeasurementSchema,
};
use primitives::db_api_schema::trades::{DbTradeSchema, TradeParameters, TradeStatus};
use primitives::ewds::dto::{
    EwdsCommunityDto, EwdsFacilityDto, EwdsMarketDto, EwdsMeasurementDto, EwdsOrderDto,
    EwdsTradeDto, FacilityMarketValidationRequest, FacilityMarketValidationResult, IdMappingDto,
    TimeseriesDto,
};
use primitives::ewds::{EwdsOperation, EwdsTopicConfig};
use primitives::offchain_storage::{
    CommunityProvider, OffchainStorageClient, OffchainStorageTransport,
};
use primitives::utils::{epoch_to_datetime, epoch_to_rfc3339};
use serde_json::{json, Value};
use std::env;
use std::sync::{Arc, Mutex};
use wiremock::http::Method;
use wiremock::matchers::{method, path, query_param};
use wiremock::{Mock, MockServer, Request, ResponseTemplate};

fn ts(epoch_secs: u64) -> DateTime<Utc> {
    epoch_to_datetime(epoch_secs).unwrap()
}

// Env vars are process-global; serialize tests that mutate them.
static ENV_LOCK: Mutex<()> = Mutex::new(());

fn base_facility(facility_id: &str, owner_id: &str) -> FacilitySchema {
    FacilitySchema {
        facility_id: facility_id.to_string(),
        facility_name: facility_id.to_string(),
        site_id: "site 1".to_string(),
        owner_id: owner_id.to_string(),
        valid_from: DateTime::UNIX_EPOCH,
        valid_until: None,
    }
}

/// `facilities` as the off-chain storage sends them.
fn facility_dtos(facilities: &[FacilitySchema]) -> Vec<EwdsFacilityDto> {
    facilities
        .iter()
        .cloned()
        .map(EwdsFacilityDto::from)
        .collect()
}

/// Mounts the EWDS gateway's send/poll endpoints on `server`, answering every
/// `operation` request with `response_data`.
async fn mount_ewds_query(server: &MockServer, operation: &'static str, response_data: Value) {
    mount_ewds_reply(
        server,
        operation,
        json!({"success": true, "data": response_data}),
    )
    .await;
}

/// GSY's own channel pair, which carries every request and response, as the gateway lists it.
/// No test sets `EWDS_TOPIC_OWNER`, so the topics have the default owner.
fn gsy_channels() -> Value {
    let topics = EwdsTopicConfig::default();
    let topics = EwdsOperation::ALL
        .iter()
        .flat_map(|operation| {
            let pair = topics.for_operation(*operation);
            [pair.request.clone(), pair.response.clone()]
        })
        .map(|topic| json!({"topicName": topic, "owner": "integration.apps.intelligent.auth.ewc"}))
        .collect::<Vec<_>>();
    let channel = |fqcn: &str, channel_type: &str| {
        json!({
            "fqcn": fqcn,
            "type": channel_type,
            "conditions": {
                "dids": ["did:ethr:ewc:0x1111111111111111111111111111111111111111"],
                "topics": topics,
            },
        })
    };
    json!([channel("gsy.pub", "pub"), channel("gsy.sub", "sub")])
}

async fn mount_ewds_reply(server: &MockServer, operation: &'static str, response: Value) {
    Mock::given(method("GET"))
        .and(path("/api/v2/channels"))
        .respond_with(ResponseTemplate::new(200).set_body_json(gsy_channels()))
        .mount(server)
        .await;
    let pending = Arc::new(Mutex::new(Value::Null));
    let sent = pending.clone();
    Mock::given(method("POST"))
        .and(path("/api/v2/messages"))
        .respond_with(move |request: &Request| {
            let body: Value = serde_json::from_slice(&request.body).unwrap();
            let envelope: Value = serde_json::from_str(body["payload"].as_str().unwrap()).unwrap();
            assert_eq!(envelope["operation"], operation);
            let mut response = response.clone();
            response["requestId"] = envelope["requestId"].clone();
            *sent.lock().unwrap() = response;
            ResponseTemplate::new(200).set_body_json(json!({
                "recipients": {"sent": 1, "failed": 0, "total": 1}
            }))
        })
        .mount(server)
        .await;
    Mock::given(method("GET"))
        .and(path("/api/v2/messages"))
        .respond_with(move |_: &Request| {
            ResponseTemplate::new(200).set_body_json(json!([
                {"payload": pending.lock().unwrap().to_string()}
            ]))
        })
        .mount(server)
        .await;
}

fn set_ewds_env(server: &MockServer) {
    env::set_var("OFFCHAIN_STORAGE_TRANSPORT", "ewds");
    env::set_var("EWDS_GATEWAY_URL", server.uri());
    env::set_var("EWDS_RESPONSE_TIMEOUT_MS", "1000");
}

fn clear_ewds_env() {
    env::remove_var("OFFCHAIN_STORAGE_TRANSPORT");
    env::remove_var("EWDS_GATEWAY_URL");
    env::remove_var("EWDS_RESPONSE_TIMEOUT_MS");
}

// -- Facility participation validation --------------------------------------

#[test]
fn unknown_facility_validation_reasons_remain_denials() {
    let result: FacilityMarketValidationResult = serde_json::from_value(json!({
        "facility_id": "facility-a", "market_id": "market-a", "eligible": false,
        "reason": "new_storage_reason"
    }))
    .unwrap();
    assert!(!result.eligible);
    assert_eq!(result.reason.unwrap().as_str(), "unknown");
}

#[tokio::test]
async fn facility_validation_uses_the_same_batch_and_results_over_both_transports() {
    let _guard = ENV_LOCK.lock().unwrap();
    let requests: Vec<FacilityMarketValidationRequest> = serde_json::from_value(json!([
        {"facility_id": "facility-a", "market_id": "market-a"},
        {"facility_id": "unknown", "market_id": "market-a"}
    ]))
    .unwrap();
    let results = json!([
        {"facility_id": "facility-a", "market_id": "market-a", "eligible": true},
        {"facility_id": "unknown", "market_id": "market-a", "eligible": false, "reason": "unknown_facility"}
    ]);
    for transport in [
        OffchainStorageTransport::Http,
        OffchainStorageTransport::Ewds,
    ] {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/facilities/validate"))
            .and(wiremock::matchers::body_json(&requests))
            .respond_with(ResponseTemplate::new(200).set_body_json(&results))
            .mount(&server)
            .await;
        mount_ewds_query(&server, "facilities.validate", results.clone()).await;
        set_ewds_env(&server);
        let client =
            OffchainStorageClient::new(transport, server.uri(), "UNUSED_ENV", "validation-test");
        assert_eq!(
            client.validate_facility_markets(&requests).await.unwrap(),
            serde_json::from_value::<Vec<FacilityMarketValidationResult>>(results.clone()).unwrap()
        );
        if transport == OffchainStorageTransport::Ewds {
            let sent = server.received_requests().await.unwrap();
            let post = sent
                .iter()
                .find(|request| request.method == Method::POST)
                .unwrap();
            let message: Value = serde_json::from_slice(&post.body).unwrap();
            assert_eq!(message["fqcn"], "gsy.pub");
            assert_eq!(message["topicName"], "facilitiesValidate");
            let envelope: Value =
                serde_json::from_str(message["payload"].as_str().unwrap()).unwrap();
            assert_eq!(envelope["payload"], json!(requests));
            assert!(sent.iter().any(|request| {
                let query = request.url.query_pairs().collect::<Vec<_>>();
                query.contains(&("fqcn".into(), "gsy.sub".into()))
                    && query.contains(&("topicName".into(), "facilitiesValidateResponse".into()))
            }));
        }
        clear_ewds_env();
    }
}

#[tokio::test]
async fn facility_validation_rejects_incomplete_or_inconsistent_responses() {
    let _guard = ENV_LOCK.lock().unwrap();
    let requests = [FacilityMarketValidationRequest {
        facility_id: "a".into(),
        market_id: "m".into(),
    }];
    for results in [
        json!([]),
        json!([{"facility_id": "other", "market_id": "m", "eligible": true}]),
        json!([{"facility_id": "a", "market_id": "other", "eligible": true}]),
        json!([{"facility_id": "a", "market_id": "m", "eligible": false}]),
        json!([{"facility_id": "a", "market_id": "m", "eligible": true, "reason": "unknown_market"}]),
        json!([{"facility_id": "a", "market_id": "m"}]),
    ] {
        for transport in [
            OffchainStorageTransport::Http,
            OffchainStorageTransport::Ewds,
        ] {
            let server = MockServer::start().await;
            Mock::given(method("POST"))
                .and(path("/facilities/validate"))
                .respond_with(ResponseTemplate::new(200).set_body_json(&results))
                .mount(&server)
                .await;
            mount_ewds_query(&server, "facilities.validate", results.clone()).await;
            set_ewds_env(&server);
            let client = OffchainStorageClient::new(
                transport,
                server.uri(),
                "UNUSED_ENV",
                "validation-test",
            );
            assert!(
                client.validate_facility_markets(&requests).await.is_err(),
                "accepted {results} over {transport:?}"
            );
            clear_ewds_env();
        }
    }
}

#[tokio::test]
async fn facility_validation_propagates_service_errors() {
    let _guard = ENV_LOCK.lock().unwrap();
    for transport in [
        OffchainStorageTransport::Http,
        OffchainStorageTransport::Ewds,
    ] {
        let server = MockServer::start().await;
        let error = json!({"code": "VALIDATION_UNAVAILABLE", "message": "storage unavailable"});
        Mock::given(method("POST"))
            .and(path("/facilities/validate"))
            .respond_with(ResponseTemplate::new(500).set_body_json(&error))
            .mount(&server)
            .await;
        mount_ewds_reply(
            &server,
            "facilities.validate",
            json!({"success": false, "data": [], "error": error}),
        )
        .await;
        set_ewds_env(&server);
        let client =
            OffchainStorageClient::new(transport, server.uri(), "UNUSED_ENV", "validation-test");
        let error = client
            .validate_facility_markets(&[FacilityMarketValidationRequest {
                facility_id: "a".into(),
                market_id: "m".into(),
            }])
            .await
            .unwrap_err();
        assert!(
            error.to_string().contains("VALIDATION_UNAVAILABLE"),
            "{error:#}"
        );
        clear_ewds_env();
    }
}

#[tokio::test]
async fn facility_validation_skips_empty_batches_without_network_requests() {
    let _guard = ENV_LOCK.lock().unwrap();
    let server = MockServer::start().await;
    for transport in [
        OffchainStorageTransport::Http,
        OffchainStorageTransport::Ewds,
    ] {
        let client =
            OffchainStorageClient::new(transport, server.uri(), "UNUSED_ENV", "validation-test");
        assert!(client
            .validate_facility_markets(&[])
            .await
            .unwrap()
            .is_empty());
    }
    assert!(server.received_requests().await.unwrap().is_empty());
}

// -- FacilityOwnerProvider -------------------------------------------------

#[tokio::test]
async fn fetches_facility_owner_mapping_over_http() {
    let _guard = ENV_LOCK.lock().unwrap();

    let server = MockServer::start().await;
    let facilities = vec![
        base_facility("AIS1-House-1", "owner 1"),
        base_facility("AIS1-House-2", "owner 2"),
        base_facility(
            "ABCDEFAB-ABCD-ABCD-ABCD-ABCDEFABCDEF",
            "FEDCBAFE-DCBA-DCBA-DCBA-FEDCBAFEDCBA",
        ),
    ];
    Mock::given(method("GET"))
        .and(path("/facilities"))
        .respond_with(ResponseTemplate::new(200).set_body_json(facility_dtos(&facilities)))
        .mount(&server)
        .await;

    let client = OffchainStorageClient::new(
        OffchainStorageTransport::Http,
        server.uri(),
        "UNUSED_ENV",
        "unused-default",
    );
    let mapping = client.fetch_facility_owner_mapping().await.unwrap();

    assert_eq!(mapping.len(), 3);
    assert_eq!(
        mapping
            .get("ABCDEFAB-ABCD-ABCD-ABCD-ABCDEFABCDEF")
            .map(String::as_str),
        Some("FEDCBAFE-DCBA-DCBA-DCBA-FEDCBAFEDCBA")
    );
    assert_eq!(
        mapping.get("AIS1-House-1").map(String::as_str),
        Some("owner 1")
    );
    assert_eq!(
        mapping.get("AIS1-House-2").map(String::as_str),
        Some("owner 2")
    );
}

#[tokio::test]
async fn empty_facilities_yields_empty_mapping() {
    let _guard = ENV_LOCK.lock().unwrap();

    let server = MockServer::start().await;
    let empty: Vec<FacilitySchema> = vec![];
    Mock::given(method("GET"))
        .and(path("/facilities"))
        .respond_with(ResponseTemplate::new(200).set_body_json(&empty))
        .mount(&server)
        .await;

    let client = OffchainStorageClient::new(
        OffchainStorageTransport::Http,
        server.uri(),
        "UNUSED_ENV",
        "unused-default",
    );
    let mapping = client.fetch_facility_owner_mapping().await.unwrap();

    assert!(mapping.is_empty());
}

#[tokio::test]
async fn errors_on_non_success_facilities_status() {
    let _guard = ENV_LOCK.lock().unwrap();

    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/facilities"))
        .respond_with(ResponseTemplate::new(500))
        .mount(&server)
        .await;

    let client = OffchainStorageClient::new(
        OffchainStorageTransport::Http,
        server.uri(),
        "UNUSED_ENV",
        "unused-default",
    );
    let err = client.fetch_facility_owner_mapping().await.unwrap_err();

    assert!(err.to_string().contains("Failed to fetch facilities"));
}

#[tokio::test]
async fn fetches_facility_owner_mapping_over_ewds() {
    let _guard = ENV_LOCK.lock().unwrap();

    let server = MockServer::start().await;
    let facilities = vec![
        base_facility("AIS1-House-1", "owner 1"),
        base_facility("AIS1-House-2", "owner 2"),
    ];
    mount_ewds_query(
        &server,
        "facilities.query",
        json!(facility_dtos(&facilities)),
    )
    .await;
    set_ewds_env(&server);

    let client = OffchainStorageClient::new(
        OffchainStorageTransport::Ewds,
        server.uri(),
        "EWDS_TEST_CLIENT_ID",
        "testfacilities",
    );
    let mapping = client.fetch_facility_owner_mapping().await.unwrap();

    assert_eq!(mapping.len(), 2);
    assert_eq!(
        mapping.get("AIS1-House-1").map(String::as_str),
        Some("owner 1")
    );

    clear_ewds_env();
}

// -- IdMappingProvider -------------------------------------------------------

fn id_mapping(offchain_id: &str, onchain_id: &str) -> IdMappingDto {
    IdMappingDto {
        offchain_id: offchain_id.to_string(),
        onchain_id: onchain_id.to_string(),
        creation_time: epoch_to_rfc3339(1),
    }
}

#[tokio::test]
async fn fetches_onchain_id_over_http() {
    let _guard = ENV_LOCK.lock().unwrap();

    let server = MockServer::start().await;
    let mapping = id_mapping(
        "00112233-4455-6677-8899-aabbccddeeff",
        "0x11111111111111111111111111111111",
    );
    Mock::given(method("POST"))
        .and(path("/ids"))
        .respond_with(ResponseTemplate::new(200).set_body_json(&mapping))
        .mount(&server)
        .await;

    let client = OffchainStorageClient::new(
        OffchainStorageTransport::Http,
        server.uri(),
        "UNUSED_ENV",
        "unused-default",
    );
    let onchain_id = client
        .fetch_onchain_id("00112233-4455-6677-8899-aabbccddeeff")
        .await
        .unwrap();

    assert_eq!(onchain_id, "0x11111111111111111111111111111111");
    for id in ["", " ", " facility-a", "facility-a "] {
        assert!(client.fetch_onchain_id(id).await.is_err());
    }
    assert_eq!(server.received_requests().await.unwrap().len(), 1);
}

#[tokio::test]
async fn errors_when_id_mapping_is_for_a_different_facility() {
    let _guard = ENV_LOCK.lock().unwrap();

    let server = MockServer::start().await;
    let mapping = id_mapping("someone-else", "0x11111111111111111111111111111111");
    Mock::given(method("POST"))
        .and(path("/ids"))
        .respond_with(ResponseTemplate::new(200).set_body_json(&mapping))
        .mount(&server)
        .await;

    let client = OffchainStorageClient::new(
        OffchainStorageTransport::Http,
        server.uri(),
        "UNUSED_ENV",
        "unused-default",
    );
    let err = client
        .fetch_onchain_id("00112233-4455-6677-8899-aabbccddeeff")
        .await
        .unwrap_err();

    assert!(err.to_string().contains("mapping for a different facility"));
}

#[tokio::test]
async fn fetches_onchain_id_over_ewds() {
    let _guard = ENV_LOCK.lock().unwrap();

    let server = MockServer::start().await;
    let mapping = id_mapping(
        "00112233-4455-6677-8899-aabbccddeeff",
        "0x22222222222222222222222222222222",
    );
    mount_ewds_query(&server, "ids.query", json!([mapping])).await;
    set_ewds_env(&server);

    let client = OffchainStorageClient::new(
        OffchainStorageTransport::Ewds,
        server.uri(),
        "EWDS_TEST_CLIENT_ID",
        "testids",
    );
    let onchain_id = client
        .fetch_onchain_id("00112233-4455-6677-8899-aabbccddeeff")
        .await
        .unwrap();

    assert_eq!(onchain_id, "0x22222222222222222222222222222222");

    clear_ewds_env();
}

// -- CommunityProvider (moved from gsy-market-orchestrator) -----------------

#[tokio::test]
async fn fetches_communities_over_http() {
    let _guard = ENV_LOCK.lock().unwrap();

    let server = MockServer::start().await;
    let communities = vec![
        EnergyCommunitySchema {
            community_id: "11111111-1111-4111-8111-111111111111".to_string(),
            community_name: "Community One".to_string(),
            sites: vec!["site-one".to_string()],
            valid_from: DateTime::UNIX_EPOCH,
            valid_until: None,
        },
        EnergyCommunitySchema {
            community_id: "22222222-2222-4222-8222-222222222222".to_string(),
            community_name: "Community Two".to_string(),
            sites: vec!["site-two".to_string()],
            valid_from: DateTime::UNIX_EPOCH,
            valid_until: None,
        },
    ];
    Mock::given(method("GET"))
        .and(path("/communities"))
        .respond_with(
            ResponseTemplate::new(200).set_body_json(
                communities
                    .iter()
                    .cloned()
                    .map(EwdsCommunityDto::from)
                    .collect::<Vec<_>>(),
            ),
        )
        .mount(&server)
        .await;

    let client = OffchainStorageClient::new(
        OffchainStorageTransport::Http,
        server.uri(),
        "UNUSED_ENV",
        "unused-default",
    );
    let fetched = client.fetch_communities().await.unwrap();

    assert_eq!(fetched.len(), 2);
    assert_eq!(
        fetched[0].community_id,
        "11111111-1111-4111-8111-111111111111"
    );
    assert_eq!(
        fetched[1].community_id,
        "22222222-2222-4222-8222-222222222222"
    );
}

#[tokio::test]
async fn propagates_community_http_failures() {
    let _guard = ENV_LOCK.lock().unwrap();

    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/communities"))
        .respond_with(ResponseTemplate::new(503).set_body_string("temporarily unavailable"))
        .mount(&server)
        .await;

    let client = OffchainStorageClient::new(
        OffchainStorageTransport::Http,
        server.uri(),
        "UNUSED_ENV",
        "unused-default",
    );
    let error = client.fetch_communities().await.unwrap_err().to_string();

    assert!(error.contains("HTTP 503 Service Unavailable"));
    assert!(error.contains("temporarily unavailable"));
}

#[tokio::test]
async fn propagates_community_deserialization_failures() {
    let _guard = ENV_LOCK.lock().unwrap();

    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/communities"))
        .respond_with(ResponseTemplate::new(200).set_body_string(r#"{"community_id":"invalid"}"#))
        .mount(&server)
        .await;

    let client = OffchainStorageClient::new(
        OffchainStorageTransport::Http,
        server.uri(),
        "UNUSED_ENV",
        "unused-default",
    );
    let error = client.fetch_communities().await.unwrap_err().to_string();

    assert!(error.contains("Failed to deserialize communities"));
}

#[tokio::test]
async fn fetches_communities_over_ewds() {
    let _guard = ENV_LOCK.lock().unwrap();

    let server = MockServer::start().await;
    // EwdsCommunityDto is #[serde(rename_all = "camelCase")], unlike
    // EnergyCommunitySchema, so the EWDS response fixture must use the DTO.
    let communities = vec![EwdsCommunityDto {
        community_id: "11111111-1111-4111-8111-111111111111".to_string(),
        community_name: "Community One".to_string(),
        sites: vec!["site-one".to_string()],
        valid_from: None,
        valid_until: None,
    }];
    mount_ewds_query(&server, "communities.query", json!(communities)).await;
    set_ewds_env(&server);

    let client = OffchainStorageClient::new(
        OffchainStorageTransport::Ewds,
        server.uri(),
        "EWDS_TEST_CLIENT_ID",
        "testcommunities",
    );
    let fetched = client.fetch_communities().await.unwrap();

    assert_eq!(fetched.len(), 1);
    assert_eq!(
        fetched[0].community_id,
        "11111111-1111-4111-8111-111111111111"
    );

    clear_ewds_env();
}

#[tokio::test]
async fn a_storage_client_reads_the_channels_once_for_all_its_queries() {
    let _guard = ENV_LOCK.lock().unwrap();

    let server = MockServer::start().await;
    // Not empty, so the client does not wait whether a fuller response follows.
    let communities = vec![EwdsCommunityDto {
        community_id: "11111111-1111-4111-8111-111111111111".to_string(),
        community_name: "Community One".to_string(),
        sites: vec![],
        valid_from: None,
        valid_until: None,
    }];
    mount_ewds_query(&server, "communities.query", json!(communities)).await;
    set_ewds_env(&server);

    let client = OffchainStorageClient::new(
        OffchainStorageTransport::Ewds,
        server.uri(),
        "EWDS_TEST_CLIENT_ID",
        "testcommunities",
    );
    for _ in 0..3 {
        client.fetch_communities().await.unwrap();
    }

    let requests = server.received_requests().await.unwrap();
    let channel_reads = requests
        .iter()
        .filter(|request| request.url.path() == "/api/v2/channels")
        .count();
    let queries = requests
        .iter()
        .filter(|request| request.method == Method::POST)
        .count();
    assert_eq!((channel_reads, queries), (1, 3));

    clear_ewds_env();
}

// -- Trades and measurements (moved from gsy-execution-engine) --------------

const TIMESLOT: u64 = 1_767_225_600;
const TIMESLOT_END: u64 = TIMESLOT + 899;

fn trade() -> DbTradeSchema {
    DbTradeSchema {
        trade_uuid: "trade-1".to_string(),
        status: TradeStatus::Settled,
        seller: "seller-1".to_string(),
        buyer: "buyer-1".to_string(),
        market_id: "market-1".to_string(),
        creation_time: ts(TIMESLOT + 60),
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

fn measurement() -> MeasurementSchema {
    MeasurementSchema {
        facility_id: "facility-1".to_string(),
        community_uuid: "community-1".to_string(),
        time_slot: ts(TIMESLOT),
        creation_time: ts(TIMESLOT),
        energy_kwh: 1.5,
    }
}

/// The query payload of the EWDS request the client sent to `server`.
async fn sent_ewds_query(server: &MockServer) -> Value {
    let requests = server.received_requests().await.unwrap();
    let request = requests
        .iter()
        .find(|request| request.method == Method::POST)
        .expect("no EWDS request was sent");
    let body: Value = serde_json::from_slice(&request.body).unwrap();
    let envelope: Value = serde_json::from_str(body["payload"].as_str().unwrap()).unwrap();
    envelope["payload"].clone()
}

#[tokio::test]
async fn fetches_trades_over_http() {
    let _guard = ENV_LOCK.lock().unwrap();

    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/trades"))
        .and(query_param("start_time", epoch_to_rfc3339(TIMESLOT)))
        .and(query_param("end_time", epoch_to_rfc3339(TIMESLOT_END)))
        .respond_with(ResponseTemplate::new(200).set_body_json(vec![EwdsTradeDto::from(trade())]))
        .mount(&server)
        .await;

    let client = OffchainStorageClient::new(
        OffchainStorageTransport::Http,
        server.uri(),
        "UNUSED_ENV",
        "unused-default",
    );
    let trades = client
        .fetch_trades(None, Some(ts(TIMESLOT)), Some(ts(TIMESLOT_END)))
        .await
        .unwrap();

    assert_eq!(trades, vec![trade()]);
}

#[tokio::test]
async fn fetches_trades_over_ewds_with_rfc3339_range() {
    let _guard = ENV_LOCK.lock().unwrap();

    let server = MockServer::start().await;
    mount_ewds_query(
        &server,
        "trades.query",
        json!([EwdsTradeDto::from(trade())]),
    )
    .await;
    set_ewds_env(&server);

    let client = OffchainStorageClient::new(
        OffchainStorageTransport::Ewds,
        server.uri(),
        "EWDS_TEST_CLIENT_ID",
        "testtrades",
    );
    let trades = client
        .fetch_trades(None, Some(ts(TIMESLOT)), Some(ts(TIMESLOT_END)))
        .await
        .unwrap();

    assert_eq!(trades, vec![trade()]);
    assert_eq!(
        sent_ewds_query(&server).await,
        json!({
            "startTime": epoch_to_rfc3339(TIMESLOT),
            "endTime": epoch_to_rfc3339(TIMESLOT_END),
        })
    );

    clear_ewds_env();
}

#[tokio::test]
async fn fetches_trades_by_market_over_http() {
    let _guard = ENV_LOCK.lock().unwrap();

    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/trades"))
        .and(query_param("market_id", "market-1"))
        .respond_with(ResponseTemplate::new(200).set_body_json(vec![EwdsTradeDto::from(trade())]))
        .mount(&server)
        .await;

    let client = OffchainStorageClient::new(
        OffchainStorageTransport::Http,
        server.uri(),
        "UNUSED_ENV",
        "unused-default",
    );
    let trades = client
        .fetch_trades(Some("market-1"), None, None)
        .await
        .unwrap();

    assert_eq!(trades, vec![trade()]);
}

#[tokio::test]
async fn fetches_trades_by_market_over_ewds() {
    let _guard = ENV_LOCK.lock().unwrap();

    let server = MockServer::start().await;
    mount_ewds_query(
        &server,
        "trades.query",
        json!([EwdsTradeDto::from(trade())]),
    )
    .await;
    set_ewds_env(&server);

    let client = OffchainStorageClient::new(
        OffchainStorageTransport::Ewds,
        server.uri(),
        "EWDS_TEST_CLIENT_ID",
        "testmarkettrades",
    );
    let trades = client
        .fetch_trades(Some("market-1"), None, None)
        .await
        .unwrap();

    assert_eq!(trades, vec![trade()]);
    assert_eq!(
        sent_ewds_query(&server).await,
        json!({ "marketId": "market-1" })
    );

    clear_ewds_env();
}

fn order_dto() -> EwdsOrderDto {
    EwdsOrderDto::from(DbOrderSchema {
        order_id: "order-1".to_string(),
        status: OrderStatus::Filled,
        status_updated_at: Some(ts(TIMESLOT)),
        order_type: OrderEnum::Bid,
        market_id: "market-1".to_string(),
        time_slot: ts(TIMESLOT),
        creation_time: ts(TIMESLOT - 60),
        energy_kWh: 2.0,
        energy_rate: 0.3,
        created_by: "buyer-1".to_string(),
        requirements: None,
        attributes: None,
    })
}

#[tokio::test]
async fn fetches_orders_over_http() {
    let _guard = ENV_LOCK.lock().unwrap();

    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/orders"))
        .and(query_param("market_id", "market-1"))
        .and(query_param("start_time", epoch_to_rfc3339(TIMESLOT)))
        .and(query_param("end_time", epoch_to_rfc3339(TIMESLOT_END)))
        .respond_with(ResponseTemplate::new(200).set_body_json(vec![order_dto()]))
        .mount(&server)
        .await;

    let client = OffchainStorageClient::new(
        OffchainStorageTransport::Http,
        server.uri(),
        "UNUSED_ENV",
        "unused-default",
    );
    let orders = client
        .fetch_orders("market-1", ts(TIMESLOT), ts(TIMESLOT_END))
        .await
        .unwrap();

    assert_eq!(orders, vec![DbOrderSchema::try_from(order_dto()).unwrap()]);
}

#[tokio::test]
async fn fetches_orders_over_ewds() {
    let _guard = ENV_LOCK.lock().unwrap();

    let server = MockServer::start().await;
    mount_ewds_query(&server, "orders.query", json!([order_dto()])).await;
    set_ewds_env(&server);

    let client = OffchainStorageClient::new(
        OffchainStorageTransport::Ewds,
        server.uri(),
        "EWDS_TEST_CLIENT_ID",
        "testorders",
    );
    let orders = client
        .fetch_orders("market-1", ts(TIMESLOT), ts(TIMESLOT_END))
        .await
        .unwrap();

    assert_eq!(orders, vec![DbOrderSchema::try_from(order_dto()).unwrap()]);
    assert_eq!(
        sent_ewds_query(&server).await,
        json!({
            "marketId": "market-1",
            "startTime": epoch_to_rfc3339(TIMESLOT),
            "endTime": epoch_to_rfc3339(TIMESLOT_END),
        })
    );

    clear_ewds_env();
}

#[tokio::test]
async fn fetches_measurements_over_http() {
    let _guard = ENV_LOCK.lock().unwrap();

    let server = MockServer::start().await;
    let measurement_id = "measurement:community-1:facility-1".to_string();
    let point = MeasurementPointSchema {
        point_type: MeasurementPointType::Measurement,
        measurement_id: measurement_id.clone(),
        property_measured: "energy_measured".to_string(),
        unit: "kWh".to_string(),
        direction: FlowDirection::Import,
        energy_accumulated: false,
        time_resolution: "PT15M".to_string(),
        phase: 0,
        asset_name: "facility-1".to_string(),
        datasource_name: Some("community-1".to_string()),
    };
    let value = TimeseriesDto {
        measurement_point: measurement_id,
        timestamp: epoch_to_rfc3339(TIMESLOT),
        value: 1.5,
    };
    Mock::given(method("GET"))
        .and(path("/measurement-points"))
        .and(query_param("type", "Measurement"))
        .respond_with(ResponseTemplate::new(200).set_body_json(vec![point]))
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/timeseries"))
        .and(query_param("start_time", epoch_to_rfc3339(TIMESLOT)))
        .and(query_param("end_time", epoch_to_rfc3339(TIMESLOT_END)))
        .respond_with(ResponseTemplate::new(200).set_body_json(vec![value]))
        .mount(&server)
        .await;

    let client = OffchainStorageClient::new(
        OffchainStorageTransport::Http,
        server.uri(),
        "UNUSED_ENV",
        "unused-default",
    );
    let measurements = client
        .fetch_measurements(ts(TIMESLOT), ts(TIMESLOT_END))
        .await
        .unwrap();

    assert_eq!(measurements, vec![measurement()]);
}

#[tokio::test]
async fn fetches_measurements_over_ewds() {
    let _guard = ENV_LOCK.lock().unwrap();

    let server = MockServer::start().await;
    // measurements.query answers with EwdsMeasurementDto, whose times are RFC 3339 strings.
    mount_ewds_query(
        &server,
        "measurements.query",
        json!([EwdsMeasurementDto::from(measurement())]),
    )
    .await;
    set_ewds_env(&server);

    let client = OffchainStorageClient::new(
        OffchainStorageTransport::Ewds,
        server.uri(),
        "EWDS_TEST_CLIENT_ID",
        "testmeasurements",
    );
    let measurements = client
        .fetch_measurements(ts(TIMESLOT), ts(TIMESLOT_END))
        .await
        .unwrap();

    assert_eq!(measurements, vec![measurement()]);
    assert_eq!(
        sent_ewds_query(&server).await,
        json!({
            "startTime": epoch_to_rfc3339(TIMESLOT),
            "endTime": epoch_to_rfc3339(TIMESLOT_END),
        })
    );

    clear_ewds_env();
}

// -- Markets ---------------------------------------------------------------

const MARKET_ID: &str = "cccccccc-cccc-4ccc-8ccc-cccccccccccc";

fn market() -> MarketSchema {
    MarketSchema {
        market_id: MARKET_ID.to_string(),
        community_id: "11111111-1111-4111-8111-111111111111".to_string(),
        opening_time: ts(1_699_998_300),
        closing_time: ts(1_700_000_100),
        delivery_start_time: ts(1_700_000_100),
        delivery_end_time: ts(1_700_001_000),
        market_type: MarketType::Spot,
        matching_algorithm: MatchingAlgorithm::PayAsBid,
        created_at: ts(1_699_998_301),
    }
}

fn http_client(server: &MockServer) -> OffchainStorageClient {
    OffchainStorageClient::new(
        OffchainStorageTransport::Http,
        server.uri(),
        "UNUSED_ENV",
        "unused-default",
    )
}

#[tokio::test]
async fn fetches_market_over_http() {
    let _guard = ENV_LOCK.lock().unwrap();

    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/market"))
        .and(query_param("market_id", MARKET_ID))
        .respond_with(
            ResponseTemplate::new(200).set_body_json(EwdsMarketDto::try_from(market()).unwrap()),
        )
        .mount(&server)
        .await;

    let fetched = http_client(&server).fetch_market(MARKET_ID).await.unwrap();

    assert_eq!(fetched, Some(market()));
}

#[tokio::test]
async fn missing_market_over_http_is_none() {
    let _guard = ENV_LOCK.lock().unwrap();

    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/market"))
        .respond_with(ResponseTemplate::new(404))
        .mount(&server)
        .await;

    let fetched = http_client(&server).fetch_market(MARKET_ID).await.unwrap();

    assert_eq!(fetched, None);
}

#[tokio::test]
async fn propagates_market_http_failures() {
    let _guard = ENV_LOCK.lock().unwrap();

    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/market"))
        .respond_with(ResponseTemplate::new(500))
        .mount(&server)
        .await;

    let error = http_client(&server)
        .fetch_market(MARKET_ID)
        .await
        .unwrap_err();

    assert!(error.to_string().contains("HTTP 500"));
}

#[tokio::test]
async fn fetches_market_over_ewds() {
    let _guard = ENV_LOCK.lock().unwrap();

    let server = MockServer::start().await;
    mount_ewds_query(
        &server,
        "markets.query",
        json!([EwdsMarketDto::try_from(market()).unwrap()]),
    )
    .await;
    set_ewds_env(&server);

    let client = OffchainStorageClient::new(
        OffchainStorageTransport::Ewds,
        server.uri(),
        "EWDS_TEST_CLIENT_ID",
        "testmarkets",
    );
    let fetched = client.fetch_market(MARKET_ID).await.unwrap();

    assert_eq!(fetched, Some(market()));

    clear_ewds_env();
}
