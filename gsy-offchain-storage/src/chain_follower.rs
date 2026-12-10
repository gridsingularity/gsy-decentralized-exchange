use anyhow::{anyhow, Result};
use std::ops::Range;
use std::time::Duration;
use tokio::time::{sleep, timeout};
use tracing::{info, warn};

/// One connection to the node with a subscription to its new blocks.
#[allow(async_fn_in_trait)]
pub trait ChainSession {
    type Block;

    /// The next block the node announces, or `None` when the subscription has ended.
    async fn next_block(&mut self) -> Result<Option<Self::Block>>;

    fn block_number(&self, block: &Self::Block) -> u32;

    async fn apply_block(&mut self, block: &Self::Block) -> Result<()>;

    /// Applies the block with this number on the node's best chain.
    async fn apply_block_number(&mut self, number: u32) -> Result<()>;
}

#[allow(async_fn_in_trait)]
pub trait ChainConnector {
    type Session: ChainSession;

    async fn connect(&self) -> Result<Self::Session>;
}

#[derive(Clone, Debug)]
pub struct FollowSettings {
    pub retry_delay: Duration,
    /// A connection that announces no block for this long is treated as lost. A connection
    /// whose peer vanished without closing it never reports an error by itself.
    pub stall_timeout: Duration,
    pub max_catch_up_blocks: u32,
}

#[derive(Debug, PartialEq, Eq)]
pub struct CatchUp {
    /// Missed blocks that are too old to be replayed.
    pub skipped: u32,
    pub blocks: Range<u32>,
}

/// The blocks between the last applied one and the one just announced, limited to the
/// `max_catch_up_blocks` most recent.
pub fn missed_blocks(
    last_applied: Option<u32>,
    announced: u32,
    max_catch_up_blocks: u32,
) -> CatchUp {
    let first_missed = match last_applied {
        Some(last) if last.saturating_add(1) < announced => last + 1,
        _ => {
            return CatchUp {
                skipped: 0,
                blocks: announced..announced,
            }
        }
    };
    let first = first_missed.max(announced.saturating_sub(max_catch_up_blocks));
    CatchUp {
        skipped: first - first_missed,
        blocks: first..announced,
    }
}

/// Applies the blocks of `session` until it fails or ends, and returns why it stopped.
/// `last_applied` carries the position from one session to the next.
pub async fn follow_session<S: ChainSession>(
    session: &mut S,
    settings: &FollowSettings,
    last_applied: &mut Option<u32>,
) -> anyhow::Error {
    loop {
        let block = match timeout(settings.stall_timeout, session.next_block()).await {
            Err(_) => return anyhow!("no block announced for {:?}", settings.stall_timeout),
            Ok(Err(error)) => return error,
            Ok(Ok(None)) => return anyhow!("the block subscription ended"),
            Ok(Ok(Some(block))) => block,
        };
        let number = session.block_number(&block);

        let catch_up = missed_blocks(*last_applied, number, settings.max_catch_up_blocks);
        if catch_up.skipped > 0 {
            warn!(
                "Chain event listener skips {} missed block(s) before block {}: too old to replay.",
                catch_up.skipped, catch_up.blocks.start
            );
        }
        if !catch_up.blocks.is_empty() {
            info!(
                "Chain event listener catches up on {} missed block(s): {} to {}.",
                catch_up.blocks.len(),
                catch_up.blocks.start,
                catch_up.blocks.end - 1
            );
        }
        // A missed block that cannot be applied must not hold up the live ones. If the cause
        // is a lost connection, applying the announced block fails as well, `last_applied`
        // stays where it is and the same blocks are caught up on after reconnecting.
        for missed in catch_up.blocks {
            if let Err(error) = session.apply_block_number(missed).await {
                warn!(
                    "Chain event listener could not apply missed block {}: {:#}",
                    missed, error
                );
            }
        }

        if let Err(error) = session.apply_block(&block).await {
            return error;
        }
        *last_applied = Some(last_applied.map_or(number, |last| last.max(number)));
    }
}

/// Follows the chain forever, opening a new connection whenever the current one is lost.
pub async fn follow_chain<C: ChainConnector>(connector: C, settings: FollowSettings) -> ! {
    let mut last_applied = None;
    loop {
        match timeout(settings.stall_timeout, connector.connect()).await {
            Ok(Ok(mut session)) => {
                info!("Chain event listener connected to the node.");
                let error = follow_session(&mut session, &settings, &mut last_applied).await;
                warn!(
                    "Chain event listener lost the node ({:#}); reconnecting in {:?}.",
                    error, settings.retry_delay
                );
            }
            Ok(Err(error)) => warn!(
                "Chain event listener could not connect to the node ({:#}); retrying in {:?}.",
                error, settings.retry_delay
            ),
            Err(_) => warn!(
                "Chain event listener could not connect to the node within {:?}; retrying in {:?}.",
                settings.stall_timeout, settings.retry_delay
            ),
        }
        sleep(settings.retry_delay).await;
    }
}
