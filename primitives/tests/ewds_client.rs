use anyhow::anyhow;
use primitives::ewds::dto::{EwdsEventEnvelope, EwdsSendMessageDto};
use primitives::ewds::inbox::EwdsPollIntervals;
use primitives::ewds::layout::EwdsChannelLayout;
use primitives::ewds::{
    invalid_event, EwdsClient, EwdsClientConfig, EwdsEventTopicConfig, EwdsEventType,
    EwdsOperation, EwdsTopicConfig,
};
use serde_json::{json, Value};
use std::env;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use wiremock::matchers::{body_partial_json, method, path, query_param, query_param_is_missing};
use wiremock::{Mock, MockServer, ResponseTemplate};

fn client(server: &MockServer) -> EwdsClient {
    EwdsClient::new(client_config(server))
}

fn client_config(server: &MockServer) -> EwdsClientConfig {
    EwdsClientConfig {
        gateway_base: server.uri(),
        topic_owner: "test.owner".to_string(),
        topic_version: "1.0.0".to_string(),
        consumer_client_id: "testclient".to_string(),
        timeout_ms: 1_000,
        poll_interval_ms: 10,
        empty_response_grace_ms: 0,
        topics: EwdsTopicConfig::default(),
        event_batch_size: 50,
        poll_intervals: EwdsPollIntervals::parse("fos.sub=10ms").unwrap(),
        event_handle_attempts: 3,
        event_retry_delay_ms: 10,
        event_topics: EwdsEventTopicConfig::default(),
    }
}

fn delivered() -> ResponseTemplate {
    ResponseTemplate::new(200).set_body_json(json!({
        "recipients": {"sent": 1, "failed": 0, "total": 1}
    }))
}

const PARTNER_DID: &str = "did:ethr:ewc:0x1111111111111111111111111111111111111111";

/// A channel restricted to the partner's DID, as the gateway returns it.
fn channel(fqcn: &str, channel_type: &str, topics: &[&str]) -> Value {
    let topics = topics
        .iter()
        .map(|topic| json!({"topicName": topic, "owner": "test.owner"}))
        .collect::<Vec<_>>();
    json!({"fqcn": fqcn, "type": channel_type, "conditions": {"dids": [PARTNER_DID], "topics": topics}})
}

/// `fos.pub` and `r2m.pub` both carry order status notifications, only `fos.pub` carries trades,
/// and no publish channel carries community events. `fos.sub` carries new orders, sites and
/// communities, and no subscribe channel carries trades.
fn channels() -> Value {
    json!([
        channel("fos.pub", "pub", &["orderEvent", "tradeEvent"]),
        channel("r2m.pub", "pub", &["orderEvent"]),
        channel(
            "fos.sub",
            "sub",
            &["communityEvent", "newOrdersEvent", "siteEvent"]
        ),
    ])
}

fn layout() -> EwdsChannelLayout {
    EwdsChannelLayout::new(serde_json::from_value(channels()).unwrap(), "test.owner")
}

/// A client that subscribes to the channels of [`layout`].
fn subscriber(server: &MockServer) -> EwdsClient {
    client(server).with_layout(layout())
}

/// The messages the gateway received, ordered by channel.
async fn sent_messages(server: &MockServer) -> Vec<EwdsSendMessageDto> {
    let mut sent = server
        .received_requests()
        .await
        .unwrap()
        .iter()
        .filter(|request| request.url.path() == "/api/v2/messages")
        .map(|request| serde_json::from_slice::<EwdsSendMessageDto>(&request.body).unwrap())
        .collect::<Vec<_>>();
    sent.sort_by(|a, b| a.fqcn.cmp(&b.fqcn));
    sent
}

#[tokio::test]
async fn publish_posts_the_message_on_the_given_channel_and_topic() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/api/v2/messages"))
        .respond_with(delivered())
        .expect(1)
        .mount(&server)
        .await;

    client(&server)
        .publish(
            "fos.pub",
            "facilityEvent",
            "event-1",
            r#"{"eventId":"event-1"}"#.to_string(),
        )
        .await
        .unwrap();

    let requests = server.received_requests().await.unwrap();
    let sent: EwdsSendMessageDto = serde_json::from_slice(&requests[0].body).unwrap();
    assert_eq!(sent.fqcn, "fos.pub");
    assert_eq!(sent.topic_name, "facilityEvent");
    assert_eq!(sent.topic_owner, "test.owner");
    assert_eq!(sent.topic_version, "1.0.0");
    assert_eq!(sent.transaction_id, "event-1");
    assert_eq!(sent.payload, r#"{"eventId":"event-1"}"#);
    assert!(sent.anonymous_recipient.is_empty());
}

#[tokio::test]
async fn publish_retries_when_rate_limited() {
    env::set_var("EWDS_RATE_LIMIT_BACKOFF_MS", "10");
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/api/v2/messages"))
        .respond_with(ResponseTemplate::new(429))
        .up_to_n_times(1)
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path("/api/v2/messages"))
        .respond_with(delivered())
        .mount(&server)
        .await;

    client(&server)
        .publish("fos.pub", "siteEvent", "event-2", "{}".to_string())
        .await
        .unwrap();

    assert_eq!(server.received_requests().await.unwrap().len(), 2);
}

#[tokio::test]
async fn publish_fails_when_the_gateway_rejects_the_message() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/api/v2/messages"))
        .respond_with(ResponseTemplate::new(400).set_body_string("unknown topic"))
        .expect(1)
        .mount(&server)
        .await;

    let error = client(&server)
        .publish("fos.pub", "facilityEvent", "event-3", "{}".to_string())
        .await
        .unwrap_err()
        .to_string();

    assert!(error.contains("facilityEvent message"), "{error}");
    assert!(error.contains("HTTP 400"), "{error}");
    assert!(error.contains("unknown topic"), "{error}");
}

#[tokio::test]
async fn publish_event_sends_on_every_channel_that_carries_its_topic() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/api/v2/messages"))
        .respond_with(delivered())
        .expect(2)
        .mount(&server)
        .await;
    let event = order_status_event("submitted");

    client(&server)
        .with_layout(layout())
        .publish_event(&event)
        .await
        .unwrap();

    let sent = sent_messages(&server).await;
    let channels = sent
        .iter()
        .map(|message| message.fqcn.as_str())
        .collect::<Vec<_>>();
    assert_eq!(channels, ["fos.pub", "r2m.pub"]);
    for message in &sent {
        assert_eq!(message.topic_name, "orderEvent");
        assert_eq!(
            message.transaction_id,
            format!("status-submitted-{}", message.fqcn)
        );
        assert_eq!(
            serde_json::from_str::<Value>(&message.payload).unwrap(),
            serde_json::to_value(&event).unwrap()
        );
    }
}

#[tokio::test]
async fn publish_event_still_sends_on_the_other_channels_when_one_fails() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/api/v2/messages"))
        .and(body_partial_json(json!({"fqcn": "r2m.pub"})))
        .respond_with(ResponseTemplate::new(400).set_body_string("unknown topic"))
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path("/api/v2/messages"))
        .respond_with(delivered())
        .with_priority(10)
        .mount(&server)
        .await;

    let error = client(&server)
        .with_layout(layout())
        .publish_event(&order_status_event("submitted"))
        .await
        .unwrap_err()
        .to_string();

    assert!(
        error.starts_with("Event status-submitted (orderStatus.event) was not sent on r2m.pub: "),
        "{error}"
    );
    assert!(error.contains("HTTP 400"), "{error}");
    assert!(!error.contains("fos.pub"), "{error}");
    assert_eq!(sent_messages(&server).await.len(), 2);
}

#[tokio::test]
async fn publish_event_sends_nothing_when_no_channel_carries_its_topic() {
    let server = MockServer::start().await;
    let event = EwdsEventEnvelope {
        event_type: EwdsEventType::Community,
        ..order_event("community-1")
    };

    client(&server)
        .with_layout(layout())
        .publish_event(&event)
        .await
        .unwrap();

    assert!(server.received_requests().await.unwrap().is_empty());
}

#[tokio::test]
async fn publish_event_reads_the_channels_once_for_all_clones_of_a_client() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/api/v2/channels"))
        .respond_with(ResponseTemplate::new(200).set_body_json(channels()))
        .expect(1)
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path("/api/v2/messages"))
        .respond_with(delivered())
        .mount(&server)
        .await;
    let publisher = client(&server);
    let trade = EwdsEventEnvelope {
        event_type: EwdsEventType::Trade,
        ..order_event("trade-1")
    };

    publisher.publish_event(&trade).await.unwrap();
    publisher.clone().publish_event(&trade).await.unwrap();

    let sent = sent_messages(&server).await;
    assert_eq!(sent.len(), 2);
    assert!(sent
        .iter()
        .all(|message| message.fqcn == "fos.pub" && message.topic_name == "tradeEvent"));
}

fn order_event(event_id: &str) -> EwdsEventEnvelope<Value> {
    EwdsEventEnvelope {
        event_id: event_id.to_string(),
        event_type: EwdsEventType::Order,
        occurred_at: "2026-09-30T09:40:13Z".to_string(),
        data: json!([]),
    }
}

fn order_status_event(status: &str) -> EwdsEventEnvelope<Value> {
    EwdsEventEnvelope {
        event_id: format!("status-{}", status),
        event_type: EwdsEventType::OrderStatus,
        occurred_at: "2026-09-30T09:40:13Z".to_string(),
        data: json!([{
            "orderId": "3f2c6d1e-8a4b-4c7d-9e2f-1a5b6c7d8e9f",
            "marketId": "0x11111111111111111111111111111111",
            "orderType": "bid",
            "orderStatus": status,
            "timeSlot": "2026-09-30T10:00:00Z",
            "quantity": 1.5,
            "priceLimit": 0.3,
            "createdBy": "owner-1",
            "creationTime": "2026-09-30T09:40:12Z",
            "updatedAt": "2026-09-30T09:40:13Z",
        }]),
    }
}

/// Runs the order event worker against `server` until `expected` events were handled, then
/// gives it a few more polls and returns the IDs of all handled events, one per attempt.
/// `outcome` gets the event ID and how often the event was handled before and decides the
/// handler's result.
async fn run_order_event_worker(
    server: &MockServer,
    expected: usize,
    outcome: fn(&str, usize) -> anyhow::Result<()>,
) -> Vec<String> {
    let handled = Arc::new(Mutex::new(Vec::<String>::new()));
    let worker_client = subscriber(server);
    let worker_handled = handled.clone();
    let worker = tokio::spawn(async move {
        worker_client
            .run_event_subscriber(&[EwdsEventType::Order], |envelope| {
                let handled = worker_handled.clone();
                async move {
                    let mut handled = handled.lock().unwrap();
                    let earlier_attempts = handled
                        .iter()
                        .filter(|id| **id == envelope.event_id)
                        .count();
                    handled.push(envelope.event_id.clone());
                    outcome(envelope.event_id.as_str(), earlier_attempts)
                }
            })
            .await
    });

    for _ in 0..100 {
        if handled.lock().unwrap().len() >= expected {
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    // The gateway keeps returning the same messages, so later polls must not handle them again.
    tokio::time::sleep(Duration::from_millis(100)).await;
    worker.abort();

    let handled = handled.lock().unwrap().clone();
    handled
}

fn succeeds(_: &str, _: usize) -> anyhow::Result<()> {
    Ok(())
}

/// Serves `events` as order events on every poll.
async fn serve_order_events(server: &MockServer, events: &[&str]) {
    let messages = events
        .iter()
        .map(|event_id| json!({"payload": serde_json::to_string(&order_event(event_id)).unwrap()}))
        .collect::<Vec<_>>();
    Mock::given(method("GET"))
        .and(path("/api/v2/messages"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!(messages)))
        .mount(server)
        .await;
}

#[tokio::test]
async fn event_subscriber_polls_the_whole_channel_that_carries_its_topic() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/api/v2/messages"))
        .and(query_param("fqcn", "fos.sub"))
        .and(query_param_is_missing("topicName"))
        .and(query_param_is_missing("topicOwner"))
        .and(query_param("clientId", "testclientfossub"))
        .and(query_param("amount", "50"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!([
            {
                "topicName": "newOrdersEvent",
                "topicOwner": "test.owner",
                "payload": serde_json::to_string(&order_event("order-event")).unwrap(),
            },
            {
                "topicName": "tradeEvent",
                "topicOwner": "test.owner",
                "payload": serde_json::to_string(&EwdsEventEnvelope {
                    event_type: EwdsEventType::Trade,
                    ..order_event("trade-event")
                }).unwrap(),
            },
            {
                "topicName": "newOrdersEvent",
                "topicOwner": "other.owner",
                "payload": serde_json::to_string(&order_event("foreign-event")).unwrap(),
            },
        ])))
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/api/v2/messages"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!([])))
        .with_priority(10)
        .mount(&server)
        .await;

    let handled = run_order_event_worker(&server, 1, succeeds).await;

    assert_eq!(handled, vec!["order-event"]);
}

#[tokio::test]
async fn event_subscriber_skips_bad_and_seen_messages() {
    let server = MockServer::start().await;
    let wrong_type_event = EwdsEventEnvelope {
        event_type: EwdsEventType::Site,
        ..order_event("site-event")
    };
    Mock::given(method("GET"))
        .and(path("/api/v2/messages"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!([
            {"payload": "not an event"},
            {"payload": serde_json::to_string(&wrong_type_event).unwrap()},
            {"payload": serde_json::to_string(&order_event("order-event")).unwrap()},
            {"payload": serde_json::to_string(&order_event("order-event")).unwrap()},
        ])))
        .mount(&server)
        .await;

    let handled = run_order_event_worker(&server, 1, succeeds).await;

    assert_eq!(handled, vec!["order-event"]);
}

#[tokio::test]
async fn order_event_subscriber_ignores_every_status_notification() {
    let server = MockServer::start().await;
    let mut messages: Vec<Value> = [
        "submitted",
        "partially_filled",
        "filled",
        "cancelled",
        "expired",
        "rejected",
        "executed",
    ]
    .into_iter()
    .map(|status| json!({"payload": serde_json::to_string(&order_status_event(status)).unwrap()}))
    .collect();
    messages.push(json!({"payload": serde_json::to_string(&order_event("submission")).unwrap()}));
    Mock::given(method("GET"))
        .and(path("/api/v2/messages"))
        .respond_with(ResponseTemplate::new(200).set_body_json(messages))
        .mount(&server)
        .await;

    assert_eq!(
        run_order_event_worker(&server, 1, succeeds).await,
        vec!["submission"]
    );
}

#[tokio::test]
async fn event_subscriber_retries_a_failed_event_and_keeps_later_events_waiting() {
    let server = MockServer::start().await;
    serve_order_events(&server, &["flaky-event", "order-event"]).await;

    let handled = run_order_event_worker(&server, 3, |event_id, earlier_attempts| {
        if event_id == "flaky-event" && earlier_attempts < 1 {
            return Err(anyhow!("database unavailable"));
        }
        Ok(())
    })
    .await;

    assert_eq!(handled, vec!["flaky-event", "flaky-event", "order-event"]);
}

#[tokio::test]
async fn event_subscriber_drops_an_event_after_its_last_attempt() {
    let server = MockServer::start().await;
    serve_order_events(&server, &["failing-event", "order-event"]).await;

    let handled = run_order_event_worker(&server, 4, |event_id, _| {
        if event_id == "failing-event" {
            return Err(anyhow!("database unavailable"));
        }
        Ok(())
    })
    .await;

    // The client allows 3 attempts; the dropped event is not handled again on later polls.
    assert_eq!(
        handled,
        vec![
            "failing-event",
            "failing-event",
            "failing-event",
            "order-event"
        ]
    );
}

#[tokio::test]
async fn event_subscriber_drops_an_invalid_event_without_retrying_it() {
    let server = MockServer::start().await;
    serve_order_events(&server, &["invalid-event", "order-event"]).await;

    let handled = run_order_event_worker(&server, 2, |event_id, _| {
        if event_id == "invalid-event" {
            return Err(invalid_event(anyhow!("quantity must be greater than 0")));
        }
        Ok(())
    })
    .await;

    assert_eq!(handled, vec!["invalid-event", "order-event"]);
}

#[tokio::test]
async fn event_subscriber_keeps_polling_after_a_failed_poll() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/api/v2/messages"))
        .respond_with(ResponseTemplate::new(400).set_body_string("channel not found"))
        .up_to_n_times(1)
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/api/v2/messages"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!([
            {"payload": serde_json::to_string(&order_event("order-event")).unwrap()},
        ])))
        .mount(&server)
        .await;

    let handled = run_order_event_worker(&server, 1, succeeds).await;

    assert_eq!(handled, vec!["order-event"]);
}

#[tokio::test]
async fn event_subscriber_keeps_other_topics_going_while_one_waits_for_a_retry() {
    let server = MockServer::start().await;
    let site_event = EwdsEventEnvelope {
        event_type: EwdsEventType::Site,
        ..order_event("site-event")
    };
    Mock::given(method("GET"))
        .and(path("/api/v2/messages"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!([
            {"topicName": "newOrdersEvent", "payload": serde_json::to_string(&order_event("flaky-order")).unwrap()},
            {"topicName": "siteEvent", "payload": serde_json::to_string(&site_event).unwrap()},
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

    let handled = Arc::new(Mutex::new(Vec::<String>::new()));
    let subscriber_client = EwdsClient::new(EwdsClientConfig {
        // Long enough that the site event can only be handled before the order event's retry
        // if it does not wait behind it.
        event_retry_delay_ms: 2_000,
        ..client_config(&server)
    })
    .with_layout(layout());
    let subscriber_handled = handled.clone();
    let subscriber = tokio::spawn(async move {
        subscriber_client
            .run_event_subscriber(&[EwdsEventType::Order, EwdsEventType::Site], |envelope| {
                let handled = subscriber_handled.clone();
                async move {
                    handled.lock().unwrap().push(envelope.event_id.clone());
                    if envelope.event_id == "flaky-order" {
                        return Err(anyhow!("database unavailable"));
                    }
                    Ok(())
                }
            })
            .await
    });

    for _ in 0..50 {
        if handled.lock().unwrap().len() >= 2 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    subscriber.abort();

    let mut handled = handled.lock().unwrap().clone();
    handled.sort();
    assert_eq!(handled, vec!["flaky-order", "site-event"]);
}

/// Runs a site event subscriber with `client` until `expected` events were handled, and returns
/// their IDs in the order they were handled. `hslu-flaky` fails on its first attempt.
async fn run_site_event_subscriber(client: EwdsClient, expected: usize) -> Vec<String> {
    let handled = Arc::new(Mutex::new(Vec::<String>::new()));
    let subscriber_handled = handled.clone();
    let subscriber = tokio::spawn(async move {
        client
            .run_event_subscriber(&[EwdsEventType::Site], |envelope| {
                let handled = subscriber_handled.clone();
                async move {
                    let mut handled = handled.lock().unwrap();
                    let failed_before = handled.contains(&envelope.event_id);
                    handled.push(envelope.event_id.clone());
                    if envelope.event_id == "hslu-flaky" && !failed_before {
                        return Err(anyhow!("database unavailable"));
                    }
                    Ok(())
                }
            })
            .await
    });

    for _ in 0..100 {
        if handled.lock().unwrap().len() >= expected {
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    subscriber.abort();

    let handled = handled.lock().unwrap().clone();
    handled
}

#[tokio::test]
async fn event_subscriber_reads_a_topic_on_every_channel_that_carries_it_with_one_queue_each() {
    let server = MockServer::start().await;
    let site_event = |event_id: &str| {
        json!({
            "topicName": "siteEvent",
            "topicOwner": "test.owner",
            "payload": serde_json::to_string(&EwdsEventEnvelope {
                event_type: EwdsEventType::Site,
                ..order_event(event_id)
            }).unwrap(),
        })
    };
    for (fqcn, events) in [
        (
            "hslu.sub",
            json!([site_event("hslu-flaky"), site_event("hslu-later")]),
        ),
        ("aem.sub", json!([site_event("aem-1")])),
    ] {
        Mock::given(method("GET"))
            .and(path("/api/v2/messages"))
            .and(query_param("fqcn", fqcn))
            .and(query_param(
                "clientId",
                format!("testclient{}", fqcn.replace('.', "")),
            ))
            .respond_with(ResponseTemplate::new(200).set_body_json(events))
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
    let pilots = json!([
        channel("hslu.sub", "sub", &["siteEvent"]),
        channel("aem.sub", "sub", &["siteEvent"]),
    ]);
    let client = EwdsClient::new(EwdsClientConfig {
        // Long enough that AEM's event can only be handled before HSLU's retry if it does not
        // wait behind it.
        event_retry_delay_ms: 1_000,
        poll_intervals: EwdsPollIntervals::default(),
        ..client_config(&server)
    })
    .with_layout(EwdsChannelLayout::new(
        serde_json::from_value(pilots).unwrap(),
        "test.owner",
    ));

    let handled = run_site_event_subscriber(client, 4).await;

    // Each channel was polled once at start; the 15-minute site interval allows no second poll.
    assert_eq!(server.received_requests().await.unwrap().len(), 2);
    let position = |event_id: &str| handled.iter().position(|id| id == event_id).unwrap();
    assert!(position("aem-1") < position("hslu-later"), "{handled:?}");
    // HSLU's later event waits for the retry of its earlier one.
    assert_eq!(
        handled
            .iter()
            .filter(|id| id.starts_with("hslu"))
            .collect::<Vec<_>>(),
        ["hslu-flaky", "hslu-flaky", "hslu-later"]
    );
}

#[tokio::test]
async fn event_subscriber_waits_without_polling_when_no_channel_carries_its_topics() {
    let server = MockServer::start().await;

    let subscriber = subscriber(&server);
    let result = tokio::time::timeout(
        Duration::from_millis(200),
        subscriber.run_event_subscriber(&[EwdsEventType::Trade], |_| async { Ok(()) }),
    )
    .await;

    assert!(result.is_err(), "the subscriber returned");
    assert!(server.received_requests().await.unwrap().is_empty());
}

/// GSY's own pair carries the order query both ways; FOS sends order queries and receives
/// their responses, which must not make the query's channels ambiguous.
fn query_layout() -> EwdsChannelLayout {
    let both = ["ordersQuery", "ordersQueryResponse"];
    let channels = json!([
        channel("gsy.pub", "pub", &both),
        channel("gsy.sub", "sub", &both),
        channel("fos.pub", "pub", &["ordersQueryResponse"]),
        channel("fos.sub", "sub", &["ordersQuery"]),
    ]);
    EwdsChannelLayout::new(serde_json::from_value(channels).unwrap(), "test.owner")
}

#[tokio::test]
async fn query_sends_on_the_gsy_publish_channel_and_reads_the_gsy_subscribe_channel() {
    let server = MockServer::start().await;
    let request_id = Arc::new(Mutex::new(String::new()));
    let sent_request_id = request_id.clone();
    Mock::given(method("POST"))
        .and(path("/api/v2/messages"))
        .and(body_partial_json(
            json!({"fqcn": "gsy.pub", "topicName": "ordersQuery"}),
        ))
        .respond_with(move |request: &wiremock::Request| {
            let sent: EwdsSendMessageDto = serde_json::from_slice(&request.body).unwrap();
            let envelope: Value = serde_json::from_str(&sent.payload).unwrap();
            *sent_request_id.lock().unwrap() = envelope["requestId"].as_str().unwrap().to_string();
            delivered()
        })
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/api/v2/messages"))
        .and(query_param("fqcn", "gsy.sub"))
        .and(query_param("topicName", "ordersQueryResponse"))
        .and(query_param("clientId", "testclientordersQueryResponse"))
        .respond_with(move |_: &wiremock::Request| {
            let response = json!({
                "requestId": request_id.lock().unwrap().clone(),
                "success": true,
                "data": [{"orderId": "order-1"}],
            });
            ResponseTemplate::new(200).set_body_json(json!([{"payload": response.to_string()}]))
        })
        .mount(&server)
        .await;

    let orders: Vec<Value> = client(&server)
        .with_layout(query_layout())
        .query(EwdsOperation::OrdersQuery, json!({}))
        .await
        .unwrap();

    assert_eq!(orders, [json!({"orderId": "order-1"})]);
}

#[tokio::test]
async fn query_fails_without_sending_when_no_channel_carries_its_request() {
    let server = MockServer::start().await;

    let error = client(&server)
        .with_layout(query_layout())
        .query::<Value>(EwdsOperation::TradesQuery, json!({}))
        .await
        .unwrap_err();

    assert!(
        format!("{error:#}").contains("no publish channel carries tradesQuery"),
        "{error:#}"
    );
    assert!(server.received_requests().await.unwrap().is_empty());
}
