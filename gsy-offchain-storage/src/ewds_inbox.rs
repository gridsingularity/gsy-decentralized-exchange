use crate::{db::DatabaseWrapper, ewds_event_handler::handle_event};
use anyhow::{ensure, Result};
use mongodb::bson::{doc, Document};
use primitives::ewds::{dto::EwdsEventEnvelope, is_invalid_event, EwdsEventType};
use serde_json::Value;
use tokio::time::{sleep, Duration};

// Each subscribed topic already has one ordered worker. Save its head before
// applying it; keep only an ID tombstone after the idempotent handler succeeds.
async fn drain(db: &DatabaseWrapper, topic: &str) -> Result<()> {
    let inbox = db.collection::<Document>("ewds_ingress");
    let Some(head) = inbox.find_one(doc! {"_id": topic}).await? else {
        return Ok(());
    };
    let event: EwdsEventEnvelope<Value> = serde_json::from_str(head.get_str("payload")?)?;
    let done = doc! {"_id": {"topic":topic, "event":&event.event_id}};
    if inbox.find_one(done.clone()).await?.is_none() {
        let id = event.event_id.clone();
        if let Err(error) = handle_event(db, event).await {
            if !is_invalid_event(&error) {
                return Err(error);
            }
            tracing::warn!(topic, %id, "Discarding malformed event: {error:#}");
        }
        inbox
            .update_one(done, doc! {"$setOnInsert":{"done":true}})
            .upsert(true)
            .await?;
    }
    inbox
        .delete_one(doc! {"_id":topic,"event_id":head.get_str("event_id")?})
        .await?;
    Ok(())
}

async fn process(
    db: &DatabaseWrapper,
    topic: &str,
    event: Option<&EwdsEventEnvelope<Value>>,
) -> Result<()> {
    drain(db, topic).await?;
    let Some(event) = event else { return Ok(()) };
    let inbox = db.collection::<Document>("ewds_ingress");
    if inbox
        .find_one(doc! {"_id":{"topic":topic,"event":&event.event_id}})
        .await?
        .is_some()
    {
        return Ok(());
    }
    let payload = serde_json::to_string(event)?;
    let result = inbox
        .update_one(
            doc! {"_id":topic},
            doc! {"$setOnInsert":{"event_id":&event.event_id,"payload":payload}},
        )
        .upsert(true)
        .await?;
    ensure!(
        result.upserted_id.is_some(),
        "Another event is pending for {topic}"
    );
    drain(db, topic).await
}

pub(crate) async fn recover(
    db: &DatabaseWrapper,
    topic: EwdsEventType,
    event: Option<&EwdsEventEnvelope<Value>>,
) {
    let mut delay = Duration::from_secs(1);
    while let Err(error) = process(db, topic.as_str(), event).await {
        tracing::error!(%topic, "Retrying EWDS ingress: {error:#}");
        sleep(delay).await;
        delay = (2 * delay).min(Duration::from_secs(60));
    }
}
