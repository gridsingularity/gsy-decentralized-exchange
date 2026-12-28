#![allow(non_snake_case)]

//! Order Book Storage schemas.
//!
//! `DbOrderSchema` is the active EVM/off-chain-storage runtime order shape used by
//! matching, execution, and EWDS order query responses. Additional Intelligent
//! ontology structs are kept alongside it for topic/schema evolution without
//! breaking the current EVM integration path.

use anyhow::{anyhow, Result};
use bson::serde_helpers::{
    chrono_datetime_as_bson_datetime, chrono_datetime_as_bson_datetime_optional,
};
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

use crate::utils::{hex_to_bytes16, NODE_FLOAT_SCALING_FACTOR};

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, PartialOrd)]
#[serde(rename_all = "lowercase")]
pub enum OrderEnum {
    Bid,
    Offer,
}

pub type OrderType = OrderEnum;

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq)]
pub struct DbOrderSchema {
    pub order_id: String,
    pub status: OrderStatus,
    /// Time of the last known status update; absent for legacy records.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        with = "chrono_datetime_as_bson_datetime_optional"
    )]
    pub status_updated_at: Option<DateTime<Utc>>,
    pub order_type: OrderEnum,
    pub market_id: String,
    #[serde(with = "chrono_datetime_as_bson_datetime")]
    pub time_slot: DateTime<Utc>,
    #[serde(with = "chrono_datetime_as_bson_datetime")]
    pub creation_time: DateTime<Utc>,
    pub energy_kWh: f64,
    pub energy_rate: f64,
    /// Original off-chain owner ID; keyed pseudonyms are only used at contract boundaries.
    pub created_by: String,
    pub requirements: Option<DbRequirements>,
    pub attributes: Option<DbAttributes>,
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, PartialOrd)]
#[serde(rename_all = "lowercase")]
pub enum OrderStatus {
    Submitted,
    PartiallyFilled,
    Filled,
    Cancelled,
    Expired,
    Rejected,
    Executed,
}
impl Default for OrderStatus {
    fn default() -> Self {
        Self::Submitted
    }
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq)]
#[serde(rename_all = "snake_case")]
pub enum FlexibilityOrderType {
    FlexibilityOffer,
    FlexibilityBid,
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq)]
pub struct FlexibilityOrderSchema {
    pub order_id: String,
    pub order_type: FlexibilityOrderType,
    pub flexibility_type: String,
    pub available_power: f64,
    /// ISO 8601 duration, for example `PT30M`.
    pub duration: String,
    pub activation_window_start: String,
    pub activation_window_end: String,
    pub price: f64,
    pub currency: String,
    pub created_by: String,
    pub from_asset: String,
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq, PartialOrd)]
pub enum EnergyType {
    #[serde(rename = "GREEN")]
    Green,
    #[serde(rename = "PV")]
    Pv,
    #[serde(rename = "HYDRO")]
    Hydro,
    #[serde(rename = "BIOMASS")]
    Biomass,
    #[serde(rename = "BATTERY")]
    Battery,
    #[serde(rename = "GREY")]
    Grey,
    #[serde(rename = "NONE")]
    None,
}

pub fn energy_type_to_contract(energy_type: &EnergyType) -> u8 {
    match energy_type {
        EnergyType::None => 0,
        EnergyType::Green => 1,
        EnergyType::Pv => 2,
        EnergyType::Hydro => 3,
        EnergyType::Biomass => 4,
        EnergyType::Battery => 5,
        EnergyType::Grey => 6,
    }
}

pub fn energy_type_from_contract(value: u8) -> Option<EnergyType> {
    match value {
        0 => Some(EnergyType::None),
        1 => Some(EnergyType::Green),
        2 => Some(EnergyType::Pv),
        3 => Some(EnergyType::Hydro),
        4 => Some(EnergyType::Biomass),
        5 => Some(EnergyType::Battery),
        6 => Some(EnergyType::Grey),
        _ => None,
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ContractOrderMetadata {
    pub energy_source_mask: u8,
    pub energy_type: u8,
    pub preferred_trading_partners: Vec<[u8; 16]>,
    pub preferred_energy_rate: u64,
}

fn source_mask(sources: &[EnergyType]) -> Result<u8> {
    let mut mask = 0;
    for source in sources {
        let id = energy_type_to_contract(source);
        anyhow::ensure!(id != 0, "NONE is not a preferred energy source");
        let bit = 1 << (id - 1);
        anyhow::ensure!(mask & bit == 0, "Duplicate energySourcePreference");
        mask |= bit;
    }
    Ok(mask)
}

/// Partner IDs must already be on-chain pseudonyms. Sorted hashes let the contract
/// reject duplicates in one pass without assigning meaning to input order.
pub fn order_metadata_to_contract(
    requirements: Option<&DbRequirements>,
    attributes: Option<&DbAttributes>,
) -> Result<ContractOrderMetadata> {
    let mut partners = Vec::new();
    if let Some(req) = requirements {
        for id in &req.trading_partner_ids {
            partners.push(
                hex_to_bytes16(id)
                    .filter(|hash| *hash != [0; 16])
                    .ok_or_else(|| {
                        anyhow!("Partner ID must be an on-chain actor hash before encoding")
                    })?,
            );
        }
        partners.sort_unstable();
        anyhow::ensure!(
            !partners.windows(2).any(|p| p[0] == p[1]),
            "Duplicate preferredTradingPartner"
        );
    }
    Ok(ContractOrderMetadata {
        energy_source_mask: source_mask(requirements.map_or(&[], |r| r.energy_sources.as_slice()))?,
        energy_type: attributes.map_or(0, |a| energy_type_to_contract(&a.energy_type)),
        preferred_trading_partners: partners,
        preferred_energy_rate: requirements
            .and_then(|r| r.preferred_energy_rate)
            .map_or(0, |rate| (rate * NODE_FLOAT_SCALING_FACTOR).round() as u64),
    })
}

/// The indexer resolves all partner pseudonyms before publishing this snapshot.
pub fn order_metadata_from_contract(
    source_mask: u8,
    energy_type: u8,
    preferred_rate: u64,
    partners: Vec<String>,
) -> (Option<DbRequirements>, Option<DbAttributes>) {
    let energy_sources = (1..=u8::BITS as u8)
        .filter(|id| source_mask & (1 << (id - 1)) != 0)
        .filter_map(energy_type_from_contract)
        .collect::<Vec<_>>();
    let requirements = (!partners.is_empty() || !energy_sources.is_empty() || preferred_rate != 0)
        .then_some(DbRequirements {
            trading_partner_ids: partners,
            energy_sources,
            preferred_energy_rate: (preferred_rate != 0)
                .then_some(preferred_rate as f64 / NODE_FLOAT_SCALING_FACTOR),
        });
    let attributes = energy_type_from_contract(energy_type)
        .filter(|kind| *kind != EnergyType::None)
        .map(|energy_type| DbAttributes { energy_type });
    (requirements, attributes)
}

#[derive(Serialize, Deserialize, Debug, Clone, Default, PartialEq, PartialOrd)]
pub struct DbRequirements {
    pub trading_partner_ids: Vec<String>,
    pub energy_sources: Vec<EnergyType>,
    pub preferred_energy_rate: Option<f64>,
}

impl DbRequirements {
    pub fn validate(&self) -> Result<()> {
        let mut owners = std::collections::HashSet::new();
        for owner in &self.trading_partner_ids {
            crate::utils::validate_offchain_actor_id(owner)
                .map_err(|e| anyhow!("Invalid preferredTradingPartner: {e}"))?;
            anyhow::ensure!(owners.insert(owner), "Duplicate preferredTradingPartner");
        }
        source_mask(&self.energy_sources)?;
        Ok(())
    }
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, PartialOrd)]
pub struct DbAttributes {
    pub energy_type: EnergyType,
}
