# Docker

## Compose Topology

Contract deployment and local chain startup are handled by
`docker-compose.contracts.yml`. The application and e2e compose files consume
the generated contract addresses and connect to the already-running target EVM.

Recommended local sequence:

1. Run `./scripts/contracts.sh local deploy`.
2. Keep the local Anvil container running.
3. Start `docker-compose.yml` or `docker-compose.e2e-test.yml` with
   `--env-file contracts-output/addresses.env`.
4. `gsy-offchain-storage` subscribes to chain events and exposes APIs.

For remote Energy Web Chain or Volta deployments, see
[Contract Deployment and Gas Reports](contracts.md).

## Main Commands

```bash
# build all images
docker compose build

# deploy local contracts first
./scripts/contracts.sh local deploy

# run core stack against deployed local contracts
docker compose --env-file contracts-output/addresses.env up

# run and rebuild
docker compose --env-file contracts-output/addresses.env up --build

# stop
docker compose down
```

## EWDS Client Gateway Against EWF

Use `docker-compose.ewds.yml` to run only a local DDHub Client Gateway against EWF-hosted EWC Digital Spine services. This setup uses the shared EWF broker, public EWC RPC, and public identity cache; it does not run a local broker, IAM chain, SSI hub, MongoDB, or GSY DEX services.

```bash
cp .env.ewds.local.example .env.ewds.local
# Default local setup uses the bundled HashiCorp Vault service.
docker compose --env-file .env.ewds.local -f docker-compose.ewds.yml up --build
```

After the gateway starts, use the local proxy for the UI and API docs. Upload the EWF-provided mTLS client certificate and matching private key through `POST /api/v2/certificate`:

```bash
http://localhost:3009
http://localhost:3009/docs
```

Then configure the DID/EWC wallet private key through the UI. After mTLS and identity are stored, restart the compose stack without removing volumes so the API and scheduler reload the Vault-backed certificate/private-key material consistently:

```bash
docker compose --env-file .env.ewds.local -f docker-compose.ewds.yml down --remove-orphans
docker compose --env-file .env.ewds.local -f docker-compose.ewds.yml up --build
```

Do not use `down -v` after mTLS/private-key setup unless you intentionally want to wipe the local Vault and Postgres state.

Expected healthy signals after restart:

- Dashboard shows `DDHub Message Broker` as `Online`.
- Dashboard shows `MTLS STATUS` as `Valid`.
- Scheduler logs include `connected to did registry, iam setup finalized`.
- Scheduler logs include `Login successful` and `Init ext channel successful`.
- Enrolment logs show synced roles for `dsmb.apps.ddhub.energyweb.auth.ewc` and `integration.apps.intelligent.auth.ewc`.

Runtime defaults in `.env.ewds.local.example` match the EWF-shared values:

- `EWDS_BROKER_BASE_URL=https://ddhub-ewc.energyweb.org`
- `EWDS_CACHE_SERVER_URL=https://identitycache.energyweb.org/v1`
- `EWDS_EVENT_SERVER_URL=https://identitycache.energyweb.org`
- `EWDS_RPC_URL=https://rpc.energyweb.org/`
- `EWDS_CHAIN_ID=246`
- `EWDS_CHAIN_NAME=EWC`
- `EWDS_PARENT_NAMESPACE=dsmb.apps.ddhub.energyweb.auth.ewc`
- `EWDS_APPLICATION_NAMESPACE_REGULAR_EXPRESSION=\w+\.apps\..*\.(iam|auth)\.ewc`
- `EWDS_DID_REGISTRY_ADDRESS=0xE29672f34e92b56C9169f9D485fFc8b9A136BCE4`
- `EWDS_MTLS_ENABLED=true`

### EWDS DEX Overlay

Once the local gateway can connect to the shared broker, create the topics under `integration.apps.intelligent.auth.ewc` and the per-partner channels with `scripts/ewds_channels.py` (see [Per-Partner Channels from the Sheet](#per-partner-channels-from-the-sheet)). The gateway API and scheduler must include `APPLICATION_NAMESPACE_REGULAR_EXPRESSION=\w+\.apps\..*\.(iam|auth)\.ewc`; without it, the gateway topic endpoints reject the Intelligent `.auth.ewc` owner as malformed. Then run the DEX stack with EWDS transport.

Channel/topic setup checklist:

1. Open `http://localhost:3009`.
2. In `Topic Management`, select the `Intelligent Integration Service` application (`integration.apps.intelligent.auth.ewc`).
3. Creating topics requires the `topiccreator` role; request it if the script
   cannot create a missing topic.
4. Run `scripts/ewds_channels.py --dry-run`, then without it. Check in
   `Channel Management` that every channel lists its partner's DID and the
   topics of the sheet.
5. Payload encryption stays disabled on every channel.

DDHub Client Gateway requires unique internal channel names, so publish and subscribe records cannot reuse the same FQCN. The topic owner and topic names remain the same across channels; only the local channel FQCN changes by direction.

Only one off-chain storage should answer the requests of a DID. Deployments on
the same DID read the same sub channels with their own client IDs, so each of
them answers every request, and clients can observe conflicting snapshots from
different databases.

DDHub topic names must not contain dots. Use camelCase topic names in the gateway and keep dotted names only inside the JSON payload `operation` field, for example topic `ordersQuery` with payload operation `orders.query`.

Gateway messaging details confirmed during the smoke test:

- `POST /api/v2/messages` expects `payload` to be a JSON-encoded string.
- `POST /api/v2/messages` must include `topicVersion`; the default is `EWDS_TOPIC_VERSION=1.0.0`.
- `POST /api/v2/messages` must include `transactionId` and `anonymousRecipient`; use an empty `anonymousRecipient` array, so the gateway sends to the DIDs of the channel.
- `GET /api/v2/messages` must include a stable `clientId` receive cursor. Client IDs must be alphanumeric; the gateway rejects hyphens, dots, and other punctuation.

The services take their channels from the gateway (`GET /api/v2/channels`), so
set them up with `scripts/ewds_channels.py` before starting the services (see
[Per-Partner Channels from the Sheet](#per-partner-channels-from-the-sheet)).

```bash
docker compose --env-file .env.ewds.local -f docker-compose.yml up --build
```

GSY topic/channel registration is intentionally separate from the local compose file. EWF confirmed that we manage channels in our local Client Gateway, multiple topics can be associated with one channel, and Intelligent topics should use the `integration.apps.intelligent.auth.ewc` owner namespace. The gateway must be started first with `docker-compose.ewds.yml`; the GSY services read the Docker-internal gateway URL from `.env.ewds.local`.

Run the gateway and GSY commands from the repository root without changing the Compose project name. This keeps both stacks on the same default Docker network so `http://ddhub-gateway-api:3333` resolves from the GSY service containers.

Useful runtime overrides:

- `EWDS_GATEWAY_BACKEND_IMAGE`
- `EWDS_GATEWAY_FRONTEND_IMAGE`
- `EWDS_GATEWAY_SCHEDULER_IMAGE`
- `EWDS_GATEWAY_PLATFORM`
- `EWDS_BROKER_BASE_URL`
- `EWDS_CACHE_SERVER_URL`
- `EWDS_EVENT_SERVER_URL`
- `EWDS_RPC_URL` / `EWDS_ENS_URL`
- `EWDS_CHAIN_ID` / `EWDS_CHAIN_NAME`
- `EWDS_PARENT_NAMESPACE`
- `EWDS_APPLICATION_NAMESPACE_REGULAR_EXPRESSION`
- `EWDS_DID_REGISTRY_ADDRESS`
- `EWDS_MTLS_ENABLED`
- `EWDS_OFFCHAIN_STORAGE_URL`
- `OFFCHAIN_STORAGE_TRANSPORT` (`http` or `ewds`)
- `EWDS_GATEWAY_URL` (Docker-internal API URL, defaults to `http://ddhub-gateway-api:3333`)
- `EWDS_GATEWAY_PROXY_PORT` (browser-facing proxy port, defaults to `3009`)
- `EWDS_TOPIC_OWNER=integration.apps.intelligent.auth.ewc`
- `EWDS_TOPIC_VERSION=1.0.0`
- `EWDS_OFFCHAIN_STORAGE_CLIENT_ID` / `EWDS_MATCHING_ENGINE_CLIENT_ID` / `EWDS_EXECUTION_ENGINE_CLIENT_ID`
- `EWDS_ORDERS_REQUEST_TOPIC` / `EWDS_ORDERS_RESPONSE_TOPIC`
- `EWDS_TRADES_REQUEST_TOPIC` / `EWDS_TRADES_RESPONSE_TOPIC`
- `EWDS_MEASUREMENTS_REQUEST_TOPIC` / `EWDS_MEASUREMENTS_RESPONSE_TOPIC`
- `EWDS_ENABLE_HANDLER=true` (enables EWDS query responder in `gsy-offchain-storage`)
- `EWDS_HANDLER_BATCH_SIZE` (default `100`): the most messages one poll of a
  sub channel by the off-chain storage fetches.
- `EWDS_POLL_INTERVALS`: how often the sub channels are polled, as
  `topic=interval` or `channel=interval`, over defaults per message kind. The
  compose files set `blooo.sub=30s` for the off-chain storage. See
  [Poll Intervals](../platform/ewds-integration.md#poll-intervals).
- The client ID variables are bases: a service polls each sub channel as
  `<id><channel>` (`gsyoffchainstoragefossub` for `fos.sub`), and each query
  response topic as `<id><responseTopic>`. See
  [Polling](../platform/ewds-integration.md#polling).
- `EWDS_EVENT_HANDLE_ATTEMPTS` (default `8`) / `EWDS_EVENT_RETRY_DELAY_MS`
  (default `2000`): how often a failed inbound event is tried and how long the
  first retry waits; the delay doubles with every attempt, up to 5 minutes.
- `EWDS_RESPONSE_TIMEOUT_MS` / `EWDS_RESPONSE_POLL_INTERVAL_MS` (default `1000`)
- `EWDS_EMPTY_RESPONSE_GRACE_MS` controls how long a query waits for a
  non-empty reply after receiving an empty reply with the same request ID.
- `EWDS_RATE_LIMIT_BACKOFF_MS` / `EWDS_RATE_LIMIT_MAX_BACKOFF_MS`

### Per-Partner Channels from the Sheet

`scripts/ewds_channels.py` creates one channel pair per partner, restricted to
the partner's DID. The "GSY" tab of the shared *EWDS CGW Channel
Configurations* workbook defines the channels, one row per topic with its
version; a row without a Namespace continues the channel above it. The repo
holds a copy of only that tab, `scripts/ewds_channels.xlsx`.

The script reads the partners' DIDs from `scripts/ewds_dids.json`, which is
in `.gitignore` so that DIDs never enter this public repo. Create it once from
the "DID Assignments" tab of the shared workbook, and update it when a partner
or a DID changes. It maps each partner name, as the GSY tab's Restrictions
write it, to its DID and alternate DID. The names become address book
contacts (below), which the gateway accepts with 3 to 255 characters:

```json
{
  "TUM": ["did:ethr:ewc:0x…"],
  "HSLU": ["did:ethr:ewc:0x…"],
  "GREENVOLT": ["did:ethr:ewc:0x…"]
}
```

```bash
pip install -r scripts/requirements.txt
python3 scripts/ewds_channels.py --show       # channel table, needs no DIDs
python3 scripts/ewds_channels.py --dry-run    # what a run would change
python3 scripts/ewds_channels.py              # create topics, create or update channels
```

A run also names each DID of `scripts/ewds_dids.json` after its partner in the
gateway's address book (`/api/v2/contacts`), which the gateway UI shows. It
adds missing contacts and renames others, such as `FOS` to `TUM`. Contacts of
other DIDs stay, and nothing is deleted.

- The script lints the sheet and the DIDs first and changes nothing on any
  error.
- It writes a channel only if its settings differ, and skips channels without
  topics in the sheet.
- `--test-channels` adds the GSY-only e2e pair `gsy.test.pub` / `gsy.test.sub`.
- `--channel FQCN` limits a run to some channels.
- `BASE_URL`, `EWDS_TOPIC_OWNER`, `MAX_ATTEMPTS` and `CHANNEL_PAUSE_SECS`
  configure it; see `--help`.

When the GSY tab changes, copy its rows into `scripts/ewds_channels.xlsx`. The
repo copy must hold no other tab of the shared workbook, and no DIDs.

The services read the channels once, so restart them after a run that
changed any.

The script never deletes a channel. The services no longer use the six
`gsy.intelligent.*` channels, which `scripts/ewds_channel_topic_handler.sh`
maintains. Delete them on the gateway once the partners have switched.

### EWDS Smoke Test

Validate the gateway before starting the GSY services.

1. Start or restart only the gateway stack without deleting volumes:

```bash
docker compose --env-file .env.ewds.local -f docker-compose.ewds.yml up --build
```

2. Confirm the Intelligent topic namespace works:

```bash
curl -G -i 'http://localhost:3009/api/v2/topics/count' \
  --data-urlencode 'owner[]=integration.apps.intelligent.auth.ewc'
```

3. Prime the receive cursor for an existing smoke-test subscribe channel. Like
   the GSY services, poll the whole channel, without `topicName` and
   `topicOwner`:

```bash
curl -G -i 'http://localhost:3009/api/v2/messages' \
  --data-urlencode 'fqcn=gsy.intelligent.hello.sub' \
  --data-urlencode 'amount=10' \
  --data-urlencode 'clientId=gsysmoketest'
```

4. Publish a `helloWorld` smoke message:

```bash
curl -i -X POST 'http://localhost:3009/api/v2/messages' \
  -H 'Content-Type: application/json' \
  -d '{
    "fqcn": "gsy.intelligent.hello",
    "topicName": "helloWorld",
    "topicOwner": "integration.apps.intelligent.auth.ewc",
    "topicVersion": "1.0.0",
    "transactionId": "gsy-smoke-hello-001",
    "payload": "{\"vendorName\":\"Grid Singularity\",\"email\":\"test@example.com\"}",
    "anonymousRecipient": []
  }'
```

5. Poll the subscribe channel with the same `clientId`:

```bash
curl -G -i 'http://localhost:3009/api/v2/messages' \
  --data-urlencode 'fqcn=gsy.intelligent.hello.sub' \
  --data-urlencode 'amount=10' \
  --data-urlencode 'clientId=gsysmoketest'
```

Only after this gateway smoke test succeeds, create the GSY request/reply topics and channels from the checklist above, then run the GSY DEX stack with EWDS mode enabled.

### Full EWDS Validation

After the gateway smoke test succeeds and the GSY request/reply topics/channels exist, start the DEX services with EWDS transport:

```bash
docker compose --env-file .env.ewds.local -f docker-compose.yml up --build
```

In a second terminal, follow gateway logs:

```bash
docker compose --env-file .env.ewds.local -f docker-compose.ewds.yml logs -f \
  ddhub-gateway-api \
  ddhub-gateway-scheduler
```

Follow GSY service logs separately:

```bash
docker compose --env-file .env.ewds.local -f docker-compose.yml logs -f \
  gsy-offchain-storage \
  gsy-matching-engine \
  gsy-execution-engine
```

Expected healthy signals:

- `ddhub-gateway-scheduler` no longer logs `Timeout has occurred` for `https://ddhub-ewc.energyweb.org/auth/login`.
- `ddhub-gateway-scheduler` refreshes applications and topics for `integration.apps.intelligent.auth.ewc`.
- `gsy-offchain-storage` logs `Starting EWDS inbox`, then `Polling EWDS channel <fqcn> every <interval>` for each sub channel it reads, and no `EWDS channel layout` errors.
- `gsy-matching-engine` logs `Fetching orders via EWDS transport`.
- `gsy-execution-engine` sends `tradesQuery` and `measurementsQuery` through EWDS when the execution cycle reaches those reads.

Errors that indicate channel/topic setup is still incomplete:

- `CHANNEL::NOT_FOUND`: the channel was deleted on the gateway after the service read the channel list; restart the service.
- `EWDS channel layout: …` at startup: no channel carries a topic the service needs, or a reply channel is missing; fix the sheet and run `scripts/ewds_channels.py`.
- `MESSAGING::RECIPIENTS_NOT_PRESENT`: the partner has not set up its counterpart channel, or the DID restriction is missing.
- `VALIDATION::FAILED` with `Malformed owner name`: `EWDS_APPLICATION_NAMESPACE_REGULAR_EXPRESSION` is missing from the API or scheduler container env.
- `topicVersion should not be empty`: `EWDS_TOPIC_VERSION` is missing.
- `PAYLOAD JSON PARSE FAILED`: the DDHub payload was sent as an object instead of a JSON-encoded string.
- `clientId contains invalid characters`: the service client ID contains punctuation; use only alphanumeric values.

## Test Compose

Use the test compose file to run e2e and integration scenarios:

```bash
./scripts/contracts.sh local deploy

docker compose --env-file contracts-output/addresses.env \
  -f docker-compose.e2e-test.yml \
  up --build --force-recreate \
  --abort-on-container-exit \
  --exit-code-from e2e-tests \
  e2e-tests
```

EWDS-enabled test execution:

```bash
docker compose --env-file .env.ewds.local \
  -f docker-compose.ewds.yml \
  up --build
```

After the gateway is configured, healthy, and still running, deploy local
contracts in another shell:

```bash
./scripts/contracts.sh local deploy
```

Then run the GSY e2e stack with the EWDS and contract address env files:

```bash
docker compose --env-file .env.ewds.local \
  --env-file contracts-output/addresses.env \
  -f docker-compose.e2e-test.yml \
  up --build \
  --abort-on-container-exit \
  --exit-code-from e2e-tests \
  e2e-tests
```

If the local DDHub Client Gateway is already configured and running, do not use
`down` on `docker-compose.ewds.yml` unless you intentionally want to stop the
gateway, Vault, and Postgres containers too. For the final
validated e2e workflow and the GSY-only reset commands, see
`docs/setup/test.md`.

## Important Environment Contracts

The services expect these deployed addresses:

- `MARKET_CONTROLLER_ADDRESS`
- `ORDER_REGISTRY_ADDRESS`
- `TRADE_MATCHING_ADDRESS`
- `ACTOR_REGISTRY_ADDRESS`

In default local setup, they are provisioned by `./scripts/contracts.sh local
deploy` and injected with `--env-file contracts-output/addresses.env`. These
are proxy addresses. The deployment script also writes implementation and
`ProxyAdmin` addresses for inspection and upgrade operations.
