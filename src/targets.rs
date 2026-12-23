//! What to scan: the lines of a list file (addresses and ranges), and targets (an AS number's or a country's
//! networks, from RIPEstat, or a range). Anyone in the channel can start a scan, so it must never reach the machine
//! the bot runs on or the network behind it: only addresses on the public internet are kept.
use std::collections::HashSet;
use std::net::Ipv4Addr;
use std::sync::LazyLock;
use std::time::Duration;

use regex::{Captures, Regex};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::config::{Settings, commas};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Edition {
    Java,
    Bedrock,
}

impl Edition {
    pub fn parse(text: &str) -> Option<Self> {
        match text {
            "java" => Some(Self::Java),
            "bedrock" => Some(Self::Bedrock),
            _ => None,
        }
    }

    pub fn name(self) -> &'static str {
        if self == Self::Java { "java" } else { "bedrock" }
    }

    pub fn label(self) -> &'static str {
        if self == Self::Java { "Java" } else { "Bedrock" }
    }

    pub fn default_port(self) -> u16 {
        if self == Self::Java { 25565 } else { 19132 }
    }
}

const fn block(a: u8, b: u8, c: u8, prefix: u32) -> (u32, u32) {
    let first = u32::from_be_bytes([a, b, c, 0]);
    (first, first | (u32::MAX >> prefix))
}

/// Every block of addresses that aren't on the public internet, first and last address. They don't overlap.
const SPECIAL_NETWORKS: [(u32, u32); 15] = [
    block(0, 0, 0, 8),
    block(10, 0, 0, 8),
    block(100, 64, 0, 10),
    block(127, 0, 0, 8),
    block(169, 254, 0, 16),
    block(172, 16, 0, 12),
    block(192, 0, 0, 24),
    block(192, 0, 2, 24),
    block(192, 88, 99, 24),
    block(192, 168, 0, 16),
    block(198, 18, 0, 15),
    block(198, 51, 100, 24),
    block(203, 0, 113, 24),
    block(224, 0, 0, 4),
    block(240, 0, 0, 4),
];

pub fn is_public(ip: Ipv4Addr) -> bool {
    special_count(ip.into(), ip.into()) == 0
}

/// How many addresses from first to last are private or local.
fn special_count(first: u32, last: u32) -> usize {
    SPECIAL_NETWORKS.iter().map(|&(low, high)| range_size(first.max(low), last.min(high))).sum()
}

/// True if the whole range lies in one block that isn't public, like 10.0.0.0/8.
fn inside_special_network(first: u32, last: u32) -> bool {
    SPECIAL_NETWORKS.iter().any(|&(low, high)| low <= first && last <= high)
}

fn range_size(first: u32, last: u32) -> usize {
    if last < first { 0 } else { (last - first) as usize + 1 }
}

pub fn is_internal_name(host: &str) -> bool {
    let host = host.to_lowercase();
    let host = host.trim_end_matches('.');
    // Public names always contain a dot, so a bare name like "router" is a local one
    !host.contains('.')
        || [".localhost", ".local", ".lan", ".internal", ".home.arpa", ".localdomain"]
            .iter()
            .any(|suffix| host.ends_with(suffix))
}

/// "host" or "host:port" as (host, port).
pub fn split_entry(entry: &str) -> (&str, Option<&str>) {
    entry.split_once(':').map_or((entry, None), |(host, port)| (host, Some(port)))
}

/// Cheap check on a line from the file, before any lookups: host or IP, optionally with :port.
pub fn is_public_entry(entry: &str) -> bool {
    let host = split_entry(entry).0;
    host.parse().map_or_else(|_| !is_internal_name(host), is_public)
}

fn parse_port(port: &str) -> Option<u16> {
    port.parse().ok().filter(|p| *p > 0)
}

// Checked before plain addresses, which would take them for hostnames: a network (1.2.3.0/24), an inclusive range
// (1.2.3.10-1.2.3.20) or a wildcard (1.2.3.*), each with an optional :port for every address in it.
static NETWORK: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^([0-9]{1,3}(?:\.[0-9]{1,3}){3})/([0-9]{1,2})(?::([0-9]{1,5}))?$").unwrap());
static RANGE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"^([0-9]{1,3}(?:\.[0-9]{1,3}){3})-([0-9]{1,3}(?:\.[0-9]{1,3}){3})(?::([0-9]{1,5}))?$").unwrap()
});
static WILDCARD: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^([0-9]{1,3}\.[0-9]{1,3}\.[0-9]{1,3})\.\*(?::([0-9]{1,5}))?$").unwrap());
static ADDRESS: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^([A-Za-z0-9._-]+)(?::([0-9]{1,5}))?$").unwrap());

/// An address, or a name whose last part has a letter in it: no top-level domain is all digits, so 1.2.3.999 or
/// 1.2.3.4-9 are typos, not servers.
fn valid_entry(line: &str) -> bool {
    let Some(parts) = ADDRESS.captures(line) else { return false };
    let host = &parts[1];
    let last = host.trim_end_matches('.').rsplit('.').next().unwrap_or("");
    parts.get(2).is_none_or(|port| parse_port(port.as_str()).is_some())
        && (host.parse::<Ipv4Addr>().is_ok() || last.contains(|c: char| c.is_ascii_alphabetic()))
}

/// The addresses to scan, first to last, and the port for all of them (None for the default).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Range {
    pub first: u32,
    pub last: u32,
    pub port: Option<u16>,
}

/// A network's first and last address to scan: without its network and broadcast address, except in a /31 or /32.
fn network_bounds(address: u32, prefix: u32) -> (u32, u32) {
    let mask = u32::MAX.checked_shr(prefix).unwrap_or(0);
    let (first, last) = (address & !mask, address | mask);
    if prefix <= 30 { (first + 1, last - 1) } else { (first, last) }
}

/// A range line, or None if the line isn't one. An error if it looks like one but isn't valid: an address out of
/// range, a prefix longer than 32, a range that runs backwards, a port outside 1-65535.
fn parse_range(line: &str) -> Option<Result<Range, ()>> {
    let address = |text: &str| text.parse::<Ipv4Addr>().map(u32::from).map_err(|_| ());
    let port = |parts: &Captures, group| match parts.get(group) {
        Some(port) => parse_port(port.as_str()).map(Some).ok_or(()),
        None => Ok(None),
    };
    let network = |ip: &str, prefix: &str, port| {
        let prefix = prefix.parse().ok().filter(|p| *p <= 32).ok_or(())?;
        let (first, last) = network_bounds(address(ip)?, prefix);
        Ok(Range { first, last, port })
    };
    if let Some(m) = NETWORK.captures(line) {
        Some(port(&m, 3).and_then(|port| network(&m[1], &m[2], port)))
    } else if let Some(m) = RANGE.captures(line) {
        let range = || {
            let (first, last) = (address(&m[1])?, address(&m[2])?);
            if last < first { Err(()) } else { Ok(Range { first, last, port: port(&m, 3)? }) }
        };
        Some(range())
    } else {
        let m = WILDCARD.captures(line)?;
        Some(port(&m, 2).and_then(|port| network(&format!("{}.0", &m[1]), "24", port)))
    }
}

/// The public addresses from first to last, as list entries (with the port, when there is one), in order.
fn range_entries(first: u32, last: u32, port: Option<u16>) -> impl Iterator<Item = String> {
    let suffix = port.map(|p| format!(":{p}")).unwrap_or_default();
    (first..=last).map(Ipv4Addr::from).filter(|ip| is_public(*ip)).map(move |ip| format!("{ip}{suffix}"))
}

/// What makes two lines of a list the same server. Case and a trailing dot don't matter, and the edition's default
/// port is the same as no port, except for a Java hostname: without a port, the name's SRV record is looked up, which
/// can point somewhere else than port 25565 of the same name. Bedrock has no SRV records.
fn dedupe_key(entry: &str, edition: Edition) -> String {
    let (host, port) = split_entry(entry);
    let host = host.to_lowercase();
    let host = host.trim_end_matches('.');
    match port.and_then(parse_port) {
        Some(port)
            if port != edition.default_port() || (edition == Edition::Java && host.parse::<Ipv4Addr>().is_err()) =>
        {
            format!("{host}:{port}")
        }
        _ => host.to_string(),
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ParsedList {
    /// Unique public addresses to scan, in list order
    pub addresses: Vec<String>,
    /// Lines that aren't an address or a range
    pub invalid: usize,
    /// Addresses already in the list
    pub duplicates: usize,
    /// Private or local addresses (a range entirely inside one block counts once)
    pub blocked: usize,
    /// Range lines with public addresses in them, and how many public addresses they had
    pub expanded_lines: usize,
    pub expanded_addresses: usize,
}

/// Range lines may cover at most this many scans' worth of addresses together, counting repeats and overlaps each
/// time. Without this a small file repeating a big range 100,000 times would keep the bot busy for a long time.
const RANGE_WORK_FACTOR: usize = 2;

/// The servers in a list file. Blank lines and lines starting with # are ignored. A line is an address (IP or
/// hostname, optionally with a port) or a range line, which stands for every public address in it. Of two lines for
/// the same server (see `dedupe_key`) the first one is kept as it was written.
///
/// Fails, with the reply for the user, as soon as the list passes `limit` addresses, or a range line has more than
/// one scan takes, or the range lines together cover more than RANGE_WORK_FACTOR times that. (Range lines stay that
/// small however big a campaign may be: a list is held in memory, a target isn't.)
pub fn parse_list(text: &str, edition: Edition, limit: usize, settings: &Settings) -> Result<ParsedList, String> {
    let max_ips = settings.max_ips;
    let mut list = ParsedList::default();
    let mut seen = HashSet::new();
    let mut covered = 0;

    let mut add = |list: &mut ParsedList, entry: String, place: &dyn Fn() -> String| {
        let key = dedupe_key(&entry, edition);
        if seen.contains(&key) {
            list.duplicates += 1;
        } else if seen.len() >= limit {
            let what = if limit > max_ips { "a campaign" } else { "a scan" };
            return Err(format!(
                "❌ **Too many IPs:** {} takes the list past {limit} addresses, the most {what} takes.",
                place()
            ));
        } else {
            seen.insert(key);
            list.addresses.push(entry);
        }
        Ok(())
    };

    let text = text.replace("\r\n", "\n");
    let line_breaks = ['\n', '\r', '\x0b', '\x0c', '\x1c', '\x1d', '\x1e', '\u{85}', '\u{2028}', '\u{2029}'];
    for (number, line) in text.split(line_breaks).enumerate() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let place = || format!("line {} (`{line}`)", number + 1);
        let range = match parse_range(line) {
            Some(Ok(range)) => range,
            Some(Err(())) => {
                list.invalid += 1;
                continue;
            }
            None => {
                if !valid_entry(line) {
                    list.invalid += 1;
                } else if !is_public_entry(line) {
                    list.blocked += 1;
                } else {
                    add(&mut list, line.to_string(), &place)?;
                }
                continue;
            }
        };
        if inside_special_network(range.first, range.last) {
            list.blocked += 1; // Like 10.0.0.0/8: nothing in it is scanned, however big it is
            continue;
        }
        let size = range_size(range.first, range.last);
        if size > max_ips {
            let hint = if size <= settings.max_campaign_addresses {
                format!(" Scan it with `/scan target:cidr:{line}` instead: a target that big runs as a campaign.")
            } else {
                String::new()
            };
            return Err(format!(
                "❌ **Too many IPs:** {} has {} addresses; a range line in a list may have at most {max_ips}.{hint}",
                place(),
                commas(size)
            ));
        }
        covered += size;
        if covered > RANGE_WORK_FACTOR * max_ips {
            return Err(format!(
                "❌ **Too many IPs:** the range lines up to {} cover {} addresses, counting overlapping and repeated \
                 ranges each time; a list may cover at most {}, and a scan takes at most {max_ips}.",
                place(),
                commas(covered),
                RANGE_WORK_FACTOR * max_ips
            ));
        }
        let public = size - special_count(range.first, range.last);
        for entry in range_entries(range.first, range.last, range.port) {
            add(&mut list, entry, &place)?;
        }
        if public > 0 {
            list.expanded_lines += 1;
            list.expanded_addresses += public;
            list.blocked += size - public;
        } else {
            list.blocked += 1;
        }
    }
    Ok(list)
}

// --- Targets ---

pub const TARGET_EXAMPLES: &str = "`asn:AS8400`, `country:RS` or `cidr:1.2.3.0/24`";

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum TargetKind {
    Asn,
    Country,
    Cidr,
    /// The slash command passes anything on; the scan says what's wrong with it
    Invalid,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Target {
    pub kind: TargetKind,
    pub value: String,
}

impl Target {
    pub fn invalid(text: &str) -> Self {
        Self { kind: TargetKind::Invalid, value: text.trim().to_string() }
    }

    /// asn:..., country:... or cidr:... (any case), or a bare network, range or wildcard; None for anything else.
    pub fn parse(text: &str) -> Option<Self> {
        let text = text.trim();
        if let Some((kind, value)) = text.split_once(':') {
            let kind = match kind.to_lowercase().as_str() {
                "asn" => Some(TargetKind::Asn),
                "country" => Some(TargetKind::Country),
                "cidr" => Some(TargetKind::Cidr),
                _ => None,
            };
            if let Some(kind) = kind {
                return Some(Self { kind, value: value.trim().to_string() });
            }
        }
        parse_range(text).map(|_| Self { kind: TargetKind::Cidr, value: text.to_string() })
    }

    pub fn kind_name(&self) -> &'static str {
        match self.kind {
            TargetKind::Asn => "asn",
            TargetKind::Country => "country",
            TargetKind::Cidr => "cidr",
            TargetKind::Invalid => "invalid",
        }
    }
}

/// User input, safe to put between backticks in a reply.
fn shown(text: &str) -> String {
    let text = text.replace('`', "'");
    let text = text.trim();
    match text.char_indices().nth(60) {
        Some((end, _)) => format!("{}…", &text[..end]),
        None => text.to_string(),
    }
}

/// An `asn:` or `country:` target's value, checked: "AS8400" or "RS".
pub fn resource_name(target: &Target) -> Result<String, String> {
    let value = target.value.trim();
    if target.kind == TargetKind::Asn {
        let digits = value.get(..2).filter(|p| p.eq_ignore_ascii_case("as")).map_or(value, |_| &value[2..]);
        let number = Some(digits).filter(|d| d.len() <= 10 && d.bytes().all(|b| b.is_ascii_digit()));
        match number.and_then(|d| d.parse::<u32>().ok()).filter(|n| *n > 0) {
            Some(number) => Ok(format!("AS{number}")),
            None => Err(format!("`{}` isn't an AS number (like `asn:AS8400`).", shown(value))),
        }
    } else if value.len() == 2 && value.bytes().all(|b| b.is_ascii_alphabetic()) {
        Ok(value.to_uppercase())
    } else {
        Err(format!("`{}` isn't a two-letter country code (like `country:RS`).", shown(value)))
    }
}

/// [first, last] address ranges. A target too big for one scan is kept as these, and scanned part by part without
/// ever listing every address. Positions count every address in the spans, private ones included.
pub type Spans = Vec<[u32; 2]>;

pub fn span_count(spans: &[[u32; 2]]) -> usize {
    spans.iter().map(|&[first, last]| range_size(first, last)).sum()
}

/// The public addresses at positions start to stop - 1 of the spans, in order: one part of a campaign.
pub fn span_entries(spans: &[[u32; 2]], start: usize, stop: usize, port: Option<u16>) -> Vec<String> {
    let mut entries = Vec::new();
    let mut position = 0;
    for &[first, last] in spans {
        let size = range_size(first, last);
        let (from, to) = (start.max(position), stop.min(position + size));
        if from < to {
            let low = first + (from - position) as u32;
            entries.extend(range_entries(low, low + (to - from - 1) as u32, port));
        }
        position += size;
    }
    entries
}

/// The IPv4 networks among RIPEstat's prefixes as (address, prefix length), with overlapping and neighbouring ones
/// merged into the fewest networks.
pub fn ipv4_networks<'a>(prefixes: impl Iterator<Item = &'a str>) -> Vec<(u32, u32)> {
    let mut ranges: Vec<(u64, u64)> = prefixes
        .filter_map(|prefix| {
            let (address, length) = prefix.split_once('/').unwrap_or((prefix, "32"));
            let address = u64::from(u32::from(address.parse::<Ipv4Addr>().ok()?));
            let size = 1u64 << 32u32.checked_sub(length.parse().ok()?)?;
            Some((address / size * size, address / size * size + size))
        })
        .collect();
    ranges.sort_unstable();
    let mut merged: Vec<(u64, u64)> = Vec::new();
    for (start, end) in ranges {
        match merged.last_mut() {
            Some(last) if start <= last.1 => last.1 = last.1.max(end),
            _ => merged.push((start, end)),
        }
    }
    let mut networks = Vec::new();
    for (mut start, end) in merged {
        while start < end {
            // The biggest network that starts here and fits
            let aligned = if start == 0 { 32 } else { start.trailing_zeros().min(32) };
            let bits = aligned.min((end - start).ilog2());
            networks.push((start as u32, 32 - bits));
            start += 1 << bits;
        }
    }
    networks
}

/// Asks RIPEstat for the IPv4 networks an AS announces (its routing data of the last two weeks) or that are registered
/// to a country. `resource` is from `resource_name`. An error is the reason, for the user.
pub async fn ripestat_networks(
    http: &reqwest::Client,
    base: &str,
    kind: TargetKind,
    resource: &str,
) -> Result<Vec<(u32, u32)>, String> {
    let failed = |why: String| format!("RIPEstat {why} for {resource}. Try again later.");
    let (call, extra) = match kind {
        TargetKind::Asn => ("announced-prefixes", ""),
        _ => ("country-resource-list", "&v4_format=prefix"),
    };
    let request = http
        .get(format!("{base}/{call}/data.json?resource={resource}{extra}&sourceapp=scanbot"))
        .timeout(Duration::from_secs(30));
    let response = request.send().await.map_err(|e| failed(format!("didn't answer ({})", crate::net::reason(&e))))?;
    if response.status() != 200 {
        return Err(failed(format!("answered HTTP {}", response.status().as_u16())));
    }
    let answer: Value =
        response.json().await.map_err(|e| failed(format!("didn't answer ({})", crate::net::reason(&e))))?;
    let data = &answer["data"];
    if answer["status"] != "ok" || !data.is_object() {
        return Err(format!("RIPEstat couldn't look up {resource}. Try again later."));
    }
    let list = |value: &Value| value.as_array().cloned().unwrap_or_default();
    let (prefixes, nothing) = if kind == TargetKind::Asn {
        let prefixes = list(&data["prefixes"]).iter().map(|p| p["prefix"].clone()).collect();
        (prefixes, format!("{resource} announces no IPv4 prefixes."))
    } else {
        (list(&data["resources"]["ipv4"]), format!("No IPv4 space is registered to {resource}."))
    };
    let networks = ipv4_networks(prefixes.iter().filter_map(Value::as_str));
    if networks.is_empty() { Err(nothing) } else { Ok(networks) }
}

/// What to scan: a list of addresses, or for a target too big for one scan, spans expanded part by part.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Loaded {
    /// The addresses (none for spans), and what was skipped
    pub parsed: ParsedList,
    /// Where they came from, for the messages (None for a file)
    pub source: Option<String>,
    pub spans: Option<Spans>,
    /// The port for every address in the spans (None for the default)
    pub port: Option<u16>,
}

impl Loaded {
    /// How many addresses get scanned.
    pub fn total(&self) -> usize {
        self.spans.as_ref().map_or(self.parsed.addresses.len(), |spans| span_count(spans) - self.parsed.blocked)
    }

    /// Scans' worth of addresses: more than one makes it a campaign.
    pub fn parts(&self, max_ips: usize) -> usize {
        self.spans.as_ref().map_or(self.parsed.addresses.len(), |spans| span_count(spans)).div_ceil(max_ips).max(1)
    }
}

/// A target's addresses: the list itself, or spans when it's bigger than one scan (a campaign). `networks` are the ones
/// RIPEstat has for an `asn:` or `country:` target. An error is the reply for the user.
pub fn expand_target(target: &Target, networks: &[(u32, u32)], settings: &Settings) -> Result<Loaded, String> {
    let value = shown(&target.value);
    let (spans, port, source, label): (Spans, _, _, _) = match target.kind {
        TargetKind::Invalid => {
            return Err(format!("❌ `{value}` isn't a scan target. Use {TARGET_EXAMPLES}."));
        }
        TargetKind::Cidr => {
            let Some(Ok(Range { first, last, port })) = parse_range(&target.value) else {
                return Err(format!(
                    "❌ `{value}` isn't a network, range or wildcard (like `1.2.3.0/24`, `1.2.3.10-1.2.3.20` or \
                     `1.2.3.*`)."
                ));
            };
            if inside_special_network(first, last) {
                return Err(format!("❌ `{value}` is a private or local range: the bot only scans public servers."));
            }
            (vec![[first, last]], port, format!("`cidr:{value}`"), format!("cidr:{value}"))
        }
        TargetKind::Asn | TargetKind::Country => {
            let name = resource_name(target).map_err(|e| format!("❌ {e}"))?;
            let spans = networks.iter().map(|&(address, prefix)| network_bounds(address, prefix).into()).collect();
            let plural = if networks.len() == 1 { "" } else { "es" };
            let source = format!("{name} ({} prefix{plural})", networks.len());
            (spans, None, source.clone(), format!("{}:{source}", target.kind_name()))
        }
    };
    let count = span_count(&spans);
    let cap = settings.campaign_cap();
    if count > cap {
        let campaigns = cap > settings.max_ips;
        let part =
            if target.kind == TargetKind::Cidr { "" } else { " Scan part of it with `cidr:`, one prefix at a time." };
        let raise = if campaigns { " The bot's owner can raise MAX_CAMPAIGN_ADDRESSES." } else { "" };
        return Err(format!(
            "❌ **Too many IPs:** `{label}` has {} addresses; a {} takes at most {cap}.{part}{raise}",
            commas(count),
            if campaigns { "campaign" } else { "scan" }
        ));
    }
    let blocked = spans.iter().map(|&[first, last]| special_count(first, last)).sum();
    let mut parsed = ParsedList { blocked, ..Default::default() };
    let source = Some(source);
    if count > settings.max_ips {
        return Ok(Loaded { parsed, source, spans: Some(spans), port });
    }
    parsed.addresses = span_entries(&spans, 0, count, port);
    Ok(Loaded { parsed, source, spans: None, port: None })
}
