use chrono::TimeZone;
use chrono_tz::Europe::Zurich;
use gsy_community_client::tariffs::{
    delivery_year, DynamicTariffClient, InterCommunityTariffs, PriceLimits, StaticTariff,
    TariffComponents, TariffSource, TariffSources,
};
use gsy_offchain_primitives::db_api_schema::market::MarketTopologySchema;
use gsy_offchain_primitives::db_api_schema::price_limits::{
    GridPriceSource, MarketPriceLimitsSchema,
};
use std::collections::HashMap;

fn zurich(year: i32, month: u32, day: u32, hour: u32, minute: u32) -> u64 {
    Zurich
        .with_ymd_and_hms(year, month, day, hour, minute, 0)
        .unwrap()
        .timestamp() as u64
}

/// The all-in price of one flow of an AEM tariff file, which holds 96 identical quarter-hour
/// values per flow.
fn aem_flow(file: &str, flow_prefix: &str) -> f64 {
    let path = format!("{}/tests/fixtures/{file}", env!("CARGO_MANIFEST_DIR"));
    let flows: HashMap<String, Vec<f64>> =
        serde_json::from_str(&std::fs::read_to_string(path).unwrap()).unwrap();
    let (name, values) = flows
        .iter()
        .find(|(name, _)| name.starts_with(flow_prefix))
        .unwrap_or_else(|| panic!("{file} has no flow {flow_prefix}"));
    assert_eq!(values.len(), 96, "{name}");
    assert!(values.iter().all(|v| v == &values[0]), "{name} is not flat over the day");
    values[0]
}

fn assert_close(actual: f64, expected: f64, what: &str) {
    assert!((actual - expected).abs() < 1e-9, "{what}: {actual} != {expected}");
}

#[test]
fn bundled_tariff_holds_the_aem_components() {
    let tariff = StaticTariff::bundled().unwrap();

    assert_eq!(
        tariff.components_at("LugaggiaInnovationCommunity", zurich(2026, 12, 9, 12, 0)),
        TariffComponents { energy: 0.1240, grid: 0.0970, taxes: 0.0525, injection: 0.06 }
    );
    assert_eq!(
        tariff.components_at("LugaggiaInnovationCommunity", zurich(2027, 6, 1, 12, 0)),
        TariffComponents { energy: 0.1195, grid: 0.0945, taxes: 0.0507, injection: 0.06 }
    );
}

/// AEM delivers only all-in prices per flow; the bundled components must add up to them.
#[test]
fn bundled_components_reproduce_the_aem_flow_prices() {
    let tariff = StaticTariff::bundled().unwrap();

    for (year, file) in [(2026, "Pilot2_2026_CHF.json"), (2027, "Pilot2_2027_CHF.json")] {
        let c = tariff.components_at("any", zurich(year, 6, 1, 12, 0));

        assert_close(c.energy + c.grid + c.taxes, aem_flow(file, "source_electrical"), "grid import");
        assert_close(
            0.8 * c.energy + 0.6 * c.grid + c.taxes,
            aem_flow(file, "pv_electrical"),
            "community PV",
        );
        assert_close(
            0.83 * c.energy + 0.6 * c.grid + 2.0 * c.taxes,
            aem_flow(file, "battery_electrical"),
            "community battery",
        );
        assert_close(c.injection, aem_flow(file, "bus_electrical").abs(), "injection");
    }
}

/// Both instants fall on 2026-12-31 in UTC, so this pins the tariff year to Swiss local time.
#[test]
fn tariff_year_follows_the_zurich_calendar() {
    let last_slot_of_2026 = zurich(2026, 12, 31, 23, 45);
    let first_slot_of_2027 = zurich(2027, 1, 1, 0, 0);
    assert_eq!(first_slot_of_2027 - last_slot_of_2026, 900);

    assert_eq!(delivery_year(last_slot_of_2026), 2026);
    assert_eq!(delivery_year(first_slot_of_2027), 2027);

    let tariff = StaticTariff::bundled().unwrap();
    assert_eq!(tariff.components_at("any", last_slot_of_2026).energy, 0.1240);
    assert_eq!(tariff.components_at("any", first_slot_of_2027).energy, 0.1195);
}

#[test]
fn community_entry_overrides_the_default() {
    let tariff = StaticTariff::from_json(
        r#"{ "2026": {
            "default": { "energy": 0.12, "grid": 0.09, "taxes": 0.05, "injection": 0.06 },
            "GaramèDistrict": { "energy": 0.20, "grid": 0.10, "taxes": 0.05, "injection": 0.08 }
        } }"#,
    )
    .unwrap();
    let slot = zurich(2026, 3, 1, 8, 0);

    assert_eq!(tariff.components_at("GaramèDistrict", slot).energy, 0.20);
    assert_eq!(tariff.components_at("GaramèDistrict", slot).injection, 0.08);
    assert_eq!(tariff.components_at("LugaggiaInnovationCommunity", slot).energy, 0.12);
}

#[test]
fn year_without_an_entry_uses_the_latest_year() {
    let tariff = StaticTariff::bundled().unwrap();
    let slot_2028 = zurich(2028, 2, 1, 8, 0);

    assert_eq!(tariff.components_at("any", slot_2028).energy, 0.1195);
    assert!(tariff.ensure_covers(slot_2028).is_err());
    assert!(tariff.ensure_covers(zurich(2027, 2, 1, 8, 0)).is_ok());
}

#[test]
fn malformed_tariff_files_are_rejected() {
    let cases = [
        ("no year", r#"{}"#),
        (
            "year without default",
            r#"{ "2026": { "Lugaggia": { "energy": 0.12, "grid": 0.09, "taxes": 0.05, "injection": 0.06 } } }"#,
        ),
        (
            "negative value",
            r#"{ "2026": { "default": { "energy": 0.12, "grid": -0.09, "taxes": 0.05, "injection": 0.06 } } }"#,
        ),
        (
            "injection not below energy",
            r#"{ "2026": { "default": { "energy": 0.06, "grid": 0.09, "taxes": 0.05, "injection": 0.06 } } }"#,
        ),
        (
            "missing component",
            r#"{ "2026": { "default": { "energy": 0.12, "grid": 0.09, "taxes": 0.05 } } }"#,
        ),
        (
            "unknown component",
            r#"{ "2026": { "default": { "energy": 0.12, "grid": 0.09, "taxes": 0.05, "injection": 0.06, "vat": 0.08 } } }"#,
        ),
        ("year is not a number", r#"{ "next": { "default": { "energy": 0.12, "grid": 0.09, "taxes": 0.05, "injection": 0.06 } } }"#),
    ];
    for (name, json) in cases {
        assert!(StaticTariff::from_json(json).is_err(), "{name} must be rejected");
    }
}

#[test]
fn tariff_file_is_read_from_a_path() {
    let path = format!("{}/tariffs/aem_standard.json", env!("CARGO_MANIFEST_DIR"));
    assert_eq!(StaticTariff::from_file(&path).unwrap(), StaticTariff::bundled().unwrap());
    assert!(StaticTariff::from_file("/nonexistent/tariff.json").is_err());
}

#[test]
fn intra_community_limits_run_from_injection_to_energy() {
    let tariff = StaticTariff::bundled().unwrap();

    assert_eq!(
        tariff.intra_community_limits("GaramèDistrict", zurich(2026, 12, 9, 12, 0)).unwrap(),
        PriceLimits { min_rate: 0.06, max_rate: 0.1240 }
    );
    assert_eq!(
        tariff.intra_community_limits("GaramèDistrict", zurich(2027, 1, 1, 0, 0)).unwrap(),
        PriceLimits { min_rate: 0.06, max_rate: 0.1195 }
    );
}

#[test]
fn intra_community_limits_use_the_community_entry() {
    let tariff = StaticTariff::from_json(
        r#"{ "2026": {
            "default": { "energy": 0.12, "grid": 0.09, "taxes": 0.05, "injection": 0.06 },
            "GaramèDistrict": { "energy": 0.20, "grid": 0.10, "taxes": 0.05, "injection": 0.08 }
        } }"#,
    )
    .unwrap();
    let slot = zurich(2026, 3, 1, 8, 0);

    assert_eq!(
        tariff.intra_community_limits("GaramèDistrict", slot).unwrap(),
        PriceLimits { min_rate: 0.08, max_rate: 0.20 }
    );
    assert_eq!(
        tariff.intra_community_limits("ArenaInnovationCommunity", slot).unwrap(),
        PriceLimits { min_rate: 0.06, max_rate: 0.12 }
    );
}

#[test]
fn inter_community_ceiling_adds_the_dynamic_grid_price() {
    let tariff = StaticTariff::bundled().unwrap();
    let slot = zurich(2026, 12, 9, 18, 0);

    let limits = tariff.inter_community_limits("GaramèDistrict", slot, Some(0.1647)).unwrap();
    assert_eq!(limits.min_rate, 0.06);
    assert_close(limits.max_rate, 0.2887, "evening peak");

    let limits = tariff.inter_community_limits("GaramèDistrict", slot, Some(0.0302)).unwrap();
    assert_close(limits.max_rate, 0.1542, "night");
}

#[test]
fn inter_community_ceiling_falls_back_to_the_standard_grid_price() {
    let tariff = StaticTariff::bundled().unwrap();

    let limits = tariff.inter_community_limits("GaramèDistrict", zurich(2026, 12, 9, 18, 0), None).unwrap();
    assert_eq!(limits.min_rate, 0.06);
    assert_close(limits.max_rate, 0.2210, "2026");

    let limits = tariff.inter_community_limits("GaramèDistrict", zurich(2027, 1, 1, 0, 0), None).unwrap();
    assert_close(limits.max_rate, 0.2140, "2027");
}

#[test]
fn inter_community_limits_reject_an_unusable_grid_price() {
    let tariff = StaticTariff::bundled().unwrap();
    let slot = zurich(2026, 12, 9, 18, 0);

    assert!(tariff.inter_community_limits("GaramèDistrict", slot, Some(-0.01)).is_err());
    assert!(tariff.inter_community_limits("GaramèDistrict", slot, Some(f64::NAN)).is_err());
    assert!(tariff.inter_community_limits("GaramèDistrict", slot, Some(0.0)).is_ok());
}

#[test]
fn rates_ramp_towards_each_other_over_the_market_window() {
    let delivery = zurich(2026, 12, 9, 13, 0);
    let (open, close) = (delivery - 180 * 60, delivery - 60 * 60);
    let limits = StaticTariff::bundled()
        .unwrap()
        .intra_community_limits("LugaggiaInnovationCommunity", delivery)
        .unwrap();

    let (bid, offer) = limits.rates_at(open, open, close);
    assert_close(bid, 0.06, "bid at open");
    assert_close(offer, 0.1240, "offer at open");

    let (bid, offer) = limits.rates_at(open + 30 * 60, open, close);
    assert_close(bid, 0.076, "bid after a quarter of the window");
    assert_close(offer, 0.108, "offer after a quarter of the window");

    let (bid, offer) = limits.rates_at((open + close) / 2, open, close);
    assert_close(bid, 0.092, "bid midway");
    assert_close(offer, 0.092, "offer midway");

    let (bid, offer) = limits.rates_at(close, open, close);
    assert_close(bid, 0.1240, "bid at close");
    assert_close(offer, 0.06, "offer at close");
}

#[test]
fn rates_stay_within_the_limits_outside_the_market_window() {
    let delivery = zurich(2026, 12, 9, 13, 0);
    let (open, close) = (delivery - 180 * 60, delivery - 60 * 60);
    let limits = StaticTariff::bundled().unwrap().inter_community_limits("GaramèDistrict", delivery, Some(0.0894)).unwrap();

    assert_eq!(limits.rates_at(open - 600, open, close), (limits.min_rate, limits.max_rate));
    assert_eq!(limits.rates_at(close + 600, open, close), (limits.max_rate, limits.min_rate));
}

/// The inter-community market opens with a wider range than a community's own market, so at
/// any moment its offers ask at least as much and its bids start from the same floor.
#[test]
fn inter_community_rates_sit_above_the_intra_community_ones() {
    let tariff = StaticTariff::bundled().unwrap();
    let delivery = zurich(2026, 12, 9, 13, 0);
    let (open, close) = (delivery - 180 * 60, delivery - 60 * 60);
    let intra = tariff.intra_community_limits("GaramèDistrict", delivery).unwrap();
    let inter = tariff.inter_community_limits("GaramèDistrict", delivery, Some(0.0302)).unwrap();

    for now in (open..=close).step_by(300) {
        let (intra_bid, intra_offer) = intra.rates_at(now, open, close);
        let (inter_bid, inter_offer) = inter.rates_at(now, open, close);
        assert!(inter_bid >= intra_bid && inter_offer >= intra_offer, "at {now}");
    }
}

fn market(community_name: &str, time_slot: u64) -> MarketTopologySchema {
    MarketTopologySchema {
        market_id: format!("market_of_{community_name}"),
        community_uuid: "uuid".to_string(),
        community_name: community_name.to_string(),
        time_slot: time_slot as u32,
        creation_time: 0,
        community_areas: vec![],
    }
}

#[test]
fn intra_community_record_states_an_energy_only_price() {
    let tariff = StaticTariff::bundled().unwrap();
    let slot = zurich(2026, 12, 9, 13, 0);
    let market = market("GaramèDistrict", slot);
    let limits = tariff.intra_community_limits("GaramèDistrict", slot).unwrap();

    assert_eq!(
        tariff.intra_community_record(&market, limits, slot - 7_200),
        MarketPriceLimitsSchema {
            market_id: "market_of_GaramèDistrict".to_string(),
            community_name: "GaramèDistrict".to_string(),
            time_slot: slot as u32,
            creation_time: (slot - 7_200) as u32,
            min_rate: 0.06,
            max_rate: 0.1240,
            injection: 0.06,
            energy: 0.1240,
            grid: None,
            grid_source: None,
        }
    );
}

#[test]
fn inter_community_record_states_the_grid_price_and_its_source() {
    let tariff = StaticTariff::bundled().unwrap();
    let slot = zurich(2026, 12, 9, 18, 0);
    let market = market("INTER_COMMUNITY", slot);

    let limits = tariff.inter_community_limits("GaramèDistrict", slot, Some(0.1647)).unwrap();
    let dynamic = tariff.inter_community_record(&market, "GaramèDistrict", limits, Some(0.1647), slot);
    assert_eq!(dynamic.market_id, "market_of_INTER_COMMUNITY");
    assert_eq!(dynamic.community_name, "GaramèDistrict");
    assert_eq!(dynamic.grid, Some(0.1647));
    assert_eq!(dynamic.grid_source, Some(GridPriceSource::Dynamic));
    assert_eq!(dynamic.energy, 0.1240);
    assert_close(dynamic.max_rate, 0.2887, "dynamic ceiling");
    assert_close(dynamic.energy + dynamic.grid.unwrap(), dynamic.max_rate, "components");

    let limits = tariff.inter_community_limits("GaramèDistrict", slot, None).unwrap();
    let fallback = tariff.inter_community_record(&market, "GaramèDistrict", limits, None, slot);
    assert_eq!(fallback.grid, Some(0.0970));
    assert_eq!(fallback.grid_source, Some(GridPriceSource::Constant));
    assert_close(fallback.max_rate, 0.2210, "fallback ceiling");

    assert!(!dynamic.same_limits(&fallback));
    let later = MarketPriceLimitsSchema { creation_time: dynamic.creation_time + 300, ..dynamic.clone() };
    assert!(dynamic.same_limits(&later));
}

const TWO_COMMUNITY_TARIFF: &str = r#"{ "2026": {
    "default": { "energy": 0.1240, "grid": 0.0970, "taxes": 0.0525, "injection": 0.06 },
    "NewCommunity": { "energy": 0.20, "grid": 0.05, "taxes": 0.03, "injection": 0.08 }
} }"#;

#[test]
fn tariff_sources_map_communities_and_default_the_rest() {
    let sources =
        TariffSources::parse(" GaramèDistrict=aem_dynamic, NewCommunity = default ,").unwrap();

    assert_eq!(sources.of("GaramèDistrict"), TariffSource::AemDynamic);
    assert_eq!(sources.of("NewCommunity"), TariffSource::Default);
    assert_eq!(sources.of("NeverMentioned"), TariffSource::Default);
    assert_eq!(TariffSources::parse("").unwrap().of("GaramèDistrict"), TariffSource::Default);
}

#[test]
fn malformed_tariff_sources_are_rejected() {
    for config in [
        "GaramèDistrict",
        "GaramèDistrict=entsoe",
        "=aem_dynamic",
        "GaramèDistrict=aem_dynamic,GaramèDistrict=default",
    ] {
        assert!(TariffSources::parse(config).is_err(), "{config} must be rejected");
    }
}

/// Two communities in the same inter-community market and slot: the one mapped to the
/// dynamic source gets its grid price, the other the grid component of its own tariff.
#[test]
fn inter_community_limits_differ_per_community_source() {
    let tariff = StaticTariff::from_json(TWO_COMMUNITY_TARIFF).unwrap();
    let slot = zurich(2026, 12, 9, 17, 0);
    let aem = DynamicTariffClient::new(reqwest::Client::new(), Some(String::new()));
    let recorded = include_str!("fixtures/aem_tariffe_2026-12-09.json");
    aem.store(
        chrono::NaiveDate::from_ymd_opt(2026, 12, 9).unwrap(),
        gsy_community_client::tariffs::aem_dynamic::parse_response(recorded).unwrap(),
        &tariff,
    );
    let tariffs = InterCommunityTariffs::new(
        TariffSources::parse("GaramèDistrict=aem_dynamic").unwrap(),
        aem,
    );
    let limits = |community: &str| {
        tariff
            .inter_community_limits(community, slot, tariffs.dynamic_grid(community, slot))
            .unwrap()
    };

    assert_eq!(tariffs.dynamic_grid("GaramèDistrict", slot), Some(0.1647));
    assert_eq!(tariffs.dynamic_grid("NewCommunity", slot), None);
    assert_eq!(limits("GaramèDistrict").min_rate, 0.06);
    assert_close(limits("GaramèDistrict").max_rate, 0.2887, "dynamic source");
    assert_eq!(limits("NewCommunity").min_rate, 0.08);
    assert_close(limits("NewCommunity").max_rate, 0.25, "default source");

    let market = market("INTER_COMMUNITY", slot);
    let record = tariff.inter_community_record(&market, "NewCommunity", limits("NewCommunity"), None, slot);
    assert_eq!(record.community_name, "NewCommunity");
    assert_eq!(record.grid, Some(0.05));
    assert_eq!(record.grid_source, Some(GridPriceSource::Constant));
}

/// A community on the default source never waits for a dynamic price; one on a dynamic
/// source does only while that source is switched on.
#[test]
fn only_communities_on_an_enabled_dynamic_source_expect_a_dynamic_price() {
    let sources = || TariffSources::parse("GaramèDistrict=aem_dynamic").unwrap();
    let client = |url: &str| DynamicTariffClient::new(reqwest::Client::new(), Some(url.to_string()));

    let enabled = InterCommunityTariffs::new(sources(), client("http://127.0.0.1:9/tariffe"));
    assert!(enabled.expects_dynamic_grid("GaramèDistrict"));
    assert!(!enabled.expects_dynamic_grid("NewCommunity"));

    let disabled = InterCommunityTariffs::new(sources(), client(""));
    assert!(!disabled.expects_dynamic_grid("GaramèDistrict"));
}
