//! Electricity tariffs of the communities, the source of the order price limits.

pub mod aem_dynamic;
mod limits;
mod sources;
mod static_tariff;

pub use aem_dynamic::DynamicTariffClient;
pub use limits::PriceLimits;
pub use sources::{InterCommunityTariffs, TariffSource, TariffSources};
pub use static_tariff::{delivery_year, StaticTariff, TariffComponents, DEFAULT_COMMUNITY};
