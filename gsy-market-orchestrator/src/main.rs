use anyhow::Result;
use gsy_market_orchestrator::{
	chain_connector::NodeConnector, config, orchestrator, reconnect::ReconnectingChain,
	storage_connector::OffchainStorageConnector,
};
use tracing::info;

#[tokio::main]
async fn main() -> Result<()> {
	tracing_subscriber::fmt()
		.with_env_filter(tracing_subscriber::EnvFilter::from_default_env())
		.init();

	info!("Starting GSY Market Orchestrator...");
	let config = config::get_config()?;
	let chain = ReconnectingChain::new(NodeConnector::new(config.clone()));
	let storage = OffchainStorageConnector::new(&config);

	orchestrator::run(config, chain, storage).await
}
