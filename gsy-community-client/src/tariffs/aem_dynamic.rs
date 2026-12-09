//! AEM's dynamic tariff: a grid transport price per quarter-hour, published at 18:00 Swiss
//! time for the next day. Only the grid component varies; the energy price is the constant
//! tariff's.

use super::static_tariff::{StaticTariff, DEFAULT_COMMUNITY};
use crate::constants::CommunityClientConstants;
use anyhow::{anyhow, bail, Context, Result};
use chrono::{DateTime, Days, NaiveDate, NaiveTime, TimeZone, Timelike};
use chrono_tz::Europe::Zurich;
use reqwest::Client;
use serde::Deserialize;
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::sync::{Arc, RwLock};
use tracing::{info, warn};

const GRID_TRANSPORT: &str = "Trasporto";
const PER_KWH: &str = "CHF_kWh";
const SLOT_SEC: u64 = 900;
/// Local hour at which AEM publishes the next day's prices.
const PUBLICATION_HOUR: u32 = 18;
/// Pause between two attempts to fetch the same day.
const RETRY_INTERVAL_SEC: u64 = 3600;

#[derive(Deserialize)]
struct PriceItem {
    name: String,
    unit: String,
    value: f64,
}

#[derive(Deserialize)]
struct FixedPrices {
    electricity: Vec<PriceItem>,
}

#[derive(Deserialize)]
struct DynamicPrice {
    start_timestamp: String,
    grid: Vec<PriceItem>,
}

#[derive(Deserialize)]
struct Response {
    fixed_prices: FixedPrices,
    dynamic_prices: Vec<DynamicPrice>,
}

/// The prices of one response.
#[derive(Debug, Clone, PartialEq)]
pub struct DynamicTariffPrices {
    /// Grid transport price in CHF/kWh by the start of its quarter-hour (UTC seconds).
    pub grid_by_slot: BTreeMap<u64, f64>,
    /// The fixed per-kWh energy price of the response.
    pub energy: f64,
}

pub fn parse_response(body: &str) -> Result<DynamicTariffPrices> {
    let response: Response =
        serde_json::from_str(body).context("unexpected dynamic tariff response")?;
    let mut grid_by_slot = BTreeMap::new();
    for price in &response.dynamic_prices {
        let start = DateTime::parse_from_rfc3339(&price.start_timestamp)
            .with_context(|| format!("start_timestamp {}", price.start_timestamp))?
            .timestamp();
        let grid = price
            .grid
            .iter()
            .find(|item| item.name == GRID_TRANSPORT && item.unit == PER_KWH)
            .ok_or_else(|| {
                anyhow!(
                    "no {GRID_TRANSPORT} price in {PER_KWH} at {}",
                    price.start_timestamp
                )
            })?
            .value;
        if !grid.is_finite() || grid < 0.0 || start < 0 {
            bail!("unusable grid price {grid} at {}", price.start_timestamp);
        }
        grid_by_slot.insert(start as u64, grid);
    }
    let energy = response
        .fixed_prices
        .electricity
        .iter()
        .filter(|item| item.unit == PER_KWH)
        .map(|item| item.value)
        .sum();
    Ok(DynamicTariffPrices { grid_by_slot, energy })
}

/// The Swiss calendar day a timestamp falls on.
pub fn local_day(timestamp: u64) -> NaiveDate {
    Zurich.timestamp_opt(timestamp as i64, 0).unwrap().date_naive()
}

/// First and one-past-last second of a Swiss calendar day, which is 23 or 25 hours long
/// when the clocks change.
pub fn day_bounds(day: NaiveDate) -> (u64, u64) {
    let midnight = |day: NaiveDate| {
        Zurich
            .from_local_datetime(&day.and_time(NaiveTime::MIN))
            .earliest()
            .expect("midnight exists in Europe/Zurich")
            .timestamp() as u64
    };
    (midnight(day), midnight(day + Days::new(1)))
}

#[derive(Default)]
struct Cache {
    grid_by_slot: BTreeMap<u64, f64>,
    complete_days: BTreeSet<NaiveDate>,
    last_attempt: HashMap<NaiveDate, u64>,
}

/// Fetches the dynamic tariff and keeps the published days in memory. Published prices
/// never change, so a complete day is fetched once.
#[derive(Clone)]
pub struct DynamicTariffClient {
    client: Client,
    /// Empty disables the dynamic tariff: nothing is fetched and no slot has a price.
    url: String,
    cache: Arc<RwLock<Cache>>,
}

impl DynamicTariffClient {
    /// `url` defaults to `AEM_DYNAMIC_TARIFF_URL`.
    pub fn new(client: Client, url: Option<String>) -> Self {
        Self {
            client,
            url: url.unwrap_or_else(|| CommunityClientConstants.AEM_DYNAMIC_TARIFF_URL.clone()),
            cache: Arc::new(RwLock::new(Cache::default())),
        }
    }

    pub fn is_enabled(&self) -> bool {
        !self.url.is_empty()
    }

    /// Grid transport price of the delivery slot starting at `time_slot`, if published and
    /// fetched.
    pub fn grid_at(&self, time_slot: u64) -> Option<f64> {
        self.read().grid_by_slot.get(&time_slot).copied()
    }

    pub async fn fetch_day(&self, day: NaiveDate) -> Result<DynamicTariffPrices> {
        let (start, end) = day_bounds(day);
        let iso = |timestamp: u64| Zurich.timestamp_opt(timestamp as i64, 0).unwrap().to_rfc3339();
        // The offset's `+` must reach the server percent-encoded.
        let url = reqwest::Url::parse_with_params(
            &self.url,
            &[("start", iso(start)), ("end", iso(end - 1))],
        )
        .with_context(|| format!("dynamic tariff URL {}", self.url))?;
        let response = self.client.get(url).send().await?;
        let status = response.status();
        let body = response.text().await?;
        if !status.is_success() {
            bail!("HTTP {status}: {}", body.chars().take(200).collect::<String>());
        }
        parse_response(&body)
    }

    /// Fetches today's prices and, from the publication hour on, tomorrow's, unless already
    /// cached. A day that could not be fetched is retried an hour later. Failures are logged
    /// and leave the affected slots without a price.
    pub async fn refresh(&self, now: u64, tariff: &StaticTariff) {
        if !self.is_enabled() {
            return;
        }
        let today = local_day(now);
        let mut days = vec![today];
        if Zurich.timestamp_opt(now as i64, 0).unwrap().hour() >= PUBLICATION_HOUR {
            days.push(today + Days::new(1));
        }
        for day in days {
            if !self.is_due(day, now) {
                continue;
            }
            match self.fetch_day(day).await {
                Ok(prices) => self.store(day, prices, tariff),
                Err(error) => warn!("Dynamic tariff for {day} is not available: {error:#}"),
            }
        }
        self.drop_days_before(today - Days::new(1));
    }

    fn is_due(&self, day: NaiveDate, now: u64) -> bool {
        let mut cache = self.write();
        if cache.complete_days.contains(&day) {
            return false;
        }
        let due = cache
            .last_attempt
            .get(&day)
            .is_none_or(|last| now.saturating_sub(*last) >= RETRY_INTERVAL_SEC);
        if due {
            cache.last_attempt.insert(day, now);
        }
        due
    }

    /// Keeps the quarter-hours of `day` from `prices`; the day counts as complete only if
    /// none is missing. A response that covers another day adds nothing.
    pub fn store(&self, day: NaiveDate, prices: DynamicTariffPrices, tariff: &StaticTariff) {
        let (start, end) = day_bounds(day);
        let of_day: Vec<(u64, f64)> =
            prices.grid_by_slot.range(start..end).map(|(slot, grid)| (*slot, *grid)).collect();
        let expected = ((end - start) / SLOT_SEC) as usize;
        if of_day.len() < expected {
            warn!(
                "Dynamic tariff for {day} holds {} of {expected} quarter-hours",
                of_day.len()
            );
        } else {
            info!("Dynamic tariff for {day} cached ({expected} quarter-hours)");
        }
        let static_energy = tariff.components_at(DEFAULT_COMMUNITY, start).energy;
        if (prices.energy - static_energy).abs() > 1e-6 {
            warn!(
                "Dynamic tariff for {day} states an energy price of {}, the tariff file {}",
                prices.energy, static_energy
            );
        }
        let mut cache = self.write();
        if of_day.len() >= expected {
            cache.complete_days.insert(day);
        }
        cache.grid_by_slot.extend(of_day);
    }

    fn drop_days_before(&self, first_kept: NaiveDate) {
        let (start, _) = day_bounds(first_kept);
        let mut cache = self.write();
        cache.grid_by_slot = cache.grid_by_slot.split_off(&start);
        cache.complete_days = cache.complete_days.split_off(&first_kept);
        cache.last_attempt.retain(|day, _| *day >= first_kept);
    }

    fn read(&self) -> std::sync::RwLockReadGuard<'_, Cache> {
        self.cache.read().unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    fn write(&self) -> std::sync::RwLockWriteGuard<'_, Cache> {
        self.cache.write().unwrap_or_else(|poisoned| poisoned.into_inner())
    }
}
