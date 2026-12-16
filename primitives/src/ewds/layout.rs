//! Which gateway channels carry which topics, read from the gateway once at startup.
//!
//! `scripts/ewds_channels.py` configures the channels from the channel sheet: one pair per
//! partner, `X.pub` for what GSY sends to the partner and `X.sub` for what the partner sends to
//! GSY, each restricted to the partner's DIDs. The `gsy` pair is GSY talking to itself and
//! carries every internal request and response topic on both channels. From this layout the
//! services derive which channels to poll, where an event goes and where a request is answered,
//! so the sheet is the only list of channels. After the channels change, restart the services.

use super::dto::{EwdsChannelDto, EwdsChannelType};
use super::{ewds_rate_limit_backoff_ms, format_response_body, EwdsTopicPair};
use anyhow::{anyhow, bail, Result};
use tokio::time::{sleep, Duration};
use tracing::{error, info, warn};

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct EwdsChannelLayout {
    /// The DID-restricted publish and subscribe channels, each with only the topics of the
    /// services' topic owner.
    pub channels: Vec<EwdsChannelDto>,
}

impl EwdsChannelLayout {
    /// Reads `GET /api/v2/channels`. The services cannot work without the gateway, so this
    /// retries with backoff until the gateway answers.
    pub async fn fetch(gateway_base: &str, topic_owner: &str) -> Self {
        let client = reqwest::Client::new();
        let url = format!("{}/api/v2/channels", gateway_base.trim_end_matches('/'));
        let mut attempt = 0u32;
        loop {
            match fetch_channels(&client, &url).await {
                Ok(channels) => {
                    let layout = Self::new(channels, topic_owner);
                    info!(
                        "Read {} EWDS channels from the gateway",
                        layout.channels.len()
                    );
                    return layout;
                }
                Err(error) => {
                    let delay_ms = ewds_rate_limit_backoff_ms(attempt);
                    warn!(
                        "Reading the EWDS channels from {} failed, retrying in {} ms: {:#}",
                        url, delay_ms, error
                    );
                    attempt = attempt.saturating_add(1);
                    sleep(Duration::from_millis(delay_ms)).await;
                }
            }
        }
    }

    /// The layout of the gateway's `channels`: the publish and subscribe channels restricted to
    /// DIDs, each with only the topics of `topic_owner`.
    ///
    /// Channels restricted by role only are left out. They are not partner channels, and the
    /// retired shared `gsy.intelligent.*` channels, which stay until the partners have switched,
    /// carry the same query topics as `gsy.pub` and `gsy.sub`.
    pub fn new(channels: Vec<EwdsChannelDto>, topic_owner: &str) -> Self {
        let channels = channels
            .into_iter()
            .filter(|channel| {
                channel.channel_type != EwdsChannelType::Other
                    && !channel.conditions.dids.is_empty()
            })
            .map(|mut channel| {
                channel
                    .conditions
                    .topics
                    .retain(|topic| topic.owner == topic_owner);
                channel
            })
            .collect();
        Self { channels }
    }

    /// The subscribe channels that carry `topic`: the ones to poll for it.
    pub fn sub_channels_carrying(&self, topic: &str) -> Vec<&str> {
        self.channels_carrying(EwdsChannelType::Sub, topic)
    }

    /// The publish channels that carry `topic`: an event of the topic goes to each of them.
    pub fn publish_channels_carrying(&self, topic: &str) -> Vec<&str> {
        self.channels_carrying(EwdsChannelType::Pub, topic)
    }

    /// The channel that answers a request read on `sub_fqcn`: `X.pub` for `X.sub`. It is an
    /// error if that channel is missing or does not carry `response_topic`.
    pub fn reply_channel(&self, sub_fqcn: &str, response_topic: &str) -> Result<&str> {
        let Some(partner) = sub_fqcn.strip_suffix(".sub") else {
            bail!("{} is not named like a subscribe channel, X.sub", sub_fqcn);
        };
        let fqcn = format!("{}.pub", partner);
        let channel = self
            .channels
            .iter()
            .find(|channel| channel.channel_type == EwdsChannelType::Pub && channel.fqcn == fqcn)
            .ok_or_else(|| {
                anyhow!(
                    "there is no channel {} to answer requests from {}",
                    fqcn,
                    sub_fqcn
                )
            })?;
        if !carries(channel, response_topic) {
            bail!(
                "{} does not carry {}, the response to requests from {}",
                fqcn,
                response_topic,
                sub_fqcn
            );
        }
        Ok(channel.fqcn.as_str())
    }

    /// The channels of a query caller: the publish channel its request goes to and the
    /// subscribe channel its response comes back on, `gsy.pub` and `gsy.sub`. Partner channels
    /// carry requests only inbound and responses only outbound, so each must be the only
    /// channel of its kind with the topic; anything else is an error.
    pub fn query_channels(&self, topics: &EwdsTopicPair) -> Result<(&str, &str)> {
        Ok((
            self.only_channel_carrying(EwdsChannelType::Pub, &topics.request)?,
            self.only_channel_carrying(EwdsChannelType::Sub, &topics.response)?,
        ))
    }

    /// Logs as errors, and returns, the gaps in the layout for a service that consumes the
    /// topics `consumed`, answers the queries `answered` and publishes the topics `published`:
    /// - a consumed topic or a request topic that no subscribe channel carries,
    /// - a published topic that no publish channel carries,
    /// - a subscribe channel with a request topic whose reply channel lacks the response topic.
    pub fn check(
        &self,
        consumed: &[&str],
        answered: &[EwdsTopicPair],
        published: &[&str],
    ) -> Vec<String> {
        let mut problems = Vec::new();
        let requests = answered.iter().map(|topics| topics.request.as_str());
        for topic in consumed.iter().copied().chain(requests) {
            if self.sub_channels_carrying(topic).is_empty() {
                problems.push(format!(
                    "no subscribe channel carries {}, so it is never received",
                    topic
                ));
            }
        }
        for topics in answered {
            for sub_fqcn in self.sub_channels_carrying(&topics.request) {
                if let Err(error) = self.reply_channel(sub_fqcn, &topics.response) {
                    problems.push(format!(
                        "{}, so its {} is not answered",
                        error, topics.request
                    ));
                }
            }
        }
        for topic in published {
            if self.publish_channels_carrying(topic).is_empty() {
                problems.push(format!(
                    "no publish channel carries {}, so it is never sent",
                    topic
                ));
            }
        }
        for problem in &problems {
            error!("EWDS channel layout: {}", problem);
        }
        problems
    }

    fn channels_carrying(&self, channel_type: EwdsChannelType, topic: &str) -> Vec<&str> {
        self.channels
            .iter()
            .filter(|channel| channel.channel_type == channel_type && carries(channel, topic))
            .map(|channel| channel.fqcn.as_str())
            .collect()
    }

    fn only_channel_carrying(&self, channel_type: EwdsChannelType, topic: &str) -> Result<&str> {
        let kind = match channel_type {
            EwdsChannelType::Pub => "publish",
            _ => "subscribe",
        };
        match self.channels_carrying(channel_type, topic).as_slice() {
            [fqcn] => Ok(fqcn),
            [] => bail!("no {} channel carries {}", kind, topic),
            several => bail!(
                "{} {} channels carry {} ({}), so it is unclear which one to use",
                several.len(),
                kind,
                topic,
                several.join(", ")
            ),
        }
    }
}

fn carries(channel: &EwdsChannelDto, topic: &str) -> bool {
    channel
        .conditions
        .topics
        .iter()
        .any(|carried| carried.topic_name == topic)
}

async fn fetch_channels(client: &reqwest::Client, url: &str) -> Result<Vec<EwdsChannelDto>> {
    let response = client.get(url).send().await?;
    let status = response.status();
    let body = response.text().await?;
    if !status.is_success() {
        bail!("HTTP {}{}", status, format_response_body(&body));
    }
    serde_json::from_str(&body).map_err(|error| {
        anyhow!(
            "the gateway returned no channel list ({}){}",
            error,
            format_response_body(&body)
        )
    })
}
