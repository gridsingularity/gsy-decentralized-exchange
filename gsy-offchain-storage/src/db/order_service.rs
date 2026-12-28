use crate::db::{pending_events::UnresolvedEvent, DatabaseWrapper};
use anyhow::Result;
use chrono::{DateTime, Utc};
use futures::TryStreamExt;
use mongodb::bson::{doc, Bson};
use mongodb::options::IndexOptions;
use mongodb::results::UpdateResult;
use mongodb::{bson, Collection, IndexModel};
use primitives::db_api_schema::orders::{DbOrderSchema, FlexibilityOrderSchema, OrderStatus};
use primitives::db_api_schema::tariff::TariffSchema;
use std::collections::HashMap;
use std::ops::Deref;

fn build_order_identifier_filter(id: &Bson) -> mongodb::bson::Document {
    match id {
        Bson::String(order_id) => doc! {
            "$or": [
                { "_id": Bson::String(order_id.clone()) },
                { "order_id": order_id.clone() }
            ]
        },
        _ => doc! { "_id": id.clone() },
    }
}

/// Create the indexes required by the Order Book Storage. Per D3.2 section 5.4,
/// `created_by`, `market_id` and `time_slot` are indexed to accelerate
/// queries that filter bids/offers for an asset, market or time slot.
pub async fn init_orders(db: &DatabaseWrapper) -> Result<()> {
    let controller = db.orders();
    controller
        .create_index(
            IndexModel::builder()
                .keys(doc! {"order_id": 1})
                .options(IndexOptions::builder().unique(true).build())
                .build(),
        )
        .await?;
    for key in ["created_by", "market_id", "time_slot"] {
        controller
            .create_index(IndexModel::builder().keys(doc! {key: 1}).build())
            .await?;
    }
    controller
        .create_index(
            IndexModel::builder()
                .keys(doc! {"placement.block": 1, "placement.log": 1})
                .options(IndexOptions::builder()
                    .partial_filter_expression(doc! {"indexed_placement": true}).build())
                .build(),
        )
        .await?;
    controller
        .create_index(
            IndexModel::builder()
                .keys(doc! {"expiry_notification_batch": 1})
                .options(IndexOptions::builder().sparse(true).build())
                .build(),
        )
        .await?;
    Ok(())
}

pub async fn init_flexibility_orders(db: &DatabaseWrapper) -> Result<()> {
    let controller = db.flexibility_orders();
    controller
        .create_index(
            IndexModel::builder()
                .keys(doc! {"order_id": 1})
                .options(IndexOptions::builder().unique(true).build())
                .build(),
        )
        .await?;
    Ok(())
}

pub async fn init_tariffs(db: &DatabaseWrapper) -> Result<()> {
    let controller = db.tariffs();
    controller
        .create_index(
            IndexModel::builder()
                .keys(doc! {"tariff_name": 1})
                .options(IndexOptions::builder().unique(true).build())
                .build(),
        )
        .await?;
    Ok(())
}

#[repr(transparent)]
pub struct OrderService(pub Collection<DbOrderSchema>);

impl OrderService {
    /// Legacy imports may create records, but must never replace listener-owned state.
    pub async fn import_orders(
        &self,
        orders: Vec<DbOrderSchema>,
    ) -> mongodb::error::Result<HashMap<usize, Bson>> {
        let mut inserted_ids = HashMap::new();
        for (index, order) in orders.into_iter().enumerate() {
            inserted_ids.insert(index, self.0.insert_one(order).await?.inserted_id);
        }
        Ok(inserted_ids)
    }

    /// The first chain placement supersedes an import. Replays must not rewind lifecycle state.
    pub async fn record_placement(&self, order: &DbOrderSchema, position: (u64, u64)) -> Result<()> {
        let mut placement = bson::to_document(order)?;
        placement.insert("indexed_placement", true);
        placement.insert("placement", doc! {
            "block": i64::try_from(position.0)?, "log": i64::try_from(position.1)?
        });
        self.0
            .update_one(
                doc! {"order_id": &order.order_id},
                vec![doc! {"$replaceWith": {"$cond": [
                    {"$eq": ["$indexed_placement", true]}, "$$ROOT",
                    {"$mergeObjects": ["$$ROOT", {"$literal": placement}]}
                ]}}],
            )
            .upsert(true)
            .await?;
        Ok(())
    }

    /// TradeMatched links an already-placed residual to the order it partially filled.
    pub async fn inherit_placement(&self, parent: &str, residual: &str) -> Result<()> {
        let rows = self.0.clone_with_type::<bson::Document>();
        let parent = rows
            .find_one(doc! {"order_id": parent, "indexed_placement": true})
            .projection(doc! {"placement": 1})
            .await?
            .ok_or_else(|| UnresolvedEvent(format!("Missing indexed parent {parent}")))?;
        let result = rows
            .update_one(
                doc! {"order_id": residual, "indexed_placement": true},
                doc! {"$set": {"placement": parent.get_document("placement")?}},
            )
            .await?;
        if result.matched_count == 0 {
            return Err(UnresolvedEvent(format!("Missing indexed residual {residual}")).into());
        }
        Ok(())
    }

    #[tracing::instrument(name = "Fetching orders from database", skip(self))]
    pub async fn get_all_orders(&self) -> Result<Vec<DbOrderSchema>> {
        super::pending_events::ensure_ready(&self.0, None).await?;
        Ok(self.0.find(doc! {}).await?.try_collect().await?)
    }

    #[tracing::instrument(name = "Filter orders from database", skip(self))]
    pub async fn filter_orders(
        &self,
        market_id: Option<String>,
        start_time: Option<DateTime<Utc>>,
        end_time: Option<DateTime<Utc>>,
    ) -> Result<Vec<DbOrderSchema>> {
        self.query_orders(market_id, start_time, end_time, false)
            .await
    }

    pub async fn query_orders(
        &self,
        market_id: Option<String>,
        start_time: Option<DateTime<Utc>>,
        end_time: Option<DateTime<Utc>>,
        chain_only: bool,
    ) -> Result<Vec<DbOrderSchema>> {
        super::pending_events::ensure_ready(&self.0, market_id.as_deref()).await?;
        let mut filter_params = doc! {};
        if chain_only {
            filter_params.insert("indexed_placement", true);
        }
        if let Some(market_id) = market_id {
            filter_params.insert("market_id", market_id);
        }
        match (start_time, end_time) {
            (Some(start), Some(end)) => {
                filter_params.insert(
                    "time_slot",
                    doc! {
                        "$gte": bson::DateTime::from_chrono(start),
                        "$lt": bson::DateTime::from_chrono(end),
                    },
                );
            }
            (Some(start), None) => {
                filter_params.insert(
                    "time_slot",
                    doc! {"$gte": bson::DateTime::from_chrono(start)},
                );
            }
            (None, Some(end)) => {
                filter_params.insert("time_slot", doc! {"$lt": bson::DateTime::from_chrono(end)});
            }
            (None, None) => {}
        }

        let query = self.0.find(filter_params);
        let query = if chain_only {
            query.sort(doc! {"placement.block": 1, "placement.log": 1})
        } else {
            query
        };
        Ok(query.await?.try_collect().await?)
    }

    #[tracing::instrument(
        name = "Saving orders to database",
        skip(self, orders_schema),
        fields(orders_schema = ?orders_schema)
    )]
    pub async fn insert_orders(
        &self,
        orders_schema: Vec<DbOrderSchema>,
    ) -> Result<HashMap<usize, Bson>> {
        let mut upserted_ids = HashMap::new();

        for (index, order_schema) in orders_schema.into_iter().enumerate() {
            let order_id = order_schema.order_id.clone();
            let order_doc = bson::to_document(&order_schema)?;

            match self
                .0
                .update_one(
                    doc! { "order_id": order_id.clone() },
                    doc! { "$set": order_doc },
                )
                .upsert(true)
                .await
            {
                Ok(db_result) => {
                    upserted_ids.insert(
                        index,
                        db_result
                            .upserted_id
                            .unwrap_or_else(|| Bson::String(order_id.clone())),
                    );
                }
                Err(e) => {
                    tracing::error!("Failed to execute query: {:?}", e);
                    return Err(anyhow::Error::from(e));
                }
            }
        }

        Ok(upserted_ids)
    }

    #[tracing::instrument(name = "Fetching order by id from database", skip(self, id))]
    pub async fn get_order_by_id(&self, id: &Bson) -> Result<Option<DbOrderSchema>> {
        let filter = build_order_identifier_filter(id);
        match self.0.find_one(filter).await {
            Ok(doc) => Ok(doc),
            Err(e) => {
                tracing::error!("Failed to execute query: {:?}", e);
                Err(anyhow::Error::from(e))
            }
        }
    }

    #[tracing::instrument(name = "Update order status by id", skip(self, id, status))]
    pub async fn update_order_status_by_id(
        &self,
        id: &Bson,
        status: OrderStatus,
        status_updated_at: DateTime<Utc>,
    ) -> Result<UpdateResult> {
        let filter = build_order_identifier_filter(id);
        match self
            .0
            .update_one(
                filter,
                doc! {"$set": {
                    "status": bson::to_bson(&status)?,
                    "status_updated_at": bson::DateTime::from_chrono(status_updated_at),
                }},
            )
            .await
        {
            Ok(doc) => Ok(doc),
            Err(e) => {
                tracing::error!("Failed to execute query: {:?}", e);
                Err(anyhow::Error::from(e))
            }
        }
    }

    /// Record a match fill without resetting executed orders or replay timestamps.
    pub async fn mark_filled(
        &self,
        order_id: &str,
        partially_filled: bool,
        block_timestamp: DateTime<Utc>,
    ) -> Result<()> {
        let status = if partially_filled {
            OrderStatus::PartiallyFilled
        } else {
            OrderStatus::Filled
        };
        self.0.update_one(
            doc! {
                "order_id": order_id,
                // A delayed match event may arrive after market closure.
                "status": {"$in": [bson::to_bson(&OrderStatus::Submitted)?, bson::to_bson(&OrderStatus::Expired)?]},
            },
            doc! {"$set": {
                "status": bson::to_bson(&status)?,
                "status_updated_at": bson::DateTime::from_chrono(block_timestamp),
            }},
        ).await?;
        let order = self
            .get_order_by_id(&Bson::String(order_id.to_string()))
            .await?;
        anyhow::ensure!(
            order.is_some_and(
                |order| order.status == status || order.status == OrderStatus::Executed
            ),
            "Cannot fill missing or conflicting order {}",
            order_id
        );
        Ok(())
    }

    /// Complete a consumed order only, preserving the timestamp on event retries.
    pub async fn mark_executed(
        &self,
        order_id: &str,
        block_timestamp: DateTime<Utc>,
    ) -> Result<()> {
        self.0.update_one(
            doc! {
                "order_id": order_id,
                "status": {"$in": [bson::to_bson(&OrderStatus::Filled)?, bson::to_bson(&OrderStatus::PartiallyFilled)?]},
            },
            doc! {"$set": {
                "status": bson::to_bson(&OrderStatus::Executed)?,
                "status_updated_at": bson::DateTime::from_chrono(block_timestamp),
            }},
        ).await?;
        let order = self
            .get_order_by_id(&Bson::String(order_id.to_string()))
            .await?;
        anyhow::ensure!(
            order.is_some_and(|order| order.status == OrderStatus::Executed),
            "Cannot complete missing or unfilled order {}",
            order_id
        );
        Ok(())
    }

    #[tracing::instrument(name = "Expire open orders in closed market", skip(self))]
    pub async fn expire_market_orders(
        &self,
        market_id: &str,
        block_timestamp: DateTime<Utc>,
        notify: bool,
    ) -> Result<()> {
        const BATCH_SIZE: i64 = 100;
        let submitted = doc! {"market_id": market_id, "status": bson::to_bson(&OrderStatus::Submitted)?};
        let mut fields = doc! {
            "status": bson::to_bson(&OrderStatus::Expired)?,
            "status_updated_at": bson::DateTime::from_chrono(block_timestamp),
        };
        if !notify {
            self.0.update_many(submitted, doc! {"$set": fields}).await?;
            return Ok(());
        }
        loop {
            let ids: Vec<_> = self.0.find(submitted.clone()).limit(BATCH_SIZE).await?
                .map_ok(|order| order.order_id).try_collect().await?;
            if ids.is_empty() {
                return Ok(());
            }
            // Each updated order records its batch in the status write. A partial
            // update can be resumed without guessing which orders actually expired.
            fields.insert("expiry_notification_batch", uuid::Uuid::new_v4().to_string());
            let mut filter = submitted.clone();
            filter.insert("order_id", doc! {"$in": ids});
            self.0.update_many(filter, doc! {"$set": fields.clone()}).await?;
        }
    }
}

impl From<&DatabaseWrapper> for OrderService {
    fn from(db: &DatabaseWrapper) -> Self {
        OrderService(db.collection("orders"))
    }
}

impl Deref for OrderService {
    type Target = Collection<DbOrderSchema>;
    fn deref(&self) -> &Self::Target {
        &self.0
    }
}

#[repr(transparent)]
pub struct FlexibilityOrderService(pub Collection<FlexibilityOrderSchema>);

impl FlexibilityOrderService {
    #[tracing::instrument(name = "Saving flexibility orders", skip(self, orders))]
    pub async fn insert_orders(
        &self,
        orders: Vec<FlexibilityOrderSchema>,
    ) -> Result<HashMap<usize, Bson>> {
        Ok(self.0.insert_many(orders).await?.inserted_ids)
    }

    #[tracing::instrument(name = "Fetching all flexibility orders", skip(self))]
    pub async fn get_all_orders(&self) -> Result<Vec<FlexibilityOrderSchema>> {
        Ok(self.0.find(doc! {}).await?.try_collect().await?)
    }
}

impl From<&DatabaseWrapper> for FlexibilityOrderService {
    fn from(db: &DatabaseWrapper) -> Self {
        FlexibilityOrderService(db.collection("flexibility_orders"))
    }
}

impl Deref for FlexibilityOrderService {
    type Target = Collection<FlexibilityOrderSchema>;
    fn deref(&self) -> &Self::Target {
        &self.0
    }
}

#[repr(transparent)]
pub struct TariffService(pub Collection<TariffSchema>);

impl TariffService {
    #[tracing::instrument(name = "Saving tariff", skip(self, tariff))]
    pub async fn insert(&self, tariff: TariffSchema) -> Result<TariffSchema> {
        self.0.insert_one(tariff.clone()).await?;
        Ok(tariff)
    }

    #[tracing::instrument(name = "Fetching all tariffs", skip(self))]
    pub async fn get_all(&self) -> Result<Vec<TariffSchema>> {
        Ok(self.0.find(doc! {}).await?.try_collect().await?)
    }
}

impl From<&DatabaseWrapper> for TariffService {
    fn from(db: &DatabaseWrapper) -> Self {
        TariffService(db.collection("tariffs"))
    }
}

impl Deref for TariffService {
    type Target = Collection<TariffSchema>;
    fn deref(&self) -> &Self::Target {
        &self.0
    }
}
