use anyhow::{Result, anyhow, bail};
use gsy_community_client::node_connector::orders::{
    MarketPlan, OrderCall, OrderChain, closes_too_soon, create_inter_community_order, slot_calls,
    submit_slot,
};
use gsy_community_client::node_connector::signer::trader_keypair;
use std::cell::RefCell;
use subxt::utils::H256;

fn plan(label: &str, removals: usize, orders: usize) -> MarketPlan {
    let signer = trader_keypair("//Alice").unwrap();
    MarketPlan {
        label: label.to_string(),
        removals: (0..removals).map(|i| H256::repeat_byte(i as u8 + 1)).collect(),
        orders: (0..orders)
            .map(|i| {
                create_inter_community_order(
                    1.0 + i as f64,
                    H256::repeat_byte(7),
                    H256::repeat_byte(9),
                    1_796_900_400,
                    0.1,
                    &signer,
                )
                .unwrap()
            })
            .collect(),
    }
}

fn kind(call: &OrderCall) -> &'static str {
    match call {
        OrderCall::Remove(_) => "remove",
        OrderCall::Insert(_) => "insert",
    }
}

/// Records what it is asked to send. `refuse_nonce` makes the node refuse that submission,
/// `fail_in_block` makes that transaction fail once included.
#[derive(Default)]
struct FakeChain {
    next_nonce: Option<u64>,
    refuse_nonce: Option<u64>,
    fail_in_block: Option<u64>,
    submitted: RefCell<Vec<(&'static str, u64)>>,
}

impl OrderChain for FakeChain {
    type Pending = u64;

    async fn next_nonce(&self) -> Result<u64> {
        self.next_nonce.ok_or_else(|| anyhow!("connection closed"))
    }

    async fn submit(&self, call: OrderCall, nonce: u64) -> Result<u64> {
        if self.refuse_nonce == Some(nonce) {
            bail!("Invalid Transaction (1010)");
        }
        self.submitted.borrow_mut().push((kind(&call), nonce));
        Ok(nonce)
    }

    async fn included(&self, nonce: u64) -> Result<()> {
        if self.fail_in_block == Some(nonce) {
            bail!("OrderbookWorker::MarketIsClosed");
        }
        Ok(())
    }
}

fn outcome_of(results: &[(String, Result<()>)]) -> Vec<(&str, bool)> {
    results.iter().map(|(label, result)| (label.as_str(), result.is_ok())).collect()
}

#[test]
fn a_markets_removal_comes_before_its_replacement() {
    let calls = slot_calls(vec![plan("A", 2, 3), plan("B", 1, 1)]);

    let order: Vec<(&str, &str)> =
        calls.iter().map(|(label, call)| (label.as_str(), kind(call))).collect();
    assert_eq!(order, vec![("A", "remove"), ("A", "insert"), ("B", "remove"), ("B", "insert")]);
    assert!(matches!(&calls[0].1, OrderCall::Remove(hashes) if hashes.len() == 2));
    assert!(matches!(&calls[1].1, OrderCall::Insert(orders) if orders.len() == 3));
}

#[test]
fn a_market_with_nothing_to_remove_or_insert_gets_no_such_call() {
    let calls = slot_calls(vec![plan("first publication", 0, 2), plan("filled", 1, 0), plan("idle", 0, 0)]);

    let order: Vec<(&str, &str)> =
        calls.iter().map(|(label, call)| (label.as_str(), kind(call))).collect();
    assert_eq!(order, vec![("first publication", "insert"), ("filled", "remove")]);
}

#[tokio::test]
async fn a_slot_is_sent_with_consecutive_nonces_in_order() {
    let chain = FakeChain { next_nonce: Some(40), ..Default::default() };

    let outcome = submit_slot(&chain, slot_calls(vec![plan("A", 1, 1), plan("B", 1, 1)])).await;

    assert_eq!(
        *chain.submitted.borrow(),
        vec![("remove", 40), ("insert", 41), ("remove", 42), ("insert", 43)]
    );
    assert_eq!(outcome_of(&outcome.results), vec![("A", true), ("A", true), ("B", true), ("B", true)]);
    assert!(!outcome.send_failed);
}

#[tokio::test]
async fn a_failure_in_the_block_is_reported_for_its_market_only() {
    let chain = FakeChain { next_nonce: Some(40), fail_in_block: Some(41), ..Default::default() };

    let outcome = submit_slot(&chain, slot_calls(vec![plan("closed", 1, 1), plan("open", 1, 1)])).await;

    assert_eq!(chain.submitted.borrow().len(), 4);
    assert_eq!(
        outcome_of(&outcome.results),
        vec![("closed", true), ("closed", false), ("open", true), ("open", true)]
    );
    assert!(!outcome.send_failed);
}

/// The transactions after a refused one would carry nonces the account never reaches.
#[tokio::test]
async fn a_refused_transaction_ends_the_slot() {
    let chain = FakeChain { next_nonce: Some(40), refuse_nonce: Some(41), ..Default::default() };

    let outcome = submit_slot(&chain, slot_calls(vec![plan("A", 1, 1), plan("B", 1, 1)])).await;

    assert_eq!(*chain.submitted.borrow(), vec![("remove", 40)]);
    assert_eq!(
        outcome_of(&outcome.results),
        vec![("A", true), ("A", false), ("B", false), ("B", false)]
    );
    assert!(outcome.send_failed);
}

#[tokio::test]
async fn nothing_is_sent_when_the_nonce_cannot_be_read() {
    let chain = FakeChain::default();

    let outcome = submit_slot(&chain, slot_calls(vec![plan("A", 1, 1)])).await;

    assert!(chain.submitted.borrow().is_empty());
    assert_eq!(outcome_of(&outcome.results), vec![("A", false), ("A", false)]);
    assert!(outcome.send_failed);
}

#[tokio::test]
async fn an_empty_slot_does_not_touch_the_chain() {
    let chain = FakeChain::default();

    let outcome = submit_slot(&chain, slot_calls(vec![plan("idle", 0, 0)])).await;

    assert!(outcome.results.is_empty());
    assert!(!outcome.send_failed);
}

#[test]
fn a_market_is_skipped_once_it_closes_within_the_cutoff() {
    let close_time = 1_796_896_800;

    assert!(!closes_too_soon(close_time - 16, close_time, 15));
    assert!(closes_too_soon(close_time - 15, close_time, 15));
    assert!(closes_too_soon(close_time - 1, close_time, 15));
    assert!(closes_too_soon(close_time + 60, close_time, 15));
}
