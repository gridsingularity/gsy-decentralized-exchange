use super::DatabaseWrapper;
use anyhow::{Context, Result};
use mongodb::{
    bson::{doc, Document},
    options::ReturnDocument,
    IndexModel,
};
use primitives::ewds::EwdsEventType;
use serde::Deserialize;

const OUTBOX: &str = "ewds_notification_outbox";

#[derive(Deserialize)]
pub(crate) struct Notification {
    #[serde(rename = "_id")]
    pub key: String,
    pub event_id: String,
    pub event_type: EwdsEventType,
    pub payload: String,
}

pub(super) async fn init(db: &DatabaseWrapper) -> Result<()> {
    db.collection::<Document>(OUTBOX)
        .create_index(
            IndexModel::builder()
                .keys(doc! {"pending": 1, "sequence": 1})
                .build(),
        )
        .await?;
    Ok(())
}

pub(crate) async fn enqueue(
    db: &DatabaseWrapper,
    key: &str,
    event_id: &str,
    event_type: EwdsEventType,
    payload: &str,
) -> Result<()> {
    // The listener enqueues sequentially. Wall clocks and ObjectIds do not order
    // writes across a process restart within the same second. Sequence gaps are OK.
    let counter = db
        .collection::<Document>("ewds_notification_counters")
        .find_one_and_update(doc! {"_id": "sequence"}, doc! {"$inc": {"value": 1_i64}})
        .upsert(true)
        .return_document(ReturnDocument::After)
        .await?
        .context("Missing notification sequence")?;
    db.collection::<Document>(OUTBOX)
        .update_one(
            doc! {"_id": key},
            doc! {
                "$setOnInsert": {"event_id": event_id, "event_type": event_type.as_str(),
                    "payload": payload, "pending": true, "sequence": counter.get_i64("value")?}
            },
        )
        .upsert(true)
        .await?;
    Ok(())
}

pub(crate) async fn next(db: &DatabaseWrapper) -> Result<Option<Notification>> {
    Ok(db
        .collection::<Notification>(OUTBOX)
        .find_one(doc! {"pending": true})
        .sort(doc! {"sequence": 1})
        .await?)
}

pub(crate) async fn delivered(db: &DatabaseWrapper, key: &str) -> Result<()> {
    // Keep the unique source key so replay cannot re-enqueue an acknowledged snapshot.
    db.collection::<Document>(OUTBOX)
        .update_one(
            doc! {"_id": key},
            doc! {"$set": {"pending": false}, "$unset": {"payload": ""}},
        )
        .await?;
    Ok(())
}
