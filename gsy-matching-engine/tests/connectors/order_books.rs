use super::*;
use primitives::utils::epoch_to_datetime;

pub(super) fn order(id: u8, market: u8, slot: u64, side: OrderEnum) -> EwdsOrderDto {
    EwdsOrderDto::from(DbOrderSchema {
        order_id: entity_id(id),
        created_by: format!("owner-{id}"),
        market_id: entity_id(market),
        time_slot: epoch_to_datetime(slot).unwrap(),
        creation_time: epoch_to_datetime(90).unwrap(),
        order_type: side,
        status: OrderStatus::Submitted,
        status_updated_at: None,
        energy_kWh: 1.0,
        energy_rate: 10.0,
        requirements: None,
        attributes: None,
    })
}

fn books() -> Vec<EwdsOrderDto> {
    vec![
        order(1, 10, 100, OrderEnum::Bid),
        order(2, 10, 100, OrderEnum::Offer),
        order(3, 10, 200, OrderEnum::Bid),
        order(4, 10, 200, OrderEnum::Offer),
        order(5, 20, 100, OrderEnum::Bid),
        order(6, 20, 100, OrderEnum::Offer),
    ]
}

fn assert_books(prepared: PreparedOrders, expected: Vec<(u8, u64)>) {
    assert_eq!(prepared.by_order_id.len(), expected.len() * 2);
    let books = partition_orders_by_market_slot(prepared.open_bids, prepared.open_offers).unwrap();
    let keys = books
        .iter()
        .map(|book| (book.market_id().to_string(), book.time_slot()))
        .collect::<Vec<_>>();
    assert_eq!(
        keys,
        expected
            .into_iter()
            .map(|(market, slot)| (entity_id(market), slot))
            .collect::<Vec<_>>()
    );
    // Excluded books must produce neither matches nor clearing results.
    for algorithm in [MatchingAlgorithm::PayAsBid, MatchingAlgorithm::PayAsClear] {
        let matches =
            match_order_books(books.clone(), &algorithm, PayAsClearPricing::MaxOffer).unwrap();
        assert_eq!(matches.len(), keys.len());
        assert!(matches.iter().all(|book| book.bid_offer_matches.len() == 1));
    }
}

#[tokio::test]
async fn a_market_closing_during_storage_reads_is_excluded_from_the_batch() {
    let mut prepared = prepare_market_orders(books()).await.unwrap();
    let markets = HashMap::from([10, 20].map(|market| {
        (
            entity_id(market),
            TrackedMarket {
                matching_algorithm: MatchingAlgorithm::PayAsBid,
                opening_time: 0,
                closing_time: u64::from(market),
                checked_until: 0,
            },
        )
    }));
    let due_markets = prepared.retain_open_markets(markets.keys().cloned().collect(), &markets, 10);
    assert_eq!(due_markets, HashSet::from([entity_id(20)]));
    assert_books(prepared, vec![(20, 100)]);
}

#[tokio::test]
async fn valid_listener_orders_remain_matchable() {
    assert_books(
        prepare_market_orders(books()).await.unwrap(),
        vec![(10, 100), (10, 200), (20, 100)],
    );
}

#[tokio::test]
async fn discovery_does_not_clear_new_orders_for_a_round_before_placement() {
    let schedule = ClearingSchedule {
        clearings_per_market: 3,
        final_clearing_lead_seconds: 0,
    };
    // Rounds at 120 and 150. The last discovery was at 118; the next is at 129.
    for (first_placement, due_at_discovery) in [
        (Some(119), true),
        (Some(120), true),
        (Some(128), false),
        (None, false),
    ] {
        let mut bid = order(1, 10, 100, OrderEnum::Bid);
        bid.updated_at = Some(epoch_to_datetime(129).unwrap().to_rfc3339());
        let mut offer = order(2, 10, 100, OrderEnum::Offer);
        offer.updated_at = first_placement.map(|s| epoch_to_datetime(s).unwrap().to_rfc3339());
        let book = prepare_market_orders(vec![bid, offer]).await.unwrap();
        let id = entity_id(10);
        let cursor = market_cursors(&book, 118, 129)[id.as_str()];
        assert_eq!(schedule.is_clearing_due(90, 180, cursor, 129), due_at_discovery);
        assert!(schedule.is_clearing_due(90, 180, cursor, 150));
    }
}

#[tokio::test]
async fn known_inactive_orders_are_ignored_before_conversion() {
    for status in [
        "filled",
        "partially_filled",
        "executed",
        "cancelled",
        "expired",
        "rejected",
    ] {
        let mut body = books();
        let mut invalid = order(7, 10, 100, OrderEnum::Bid);
        invalid.order_status = status.into();
        invalid.market_id = "invalid".into();
        invalid.time_slot = "invalid".into();
        invalid.order_type = "invalid".into();
        body.push(invalid);
        assert_books(
            prepare_market_orders(body).await.unwrap(),
            vec![(10, 100), (10, 200), (20, 100)],
        );
    }
}

#[tokio::test]
async fn invalid_active_order_excludes_earlier_orders_in_its_book() {
    for defect in [
        "type",
        "status",
        "created_by",
        "order_id",
        "creation_time",
        "nil_order_id",
        "empty_created_by",
    ] {
        let mut body = books();
        let mut invalid = order(7, 10, 100, OrderEnum::Bid);
        // A different spelling must still exclude the same book.
        invalid.market_id = entity_id(10).to_uppercase();
        match defect {
            "type" => invalid.order_type = "invalid".into(),
            "status" => invalid.order_status = "unknown".into(),
            "created_by" => invalid.created_by = " padded".into(),
            "order_id" => invalid.order_id = "invalid".into(),
            "nil_order_id" => invalid.order_id = "00000000-0000-0000-0000-000000000000".to_string(),
            "empty_created_by" => invalid.created_by = String::new(),
            _ => invalid.creation_time = "invalid".into(),
        }
        body.push(invalid);
        assert_books(
            prepare_market_orders(body).await.unwrap(),
            vec![(10, 200), (20, 100)],
        );
    }
}

#[tokio::test]
async fn unreadable_slot_excludes_the_entire_market() {
    let millisecond_timestamp = order(7, 10, 1_700_000_000_000, OrderEnum::Bid).time_slot;
    for slot in [
        "invalid",
        "1700000000000",
        "+999999-01-01T00:00:00Z",
        &millisecond_timestamp,
    ] {
        let mut body = books();
        let mut invalid = order(7, 10, 100, OrderEnum::Bid);
        invalid.time_slot = slot.into();
        body.push(invalid);
        assert_books(prepare_market_orders(body).await.unwrap(), vec![(20, 100)]);
    }
}

#[tokio::test]
async fn unidentified_market_aborts_the_cycle() {
    for market in ["invalid", "0x00000000000000000000000000000000"] {
        let mut body = books();
        body[0].market_id = market.into();
        assert!(prepare_market_orders(body).await.is_err());
    }
}

#[tokio::test]
async fn matching_keeps_offchain_partners_without_id_service_requests() {
    let mut body = books();
    body[4].preferred_trading_partners = vec!["facility-a".into()];
    assert!(prepare_market_orders(body).await.is_ok());
}

#[tokio::test]
async fn http_failure_is_not_treated_as_an_empty_order_book() {
    use std::io::{Read, Write};
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let server = std::thread::spawn(move || {
        let (mut stream, _) = listener.accept().unwrap();
        stream
            .set_read_timeout(Some(std::time::Duration::from_secs(5)))
            .unwrap();
        let _ = stream.read(&mut [0; 4096]).unwrap();
        stream.write_all(b"HTTP/1.1 500 Internal Server Error\r\nContent-Length: 2\r\nConnection: close\r\n\r\n[]").unwrap();
    });
    assert!(fetch_open_orders_from_orderbook_service(url).await.is_err());
    server.join().unwrap();
}

fn entity_id(seed: u8) -> String {
    format!("00000000-0000-4000-8000-{seed:012x}")
}
