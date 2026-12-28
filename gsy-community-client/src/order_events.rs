use crate::node_connector::orders::{
    validate_order_quantity, EvmOrderParamsTuple, OrderRegistryContract, OrderRegistryContractErrors,
};
use crate::time_utils::get_current_timestamp_in_secs;
use anyhow::{anyhow, bail, Context, Error, Result};
use ethers::prelude::*;
use primitives::db_api_schema::orders::{
    order_metadata_to_contract, DbOrderSchema, OrderEnum, OrderStatus,
};
use primitives::ewds::dto::{EwdsEventEnvelope, EwdsOrderDto, FacilityMarketValidationRequest};
use primitives::ewds::{env_var, invalid_event, parse_batch, EwdsClient, EwdsEventType};
use primitives::offchain_storage::OffchainStorageClient;
use primitives::recovery::{transaction::SignedTransaction, Journal};
use primitives::utils::{
    datetime_to_epoch, derive_onchain_id, epoch_to_rfc3339, hex_to_bytes16, normalize_uuid,
    uuid_v4_to_bytes16, validate_offchain_actor_id, NODE_FLOAT_SCALING_FACTOR,
};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::HashMap;
use std::str::FromStr;
use std::sync::Arc;
use tokio::time::{sleep, timeout, Duration};
use tracing::{error, info, warn};
use uuid::Uuid;

const CONSUMER_CLIENT_ID_ENV: &str = "EWDS_COMMUNITY_CLIENT_ID";
const CONSUMER_CLIENT_ID_DEFAULT: &str = "gsycommunityclient";
const EWDS_TIMEOUT_MS: u64 = 60_000;
const PLACE_ORDER_ATTEMPTS: u32 = 3;
const PLACE_ORDER_RETRY_DELAY_MS: u64 = 1_000;
const NODE_HEALTH_CHECK_INTERVAL_MS: u64 = 30_000;
const NODE_HEALTH_CHECK_TIMEOUT_MS: u64 = 10_000;

/// Polls `order.event` messages from EWDS and sends their orders to the `OrderRegistry`. Runs until the
/// task is dropped, and only returns early if the node or the configuration is unusable, or the
/// connection to the node is lost for good.
pub async fn start_order_event_subscriber() -> Result<()> {
    primitives::actor_ids::initialize_actor_id_hashing()?;
    let evm_node_url = env_var("EVM_NODE_URL").unwrap_or_else(|| "ws://anvil:8545".to_string());
    let order_registry_address =
        env_var("ORDER_REGISTRY_ADDRESS").context("ORDER_REGISTRY_ADDRESS is not set")?;
    let private_key = env_var("COMMUNITY_CLIENT_PRIVATE_KEY")
        .context("COMMUNITY_CLIENT_PRIVATE_KEY is not set")?;

    let order_registry = OrderRegistryClient::connect(
        evm_node_url.as_str(),
        order_registry_address.as_str(),
        private_key.as_str(),
    )
    .await
    .with_context(|| format!("Failed to connect to the EVM node at {}", evm_node_url))?;
    anyhow::ensure!(
        order_registry.has_submission_role().await?,
        "Community client signer lacks COMMUNITY_CLIENT_ROLE on {}",
        order_registry_address
    );
    let ewds_client = EwdsClient::from_env(
        CONSUMER_CLIENT_ID_ENV,
        CONSUMER_CLIENT_ID_DEFAULT,
        EWDS_TIMEOUT_MS,
    );
    let handler = OrderEventHandler::new(
        OffchainStorageClient::from_env(CONSUMER_CLIENT_ID_ENV, CONSUMER_CLIENT_ID_DEFAULT),
        order_registry,
        ewds_client,
    )?;
    let signer = handler.order_registry.contract.client();
    let journal = Journal::new(
        OffchainStorageClient::from_env(CONSUMER_CLIENT_ID_ENV, CONSUMER_CLIENT_ID_DEFAULT),
        format!(
            "orders:{}:{:x}:{:x}",
            signer.signer().chain_id(),
            handler.order_registry.contract.address(),
            signer.address()
        ),
    )?;
    handler.finish_journaled_event(&journal).await?;

    info!(
        "Starting EWDS order event subscriber (order_registry={})",
        order_registry_address
    );
    tokio::select! {
        _ = handler.ewds_client.run_event_subscriber(&[EwdsEventType::Order], |envelope| async {
            handler.save_and_finish_event(&journal, envelope).await
        }) => Err(anyhow!("EWDS order subscriber stopped")),
        error = watch_node(&handler.order_registry) => Err(error),
    }
}

/// Checks the connection to the node periodically and returns once a check fails. The websocket
/// provider does not report when it gives up reconnecting, and never recovers from it; every
/// request fails from then on, so the subscriber has to stop and be restarted.
async fn watch_node(order_registry: &OrderRegistryClient) -> Error {
    loop {
        sleep(Duration::from_millis(NODE_HEALTH_CHECK_INTERVAL_MS)).await;
        if let Err(error) = order_registry.check_connection().await {
            return error.context("Lost the connection to the EVM node");
        }
        match order_registry.has_submission_role().await {
            Ok(false) => error!(
                "Community client signer lacks COMMUNITY_CLIENT_ROLE; order submissions will be rejected"
            ),
            Err(error) => warn!("Could not check COMMUNITY_CLIENT_ROLE: {error:#}"),
            Ok(true) => {}
        }
    }
}

/// What happened to one order of an event.
enum Placement {
    Confirmed(TxHash),
    RejectionRecorded,
    AlreadyPlaced,
    Failed(PlaceOrderError),
}

pub struct OrderEventHandler {
    offchain_storage_client: OffchainStorageClient,
    order_registry: OrderRegistryClient,
    ewds_client: EwdsClient,
}

#[derive(Serialize, Deserialize)]
struct OrderWork {
    envelope: EwdsEventEnvelope<Value>,
    rejections: Vec<EwdsEventEnvelope<Vec<EwdsOrderDto>>>,
    delivered: usize,
    pending: Option<(EwdsOrderDto, SignedTransaction)>,
}

struct ActiveWork<'a> {
    journal: &'a Journal,
    revision: i64,
    work: OrderWork,
    save_unconfirmed: bool,
}

impl ActiveWork<'_> {
    async fn record_rejection(
        &mut self,
        event: EwdsEventEnvelope<Vec<EwdsOrderDto>>,
    ) -> Result<()> {
        self.work.rejections.push(event);
        self.save_to_journal().await
    }

    async fn save_to_journal(&mut self) -> Result<()> {
        self.save_unconfirmed = true;
        self.revision = self.journal.write(self.revision, Some(&self.work)).await?;
        self.save_unconfirmed = false;
        Ok(())
    }
}

impl OrderEventHandler {
    pub fn new(
        offchain_storage_client: OffchainStorageClient,
        order_registry: OrderRegistryClient,
        ewds_client: EwdsClient,
    ) -> Result<Self> {
        primitives::actor_ids::initialize_actor_id_hashing()?;
        Ok(Self {
            offchain_storage_client,
            order_registry,
            ewds_client,
        })
    }

    /// Sends the orders of an `order.event` to the `OrderRegistry`.
    ///
    /// Resolves owners to facilities and validates their market participation before submission.
    /// Preferred partners must also be registered owners, but are not market-validated here.
    /// Invalid input or unavailable validation fails the event before submission.
    /// Ineligible orders and contract rejections are reported to the EWDS; eligible orders continue.
    /// Infrastructure failures remain retryable, with confirmed orders skipped on retry.
    /// A sent order succeeds only after its receipt confirms successful execution.
    pub async fn handle(&self, envelope: EwdsEventEnvelope<Value>) -> Result<()> {
        self.process(envelope, None).await
    }

    async fn save_and_finish_event(
        &self,
        journal: &Journal,
        envelope: EwdsEventEnvelope<Value>,
    ) -> Result<()> {
        let mut delay = Duration::from_secs(1);
        loop {
            let result: Result<()> = async {
                let revision = self.finish_journaled_event(journal).await?;
                let done = journal.for_event(&envelope.event_id);
                if done.read::<()>().await?.0 == 0 {
                    journal
                        .write(
                            revision,
                            Some(&OrderWork {
                                envelope: envelope.clone(),
                                rejections: vec![],
                                delivered: 0,
                                pending: None,
                            }),
                        )
                        .await?;
                    self.finish_journaled_event(journal).await?;
                }
                Ok(())
            }
            .await;
            match result {
                Ok(()) => return Ok(()),
                Err(e) => {
                    warn!(event_id = %envelope.event_id, "Retrying order recovery: {e:#}");
                    sleep(delay).await;
                    delay = (delay * 2).min(Duration::from_secs(60));
                }
            }
        }
    }

    async fn finish_journaled_event(&self, journal: &Journal) -> Result<i64> {
        let (revision, work) = journal.read::<OrderWork>().await?;
        let Some(work) = work else { return Ok(revision) };
        let done = journal.for_event(&work.envelope.event_id);
        let mut active = ActiveWork {
            revision,
            work,
            journal,
            save_unconfirmed: false,
        };
        if done.read::<()>().await?.0 == 0 {
            let envelope = active.work.envelope.clone();
            self.resume_placement(&mut active).await?;
            let result = self.process(envelope, Some(&mut active)).await;
            // A save with an unknown outcome must be re-read, not published from memory.
            if active.save_unconfirmed {
                result?;
                bail!("Order journal was not saved");
            }
            while let Some(rejection) = active.work.rejections.get(active.work.delivered) {
                timeout(
                    Duration::from_millis(EWDS_TIMEOUT_MS),
                    self.ewds_client.publish_event_to_all(rejection),
                )
                .await??;
                active.work.delivered += 1;
                active.save_to_journal().await?;
            }
            if let Err(e) = result {
                if !primitives::ewds::is_invalid_event(&e) {
                    return Err(e);
                }
                warn!("Dropping malformed persisted order event: {e:#}");
            }
            done.write::<()>(0, None).await?;
        }
        journal.write::<()>(active.revision, None).await
    }

    async fn process(
        &self,
        envelope: EwdsEventEnvelope<Value>,
        mut active: Option<&mut ActiveWork<'_>>,
    ) -> Result<()> {
        let event_id = envelope.event_id;
        let orders = parse_batch(envelope.data, |submission: EwdsOrderDto| {
            let order = DbOrderSchema::try_from(submission.clone()).and_then(validate_order)?;
            Ok((submission, order))
        })?;

        let total = orders.len();
        let mut sent = 0;
        let mut unsent = 0;
        let mut pending = Vec::with_capacity(total);
        for (index, (submission, order)) in orders.into_iter().enumerate() {
            if active.as_ref().is_some_and(|a| a.work.rejections.iter().any(|e| e.data[0].order_id == submission.order_id)) {
                continue;
            }
            // Check before validation: topology changes must not reject an already placed order.
            let order_id = uuid_v4_to_bytes16(&order.order_id).context("Invalid orderId")?;
            let already_placed = match self.order_registry.is_placed(order_id).await {
                Ok(placed) => placed,
                Err(error) => {
                    warn!("Could not check existing order {}: {}", order.order_id, error);
                    unsent += 1;
                    continue;
                }
            };
            if already_placed {
                sent += 1;
                info!(
                    "Order {} of EWDS event {} is already placed; skipping it",
                    order.order_id, event_id
                );
                continue;
            }
            pending.push((index, submission, order));
        }
        let mut params = Vec::with_capacity(pending.len());
        let (pending, rejected) = self.validate_owner_facilities(pending).await?;
        params.extend(
            rejected
                .into_iter()
                .map(|(submission, reason)| (submission, Err(reason))),
        );
        let requests: Vec<_> = pending
            .iter()
            .map(|(_, _, order, facility_id)| FacilityMarketValidationRequest {
                facility_id: facility_id.clone(),
                market_id: order.market_id.clone(),
            })
            .collect();
        let validation = self
            .offchain_storage_client
            .validate_facility_markets(&requests)
            .await
            .context("Facility participation validation failed")?;

        for ((index, submission, mut order, facility_id), result) in
            pending.into_iter().zip(validation)
        {
            if let Some(reason) = result.reason {
                let reason = format!(
                    "Facility {} of owner {} cannot participate in market {}: {}",
                    facility_id,
                    order.created_by,
                    order.market_id,
                    reason.as_str()
                );
                params.push((submission, Err(reason)));
                continue;
            }
            // Check the original timestamp: BSON truncates to milliseconds and the EVM to seconds.
            if chrono::DateTime::parse_from_rfc3339(&submission.time_slot)?
                .timestamp_subsec_nanos() != 0
            {
                params.push((submission, Err(DELIVERY_SLOT_MISMATCH.to_string())));
                continue;
            }
            let order_id = order.order_id.clone();
            order.created_by = derive_onchain_id(&order.created_by);
            for partner in order
                .requirements.iter_mut().flat_map(|r| &mut r.trading_partner_ids)
            {
                *partner = derive_onchain_id(partner);
            }
            let order = order_params(&order)
                .map_err(invalid_event)
                .with_context(|| format!("invalid order {} at index {}", order_id, index))?;
            // Keep the submitted IDs so a rejection can echo the original order to FOS.
            params.push((submission, validate_order_quantity(order)));
        }

        // Place eligible copies first so duplicate IDs cannot be rejected then submitted.
        params.sort_by_key(|(_, order)| order.is_err());
        for (submission, order) in params {
            let order = match order {
                Ok(order) => order,
                Err(reason) => {
                    // Another submission (including an earlier item in this batch) may have won.
                    let order_id = uuid_v4_to_bytes16(&submission.order_id).context("Invalid orderId")?;
                    match self.order_registry.is_placed(order_id).await {
                        Ok(true) => sent += 1,
                        Ok(false) => {
                            warn!(
                                "Order {} of EWDS event {} rejected: {}",
                                submission.order_id, event_id, reason
                            );
                            reject(&self.ewds_client, active.as_deref_mut(), submission, reason).await?;
                        }
                        Err(error) => {
                            warn!(
                                "Could not check existing order {} before rejection: {}",
                                submission.order_id, error
                            );
                            unsent += 1;
                        }
                    }
                    continue;
                }
            };
            let order_id = &submission.order_id;
            let placement = match active.as_deref_mut() {
                Some(active) => self.place_durably(active, &submission, order).await?,
                None => self.place(order).await,
            };
            match placement {
                Placement::RejectionRecorded => {}
                Placement::Confirmed(tx_hash) => {
                    sent += 1;
                    info!(
                        "Confirmed order {} of EWDS event {} (tx={:?})",
                        order_id, event_id, tx_hash
                    );
                }
                Placement::AlreadyPlaced => {
                    sent += 1;
                    info!(
                        "Order {} of EWDS event {} is already placed; skipping it",
                        order_id, event_id
                    );
                }
                Placement::Failed(error) => {
                    warn!(
                        "Order {} of EWDS event {} was not placed: {}",
                        order_id, event_id, error
                    );
                    match error {
                        PlaceOrderError::Transport(_) => unsent += 1,
                        PlaceOrderError::Rejected(reason) => {
                            reject(&self.ewds_client, active.as_deref_mut(), submission, reason).await?;
                        }
                    }
                }
            }
        }
        info!(
            "EWDS event {}: {} of {} orders confirmed or already placed",
            event_id, sent, total
        );
        if unsent > 0 {
            bail!(
                "{} of {} orders of EWDS event {} could not be confirmed on-chain",
                unsent,
                total,
                event_id
            );
        }
        Ok(())
    }

    async fn resume_placement(&self, active: &mut ActiveWork<'_>) -> Result<Option<Placement>> {
        let (submission, receipt) = loop {
            let Some((submission, signed)) = &mut active.work.pending else { return Ok(None) };
            match signed
                .reconcile(&self.order_registry.contract.client())
                .await?
            {
                primitives::recovery::transaction::Progress::Mined(receipt) => {
                    break (submission, receipt)
                }
                primitives::recovery::transaction::Progress::Displaced(replacement) => {
                    *signed = replacement;
                    active.save_to_journal().await?;
                }
            }
        };
        let placement = match receipt.status.map(|s| s.as_u64()) {
            Some(1) => Placement::Confirmed(receipt.transaction_hash),
            Some(0) => {
                let id = uuid_v4_to_bytes16(&submission.order_id)?;
                if !self.order_registry.is_placed(id).await? {
                    active.work.rejections.push(rejection_event(
                        submission.clone(),
                        format!("placeOrder tx {:?} reverted", receipt.transaction_hash),
                    ));
                    Placement::RejectionRecorded
                } else {
                    Placement::AlreadyPlaced
                }
            }
            _ => bail!("Unknown receipt status for {:?}", receipt.transaction_hash),
        };
        active.work.pending = None;
        active.save_to_journal().await?;
        Ok(Some(placement))
    }

    async fn place_durably(
        &self,
        active: &mut ActiveWork<'_>,
        submission: &EwdsOrderDto,
        params: EvmOrderParamsTuple,
    ) -> Result<Placement> {
        let call = self.order_registry.contract.place_order(params);
        let gas = match call.estimate_gas().await {
            Ok(gas) => gas,
            Err(error) => {
                return Ok(match classify_contract_error(error) {
                    PlaceOrderError::Rejected(reason) if reason == ORDER_ALREADY_EXISTS => {
                        Placement::AlreadyPlaced
                    }
                    error => Placement::Failed(error),
                })
            }
        };
        let signed =
            SignedTransaction::prepare(&self.order_registry.contract.client(), call.gas(gas).tx)
                .await?;
        active.work.pending = Some((submission.clone(), signed));
        active.save_to_journal().await?;
        self.resume_placement(active)
            .await?
            .context("Missing journaled order")
    }

    /// Resolves pending orders to their owners' facilities and separates rejection candidates.
    /// Missing submitting/partner owners are rejected; unavailable or ambiguous ownership is retryable.
    async fn validate_owner_facilities(
        &self,
        pending: Vec<(usize, EwdsOrderDto, DbOrderSchema)>,
    ) -> Result<(
        Vec<(usize, EwdsOrderDto, DbOrderSchema, String)>,
        Vec<(EwdsOrderDto, String)>,
    )> {
        let mut owner_facilities = HashMap::new();
        if !pending.is_empty() {
            for (facility_id, owner_id) in self
                .offchain_storage_client
                .fetch_facility_owner_mapping()
                .await?
            {
                anyhow::ensure!(
                    owner_facilities.insert(owner_id.clone(), facility_id).is_none(),
                    "Owner {} is associated with multiple facilities",
                    owner_id
                );
            }
        }
        let mut rejected = Vec::new();
        let pending = pending
            .into_iter()
            .filter_map(|(index, submission, order)| {
                match owner_facilities.get(&order.created_by) {
                    Some(facility_id) => {
                        for partner in order.requirements.iter().flat_map(|r| &r.trading_partner_ids)
                        {
                            if !owner_facilities.contains_key(partner) {
                                let reason = format!(
                                    "Preferred partner {} has no associated facility: unknown_preferred_partner",
                                    partner
                                );
                                rejected.push((submission, reason));
                                return None;
                            }
                        }
                        Some((index, submission, order, facility_id.clone()))
                    }
                    None => {
                        let reason = format!(
                            "Owner {} has no associated facility: unknown_facility",
                            order.created_by
                        );
                        rejected.push((submission, reason));
                        None
                    }
                }
            })
            .collect();
        Ok((pending, rejected))
    }

    /// Sends one order, retrying transport errors. An order that is already on-chain, or that
    /// the contract reports as existing, is not sent again.
    async fn place(&self, params: EvmOrderParamsTuple) -> Placement {
        let mut attempt = 1;
        loop {
            let result = match self.order_registry.is_placed(params.0).await {
                Ok(true) => return Placement::AlreadyPlaced,
                Ok(false) => self.order_registry.place_order(params.clone()).await,
                Err(error) => Err(error),
            };
            match result {
                Ok(tx_hash) => return Placement::Confirmed(tx_hash),
                Err(PlaceOrderError::Rejected(reason)) if reason == ORDER_ALREADY_EXISTS => {
                    return Placement::AlreadyPlaced
                }
                Err(PlaceOrderError::Transport(error)) if attempt < PLACE_ORDER_ATTEMPTS => {
                    warn!(
                        "placeOrder attempt {} failed, retrying: {:#}",
                        attempt, error
                    );
                    sleep(Duration::from_millis(
                        PLACE_ORDER_RETRY_DELAY_MS * u64::from(attempt),
                    ))
                    .await;
                    attempt += 1;
                }
                Err(error) => return Placement::Failed(error),
            }
        }
    }
}

/// Report the original owner IDs, not the ID-resolved contract parameters. No DB order
/// is created. Gateway failures must not turn a definite rejection into a placement retry.
pub(crate) async fn publish_rejection(ewds: &EwdsClient, submission: EwdsOrderDto, reason: String) {
    let _ = reject(ewds, None, submission, reason).await;
}

async fn reject(
    ewds_client: &EwdsClient,
    active: Option<&mut ActiveWork<'_>>,
    submission: EwdsOrderDto,
    reason: String,
) -> Result<()> {
    let event = rejection_event(submission, reason);
    if let Some(active) = active {
        return active.record_rejection(event).await;
    }
    let result = timeout(
        Duration::from_millis(EWDS_TIMEOUT_MS),
        ewds_client.publish_event(&event),
    )
    .await
    .context("Timed out publishing order rejection")
    .and_then(|result| result);
    if let Err(error) = result {
        error!(
            "Failed to publish rejection for order {} (event={}): {:#}",
            event.data[0].order_id, event.event_id, error
        );
    }
    Ok(())
}

const WS_RECONNECTS: usize = 5;

fn rejection_event(
    mut submission: EwdsOrderDto,
    reason: String,
) -> EwdsEventEnvelope<Vec<EwdsOrderDto>> {
    let occurred_at = epoch_to_rfc3339(get_current_timestamp_in_secs());
    submission.order_status = "rejected".into();
    submission.updated_at = Some(occurred_at.clone());
    submission.reject_reason = Some(reason);
    EwdsEventEnvelope {
        event_id: Uuid::new_v4().to_string(),
        event_type: EwdsEventType::OrderStatus,
        occurred_at,
        data: vec![submission],
    }
}

type OrderRegistrySigner = SignerMiddleware<Provider<Ws>, LocalWallet>;

/// Why an order was not placed.
#[derive(Debug)]
pub enum PlaceOrderError {
    /// The contract rejected the order during gas estimation or the mined transaction reverted.
    Rejected(String),
    /// The transaction could not be sent or its outcome could not be confirmed. This is not
    /// evidence of rejection; retries check whether the order was already placed first.
    Transport(Error),
}
impl std::error::Error for PlaceOrderError {}

impl std::fmt::Display for PlaceOrderError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Rejected(reason) => write!(formatter, "rejected by the contract: {}", reason),
            Self::Transport(error) => write!(formatter, "{:#}", error),
        }
    }
}

/// Places orders on the `OrderRegistry`, signed with the community client's wallet.
pub struct OrderRegistryClient {
    contract: OrderRegistryContract<OrderRegistrySigner>,
}

impl OrderRegistryClient {
    pub async fn connect(
        evm_node_url: &str,
        order_registry_address: &str,
        private_key: &str,
    ) -> Result<Self> {
        let order_registry_address = Address::from_str(order_registry_address)
            .map_err(|e| anyhow!("Invalid order registry address: {}", e))?;
        if order_registry_address.is_zero() {
            warn!(
                "ORDER_REGISTRY_ADDRESS is zero; placeOrder transactions will fail until configured."
            );
        }

        let provider = Provider::<Ws>::connect_with_reconnects(evm_node_url, WS_RECONNECTS).await?;
        let chain_id = provider.get_chainid().await?.as_u64();
        let wallet = private_key
            .parse::<LocalWallet>()
            .map_err(|e| anyhow!("Invalid community client private key: {}", e))?
            .with_chain_id(chain_id);
        let client = Arc::new(SignerMiddleware::new(provider, wallet));

        Ok(Self {
            contract: OrderRegistryContract::new(order_registry_address, client),
        })
    }

    /// Fails if the node does not answer in time, e.g. because the provider gave up reconnecting.
    pub async fn check_connection(&self) -> Result<()> {
        timeout(
            Duration::from_millis(NODE_HEALTH_CHECK_TIMEOUT_MS),
            self.contract.client().get_block_number(),
        )
        .await
        .context("The EVM node did not answer in time")??;
        Ok(())
    }

    pub async fn has_submission_role(&self) -> Result<bool> {
        timeout(
            Duration::from_millis(NODE_HEALTH_CHECK_TIMEOUT_MS),
            self.contract
                .has_role(
                    ethers::utils::keccak256("COMMUNITY_CLIENT_ROLE"),
                    self.contract.client().address(),
                )
                .call(),
        )
        .await
        .context("Timed out checking COMMUNITY_CLIENT_ROLE")?
        .context("Could not read COMMUNITY_CLIENT_ROLE from OrderRegistry")
    }

    /// Whether an order with this ID was ever placed, whatever its status is now.
    pub async fn is_placed(&self, order_id: [u8; 16]) -> Result<bool, PlaceOrderError> {
        let status = self
            .contract
            .get_status(order_id)
            .call()
            .await
            .map_err(|e| PlaceOrderError::Transport(e.into()))?;
        Ok(status != ORDER_STATUS_NONE)
    }

    /// Sends `placeOrder` and requires a successful mined receipt. A missing receipt or status
    /// is an unknown outcome, not a rejection. The storage listener still owns DB persistence.
    pub async fn place_order(
        &self,
        params: EvmOrderParamsTuple,
    ) -> Result<TxHash, PlaceOrderError> {
        // Earlier transactions may still be pending, so the nonce has to count them too.
        let client = self.contract.client();
        let nonce = client
            .get_transaction_count(client.address(), Some(BlockNumber::Pending.into()))
            .await
            .map_err(|e| PlaceOrderError::Transport(e.into()))?;
        let order_id = params.0;
        let call = self.contract.place_order(params).nonce(nonce);
        let pending_tx = call.send().await.map_err(classify_contract_error)?;
        let tx_hash = pending_tx.tx_hash();
        let receipt = pending_tx
            .await
            .map_err(|error| PlaceOrderError::Transport(error.into()))?
            .ok_or_else(|| {
                PlaceOrderError::Transport(anyhow!("placeOrder tx {:?} has no receipt", tx_hash))
            })?;
        match receipt.status.map(|status| status.as_u64()) {
            Some(1) => Ok(tx_hash),
            Some(0) => {
                // A retry can race with the original transaction's confirmation.
                let reason = if self.is_placed(order_id).await? {
                    ORDER_ALREADY_EXISTS.to_string()
                } else {
                    format!("placeOrder tx {:?} reverted", tx_hash)
                };
                Err(PlaceOrderError::Rejected(reason))
            }
            status => Err(PlaceOrderError::Transport(anyhow!(
                "placeOrder tx {:?} has unrecognized receipt status {:?}",
                tx_hash,
                status
            ))),
        }
    }
}

/// `OrderRegistry.OrderStatus.None`: no order with this ID exists.
const ORDER_STATUS_NONE: u8 = 0;
const DELIVERY_SLOT_MISMATCH: &str = "DeliverySlotMismatch";

fn classify_contract_error(error: ContractError<OrderRegistrySigner>) -> PlaceOrderError {
    if !error.is_revert() {
        return PlaceOrderError::Transport(error.into());
    }
    let reason = match error.decode_contract_revert::<OrderRegistryContractErrors>() {
        Some(OrderRegistryContractErrors::MarketClosed(_)) => "MarketClosed".to_string(),
        Some(OrderRegistryContractErrors::DeliverySlotMismatch(_)) => {
            DELIVERY_SLOT_MISMATCH.to_string()
        }
        Some(OrderRegistryContractErrors::Unauthorized(_)) => {
            error!("Community client is not authorized to submit orders: COMMUNITY_CLIENT_ROLE is missing or revoked");
            "service_unauthorized: the community client is not authorized; resubmit later".to_string()
        }
        Some(OrderRegistryContractErrors::InvalidOrderParams(_)) => {
            "InvalidOrderParams".to_string()
        }
        Some(OrderRegistryContractErrors::OrderNotOpen(_)) => "OrderNotOpen".to_string(),
        Some(OrderRegistryContractErrors::OrderAlreadyExists(_)) => {
            ORDER_ALREADY_EXISTS.to_string()
        }
        Some(OrderRegistryContractErrors::RevertString(message)) => message,
        None => format!(
            "undecoded revert data {}",
            error
                .as_revert()
                .map(|data| data.to_string())
                .unwrap_or_default()
        ),
    };
    PlaceOrderError::Rejected(reason)
}

/// The reason [`PlaceOrderError::Rejected`] carries when the order ID is already taken.
pub const ORDER_ALREADY_EXISTS: &str = "OrderAlreadyExists";

/// Contract parameters from entity UUIDs and already-derived actor hashes.
pub fn order_params(order: &DbOrderSchema) -> Result<EvmOrderParamsTuple> {
    let metadata =
        order_metadata_to_contract(order.requirements.as_ref(), order.attributes.as_ref())?;

    Ok((
        uuid_v4_to_bytes16(&order.order_id).context("Invalid orderId")?,
        hex_to_bytes16(&order.created_by).filter(|id| *id != [0; 16])
            .context("createdBy must be an on-chain actor hash")?,
        uuid_v4_to_bytes16(&order.market_id).context("Invalid marketId")?,
        datetime_to_epoch(&order.time_slot)?,
        datetime_to_epoch(&order.creation_time)?,
        (order.energy_kWh * NODE_FLOAT_SCALING_FACTOR).round() as u64,
        (order.energy_rate * NODE_FLOAT_SCALING_FACTOR).round() as u64,
        metadata.energy_source_mask,
        metadata.energy_type,
        matches!(order.order_type, OrderEnum::Bid),
        metadata.preferred_trading_partners,
        metadata.preferred_energy_rate,
    ))
}

/// The field rules an order from EWDS has to meet before it is placed.
pub fn validate_order(mut order: DbOrderSchema) -> Result<DbOrderSchema> {
    order.created_by = validate_offchain_actor_id(&order.created_by).context("Invalid createdBy")?;
    if let Some(req) = &order.requirements {
        req.validate()?;
    }
    order.order_id = normalize_uuid(&order.order_id).context("Invalid orderId")?;
    order.market_id = normalize_uuid(&order.market_id).context("Invalid marketId")?;
    if order.status != OrderStatus::Submitted {
        bail!("orderStatus must be 'submitted', got {:?}", order.status);
    }
    if !(order.energy_kWh > 0.0 && order.energy_kWh.is_finite()) {
        bail!("quantity must be greater than 0, got {}", order.energy_kWh);
    }
    if !(order.energy_rate >= 0.0 && order.energy_rate.is_finite()) {
        bail!("priceLimit must be 0 or more, got {}", order.energy_rate);
    }
    Ok(order)
}
