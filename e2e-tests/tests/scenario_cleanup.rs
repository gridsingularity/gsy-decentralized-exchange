#[path = "../src/scenario_cleanup.rs"]
mod cleanup;

use mongodb::{
    bson::{doc, Document},
    Client,
};

#[tokio::test]
#[ignore = "requires MongoDB at MONGO_URL"]
async fn cleanup_preserves_the_running_matchers_revision() {
    let client = Client::with_uri_str(std::env::var("MONGO_URL").unwrap())
        .await
        .unwrap();
    let db = client.database(&format!("e2e_cleanup_{}", uuid::Uuid::new_v4().simple()));
    let orders = db.collection::<Document>("orders");
    let journal = db.collection::<Document>("service_recovery");
    journal
        .insert_one(doc! {"_id": "matcher:matches", "revision": 1_i64})
        .await
        .unwrap();

    for revision in 1_i64..=4 {
        orders.insert_one(doc! {"_id": "fixture"}).await.unwrap();
        cleanup::clear(&db).await.unwrap();
        assert_eq!(orders.count_documents(doc! {}).await.unwrap(), 0);
        let next = journal
            .update_one(
                doc! {"_id": "matcher:matches", "revision": revision},
                doc! {"$inc": {"revision": 1_i64}},
            )
            .await
            .unwrap();
        assert_eq!(
            next.modified_count, 1,
            "lost journal at scenario {revision}"
        );
    }
    db.drop().await.unwrap();
}
