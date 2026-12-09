use super::static_tariff::StaticTariff;
use crate::node_connector::orders::calculate_order_rate;
use anyhow::{bail, Result};
use gsy_offchain_primitives::db_api_schema::market::MarketTopologySchema;
use gsy_offchain_primitives::db_api_schema::price_limits::{
    GridPriceSource, MarketPriceLimitsSchema,
};

/// Price range of a market's orders for one delivery slot, in currency per kWh. Bids ramp
/// from `min_rate` up to `max_rate` and offers the other way.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct PriceLimits {
    pub min_rate: f64,
    pub max_rate: f64,
}

impl PriceLimits {
    /// A reversed or empty range would start bids at or above offers, so it is an error and
    /// the caller publishes no orders for that market and slot.
    fn new(min_rate: f64, max_rate: f64) -> Result<Self> {
        if !min_rate.is_finite() || !max_rate.is_finite() || min_rate < 0.0 {
            bail!("price limits must be finite and non-negative, got {min_rate}..{max_rate}");
        }
        if min_rate >= max_rate {
            bail!("price floor {min_rate} is not below the ceiling {max_rate}");
        }
        Ok(Self { min_rate, max_rate })
    }

    /// The `(bid, offer)` rates at `now` of a slot whose market window is
    /// `[open_time, close_time]`: bids ramp up from the floor, offers down from the ceiling.
    pub fn rates_at(&self, now: u64, open_time: u64, close_time: u64) -> (f64, f64) {
        let rate = |increasing| {
            calculate_order_rate(
                self.min_rate,
                self.max_rate,
                now,
                open_time,
                close_time,
                increasing,
            )
        };
        (rate(true), rate(false))
    }
}

impl StaticTariff {
    /// Energy-only range of a community's own market: from the injection price, so a
    /// producer is never worse off than feeding into the grid, to the tariff's energy price,
    /// so a consumer never pays more for the energy than the utility charges.
    pub fn intra_community_limits(
        &self,
        community_name: &str,
        time_slot: u64,
    ) -> Result<PriceLimits> {
        let tariff = self.components_at(community_name, time_slot);
        PriceLimits::new(tariff.injection, tariff.energy)
    }

    /// Range of a community's order in the inter-community market, whose price carries the
    /// grid transport between the communities: the ceiling is the community's energy price
    /// plus a grid price. `dynamic_grid` is the grid price of the slot from the community's
    /// dynamic source; without it the tariff file's grid component is used.
    pub fn inter_community_limits(
        &self,
        community_name: &str,
        time_slot: u64,
        dynamic_grid: Option<f64>,
    ) -> Result<PriceLimits> {
        let tariff = self.components_at(community_name, time_slot);
        let grid = dynamic_grid.unwrap_or(tariff.grid);
        if !grid.is_finite() || grid < 0.0 {
            bail!("grid price must be finite and non-negative, got {grid}");
        }
        PriceLimits::new(tariff.injection, tariff.energy + grid)
    }
}

/// The records kept in the off-chain storage of the limits applied to a market, so that a
/// price can be explained later and billing knows what an inter-community price contains.
impl StaticTariff {
    /// Record of [`Self::intra_community_limits`] for `market`.
    pub fn intra_community_record(
        &self,
        market: &MarketTopologySchema,
        limits: PriceLimits,
        now: u64,
    ) -> MarketPriceLimitsSchema {
        let tariff = self.components_at(&market.community_name, market.time_slot as u64);
        MarketPriceLimitsSchema {
            market_id: market.market_id.clone(),
            community_name: market.community_name.clone(),
            time_slot: market.time_slot,
            creation_time: now as u32,
            min_rate: limits.min_rate,
            max_rate: limits.max_rate,
            injection: tariff.injection,
            energy: tariff.energy,
            grid: None,
            grid_source: None,
        }
    }

    /// Record of [`Self::inter_community_limits`] for `community_name` in the
    /// inter-community `market`, given the same `dynamic_grid`.
    pub fn inter_community_record(
        &self,
        market: &MarketTopologySchema,
        community_name: &str,
        limits: PriceLimits,
        dynamic_grid: Option<f64>,
        now: u64,
    ) -> MarketPriceLimitsSchema {
        let tariff = self.components_at(community_name, market.time_slot as u64);
        let (grid, source) = match dynamic_grid {
            Some(grid) => (grid, GridPriceSource::Dynamic),
            None => (tariff.grid, GridPriceSource::Constant),
        };
        MarketPriceLimitsSchema {
            market_id: market.market_id.clone(),
            community_name: community_name.to_string(),
            time_slot: market.time_slot,
            creation_time: now as u32,
            min_rate: limits.min_rate,
            max_rate: limits.max_rate,
            injection: tariff.injection,
            energy: tariff.energy,
            grid: Some(grid),
            grid_source: Some(source),
        }
    }
}
