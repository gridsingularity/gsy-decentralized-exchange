use serde::{Deserialize, Serialize};

/// Where the grid price inside a market's price ceiling came from.
#[derive(Serialize, Deserialize, Debug, Clone, Copy, PartialEq, Eq)]
pub enum GridPriceSource {
    /// The dynamic tariff's price of the delivery slot.
    Dynamic,
    /// The tariff file's grid component: the community has no dynamic source, or its source
    /// had no price for the slot.
    Constant,
}

/// The price range the community client applied to a community's orders in one market, and
/// the tariff components it was built from. All prices in currency per kWh. A community's
/// own market has one record; the inter-community market has one per participating
/// community, since each is priced from its own tariff and source.
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq)]
pub struct MarketPriceLimitsSchema {
    pub market_id: String,
    pub community_name: String,
    pub time_slot: u32,
    pub creation_time: u32,
    pub min_rate: f64,
    pub max_rate: f64,
    /// Injection price: the floor.
    pub injection: f64,
    /// Energy price of the tariff, part of the ceiling.
    pub energy: f64,
    /// Grid price included in the ceiling. `None` when the market's price is energy-only.
    pub grid: Option<f64>,
    pub grid_source: Option<GridPriceSource>,
}

impl MarketPriceLimitsSchema {
    /// Whether `other` states the same limits, whenever it was recorded.
    pub fn same_limits(&self, other: &Self) -> bool {
        let timeless = |record: &Self| Self { creation_time: 0, ..record.clone() };
        timeless(self) == timeless(other)
    }
}
