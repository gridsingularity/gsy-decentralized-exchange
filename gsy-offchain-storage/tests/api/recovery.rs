use crate::{
    ewds_handler::{captured_data, mock_gateway, test_config},
    helpers::{init_app, restart, stop_app},
};
use primitives::{
    ewds::{dto::EwdsRequestEnvelope, EwdsOperation},
    offchain_storage::{OffchainStorageClient, OffchainStorageTransport},
    recovery::{Command, Credential, Entry, Packet, Update},
};
use serde_json::json;

#[tokio::test]
async fn authenticated_journal_is_private_and_stale_writes_cannot_replace_or_reopen_work() {
    let app = init_app().await;
    let a = "a1".repeat(32);
    let b = "b2".repeat(32);
    std::env::set_var(
        "RECOVERY_SERVICE_KEYS",
        json!({"matcher":a, "client":b}).to_string(),
    );
    let matcher = Credential::new("matcher", &a).unwrap();
    let other = Credential::new("client", &b).unwrap();
    let storage = OffchainStorageClient::new(
        OffchainStorageTransport::Http,
        &app.address,
        "UNUSED",
        "test",
    );
    let put = |expected, value: &str| {
        Some(Update {
            expected,
            value: Some(value.into()),
        })
    };
    assert_eq!(
        storage
            .recovery_sync(&matcher, "tx", put(0, "original"))
            .await
            .unwrap()
            .revision,
        1
    );
    restart(&app).await;
    assert_eq!(
        storage
            .recovery_sync(&matcher, "tx", put(0, "original"))
            .await
            .unwrap()
            .revision,
        1
    );
    assert!(storage
        .recovery_sync(&matcher, "tx", put(0, "replacement"))
        .await
        .is_err());
    assert!(storage
        .recovery_sync(&other, "tx", None)
        .await
        .unwrap()
        .value
        .is_none());
    let client = reqwest::Client::new();
    let read = Command {
        issued_at: chrono::Utc::now().timestamp(),
        scope: "tx".into(),
        update: None,
    };
    let good = matcher.seal(&read, None).unwrap();
    let mut impersonated = other.seal(&read, None).unwrap();
    impersonated.service = "matcher".into();
    let url = format!("{}/recovery", app.address);
    assert_eq!(
        client
            .post(&url)
            .json(&impersonated)
            .send()
            .await
            .unwrap()
            .status(),
        401
    );
    let expired = matcher
        .seal(
            &Command {
                issued_at: 0,
                ..read
            },
            None,
        )
        .unwrap();
    assert_eq!(
        client
            .post(&url)
            .json(&expired)
            .send()
            .await
            .unwrap()
            .status(),
        400
    );
    let server = mock_gateway().await;
    let config = test_config(server.uri());
    gsy_offchain_storage::ewds_handler::handle_request(
        &app.db_wrapper,
        &config.ewds_client(),
        &config,
        EwdsRequestEnvelope {
            request_id: "journal".into(),
            operation: EwdsOperation::RecoverySync,
            payload: json!(good),
        },
    )
    .await
    .unwrap();
    let data = captured_data(&server).await;
    assert!(!data[0].to_string().contains("original"));
    let response: Packet = serde_json::from_value(data[0].clone()).unwrap();
    assert!(matcher.open::<Entry>(&response, None).is_err());
    assert!(matcher
        .open::<Entry>(&response, Some(&expired.nonce))
        .is_err());
    assert_eq!(
        matcher
            .open::<Entry>(&response, Some(&good.nonce))
            .unwrap()
            .value
            .as_deref(),
        Some("original")
    );
    storage
        .recovery_sync(
            &matcher,
            "tx",
            Some(Update {
                expected: 1,
                value: None,
            }),
        )
        .await
        .unwrap();
    assert!(storage
        .recovery_sync(&matcher, "tx", put(0, "original"))
        .await
        .is_err());
    std::env::remove_var("RECOVERY_SERVICE_KEYS");
    stop_app(app).await;
}
