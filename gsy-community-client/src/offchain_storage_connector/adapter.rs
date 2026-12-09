use crate::constants::INTER_COMMUNITY_MARKET_NAME;
use crate::inter_community::inter_community_market_id;
use crate::time_utils::get_current_timestamp_in_secs;
use crate::topology::ExternalCommunityTopology;
use crate::types::{ExternalForecast, ExternalMeasurement};
use blake2_rfc::blake2b::blake2b;
use gsy_offchain_primitives::MarketType;
use gsy_offchain_primitives::db_api_schema::market::{AreaTopologySchema, MarketTopologySchema};
use gsy_offchain_primitives::db_api_schema::orders::{DbOrderSchema, Order, OrderStatus};
use gsy_offchain_primitives::db_api_schema::price_limits::MarketPriceLimitsSchema;
use gsy_offchain_primitives::db_api_schema::profiles::{ForecastSchema, MeasurementSchema};
use gsy_offchain_primitives::utils::{h256_to_string, read_env_or, string_to_h256};
use reqwest::Client;
use reqwest::header::{HeaderMap, HeaderValue};
use subxt::utils::H256;
use tracing::{error, info};
use uuid::Uuid;

const RESIDUAL_ENERGY_TOLERANCE_KWH: f64 = 1e-9;

/// How many forecast/measurement points go into a single POST to the off-chain storage.
/// A full day-ahead ingest for one community is ~8k points (~2.4 MB of JSON), which the
/// storage service rejects with HTTP 413 because actix caps a JSON payload at 2 MiB. At
/// ~300 bytes per point this chunk size keeps every request around 300 KB, far below that
/// limit. Storage upserts each point individually on (area_uuid, time_slot), so splitting
/// one body across several requests is safe and idempotent.
pub const FORWARD_CHUNK_SIZE: usize = 1000;

/// Build a reqwest client that sends the `x-api-key` header the off-chain storage now
/// requires, on every request. The key comes from the `API_KEY` env var (default
/// `fedecom_user`) and must match the storage service's configured key.
fn authorized_storage_client() -> Client {
    let api_key = read_env_or("API_KEY", "fedecom_user".to_string());
    let mut headers = HeaderMap::new();
    if let Ok(value) = HeaderValue::from_str(&api_key) {
        headers.insert("x-api-key", value);
    }
    Client::builder()
        .default_headers(headers)
        .build()
        .expect("Failed to build off-chain storage HTTP client")
}

/// Fixed, app-local namespace for the `Uuid::new_v5` community/area identity
/// derivation below. Any stable namespace works — v5 already differentiates purely by
/// the `name` bytes passed alongside it — this one has no meaning beyond being fixed.
const IDENTITY_NAMESPACE: Uuid = Uuid::NAMESPACE_OID;

pub fn generate_market_id(
    community_name: &str,
    market_type: MarketType,
    delivery_timestamp: u64,
) -> H256 {
    let mut buffer = Vec::new();
    buffer.extend_from_slice(community_name.as_bytes());
    buffer.extend_from_slice(market_type.as_str().as_bytes());
    buffer.extend_from_slice(&delivery_timestamp.to_be_bytes());
    H256(
        blake2b(32, &[], &buffer)
            .as_bytes()
            .try_into()
            .expect("hash is 32 bytes"),
    )
}

/// Deterministic community id, stable across both the ingestion and publish loops (and
/// across process restarts). This is the inter-community matching key
/// (`aggregation.rs::aggregate_net_import`, `community_id_from_uuid`), so it must be
/// derived the same way everywhere a community's identity is needed, instead of the
/// random `Uuid::new_v4()` a freshly created market used to get.
pub fn deterministic_community_uuid(community_name: &str) -> String {
    Uuid::new_v5(&IDENTITY_NAMESPACE, community_name.as_bytes()).to_string()
}

/// Deterministic area id, unique per `(community_name, area_name)` pair and stable
/// across calls.
pub fn deterministic_area_uuid(community_name: &str, area_name: &str) -> String {
    let name = format!("{community_name}:{area_name}");
    Uuid::new_v5(&IDENTITY_NAMESPACE, name.as_bytes()).to_string()
}

/// Deterministic area hash, mirroring [`generate_market_id`]'s construction. This is
/// the de-facto area matching key end-to-end (`create_input_orders`,
/// `plan_residual_replacement`), so a stored forecast's `area_hash` must match the
/// market's `area.area_hash` for the same `(community_name, area_name)` across both
/// loops.
pub fn deterministic_area_hash(community_name: &str, area_name: &str) -> H256 {
    let mut buffer = Vec::new();
    buffer.extend_from_slice(community_name.as_bytes());
    buffer.extend_from_slice(area_name.as_bytes());
    H256(
        blake2b(32, &[], &buffer)
            .as_bytes()
            .try_into()
            .expect("hash is 32 bytes"),
    )
}

/// Derive the deterministic `AreaTopologySchema` list for a community's assets.
///
/// This is the single definition of the `ExternalCommunityTopology -> Vec<AreaTopologySchema>`
/// mapping. It used to be written out twice — once here inside
/// [`build_new_market_topology`] and once inlined in `main.rs::ingest_forecasts_loop` — and
/// both copies had to agree exactly: a forecast is joined to its market area by
/// `area_uuid`/`area_hash`, so the smallest divergence between the two derivations silently
/// orphans every ingested forecast. Keeping one pure function called from both paths makes
/// that class of drift impossible.
pub fn deterministic_areas(community: &ExternalCommunityTopology) -> Vec<AreaTopologySchema> {
    community
        .areas
        .iter()
        .map(|area| AreaTopologySchema {
            area_uuid: deterministic_area_uuid(&community.community_name, &area.area_name),
            area_type: area.area_type.clone(),
            name: area.area_name.clone(),
            area_hash: h256_to_string(deterministic_area_hash(
                &community.community_name,
                &area.area_name,
            )),
        })
        .collect()
}

/// Build the `MarketTopologySchema` for a community/timeslot with fully deterministic
/// identity (community_uuid, market_id, per-area area_uuid/area_hash). Kept as a pure
/// function so the decoupled ingestion and publication loops derive identical ids and so
/// the derivation is unit-testable without a live storage server.
pub fn build_new_market_topology(
    community_topology: &ExternalCommunityTopology,
    time_slot: u64,
) -> MarketTopologySchema {
    MarketTopologySchema {
        community_name: community_topology.community_name.clone(),
        community_uuid: deterministic_community_uuid(&community_topology.community_name),
        market_id: h256_to_string(generate_market_id(
            &community_topology.community_name,
            MarketType::Spot,
            time_slot,
        )),
        time_slot: time_slot as u32,
        creation_time: get_current_timestamp_in_secs() as u32,
        community_areas: deterministic_areas(community_topology),
    }
}

#[derive(Clone, Debug)]
pub struct AreaMarketInfoAdapter {
    client: Client,
    internal_forecast_url: String,
    internal_measurements_url: String,
    internal_orders_url: String,
    pub internal_topology_url: String,
    pub internal_community_market_url: String,
    internal_price_limits_url: String,
}

impl AreaMarketInfoAdapter {
    pub fn new(host: Option<String>) -> Self {
        let hostname = host.unwrap_or_else(|| "http://gsy-orderbook:8080".to_string());
        AreaMarketInfoAdapter {
            client: authorized_storage_client(),
            internal_forecast_url: hostname.clone() + "/forecasts",
            internal_measurements_url: hostname.clone() + "/measurements",
            internal_orders_url: hostname.clone() + "/orders",
            internal_topology_url: hostname.clone() + "/market",
            internal_community_market_url: hostname.clone() + "/community-market",
            internal_price_limits_url: hostname.clone() + "/price-limits",
        }
    }

    /// Fetch the orders for market_id from the off-chain storage.
    pub async fn get_orders_for_market(&self, market_id: &str) -> Vec<DbOrderSchema> {
        let url = format!("{}?market_id={}", self.internal_orders_url, market_id);
        let response = match self.client.get(url).send().await {
            Ok(resp) if resp.status().is_success() => resp,
            Ok(resp) => {
                error!(
                    "Fetching market orders failed with status: {}",
                    resp.status()
                );
                return vec![];
            }
            Err(err) => {
                error!("Fetching market orders failed: {:?}", err);
                return vec![];
            }
        };
        response
            .json::<Vec<DbOrderSchema>>()
            .await
            .unwrap_or_else(|err| {
                error!("Failed to deserialize market orders response: {:?}", err);
                vec![]
            })
    }

    /// Fetch every forecast stored for a community within `[start_time, end_time]`, in one
    /// GET. Used by the order-publication loop, which no longer calls the forecasters
    /// itself; it reads whatever the ingestion loop has already persisted, so it stays
    /// resilient to forecaster downtime. Empty on error, mirroring [`Self::get_orders_for_market`].
    pub async fn get_forecasts_for_community(
        &self,
        community_uuid: &str,
        start_time: u64,
        end_time: u64,
    ) -> Vec<ForecastSchema> {
        let url = format!(
            "{}?community_uuid={}&start_time={}&end_time={}",
            self.internal_forecast_url, community_uuid, start_time, end_time
        );
        let response = match self.client.get(url).send().await {
            Ok(resp) if resp.status().is_success() => resp,
            Ok(resp) => {
                error!(
                    "Fetching community forecasts failed with status: {}",
                    resp.status()
                );
                return vec![];
            }
            Err(err) => {
                error!("Fetching community forecasts failed: {:?}", err);
                return vec![];
            }
        };
        response
            .json::<Vec<ForecastSchema>>()
            .await
            .unwrap_or_else(|err| {
                error!(
                    "Failed to deserialize community forecasts response: {:?}",
                    err
                );
                vec![]
            })
    }

    // Forward the forecast data to the internal API, in batches of at most
    // FORWARD_CHUNK_SIZE points per POST so a large ingest is not rejected wholesale with
    // HTTP 413. Every response status is checked: a non-2xx (or a transport failure) is
    // returned as an error and the remaining chunks are not sent, so a failed ingest can
    // never be mistaken for a successful one by the caller. An empty input sends nothing.
    pub async fn forward_forecast(
        &self,
        forecasts: Vec<ForecastSchema>,
    ) -> Result<(), reqwest::Error> {
        if forecasts.is_empty() {
            return Ok(());
        }
        for chunk in forecasts.chunks(FORWARD_CHUNK_SIZE) {
            self.client
                .post(&self.internal_forecast_url)
                .json(chunk)
                .send()
                .await?
                .error_for_status()?;
        }
        Ok(())
    }

    /// Store the price limits applied to each market, replacing a market's earlier record.
    pub async fn forward_price_limits(
        &self,
        limits: &[MarketPriceLimitsSchema],
    ) -> Result<(), reqwest::Error> {
        if limits.is_empty() {
            return Ok(());
        }
        self.client
            .post(&self.internal_price_limits_url)
            .json(limits)
            .send()
            .await?
            .error_for_status()?;
        Ok(())
    }

    // Forward the measurement data to the internal API. Same chunking and status checking
    // as [`Self::forward_forecast`]: at most FORWARD_CHUNK_SIZE points per POST, every
    // response status checked, the first failure returned and the rest not sent, and no
    // request at all for an empty input.
    pub async fn forward_measurement(
        &self,
        measurements: Vec<MeasurementSchema>,
    ) -> Result<(), reqwest::Error> {
        if measurements.is_empty() {
            return Ok(());
        }
        for chunk in measurements.chunks(FORWARD_CHUNK_SIZE) {
            self.client
                .post(&self.internal_measurements_url)
                .json(chunk)
                .send()
                .await?
                .error_for_status()?;
        }
        Ok(())
    }

    pub fn validate_forecast(&self, forecast: &ForecastSchema, seconds_since_epoch: u64) -> bool {
        forecast.energy_kwh != 0.0 && forecast.time_slot > seconds_since_epoch
    }

    /// `energy_kwh` is the meter's signed net flow (import minus export): positive is
    /// consumption, negative is net-exporting production (e.g. a PV meter). A negative
    /// reading is therefore valid and must reach storage; only non-finite values (`NaN`,
    /// `inf`) are rejected, since those would poison downstream penalty arithmetic.
    pub fn validate_measurement(
        &self,
        measurement: &MeasurementSchema,
        seconds_since_epoch: u64,
    ) -> bool {
        measurement.energy_kwh.is_finite() && measurement.time_slot <= seconds_since_epoch
    }

    pub fn convert_forecast_to_internal_schema(
        &self,
        forecast: &ExternalForecast,
        area_hash: String,
    ) -> ForecastSchema {
        ForecastSchema {
            area_uuid: forecast.area_uuid.clone(),
            area_hash: area_hash.clone(),
            community_uuid: forecast.community_uuid.clone(),
            time_slot: forecast.time_slot,
            creation_time: forecast.creation_time,
            energy_kwh: forecast.energy_kwh,
            confidence: forecast.confidence,
        }
    }

    pub fn convert_measurement_to_internal_schema(
        &self,
        measurement: &ExternalMeasurement,
        area_hash: String,
    ) -> MeasurementSchema {
        MeasurementSchema {
            area_uuid: measurement.area_uuid.clone(),
            area_hash: area_hash.clone(),
            community_uuid: measurement.community_uuid.clone(),
            time_slot: measurement.time_slot,
            creation_time: measurement.creation_time,
            energy_kwh: measurement.energy_kwh,
            metering_point: None,
        }
    }

    pub async fn get_existing_market_topology(
        &self,
        community_market_url: String,
    ) -> Vec<MarketTopologySchema> {
        let response = match self.client.get(community_market_url).send().await {
            Ok(resp) if resp.status().is_success() => resp,
            _ => return vec![],
        };
        response
            .json::<Vec<MarketTopologySchema>>()
            .await
            .unwrap_or_else(|err| {
                error!("Failed to deserialize market topology response: {:?}", err);
                vec![]
            })
    }

    pub async fn get_or_create_market_topology(
        &self,
        topology: Vec<ExternalCommunityTopology>,
        time_slot: u64,
    ) -> Vec<MarketTopologySchema> {
        let mut market_topologies: Vec<MarketTopologySchema> = vec![];
        for community_topology in topology {
            let community_market_url = format!(
                "{}?community_name={}&start_time={}&end_time={}",
                self.internal_community_market_url,
                community_topology.community_name,
                time_slot,
                time_slot
            );
            let market_topology_res = self
                .get_existing_market_topology(community_market_url)
                .await;
            if !market_topology_res.is_empty() {
                market_topologies.push(market_topology_res.get(0).unwrap().clone());
            } else {
                let new_market = build_new_market_topology(&community_topology, time_slot);
                let topology_resp = self
                    .client
                    .post(&self.internal_topology_url)
                    .json(&new_market)
                    .send()
                    .await;

                match topology_resp {
                    Ok(_) => market_topologies.push(new_market.clone()),
                    Err(error) => {
                        info!(
                            "New topology creation failed with error: {}",
                            error.to_string()
                        );
                    }
                }
            }
        }
        market_topologies
    }

    /// Upsert the single inter-community market for a timeslot. Its id is
    /// community-independent, so this must be called once per timeslot, outside any
    /// per-community loop; storage-side dedup is keyed on `market_id`.
    pub async fn get_or_create_inter_community_market(
        &self,
        time_slot: u64,
    ) -> Option<MarketTopologySchema> {
        let community_market_url = format!(
            "{}?community_name={}&start_time={}&end_time={}",
            self.internal_community_market_url, INTER_COMMUNITY_MARKET_NAME, time_slot, time_slot
        );
        let existing = self
            .get_existing_market_topology(community_market_url)
            .await;
        if let Some(market) = existing.into_iter().next() {
            return Some(market);
        }
        let new_market = MarketTopologySchema {
            community_name: INTER_COMMUNITY_MARKET_NAME.to_string(),
            community_uuid: Uuid::new_v4().to_string(),
            market_id: h256_to_string(inter_community_market_id(time_slot)),
            time_slot: time_slot as u32,
            creation_time: get_current_timestamp_in_secs() as u32,
            community_areas: vec![],
        };
        match self
            .client
            .post(&self.internal_topology_url)
            .json(&new_market)
            .send()
            .await
        {
            Ok(_) => Some(new_market),
            Err(error) => {
                info!(
                    "Inter-community market creation failed with error: {}",
                    error.to_string()
                );
                None
            }
        }
    }
}

/// Parse an off-chain order `_id` (a `0x`-prefixed 32-byte hex string) into an `H256`.
fn parse_order_hash(id: &str) -> Option<H256> {
    let hex = id.strip_prefix("0x")?;
    if hex.len() != 64 || !hex.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        return None;
    }
    Some(string_to_h256(id.to_string()))
}

/// Plan the replacement of `trader`'s open orders for a single market.
///
/// Given `open_orders` (everything currently stored for the market) and the `forecasts`
/// about to be published for it, returns:
/// - the on-chain hashes of `trader`'s open orders that should be deleted first, and
/// - the forecasts adjusted so each one carries over its area's residual (still-open)
///   energy instead of the raw forecast value.
///
/// For every forecast whose area already has open orders of the matching side (bid for
/// consumption, offer for generation), those orders are scheduled for deletion and the
/// forecast energy is replaced by their summed residual energy. A partially-traded order
/// is therefore replaced rather than re-inflated to the full forecast, and a fully-traded
/// one is dropped (no replacement order). Forecasts for areas without an existing open
/// order keep their forecast energy (first publication for that area).
pub fn plan_residual_replacement(
    open_orders: &[DbOrderSchema],
    trader: &str,
    forecasts: Vec<ForecastSchema>,
) -> (Vec<H256>, Vec<ForecastSchema>) {
    let mut hashes_to_delete: Vec<H256> = Vec::new();
    let mut adjusted_forecasts: Vec<ForecastSchema> = Vec::new();

    for mut forecast in forecasts {
        let is_bid = forecast.energy_kwh > 0.0;
        let mut residual_energy = 0.0;
        let mut matched_existing = false;

        for open_order in open_orders {
            if open_order.status != OrderStatus::Open {
                continue;
            }
            // Match the order to this forecast's area and side, and only the trader's own.
            let component = match (&open_order.order, is_bid) {
                (Order::Bid(bid), true) if bid.buyer == trader => &bid.bid_component,
                (Order::Offer(offer), false) if offer.seller == trader => &offer.offer_component,
                _ => continue,
            };
            if component.area_uuid != forecast.area_hash {
                continue;
            }
            residual_energy += component.energy;
            matched_existing = true;
            if let Some(hash) = parse_order_hash(&open_order._id) {
                hashes_to_delete.push(hash);
            }
        }

        if matched_existing {
            // Carry over the residual energy; skip publishing if nothing is left to trade.
            if residual_energy <= RESIDUAL_ENERGY_TOLERANCE_KWH {
                continue;
            }
            forecast.energy_kwh = if is_bid {
                residual_energy
            } else {
                -residual_energy
            };
        }
        adjusted_forecasts.push(forecast);
    }

    (hashes_to_delete, adjusted_forecasts)
}
