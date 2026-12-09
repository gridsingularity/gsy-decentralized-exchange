use gsy_matching_engine::algorithms::{MatchOrders, PayAsClearPricing};
use gsy_matching_engine::models::{Attributes, BidOfferMatch, MatchType, MatchingData, Order, Requirements};
use primitives::db_api_schema::orders::{EnergyType, OrderEnum, OrderStatus};
use primitives::MatchingAlgorithm;

fn order(
    id: &str,
    side: OrderEnum,
    rate: u64,
    partner: Option<&str>,
    preferred: Option<u64>,
) -> Order {
    Order {
        order_id: id.into(),
        order_type: side,
        status: OrderStatus::Submitted,
        market_id: "market".into(),
        time_slot: 100,
        book_position: 90,
        energy: 10,
        energy_rate: rate,
        created_by: id.into(),
        requirements: (partner.is_some() || preferred.is_some()).then(|| Requirements {
            trading_partner_ids: partner.into_iter().map(str::to_owned).collect(),
            energy_sources: vec![],
            preferred_energy_rate: preferred,
        }),
        attributes: None,
    }
}

fn run(algorithm: &MatchingAlgorithm, bids: Vec<Order>, offers: Vec<Order>) -> Vec<BidOfferMatch> {
    let mut book = MatchingData::new("market".into(), 100, bids, offers).unwrap();
    algorithm.match_orders(&mut book).unwrap()
}

#[test]
fn earlier_eligible_counterparty_wins_even_if_the_book_or_price_favors_the_later_one() {
    for algorithm in [MatchingAlgorithm::PayAsBid, MatchingAlgorithm::PayAsClear] {
        for competing_bids in [true, false] {
            let (mut first, mut second, mut counter) = if competing_bids {
                (order("first", OrderEnum::Bid, 20, Some("counter"), None),
                 order("second", OrderEnum::Bid, 30, Some("counter"), None),
                 order("counter", OrderEnum::Offer, 10, None, None))
            } else {
                (order("first", OrderEnum::Offer, 15, Some("counter"), None),
                 order("second", OrderEnum::Offer, 10, Some("counter"), None),
                 order("counter", OrderEnum::Bid, 20, None, None))
            };
            first.book_position = 1;
            second.book_position = 2;
            for position in [0, 3] {
                counter.book_position = position;
                let competitors = vec![second.clone(), first.clone()];
                let pairs = if competing_bids {
                    run(&algorithm, competitors, vec![counter.clone()])
                } else {
                    run(&algorithm, vec![counter.clone()], competitors)
                };
                assert_eq!(pairs.len(), 1);
                assert_eq!(pairs[0].match_type, MatchType::Preferred);
                let winner = if competing_bids { &pairs[0].bid } else { &pairs[0].offer };
                assert_eq!(winner.created_by, "first");
            }
        }
    }
}

#[test]
fn each_side_must_accept_the_counterparty() {
    // The balanced standard book uses min_bid when both sides are exhausted.
    for (algorithm, normal_price) in [
        (MatchingAlgorithm::PayAsBid, 20),
        (MatchingAlgorithm::PayAsClear, 20),
    ] {
        for (buyer_partner, seller_partner, eligible) in [
            (None, None, false),
            (Some("seller"), None, true),
            (None, Some("buyer"), true),
            (Some("seller"), Some("buyer"), true),
            (Some("unavailable"), None, false),
            (None, Some("unavailable"), false),
            (Some("seller"), Some("another-buyer"), false),
            (Some("another-seller"), Some("buyer"), false),
        ] {
            let bid = order("buyer", OrderEnum::Bid, 20, buyer_partner, Some(15));
            let offer = order("seller", OrderEnum::Offer, 10, seller_partner, Some(12));
            let matches = run(&algorithm, vec![bid], vec![offer]);
            assert_eq!(matches.len(), 1);
            assert_eq!(
                matches[0].energy_rate,
                if eligible { 15 } else { normal_price }
            );
            assert_eq!(
                matches[0].match_type,
                if eligible {
                    MatchType::Preferred
                } else {
                    MatchType::Standard
                }
            );
        }
    }
}

#[test]
fn preferred_pay_as_bid_price_is_independent_of_standard_clearing_policy() {
    for pricing in [
        PayAsClearPricing::MaxOffer,
        PayAsClearPricing::MinBid,
        PayAsClearPricing::Midpoint,
    ] {
        let bid = order("buyer", OrderEnum::Bid, 20, Some("seller"), Some(15));
        let offer = order("seller", OrderEnum::Offer, 10, Some("buyer"), Some(12));
        let mut book = MatchingData::new("market".into(), 100, vec![bid], vec![offer]).unwrap();
        let matches = MatchingAlgorithm::PayAsClear
            .match_orders_with_pricing(&mut book, pricing)
            .unwrap();
        assert_eq!(matches.len(), 1);
        assert_eq!(matches[0].energy_rate, 15);
        assert_eq!(matches[0].match_type, MatchType::Preferred);
    }
}

#[test]
fn self_trades_are_rejected_in_both_phases() {
    for algorithm in [MatchingAlgorithm::PayAsBid, MatchingAlgorithm::PayAsClear] {
        for (bid_partner, offer_partner) in [
            (None, None),
            (Some("actor"), None),
            (None, Some("actor")),
            (Some("actor"), Some("actor")),
        ] {
            let mut bid = order("bid", OrderEnum::Bid, 20, bid_partner, Some(15));
            let mut offer = order("offer", OrderEnum::Offer, 10, offer_partner, Some(15));
            bid.created_by = "actor".into();
            offer.created_by = "actor".into();
            assert!(run(&algorithm, vec![bid], vec![offer]).is_empty());
        }
    }
}

#[test]
fn absent_preferred_rates_use_each_orders_normal_rate() {
    for algorithm in [MatchingAlgorithm::PayAsBid, MatchingAlgorithm::PayAsClear] {
        for (
            bid_rate,
            offer_rate,
            bid_partner,
            offer_partner,
            bid_preferred,
            offer_preferred,
            price,
        ) in [
            (20, 10, Some("seller"), None, Some(10), None, 10),
            (20, 10, None, Some("buyer"), None, Some(20), 20),
            (15, 15, Some("seller"), Some("buyer"), None, None, 15),
            (15, 15, None, Some("buyer"), Some(0), Some(0), 15),
            (20, 10, Some("seller"), None, Some(15), None, 15),
            (20, 10, None, Some("buyer"), None, Some(12), 20),
            (20, 10, Some("seller"), Some("buyer"), None, None, 20),
            (20, 10, None, Some("buyer"), Some(0), Some(0), 20),
        ] {
            let bid = order(
                "buyer",
                OrderEnum::Bid,
                bid_rate,
                bid_partner,
                bid_preferred,
            );
            let offer = order(
                "seller",
                OrderEnum::Offer,
                offer_rate,
                offer_partner,
                offer_preferred,
            );
            let matches = run(&algorithm, vec![bid], vec![offer]);
            assert_eq!(matches.len(), 1);
            assert_eq!(matches[0].energy_rate, price);
            assert_eq!(matches[0].match_type, MatchType::Preferred);
        }
    }
}

#[test]
fn incompatible_effective_rates_fall_back_to_normal_prices() {
    // The balanced standard book uses min_bid when both sides are exhausted.
    for (algorithm, price) in [
        (MatchingAlgorithm::PayAsBid, 20),
        (MatchingAlgorithm::PayAsClear, 20),
    ] {
        for (bid_preferred, offer_preferred) in
            [(Some(9), Some(12)), (Some(9), None), (None, Some(21))]
        {
            let bid = order("buyer", OrderEnum::Bid, 20, Some("seller"), bid_preferred);
            let offer = order(
                "seller",
                OrderEnum::Offer,
                10,
                Some("buyer"),
                offer_preferred,
            );
            let matches = run(&algorithm, vec![bid], vec![offer]);
            assert_eq!(matches.len(), 1);
            assert_eq!(matches[0].energy_rate, price);
            assert_eq!(matches[0].match_type, MatchType::Standard);
        }
        let bid = order("buyer", OrderEnum::Bid, 8, Some("seller"), Some(9));
        let offer = order("seller", OrderEnum::Offer, 10, Some("buyer"), Some(12));
        assert!(run(&algorithm, vec![bid], vec![offer]).is_empty());
    }
}

#[test]
fn compatible_preferred_rates_supersede_normal_price_limits() {
    for algorithm in [MatchingAlgorithm::PayAsBid, MatchingAlgorithm::PayAsClear] {
        for (bid_rate, offer_rate, bid_preferred, offer_preferred) in [
            (20, 10, 5, 5),
            (20, 10, 25, 25),
            (20, 10, 5, 4),
            (20, 10, 25, 22),
            (8, 10, 15, 12),
        ] {
            let bid = order(
                "buyer",
                OrderEnum::Bid,
                bid_rate,
                Some("seller"),
                Some(bid_preferred),
            );
            let offer = order(
                "seller",
                OrderEnum::Offer,
                offer_rate,
                Some("buyer"),
                Some(offer_preferred),
            );
            let matches = run(&algorithm, vec![bid], vec![offer]);
            assert_eq!(matches.len(), 1);
            assert_eq!(matches[0].energy_rate, bid_preferred);
            assert_eq!(matches[0].match_type, MatchType::Preferred);
        }
    }
}

#[test]
fn seller_only_preference_takes_priority_over_a_higher_standard_bid() {
    for algorithm in [MatchingAlgorithm::PayAsBid, MatchingAlgorithm::PayAsClear] {
        let other = order("other-buyer", OrderEnum::Bid, 25, None, None);
        let bid = order("buyer", OrderEnum::Bid, 20, None, None);
        let offer = order("seller", OrderEnum::Offer, 10, Some("buyer"), Some(20));
        let matches = run(&algorithm, vec![other, bid], vec![offer]);
        assert_eq!(matches.len(), 1);
        assert_eq!(matches[0].bid.created_by, "buyer");
        assert_eq!(matches[0].energy_rate, 20);
    }
}

#[test]
fn remaining_preferred_quantity_can_match_in_the_standard_phase() {
    for algorithm in [MatchingAlgorithm::PayAsBid, MatchingAlgorithm::PayAsClear] {
        let mut bid = order("buyer", OrderEnum::Bid, 20, Some("seller"), Some(15));
        bid.energy = 15;
        let preferred = order("seller", OrderEnum::Offer, 12, None, None);
        let mut standard = order("other-seller", OrderEnum::Offer, 10, None, None);
        standard.energy = 5;
        let matches = run(&algorithm, vec![bid], vec![standard, preferred]);
        assert_eq!(matches.len(), 2);
        assert_eq!(matches[0].offer.created_by, "seller");
        assert_eq!(matches[0].energy_rate, 15);
        let residual = matches[0].residual_bid.as_ref().unwrap();
        assert_eq!(residual.energy, 5);
        assert_eq!(&matches[1].bid, residual);
        assert_eq!(matches[1].offer.created_by, "other-seller");
        assert_eq!(
            matches.iter().map(|item| item.selected_energy).sum::<u64>(),
            15
        );
    }
}

#[test]
fn preferred_offer_residual_is_reused_in_the_standard_phase() {
    for algorithm in [MatchingAlgorithm::PayAsBid, MatchingAlgorithm::PayAsClear] {
        let bid = order("buyer", OrderEnum::Bid, 20, Some("seller"), Some(15));
        let mut offer = order("seller", OrderEnum::Offer, 12, None, None);
        offer.energy = 15;
        let mut standard = order("other-buyer", OrderEnum::Bid, 20, None, None);
        standard.energy = 5;
        let matches = run(&algorithm, vec![standard, bid], vec![offer]);

        assert_eq!(matches.len(), 2);
        assert_eq!(matches[0].bid.created_by, "buyer");
        let residual = matches[0].residual_offer.as_ref().unwrap();
        assert_eq!(residual.energy, 5);
        assert_ne!(residual.order_id, matches[0].offer.order_id);
        assert_eq!(&matches[1].offer, residual);
        assert_eq!(matches[1].bid.order_id, "other-buyer");
        assert!(matches[1].residual_offer.is_none());
        assert_eq!(
            matches.iter().map(|item| item.selected_energy).sum::<u64>(),
            15
        );
    }
}

#[test]
fn latest_residual_after_multiple_preferred_fills_is_reused() {
    for algorithm in [MatchingAlgorithm::PayAsBid, MatchingAlgorithm::PayAsClear] {
        for residual_is_bid in [true, false] {
            let mut bid = order("buyer", OrderEnum::Bid, 20, Some("seller"), Some(15));
            let mut offer = order("seller", OrderEnum::Offer, 15, None, None);
            let (bids, offers) = if residual_is_bid {
                bid.energy = 25;
                let mut second_offer = offer.clone();
                second_offer.order_id = "second-offer".into();
                let mut standard = order("other-seller", OrderEnum::Offer, 10, None, None);
                standard.energy = 5;
                (vec![bid], vec![standard, offer, second_offer])
            } else {
                offer.energy = 25;
                let mut second_bid = bid.clone();
                second_bid.order_id = "second-bid".into();
                let mut standard = order("other-buyer", OrderEnum::Bid, 20, None, None);
                standard.energy = 5;
                (vec![standard, bid, second_bid], vec![offer])
            };
            let matches = run(&algorithm, bids, offers);
            assert_eq!(matches.len(), 3);
            assert_eq!(
                matches.iter().map(|item| item.match_type).collect::<Vec<_>>(),
                vec![
                    MatchType::Preferred,
                    MatchType::Preferred,
                    MatchType::Standard,
                ]
            );
            let (first_residual, latest_residual, standard_order) = if residual_is_bid {
                (
                    &matches[0].residual_bid,
                    &matches[1].residual_bid,
                    &matches[2].bid,
                )
            } else {
                (
                    &matches[0].residual_offer,
                    &matches[1].residual_offer,
                    &matches[2].offer,
                )
            };
            let first_residual = first_residual.as_ref().unwrap();
            let latest_residual = latest_residual.as_ref().unwrap();
            assert_eq!(
                if residual_is_bid {
                    &matches[1].bid
                } else {
                    &matches[1].offer
                },
                first_residual,
            );
            assert_eq!(first_residual.energy, 15);
            assert_eq!(latest_residual.energy, 5);
            assert_ne!(first_residual.order_id, latest_residual.order_id);
            assert_eq!(standard_order, latest_residual);
            assert_eq!(
                matches.iter().map(|item| item.selected_energy).sum::<u64>(),
                25
            );
        }
    }
}

#[test]
fn standard_fills_consume_the_preceding_residual() {
    for algorithm in [MatchingAlgorithm::PayAsBid, MatchingAlgorithm::PayAsClear] {
        for residual_is_bid in [true, false] {
            let mut bid = order("buyer", OrderEnum::Bid, 20, None, None);
            let mut offer = order("seller", OrderEnum::Offer, 10, None, None);
            let (bids, offers) = if residual_is_bid {
                bid.energy = 25;
                let mut second = offer.clone();
                second.order_id = "second-offer".into();
                (vec![bid], vec![offer, second])
            } else {
                offer.energy = 25;
                let mut second = bid.clone();
                second.order_id = "second-bid".into();
                (vec![bid, second], vec![offer])
            };
            let matches = run(&algorithm, bids, offers);
            assert_eq!(matches.len(), 2);
            assert!(matches
                .iter()
                .all(|item| item.match_type == MatchType::Standard));
            let (residual, next_order, last_residual) = if residual_is_bid {
                (
                    &matches[0].residual_bid,
                    &matches[1].bid,
                    &matches[1].residual_bid,
                )
            } else {
                (
                    &matches[0].residual_offer,
                    &matches[1].offer,
                    &matches[1].residual_offer,
                )
            };
            assert_eq!(next_order, residual.as_ref().unwrap());
            assert_eq!(next_order.energy, 15);
            assert_eq!(last_residual.as_ref().unwrap().energy, 5);
            assert_eq!(
                matches.iter().map(|item| item.selected_energy).sum::<u64>(),
                20
            );
        }
    }
}

#[test]
fn listed_sources_and_partners_are_alternatives_but_both_filters_must_match() {
    for algorithm in [MatchingAlgorithm::PayAsBid, MatchingAlgorithm::PayAsClear] {
        let mut bid = order("buyer", OrderEnum::Bid, 20, None, Some(15));
        let req = bid.requirements.as_mut().unwrap();
        req.energy_sources = vec![EnergyType::Pv, EnergyType::Hydro];
        req.trading_partner_ids = vec!["later".into(), "earlier".into()];
        bid.book_position = 3;
        let mut earlier = order("earlier", OrderEnum::Offer, 12, Some("buyer"), None);
        earlier.attributes = Some(Attributes {
            energy_type: EnergyType::Hydro,
        });
        earlier.book_position = 1;
        let mut later = order("later", OrderEnum::Offer, 10, None, None);
        later.attributes = Some(Attributes {
            energy_type: EnergyType::Pv,
        });
        later.book_position = 2;

        let matched = run(&algorithm, vec![bid.clone()], vec![later, earlier.clone()]);
        assert_eq!(matched.len(), 1);
        assert_eq!(matched[0].offer.created_by, "earlier");
        assert_eq!(
            (matched[0].match_type, matched[0].energy_rate),
            (MatchType::Preferred, 15)
        );

        for (owners, source, expected) in [
            (vec![], EnergyType::Hydro, MatchType::Preferred),
            (
                vec!["earlier".into()],
                EnergyType::Green,
                MatchType::Standard,
            ),
            (vec!["other".into()], EnergyType::Pv, MatchType::Standard),
            (vec![], EnergyType::None, MatchType::Standard),
        ] {
            bid.requirements.as_mut().unwrap().trading_partner_ids = owners;
            earlier.requirements = None;
            earlier.attributes = Some(Attributes {
                energy_type: source,
            });
            let matched = run(&algorithm, vec![bid.clone()], vec![earlier.clone()]);
            assert_eq!(matched[0].match_type, expected);
        }
    }
}
