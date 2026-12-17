use crate::db::DatabaseWrapper;
use anyhow::{Context, Result};
use chrono::{DateTime, Utc};
use futures::TryStreamExt;
use mongodb::bson::{self, doc, Bson};
use mongodb::options::IndexOptions;
use mongodb::{Collection, IndexModel};
use primitives::db_api_schema::trades::{
    ClearingResultSchema, DbTradeSchema, MarketRoleSchema, TradeStatus,
};
use std::collections::HashMap;
use std::ops::Deref;

/// Match details must agree when the on-chain confirmation is replayed.
fn trade_identity_filter(trade: &DbTradeSchema) -> Result<mongodb::bson::Document> {
    Ok(doc! {
        "trade_uuid": &trade.trade_uuid,
        "seller": &trade.seller,
        "buyer": &trade.buyer,
        "market_id": &trade.market_id,
        "offer_hash": &trade.offer_hash,
        "bid_hash": &trade.bid_hash,
        "residual_offer_id": mongodb::bson::to_bson(&trade.residual_offer_id)?,
        "residual_bid_id": mongodb::bson::to_bson(&trade.residual_bid_id)?,
        "parameters.selected_energy_kWh": trade.parameters.selected_energy_kWh,
        "parameters.energy_rate": trade.parameters.energy_rate,
    })
}

/// Trade indexes per D3.2 section 5.3: `buyer`, `seller`, `market_id` and
/// `creation_time` accelerate per-asset / per-market / time-range lookups;
/// `status_updated_at` backs the verdict-time window of the guarantees-of-origin query.
pub async fn init_trades(db: &DatabaseWrapper) -> Result<()> {
    let controller = db.trades();
    controller
        .create_index(
            IndexModel::builder()
                .keys(doc! {"trade_uuid": 1})
                .options(IndexOptions::builder().unique(true).build())
                .build(),
        )
        .await?;
    for key in [
        "buyer",
        "seller",
        "market_id",
        "creation_time",
        "status_updated_at",
    ] {
        controller
            .create_index(IndexModel::builder().keys(doc! {key: 1}).build())
            .await?;
    }
    controller
        .create_index(
            IndexModel::builder()
                .keys(doc! {"verification_pending": 1, "market_id": 1})
                .options(
                    IndexOptions::builder()
                        .partial_filter_expression(doc! {"verification_pending": true})
                        .build(),
                )
                .build(),
        )
        .await?;
    Ok(())
}

pub async fn init_clearing_results(db: &DatabaseWrapper) -> Result<()> {
    let controller = db.clearing_results();
    controller
        .create_index(IndexModel::builder().keys(doc! {"market_id": 1}).build())
        .await?;
    Ok(())
}

pub async fn init_market_roles(db: &DatabaseWrapper) -> Result<()> {
    let controller = db.market_roles();
    controller
        .create_index(
            IndexModel::builder()
                .keys(doc! {"role_name": 1})
                .options(IndexOptions::builder().unique(true).build())
                .build(),
        )
        .await?;
    Ok(())
}

#[repr(transparent)]
pub struct TradeService(pub Collection<DbTradeSchema>);

impl TradeService {
    /// Index a match included in a block without overwriting details or later statuses.
    /// The listener does not wait for a confirmation depth.
    pub async fn record_match(
        &self,
        mut trade: DbTradeSchema,
        block_timestamp: DateTime<Utc>,
    ) -> Result<()> {
        trade.status = TradeStatus::Matched;
        trade.status_updated_at = Some(block_timestamp);
        let identity = trade_identity_filter(&trade)?;
        // A conflicting snapshot cannot match this filter; the unique trade_uuid
        // index then rejects its insertion instead of replacing the existing trade.
        self.0
            .update_one(
                identity,
                // Missing means import-only. $min initializes true but preserves
                // false if this match is replayed after DeliveryVerified.
                doc! {"$setOnInsert": mongodb::bson::to_document(&trade)?, "$min": {"verification_pending": true}},
            )
            .upsert(true)
            .await
            .with_context(|| {
                format!(
                    "Failed to index match for trade {} with matching details",
                    trade.trade_uuid
                )
            })?;

        Ok(())
    }

    pub async fn mark_penalized(
        &self,
        trade_id: &str,
        block_timestamp: DateTime<Utc>,
    ) -> Result<()> {
        self.0.update_one(
            doc! {"trade_uuid": trade_id, "status": mongodb::bson::to_bson(&TradeStatus::Matched)?},
            doc! {"$set": {
                "status": mongodb::bson::to_bson(&TradeStatus::Penalized)?,
                "status_updated_at": bson::DateTime::from_chrono(block_timestamp),
            }},
        )
        .await?;
        let trade = self.0.find_one(doc! {"trade_uuid": trade_id}).await?;
        anyhow::ensure!(
            trade.is_some_and(|trade| trade.status == TradeStatus::Penalized),
            "Cannot penalize missing or unconfirmed trade {}",
            trade_id
        );
        Ok(())
    }

    /// Verification completes the orders but must not replace a trade's penalty verdict.
    pub async fn mark_executed(
        &self,
        trade_id: &str,
        block_timestamp: DateTime<Utc>,
    ) -> Result<()> {
        self.0.update_one(
            doc! {"trade_uuid": trade_id, "status": mongodb::bson::to_bson(&TradeStatus::Matched)?},
            doc! {"$set": {
                "status": mongodb::bson::to_bson(&TradeStatus::Executed)?,
                "status_updated_at": bson::DateTime::from_chrono(block_timestamp),
            }},
        )
        .await?;
        let completed = self
            .0
            .update_one(
                doc! {"trade_uuid": trade_id, "status": {"$in": [
                    bson::to_bson(&TradeStatus::Executed)?, bson::to_bson(&TradeStatus::Penalized)?
                ]}},
                doc! {"$set": {"verification_pending": false}},
            )
            .await?;
        anyhow::ensure!(
            completed.matched_count == 1,
            "Cannot complete missing or unconfirmed trade {}",
            trade_id
        );
        Ok(())
    }

    #[tracing::instrument(name = "Fetching trades from database", skip(self))]
    pub async fn get_all_trades(&self) -> Result<Vec<DbTradeSchema>> {
        super::pending_events::ensure_ready(&self.0, None).await?;
        Ok(self.0.find(doc! {}).await?.try_collect().await?)
    }

    #[tracing::instrument(
        name = "Saving trades to database",
        skip(self, trade_schema),
        fields(trade_schema = ?trade_schema)
    )]
    pub async fn insert_trades(
        &self,
        trade_schema: Vec<DbTradeSchema>,
    ) -> Result<HashMap<usize, Bson>> {
        match self.0.insert_many(trade_schema).await {
            Ok(db_result) => Ok(db_result.inserted_ids),
            Err(e) => {
                tracing::error!("Failed to execute query: {:?}", e);
                Err(anyhow::Error::from(e))
            }
        }
    }

    /// Trades of `market_id` if set; otherwise trades of the markets whose
    /// `delivery_start_time` lies in `[start_time, end_time)`.
    #[tracing::instrument(name = "Filter trades by market", skip(self))]
    pub async fn filter_trades(
        &self,
        market_id: Option<String>,
        start_time: Option<DateTime<Utc>>,
        end_time: Option<DateTime<Utc>>,
    ) -> Result<Vec<DbTradeSchema>> {
        self.query_trades(market_id, start_time, end_time, false)
            .await
    }

    pub async fn query_trades(
        &self,
        market_id: Option<String>,
        start_time: Option<DateTime<Utc>>,
        end_time: Option<DateTime<Utc>>,
        chain_only: bool,
    ) -> Result<Vec<DbTradeSchema>> {
        super::pending_events::ensure_ready(&self.0, market_id.as_deref()).await?;
        let mut filter_params = doc! {};
        if chain_only {
            filter_params.insert("verification_pending", doc! {"$exists": true});
        }
        if let Some(market_id) = market_id {
            filter_params.insert("market_id", market_id);
        } else if start_time.is_some() || end_time.is_some() {
            let database = self.0.client().database(&self.0.namespace().db);
            let market_ids = DatabaseWrapper(database)
                .markets()
                .market_ids_by_delivery_start(start_time, end_time)
                .await?;
            filter_params.insert("market_id", doc! {"$in": market_ids});
        }

        match self.0.find(filter_params).await {
            Ok(cursor) => Ok(cursor.try_collect().await?),
            Err(e) => {
                tracing::error!("Failed to execute query: {:?}", e);
                Err(anyhow::Error::from(e))
            }
        }
    }

    /// Trades whose status last changed within `[start_time, end_time)` (end exclusive; no
    /// upper bound when `end_time` is `None`), optionally restricted to `status`.
    ///
    /// This windows on `status_updated_at` rather than the market's delivery slot: that says
    /// when the energy flowed, while the verdict arrives later and by a variable delay.
    /// Trades with no `status_updated_at` are excluded, which is every trade that never
    /// changed status after insertion, including all trades written before the field existed.
    #[tracing::instrument(name = "Filter trades by status change time", skip(self))]
    pub async fn filter_trades_by_status_change(
        &self,
        start_time: DateTime<Utc>,
        end_time: Option<DateTime<Utc>>,
        status: Option<TradeStatus>,
    ) -> Result<Vec<DbTradeSchema>> {
        super::pending_events::ensure_ready(&self.0, None).await?;
        let mut bounds = doc! {"$gte": bson::DateTime::from_chrono(start_time)};
        if let Some(end_time) = end_time {
            bounds.insert("$lt", bson::DateTime::from_chrono(end_time));
        }
        let mut filter_params = doc! {"status_updated_at": bounds};
        if let Some(status) = &status {
            filter_params.insert("status", mongodb::bson::to_bson(status)?);
        }

        match self.0.find(filter_params).await {
            Ok(cursor) => Ok(cursor.try_collect().await?),
            Err(e) => {
                tracing::error!("Failed to execute query: {:?}", e);
                Err(anyhow::Error::from(e))
            }
        }
    }
}

impl From<&DatabaseWrapper> for TradeService {
    fn from(db: &DatabaseWrapper) -> Self {
        TradeService(db.collection("trades"))
    }
}

impl Deref for TradeService {
    type Target = Collection<DbTradeSchema>;
    fn deref(&self) -> &Self::Target {
        &self.0
    }
}

#[repr(transparent)]
pub struct ClearingResultService(pub Collection<ClearingResultSchema>);

impl ClearingResultService {
    #[tracing::instrument(name = "Saving clearing result", skip(self, result))]
    pub async fn insert(&self, result: ClearingResultSchema) -> Result<ClearingResultSchema> {
        self.0.insert_one(result.clone()).await?;
        Ok(result)
    }

    #[tracing::instrument(name = "Fetching clearing result by market id", skip(self))]
    pub async fn get_by_market(&self, market_id: &str) -> Result<Vec<ClearingResultSchema>> {
        super::pending_events::ensure_ready(&self.0, Some(market_id)).await?;
        Ok(self
            .0
            .find(doc! {"market_id": market_id})
            .await?
            .try_collect()
            .await?)
    }
}

impl From<&DatabaseWrapper> for ClearingResultService {
    fn from(db: &DatabaseWrapper) -> Self {
        ClearingResultService(db.collection("clearing_results"))
    }
}

impl Deref for ClearingResultService {
    type Target = Collection<ClearingResultSchema>;
    fn deref(&self) -> &Self::Target {
        &self.0
    }
}

#[repr(transparent)]
pub struct MarketRoleService(pub Collection<MarketRoleSchema>);

impl MarketRoleService {
    #[tracing::instrument(name = "Saving market role", skip(self, role))]
    pub async fn insert(&self, role: MarketRoleSchema) -> Result<MarketRoleSchema> {
        self.0.insert_one(role.clone()).await?;
        Ok(role)
    }

    #[tracing::instrument(name = "Fetching market role by name", skip(self))]
    pub async fn get_by_name(&self, role_name: &str) -> Result<Option<MarketRoleSchema>> {
        Ok(self.0.find_one(doc! {"role_name": role_name}).await?)
    }

    #[tracing::instrument(name = "Fetching all market roles", skip(self))]
    pub async fn get_all(&self) -> Result<Vec<MarketRoleSchema>> {
        Ok(self.0.find(doc! {}).await?.try_collect().await?)
    }
}

impl From<&DatabaseWrapper> for MarketRoleService {
    fn from(db: &DatabaseWrapper) -> Self {
        MarketRoleService(db.collection("market_roles"))
    }
}

impl Deref for MarketRoleService {
    type Target = Collection<MarketRoleSchema>;
    fn deref(&self) -> &Self::Target {
        &self.0
    }
}
