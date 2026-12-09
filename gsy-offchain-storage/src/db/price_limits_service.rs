use crate::db::DatabaseWrapper;
use crate::db::collection::{Coll, apply_time_window, in_time_window};
use anyhow::Result;
use gsy_offchain_primitives::db_api_schema::price_limits::MarketPriceLimitsSchema;
use mongodb::bson::doc;

pub struct PriceLimitsService(pub(crate) Coll<MarketPriceLimitsSchema>);

impl PriceLimitsService {
    /// Store each record, replacing what was stored for the same market and community. The
    /// inter-community market holds one record per participating community.
    #[tracing::instrument(name = "Saving market price limits to database", skip(self, limits))]
    pub async fn upsert(&self, limits: Vec<MarketPriceLimitsSchema>) -> Result<usize> {
        let count = limits.len();
        for record in limits {
            let market_id = record.market_id.clone();
            let community_name = record.community_name.clone();
            self.0
                .replace_one_upsert(
                    doc! {"market_id": &market_id, "community_name": &community_name},
                    record,
                    |stored| {
                        stored.market_id == market_id && stored.community_name == community_name
                    },
                )
                .await?;
        }
        Ok(count)
    }

    #[tracing::instrument(name = "Fetching market price limits from database", skip(self))]
    pub async fn filter(
        &self,
        market_id: Option<String>,
        community_name: Option<String>,
        start_time: Option<u32>,
        end_time: Option<u32>,
    ) -> Result<Vec<MarketPriceLimitsSchema>> {
        let mut filter_params = doc! {};
        if let Some(market_id) = &market_id {
            filter_params.insert("market_id", market_id);
        }
        if let Some(community_name) = &community_name {
            filter_params.insert("community_name", community_name);
        }
        apply_time_window(&mut filter_params, start_time, end_time);

        self.0
            .query(filter_params, |record| {
                market_id.as_ref().is_none_or(|id| &record.market_id == id)
                    && community_name
                        .as_ref()
                        .is_none_or(|name| &record.community_name == name)
                    && in_time_window(record.time_slot as u64, start_time, end_time)
            })
            .await
    }
}

impl From<&DatabaseWrapper> for PriceLimitsService {
    fn from(db: &DatabaseWrapper) -> Self {
        PriceLimitsService(db.coll("price_limits", |store| store.price_limits.clone()))
    }
}
