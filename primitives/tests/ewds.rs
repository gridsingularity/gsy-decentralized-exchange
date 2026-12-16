use chrono::{DateTime, Utc};
use primitives::db_api_schema::{
    grid_topology::EnergyCommunitySchema,
    ids::IdMappingSchema,
    market::{MarketSchema, MarketType, MatchingAlgorithm},
    orders::{DbAttributes, DbOrderSchema, DbRequirements, EnergyType, OrderEnum, OrderStatus},
    profiles::{MeasurementSchema, TimeseriesSchema},
    trades::{
        ClearingResultSchema, ClearingStatus, DbTradeSchema, NoBidReason, TradeParameters,
        TradeStatus,
    },
};
use primitives::ewds::dto::{
    energy_type_from_ewds, energy_type_to_ewds, EwdsClearingResultDto, EwdsCommunityDto,
    EwdsEventEnvelope, EwdsFacilityDto, EwdsMarketDto, EwdsMeasurementDto, EwdsOrderDto,
    EwdsRequestEnvelope, EwdsSiteDto, EwdsTradeDto, IdMappingDto, TimeseriesDto,
};
use primitives::ewds::{
    empty_response_grace_elapsed, event_retry_delay_ms, invalid_event, is_invalid_event,
    is_rate_limited_response, is_transient_gateway_response, parse_batch,
    parse_gateway_delivery_summary, select_response_data, EwdsEventTopicConfig, EwdsEventType,
    EwdsOperation, EwdsTopicConfig, EwdsTopicPair,
};
use primitives::utils::{epoch_to_datetime, epoch_to_rfc3339};
use serde_json::{json, Value};
use std::str::FromStr;
use std::time::Instant;

#[cfg(test)]
mod tests {
    use super::*;

    fn ts(epoch_secs: u64) -> DateTime<Utc> {
        epoch_to_datetime(epoch_secs).unwrap()
    }

    /// A time field as MongoDB stores it.
    fn bson_date(epoch_secs: i64) -> bson::Bson {
        bson::Bson::DateTime(bson::DateTime::from_millis(epoch_secs * 1000))
    }

    #[test]
    fn community_conversion_round_trips_through_ewds_dto() {
        let expected = EnergyCommunitySchema {
            community_id: "a5657b6e-b0b2-46ee-87d6-1e29470339a7".to_string(),
            community_name: "Test community".to_string(),
            sites: vec!["site-id".to_string()],
            valid_from: DateTime::UNIX_EPOCH,
            valid_until: None,
        };

        let dto = EwdsCommunityDto::from(expected.clone());
        let serialized = serde_json::to_value(&dto).unwrap();

        assert_eq!(
            serialized.get("communityId").and_then(Value::as_str),
            Some(expected.community_id.as_str())
        );
        assert_eq!(EnergyCommunitySchema::try_from(dto).unwrap(), expected);
    }

    fn order() -> DbOrderSchema {
        DbOrderSchema {
            order_id: "order-id".to_string(),
            status: OrderStatus::Submitted,
            status_updated_at: None,
            order_type: OrderEnum::Bid,
            market_id: "market-id".to_string(),
            time_slot: ts(10),
            creation_time: ts(9),
            energy_kWh: 4.5,
            energy_rate: 20.0,
            created_by: "actor-id".to_string(),
            requirements: Some(DbRequirements {
                trading_partner_id: Some("partner-id".to_string()),
                energy_type: Some(EnergyType::Green),
                preferred_energy_rate: Some(12.0),
            }),
            attributes: None,
        }
    }

    #[test]
    fn order_status_timestamp_is_optional_for_legacy_records() {
        let expected = order();
        let stored = bson::to_document(&expected).unwrap();
        assert!(stored.get("status_updated_at").is_none());
        assert_eq!(
            bson::from_document::<DbOrderSchema>(stored).unwrap(),
            expected
        );

        let dto = EwdsOrderDto::from(expected.clone());
        assert_eq!(dto.updated_at, None);
        assert_eq!(dto.reject_reason, None);
        let mut wire = serde_json::to_value(dto).unwrap();
        wire.as_object_mut().unwrap().remove("updatedAt");
        wire.as_object_mut().unwrap().remove("rejectReason");
        let parsed: EwdsOrderDto = serde_json::from_value(wire).unwrap();
        assert_eq!(DbOrderSchema::try_from(parsed).unwrap(), expected);
    }

    #[test]
    fn stored_order_statuses_preserve_update_time_through_storage_and_ewds() {
        for order_type in [OrderEnum::Bid, OrderEnum::Offer] {
            for (status, wire_status) in [
                (OrderStatus::Submitted, "submitted"),
                (OrderStatus::PartiallyFilled, "partially_filled"),
                (OrderStatus::Filled, "filled"),
                (OrderStatus::Cancelled, "cancelled"),
                (OrderStatus::Expired, "expired"),
                (OrderStatus::Executed, "executed"),
            ] {
                let mut expected = order();
                expected.order_type = order_type.clone();
                expected.status = status;
                expected.status_updated_at = Some(ts(1_234));

                let stored = bson::to_document(&expected).unwrap();
                assert_eq!(stored.get("status_updated_at"), Some(&bson_date(1_234)));
                let parsed: DbOrderSchema = bson::from_document(stored).unwrap();
                assert_eq!(parsed, expected);

                let wire = serde_json::to_value(EwdsOrderDto::from(parsed)).unwrap();
                assert_eq!(wire["orderStatus"], wire_status);
                assert_eq!(wire["updatedAt"], epoch_to_rfc3339(1_234));
                let dto: EwdsOrderDto = serde_json::from_value(wire).unwrap();
                assert_eq!(DbOrderSchema::try_from(dto).unwrap(), expected);
            }
        }
    }

    #[test]
    fn rejection_notification_preserves_status_and_reason() {
        let mut dto = EwdsOrderDto::from(order());
        dto.order_status = "rejected".to_string();
        dto.reject_reason = Some("Market is closed".to_string());
        let wire = serde_json::to_value(dto).unwrap();
        assert_eq!(wire["orderStatus"], "rejected");
        assert_eq!(wire["rejectReason"], "Market is closed");
        let parsed: EwdsOrderDto = serde_json::from_value(wire).unwrap();
        assert_eq!(parsed.order_status, "rejected");
        assert_eq!(parsed.reject_reason.as_deref(), Some("Market is closed"));
    }

    #[test]
    fn order_topic_contract_distinguishes_submissions_from_status_notifications() {
        let schema: Value = serde_json::from_str(include_str!(
            "../../schemas/ewds/intelligent/int.order.event.v1.json"
        ))
        .unwrap();
        assert_eq!(
            schema["properties"]["eventType"]["enum"],
            json!(["order.event", "orderStatus.event"])
        );
        // Submissions and status notifications share the schema but not the topic, so the
        // community client never receives its own rejections.
        let topics = EwdsEventTopicConfig::default();
        assert_eq!(
            topics.for_event_type(EwdsEventType::Order),
            "newOrdersEvent"
        );
        assert_eq!(
            topics.for_event_type(EwdsEventType::OrderStatus),
            "orderEvent"
        );
        for status in [
            "submitted",
            "partially_filled",
            "filled",
            "cancelled",
            "expired",
            "rejected",
            "executed",
        ] {
            let mut dto = EwdsOrderDto::from(order());
            dto.order_status = status.to_string();
            dto.updated_at = Some(epoch_to_rfc3339(1_234));
            dto.reject_reason = (status == "rejected").then(|| "MarketClosed".to_string());
            let event = EwdsEventEnvelope {
                event_id: format!("status-{}", status),
                event_type: EwdsEventType::OrderStatus,
                occurred_at: epoch_to_rfc3339(1_234),
                data: vec![dto],
            };
            let wire = serde_json::to_value(event).unwrap();
            assert_eq!(wire["eventType"], "orderStatus.event");
            assert_eq!(wire["data"][0]["orderStatus"], status);
            let parsed: EwdsEventEnvelope<Vec<EwdsOrderDto>> =
                serde_json::from_value(wire.clone()).unwrap();
            assert_eq!(parsed.event_type, EwdsEventType::OrderStatus);
            assert_eq!(serde_json::to_value(parsed).unwrap(), wire);
        }
    }

    #[test]
    fn invalid_order_status_timestamp_is_rejected() {
        let mut dto = EwdsOrderDto::from(order());
        dto.updated_at = Some("not-a-timestamp".to_string());
        assert!(DbOrderSchema::try_from(dto).is_err());
    }

    #[test]
    fn db_to_ewds_maps_fields() {
        let dto = EwdsOrderDto::from(order());

        assert_eq!(dto.order_id, "order-id");
        assert_eq!(dto.market_id, "market-id");
        assert_eq!(dto.order_type, "bid");
        assert_eq!(dto.order_status, "submitted");
        assert_eq!(dto.time_slot, epoch_to_rfc3339(10));
        assert_eq!(dto.quantity, 4.5);
        assert_eq!(dto.price_limit, 20.0);
        assert_eq!(dto.preferred_energy_rate, Some(12.0));
        assert_eq!(dto.energy_source_preference.as_deref(), Some("GREEN"));
        assert_eq!(dto.energy_type, None);
        assert_eq!(dto.preferred_trading_partner.as_deref(), Some("partner-id"));
        assert_eq!(dto.created_by, "actor-id");
    }

    #[test]
    fn ewds_to_db_maps_fields() {
        let db = DbOrderSchema::try_from(EwdsOrderDto::from(order()))
            .expect("EWDS order should convert to DB schema");

        assert_eq!(db.order_id, "order-id");
        assert_eq!(db.market_id, "market-id");
        assert_eq!(db.order_type, OrderEnum::Bid);
        assert_eq!(db.status, OrderStatus::Submitted);
        assert_eq!(db.energy_kWh, 4.5);
        assert_eq!(db.energy_rate, 20.0);
        assert_eq!(db.created_by, "actor-id");

        // requirements rebuilt from energy_source_preference + preferred_trading_partner
        let req = db.requirements.expect("requirements present");
        assert_eq!(req.trading_partner_id.as_deref(), Some("partner-id"));
        assert_eq!(req.energy_type, Some(EnergyType::Green));
        assert_eq!(req.preferred_energy_rate, Some(12.0));

        assert_eq!(db.attributes, None);
    }

    #[test]
    fn offer_metadata_round_trips_through_ewds_dto() {
        let mut expected = order();
        expected.order_type = OrderEnum::Offer;
        expected.requirements = None;
        expected.attributes = Some(DbAttributes {
            energy_type: EnergyType::Pv,
        });

        let dto = EwdsOrderDto::from(expected.clone());
        assert_eq!(dto.preferred_trading_partner, None);
        assert_eq!(dto.energy_type.as_deref(), Some("PV"));
        assert_eq!(dto.energy_source_preference, None);
        assert_eq!(dto.preferred_energy_rate, None);

        let actual = DbOrderSchema::try_from(dto).expect("EWDS offer should convert to DB schema");
        assert_eq!(actual, expected);
    }

    #[test]
    fn offer_preferred_partner_round_trips_through_requirements() {
        let mut expected = order();
        expected.order_type = OrderEnum::Offer;
        expected.requirements = Some(DbRequirements {
            trading_partner_id: Some("partner-id".to_string()),
            energy_type: None,
            preferred_energy_rate: Some(12.0),
        });
        expected.attributes = Some(DbAttributes {
            energy_type: EnergyType::Pv,
        });

        let dto = EwdsOrderDto::from(expected.clone());
        assert_eq!(dto.order_type, "offer");
        assert_eq!(dto.preferred_trading_partner.as_deref(), Some("partner-id"));
        assert_eq!(dto.preferred_energy_rate, Some(12.0));
        assert_eq!(dto.energy_type.as_deref(), Some("PV"));

        let actual = DbOrderSchema::try_from(dto).expect("EWDS offer should convert to DB schema");
        assert_eq!(actual, expected);
    }

    #[test]
    fn preferred_partner_without_preferred_rate_round_trips_through_ewds_dto() {
        let mut expected = order();
        expected.order_type = OrderEnum::Offer;
        expected.requirements = Some(DbRequirements {
            trading_partner_id: Some("partner-id".to_string()),
            energy_type: None,
            preferred_energy_rate: None,
        });

        let dto = EwdsOrderDto::from(expected.clone());
        assert_eq!(dto.preferred_energy_rate, None);

        let actual = DbOrderSchema::try_from(dto).expect("EWDS offer should convert to DB schema");
        assert_eq!(actual, expected);
    }

    #[test]
    fn order_preferences_round_trip_without_inventing_rates() {
        for order_type in [OrderEnum::Bid, OrderEnum::Offer] {
            for partner in [None, Some("partner-id".to_string())] {
                for rate in [None, Some(12.0)] {
                    let mut expected = order();
                    expected.order_type = order_type.clone();
                    expected.requirements = if partner.is_some() || rate.is_some() {
                        Some(DbRequirements {
                            trading_partner_id: partner.clone(),
                            energy_type: None,
                            preferred_energy_rate: rate,
                        })
                    } else {
                        None
                    };

                    let json = serde_json::to_value(EwdsOrderDto::from(expected.clone())).unwrap();
                    assert_eq!(json["preferredTradingPartner"], serde_json::json!(partner));
                    assert_eq!(json.get("preferredEnergyRate").is_some(), rate.is_some());
                    let dto: EwdsOrderDto = serde_json::from_value(json).unwrap();
                    let actual = DbOrderSchema::try_from(dto).unwrap();

                    assert_eq!(actual, expected);
                }
            }
        }
    }

    #[test]
    fn energy_type_round_trips() {
        for et in [
            EnergyType::Green,
            EnergyType::Pv,
            EnergyType::Hydro,
            EnergyType::Biomass,
            EnergyType::Battery,
            EnergyType::None,
        ] {
            let s = energy_type_to_ewds(&et);
            assert_eq!(energy_type_from_ewds(s).unwrap(), et);
        }
    }

    #[test]
    fn unknown_energy_type_is_error() {
        assert!(energy_type_from_ewds("PLUTONIUM").is_err());
    }

    fn trade() -> DbTradeSchema {
        DbTradeSchema {
            trade_uuid: "trade-id".to_string(),
            status: TradeStatus::Settled,
            seller: "seller-id".to_string(),
            buyer: "buyer-id".to_string(),
            market_id: "market-id".to_string(),
            creation_time: ts(10),
            offer_hash: "offer-hash".to_string(),
            bid_hash: "bid-hash".to_string(),
            residual_offer_id: Some("res-offer".to_string()),
            residual_bid_id: Some("res-bid".to_string()),
            parameters: TradeParameters {
                selected_energy_kWh: 4.5,
                energy_rate: 12.0,
            },
            status_updated_at: None,
        }
    }

    #[test]
    fn db_to_ewds_trade_maps_fields() {
        let dto = EwdsTradeDto::from(trade());

        assert_eq!(dto.trade_id, "trade-id");
        assert_eq!(dto.market_id, "market-id");
        assert_eq!(dto.bid_id, "bid-hash");
        assert_eq!(dto.buyer_id, "buyer-id");
        assert_eq!(dto.residual_bid_id.as_deref(), Some("res-bid"));
        assert_eq!(dto.offer_id, "offer-hash");
        assert_eq!(dto.seller_id, "seller-id");
        assert_eq!(dto.residual_offer_id.as_deref(), Some("res-offer"));
        assert_eq!(dto.trade_status, "settled");
        assert_eq!(dto.trade_quantity, 4.5);
        assert_eq!(dto.trade_price, 12.0);
        assert_eq!(dto.timestamp, epoch_to_rfc3339(10));
    }

    #[test]
    fn ewds_to_db_trade_maps_fields() {
        let db = DbTradeSchema::try_from(EwdsTradeDto::from(trade()))
            .expect("EWDS trade should convert to DB schema");

        assert_eq!(db.trade_uuid, "trade-id");
        assert_eq!(db.status, TradeStatus::Settled);
        assert_eq!(db.seller, "seller-id");
        assert_eq!(db.buyer, "buyer-id");
        assert_eq!(db.market_id, "market-id");
        assert_eq!(db.creation_time, ts(10));
        assert_eq!(db.offer_hash, "offer-hash");
        assert_eq!(db.bid_hash, "bid-hash");
        assert_eq!(db.residual_offer_id.as_deref(), Some("res-offer"));
        assert_eq!(db.residual_bid_id.as_deref(), Some("res-bid"));
        assert_eq!(db.parameters.selected_energy_kWh, 4.5);
        assert_eq!(db.parameters.energy_rate, 12.0);
    }

    #[test]
    fn trade_round_trips() {
        let statuses = [
            (TradeStatus::Matched, "matched"),
            (TradeStatus::Executed, "executed"),
            (TradeStatus::Settled, "settled"),
            (TradeStatus::Penalized, "penalized"),
        ];
        let schema: Value = serde_json::from_str(include_str!(
            "../../schemas/ewds/intelligent/int.trade.schema.v1.json"
        ))
        .unwrap();
        assert_eq!(
            schema["properties"]["tradeStatus"]["enum"],
            json!(statuses.iter().map(|(_, name)| name).collect::<Vec<_>>())
        );
        for (status, name) in statuses {
            let mut expected = trade();
            expected.status = status;
            let stored = serde_json::to_value(&expected).unwrap();
            assert_eq!(stored["status"], name);
            assert_eq!(
                serde_json::from_value::<DbTradeSchema>(stored).unwrap(),
                expected
            );

            let mut dto = EwdsTradeDto::from(expected.clone());
            let wire = serde_json::to_value(&dto).unwrap();
            assert_eq!(wire["tradeStatus"], name);
            let parsed: EwdsTradeDto = serde_json::from_value(wire).unwrap();
            assert_eq!(DbTradeSchema::try_from(parsed).unwrap(), expected);

            dto.trade_status = name.to_ascii_uppercase();
            assert_eq!(DbTradeSchema::try_from(dto).unwrap(), expected);
        }
    }

    #[test]
    fn unsupported_trade_status_is_rejected() {
        for status in ["rejected", "REJECTED", "unknown"] {
            let mut stored = serde_json::to_value(trade()).unwrap();
            stored["status"] = json!(status);
            assert!(serde_json::from_value::<DbTradeSchema>(stored).is_err());

            let mut dto = EwdsTradeDto::from(trade());
            dto.trade_status = status.to_string();
            let error = DbTradeSchema::try_from(dto).unwrap_err();
            assert!(error.to_string().contains("unsupported EWDS trade status"));
        }
    }

    // ---- MeasurementDto tests ----

    fn measurement() -> MeasurementSchema {
        MeasurementSchema {
            facility_id: "facility-id".to_string(),
            community_uuid: "community-id".to_string(),
            time_slot: ts(900),
            creation_time: ts(910),
            energy_kwh: -1.5,
        }
    }

    #[test]
    fn measurement_round_trips() {
        let expected = measurement();
        let actual = MeasurementSchema::try_from(EwdsMeasurementDto::from(expected.clone()))
            .expect("round trip should succeed");
        assert_eq!(actual, expected);
    }

    #[test]
    fn measurement_with_epoch_time_slot_is_error() {
        let mut dto = EwdsMeasurementDto::from(measurement());
        dto.time_slot = "900".to_string();
        assert!(MeasurementSchema::try_from(dto).is_err());
    }

    #[test]
    fn measurement_dto_serializes_camel_case() {
        let serialized = serde_json::to_value(EwdsMeasurementDto::from(measurement())).unwrap();

        assert_eq!(
            serialized,
            json!({
                "facilityId": "facility-id",
                "communityUuid": "community-id",
                "timeSlot": epoch_to_rfc3339(900),
                "creationTime": epoch_to_rfc3339(910),
                "energyKwh": -1.5,
            })
        );
    }

    // ---- Event envelope tests ----

    #[test]
    fn event_envelope_parses_a_measurement_batch() {
        let event: EwdsEventEnvelope<Vec<EwdsMeasurementDto>> = serde_json::from_value(json!({
            "eventId": "7d3f7a52-0c5e-4a8e-9a57-2b8f5f3f7e10",
            "eventType": "measurements.event",
            "occurredAt": "2026-09-29T10:16:02Z",
            "data": [{
                "facilityId": "facility-id",
                "communityUuid": "community-id",
                "timeSlot": "1970-01-01T00:15:00Z",
                "creationTime": "1970-01-01T00:15:10Z",
                "energyKwh": -1.5,
            }],
        }))
        .unwrap();

        assert_eq!(event.event_id, "7d3f7a52-0c5e-4a8e-9a57-2b8f5f3f7e10");
        assert_eq!(event.event_type, EwdsEventType::Measurements);
        assert_eq!(event.occurred_at, "2026-09-29T10:16:02Z");
        let measurements = event
            .data
            .into_iter()
            .map(MeasurementSchema::try_from)
            .collect::<Result<Vec<_>, _>>()
            .unwrap();
        assert_eq!(measurements, vec![measurement()]);
    }

    #[test]
    fn event_envelopes_carry_facility_and_site_dtos() {
        let facility_event: EwdsEventEnvelope<Vec<EwdsFacilityDto>> =
            serde_json::from_value(json!({
                "eventId": "facility-event",
                "eventType": "facility.event",
                "occurredAt": "2026-09-29T10:16:02Z",
                "data": [{
                    "facility_id": "facility-id",
                    "facility_name": "Facility",
                    "site_id": "site-name",
                    "owner_id": "owner-id",
                }],
            }))
            .unwrap();
        assert_eq!(facility_event.event_type, EwdsEventType::Facility);
        assert_eq!(
            facility_event.data,
            vec![EwdsFacilityDto {
                facility_id: "facility-id".to_string(),
                facility_name: "Facility".to_string(),
                site_id: "site-name".to_string(),
                owner_id: "owner-id".to_string(),
                valid_from: None,
                valid_until: None,
            }]
        );

        let site_event: EwdsEventEnvelope<Vec<EwdsSiteDto>> = serde_json::from_value(json!({
            "eventId": "site-event",
            "eventType": "site.event",
            "occurredAt": "2026-09-29T10:16:02Z",
            "data": [{
                "site_id": "site-id",
                "site_name": "site-name",
                "site_description": "Main building",
                "facilities": ["facility-id"],
            }],
        }))
        .unwrap();
        assert_eq!(site_event.event_type, EwdsEventType::Site);
        assert_eq!(
            site_event.data,
            vec![EwdsSiteDto {
                site_id: "site-id".to_string(),
                site_name: "site-name".to_string(),
                site_description: "Main building".to_string(),
                facilities: vec!["facility-id".to_string()],
                valid_from: None,
                valid_until: None,
            }]
        );
    }

    #[test]
    fn event_envelope_parses_an_order_batch() {
        let event: EwdsEventEnvelope<Vec<EwdsOrderDto>> = serde_json::from_value(json!({
            "eventId": "order-event",
            "eventType": "order.event",
            "occurredAt": "2026-09-30T09:40:13Z",
            "data": [
                {
                    "orderId": "3f2c6d1e-8a4b-4c7d-9e2f-1a5b6c7d8e9f",
                    "marketId": "0x5b0f3c2a9d8e7f6a5b4c3d2e1f0a9b8c",
                    "orderType": "bid",
                    "orderStatus": "submitted",
                    "timeSlot": "2026-09-30T10:00:00Z",
                    "quantity": 1.5,
                    "priceLimit": 0.3,
                    "createdBy": "owner-1",
                    "creationTime": "2026-09-30T09:40:12Z",
                    "energySourcePreference": "GREEN",
                    "preferredTradingPartner": "owner-2",
                    "preferredEnergyRate": 0.25,
                },
                {
                    "orderId": "9a1b2c3d-4e5f-4a6b-8c7d-0e1f2a3b4c5d",
                    "marketId": "0x5b0f3c2a9d8e7f6a5b4c3d2e1f0a9b8c",
                    "orderType": "offer",
                    "orderStatus": "submitted",
                    "timeSlot": "2026-09-30T10:00:00Z",
                    "quantity": 2.0,
                    "priceLimit": 0.2,
                    "createdBy": "owner-2",
                    "creationTime": "2026-09-30T09:40:12Z",
                },
            ],
        }))
        .unwrap();

        assert_eq!(event.event_type, EwdsEventType::Order);
        let orders = event
            .data
            .into_iter()
            .map(DbOrderSchema::try_from)
            .collect::<Result<Vec<_>, _>>()
            .unwrap();
        assert_eq!(orders.len(), 2);

        let bid = &orders[0];
        assert_eq!(bid.order_id, "3f2c6d1e-8a4b-4c7d-9e2f-1a5b6c7d8e9f");
        assert_eq!(bid.order_type, OrderEnum::Bid);
        assert_eq!(bid.time_slot, ts(1_790_762_400));
        assert_eq!(bid.creation_time, ts(1_790_761_212));
        assert_eq!(bid.energy_kWh, 1.5);
        assert_eq!(bid.energy_rate, 0.3);
        assert_eq!(bid.created_by, "owner-1");
        assert_eq!(
            bid.requirements,
            Some(DbRequirements {
                trading_partner_id: Some("owner-2".to_string()),
                energy_type: Some(EnergyType::Green),
                preferred_energy_rate: Some(0.25),
            })
        );

        let offer = &orders[1];
        assert_eq!(offer.order_type, OrderEnum::Offer);
        assert_eq!(offer.energy_kWh, 2.0);
        assert_eq!(offer.created_by, "owner-2");
        assert_eq!(offer.requirements, None);
        assert_eq!(offer.attributes, None);
    }

    // ---- ClearingResultDto tests ----

    fn clearing_result() -> ClearingResultSchema {
        ClearingResultSchema {
            market_id: "market-id".to_string(),
            clearing_status: ClearingStatus::Final,
            no_bid_reason: None,
            clearing_price: 15.0,
            total_supply: 100.0,
            total_demand: 80.0,
            traded_quantity: 75.0,
            num_trades: 3,
            tx_hash: "0xabc".to_string(),
            clearing_time: ts(42),
        }
    }

    #[test]
    fn db_to_ewds_clearing_maps_fields() {
        let dto = EwdsClearingResultDto::from(clearing_result());

        assert_eq!(dto.market_id, "market-id");
        assert_eq!(dto.clearing_status, "final");
        assert_eq!(dto.no_bid_reason, None);
        assert_eq!(dto.clearing_price, 15.0);
        assert_eq!(dto.total_supply, 100.0);
        assert_eq!(dto.total_demand, 80.0);
        assert_eq!(dto.trade_quantity, 75.0); // traded_quantity -> trade_quantity
        assert_eq!(dto.num_trades, 3);
        assert_eq!(dto.tx_hash, "0xabc");
        assert_eq!(dto.created_at, epoch_to_rfc3339(42)); // clearing_time -> created_at
    }

    #[test]
    fn ewds_to_db_clearing_maps_fields() {
        let db = ClearingResultSchema::try_from(EwdsClearingResultDto::from(clearing_result()))
            .expect("EWDS clearing result should convert to DB schema");

        assert_eq!(db.market_id, "market-id");
        assert_eq!(db.clearing_status, ClearingStatus::Final);
        assert_eq!(db.no_bid_reason, None);
        assert_eq!(db.clearing_price, 15.0);
        assert_eq!(db.total_supply, 100.0);
        assert_eq!(db.total_demand, 80.0);
        assert_eq!(db.traded_quantity, 75.0);
        assert_eq!(db.num_trades, 3);
        assert_eq!(db.tx_hash, "0xabc");
        assert_eq!(db.clearing_time, ts(42));
    }

    #[test]
    fn clearing_result_round_trips() {
        let expected = clearing_result();
        let actual = ClearingResultSchema::try_from(EwdsClearingResultDto::from(expected.clone()))
            .expect("round trip should succeed");
        assert_eq!(actual, expected);
    }

    #[test]
    fn clearing_result_no_bid_round_trips() {
        let mut expected = clearing_result();
        expected.clearing_status = ClearingStatus::NoBid;
        expected.no_bid_reason = Some(NoBidReason::HardConstraints);

        let dto = EwdsClearingResultDto::from(expected.clone());
        assert_eq!(dto.clearing_status, "no_bid");
        assert_eq!(dto.no_bid_reason.as_deref(), Some("hard_constraints"));

        let actual = ClearingResultSchema::try_from(dto).expect("round trip should succeed");
        assert_eq!(actual, expected);
    }

    #[test]
    fn clearing_status_round_trips() {
        for status in [
            ClearingStatus::Final,
            ClearingStatus::Partial,
            ClearingStatus::Rejected,
            ClearingStatus::NoBid,
        ] {
            let dto = EwdsClearingResultDto::from(ClearingResultSchema {
                clearing_status: status.clone(),
                ..clearing_result()
            });
            let parsed = ClearingStatus::from_str(&dto.clearing_status).unwrap();
            assert_eq!(parsed, status);
        }
    }

    #[test]
    fn no_bid_reason_round_trips() {
        for reason in [
            NoBidReason::InvalidInputs,
            NoBidReason::StaleInput,
            NoBidReason::HardConstraints,
            NoBidReason::PolicyUnavailable,
            NoBidReason::DeadlineMissed,
            NoBidReason::Timeout,
            NoBidReason::OperatorDisabled,
            NoBidReason::MarketReject,
        ] {
            let mut src = clearing_result();
            src.clearing_status = ClearingStatus::NoBid;
            src.no_bid_reason = Some(reason.clone());

            let dto = EwdsClearingResultDto::from(src);
            let back = ClearingResultSchema::try_from(dto).unwrap();
            assert_eq!(back.no_bid_reason, Some(reason));
        }
    }

    #[test]
    fn unknown_clearing_status_is_error() {
        assert!(ClearingStatus::from_str("liquidated").is_err());
    }

    #[test]
    fn unknown_no_bid_reason_is_error() {
        assert!(NoBidReason::from_str("gremlins").is_err());
    }

    /// A market as the off-chain storage stores it: UUIDv4 market ID and dates.
    fn market() -> MarketSchema {
        MarketSchema {
            market_id: "cccccccc-cccc-4ccc-8ccc-cccccccccccc".to_string(),
            community_id: "11111111-1111-4111-8111-111111111111".to_string(),
            opening_time: ts(1_700_000_000),
            closing_time: ts(1_700_001_800),
            delivery_start_time: ts(1_700_001_800),
            delivery_end_time: ts(1_700_002_700),
            market_type: MarketType::Settlement,
            matching_algorithm: MatchingAlgorithm::PayAsClear,
            created_at: ts(1_699_999_000),
        }
    }

    #[test]
    fn market_dto_uses_a_uuid_market_id_and_rfc3339_times() {
        let json = serde_json::to_value(EwdsMarketDto::try_from(market()).unwrap()).unwrap();

        assert_eq!(
            json,
            json!({
                "marketId": "cccccccc-cccc-4ccc-8ccc-cccccccccccc",
                "communityId": "11111111-1111-4111-8111-111111111111",
                "openingTime": epoch_to_rfc3339(1_700_000_000),
                "closingTime": epoch_to_rfc3339(1_700_001_800),
                "deliveryStartTime": epoch_to_rfc3339(1_700_001_800),
                "deliveryEndTime": epoch_to_rfc3339(1_700_002_700),
                "marketType": "settlement",
                "matchingAlgorithm": "pay_as_clear",
                "createdAt": epoch_to_rfc3339(1_699_999_000),
            })
        );
    }

    #[test]
    fn market_round_trip_preserves_schema() {
        let src = market();
        let back = MarketSchema::try_from(EwdsMarketDto::try_from(src.clone()).unwrap()).unwrap();
        assert_eq!(back, src);
    }

    #[test]
    fn market_dto_accepts_uppercase_uuid_market_id() {
        let dto = EwdsMarketDto {
            market_id: "CCCCCCCC-CCCC-4CCC-8CCC-CCCCCCCCCCCC".to_string(),
            ..EwdsMarketDto::try_from(market()).unwrap()
        };
        assert_eq!(MarketSchema::try_from(dto).unwrap(), market());
    }

    #[test]
    fn market_dto_rejects_invalid_ids_and_times() {
        let invalid_id = MarketSchema {
            market_id: "market-id".to_string(),
            ..market()
        };
        assert!(EwdsMarketDto::try_from(invalid_id).is_err());

        let dto = EwdsMarketDto::try_from(market()).unwrap();
        let invalid_dto_id = EwdsMarketDto {
            market_id: "market-id".to_string(),
            ..dto.clone()
        };
        assert!(MarketSchema::try_from(invalid_dto_id).is_err());
        let epoch_dto_time = EwdsMarketDto {
            opening_time: "00000000001700000000".to_string(),
            ..dto
        };
        assert!(MarketSchema::try_from(epoch_dto_time).is_err());
    }

    #[test]
    fn markets_query_operation_wire_name() {
        assert_eq!(EwdsOperation::MarketsQuery.as_str(), "markets.query");
        assert_eq!(
            serde_json::to_value(EwdsOperation::MarketsQuery).unwrap(),
            serde_json::json!("markets.query")
        );
        assert!(EwdsOperation::ALL.contains(&EwdsOperation::MarketsQuery));
    }

    #[test]
    fn event_types_map_to_their_topics() {
        let topics = EwdsEventTopicConfig::default();
        let expected = [
            "tradeEvent",
            "clearingResultEvent",
            "marketEvent",
            "measurements",
            "facilityEvent",
            "siteEvent",
            "communityEvent",
            "newOrdersEvent",
            "orderEvent",
        ];
        assert_eq!(EwdsEventType::ALL.len(), expected.len());
        for (event_type, topic) in EwdsEventType::ALL.into_iter().zip(expected) {
            assert_eq!(topics.for_event_type(event_type), topic);
        }
    }

    #[test]
    fn operations_map_to_their_topic_pairs() {
        let topics = EwdsTopicConfig::default();

        assert_eq!(
            topics.for_operation(EwdsOperation::OrdersQuery),
            &EwdsTopicPair {
                request: "ordersQuery".to_string(),
                response: "ordersQueryResponse".to_string(),
            }
        );
        assert_eq!(
            topics.for_operation(EwdsOperation::TradesQuery),
            &EwdsTopicPair {
                request: "tradesQuery".to_string(),
                response: "tradesQueryResponse".to_string(),
            }
        );
        assert_eq!(
            topics.for_operation(EwdsOperation::MeasurementsQuery),
            &EwdsTopicPair {
                request: "measurementsQuery".to_string(),
                response: "measurementsQueryResponse".to_string(),
            }
        );
        assert_eq!(
            topics.for_operation(EwdsOperation::CommunitiesQuery),
            &EwdsTopicPair {
                request: "communitiesQuery".to_string(),
                response: "communitiesQueryResponse".to_string(),
            }
        );
    }

    #[test]
    fn event_types_serialize_to_their_wire_names() {
        let wire_names = [
            "trade.event",
            "clearingResult.event",
            "market.event",
            "measurements.event",
            "facility.event",
            "site.event",
            "community.event",
            "order.event",
            "orderStatus.event",
        ];
        assert_eq!(EwdsEventType::ALL.len(), wire_names.len());
        for (event_type, wire_name) in EwdsEventType::ALL.into_iter().zip(wire_names) {
            assert_eq!(event_type.as_str(), wire_name);
            assert_eq!(event_type.to_string(), wire_name);
            assert_eq!(
                serde_json::to_value(event_type).unwrap(),
                serde_json::json!(wire_name)
            );
            assert_eq!(
                serde_json::from_value::<EwdsEventType>(serde_json::json!(wire_name)).unwrap(),
                event_type
            );
        }
    }

    #[test]
    fn communities_query_round_trips_through_the_request_envelope() {
        let envelope = EwdsRequestEnvelope {
            request_id: "request-id".to_string(),
            operation: EwdsOperation::CommunitiesQuery,
            payload: Value::Object(Default::default()),
        };

        let serialized = serde_json::to_string(&envelope).unwrap();
        let deserialized: EwdsRequestEnvelope = serde_json::from_str(&serialized).unwrap();

        assert_eq!(deserialized.operation, EwdsOperation::CommunitiesQuery);
    }

    #[test]
    fn recognizes_client_gateway_wrapped_rate_limit() {
        let body = r#"{
            "err": {
                "code": "MB::ERROR",
                "reason": "Request failed with status code 429"
            },
            "statusCode": 400
        }"#;

        assert!(is_rate_limited_response(
            reqwest::StatusCode::BAD_REQUEST,
            body
        ));
    }

    #[test]
    fn does_not_treat_an_unrelated_bad_request_as_rate_limit() {
        assert!(!is_rate_limited_response(
            reqwest::StatusCode::BAD_REQUEST,
            r#"{"reason":"Channel not found","statusCode":400}"#
        ));
    }

    #[test]
    fn recognizes_transient_gateway_failures() {
        assert!(is_transient_gateway_response(
            reqwest::StatusCode::INTERNAL_SERVER_ERROR,
            ""
        ));
        assert!(is_transient_gateway_response(
            reqwest::StatusCode::BAD_REQUEST,
            r#"{"reason":"Timeout or no response waiting for NATS JetStream server"}"#
        ));
    }

    #[test]
    fn does_not_treat_an_unrelated_bad_request_as_transient() {
        assert!(!is_transient_gateway_response(
            reqwest::StatusCode::BAD_REQUEST,
            r#"{"reason":"Channel not found","statusCode":400}"#
        ));
    }

    #[test]
    fn parses_gateway_recipient_delivery_summary() {
        let summary =
            parse_gateway_delivery_summary(r#"{"recipients":{"failed":0,"sent":8,"total":8}}"#)
                .unwrap();

        assert_eq!(summary.sent, 8);
        assert_eq!(summary.failed, 0);
        assert_eq!(summary.total, 8);
    }

    #[test]
    fn identifies_gateway_response_with_no_delivered_recipients() {
        let summary =
            parse_gateway_delivery_summary(r#"{"recipients":{"failed":8,"sent":0,"total":8}}"#)
                .unwrap();

        assert_eq!(summary.sent, 0);
        assert_eq!(summary.failed, summary.total);
    }

    #[test]
    fn defers_empty_response_and_selects_later_data() {
        let mut empty_response_seen_at = None;

        assert!(
            select_response_data::<u8>(Vec::new(), &mut empty_response_seen_at, 10_000).is_none()
        );
        assert!(empty_response_seen_at.is_some());
        assert_eq!(
            select_response_data(vec![1u8], &mut empty_response_seen_at, 10_000),
            Some(vec![1u8])
        );
    }

    #[test]
    fn completes_empty_response_after_grace_period() {
        assert!(empty_response_grace_elapsed(Some(Instant::now()), 0));
        assert!(!empty_response_grace_elapsed(None, 0));
    }

    #[test]
    fn event_retry_delay_doubles_up_to_five_minutes() {
        assert_eq!(event_retry_delay_ms(2_000, 1), 2_000);
        assert_eq!(event_retry_delay_ms(2_000, 2), 4_000);
        assert_eq!(event_retry_delay_ms(2_000, 4), 16_000);
        assert_eq!(event_retry_delay_ms(2_000, 10), 300_000);
        assert_eq!(event_retry_delay_ms(2_000, 100), 300_000);
    }

    #[test]
    fn invalid_event_mark_survives_further_context() {
        let error = invalid_event(anyhow::anyhow!("bad data")).context("handling event e-1");

        assert!(is_invalid_event(&error));
        assert!(!is_invalid_event(&anyhow::anyhow!("database unavailable")));
    }

    #[test]
    fn parse_batch_marks_bad_data_as_invalid_event() {
        let error = parse_batch(json!({"not": "a list"}), |item: Value| Ok(item)).unwrap_err();
        assert!(is_invalid_event(&error));

        let error = parse_batch(json!([1]), |_: Value| -> anyhow::Result<()> {
            Err(anyhow::anyhow!("rejected"))
        })
        .unwrap_err();
        assert!(is_invalid_event(&error));
    }

    #[test]
    fn guarantees_of_origin_query_operation_wire_name_and_prefix() {
        let operation = EwdsOperation::GuaranteesOfOriginQuery;
        assert_eq!(operation.as_str(), "guarantees_of_origin.query");
        assert_eq!(operation.request_id_prefix(), "guarantees_of_origin-query");
        assert_eq!(
            serde_json::to_value(operation).unwrap(),
            serde_json::json!("guarantees_of_origin.query")
        );
        assert_eq!(
            serde_json::from_value::<EwdsOperation>(serde_json::json!(
                "guarantees_of_origin.query"
            ))
            .unwrap(),
            operation
        );
        assert!(EwdsOperation::ALL.contains(&operation));
    }

    #[test]
    fn facility_validation_operation_and_default_topics() {
        let operation = EwdsOperation::FacilitiesValidate;
        assert_eq!(operation.as_str(), "facilities.validate");
        assert_eq!(operation.request_id_prefix(), "facilities-validate");
        assert_eq!(
            serde_json::to_value(operation).unwrap(),
            json!("facilities.validate")
        );
        assert_eq!(
            serde_json::from_value::<EwdsOperation>(json!("facilities.validate")).unwrap(),
            operation
        );
        assert!(EwdsOperation::ALL.contains(&operation));
        let topics = EwdsTopicConfig::default();
        let pair = topics.for_operation(operation);
        assert_eq!(pair.request, "facilitiesValidate");
        assert_eq!(pair.response, "facilitiesValidateResponse");
    }

    #[test]
    fn facility_validation_topics_follow_env() {
        std::env::set_var(
            "EWDS_FACILITIES_VALIDATION_REQUEST_TOPIC",
            "facilitiesValidateTest",
        );
        std::env::set_var(
            "EWDS_FACILITIES_VALIDATION_RESPONSE_TOPIC",
            "facilitiesValidateTestResponse",
        );
        let topics = EwdsTopicConfig::from_env();
        std::env::remove_var("EWDS_FACILITIES_VALIDATION_REQUEST_TOPIC");
        std::env::remove_var("EWDS_FACILITIES_VALIDATION_RESPONSE_TOPIC");
        let pair = topics.for_operation(EwdsOperation::FacilitiesValidate);
        assert_eq!(pair.request, "facilitiesValidateTest");
        assert_eq!(pair.response, "facilitiesValidateTestResponse");
    }

    #[test]
    fn every_operation_is_in_all_exactly_once() {
        for operation in EwdsOperation::ALL {
            assert_eq!(
                EwdsOperation::ALL
                    .iter()
                    .filter(|candidate| **candidate == operation)
                    .count(),
                1,
                "{} listed more than once",
                operation
            );
        }
    }

    #[test]
    fn guarantees_of_origin_default_topics() {
        let topics = EwdsTopicConfig::default();
        let pair = topics.for_operation(EwdsOperation::GuaranteesOfOriginQuery);
        assert_eq!(pair.request, "guaranteesOfOriginQuery");
        assert_eq!(pair.response, "guaranteesOfOriginQueryResponse");
    }

    #[test]
    fn guarantees_of_origin_topics_follow_env() {
        std::env::set_var(
            "EWDS_GUARANTEES_OF_ORIGIN_REQUEST_TOPIC",
            "guaranteesOfOriginQueryTest",
        );
        std::env::set_var(
            "EWDS_GUARANTEES_OF_ORIGIN_RESPONSE_TOPIC",
            "guaranteesOfOriginQueryTestResponse",
        );
        let topics = EwdsTopicConfig::from_env();
        std::env::remove_var("EWDS_GUARANTEES_OF_ORIGIN_REQUEST_TOPIC");
        std::env::remove_var("EWDS_GUARANTEES_OF_ORIGIN_RESPONSE_TOPIC");

        let pair = topics.for_operation(EwdsOperation::GuaranteesOfOriginQuery);
        assert_eq!(pair.request, "guaranteesOfOriginQueryTest");
        assert_eq!(pair.response, "guaranteesOfOriginQueryTestResponse");
    }

    #[test]
    fn trade_status_updated_at_is_optional_in_storage() {
        // Omitted when unset.
        let stored = bson::to_document(&trade()).unwrap();
        assert!(stored.get("status_updated_at").is_none());

        // A pre-existing document without the field still deserializes.
        let db: DbTradeSchema = bson::from_document(stored).unwrap();
        assert_eq!(db.status_updated_at, None);

        // A set value round-trips as a date under its snake_case storage name.
        let mut executed = trade();
        executed.status = TradeStatus::Executed;
        executed.status_updated_at = Some(ts(1_234));
        let stored = bson::to_document(&executed).unwrap();
        assert_eq!(stored.get("status_updated_at"), Some(&bson_date(1_234)));
        let parsed: DbTradeSchema = bson::from_document(stored).unwrap();
        assert_eq!(parsed.status_updated_at, Some(ts(1_234)));
    }

    /// Every stored time field is written to MongoDB as a BSON date and read back unchanged.
    #[test]
    fn stored_time_fields_are_bson_dates() {
        fn assert_dates<T>(value: &T, fields: &[&str])
        where
            T: serde::Serialize + serde::de::DeserializeOwned + PartialEq + std::fmt::Debug,
        {
            let stored = bson::to_document(value).unwrap();
            for field in fields {
                assert!(
                    matches!(stored.get(*field), Some(bson::Bson::DateTime(_))),
                    "{field} is stored as {:?}",
                    stored.get(*field)
                );
            }
            assert_eq!(&bson::from_document::<T>(stored).unwrap(), value);
        }

        let mut order = order();
        order.status_updated_at = Some(ts(11));
        assert_dates(&order, &["time_slot", "creation_time", "status_updated_at"]);
        let mut trade = trade();
        trade.status_updated_at = Some(ts(11));
        assert_dates(&trade, &["creation_time", "status_updated_at"]);
        assert_dates(&clearing_result(), &["clearing_time"]);
        assert_dates(
            &market(),
            &[
                "opening_time",
                "closing_time",
                "delivery_start_time",
                "delivery_end_time",
                "created_at",
            ],
        );
        assert_dates(
            &TimeseriesSchema {
                measurement_point: "measurement:c:f".to_string(),
                timestamp: ts(900),
                value: 1.5,
            },
            &["timestamp"],
        );
        assert_dates(
            &IdMappingSchema {
                offchain_id: "facility".to_string(),
                onchain_id: "0x01".to_string(),
                creation_time: ts(5),
            },
            &["creation_time"],
        );
    }

    #[test]
    fn timeseries_dto_carries_an_rfc3339_timestamp() {
        let schema = TimeseriesSchema {
            measurement_point: "measurement:c:f".to_string(),
            timestamp: ts(900),
            value: -2.0,
        };
        let dto = TimeseriesDto::from(schema.clone());
        assert_eq!(
            serde_json::to_value(&dto).unwrap(),
            json!({
                "measurement_point": "measurement:c:f",
                "timestamp": epoch_to_rfc3339(900),
                "value": -2.0,
            })
        );
        assert_eq!(TimeseriesSchema::try_from(dto.clone()).unwrap(), schema);

        let padded_epoch = TimeseriesDto {
            timestamp: "00000000000000000900".to_string(),
            ..dto
        };
        assert!(TimeseriesSchema::try_from(padded_epoch).is_err());
    }

    #[test]
    fn id_mapping_dto_carries_an_rfc3339_creation_time() {
        let schema = IdMappingSchema {
            offchain_id: "facility".to_string(),
            onchain_id: "0x01".to_string(),
            creation_time: ts(5),
        };
        let dto = IdMappingDto::from(schema.clone());
        assert_eq!(dto.creation_time, epoch_to_rfc3339(5));
        assert_eq!(IdMappingSchema::try_from(dto.clone()).unwrap(), schema);

        let epoch = IdMappingDto {
            creation_time: "5".to_string(),
            ..dto
        };
        assert!(IdMappingSchema::try_from(epoch).is_err());
    }
}
