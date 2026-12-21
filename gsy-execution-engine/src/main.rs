use ::primitives::offchain_storage::{OffchainStorageClient, OffchainStorageTransport};
use ::primitives::{log::setup_logging, utils::epoch_to_rfc3339};
use anyhow::Context;
use clap::Parser;
use gsy_execution_engine::{
    primitives::penalty_policy::PenaltyPolicy,
    services::execution_orchestrator::{finalize_timeslot, run_execution_cycle},
    timeslot_scheduler::TimeslotScheduler,
    utils::cli::{Cli, Commands},
};
use std::env;
use tracing::{error, info};

fn penalty_rate_from_env(name: &str, default: f64) -> anyhow::Result<f64> {
    match env::var(name) {
        Ok(value) => value
            .parse()
            .with_context(|| format!("{name} must be a number")),
        Err(env::VarError::NotPresent) => Ok(default),
        Err(error) => Err(error).context(name.to_owned()),
    }
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    setup_logging("gsy-execution-engine", "info");

    let cli = Cli::parse();
    ::primitives::actor_ids::initialize_actor_id_hashing()?;
    match cli.command {
        Commands::Web3 {
            offchain_host,
            offchain_port,
            node_host,
            node_port,
            polling_interval,
            market_duration,
            penalty_tolerance_percent,
        } => {
            let penalty_min_rate =
                penalty_rate_from_env("EXECUTION_ENGINE_PENALTY_MIN_RATE", 0.10)?;
            let penalty_max_rate =
                penalty_rate_from_env("EXECUTION_ENGINE_PENALTY_MAX_RATE", penalty_min_rate)?;
            let penalty_policy = PenaltyPolicy::new(
                penalty_min_rate,
                penalty_max_rate,
                penalty_tolerance_percent,
            )?;
            info!("Starting engine...");
            let default_offchain_storage_url = format!("{}:{}", offchain_host, offchain_port);
            let offchain_url = env::var("OFFCHAIN_STORAGE_URL")
                .unwrap_or_else(|_| default_offchain_storage_url.clone());
            let evm_node_url = format!("{}:{}", node_host, node_port);
            let trade_matching_address = env::var("TRADE_MATCHING_ADDRESS")
                .unwrap_or_else(|_| "0x0000000000000000000000000000000000000000".to_string());
            let execution_engine_private_key = env::var("EXECUTION_ENGINE_PRIVATE_KEY")
                .unwrap_or_else(|_| {
                    "0xac0974bec39a17e36ba4a6b4d238ff944bacb478cbed5efcae784d7bf4f2ff80".to_string()
                });

            if trade_matching_address == "0x0000000000000000000000000000000000000000" {
                info!(
                    "TRADE_MATCHING_ADDRESS is zero; delivery verification will fail until configured."
                );
            }
            info!("Using off-chain storage URL: {}", offchain_url);

            let mut timeslot_scheduler = TimeslotScheduler::from_env()?;
            let storage = OffchainStorageClient::new(
                OffchainStorageTransport::from_env(), &offchain_url,
                "EWDS_EXECUTION_ENGINE_CLIENT_ID", "gsyexecutionengine",
            );
            let mut previous_overdue = None;

            loop {
                let timeslot = timeslot_scheduler.calculate_timeslot();
                info!(
                    "Execution cycle for timeslot {} ({})",
                    epoch_to_rfc3339(timeslot),
                    timeslot
                );
                if let Err(e) = run_execution_cycle(
                    &offchain_url,
                    &evm_node_url,
                    &trade_matching_address,
                    &execution_engine_private_key,
                    timeslot,
                    market_duration,
                    penalty_policy,
                )
                .await
                {
                    error!("Cycle failed for {}: {:?}", timeslot, e);
                }
                // Keep one live cycle and at most one overdue slot per tick.
                let overdue = if let Some(cutoff) = timeslot_scheduler.expired_timeslot() {
                    match storage.pending_verification_slots().await {
                        Ok(slots) => TimeslotScheduler::next_overdue_slot(&slots, cutoff, previous_overdue),
                        Err(error) => {
                            error!("Cannot discover pending verifications: {error:#}");
                            None
                        }
                    }
                } else {
                    None
                };
                if let Some(expired) = overdue {
                    previous_overdue = Some(expired);
                    info!(
                        "Finalizing timeslot {} ({}) after its grace period",
                        epoch_to_rfc3339(expired),
                        expired
                    );
                    match finalize_timeslot(
                        &offchain_url,
                        &evm_node_url,
                        &trade_matching_address,
                        &execution_engine_private_key,
                        expired,
                        penalty_policy,
                    )
                    .await
                    {
                        Ok(true) => {},
                        Ok(false) => info!(
                            "Timeslot {} still has trades unknown to the contract; retrying",
                            expired
                        ),
                        Err(e) => error!("Finalization failed for {}: {:?}", expired, e),
                    }
                }
                info!("Sleeping for {}s...", polling_interval);
                tokio::time::sleep(std::time::Duration::from_secs(polling_interval)).await;
            }
        }
    }
}
