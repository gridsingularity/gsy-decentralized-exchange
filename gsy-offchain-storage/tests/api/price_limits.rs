use crate::helpers::init_app;
use gsy_offchain_primitives::db_api_schema::price_limits::{
    GridPriceSource, MarketPriceLimitsSchema,
};

fn intra(market_id: &str, community_name: &str, time_slot: u32) -> MarketPriceLimitsSchema {
    MarketPriceLimitsSchema {
        market_id: market_id.to_string(),
        community_name: community_name.to_string(),
        time_slot,
        creation_time: time_slot - 10_800,
        min_rate: 0.06,
        max_rate: 0.124,
        injection: 0.06,
        energy: 0.124,
        grid: None,
        grid_source: None,
    }
}

fn inter(
    market_id: &str,
    community_name: &str,
    time_slot: u32,
    grid: f64,
    source: GridPriceSource,
) -> MarketPriceLimitsSchema {
    MarketPriceLimitsSchema {
        max_rate: ((0.124 + grid) * 1e4).round() / 1e4,
        grid: Some(grid),
        grid_source: Some(source),
        ..intra(market_id, community_name, time_slot)
    }
}

async fn post(address: &str, limits: &[MarketPriceLimitsSchema]) -> reqwest::Response {
    reqwest::Client::new()
        .post(format!("{address}/price-limits"))
        .json(limits)
        .send()
        .await
        .unwrap()
}

async fn get(address: &str, query: &str) -> Vec<MarketPriceLimitsSchema> {
    let response = reqwest::Client::new()
        .get(format!("{address}/price-limits?{query}"))
        .send()
        .await
        .unwrap();
    assert!(response.status().is_success());
    response.json().await.unwrap()
}

#[tokio::test]
async fn posted_price_limits_are_returned_by_market_id() {
    let app = init_app().await;
    let lugaggia = intra("market_lic", "LugaggiaInnovationCommunity", 1_796_817_600);
    let shared = inter("market_inter", "GaramèDistrict", 1_796_817_600, 0.0894, GridPriceSource::Dynamic);

    let response = post(&app.address, &[lugaggia.clone(), shared.clone()]).await;
    assert!(response.status().is_success());
    assert_eq!(response.json::<usize>().await.unwrap(), 2);

    assert_eq!(get(&app.address, "market_id=market_lic").await, vec![lugaggia]);
    assert_eq!(get(&app.address, "market_id=market_inter").await, vec![shared]);
    assert!(get(&app.address, "market_id=unknown").await.is_empty());
}

/// A community's inter-community ceiling changes when the dynamic price arrives after its
/// order was first priced with the constant one.
#[tokio::test]
async fn reposting_a_community_replaces_its_limits() {
    let app = init_app().await;
    let fallback = inter("market_inter", "GaramèDistrict", 1_796_817_600, 0.097, GridPriceSource::Constant);
    let dynamic = inter("market_inter", "GaramèDistrict", 1_796_817_600, 0.1647, GridPriceSource::Dynamic);

    post(&app.address, &[fallback]).await;
    post(&app.address, &[dynamic.clone()]).await;

    assert_eq!(get(&app.address, "market_id=market_inter").await, vec![dynamic]);
}

#[tokio::test]
async fn price_limits_are_filtered_by_community_and_time_window() {
    let app = init_app().await;
    let first = intra("lic_1", "LugaggiaInnovationCommunity", 1_796_817_600);
    let second = intra("lic_2", "LugaggiaInnovationCommunity", 1_796_818_500);
    let other = intra("gd_1", "GaramèDistrict", 1_796_817_600);
    post(&app.address, &[first.clone(), second.clone(), other.clone()]).await;

    let lugaggia = get(&app.address, "community_name=LugaggiaInnovationCommunity").await;
    assert_eq!(lugaggia, vec![first.clone(), second.clone()]);

    let slot = get(&app.address, "start_time=1796817600&end_time=1796817600").await;
    assert_eq!(slot, vec![first, other]);

    let later = get(
        &app.address,
        "community_name=LugaggiaInnovationCommunity&start_time=1796818500&end_time=1796819000",
    )
    .await;
    assert_eq!(later, vec![second]);

    assert_eq!(get(&app.address, "").await.len(), 3);
}

#[tokio::test]
async fn malformed_price_limits_are_rejected() {
    let app = init_app().await;
    let response = reqwest::Client::new()
        .post(format!("{}/price-limits", app.address))
        .json(&serde_json::json!([{ "market_id": "m", "min_rate": 0.06 }]))
        .send()
        .await
        .unwrap();
    assert!(response.status().is_client_error());
    assert!(get(&app.address, "").await.is_empty());
}

/// Each community in the inter-community market is priced from its own source.
#[tokio::test]
async fn inter_community_market_holds_one_record_per_community() {
    let app = init_app().await;
    let slot = 1_796_817_600;
    let dynamic = inter("market_inter", "GaramèDistrict", slot, 0.1647, GridPriceSource::Dynamic);
    let default = inter("market_inter", "NewCommunity", slot, 0.097, GridPriceSource::Constant);
    post(&app.address, &[dynamic.clone(), default.clone()]).await;

    let later = inter("market_inter", "NewCommunity", slot, 0.09, GridPriceSource::Constant);
    post(&app.address, &[later.clone()]).await;

    assert_eq!(get(&app.address, "market_id=market_inter").await, vec![dynamic, later.clone()]);
    assert_eq!(
        get(&app.address, "market_id=market_inter&community_name=NewCommunity").await,
        vec![later]
    );
}
