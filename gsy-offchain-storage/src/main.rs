use anyhow::Result;
use gsy_ethers_listener::{GsyEthersListener, GsyEventHandler, ListenerConfig};
use gsy_offchain_storage::certificates::config::PILOT;
use gsy_offchain_storage::configuration::get_configuration;
use gsy_offchain_storage::db::init_database;
use gsy_offchain_storage::evm_handler::OffchainStorageEvmHandler;
use gsy_offchain_storage::ewds_event_handler::{start_ewds_event_subscriber, EwdsEventPublisher};
use gsy_offchain_storage::ewds_handler::{start_ewds_request_handler, EwdsHandlerConfig};
use gsy_offchain_storage::http_server::start_server;
use primitives::log::setup_logging;
use std::sync::LazyLock;
use tracing::info;

#[tokio::main]
async fn main() -> Result<(), anyhow::Error> {
    dotenv::dotenv().ok();

    setup_logging("gsy-offchain-storage", "info");

    let configuration = get_configuration().expect("Failed to load configuration");
    // Validate the guarantees-of-origin pilot config now, not on the first request.
    LazyLock::force(&PILOT);
    let db_connection_string = configuration.get_connection_string();

    let db_connection_wrapper =
        init_database(db_connection_string, configuration.database_name).await?;

    let ewds_config = EwdsHandlerConfig::from_env();

    info!("Starting off-chain storage service with EVM listener");
    let db_for_listener = db_connection_wrapper.clone();
    let listener_config = ListenerConfig {
        node_url: configuration.evm_node_url.clone(),
        order_registry_address: configuration.contract_order_registry,
        trade_matching_address: configuration.contract_trade_matching,
        market_controller_address: configuration.contract_market_controller,
    };

    let mut workers = tokio::task::JoinSet::<Result<()>>::new();
    let event_publisher = if ewds_config.enabled {
        let publisher = EwdsEventPublisher::new(db_connection_wrapper.clone(), ewds_config.clone());
        let sender = publisher.clone();
        workers.spawn(async move {
            sender.run().await;
            anyhow::bail!("EWDS notification sender stopped");
        });
        Some(publisher)
    } else {
        None
    };
    let handler = OffchainStorageEvmHandler {
        db: db_for_listener,
        event_publisher,
    };
    handler.set_projection_ready(false).await?;
    workers.spawn(async move {
        let listener = GsyEthersListener::new(listener_config, handler);
        listener.run().await?;
        anyhow::bail!("EVM listener stopped");
    });

    if ewds_config.enabled {
        let db_for_ewds = db_connection_wrapper.clone();
        let request_handler_config = ewds_config.clone();
        workers.spawn(async move {
            start_ewds_request_handler(db_for_ewds, request_handler_config).await;
            anyhow::bail!("EWDS request handler stopped");
        });

        let db_for_events = db_connection_wrapper.clone();
        let event_subscriber_config = ewds_config.clone();
        workers.spawn(async move {
            start_ewds_event_subscriber(db_for_events, event_subscriber_config).await;
            anyhow::bail!("EWDS event subscriber stopped");
        });
    }

    let address = format!(
        "{}:{}",
        configuration.application_host, configuration.application_port
    );
    tokio::select! {
        result = start_server(&address, db_connection_wrapper) => result,
        Some(worker) = workers.join_next() => worker?,
    }
}
