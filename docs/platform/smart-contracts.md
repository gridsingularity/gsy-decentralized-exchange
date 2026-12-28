# GSY DEX Smart Contracts

## Contract Set

The chain layer uses Solidity `^0.8.22` and is deployed by
`gsy-contracts/scripts/deploy.ts`. Hardhat compiles with `evmVersion: "paris"`
to keep bytecode compatible with the local/EWC-style runtime assumptions.

## Upgrade Strategy

The contract suite uses the OpenZeppelin transparent proxy pattern:

- Each business contract is deployed as an implementation contract.
- Each runtime address used by services is a `TransparentUpgradeableProxy`.
- Each proxy is controlled by a `ProxyAdmin` contract.
- `PROXY_ADMIN_PRIVATE_KEY` controls the `ProxyAdmin` ownership during deployment.
- Services must always use the proxy addresses (`ACTOR_REGISTRY_ADDRESS`,
  `MARKET_CONTROLLER_ADDRESS`, `ORDER_REGISTRY_ADDRESS`, `TRADE_MATCHING_ADDRESS`),
  not the implementation addresses.

Implementations use OpenZeppelin upgradeable base contracts, `initialize(...)`
functions instead of constructors, and implementation contracts disable direct
initialization in their constructors. The deployment script exports both proxy
addresses and implementation/admin addresses to `/contracts/addresses.env` for
inspection and future upgrade operations.

Local Docker deployment writes the same values to
`contracts-output/addresses.env` on the host:

```bash
./scripts/contracts.sh local deploy
```

Use that generated file when starting the services or e2e tests:

```bash
docker compose --env-file contracts-output/addresses.env up --build
```

Remote deployments are supported through the dedicated contracts compose stack:

```bash
DEPLOYER_PRIVATE_KEY=0x... ./scripts/contracts.sh volta deploy

DEPLOYER_PRIVATE_KEY=0x... \
ALLOW_EWC_MAINNET_DEPLOY=true \
./scripts/contracts.sh ewc deploy
```

See [Contract Deployment and Gas Reports](../setup/contracts.md) for the full
network matrix and safety flags.

## Gas Reporting

`gsy-contracts/scripts/gas-report.ts` deploys a benchmark contract suite and
records gas for deployment, proxy initialization, role setup, mutating contract
calls, and view-call estimates.

Local report:

```bash
./scripts/contracts.sh local gas-report
```

Outputs:

- `contracts-output/gas-report.md`
- `contracts-output/gas-report.json`

Remote gas reports require an explicit opt-in because they deploy contracts and
send state-changing transactions on the target network:

```bash
DEPLOYER_PRIVATE_KEY=0x... \
GAS_REPORT_ALLOW_REMOTE=true \
./scripts/contracts.sh volta gas-report
```

Generic upgrade command:

```bash
UPGRADE_CONTRACT_NAME=ActorRegistry \
UPGRADE_PROXY_ADDRESS="$ACTOR_REGISTRY_ADDRESS" \
UPGRADE_PROXY_ADMIN_ADDRESS="$ACTOR_REGISTRY_PROXY_ADMIN_ADDRESS" \
PROXY_ADMIN_PRIVATE_KEY="$PROXY_ADMIN_PRIVATE_KEY" \
npx hardhat run scripts/upgrade.ts --network anvil
```

Set `UPGRADE_CALL_DATA` when an upgrade needs a post-upgrade initializer or
migration call; otherwise the script uses `0x`.

Future implementations must preserve storage layout: do not reorder, remove, or
change existing state variable types; append new storage only after existing
state variables.

### `ActorRegistry`

Purpose:

- Maps keyed actor IDs (`bytes16` hashes of exact opaque off-chain identities) to authorized EVM wallets.
- Supports registrar-managed wallet authorization (`registerActor`, `setActorWallet`).
- Supports actor-managed delegate/proxy authorization (`setProxy`, `isProxy`).
- Retains actor wallet/delegate mappings, but is no longer consulted by `OrderRegistry`.

`ActorRegistry` does not hold collateral and does not expose deposit/withdraw logic. Billing and payment remain outside the DEX contract suite.

### `MarketController`

Purpose:

- Stores one record per `marketId` that mirrors the off-chain `MarketSchema`:
  keyed community hash, opening/closing time, delivery start/end, market type,
  matching algorithm and `createdAt` (block timestamp; `0` means missing).
  The orchestrator supplies random UUIDv4 market IDs, not tuple-derived hashes.
  Uniqueness is enforced by `(communityId, marketType, deliveryStartTime)`, with
  `communityId` the keyed hash of the exact opaque off-chain community string.
- `createMarkets(NewMarket[])` (`ORCHESTRATOR_ROLE` only) stores new markets
  and emits `NewMarketCreated` with every field. Duplicate tuples are skipped
  without an event even if another orchestrator races with a different UUID.
  Reusing a market ID for a different tuple raises `InvalidMarket`, including
  when that tuple already exists; ID collision checks precede tuple deduplication.
  Zero market IDs and invalid new records (zero community hash,
  `closingTime <= openingTime` or `deliveryEndTime <= deliveryStartTime`) also
  raise `InvalidMarket`; one rejected entry reverts the whole batch.
- There is no open/closed flag and no update function: `isMarketOpen(bytes16)`
  is true while `openingTime <= block.timestamp < closingTime`.
- Views: `getMarketIds(MarketKey[])`, where `MarketKey` contains `bytes16 communityId`,
  `uint8 marketType` and `uint64 deliveryStartTime`, returns existing chain IDs or
  zero for absent tuples in request order. The orchestrator queries up to 500
  keys per call. `marketsExist(bytes16[])` remains available for known IDs.
  `OrderRegistry` uses `getMarketTradingInfo(bytes16)` for placement and
  `isMarketOpen(bytes16)` for expiry.
  `TradeMatching` uses `getMatchingAlgorithm(bytes16)` to decide whether
  a match batch must be uniformly priced (a missing market reports `PayAsBid`).
  The full record is read from `NewMarketCreated` or from
  off-chain storage; there is no record getter.
- Enum values: `MarketType` `Spot=0, Flex=1, Settlement=2`;
  `MatchingAlgorithm` `PayAsBid=0, PayAsClear=1, Amm=2` (same order as
  `primitives`).

### `OrderRegistry`

Purpose:

- Records order lifecycle commitments keyed by Intelligent Order UUID.
- Rejects zero `energy` with `InvalidOrderParams`. A zero `energyRate` is allowed.
- Requires an open market and an order `timeSlot` equal to its `deliveryStartTime`.
  A different slot reverts with `DeliverySlotMismatch`.
- Requires `COMMUNITY_CLIENT_ROLE` for placement and cancellation. The admin can
  grant/revoke the role for multiple service wallets; actor registration or proxy
  delegation alone does not authorize either action.
- Trusts authorized clients to validate facility/community membership off-chain.
  The role applies to all communities, not just orders placed by that client.
  `createdBy` identifies the facility's owner independently of the submitting wallet.
- Stores order requirements (bids and offers, including the preferred trading
  partner) and offer attributes used by matching.
- Emits the complete order metadata in `OrderPlaced`, allowing the event
  listener to reconstruct the off-chain order without a separate update.
- Emits `OrderCancelled` and `OrderStatusUpdated` lifecycle events.
- `fillOrder` consumes an open order and registers any residual atomically,
  copying stored metadata and reducing only its energy. It requires `MATCHING_ROLE`.
- Both `getStatus` and `orderStatus` derive `Expired` for an open order once its
  market closes. This includes residuals. Matching and cancellation reject
  these orders; consumed statuses remain unchanged. Market windows are immutable,
  so recreating an existing market ID cannot reactivate expired orders.
- Expiry requires no per-order transaction or `OrderStatusUpdated` event. Storage
  derives it from confirmed block timestamps and the indexed `NewMarketCreated`
  closing time, after indexing the block's contract events.

DD-439 replaces the old boolean market mapping with full market records. This is
not a storage-compatible upgrade of the old `MarketController`. Use a fresh,
coordinated deployment and matching contract addresses for all services, and
rebuild the corresponding off-chain market projection. Do not upgrade an existing
boolean-mapping deployment in place without a separately designed migration.

DD-457 also requires a fresh `OrderRegistry` deployment: its initializer now
accepts only `(admin, marketController)`, and removing the `ActorRegistry` storage
reference shifts subsequent slots. Do not upgrade an existing registry in place.

### `TradeMatching`

Purpose:

- Validates and records matched trades (`submitMatches`).
- Marks consumed orders `Filled` or `PartiallyFilled` and registers residuals as
  separate `Open` orders. Existing status enum values are preserved; the appended
  values are `PartiallyFilled = 5` and `Filled = 6`.
- Emits all match data needed by off-chain storage to create a Trade object.
- Records penalties via `submitPenalties`.
- Holds an optional market-wide price band (`priceFloor`, `priceCap`) that
  every match must fall within. The admin sets it with
  `setPriceBounds(floor, cap)`; `0` disables the respective bound, and
  `PriceBoundsUpdated` is emitted on every change. Values are the scaled
  integer rates used on-chain.
- Stores the consumed order IDs for each new match; trade IDs cannot be reused.
- Accepts idempotent `completeDeliveryVerification` batches from
  `EXECUTION_ENGINE_ROLE`. Penalties and `Executed` order statuses are recorded
  in the same transaction, followed by `DeliveryVerified(tradeId,bidId,offerId)`.
  It trusts the engine's off-chain measurement verdict; no meter data is verified
  inside the contract. Residual orders are not completed by their parent's verdict.

The earlier delivery-verification change appended storage without changing existing
proxy slots; DD-457's registry change requires the fresh deployment noted above.
Trades matched before delivery verification was introduced have no stored order-ID
linkage and cannot use the completion call without a separate audited migration.
No historical records or verdicts are fabricated/backfilled automatically.

`TradeMatching` does not move funds. Billing and payment are handled by external services.

### Shared Order Parameters

`OrderRegistry.OrderParams` is the single Solidity order definition used by
`placeOrder`, `getOrder`, and both orders in `TradeMatching.Match`. It includes
`isBid`, `energySourceMask`, `preferredTradingPartners` and `preferredEnergyRate` alongside the
identity, energy, and timing fields. There is no separate
`TradeMatching.OrderData` definition.

`submitMatches` verifies these fields against the stored orders and requires
`isBid=true` for the bid and `isBid=false` for the offer. Contextual partner and
price validation additionally depends on `Match.matchType`.

### Match Type and Compatibility

`Match` ends with `MatchType matchType`: `Standard = 0`, `Preferred = 1`.
Adding this field changes the `submitMatches` calldata ABI and function selector.
The matcher and every direct caller must use the matching contract ABI; old
calldata is not compatible. The flag is not added to `TradeMatched` or storage.
It describes the submitted match, not the residual order's eligibility in a
later phase.

`submitMatches` accepts `MarketMatchBatch[]`: each entry contains `Match[] matches`
and a `ClearingResult`. The contract checks that `tradedQuantity` equals the sum
of selected energy in that entry and emits `MarketClearing` after its trades.
Callers must include this per-market envelope as well as each match's type.

Deploy the registry and `TradeMatching` implementations together with the
updated matcher. For local validation, run `./scripts/contracts.sh local deploy`
and restart services using the refreshed `contracts-output/addresses.env`.

## Role Assignment at Bootstrap

Deployment script assigns:

- Proxy admin ownership -> proxy admin owner signer.
- `ACTOR_REGISTRAR_ROLE` on `ActorRegistry` -> actor registrar signer.
- `ORCHESTRATOR_ROLE` on `MarketController` -> orchestrator signer.
- `COMMUNITY_CLIENT_ROLE` on `OrderRegistry` -> community-client signer.
- `MATCHING_ROLE` on `OrderRegistry` -> `TradeMatching`.
- `OPERATOR_ROLE` on `TradeMatching` -> matching engine signer.
- `EXECUTION_ENGINE_ROLE` on `TradeMatching` -> execution engine signer.

## Matching Invariants

`submitMatches` enforces:

- Both order UUIDs are currently open.
- Submitted order data matches the canonical `OrderRegistry` data.
- `Standard`: normal price limits hold (`bid >= clearing price >= offer`),
  even when an order contains partner preferences.
- `Preferred`: each nonempty list of owners must include the counterparty's
  `createdBy`. If the bid names sources, the offer's single source must be in
  the bid's mask. At least one of these criteria must be present. Effective price limits hold
  (`effective offer <= clearing price <= effective bid`). An effective rate is
  `preferredEnergyRate` when non-zero, otherwise `energyRate`. Normal price
  limits do not apply to this match type.
  The matcher selects the effective bid rate; the contract validates the
  inclusive bounds rather than enforcing that pricing choice.
- Selected energy is positive and does not exceed either order's energy.
- Each partially filled order has a fresh, non-zero residual ID; a fully filled
  order has no residual. Residual quantity and metadata come from the registry.
- The match price lies within the configured price band
  (`priceFloor <= clearingPrice <= priceCap`, each bound ignored when `0`),
  for `Standard` and `Preferred` matches alike; otherwise `PriceOutOfBounds`.
- Uniform pricing: when the batch's market was created with
  `MatchingAlgorithm.PayAsClear`, every `Standard` match in that batch
  must carry the same `clearingPrice`; otherwise `NonUniformClearingPrice`.
  `Preferred` matches are bilateral and keep their own rate. The contract
  reads the algorithm from `MarketController.getMatchingAlgorithm`, so the
  check applies regardless of how the matching engine was configured. It does
  not compare the match price with `ClearingResult.clearingPrice`.

If checks pass, `submitMatches` marks consumed orders `Filled`/`PartiallyFilled` and
emits `OrderPlaced` for their residuals and `TradeMatched` for the trade.
`Executed` is reserved for subsequent delivery verification. Later matches may
consume residuals within the same batch or a subsequent transaction.
An invalid match reverts the entire batch, including residual creation.

The operator supplies the match type. These checks validate the claimed layer's
rules, not global preference priority or optimal matching across the order book.

## Penalty Persistence

`submitPenalties` enforces non-empty penalty entries and accumulates:

- `penaltyEnergyByTrade[tradeId]`
- `penaltyEnergyByActor[actorId]`
- `penaltyEnergyByTradeAndActor[tradeId][actorId]`

The legacy penalty call remains available but cannot add penalties to verified
trades. The execution engine now uses atomic verification instead. Verification
reuses an exactly matching per-actor penalty, rejects conflicting totals, and
never records penalties twice for a repeated verdict.
