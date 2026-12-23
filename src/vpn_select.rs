//! Finds the fastest VPN locations from this machine, for gluetun's SERVER_CITIES.
//!
//! install.sh runs it outside the VPN tunnel, so it measures the path from the user's network to each VPN city:
//!
//!     docker run --rm -v ./vpn:/gluetun:ro ghcr.io/thedyxer/scanbot /app/scanbot vpn-select --provider mullvad
//!
//! It pings up to two WireGuard servers in every city the provider has and prints the fastest cities as tab-separated
//! lines: rank, country, city, median ping in ms. With --cities it pings nothing and prints every city instead
//! (country, city), for choosing one by name when pings don't get through.
use std::collections::BTreeMap;
use std::io::Read;
use std::net::{Ipv4Addr, SocketAddr};
use std::sync::Mutex;
use std::time::{Duration, Instant};

use serde_json::Value;
use socket2::{Domain, Protocol, Socket, Type};

use crate::net::{USER_AGENT, reason};

/// gluetun writes its own (version-matched) server list here; city names must match it
const SERVERS_FILE: &str = "/gluetun/servers.json";
const FALLBACK_URL: &str = "https://raw.githubusercontent.com/qdm12/gluetun-servers/main/pkg/servers";
const USAGE: &str = "usage: scanbot vpn-select --provider mullvad|protonvpn [--free] [--top 5] [--cities]";
const SERVERS_PER_CITY: usize = 2;
const PINGS: u16 = 3; // Per server
const PING_TIMEOUT: Duration = Duration::from_secs(1);
const WORKERS: usize = 64;

/// (country, city)
type City = (String, String);
/// A city and its median ping in ms, None if it didn't answer at all
type Ranked = (City, Option<f64>);

#[derive(Debug, PartialEq, Eq)]
pub struct Options {
    pub provider: String,
    /// Only free servers (Proton's free plan)
    pub free: bool,
    /// How many cities to print
    pub top: usize,
    /// Print every city without pinging
    pub cities: bool,
}

impl Options {
    pub fn parse(args: &[String]) -> Result<Self, String> {
        let mut options = Self { provider: String::new(), free: false, top: 5, cities: false };
        let mut args = args.iter();
        while let Some(arg) = args.next() {
            match arg.as_str() {
                "--free" => options.free = true,
                "--cities" => options.cities = true,
                "--provider" => options.provider = args.next().cloned().unwrap_or_default(),
                "--top" => options.top = args.next().and_then(|n| n.parse().ok()).ok_or(USAGE)?,
                _ => return Err(format!("unknown option {arg}\n{USAGE}")),
            }
        }
        if ["mullvad", "protonvpn"].contains(&options.provider.as_str()) { Ok(options) } else { Err(USAGE.into()) }
    }
}

/// gluetun's server list for the provider, from its servers.json if there is one.
async fn load_servers(provider: &str) -> Result<Vec<Value>, String> {
    let saved = std::fs::read(SERVERS_FILE).ok().and_then(|data| serde_json::from_slice::<Value>(&data).ok());
    if let Some(servers) = saved.and_then(|data| data[provider]["servers"].as_array().cloned()) {
        return Ok(servers);
    }
    let http = reqwest::Client::builder().user_agent(USER_AGENT).build().map_err(|e| reason(&e))?;
    let request = http.get(format!("{FALLBACK_URL}/{provider}.json")).timeout(Duration::from_secs(60));
    let response = request.send().await.and_then(reqwest::Response::error_for_status).map_err(|e| reason(&e))?;
    let data: Value = response.json().await.map_err(|e| reason(&e))?;
    Ok(data["servers"].as_array().cloned().unwrap_or_default())
}

/// The WireGuard servers' IPv4 addresses by city, up to `per_city` picked at random from each.
pub fn group_by_city(servers: &[Value], free_only: bool, per_city: usize) -> BTreeMap<City, Vec<Ipv4Addr>> {
    let mut cities: BTreeMap<City, Vec<Ipv4Addr>> = BTreeMap::new();
    for server in servers {
        let text = |key: &str| server[key].as_str().filter(|s| !s.is_empty()).map(String::from);
        let ip = server["ips"].as_array().into_iter().flatten().find_map(|ip| ip.as_str()?.parse().ok());
        if server["vpn"] == "wireguard"
            && (!free_only || server["free"] == true)
            && let (Some(country), Some(city), Some(ip)) = (text("country"), text("city"), ip)
        {
            cities.entry((country, city)).or_default().push(ip);
        }
    }
    for ips in cities.values_mut() {
        fastrand::shuffle(ips);
        ips.truncate(per_city);
    }
    cities
}

fn checksum(data: &[u8]) -> u16 {
    let word = |pair: &[u8]| u32::from(pair[0]) << 8 | pair.get(1).map_or(0, |low| u32::from(*low));
    let mut total: u32 = data.chunks(2).map(word).sum();
    while total > 0xffff {
        total = (total >> 16) + (total & 0xffff);
    }
    !(total as u16)
}

/// An ICMP echo request.
pub fn echo_request(ident: u16, sequence: u16) -> Vec<u8> {
    let mut packet = vec![8, 0, 0, 0];
    packet.extend(ident.to_be_bytes());
    packet.extend(sequence.to_be_bytes());
    packet.extend(b"scanbot.");
    let sum = checksum(&packet);
    packet[2..4].copy_from_slice(&sum.to_be_bytes());
    packet
}

/// Whether the packet is the reply to echo request `sequence`. Unprivileged sockets rewrite the identifier, so it's
/// only checked on raw ones, which also get the IP header.
pub fn is_reply(packet: &[u8], raw: bool, ident: u16, sequence: u16) -> bool {
    let header = if raw { packet.first().map_or(0, |first| usize::from(first & 0x0f) * 4) } else { 0 };
    let Some(icmp) = packet.get(header..).filter(|icmp| icmp.len() >= 8) else { return false };
    icmp[0] == 0 && icmp[6..8] == sequence.to_be_bytes() && (!raw || icmp[4..6] == ident.to_be_bytes())
}

/// The round-trip times in ms of the replies to a few ICMP echo requests.
fn ping(ip: Ipv4Addr) -> Vec<f64> {
    let mut times = Vec::new();
    // Docker allows unprivileged ICMP sockets for every user; a raw socket is the fallback. The unprivileged kind gets
    // only its own replies; with many raw sockets open at once, every socket receives every reply, and the extra work
    // inflates the times.
    let open = |kind| Socket::new(Domain::IPV4, kind, Some(Protocol::ICMPV4));
    let (mut socket, raw) = match (open(Type::DGRAM), open(Type::RAW)) {
        (Ok(socket), _) => (socket, false),
        (_, Ok(socket)) => (socket, true),
        _ => return times,
    };
    let ident = fastrand::u16(1..);
    // Connected, so only this server's packets are received
    if socket.connect(&SocketAddr::from((ip, 0)).into()).is_err() {
        return times;
    }
    for sequence in 1..=PINGS {
        let sent = Instant::now();
        if socket.send(&echo_request(ident, sequence)).is_err() {
            return times;
        }
        let mut packet = [0; 1024];
        while let Some(left) = PING_TIMEOUT.checked_sub(sent.elapsed()).filter(|left| !left.is_zero()) {
            let read = socket.set_read_timeout(Some(left)).and_then(|()| socket.read(&mut packet));
            let Ok(size) = read else { break };
            if is_reply(&packet[..size], raw, ident, sequence) {
                times.push(sent.elapsed().as_secs_f64() * 1000.0);
                break;
            }
        }
    }
    times
}

/// Pings every server of every city, many at once, and ranks the cities by median ping: fastest first, cities that
/// didn't answer at all last.
pub fn rank(cities: BTreeMap<City, Vec<Ipv4Addr>>, ping: impl Fn(Ipv4Addr) -> Vec<f64> + Sync) -> Vec<Ranked> {
    let jobs: Vec<(&City, Ipv4Addr)> =
        cities.iter().flat_map(|(city, ips)| ips.iter().map(move |ip| (city, *ip))).collect();
    let times: Mutex<BTreeMap<&City, Vec<f64>>> = Mutex::new(cities.keys().map(|city| (city, vec![])).collect());
    let next = std::sync::atomic::AtomicUsize::new(0);
    std::thread::scope(|scope| {
        for _ in 0..WORKERS.min(jobs.len()) {
            scope.spawn(|| {
                while let Some((city, ip)) = jobs.get(next.fetch_add(1, std::sync::atomic::Ordering::Relaxed)) {
                    let found = ping(*ip);
                    times.lock().unwrap().entry(city).or_default().extend(found);
                }
            });
        }
    });
    let median = |mut times: Vec<f64>| {
        times.sort_by(f64::total_cmp);
        let middle = times.len() / 2;
        match times.len() {
            0 => None,
            n if n % 2 == 1 => Some(times[middle]),
            _ => Some(f64::midpoint(times[middle - 1], times[middle])),
        }
    };
    let times = times.into_inner().unwrap();
    let mut rows: Vec<Ranked> = times.into_iter().map(|(city, times)| (city.clone(), median(times))).collect();
    // A stable sort: cities as fast as each other stay in order of their names
    rows.sort_by(|a, b| a.1.unwrap_or(f64::INFINITY).total_cmp(&b.1.unwrap_or(f64::INFINITY)));
    rows
}

pub fn format_rows(rows: &[Ranked], top: usize) -> String {
    let row = |(i, ((country, city), ms)): (usize, &Ranked)| {
        let ms = ms.map_or("-".to_string(), |ms| ms.round_ties_even().to_string());
        format!("{}\t{country}\t{city}\t{ms}\n", i + 1)
    };
    rows.iter().take(top).enumerate().map(row).collect()
}

/// Returns the exit code: 1 when there are no servers to choose from, 2 when none answers a ping or the options are
/// wrong.
pub async fn run(args: &[String]) -> u8 {
    let options = match Options::parse(args) {
        Ok(options) => options,
        Err(e) => {
            eprintln!("{e}");
            return 2;
        }
    };
    let servers = load_servers(&options.provider).await.unwrap_or_else(|e| {
        eprintln!("Couldn't download the server list: {e}");
        vec![]
    });
    let cities = group_by_city(&servers, options.free, SERVERS_PER_CITY);
    if cities.is_empty() {
        eprintln!("No WireGuard servers found for {}.", options.provider);
        return 1;
    }
    if options.cities {
        for (country, city) in cities.keys() {
            println!("{country}\t{city}");
        }
        return 0;
    }
    eprintln!("Pinging {} servers in {} cities...", cities.values().map(Vec::len).sum::<usize>(), cities.len());
    let rows = tokio::task::block_in_place(|| rank(cities, ping));
    if rows[0].1.is_none() {
        eprintln!("No VPN server answered a ping. Is ICMP blocked on this network?");
        return 2;
    }
    print!("{}", format_rows(&rows, options.top));
    0
}
