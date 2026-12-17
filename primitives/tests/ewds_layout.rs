use primitives::ewds::layout::EwdsChannelLayout;
use primitives::ewds::EwdsTopicPair;
use serde_json::{json, Value};
use std::env;
use wiremock::matchers::{method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

const OWNER: &str = "integration.apps.intelligent.auth.ewc";
const DID: &str = "did:ethr:ewc:0x1111111111111111111111111111111111111111";

/// `GET /api/v2/channels` of a local gateway configured from the channel sheet, while the six
/// retired role-restricted `gsy.intelligent.*` channels are still there. The DIDs are replaced.
const RECORDED_CHANNELS: &str = include_str!("fixtures/ewds_channels_response.json");

fn recorded_layout() -> EwdsChannelLayout {
    EwdsChannelLayout::new(serde_json::from_str(RECORDED_CHANNELS).unwrap(), OWNER)
}

/// A layout of `channels`, each given as (fqcn, type, topics) and restricted to one DID.
fn layout(channels: &[(&str, &str, &[&str])]) -> EwdsChannelLayout {
    let channels = channels
        .iter()
        .map(|(fqcn, channel_type, topics)| {
            let topics = topics
                .iter()
                .map(|topic| json!({"topicName": topic, "owner": OWNER}))
                .collect::<Vec<_>>();
            json!({"fqcn": fqcn, "type": channel_type, "conditions": {"dids": [DID], "topics": topics}})
        })
        .collect();
    EwdsChannelLayout::new(
        serde_json::from_value(Value::Array(channels)).unwrap(),
        OWNER,
    )
}

fn pair(request: &str, response: &str) -> EwdsTopicPair {
    EwdsTopicPair {
        request: request.to_string(),
        response: response.to_string(),
    }
}

fn sorted(mut fqcns: Vec<&str>) -> Vec<&str> {
    fqcns.sort_unstable();
    fqcns
}

#[test]
fn keeps_only_the_channels_restricted_to_dids() {
    let layout = recorded_layout();

    let fqcns = sorted(
        layout
            .channels
            .iter()
            .map(|channel| channel.fqcn.as_str())
            .collect(),
    );
    assert_eq!(
        fqcns,
        [
            "aem.sub",
            "aran.sub",
            "blooo.pub",
            "blooo.sub",
            "ewag.pub",
            "ewag.sub",
            "fos.pub",
            "fos.sub",
            "greenvolt.sub",
            "gsy.pub",
            "gsy.sub",
            "hslu.sub",
            "measurement.sub",
            "r2m.pub",
            "r2m.sub",
        ]
    );
}

#[test]
fn keeps_only_the_topics_of_the_topic_owner_and_no_file_channels() {
    let channels = json!([
        {"fqcn": "fos.sub", "type": "sub", "conditions": {"dids": [DID], "topics": [
            {"topicName": "ordersQuery", "owner": OWNER},
            {"topicName": "foreignQuery", "owner": "other.owner"},
        ]}},
        {"fqcn": "files.sub", "type": "download", "conditions": {"dids": [DID], "topics": [
            {"topicName": "ordersQuery", "owner": OWNER},
        ]}},
    ]);

    let layout = EwdsChannelLayout::new(serde_json::from_value(channels).unwrap(), OWNER);

    assert_eq!(layout.sub_channels_carrying("ordersQuery"), ["fos.sub"]);
    assert!(layout.sub_channels_carrying("foreignQuery").is_empty());
    assert_eq!(layout.channels.len(), 1);
}

#[test]
fn finds_the_channels_to_poll_for_a_topic() {
    let layout = recorded_layout();

    assert_eq!(
        sorted(layout.sub_channels_carrying("communityEvent")),
        ["aem.sub", "aran.sub", "greenvolt.sub", "hslu.sub"]
    );
    assert_eq!(
        sorted(layout.sub_channels_carrying("ordersQuery")),
        ["fos.sub", "gsy.sub", "r2m.sub"]
    );
    assert_eq!(layout.sub_channels_carrying("newOrdersEvent"), ["fos.sub"]);
    assert!(layout.sub_channels_carrying("orderEvent").is_empty());
}

#[test]
fn finds_the_channels_an_event_goes_to() {
    let layout = recorded_layout();

    assert_eq!(
        sorted(layout.publish_channels_carrying("orderEvent")),
        ["fos.pub", "r2m.pub"]
    );
    assert_eq!(
        layout.publish_channels_carrying("guaranteesOfOriginQueryResponse"),
        ["ewag.pub"]
    );
    assert!(layout
        .publish_channels_carrying("communityEvent")
        .is_empty());
}

#[test]
fn answers_a_request_on_the_pub_channel_of_its_sub_channel() {
    let layout = recorded_layout();

    assert_eq!(
        layout
            .reply_channel("fos.sub", "ordersQueryResponse")
            .unwrap(),
        "fos.pub"
    );
    assert_eq!(
        layout
            .reply_channel("blooo.sub", "tradesQueryResponse")
            .unwrap(),
        "blooo.pub"
    );
    assert_eq!(
        layout.reply_channel("gsy.sub", "idsQueryResponse").unwrap(),
        "gsy.pub"
    );
    let errors = [
        (
            layout.reply_channel("hslu.sub", "ordersQueryResponse"),
            "there is no channel hslu.pub to answer requests from hslu.sub",
        ),
        (
            layout.reply_channel("blooo.sub", "ordersQueryResponse"),
            "blooo.pub does not carry ordersQueryResponse, the response to requests from blooo.sub",
        ),
        (
            layout.reply_channel("fos.pub", "ordersQueryResponse"),
            "fos.pub is not named like a subscribe channel, X.sub",
        ),
    ];
    for (result, message) in errors {
        assert_eq!(result.unwrap_err().to_string(), message);
    }
}

#[test]
fn finds_the_channels_of_a_query_caller() {
    let recorded = recorded_layout();

    for topics in [
        pair("ordersQuery", "ordersQueryResponse"),
        pair("facilitiesValidate", "facilitiesValidateResponse"),
        pair("idsQuery", "idsQueryResponse"),
    ] {
        assert_eq!(
            recorded.query_channels(&topics).unwrap(),
            ("gsy.pub", "gsy.sub")
        );
    }

    let test_topics: &[&str] = &["ordersQueryTest", "ordersQueryTestResponse"];
    let with_test_pair = layout(&[
        ("gsy.test.pub", "pub", test_topics),
        ("gsy.test.sub", "sub", test_topics),
        ("fos.sub", "sub", &["ordersQuery"]),
    ]);
    assert_eq!(
        with_test_pair
            .query_channels(&pair("ordersQueryTest", "ordersQueryTestResponse"))
            .unwrap(),
        ("gsy.test.pub", "gsy.test.sub")
    );
}

#[test]
fn a_query_caller_needs_exactly_one_channel_each_way() {
    let ambiguous = layout(&[
        ("gsy.pub", "pub", &["ordersQuery"]),
        ("other.pub", "pub", &["ordersQuery"]),
        ("gsy.sub", "sub", &["ordersQueryResponse"]),
    ]);
    let no_response = layout(&[("gsy.pub", "pub", &["ordersQuery"])]);
    let recorded = recorded_layout();
    let orders = pair("ordersQuery", "ordersQueryResponse");

    let errors = [
        (
            ambiguous.query_channels(&orders),
            "2 publish channels carry ordersQuery (gsy.pub, other.pub), so it is unclear which one to use",
        ),
        (
            no_response.query_channels(&orders),
            "no subscribe channel carries ordersQueryResponse",
        ),
        (
            recorded.query_channels(&pair("unknownQuery", "unknownQueryResponse")),
            "no publish channel carries unknownQuery",
        ),
    ];
    for (result, message) in errors {
        assert_eq!(result.unwrap_err().to_string(), message);
    }
}

#[test]
fn check_finds_nothing_missing_for_the_recorded_layout() {
    let answered = [
        pair("ordersQuery", "ordersQueryResponse"),
        pair("idsQuery", "idsQueryResponse"),
        pair("guaranteesOfOriginQuery", "guaranteesOfOriginQueryResponse"),
    ];

    let problems = recorded_layout().check(
        &["communityEvent", "facilityEvent", "siteEvent"],
        &answered,
        &[
            "orderEvent",
            "tradeEvent",
            "marketEvent",
            "clearingResultEvent",
        ],
    );

    assert!(problems.is_empty(), "{:?}", problems);
}

#[test]
fn check_finds_each_gap() {
    let mut layout = recorded_layout();
    let r2m_pub = layout
        .channels
        .iter_mut()
        .find(|channel| channel.fqcn == "r2m.pub")
        .unwrap();
    r2m_pub
        .conditions
        .topics
        .retain(|topic| topic.topic_name != "ordersQueryResponse");

    let problems = layout.check(
        &["measurements"],
        &[
            pair("ordersQuery", "ordersQueryResponse"),
            pair("newQuery", "newQueryResponse"),
        ],
        &["order"],
    );

    assert_eq!(
        problems,
        [
            "no subscribe channel carries measurements, so it is never received",
            "no subscribe channel carries newQuery, so it is never received",
            "r2m.pub does not carry ordersQueryResponse, the response to requests from r2m.sub, so its ordersQuery is not answered",
            "no publish channel carries order, so it is never sent",
        ]
    );
}

#[tokio::test]
async fn fetch_retries_until_the_gateway_answers() {
    env::set_var("EWDS_RATE_LIMIT_BACKOFF_MS", "10");
    let server = MockServer::start().await;
    for failure in [
        ResponseTemplate::new(503),
        ResponseTemplate::new(200).set_body_string("not a channel list"),
    ] {
        Mock::given(method("GET"))
            .and(path("/api/v2/channels"))
            .respond_with(failure)
            .up_to_n_times(1)
            .mount(&server)
            .await;
    }
    Mock::given(method("GET"))
        .and(path("/api/v2/channels"))
        .respond_with(
            ResponseTemplate::new(200).set_body_raw(RECORDED_CHANNELS, "application/json"),
        )
        .mount(&server)
        .await;

    let layout = EwdsChannelLayout::fetch(&format!("{}/", server.uri()), OWNER).await;

    assert_eq!(layout, recorded_layout());
    assert_eq!(server.received_requests().await.unwrap().len(), 3);
}
