use crate::db::measurements_service::insert_measurements;
use crate::db::{notification_outbox, DatabaseWrapper};
use crate::ewds_handler::{send_message_with_fqcn, EwdsHandlerConfig};
use anyhow::{anyhow, Context, Result};
use chrono::{DateTime, Utc};
use primitives::db_api_schema::{
    grid_topology::{EnergyCommunitySchema, FacilitySchema, SiteSchema},
    orders::DbOrderSchema,
    profiles::MeasurementSchema,
    trades::{ClearingResultSchema, DbTradeSchema},
};
use primitives::ewds::dto::{
    EwdsClearingResultDto, EwdsCommunityDto, EwdsEventEnvelope, EwdsFacilityDto, EwdsMarketDto,
    EwdsMeasurementDto, EwdsOrderDto, EwdsSiteDto, EwdsTradeDto,
};
use primitives::ewds::{
    invalid_event, is_invalid_event, parse_batch, EwdsClient, EwdsClientConfig, EwdsEventType,
};
use reqwest::Client;
use serde::Serialize;
use serde_json::Value;
use std::future::Future;
use tokio::time::{sleep, Duration};
use tracing::{error, info, warn};
use uuid::Uuid;

/// The events other systems send to GSY. Each is polled on its own topic.
const SUBSCRIBED_EVENT_TYPES: [EwdsEventType; 4] = [
    EwdsEventType::Measurements,
    EwdsEventType::Facility,
    EwdsEventType::Site,
    EwdsEventType::Community,
];

const DB_WRITE_ATTEMPTS: u32 = 3;
const DB_RETRY_DELAY_MS: u64 = 500;

/// Publishes domain events of the off-chain storage on the EWDS events channel.
///
/// The listener waits for MongoDB, not the gateway. One worker delivers saved snapshots.
#[derive(Clone)]
pub struct EwdsEventPublisher {
    db: DatabaseWrapper,
    source: Option<String>,
    client: Client,
    config: EwdsHandlerConfig,
}

impl EwdsEventPublisher {
    pub fn new(db: DatabaseWrapper, config: EwdsHandlerConfig) -> Self {
        Self {
            db,
            source: None,
            client: Client::new(),
            config,
        }
    }

    pub(crate) fn for_source(&self, source: String) -> Self {
        Self {
            source: Some(source),
            ..self.clone()
        }
    }

    pub async fn publish_order_status_event(&self, orders: Vec<DbOrderSchema>) -> Result<()> {
        let occurred_at = orders
            .iter()
            .filter_map(|order| order.status_updated_at)
            .max()
            .unwrap_or_default();
        self.enqueue(
            EwdsEventType::OrderStatus,
            occurred_at,
            orders
                .into_iter()
                .map(EwdsOrderDto::from)
                .collect::<Vec<_>>(),
        )
        .await
    }

    pub async fn publish_trade_event(&self, trades: Vec<DbTradeSchema>) -> Result<()> {
        let occurred_at = trades
            .iter()
            .map(|trade| trade.status_updated_at.unwrap_or(trade.creation_time))
            .max()
            .unwrap_or_default();
        self.enqueue(
            EwdsEventType::Trade,
            occurred_at,
            trades
                .into_iter()
                .map(EwdsTradeDto::from)
                .collect::<Vec<_>>(),
        )
        .await
    }

    /// Re-read persisted statuses so replayed events cannot publish stale payloads.
    pub async fn publish_stored_trades(&self, trade_ids: &[String]) -> Result<()> {
        if !self.config.enabled || trade_ids.is_empty() {
            return Ok(());
        }
        let mut trades = Vec::with_capacity(trade_ids.len());
        for trade_id in trade_ids {
            let trade = self
                .db
                .trades()
                .find_one(mongodb::bson::doc! {"trade_uuid": trade_id})
                .await?
                .with_context(|| format!("Missing trade {} for status notification", trade_id))?;
            trades.push(trade);
        }
        self.publish_trade_event(trades).await
    }

    pub async fn publish_clearing_result_event(
        &self,
        clearing_results: Vec<ClearingResultSchema>,
    ) -> Result<()> {
        let occurred_at = clearing_results
            .iter()
            .map(|clearing_result| clearing_result.clearing_time)
            .max()
            .unwrap_or_default();
        self.enqueue(
            EwdsEventType::ClearingResult,
            occurred_at,
            clearing_results
                .into_iter()
                .map(EwdsClearingResultDto::from)
                .collect::<Vec<_>>(),
        )
        .await
    }

    pub async fn publish_market_event(
        &self,
        markets: Vec<EwdsMarketDto>,
        occurred_at: DateTime<Utc>,
    ) -> Result<()> {
        self.enqueue(EwdsEventType::Market, occurred_at, markets)
            .await
    }

    async fn enqueue<T: Serialize>(
        &self,
        event_type: EwdsEventType,
        occurred_at: DateTime<Utc>,
        data: T,
    ) -> Result<()> {
        let event_id = Uuid::new_v4().to_string();
        let key = format!(
            "{}:{}",
            self.source.as_deref().unwrap_or(&event_id),
            event_type
        );
        let envelope = EwdsEventEnvelope {
            event_id: event_id.clone(),
            event_type,
            occurred_at: occurred_at.to_rfc3339(),
            data,
        };

        notification_outbox::enqueue(
            &self.db,
            &key,
            &event_id,
            event_type,
            &serde_json::to_string(&envelope)?,
        )
        .await
    }

    pub async fn deliver_next(&self) -> Result<bool> {
        let Some(event) = notification_outbox::next(&self.db).await? else {
            return Ok(false);
        };
        tokio::time::timeout(
            Duration::from_millis(self.config.response_send_timeout_ms),
            send_message_with_fqcn(
                &self.client,
                &self.config,
                self.config.event_publish_fqcn.clone(),
                event.event_id,
                self.config.event_topic(event.event_type).to_string(),
                event.payload,
                true,
            ),
        )
        .await
        .with_context(|| format!("Timed out delivering notification {}", event.key))?
        .with_context(|| format!("Delivering notification {}", event.key))?;
        notification_outbox::delivered(&self.db, &event.key).await?;
        Ok(true)
    }

    pub async fn run(self) {
        let mut retry_delay = Duration::from_secs(1);
        loop {
            match self.deliver_next().await {
                Ok(true) => retry_delay = Duration::from_secs(1),
                Ok(false) => sleep(Duration::from_secs(1)).await,
                Err(error) => {
                    error!(?retry_delay, "Retaining EWDS notification for retry: {error:#}");
                    sleep(retry_delay).await;
                    retry_delay = (retry_delay * 2).min(Duration::from_secs(60));
                }
            }
        }
    }
}

pub async fn start_ewds_event_subscriber(db: DatabaseWrapper, config: EwdsHandlerConfig) {
    if !config.enabled {
        info!("EWDS event subscriber disabled");
        return;
    }

    info!(
        "Starting EWDS event subscriber (gateway={}, fqcn={})",
        config.gateway_url, config.event_subscribe_fqcn
    );

    let client = event_client(&config);
    let db = &db;
    let locks: std::collections::HashMap<_, _> = SUBSCRIBED_EVENT_TYPES
        .iter()
        .map(|t| (t.as_str(), tokio::sync::Mutex::new(())))
        .collect();
    let recover = |topic: EwdsEventType, event: Option<EwdsEventEnvelope<Value>>| {
        let lock = &locks[topic.as_str()];
        async move {
            let _guard = lock.lock().await;
            crate::ewds_inbox::recover(db, topic, event.as_ref()).await;
        }
    };
    let startup =
        futures::future::join_all(SUBSCRIBED_EVENT_TYPES.into_iter().map(|t| recover(t, None)));
    let subscriber = client.run_event_subscriber(&SUBSCRIBED_EVENT_TYPES, |event| {
        let accepted = recover(event.event_type, Some(event));
        async move {
            accepted.await;
            Ok(())
        }
    });
    tokio::join!(startup, subscriber);
}

/// The client the subscriber polls events with. It only polls, so the query settings keep their
/// defaults.
fn event_client(config: &EwdsHandlerConfig) -> EwdsClient {
    EwdsClient::new(EwdsClientConfig {
        gateway_base: config.gateway_url.clone(),
        topic_owner: config.topic_owner.clone(),
        topic_version: config.topic_version.clone(),
        consumer_client_id: config.request_client_id.clone(),
        event_poll_interval_ms: config.event_poll_interval_ms,
        event_publish_fqcn: config.event_publish_fqcn.clone(),
        event_subscribe_fqcn: config.event_subscribe_fqcn.clone(),
        event_batch_size: config.request_batch_size,
        event_topics: config.event_topics.clone(),
        ..EwdsClientConfig::from_env(
            "EWDS_REQUEST_CLIENT_ID",
            "gsyoffchainstorage",
            config.response_send_timeout_ms,
        )
    })
}

pub async fn handle_event(db: &DatabaseWrapper, envelope: EwdsEventEnvelope<Value>) -> Result<()> {
    match envelope.event_type {
        EwdsEventType::Measurements => {
            let measurements = parse_batch(envelope.data, |measurement: EwdsMeasurementDto| {
                let mut measurement = MeasurementSchema::try_from(measurement)?;
                measurement.facility_id =
                    primitives::utils::validate_offchain_actor_id(&measurement.facility_id)?;
                measurement.community_uuid =
                    primitives::utils::validate_offchain_actor_id(&measurement.community_uuid)?;
                Ok(measurement)
            })?;
            retry_db_write(|| insert_measurements(db, &measurements)).await?;
        }
        EwdsEventType::Facility => {
            let facilities = parse_batch(envelope.data, |dto: EwdsFacilityDto| {
                FacilitySchema::try_from(dto).and_then(FacilitySchema::normalize_ids)
            })?;
            let store = db.facilities();
            retry_db_write(|| store.store(facilities.clone())).await?;
        }
        EwdsEventType::Site => {
            let sites = parse_batch(envelope.data, |dto: EwdsSiteDto| SiteSchema::try_from(dto).and_then(SiteSchema::normalize_ids))?;
            let store = db.sites();
            retry_db_write(|| store.store(sites.clone())).await?;
        }
        EwdsEventType::Community => {
            let communities = parse_batch(envelope.data, |dto: EwdsCommunityDto| {
                EnergyCommunitySchema::try_from(dto).and_then(EnergyCommunitySchema::normalize_ids)
            })?;
            let store = db.communities();
            retry_db_write(|| store.store(communities.clone())).await?;
        }
        other => {
            return Err(invalid_event(anyhow!(
                "{} events are not handled by the off-chain storage",
                other
            )))
        }
    }
    Ok(())
}

/// Runs `write` up to `DB_WRITE_ATTEMPTS` times. A duplicate key is not retried and marks the
/// event as invalid, because writing it again would fail the same way.
async fn retry_db_write<T, F, Fut>(write: F) -> Result<T>
where
    F: Fn() -> Fut,
    Fut: Future<Output = Result<T>>,
{
    let mut attempt = 1;
    loop {
        match write().await {
            Err(error) if is_duplicate_key(&error) => return Err(invalid_event(error)),
            Err(error) if is_invalid_event(&error) => return Err(error),
            Err(error) if attempt < DB_WRITE_ATTEMPTS => {
                warn!(
                    "EWDS event DB write failed (attempt {}): {:#}",
                    attempt, error
                );
                sleep(Duration::from_millis(
                    DB_RETRY_DELAY_MS * u64::from(attempt),
                ))
                .await;
                attempt += 1;
            }
            result => return result,
        }
    }
}

fn is_duplicate_key(error: &anyhow::Error) -> bool {
    format!("{error:#}").contains("E11000")
}
