use crate::certificates::query::{guarantees_of_origin, validate_window};
use crate::db::DatabaseWrapper;
use crate::ewds_event_handler::{handle_event, PUBLISHED_EVENT_TYPES, SUBSCRIBED_EVENT_TYPES};
use anyhow::Result;
use chrono::{DateTime, Utc};
use futures::future::{join3, join_all};
use primitives::certificates::LocalOriginRecord;
use primitives::db_api_schema::profiles::{MeasurementPointType, MeasurementSchema};
use primitives::ewds::dto::{
    EwdsClearingResultDto, EwdsCommunityDto, EwdsErrorPayload, EwdsFacilityDto, EwdsInboundMessage,
    EwdsMarketDto, EwdsMeasurementDto, EwdsOrderDto, EwdsRequestEnvelope, EwdsResponseEnvelope,
    EwdsTradeDto, FacilityMarketValidationRequest, FacilityMarketValidationResult, IdMappingDto,
};
use primitives::ewds::inbox::EwdsInbox;
use primitives::ewds::{
    env_var, remember_id, EwdsClient, EwdsClientConfig, EwdsEventTopicConfig, EwdsEventType,
    EwdsOperation, EwdsTopicConfig,
};
use primitives::utils::{normalize_uuid, opt_rfc3339_to_datetime, validate_offchain_actor_id};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::{HashMap, HashSet, VecDeque};
use std::fmt::Display;
use std::ops::Range;
use std::time::SystemTime;
use tokio::sync::mpsc::UnboundedReceiver;
use tokio::time::Duration;
use tracing::{error, info, info_span, warn, Instrument};

#[derive(Clone)]
pub struct EwdsHandlerConfig {
    pub enabled: bool,
    pub gateway_url: String,
    pub event_topics: EwdsEventTopicConfig,
    pub topic_owner: String,
    pub topic_version: String,
    pub request_client_id: String,
    pub topics: EwdsTopicConfig,
    /// How many messages one poll of a subscribe channel fetches at most, over all its topics.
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

        let request_batch_size = std::env::var("EWDS_HANDLER_BATCH_SIZE")
            .ok()
            .and_then(|value| value.parse::<u32>().ok())
            .unwrap_or(100);
        let response_send_timeout_ms = std::env::var("EWDS_RESPONSE_TIMEOUT_MS")
            .ok()
            .and_then(|value| value.parse::<u64>().ok())
            .unwrap_or(60_000);

        Self {
            enabled,
            gateway_url: std::env::var("EWDS_GATEWAY_URL")
                .unwrap_or_else(|_| "http://ewds-gateway-api:3333".to_string()),
            event_topics: EwdsEventTopicConfig::from_env(),
            topic_owner: std::env::var("EWDS_TOPIC_OWNER")
                .unwrap_or_else(|_| "integration.apps.intelligent.auth.ewc".to_string()),
            topic_version: std::env::var("EWDS_TOPIC_VERSION")
                .unwrap_or_else(|_| "1.0.0".to_string()),
            request_client_id: env_var("EWDS_REQUEST_CLIENT_ID")
                .or_else(|| env_var("EWDS_OFFCHAIN_STORAGE_CLIENT_ID"))
                .unwrap_or_else(|| "gsyoffchainstorage".to_string()),
            topics: EwdsTopicConfig::from_env(),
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

    /// The gateway client that polls requests and events and publishes responses and events.
    /// The off-chain storage sends no queries, so the query settings keep their defaults. Its
    /// clones share the channel layout, which is read once, on first use.
    pub fn ewds_client(&self) -> EwdsClient {
        EwdsClient::new(EwdsClientConfig {
            gateway_base: self.gateway_url.clone(),
            topic_owner: self.topic_owner.clone(),
            topic_version: self.topic_version.clone(),
            consumer_client_id: self.request_client_id.clone(),
            timeout_ms: self.response_send_timeout_ms,
            event_batch_size: self.request_batch_size,
            topics: self.topics.clone(),
            event_topics: self.event_topics.clone(),
            ..EwdsClientConfig::from_env(
                "EWDS_REQUEST_CLIENT_ID",
                "gsyoffchainstorage",
                self.response_send_timeout_ms,
            )
        })
    }
}

struct MarketTimeFilter {
    market_id: Option<String>,
    start_time: Option<DateTime<Utc>>,
    end_time: Option<DateTime<Utc>>,
}

fn market_time_filter(payload: Value) -> Result<MarketTimeFilter, EwdsErrorPayload> {
    #[derive(Deserialize)]
    struct Payload {
        #[serde(alias = "marketId")]
        market_id: Option<String>,
        #[serde(alias = "startTime")]
        start_time: Option<String>,
        #[serde(alias = "endTime")]
        end_time: Option<String>,
    }

    let query: Payload = serde_json::from_value(payload).map_err(invalid_request)?;
    Ok(MarketTimeFilter {
        market_id: query
            .market_id
            .as_deref()
            .map(normalize_uuid)
            .transpose()
            .map_err(invalid_request)?,
        start_time: opt_rfc3339_to_datetime(query.start_time.as_deref())
            .map_err(invalid_request)?,
        end_time: opt_rfc3339_to_datetime(query.end_time.as_deref()).map_err(invalid_request)?,
    })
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

/// Polls the subscribe channels that carry the requests the off-chain storage answers or the
/// events it stores, one poller per channel, and handles them on one queue per channel and topic:
/// a slow request or a failing event of one partner does not hold up another's. A request is
/// answered on the publish channel of the partner that sent it. Runs until the task is dropped.
pub async fn start_ewds_inbox(db: DatabaseWrapper, config: EwdsHandlerConfig, client: EwdsClient) {
    info!(gateway = %config.gateway_url, "Starting EWDS inbox");

    // The request topics count as consumed; the inbox itself logs a request channel whose reply
    // channel lacks the response topic.
    let consumed = SUBSCRIBED_EVENT_TYPES
        .iter()
        .map(|event_type| config.event_topic(*event_type))
        .chain(
            EwdsOperation::ALL
                .iter()
                .map(|operation| config.topics.for_operation(*operation).request.as_str()),
        )
        .collect::<Vec<_>>();
    let published = PUBLISHED_EVENT_TYPES
        .iter()
        .map(|event_type| config.event_topic(*event_type))
        .collect::<Vec<_>>();
    client.layout().await.check(&consumed, &[], &published);

    let mut inbox = EwdsInbox::new(&client).await;
    let request_routes = EwdsOperation::ALL
        .into_iter()
        .flat_map(|operation| {
            inbox
                .request_routes(operation)
                .into_iter()
                .map(move |(reply_fqcn, requests)| (operation, reply_fqcn, requests))
        })
        .collect::<Vec<_>>();
    let event_routes = SUBSCRIBED_EVENT_TYPES
        .into_iter()
        .flat_map(|event_type| {
            inbox
                .event_routes(event_type)
                .into_iter()
                .map(move |(fqcn, events)| (event_type, fqcn, events))
        })
        .collect::<Vec<_>>();

    let (db, client, config) = (&db, &client, &config);
    let request_workers =
        request_routes
            .into_iter()
            .map(|(operation, reply_fqcn, requests)| async move {
                run_operation_worker(db, client, config, operation, &reply_fqcn, requests).await
            });
    let handle = |envelope| handle_event(db, envelope);
    let handle = &handle;
    let event_workers = event_routes
        .into_iter()
        .map(|(event_type, fqcn, events)| async move {
            client
                .run_event_worker(event_type, &fqcn, events, handle)
                .await
        });
    join3(
        inbox.run(),
        join_all(request_workers),
        join_all(event_workers),
    )
    .await;
}

/// Answers the requests of one partner's channel on the request topic of `operation`, in order,
/// on `reply_fqcn`, the partner's publish channel.
async fn run_operation_worker(
    db: &DatabaseWrapper,
    client: &EwdsClient,
    config: &EwdsHandlerConfig,
    operation: EwdsOperation,
    reply_fqcn: &str,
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
            // Its sender has stopped waiting, so a response would only add to its backlog.
            info!(
                %operation,
                reply_fqcn,
                transaction_id = message.transaction_id.as_deref().unwrap_or_default(),
                age_secs = age.as_secs(),
                "Skipping stale EWDS request"
            );
            continue;
        }
        let envelope = match serde_json::from_str::<EwdsRequestEnvelope>(&message.payload) {
            Ok(envelope) => envelope,
            Err(error) => {
                warn!(%operation, %error, "Skipping malformed EWDS request");
                continue;
            }
        };
        if seen_request_ids.contains(&envelope.request_id) {
            continue;
        }

        let request_id = envelope.request_id.clone();
        // Every log line written while answering carries the request's ID and operation.
        let span = info_span!("ewds_request", %request_id, operation = %envelope.operation);
        async {
            let result = if envelope.operation == operation {
                handle_request(db, client, config, reply_fqcn, envelope).await
            } else {
                reject_mismatched_operation(client, config, operation, reply_fqcn, envelope).await
            };
            // The gateway has already acknowledged the request, so a failure cannot be
            // redelivered; log it and carry on with the next request.
            if let Err(error) = result {
                error!(error = %format_args!("{error:#}"), "EWDS request handling failed");
            }
        }
        .instrument(span)
        .await;
        remember_id(&request_id, &mut seen_request_ids, &mut seen_queue);
    }
}

pub const OPERATION_TOPIC_MISMATCH: &str = "OPERATION_TOPIC_MISMATCH";

/// Answers a request whose `operation` doesn't belong to the topic it arrived on with an error,
/// on the response topic of its `operation`, where the requester waits. If `reply_fqcn` does
/// not carry that topic, the partner cannot receive it, and the request is only logged.
async fn reject_mismatched_operation(
    client: &EwdsClient,
    config: &EwdsHandlerConfig,
    topic_operation: EwdsOperation,
    reply_fqcn: &str,
    envelope: EwdsRequestEnvelope,
) -> Result<()> {
    let topics = config.topics.for_operation(envelope.operation);
    let reply_channels = client
        .layout()
        .await
        .publish_channels_carrying(&topics.response);
    if !reply_channels.contains(&reply_fqcn) {
        warn!(
            reply_fqcn,
            response_topic = %topics.response,
            topic = %config.topics.for_operation(topic_operation).request,
            "Dropping an EWDS request sent on the topic of another operation; its sender's channel does not carry the response topic"
        );
        return Ok(());
    }
    let error = EwdsErrorPayload {
        code: OPERATION_TOPIC_MISMATCH.to_string(),
        message: format!(
            "{} requests must be sent on topic '{}', not '{}'",
            envelope.operation,
            topics.request,
            config.topics.for_operation(topic_operation).request
        ),
    };
    send_response(
        client,
        reply_fqcn,
        envelope.request_id,
        &topics.response,
        Err(error),
    )
    .await
}

/// What a request is answered with: its records, or the error that rejects it.
type QueryResult<T> = Result<Vec<T>, EwdsErrorPayload>;

/// Answers a request on the response topic of its operation, on channel `reply_fqcn`.
pub async fn handle_request(
    db: &DatabaseWrapper,
    client: &EwdsClient,
    config: &EwdsHandlerConfig,
    reply_fqcn: &str,
    envelope: EwdsRequestEnvelope,
) -> Result<()> {
    let EwdsRequestEnvelope {
        request_id,
        operation,
        payload,
    } = envelope;
    let response_topic = &config.topics.for_operation(operation).response;
    info!(response_topic, reply_fqcn, "Handling EWDS request");

    let response = match operation {
        EwdsOperation::OrdersQuery => encode_records(&request_id, orders_query(db, payload).await),
        EwdsOperation::TradesQuery => encode_records(&request_id, trades_query(db, payload).await),
        EwdsOperation::MeasurementsQuery => {
            encode_records(&request_id, measurements_query(db, payload).await)
        }
        EwdsOperation::CommunitiesQuery => encode_records(&request_id, communities_query(db).await),
        EwdsOperation::IdsQuery => encode_records(&request_id, ids_query(db, payload).await),
        EwdsOperation::ClearingResultsQuery => {
            encode_records(&request_id, clearing_results_query(db, payload).await)
        }
        EwdsOperation::MarketsQuery => {
            encode_records(&request_id, markets_query(db, payload).await)
        }
        EwdsOperation::FacilitiesQuery => encode_records(&request_id, facilities_query(db).await),
        EwdsOperation::FacilitiesValidate => {
            encode_records(&request_id, facilities_validate(db, payload).await)
        }
        EwdsOperation::GuaranteesOfOriginQuery => {
            encode_records(&request_id, guarantees_of_origin_query(db, payload).await)
        }
    };
    send_response(client, reply_fqcn, request_id, response_topic, response).await
}

async fn orders_query(db: &DatabaseWrapper, payload: Value) -> QueryResult<EwdsOrderDto> {
    let filter = market_time_filter(payload)?;
    let orders = db
        .orders()
        .filter_orders(filter.market_id, filter.start_time, filter.end_time)
        .await
        .map_err(storage_unavailable)?;
    Ok(orders.into_iter().map(EwdsOrderDto::from).collect())
}

async fn trades_query(db: &DatabaseWrapper, payload: Value) -> QueryResult<EwdsTradeDto> {
    let filter = market_time_filter(payload)?;
    let range = validate_trades_query_range(
        filter.market_id.as_deref(),
        filter.start_time,
        filter.end_time,
    )?;

    let trades = db
        .trades()
        .filter_trades(
            filter.market_id,
            range.as_ref().map(|range| range.start),
            range.map(|range| range.end),
        )
        .await
        .map_err(storage_unavailable)?;
    Ok(trades.into_iter().map(EwdsTradeDto::from).collect())
}

async fn measurements_query(
    db: &DatabaseWrapper,
    payload: Value,
) -> QueryResult<EwdsMeasurementDto> {
    let query: TimeRangePayload = serde_json::from_value(payload).map_err(invalid_request)?;
    let start_time =
        opt_rfc3339_to_datetime(query.start_time.as_deref()).map_err(invalid_request)?;
    let end_time = opt_rfc3339_to_datetime(query.end_time.as_deref()).map_err(invalid_request)?;
    let facility_id = query
        .facility_id
        .as_deref()
        .map(validate_offchain_actor_id)
        .transpose()
        .map_err(invalid_request)?;
    let community_uuid = query
        .community_uuid
        .as_deref()
        .map(validate_offchain_actor_id)
        .transpose()
        .map_err(invalid_request)?;

    let measurements = fetch_measurements_from_timeseries(db, start_time, end_time)
        .await
        .map_err(storage_unavailable)?;
    Ok(measurements
        .into_iter()
        .filter(|measurement| {
            facility_id
                .as_ref()
                .is_none_or(|id| measurement.facility_id == *id)
        })
        .filter(|measurement| {
            community_uuid
                .as_ref()
                .is_none_or(|id| measurement.community_uuid == *id)
        })
        .map(EwdsMeasurementDto::from)
        .collect())
}

async fn communities_query(db: &DatabaseWrapper) -> QueryResult<EwdsCommunityDto> {
    let communities = db.communities().get().await.map_err(storage_unavailable)?;
    Ok(communities
        .into_iter()
        .map(EwdsCommunityDto::from)
        .collect())
}

async fn ids_query(db: &DatabaseWrapper, payload: Value) -> QueryResult<IdMappingDto> {
    let query: IdsQueryPayload = serde_json::from_value(payload).map_err(invalid_request)?;
    let offchain_id = validate_offchain_actor_id(&query.offchain_id).map_err(invalid_request)?;

    let mapping = db
        .ids()
        .get_or_create(offchain_id)
        .await
        .map_err(storage_unavailable)?;
    Ok(vec![IdMappingDto::from(mapping)])
}

async fn clearing_results_query(
    db: &DatabaseWrapper,
    payload: Value,
) -> QueryResult<EwdsClearingResultDto> {
    let query: ClearingResultsPayload = serde_json::from_value(payload).map_err(invalid_request)?;
    let market_id = normalize_uuid(&query.market_id).map_err(invalid_request)?;

    let clearing_results = db
        .clearing_results()
        .get_by_market(&market_id)
        .await
        .map_err(storage_unavailable)?;
    Ok(clearing_results
        .into_iter()
        .map(EwdsClearingResultDto::from)
        .collect())
}

async fn markets_query(db: &DatabaseWrapper, payload: Value) -> QueryResult<EwdsMarketDto> {
    let query: MarketsQueryPayload = serde_json::from_value(payload).map_err(invalid_request)?;
    // Market IDs are UUIDv4s; community IDs are opaque and case-sensitive.
    let market_id = query
        .market_id
        .as_deref()
        .map(normalize_uuid)
        .transpose()
        .map_err(invalid_request)?;
    let community_id = query
        .community_id
        .as_deref()
        .map(validate_offchain_actor_id)
        .transpose()
        .map_err(invalid_request)?;
    let start_time =
        opt_rfc3339_to_datetime(query.start_time.as_deref()).map_err(invalid_request)?;
    let end_time = opt_rfc3339_to_datetime(query.end_time.as_deref()).map_err(invalid_request)?;

    db.markets()
        .filter(market_id, community_id, start_time, end_time)
        .await
        .and_then(|rows| {
            rows.into_iter()
                .map(EwdsMarketDto::try_from)
                .collect::<Result<Vec<_>>>()
        })
        .map_err(storage_unavailable)
}

async fn facilities_query(db: &DatabaseWrapper) -> QueryResult<EwdsFacilityDto> {
    let facilities = db.facilities().get().await.map_err(storage_unavailable)?;
    Ok(facilities.into_iter().map(EwdsFacilityDto::from).collect())
}

async fn facilities_validate(
    db: &DatabaseWrapper,
    payload: Value,
) -> QueryResult<FacilityMarketValidationResult> {
    let requests: Vec<FacilityMarketValidationRequest> =
        serde_json::from_value(payload).map_err(invalid_request)?;

    db.validate_facility_markets(&requests)
        .await
        .map_err(|error| {
            error!(error = %format_args!("{error:#}"), "EWDS facility validation failed");
            EwdsErrorPayload {
                code: "VALIDATION_UNAVAILABLE".to_string(),
                message: "Facility validation could not read the stored topology".to_string(),
            }
        })
}

async fn guarantees_of_origin_query(
    db: &DatabaseWrapper,
    payload: Value,
) -> QueryResult<LocalOriginRecord> {
    let query: GuaranteesOfOriginPayload =
        serde_json::from_value(payload).map_err(invalid_request)?;
    let window = validate_window(query.start_time, query.end_time).map_err(invalid_request)?;

    guarantees_of_origin(db, window)
        .await
        .map_err(storage_unavailable)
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

/// Serialize the typed records directly into the response envelope.
fn encode_records<T: Serialize>(
    request_id: &str,
    result: QueryResult<T>,
) -> Result<String, EwdsErrorPayload> {
    let data = result?;
    let count = data.len();
    let payload = serde_json::to_string(&EwdsResponseEnvelope {
        request_id: request_id.to_owned(),
        success: true,
        data,
        error: None,
    })
    .map_err(|error| storage_unavailable(error.into()))?;
    info!(records = count, "Publishing EWDS response");
    Ok(payload)
}

/// Rejects a request whose payload is invalid.
fn invalid_request(error: impl Display) -> EwdsErrorPayload {
    EwdsErrorPayload {
        code: INVALID_REQUEST_ERROR_CODE.to_string(),
        message: error.to_string(),
    }
}

/// Rejects a request whose records cannot be read. The cause is only logged.
fn storage_unavailable(error: anyhow::Error) -> EwdsErrorPayload {
    error!(error = %format_args!("{error:#}"), "EWDS storage query failed");
    EwdsErrorPayload {
        code: "STORAGE_UNAVAILABLE".to_string(),
        message: "Unable to read the requested records".to_string(),
    }
}

/// Publishes the response to a request on `topic_name` of channel `fqcn`. Polling has
/// acknowledged the request, so it cannot be redelivered: a rejected request is answered too,
/// with `success: false`, rather than left for its sender to time out on.
async fn send_response(
    client: &EwdsClient,
    fqcn: &str,
    request_id: String,
    topic_name: &str,
    response: Result<String, EwdsErrorPayload>,
) -> Result<()> {
    let payload = match response {
        Ok(payload) => payload,
        Err(error) => {
            warn!(
                topic_name,
                code = %error.code,
                reason = %error.message,
                "Rejecting EWDS request"
            );
            serde_json::to_string(&EwdsResponseEnvelope::<()> {
                request_id: request_id.clone(),
                success: false,
                data: Vec::new(),
                error: Some(error),
            })?
        }
    };

    client.publish(fqcn, topic_name, &request_id, payload).await
}
