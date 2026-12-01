use crate::db::{DatabaseWrapper, DbRef};
use actix_web::{web, HttpResponse};
use anyhow::Result;
use mongodb::bson::{self, doc};
use primitives::recovery::{Command, Credential, Entry, Packet};

pub enum Failure {
    Unauthorized,
    Invalid,
    Storage(anyhow::Error),
}

pub async fn sync(db: &DatabaseWrapper, packet: Packet) -> Result<Packet, Failure> {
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
    let credential = Credential::new(&packet.service, secret).map_err(|_| Failure::Unauthorized)?;
    let cmd: Command = credential
        .open(&packet, None)
        .map_err(|_| Failure::Unauthorized)?;
    if chrono::Utc::now().timestamp().abs_diff(cmd.issued_at) > 120
        || cmd.scope.is_empty()
        || cmd.scope.len() > 200
        || cmd
            .update
            .as_ref()
            .is_some_and(|u| !(0..i64::MAX).contains(&u.expected))
    {
        return Err(Failure::Invalid);
    }
    let entry = apply(db, &packet.service, cmd)
        .await
        .map_err(Failure::Storage)?;
    credential
        .seal(&entry, Some(&packet.nonce))
        .map_err(Failure::Storage)
}

async fn apply(db: &DatabaseWrapper, service: &str, cmd: Command) -> Result<Entry> {
    let records = db.collection::<Entry>("service_recovery");
    let id = format!("{service}:{}", cmd.scope);
    if let Some(update) = cmd.update {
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

pub async fn http(db: DbRef, packet: web::Json<Packet>) -> HttpResponse {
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
