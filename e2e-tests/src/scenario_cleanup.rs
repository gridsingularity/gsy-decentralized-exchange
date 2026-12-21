use mongodb::{
    bson::{doc, Document},
    Database,
};

pub async fn clear(db: &Database) -> mongodb::error::Result<()> {
    // Services stay running between scenarios. Their journal revisions, listener
    // checkpoints and delivery queues must outlive the fixtures they process.
    for collection in [
        "orders",
        "trades",
        "clearing_results",
        "markets",
        "measurement_points",
        "timeseries",
        "communities",
        "sites",
        "facilities",
        "assets",
        "pilot_sites",
        "id_mapping",
        "flexibility_orders",
        "tariffs",
        "market_roles",
    ] {
        db.collection::<Document>(collection)
            .delete_many(doc! {})
            .await?;
    }
    tracing::info!("Cleared scenario data, preserving service state and indexes");
    Ok(())
}
