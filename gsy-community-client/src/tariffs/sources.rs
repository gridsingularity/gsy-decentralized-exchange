//! Which price source sets a community's ceiling in the inter-community market.

use super::aem_dynamic::DynamicTariffClient;
use super::static_tariff::StaticTariff;
use anyhow::{anyhow, bail, Result};
use std::collections::HashMap;

/// Source of the grid price inside a community's inter-community ceiling.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TariffSource {
    /// The grid component of the tariff file. Every community not configured otherwise.
    Default,
    /// AEM's dynamic tariff: a grid price per quarter-hour.
    AemDynamic,
}

impl TariffSource {
    fn parse(name: &str) -> Result<Self> {
        match name {
            "default" => Ok(Self::Default),
            "aem_dynamic" => Ok(Self::AemDynamic),
            other => Err(anyhow!(
                "unknown tariff source \"{other}\" (known: default, aem_dynamic)"
            )),
        }
    }
}

/// The configured source per community, `COMMUNITY=source,...`.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct TariffSources(HashMap<String, TariffSource>);

impl TariffSources {
    pub fn parse(config: &str) -> Result<Self> {
        let mut sources = HashMap::new();
        for entry in config.split(',').map(str::trim).filter(|entry| !entry.is_empty()) {
            let Some((community, source)) = entry.split_once('=') else {
                bail!("tariff source entry \"{entry}\" is not COMMUNITY=source");
            };
            let community = community.trim();
            if community.is_empty() {
                bail!("tariff source entry \"{entry}\" names no community");
            }
            let source = TariffSource::parse(source.trim())?;
            if sources.insert(community.to_string(), source).is_some() {
                bail!("community {community} has more than one tariff source");
            }
        }
        Ok(Self(sources))
    }

    pub fn of(&self, community_name: &str) -> TariffSource {
        self.0.get(community_name).copied().unwrap_or(TariffSource::Default)
    }

    fn uses(&self, source: TariffSource) -> bool {
        self.0.values().any(|configured| *configured == source)
    }
}

/// The configured sources together with the clients that serve them.
#[derive(Clone)]
pub struct InterCommunityTariffs {
    sources: TariffSources,
    aem_dynamic: DynamicTariffClient,
}

impl InterCommunityTariffs {
    pub fn new(sources: TariffSources, aem_dynamic: DynamicTariffClient) -> Self {
        Self { sources, aem_dynamic }
    }

    /// Brings every source some community uses up to date; see
    /// [`DynamicTariffClient::refresh`].
    pub async fn refresh(&self, now: u64, tariff: &StaticTariff) {
        if self.sources.uses(TariffSource::AemDynamic) {
            self.aem_dynamic.refresh(now, tariff).await;
        }
    }

    /// Whether the community's ceiling should carry a dynamic grid price, so that a slot
    /// without one is worth a warning.
    pub fn expects_dynamic_grid(&self, community_name: &str) -> bool {
        match self.sources.of(community_name) {
            TariffSource::Default => false,
            TariffSource::AemDynamic => self.aem_dynamic.is_enabled(),
        }
    }

    /// The dynamic grid price of the community's source for a delivery slot. `None` for a
    /// community on the default source, or when its source has no price for the slot.
    pub fn dynamic_grid(&self, community_name: &str, time_slot: u64) -> Option<f64> {
        match self.sources.of(community_name) {
            TariffSource::Default => None,
            TariffSource::AemDynamic => self.aem_dynamic.grid_at(time_slot),
        }
    }
}
