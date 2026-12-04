use primitives::ewds::dto::EwdsFacilityDto;
use crate::certificates::query::{guarantees_of_origin, validate_window};
use crate::db::DatabaseWrapper;
use anyhow::{anyhow, Result};
use chrono::{DateTime, Utc};
use futures::future::{join, join_all};
use primitives::db_api_schema::profiles::{MeasurementPointType, MeasurementSchema};
use primitives::ewds::channel::{
    route_request_by_operation, EwdsChannelPoller, EwdsChannelPollerConfig,
};
use primitives::ewds::dto::{
    EwdsClearingResultDto, EwdsCommunityDto, EwdsErrorPayload, EwdsInboundMessage, EwdsMarketDto,
    EwdsMeasurementDto, EwdsOrderDto, EwdsRequestEnvelope, EwdsResponseEnvelope,
    EwdsSendMessageDto, EwdsTradeDto, FacilityMarketValidationRequest, IdMappingDto,
};
use primitives::ewds::{
    client_id_for_suffix, env_var, ewds_rate_limit_backoff_ms, format_response_body,
    is_rate_limited_response, is_transient_gateway_response, parse_gateway_delivery_summary,
    remember_id, EwdsEventTopicConfig, EwdsEventType, EwdsOperation, EwdsTopicConfig,
};
use primitives::utils::{
    normalize_uuid, opt_rfc3339_to_datetime, validate_offchain_actor_id,
};
use reqwest::Client;
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet, VecDeque};
use std::ops::Range;
use std::time::{Instant, SystemTime};
use tokio::sync::mpsc::UnboundedReceiver;
use tokio::time::{sleep, Duration};
use tracing::{error, info, warn};

#[derive(Clone)]
pub struct EwdsHandlerConfig {
    pub enabled: bool,
    pub gateway_url: String,
    pub request_fqcn: String,
    pub response_fqcn: String,
    pub event_publish_fqcn: String,
    pub event_subscribe_fqcn: String,
    pub event_topics: EwdsEventTopicConfig,
    pub topic_owner: String,
    pub topic_version: String,
    pub request_client_id: String,
    pub topics: EwdsTopicConfig,
    pub poll_interval_ms: u64,
    pub event_poll_interval_ms: u64,
    pub request_batch_size: u32,
    pub response_send_timeout_ms: u64,
    /// Requests published longer ago than this are skipped: their senders have stopped waiting
    /// for a response.
    pub request_max_age_ms: u64,
}

impl EwdsHandlerConfig {
    pub fn from_env() -> Self {
        let enabled = std::env::var("EWDS_ENABLE_HANDLER")
            .map(|value| {
                let normalized = value.to_ascii_lowercase();
                normalized == "1" || normalized == "true" || normalized == "yes"
            })
            .unwrap_or(false);

        let poll_interval_ms = std::env::var("EWDS_HANDLER_POLL_INTERVAL_MS")
            .ok()
            .and_then(|value| value.parse::<u64>().ok())
            .unwrap_or(1_000);
        let event_poll_interval_ms = std::env::var("EWDS_EVENT_POLL_INTERVAL_MS")
            .ok()
            .and_then(|value| value.parse::<u64>().ok())
            .unwrap_or(1_000);

        let request_batch_size = std::env::var("EWDS_HANDLER_BATCH_SIZE")
            .ok()
            .and_then(|value| value.parse::<u32>().ok())
            .unwrap_or(100);
        let response_send_timeout_ms = std::env::var("EWDS_RESPONSE_TIMEOUT_MS")
            .ok()
            .and_then(|value| value.parse::<u64>().ok())
            .unwrap_or(60_000);

        let request_fqcn = env_var("EWDS_REQUEST_SUBSCRIBE_FQCN")
            .or_else(|| env_var("EWDS_REQUEST_FQCN"))
            .unwrap_or_else(|| "gsy.intelligent.requests.sub".to_string());
        let response_fqcn = env_var("EWDS_RESPONSE_PUBLISH_FQCN")
            .or_else(|| env_var("EWDS_RESPONSE_FQCN"))
            .unwrap_or_else(|| "gsy.intelligent.responses.pub".to_string());
        let event_publish_fqcn = env_var("EWDS_EVENT_PUBLISH_FQCN")
            .unwrap_or_else(|| "gsy.intelligent.events.pub".to_string());
        let event_subscribe_fqcn = env_var("EWDS_EVENT_SUBSCRIBE_FQCN")
            .unwrap_or_else(|| "gsy.intelligent.events.sub".to_string());

        Self {
            enabled,
            gateway_url: std::env::var("EWDS_GATEWAY_URL")
                .unwrap_or_else(|_| "http://ewds-gateway-api:3333".to_string()),
            request_fqcn,
            response_fqcn,
            event_publish_fqcn,
            event_subscribe_fqcn,
            event_topics: EwdsEventTopicConfig::from_env(),
            topic_owner: std::env::var("EWDS_TOPIC_OWNER")
                .unwrap_or_else(|_| "integration.apps.intelligent.auth.ewc".to_string()),
            topic_version: std::env::var("EWDS_TOPIC_VERSION")
                .unwrap_or_else(|_| "1.0.0".to_string()),
            request_client_id: env_var("EWDS_REQUEST_CLIENT_ID")
                .or_else(|| env_var("EWDS_OFFCHAIN_STORAGE_CLIENT_ID"))
                .unwrap_or_else(|| "gsyoffchainstorage".to_string()),
            topics: EwdsTopicConfig::from_env(),
            poll_interval_ms,
            event_poll_interval_ms,
            request_batch_size,
            response_send_timeout_ms,
            // The senders wait `EWDS_RESPONSE_TIMEOUT_MS` for a response, too.
            request_max_age_ms: env_var("EWDS_REQUEST_MAX_AGE_MS")
                .and_then(|value| value.parse::<u64>().ok())
                .unwrap_or(response_send_timeout_ms),
        }
    }

    /// The EWDS topic an event of the given type is published on.
    pub fn event_topic(&self, event_type: EwdsEventType) -> &str {
        self.event_topics.for_event_type(event_type)
    }
}

#[derive(Deserialize)]
struct OrderTradeQueryPayload {
    #[serde(default, alias = "chainOnly")]
    chain_only: bool,
    #[serde(alias = "marketId")]
    #[serde(default)]
    market_id: Option<String>,
    #[serde(alias = "startTime")]
    #[serde(default)]
    start_time: Option<String>,
    #[serde(alias = "endTime")]
    #[serde(default)]
    end_time: Option<String>,
}

#[derive(Deserialize)]
struct TimeRangePayload {
    #[serde(alias = "startTime")]
    #[serde(default)]
    start_time: Option<String>,
    #[serde(alias = "endTime")]
    #[serde(default)]
    end_time: Option<String>,
    #[serde(alias = "areaUuid", alias = "facilityId")]
    #[serde(default)]
    facility_id: Option<String>,
    #[serde(alias = "communityUuid", default)]
    community_uuid: Option<String>,
}

#[derive(Deserialize)]
struct GuaranteesOfOriginPayload {
    #[serde(alias = "startTime")]
    #[serde(default)]
    start_time: Option<u64>,
    #[serde(alias = "endTime")]
    #[serde(default)]
    end_time: Option<u64>,
}

/// `code` of the error payload sent for a request rejected before it reaches storage.
const INVALID_REQUEST_ERROR_CODE: &str = "invalid_request";

/// Maximum span of a `trades.query` range. The whole result is published as a
/// single EWDS message, so the range is capped to keep that message small.
pub const MAX_TRADES_QUERY_RANGE_SECS: u64 = 86_400;
pub const TIME_RANGE_TOO_LARGE: &str = "TIME_RANGE_TOO_LARGE";
pub const INVALID_TIME_RANGE: &str = "INVALID_TIME_RANGE";

/// Validates a `trades.query` range (`endTime` is exclusive), returning the
/// range or the error to publish back to the requester. A query for one market
/// needs no range, since the market already limits the result; any other query
/// needs both bounds.
pub fn validate_trades_query_range(
    market_id: Option<&str>,
    start_time: Option<DateTime<Utc>>,
    end_time: Option<DateTime<Utc>>,
) -> std::result::Result<Option<Range<DateTime<Utc>>>, EwdsErrorPayload> {
    let (start, end) = match (start_time, end_time) {
        (Some(start), Some(end)) => (start, end),
        (None, None) if market_id.is_some() => return Ok(None),
        _ => {
            return Err(EwdsErrorPayload {
                code: INVALID_TIME_RANGE.to_string(),
                message: "trades.query requires marketId or both startTime and endTime".to_string(),
            })
        }
    };
    if end < start {
        return Err(EwdsErrorPayload {
            code: INVALID_TIME_RANGE.to_string(),
            message: format!(
                "trades.query endTime ({}) must not be before startTime ({})",
                end.to_rfc3339(),
                start.to_rfc3339()
            ),
        });
    }
    let span_secs = (end - start).num_seconds().unsigned_abs();
    if span_secs > MAX_TRADES_QUERY_RANGE_SECS {
        return Err(EwdsErrorPayload {
            code: TIME_RANGE_TOO_LARGE.to_string(),
            message: format!(
                "trades.query range {}s exceeds maximum of {}s (1 day)",
                span_secs, MAX_TRADES_QUERY_RANGE_SECS
            ),
        });
    }
    Ok(Some(start..end))
}

#[derive(Deserialize)]
struct IdsQueryPayload {
    #[serde(alias = "offchainId")]
    offchain_id: String,
}

#[derive(Deserialize)]
struct ClearingResultsPayload {
    #[serde(alias = "marketId")]
    market_id: String,
}

#[derive(Deserialize)]
struct MarketsQueryPayload {
    #[serde(default, alias = "verificationPending")]
    verification_pending: bool,
    #[serde(alias = "marketId")]
    #[serde(default)]
    market_id: Option<String>,
    #[serde(alias = "communityId")]
    #[serde(default)]
    community_id: Option<String>,
    #[serde(alias = "startTime")]
    #[serde(default)]
    start_time: Option<String>,
    #[serde(alias = "endTime")]
    #[serde(default)]
    end_time: Option<String>,
}

pub async fn start_ewds_request_handler(db: DatabaseWrapper, config: EwdsHandlerConfig) {
    if !config.enabled {
        info!("EWDS request handler disabled");
        return;
    }

    info!(
        "Starting EWDS request handler (gateway={}, request_fqcn={}, response_fqcn={})",
        config.gateway_url, config.request_fqcn, config.response_fqcn
    );

    let client = Client::new();
    let mut poller = request_channel_poller(&config);
    let workers = EwdsOperation::ALL
        .into_iter()
        .map(|operation| {
            let requests = poller.route(config.topics.for_operation(operation).request.as_str());
            run_operation_worker(&db, &client, &config, operation, requests)
        })
        .collect::<Vec<_>>();
    join(poller.run(), join_all(workers)).await;
}

/// The poller of the request channel. Every operation's request topic gets its own queue, so a
/// slow request or a response that waits for a retry only holds up requests of its operation.
fn request_channel_poller(config: &EwdsHandlerConfig) -> EwdsChannelPoller {
    EwdsChannelPoller::new(EwdsChannelPollerConfig {
        gateway_base: config.gateway_url.clone(),
        fqcn: config.request_fqcn.clone(),
        client_id: client_id_for_suffix(config.request_client_id.as_str(), "requests"),
        topic_owner: config.topic_owner.clone(),
        batch_size: config.request_batch_size,
        poll_interval_ms: config.poll_interval_ms,
    })
    .with_fallback_router(route_request_by_operation(config.topics.clone()))
}

/// Answers the requests the poller routes to the request topic of `operation`, in order.
async fn run_operation_worker(
    db: &DatabaseWrapper,
    client: &Client,
    config: &EwdsHandlerConfig,
    operation: EwdsOperation,
    mut requests: UnboundedReceiver<EwdsInboundMessage>,
) {
    let mut seen_request_ids: HashSet<String> = HashSet::new();
    let mut seen_queue: VecDeque<String> = VecDeque::new();

    while let Some(message) = requests.recv().await {
        let max_age = Duration::from_millis(config.request_max_age_ms);
        if let Some(age) = message
            .age_at(SystemTime::now())
            .filter(|age| *age > max_age)
        {
            // Answering would only flood the response topic, which every requester reads.
            info!(
                "Skipping stale EWDS {} request '{}' published {} s ago",
                operation,
                message.transaction_id.as_deref().unwrap_or_default(),
                age.as_secs()
            );
            continue;
        }
        let envelope = match serde_json::from_str::<EwdsRequestEnvelope>(&message.payload) {
            Ok(envelope) => envelope,
            Err(error) => {
                warn!("Skipping malformed EWDS {} request: {}", operation, error);
                continue;
            }
        };
        if seen_request_ids.contains(&envelope.request_id) {
            continue;
        }

        let request_id = envelope.request_id.clone();
        let result = if envelope.operation == operation {
            handle_request(db, client, config, envelope).await
        } else {
            reject_mismatched_operation(client, config, operation, envelope).await
        };
        // The gateway has already acknowledged the request, so a failure cannot be redelivered;
        // log it and carry on with the next request.
        if let Err(error) = result {
            error!(
                "EWDS {} request handling failed (request_id={}): {:#}",
                operation, request_id, error
            );
        }
        remember_id(&request_id, &mut seen_request_ids, &mut seen_queue);
    }
}

pub const OPERATION_TOPIC_MISMATCH: &str = "OPERATION_TOPIC_MISMATCH";

/// Answers a request whose `operation` doesn't belong to the topic it arrived on with an error,
/// on the response topic of its `operation`, where the requester waits.
async fn reject_mismatched_operation(
    client: &Client,
    config: &EwdsHandlerConfig,
    topic_operation: EwdsOperation,
    envelope: EwdsRequestEnvelope,
) -> Result<()> {
    let topic_name = config
        .topics
        .for_operation(topic_operation)
        .request
        .as_str();
    warn!(
        "Rejecting EWDS {} request on topic '{}' (request_id={})",
        envelope.operation, topic_name, envelope.request_id
    );
    send_error_response(
        client,
        config,
        envelope.request_id,
        config
            .topics
            .for_operation(envelope.operation)
            .response
            .as_str(),
        EwdsErrorPayload {
            code: OPERATION_TOPIC_MISMATCH.to_string(),
            message: format!(
                "{} requests must be sent on topic '{}', not '{}'",
                envelope.operation,
                config.topics.for_operation(envelope.operation).request,
                topic_name
            ),
        },
    )
    .await
}

pub async fn handle_request(
    db: &DatabaseWrapper,
    client: &Client,
    config: &EwdsHandlerConfig,
    envelope: EwdsRequestEnvelope,
) -> Result<()> {
    let response_topic = config
        .topics
        .for_operation(envelope.operation)
        .response
        .clone();

    match envelope.operation {
        EwdsOperation::OrdersQuery => {
            let request_id = envelope.request_id;
            let query = (|| -> Result<_> {
                let payload: OrderTradeQueryPayload = serde_json::from_value(envelope.payload)?;
                Ok((
                    payload.chain_only,
                    payload
                        .market_id
                        .as_deref()
                        .map(normalize_uuid)
                        .transpose()?,
                    opt_rfc3339_to_datetime(payload.start_time.as_deref())?,
                    opt_rfc3339_to_datetime(payload.end_time.as_deref())?,
                ))
            })();
            let (chain_only, market_id, start_time, end_time) = match query {
                Ok(query) => query,
                Err(error) => {
                    return send_invalid_request_response(
                        client,
                        config,
                        request_id,
                        &response_topic,
                        error,
                    )
                    .await
                }
            };

            info!(
                "Handling EWDS orders.query request (request_id={})",
                request_id
            );

            let data = db
                .orders()
                .query_orders(market_id, start_time, end_time, chain_only)
                .await
                .map(|rows| rows.into_iter().map(EwdsOrderDto::from).collect::<Vec<_>>());

            send_query_response(client, config, request_id, response_topic.as_str(), data).await
        }
        EwdsOperation::RecoverySync => {
            use crate::recovery::Failure;
            let reply = match serde_json::from_value(envelope.payload) {
                Ok(packet) => crate::recovery::sync(db, packet).await,
                Err(_) => Err(Failure::Invalid),
            };
            let data = match reply {
                Ok(packet) => Ok(vec![packet]),
                Err(Failure::Storage(e)) => Err(e),
                Err(failure) => {
                    let code = if matches!(failure, Failure::Unauthorized) { "UNAUTHORIZED" } else { "invalid_request" };
                    return send_error_response(client, config, envelope.request_id, &response_topic,
                        EwdsErrorPayload { code: code.into(), message: "Recovery request refused".into() }).await;
                }
            };
            send_query_response(client, config, envelope.request_id, &response_topic, data).await
        }
        EwdsOperation::TradesQuery => {
            let request_id = envelope.request_id;
            let query = (|| -> Result<_> {
                let payload: OrderTradeQueryPayload = serde_json::from_value(envelope.payload)?;
                Ok((
                    payload.chain_only,
                    payload
                        .market_id
                        .as_deref()
                        .map(normalize_uuid)
                        .transpose()?,
                    opt_rfc3339_to_datetime(payload.start_time.as_deref())?,
                    opt_rfc3339_to_datetime(payload.end_time.as_deref())?,
                ))
            })();
            let (chain_only, market_id, start_time, end_time) = match query {
                Ok(query) => query,
                Err(error) => {
                    return send_invalid_request_response(
                        client,
                        config,
                        request_id,
                        &response_topic,
                        error,
                    )
                    .await
                }
            };

            info!(
                "Handling EWDS trades.query request (request_id={})",
                request_id
            );

            let range =
                match validate_trades_query_range(market_id.as_deref(), start_time, end_time) {
                    Ok(range) => range,
                    Err(error) => {
                        warn!(
                            "Rejecting EWDS trades.query request (request_id={}): {}: {}",
                            request_id, error.code, error.message
                        );
                        return send_error_response(
                            client,
                            config,
                            request_id,
                            response_topic.as_str(),
                            error,
                        )
                        .await;
                    }
                };

            let data = db
                .trades()
                .query_trades(
                    market_id,
                    range.as_ref().map(|range| range.start),
                    range.map(|range| range.end),
                    chain_only,
                )
                .await
                .map(|rows| rows.into_iter().map(EwdsTradeDto::from).collect::<Vec<_>>());

            send_query_response(client, config, request_id, response_topic.as_str(), data).await
        }
        EwdsOperation::MeasurementsQuery => {
            let request_id = envelope.request_id;
            let query = (|| -> Result<_> {
                let payload: TimeRangePayload = serde_json::from_value(envelope.payload)?;
                Ok((
                    opt_rfc3339_to_datetime(payload.start_time.as_deref())?,
                    opt_rfc3339_to_datetime(payload.end_time.as_deref())?,
                    payload
                        .facility_id
                        .as_deref()
                        .map(validate_offchain_actor_id)
                        .transpose()?,
                    payload
                        .community_uuid
                        .as_deref()
                        .map(validate_offchain_actor_id)
                        .transpose()?,
                ))
            })();
            let (start_time, end_time, facility_id, community_uuid) = match query {
                Ok(query) => query,
                Err(error) => {
                    return send_invalid_request_response(
                        client,
                        config,
                        request_id,
                        &response_topic,
                        error,
                    )
                    .await;
                }
            };

            info!(
                "Handling EWDS measurements.query request (request_id={})",
                request_id
            );

            let data = fetch_measurements_from_timeseries(db, start_time, end_time)
                .await
                .map(|rows| {
                    rows.into_iter()
                        .filter(|measurement| match facility_id.as_ref() {
                            Some(facility_id) => measurement.facility_id == *facility_id,
                            None => true,
                        })
                        .filter(|measurement| {
                            community_uuid
                                .as_ref()
                                .map_or(true, |id| measurement.community_uuid == *id)
                        })
                        .map(EwdsMeasurementDto::from)
                        .collect::<Vec<_>>()
                });

            send_query_response(client, config, request_id, response_topic.as_str(), data).await
        }
        EwdsOperation::CommunitiesQuery => {
            let request_id = envelope.request_id;

            info!(
                "Handling EWDS communities.query request (request_id={})",
                request_id
            );

            let data = db.communities().get().await.map(|rows| {
                rows.into_iter()
                    .map(EwdsCommunityDto::from)
                    .collect::<Vec<_>>()
            });

            send_query_response(client, config, request_id, response_topic.as_str(), data).await
        }
        EwdsOperation::IdsQuery => {
            let request_id = envelope.request_id;
            let query = (|| -> Result<_> {
                let payload: IdsQueryPayload = serde_json::from_value(envelope.payload)?;
                validate_offchain_actor_id(&payload.offchain_id)
            })();
            let offchain_id = match query {
                Ok(id) => id,
                Err(error) => {
                    return send_invalid_request_response(
                        client,
                        config,
                        request_id,
                        &response_topic,
                        error,
                    )
                    .await;
                }
            };

            info!(
                "Handling EWDS ids.query request (request_id={})",
                request_id
            );

            let data = db
                .ids()
                .get_or_create(offchain_id)
                .await
                .map(|id| vec![IdMappingDto::from(id)]);
            send_query_response(client, config, request_id, &response_topic, data).await
        }
        EwdsOperation::ClearingResultsQuery => {
            let request_id = envelope.request_id;
            let query = (|| -> Result<_> {
                let payload: ClearingResultsPayload = serde_json::from_value(envelope.payload)?;
                normalize_uuid(&payload.market_id)
            })();
            let market_id = match query {
                Ok(id) => id,
                Err(error) => {
                    return send_invalid_request_response(
                        client,
                        config,
                        request_id,
                        &response_topic,
                        error,
                    )
                    .await
                }
            };
            let data = db
                .clearing_results()
                .get_by_market(&market_id)
                .await
                .map(|rows| {
                    rows.into_iter()
                        .map(EwdsClearingResultDto::from)
                        .collect::<Vec<_>>()
                });

            send_query_response(client, config, request_id, response_topic.as_str(), data).await
        }
        EwdsOperation::MarketsQuery => {
            let request_id = envelope.request_id;

            info!(
                "Handling EWDS markets.query request (request_id={})",
                request_id
            );

            // Market IDs are canonical UUIDv4s; community IDs are opaque and
            // case-sensitive.
            let query = (|| -> Result<_> {
                let payload: MarketsQueryPayload = serde_json::from_value(envelope.payload)?;
                let market_id = payload
                    .market_id
                    .as_deref()
                    .map(normalize_uuid)
                    .transpose()
                    .map_err(|e| anyhow!("markets.query payload parse error: {}", e))?;
                let community_id = payload
                    .community_id
                    .as_deref()
                    .map(validate_offchain_actor_id)
                    .transpose()
                    .map_err(|e| anyhow!("markets.query payload parse error: {}", e))?;
                let time = |time: Option<String>| {
                    opt_rfc3339_to_datetime(time.as_deref())
                        .map_err(|e| anyhow!("markets.query payload parse error: {}", e))
                };
                Ok((
                    market_id,
                    community_id,
                    time(payload.start_time)?,
                    time(payload.end_time)?,
                    payload.verification_pending,
                ))
            })();
            let (market_id, community_id, start_time, end_time, verification_pending) = match query {
                Ok(query) => query,
                Err(error) => {
                    return send_invalid_request_response(
                        client,
                        config,
                        request_id,
                        &response_topic,
                        error,
                    )
                    .await;
                }
            };
            let data = db
                .markets()
                .query_markets(market_id, community_id, start_time, end_time, verification_pending)
                .await
                .and_then(|rows| rows.into_iter().map(EwdsMarketDto::try_from).collect());

            send_query_response(client, config, request_id, response_topic.as_str(), data).await
        }
        EwdsOperation::FacilitiesQuery => {
            let request_id = envelope.request_id;
            let data = db.facilities().get().await.map(|rows| {
                rows.into_iter()
                    .map(EwdsFacilityDto::from)
                    .collect::<Vec<_>>()
            });

            send_query_response(client, config, request_id, response_topic.as_str(), data).await
        }
        EwdsOperation::FacilitiesValidate => {
            let requests = match serde_json::from_value::<Vec<FacilityMarketValidationRequest>>(
                envelope.payload,
            ) {
                Ok(requests) => requests,
                Err(error) => {
                    return send_error_response(
                        client,
                        config,
                        envelope.request_id,
                        &response_topic,
                        EwdsErrorPayload {
                            code: INVALID_REQUEST_ERROR_CODE.to_string(),
                            message: format!("facilities.validate payload parse error: {error}"),
                        },
                    )
                    .await
                }
            };
            match db.validate_facility_markets(&requests).await {
                Ok(data) => {
                    send_success_response(
                        client,
                        config,
                        envelope.request_id,
                        &response_topic,
                        data,
                    )
                    .await
                }
                Err(error) => {
                    error!("Facility validation failed: {error:#}");
                    send_error_response(
                        client,
                        config,
                        envelope.request_id,
                        &response_topic,
                        EwdsErrorPayload {
                            code: "VALIDATION_UNAVAILABLE".to_string(),
                            message: "Facility validation could not read the stored topology"
                                .to_string(),
                        },
                    )
                    .await
                }
            }
        }
        EwdsOperation::GuaranteesOfOriginQuery => {
            let request_id = envelope.request_id;

            info!(
                "Handling EWDS guarantees_of_origin.query request (request_id={})",
                request_id
            );

            // An invalid request is answered with `success: false` rather than returned as an
            // error: the request has already been acknowledged by the gateway.
            let window = match serde_json::from_value::<GuaranteesOfOriginPayload>(envelope.payload)
                .map_err(|e| format!("guarantees_of_origin.query payload parse error: {}", e))
                .and_then(|payload| validate_window(payload.start_time, payload.end_time))
            {
                Ok(window) => window,
                Err(reason) => {
                    warn!(
                        "Rejecting EWDS guarantees_of_origin.query request (request_id={}): {}",
                        request_id, reason
                    );
                    return send_error_response(
                        client,
                        config,
                        request_id,
                        response_topic.as_str(),
                        EwdsErrorPayload {
                            code: INVALID_REQUEST_ERROR_CODE.to_string(),
                            message: reason,
                        },
                    )
                    .await;
                }
            };

            let data = guarantees_of_origin(db, window).await;

            send_query_response(client, config, request_id, response_topic.as_str(), data).await
        }
    }
}

async fn fetch_measurements_from_timeseries(
    db: &DatabaseWrapper,
    start_time: Option<DateTime<Utc>>,
    end_time: Option<DateTime<Utc>>,
) -> Result<Vec<MeasurementSchema>> {
    let points = db
        .measurement_points()
        .filter_points(None, Some(MeasurementPointType::Measurement))
        .await?;
    let points_by_id = points
        .into_iter()
        .map(|point| (point.measurement_id.clone(), point))
        .collect::<HashMap<_, _>>();

    let values = db
        .timeseries()
        .filter_values(None, start_time, end_time)
        .await?;

    Ok(values
        .into_iter()
        .filter_map(|value| {
            let point = points_by_id.get(&value.measurement_point)?;
            Some(MeasurementSchema {
                facility_id: point.asset_name.clone(),
                community_uuid: point.datasource_name.clone().unwrap_or_default(),
                time_slot: value.timestamp,
                creation_time: value.timestamp,
                energy_kwh: point.signed_energy_kwh(value.value),
            })
        })
        .collect())
}

async fn send_success_response<T: Serialize>(
    client: &Client,
    config: &EwdsHandlerConfig,
    request_id: String,
    topic_name: &str,
    data: Vec<T>,
) -> Result<()> {
    let payload = EwdsResponseEnvelope {
        request_id: request_id.clone(),
        success: true,
        data,
        error: None,
    };

    send_message(
        client,
        config,
        request_id,
        topic_name.to_string(),
        serde_json::to_string(&payload)?,
    )
    .await
}

// Polling acknowledges requests. Report read failures to the caller rather than
// aborting the handler and leaving this request (and the rest of its batch) unanswered.
async fn send_query_response<T: Serialize>(
    client: &Client,
    config: &EwdsHandlerConfig,
    request_id: String,
    topic_name: &str,
    result: Result<Vec<T>>,
) -> Result<()> {
    match result {
        Ok(data) => {
            info!(
                request_id,
                topic_name,
                records = data.len(),
                "Publishing EWDS query response"
            );
            send_success_response(client, config, request_id, topic_name, data).await
        }
        Err(error) => {
            error!(request_id, topic_name, error = ?error, "EWDS storage query failed");
            send_error_response(
                client,
                config,
                request_id,
                topic_name,
                EwdsErrorPayload {
                    code: "STORAGE_UNAVAILABLE".to_string(),
                    message: "Unable to read the requested records".to_string(),
                },
            )
            .await
        }
    }
}

async fn send_invalid_request_response(
    client: &Client,
    config: &EwdsHandlerConfig,
    request_id: String,
    topic_name: &str,
    error: anyhow::Error,
) -> Result<()> {
    warn!(request_id, topic_name, %error, "Rejecting invalid EWDS query");
    send_error_response(
        client,
        config,
        request_id,
        topic_name,
        EwdsErrorPayload {
            code: INVALID_REQUEST_ERROR_CODE.to_string(),
            message: error.to_string(),
        },
    )
    .await
}

async fn send_error_response(
    client: &Client,
    config: &EwdsHandlerConfig,
    request_id: String,
    topic_name: &str,
    error: EwdsErrorPayload,
) -> Result<()> {
    let payload = EwdsResponseEnvelope::<serde_json::Value> {
        request_id: request_id.clone(),
        success: false,
        data: Vec::new(),
        error: Some(error),
    };

    send_message(
        client,
        config,
        request_id,
        topic_name.to_string(),
        serde_json::to_string(&payload)?,
    )
    .await
}

async fn send_message(
    client: &Client,
    config: &EwdsHandlerConfig,
    request_id: String,
    topic_name: String,
    payload: String,
) -> Result<()> {
    send_message_with_fqcn(
        client,
        config,
        config.response_fqcn.clone(),
        request_id,
        topic_name,
        payload,
        false,
    )
    .await
}

pub(crate) async fn send_message_with_fqcn(
    client: &Client,
    config: &EwdsHandlerConfig,
    fqcn: String,
    transaction_id: String,
    topic_name: String,
    payload: String,
    require_all_recipients: bool,
) -> Result<()> {
    let post_url = format!(
        "{}/api/v2/messages",
        config.gateway_url.trim_end_matches('/')
    );
    let request_body = EwdsSendMessageDto {
        fqcn,
        topic_name,
        topic_version: config.topic_version.clone(),
        topic_owner: config.topic_owner.clone(),
        transaction_id,
        payload,
        anonymous_recipient: Vec::new(),
    };

    let started = Instant::now();
    let mut delivery_attempt = 0u32;
    loop {
        if started.elapsed() > Duration::from_millis(config.response_send_timeout_ms) {
            return Err(anyhow!(
                "EWDS response send timed out for fqcn='{}', topic='{}'",
                request_body.fqcn,
                request_body.topic_name
            ));
        }

        let response = client
            .post(post_url.as_str())
            .json(&request_body)
            .send()
            .await?;
        let status = response.status();
        let response_body = response.text().await.unwrap_or_default();
        if status.is_success() {
            let delivery = parse_gateway_delivery_summary(response_body.as_str())?;
            if delivery.sent > 0 {
                anyhow::ensure!(
                    !require_all_recipients
                        || (delivery.failed == 0 && delivery.sent == delivery.total),
                    "Incomplete notification delivery to topic '{}': sent {} of {}, failed {}",
                    request_body.topic_name,
                    delivery.sent,
                    delivery.total,
                    delivery.failed
                );
                return Ok(());
            }

            let delay_ms = ewds_rate_limit_backoff_ms(delivery_attempt);
            warn!(
                "EWDS gateway accepted response for topic '{}' but delivered it to no recipients (failed={}, total={}); retrying in {} ms",
                request_body.topic_name, delivery.failed, delivery.total, delay_ms
            );
            delivery_attempt = delivery_attempt.saturating_add(1);
            sleep(Duration::from_millis(delay_ms)).await;
            continue;
        }

        if is_rate_limited_response(status, response_body.as_str()) {
            let delay_ms = ewds_rate_limit_backoff_ms(delivery_attempt);
            warn!(
                "EWDS rate limit while publishing response for topic '{}'; retrying in {} ms",
                request_body.topic_name, delay_ms
            );
            delivery_attempt = delivery_attempt.saturating_add(1);
            sleep(Duration::from_millis(delay_ms)).await;
            continue;
        }

        if is_transient_gateway_response(status, response_body.as_str()) {
            let delay_ms = ewds_rate_limit_backoff_ms(delivery_attempt);
            warn!(
                "EWDS transient gateway error while publishing response for topic '{}'; retrying in {} ms",
                request_body.topic_name, delay_ms
            );
            delivery_attempt = delivery_attempt.saturating_add(1);
            sleep(Duration::from_millis(delay_ms)).await;
            continue;
        }

        return Err(anyhow!(
            "EWDS message send failed for fqcn='{}', topic='{}': HTTP {}{}",
            request_body.fqcn,
            request_body.topic_name,
            status,
            format_response_body(&response_body)
        ));
    }
}
