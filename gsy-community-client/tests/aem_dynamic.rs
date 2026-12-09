use chrono::{NaiveDate, TimeZone};
use chrono_tz::Europe::Zurich;
use gsy_community_client::tariffs::aem_dynamic::{day_bounds, local_day, parse_response};
use gsy_community_client::tariffs::{DynamicTariffClient, StaticTariff};
use reqwest::Client;
use std::sync::{Arc, Mutex};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;

fn fixture(day: &str) -> String {
    let path = format!("{}/tests/fixtures/aem_tariffe_{day}.json", env!("CARGO_MANIFEST_DIR"));
    std::fs::read_to_string(path).unwrap()
}

fn zurich(year: i32, month: u32, day: u32, hour: u32, minute: u32) -> u64 {
    Zurich
        .with_ymd_and_hms(year, month, day, hour, minute, 0)
        .unwrap()
        .timestamp() as u64
}

fn day(year: i32, month: u32, day: u32) -> NaiveDate {
    NaiveDate::from_ymd_opt(year, month, day).unwrap()
}

fn offline_client() -> DynamicTariffClient {
    DynamicTariffClient::new(Client::new(), Some(String::new()))
}

/// A stand-in for the AEM endpoint: serves `published` to a request for 2026-12-09 and "416 Data range not available" to any other, as the real one does for a
/// day that is not published yet. Returns its URL and the request targets it received.
async fn aem_server_with(published: String) -> (String, Arc<Mutex<Vec<String>>>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}/tariffe", listener.local_addr().unwrap());
    let requests = Arc::new(Mutex::new(Vec::new()));
    let seen = requests.clone();
    tokio::spawn(async move {
        loop {
            let (mut socket, _) = listener.accept().await.unwrap();
            let mut buffer = vec![0u8; 4096];
            let read = socket.read(&mut buffer).await.unwrap();
            let request = String::from_utf8_lossy(&buffer[..read]).to_string();
            let target = request.split_whitespace().nth(1).unwrap_or_default().to_string();
            let (status, body) = if target.contains("start=2026-12-09T00%3A00%3A00%2B01%3A00") {
                ("200 OK", published.clone())
            } else {
                (
                    "416 Range Not Satisfiable",
                    r#"{"detail":"Data range not available"}"#.to_string(),
                )
            };
            seen.lock().unwrap().push(target);
            let response = format!(
                "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
            socket.write_all(response.as_bytes()).await.unwrap();
        }
    });
    (url, requests)
}

/// The stand-in endpoint with the recorded 2026-12-09 response.
async fn aem_server() -> (String, Arc<Mutex<Vec<String>>>) {
    aem_server_with(fixture("2026-12-09")).await
}

#[test]
fn recorded_response_parses_into_quarter_hour_grid_prices() {
    let prices = parse_response(&fixture("2026-12-09")).unwrap();

    assert_eq!(prices.grid_by_slot.len(), 96);
    assert!((prices.energy - 0.1240).abs() < 1e-9);

    let grid = |hour, minute| prices.grid_by_slot[&zurich(2026, 12, 9, hour, minute)];
    assert_eq!(grid(0, 0), 0.0418);
    assert_eq!(grid(5, 45), 0.0418);
    assert_eq!(grid(6, 0), 0.1330);
    assert_eq!(grid(10, 0), 0.0894);
    assert_eq!(grid(17, 0), 0.1647);
    assert_eq!(grid(21, 45), 0.1647);
    // The night band crosses midnight: its head here is the next night's price.
    assert_eq!(grid(22, 0), 0.0302);
    assert_eq!(grid(23, 45), 0.0302);
}

#[test]
fn malformed_responses_are_rejected() {
    assert!(parse_response("not json").is_err());
    assert!(parse_response(r#"{"detail":"Data range not available"}"#).is_err());

    let without_transport = fixture("2026-12-09").replace("Trasporto", "Altro");
    assert!(parse_response(&without_transport).is_err());
    let other_unit = fixture("2026-12-09").replacen(
        r#""name":"Trasporto","unit":"CHF_kWh""#,
        r#""name":"Trasporto","unit":"CHF_MWh""#,
        1,
    );
    assert_ne!(other_unit, fixture("2026-12-09"), "the fixture's layout changed");
    assert!(parse_response(&other_unit).is_err());
}

#[test]
fn days_with_a_clock_change_have_92_and_100_quarter_hours() {
    let tariff = StaticTariff::bundled().unwrap();
    for (date, name, quarter_hours) in
        [(day(2026, 3, 29), "2026-03-29", 92), (day(2026, 10, 25), "2026-10-25", 100)]
    {
        let (start, end) = day_bounds(date);
        assert_eq!((end - start) / 900, quarter_hours);
        assert_eq!(local_day(start), date);
        assert_eq!(local_day(end - 1), date);

        let prices = parse_response(&fixture(name)).unwrap();
        assert_eq!(prices.grid_by_slot.len() as u64, quarter_hours);

        let client = offline_client();
        client.store(date, prices, &tariff);
        assert!((start..end).step_by(900).all(|slot| client.grid_at(slot).is_some()));
        assert_eq!(client.grid_at(end), None);
    }
}

/// Without `start`, the endpoint answers with the current day until 18:00; such a response
/// must not be taken for the day that was asked for.
#[test]
fn response_for_another_day_is_not_stored() {
    let tariff = StaticTariff::bundled().unwrap();
    let client = offline_client();

    client.store(day(2026, 12, 10), parse_response(&fixture("2026-12-09")).unwrap(), &tariff);

    assert_eq!(client.grid_at(zurich(2026, 12, 9, 12, 0)), None);
    assert_eq!(client.grid_at(zurich(2026, 12, 10, 12, 0)), None);
}

#[test]
fn lookup_is_by_the_start_of_the_delivery_slot() {
    let tariff = StaticTariff::bundled().unwrap();
    let client = offline_client();
    client.store(day(2026, 12, 9), parse_response(&fixture("2026-12-09")).unwrap(), &tariff);

    assert_eq!(client.grid_at(zurich(2026, 12, 9, 17, 0)), Some(0.1647));
    assert_eq!(client.grid_at(zurich(2026, 12, 9, 17, 0) + 60), None);
}

#[tokio::test]
async fn refresh_fetches_today_once() {
    let tariff = StaticTariff::bundled().unwrap();
    let (url, requests) = aem_server().await;
    let client = DynamicTariffClient::new(Client::new(), Some(url));

    client.refresh(zurich(2026, 12, 9, 12, 0), &tariff).await;
    client.refresh(zurich(2026, 12, 9, 12, 5), &tariff).await;
    client.refresh(zurich(2026, 12, 9, 17, 55), &tariff).await;

    let requests = requests.lock().unwrap().clone();
    assert_eq!(requests.len(), 1, "{requests:?}");
    assert_eq!(
        requests[0],
        "/tariffe?start=2026-12-09T00%3A00%3A00%2B01%3A00&end=2026-12-09T23%3A59%3A59%2B01%3A00"
    );
    assert_eq!(client.grid_at(zurich(2026, 12, 9, 6, 0)), Some(0.1330));
}

#[tokio::test]
async fn refresh_asks_for_tomorrow_hourly_from_the_publication_hour() {
    let tariff = StaticTariff::bundled().unwrap();
    let (url, requests) = aem_server().await;
    let client = DynamicTariffClient::new(Client::new(), Some(url));
    let tomorrow = |requests: &Arc<Mutex<Vec<String>>>| {
        requests.lock().unwrap().iter().filter(|r| r.contains("start=2026-12-10")).count()
    };

    client.refresh(zurich(2026, 12, 9, 17, 59), &tariff).await;
    assert_eq!(tomorrow(&requests), 0);

    client.refresh(zurich(2026, 12, 9, 18, 0), &tariff).await;
    client.refresh(zurich(2026, 12, 9, 18, 5), &tariff).await;
    client.refresh(zurich(2026, 12, 9, 18, 55), &tariff).await;
    assert_eq!(tomorrow(&requests), 1);

    client.refresh(zurich(2026, 12, 9, 19, 0), &tariff).await;
    assert_eq!(tomorrow(&requests), 2);

    // Not published: tomorrow's slots have no price, today's keep theirs.
    assert_eq!(client.grid_at(zurich(2026, 12, 10, 0, 0)), None);
    assert_eq!(client.grid_at(zurich(2026, 12, 9, 23, 45)), Some(0.0302));
}

#[tokio::test]
async fn unreachable_endpoint_leaves_slots_without_a_price() {
    let tariff = StaticTariff::bundled().unwrap();
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    drop(listener);
    let client =
        DynamicTariffClient::new(Client::new(), Some(format!("http://127.0.0.1:{port}/tariffe")));

    client.refresh(zurich(2026, 12, 9, 12, 0), &tariff).await;

    assert_eq!(client.grid_at(zurich(2026, 12, 9, 12, 0)), None);
}

#[tokio::test]
async fn empty_url_disables_the_dynamic_tariff() {
    let tariff = StaticTariff::bundled().unwrap();
    let client = offline_client();

    client.refresh(zurich(2026, 12, 9, 19, 0), &tariff).await;

    assert_eq!(client.grid_at(zurich(2026, 12, 9, 19, 0)), None);
}

#[tokio::test]
async fn inter_community_ceiling_follows_the_dynamic_price_and_falls_back_without_it() {
    let tariff = StaticTariff::bundled().unwrap();
    let (url, _requests) = aem_server().await;
    let client = DynamicTariffClient::new(Client::new(), Some(url));
    client.refresh(zurich(2026, 12, 9, 19, 0), &tariff).await;

    let ceiling = |slot| tariff.inter_community_limits("GaramèDistrict", slot, client.grid_at(slot)).unwrap().max_rate;

    assert!((ceiling(zurich(2026, 12, 9, 17, 0)) - 0.2887).abs() < 1e-9);
    assert!((ceiling(zurich(2026, 12, 9, 22, 0)) - 0.1542).abs() < 1e-9);
    assert!((ceiling(zurich(2026, 12, 10, 0, 0)) - 0.2210).abs() < 1e-9);
}

#[tokio::test]
async fn days_before_yesterday_are_dropped() {
    let tariff = StaticTariff::bundled().unwrap();
    let (url, _requests) = aem_server().await;
    let client = DynamicTariffClient::new(Client::new(), Some(url));
    client.refresh(zurich(2026, 12, 9, 12, 0), &tariff).await;

    client.refresh(zurich(2026, 12, 10, 12, 0), &tariff).await;
    assert!(client.grid_at(zurich(2026, 12, 9, 12, 0)).is_some());

    client.refresh(zurich(2026, 12, 11, 12, 0), &tariff).await;
    assert_eq!(client.grid_at(zurich(2026, 12, 9, 12, 0)), None);
}

/// A day that arrives with quarter-hours missing keeps what it has, leaves the rest on the
/// fallback and is asked for again an hour later.
#[tokio::test]
async fn incomplete_day_is_used_and_fetched_again() {
    let tariff = StaticTariff::bundled().unwrap();
    let mut response: serde_json::Value = serde_json::from_str(&fixture("2026-12-09")).unwrap();
    response["dynamic_prices"].as_array_mut().unwrap().truncate(92);
    let (url, requests) = aem_server_with(response.to_string()).await;
    let client = DynamicTariffClient::new(Client::new(), Some(url));

    client.refresh(zurich(2026, 12, 9, 12, 0), &tariff).await;
    assert_eq!(client.grid_at(zurich(2026, 12, 9, 22, 45)), Some(0.0302));
    assert_eq!(client.grid_at(zurich(2026, 12, 9, 23, 0)), None);

    client.refresh(zurich(2026, 12, 9, 12, 30), &tariff).await;
    assert_eq!(requests.lock().unwrap().len(), 1);
    client.refresh(zurich(2026, 12, 9, 13, 0), &tariff).await;
    assert_eq!(requests.lock().unwrap().len(), 2);
}

/// A failed attempt is not repeated on every order-loop tick.
#[tokio::test]
async fn failed_fetch_is_retried_after_an_hour() {
    let tariff = StaticTariff::bundled().unwrap();
    let (url, requests) = aem_server().await;
    let client = DynamicTariffClient::new(Client::new(), Some(url));

    // 2026-12-10 is not published on the stand-in server.
    client.refresh(zurich(2026, 12, 10, 9, 0), &tariff).await;
    client.refresh(zurich(2026, 12, 10, 9, 5), &tariff).await;
    client.refresh(zurich(2026, 12, 10, 9, 55), &tariff).await;
    assert_eq!(requests.lock().unwrap().len(), 1);

    client.refresh(zurich(2026, 12, 10, 10, 0), &tariff).await;
    assert_eq!(requests.lock().unwrap().len(), 2);
    assert_eq!(client.grid_at(zurich(2026, 12, 10, 9, 0)), None);
}
