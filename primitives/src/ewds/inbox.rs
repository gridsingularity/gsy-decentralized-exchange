//! The subscribe channels a service reads, and the queue of every topic it consumes on them.
//!
//! Which channels carry a topic comes from the gateway's channel layout. A service polls only the
//! channels that carry something it consumes, with one [`EwdsChannelPoller`] each, at the
//! shortest interval of the topics it consumes there. Only the pollers call the gateway: the
//! workers that read the queues, one per channel and topic, cost no requests.

use super::channel::{route_by_payload, EwdsChannelPoller, EwdsChannelPollerConfig};
use super::dto::EwdsInboundMessage;
use super::layout::EwdsChannelLayout;
use super::{
    client_id_for_suffix, env_var, EwdsClient, EwdsClientConfig, EwdsEventType, EwdsOperation,
};
use anyhow::{anyhow, bail, Context, Result};
use futures::future::join_all;
use std::collections::{BTreeMap, HashMap};
use tokio::sync::mpsc::UnboundedReceiver;
use tokio::time::Duration;
use tracing::{error, info, warn};

const SECOND: Duration = Duration::from_secs(1);
const MINUTE: Duration = Duration::from_secs(60);

/// How often each topic has to be read: a default per message kind, so a test topic gets the
/// same as its real one, and the overrides of `EWDS_POLL_INTERVALS`.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct EwdsPollIntervals {
    /// Topic names and channel FQCNs, each with the interval to read it at.
    overrides: HashMap<String, Duration>,
}

impl EwdsPollIntervals {
    /// The overrides of `EWDS_POLL_INTERVALS`; none if it is not set.
    pub fn from_env() -> Result<Self> {
        env_var("EWDS_POLL_INTERVALS")
            .map_or_else(|| Ok(Self::default()), |value| Self::parse(&value))
            .context("invalid EWDS_POLL_INTERVALS")
    }

    /// Parses comma-separated overrides such as `blooo.sub=30s,communityEvent=15m`. A key is a
    /// topic name or a channel FQCN. An interval is a whole number of `ms`, `s`, `m` or `h`,
    /// greater than zero.
    pub fn parse(value: &str) -> Result<Self> {
        let mut overrides = HashMap::new();
        for entry in value
            .split(',')
            .map(str::trim)
            .filter(|entry| !entry.is_empty())
        {
            let (key, interval) = entry
                .split_once('=')
                .ok_or_else(|| anyhow!("'{}' is not key=interval", entry))?;
            let key = key.trim();
            if key.is_empty() {
                bail!("'{}' names no topic or channel", entry);
            }
            let interval =
                parse_interval(interval.trim()).with_context(|| format!("in '{}'", entry))?;
            if overrides.insert(key.to_string(), interval).is_some() {
                bail!("{} is given twice", key);
            }
        }
        Ok(Self { overrides })
    }

    /// How often `topic`, the topic of `event_type`, has to be read.
    pub fn for_event(&self, event_type: EwdsEventType, topic: &str) -> Duration {
        self.for_topic(topic, default_event_interval(event_type))
    }

    /// How often `topic`, the request topic of `operation`, has to be read.
    pub fn for_request(&self, operation: EwdsOperation, topic: &str) -> Duration {
        self.for_topic(topic, default_request_interval(operation))
    }

    /// The interval channel `fqcn` is polled at instead of the intervals of its topics, if one is
    /// set. A channel key is needed where a topic's channels need different intervals, as for
    /// `tradesQuery`, which BLOOO sends rarely but TUM and R2M wait for.
    pub fn for_channel(&self, fqcn: &str) -> Option<Duration> {
        self.overrides.get(fqcn).copied()
    }

    /// The keys that name neither a channel nor a topic of `layout`, most likely misspelt.
    pub fn unknown_keys<'a>(&'a self, layout: &EwdsChannelLayout) -> Vec<&'a str> {
        let mut keys = self
            .overrides
            .keys()
            .filter(|key| {
                !layout.channels.iter().any(|channel| {
                    channel.fqcn == **key
                        || channel
                            .conditions
                            .topics
                            .iter()
                            .any(|topic| topic.topic_name == **key)
                })
            })
            .map(String::as_str)
            .collect::<Vec<_>>();
        keys.sort_unstable();
        keys
    }

    fn for_topic(&self, topic: &str, default: Duration) -> Duration {
        self.overrides.get(topic).copied().unwrap_or(default)
    }
}

/// The pilots' topology changes rarely, so it is read every 15 minutes, and so are the
/// measurements they send on the same channels. Everything else has someone waiting for it.
fn default_event_interval(event_type: EwdsEventType) -> Duration {
    match event_type {
        EwdsEventType::Community
        | EwdsEventType::Facility
        | EwdsEventType::Site
        | EwdsEventType::Measurements => 15 * MINUTE,
        EwdsEventType::Order
        | EwdsEventType::OrderStatus
        | EwdsEventType::Trade
        | EwdsEventType::Market
        | EwdsEventType::ClearingResult => SECOND,
    }
}

/// Every requester waits for its response, but EWAG asks for guarantees of origin rarely and
/// without hurry.
fn default_request_interval(operation: EwdsOperation) -> Duration {
    match operation {
        EwdsOperation::GuaranteesOfOriginQuery => 30 * SECOND,
        EwdsOperation::OrdersQuery
        | EwdsOperation::TradesQuery
        | EwdsOperation::MeasurementsQuery
        | EwdsOperation::CommunitiesQuery
        | EwdsOperation::IdsQuery
        | EwdsOperation::ClearingResultsQuery
        | EwdsOperation::MarketsQuery
        | EwdsOperation::FacilitiesQuery
        | EwdsOperation::FacilitiesValidate => SECOND,
    }
}

fn parse_interval(value: &str) -> Result<Duration> {
    let digits = value
        .find(|ch: char| !ch.is_ascii_digit())
        .unwrap_or(value.len());
    let (amount, unit) = value.split_at(digits);
    let amount = amount
        .parse::<u64>()
        .map_err(|_| anyhow!("'{}' does not start with a whole number", value))?;
    let interval = match unit {
        "ms" => Duration::from_millis(amount),
        "s" => Duration::from_secs(amount),
        "m" => Duration::from_secs(amount.saturating_mul(60)),
        "h" => Duration::from_secs(amount.saturating_mul(3_600)),
        _ => bail!("'{}' does not end in ms, s, m or h", value),
    };
    if interval.is_zero() {
        bail!("'{}' is not greater than zero", value);
    }
    Ok(interval)
}

/// The subscribe channels a service polls, and the queues of the topics it consumes on them.
/// A channel gets its poller with its first route, so a channel that carries nothing the service
/// consumes is never polled.
pub struct EwdsInbox {
    config: EwdsClientConfig,
    layout: EwdsChannelLayout,
    /// One poller per channel, by FQCN.
    pollers: BTreeMap<String, EwdsChannelPoller>,
}

impl EwdsInbox {
    /// An inbox on the channels of `client`'s layout, which is read first if it has not been.
    /// Each channel is polled with the client's consumer ID plus the channel name as `clientId`,
    /// e.g. `gsyoffchainstoragefossub`, so each service keeps its own cursor on each channel.
    pub async fn new(client: &EwdsClient) -> Self {
        let layout = client.layout().await.clone();
        let config = client.config.clone();
        for key in config.poll_intervals.unknown_keys(&layout) {
            warn!(
                "EWDS_POLL_INTERVALS sets an interval for {}, which is neither a channel nor a topic of the gateway",
                key
            );
        }
        Self {
            config,
            layout,
            pollers: BTreeMap::new(),
        }
    }

    /// One queue per subscribe channel that carries the topic of `event_type`, each with the
    /// channel's FQCN.
    pub fn event_routes(
        &mut self,
        event_type: EwdsEventType,
    ) -> Vec<(String, UnboundedReceiver<EwdsInboundMessage>)> {
        let topic = self
            .config
            .event_topics
            .for_event_type(event_type)
            .to_string();
        let interval = self.config.poll_intervals.for_event(event_type, &topic);
        self.sub_channels_carrying(&topic)
            .into_iter()
            .map(|fqcn| {
                let messages = self.poller(&fqcn).route(&topic, interval);
                (fqcn, messages)
            })
            .collect()
    }

    /// One queue per subscribe channel that carries the request topic of `operation`, each with
    /// the channel its responses go to: `X.pub` for `X.sub`. A channel whose reply channel is
    /// missing or lacks the response topic gets no queue, and the gap is logged as an error.
    pub fn request_routes(
        &mut self,
        operation: EwdsOperation,
    ) -> Vec<(String, UnboundedReceiver<EwdsInboundMessage>)> {
        let topics = self.config.topics.for_operation(operation).clone();
        let interval = self
            .config
            .poll_intervals
            .for_request(operation, &topics.request);
        let mut routes = Vec::new();
        for fqcn in self.sub_channels_carrying(&topics.request) {
            match self
                .layout
                .reply_channel(&fqcn, &topics.response)
                .map(str::to_string)
            {
                Ok(reply_fqcn) => {
                    let requests = self.poller(&fqcn).route(&topics.request, interval);
                    routes.push((reply_fqcn, requests));
                }
                Err(error) => error!(
                    "EWDS channel layout: {:#}, so its {} is not answered",
                    error, topics.request
                ),
            }
        }
        routes
    }

    /// The channels the inbox polls, each with the pause between two polls.
    pub fn channels(&self) -> Vec<(&str, Duration)> {
        self.pollers
            .iter()
            .map(|(fqcn, poller)| (fqcn.as_str(), poller.poll_interval()))
            .collect()
    }

    /// Polls every channel that got a route, each until none of its queues is read any more.
    pub async fn run(self) {
        for (fqcn, interval) in self.channels() {
            info!("Polling EWDS channel {} every {:?}", fqcn, interval);
        }
        join_all(self.pollers.into_values().map(EwdsChannelPoller::run)).await;
    }

    fn sub_channels_carrying(&self, topic: &str) -> Vec<String> {
        self.layout
            .sub_channels_carrying(topic)
            .into_iter()
            .map(str::to_string)
            .collect()
    }

    fn poller(&mut self, fqcn: &str) -> &mut EwdsChannelPoller {
        let config = &self.config;
        self.pollers.entry(fqcn.to_string()).or_insert_with(|| {
            EwdsChannelPoller::new(EwdsChannelPollerConfig {
                gateway_base: config.gateway_base.clone(),
                fqcn: fqcn.to_string(),
                client_id: client_id_for_suffix(&config.consumer_client_id, fqcn),
                topic_owner: config.topic_owner.clone(),
                batch_size: config.event_batch_size,
                poll_interval: config.poll_intervals.for_channel(fqcn),
            })
            .with_fallback_router(route_by_payload(
                config.topics.clone(),
                config.event_topics.clone(),
            ))
        })
    }
}
