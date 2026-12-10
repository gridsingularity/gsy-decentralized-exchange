use anyhow::{anyhow, bail, Result};
use gsy_offchain_storage::chain_follower::{
    follow_chain, follow_session, missed_blocks, CatchUp, ChainConnector, ChainSession,
    FollowSettings,
};
use std::cell::RefCell;
use std::collections::VecDeque;
use std::rc::Rc;
use std::time::Duration;
use tokio::time::timeout;

fn settings() -> FollowSettings {
    FollowSettings {
        retry_delay: Duration::from_millis(1),
        stall_timeout: Duration::from_millis(50),
        max_catch_up_blocks: 10,
    }
}

enum Step {
    Block(u32),
    Fail(&'static str),
    End,
    Silence,
}

/// Plays a script of announcements and records what it is asked to apply.
#[derive(Default)]
struct FakeSession {
    steps: VecDeque<Step>,
    log: Rc<RefCell<Vec<String>>>,
    unavailable_blocks: Vec<u32>,
    broken: bool,
}

impl FakeSession {
    fn new(steps: Vec<Step>) -> Self {
        Self {
            steps: steps.into(),
            ..Self::default()
        }
    }

    fn log(&self) -> Vec<String> {
        self.log.borrow().clone()
    }
}

impl ChainSession for FakeSession {
    type Block = u32;

    async fn next_block(&mut self) -> Result<Option<u32>> {
        match self.steps.pop_front() {
            Some(Step::Block(number)) => Ok(Some(number)),
            Some(Step::Fail(cause)) => Err(anyhow!(cause)),
            Some(Step::End) => Ok(None),
            Some(Step::Silence) | None => std::future::pending().await,
        }
    }

    fn block_number(&self, block: &u32) -> u32 {
        *block
    }

    async fn apply_block(&mut self, block: &u32) -> Result<()> {
        if self.broken {
            bail!("connection closed");
        }
        self.log.borrow_mut().push(format!("live {}", block));
        Ok(())
    }

    async fn apply_block_number(&mut self, number: u32) -> Result<()> {
        if self.broken || self.unavailable_blocks.contains(&number) {
            bail!("block {} unavailable", number);
        }
        self.log.borrow_mut().push(format!("missed {}", number));
        Ok(())
    }
}

#[test]
fn nothing_is_missed_before_the_first_block_or_without_a_gap() {
    assert_eq!(missed_blocks(None, 500, 10), CatchUp { skipped: 0, blocks: 500..500 });
    assert_eq!(missed_blocks(Some(499), 500, 10), CatchUp { skipped: 0, blocks: 500..500 });
}

#[test]
fn a_block_at_or_below_the_last_applied_one_misses_nothing() {
    assert!(missed_blocks(Some(500), 500, 10).blocks.is_empty());
    assert!(missed_blocks(Some(500), 498, 10).blocks.is_empty());
    assert!(missed_blocks(Some(u32::MAX), u32::MAX, 10).blocks.is_empty());
}

#[test]
fn a_gap_is_caught_up_on_in_full_when_within_the_limit() {
    assert_eq!(missed_blocks(Some(100), 104, 10), CatchUp { skipped: 0, blocks: 101..104 });
    assert_eq!(missed_blocks(Some(100), 111, 10), CatchUp { skipped: 0, blocks: 101..111 });
}

#[test]
fn a_gap_beyond_the_limit_keeps_the_most_recent_blocks() {
    assert_eq!(missed_blocks(Some(100), 112, 10), CatchUp { skipped: 1, blocks: 102..112 });
    assert_eq!(missed_blocks(Some(100), 1000, 10), CatchUp { skipped: 889, blocks: 990..1000 });
    assert_eq!(missed_blocks(Some(0), 5, 0), CatchUp { skipped: 4, blocks: 5..5 });
}

#[tokio::test]
async fn blocks_are_applied_in_order_until_the_subscription_fails() {
    let mut session =
        FakeSession::new(vec![Step::Block(7), Step::Block(8), Step::Fail("connection reset")]);
    let mut last_applied = None;

    let error = follow_session(&mut session, &settings(), &mut last_applied).await;

    assert_eq!(error.to_string(), "connection reset");
    assert_eq!(session.log(), ["live 7", "live 8"]);
    assert_eq!(last_applied, Some(8));
}

#[tokio::test]
async fn an_ended_subscription_stops_the_session() {
    let mut session = FakeSession::new(vec![Step::Block(7), Step::End]);
    let mut last_applied = None;

    let error = follow_session(&mut session, &settings(), &mut last_applied).await;

    assert!(error.to_string().contains("subscription ended"));
    assert_eq!(last_applied, Some(7));
}

#[tokio::test]
async fn a_silent_subscription_stops_the_session() {
    let mut session = FakeSession::new(vec![Step::Block(7), Step::Silence]);
    let mut last_applied = None;

    let error = follow_session(&mut session, &settings(), &mut last_applied).await;

    assert!(error.to_string().contains("no block announced"));
    assert_eq!(last_applied, Some(7));
}

#[tokio::test]
async fn missed_blocks_are_applied_before_the_announced_one() {
    let mut session = FakeSession::new(vec![Step::Block(24), Step::Block(25), Step::End]);
    let mut last_applied = Some(20);

    follow_session(&mut session, &settings(), &mut last_applied).await;

    assert_eq!(session.log(), ["missed 21", "missed 22", "missed 23", "live 24", "live 25"]);
    assert_eq!(last_applied, Some(25));
}

#[tokio::test]
async fn blocks_older_than_the_limit_are_not_replayed() {
    let mut session = FakeSession::new(vec![Step::Block(50), Step::End]);
    let mut last_applied = Some(20);

    follow_session(&mut session, &settings(), &mut last_applied).await;

    let log = session.log();
    assert_eq!(log.first().unwrap(), "missed 40");
    assert_eq!(log.len(), 11);
    assert_eq!(log.last().unwrap(), "live 50");
}

#[tokio::test]
async fn a_block_of_a_competing_fork_does_not_move_the_position_back() {
    let mut session =
        FakeSession::new(vec![Step::Block(8), Step::Block(8), Step::Block(7), Step::Block(9), Step::End]);
    let mut last_applied = None;

    follow_session(&mut session, &settings(), &mut last_applied).await;

    assert_eq!(session.log(), ["live 8", "live 8", "live 7", "live 9"]);
    assert_eq!(last_applied, Some(9));
}

#[tokio::test]
async fn a_missed_block_that_cannot_be_applied_does_not_hold_up_the_others() {
    let mut session = FakeSession::new(vec![Step::Block(24), Step::End]);
    session.unavailable_blocks = vec![22];
    let mut last_applied = Some(20);

    follow_session(&mut session, &settings(), &mut last_applied).await;

    assert_eq!(session.log(), ["missed 21", "missed 23", "live 24"]);
    assert_eq!(last_applied, Some(24));
}

#[tokio::test]
async fn a_catch_up_cut_short_by_a_lost_connection_is_repeated_on_the_next_session() {
    let mut broken = FakeSession::new(vec![Step::Block(24)]);
    broken.broken = true;
    let mut last_applied = Some(20);

    let error = follow_session(&mut broken, &settings(), &mut last_applied).await;

    assert_eq!(error.to_string(), "connection closed");
    assert_eq!(last_applied, Some(20));

    let mut session = FakeSession::new(vec![Step::Block(25), Step::End]);
    follow_session(&mut session, &settings(), &mut last_applied).await;

    assert_eq!(session.log(), ["missed 21", "missed 22", "missed 23", "missed 24", "live 25"]);
}

enum Connection {
    Refused,
    Hangs,
    Session(Vec<Step>),
}

/// Hands out the scripted connections in turn, then hangs.
struct FakeConnector {
    connections: RefCell<VecDeque<Connection>>,
    attempts: Rc<RefCell<u32>>,
    log: Rc<RefCell<Vec<String>>>,
}

impl FakeConnector {
    fn new(connections: Vec<Connection>) -> Self {
        Self {
            connections: RefCell::new(connections.into()),
            attempts: Rc::default(),
            log: Rc::default(),
        }
    }
}

impl ChainConnector for FakeConnector {
    type Session = FakeSession;

    async fn connect(&self) -> Result<FakeSession> {
        *self.attempts.borrow_mut() += 1;
        let next = self.connections.borrow_mut().pop_front();
        match next {
            Some(Connection::Refused) => bail!("node unreachable"),
            Some(Connection::Session(steps)) => {
                self.log.borrow_mut().push("connected".to_string());
                Ok(FakeSession {
                    log: self.log.clone(),
                    ..FakeSession::new(steps)
                })
            }
            Some(Connection::Hangs) | None => std::future::pending().await,
        }
    }
}

/// `follow_chain` never returns, so it is run until the script is used up and then dropped.
async fn run_until_idle(connector: FakeConnector) {
    let _ = timeout(Duration::from_millis(40), follow_chain(connector, settings())).await;
}

#[tokio::test]
async fn the_listener_keeps_trying_while_the_node_is_unreachable() {
    let connector = FakeConnector::new(vec![
        Connection::Refused,
        Connection::Refused,
        Connection::Session(vec![Step::Block(3)]),
    ]);
    let (attempts, log) = (connector.attempts.clone(), connector.log.clone());

    run_until_idle(connector).await;

    assert_eq!(*attempts.borrow(), 3);
    assert_eq!(*log.borrow(), ["connected", "live 3"]);
}

#[tokio::test]
async fn a_lost_connection_is_replaced_and_the_gap_is_caught_up_on() {
    let connector = FakeConnector::new(vec![
        Connection::Session(vec![Step::Block(10), Step::Block(11), Step::Fail("connection reset")]),
        Connection::Refused,
        Connection::Session(vec![Step::Block(14), Step::End]),
        Connection::Session(vec![Step::Block(15)]),
    ]);
    let log = connector.log.clone();

    run_until_idle(connector).await;

    assert_eq!(
        *log.borrow(),
        [
            "connected", "live 10", "live 11",
            "connected", "missed 12", "missed 13", "live 14",
            "connected", "live 15",
        ]
    );
}

#[tokio::test]
async fn a_connection_attempt_that_hangs_is_abandoned() {
    let connector = FakeConnector::new(vec![
        Connection::Hangs,
        Connection::Session(vec![Step::Block(3)]),
    ]);
    let log = connector.log.clone();

    let _ = timeout(Duration::from_millis(150), follow_chain(connector, settings())).await;

    assert_eq!(*log.borrow(), ["connected", "live 3"]);
}
