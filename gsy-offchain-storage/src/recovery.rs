use crate::db::{DatabaseWrapper, DbRef};
use actix_web::{web, HttpResponse};
use anyhow::Result;
use mongodb::bson::{self, doc};
use primitives::recovery::{EncryptedPacket, JournalEntry, JournalRequest, ServiceKey};

pub enum Failure {
    Unauthorized,
    Invalid,
    Storage(anyhow::Error),
}

pub async fn sync(
    db: &DatabaseWrapper,
    packet: EncryptedPacket,
) -> Result<EncryptedPacket, Failure> {
    let keys: std::collections::HashMap<String, String> =
        serde_json::from_str(&std::env::var("RECOVERY_SERVICE_KEYS").unwrap_or_default())
            .map_err(|_| Failure::Unauthorized)?;
    let secret = keys.get(&packet.service).ok_or(Failure::Unauthorized)?;
    if keys
        .values()
        .filter(|key| key.eq_ignore_ascii_case(secret))
        .count()
        != 1
    {
        return Err(Failure::Unauthorized);
    }
    let service_key =
        ServiceKey::new(&packet.service, secret).map_err(|_| Failure::Unauthorized)?;
    let request = service_key
        .decrypt_request(&packet)
        .map_err(|_| Failure::Unauthorized)?;
    if chrono::Utc::now().timestamp().abs_diff(request.issued_at) > 120
        || request.scope.is_empty()
        || request.scope.len() > 200
        || request
            .update
            .as_ref()
            .is_some_and(|update| !(0..i64::MAX).contains(&update.expected))
    {
        return Err(Failure::Invalid);
    }
    let entry = apply_journal_request(db, &packet.service, request)
        .await
        .map_err(Failure::Storage)?;
    service_key
        .encrypt_response(&packet, &entry)
        .map_err(Failure::Storage)
}

async fn apply_journal_request(
    db: &DatabaseWrapper,
    service: &str,
    request: JournalRequest,
) -> Result<JournalEntry> {
    let records = db.collection::<JournalEntry>("service_recovery");
    let id = format!("{service}:{}", request.scope);
    if let Some(update) = request.update {
        let value = bson::to_bson(&update.value)?;
        if update.expected == 0 {
            records
                .update_one(
                    doc! {"_id": &id},
                    doc! {"$setOnInsert": {"revision": 1_i64, "value": value}},
                )
                .upsert(true)
                .await?;
        } else {
            records
                .update_one(
                    doc! {"_id": &id, "revision": update.expected},
                    doc! {"$inc": {"revision": 1_i64}, "$set": {"value": value}},
                )
                .await?;
        }
    }
    // Keep an empty entry's revision: replaying an old write must not recreate it.
    Ok(records
        .find_one(doc! {"_id": id})
        .await?
        .unwrap_or_default())
}

pub async fn http(db: DbRef, packet: web::Json<EncryptedPacket>) -> HttpResponse {
    match sync(&db, packet.into_inner()).await {
        Ok(reply) => HttpResponse::Ok().json(reply),
        Err(Failure::Unauthorized) => HttpResponse::Unauthorized().finish(),
        Err(Failure::Invalid) => HttpResponse::BadRequest().finish(),
        Err(Failure::Storage(error)) => {
            tracing::error!("Recovery journal unavailable: {error:#}");
            HttpResponse::ServiceUnavailable().finish()
        }
    }
}
