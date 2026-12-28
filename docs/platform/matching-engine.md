# GSY DEX Matching Engine

## Role in the System

`gsy-matching-engine` performs off-chain market matching and submits match batches
to `TradeMatching`.

## Trigger Model

The matching algorithm of a market's record (see
[Matching Algorithms](#matching-algorithms)) decides both how and when the
market is matched.

### Pay-as-bid

The engine polls the block number every second and matches the open
pay-as-bid markets on block buckets: every `4` blocks by default, or every
`MATCHING_ENGINE_BLOCK_INTERVAL` blocks. A new bucket reads the open orders at
once, so a market whose first orders arrived just before it is matched in
that bucket.

### Pay-as-clear

Each pay-as-clear market is cleared a fixed number of times while it is open,
at times derived from the opening and closing time of that market:

- `PAY_AS_CLEAR_CLEARINGS_PER_MARKET` (default `1`): the open window is
  divided into this many equal parts and the market is cleared at the end of
  each part.
- `PAY_AS_CLEAR_FINAL_CLEARING_LEAD_SECONDS` (default `20`): the last clearing
  takes place this long before the closing time, so that its matches are
  recorded while the market still accepts them. `TradeMatching` rejects
  orders of a closed market.

With the defaults a market is cleared once, 20 seconds before it closes, so it
has one clearing result and one clearing price. Orders placed in the last 20
seconds are not cleared.

| Market window | Clearings per market | Clearing times after opening |
|---|---|---|
| 15 min | 1 | 14:40 |
| 15 min | 3 | 5:00, 10:00, 14:40 |
| 120 min | 1 | 119:40 |
| 120 min | 3 | 40:00, 80:00, 119:40 |

No clearing takes place inside the lead time: with so many clearings that
several would fall there, they are merged into the one at the lead time. A
market that is open for no longer than the lead time is not cleared.

The schedule is enforced by the engine. The contracts do not limit how many
times a market is cleared.

### Market Discovery

Both triggers run in one loop. The engine checks the block number and the
wall clock every second, and reads the open orders every `5s` and at every new
block bucket to find the markets they belong to. The record of each market,
with its window and matching algorithm, comes from off-chain storage. The
matches of all markets that are due at the same time go into one
`submitMatches` transaction. Consequently:

- A market without open orders is not matched and produces no clearing result.
- The first orders of a pay-as-clear market are noticed up to `5s` after they
  are stored, so a clearing of a market that had no orders before can run up
  to `5s` late.
- If a market lookup fails, the engine retries at the next discovery. A missed
  pay-as-clear clearing is still due if the market is open when the lookup
  succeeds; a pay-as-bid market is matched from the next bucket on.
- A market stays tracked while it has open orders, also after it closed, so
  its record is read only once. A closed market is never matched.
- A matching run whose orders cannot be read is retried every second; a
  pay-as-clear clearing until the market closes. A run whose `submitMatches`
  transaction fails is not repeated.
- Clearing times and block buckets that pass while the engine is down are not
  made up for. If the block number cannot be read, the engine connects to the
  node again and tracks the markets anew.

## Matching Pipeline

1. Fetch open orders from off-chain storage API (`/orders`).
2. Convert DB schema into canonical matching primitives.
3. Keep the orders of the markets that are due for clearing.
4. Partition orders by `(market_id, time_slot)`.
5. Group the partitions by the matching algorithm of their market record.
6. Run each group's algorithm independently for each partition, with
   preference phase first.
7. Build one `submitMatches` payload for all due markets and submit it with
   the matching engine signer.
8. The off-chain-storage listener creates `Matched` trades from confirmed
   `TradeMatched` events. The matching engine does not write trade records or
   publish trade-status notifications before confirmation.

Known non-Submitted orders are ignored before full conversion. A malformed
Submitted order (or an unknown status) excludes its entire market/time-slot
book, including otherwise valid orders; an unreadable slot excludes the whole
market. No matches or clearing results are emitted for excluded books, while
other books can proceed. An unidentifiable market or failed storage response
aborts the cycle. This isolation applies to orders decoded
from the response, not to unreadable MongoDB records or response envelopes.

A failed or dropped transaction creates no trade record. `Settled` is reserved
for the time the trade has been processed in the Settlement market, not the
on-chain match confirmation. This transition is not yet implemented.

## Matching Algorithms

The `matchingAlgorithm` of each market record selects the market's
standard-market algorithm, so one engine instance matches markets of different
algorithms side by side. The [market orchestrator](market-orchestrator.md)
creates Spot markets with `pay_as_clear`, and Flex and Settlement markets with
`pay_as_bid`. The engine reads the record from off-chain storage, which
indexes it from `NewMarketCreated`. `TradeMatching` reads the same algorithm
from `MarketController` and reverts a batch of a pay-as-clear market whose
standard matches do not share one price (`NonUniformClearingPrice`).
Markets with `amm` are not matched, because the engine does not implement it;
their orders stay open.

- `pay_as_bid` (default): each accepted standard match is priced at the bid rate.
- `pay_as_clear`: the engine processes offers from lowest to highest price,
  filling each against the highest eligible bids from other owners. A skipped
  bid can fill a later offer if all accepted trades still share a feasible price.
  Only actual fills determine the clearing volume and marginal prices.
  Accepted standard matches share a price selected by
  `PAY_AS_CLEAR_PRICING` (`max_offer`, `min_bid`, or `midpoint`, default
  `max_offer`). Supply exhaustion with price-eligible demand remaining uses the
  minimum accepted bid; demand exhaustion with price-eligible supply remaining
  uses the maximum accepted offer. Simultaneous exhaustion or no price-eligible
  remainder uses the minimum accepted bid. Price crossings use the configured
  policy. Equal rates count as price-eligible. Orders beyond the clearing volume
  remain open.

The preference phase runs before either standard-market
algorithm. Preference matches use pay-as-bid at the buyer's effective rate; the
uniform clearing price applies to the remaining merit-order book.
The pay-as-clear E2E feature covers both the standalone merit-order auction
and a combined clearing cycle containing a preferred bilateral trade plus
standard bids and offers.

Both algorithms operate on one market and delivery slot at a time. Orders from
different markets or slots cannot match each other, and each pay-as-clear
partition calculates its own clearing volume and price.

## Preference Matching Behavior

The matching algorithm executes:

1. **Preference phase**: eligible partner and source preferences are matched first.
2. **Standard phase**: remaining bids/offers run through the configured
   `pay_as_bid` or `pay_as_clear` algorithm.

Self-trades (equal `created_by`) are rejected in both phases and on-chain.
Both sides may list preferred owners. If both lists are populated, each must include the
other order's owner. A bid may also list preferred sources: the offer's single source must
match one entry exactly (GREEN does not imply PV). Offer source preferences are metadata.
At least one applicable list must be populated, and all populated criteria must agree.
List order is not a ranking. A preferred rate alone does not qualify a pair.

For each side, the effective rate is its non-zero `preferred_energy_rate`, or
its normal `energy_rate` when the preferred rate is absent (zero on-chain).
A preferred match requires the offer's effective rate to be no higher than
the bid's effective rate and is priced at the bid's effective rate (pay-as-bid),
even when the standard phase uses pay-as-clear. Preferred rates supersede the
normal price limits and may lie outside them.

For example, a preferred bid of 15 and offer of 12 are matched at 15. If the bid's
effective rate is below the offer's, no preferred match is possible.
The orders remain eligible for standard matching at their normal rates,
as do orders whose preferred partners are missing or incompatible. A preference
is not an exclusive trading restriction. Within a market and delivery slot,
the oldest eligible counterparty fills first, using the original on-chain
placement (block number and log index), not the publisher's creation time.
Partial fills keep that priority; a newly submitted order starts at the back.
This requires placement logs indexed with FIFO support. Orders indexed before
that point have no recorded log position; do not carry an open book across
the cutover without rebuilding those positions from chain history.

Each result records `MatchType::Preferred` or `MatchType::Standard`. Residuals
inherit the original metadata and receive new IDs. Subsequent fills consume
those exact IDs, including across the preference/standard boundary. Submitting
the matches atomically registers residuals on-chain, so they can trade in the
same batch or a later cycle. The listener processes placement and match events
in chain order to preserve their indexed lifecycle.

## Contract Interaction

Orders and preferences are compared using exact off-chain owner IDs. The engine
derives keyed actor hashes locally only when building contract arguments, including
preferred partners. It makes no ID-mapping requests. Known-incomplete storage
projections return an error, so the cycle does not match a partial book.

Before submission, engine checks `hasRole(OPERATOR_ROLE, signer)` on the `TradeMatching` contract.
`submitMatches` transaction success is validated via receipt status.
The contract validates the submitted match type, counterparties and price;
it does not prove that the operator processed the preference phase first or
selected the best available counterpart. See
[matching invariants](smart-contracts.md#matching-invariants).

## Key Config

- CLI: `web3 <offchain_storage_host> <offchain_storage_port> <node_host> <node_port>`
- Env:
  - `OFFCHAIN_STORAGE_URL` (otherwise the CLI storage host/port)
  - `OFFCHAIN_STORAGE_TRANSPORT` (`http` or `ewds`)
  - `TRADE_MATCHING_ADDRESS`
  - `ACTOR_ID_HASH_KEY` (shared actor pseudonym key, required at startup)
  - `MATCHING_ENGINE_PRIVATE_KEY`
  - `PAY_AS_CLEAR_PRICING` (`max_offer` by default; `min_bid` and `midpoint`
    supported; used by every pay-as-clear market)
  - `MATCHING_ENGINE_BLOCK_INTERVAL` (optional; pay-as-bid markets, defaults
    to `4`)
  - `PAY_AS_CLEAR_CLEARINGS_PER_MARKET` (optional; pay-as-clear markets,
    defaults to `1`, must be greater than `0`)
  - `PAY_AS_CLEAR_FINAL_CLEARING_LEAD_SECONDS` (optional; pay-as-clear
    markets, defaults to `20`, must be greater than `0` because the market is
    closed at its closing time)

Any market can use pay-as-clear, so an invalid value of a `PAY_AS_CLEAR_…`
variable stops the engine at startup; an empty value takes the default. An
empty, invalid or zero `MATCHING_ENGINE_BLOCK_INTERVAL` takes the default.
`MATCHING_ALGORITHM` is no longer read.
