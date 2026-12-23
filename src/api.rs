//! Checks servers through mcstatus.io, and Java servers it can't check through mcsrvstat.us. (mcstatus.io's Bedrock
//! checks miss servers that are online, so Bedrock servers have no second opinion.)
use std::borrow::Cow;
use std::sync::LazyLock;
use std::time::Duration;

use parking_lot::Mutex;
use regex::Regex;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use tokio::time::{Instant, sleep_until};
use tracing::{info, warn};

use crate::config::{Settings, show_number};
use crate::ping::{Status, count, text};
use crate::targets::Edition;

pub const SERVER_TIMEOUT: u32 = 3; // Seconds mcstatus.io waits for a server before calling it offline (its default is 5)
const FAILURE_THRESHOLD: u32 = 5; // mcstatus.io failures in a row before ...
const PAUSE: Duration = Duration::from_secs(60); // ... Java servers are checked through mcsrvstat.us for this long
const SLOWDOWN_RESET: Duration = Duration::from_secs(60); // Without a rate limit before a pacer is back at full speed
const MAX_SLOWDOWN: u32 = 8; // A pacer slows down to at most this many times its normal spacing
const REQUEST_TIMEOUT: Duration = Duration::from_secs(10);

/// One online server, as it's saved and reported. Fields the source didn't report are None: a direct ping knows
/// latency, secure chat and Forge mods; mcstatus.io knows software, plugins and whether Mojang blocks the server;
/// Bedrock servers report a game mode, and to a direct ping a map name and brand.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Server {
    /// As written in the list
    pub ip: String,
    /// "Java" or "Bedrock"
    pub edition: String,
    /// Resolved IP, used for geolocation
    pub address: Option<String>,
    pub players: i64,
    pub max: i64,
    pub names: Vec<String>,
    pub version: String,
    pub motd: String,
    pub latency: Option<f64>,
    pub protocol: Option<i64>,
    pub secure_chat: Option<bool>,
    pub modded: Option<bool>,
    pub mod_count: Option<u64>,
    pub software: Option<String>,
    pub plugins: Option<Vec<String>>,
    pub eula_blocked: Option<bool>,
    pub gamemode: Option<String>,
    pub map: Option<String>,
    /// Bedrock: MCPE or MCEE (Education Edition)
    pub brand: Option<String>,
    /// Where the answer came from: "direct", "mcstatus.io" or "mcsrvstat.us"
    pub source: Option<String>,
}

fn clean_motd(motd: &str) -> String {
    motd.trim().replace('\n', "  ")
}

impl Server {
    pub fn from_ping(entry: &str, address: String, edition: Edition, status: Status) -> Self {
        Self {
            ip: entry.to_string(),
            edition: edition.label().to_string(),
            address: Some(address),
            players: status.players,
            max: status.max,
            names: status.names,
            version: status.version.filter(|v| !v.is_empty()).unwrap_or_else(|| "Unknown".to_string()),
            motd: clean_motd(&status.motd),
            latency: status.latency,
            protocol: status.protocol,
            secure_chat: status.secure_chat,
            modded: status.modded,
            mod_count: status.mod_count,
            gamemode: status.gamemode,
            map: status.map,
            brand: status.brand,
            source: Some("direct".to_string()),
            ..Default::default()
        }
    }

    /// What mcstatus.io and mcsrvstat.us name the same way.
    fn from_api(entry: &str, data: &Value, edition: Edition, source: &str) -> Self {
        let mods = data["mods"].as_array(); // Java only; empty (or missing) for a server without mods
        let plugins = data["plugins"].as_array();
        Self {
            ip: entry.to_string(),
            edition: edition.label().to_string(),
            players: count(&data["players"]["online"]),
            max: count(&data["players"]["max"]),
            modded: mods.map(|m| !m.is_empty()),
            mod_count: mods.map(|m| m.len() as u64).filter(|n| *n > 0),
            software: text(&data["software"]),
            plugins: plugins.map(|list| list.iter().filter_map(|p| p["name"].as_str()).map(String::from).collect()),
            eula_blocked: data["eula_blocked"].as_bool(),
            source: Some(source.to_string()),
            ..Default::default()
        }
    }

    /// An mcstatus.io answer, or None if the server is offline. Tolerates missing or oddly typed fields.
    pub fn from_mcstatus(entry: &str, data: &Value, edition: Edition) -> Option<Self> {
        if data["online"] != true {
            return None;
        }
        let first = |value: &Value, keys: &[&str]| keys.iter().find_map(|key| text(&value[key]));
        let players = data["players"]["list"].as_array().into_iter().flatten();
        let version = &data["version"]; // Bedrock only has "name"
        let bedrock = edition == Edition::Bedrock;
        Some(Self {
            address: text(&data["ip_address"]),
            names: players.filter_map(|p| text(p).or_else(|| first(p, &["name_clean", "name"]))).collect(),
            version: text(version)
                .or_else(|| first(version, &["name_clean", "name_raw", "name"]))
                .unwrap_or_else(|| "Unknown".to_string()),
            protocol: version["protocol"].as_i64(),
            motd: clean_motd(
                &text(&data["motd"]).or_else(|| first(&data["motd"], &["clean", "raw"])).unwrap_or_default(),
            ),
            gamemode: text(&data["gamemode"]),
            brand: text(&data["edition"]).filter(|_| bedrock),
            ..Self::from_api(entry, data, edition, "mcstatus.io")
        })
    }

    /// An mcsrvstat.us (API v3) answer for a Java server, or None if the server is offline. Its offline answers still
    /// carry an `ip` (sometimes 127.0.0.1), so nothing is read from them.
    pub fn from_mcsrvstat(entry: &str, data: &Value) -> Option<Self> {
        static CODES: LazyLock<Regex> = LazyLock::new(|| Regex::new("§.").unwrap());
        if data["online"] != true {
            return None;
        }
        // The version is free text, as the server sends it ("Paper 1.21.4", "We support: 1.20-1.21")
        let version = data["version"].as_str().map(|v| CODES.replace_all(v, "").trim().to_string());
        // The MOTD comes as a list of lines, with HTML entities (&gt;) in them
        let lines = data["motd"]["clean"].as_array().into_iter().flatten().filter_map(Value::as_str);
        let lines: Vec<Cow<str>> = lines.map(html_escape::decode_html_entities).collect();
        let lines: Vec<&str> = lines.iter().map(|line| line.trim()).collect();
        let players = data["players"]["list"].as_array().into_iter().flatten();
        Some(Self {
            address: data["ip"].as_str().map(String::from),
            names: players.filter_map(|p| text(&p["name"])).collect(),
            version: version.filter(|v| !v.is_empty()).unwrap_or_else(|| "Unknown".to_string()),
            protocol: data["protocol"]["version"].as_i64(),
            motd: clean_motd(&lines.join("  ")),
            ..Self::from_api(entry, data, Edition::Java, "mcsrvstat.us")
        })
    }
}

/// Spaces out requests to a rate-limited service. The services count requests per client IP, so all scans running at
/// the same time share one pacer each. Waiters are served in order, which makes concurrent scans take turns.
///
/// If the service rate-limits the bot anyway, `slow_down` doubles the spacing (up to MAX_SLOWDOWN times), and it goes
/// back to normal after SLOWDOWN_RESET without another rate limit.
pub struct Pacer {
    name: &'static str,
    interval: Duration,
    turn: tokio::sync::Mutex<()>,
    state: Mutex<PacerState>,
}

struct PacerState {
    next: Instant,
    factor: u32,
    /// When the spacing was last made longer
    penalised: Option<Instant>,
}

impl Pacer {
    pub fn new(name: &'static str, interval: f64) -> Self {
        Self {
            name,
            interval: Duration::from_secs_f64(interval),
            turn: tokio::sync::Mutex::new(()),
            state: Mutex::new(PacerState { next: Instant::now(), factor: 1, penalised: None }),
        }
    }

    pub async fn wait(&self) {
        let _turn = self.turn.lock().await;
        let next = self.state.lock().next;
        sleep_until(next).await;
        let mut state = self.state.lock();
        if state.factor > 1 && state.penalised.is_some_and(|at| at.elapsed() >= SLOWDOWN_RESET) {
            state.factor = 1;
            info!(
                "{} hasn't rate-limited the bot for {} s; back to one request every {} s",
                self.name,
                SLOWDOWN_RESET.as_secs(),
                show_number(self.interval.as_secs_f64())
            );
        }
        state.next = Instant::now() + self.interval * state.factor;
    }

    /// The service refused a request sent at `sent` as one too many. Requests sent before the last slowdown went out at
    /// the old speed, so their refusals don't slow it down again: one burst of refusals counts once.
    pub fn slow_down(&self, sent: Instant) {
        let mut state = self.state.lock();
        if state.penalised.is_some_and(|at| sent < at) {
            return;
        }
        let now = Instant::now();
        state.penalised = Some(now);
        if state.factor < MAX_SLOWDOWN {
            state.factor *= 2;
            warn!(
                "{} is rate-limiting the bot; spacing requests {} s apart until it stops",
                self.name,
                show_number((self.interval * state.factor).as_secs_f64())
            );
        }
        state.next = state.next.max(now + self.interval * state.factor);
    }
}

/// Whether mcstatus.io is answering. After FAILURE_THRESHOLD failures in a row (rate limits it kept up, server errors,
/// timeouts), Java servers are checked through mcsrvstat.us for PAUSE; then mcstatus.io gets the next one again.
/// Bedrock servers have nowhere else to go, so they keep asking mcstatus.io, and an answer to one of them ends the
/// pause too.
#[derive(Default)]
struct Health {
    failures: u32,
    paused_until: Option<Instant>,
}

impl Health {
    fn paused(&self) -> bool {
        self.paused_until.is_some_and(|until| Instant::now() < until)
    }

    fn failed(&mut self) {
        self.failures += 1;
        if self.failures >= FAILURE_THRESHOLD && !self.paused() {
            if self.failures == FAILURE_THRESHOLD {
                // Later pauses in the same outage aren't logged again
                warn!(
                    "mcstatus.io failed {} checks in a row; Java servers are checked through mcsrvstat.us for the \
                     next {} s",
                    self.failures,
                    PAUSE.as_secs()
                );
            }
            self.paused_until = Some(Instant::now() + PAUSE);
        }
    }

    fn answered(&mut self) {
        if self.failures >= FAILURE_THRESHOLD {
            info!("mcstatus.io answers again");
        }
        *self = Self::default();
    }
}

#[derive(Debug, PartialEq)]
pub enum Check {
    Online(Box<Server>),
    Offline,
    /// No service could check the server: it's neither online nor offline
    Unchecked,
}

impl From<Option<Server>> for Check {
    fn from(server: Option<Server>) -> Self {
        server.map_or(Self::Offline, |server| Self::Online(Box::new(server)))
    }
}

/// mcstatus.io and mcsrvstat.us, shared by all scans.
pub struct Api {
    http: reqwest::Client,
    mcstatus: String,
    mcsrvstat: String,
    query: bool,
    pub pacer: Pacer,
    mcsrvstat_pacer: Pacer,
    health: Mutex<Health>,
}

impl Api {
    /// `mcstatus` and `mcsrvstat`: the services' base URLs.
    pub fn new(http: reqwest::Client, mcstatus: &str, mcsrvstat: &str, settings: &Settings) -> Self {
        Self {
            http,
            mcstatus: mcstatus.to_string(),
            mcsrvstat: mcsrvstat.to_string(),
            query: settings.api_query,
            pacer: Pacer::new("mcstatus.io", settings.api_delay),
            mcsrvstat_pacer: Pacer::new("mcsrvstat.us", settings.mcsrvstat_delay),
            health: Mutex::default(),
        }
    }

    /// Asks mcstatus.io about a server, and for a Java server mcsrvstat.us when mcstatus.io can't answer (or has failed
    /// so often lately that it's paused).
    pub async fn check(&self, entry: &str, edition: Edition) -> Check {
        let java = edition == Edition::Java;
        if java && self.health.lock().paused() {
            return self.check_mcsrvstat(entry).await;
        }
        match self.check_mcstatus(entry, edition).await {
            Check::Unchecked if java => self.check_mcsrvstat(entry).await,
            outcome => outcome,
        }
    }

    /// The answer's status, and its JSON when that's 200. None if there was no (readable) answer.
    async fn get(&self, url: String) -> Option<(u16, Value)> {
        let response = self.http.get(url).timeout(REQUEST_TIMEOUT).send().await.ok()?;
        let status = response.status().as_u16();
        Some((status, if status == 200 { response.json().await.ok()? } else { Value::Null }))
    }

    /// Unchecked if mcstatus.io didn't answer: it kept rate-limiting the bot, had a server error, or timed out.
    async fn check_mcstatus(&self, entry: &str, edition: Edition) -> Check {
        let query = if edition == Edition::Java && !self.query { "&query=false" } else { "" };
        for attempt in 0..3 {
            let sent = Instant::now();
            let url = format!("{}/{}/{entry}?timeout={SERVER_TIMEOUT}{query}", self.mcstatus, edition.name());
            match self.get(url).await {
                Some((429, _)) => {
                    // Slow every scan's requests down, and try again in turn instead of calling it offline
                    self.pacer.slow_down(sent);
                    if attempt < 2 {
                        self.pacer.wait().await;
                    }
                }
                None | Some((500.., _)) => break,
                Some((status, data)) => {
                    self.health.lock().answered();
                    // Any other status: mcstatus.io answered but refused this address
                    return if status == 200 {
                        Server::from_mcstatus(entry, &data, edition).into()
                    } else {
                        Check::Offline
                    };
                }
            }
        }
        self.health.lock().failed();
        Check::Unchecked
    }

    /// Unchecked if mcsrvstat.us doesn't answer either. It keeps answers for 5 minutes, so a server that just came
    /// online can look offline.
    async fn check_mcsrvstat(&self, entry: &str) -> Check {
        for _ in 0..2 {
            self.mcsrvstat_pacer.wait().await;
            let sent = Instant::now();
            match self.get(format!("{}/{entry}", self.mcsrvstat)).await {
                Some((200, data)) => return Server::from_mcsrvstat(entry, &data).into(),
                Some((429, _)) => self.mcsrvstat_pacer.slow_down(sent),
                _ => break,
            }
        }
        Check::Unchecked
    }
}
