use anyhow::{Context, Result};
use subxt::{error::RpcError, ext::subxt_rpcs};
use tracing::{info, warn};

/// Whether `error` means the connection to the node is gone, as opposed to the node having
/// answered with a refusal (a rejected transaction, a failed call). Only the former is cured
/// by connecting again.
pub fn is_connection_error(error: &anyhow::Error) -> bool {
	error.chain().any(|cause| {
		if let Some(rpc) = cause.downcast_ref::<subxt_rpcs::Error>() {
			return is_transport_error(rpc);
		}
		match cause.downcast_ref::<subxt::Error>() {
			Some(subxt::Error::Rpc(RpcError::ClientError(rpc))) => is_transport_error(rpc),
			Some(subxt::Error::Rpc(RpcError::SubscriptionDropped)) | Some(subxt::Error::Io(_)) => true,
			_ => false,
		}
	})
}

fn is_transport_error(error: &subxt_rpcs::Error) -> bool {
	matches!(error, subxt_rpcs::Error::Client(_) | subxt_rpcs::Error::DisconnectedWillReconnect(_))
}

/// Opens a connection to the node.
#[allow(async_fn_in_trait)]
pub trait ChainConnector {
	type Chain;

	async fn connect(&self) -> Result<Self::Chain>;
}

/// A chain connection that is opened on first use and replaced when it is lost. A subxt
/// client whose connection has closed fails every later call, so without this the process
/// would need a restart.
pub struct ReconnectingChain<C: ChainConnector> {
	connector: C,
	chain: Option<C::Chain>,
}

impl<C: ChainConnector> ReconnectingChain<C> {
	pub fn new(connector: C) -> Self {
		Self { connector, chain: None }
	}

	/// Runs `operation` on the connection. If it fails because the connection is lost, the
	/// connection is replaced and `operation` runs once more, so it must be safe to repeat.
	pub async fn run<T>(&mut self, operation: impl AsyncFn(&C::Chain) -> Result<T>) -> Result<T> {
		let first = operation(self.connected().await?).await;
		match first {
			Err(error) if is_connection_error(&error) => {
				warn!("Connection to the node lost ({:#}); reconnecting.", error);
				self.chain = None;
				let result = operation(self.connected().await?).await;
				if matches!(&result, Err(error) if is_connection_error(error)) {
					self.chain = None;
				}
				result
			},
			result => result,
		}
	}

	async fn connected(&mut self) -> Result<&C::Chain> {
		if self.chain.is_none() {
			let chain = self.connector.connect().await.context("connecting to the node failed")?;
			info!("Connected to the node.");
			self.chain = Some(chain);
		}
		Ok(self.chain.as_ref().expect("set above"))
	}
}
