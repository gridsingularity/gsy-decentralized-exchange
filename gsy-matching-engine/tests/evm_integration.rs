use ethers::{prelude::*, utils::Anvil};
use ethers_solc::{artifacts::Severity, Project, ProjectPathsConfig};
use gsy_matching_engine::connectors::evm_connector::{
    ClearingResult, MarketMatches, MatchSubmitter,
};
use gsy_matching_engine::models::{BidOfferMatch, MatchType, Order};
use primitives::db_api_schema::orders::{
    DbAttributes, DbOrderSchema, DbRequirements, EnergyType, OrderEnum, OrderStatus,
};
use primitives::db_api_schema::trades::ClearingStatus;
use primitives::utils::{
    epoch_to_datetime, hex_to_bytes16, uuid_v4_to_bytes16, NODE_FLOAT_SCALING_FACTOR,
};
use std::{collections::HashMap, fs::File, io::Write, sync::Arc};
use tempfile::TempDir;
#[path = "../../primitives/tests/support/recovery.rs"]
mod recovery;

#[tokio::test]
async fn pay_as_bid_retries_unavailable_book_without_waiting_for_new_blocks() {
    use gsy_matching_engine::{algorithms::PayAsClearPricing, connectors::evm_subscribe};
    use primitives::matching::ClearingSchedule;
    use tokio::time::Duration;
    use wiremock::{
        matchers::{method, path},
        Mock, MockServer, ResponseTemplate,
    };

    let anvil = Anvil::new().spawn();
    let server = MockServer::start().await;
    recovery::mount_journal(&server, "matcher", false).await;
    Mock::given(method("GET"))
        .and(path("/orders"))
        .respond_with(ResponseTemplate::new(503))
        .up_to_n_times(1)
        .expect(1)
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/orders"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!([])))
        .with_priority(10)
        .expect(1)
        .mount(&server)
        .await;
    let url = format!("{}/orders", server.uri());
    let matcher = tokio::spawn(evm_subscribe(
        url,
        anvil.ws_endpoint(),
        format!("{:x}", Address::zero()),
        format!("{:x}", anvil.keys()[0].to_bytes()),
        PayAsClearPricing::default(),
        ClearingSchedule::default(),
    ));
    // The failed bucket must be retried before the next five-second discovery.
    tokio::time::sleep(Duration::from_secs(3)).await;
    assert!(!matcher.is_finished());
    server.verify().await;
    matcher.abort();
}

abigen!(
    MockTradeMatching,
    r#"[
        function matchedCount() external view returns (uint256)
        function lastSelectedEnergy() external view returns (uint256)
        function lastClearingPrice() external view returns (uint256)
        function lastBidCreatedBy() external view returns (bytes16)
        function lastOfferCreatedBy() external view returns (bytes16)
        function lastTradedQuantity() external view returns (uint256)
        function lastMarketId() external view returns (bytes16)
        function lastBidPreferredTradingPartner() external view returns (bytes16)
        function lastBidPreferredEnergyRate() external view returns (uint64)
        function matchTypes(uint256 index) external view returns (uint8)
    ]"#
);

#[tokio::test]
async fn shared_wallet_nonce_collision_preserves_the_original_intent() {
    use primitives::recovery::transaction::{Progress, SignedTransaction};
    let node = Anvil::new().spawn();
    let wallet: LocalWallet = node.keys()[0].clone().into();
    let client = SignerMiddleware::new(
        Provider::<Ws>::connect(node.ws_endpoint()).await.unwrap(),
        wallet.with_chain_id(node.chain_id()),
    );
    let recipient = node.addresses()[1];
    let before = client.get_balance(recipient, None).await.unwrap();
    let signed = SignedTransaction::prepare(&client, TransactionRequest::pay(recipient, 7).into())
        .await
        .unwrap();
    client
        .send_transaction(TransactionRequest::pay(recipient, 1), None)
        .await
        .unwrap()
        .await
        .unwrap()
        .unwrap();
    let Progress::Displaced(replacement) = signed.reconcile(&client).await.unwrap() else { panic!("expected displaced nonce") };
    assert_eq!(
        client.get_balance(recipient, None).await.unwrap(),
        before + 1
    );
    let saved = serde_json::to_string(&replacement).unwrap();
    for _ in 0..2 {
        let recovered: SignedTransaction = serde_json::from_str(&saved).unwrap();
        let Progress::Mined(receipt) = recovered.reconcile(&client).await.unwrap() else { panic!("expected receipt") };
        assert_eq!(receipt.transaction_hash, replacement.hash());
    }
    assert_eq!(
        client.get_balance(recipient, None).await.unwrap(),
        before + 8
    );
}

#[tokio::test]
async fn restart_catches_up_an_open_clearing_once_and_retires_closed_windows() {
    use gsy_matching_engine::{algorithms::PayAsClearPricing, connectors::evm_subscribe};
    use primitives::{
        matching::{current_unix_time, ClearingSchedule},
        offchain_storage::{OffchainStorageClient, OffchainStorageTransport},
        recovery::Journal,
        utils::epoch_to_rfc3339,
    };
    use serde_json::{json, Value};
    use tokio::time::{sleep, timeout, Duration};
    use wiremock::{
        matchers::{method, path, query_param},
        Mock, MockServer, ResponseTemplate,
    };
    let node = Anvil::new().spawn();
    let server = MockServer::start().await;
    recovery::mount_journal(&server, "matcher", false).await;
    let now = current_unix_time();
    let open = "00000000-0000-4000-8000-000000000001";
    let bid = "00000000-0000-4000-8000-000000000002";
    let order = |market| json!({
        "orderId": uuid::Uuid::new_v4().to_string(), "marketId": market,
        "orderType": "bid", "orderStatus": "submitted", "createdBy": "alice",
        "quantity": 1.0, "priceLimit": 10.0, "timeSlot": epoch_to_rfc3339(now + 300),
        "creationTime": epoch_to_rfc3339(now - 300)
    });
    Mock::given(method("GET"))
        .and(path("/orders"))
        .respond_with(ResponseTemplate::new(200).set_body_json([order(open), order(bid)]))
        .mount(&server)
        .await;
    // Only the pay-as-clear window is restored. Rediscover pay-as-bid on each start.
    Mock::given(method("GET"))
        .and(path("/market"))
        .and(query_param("market_id", bid))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "marketId": bid, "communityId": "community", "marketType": "flex",
            "matchingAlgorithm": "pay_as_bid", "openingTime": epoch_to_rfc3339(now - 300),
            "closingTime": epoch_to_rfc3339(now + 300),
            "deliveryStartTime": epoch_to_rfc3339(now + 300),
            "deliveryEndTime": epoch_to_rfc3339(now + 1200),
            "createdAt": epoch_to_rfc3339(now - 300)
        })))
        .expect(2)
        .mount(&server)
        .await;
    let contract = Address::zero();
    let journal = Journal::new(
        OffchainStorageClient::new(
            OffchainStorageTransport::Http,
            server.uri(),
            "UNUSED",
            "matcher",
        ),
        format!(
            "matches:{}:{contract:x}:{:x}",
            node.chain_id(),
            node.addresses()[0]
        ),
    )
    .unwrap();
    // The only clearing fell during the disconnect, five seconds before restart.
    let window = |close| json!({
        "matching_algorithm": "pay_as_clear", "opening_time": now - 300,
        "closing_time": close, "checked_until": now - 300
    });
    journal
        .write(
            0,
            Some(
                &json!({"markets":{(open):window(now+55),"closed":window(now-50)},"pending":null}),
            ),
        )
        .await
        .unwrap();
    let start = || {
        tokio::spawn(evm_subscribe(
            format!("{}/orders", server.uri()),
            node.ws_endpoint(),
            format!("{contract:x}"),
            format!("{:x}", node.keys()[0].to_bytes()),
            PayAsClearPricing::default(),
            ClearingSchedule {
                clearings_per_market: 1,
                final_clearing_lead_seconds: 60,
            },
        ))
    };
    let first = start();
    let revision = timeout(Duration::from_secs(10), async {
        loop {
            let (revision, state) = journal.read::<Value>().await.unwrap();
            let windows = &state.unwrap()["markets"];
            if windows.get("closed").is_none()
                && windows.get(bid).is_none()
                && windows[open]["checked_until"].as_u64().unwrap() >= now
            {
                break revision;
            }
            sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .unwrap();
    first.abort();
    let _ = first.await;
    let restarted = start();
    sleep(Duration::from_secs(2)).await;
    assert!(!restarted.is_finished());
    assert_eq!(journal.read::<Value>().await.unwrap().0, revision);
    restarted.abort();
}

#[tokio::test]
async fn test_submit_matches_sends_matches_to_trade_matching_contract() {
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
    let source_path = contracts_dir.join("MockTradeMatching.sol");
    let source = r#"
        // SPDX-License-Identifier: MIT
        pragma solidity ^0.8.20;

        contract MockTradeMatching {
            bytes32 public constant OPERATOR_ROLE = keccak256("OPERATOR_ROLE");
            mapping(address => mapping(bytes32 => bool)) private roles;

            struct OrderData {
                bytes16 orderId;
                bytes16 createdBy;
                bytes16 marketId;
                uint64 timeSlot;
                uint64 creationTime;
                uint64 energy;
                uint64 energyRate;
                uint8 energySourceMask;
                uint8 energyType;
                bool isBid;
                bytes16[] preferredTradingPartners;
                uint64 preferredEnergyRate;
            }

            enum MatchType { Standard, Preferred }

            struct Match {
                bytes16 tradeId;
                OrderData bid;
                OrderData offer;
                bytes16 residualBidId;
                bytes16 residualOfferId;
                uint256 selectedEnergy;
                uint256 clearingPrice;
                MatchType matchType;
            }

            struct ClearingResult {
                bytes16 marketId;
                uint8 clearingStatus;
                uint256 clearingPrice;
                uint256 totalSupply;
                uint256 totalDemand;
                uint256 tradedQuantity;
                uint32 numTrades;
            }

            struct MarketMatchBatch {
                Match[] matches;
                ClearingResult clearingResult;
            }

            uint256 public matchedCount;
            uint256 public lastSelectedEnergy;
            uint256 public lastClearingPrice;
            bytes16 public lastBidCreatedBy;
            bytes16 public lastOfferCreatedBy;
            uint256 public lastTradedQuantity;
            bytes16 public lastMarketId;
            bytes16 public lastBidPreferredTradingPartner;
            uint64 public lastBidPreferredEnergyRate;
            MatchType[] public matchTypes;

            constructor() {
                roles[msg.sender][OPERATOR_ROLE] = true;
            }

            function hasRole(bytes32 role, address account) external view returns (bool) {
                return roles[account][role];
            }

            function _sumSelectedEnergy(Match[] calldata matches) internal pure returns (uint256 total) {
                for (uint256 i = 0; i < matches.length; i++) {
                    total += matches[i].selectedEnergy;
                }
            }

            function submitMatches(MarketMatchBatch[] calldata batches) external {
                require(roles[msg.sender][OPERATOR_ROLE], "missing operator role");
                for (uint256 m = 0; m < batches.length; m++) {
                    MarketMatchBatch calldata batch = batches[m];
                    require(
                        _sumSelectedEnergy(batch.matches) == batch.clearingResult.tradedQuantity,
                        "traded quantity mismatch"
                    );
                    matchedCount += batch.matches.length;
                    for (uint256 i = 0; i < batch.matches.length; i++) {
                        matchTypes.push(batch.matches[i].matchType);
                    }
                    if (batch.matches.length > 0) {
                        Match calldata first = batch.matches[0];
                        require(first.bid.isBid, "bid must have isBid=true");
                        require(!first.offer.isBid, "offer must have isBid=false");
                        lastSelectedEnergy = first.selectedEnergy;
                        lastClearingPrice = first.clearingPrice;
                        lastBidCreatedBy = first.bid.createdBy;
                        lastOfferCreatedBy = first.offer.createdBy;
                        lastBidPreferredTradingPartner = first.bid.preferredTradingPartners.length == 0 ? bytes16(0) : first.bid.preferredTradingPartners[0];
                        lastBidPreferredEnergyRate = first.bid.preferredEnergyRate;

                    }
                    lastTradedQuantity = batch.clearingResult.tradedQuantity;
                    lastMarketId = batch.clearingResult.marketId;
                }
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
        if err.severity == Severity::Error {
            panic!("Solidity compilation error: {}", err.message);
        }
    }

    let contract_list = output
        .contracts
        .values()
        .flat_map(|inner| inner.iter())
        .find(|(name, _)| *name == "MockTradeMatching")
        .map(|(_, artifact)| artifact)
        .expect("MockTradeMatching artifact not found");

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

    let bid_actor_id = "Owner-MiXeD/LIC01".to_owned();
    let ask_actor_id = format!("0x{}", "bb".repeat(16));
    let bid_order_id = "11111111-1111-4111-8111-111111111111".to_string();
    let ask_order_id = "22222222-2222-4222-8222-222222222222".to_string();
    let market_id = "33333333-3333-4333-8333-333333333333".to_string();

    let bid_db = DbOrderSchema {
        order_id: bid_order_id.clone(),
        status: OrderStatus::Submitted,
        status_updated_at: None,
        order_type: OrderEnum::Bid,
        market_id: market_id.clone(),
        time_slot: epoch_to_datetime(1000).unwrap(),
        creation_time: epoch_to_datetime(900).unwrap(),
        energy_kWh: 100.0,
        energy_rate: 50.0,
        created_by: bid_actor_id.clone(),
        requirements: Some(DbRequirements {
            trading_partner_ids: vec![ask_actor_id.clone()],
            energy_sources: vec![EnergyType::Green],
            preferred_energy_rate: Some(45.0),
        }),
        attributes: None,
    };
    let ask_db = DbOrderSchema {
        order_id: ask_order_id.clone(),
        status: OrderStatus::Submitted,
        status_updated_at: None,
        order_type: OrderEnum::Offer,
        market_id: market_id.clone(),
        time_slot: epoch_to_datetime(1000).unwrap(),
        creation_time: epoch_to_datetime(900).unwrap(),
        energy_kWh: 80.0,
        energy_rate: 40.0,
        created_by: ask_actor_id.clone(),
        requirements: None,
        attributes: Some(DbAttributes {
            energy_type: EnergyType::Pv,
        }),
    };

    let bid_order = Order {
        order_id: bid_order_id.clone(),
        order_type: OrderEnum::Bid,
        status: OrderStatus::Submitted,
        market_id: market_id.clone(),
        time_slot: 1000,
        book_position: 900,
        energy: (100.0 * NODE_FLOAT_SCALING_FACTOR) as u64,
        energy_rate: (50.0 * NODE_FLOAT_SCALING_FACTOR) as u64,
        created_by: bid_actor_id.clone(),
        requirements: None,
        attributes: None,
    };

    let ask_order = Order {
        order_id: ask_order_id.clone(),
        order_type: OrderEnum::Offer,
        status: OrderStatus::Submitted,
        market_id: market_id.clone(),
        time_slot: 1000,
        book_position: 900,
        energy: (80.0 * NODE_FLOAT_SCALING_FACTOR) as u64,
        energy_rate: (40.0 * NODE_FLOAT_SCALING_FACTOR) as u64,
        created_by: ask_actor_id.clone(),
        requirements: None,
        attributes: None,
    };

    let selected_energy = (80.0 * NODE_FLOAT_SCALING_FACTOR) as u64;
    let clearing_price = (50.0 * NODE_FLOAT_SCALING_FACTOR) as u64;
    let residual_bid = Order {
        order_id: uuid::Uuid::new_v4().to_string(),
        energy: bid_order.energy - selected_energy,
        ..bid_order.clone()
    };
    let second_offer_id = "44444444-4444-4444-8444-444444444444".to_string();
    let second_offer_db = DbOrderSchema {
        order_id: second_offer_id.clone(),
        energy_kWh: 20.0,
        ..ask_db.clone()
    };
    let second_offer = Order {
        order_id: second_offer_id.clone(),
        energy: residual_bid.energy,
        ..ask_order.clone()
    };
    let second_match = BidOfferMatch {
        match_type: MatchType::Standard,
        market_id: market_id.clone(),
        time_slot: 1000,
        selected_energy: residual_bid.energy,
        bid: residual_bid.clone(),
        offer: second_offer,
        residual_bid: None,
        residual_offer: None,
        energy_rate: clearing_price,
    };
    let matches = vec![
        BidOfferMatch {
            match_type: MatchType::Preferred,
            market_id: market_id.clone(),
            time_slot: 1000,
            bid: bid_order,
            offer: ask_order,
            residual_bid: Some(residual_bid),
            residual_offer: None,
            selected_energy,
            energy_rate: clearing_price,
        },
        second_match,
    ];

    let clearing_result = ClearingResult {
        market_id: Some(market_id.clone()),
        clearing_status: ClearingStatus::Final,
        clearing_price: Some(clearing_price),
        total_supply: Some((100.0 * NODE_FLOAT_SCALING_FACTOR) as u64),
        total_demand: Some((100.0 * NODE_FLOAT_SCALING_FACTOR) as u64),
        traded_quantity: Some((100.0 * NODE_FLOAT_SCALING_FACTOR) as u64),
        num_trades: Some(2),
    };

    let market_matches = vec![MarketMatches {
        bid_offer_matches: matches,
        clearing_result,
    }];

    let mut lookup = HashMap::new();
    lookup.insert(bid_order_id, bid_db);
    lookup.insert(ask_order_id, ask_db);
    lookup.insert(second_offer_id, second_offer_db);

    let server = wiremock::MockServer::start().await;
    recovery::mount_journal(&server, "matcher", true).await;
    let address = format!("{contract_address:?}");
    let key = format!("{:x}", anvil.keys()[0].to_bytes());
    let init = || {
        MatchSubmitter::init(
            client.provider().clone(),
            &address,
            &key,
            primitives::offchain_storage::OffchainStorageClient::new(
                primitives::offchain_storage::OffchainStorageTransport::Http,
                server.uri(),
                "UNUSED",
                "matcher",
            ),
        )
    };
    let mut initial = init().await.unwrap();
    let nonce_before = client
        .get_transaction_count(client.address(), None)
        .await
        .unwrap();
    assert!(initial
        .submit(market_matches, lookup, HashMap::new())
        .await
        .is_err());
    // First restart mines the stored transaction, then loses the checkpoint.
    assert!(init().await.is_err());
    // Second restart observes the same receipt without signing another transaction.
    init().await.unwrap();
    assert_eq!(
        client
            .get_transaction_count(client.address(), None)
            .await
            .unwrap(),
        nonce_before + 1
    );

    let mock_contract = MockTradeMatching::new(contract_address, client.clone());
    assert_eq!(
        mock_contract
            .match_types(U256::zero())
            .call()
            .await
            .unwrap(),
        1
    );
    assert_eq!(
        mock_contract.match_types(U256::one()).call().await.unwrap(),
        0
    );

    assert_eq!(
        mock_contract.matched_count().call().await.unwrap(),
        U256::from(2u64)
    );
    assert_eq!(
        mock_contract.last_selected_energy().call().await.unwrap(),
        U256::from(selected_energy)
    );
    assert_eq!(
        mock_contract.last_clearing_price().call().await.unwrap(),
        U256::from(clearing_price)
    );
    assert_eq!(
        mock_contract.last_bid_created_by().call().await.unwrap(),
        hex_to_bytes16(&primitives::utils::derive_onchain_id(&bid_actor_id))
            .expect("Failed to parse uuid")
    );
    assert_eq!(
        mock_contract.last_offer_created_by().call().await.unwrap(),
        hex_to_bytes16(&primitives::utils::derive_onchain_id(&ask_actor_id))
            .expect("Failed to parse uuid")
    );
    assert_eq!(
        mock_contract.last_traded_quantity().call().await.unwrap(),
        U256::from((100.0 * NODE_FLOAT_SCALING_FACTOR) as u64)
    );
    assert_eq!(
        mock_contract.last_market_id().call().await.unwrap(),
        uuid_v4_to_bytes16(&market_id).expect("Failed to parse market id")
    );
    assert_eq!(
        mock_contract
            .last_bid_preferred_trading_partner()
            .call()
            .await
            .unwrap(),
        hex_to_bytes16(&primitives::utils::derive_onchain_id(&ask_actor_id))
            .expect("Invalid on-chain actor ID")
    );
    assert_eq!(
        mock_contract
            .last_bid_preferred_energy_rate()
            .call()
            .await
            .unwrap(),
        (45.0 * NODE_FLOAT_SCALING_FACTOR) as u64
    );
}
