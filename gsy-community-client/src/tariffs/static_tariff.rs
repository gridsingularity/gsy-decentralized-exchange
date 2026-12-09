use crate::constants::CommunityClientConstants;
use anyhow::{anyhow, bail, Context, Result};
use chrono::{Datelike, TimeZone};
use chrono_tz::Europe::Zurich;
use serde::Deserialize;
use std::collections::BTreeMap;
use tracing::warn;

/// Entry of a year that applies to every community without an entry of its own.
pub const DEFAULT_COMMUNITY: &str = "default";

const BUNDLED_TARIFF: &str = include_str!("../../tariffs/aem_standard.json");

/// Components of a constant tariff, in currency per kWh.
#[derive(Debug, Clone, Copy, PartialEq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TariffComponents {
    pub energy: f64,
    pub grid: f64,
    pub taxes: f64,
    /// Paid to a member for energy injected into the external grid.
    pub injection: f64,
}

impl TariffComponents {
    fn validate(&self) -> Result<()> {
        let values = [
            ("energy", self.energy),
            ("grid", self.grid),
            ("taxes", self.taxes),
            ("injection", self.injection),
        ];
        for (name, value) in values {
            if !value.is_finite() || value < 0.0 {
                bail!("{name} must be a finite, non-negative number, got {value}");
            }
        }
        if self.injection >= self.energy {
            bail!(
                "injection ({}) must be below energy ({}): the price range would be empty",
                self.injection,
                self.energy
            );
        }
        Ok(())
    }
}

/// Calendar year of a delivery slot in Swiss local time, which is what the tariff years
/// follow.
pub fn delivery_year(time_slot: u64) -> i32 {
    Zurich.timestamp_opt(time_slot as i64, 0).unwrap().year()
}

/// Tariff that is flat over the day and changes once a year, per community.
#[derive(Debug, Clone, PartialEq)]
pub struct StaticTariff {
    years: BTreeMap<i32, BTreeMap<String, TariffComponents>>,
}

impl StaticTariff {
    pub fn from_json(json: &str) -> Result<Self> {
        let years: BTreeMap<i32, BTreeMap<String, TariffComponents>> =
            serde_json::from_str(json).context("the tariff file is not valid")?;
        if years.is_empty() {
            bail!("the tariff file holds no year");
        }
        for (year, communities) in &years {
            if !communities.contains_key(DEFAULT_COMMUNITY) {
                bail!("tariff year {year} has no \"{DEFAULT_COMMUNITY}\" entry");
            }
            for (community, components) in communities {
                components
                    .validate()
                    .with_context(|| format!("tariff of {community} for {year}"))?;
            }
        }
        Ok(Self { years })
    }

    pub fn from_file(path: &str) -> Result<Self> {
        let json = std::fs::read_to_string(path)
            .with_context(|| format!("cannot read the tariff file {path}"))?;
        Self::from_json(&json).with_context(|| format!("tariff file {path}"))
    }

    /// The tariff compiled into the binary.
    pub fn bundled() -> Result<Self> {
        Self::from_json(BUNDLED_TARIFF).context("bundled tariff")
    }

    /// The file named by `TARIFF_FILE`, or the bundled tariff when it is not set.
    pub fn load() -> Result<Self> {
        let path = &CommunityClientConstants.TARIFF_FILE;
        if path.is_empty() {
            Self::bundled()
        } else {
            Self::from_file(path)
        }
    }

    /// Fails unless the year of `time_slot` has an entry; meant for the startup check.
    pub fn ensure_covers(&self, time_slot: u64) -> Result<()> {
        let year = delivery_year(time_slot);
        if self.years.contains_key(&year) {
            Ok(())
        } else {
            Err(anyhow!("the tariff file has no entry for {year}"))
        }
    }

    /// Components that apply to `community_name` for the delivery slot `time_slot`. A slot
    /// whose year has no entry uses the latest year present.
    pub fn components_at(&self, community_name: &str, time_slot: u64) -> TariffComponents {
        let year = delivery_year(time_slot);
        let communities = self.years.get(&year).unwrap_or_else(|| {
            let (latest, communities) =
                self.years.last_key_value().expect("validated: at least one year");
            warn!("No tariff for {year}, using the one of {latest}");
            communities
        });
        *communities
            .get(community_name)
            .unwrap_or_else(|| &communities[DEFAULT_COMMUNITY])
    }
}
