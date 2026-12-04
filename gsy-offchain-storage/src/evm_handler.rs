use crate::db::pending_events::{PendingEvent, UnresolvedEvent, COLLECTION};
use crate::db::DatabaseWrapper;
use crate::ewds_event_handler::EwdsEventPublisher;
use anyhow::{anyhow, Context, Result};
use async_trait::async_trait;
use ethers::contract::LogMeta;
use ethers::types::U256;
use futures::TryStreamExt;
use gsy_ethers_listener::{
    ChainEvent, DeliveryVerifiedFilter, GsyEventHandler, MarketClearingFilter,
    NewMarketCreatedFilter, OrderCancelledFilter, OrderPlacedFilter, PenaltyRecordedFilter,
    TradeMatchedFilter,
};
use mongodb::bson::{self, doc};
use primitives::db_api_schema::{
    market::{MarketChainRecord, MarketSchema},
    orders::{
        order_metadata_from_contract, ContractOrderMetadata, DbOrderSchema, OrderEnum, OrderStatus,
    },
    trades::{ClearingResultSchema, ClearingStatus, DbTradeSchema, TradeParameters, TradeStatus},
};
use primitives::ewds::dto::EwdsMarketDto;
use primitives::utils::{
    bytes16_to_hex, bytes16_to_uuid_string, epoch_to_datetime, NODE_FLOAT_SCALING_FACTOR,
};
use std::collections::HashSet;
use tracing::{error, info};

fn scaled_u256_to_f64(value: U256) -> f64 {
    value.as_u128() as f64 / NODE_FLOAT_SCALING_FACTOR
}

pub struct OffchainStorageEvmHandler {
    pub db: DatabaseWrapper,
    pub event_publisher: Option<EwdsEventPublisher>,
}

impl OffchainStorageEvmHandler {
    async fn expire_orders(&self, block_timestamp: u64) -> Result<()> {
        let block_timestamp = epoch_to_datetime(block_timestamp)?;
        let submitted = bson::to_bson(&OrderStatus::Submitted)?;
        let market_ids = self
            .db
            .orders()
            .distinct("market_id", doc! {"status": &submitted})
            .await?;
        if market_ids.is_empty() {
            return Ok(());
        }
        let markets: Vec<MarketSchema> = self
            .db
            .markets()
            .find(doc! {
                "market_id": {"$in": market_ids},
                "closing_time": {"$lte": bson::DateTime::from_chrono(block_timestamp)},
            })
            .await?
            .try_collect()
            .await?;
        for market in markets {
            // Do not let closure overtake an earlier deferred match/cancellation.
            if self
                .db
                .collection::<PendingEvent>(COLLECTION)
                .find_one(doc! {
                    "$or": [{"market_ids": &market.market_id}, {"market_ids": {"$size": 0}}]
                })
                .await?
                .is_some()
            {
                continue;
            }
            // The deadline is immutable and remains stable even if indexing is delayed.
            self.db
                .orders()
                .expire_market_orders(
                    &market.market_id,
                    market.closing_time,
                    self.event_publisher.is_some(),
                )
                .await?;
        }
        Ok(())
    }

    async fn resolve_actor(&self, onchain_id: [u8; 16]) -> Result<String> {
        let hash = bytes16_to_hex(onchain_id);
        self.db
            .ids()
            .filter(Some(hash.clone()), None)
            .await?
            .pop()
            .map(|mapping| mapping.offchain_id)
            .ok_or_else(|| UnresolvedEvent(format!("No actor mapping for {hash}")).into())
    }

    async fn require_order(&self, order_id: &str) -> Result<DbOrderSchema> {
        self.db
            .orders()
            .get_order_by_id(&order_id.into())
            .await?
            .ok_or_else(|| UnresolvedEvent(format!("Missing order {order_id}")).into())
    }

    async fn replay_pending(&self, stream_id: &str) -> Result<()> {
        let collection = self.db.collection::<PendingEvent>(COLLECTION);
        let events: Vec<PendingEvent> = collection
            .find(doc! {"stream_id": stream_id})
            .sort(doc! {"block_number": 1, "log_index": 1})
            .await?
            .try_collect()
            .await?;
        let mut blocked = HashSet::new();
        for pending in events {
            if pending.dependencies.iter().any(|key| blocked.contains(key)) {
                blocked.extend(pending.dependencies);
                continue;
            }
            let projection = Self {
                db: self.db.clone(),
                event_publisher: self
                    .event_publisher
                    .as_ref()
                    .map(|p| p.for_source(pending.id.clone())),
            };
            match pending.event.dispatch(&projection).await {
                Ok(()) => {
                    collection.delete_one(doc! {"_id": &pending.id}).await?;
                }
                Err(error) if error.downcast_ref::<UnresolvedEvent>().is_some() => {
                    error!(event_id = %pending.id, %error, "Retaining unresolved chain event for replay");
                    blocked.extend(pending.dependencies);
                }
                Err(error) => return Err(error.context(format!("Projecting event {}", pending.id))),
            }
        }
        Ok(())
    }

    /// Read back persisted snapshots before publishing; HTTP-only operation stays local.
    async fn publish_order_statuses(&self, order_ids: &[String]) -> Result<()> {
        if let Some(publisher) = &self.event_publisher {
            let mut orders = Vec::with_capacity(order_ids.len());
            for order_id in order_ids {
                let order = self
                    .db
                    .orders()
                    .get_order_by_id(&order_id.clone().into())
                    .await?
                    .with_context(|| {
                        format!("Missing order {} for status notification", order_id)
                    })?;
                orders.push(order);
            }
            if !orders.is_empty() {
                publisher.publish_order_status_event(orders).await?;
            }
        }
        Ok(())
    }

    async fn enqueue_expiries(&self) -> Result<()> {
        let Some(publisher) = &self.event_publisher else {
            return Ok(());
        };
        let orders = self.db.orders();
        let batches = orders
            .distinct("expiry_notification_batch", doc! {"expiry_notification_batch": {"$exists": true}})
            .await?;
        for batch in batches {
            let id = batch.as_str().context("Invalid expiry notification batch")?;
            let filter = doc! {"expiry_notification_batch": id};
            let expired: Vec<_> = orders.find(filter.clone())
                .sort(doc! {"order_id": 1}).await?.try_collect().await?;
            anyhow::ensure!(
                expired.iter().all(|order| order.status == OrderStatus::Expired),
                "Unexpected status in pending expiry batch {id}"
            );
            publisher
                .for_source(format!("expiry:{id}"))
                .publish_order_status_event(expired)
                .await?;
            orders
                .update_many(
                    filter,
                    doc! {"$unset": {"expiry_notification_batch": ""}},
                )
                .await?;
        }
        Ok(())
    }
}

#[async_trait]
impl GsyEventHandler for OffchainStorageEvmHandler {
    async fn set_projection_ready(&self, ready: bool) -> Result<()> {
        let state = self
            .db
            .collection::<bson::Document>(crate::db::pending_events::LISTENER_STATE);
        let key = doc! {"_id": "catching_up"};
        if ready {
            state.delete_one(key).await?;
        } else {
            state
                .update_one(key, doc! {"$setOnInsert": {"_id": "catching_up"}})
                .upsert(true)
                .await?;
        }
        Ok(())
    }

    async fn handle_event(&self, event: ChainEvent) -> Result<()> {
        let mut pending = PendingEvent::new(event)?;
        // Cancellation/verification logs carry no market. Recover their scope from
        // existing projections or an earlier pending placement/match when possible.
        if pending.market_ids.is_empty() {
            for key in &pending.dependencies {
                let market = if let Some(id) = key.strip_prefix("order:") {
                    self.db
                        .orders()
                        .find_one(doc! {"order_id": id})
                        .await?
                        .map(|o| o.market_id)
                } else if let Some(id) = key.strip_prefix("trade:") {
                    self.db
                        .trades()
                        .find_one(doc! {"trade_uuid": id})
                        .await?
                        .map(|t| t.market_id)
                } else {
                    None
                };
                if let Some(id) = market {
                    pending.market_ids.push(id);
                }
            }
            let related: Vec<PendingEvent> = self.db.collection::<PendingEvent>(COLLECTION)
                .find(doc! {"stream_id": &pending.stream_id, "dependencies": {"$in": &pending.dependencies}})
                .await?.try_collect().await?;
            for event in related {
                pending.market_ids.extend(event.market_ids);
            }
            pending.market_ids.sort();
            pending.market_ids.dedup();
            pending
                .dependencies
                .extend(pending.market_ids.iter().map(|id| format!("market:{id}")));
        }
        self.db
            .collection::<PendingEvent>(COLLECTION)
            .update_one(
                doc! {"_id": &pending.id},
                doc! {"$setOnInsert": bson::to_document(&pending)?},
            )
            .upsert(true)
            .await?;
        // Project after the entire block has been durably received, not once per log.
        Ok(())
    }

    async fn finish_block(&self, stream_id: &str, block_timestamp: u64) -> Result<()> {
        // A crash after the expiry write can leave a notification owed even
        // when there are no Submitted orders left for this market.
        self.enqueue_expiries().await?;
        self.replay_pending(stream_id).await?;
        self.handle_block(block_timestamp).await
    }

    async fn start_block(&self, stream_id: &str, live_start: u64) -> Result<u64> {
        let cursor = self
            .db
            .collection::<bson::Document>("evm_listener_cursors")
            .find_one_and_update(
                doc! {"_id": stream_id},
                doc! {"$setOnInsert": {"next_block": i64::try_from(live_start)?}},
            )
            .upsert(true)
            .return_document(mongodb::options::ReturnDocument::After)
            .await?
            .context("Missing EVM listener cursor")?;
        Ok(u64::try_from(cursor.get_i64("next_block")?)?)
    }

    async fn checkpoint(&self, stream_id: &str, next_block: u64) -> Result<()> {
        self.db
            .collection::<bson::Document>("evm_listener_cursors")
            .update_one(
                doc! {"_id": stream_id},
                doc! {"$max": {"next_block": i64::try_from(next_block)?}},
            )
            .upsert(true)
            .await?;
        Ok(())
    }

    async fn handle_block(&self, block_timestamp: u64) -> Result<()> {
        self.expire_orders(block_timestamp).await?;
        self.enqueue_expiries().await
    }

    async fn handle_order_placed(
        &self,
        event: OrderPlacedFilter,
        block_timestamp: u64,
        position: (u64, u64),
    ) -> Result<()> {
        let block_timestamp = epoch_to_datetime(block_timestamp)?;
        info!(
            "Processing EVM OrderPlaced: {:?}",
            hex::encode(event.order_id)
        );

        let energy_f64 = event.energy as f64 / NODE_FLOAT_SCALING_FACTOR;
        let rate_f64 = event.energy_rate as f64 / NODE_FLOAT_SCALING_FACTOR;

        let market_id_str = bytes16_to_uuid_string(event.market_id);
        let order_id_str = bytes16_to_uuid_string(event.order_id);
        let created_by_str = self.resolve_actor(event.created_by).await?;

        let order_enum = if event.is_bid {
            OrderEnum::Bid
        } else {
            OrderEnum::Offer
        };
        let (mut requirements, attributes) = order_metadata_from_contract(ContractOrderMetadata {
            energy_source_preference: event.energy_source_preference,
            energy_type: event.energy_type,
            preferred_trading_partner: event.preferred_trading_partner,
            preferred_energy_rate: event.preferred_energy_rate,
        });
        if let Some(partner) = requirements
            .as_mut()
            .and_then(|value| value.trading_partner_id.as_mut())
        {
            *partner = self.resolve_actor(event.preferred_trading_partner).await?;
        }

        let schema = DbOrderSchema {
            order_id: order_id_str.clone(),
            status: OrderStatus::Submitted,
            status_updated_at: Some(block_timestamp),
            order_type: order_enum,
            market_id: market_id_str,
            time_slot: epoch_to_datetime(event.time_slot)?,
            creation_time: epoch_to_datetime(event.creation_time)?,
            energy_kWh: energy_f64,
            energy_rate: rate_f64,
            created_by: created_by_str,
            requirements,
            attributes,
        };

        self.db
            .orders()
            .record_placement(&schema, position)
            .await
            .with_context(|| format!("Failed to insert order {} into DB", order_id_str))?;

        info!("Successfully indexed order from EVM");
        self.publish_order_statuses(&[order_id_str]).await?;
        Ok(())
    }

    async fn handle_order_cancelled(
        &self,
        event: OrderCancelledFilter,
        block_timestamp: u64,
    ) -> Result<()> {
        let block_timestamp = epoch_to_datetime(block_timestamp)?;
        info!(
            "Processing EVM OrderCancelled: {:?}",
            hex::encode(event.order_id)
        );
        let order_id = bytes16_to_uuid_string(event.order_id);
        let id_bson = mongodb::bson::to_bson(&order_id)?;
        self.require_order(&order_id).await?;

        let updated = self
            .db
            .orders()
            .update_order_status_by_id(&id_bson, OrderStatus::Cancelled, block_timestamp)
            .await
            .context("Failed to persist order cancellation")?;
        anyhow::ensure!(
            updated.matched_count == 1,
            "Missing cancelled order {}",
            order_id
        );
        self.publish_order_statuses(&[order_id]).await?;
        info!("Successfully marked order as cancelled");
        Ok(())
    }

    async fn handle_trade_matched(
        &self,
        event: TradeMatchedFilter,
        block_timestamp: u64,
    ) -> Result<()> {
        let block_timestamp = epoch_to_datetime(block_timestamp)?;
        let trade_hash = bytes16_to_uuid_string(event.trade_id);
        info!("Processing EVM TradeMatched: {:?}", trade_hash);

        let energy_f64 = event.energy.as_u64() as f64 / NODE_FLOAT_SCALING_FACTOR;
        let price_f64 = event.price.as_u64() as f64 / NODE_FLOAT_SCALING_FACTOR;

        let bid_hash_str = bytes16_to_uuid_string(event.bid_id);
        let offer_hash_str = bytes16_to_uuid_string(event.offer_id);
        self.require_order(&bid_hash_str).await?;
        self.require_order(&offer_hash_str).await?;
        let residual_bid_id = bytes16_to_optional_uuid(event.residual_bid_id);
        let residual_offer_id = bytes16_to_optional_uuid(event.residual_offer_id);
        // TradeMatched indexes match inclusion, not finality or Settlement market completion.
        let trade = DbTradeSchema {
            trade_uuid: trade_hash.clone(),
            status: TradeStatus::Matched,
            seller: self.resolve_actor(event.seller_id).await?,
            buyer: self.resolve_actor(event.buyer_id).await?,
            market_id: bytes16_to_uuid_string(event.market_id),
            creation_time: block_timestamp,
            offer_hash: offer_hash_str,
            bid_hash: bid_hash_str,
            residual_offer_id,
            residual_bid_id,
            parameters: TradeParameters {
                selected_energy_kWh: energy_f64,
                energy_rate: price_f64,
            },
            status_updated_at: None,
        };

        self.db
            .trades()
            .record_match(trade.clone(), block_timestamp)
            .await
            .with_context(|| format!("Failed to index trade {} into DB", trade_hash))?;

        for (order_id, residual) in [
            (&trade.bid_hash, trade.residual_bid_id.as_deref()),
            (&trade.offer_hash, trade.residual_offer_id.as_deref()),
        ] {
            self.db
                .orders()
                .mark_filled(order_id, residual.is_some(), block_timestamp)
                .await
                .with_context(|| {
                    format!(
                        "Failed to update order {} after match of trade {}",
                        order_id, trade_hash
                    )
                })?;
            if let Some(residual) = residual {
                self.db.orders().inherit_placement(order_id, residual).await?;
            }
        }

        info!("Trade persisted and orders updated.");

        // Publish only once the trade and both order status updates are persisted.
        self.publish_order_statuses(&[trade.bid_hash.clone(), trade.offer_hash.clone()])
            .await?;
        if let Some(publisher) = &self.event_publisher {
            publisher
                .publish_stored_trades(&[trade_hash])
                .await?;
        }

        Ok(())
    }

    async fn handle_penalty_recorded(
        &self,
        event: PenaltyRecordedFilter,
        block_timestamp: u64,
    ) -> Result<()> {
        let block_timestamp = epoch_to_datetime(block_timestamp)?;
        let trade_id = bytes16_to_uuid_string(event.trade_id);
        let actor_id = self.resolve_actor(event.penalized_actor_id).await?;
        let trade = self
            .db
            .trades()
            .find_one(mongodb::bson::doc! {"trade_uuid": &trade_id})
            .await?
            .ok_or_else(|| {
                UnresolvedEvent(format!(
                    "Penalty received before trade {trade_id} was indexed"
                ))
            })?;
        anyhow::ensure!(
            event.penalty_energy > 0
                && trade.market_id == bytes16_to_uuid_string(event.market_id)
                && (trade.buyer == actor_id || trade.seller == actor_id),
            "Penalty does not match trade {}",
            trade_id
        );
        self.db
            .trades()
            .mark_penalized(&trade_id, block_timestamp)
            .await?;
        info!("Indexed penalty for trade {}", trade_id);
        if let Some(publisher) = &self.event_publisher {
            publisher
                .publish_stored_trades(&[trade_id])
                .await?;
        }
        Ok(())
    }

    async fn handle_delivery_verified(
        &self,
        event: DeliveryVerifiedFilter,
        block_timestamp: u64,
    ) -> Result<()> {
        let block_timestamp = epoch_to_datetime(block_timestamp)?;
        let trade_id = bytes16_to_uuid_string(event.trade_id);
        let bid_id = bytes16_to_uuid_string(event.bid_id);
        let offer_id = bytes16_to_uuid_string(event.offer_id);
        let trade = self
            .db
            .trades()
            .find_one(mongodb::bson::doc! {"trade_uuid": &trade_id})
            .await?
            .ok_or_else(|| {
                UnresolvedEvent(format!(
                    "Verification received before trade {trade_id} was indexed"
                ))
            })?;
        if trade.bid_hash != bid_id || trade.offer_hash != offer_id {
            return Err(anyhow!(
                "Verification order IDs do not match trade {}",
                trade_id
            ));
        }
        anyhow::ensure!(
            matches!(
                trade.status,
                TradeStatus::Matched | TradeStatus::Executed | TradeStatus::Penalized
            ),
            "Cannot complete unconfirmed trade {}",
            trade_id
        );
        // Check both orders before writing, so malformed or incomplete projections
        // cannot complete one side of a trade. Retrying partial DB writes is safe.
        for order_id in [&bid_id, &offer_id] {
            let order = self.require_order(order_id).await?;
            anyhow::ensure!(
                matches!(
                    order.status,
                    OrderStatus::Filled | OrderStatus::PartiallyFilled | OrderStatus::Executed
                ),
                "Cannot complete unfilled order {}",
                order_id
            );
        }

        for order_id in [&bid_id, &offer_id] {
            self.db
                .orders()
                .mark_executed(order_id, block_timestamp)
                .await?;
        }
        self.db
            .trades()
            .mark_executed(&trade_id, block_timestamp)
            .await?;
        info!("Indexed delivery verification for trade {}", trade_id);
        self.publish_order_statuses(&[bid_id, offer_id]).await?;
        // PenaltyRecorded already published this trade's terminal verdict.
        if trade.status != TradeStatus::Penalized {
            if let Some(publisher) = &self.event_publisher {
                publisher
                    .publish_stored_trades(&[trade_id])
                    .await?;
            }
        }
        Ok(())
    }

    async fn handle_new_market_created(&self, event: NewMarketCreatedFilter) -> Result<()> {
        info!(
            "Processing EVM NewMarketCreated: {:?}",
            hex::encode(event.market_id)
        );

        let community = self.resolve_actor(event.community_id).await?;

        // Upsert by market_id so a replayed event is harmless.
        let market = MarketChainRecord {
            market_id: event.market_id,
            community_id: event.community_id,
            opening_time: event.opening_time,
            closing_time: event.closing_time,
            delivery_start_time: event.delivery_start_time,
            delivery_end_time: event.delivery_end_time,
            market_type: event.market_type,
            matching_algorithm: event.matching_algorithm,
            created_at: event.created_at,
        }
        .into_schema(community)?;
        let market = self.db.markets().upsert(market).await?;

        info!("Market persisted.");

        // Publish only once the market is persisted.
        if let Some(publisher) = &self.event_publisher {
            let created_at = market.created_at;
            let market = EwdsMarketDto::try_from(market)
                .context("Failed to convert the market for its market.event")?;
            publisher
                .publish_market_event(vec![market], created_at)
                .await?;
        }

        Ok(())
    }

    async fn handle_market_clearing(
        &self,
        event: MarketClearingFilter,
        meta: LogMeta,
        block_timestamp: u64,
    ) -> Result<()> {
        let block_timestamp = epoch_to_datetime(block_timestamp)?;
        info!(
            "Processing EVM MarketClearing: {:?}",
            hex::encode(event.market_id)
        );

        let clearing_status = ClearingStatus::from_evm(event.clearing_status)
            .ok_or_else(|| anyhow!("invalid clearing status byte: {}", event.clearing_status))?;

        let clearing_result = ClearingResultSchema {
            market_id: bytes16_to_uuid_string(event.market_id),
            clearing_status,
            no_bid_reason: None,
            clearing_price: scaled_u256_to_f64(event.clearing_price),
            total_supply: scaled_u256_to_f64(event.total_supply),
            total_demand: scaled_u256_to_f64(event.total_demand),
            traded_quantity: scaled_u256_to_f64(event.traded_quantity),
            num_trades: event.num_trades,
            tx_hash: format!("{:?}", meta.transaction_hash),
            clearing_time: block_timestamp,
        };

        // A submitMatches transaction can emit several clearing logs, even for the same market.
        self.db
            .clearing_results()
            .update_one(
                doc! {"_id": format!("{:?}:{}", meta.transaction_hash, meta.log_index)},
                doc! {"$setOnInsert": bson::to_document(&clearing_result)?},
            )
            .upsert(true)
            .await
            .with_context(|| {
                format!(
                    "Failed to index clearing result for market {}",
                    clearing_result.market_id
                )
            })?;

        info!("Market clearing result saved.");

        if let Some(publisher) = &self.event_publisher {
            publisher
                .publish_clearing_result_event(vec![clearing_result])
                .await?;
        }
        Ok(())
    }
}

fn bytes16_to_optional_uuid(value: [u8; 16]) -> Option<String> {
    if value == [0u8; 16] {
        None
    } else {
        Some(bytes16_to_uuid_string(value))
    }
}
