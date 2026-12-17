use primitives::ewds::inbox::{EwdsInbox, EwdsPollIntervals};
use primitives::ewds::layout::EwdsChannelLayout;
use primitives::ewds::{
    EwdsClient, EwdsClientConfig, EwdsEventTopicConfig, EwdsEventType, EwdsOperation,
    EwdsTopicConfig,
};
use serde_json::{json, Value};
use std::time::Duration;
use wiremock::matchers::{method, path, query_param};
use wiremock::{Mock, MockServer, ResponseTemplate};

const SECOND: Duration = Duration::from_secs(1);
const MINUTE: Duration = Duration::from_secs(60);

fn client_config(gateway_base: &str, poll_intervals: EwdsPollIntervals) -> EwdsClientConfig {
    EwdsClientConfig {
        gateway_base: gateway_base.to_string(),
        topic_owner: "test.owner".to_string(),
        topic_version: "1.0.0".to_string(),
        consumer_client_id: "testclient".to_string(),
        timeout_ms: 1_000,
        poll_interval_ms: 10,
        empty_response_grace_ms: 0,
        topics: EwdsTopicConfig::default(),
        event_batch_size: 50,
        poll_intervals,
        event_handle_attempts: 3,
        event_retry_delay_ms: 10,
        event_topics: EwdsEventTopicConfig::default(),
    }
}

fn channel(fqcn: &str, channel_type: &str, topics: &[&str]) -> Value {
    let topics = topics
        .iter()
        .map(|topic| json!({"topicName": topic, "owner": "test.owner"}))
        .collect::<Vec<_>>();
    json!({
        "fqcn": fqcn,
        "type": channel_type,
        "conditions": {
            "dids": ["did:ethr:ewc:0x1111111111111111111111111111111111111111"],
            "topics": topics,
        },
    })
}

/// TUM sends new orders and queries, R2M queries but receives no trades, BLOOO asks for trades,
/// EWAG has no channel for its responses yet, and the pilots send their topology.
fn layout() -> EwdsChannelLayout {
    let channels = json!([
        channel(
            "fos.sub",
            "sub",
            &["newOrdersEvent", "ordersQuery", "tradesQuery"]
        ),
        channel(
            "fos.pub",
            "pub",
            &["orderEvent", "ordersQueryResponse", "tradesQueryResponse"]
        ),
        channel("r2m.sub", "sub", &["ordersQuery", "tradesQuery"]),
        channel("r2m.pub", "pub", &["ordersQueryResponse"]),
        channel("blooo.sub", "sub", &["tradesQuery"]),
        channel("blooo.pub", "pub", &["tradesQueryResponse"]),
        channel("ewag.sub", "sub", &["guaranteesOfOriginQuery"]),
        channel("hslu.sub", "sub", &["communityEvent", "siteEvent"]),
        channel("aem.sub", "sub", &["communityEvent"]),
    ]);
    EwdsChannelLayout::new(serde_json::from_value(channels).unwrap(), "test.owner")
}

async fn inbox(gateway_base: &str, poll_intervals: &str) -> EwdsInbox {
    let client = EwdsClient::new(client_config(
        gateway_base,
        EwdsPollIntervals::parse(poll_intervals).unwrap(),
    ))
    .with_layout(layout());
    EwdsInbox::new(&client).await
}

fn fqcns<T>(routes: &[(String, T)]) -> Vec<&str> {
    routes.iter().map(|(fqcn, _)| fqcn.as_str()).collect()
}

#[test]
fn poll_intervals_take_topic_and_channel_keys() {
    let intervals = EwdsPollIntervals::parse(
        " blooo.sub=30s, communityEvent = 15m ,ordersQuery=500ms,facilityEvent=2h,",
    )
    .unwrap();

    assert_eq!(intervals.for_channel("blooo.sub"), Some(30 * SECOND));
    assert_eq!(intervals.for_channel("fos.sub"), None);
    assert_eq!(
        intervals.for_event(EwdsEventType::Community, "communityEvent"),
        15 * MINUTE
    );
    assert_eq!(
        intervals.for_event(EwdsEventType::Facility, "facilityEvent"),
        120 * MINUTE
    );
    assert_eq!(
        intervals.for_request(EwdsOperation::OrdersQuery, "ordersQuery"),
        Duration::from_millis(500)
    );
}

#[test]
fn poll_intervals_default_by_message_kind_so_test_topics_get_the_same() {
    let defaults = EwdsPollIntervals::default();

    for topic in ["newOrdersEvent", "newOrdersEventTest"] {
        assert_eq!(defaults.for_event(EwdsEventType::Order, topic), SECOND);
    }
    for (event_type, topic) in [
        (EwdsEventType::Community, "communityEventTest"),
        (EwdsEventType::Facility, "facilityEvent"),
        (EwdsEventType::Site, "siteEvent"),
    ] {
        assert_eq!(defaults.for_event(event_type, topic), 15 * MINUTE);
    }
    assert_eq!(
        defaults.for_event(EwdsEventType::Trade, "tradeEventTest"),
        SECOND
    );
    assert_eq!(
        defaults.for_request(EwdsOperation::TradesQuery, "tradesQuery"),
        SECOND
    );
    assert_eq!(
        defaults.for_request(
            EwdsOperation::GuaranteesOfOriginQuery,
            "guaranteesOfOriginQueryTest"
        ),
        30 * SECOND
    );
}

#[test]
fn a_topic_key_overrides_only_the_topic_it_names() {
    let intervals = EwdsPollIntervals::parse("communityEventTest=1s").unwrap();

    assert_eq!(
        intervals.for_event(EwdsEventType::Community, "communityEventTest"),
        SECOND
    );
    assert_eq!(
        intervals.for_event(EwdsEventType::Community, "communityEvent"),
        15 * MINUTE
    );
}

#[test]
fn poll_intervals_reject_bad_values() {
    for value in [
        "blooo.sub",
        "=30s",
        "blooo.sub=",
        "blooo.sub=30",
        "blooo.sub=s",
        "blooo.sub=30d",
        "blooo.sub=0s",
        "blooo.sub=-1s",
        "blooo.sub=1.5s",
        "blooo.sub=30 s",
        "blooo.sub=30s,blooo.sub=1m",
    ] {
        assert!(EwdsPollIntervals::parse(value).is_err(), "{value:?}");
    }
    assert_eq!(
        EwdsPollIntervals::parse("").unwrap(),
        EwdsPollIntervals::default()
    );
}

#[test]
fn poll_interval_keys_that_name_no_channel_or_topic_are_reported() {
    let intervals =
        EwdsPollIntervals::parse("blooo.sub=30s,communityEvent=1m,bloo.sub=30s,measurements=1m")
            .unwrap();

    assert_eq!(
        intervals.unknown_keys(&layout()),
        ["bloo.sub", "measurements"]
    );
}

#[tokio::test]
async fn inbox_routes_an_event_topic_on_every_channel_that_carries_it() {
    let mut inbox = inbox("http://unused", "").await;

    let routes = inbox.event_routes(EwdsEventType::Community);

    assert_eq!(fqcns(&routes), ["hslu.sub", "aem.sub"]);
    // TUM's channel carries nothing the inbox consumes, so it is not polled.
    assert_eq!(
        inbox.channels(),
        [("aem.sub", 15 * MINUTE), ("hslu.sub", 15 * MINUTE)]
    );
    assert!(inbox.event_routes(EwdsEventType::Trade).is_empty());
}

#[tokio::test]
async fn inbox_routes_a_request_with_the_channel_that_answers_it() {
    let mut inbox = inbox("http://unused", "").await;

    let orders = inbox.request_routes(EwdsOperation::OrdersQuery);
    // r2m.pub does not carry tradesQueryResponse, so R2M's trade queries are not read.
    let trades = inbox.request_routes(EwdsOperation::TradesQuery);
    // There is no ewag.pub, so EWAG's channel is not polled at all.
    let guarantees = inbox.request_routes(EwdsOperation::GuaranteesOfOriginQuery);

    assert_eq!(fqcns(&orders), ["fos.pub", "r2m.pub"]);
    assert_eq!(fqcns(&trades), ["fos.pub", "blooo.pub"]);
    assert!(guarantees.is_empty());
    let polled = inbox
        .channels()
        .into_iter()
        .map(|(fqcn, _)| fqcn)
        .collect::<Vec<_>>();
    assert_eq!(polled, ["blooo.sub", "fos.sub", "r2m.sub"]);
}

#[tokio::test]
async fn inbox_polls_a_channel_at_the_shortest_interval_of_its_topics() {
    let mut inbox = inbox("http://unused", "siteEvent=1m").await;

    inbox.event_routes(EwdsEventType::Community);
    inbox.event_routes(EwdsEventType::Site);
    inbox.event_routes(EwdsEventType::Order);
    inbox.request_routes(EwdsOperation::OrdersQuery);

    assert_eq!(
        inbox.channels(),
        [
            ("aem.sub", 15 * MINUTE),
            ("fos.sub", SECOND),
            ("hslu.sub", MINUTE),
            ("r2m.sub", SECOND),
        ]
    );
}

#[tokio::test]
async fn a_channel_key_wins_over_the_intervals_of_its_topics() {
    let mut inbox = inbox("http://unused", "blooo.sub=30s,tradesQuery=2s").await;

    inbox.request_routes(EwdsOperation::TradesQuery);

    assert_eq!(
        inbox.channels(),
        [("blooo.sub", 30 * SECOND), ("fos.sub", 2 * SECOND)]
    );
}

#[tokio::test]
async fn inbox_polls_each_channel_with_its_own_client_id() {
    let server = MockServer::start().await;
    for (fqcn, client_id, id) in [
        ("hslu.sub", "testclienthslusub", "hslu-1"),
        ("aem.sub", "testclientaemsub", "aem-1"),
    ] {
        Mock::given(method("GET"))
            .and(path("/api/v2/messages"))
            .and(query_param("fqcn", fqcn))
            .and(query_param("clientId", client_id))
            .and(query_param("amount", "50"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!([{
                "id": id,
                "topicName": "communityEvent",
                "topicOwner": "test.owner",
                "payload": "{}",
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
    let mut inbox = inbox(&server.uri(), "").await;
    let routes = inbox.event_routes(EwdsEventType::Community);
    let task = tokio::spawn(inbox.run());

    for (fqcn, mut messages) in routes {
        let message = tokio::time::timeout(Duration::from_secs(2), messages.recv())
            .await
            .expect("timed out waiting for a routed message")
            .expect("the route was closed");
        assert_eq!(message.id.unwrap(), fqcn.replace(".sub", "-1"));
    }
    task.abort();
}
