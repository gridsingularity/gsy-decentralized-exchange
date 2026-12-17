# Testing

## Integration & Unit Tests (consolidated)

All Rust integration tests, the contract tests, and the listener test run
through a single Compose file and a wrapper script. The script runs every
service sequentially, continues past failures, and prints a summary listing
each test with its runtime — passed and failed separately. It exits non-zero
if any test failed, so CI marks the job red.

```bash
./run_integration_tests.sh
```

Services executed (in order):

- `gsy-listener-test`
- `gsy-offchain-storage-integration-test` (starts `mongodb`)
- `gsy-market-orchestrator-integration-test`
- `gsy-matching-engine-integration-test`
- `gsy-execution-engine-integration-test`
- `gsy-community-client-integration-test`
- `gsy-primitives-integration-test`
- `gsy-contracts-tests`

The script tears down containers and volumes on exit (`docker compose down -v`),
including on failure. When run under GitHub Actions it also appends the
results to the run's step summary.

### Base image

Every Rust test image builds `FROM ghcr.io/gridsingularity/gsy-rust-base:latest`,
which contains the build toolchain and all third-party dependencies
precompiled (see `Dockerfile.base`). Before running any test, the script makes
sure this image is available:

1. If the image exists locally for the machine's architecture, it is used as is.
2. Otherwise the script checks the image's architecture in GHCR (reading only
   its manifest) and pulls it if it matches. This is what happens in CI.
3. If GHCR has no image for this architecture or is not reachable (e.g.
   locally without GHCR access), the script builds it from `Dockerfile.base`.
   The first build takes a while.

The published image is `linux/amd64` only, for the GitHub runners. On Apple
Silicon Macs the script therefore never pulls it and builds a native arm64
base image locally the first time. An e2e run (see below) also produces this
local image, so the integration tests can reuse it.

The script does not check whether a local copy is up to date. After changing
`Cargo.toml`, `Cargo.lock` or `Dockerfile.base`, rebuild it so the service
builds can reuse the precompiled dependencies again:

```bash
docker build -f Dockerfile.base -t ghcr.io/gridsingularity/gsy-rust-base:latest .
```

A stale base image never breaks a build: dependencies missing from it are
compiled during the service build, which is only slower.

### Running a single test

Running a service directly skips the script's base image check, so the base
image must already exist locally or be pullable (see above).

Target one service directly instead of the whole suite:

```bash
docker compose -f docker-compose.integration.yml run --rm --build \
  gsy-matching-engine-integration-test
```

If the full dev stack is already up, isolate the run with a project name to
avoid `mongodb` container/port (27017) clashes:

```bash
docker compose -p integration -f docker-compose.integration.yml run --rm --build \
  gsy-matching-engine-integration-test
```

### CI

The suite runs on every pull request in GitHub Actions via
`.github/workflows/integration_tests.yml`:

```yaml
- name: Log in to GHCR
  uses: docker/login-action@v4
  with:
    registry: ghcr.io
    username: ${{ github.actor }}
    password: ${{ secrets.GITHUB_TOKEN }}

- name: Run integration tests
  run: ./run_integration_tests.sh
```

The GHCR login lets the script pull the published base image instead of
building it. The image is published by the `base-image` job in
`.github/workflows/deploy_staging.yml` on every push to `GSYDEXv2` (e.g. a
merged PR). The staging service builds wait for that job, so they always use
the freshly published base image. Docker and Compose are preinstalled on
`ubuntu-latest`. The script's per-test pass/fail list with runtimes appears in
the run's summary panel.

## End-to-End Cucumber Tests

```bash
./scripts/contracts.sh local deploy

docker compose --env-file contracts-output/addresses.env \
  -f docker-compose.e2e-test.yml \
  up --build --force-recreate \
  --abort-on-container-exit \
  --exit-code-from e2e-tests \
  e2e-tests
```

`docker-compose.e2e-test.yml` builds the base image itself from
`Dockerfile.base` (through the `gsy-rust-base` service) for the local
machine's architecture. It is never pulled from GHCR, even without `--build`
(`pull_policy: build`), so no GHCR access is needed for e2e runs.

The base image is rebuilt on every `up`, but Docker's build cache makes this
take seconds unless `Cargo.toml`, `Cargo.lock` or `Dockerfile.base` changed.
Only then are the precompiled dependencies rebuilt. Clearing the build cache
(e.g. `docker builder prune` or `docker system prune -a`) makes the next run
compile everything again.

The default `MATCHING_ALGORITHM=pay_as_bid` run executes the features under
`e2e-tests/features/pay_as_bid`. To run the two-sided pay-as-clear scenarios,
set the same value for the matching engine and e2e runner through
Compose:

```bash
MATCHING_ALGORITHM=pay_as_clear \
docker compose --env-file contracts-output/addresses.env \
  -f docker-compose.e2e-test.yml \
  up --build --force-recreate \
  --abort-on-container-exit \
  --exit-code-from e2e-tests \
  e2e-tests
```

The E2E runner selects `features/pay_as_clear` from this value. The first
scenario verifies that cumulative curves stop where the next bid drops below
the next offer, accepted trades share the marginal accepted-offer clearing
price, and both orders beyond that crossing remain open. The combined scenario
also verifies that a preferred bilateral trade keeps its negotiated rate while
the remaining standard order book clears at one uniform price. Both scenarios
verify on-chain matching and non-zero execution-engine penalties for every
accepted trade.

Both default algorithm runs also include the shared
`features/matching_algorithms/preference_policy.feature`; each algorithm directory
still includes `residual_lifecycle.feature`. An explicit `E2E_FEATURE_PATH` override
runs only the requested path. The policy cases cover buyer-only, seller-only and
reciprocal preferences, absent preferred rates, preferred prices outside normal
limits, pay-as-bid matching for compatible unequal rates, and standard fallback
for incompatible partners or rates. They verify indexed values, on-chain
matching and the match-type flag in transaction calldata. Residual cases cover
bids and offers consumed in the same batch or a later cycle, checking ID
continuity, metadata, statuses and exactly-once matching. These focused cases
do not exercise penalty scheduling.

Feature selection is independent of the transport configuration:

| Selection | Features loaded |
| --- | --- |
| `MATCHING_ALGORITHM=pay_as_bid` (default) | `pay_as_bid` and `matching_algorithms` |
| `MATCHING_ALGORITHM=pay_as_clear` | `pay_as_clear` and `matching_algorithms` |
| `E2E_FEATURE_PATH` set in the runner container | Only that file or directory, unless `--input` is supplied |
| Cucumber `--input '<glob>'` | Only files matching the glob; overrides the default selection and `E2E_FEATURE_PATH` |

`green_proofs` is **not** included in either default algorithm run. To select
multiple groups explicitly, the existing CLI accepts a single glob, for example
`./trade_executor --input 'features/{pay_as_bid,matching_algorithms,green_proofs}/**/*.feature'`
inside the E2E container. Keep `MATCHING_ALGORITHM=pay_as_bid` for this selection
in both the runner and matching engine; selecting files does not reconfigure the engine.
The current Compose file does not forward `E2E_FEATURE_PATH` from the host shell;
pass it explicitly to the runner container, for example through `docker compose run -e`.
A focused selection is not a replacement for the HTTP/EWDS x pay-as-bid/pay-as-clear
regression matrix, and that default matrix does not cover the opt-in green-proof tests.

### DD-459 Identifier Validation

Deploy all services from the same commit into a fresh environment. The default
HTTP/EWDS x pay-as-bid/pay-as-clear matrix checks uppercase facility IDs in
`delivery_deviations.feature`: forecasts and measurements must join the same
facilities during verification. The EWDS order scenarios in `events.feature`
check lowercase lifecycle IDs after uppercase UUIDv4 submissions; rejection
checks require exact echoes of submitted IDs. Opaque-ID scenarios remain in
both algorithm suites.

Run GreenProof explicitly for both transports as well. With the corresponding
stack configured and started, pass the feature selection into the runner:

```bash
# HTTP; use the same MATCHING_ALGORITHM value as the running stack.
OFFCHAIN_STORAGE_TRANSPORT=http EWDS_ENABLE_HANDLER=false MATCHING_ALGORITHM=pay_as_bid \
docker compose --env-file contracts-output/addresses.env -f docker-compose.e2e-test.yml \
  run --rm -e E2E_FEATURE_PATH=features/green_proofs e2e-tests

# EWDS; requires the local gateway and the configured test topics.
OFFCHAIN_STORAGE_TRANSPORT=ewds EWDS_ENABLE_HANDLER=true MATCHING_ALGORITHM=pay_as_bid \
docker compose --env-file .env.ewds.local --env-file contracts-output/addresses.env \
  -f docker-compose.e2e-test.yml run --rm -e E2E_FEATURE_PATH=features/green_proofs e2e-tests
```

These certificate API scenarios seed canonical records directly; they do not
replace the lifecycle matrix. Update affected gateway schemas from
`schemas/ewds/intelligent/` before EWDS runs. Local schema validation does not
update the gateway. The retained trade seed script and the EWDS channel script
(`scripts/ewds_channels.py`) have offline tests:

```bash
docker run --rm -e PYTHONDONTWRITEBYTECODE=1 -v "$PWD":/work:ro -w /work python:3.12-slim \
  sh -c 'pip install -q -r scripts/requirements.txt && python -m unittest discover -s scripts/tests -v'
```

### Matching Interval

For `pay_as_bid`, the E2E harness triggers matching by fast-forwarding local
Anvil to the next matching boundary with empty-block RPC calls. Override
`MATCHING_ENGINE_BLOCK_INTERVAL` only when both the matching engine and the
E2E runner use the same value, as they do through the Compose configuration.

For `pay_as_clear`, the matching engine clears each market at times derived
from its opening and closing time, so the harness waits for the wall clock
instead of mining blocks. A scenario cannot wait for the single clearing at
the end of a 60-minute market, so the E2E Compose file sets
`PAY_AS_CLEAR_CLEARINGS_PER_MARKET` to `120`: one clearing every 30 seconds.
The runner derives the same interval from that value and the spot market
offsets, which the Compose file passes to it. Before it submits an order book
that may not fit in the rest of the current interval, the harness waits for
the next clearing; after the order book is indexed, it waits for the clearing
that follows. The default of one clearing per market, 20 seconds before the
close, is covered by unit tests only.

Before waiting for the orchestrator, the E2E runner idempotently stores a new
community using `OFFCHAIN_STORAGE_TRANSPORT`: over HTTP it calls
`POST /communities`, and with the EWDS transport it publishes a
`community.event` and waits until `communities.query` returns the
community. The orchestrator then queries the same community collection and
creates every market of that community that has not closed on-chain,
including the current slot's Spot market, which closes 30 minutes after
delivery start in this setup. The runner waits until the Spot market of the
current slot is open on-chain (`isMarketOpen`) and stored in off-chain storage
(`fetch_market`, HTTP or EWDS), and checks that the stored `MarketSchema`
mirrors the market's `NewMarketCreated` event and the configured
`MATCHING_ALGORITHM`.
Because the suite trades the current slot, `docker-compose.e2e-test.yml` sets
`EXECUTION_ENGINE_OFFSET_MIN` to `0` so the execution engine targets the same
slot.

Features tagged `@ewds`, such as `events.feature`, only run with
`OFFCHAIN_STORAGE_TRANSPORT=ewds`; HTTP runs skip them.

The lifecycle assertions check that `Matched` records correspond to matches
included in a block indexed by the listener (no confirmation depth). Full delivery ends in `Executed`; a penalized trade stays
`Penalized` after verification while its consumed orders become `Executed`.
EWDS event scenarios cover both outcomes, checking `Matched` and the
final trade notifications, their payloads and lifecycle timestamps without
assuming notification arrival order.

The contracts command starts the dedicated local Anvil container, deploys the
upgradeable contract suite, grants service roles, and writes
`contracts-output/addresses.env`. Keep that Anvil container running while the
e2e compose stack executes.

### EWDS Transport E2E

Run E2E through a local DDHub Client Gateway connected to the EWF-hosted EWC broker/cache services. This requires a Switchboard-enrolled DID private key, active IAM roles, mTLS configured on the gateway, and the GSY request/response topics/channels created in the gateway before the tests can exchange messages.

```bash
cp .env.ewds.local.example .env.ewds.local
# Configure the DID/private key and upload mTLS material through http://localhost:3009 first.
# Restart docker-compose.ewds.yml without -v after the UI setup so scheduler/API reload Vault state.
```

### Validated EWDS E2E Sequence

1. Start the local DDHub Client Gateway stack and keep it running:

```bash
docker compose --env-file .env.ewds.local \
  -f docker-compose.ewds.yml \
  up --build
```

Before running the GSY services, verify the gateway is connected to EWDS and the
required local gateway channels/topics are configured.

2. In a separate shell, deploy the local contracts stack:

```bash
./scripts/contracts.sh local deploy
```

This starts the dedicated local `anvil` container, deploys the upgradeable
contract suite, grants service roles, and writes
`contracts-output/addresses.env`. Keep the `anvil` container running while the
e2e compose stack executes.

3. Run the GSY e2e stack against the already-running gateway and local Anvil:

```bash
docker compose --env-file .env.ewds.local \
  --env-file contracts-output/addresses.env \
  -f docker-compose.e2e-test.yml \
  up --build \
  --abort-on-container-exit \
  --exit-code-from e2e-tests \
  e2e-tests
```

Run all commands from the repository root without changing the Compose project
name. The gateway, contracts, and GSY test stacks must share the same default
Docker network so services can resolve `ddhub-gateway-api` and `anvil`.

Do not include `-f docker-compose.ewds.yml` in the e2e command if the gateway
stack is already running. The GSY services only need `.env.ewds.local` for EWDS
client settings and `contracts-output/addresses.env` for deployed contract
addresses.

Use `--force-recreate` on the e2e command only when you explicitly want Docker
to recreate the GSY/e2e containers.

Do not run `down` on `docker-compose.ewds.yml` unless you intentionally want to
stop the gateway, Vault, and Postgres containers. Reset only the GSY/e2e
containers when a clean e2e service run is needed:

```bash
docker compose --env-file .env.ewds.local \
  -f docker-compose.e2e-test.yml \
  stop e2e-tests gsy-offchain-storage gsy-matching-engine gsy-execution-engine gsy-community-client gsy-market-orchestrator mongodb

docker compose --env-file .env.ewds.local \
  -f docker-compose.e2e-test.yml \
  rm -f e2e-tests gsy-offchain-storage gsy-matching-engine gsy-execution-engine gsy-community-client gsy-market-orchestrator mongodb
```

Final validated EWDS e2e command:

```bash
./scripts/contracts.sh local deploy

docker compose --env-file .env.ewds.local \
  --env-file contracts-output/addresses.env \
  -f docker-compose.e2e-test.yml \
  up --build --force-recreate \
  --abort-on-container-exit \
  --exit-code-from e2e-tests \
  e2e-tests
```

To run the pay-as-clear scenario through the same gateway, prefix the e2e
command with `MATCHING_ALGORITHM=pay_as_clear`. This selects the `64`-block
default aggregation interval for both the matching engine and the E2E runner:

```bash
MATCHING_ALGORITHM=pay_as_clear \
docker compose --env-file .env.ewds.local \
  --env-file contracts-output/addresses.env \
  -f docker-compose.e2e-test.yml \
  up --build --force-recreate \
  --abort-on-container-exit \
  --exit-code-from e2e-tests \
  e2e-tests
```

Create the e2e channel pair before running the EWDS matrix (see
[Per-Partner Channels from the Sheet](docker.md#per-partner-channels-from-the-sheet)
for `scripts/ewds_dids.json`):

```bash
python3 scripts/ewds_channels.py --test-channels --channel gsy.test.pub --channel gsy.test.sub
```

`gsy.test.pub` / `gsy.test.sub` are restricted to GSY's own DID and carry the
test variant of every topic below. On them, the e2e runner stands in for TUM,
R2M and the pilots. The services find the pair by the test topic names that the
e2e compose file configures. All test topics share one sub channel, so it is
polled every second.

Request/response topic pairs (including the E2E variants):

| Request | Response | E2E request | E2E response |
|---|---|---|---|
| `ordersQuery` | `ordersQueryResponse` | `ordersQueryTest` | `ordersQueryTestResponse` |
| `tradesQuery` | `tradesQueryResponse` | `tradesQueryTest` | `tradesQueryTestResponse` |
| `measurementsQuery` | `measurementsQueryResponse` | `measurementsQueryTest` | `measurementsQueryTestResponse` |
| `clearingResultsQuery` | `clearingResultsQueryResponse` | `clearingResultsQueryTest` | `clearingResultsQueryTestResponse` |
| `marketsQuery` | `marketsQueryResponse` | `marketsQueryTest` | `marketsQueryTestResponse` |
| `facilitiesQuery` | `facilitiesQueryResponse` | `facilitiesQueryTest` | `facilitiesQueryTestResponse` |
| `facilitiesValidate` | `facilitiesValidateResponse` | `facilitiesValidateTest` | `facilitiesValidateTestResponse` |
| `guaranteesOfOriginQuery` | `guaranteesOfOriginQueryResponse` | `guaranteesOfOriginQueryTest` | `guaranteesOfOriginQueryTestResponse` |
| `idsQuery` | `idsQueryResponse` | `idsQueryTest` | `idsQueryTestResponse` |
| `communitiesQuery` | `communitiesQueryResponse` | `communitiesQueryTest` | `communitiesQueryTestResponse` |

Event topics:

| Topic | E2E topic |
|---|---|
| `tradeEvent` | `tradeEventTest` |
| `clearingResultEvent` | `clearingResultEventTest` |
| `marketEvent` | `marketEventTest` |
| `measurements` | `measurementsTest` |
| `facilityEvent` | `facilityEventTest` |
| `siteEvent` | `siteEventTest` |
| `communityEvent` | `communityEventTest` |
| `newOrdersEvent` | `newOrdersEventTest` |
| `orderEvent` | `orderEventTest` |

The order event scenarios require the community client's subscriber, enabled by
`EWDS_ENABLE_HANDLER=true`. Feature/scenario counts depend on the selected
algorithm, transport and filters; require no failed or undefined steps rather
than a fixed count. Both algorithms also run the shared matching scenarios.

HTTP scenarios submit orders from the E2E runner using `COMMUNITY_CLIENT_PRIVATE_KEY`,
the same service key provisioned by deployment. The community-client binary only
runs its EWDS subscriber. Both paths derive actor hashes locally with the shared
`ACTOR_ID_HASH_KEY`, without forward ID-service requests. Custom HTTP orders also
check preferred-owner registration and use UUIDv4 bytes for generated order IDs.
The runner uses `EWDS_E2E_COMMUNITY_CLIENT_ID` (default `gsye2ecommunityclient`) for
community-client EWDS queries, separately from the live subscriber's consumer ID.

Between scenarios, the runner clears collection contents without dropping unique
indexes. Delivery verification requires measurements from both the buyer's and
seller's facilities; a missing reading leaves the trade pending. Eligibility rejection is covered
end-to-end; a real `MarketClosed` contract revert is covered by the client tests,
not by a closed-market E2E scenario (an unknown market is rejected before submission).

If the Client Gateway returns HTTP `400` with a nested broker `status code 429`,
the request was rate-limited before it reached the matching algorithm. Validate
the algorithm first with the local HTTP command above, then retry the EWDS path.
The clients use exponential backoff for these wrapped rate-limit responses.

Keep these timeout settings in `.env.ewds.local` for deterministic runs over
the asynchronous DDHub broker path:

```bash
EWDS_RESPONSE_TIMEOUT_MS=60000
EWDS_RESPONSE_POLL_INTERVAL_MS=1000
EWDS_EMPTY_RESPONSE_GRACE_MS=10000
EWDS_HANDLER_BATCH_SIZE=100
EWDS_RATE_LIMIT_BACKOFF_MS=2000
EWDS_RATE_LIMIT_MAX_BACKOFF_MS=30000
EXECUTION_ENGINE_ROLLOVER_GRACE_SECONDS=900
```

Over EWDS a scenario can take several minutes, so its trades may only be matched
after the delivery slot has started. `EXECUTION_ENGINE_ROLLOVER_GRACE_SECONDS=900`
keeps the execution engine querying that slot for 15 minutes after its target
rollover, alternating with the current slot. This time-based setting replaces
the old retry-count limit, independently of HTTP or EWDS polling latency.

Important EWDS variables for test runs:

- `EWDS_BROKER_BASE_URL`
- `EWDS_CACHE_SERVER_URL`
- `EWDS_EVENT_SERVER_URL`
- `EWDS_RPC_URL` / `EWDS_ENS_URL`
- `EWDS_CHAIN_ID` / `EWDS_CHAIN_NAME`
- `EWDS_PARENT_NAMESPACE`
- `EWDS_DID_REGISTRY_ADDRESS`
- `EWDS_MTLS_ENABLED`
- `OFFCHAIN_STORAGE_TRANSPORT`
- `EWDS_ENABLE_HANDLER`
- `EWDS_RESPONSE_TIMEOUT_MS`
- `EWDS_RESPONSE_POLL_INTERVAL_MS`
- `EWDS_EMPTY_RESPONSE_GRACE_MS`
- `EWDS_HANDLER_BATCH_SIZE`
- `EWDS_RATE_LIMIT_BACKOFF_MS`
- `EWDS_RATE_LIMIT_MAX_BACKOFF_MS`
- `EWDS_E2E_CLIENT_ID`
- `EWDS_E2E_COMMUNITY_CLIENT_ID` (default `gsye2ecommunityclient`): the runner's community-client queries
- `EWDS_COMMUNITY_CLIENT_ID`
- `EWDS_EVENT_BATCH_SIZE`
- `EWDS_POLL_INTERVALS`: not needed for e2e, since the test pair is polled every second
- `EWDS_EVENT_HANDLE_ATTEMPTS` / `EWDS_EVENT_RETRY_DELAY_MS`
- `EWDS_GATEWAY_PLATFORM` (set `linux/amd64` on Apple Silicon when using current EWDS images)

Current e2e suite validates:

- Standard bid/offer matching, submitted on-chain.
- Preference-based matching behavior and preferred price selection.
- Two-sided pay-as-clear matching, including curve crossing, uniform price,
  and uncleared bid/offer assertions.
- Penalty submission from execution engine.
- EWDS request/response transport for order reads through the local Client Gateway.
- Community upsert and orchestrator community discovery through the selected
  HTTP or EWDS transport.
- Community-aware market ID derivation and on-chain market opening.
- Distinct Spot market creation for multiple communities in the same delivery
  slot, with end-to-end verification that matching, on-chain submission, indexing, and
  penalties remain isolated per community market.

### DD-423 Order Lifecycle Validation

Run both `pay_as_bid` and `pay_as_clear` with each transport. Leave
`E2E_FEATURE_PATH` unset and do not supply Cucumber `--name`/`--tags` filters
for the complete matrix. HTTP runs skip the `@ewds` event scenarios; EWDS
runs include them in both algorithm folders.

Before running:

- Redeploy the current contracts with `./scripts/contracts.sh local deploy`
  and use the resulting `contracts-output/addresses.env`. Older deployments
  do not provide the DD-423 fill, expiry and delivery-verification lifecycle.
- For EWDS, order submissions use `newOrdersEventTest` and status
  notifications `orderEventTest`. Both follow
  `schemas/ewds/intelligent/int.order.event.v1.json`, and
  `scripts/ewds_channels.py --test-channels` puts them on the test pair.
- Keep the normal local E2E role grants: the default test wallet creates an
  isolated market for cancellation without changing the orchestrator's markets.

Coverage added for DD-423:

- `order_lifecycle.feature` verifies `Submitted` and `Cancelled` on-chain and in
  storage, including event timestamps. Deterministic contract and listener tests
  cover expiry at market closure, without advancing the shared E2E chain clock.
  Full delivery reaches `Executed` for the trade and both consumed orders without
  a penalty.
- Existing matching/residual scenarios check `Filled`/`PartiallyFilled`
  and independent residual orders. Penalty scenarios require the trade to remain
  `Penalized` and its consumed orders to become `Executed` with the verification
  block's timestamp.
- EWDS order scenarios observe `submitted`, `filled` and `executed`
  notifications with an independent FOS consumer cursor. A closed-market
  contract rejection must notify `rejected` with a reason but create no
  on-chain or stored order. Notifications must not be submitted as new orders.

Focused tests additionally cover both residual sides, missing measurements,
duplicate verification, listener replay, notification snapshots, reverted
receipts and transport errors. The real-contract integration check requires
compiled Hardhat artifacts, Anvil and MongoDB:

```bash
cargo test --locked -p gsy-offchain-storage --test api \
  delivery_verification -- --ignored --test-threads=1
```

Deliberate follow-ups: legacy order POST write permissions remain unchanged;
malformed submissions are logged, not published as rejected order snapshots;
event publication is best effort, without a durable outbox. These limitations
are not resolved by a passing validation matrix.

### Delivery Deviation Validation

The shared `matching_algorithms/delivery_deviations.feature` runs with both
matching algorithms and transports. Use the default
`EXECUTION_ENGINE_PENALTY_TOLERANCE_PERCENT=5` and the E2E Compose penalty
rates of 0.10 to 0.20 currency/kWh. For a 10 kWh trade, exactly 5% deviation
is free; deviations of 1 and 2 kWh cost 1,053 and 2,316 contract units respectively.
The scenarios check
both parties' exact penalty events, trade totals and final lifecycle statuses,
including buyer underconsumption and seller overproduction.

The focused real-contract tests cover shared-facility trades, netting purchases
against sales, integer allocation/rounding, delayed counterparty readings,
completed trades retained in the baseline, delivery-slot isolation and retries
without duplicate penalties. These deterministic cases need not be repeated as
slow EWDS scenarios. The engine tests cover invalid/conflicting readings and
the remaining allocation and tolerance edge cases.

Late-indexed trades or corrected readings after verification remain a separate
finalization-policy limitation; DD-455 does not revise recorded penalties.
