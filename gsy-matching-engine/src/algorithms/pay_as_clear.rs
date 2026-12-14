use super::PayAsClear;
use crate::models::{BidOfferMatch, MatchingData, Order};
use std::{fmt, str::FromStr};

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum PayAsClearPricing {
    #[default]
    MaxOffer,
    MinBid,
    Midpoint,
}

/// With both sides present, only a single owner across the entire book prevents
/// every pairing. No need to compare each bid with each offer again.
fn has_counterparties<'a>(
    mut bids: impl Iterator<Item = &'a Order>,
    mut offers: impl Iterator<Item = &'a Order>,
) -> bool {
    let (Some(bid), Some(offer)) = (bids.next(), offers.next()) else {
        return false;
    };
    bid.created_by != offer.created_by
        || bids
            .chain(offers)
            .any(|order| order.created_by != bid.created_by)
}

impl PayAsClearPricing {
    pub(super) fn clearing_price(
        self,
        bids: &[Order],
        offers: &[Order],
        max_offer: u64,
        min_bid: u64,
    ) -> u64 {
        let remaining_bids = bids.iter().filter(|bid| bid.energy > 0);
        let remaining_offers = offers.iter().filter(|offer| offer.energy > 0);
        if !has_counterparties(remaining_bids, remaining_offers.clone()) {
            // Only supply that could have served another owner counts after demand runs out.
            let eligible_supply = remaining_offers.filter(|offer| offer.energy_rate <= min_bid);
            return if has_counterparties(bids.iter(), eligible_supply) {
                max_offer
            } else {
                min_bid
            };
        }

        // Distinct counterparties remain, but prices crossed.
        match self {
            Self::MaxOffer => max_offer,
            Self::MinBid => min_bid,
            // Round down in fixed-point units without overflowing the sum.
            Self::Midpoint => max_offer + (min_bid - max_offer) / 2,
        }
    }
}

impl fmt::Display for PayAsClearPricing {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(match self {
            Self::MaxOffer => "max_offer",
            Self::MinBid => "min_bid",
            Self::Midpoint => "midpoint",
        })
    }
}

impl FromStr for PayAsClearPricing {
    type Err = String;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        match value.trim().to_ascii_lowercase().as_str() {
            "max_offer" => Ok(Self::MaxOffer),
            "min_bid" => Ok(Self::MinBid),
            "midpoint" => Ok(Self::Midpoint),
            _ => Err(format!(
                "Unsupported pay-as-clear pricing '{}'. Expected max_offer, min_bid, or midpoint",
                value
            )),
        }
    }
}

impl MatchingData {
    /// Select standard-market pricing without changing the preceding preference phase.
    pub fn pay_as_clear_with_pricing(&mut self, pricing: PayAsClearPricing) -> Vec<BidOfferMatch> {
        let bids = self.bids().to_vec();
        let offers = self.offers().to_vec();
        let (mut matches, remaining_bids, remaining_offers) = self.match_preferences(bids, offers);
        matches.extend(self.match_standard(remaining_bids, remaining_offers, Some(pricing)));
        matches
    }
}

impl PayAsClear for MatchingData {
    type Output = BidOfferMatch;

    fn pay_as_clear(&mut self) -> Vec<Self::Output> {
        self.pay_as_clear_with_pricing(PayAsClearPricing::default())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::models::Requirements;
    use primitives::db_api_schema::orders::{OrderEnum, OrderStatus};

    fn id(value: u8) -> String {
        format!("0x{value:032x}")
    }

    fn order(id_value: u8, order_type: OrderEnum, owner: u8, energy: u64, rate: u64) -> Order {
        Order {
            order_id: id(id_value),
            order_type,
            status: OrderStatus::Submitted,
            market_id: id(99),
            time_slot: 1,
            book_position: 1,
            energy,
            energy_rate: rate,
            created_by: id(owner),
            requirements: None,
            attributes: None,
        }
    }

    #[test]
    fn uses_the_marginal_accepted_offer_price() {
        let mut matching_data = MatchingData::new(
            id(99),
            1,
            vec![
                order(1, OrderEnum::Bid, 1, 3, 20),
                order(2, OrderEnum::Bid, 2, 4, 17),
                order(3, OrderEnum::Bid, 3, 1, 9),
            ],
            vec![
                order(4, OrderEnum::Offer, 4, 3, 8),
                order(5, OrderEnum::Offer, 5, 4, 10),
                order(6, OrderEnum::Offer, 6, 1, 12),
            ],
        )
        .expect("orders should belong to one market slot");

        let matches = matching_data.pay_as_clear();

        assert_eq!(matches.len(), 2);
        assert_eq!(
            matches.iter().map(|item| item.selected_energy).sum::<u64>(),
            7
        );
        assert!(matches.iter().all(|item| item.energy_rate == 10));
        assert!(matches.iter().all(|item| item.bid.order_id != id(3)));
        assert!(matches.iter().all(|item| item.offer.order_id != id(6)));
    }

    #[test]
    fn stops_when_the_bid_curve_drops_below_the_offer_curve() {
        let mut matching_data = MatchingData::new(
            id(99),
            1,
            vec![
                order(1, OrderEnum::Bid, 1, 1, 28),
                order(2, OrderEnum::Bid, 2, 1, 23),
                order(3, OrderEnum::Bid, 3, 1, 17),
            ],
            vec![
                order(4, OrderEnum::Offer, 4, 1, 10),
                order(5, OrderEnum::Offer, 5, 1, 15),
                order(6, OrderEnum::Offer, 6, 1, 21),
            ],
        )
        .expect("orders should belong to one market slot");

        let matches = matching_data.pay_as_clear();

        assert_eq!(matches.len(), 2);
        assert!(matches.iter().all(|item| item.energy_rate == 15));
        assert!(matches.iter().all(|item| item.bid.order_id != id(3)));
        assert!(matches.iter().all(|item| item.offer.order_id != id(6)));
    }

    #[test]
    fn matches_preferences_before_the_standard_market() {
        let mut preferred_bid = order(1, OrderEnum::Bid, 1, 2, 20);
        preferred_bid.requirements = Some(Requirements {
            trading_partner_ids: vec![id(2)],
            energy_sources: vec![],
            preferred_energy_rate: Some(11),
        });
        let mut matching_data = MatchingData::new(
            id(99),
            1,
            vec![
                preferred_bid,
                order(3, OrderEnum::Bid, 3, 3, 20),
                order(4, OrderEnum::Bid, 4, 4, 17),
                order(5, OrderEnum::Bid, 5, 1, 9),
            ],
            vec![
                order(2, OrderEnum::Offer, 2, 2, 11),
                order(6, OrderEnum::Offer, 6, 3, 8),
                order(7, OrderEnum::Offer, 7, 4, 10),
                order(8, OrderEnum::Offer, 8, 1, 12),
            ],
        )
        .expect("orders should belong to one market slot");

        let matches = matching_data.pay_as_clear();
        let preferred_match = matches
            .iter()
            .find(|item| item.bid.order_id == id(1) && item.offer.order_id == id(2))
            .expect("preferred pair should match first");

        assert_eq!(preferred_match.selected_energy, 2);
        assert_eq!(preferred_match.energy_rate, 11);
        let standard_matches = matches
            .iter()
            .filter(|item| item.bid.order_id != id(1))
            .collect::<Vec<_>>();
        assert_eq!(standard_matches.len(), 2);
        assert!(standard_matches.iter().all(|item| item.energy_rate == 10));
    }
}
