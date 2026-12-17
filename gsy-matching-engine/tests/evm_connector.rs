use gsy_matching_engine::algorithms::PayAsClearPricing;
use gsy_matching_engine::connectors::evm_connector::{
    markets_due_for_clearing, match_markets, match_order_books, partition_orders_by_market_slot,
    TrackedMarket,
};
use gsy_matching_engine::models::Order;
use primitives::db_api_schema::orders::{OrderEnum, OrderStatus};
use primitives::db_api_schema::trades::ClearingStatus;
use primitives::matching::ClearingSchedule;
use primitives::MatchingAlgorithm;
use std::collections::{HashMap, HashSet};

fn id(value: u8) -> String {
    format!("00000000-0000-4000-8000-{value:012x}")
}

fn order(id_value: u8, order_type: OrderEnum, market: u8, time_slot: u64) -> Order {
    Order {
        order_id: id(id_value),
        order_type,
        status: OrderStatus::Submitted,
        market_id: id(market),
        time_slot,
        creation_time: 1,
        energy: 1,
        energy_rate: 1,
        created_by: id(id_value),
        requirements: None,
        attributes: None,
    }
}

#[test]
fn partitions_orders_by_market_and_time_slot() {
    let order_books = partition_orders_by_market_slot(
        vec![
            order(1, OrderEnum::Bid, 1, 100),
            order(2, OrderEnum::Bid, 1, 200),
            order(3, OrderEnum::Bid, 2, 100),
        ],
        vec![
            order(4, OrderEnum::Offer, 1, 100),
            order(5, OrderEnum::Offer, 1, 200),
            order(6, OrderEnum::Offer, 2, 100),
        ],
    )
    .expect("partitioned orders should be valid");

    assert_eq!(order_books.len(), 3);
    for order_book in order_books {
        assert!(order_book
            .bids()
            .iter()
            .all(|order| order.market_id == order_book.market_id()
                && order.time_slot == order_book.time_slot()));
        assert!(order_book
            .offers()
            .iter()
            .all(|order| order.market_id == order_book.market_id()
                && order.time_slot == order_book.time_slot()));
    }
}

#[test]
fn pay_as_clear_calculates_an_independent_price_for_each_order_book() {
    for (pricing, expected_prices) in [
        (PayAsClearPricing::MaxOffer, vec![10, 30]),
        (PayAsClearPricing::MinBid, vec![20, 40]),
        (PayAsClearPricing::Midpoint, vec![15, 35]),
    ] {
        let mut first_bid = order(1, OrderEnum::Bid, 1, 100);
        first_bid.energy_rate = 20;
        let mut first_offer = order(2, OrderEnum::Offer, 1, 100);
        first_offer.energy_rate = 10;
        let mut second_bid = order(3, OrderEnum::Bid, 2, 100);
        second_bid.energy_rate = 40;
        let mut second_offer = order(4, OrderEnum::Offer, 2, 100);
        second_offer.energy_rate = 30;

        // Each book must reach a price crossing to exercise the configured policy.
        let mut first_unmatched_offer = order(6, OrderEnum::Offer, 1, 100);
        first_unmatched_offer.energy_rate = 50;
        let mut second_unmatched_offer = order(8, OrderEnum::Offer, 2, 100);
        second_unmatched_offer.energy_rate = 50;

        let order_books = partition_orders_by_market_slot(
            vec![
                first_bid,
                second_bid,
                order(5, OrderEnum::Bid, 1, 100),
                order(7, OrderEnum::Bid, 2, 100),
            ],
            vec![
                first_offer,
                second_offer,
                first_unmatched_offer,
                second_unmatched_offer,
            ],
        )
        .expect("partitioned orders should be valid");
        let market_matches = match_order_books(order_books, &MatchingAlgorithm::PayAsClear, pricing)
            .expect("partitioned order books should match");

        assert_eq!(market_matches.len(), 2);

        // Each market should produce exactly one match with its own clearing price.
        let mut clearing_prices = market_matches
            .iter()
            .flat_map(|market| market.bid_offer_matches.iter())
            .map(|item| item.energy_rate)
            .collect::<Vec<_>>();
        clearing_prices.sort_unstable();
        assert_eq!(clearing_prices, expected_prices);

        assert!(market_matches.iter().all(|market| {
            market.bid_offer_matches.iter().all(|item| {
                item.bid.market_id == item.offer.market_id && item.bid.time_slot == item.offer.time_slot
            })
        }));

        // Clearing stats should reflect the single match per market.
        let mut computed_prices = market_matches
            .iter()
            .map(|market| market.clearing_result.clearing_price.unwrap())
            .collect::<Vec<_>>();
        computed_prices.sort_unstable();
        assert_eq!(computed_prices, expected_prices);
        assert!(market_matches
            .iter()
            .all(|market| market.clearing_result.clearing_status == ClearingStatus::Partial));
    }
}

#[test]
fn total_supply_and_demand_are_summed_over_the_whole_order_book() {
    let mut first_bid = order(1, OrderEnum::Bid, 1, 100);
    first_bid.energy = 5;
    first_bid.energy_rate = 20;
    let mut second_bid = order(2, OrderEnum::Bid, 1, 100);
    second_bid.energy = 7;
    // Priced below every offer, so this bid never matches but still counts as demand.
    second_bid.energy_rate = 1;
    let mut first_offer = order(3, OrderEnum::Offer, 1, 100);
    first_offer.energy = 3;
    first_offer.energy_rate = 10;
    let mut second_offer = order(4, OrderEnum::Offer, 1, 100);
    second_offer.energy = 4;
    second_offer.energy_rate = 10;

    let order_books = partition_orders_by_market_slot(
        vec![first_bid, second_bid],
        vec![first_offer, second_offer],
    )
    .expect("partitioned orders should be valid");
    let market_matches = match_order_books(
        order_books,
        &MatchingAlgorithm::PayAsClear,
        PayAsClearPricing::default(),
    )
    .expect("partitioned order books should match");

    assert_eq!(market_matches.len(), 1);
    let clearing_result = &market_matches[0].clearing_result;
    assert_eq!(clearing_result.total_supply, Some(7));
    assert_eq!(clearing_result.total_demand, Some(12));
}

#[test]
fn rejected_clearing_still_reports_total_supply_and_demand() {
    let mut bid = order(1, OrderEnum::Bid, 1, 100);
    bid.energy = 5;
    bid.energy_rate = 1;
    let mut offer = order(2, OrderEnum::Offer, 1, 100);
    offer.energy = 3;
    offer.energy_rate = 10;

    let order_books = partition_orders_by_market_slot(vec![bid], vec![offer])
        .expect("partitioned orders should be valid");
    let market_matches = match_order_books(
        order_books,
        &MatchingAlgorithm::PayAsClear,
        PayAsClearPricing::default(),
    )
    .expect("partitioned order books should match");

    assert_eq!(market_matches.len(), 1);
    let clearing_result = &market_matches[0].clearing_result;
    assert_eq!(clearing_result.clearing_status, ClearingStatus::Rejected);
    assert_eq!(clearing_result.total_supply, Some(3));
    assert_eq!(clearing_result.total_demand, Some(5));
    assert_eq!(clearing_result.num_trades, None);
}

#[test]
fn clearing_is_final_when_the_whole_bid_energy_is_matched() {
    let mut bid = order(1, OrderEnum::Bid, 1, 100);
    bid.energy = 5;
    bid.energy_rate = 20;
    let mut first_offer = order(2, OrderEnum::Offer, 1, 100);
    first_offer.energy = 3;
    first_offer.energy_rate = 10;
    // Only partially consumed, so offer energy is left over after clearing.
    let mut second_offer = order(3, OrderEnum::Offer, 1, 100);
    second_offer.energy = 4;
    second_offer.energy_rate = 10;

    let order_books = partition_orders_by_market_slot(vec![bid], vec![first_offer, second_offer])
        .expect("partitioned orders should be valid");
    let market_matches = match_order_books(
        order_books,
        &MatchingAlgorithm::PayAsClear,
        PayAsClearPricing::default(),
    )
    .expect("partitioned order books should match");

    assert_eq!(market_matches.len(), 1);
    let clearing_result = &market_matches[0].clearing_result;
    assert_eq!(clearing_result.total_demand, Some(5));
    assert_eq!(clearing_result.total_supply, Some(7));
    assert_eq!(clearing_result.traded_quantity, Some(5));
    assert_eq!(clearing_result.clearing_status, ClearingStatus::Final);
}

#[test]
fn clearing_is_final_when_the_whole_offer_energy_is_matched() {
    let mut first_bid = order(1, OrderEnum::Bid, 1, 100);
    first_bid.energy = 3;
    first_bid.energy_rate = 20;
    // Only partially consumed, so bid energy is left over after clearing.
    let mut second_bid = order(2, OrderEnum::Bid, 1, 100);
    second_bid.energy = 4;
    second_bid.energy_rate = 20;
    let mut offer = order(3, OrderEnum::Offer, 1, 100);
    offer.energy = 5;
    offer.energy_rate = 10;

    let order_books = partition_orders_by_market_slot(vec![first_bid, second_bid], vec![offer])
        .expect("partitioned orders should be valid");
    let market_matches = match_order_books(
        order_books,
        &MatchingAlgorithm::PayAsClear,
        PayAsClearPricing::default(),
    )
    .expect("partitioned order books should match");

    assert_eq!(market_matches.len(), 1);
    let clearing_result = &market_matches[0].clearing_result;
    assert_eq!(clearing_result.total_demand, Some(7));
    assert_eq!(clearing_result.total_supply, Some(5));
    assert_eq!(clearing_result.traded_quantity, Some(5));
    assert_eq!(clearing_result.clearing_status, ClearingStatus::Final);
}

#[test]
fn clearing_is_partial_when_energy_is_left_on_both_sides() {
    let mut first_bid = order(1, OrderEnum::Bid, 1, 100);
    first_bid.energy = 5;
    first_bid.energy_rate = 20;
    // Priced below every offer, so this bid never matches.
    let mut second_bid = order(2, OrderEnum::Bid, 1, 100);
    second_bid.energy = 7;
    second_bid.energy_rate = 1;
    let mut first_offer = order(3, OrderEnum::Offer, 1, 100);
    first_offer.energy = 3;
    first_offer.energy_rate = 10;
    let mut second_offer = order(4, OrderEnum::Offer, 1, 100);
    second_offer.energy = 4;
    second_offer.energy_rate = 10;

    let order_books = partition_orders_by_market_slot(
        vec![first_bid, second_bid],
        vec![first_offer, second_offer],
    )
    .expect("partitioned orders should be valid");
    let market_matches = match_order_books(
        order_books,
        &MatchingAlgorithm::PayAsClear,
        PayAsClearPricing::default(),
    )
    .expect("partitioned order books should match");

    assert_eq!(market_matches.len(), 1);
    let clearing_result = &market_matches[0].clearing_result;
    assert_eq!(clearing_result.total_demand, Some(12));
    assert_eq!(clearing_result.total_supply, Some(7));
    assert_eq!(clearing_result.traded_quantity, Some(5));
    assert_eq!(clearing_result.clearing_status, ClearingStatus::Partial);
}

const OPENING: u64 = 1_700_000_100;

fn market_windows(checked_until: u64) -> HashMap<String, TrackedMarket> {
    // Two pay-as-clear markets: market 1 is open for 15 minutes, market 2 for
    // two hours.
    [(1, 900), (2, 7200)]
        .into_iter()
        .map(|(market, duration)| {
            (
                id(market),
                TrackedMarket {
                    matching_algorithm: MatchingAlgorithm::PayAsClear,
                    opening_time: OPENING,
                    closing_time: OPENING + duration,
                    checked_until,
                },
            )
        })
        .collect()
}

fn tracked_market(matching_algorithm: MatchingAlgorithm) -> TrackedMarket {
    TrackedMarket {
        matching_algorithm,
        opening_time: OPENING,
        closing_time: OPENING + 900,
        checked_until: OPENING,
    }
}

#[test]
fn pay_as_bid_is_due_on_new_blocks_pay_as_clear_at_its_clearing_times_and_amm_never() {
    let markets = HashMap::from([
        (id(1), tracked_market(MatchingAlgorithm::PayAsBid)),
        (id(2), tracked_market(MatchingAlgorithm::PayAsClear)),
        (id(3), tracked_market(MatchingAlgorithm::AMM)),
    ]);
    let due = |now, block_interval_reached| {
        markets_due_for_clearing(
            &markets,
            &ClearingSchedule::default(),
            now,
            block_interval_reached,
        )
    };

    // The single clearing of the pay-as-clear market is at OPENING + 880.
    assert!(due(OPENING - 1, true).is_empty());
    assert!(due(OPENING + 100, false).is_empty());
    assert_eq!(due(OPENING + 100, true), HashSet::from([id(1)]));
    assert_eq!(due(OPENING + 880, false), HashSet::from([id(2)]));
    assert_eq!(due(OPENING + 880, true), HashSet::from([id(1), id(2)]));
    // Closed markets are never due.
    assert!(due(OPENING + 900, true).is_empty());
}

#[test]
fn mixed_books_use_their_markets_prices_and_skip_amm_and_unknown_markets() {
    let order_books = partition_orders_by_market_slot(
        (1..=4)
            .map(|market| {
                let mut bid = order(market, OrderEnum::Bid, market, 100);
                bid.energy_rate = 20;
                bid
            })
            .collect(),
        (1..=4)
            .map(|market| {
                let mut offer = order(10 + market, OrderEnum::Offer, market, 100);
                offer.energy_rate = 10;
                // Surplus supply makes pay-as-clear use the marginal offer.
                offer.energy = 2;
                offer
            })
            .collect(),
    )
    .expect("partitioned orders should be valid");
    // Market 4 is not tracked.
    let markets = HashMap::from([
        (id(1), tracked_market(MatchingAlgorithm::PayAsBid)),
        (id(2), tracked_market(MatchingAlgorithm::PayAsClear)),
        (id(3), tracked_market(MatchingAlgorithm::AMM)),
    ]);

    let matches = match_markets(order_books, &markets, PayAsClearPricing::MaxOffer).unwrap();
    assert_eq!(matches.len(), 2);
    let prices = matches
        .into_iter()
        .map(|market| {
            assert_eq!(market.bid_offer_matches.len(), 1);
            let trade = &market.bid_offer_matches[0];
            assert_eq!(
                market.clearing_result.clearing_price,
                Some(trade.energy_rate)
            );
            (trade.market_id.clone(), trade.energy_rate)
        })
        .collect::<HashMap<_, _>>();
    assert_eq!(prices, HashMap::from([(id(1), 20), (id(2), 10)]));
}

#[test]
fn each_market_is_due_at_the_clearing_times_of_its_own_window() {
    let schedule = ClearingSchedule {
        clearings_per_market: 3,
        final_clearing_lead_seconds: 20,
    };
    let due = |checked_until, now| {
        markets_due_for_clearing(&market_windows(checked_until), &schedule, now, false)
    };

    assert!(due(OPENING, OPENING + 299).is_empty());
    assert_eq!(due(OPENING + 299, OPENING + 300), HashSet::from([id(1)]));
    assert!(due(OPENING + 300, OPENING + 301).is_empty());
    assert_eq!(due(OPENING + 879, OPENING + 880), HashSet::from([id(1)]));
    assert_eq!(due(OPENING + 2399, OPENING + 2400), HashSet::from([id(2)]));
    assert_eq!(due(OPENING + 7179, OPENING + 7180), HashSet::from([id(2)]));
}

#[test]
fn a_single_clearing_per_market_is_due_once_before_the_close() {
    let schedule = ClearingSchedule::default();
    let mut due_times = Vec::new();
    for now in OPENING + 1..OPENING + 7300 {
        let due = markets_due_for_clearing(&market_windows(now - 1), &schedule, now, false);
        due_times.extend(due.into_iter().map(|market_id| (market_id, now)));
    }
    due_times.sort();

    assert_eq!(
        due_times,
        vec![(id(1), OPENING + 880), (id(2), OPENING + 7180)]
    );
}

#[test]
fn a_closed_market_is_not_due() {
    // A clearing that was missed until the market closed is dropped.
    let schedule = ClearingSchedule::default();

    assert_eq!(
        markets_due_for_clearing(&market_windows(OPENING), &schedule, OPENING + 899, false),
        HashSet::from([id(1)])
    );
    assert!(
        markets_due_for_clearing(&market_windows(OPENING), &schedule, OPENING + 900, false)
            .is_empty()
    );
}
