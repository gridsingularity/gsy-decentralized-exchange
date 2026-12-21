use primitives::recovery::{EncryptedPacket, JournalEntry, ServiceKey};
use std::{collections::HashMap, sync::Mutex};
use wiremock::{
    matchers::{method, path},
    Mock, MockServer, Request, ResponseTemplate,
};

/// Simulate storage restart boundaries without coupling the EVM suites to MongoDB.
pub async fn mount_journal(server: &MockServer, service: &'static str, interrupt_match: bool) {
    let key = "a7".repeat(32);
    std::env::set_var("RECOVERY_SERVICE_ID", service);
    std::env::set_var("RECOVERY_SERVICE_KEY", &key);
    let service_key = ServiceKey::new(service, &key).unwrap();
    let state = Mutex::new((HashMap::<String, JournalEntry>::new(), 0));
    Mock::given(method("POST"))
        .and(path("/recovery"))
        .respond_with(move |req: &Request| {
            let packet: EncryptedPacket = req.body_json().unwrap();
            let request = service_key.decrypt_request(&packet).unwrap();
            let mut guard = state.lock().unwrap();
            let (records, fault) = &mut *guard;
            let entry = records.entry(request.scope).or_default();
            if let Some(update) = request.update {
                if interrupt_match && *fault == 1 {
                    // The transaction was mined, but its completion wasn't saved.
                    *fault = 2;
                    return ResponseTemplate::new(503);
                }
                if update.expected == entry.revision {
                    entry.value = update.value;
                    entry.revision += 1;
                }
                if interrupt_match && *fault == 0 {
                    // The intent was saved, but the writer never saw the acknowledgement.
                    *fault = 1;
                    return ResponseTemplate::new(503);
                }
            }
            ResponseTemplate::new(200)
                .set_body_json(service_key.encrypt_response(&packet, entry).unwrap())
        })
        .mount(server)
        .await;
}
