use gsy_matching_engine::algorithms::PayAsClearPricing;
use std::process::Command;

#[test]
fn pricing_names_parse_and_display_consistently() {
    for (name, policy) in [
        ("max_offer", PayAsClearPricing::MaxOffer),
        ("min_bid", PayAsClearPricing::MinBid),
        ("midpoint", PayAsClearPricing::Midpoint),
    ] {
        assert_eq!(name.parse::<PayAsClearPricing>().unwrap(), policy);
        assert_eq!(policy.to_string(), name);
        assert_eq!(
            format!(" {} ", name.to_uppercase())
                .parse::<PayAsClearPricing>()
                .unwrap(),
            policy
        );
    }
    for name in ["", "unknown", "max_bid"] {
        assert!(name.parse::<PayAsClearPricing>().is_err());
    }
}

fn startup_output(pricing: Option<&str>) -> (bool, String) {
    startup_output_with(pricing, &[])
}

fn startup_output_with(pricing: Option<&str>, variables: &[(&str, &str)]) -> (bool, String) {
    let mut command = Command::new(env!("CARGO_BIN_EXE_gsy-matching-engine"));
    // An invalid node URL stops after startup without contacting external services.
    command.args([
        "--max-attempts",
        "0",
        "web3",
        "http://127.0.0.1",
        "8080",
        "invalid-url",
        "0",
    ]);
    command.env_remove("MATCHING_ALGORITHM");
    command.env_remove("PAY_AS_CLEAR_PRICING");
    if let Some(pricing) = pricing {
        command.env("PAY_AS_CLEAR_PRICING", pricing);
    }
    command.env_remove("CLEARINGS_PER_MARKET");
    command.env_remove("FINAL_CLEARING_LEAD_SECONDS");
    command.envs(variables.iter().copied());
    let output = command.output().expect("matching engine should start");
    (
        output.status.success(),
        format!(
            "{}{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        ),
    )
}

#[test]
fn startup_defaults_and_selects_pricing() {
    for (configured, expected) in [
        (None, "max_offer"),
        (Some("max_offer"), "max_offer"),
        (Some("min_bid"), "min_bid"),
        (Some("midpoint"), "midpoint"),
    ] {
        let (_, output) = startup_output(configured);
        assert!(
            output.contains(&format!("Using pay-as-clear pricing: {expected}")),
            "{output}"
        );
        assert!(output.contains("Connecting to EVM node"), "{output}");
    }
}

#[test]
fn invalid_pricing_fails_before_connecting() {
    let (success, output) = startup_output(Some("unknown"));
    assert!(!success);
    assert!(output.contains("Invalid PAY_AS_CLEAR_PRICING"), "{output}");
    assert!(
        output.contains("max_offer, min_bid, or midpoint"),
        "{output}"
    );
    assert!(!output.contains("Connecting to EVM node"), "{output}");
}

#[test]
fn the_configured_matching_algorithm_is_ignored() {
    // The algorithm comes from each market record, so a former pay-as-bid
    // configuration no longer skips the pricing and schedule validation.
    let (success, output) =
        startup_output_with(Some("unknown"), &[("MATCHING_ALGORITHM", "pay_as_bid")]);
    assert!(!success);
    assert!(output.contains("Invalid PAY_AS_CLEAR_PRICING"), "{output}");

    let (_, output) = startup_output_with(None, &[("MATCHING_ALGORITHM", "unknown")]);
    assert!(!output.contains("MATCHING_ALGORITHM"), "{output}");
    assert!(!output.contains("Using matching algorithm"), "{output}");
    assert!(
        output.contains("Matching each market with the matching algorithm of its market record"),
        "{output}"
    );
    assert!(output.contains("Connecting to EVM node"), "{output}");
}

#[test]
fn startup_defaults_to_one_clearing_per_market_20_seconds_before_the_close() {
    for variables in [
        vec![],
        vec![
            ("CLEARINGS_PER_MARKET", ""),
            ("FINAL_CLEARING_LEAD_SECONDS", ""),
        ],
    ] {
        let (_, output) = startup_output_with(None, &variables);
        assert!(
            output.contains(
                "Clearing each market 1 time(s) while it is open; the last clearing takes place 20 s before the closing time"
            ),
            "{output}"
        );
        assert!(output.contains("Connecting to EVM node"), "{output}");
    }
}

#[test]
fn startup_selects_the_clearing_schedule() {
    let (_, output) = startup_output_with(
        None,
        &[
            ("CLEARINGS_PER_MARKET", "3"),
            ("FINAL_CLEARING_LEAD_SECONDS", "30"),
        ],
    );
    assert!(
        output.contains(
            "Clearing each market 3 time(s) while it is open; the last clearing takes place 30 s before the closing time"
        ),
        "{output}"
    );
}

#[test]
fn invalid_clearing_schedule_fails_before_connecting() {
    for (name, value) in [
        ("CLEARINGS_PER_MARKET", "0"),
        ("CLEARINGS_PER_MARKET", "three"),
        ("FINAL_CLEARING_LEAD_SECONDS", "0"),
        ("FINAL_CLEARING_LEAD_SECONDS", "-1"),
    ] {
        let (success, output) = startup_output_with(None, &[(name, value)]);
        assert!(!success);
        assert!(output.contains(&format!("Invalid {name}")), "{output}");
        assert!(!output.contains("Connecting to EVM node"), "{output}");
    }
}

#[test]
fn the_former_pay_as_clear_schedule_names_are_ignored() {
    let (_, output) = startup_output_with(
        None,
        &[
            ("PAY_AS_CLEAR_CLEARINGS_PER_MARKET", "0"),
            ("PAY_AS_CLEAR_FINAL_CLEARING_LEAD_SECONDS", "30"),
        ],
    );
    assert!(!output.contains("Invalid"), "{output}");
    assert!(
        output.contains(
            "Clearing each market 1 time(s) while it is open; the last clearing takes place 20 s before the closing time"
        ),
        "{output}"
    );
    assert!(output.contains("Connecting to EVM node"), "{output}");
}
