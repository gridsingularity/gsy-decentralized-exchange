use anyhow::{anyhow, bail, Context, Result};
use gsy_market_orchestrator::reconnect::{is_connection_error, ChainConnector, ReconnectingChain};
use std::cell::Cell;
use std::io;
use std::rc::Rc;
use subxt::{
	error::RpcError,
	ext::subxt_rpcs::{self, UserError},
};

fn closed() -> subxt_rpcs::Error {
	subxt_rpcs::Error::Client(Box::new(io::Error::new(
		io::ErrorKind::ConnectionReset,
		"The background task closed connection closed; restart required",
	)))
}

fn rejected_by_node() -> subxt_rpcs::Error {
	subxt_rpcs::Error::User(UserError {
		code: 1010,
		message: "Invalid Transaction".to_string(),
		data: None,
	})
}

#[test]
fn a_closed_connection_is_a_connection_error() {
	let through_subxt: subxt::Error = RpcError::ClientError(closed()).into();
	assert!(is_connection_error(&through_subxt.into()));
	assert!(is_connection_error(&closed().into()));
	assert!(is_connection_error(
		&subxt_rpcs::Error::DisconnectedWillReconnect("reset".to_string()).into()
	));
	assert!(is_connection_error(&subxt::Error::from(RpcError::SubscriptionDropped).into()));
	assert!(is_connection_error(
		&subxt::Error::Io(io::Error::from(io::ErrorKind::BrokenPipe)).into()
	));
}

#[test]
fn a_connection_error_is_recognised_under_added_context() {
	let error = Err::<(), _>(closed()).context("reading the market status").unwrap_err();
	assert!(is_connection_error(&error));
}

#[test]
fn an_answer_from_the_node_is_not_a_connection_error() {
	let through_subxt: subxt::Error = RpcError::ClientError(rejected_by_node()).into();
	assert!(!is_connection_error(&through_subxt.into()));
	assert!(!is_connection_error(&rejected_by_node().into()));
	assert!(!is_connection_error(&subxt::Error::from(RpcError::LimitReached).into()));
	assert!(!is_connection_error(&anyhow!("status update for market 0x01 invalid (nonce 7)")));
}

/// Hands out numbered connections and can be told to refuse.
#[derive(Clone, Default)]
struct FakeConnector {
	connections: Rc<Cell<u32>>,
	refuse: Rc<Cell<bool>>,
}

impl ChainConnector for FakeConnector {
	type Chain = u32;

	async fn connect(&self) -> Result<u32> {
		if self.refuse.get() {
			bail!("node unreachable");
		}
		self.connections.set(self.connections.get() + 1);
		Ok(self.connections.get())
	}
}

#[tokio::test]
async fn the_connection_is_opened_on_first_use_and_kept() {
	let connector = FakeConnector::default();
	let mut chain = ReconnectingChain::new(connector.clone());
	assert_eq!(connector.connections.get(), 0);

	assert_eq!(chain.run(async |connection| Ok(*connection)).await.unwrap(), 1);
	assert_eq!(chain.run(async |connection| Ok(*connection)).await.unwrap(), 1);
	assert_eq!(connector.connections.get(), 1);
}

/// The fault seen on 2026-12-10: the first connection is dead, every call on it fails.
#[tokio::test]
async fn a_lost_connection_is_replaced_and_the_operation_repeated() {
	let connector = FakeConnector::default();
	let mut chain = ReconnectingChain::new(connector.clone());
	let calls = Cell::new(0);

	let served_by = chain
		.run(async |connection| {
			calls.set(calls.get() + 1);
			if *connection == 1 {
				return Err(closed().into());
			}
			Ok(*connection)
		})
		.await
		.unwrap();

	assert_eq!(served_by, 2);
	assert_eq!(calls.get(), 2);
	assert_eq!(connector.connections.get(), 2);
}

#[tokio::test]
async fn an_answer_from_the_node_does_not_replace_the_connection() {
	let connector = FakeConnector::default();
	let mut chain = ReconnectingChain::new(connector.clone());
	let calls = Cell::new(0);

	let result: Result<()> = chain
		.run(async |_| {
			calls.set(calls.get() + 1);
			Err(rejected_by_node().into())
		})
		.await;

	assert!(result.is_err());
	assert_eq!(calls.get(), 1);
	assert_eq!(connector.connections.get(), 1);
}

#[tokio::test]
async fn a_failed_reconnect_is_tried_again_on_the_next_run() {
	let connector = FakeConnector::default();
	let mut chain = ReconnectingChain::new(connector.clone());
	chain.run(async |_| Ok(())).await.unwrap();

	connector.refuse.set(true);
	let while_down: Result<()> = chain.run(async |_| Err(closed().into())).await;
	assert!(while_down.is_err());

	connector.refuse.set(false);
	assert_eq!(chain.run(async |connection| Ok(*connection)).await.unwrap(), 2);
}

#[tokio::test]
async fn the_operation_runs_at_most_twice_and_the_dead_connection_is_not_kept() {
	let connector = FakeConnector::default();
	let mut chain = ReconnectingChain::new(connector.clone());
	let calls = Cell::new(0);

	let result: Result<()> = chain
		.run(async |_| {
			calls.set(calls.get() + 1);
			Err(closed().into())
		})
		.await;

	assert!(result.is_err());
	assert_eq!(calls.get(), 2);
	assert_eq!(connector.connections.get(), 2);
	assert_eq!(chain.run(async |connection| Ok(*connection)).await.unwrap(), 3);
}
