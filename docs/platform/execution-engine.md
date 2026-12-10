# GSY DEX Execution Engine

## Role in the System

`gsy-execution-engine` computes imbalance penalties after trades are matched on-chain and
records delivery verification in `TradeMatching`.

## Execution Cycle

Each cycle:

1. Select the current target timeslot or an older slot still within its rollover grace period.
2. Fetch trades plus measurement points/timeseries for that delivery window from
   off-chain storage. Resolve each distinct market once through the existing
   HTTP/EWDS market lookup and group trades by its `delivery_start_time`, not
   trade creation or matching time.
3. Compute facility totals and penalty allocations separately for each slot,
   including all indexed trades in the baseline regardless of status. Only `Matched` or
   `Penalized` trades with usable readings for both parties receive verdicts;
   the connector skips trades whose on-chain verification is already complete.
4. Submit `completeDeliveryVerification` and wait for a successful receipt.
   Penalties (if any) and completion are recorded atomically. Fully delivered
   trades also complete, without a separate penalty transaction.

## Penalty Computation

Current penalty calculator logic:

- For each facility and delivery slot, sum all its indexed purchases and sales,
  across markets: `net_traded_energy = purchases - sales`. Measurements are
  signed: consumption is positive and production negative. A facility that buys
  10 kWh and sells 4 kWh is expected to consume 6 kWh net.
- Select only readings whose `time_slot` equals the market's delivery start.
  Readings from another slot never substitute for a missing one.
- No penalty within `abs(net_traded_energy) * tolerance_percent / 100` of the
  signed net baseline, including the boundaries. The default is 5%. A zero-net
  position has zero tolerance; a nonzero meter reading is a deviation.
- Penalize the buyer for either overconsumption or underconsumption.
- Penalize the seller for either overproduction or underproduction.
- Penalty scaled with `NODE_FLOAT_SCALING_FACTOR` (`10000`)
- Allocate that facility's penalty to its trades in proportion to each trade's
  quantity divided by all its purchases plus sales (not the net quantity).
  This includes both buyer and seller roles, residual trades, and trades already
  verified. Round the total once, then allocate integer units by largest remainder;
  ties use trade ID order. Allocations sum exactly to the facility penalty and
  do not depend on the order of query results.

Outside the tolerance band, charge the **full** absolute deviation in kWh. The rate
in currency/kWh rises linearly from the minimum at the tolerance boundary to the
maximum at 100% deviation. Above 100%, the rate is capped, not the total charge.
For relative deviation `d = |measured - net| / |net|` and tolerance fraction `t`,
the rate between those bounds is `min + (max - min) * (d - t) / (1 - t)`.
A nonzero reading against zero net uses the maximum rate. With 100% tolerance,
only deviations strictly above 100% of the net incur a charge, at the maximum rate.

The band is compared in integer on-chain units: the reading is rounded to
0.0001 kWh and the tolerance percentage to 0.0001 percent, so a reading exactly
on the inclusive limit (for example 1.995 kWh against 1.9 kWh traded at 5%) is
not penalised through floating-point round-off.
With the shipped bounds (0.10 to 0.20 currency/kWh) and 5% tolerance, purchases
of 4 and 6 kWh and consumption of 12 kWh yield a 20% deviation. The 2 kWh are
charged at approximately 0.115789 currency/kWh. Round the total once to 2,316
contract units, then allocate 926 and 1,390 units to the two trades.

Measurements identify facilities. The engine reads the facility-to-owner mapping
from off-chain storage and compares the original owner ID with indexed trade
parties directly. No ID-service conversion or hashing is needed for this join.
Only contract-bound actor arguments (such as standalone penalties) use keyed
hashes. The submitting service wallet is separate. This deployment guarantees one facility per owner.
Facility and owner IDs are preserved exactly, including UUID-shaped strings.
During the grace period, missing/unmapped, non-finite, or conflicting readings for a
facility/slot leave its trades pending. Readings are compared at 0.0001 kWh
precision: for example, 10.0 and 10.00001 kWh count as one reading, not a conflict.
Distinct readings are not summed or arbitrarily selected. After the grace period,
an unusable reading is treated as zero delivery during finalization.
HTTP and EWDS normalize direction-labelled export magnitudes to negative energy;
compatibility profiles retain their original signed values, including when a
point's direction has changed in a later slot. Both transports use the same
calculation and on-chain completion path.

Each trade keeps its own buyer/seller penalty on-chain. A missing counterparty
reading does not remove that trade from the other facility's totals, and completing
one trade does not shrink the baseline or redistribute its share onto pending trades.

Totals reflect the currently indexed trade set. There is no slot-finalization
snapshot or correction/reconciliation mechanism: a subsequently indexed trade
or corrected reading can change calculated allocations, but verification cannot
revise amounts already recorded on-chain. Defining finalization and handling such
late changes remain follow-up work; slot-specific measurement selection alone
does not solve this limitation.

## Duplicate Submission Protection

Before submitting, the engine checks `matchedTrades(tradeId).verified` and skips
completed trades. An invalid or unregistered trade ID is logged and excluded from
that cycle, not counted as verified. An RPC error instead fails the cycle.
The contract also ignores repeated verdicts, so receipt loss
or concurrent submissions cannot duplicate penalties or completion events.
Matching pre-recorded penalties are reused; conflicting amounts reject the
transaction. A successful receipt is required before reporting progress.

## Timeslot Rollover

Trades or measurements can arrive after the configured target delivery slot
advances, with either HTTP or EWDS. The engine keeps each outgoing slot eligible
for `EXECUTION_ENGINE_ROLLOVER_GRACE_SECONDS` after its scheduled target rollover
(including `EXECUTION_ENGINE_OFFSET_MIN`). The default is 900 seconds; set `0`
to disable retention. At the deadline the slot is no longer selected, but an
already-running cycle is allowed to finish.

The scheduler alternates the current target with retained slots, visiting the
retained slots oldest-first in rotation. A newly advanced target is selected
first. This prevents an older slot's retries from monopolizing polling cycles.
Execution and delivery-verification submissions remain serial; the polling
interval and transport latency still determine how often each slot can be checked.

Empty results, failures, and successful submissions do not remove a retained
slot early: additional records can still arrive. The on-chain `verified` flag
prevents resubmission for trades already processed, including zero-penalty trades.
The eligible window is recalculated from time, including after restart or skipped polling intervals;
neither restarts nor retries extend the deadline.

### Finalization after the grace period

Once a slot's grace period is over, the engine closes the trades of that slot
that are still pending: every one of them receives a verdict. A party that still
has no usable reading (missing, conflicting or non-finite) is treated as having
delivered nothing and is penalized on its whole net traded position; its
counterparties are charged from their own readings, so a missing reading of one
party no longer postpones or waives the penalty of the other.

The slot finalized is the one whose grace period ended most recently, provided
its delivery also ended at least one grace period ago by the wall clock (this
matters for a negative `EXECUTION_ENGINE_OFFSET_MIN`, where the target runs ahead
of the clock). Finalization is retried on every polling cycle until all pending
trades of the slot are verified on-chain, for as long as it remains the latest
expired slot, i.e. for one slot duration. Only that single slot is finalized,
regardless of the market duration. If the engine is not running during that time,
the slot is not finalized.

Records arriving after finalization are ignored: the trades are already verified
on-chain and the slot is no longer selected.

`EXECUTION_ENGINE_ROLLOVER_GRACE_SECONDS` replaces the cycle-count setting
`EXECUTION_ENGINE_ROLLOVER_RETRY_LIMIT`; update existing environment overrides.
The old setting is ignored, not converted to seconds. Invalid grace-period
values fail startup rather than silently falling back to the default.

## Contract Interaction

- Required role: `EXECUTION_ENGINE_ROLE`
- Submission call: `completeDeliveryVerification(tuple[])`
- Success criteria: transaction receipt status is `1`

The engine does not write lifecycle statuses through HTTP/EWDS. The off-chain
storage listener indexes `DeliveryVerified` as `Executed` for the two consumed
orders and for penalty-free trades. A penalized trade remains `Penalized`.
Residual order IDs remain independent.

## Focused Lifecycle Test

The real-contract tests are opt-in because they need compiled Hardhat artifacts,
Anvil on `PATH`, and MongoDB (`DATABASE_*`). After compiling `gsy-contracts` with
`npx hardhat compile`, run from the workspace root:

```bash
OFFCHAIN_STORAGE_TRANSPORT=http cargo test --locked -p gsy-offchain-storage \
  --test api delivery_verification -- --ignored --test-threads=1
```

`GSY_CONTRACT_ARTIFACTS` can point to artifacts compiled in another container.
The tests deploy isolated proxies and exercise missing/late measurements,
zero/non-zero penalties, replay safety, timestamps, and independent residuals.
They also verify exact allocations across several trades sharing a facility,
including buying and selling in the same slot, and retain completed trades in
the baseline when later counterparty readings arrive. Shared E2E coverage in
`matching_algorithms/delivery_deviations.feature` checks the tolerance boundary
and both directions of deviation over HTTP/EWDS with either matching algorithm.

## Key Config

- CLI: `web3 <offchain_host> <offchain_port> <node_host> <node_port> <polling_interval> <market_duration> [--penalty-tolerance-percent <percent>]`
- Env:
  - `TRADE_MATCHING_ADDRESS`
  - `EXECUTION_ENGINE_PRIVATE_KEY`
  - `EXECUTION_ENGINE_OFFSET_MIN`
  - `EXECUTION_ENGINE_ROLLOVER_GRACE_SECONDS` (default `900`; set `0` to disable)
  - `EXECUTION_ENGINE_PENALTY_TOLERANCE_PERCENT` (default `5`; set `0` for strict comparison)
  - `EXECUTION_ENGINE_PENALTY_MIN_RATE` (default: `0.10` currency/kWh)
  - `EXECUTION_ENGINE_PENALTY_MAX_RATE` (image and Compose default: `0.20`)

Both rate bounds are configured through the environment only. If running the binary
directly without a maximum, it uses the minimum for both bounds (flat pricing).
Replace the old positional minimum and `--penalty-max-rate` flag with the
corresponding environment variables. Rates must be finite and
`0 <= min <= max`; tolerance must be finite and between 0 and 100 inclusive.
Invalid settings fail startup. The tolerance CLI option takes precedence over its environment variable.
