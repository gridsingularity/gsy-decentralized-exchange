use ::primitives::{
    constants::GLOBAL_CONSTANTS,
    db_api_schema::{
        market::MarketChainRecord,
        trades::{DbTradeSchema, TradeParameters, TradeStatus},
    },
    ewds::dto::{EwdsMarketDto, EwdsTradeDto},
    offchain_storage::OffchainStorageTransport,
    utils::{
        bytes16_to_uuid_string, derive_onchain_id, epoch_to_datetime, epoch_to_rfc3339,
        hex_to_bytes16, uuid_v4_to_bytes16,
    },
};
use chrono::{DateTime, Duration, Utc};
use ethers::{
    prelude::*,
    utils::{Anvil, AnvilInstance},
};
use ethers_solc::{artifacts::Severity, Project, ProjectPathsConfig};
use gsy_execution_engine::{
    connectors::evm_connector::{complete_delivery_verification, submit_penalties},
    primitives::penalty_calculator::{DeliveryVerification, Penalty},
    primitives::penalty_policy::PenaltyPolicy,
    services::execution_orchestrator::{offchain_storage_client, run_execution_cycle},
    timeslot_scheduler::TimeslotScheduler,
};
use serde_json::json;
use std::{fs::File, io::Write, sync::Arc};
use tempfile::TempDir;
use uuid::Uuid;
use wiremock::matchers::{method, path, query_param};
use wiremock::{Mock, MockServer, ResponseTemplate};

const PRIVATE_KEY: &str = "0xac0974bec39a17e36ba4a6b4d238ff944bacb478cbed5efcae784d7bf4f2ff80";
type TestClient = SignerMiddleware<Provider<Ws>, LocalWallet>;

abigen!(
    MockTradeMatching,
    r#"[
        function penaltyEnergyByTrade(bytes16 tradeId) external view returns (uint256)
        function penaltyEnergyByActor(bytes16 actorId) external view returns (uint256)
        function matchedTrades(bytes16 tradeId) external view returns (bytes16 bidId, bytes16 offerId, bool verified)
        function registerTrade(bytes16 tradeId, bytes16 bidId, bytes16 offerId, bytes16 buyer, bytes16 seller) external
    ]"#
);

async fn deploy_trade_matching() -> (AnvilInstance, MockTradeMatching<TestClient>) {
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
            bytes32 public constant EXECUTION_ENGINE_ROLE = keccak256("EXECUTION_ENGINE_ROLE");
            mapping(address => mapping(bytes32 => bool)) private roles;
            mapping(bytes16 => uint256) public penaltyEnergyByTrade;
            mapping(bytes16 => uint256) public penaltyEnergyByActor;

            struct MatchedTrade {
                bytes16 bidId;
                bytes16 offerId;
                bool verified;
            }
            struct DeliveryVerification {
                bytes16 tradeId;
                uint64 buyerPenaltyEnergy;
                uint64 sellerPenaltyEnergy;
            }
            mapping(bytes16 => MatchedTrade) public matchedTrades;
            mapping(bytes16 => bytes16) private buyers;
            mapping(bytes16 => bytes16) private sellers;

            function registerTrade(bytes16 tradeId, bytes16 bidId, bytes16 offerId, bytes16 buyer, bytes16 seller) external {
                matchedTrades[tradeId] = MatchedTrade(bidId, offerId, false);
                buyers[tradeId] = buyer;
                sellers[tradeId] = seller;
            }

            function completeDeliveryVerification(DeliveryVerification[] calldata verifications) external {
                require(roles[msg.sender][EXECUTION_ENGINE_ROLE], "missing execution engine role");
                for (uint256 i = 0; i < verifications.length; i++) {
                    DeliveryVerification calldata verification = verifications[i];
                    MatchedTrade storage trade = matchedTrades[verification.tradeId];
                    require(trade.bidId != bytes16(0), "unknown trade");
                    if (trade.verified) continue;
                    trade.verified = true;
                    penaltyEnergyByTrade[verification.tradeId] +=
                        uint256(verification.buyerPenaltyEnergy) + verification.sellerPenaltyEnergy;
                    penaltyEnergyByActor[buyers[verification.tradeId]] += verification.buyerPenaltyEnergy;
                    penaltyEnergyByActor[sellers[verification.tradeId]] += verification.sellerPenaltyEnergy;
                }
            }

            struct TradePenalty {
                bytes16 penalizedActorId;
                bytes16 marketId;
                bytes16 tradeId;
                uint64 penaltyEnergy;
            }

            constructor() {
                roles[msg.sender][EXECUTION_ENGINE_ROLE] = true;
            }

            function hasRole(bytes32 role, address account) external view returns (bool) {
                return roles[account][role];
            }

            function submitPenalties(TradePenalty[] calldata penalties) external {
                require(roles[msg.sender][EXECUTION_ENGINE_ROLE], "missing execution engine role");
                for (uint256 i = 0; i < penalties.length; i++) {
                    penaltyEnergyByTrade[penalties[i].tradeId] += penalties[i].penaltyEnergy;
                    penaltyEnergyByActor[penalties[i].penalizedActorId] += penalties[i].penaltyEnergy;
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

    (anvil, MockTradeMatching::new(contract_address, client))
}

#[tokio::test]
async fn test_submit_penalties_persists_to_trade_matching_contract() {
    let (anvil, mock_contract) = deploy_trade_matching().await;
    let penalized = format!("0x{}", "aa".repeat(16));
    let trade_uuid = Uuid::new_v4().to_string();
    let penalties = vec![
        Penalty {
            penalized_account: penalized.clone(),
            market_id: "11111111-1111-4111-8111-111111111111".to_string(),
            trade_uuid: trade_uuid.clone(),
            penalty_cost: 100,
        },
        Penalty {
            penalized_account: penalized.clone(),
            market_id: "11111111-1111-4111-8111-111111111111".to_string(),
            trade_uuid: trade_uuid.clone(),
            penalty_cost: 150,
        },
    ];

    submit_penalties(
        &anvil.ws_endpoint(),
        &format!("{:?}", mock_contract.address()),
        PRIVATE_KEY,
        penalties,
    )
    .await
    .unwrap();

    eprintln!("trade_uuid {:?}", trade_uuid);
    eprintln!("penalized {:?}", penalized);
    let expected_trade_id = uuid_v4_to_bytes16(&trade_uuid).expect("Failed to parse uuid");
    let expected_actor_id =
        hex_to_bytes16(&derive_onchain_id(&penalized)).expect("Failed to parse uuid");

    assert_eq!(
        mock_contract
            .penalty_energy_by_trade(expected_trade_id)
            .call()
            .await
            .unwrap(),
        U256::from(250u64)
    );
    assert_eq!(
        mock_contract
            .penalty_energy_by_actor(expected_actor_id)
            .call()
            .await
            .unwrap(),
        U256::from(250u64)
    );
}

fn facility_id(party: &str, id: u8) -> String {
    primitives::utils::bytes16_to_uuid_string(
        hex_to_bytes16(&derive_onchain_id(&format!("facility-{party}-{id}"))).unwrap(),
    )
}

fn late_trade(id: u8, market: u8, creation_time: u64) -> DbTradeSchema {
    DbTradeSchema {
        trade_uuid: entity_id(id),
        status: TradeStatus::Matched,
        status_updated_at: None,
        seller: format!("bob-{id}"),
        buyer: format!("alice-{id}"),
        market_id: entity_id(market),
        creation_time: epoch_to_datetime(creation_time).unwrap(),
        offer_hash: entity_id(id + 10),
        bid_hash: entity_id(id + 20),
        residual_offer_id: None,
        residual_bid_id: None,
        parameters: TradeParameters {
            selected_energy_kWh: 10.0,
            energy_rate: 1.0,
        },
    }
}

async fn mount_slot_records(
    server: &MockServer,
    slot: u64,
    trades: &[DbTradeSchema],
    measured_energy: Option<f64>,
    fail_query: bool,
) {
    let end = slot + GLOBAL_CONSTANTS.time_slot_sec;
    let response = if fail_query {
        ResponseTemplate::new(500)
    } else {
        ResponseTemplate::new(200).set_body_json(
            trades
                .iter()
                .cloned()
                .map(EwdsTradeDto::from)
                .collect::<Vec<_>>(),
        )
    };
    Mock::given(method("GET"))
        .and(path("/trades"))
        .and(query_param("start_time", epoch_to_rfc3339(slot)))
        .and(query_param("end_time", epoch_to_rfc3339(end)))
        .respond_with(response)
        .mount(server)
        .await;
    let timeseries: Vec<_> = measured_energy
        .into_iter()
        .flat_map(|value| {
            trades.iter().flat_map(move |trade| {
                [
                    (&trade.buyer, value),
                    (&trade.seller, -trade.parameters.selected_energy_kWh),
                ]
                .map(|(party, reading)| {
                    json!({
                        "measurement_point": party,
                        "timestamp": epoch_to_rfc3339(slot),
                        "value": reading,
                    })
                })
            })
        })
        .collect();
    Mock::given(method("GET"))
        .and(path("/timeseries"))
        .and(query_param("start_time", epoch_to_rfc3339(slot)))
        .and(query_param(
            "end_time",
            (epoch_to_datetime(end).unwrap() - Duration::milliseconds(1)).to_rfc3339(),
        ))
        .respond_with(ResponseTemplate::new(200).set_body_json(timeseries))
        .mount(server)
        .await;

    if let Some(trade) = trades.first() {
        let market = MarketChainRecord {
            market_id: uuid_v4_to_bytes16(&trade.market_id).unwrap(),
            community_id: [1; 16],
            opening_time: slot,
            closing_time: end,
            delivery_start_time: slot,
            delivery_end_time: end,
            market_type: 0,
            matching_algorithm: 0,
            created_at: slot,
        }
        .into_schema("community-1".to_string())
        .unwrap();
        Mock::given(method("GET"))
            .and(path("/market"))
            .and(query_param("market_id", &trade.market_id))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_body_json(EwdsMarketDto::try_from(market).unwrap()),
            )
            .mount(server)
            .await;
    }
}

#[tokio::test]
async fn unknown_trade_does_not_block_or_count_as_verified() {
    let (anvil, contract) = deploy_trade_matching().await;
    contract
        .register_trade(entity_bytes(1), entity_bytes(2), entity_bytes(3), [4; 16], [5; 16])
        .send()
        .await
        .unwrap()
        .await
        .unwrap()
        .unwrap();
    let verdicts = [9, 1].map(|id| DeliveryVerification {
        trade_uuid: entity_id(id),
        buyer_penalty_cost: 5,
        seller_penalty_cost: 0,
    });
    for _ in 0..2 {
        assert_eq!(
            complete_delivery_verification(
                &anvil.ws_endpoint(),
                &format!("{:?}", contract.address()),
                PRIVATE_KEY,
                verdicts.to_vec()
            )
            .await
            .unwrap(),
            1
        );
    }
    assert!(contract.matched_trades(entity_bytes(1)).call().await.unwrap().2);
    assert!(!contract.matched_trades(entity_bytes(9)).call().await.unwrap().2);
    assert_eq!(
        contract
            .penalty_energy_by_trade(entity_bytes(1))
            .call()
            .await
            .unwrap(),
        U256::from(5)
    );
}

#[tokio::test]
async fn late_records_after_rollover_are_processed_once_without_blocking_the_current_slot() {
    assert_eq!(
        OffchainStorageTransport::from_env(),
        OffchainStorageTransport::Http,
        "Run this HTTP regression test with OFFCHAIN_STORAGE_TRANSPORT=http"
    );
    let (anvil, contract) = deploy_trade_matching().await;
    let client = contract.client();
    let server = MockServer::start().await;
    let slot_duration = GLOBAL_CONSTANTS.time_slot_sec;
    let policy = PenaltyPolicy::new(0.10, 0.20, 5.0).unwrap();
    let current = (1_800_000_000 / slot_duration) * slot_duration;
    let retained = current - slot_duration;
    let rollover = DateTime::<Utc>::from_timestamp(current as i64, 0).unwrap()
        + Duration::minutes(GLOBAL_CONSTANTS.execution_engine_offset_min);
    let grace_seconds = slot_duration / 2;
    let mut scheduler = TimeslotScheduler::new(grace_seconds);
    assert_eq!(
        scheduler.calculate_timeslot_at(rollover - Duration::seconds(1)),
        retained
    );
    let current_trade = late_trade(3, 11, current);
    // The retained-slot trades are created after rollover, not inside their delivery window.
    // Use distinct facilities so late indexing does not change an already verified baseline.
    let mut retained_trades = [
        late_trade(1, 10, current + 3),
        late_trade(2, 10, current + 5),
    ];
    // A zero-penalty trade must also be finalized only once.
    retained_trades[1].parameters.selected_energy_kWh = 12.0;
    for trade in [&current_trade, &retained_trades[0], &retained_trades[1]] {
        contract
            .register_trade(
                uuid_v4_to_bytes16(&trade.trade_uuid).unwrap(),
                uuid_v4_to_bytes16(&trade.bid_hash).unwrap(),
                uuid_v4_to_bytes16(&trade.offer_hash).unwrap(),
                hex_to_bytes16(&derive_onchain_id(&trade.buyer)).unwrap(),
                hex_to_bytes16(&derive_onchain_id(&trade.seller)).unwrap(),
            )
            .send()
            .await
            .unwrap()
            .await
            .unwrap()
            .unwrap();
    }
    let initial_nonce = client
        .get_transaction_count(client.address(), None)
        .await
        .unwrap();

    // No wall-clock sleeps: control availability and the scheduler's clock independently.
    for (elapsed, trade_count, has_measurement, fail_query) in [
        (0, 0, false, false),
        (1, 0, false, true),
        (2, 0, false, false),
        (3, 1, false, false),
        (4, 1, true, false),
        (5, 2, true, false),
        (6, 2, true, false),
    ] {
        if elapsed == 6 {
            scheduler = TimeslotScheduler::new(grace_seconds);
        }
        server.reset().await;
        Mock::given(method("GET"))
            .and(path("/measurement-points"))
            .and(query_param("type", "Measurement"))
            .respond_with(
                ResponseTemplate::new(200).set_body_json(
                    (1..=3)
                        .flat_map(|id| {
                            ["alice", "bob"].map(|party| {
                                let facility = facility_id(party, id);
                                json!({
                                    "type": "Measurement",
                                    "measurement_id": format!("{party}-{id}"),
                                    "property_measured": "energy_measured",
                                    "unit": "kWh",
                                    "direction": "Import",
                                    "energy_accumulated": false,
                                    "time_resolution": "PT15M",
                                    "phase": 0,
                                    "asset_name": facility,
                                    "datasource_name": "community-1",
                                })
                            })
                        })
                        .collect::<Vec<_>>(),
                ),
            )
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/facilities"))
            .respond_with(
                ResponseTemplate::new(200).set_body_json(
                    (1..=3)
                        .flat_map(|id| {
                            ["alice", "bob"].map(|party| {
                                json!({
                                    "facility_id": facility_id(party, id),
                                    "facility_name": format!("facility-{party}-{id}"),
                                    "site_id": "site",
                                    "owner_id": format!("{party}-{id}"),
                                })
                            })
                        })
                        .collect::<Vec<_>>(),
                ),
            )
            .mount(&server)
            .await;
        mount_slot_records(
            &server,
            current,
            std::slice::from_ref(&current_trade),
            Some(15.0),
            false,
        )
        .await;
        mount_slot_records(
            &server,
            retained,
            &retained_trades[..trade_count],
            has_measurement.then_some(12.0),
            fail_query,
        )
        .await;

        for expected_slot in [current, retained] {
            let timeslot = scheduler.calculate_timeslot_at(rollover + Duration::seconds(elapsed));
            assert_eq!(timeslot, expected_slot);
            let result = run_execution_cycle(
                &offchain_storage_client(&server.uri()),
                &anvil.ws_endpoint(),
                &format!("{:?}", contract.address()),
                PRIVATE_KEY,
                timeslot,
                slot_duration,
                policy,
            )
            .await;
            if timeslot == retained && fail_query {
                assert!(result.unwrap_err().to_string().contains("HTTP 500"));
            } else {
                let expected_count = if timeslot == current {
                    1
                } else if has_measurement {
                    trade_count
                } else {
                    0
                };
                // The result counts existing on-chain verifications as well as new ones.
                assert_eq!(result.unwrap(), expected_count);
            }
            assert_eq!(
                contract
                    .penalty_energy_by_trade(entity_bytes(3))
                    .call()
                    .await
                    .unwrap(),
                U256::from(7_368), // 5 kWh deviation on a 10 kWh commitment
                "Current-slot penalty must not wait for retained-slot records"
            );
        }

        let first_penalty = if elapsed >= 4 { 2_316u64 } else { 0 };
        let second_penalty = 0u64;
        for (id, expected) in [(1, first_penalty), (2, second_penalty)] {
            assert_eq!(
                contract
                    .penalty_energy_by_trade(entity_bytes(id))
                    .call()
                    .await
                    .unwrap(),
                U256::from(expected)
            );
        }
        for (id, expected) in [(1, first_penalty), (2, second_penalty), (3, 7_368)] {
            let actor_id =
                hex_to_bytes16(&derive_onchain_id(&format!("alice-{id}"))).unwrap();
            assert_eq!(
                contract
                    .penalty_energy_by_actor(actor_id)
                    .call()
                    .await
                    .unwrap(),
                U256::from(expected),
                "Repeated polls and restart must not charge an owner twice"
            );
            assert_eq!(
                contract.matched_trades(entity_bytes(id)).call().await.unwrap().2,
                id == 3 || (id == 1 && elapsed >= 4) || (id == 2 && elapsed >= 5),
            );
        }
        let expected_transactions = 1u64 + u64::from(elapsed >= 4) + u64::from(elapsed >= 5);
        assert_eq!(
            client
                .get_transaction_count(client.address(), None)
                .await
                .unwrap(),
            initial_nonce + U256::from(expected_transactions),
            "Already-recorded penalties must not generate another transaction"
        );
    }

    // The deadline applies even though records remain queryable in the old slot.
    let deadline = rollover + Duration::seconds(grace_seconds as i64);
    for _ in 0..4 {
        assert_eq!(scheduler.calculate_timeslot_at(deadline), current);
    }
}

fn entity_id(seed: u8) -> String {
    bytes16_to_uuid_string(entity_bytes(seed))
}

fn entity_bytes(seed: u8) -> [u8; 16] {
    let mut bytes = [seed; 16];
    bytes[6] = (bytes[6] & 0x0f) | 0x40;
    bytes[8] = (bytes[8] & 0x3f) | 0x80;
    bytes
}
