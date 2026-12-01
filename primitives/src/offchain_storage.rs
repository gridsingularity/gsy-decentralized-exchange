use crate::db_api_schema::grid_topology::EnergyCommunitySchema;
use crate::db_api_schema::market::MarketSchema;
use crate::db_api_schema::orders::DbOrderSchema;
use crate::db_api_schema::profiles::{MeasurementPointSchema, MeasurementSchema};
use crate::db_api_schema::trades::DbTradeSchema;
use crate::ewds::dto::{
    EwdsClearingResultDto, EwdsCommunityDto, EwdsFacilityDto, EwdsMarketDto, EwdsMeasurementDto,
    EwdsOrderDto, EwdsTradeDto, FacilityMarketValidationRequest, FacilityMarketValidationResult,
    IdMappingDto, TimeseriesDto,
};
use crate::ewds::{format_response_body, EwdsClient, EwdsOperation};
use crate::utils::{
    bytes16_to_hex, hex_to_bytes16, rfc3339_to_datetime, validate_offchain_actor_id,
};
use anyhow::{anyhow, Context, Result};
use async_trait::async_trait;
use chrono::{DateTime, Utc};
use reqwest::Client;
use serde::de::DeserializeOwned;
use serde::Deserialize;
use std::collections::HashMap;
use std::env;
use tracing::info;

/// EWDS gateway response timeout used for every capability on this client.
const EWDS_TIMEOUT_MS: u64 = 60_000;

#[derive(Deserialize, Debug, Clone, Copy, PartialEq, Eq, Default)]
#[serde(rename_all = "lowercase")]
pub enum OffchainStorageTransport {
    #[default]
    Http,
    Ewds,
}

impl OffchainStorageTransport {
    pub fn from_env() -> Self {
        if env::var("OFFCHAIN_STORAGE_TRANSPORT")
            .map(|value| value.eq_ignore_ascii_case("ewds"))
            .unwrap_or(false)
        {
            Self::Ewds
        } else {
            Self::Http
        }
    }
}

#[async_trait]
pub trait CommunityProvider: Send + Sync {
    async fn fetch_communities(&self) -> Result<Vec<EnergyCommunitySchema>>;
}

pub struct OffchainStorageClient {
    transport: OffchainStorageTransport,
    offchain_storage_url: String,
    http_client: Client,
    consumer_client_id_env: String,
    consumer_client_id_default: String,
}

impl OffchainStorageClient {
    pub fn new(
        transport: OffchainStorageTransport,
        offchain_storage_url: impl Into<String>,
        consumer_client_id_env: impl Into<String>,
        consumer_client_id_default: impl Into<String>,
    ) -> Self {
        Self {
            transport,
            offchain_storage_url: offchain_storage_url.into(),
            http_client: Client::new(),
            consumer_client_id_env: consumer_client_id_env.into(),
            consumer_client_id_default: consumer_client_id_default.into(),
        }
    }

    pub fn from_env(consumer_client_id_env: &str, consumer_client_id_default: &str) -> Self {
        Self::new(
            OffchainStorageTransport::from_env(),
            env::var("OFFCHAIN_STORAGE_URL")
                .unwrap_or_else(|_| "http://gsy-offchain-storage:8080".to_string()),
            consumer_client_id_env,
            consumer_client_id_default,
        )
    }

    fn ewds_client(&self) -> EwdsClient {
        EwdsClient::from_env(
            self.consumer_client_id_env.as_str(),
            self.consumer_client_id_default.as_str(),
            EWDS_TIMEOUT_MS,
        )
    }

    fn endpoint_url(&self, path: &str) -> String {
        format!(
            "{}/{}",
            self.offchain_storage_url.trim_end_matches('/'),
            path
        )
    }

    async fn fetch_communities_via_http(&self) -> Result<Vec<EnergyCommunitySchema>> {
        let url = self.endpoint_url("communities");
        let response = self.http_client.get(&url).send().await?;
        let status = response.status();
        if !status.is_success() {
            let body = response.text().await.unwrap_or_default();
            return Err(anyhow!(
                "Failed to fetch communities from '{}': HTTP {}{}",
                url,
                status,
                format_response_body(&body)
            ));
        }

        response
            .json::<Vec<EwdsCommunityDto>>()
            .await
            .with_context(|| format!("Failed to deserialize communities from '{}'", url))?
            .into_iter()
            .map(EnergyCommunitySchema::try_from)
            .collect()
    }

    async fn fetch_communities_via_ewds(&self) -> Result<Vec<EnergyCommunitySchema>> {
        let communities: Vec<EwdsCommunityDto> = self
            .ewds_client()
            .query(EwdsOperation::CommunitiesQuery, serde_json::json!({}))
            .await?;

        communities
            .into_iter()
            .map(EnergyCommunitySchema::try_from)
            .collect()
    }

    pub async fn fetch_facility_owner_mapping(&self) -> Result<HashMap<String, String>> {
        let facilities: Vec<EwdsFacilityDto> = match self.transport {
            OffchainStorageTransport::Ewds => {
                info!("Fetching facilities via EWDS transport");
                self.ewds_client()
                    .query(EwdsOperation::FacilitiesQuery, serde_json::json!({}))
                    .await?
            }
            OffchainStorageTransport::Http => {
                let url = self.endpoint_url("facilities");
                info!("Fetching facilities for {}", url);

                let response = self.http_client.get(&url).send().await?;
                if !response.status().is_success() {
                    return Err(anyhow!(
                        "Failed to fetch facilities. HTTP {}",
                        response.status()
                    ));
                }
                response.json().await?
            }
        };

        let mapping: HashMap<String, String> = facilities
            .into_iter()
            .map(|f| (f.facility_id, f.owner_id))
            .collect();
        info!("returning mapping {:?}", mapping.clone());
        Ok(mapping)
    }

    /// Eligibility failures are results; unavailable or invalid responses are errors.
    pub async fn validate_facility_markets(
        &self,
        requests: &[FacilityMarketValidationRequest],
    ) -> Result<Vec<FacilityMarketValidationResult>> {
        if requests.is_empty() {
            return Ok(Vec::new());
        }
        let results: Vec<FacilityMarketValidationResult> = match self.transport {
            OffchainStorageTransport::Ewds => {
                self.ewds_client()
                    .query(
                        EwdsOperation::FacilitiesValidate,
                        serde_json::to_value(requests)?,
                    )
                    .await?
            }
            OffchainStorageTransport::Http => {
                let response = self
                    .http_client
                    .post(self.endpoint_url("facilities/validate"))
                    .timeout(std::time::Duration::from_millis(EWDS_TIMEOUT_MS))
                    .json(requests)
                    .send()
                    .await?;
                let status = response.status();
                if !status.is_success() {
                    let body = response.text().await.unwrap_or_default();
                    return Err(anyhow!(
                        "Facility validation failed: HTTP {}{}",
                        status,
                        format_response_body(&body)
                    ));
                }
                response
                    .json()
                    .await
                    .context("Invalid facility validation response")?
            }
        };
        anyhow::ensure!(
            results.len() == requests.len() && results.iter().zip(requests).all(|(result, request)| {
                result.facility_id == request.facility_id
                    && result.market_id == request.market_id
                    && result.eligible == result.reason.is_none()
            }),
            "Facility validation response does not match the requested pairs or eligibility reasons"
        );
        Ok(results)
    }

    pub async fn fetch_onchain_id(&self, offchain_id: &str) -> Result<String> {
        let offchain_id = validate_offchain_actor_id(offchain_id)?;
        let mapping: IdMappingDto = match self.transport {
            OffchainStorageTransport::Ewds => {
                info!("Fetching onchain_id via EWDS transport");
                let mut response: Vec<IdMappingDto> = self
                    .ewds_client()
                    .query(
                        EwdsOperation::IdsQuery,
                        serde_json::json!({"offchain_id": offchain_id}),
                    )
                    .await?;
                response.pop().ok_or_else(|| {
                    anyhow!("No id mapping returned for offchain_id {}", offchain_id)
                })?
            }
            OffchainStorageTransport::Http => {
                let url = self.endpoint_url("ids");
                let response = self
                    .http_client
                    .post(&url)
                    .query(&[("offchain_id", &offchain_id)])
                    .send()
                    .await?;
                if !response.status().is_success() {
                    return Err(anyhow!(
                        "Failed to fetch onchain_id. HTTP {}",
                        response.status()
                    ));
                }
                response.json::<IdMappingDto>().await?
            }
        };

        if validate_offchain_actor_id(&mapping.offchain_id)? != offchain_id {
            return Err(anyhow!(
                "ID service returned a mapping for a different facility"
            ));
        }
        let bytes = hex_to_bytes16(&mapping.onchain_id)
            .filter(|bytes| *bytes != [0; 16])
            .ok_or_else(|| anyhow!("Invalid on-chain ID returned for facility {}", offchain_id))?;
        Ok(bytes16_to_hex(bytes))
    }

    /// Returns the market with this ID, or `None` if the storage has none yet.
    pub async fn fetch_market(&self, market_id: &str) -> Result<Option<MarketSchema>> {
        match self.transport {
            OffchainStorageTransport::Ewds => {
                let markets: Vec<EwdsMarketDto> = self
                    .ewds_client()
                    .query(
                        EwdsOperation::MarketsQuery,
                        serde_json::json!({"market_id": market_id}),
                    )
                    .await?;
                markets
                    .into_iter()
                    .next()
                    .map(MarketSchema::try_from)
                    .transpose()
            }
            OffchainStorageTransport::Http => {
                let url = self.endpoint_url("market");
                let response = self
                    .http_client
                    .get(&url)
                    .query(&[("market_id", market_id)])
                    .send()
                    .await?;
                if response.status() == reqwest::StatusCode::NOT_FOUND {
                    return Ok(None);
                }
                if !response.status().is_success() {
                    return Err(anyhow!(
                        "Failed to fetch market. HTTP {}",
                        response.status()
                    ));
                }
                MarketSchema::try_from(response.json::<EwdsMarketDto>().await?).map(Some)
            }
        }
    }

    pub async fn recovery_sync(
        &self,
        credential: &crate::recovery::Credential,
        scope: &str,
        update: Option<crate::recovery::Update>,
    ) -> Result<crate::recovery::Entry> {
        use crate::recovery::{Command, Entry, Packet};
        let request = credential.seal(
            &Command {
                issued_at: Utc::now().timestamp(),
                scope: scope.into(),
                update: update.clone(),
            },
            None,
        )?;
        let reply: Packet = match self.transport {
            OffchainStorageTransport::Http => {
                self.http_client
                    .post(self.endpoint_url("recovery"))
                    .json(&request)
                    .timeout(std::time::Duration::from_secs(60))
                    .send()
                    .await?
                    .error_for_status()?
                    .json()
                    .await?
            }
            OffchainStorageTransport::Ewds => {
                let mut replies: Vec<Packet> = self
                    .ewds_client()
                    .query(EwdsOperation::RecoverySync, serde_json::to_value(&request)?)
                    .await?;
                anyhow::ensure!(replies.len() == 1, "Expected one recovery reply");
                replies.pop().unwrap()
            }
        };
        let entry: Entry = credential.open(&reply, Some(&request.nonce))?;
        if let Some(update) = update {
            anyhow::ensure!(
                Some(entry.revision) == update.expected.checked_add(1)
                    && entry.value == update.value,
                "Recovery revision conflict; reload before retrying"
            );
        }
        Ok(entry)
    }

    pub async fn fetch_clearing_results(
        &self,
        market_id: &str,
    ) -> Result<Vec<EwdsClearingResultDto>> {
        match self.transport {
            OffchainStorageTransport::Ewds => {
                info!("Fetching clearing_results via EWDS transport");
                self.ewds_client()
                    .query(
                        EwdsOperation::ClearingResultsQuery,
                        serde_json::json!({"market_id": market_id}),
                    )
                    .await
            }
            OffchainStorageTransport::Http => {
                let url = self.endpoint_url("clearing-results");
                let response = self
                    .http_client
                    .get(&url)
                    .query(&[("market_id", market_id)])
                    .send()
                    .await?;
                if !response.status().is_success() {
                    return Err(anyhow!(
                        "Failed to fetch clearing_results. HTTP {}",
                        response.status()
                    ));
                }
                Ok(response.json().await?)
            }
        }
    }

    pub async fn fetch_trades(
        &self,
        market_id: Option<&str>,
        start_time: Option<DateTime<Utc>>,
        end_time: Option<DateTime<Utc>>,
    ) -> Result<Vec<DbTradeSchema>> {
        self.query_trades(market_id, start_time, end_time, false)
            .await
    }

    pub async fn fetch_indexed_trades(
        &self,
        start: DateTime<Utc>,
        end: DateTime<Utc>,
    ) -> Result<Vec<DbTradeSchema>> {
        self.query_trades(None, Some(start), Some(end), true).await
    }

    pub async fn pending_verification_slots(&self) -> Result<Vec<u64>> {
        let markets: Vec<EwdsMarketDto> = self
            .query_records(
                EwdsOperation::MarketsQuery,
                serde_json::json!({"verificationPending": true}),
                "markets",
                &[("verification_pending", "true".into())],
            )
            .await?;
        markets
            .into_iter()
            .map(|market| {
                crate::utils::datetime_to_epoch(
                    &MarketSchema::try_from(market)?.delivery_start_time,
                )
            })
            .collect()
    }

    async fn query_trades(
        &self,
        market_id: Option<&str>,
        start_time: Option<DateTime<Utc>>,
        end_time: Option<DateTime<Utc>>,
        chain_only: bool,
    ) -> Result<Vec<DbTradeSchema>> {
        let mut ewds_payload = serde_json::Map::new();
        let mut http_query = Vec::new();
        if chain_only {
            ewds_payload.insert("chainOnly".into(), true.into());
            http_query.push(("chain_only", "true".into()));
        }
        if let Some(market_id) = market_id {
            ewds_payload.insert("marketId".to_string(), market_id.into());
            http_query.push(("market_id", market_id.to_string()));
        }
        if let Some(start_time) = start_time {
            ewds_payload.insert("startTime".to_string(), start_time.to_rfc3339().into());
            http_query.push(("start_time", start_time.to_rfc3339()));
        }
        if let Some(end_time) = end_time {
            ewds_payload.insert("endTime".to_string(), end_time.to_rfc3339().into());
            http_query.push(("end_time", end_time.to_rfc3339()));
        }

        let trades: Vec<EwdsTradeDto> = self
            .query_records(
                EwdsOperation::TradesQuery,
                ewds_payload.into(),
                "trades",
                &http_query,
            )
            .await?;
        trades.into_iter().map(DbTradeSchema::try_from).collect()
    }

    /// Orders of `market_id` whose time slot lies in `[start_time, end_time)`.
    pub async fn fetch_orders(
        &self,
        market_id: &str,
        start_time: DateTime<Utc>,
        end_time: DateTime<Utc>,
    ) -> Result<Vec<DbOrderSchema>> {
        let orders: Vec<EwdsOrderDto> = self
            .query_records(
                EwdsOperation::OrdersQuery,
                serde_json::json!({
                    "marketId": market_id,
                    "startTime": start_time.to_rfc3339(),
                    "endTime": end_time.to_rfc3339(),
                }),
                "orders",
                &[
                    ("market_id", market_id.to_string()),
                    ("start_time", start_time.to_rfc3339()),
                    ("end_time", end_time.to_rfc3339()),
                ],
            )
            .await?;
        orders.into_iter().map(DbOrderSchema::try_from).collect()
    }

    async fn query_records<T: DeserializeOwned>(
        &self,
        operation: EwdsOperation,
        ewds_payload: serde_json::Value,
        path: &str,
        http_query: &[(&str, String)],
    ) -> Result<Vec<T>> {
        match self.transport {
            OffchainStorageTransport::Ewds => {
                info!("Fetching {} via EWDS transport", path);
                self.ewds_client().query(operation, ewds_payload).await
            }
            OffchainStorageTransport::Http => {
                let url = self.endpoint_url(path);
                info!("Fetching {} for {}", path, url);
                let response = self.http_client.get(&url).query(http_query).send().await?;
                if !response.status().is_success() {
                    return Err(anyhow!(
                        "Failed to fetch {}. HTTP {}",
                        path,
                        response.status()
                    ));
                }
                Ok(response.json().await?)
            }
        }
    }

    /// Measurements whose time slot lies in `[start_time, end_time]`.
    pub async fn fetch_measurements(
        &self,
        start_time: DateTime<Utc>,
        end_time: DateTime<Utc>,
    ) -> Result<Vec<MeasurementSchema>> {
        match self.transport {
            OffchainStorageTransport::Ewds => {
                info!("Fetching measurements via EWDS transport");
                let measurements: Vec<EwdsMeasurementDto> = self
                    .ewds_client()
                    .query(
                        EwdsOperation::MeasurementsQuery,
                        serde_json::json!({
                            "startTime": start_time.to_rfc3339(),
                            "endTime": end_time.to_rfc3339(),
                        }),
                    )
                    .await?;
                measurements
                    .into_iter()
                    .map(MeasurementSchema::try_from)
                    .collect()
            }
            OffchainStorageTransport::Http => {
                self.fetch_measurements_via_http(start_time, end_time).await
            }
        }
    }

    /// Joins the measurement points with their timeseries values in the range.
    async fn fetch_measurements_via_http(
        &self,
        start_time: DateTime<Utc>,
        end_time: DateTime<Utc>,
    ) -> Result<Vec<MeasurementSchema>> {
        let points_url = self.endpoint_url("measurement-points");
        info!("Fetching measurement points for {}", points_url);
        let points_response = self
            .http_client
            .get(&points_url)
            .query(&[("type", "Measurement")])
            .send()
            .await?;
        if !points_response.status().is_success() {
            return Err(anyhow!(
                "Failed to fetch measurement points. HTTP {}",
                points_response.status()
            ));
        }
        let points_by_id = points_response
            .json::<Vec<MeasurementPointSchema>>()
            .await?
            .into_iter()
            .map(|point| (point.measurement_id.clone(), point))
            .collect::<HashMap<_, _>>();

        let timeseries_url = self.endpoint_url("timeseries");
        info!("Fetching timeseries for {}", timeseries_url);
        let timeseries_response = self
            .http_client
            .get(&timeseries_url)
            .query(&[
                ("start_time", start_time.to_rfc3339()),
                ("end_time", end_time.to_rfc3339()),
            ])
            .send()
            .await?;
        if !timeseries_response.status().is_success() {
            return Err(anyhow!(
                "Failed to fetch timeseries. HTTP {}",
                timeseries_response.status()
            ));
        }
        let timeseries = timeseries_response.json::<Vec<TimeseriesDto>>().await?;

        Ok(timeseries
            .into_iter()
            .filter_map(|value| {
                let point = points_by_id.get(&value.measurement_point)?;
                let time_slot = rfc3339_to_datetime(&value.timestamp).ok()?;
                Some(MeasurementSchema {
                    facility_id: point.asset_name.clone(),
                    community_uuid: point.datasource_name.clone().unwrap_or_default(),
                    time_slot,
                    creation_time: time_slot,
                    energy_kwh: point.signed_energy_kwh(value.value),
                })
            })
            .collect())
    }
}

#[async_trait]
impl CommunityProvider for OffchainStorageClient {
    async fn fetch_communities(&self) -> Result<Vec<EnergyCommunitySchema>> {
        match self.transport {
            OffchainStorageTransport::Http => self.fetch_communities_via_http().await,
            OffchainStorageTransport::Ewds => self.fetch_communities_via_ewds().await,
        }
    }
}
