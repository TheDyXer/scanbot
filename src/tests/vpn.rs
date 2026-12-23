use std::collections::{BTreeMap, HashSet};
use std::net::Ipv4Addr;
use std::time::Duration;

use parking_lot::Mutex;
use serde_json::{Value, json};
use tokio::time::advance;

use super::fake::World;
use super::settings_with;
use crate::vpn_select::*;
use crate::vpn_switch::*;

// --- Choosing a location ---

fn servers() -> Vec<Value> {
    let server = |country: &str, city: &str, ip: &str| json!({"vpn": "wireguard", "country": country, "city": city, "ips": ["2001:db8::1", ip], "free": city == "Free"});
    let mut servers: Vec<Value> = (1..=5).map(|i| server("Serbia", "Belgrade", &format!("1.0.0.{i}"))).collect();
    servers.push(server("Austria", "Vienna", "2.0.0.1"));
    servers.push(server("Japan", "Free", "3.0.0.1"));
    servers.push(json!({"vpn": "openvpn", "country": "Serbia", "city": "Nis", "ips": ["4.0.0.1"]}));
    servers.push(json!({"vpn": "wireguard", "country": "Serbia", "city": "Six", "ips": ["2001:db8::1"]}));
    servers.push(json!({"vpn": "wireguard", "country": "Serbia", "ips": ["4.0.0.2"]}));
    servers
}

#[test]
fn servers_are_grouped_by_city() {
    let cities = group_by_city(&servers(), false, 2);
    let names: Vec<&str> = cities.keys().map(|(_, city)| &city[..]).collect();
    assert_eq!(names, ["Vienna", "Free", "Belgrade"]); // Sorted by country
    assert_eq!(cities[&("Serbia".into(), "Belgrade".into())].len(), 2);
    assert_eq!(group_by_city(&servers(), true, 2).len(), 1);
}

#[test]
fn cities_are_ranked_by_median_ping_with_silent_ones_last() {
    let ping = |ip: Ipv4Addr| match ip.octets()[0] {
        1 => vec![],
        2 => vec![30.4, 10.0, 20.0],
        _ => vec![9.0, 11.0],
    };
    let rows = rank(group_by_city(&servers(), false, 2), ping);
    assert_eq!(format_rows(&rows, 5), "1\tJapan\tFree\t10\n2\tAustria\tVienna\t20\n3\tSerbia\tBelgrade\t-\n");
    assert_eq!(format_rows(&rows, 1), "1\tJapan\tFree\t10\n");
    assert!(rank(BTreeMap::new(), ping).is_empty());
}

#[test]
fn echo_requests_and_replies() {
    let request = echo_request(0x1234, 1);
    // The Internet checksum over the whole packet, checksum included, is all ones
    let sum: u32 = request.chunks(2).map(|pair| u32::from(u16::from_be_bytes([pair[0], pair[1]]))).sum();
    assert_eq!((sum & 0xffff) + (sum >> 16), 0xffff);
    let reply = [&[0, 0, 0, 0][..], &request[4..]].concat();
    let raw = [&[0x45][..], &[0; 19], &reply].concat();
    assert!(is_reply(&reply, false, 0, 1) && is_reply(&raw, true, 0x1234, 1));
    assert!(!is_reply(&reply, false, 0, 2) && !is_reply(&raw, true, 0x1235, 1));
    assert!(!is_reply(&request, false, 0, 1) && !is_reply(&[], true, 0, 1));
}

#[test]
fn the_options_are_the_installers() {
    let parse = |text: &str| Options::parse(&text.split(' ').map(String::from).collect::<Vec<_>>());
    let expected = Options { provider: "mullvad".into(), free: false, top: 10, cities: false };
    assert_eq!(parse("--provider mullvad --top 10"), Ok(expected));
    let expected = Options { provider: "protonvpn".into(), free: true, top: 5, cities: true };
    assert_eq!(parse("--provider protonvpn --cities --free"), Ok(expected));
    for wrong in ["--free", "--provider nordvpn", "--provider mullvad --top x", "--provider mullvad --fast"] {
        assert!(parse(wrong).unwrap_err().contains("usage: "), "{wrong}");
    }
}

// --- Switching Mullvad servers ---

#[derive(Default)]
struct State {
    /// None: Mullvad's list can't be fetched
    relays: Option<Vec<Value>>,
    fetches: u32,
    /// What gluetun was told: a hostname, or "reconnect"
    told: Vec<String>,
    unknown: HashSet<String>,
    broken: bool,
}

struct FakeVpn<'a>(&'a Mutex<State>);

impl Vpn for FakeVpn<'_> {
    async fn relays(&self) -> Result<Value, String> {
        let mut state = self.0.lock();
        state.fetches += 1;
        state.relays.clone().map(Value::from).ok_or("no internet".into())
    }

    async fn set_server(&self, hostname: &str) -> Result<bool, String> {
        let mut state = self.0.lock();
        state.told.push(hostname.to_string());
        if state.broken { Err("no answer".into()) } else { Ok(!state.unknown.contains(hostname)) }
    }

    async fn reconnect(&self) -> Result<(), String> {
        self.0.lock().told.push("reconnect".into());
        Ok(())
    }
}

/// Two servers in Belgrade, one in Zagreb, one in Paris (not chosen), with these ones listed as offline.
fn list(offline: &[&str]) -> Option<Vec<Value>> {
    let relay =
        |(name, city): (&str, &str)| json!({"hostname": name, "city_name": city, "active": !offline.contains(&name)});
    let mut relays: Vec<Value> =
        [("rs-2", "Belgrade"), ("hr-1", "Zagreb"), ("rs-1", "Belgrade"), ("fr-1", "Paris")].map(relay).to_vec();
    relays.push(json!("junk"));
    Some(relays)
}

fn told(state: &Mutex<State>) -> Vec<String> {
    std::mem::take(&mut state.lock().told)
}

fn switcher(state: &Mutex<State>) -> Switcher<FakeVpn<'_>> {
    state.lock().relays = list(&[]);
    Switcher::new(vec!["belgrade".into(), "Zagreb".into()], FakeVpn(state))
}

const MINUTE: Duration = Duration::from_secs(60);

#[tokio::test(start_paused = true)]
async fn it_starts_in_the_chosen_city_and_follows_mullvads_list() {
    let state = Mutex::default();
    let mut vpn = switcher(&state);
    assert!(vpn.tick(true).await);
    assert!(!vpn.tick(true).await); // Told again in case gluetun restarted and forgot
    assert_eq!((told(&state).join(" "), state.lock().fetches), ("rs-1 rs-1".into(), 1));
    for (offline, server) in [(&["rs-1"][..], "rs-2"), (&["rs-1", "rs-2"], "hr-1")] {
        advance(5 * MINUTE).await; // The list is fetched at most this often
        state.lock().relays = list(offline);
        assert!(vpn.tick(true).await);
        assert_eq!(told(&state), [server]);
    }
    // Nowhere else to go (never to Paris): it stays, and reconnects when pings fail
    state.lock().relays = list(&["rs-1", "rs-2", "hr-1"]);
    assert!(vpn.tick(false).await);
    assert_eq!(told(&state), ["reconnect"]);
    // Back to the better server once it's been up for half an hour without a break
    for (minutes, offline, server) in [
        (5, &[][..], "hr-1"),
        (20, &[], "hr-1"),
        (6, &["rs-1"], "hr-1"),
        (5, &[], "rs-2"),
        (20, &[], "rs-2"),
        (10, &[], "rs-1"),
    ] {
        advance(minutes * MINUTE).await;
        state.lock().relays = list(offline);
        vpn.tick(true).await;
        assert_eq!(told(&state), [server], "after {minutes} more minutes");
    }
}

#[tokio::test(start_paused = true)]
async fn failed_pings_reconnect_first_and_then_move_on() {
    let state = Mutex::default();
    let mut vpn = switcher(&state);
    vpn.tick(true).await;
    vpn.tick(false).await;
    vpn.tick(true).await; // One good check resets the count
    vpn.tick(false).await;
    assert_eq!(told(&state), ["rs-1", "reconnect", "rs-1", "reconnect"]);
    assert!(vpn.tick(false).await);
    assert_eq!((told(&state), vpn.current.as_deref()), (vec!["rs-2".to_string()], Some("rs-2")));
    // The unreachable one gets another chance after half an hour, and then an hour
    for (wait, back) in [(29, false), (2, true)] {
        advance(wait * MINUTE).await;
        vpn.tick(true).await;
        assert_eq!(told(&state) == ["rs-1"], back);
    }
    vpn.tick(false).await;
    vpn.tick(false).await;
    advance(59 * MINUTE).await;
    vpn.tick(true).await;
    assert_eq!(vpn.current.as_deref(), Some("rs-2"));
    advance(2 * MINUTE).await;
    vpn.tick(true).await;
    assert_eq!(vpn.current.as_deref(), Some("rs-1"));
}

#[tokio::test(start_paused = true)]
async fn nothing_is_judged_while_mullvads_list_cant_be_fetched() {
    let state = Mutex::default();
    let mut vpn = switcher(&state);
    vpn.tick(true).await;
    state.lock().relays = None;
    for _ in 0..5 {
        vpn.tick(false).await;
    }
    assert_eq!((told(&state).split_off(1), vpn.current.as_deref()), (vec!["reconnect".to_string(); 5], Some("rs-1")));
}

#[tokio::test(start_paused = true)]
async fn servers_gluetun_doesnt_know_are_skipped() {
    let state = Mutex::default();
    let mut vpn = switcher(&state);
    state.lock().unknown.insert("rs-1".into());
    assert!(vpn.tick(true).await);
    assert_eq!(told(&state), ["rs-1", "rs-2"]);
    // An unreachable gluetun is asked once per check
    let state = Mutex::default();
    let mut vpn = switcher(&state);
    state.lock().broken = true;
    assert!(!vpn.tick(true).await);
    assert_eq!((told(&state), vpn.current), (vec!["rs-1".to_string()], None));
}

#[tokio::test]
async fn gluetun_is_told_through_its_control_server() {
    let world = World::with(|_| {}).await;
    let mut settings = world.app.settings.clone();
    settings.gluetun_url = format!("{}/gluetun", world.fake.url);
    settings.gluetun_api_key = "secret".into();
    let app = crate::scan::App::new(settings, world.fake.services(), crate::net::Dns::for_tests(), None);
    let gluetun = Gluetun(app);
    assert_eq!(gluetun.set_server("rs-1").await, Ok(true));
    let body = r#"{"provider":{"server_selection":{"cities":[],"countries":[],"hostnames":["rs-1"]}}}"#;
    assert_eq!(world.fake.asked("gluetun"), [format!("v1/vpn/settings [secret] {body}")]);
    world.fake.answer("gluetun/v1/vpn/settings", &[(400, "unknown".into()), (401, "".into()), (500, "".into())]);
    assert_eq!(gluetun.set_server("rs-9").await, Ok(false));
    assert!(gluetun.set_server("rs-1").await.unwrap_err().contains("refused the API key"));
    assert!(gluetun.set_server("rs-1").await.is_err());
    world.fake.state.lock().requests.clear();
    assert_eq!(gluetun.reconnect().await, Ok(()));
    let statuses = [r#"v1/vpn/status [secret] {"status":"stopped"}"#, r#"v1/vpn/status [secret] {"status":"running"}"#];
    assert_eq!(world.fake.asked("gluetun"), statuses);
    world.fake.answer("gluetun/v1/vpn/status", &[(403, "".into())]);
    assert!(gluetun.reconnect().await.unwrap_err().contains("Run the installer again"));
}

#[test]
fn switching_is_only_on_for_mullvad_with_a_key() {
    let cities = |change: &[(&str, &str)]| {
        let mut env =
            vec![("PINGER_URL", "x"), ("GLUETUN_URL", "x"), ("GLUETUN_API_KEY", "k"), ("VPN_PROVIDER", "\"Mullvad\"")];
        env.extend([("VPN_LOCATION", "\"Belgrade, Serbia\""), ("VPN_FALLBACK_CITIES", "Belgrade,Zagreb")]);
        env.retain(|(name, _)| !change.iter().any(|(n, _)| n == name));
        env.extend(change);
        switch_cities(&settings_with(&env).unwrap())
    };
    assert_eq!(cities(&[]).unwrap(), ["Belgrade", "Zagreb"]);
    assert_eq!(cities(&[("VPN_FALLBACK_CITIES", "")]).unwrap(), ["Belgrade"]);
    assert_eq!(cities(&[("VPN_PROVIDER", "Proton VPN")]), Err(None));
    assert_eq!(cities(&[("PINGER_URL", "")]), Err(None));
    assert!(cities(&[("GLUETUN_API_KEY", "")]).unwrap_err().unwrap().contains("installer again"));
    assert!(cities(&[("VPN_FALLBACK_CITIES", ""), ("VPN_LOCATION", "")]).is_err());
}
