use std::io::Write;
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

use serde_json::{Value, json};
use tokio_util::sync::CancellationToken;

use super::fake::Fake;
use super::{TempDir, settings};
use crate::geo::{Geo, Locations, Networks, parse_as};
use crate::net::Dns;

/// A tiny MaxMind database, `age` days old, that says the same about every IPv4 address.
fn database(age: u64, record: &[(&str, Value)]) -> Vec<u8> {
    fn encode(value: &Value) -> Vec<u8> {
        let sized = |kind: u8, bytes: &[u8]| {
            let size = bytes.len() as u8;
            if size < 29 {
                [&[kind << 5 | size][..], bytes].concat()
            } else {
                [&[kind << 5 | 29, size - 29][..], bytes].concat()
            }
        };
        match value {
            Value::String(text) => sized(2, text.as_bytes()),
            Value::Number(n) => sized(6, &(n.as_u64().unwrap() as u32).to_be_bytes()),
            Value::Object(map) => {
                let pairs = map.iter().flat_map(|(key, value)| [encode(&json!(key)), encode(value)].concat());
                [vec![7 << 5 | map.len() as u8], pairs.collect()].concat()
            }
            _ => unreachable!(),
        }
    }
    let record = encode(&Value::Object(record.iter().map(|(key, value)| (key.to_string(), value.clone())).collect()));
    // The reader wants each number in the metadata in its own size
    let small = |n: u16| [&[5 << 5 | 2][..], &n.to_be_bytes()].concat();
    let built = SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_secs() - age * 86_400;
    let metadata = [
        ("node_count", encode(&json!(1))),
        ("record_size", small(24)),
        ("ip_version", small(4)),
        ("database_type", encode(&json!("Test"))),
        ("description", encode(&json!({}))),
        ("build_epoch", [&[8, 2][..], &built.to_be_bytes()].concat()),
        ("binary_format_major_version", small(2)),
        ("binary_format_minor_version", small(0)),
    ];
    let start = [b"\xab\xcd\xefMaxMind.com", &[7 << 5 | metadata.len() as u8][..]].concat();
    let metadata = metadata.iter().flat_map(|(key, value)| [encode(&json!(key)), value.clone()].concat()).collect();
    // One node whose two records both point at the only entry (node count + 16 + 0)
    [vec![0, 0, 17, 0, 0, 17], vec![0; 16], record, start, metadata].concat()
}

fn countries(age: u64, code: &str) -> Vec<u8> {
    database(age, &[("country", json!({"iso_code": code}))])
}

struct Setup {
    fake: Arc<Fake>,
    folder: TempDir,
    geo: Geo,
}

async fn setup() -> Setup {
    let (fake, folder) = (Fake::start().await, TempDir::new());
    let mut settings = settings();
    settings.geo_delay = 0.0;
    settings.geo_db_path = folder.0.join("country.mmdb");
    settings.geo_asn_db_path = folder.0.join("asn.mmdb");
    let services = fake.services();
    let geo = Geo::new(Dns::for_tests().http_client(), &services.ip_api, &services.databases, &settings);
    Setup { fake, folder, geo }
}

fn ips(ips: &[&str]) -> Vec<String> {
    ips.iter().map(|ip| ip.to_string()).collect()
}

#[tokio::test]
async fn fresh_databases_answer_without_ip_api() {
    let s = setup().await;
    let telekom =
        [("autonomous_system_number", json!(8400)), ("autonomous_system_organization", json!("TELEKOM SRBIJA a.d."))];
    std::fs::write(s.folder.0.join("country.mmdb"), countries(3, "RS")).unwrap();
    std::fs::write(s.folder.0.join("asn.mmdb"), database(3, &telekom)).unwrap();
    s.geo.load().await;
    let (locations, networks, unknown) = s.geo.lookup(&ips(&["93.87.0.1"]));
    assert_eq!(locations["93.87.0.1"], "RS");
    assert_eq!(networks["93.87.0.1"], (8400, "TELEKOM SRBIJA a.d.".to_string()));
    assert!(unknown.is_empty() && s.fake.asked("db-ip").is_empty());
}

#[tokio::test]
async fn an_old_or_missing_database_is_downloaded_from_this_month_or_the_last() {
    let s = setup().await;
    let path = s.folder.0.join("country.mmdb");
    std::fs::write(&path, countries(50, "RS")).unwrap();
    s.geo.load().await; // Nothing to download: the fake's answer isn't a gzip file
    let asked = s.fake.asked("db-ip");
    assert_eq!(asked.len(), 4);
    let month = chrono::Utc::now().format("dbip-country-lite-%Y-%m.mmdb.gz").to_string();
    assert!(asked[0] == month && asked[1] < month && asked[1].starts_with("dbip-country-lite-20"), "{asked:?}");
    let (locations, networks, unknown) = s.geo.lookup(&ips(&["93.87.0.1"]));
    // The old one is still used, and a missing network database doesn't send every server to ip-api.com
    assert_eq!((&locations["93.87.0.1"][..], networks.len(), unknown.len()), ("RS", 0, 0));
}

#[tokio::test]
async fn a_downloaded_database_replaces_the_old_one() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let new = countries(0, "DE");
    let mut packed = flate2::write::GzEncoder::new(vec![], flate2::Compression::fast());
    packed.write_all(&new).unwrap();
    let packed = packed.finish().unwrap();
    let app = axum::Router::new().fallback(move || async move { packed });
    tokio::spawn(async move { axum::serve(listener, app).await });
    let folder = TempDir::new();
    let mut settings = settings();
    settings.geo_db_path = folder.0.join("country.mmdb");
    settings.geo_asn_db_path = folder.0.join("asn.mmdb");
    std::fs::write(&settings.geo_db_path, countries(50, "RS")).unwrap();
    let geo = Geo::new(Dns::for_tests().http_client(), "", &url, &settings);
    geo.load().await;
    assert_eq!(geo.lookup(&ips(&["93.87.0.1"])).0["93.87.0.1"], "DE");
    assert_eq!(std::fs::read(&settings.geo_db_path).unwrap(), new);
}

#[tokio::test]
async fn ip_api_is_asked_in_batches_with_one_retry() {
    let s = setup().await;
    let answer = json!([{"query": "1.0.0.1", "countryCode": "RS", "as": "AS8400 Telekom Srbija a.d."},
                        {"query": "1.0.0.2", "countryCode": "DE", "as": "AS3320 Deutsche Telekom AG"}]);
    s.fake.answer(
        "ip-api",
        &[(429, Value::Null), (200, answer), (500, Value::Null), (500, Value::Null), (400, Value::Null)],
    );
    let many: Vec<String> = (0..250).map(|i| format!("1.0.0.{i}")).collect();
    let mut locations = Locations::from([("1.0.0.2".into(), "AT".into())]); // What the databases say wins
    let mut networks = Networks::new();
    s.geo.ask_ip_api(&many, &mut locations, &mut networks, &CancellationToken::new()).await;
    assert_eq!(locations, Locations::from([("1.0.0.1".into(), "RS".into()), ("1.0.0.2".into(), "AT".into())]));
    assert_eq!(networks["1.0.0.1"], (8400, "Telekom Srbija a.d.".to_string()));
    // Batch 1 twice (rate limit), batch 2 twice (it gave up), batch 3 once (a refusal isn't retried)
    let sizes: Vec<usize> = s.fake.state.lock().requests.iter().map(|r| r.matches("\"query\"").count()).collect();
    assert_eq!(sizes, [100, 100, 100, 100, 50]);
}

#[tokio::test]
async fn stop_ends_the_wait_for_ip_api() {
    let s = setup().await;
    let stop = CancellationToken::new();
    stop.cancel();
    s.geo.ask_ip_api(&ips(&["1.0.0.1"]), &mut Locations::new(), &mut Networks::new(), &stop).await;
    assert!(s.fake.state.lock().requests.is_empty());
}

#[test]
fn the_as_field_is_split_into_number_and_name() {
    let parse = |value: &str, isp: Value| parse_as(&json!(value), &isp);
    assert_eq!(parse("AS8400 Telekom Srbija a.d.", Value::Null), Some((8400, "Telekom Srbija a.d.".into())));
    assert_eq!(parse("AS64500", json!("Some ISP")), Some((64500, "Some ISP".into())));
    assert_eq!(
        [parse("", Value::Null), parse("Telekom", Value::Null), parse("ASX 1", Value::Null)],
        [None, None, None]
    );
}
