use crate::db::DbRef;
use actix_web::{HttpResponse, Responder, web::Json, web::Query};
use gsy_offchain_primitives::db_api_schema::price_limits::MarketPriceLimitsSchema;
use serde::Deserialize;

#[derive(Deserialize)]
pub struct PriceLimitsParameters {
    market_id: Option<String>,
    community_name: Option<String>,
    start_time: Option<u32>,
    end_time: Option<u32>,
}

pub async fn post_price_limits(
    limits: Json<Vec<MarketPriceLimitsSchema>>,
    db: DbRef,
) -> impl Responder {
    match db.get_ref().price_limits().upsert(limits.to_vec()).await {
        Ok(count) => HttpResponse::Ok().json(count),
        Err(e) => {
            tracing::error!("Failed to save price limits: {:?}", e);
            HttpResponse::InternalServerError().finish()
        }
    }
}

pub async fn get_price_limits(db: DbRef, params: Query<PriceLimitsParameters>) -> impl Responder {
    match db
        .get_ref()
        .price_limits()
        .filter(
            params.market_id.clone(),
            params.community_name.clone(),
            params.start_time,
            params.end_time,
        )
        .await
    {
        Ok(limits) => HttpResponse::Ok().json(limits),
        Err(e) => {
            tracing::error!("Failed to execute query: {:?}", e);
            HttpResponse::InternalServerError().finish()
        }
    }
}
