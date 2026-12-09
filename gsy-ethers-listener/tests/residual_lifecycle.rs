use anyhow::Result;
use async_trait::async_trait;
use ethers::{
    prelude::*,
    solc::{Project, ProjectPathsConfig},
    utils::Anvil,
};
use gsy_ethers_listener::{
    GsyEthersListener, GsyEventHandler, ListenerConfig, MarketClearingFilter,
    NewMarketCreatedFilter, OrderCancelledFilter, OrderPlacedFilter, TradeMatchedFilter,
};
use std::collections::HashMap;
use std::fs::File;
use std::io::Write;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tempfile::TempDir;

mod mock_contract {
    use ethers::prelude::abigen;
    abigen!(
        MockEmitter,
        r#"[
            event OrderPlaced(bytes16 indexed orderId, bytes16 indexed createdBy, bytes16 indexed marketId, uint64 timeSlot, uint64 creationTime, uint64 energy, uint64 energyRate, uint8 energySourceMask, uint8 energyType, bool isBid, bytes16[] preferredTradingPartners, uint64 preferredEnergyRate)
            function emitOrderPlaced(bytes16 orderId, bytes16 createdBy) external
            function emitResidualBatch(address registry, bool residualIsBid, bool consumeResidual) external
            function emitFollowup(bool residualIsBid) external
            function emitNewMarket() external
            function emitCancellation(bytes16 orderId) external
            function emitVerification(bool penalized) external
        ]"#
    );
}
use mock_contract::MockEmitter;

#[derive(Default)]
struct Projection {
    events: Vec<(&'static str, [u8; 16])>,
    order_event_timestamps: Vec<u64>,
    markets: Vec<NewMarketCreatedFilter>,
    orders: HashMap<[u8; 16], (OrderPlacedFilter, bool)>,
    missing_orders: Vec<[u8; 16]>,
    completed_blocks: Vec<(u64, usize)>,
    fail_next_cancellation: bool,
}

struct OrderedHandler(Arc<Mutex<Projection>>);

#[async_trait]
impl GsyEventHandler for OrderedHandler {
    async fn handle_penalty_recorded(
        &self,
        event: gsy_ethers_listener::PenaltyRecordedFilter,
        timestamp: u64,
    ) -> Result<()> {
        assert_eq!(event.penalized_actor_id, id(100));
        assert_eq!(event.market_id, id(99));
        assert_eq!(event.penalty_energy, 10);
        let mut state = self.0.lock().unwrap();
        state.events.push(("penalized", event.trade_id));
        state.order_event_timestamps.push(timestamp);
        Ok(())
    }

    async fn handle_block(&self, timestamp: u64) -> Result<()> {
        let mut state = self.0.lock().unwrap();
        let count = state.events.len();
        state.completed_blocks.push((timestamp, count));
        Ok(())
    }

    async fn handle_delivery_verified(
        &self,
        event: gsy_ethers_listener::DeliveryVerifiedFilter,
        timestamp: u64,
    ) -> Result<()> {
        let mut state = self.0.lock().unwrap();
        state.events.push(("verified", event.trade_id));
        state.order_event_timestamps.push(timestamp);
        Ok(())
    }
    async fn handle_market_clearing(
        &self,
        _: MarketClearingFilter,
        _: LogMeta,
        _: u64,
    ) -> Result<()> {
        Ok(())
    }

    async fn handle_order_placed(
        &self,
        event: OrderPlacedFilter,
        block_timestamp: u64,
        _: (u64, u64),
    ) -> Result<()> {
        // Allow later logs to queue while placement is being indexed.
        tokio::time::sleep(Duration::from_millis(10)).await;
        let mut state = self.0.lock().unwrap();
        state.events.push(("placed", event.order_id));
        state.order_event_timestamps.push(block_timestamp);
        state.orders.insert(event.order_id, (event, false));
        Ok(())
    }

    async fn handle_order_cancelled(
        &self,
        event: OrderCancelledFilter,
        block_timestamp: u64,
    ) -> Result<()> {
        let mut state = self.0.lock().unwrap();
        if state.fail_next_cancellation {
            state.fail_next_cancellation = false;
            anyhow::bail!("Transient indexing failure");
        }
        state.events.push(("cancelled", event.order_id));
        state.order_event_timestamps.push(block_timestamp);
        Ok(())
    }

    async fn handle_trade_matched(
        &self,
        event: TradeMatchedFilter,
        block_timestamp: u64,
    ) -> Result<()> {
        let mut state = self.0.lock().unwrap();
        state.events.push(("matched", event.trade_id));
        state.order_event_timestamps.push(block_timestamp);
        for id in [event.bid_id, event.offer_id] {
            if let Some((_, executed)) = state.orders.get_mut(&id) {
                *executed = true;
            } else {
                state.missing_orders.push(id);
            }
        }
        Ok(())
    }

    async fn handle_new_market_created(&self, event: NewMarketCreatedFilter) -> Result<()> {
        let mut state = self.0.lock().unwrap();
        state.events.push(("market", event.market_id));
        state.markets.push(event);
        Ok(())
    }
}

fn id(value: u8) -> [u8; 16] {
    let mut id = [0; 16];
    id[15] = value;
    id
}

async fn wait_for_events(state: &Arc<Mutex<Projection>>, count: usize) {
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            if state
                .lock()
                .unwrap()
                .completed_blocks
                .last()
                .is_some_and(|(_, n)| *n >= count)
            {
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("Timed out waiting for ordered events");
}

#[tokio::test]
async fn residual_events_are_processed_in_chain_order_from_the_correct_contracts() -> Result<()> {
    let anvil = Anvil::new().spawn();
    let wallet: LocalWallet = anvil.keys()[0].clone().into();
    let provider = Provider::<Ws>::connect(anvil.ws_endpoint())
        .await?
        .interval(Duration::from_millis(20));
    let client = Arc::new(SignerMiddleware::new(
        provider,
        wallet.with_chain_id(anvil.chain_id()),
    ));
    let registry_address = deploy_emitter(client.clone()).await?;
    let matching_address = deploy_emitter(client.clone()).await?;
    let controller_address = deploy_emitter(client.clone()).await?;
    let registry = MockEmitter::new(registry_address, client.clone());
    let trade_matching = MockEmitter::new(matching_address, client.clone());
    let controller = MockEmitter::new(controller_address, client.clone());
    // Do not replay an isolated historical event when starting without a replay cursor.
    registry.emit_cancellation(id(42)).send().await?.await?;
    let state = Arc::new(Mutex::new(Projection::default()));
    let listener = GsyEthersListener::new(
        ListenerConfig {
            node_url: anvil.ws_endpoint(),
            order_registry_address: registry_address,
            trade_matching_address: matching_address,
            market_controller_address: controller_address,
        },
        OrderedHandler(state.clone()),
    );
    let handle = tokio::spawn(async move { listener.run().await.unwrap() });
    tokio::time::sleep(Duration::from_secs(1)).await;
    assert!(state.lock().unwrap().events.is_empty());

    for residual_is_bid in [true, false] {
        for same_batch in [true, false] {
            *state.lock().unwrap() = Projection::default();
            let base = if residual_is_bid { 1 } else { 11 };
            let receipt = trade_matching
                .emit_residual_batch(registry_address, residual_is_bid, same_batch)
                .send()
                .await?
                .await?
                .unwrap();
            let timestamp = client
                .get_block(receipt.block_hash.unwrap())
                .await?
                .unwrap()
                .timestamp
                .as_u64();
            let mut expected_timestamps = vec![timestamp; if same_batch { 6 } else { 5 }];
            wait_for_events(&state, if same_batch { 6 } else { 5 }).await;
            if !same_batch {
                assert!(!state.lock().unwrap().orders[&id(base + 3)].1);
                client
                    .provider()
                    .request::<_, ()>("evm_setNextBlockTimestamp", [timestamp + 30])
                    .await?;
                let receipt = trade_matching
                    .emit_followup(residual_is_bid)
                    .send()
                    .await?
                    .await?
                    .unwrap();
                let timestamp = client
                    .get_block(receipt.block_hash.unwrap())
                    .await?
                    .unwrap()
                    .timestamp
                    .as_u64();
                expected_timestamps.push(timestamp);
                wait_for_events(&state, 6).await;
            }
            let snapshot = state.lock().unwrap();
            assert_eq!(snapshot.order_event_timestamps, expected_timestamps);
            assert!(snapshot
                .completed_blocks
                .contains(&(*expected_timestamps.last().unwrap(), 6)));
            assert_eq!(
                snapshot.events,
                vec![
                    ("placed", id(base)),
                    ("placed", id(base + 1)),
                    ("placed", id(base + 2)),
                    ("placed", id(base + 3)),
                    ("matched", id(base + 4)),
                    ("matched", id(base + 5)),
                ]
            );
            assert!(snapshot.missing_orders.is_empty());
            assert!(snapshot.orders.values().all(|(_, executed)| *executed));
            let residual = &snapshot.orders[&id(base + 3)].0;
            assert_eq!(residual.energy, 40);
            assert_eq!(residual.is_bid, residual_is_bid);
            assert_eq!(residual.market_id, id(99));
            assert_eq!(residual.time_slot, 100);
            assert_eq!(residual.creation_time, 90);
            assert_eq!(residual.energy_source_mask, 1);
            assert_eq!(residual.energy_type, 2);
        }
    }

    *state.lock().unwrap() = Projection::default();
    // Correct signatures from the wrong configured contract must not be dispatched.
    registry.emit_followup(true).send().await?.await?;
    trade_matching
        .emit_order_placed(id(42), id(100))
        .send()
        .await?
        .await?;
    registry.emit_new_market().send().await?.await?;
    trade_matching.emit_cancellation(id(42)).send().await?.await?;
    // A failed handler must retry this block before processing later blocks.
    state.lock().unwrap().fail_next_cancellation = true;
    let receipt = registry
        .emit_cancellation(id(1))
        .send()
        .await?
        .await?
        .unwrap();
    let timestamp = client
        .get_block(receipt.block_hash.unwrap())
        .await?
        .unwrap()
        .timestamp
        .as_u64();
    controller.emit_new_market().send().await?.await?;
    wait_for_events(&state, 2).await;
    assert_eq!(
        state.lock().unwrap().order_event_timestamps,
        vec![timestamp]
    );
    assert_eq!(
        state.lock().unwrap().events,
        vec![("cancelled", id(1)), ("market", id(99))]
    );
    assert_eq!(
        state.lock().unwrap().markets,
        vec![NewMarketCreatedFilter {
            market_id: id(99),
            community_id: id(7),
            opening_time: 1000,
            closing_time: 1900,
            delivery_start_time: 2000,
            delivery_end_time: 2900,
            market_type: 1,
            matching_algorithm: 2,
            created_at: 900,
        }]
    );
    for penalized in [false, true] {
        *state.lock().unwrap() = Projection::default();
        registry.emit_verification(penalized).send().await?.await?;
        let receipt = trade_matching
            .emit_verification(penalized)
            .send()
            .await?
            .await?
            .unwrap();
        let timestamp = client
            .get_block(receipt.block_hash.unwrap())
            .await?
            .unwrap()
            .timestamp
            .as_u64();
        let expected = if penalized {
            vec![("penalized", id(5)), ("verified", id(5))]
        } else {
            vec![("verified", id(5))]
        };
        wait_for_events(&state, expected.len()).await;
        let snapshot = state.lock().unwrap();
        assert_eq!(snapshot.events, expected);
        assert_eq!(
            snapshot.order_event_timestamps,
            vec![timestamp; expected.len()]
        );
    }
    handle.abort();
    Ok(())
}

async fn deploy_emitter(
    client: Arc<SignerMiddleware<Provider<Ws>, LocalWallet>>,
) -> Result<Address> {
    let temp_dir = TempDir::new()?;
    let contracts_dir = temp_dir.path().join("contracts");
    std::fs::create_dir(&contracts_dir)?;

    let source_path = contracts_dir.join("MockEmitter.sol");
    let source = r#"
        // SPDX-License-Identifier: MIT
        pragma solidity ^0.8.0;
        contract MockEmitter {
            event OrderPlaced(bytes16 indexed orderId, bytes16 indexed createdBy, bytes16 indexed marketId, uint64 timeSlot, uint64 creationTime, uint64 energy, uint64 energyRate, uint8 energySourceMask, uint8 energyType, bool isBid, bytes16[] preferredTradingPartners, uint64 preferredEnergyRate);
            event TradeMatched(bytes16 indexed tradeId, bytes16 indexed bidId, bytes16 indexed offerId, bytes16 buyerId, bytes16 sellerId, bytes16 marketId, uint64 timeSlot, bytes16 residualBidId, bytes16 residualOfferId, uint256 energy, uint256 price);
            event NewMarketCreated(bytes16 indexed marketId, bytes16 indexed communityId, uint64 openingTime, uint64 closingTime, uint64 deliveryStartTime, uint64 deliveryEndTime, uint8 marketType, uint8 matchingAlgorithm, uint64 createdAt);
            event OrderCancelled(bytes16 indexed orderId);
            event PenaltyRecorded(bytes16 indexed penalizedActorId, bytes16 indexed marketId, bytes16 indexed tradeId, uint64 penaltyEnergy);
            event DeliveryVerified(bytes16 indexed tradeId, bytes16 indexed bidId, bytes16 indexed offerId);
            function emitVerification(bool penalized) external {
                if (penalized) emit PenaltyRecorded(bytes16(uint128(100)), bytes16(uint128(99)), bytes16(uint128(5)), 10);
                emit DeliveryVerified(bytes16(uint128(5)), bytes16(uint128(1)), bytes16(uint128(2)));
            }
            function emitOrderPlaced(bytes16 orderId, bytes16 createdBy) external {
                emit OrderPlaced(orderId, createdBy, bytes16(0), 100, 100, 1000, 50, 1, 0, true, new bytes16[](0), 0);
            }
            function place(uint128 id, uint64 energy, bool isBid) external {
                emit OrderPlaced(bytes16(id), bytes16(uint128(isBid ? 100 : 200)), bytes16(uint128(99)), 100, 90, energy, 50, 1, 2, isBid, new bytes16[](0), 0);
            }
            function emitResidualBatch(MockEmitter registry, bool residualIsBid, bool consumeResidual) external {
                uint128 base = residualIsBid ? 1 : 11;
                registry.place(base, residualIsBid ? 100 : 60, true);
                registry.place(base + 1, residualIsBid ? 60 : 100, false);
                registry.place(base + 2, 40, !residualIsBid);
                // Registry emits the residual placement before the TradeMatched event.
                registry.place(base + 3, 40, residualIsBid);
                emit TradeMatched(bytes16(base + 4), bytes16(base), bytes16(base + 1), bytes16(uint128(100)), bytes16(uint128(200)), bytes16(uint128(99)), 100, residualIsBid ? bytes16(base + 3) : bytes16(0), residualIsBid ? bytes16(0) : bytes16(base + 3), 60, 50);
                if (consumeResidual) emitFollowup(residualIsBid);
            }
            function emitFollowup(bool residualIsBid) public {
                uint128 base = residualIsBid ? 1 : 11;
                emit TradeMatched(bytes16(base + 5), bytes16(base + (residualIsBid ? 3 : 2)), bytes16(base + (residualIsBid ? 2 : 3)), bytes16(uint128(100)), bytes16(uint128(200)), bytes16(uint128(99)), 100, bytes16(0), bytes16(0), 40, 50);
            }
            function emitNewMarket() external {
                emit NewMarketCreated(bytes16(uint128(99)), bytes16(uint128(7)), 1000, 1900, 2000, 2900, 1, 2, 900);
            }
            function emitCancellation(bytes16 orderId) external {
                emit OrderCancelled(orderId);
            }
        }
    "#;

    {
        let mut file = File::create(&source_path)?;
        file.write_all(source.as_bytes())?;
    }

    let paths = ProjectPathsConfig::builder()
        .root(temp_dir.path())
        .sources(contracts_dir)
        .build()?;

    let project = Project::builder()
        .paths(paths)
        .ephemeral()
        .no_artifacts()
        .build()?;

    let compiled = project.compile()?;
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
        .expect("Could not find MockEmitter artifact after compilation");

    let contract = &contract_list
        .first()
        .expect("No versioned contract found in artifact")
        .contract;

    let bytecode_object = contract
        .evm
        .as_ref()
        .expect("No EVM object found")
        .bytecode
        .as_ref()
        .expect("No bytecode found in contract")
        .object
        .as_bytes()
        .expect("Bytecode object is not bytes")
        .clone();

    let abi = contract.abi.as_ref().expect("No ABI found").clone();

    let factory = ContractFactory::new(abi.into(), bytecode_object, client.clone());

    let contract = factory.deploy(())?.send().await?;
    let contract_address = contract.address();

    Ok(contract_address)
}
