//! Electricity tariffs of the communities, the source of the order price limits.

mod limits;
mod static_tariff;

pub use limits::PriceLimits;
pub use static_tariff::{delivery_year, StaticTariff, TariffComponents, DEFAULT_COMMUNITY};
