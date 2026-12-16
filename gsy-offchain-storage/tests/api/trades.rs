use crate::helpers::{init_app, stop_app, ts};
use actix_web::web;
use primitives::db_api_schema::market::{MarketSchema, MarketType, MatchingAlgorithm};
use primitives::db_api_schema::orders::{DbOrderSchema, OrderEnum, OrderStatus};
use primitives::ewds::dto::EwdsTradeDto;
use primitives::utils::epoch_to_rfc3339;

#[tokio::test]
async fn verification_backlog_survives_restart_and_contains_only_unverified_chain_matches() {
    use primitives::db_api_schema::trades::DbTradeSchema;
    use primitives::offchain_storage::{OffchainStorageClient, OffchainStorageTransport};
    let app = init_app().await;
    let storage = OffchainStorageClient::new(
        OffchainStorageTransport::Http,
        &app.address,
        "UNUSED",
        "test",
    );
    let id = |seed| uuid::Uuid::from_bytes(crate::helpers::entity_bytes(seed)).to_string();
    let mut dto = make_trade(
        &id(1),
        make_order(&id(2), OrderEnum::Bid),
        make_order(&id(3), OrderEnum::Offer),
    );
    dto.trade_status = "matched".into();
    app.db_wrapper
        .markets()
        .upsert(make_market(&dto.market_id, 900))
        .await
        .unwrap();
    let trade = DbTradeSchema::try_from(dto).unwrap();
    let mut dummy = trade.clone();
    dummy.trade_uuid = id(4);
    let trades = app.db_wrapper.trades();
    trades
        .insert_trades(vec![trade.clone(), dummy])
        .await
        .unwrap();
    assert!(storage
        .pending_verification_slots()
        .await
        .unwrap()
        .is_empty());
    trades.record_match(trade.clone(), ts(10)).await.unwrap();
    trades
        .mark_penalized(&trade.trade_uuid, ts(20))
        .await
        .unwrap();
    crate::helpers::restart(&app).await;
    assert_eq!(storage.pending_verification_slots().await.unwrap(), [900]);
    use primitives::ewds::{dto::EwdsRequestEnvelope, EwdsOperation};
    use serde_json::json;
    for (operation, payload, expected_id, field) in [
        (
            EwdsOperation::MarketsQuery,
            json!({"verificationPending": true}),
            &trade.market_id,
            "marketId",
        ),
        (
            EwdsOperation::TradesQuery,
            json!({"chainOnly": true, "marketId": trade.market_id}),
            &trade.trade_uuid,
            "tradeId",
        ),
    ] {
        let server = crate::ewds_handler::mock_gateway().await;
        let config = crate::ewds_handler::test_config(server.uri());
        gsy_offchain_storage::ewds_handler::handle_request(
            &app.db_wrapper,
            &config.ewds_client(),
            &config,
            EwdsRequestEnvelope {
                request_id: "recovery".into(),
                operation,
                payload,
            },
        )
        .await
        .unwrap();
        let data = crate::ewds_handler::captured_data(&server).await;
        assert_eq!(data.len(), 1);
        assert_eq!(data[0][field].as_str(), Some(expected_id.as_str()));
    }
    trades
        .mark_executed(&trade.trade_uuid, ts(30))
        .await
        .unwrap();
    trades.record_match(trade.clone(), ts(10)).await.unwrap();
    assert!(storage
        .pending_verification_slots()
        .await
        .unwrap()
        .is_empty());
    let allocation = storage
        .fetch_indexed_trades(ts(900), ts(1800))
        .await
        .unwrap();
    assert_eq!(allocation.len(), 1);
    assert_eq!(allocation[0].trade_uuid, trade.trade_uuid);
    assert_eq!(
        allocation[0].status,
        primitives::db_api_schema::trades::TradeStatus::Penalized
    );
    stop_app(app).await;
}

#[tokio::test]
async fn imports_normalize_entity_ids_and_preserve_offchain_parties_for_queries_and_penalties() {
    use gsy_ethers_listener::{GsyEventHandler, PenaltyRecordedFilter};
    use gsy_offchain_storage::evm_handler::OffchainStorageEvmHandler;
    use primitives::offchain_storage::{OffchainStorageClient, OffchainStorageTransport};
    use primitives::utils::bytes16_to_uuid_string;
    for route in ["trades", "trades-normalized"] {
        let app = init_app().await;
        let client = reqwest::Client::new();
        let uuid = |byte| {
            uuid::Uuid::from_bytes(crate::helpers::entity_bytes(byte))
                .to_string()
                .to_uppercase()
        };
        let mut trade = make_trade(
            &uuid(0xab),
            make_order(&uuid(0xbc), OrderEnum::Bid),
            make_order(&uuid(0xcd), OrderEnum::Offer),
        );
        trade.market_id = uuid(0xde);
        trade.buyer_id = uuid(0xef);
        trade.seller_id = "0xABCDEFABCDEFABCDEFABCDEFABCDEFAB".into();
        trade.trade_status = "matched".into();
        trade.residual_bid_id = None;
        trade.residual_offer_id = None;
        app.db_wrapper
            .markets()
            .upsert(make_market(&bytes16_to_uuid_string(crate::helpers::entity_bytes(0xde)), 1000))
            .await
            .unwrap();
        assert_eq!(
            client
                .post(format!("{}/{route}", app.address))
                .json(&vec![trade.clone()])
                .send()
                .await
                .unwrap()
                .status(),
            200
        );
        let source = OffchainStorageClient::new(
            OffchainStorageTransport::Http,
            app.address.clone(),
            "UNUSED",
            "test",
        );
        let stored = source
            .fetch_trades(None, Some(ts(1000)), Some(ts(1900)))
            .await
            .unwrap();
        assert_eq!(stored.len(), 1);
        let stored = &stored[0];
        assert_eq!(stored.trade_uuid, bytes16_to_uuid_string(crate::helpers::entity_bytes(0xab)));
        assert_eq!(stored.market_id, bytes16_to_uuid_string(crate::helpers::entity_bytes(0xde)));
        assert_eq!(stored.bid_hash, bytes16_to_uuid_string(crate::helpers::entity_bytes(0xbc)));
        assert_eq!(stored.offer_hash, bytes16_to_uuid_string(crate::helpers::entity_bytes(0xcd)));
        assert_eq!(stored.buyer, uuid(0xef));
        assert_eq!(stored.seller, "0xABCDEFABCDEFABCDEFABCDEFABCDEFAB");
        assert_eq!(stored.residual_bid_id, None);
        assert_eq!(stored.residual_offer_id, None);
        for market in [&trade.market_id, &stored.market_id] {
            assert_eq!(
                source.fetch_trades(Some(market), None, None).await.unwrap(),
                vec![stored.clone()]
            );
        }
        let gateway = crate::ewds_handler::mock_gateway().await;
        let config = crate::ewds_handler::test_config(gateway.uri());
        gsy_offchain_storage::ewds_handler::handle_request(
            &app.db_wrapper,
            &config.ewds_client(),
            &config,
            primitives::ewds::dto::EwdsRequestEnvelope {
                request_id: "mixed-trade".into(),
                operation: primitives::ewds::EwdsOperation::TradesQuery,
                payload: serde_json::json!({"marketId": trade.market_id}),
            },
        )
        .await
        .unwrap();
        let requests = gateway.received_requests().await.unwrap();
        let sent: primitives::ewds::dto::EwdsSendMessageDto =
            serde_json::from_slice(&requests[0].body).unwrap();
        let reply: serde_json::Value = serde_json::from_str(&sent.payload).unwrap();
        assert_eq!(
            reply["data"],
            serde_json::json!([EwdsTradeDto::from(stored.clone())])
        );

        // Known conflicts must not leave the first, otherwise-new record behind.
        let mut new_trade = trade.clone();
        new_trade.trade_id = bytes16_to_uuid_string(crate::helpers::entity_bytes(0xaa));
        let mut duplicate = new_trade.clone();
        duplicate.trade_id = uuid(0xaa);
        for batch in [vec![new_trade.clone(), duplicate], vec![new_trade, trade]] {
            assert_eq!(
                client
                    .post(format!("{}/{route}", app.address))
                    .json(&batch)
                    .send()
                    .await
                    .unwrap()
                    .status(),
                409
            );
        }
        assert_eq!(
            app.db_wrapper
                .trades()
                .get_all_trades()
                .await
                .unwrap()
                .len(),
            1
        );
        app.db_wrapper
            .ids()
            .get_or_create(uuid(0xef))
            .await
            .unwrap();
        OffchainStorageEvmHandler {
            db: app.db_wrapper.clone(),
            event_publisher: None,
        }
        .handle_penalty_recorded(
            PenaltyRecordedFilter {
                trade_id: crate::helpers::entity_bytes(0xab),
                market_id: crate::helpers::entity_bytes(0xde),
                penalized_actor_id: primitives::utils::hex_to_bytes16(
                    &primitives::utils::derive_onchain_id(&uuid(0xef)),
                )
                .unwrap(),
                penalty_energy: 1,
            },
            2000,
        )
        .await
        .unwrap();
        assert_eq!(
            app.db_wrapper.trades().get_all_trades().await.unwrap()[0].status,
            primitives::db_api_schema::trades::TradeStatus::Penalized
        );
        stop_app(app).await;
    }
}

#[tokio::test]
async fn concurrent_trade_imports_keep_one_record_with_canonical_residuals() {
    let app = init_app().await;
    let client = reqwest::Client::new();
    let mut trade = make_trade(
        "ABCDEFAB-ABCD-4BCD-8BCD-ABCDEFABCDEF",
        make_order("11111111-1111-4111-8111-111111111111", OrderEnum::Bid),
        make_order("22222222-2222-4222-8222-222222222222", OrderEnum::Offer),
    );
    trade.residual_bid_id = Some("BBBBBBBB-BBBB-4BBB-8BBB-BBBBBBBBBBBB".into());
    trade.residual_offer_id = Some("CCCCCCCC-CCCC-4CCC-8CCC-CCCCCCCCCCCC".into());
    let mut equivalent = trade.clone();
    equivalent.trade_id = "abcdefab-abcd-4bcd-8bcd-abcdefabcdef".into();
    let first = client
        .post(format!("{}/trades", app.address))
        .json(&vec![trade]);
    let second = client
        .post(format!("{}/trades-normalized", app.address))
        .json(&vec![equivalent]);
    let (first, second) = tokio::join!(first.send(), second.send());
    let mut statuses = [
        first.unwrap().status().as_u16(),
        second.unwrap().status().as_u16(),
    ];
    statuses.sort();
    assert_eq!(statuses, [200, 409]);
    let trades = app.db_wrapper.trades().get_all_trades().await.unwrap();
    assert_eq!(trades.len(), 1);
    assert_eq!(trades[0].trade_uuid, "abcdefab-abcd-4bcd-8bcd-abcdefabcdef");
    assert_eq!(
        trades[0].residual_bid_id.as_deref(),
        Some("bbbbbbbb-bbbb-4bbb-8bbb-bbbbbbbbbbbb")
    );
    assert_eq!(
        trades[0].residual_offer_id.as_deref(),
        Some("cccccccc-cccc-4ccc-8ccc-cccccccccccc")
    );
    stop_app(app).await;
}

#[tokio::test]
async fn trade_imports_validate_all_identifiers_before_writing() {
    let app = init_app().await;
    let client = reqwest::Client::new();
    let trade = make_trade(
        "abcdefab-abcd-4bcd-8bcd-abcdefabcdef",
        make_order("11111111-1111-4111-8111-111111111111", OrderEnum::Bid),
        make_order("22222222-2222-4222-8222-222222222222", OrderEnum::Offer),
    );
    let valid = serde_json::to_value(trade).unwrap();
    for route in ["trades", "trades-normalized"] {
        for field in ["buyerId", "sellerId"] {
            for invalid in ["", " ", " padded", "padded "] {
                let mut bad = valid.clone();
                bad[field] = serde_json::json!(invalid);
                assert_eq!(
                    client
                        .post(format!("{}/{route}", app.address))
                        .json(&vec![valid.clone(), bad])
                        .send()
                        .await
                        .unwrap()
                        .status(),
                    400
                );
            }
        }
        for field in [
            "tradeId",
            "marketId",
            "bidId",
            "offerId",
            "residualBidId",
            "residualOfferId",
        ] {
            for invalid in [
                " padded ",
                "0Xabcdefabcdefabcdefabcdefabcdefab",
                "not-an-id",
                "0xabcdefababcd4bcd8bcdabcdefabcdef",
                "abcdefababcd4bcd8bcdabcdefabcdef",
                "abcdefab-abcd-1bcd-8bcd-abcdefabcdef",
                "00000000-0000-0000-0000-000000000000",
                "",
            ] {
                let mut bad = valid.clone();
                bad[field] = serde_json::json!(invalid);
                assert_eq!(
                    client
                        .post(format!("{}/{route}", app.address))
                        .json(&vec![valid.clone(), bad])
                        .send()
                        .await
                        .unwrap()
                        .status(),
                    400,
                    "{field}: {invalid}"
                );
            }
            if !field.starts_with("residual") {
                let mut bad = valid.clone();
                bad[field] = serde_json::json!("00000000-0000-0000-0000-000000000000");
                assert_eq!(
                    client
                        .post(format!("{}/{route}", app.address))
                        .json(&vec![bad])
                        .send()
                        .await
                        .unwrap()
                        .status(),
                    400
                );
            }
        }
    }
    assert!(app
        .db_wrapper
        .trades()
        .get_all_trades()
        .await
        .unwrap()
        .is_empty());
    stop_app(app).await;
}

fn make_order(order_id: &str, order_type: OrderEnum) -> DbOrderSchema {
    DbOrderSchema {
        status: OrderStatus::Submitted,
        status_updated_at: None,
        order_id: order_id.to_string(),
        order_type,
        created_by: "0x00000000000000000000000000000abc".to_string(),
        energy_kWh: 100.0,
        energy_rate: 10.0,
        market_id: "00000000-0000-4000-8000-000000000def".to_string(),
        time_slot: ts(1),
        creation_time: ts(1_677_453_190),
        requirements: None,
        attributes: None,
    }
}

fn make_trade(trade_uuid: &str, bid: DbOrderSchema, offer: DbOrderSchema) -> EwdsTradeDto {
    EwdsTradeDto {
        trade_id: trade_uuid.to_string(),
        market_id: bid.market_id.clone(),
        bid_id: bid.order_id.clone(),
        buyer_id: bid.created_by.clone(),
        residual_bid_id: None,
        offer_id: offer.order_id.clone(),
        seller_id: offer.created_by.clone(),
        residual_offer_id: None,
        trade_status: "executed".to_string(),
        trade_quantity: 14.0,
        trade_price: 3.0,
        timestamp: "2026-01-01T00:00:02Z".to_string(),
    }
}

fn make_market(market_id: &str, delivery_start_time: u64) -> MarketSchema {
    MarketSchema {
        market_id: market_id.to_string(),
        community_id: "11111111-1111-4111-8111-111111111111".to_string(),
        opening_time: ts(delivery_start_time.saturating_sub(900)),
        closing_time: ts(delivery_start_time),
        delivery_start_time: ts(delivery_start_time),
        delivery_end_time: ts(delivery_start_time + 900),
        market_type: MarketType::Spot,
        matching_algorithm: MatchingAlgorithm::PayAsBid,
        created_at: ts(delivery_start_time.saturating_sub(900)),
    }
}

#[tokio::test]
async fn post_trade_requests_persist_trades_without_updating_orders() {
    let app = init_app().await;
    let address = app.address.clone();
    let bid = make_order("00000000-0000-4000-8000-000000000b1d", OrderEnum::Bid);
    let offer = make_order("00000000-0000-4000-8000-000000000a5c", OrderEnum::Offer);
    let db = web::Data::new(app.db_wrapper.clone());
    db.get_ref()
        .orders()
        .insert_orders(vec![bid.clone(), offer.clone()])
        .await
        .unwrap();

    let client = reqwest::Client::new();
    for (index, endpoint) in ["/trades", "/trades-normalized"].into_iter().enumerate() {
        let trade = make_trade(&format!("00000000-0000-4000-8000-{:012x}", index + 1), bid.clone(), offer.clone());
        let resp = client
            .post(format!("{address}{endpoint}"))
            .json(&vec![trade.clone()])
            .send()
            .await
            .unwrap();

        assert_eq!(200, resp.status().as_u16());
        let inserted: serde_json::Value = resp.json().await.unwrap();
        assert_eq!(inserted.as_object().unwrap().len(), 1);
        let object_id = inserted["0"]["$oid"].as_str().unwrap();
        mongodb::bson::oid::ObjectId::parse_str(object_id).unwrap();

        let saved = db.get_ref().trades().get_all_trades().await.unwrap();
        assert_eq!(saved.len(), index + 1);
        assert!(saved
            .iter()
            .any(|stored| stored.trade_uuid == trade.trade_id));

        for order in [&bid, &offer] {
            let id = mongodb::bson::to_bson(&order.order_id).unwrap();
            let stored = db
                .get_ref()
                .orders()
                .get_order_by_id(&id)
                .await
                .unwrap()
                .unwrap();
            assert_eq!(&stored, order);
        }
    }
    stop_app(app).await;
}

#[tokio::test]
async fn post_normalized_trade_round_trips() {
    let app = init_app().await;
    let address = app.address.clone();
    let bid = make_order("00000000-0000-4000-8000-000000000b2d", OrderEnum::Bid);
    let offer = make_order("00000000-0000-4000-8000-000000000a6c", OrderEnum::Offer);
    let trade = make_trade("abcdefab-cdef-4bcd-8fab-cdefabcdef01", bid, offer);

    let client = reqwest::Client::new();
    let resp = client
        .post(&format!("{}/trades-normalized", &address))
        .json(&vec![trade.clone()])
        .send()
        .await
        .unwrap();
    assert_eq!(200, resp.status().as_u16());

    let resp = client
        .get(&format!("{}/trades", &address))
        .query(&[("market_id", trade.market_id.as_str())])
        .send()
        .await
        .unwrap();
    assert_eq!(200, resp.status().as_u16());
    let returned: Vec<EwdsTradeDto> = resp.json().await.unwrap();
    assert_eq!(returned.len(), 1);
    assert_eq!(returned[0].trade_id, "abcdefab-cdef-4bcd-8fab-cdefabcdef01");
    assert_eq!(returned[0].bid_id, trade.bid_id);
    stop_app(app).await;
}

#[tokio::test]
async fn post_trades_returns_400_for_invalid_payload() {
    let app = init_app().await;
    let address = app.address.clone();

    let client = reqwest::Client::new();
    for invalid_body in ["test", "test2"] {
        let resp = client
            .post(&format!("{}/trades", &address))
            .header("Content-Type", "application/json")
            .body(invalid_body)
            .send()
            .await
            .expect("Failed to execute request.");

        assert_eq!(400, resp.status().as_u16());
    }
    stop_app(app).await;
}

#[tokio::test]
async fn get_trades_filters_by_time_range() {
    let app = init_app().await;
    let address = app.address.clone();
    let bid = make_order("00000000-0000-4000-8000-000000000b3d", OrderEnum::Bid);
    let offer = make_order("00000000-0000-4000-8000-000000000a7c", OrderEnum::Offer);
    let trade = make_trade("abcdefab-cdef-4bcd-8fab-cdefabcdef02", bid, offer);

    // The trade's market delivers at 2026-01-01T00:00:03Z.
    let db = web::Data::new(app.db_wrapper.clone());
    db.get_ref()
        .markets()
        .upsert(make_market(&trade.market_id, 1_767_225_603))
        .await
        .unwrap();

    let client = reqwest::Client::new();
    let resp = client
        .post(&format!("{}/trades", &address))
        .json(&vec![trade.clone()])
        .send()
        .await
        .unwrap();
    assert_eq!(200, resp.status().as_u16());

    // Range that includes the market delivery start
    let resp = client
        .get(&format!("{}/trades", &address))
        .query(&[
            ("start_time", "2026-01-01T00:00:02Z"),
            ("end_time", "2026-01-01T00:00:04Z"),
        ])
        .send()
        .await
        .unwrap();
    assert_eq!(200, resp.status().as_u16());
    let returned: Vec<EwdsTradeDto> = resp.json().await.unwrap();
    assert_eq!(returned.len(), 1);
    assert_eq!(returned[0].trade_id, "abcdefab-cdef-4bcd-8fab-cdefabcdef02");

    // Filter by market_id
    let resp = client
        .get(&format!("{}/trades", &address))
        .query(&[("market_id", trade.market_id.as_str())])
        .send()
        .await
        .unwrap();
    assert_eq!(200, resp.status().as_u16());
    let returned: Vec<EwdsTradeDto> = resp.json().await.unwrap();
    assert_eq!(returned.len(), 1);
    assert_eq!(returned[0].trade_id, "abcdefab-cdef-4bcd-8fab-cdefabcdef02");

    // Range that excludes the market delivery start
    let resp = client
        .get(&format!("{}/trades", &address))
        .query(&[
            ("start_time", "2026-01-01T00:00:04Z"),
            ("end_time", "2026-01-01T00:00:10Z"),
        ])
        .send()
        .await
        .unwrap();
    assert_eq!(200, resp.status().as_u16());
    let returned: Vec<EwdsTradeDto> = resp.json().await.unwrap();
    assert_eq!(returned.len(), 0);

    stop_app(app).await;
}

#[tokio::test]
async fn get_trades_returns_400_without_market_id_or_full_range() {
    let app = init_app().await;
    let address = app.address.clone();

    let client = reqwest::Client::new();
    let queries: [&[(&str, &str)]; 4] = [
        &[],
        &[("start_time", "2026-01-01T00:00:00Z")],
        &[("end_time", "2026-01-01T00:00:00Z")],
        &[
            ("market_id", "00000000-0000-4000-8000-000000000001"),
            ("start_time", "2026-01-01T00:00:00Z"),
        ],
    ];
    for query in queries {
        let resp = client
            .get(&format!("{}/trades", &address))
            .query(query)
            .send()
            .await
            .unwrap();
        assert_eq!(400, resp.status().as_u16(), "query: {:?}", query);
    }

    stop_app(app).await;
}

#[tokio::test]
async fn get_trades_returns_400_when_range_exceeds_one_day() {
    let app = init_app().await;
    let address = app.address.clone();

    let client = reqwest::Client::new();
    let resp = client
        .get(&format!("{}/trades", &address))
        .query(&[
            ("start_time", "2026-01-01T00:00:00Z"),
            ("end_time", "2026-01-02T00:00:01Z"),
        ])
        .send()
        .await
        .unwrap();
    assert_eq!(400, resp.status().as_u16());

    stop_app(app).await;
}

#[tokio::test]
async fn get_trades_returns_400_when_start_after_end() {
    let app = init_app().await;
    let address = app.address.clone();

    let client = reqwest::Client::new();
    let resp = client
        .get(&format!("{}/trades", &address))
        .query(&[
            ("start_time", "2023-02-26T23:13:20Z"),
            ("end_time", "2023-02-26T23:13:10Z"),
        ])
        .send()
        .await
        .unwrap();

    assert_eq!(400, resp.status().as_u16());

    stop_app(app).await;
}

#[tokio::test]
async fn filter_trades_time_boundaries_are_inclusive_start_exclusive_end() {
    let app = init_app().await;
    let address = app.address.clone();

    // Seed four markets delivering at 19, 20, 29, 30 around the [20, 30) borders, one trade
    // each. The trade's creation_time equals its market's delivery start to identify it below.
    let slots = [19u64, 20, 29, 30];
    let db = web::Data::new(app.db_wrapper.clone());
    let client = reqwest::Client::new();
    for (idx, ts) in slots.iter().enumerate() {
        let bid = make_order(
            &format!("00000000-0000-4000-8000-0000d0e5b{:03}", idx),
            OrderEnum::Bid,
        );
        let offer = make_order(
            &format!("00000000-0000-4000-8000-0000d0e5a{:03}", idx),
            OrderEnum::Offer,
        );
        let mut trade = make_trade(&format!("00000000-0000-4000-8000-{:012x}", idx + 1), bid, offer);
        trade.market_id = format!("00000000-0000-4000-8000-{:012x}", idx + 1);
        trade.timestamp = epoch_to_rfc3339(*ts);
        db.get_ref()
            .markets()
            .upsert(make_market(&trade.market_id, *ts))
            .await
            .unwrap();

        let resp = client
            .post(&format!("{}/trades", &address))
            .json(&vec![trade])
            .send()
            .await
            .unwrap();
        assert_eq!(200, resp.status().as_u16());
    }

    let trades_svc = || db.get_ref().trades();

    // [20, 30): start inclusive, end exclusive -> {20, 29}.
    let both = trades_svc()
        .filter_trades(None, Some(ts(20)), Some(ts(30)))
        .await
        .unwrap();
    let mut got: Vec<i64> = both.iter().map(|t| t.creation_time.timestamp()).collect();
    got.sort_unstable();
    assert_eq!(got, vec![20, 29]); // 20 included ($gte), 30 excluded ($lt)

    // Start-only, start on a boundary value: delivery_start_time >= 20 -> {20, 29, 30}.
    let start_only = trades_svc()
        .filter_trades(None, Some(ts(20)), None)
        .await
        .unwrap();
    let mut got: Vec<i64> = start_only
        .iter()
        .map(|t| t.creation_time.timestamp())
        .collect();
    got.sort_unstable();
    assert_eq!(got, vec![20, 29, 30]); // 20 included, nothing below

    // End-only, end on a boundary value: delivery_start_time < 30 -> {19, 20, 29}.
    let end_only = trades_svc()
        .filter_trades(None, None, Some(ts(30)))
        .await
        .unwrap();
    let mut got: Vec<i64> = end_only
        .iter()
        .map(|t| t.creation_time.timestamp())
        .collect();
    got.sort_unstable();
    assert_eq!(got, vec![19, 20, 29]); // 30 excluded ($lt)

    // Empty range: start == end -> nothing (20 fails $lt 20).
    let empty = trades_svc()
        .filter_trades(None, Some(ts(20)), Some(ts(20)))
        .await
        .unwrap();
    assert!(empty.is_empty()); // [20, 20) is empty

    // Single-slot range: [20, 21) -> exactly {20}.
    let single = trades_svc()
        .filter_trades(None, Some(ts(20)), Some(ts(21)))
        .await
        .unwrap();
    assert_eq!(single.len(), 1);
    assert_eq!(single[0].creation_time, ts(20));

    // No bounds: returns everything seeded here.
    let all = trades_svc().filter_trades(None, None, None).await.unwrap();
    assert!(all.len() >= 4);

    // market_id takes precedence: the range [20, 30) is ignored, so the trade of the market
    // delivering at 19 is returned.
    let by_market = trades_svc()
        .filter_trades(
            Some("00000000-0000-4000-8000-000000000001".to_string()),
            Some(ts(20)),
            Some(ts(30)),
        )
        .await
        .unwrap();
    assert_eq!(by_market.len(), 1);
    assert_eq!(by_market[0].creation_time, ts(19));

    stop_app(app).await;
}
