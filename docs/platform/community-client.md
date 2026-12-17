# GSY DEX Community Client

## Purpose

`gsy-community-client` is the ingestion bridge for community data and on-chain order
publication.

## Responsibilities

- Pull external community facility topology, forecasts, and measurements.
- Normalize profile data into ontology `MeasurementPoint` and `Timeseries` records.
- Publish bid/offer orders on-chain via `OrderRegistry.placeOrder`.
- Send the orders FOS publishes as EWDS `order.event` messages to
  `OrderRegistry.placeOrder`.

## Facility Topology and Market Coupling

The client uses the external facility topology to validate forecast and
measurement facility IDs. It does not create markets: the orchestrator creates
them on-chain and off-chain storage indexes them from `NewMarketCreated`. The
client reads the market for a timeslot from off-chain storage. Market UUIDs are
assigned by the orchestrator; the contract enforces community/type/slot uniqueness.

## Order Publication Logic

For each forecast:

- Positive `energy_kwh` -> publish bid.
- Negative `energy_kwh` -> publish offer.
- Zero energy -> no order and no eligibility query for that forecast.

Before submission, the client validates all non-zero forecasts' facility/market
pairs through HTTP `/facilities/validate` or EWDS `facilities.validate`.
The client reads the facility-to-owner mapping from stored topology. It derives
eligible owners' keyed hashes locally using `ACTOR_ID_HASH_KEY`, without ID-service
requests. `createdBy` uses that owner's on-chain ID, independently of the submitting
service wallet. Generated order IDs use UUIDv4 bytes directly, without hashing.
This deployment guarantees one facility per owner and one owner per facility.

Ineligible forecasts are skipped and logged. When `EWDS_ENABLE_HANDLER` is enabled,
they also produce the existing `orderStatus.event` rejection notification with a
generated order ID, original owner ID and validation reason; no DB order is
created. A forecast without a facility-to-owner mapping is only logged and skipped,
because no owner identity is available for its notification.
HTTP-only runs do not require a gateway. Topology/validation errors
propagate before any order is sent, allowing the caller to retry. All eligible
orders are prepared before rejection notifications are published. The existing
forecast quantity/rate calculations and transaction submission loop are unchanged.

Order payload includes:

- `createdBy` derived from the facility's `owner_id`
- `marketId`
- `timeSlot`
- `creationTime`
- scaled `energy`
- scaled `energyRate`

The EVM order tuple also supports optional requirements for bids and offers
(`energySourcePreference`, `preferredTradingPartner`, `preferredEnergyRate`)
and offer attributes (`energyType`). Missing optional values are encoded with
zero-value sentinels.

## Order Events

When `EWDS_ENABLE_HANDLER` is on, the binary polls every sub channel that carries
the `newOrdersEvent` topic (`EWDS_ORDER_EVENT_TOPIC`), which is TUM's `fos.sub`,
and handles only its `order.event` messages; messages of the other topics on
the channel are dropped (see
[Channels](ewds-integration.md#channels)). For every event it:

1. parses and checks all orders (UUIDv4 `orderId` and `marketId`,
   `orderStatus` `submitted`, `quantity` above 0, `priceLimit` 0 or more);
2. skips orders already placed on-chain (latest block), resolves each remaining
   `createdBy` owner to its facility and checks any preferred partner is also a
   registered owner with a facility, then validates the submitting facility/market pairs through
   HTTP `/facilities/validate` or EWDS `facilities.validate`;
3. derives actor hashes locally only for eligible orders. `createdBy` is the original owner
   ID, not the facility ID or the submitting wallet. Having an ID mapping does
   not establish eligibility. Ineligible orders receive a `rejected`
   `orderStatus.event` notification with the validation reason, without a DB
   order or a `placeOrder` call; eligible orders in the batch can continue;
4. sends eligible orders to `OrderRegistry.placeOrder` one at a time, skipping
   orders that are already on-chain, and waits for each mined receipt.
   Rejections during gas estimation and mined reverts are logged; the other
   orders are still processed.

An owner without an associated facility receives an `unknown_facility` rejection.
An unknown preferred owner receives an `unknown_preferred_partner` rejection.
Partner registration uses the same topology lookup, with no extra request; it does
not check the partner facility's market eligibility. An ID mapping alone does not
establish registration. After registration, FOS can resubmit the rejected order ID.
Unavailable topology or multiple facilities for one owner fail the event before
submission, without rejecting individual orders; the event remains retryable.

Malformed input fails the event before any
submission. Unavailable validation or incomplete/inconsistent responses do
the same, without rejection notifications. An event that fails for another
reason than invalid data, e.g. because the node or validation service
can't be reached, is retried with a growing delay
(`EWDS_EVENT_HANDLE_ATTEMPTS`, `EWDS_EVENT_RETRY_DELAY_MS`), and later events
wait for it.

`createdBy` and an explicitly supplied `preferredTradingPartner` must be nonempty
and unpadded. Actor spelling is preserved exactly before eligibility and hashing;
UUID-shaped and hex-shaped strings are also case-sensitive.
An absent partner is allowed. A malformed identity invalidates the whole batch
before any storage calls or submissions and is logged without a rejection
notification. In particular, empty/padded `createdBy` no longer produces a
per-order eligibility rejection while other orders proceed. Actual eligibility
and contract rejections still echo the original submitted identifiers.
Order and market IDs are canonicalized to lowercase UUIDv4 text before
eligibility checks. Duplicate/retry checks use their bytes, so uppercase and lowercase UUID
spellings of the same order cannot cause a second submission. Lifecycle status
notifications use canonical UUID IDs; FOS must correlate them with the submission
by ID bytes rather than by exact text. Rejection notifications preserve the
original order, market, owner and preferred-partner spellings.

Already placed orders are excluded before validation on retry, so a topology change
cannot turn them into rejected orders. Before publishing an eligibility
rejection, the client rechecks the chain in case a competing submission or an
eligible item in the batch already placed that order. Eligible items are processed
before rejection candidates, regardless of their input order. A failed status RPC
leaves only that order pending for retry; other orders can still be processed.
Eligibility reasons use API snake_case names such as `unknown_facility`; unknown
future reasons are reported as `unknown`, not treated as eligibility.

Only a receipt with status `1` confirms placement. A missing receipt or an
RPC failure is an unknown outcome and remains retryable, not a rejection.
Order persistence still belongs to the off-chain storage's EVM listener.
Each transaction takes its nonce from the pending transaction count.
The event contract and all handling rules are in
[EWDS Integration](ewds-integration.md#order-events).

The community client's wallet must hold `OrderRegistry.COMMUNITY_CLIENT_ROLE`;
otherwise placement and cancellation revert with `Unauthorized`. Administrators
can authorize multiple clients and revoke each independently. This role is not
community-scoped: each client validates facility/community membership off-chain.
The submitting wallet is independent of the owner ID in `createdBy`;
actor-wallet registration or delegation grants no order-submission permission.
With the subscriber enabled, startup checks this role and fails if it is missing,
unreadable, or no registry is deployed at the configured address. Runtime health
checks log missing authorization without stopping the worker or discarding its
in-memory queue. A definite `Unauthorized` revert is not retried: FOS receives
`service_unauthorized: the community client is not authorized; resubmit later`.
This reports a service configuration failure, not invalid facility input. After
the role is restored, FOS can resubmit the same order ID; no rejected DB order exists.

## Configuration

- `EVM_NODE_URL` (default `ws://anvil:8545`)
- `ORDER_REGISTRY_ADDRESS` (required for order events)
- `COMMUNITY_CLIENT_PRIVATE_KEY` (required for order events)
- `ACTOR_ID_HASH_KEY`: shared actor-pseudonym key, separate from wallet keys; see
  [key provisioning](../setup/contracts.md#actor-id-hashing-key). Required at subscriber
  startup and by forecast order creation; missing/malformed values fail before submission.
- `EWDS_ENABLE_HANDLER`: starts the order event subscriber
- `EWDS_COMMUNITY_CLIENT_ID` (default `gsycommunityclient`): EWDS client ID.
  Each sub channel is polled as `<id><channel>` (`gsycommunityclientfossub`); topology and
  validation queries over EWDS poll their response topic as `<id><responseTopic>`.
- `EWDS_ORDER_EVENT_TOPIC` (default `newOrdersEvent`), `EWDS_ORDER_STATUS_EVENT_TOPIC`
  (default `orderEvent`, for rejections),
  `EWDS_EVENT_BATCH_SIZE` (default 100), `EWDS_POLL_INTERVALS` (`newOrdersEvent`
  defaults to 1 s, see [Poll Intervals](ewds-integration.md#poll-intervals)),
  `EWDS_EVENT_HANDLE_ATTEMPTS`
  (default 8), `EWDS_EVENT_RETRY_DELAY_MS` (default 2 000 ms) and the shared
  EWDS gateway settings
- `OFFCHAIN_STORAGE_TRANSPORT` / `OFFCHAIN_STORAGE_URL` for topology and eligibility queries
- `EWDS_FACILITIES_VALIDATION_REQUEST_TOPIC` / `EWDS_FACILITIES_VALIDATION_RESPONSE_TOPIC`
  for eligibility queries when EWDS transport is selected
- external source URLs for facility topology/forecasts/measurements

## Operational Notes

The binary currently runs only the order event subscriber. Without
`EWDS_ENABLE_HANDLER` it logs that the subscriber is disabled and exits.
The forecast-based order publication (`publish_orders`) is used by the e2e
steps and also validates facility participation. The matching engine compares
preferred partners against owner IDs and blocks same-owner trades.
Indexed trade parties and penalties retain the owner identity, independently
of the service wallet. Delivery verification reads the facility-to-owner mapping
and compares off-chain owner IDs directly. Certificates use those same owner IDs
to find facilities under the one-facility-per-owner guarantee. Certificate
`owner_id` retains the original owner ID, while `facility_id` identifies the facility.
Ownership history is not tracked; historical ownership changes remain a separate
follow-up.

Topology ingestion registers the actor mappings in storage before orders are
submitted. The client no longer creates mappings during submission. Lifecycle
records still come only from indexed on-chain events; unresolved mappings are
handled by storage's durable pending-event processing.
