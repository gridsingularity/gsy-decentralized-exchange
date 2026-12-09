use crate::helpers::{stop_app, ts};
use ethers::{
    prelude::*,
    solc::{Project, ProjectPathsConfig},
    utils::Anvil,
};
use gsy_ethers_listener::{
    GsyEthersListener, GsyEventHandler, ListenerConfig, NewMarketCreatedFilter,
    OrderCancelledFilter, OrderPlacedFilter, PenaltyRecordedFilter, TradeMatchedFilter,
};
use gsy_offchain_storage::evm_handler::OffchainStorageEvmHandler;
use primitives::db_api_schema::ids::IdMappingSchema;
use primitives::db_api_schema::market::{MarketSchema, MarketType, MatchingAlgorithm};
use primitives::db_api_schema::orders::{EnergyType, OrderEnum, OrderStatus};
use primitives::db_api_schema::trades::TradeStatus;
use primitives::ewds::dto::EwdsOrderDto;
use primitives::utils::{
    bytes16_to_hex, bytes16_to_uuid_string, derive_onchain_id, epoch_to_rfc3339, hex_to_bytes16,
};
use std::{fs::File, io::Write, sync::Arc, time::Duration};
use tempfile::TempDir;

abigen!(
    MockEmitter,
    r#"[
        event OrderPlaced(bytes16 indexed orderId, bytes16 indexed createdBy, bytes16 indexed marketId, uint64 timeSlot, uint64 creationTime, uint64 energy, uint64 energyRate, uint8 energySourceMask, uint8 energyType, bool isBid, bytes16[] preferredTradingPartners, uint64 preferredEnergyRate)
        function emitOrderPlaced(bytes16 orderId, bytes16 createdBy, uint64 energy, uint64 rate) external
        function emitNewMarket(bytes16 communityId, uint64 closingTime) external
    ]"#
);

async fn init_app() -> crate::helpers::TestApp {
    let app = crate::helpers::init_app().await;
    for owner in ["buyer-owner", "seller-owner"] {
        app.db_wrapper
            .ids()
            .get_or_create(owner.into())
            .await
            .unwrap();
    }
    app
}

pub(crate) const MARKET_COMMUNITY: &str = "Community-MiXeD/LIC01";

fn community_hash(id: &str) -> [u8; 16] {
    hex_to_bytes16(&derive_onchain_id(id)).unwrap()
}

pub(crate) async fn register_market_community(app: &crate::helpers::TestApp) {
    app.db_wrapper
        .ids()
        .get_or_create(MARKET_COMMUNITY.into())
        .await
        .unwrap();
}

pub(crate) fn new_market_event() -> NewMarketCreatedFilter {
    NewMarketCreatedFilter {
        market_id: crate::helpers::entity_bytes(0xcc),
        community_id: community_hash(MARKET_COMMUNITY),
        opening_time: 1_699_998_300,
        closing_time: 1_700_000_100,
        delivery_start_time: 1_700_000_100,
        delivery_end_time: 1_700_001_000,
        market_type: 1,
        matching_algorithm: 1,
        created_at: 1_699_998_301,
    }
}

pub(crate) fn expected_market() -> MarketSchema {
    MarketSchema {
        market_id: "cccccccc-cccc-4ccc-8ccc-cccccccccccc".to_string(),
        community_id: MARKET_COMMUNITY.to_string(),
        opening_time: ts(1_699_998_300),
        closing_time: ts(1_700_000_100),
        delivery_start_time: ts(1_700_000_100),
        delivery_end_time: ts(1_700_001_000),
        market_type: MarketType::Flex,
        matching_algorithm: MatchingAlgorithm::PayAsClear,
        created_at: ts(1_699_998_301),
    }
}

async fn stored_markets(app: &crate::helpers::TestApp) -> Vec<MarketSchema> {
    app.db_wrapper
        .markets()
        .filter(None, None, None, None)
        .await
        .unwrap()
}

#[tokio::test]
async fn test_new_market_event_creates_market() {
    let app = init_app().await;
    register_market_community(&app).await;
    let handler = OffchainStorageEvmHandler {
        db: app.db_wrapper.clone(),
        event_publisher: None,
    };

    handler
        .handle_new_market_created(new_market_event())
        .await
        .unwrap();

    assert_eq!(stored_markets(&app).await, vec![expected_market()]);
    crate::helpers::stop_app(app).await;
}

#[tokio::test]
async fn test_replayed_new_market_event_keeps_one_market() {
    let app = init_app().await;
    register_market_community(&app).await;
    let handler = OffchainStorageEvmHandler {
        db: app.db_wrapper.clone(),
        event_publisher: None,
    };

    for _ in 0..2 {
        handler
            .handle_new_market_created(new_market_event())
            .await
            .unwrap();
    }

    assert_eq!(stored_markets(&app).await, vec![expected_market()]);
    crate::helpers::stop_app(app).await;
}

#[tokio::test]
async fn test_new_market_event_overwrites_a_posted_market() {
    let app = init_app().await;
    register_market_community(&app).await;
    let handler = OffchainStorageEvmHandler {
        db: app.db_wrapper.clone(),
        event_publisher: None,
    };
    app.db_wrapper
        .markets()
        .upsert(MarketSchema {
            opening_time: ts(1),
            market_type: MarketType::Spot,
            matching_algorithm: MatchingAlgorithm::PayAsBid,
            ..expected_market()
        })
        .await
        .unwrap();

    handler
        .handle_new_market_created(new_market_event())
        .await
        .unwrap();

    assert_eq!(stored_markets(&app).await, vec![expected_market()]);
    crate::helpers::stop_app(app).await;
}

#[tokio::test]
async fn test_new_market_event_with_unknown_enum_is_rejected() {
    let app = init_app().await;
    register_market_community(&app).await;
    let handler = OffchainStorageEvmHandler {
        db: app.db_wrapper.clone(),
        event_publisher: None,
    };

    let error = handler
        .handle_new_market_created(NewMarketCreatedFilter {
            market_type: 9,
            ..new_market_event()
        })
        .await
        .unwrap_err();

    assert!(error.to_string().contains("Unknown market type 9"));
    assert!(stored_markets(&app).await.is_empty());
    crate::helpers::stop_app(app).await;
}

#[tokio::test]
async fn market_event_requires_mapping_and_retries_after_registration() {
    let app = init_app().await;
    let handler = OffchainStorageEvmHandler {
        db: app.db_wrapper.clone(),
        event_publisher: None,
    };
    // A differently cased actor is not a reverse mapping for this hash.
    app.db_wrapper
        .ids()
        .get_or_create(MARKET_COMMUNITY.to_lowercase())
        .await
        .unwrap();
    let error = handler
        .handle_new_market_created(new_market_event())
        .await
        .unwrap_err();
    assert!(error.to_string().contains("No actor mapping"));
    assert!(error
        .to_string()
        .contains(&bytes16_to_hex(new_market_event().community_id)));
    assert!(stored_markets(&app).await.is_empty());
    assert!(app
        .db_wrapper
        .ids()
        .filter(Some(bytes16_to_hex(new_market_event().community_id)), None)
        .await
        .unwrap()
        .is_empty());

    register_market_community(&app).await;
    for _ in 0..2 {
        handler
            .handle_new_market_created(new_market_event())
            .await
            .unwrap();
    }
    assert_eq!(stored_markets(&app).await, vec![expected_market()]);
    stop_app(app).await;
}

#[tokio::test]
async fn market_events_reverse_exact_opaque_and_uuid_shaped_communities() {
    let app = init_app().await;
    let handler = OffchainStorageEvmHandler {
        db: app.db_wrapper.clone(),
        event_publisher: None,
    };
    for community in [
        MARKET_COMMUNITY,
        "community-mixed/lic01",
        "ABCDEFAB-1234-4123-8123-ABCDEFABCDEF",
        "abcdefab-1234-4123-8123-abcdefabcdef",
        "0xABCDEFAB123441238123ABCDEFABCDEF",
    ] {
        let mapping = app
            .db_wrapper
            .ids()
            .get_or_create(community.into())
            .await
            .unwrap();
        let mut event = new_market_event();
        event.market_id = *uuid::Uuid::new_v4().as_bytes();
        event.community_id = community_hash(community);
        assert_eq!(mapping.onchain_id, bytes16_to_hex(event.community_id));
        for _ in 0..2 {
            handler
                .handle_new_market_created(event.clone())
                .await
                .unwrap();
        }
        let markets = app
            .db_wrapper
            .markets()
            .filter(None, Some(community.into()), None, None)
            .await
            .unwrap();
        assert_eq!(markets.len(), 1);
        assert_eq!(markets[0].community_id, community);
        assert_eq!(markets[0].market_id, bytes16_to_uuid_string(event.market_id));
    }
    assert_eq!(stored_markets(&app).await.len(), 5);
    stop_app(app).await;
}

#[tokio::test]
async fn test_order_listener_rejects_unknown_partner_mapping() {
    let app = init_app().await;
    let handler = OffchainStorageEvmHandler {
        db: app.db_wrapper.clone(),
        event_publisher: None,
    };
    let event = OrderPlacedFilter {
        order_id: crate::helpers::entity_bytes(0xaa),
        created_by: community_hash("seller-owner"),
        market_id: crate::helpers::entity_bytes(0xcc),
        time_slot: 1000,
        creation_time: 900,
        energy: 10000,
        energy_rate: 5000,
        energy_source_mask: 0,
        energy_type: 0,
        is_bid: true,
        preferred_trading_partners: vec![[0x11; 16]],
        preferred_energy_rate: 4000,
    };
    let error = handler.handle_order_placed(event, 950, (1, 0)).await.unwrap_err();
    assert!(error.to_string().contains("No actor mapping"));
    assert!(app
        .db_wrapper
        .orders()
        .get_all_orders()
        .await
        .unwrap()
        .is_empty());
    crate::helpers::stop_app(app).await;
}

#[tokio::test]
async fn test_evm_order_listener_persists_to_db() {
    let app = init_app().await;
    register_market_community(&app).await;
    let db = app.db_wrapper.clone();
    // Register external owner IDs independently of their on-chain representation.
    for (offchain_id, onchain_id) in [(
        "00112233-4455-6677-8899-aabbccddeeff",
        "0x11111111111111111111111111111111",
    )] {
        db.ids()
            .insert_one(IdMappingSchema {
                offchain_id: offchain_id.to_string(),
                onchain_id: onchain_id.to_string(),
                creation_time: ts(1),
            })
            .await
            .unwrap();
    }

    let anvil = Anvil::new().spawn();
    let ws_endpoint = anvil.ws_endpoint();
    let wallet: LocalWallet = anvil.keys()[0].clone().into();
    let provider = Provider::<Ws>::connect(&ws_endpoint).await.unwrap();
    let client = Arc::new(SignerMiddleware::new(
        provider,
        wallet.with_chain_id(anvil.chain_id()),
    ));

    let temp_dir = TempDir::new().unwrap();
    let contracts_dir = temp_dir.path().join("contracts");
    std::fs::create_dir(&contracts_dir).unwrap();
    let source_path = contracts_dir.join("MockEmitter.sol");

    let source = r#"
        // SPDX-License-Identifier: MIT
        pragma solidity ^0.8.0;
        contract MockEmitter {
            event NewMarketCreated(bytes16 indexed marketId, bytes16 indexed communityId, uint64 openingTime, uint64 closingTime, uint64 deliveryStartTime, uint64 deliveryEndTime, uint8 marketType, uint8 matchingAlgorithm, uint64 createdAt);
            function emitNewMarket(bytes16 communityId, uint64 closingTime) external {
                emit NewMarketCreated(bytes16(0x01010101010141018101010101010101), communityId, uint64(block.timestamp), closingTime, 1000, 1900, 0, 0, uint64(block.timestamp));
            }
            event OrderPlaced(bytes16 indexed orderId, bytes16 indexed createdBy, bytes16 indexed marketId, uint64 timeSlot, uint64 creationTime, uint64 energy, uint64 energyRate, uint8 energySourceMask, uint8 energyType, bool isBid, bytes16[] preferredTradingPartners, uint64 preferredEnergyRate);
            function emitOrderPlaced(bytes16 orderId, bytes16 createdBy, uint64 energy, uint64 rate) external {
                // Emit representative order metadata so indexing is verified end-to-end.
                bytes16[] memory partners = new bytes16[](1); partners[0] = hex"11111111111111111111111111111111";
                emit OrderPlaced(
                    orderId,
                    createdBy,
                    bytes16(0x01010101010141018101010101010101),
                    1000,
                    1234567890,
                    energy,
                    rate,
                    1,
                    2,
                    true,
                    partners,
                    110000
                );
            }
        }
    "#;
    {
        let mut file = File::create(&source_path).unwrap();
        file.write_all(source.as_bytes()).unwrap();
    }

    let paths = ProjectPathsConfig::builder()
        .root(temp_dir.path())
        .sources(contracts_dir)
        .build()
        .unwrap();
    let project = Project::builder()
        .paths(paths)
        .ephemeral()
        .no_artifacts()
        .build()
        .unwrap();

    let compiled = project.compile().unwrap();
    let output = compiled.output();

    for err in &output.errors {
        if err.severity == ethers::solc::artifacts::Severity::Error {
            panic!("Solidity compilation error: {}", err.message);
        }
    }

    let contract_list = output
        .contracts
        .values()
        .flat_map(|inner| inner.iter())
        .find(|(name, _)| *name == "MockEmitter")
        .map(|(_, artifact)| artifact)
        .expect("MockEmitter artifact not found");

    let contract = &contract_list
        .first()
        .expect("No versioned contract found in artifact")
        .contract;

    let bytecode = contract
        .evm
        .as_ref()
        .expect("No EVM object found")
        .bytecode
        .as_ref()
        .expect("No bytecode found")
        .object
        .as_bytes()
        .expect("Bytecode not bytes")
        .clone();

    let abi = contract.abi.as_ref().expect("No ABI found").clone();

    let factory = ContractFactory::new(abi.into(), bytecode, client.clone());
    let contract = factory.deploy(()).unwrap().send().await.unwrap();
    let contract_address = contract.address();

    let config = ListenerConfig {
        node_url: ws_endpoint.clone(),
        order_registry_address: contract_address,
        trade_matching_address: Address::zero(),
        market_controller_address: contract_address,
    };

    let handler = OffchainStorageEvmHandler {
        db: db.clone(),
        event_publisher: None,
    };
    let listener = GsyEthersListener::new(config.clone(), handler);
    let task = tokio::spawn(async move {
        listener.run().await.unwrap();
    });

    let cursors = db.collection::<mongodb::bson::Document>("evm_listener_cursors");
    tokio::time::timeout(Duration::from_secs(5), async {
        while cursors
            .count_documents(mongodb::bson::doc! {})
            .await
            .unwrap()
            == 0
        {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("Listener did not initialize its cursor");

    let mock_contract = MockEmitter::new(contract_address, client.clone());
    let closed_at = client
        .get_block(BlockNumber::Latest)
        .await
        .unwrap()
        .unwrap()
        .timestamp
        .as_u64()
        + 60;
    let market_receipt = mock_contract
        .emit_new_market(community_hash(MARKET_COMMUNITY), closed_at)
        .send()
        .await
        .unwrap()
        .await
        .unwrap()
        .unwrap();
    let order_id = crate::helpers::entity_bytes(0xAA);

    // Stop after indexing the market. Miss the placement, then recover it from Mongo.
    let next_block = market_receipt.block_number.unwrap().as_u64() as i64 + 1;
    tokio::time::timeout(Duration::from_secs(5), async {
        while cursors
            .count_documents(mongodb::bson::doc! {"next_block": next_block})
            .await
            .unwrap()
            == 0
        {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("Market block was not checkpointed");
    task.abort();
    assert!(task.await.unwrap_err().is_cancelled());

    let created_by = community_hash("seller-owner");
    let energy_val = 10000; // 1.0 energy scaled
    let rate_val = 5000; // 0.5 rate scaled

    let receipt = mock_contract
        .emit_order_placed(order_id, created_by, energy_val, rate_val)
        .send()
        .await
        .unwrap()
        .await
        .unwrap()
        .unwrap();
    let block_timestamp = client
        .get_block(receipt.block_hash.unwrap())
        .await
        .unwrap()
        .unwrap()
        .timestamp
        .as_u64();

    let expected_id = bytes16_to_uuid_string(order_id);

    let handler = OffchainStorageEvmHandler {
        db: db.clone(),
        event_publisher: None,
    };
    let listener = GsyEthersListener::new(config, handler);
    let task = tokio::spawn(async move { listener.run().await.unwrap() });

    let mut found = false;
    for _ in 0..20 {
        let order_bson = mongodb::bson::to_bson(&expected_id).unwrap();
        if let Ok(Some(order)) = db.orders().get_order_by_id(&order_bson).await {
            found = true;
            assert_eq!(order.order_type, OrderEnum::Bid);
            assert_eq!(order.energy_kWh, 1.0);
            assert_eq!(order.energy_rate, 0.5);
            assert_eq!(order.creation_time, ts(1234567890));
            assert_eq!(order.status_updated_at, Some(ts(block_timestamp)));
            assert_eq!(
                order
                    .requirements
                    .as_ref()
                    .map(|r| r.energy_sources.as_slice()).unwrap_or_default(), [EnergyType::Green]
            );
            assert_eq!(
                order
                    .requirements
                    .as_ref()
                    .map(|requirements| requirements.trading_partner_ids.as_slice()).unwrap_or_default(), ["00112233-4455-6677-8899-aabbccddeeff"]
            );
            assert_eq!(
                order
                    .requirements
                    .as_ref()
                    .and_then(|requirements| requirements.preferred_energy_rate),
                Some(11.0)
            );
            let attributes = order.attributes.as_ref().expect("attributes missing");
            assert_eq!(attributes.energy_type, EnergyType::Pv);
            break;
        }
        tokio::time::sleep(Duration::from_millis(200)).await;
    }

    assert!(found, "Order was not found in MongoDB after 4 seconds");
    // No contract event is emitted at closure: an otherwise empty block triggers expiry.
    client
        .provider()
        .request::<_, ()>("evm_setNextBlockTimestamp", [closed_at])
        .await
        .unwrap();
    client
        .provider()
        .request::<_, serde_json::Value>("evm_mine", ())
        .await
        .unwrap();
    let order_id = expected_id.into();
    tokio::time::timeout(Duration::from_secs(4), async {
        loop {
            let order = db
                .orders()
                .get_order_by_id(&order_id)
                .await
                .unwrap()
                .unwrap();
            if order.status == OrderStatus::Expired {
                assert_eq!(order.status_updated_at, Some(ts(closed_at)));
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("Market closure did not expire the indexed order");
    task.abort();
    let _ = task.await;
    stop_app(app).await;
}

fn placed_order(order_id: [u8; 16], is_bid: bool, energy: u64) -> OrderPlacedFilter {
    OrderPlacedFilter {
        order_id,
        created_by: community_hash(if is_bid {
            "buyer-owner"
        } else {
            "seller-owner"
        }),
        market_id: crate::helpers::entity_bytes(0xcc),
        time_slot: 1000,
        creation_time: 900,
        energy,
        energy_rate: 5000,
        energy_source_mask: 0,
        energy_type: 0,
        is_bid,
        preferred_trading_partners: vec![],
        preferred_energy_rate: 0,
    }
}

#[tokio::test]
async fn order_placed_replaces_an_import_and_remains_replayable() {
    let app = init_app().await;
    let handler = OffchainStorageEvmHandler {
        db: app.db_wrapper.clone(),
        event_publisher: None,
    };
    let event = placed_order(crate::helpers::entity_bytes(0xab), true, 10000);
    handler
        .handle_order_placed(event.clone(), 950, (1, 0))
        .await
        .unwrap();
    let expected = app
        .db_wrapper
        .orders()
        .get_all_orders()
        .await
        .unwrap()
        .pop()
        .unwrap();
    // Seed the legacy path with the same ID but different state before indexing.
    app.db_wrapper
        .orders()
        .delete_many(mongodb::bson::doc! {})
        .await
        .unwrap();
    let mut import = EwdsOrderDto::from(expected.clone());
    import.order_id = uuid::Uuid::from_bytes(event.order_id)
        .to_string()
        .to_uppercase();
    import.order_status = "cancelled".into();
    import.quantity = 200.0;
    assert_eq!(
        reqwest::Client::new()
            .post(format!("{}/orders", app.address))
            .json(&vec![import])
            .send()
            .await
            .unwrap()
            .status(),
        200
    );
    for _ in 0..2 {
        handler
            .handle_order_placed(event.clone(), 950, (1, 0))
            .await
            .unwrap();
        assert_eq!(
            app.db_wrapper.orders().get_all_orders().await.unwrap(),
            vec![expected.clone()]
        );
    }
    stop_app(app).await;
}

#[tokio::test]
async fn cancellation_uses_block_time_and_preserves_order_metadata() {
    let app = init_app().await;
    let handler = OffchainStorageEvmHandler {
        db: app.db_wrapper.clone(),
        event_publisher: None,
    };
    handler
        .handle_order_placed(placed_order(crate::helpers::entity_bytes(1), true, 10000), 950, (1, 0))
        .await
        .unwrap();
    let orders = app.db_wrapper.orders();
    let order_id = bytes16_to_uuid_string(crate::helpers::entity_bytes(1)).into();
    let mut expected = orders.get_order_by_id(&order_id).await.unwrap().unwrap();
    assert_eq!(expected.status_updated_at, Some(ts(950)));
    expected.status = OrderStatus::Cancelled;
    expected.status_updated_at = Some(ts(980));
    // Reprocessing the same event must not replace chain time with wall-clock time.
    for _ in 0..2 {
        handler
            .handle_order_cancelled(OrderCancelledFilter { order_id: crate::helpers::entity_bytes(1) }, 980)
            .await
            .unwrap();
        assert_eq!(
            orders.get_order_by_id(&order_id).await.unwrap().unwrap(),
            expected
        );
    }
    stop_app(app).await;
}

#[tokio::test]
async fn market_closure_expires_only_submitted_orders_and_preserves_expiry_on_later_blocks() {
    // Closure, not the delivery slot (1000), determines expiry in both cases.
    for closed_at in [980, 1020] {
        let app = init_app().await;
        register_market_community(&app).await;
        let handler = OffchainStorageEvmHandler {
            db: app.db_wrapper.clone(),
            event_publisher: None,
        };
        let orders = app.db_wrapper.orders();
        let market_id = crate::helpers::entity_bytes(0xcc);
        let other_market = crate::helpers::entity_bytes(0xdd);
        for (index, status) in [
            OrderStatus::Submitted,
            OrderStatus::PartiallyFilled,
            OrderStatus::Filled,
            OrderStatus::Cancelled,
            OrderStatus::Expired,
            OrderStatus::Executed,
        ]
        .into_iter()
        .enumerate()
        {
            for (offset, market) in [(0, market_id), (10, other_market)] {
                for (side, is_bid) in [(0, true), (20, false)] {
                    let order_id = crate::helpers::entity_bytes((index + offset + side + 1) as u8);
                    let mut event = placed_order(order_id, is_bid, 10000);
                    event.market_id = market;
                    handler.handle_order_placed(event, 950, (1, 0)).await.unwrap();
                    orders
                        .update_order_status_by_id(
                            &bytes16_to_uuid_string(order_id).into(),
                            status.clone(),
                            ts(950),
                        )
                        .await
                        .unwrap();
                }
            }
        }
        let before = orders.get_all_orders().await.unwrap();
        for (id, closing_time) in [(market_id, closed_at), (other_market, closed_at + 100)] {
            handler
                .handle_new_market_created(NewMarketCreatedFilter {
                    market_id: id,
                    closing_time,
                    ..new_market_event()
                })
                .await
                .unwrap();
        }
        handler.handle_block(closed_at - 1).await.unwrap();
        for order in &before {
            assert_eq!(
                orders
                    .get_order_by_id(&order.order_id.clone().into())
                    .await
                    .unwrap()
                    .as_ref(),
                Some(order)
            );
        }
        // Delayed indexing and repeated confirmed blocks retain the scheduled expiry time.
        for timestamp in [closed_at + 1, closed_at + 2] {
            handler.handle_block(timestamp).await.unwrap();
            for order in &before {
                let mut expected = order.clone();
                if order.market_id == bytes16_to_uuid_string(market_id)
                    && order.status == OrderStatus::Submitted
                {
                    expected.status = OrderStatus::Expired;
                    expected.status_updated_at = Some(ts(closed_at));
                }
                assert_eq!(
                    orders
                        .get_order_by_id(&order.order_id.clone().into())
                        .await
                        .unwrap(),
                    Some(expected)
                );
            }
        }
        let response = reqwest::Client::new()
            .get(format!("{}/orders", app.address))
            .send()
            .await
            .unwrap()
            .error_for_status()
            .unwrap()
            .json::<Vec<EwdsOrderDto>>()
            .await
            .unwrap();
        let expired = response
            .iter()
            .find(|order| order.order_id == bytes16_to_uuid_string(crate::helpers::entity_bytes(1)))
            .unwrap();
        assert_eq!(expired.order_status, "expired");
        assert_eq!(expired.updated_at, Some(epoch_to_rfc3339(closed_at)));
        handler
            .handle_order_placed(
                OrderPlacedFilter {
                    market_id: other_market,
                    ..placed_order(crate::helpers::entity_bytes(99), true, 10000)
                },
                closed_at + 3,
                (1, 0),
            )
            .await
            .unwrap();
        let new_order = orders
            .get_order_by_id(&bytes16_to_uuid_string(crate::helpers::entity_bytes(99)).into())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(new_order.status, OrderStatus::Submitted);
        stop_app(app).await;
    }
}

#[tokio::test]
async fn match_indexes_fill_statuses_and_keeps_residuals_independent() {
    for (partial_bid, partial_offer) in [(false, false), (true, false), (false, true), (true, true)]
    {
        let app = init_app().await;
        let handler = OffchainStorageEvmHandler {
            db: app.db_wrapper.clone(),
            event_publisher: None,
        };
        let sides = [
            (true, crate::helpers::entity_bytes(1), crate::helpers::entity_bytes(3), partial_bid),
            (false, crate::helpers::entity_bytes(2), crate::helpers::entity_bytes(4), partial_offer),
        ];
        for (is_bid, original, residual, partial) in sides {
            handler
                .handle_order_placed(
                    placed_order(original, is_bid, if partial { 20000 } else { 10000 }),
                    950,
                    (1, u64::from(is_bid)),
                )
                .await
                .unwrap();
            let submitted = app
                .db_wrapper
                .orders()
                .get_order_by_id(&bytes16_to_uuid_string(original).into())
                .await
                .unwrap()
                .unwrap();
            assert_eq!(submitted.status_updated_at, Some(ts(950)));
            assert_eq!(submitted.creation_time, ts(900));
            if partial {
                handler
                    .handle_order_placed(placed_order(residual, is_bid, 10000), 980, (2, u64::from(!is_bid)))
                    .await
                    .unwrap();
            }
        }
        let event = TradeMatchedFilter {
            trade_id: crate::helpers::entity_bytes(10),
            bid_id: crate::helpers::entity_bytes(1),
            offer_id: crate::helpers::entity_bytes(2),
            buyer_id: community_hash("buyer-owner"),
            seller_id: community_hash("seller-owner"),
            market_id: crate::helpers::entity_bytes(0xcc),
            time_slot: 1000,
            residual_bid_id: if partial_bid { crate::helpers::entity_bytes(3) } else { [0; 16] },
            residual_offer_id: if partial_offer { crate::helpers::entity_bytes(4) } else { [0; 16] },
            energy: U256::from(10000u64),
            price: U256::from(5000u64),
        };
        for timestamp in [980, 981] {
            handler
                .handle_trade_matched(event.clone(), timestamp)
                .await
                .unwrap();
        }
        let trades = app.db_wrapper.trades().get_all_trades().await.unwrap();
        assert_eq!(trades.len(), 1);
        assert_eq!(trades[0].status, TradeStatus::Matched);
        assert_eq!(trades[0].creation_time, ts(980));
        assert_eq!(trades[0].status_updated_at, Some(ts(980)));
        let orders = app.db_wrapper.orders();
        let indexed = orders.get_all_orders().await.unwrap();
        let returned = reqwest::Client::new()
            .get(format!("{}/orders?chain_only=true", app.address))
            .send()
            .await
            .unwrap()
            .error_for_status()
            .unwrap()
            .json::<Vec<EwdsOrderDto>>()
            .await
            .unwrap();

        if partial_bid && partial_offer {
            // Residuals were placed bid-first, but their parents were placed offer-first.
            let open: Vec<_> = returned.iter().filter(|o| o.order_status == "submitted")
                .map(|o| o.order_id.as_str()).collect();
            assert_eq!(open, [bytes16_to_uuid_string(sides[1].2), bytes16_to_uuid_string(sides[0].2)]);
        }
        for (is_bid, original, residual, partial) in sides {
            let original_id = bytes16_to_uuid_string(original);
            let original_order = indexed
                .iter()
                .find(|order| order.order_id == original_id)
                .unwrap();
            assert_eq!(
                original_order.status,
                if partial {
                    OrderStatus::PartiallyFilled
                } else {
                    OrderStatus::Filled
                }
            );
            assert_eq!(original_order.energy_kWh, if partial { 2.0 } else { 1.0 });
            assert_eq!(original_order.status_updated_at, Some(ts(980)));
            assert_eq!(original_order.creation_time, ts(900));
            let dto = returned
                .iter()
                .find(|order| order.order_id == original_id)
                .unwrap();
            assert_eq!(dto.updated_at, Some(epoch_to_rfc3339(980)));
            assert_eq!(
                dto.order_status,
                if partial {
                    "partially_filled"
                } else {
                    "filled"
                }
            );
            if !partial {
                continue;
            }
            let residual_id = bytes16_to_uuid_string(residual);
            let mut expected_residual = original_order.clone();
            expected_residual.order_id = residual_id.clone();
            expected_residual.energy_kWh = 1.0;
            expected_residual.status = OrderStatus::Submitted;
            assert_eq!(
                indexed
                    .iter()
                    .find(|order| order.order_id == residual_id)
                    .unwrap(),
                &expected_residual
            );

            let counterpart = if is_bid { crate::helpers::entity_bytes(5) } else { crate::helpers::entity_bytes(6) };
            handler
                .handle_order_placed(placed_order(counterpart, !is_bid, 10000), 990, (1, 0))
                .await
                .unwrap();
            handler
                .handle_trade_matched(
                    TradeMatchedFilter {
                        trade_id: if is_bid { crate::helpers::entity_bytes(11) } else { crate::helpers::entity_bytes(12) },
                        bid_id: if is_bid { residual } else { counterpart },
                        offer_id: if is_bid { counterpart } else { residual },
                        residual_bid_id: [0; 16],
                        residual_offer_id: [0; 16],
                        ..event.clone()
                    },
                    1000,
                )
                .await
                .unwrap();

            expected_residual.status = OrderStatus::Filled;
            expected_residual.status_updated_at = Some(ts(1000));
            let stored_residual = orders
                .get_order_by_id(&residual_id.into())
                .await
                .unwrap()
                .unwrap();
            assert_eq!(stored_residual, expected_residual);
            let stored_original = orders
                .get_order_by_id(&original_id.into())
                .await
                .unwrap()
                .unwrap();
            assert_eq!(&stored_original, original_order);
            let stored_counterpart = orders
                .get_order_by_id(&bytes16_to_uuid_string(counterpart).into())
                .await
                .unwrap()
                .unwrap();
            assert_eq!(stored_counterpart.status, OrderStatus::Filled);
            assert_eq!(stored_counterpart.status_updated_at, Some(ts(1000)));
        }
        let trades = app.db_wrapper.trades().get_all_trades().await.unwrap();
        assert_eq!(
            trades.len(),
            1 + usize::from(partial_bid) + usize::from(partial_offer)
        );
        assert!(trades
            .iter()
            .all(|trade| trade.status == TradeStatus::Matched));
        // Imports must not reset consumed orders before their delivery verification.
        for (index, original) in [crate::helpers::entity_bytes(1), crate::helpers::entity_bytes(2)].into_iter().enumerate() {
            let dto = returned
                .iter()
                .find(|order| order.order_id == bytes16_to_uuid_string(original))
                .unwrap();
            let mut overwrite = dto.clone();
            overwrite.order_id = uuid::Uuid::from_bytes(original).to_string().to_uppercase();
            overwrite.order_status = "submitted".into();
            let route = if index == 0 {
                "orders"
            } else {
                "orders-normalized"
            };
            assert_eq!(
                reqwest::Client::new()
                    .post(format!("{}/{route}", app.address))
                    .json(&vec![overwrite])
                    .send()
                    .await
                    .unwrap()
                    .status(),
                409
            );
        }
        let verification = gsy_ethers_listener::DeliveryVerifiedFilter {
            trade_id: event.trade_id,
            bid_id: event.bid_id,
            offer_id: event.offer_id,
        };
        let penalty = PenaltyRecordedFilter {
            trade_id: event.trade_id,
            market_id: event.market_id,
            penalized_actor_id: event.buyer_id,
            penalty_energy: 10,
        };
        for invalid in [
            PenaltyRecordedFilter {
                trade_id: crate::helpers::entity_bytes(99),
                ..penalty.clone()
            },
            PenaltyRecordedFilter {
                market_id: crate::helpers::entity_bytes(99),
                ..penalty.clone()
            },
            PenaltyRecordedFilter {
                penalized_actor_id: crate::helpers::entity_bytes(99),
                ..penalty.clone()
            },
            PenaltyRecordedFilter {
                penalty_energy: 0,
                ..penalty.clone()
            },
        ] {
            assert!(handler
                .handle_penalty_recorded(invalid, 1090)
                .await
                .is_err());
        }
        let before = orders.get_all_orders().await.unwrap();
        let penalized = partial_bid || partial_offer;
        let expected_status = if penalized {
            TradeStatus::Penalized
        } else {
            TradeStatus::Executed
        };
        let expected_timestamp = if penalized { 1090 } else { 1100 };
        if penalized {
            for (actor, timestamp) in [(event.buyer_id, 1090), (event.seller_id, 1091)] {
                handler
                    .handle_penalty_recorded(
                        PenaltyRecordedFilter {
                            penalized_actor_id: actor,
                            ..penalty.clone()
                        },
                        timestamp,
                    )
                    .await
                    .unwrap();
            }
            // Recording a penalty alone must not complete any orders.
            assert_eq!(orders.get_all_orders().await.unwrap(), before);
        }
        // Parent verification must not complete a residual's later trade.
        let before = orders.get_all_orders().await.unwrap();
        // Simulate retrying after the first order write, before trade completion.
        orders
            .mark_executed(&bytes16_to_uuid_string(event.bid_id), ts(1100))
            .await
            .unwrap();
        for timestamp in [1100, 1101] {
            handler
                .handle_delivery_verified(verification.clone(), timestamp)
                .await
                .unwrap();
            for order in &before {
                let stored = orders
                    .get_order_by_id(&order.order_id.clone().into())
                    .await
                    .unwrap()
                    .unwrap();
                let mut expected = order.clone();
                if [bytes16_to_uuid_string(event.bid_id), bytes16_to_uuid_string(event.offer_id)]
                    .contains(&order.order_id)
                {
                    expected.status = OrderStatus::Executed;
                    expected.status_updated_at = Some(ts(1100));
                }
                assert_eq!(stored, expected);
            }
        }
        if penalized {
            handler
                .handle_penalty_recorded(penalty, 1200)
                .await
                .unwrap();
        } else {
            assert!(handler
                .handle_penalty_recorded(penalty, 1200)
                .await
                .is_err());
        }
        let completed_orders = orders.get_all_orders().await.unwrap();
        handler
            .handle_trade_matched(event.clone(), 1_300)
            .await
            .unwrap();
        assert_eq!(orders.get_all_orders().await.unwrap(), completed_orders);
        let verified = app
            .db_wrapper
            .trades()
            .filter_trades_by_status_change(
                ts(expected_timestamp),
                Some(ts(1201)),
                Some(expected_status),
            )
            .await
            .unwrap();
        assert_eq!(verified.len(), 1);
        assert_eq!(verified[0].trade_uuid, bytes16_to_uuid_string(event.trade_id));
        assert_eq!(verified[0].status_updated_at, Some(ts(expected_timestamp)));
        for invalid in [
            gsy_ethers_listener::DeliveryVerifiedFilter {
                trade_id: crate::helpers::entity_bytes(99),
                ..verification.clone()
            },
            gsy_ethers_listener::DeliveryVerifiedFilter {
                bid_id: crate::helpers::entity_bytes(99),
                ..verification
            },
        ] {
            assert!(handler
                .handle_delivery_verified(invalid, 1200)
                .await
                .is_err());
        }
        stop_app(app).await;
    }
}
