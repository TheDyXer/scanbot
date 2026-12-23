//! Moves a Mullvad VPN to another server when the current one is down: listed as offline on Mullvad's site, or not
//! letting pings through. The bot runs it after every VPN check, and tells gluetun which server to use through
//! gluetun's control server.
//!
//! The order to try servers in: the servers in the city picked at setup, then the next-fastest cities from the
//! installer's ping test (VPN_FALLBACK_CITIES). Once a better server has been up for a while, the VPN moves back to it.
//!
//! When a check fails, the bot first reconnects to the same server, and moves on if the next check fails too. gluetun
//! doesn't restart the VPN by itself here (HEALTH_RESTART_VPN=off in vpn.env): in gluetun v3.41.3, a server change
//! during its connection check makes it restart in a loop (qdm12/gluetun#3485), and the bot changes servers.
use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::time::Duration;

use reqwest::StatusCode;
use serde_json::{Value, json};
use tokio::time::Instant;
use tracing::{debug, info, warn};

use crate::config::Settings;
use crate::net::reason;
use crate::scan::App;

/// How long Mullvad's server list is reused
const RELAYS_MAX_AGE: Duration = Duration::from_secs(300);
/// VPN checks in a row that must fail before a server counts as unreachable
const FAILS_BEFORE_SWITCH: u32 = 2;
/// Before an unreachable server is tried again; doubles each time it fails again
const COOLDOWN: Duration = Duration::from_secs(30 * 60);
const MAX_COOLDOWN: Duration = Duration::from_secs(24 * 3600);
/// A better server must be listed as up this long before the VPN moves back to it
const STABLE_BEFORE_RETURN: Duration = Duration::from_secs(30 * 60);

/// What the switcher talks to: Mullvad's site and gluetun.
pub trait Vpn {
    /// Mullvad's WireGuard server list
    fn relays(&self) -> impl Future<Output = Result<Value, String>> + Send;
    /// Makes gluetun use that server. False if gluetun doesn't know it: its built-in list can be older than Mullvad's.
    fn set_server(&self, hostname: &str) -> impl Future<Output = Result<bool, String>> + Send;
    /// Makes gluetun connect to its server again
    fn reconnect(&self) -> impl Future<Output = Result<(), String>> + Send;
}

pub struct Gluetun(pub Arc<App>);

impl Gluetun {
    async fn put(&self, path: &str, body: &Value) -> Result<reqwest::Response, String> {
        let settings = &self.0.settings;
        let request = self.0.local.put(format!("{}/v1/vpn/{path}", settings.gluetun_url)).json(body);
        let request = request.header("X-API-Key", &settings.gluetun_api_key).timeout(Duration::from_secs(60));
        request.send().await.map_err(|e| reason(&e))
    }
}

fn refused(status: StatusCode) -> bool {
    matches!(status, StatusCode::UNAUTHORIZED | StatusCode::FORBIDDEN)
}

impl Vpn for Gluetun {
    async fn relays(&self) -> Result<Value, String> {
        // Over this machine's own connection, like the other APIs
        let request = self.0.http.get(&self.0.services.mullvad).timeout(Duration::from_secs(15));
        let response = request.send().await.and_then(reqwest::Response::error_for_status).map_err(|e| reason(&e))?;
        response.json().await.map_err(|e| reason(&e))
    }

    async fn set_server(&self, hostname: &str) -> Result<bool, String> {
        // gluetun ignores it when nothing changed, so repeating it costs nothing
        let body = json!({"provider": {"server_selection": {"hostnames": [hostname], "cities": [], "countries": []}}});
        let response = self.put("settings", &body).await?;
        match response.status() {
            StatusCode::BAD_REQUEST => {
                debug!("gluetun refused {hostname}: {}", response.text().await.unwrap_or_default().trim());
                Ok(false)
            }
            status if refused(status) => {
                Err("gluetun refused the API key (GLUETUN_API_KEY and vpn/auth/config.toml must match)".to_string())
            }
            _ => response.error_for_status().map(|_| true).map_err(|e| reason(&e)),
        }
    }

    async fn reconnect(&self) -> Result<(), String> {
        for status in ["stopped", "running"] {
            let response = self.put("status", &json!({"status": status})).await?;
            if refused(response.status()) {
                return Err("gluetun doesn't let this key reconnect the VPN yet. Run the installer again".to_string());
            }
            response.error_for_status().map_err(|e| reason(&e))?;
        }
        Ok(())
    }
}

#[derive(Clone, Debug)]
struct Relay {
    hostname: String,
    city: String,
    active: bool,
}

#[derive(PartialEq)]
enum Pin {
    Done,
    /// gluetun doesn't know the server
    Unknown,
    Error,
}

pub struct Switcher<V> {
    vpn: V,
    /// In the order to use them; the one picked at setup first
    pub cities: Vec<String>,
    /// The server gluetun was last told to use
    pub current: Option<String>,
    /// VPN checks in a row that failed on the current server
    fails: u32,
    /// Server -> when it may be used again
    cooldown: HashMap<String, Instant>,
    /// Server -> times it was unreachable since it last worked
    strikes: HashMap<String, u32>,
    /// Server -> since when Mullvad has listed it as up, without a break
    up_since: HashMap<String, Instant>,
    /// Servers gluetun doesn't know
    unknown: HashSet<String>,
    relays: Option<(Instant, Vec<Relay>)>,
    no_server_logged: bool,
    /// Reconnects are logged once per outage, and their errors once per kind
    reconnect_logged: bool,
    reconnect_error: Option<String>,
}

/// The cities to pick Mullvad servers from, or why server switching is off (None when the VPN isn't Mullvad).
pub fn switch_cities(settings: &Settings) -> Result<Vec<String>, Option<&'static str>> {
    if !settings.vpn() || !settings.vpn_provider.eq_ignore_ascii_case("mullvad") {
        return Err(None);
    }
    if settings.gluetun_url.is_empty() || settings.gluetun_api_key.is_empty() {
        return Err(Some("there's no GLUETUN_API_KEY. Run the installer again to turn it on."));
    }
    let names = |text: &str| -> Vec<String> {
        text.split(',').map(str::trim).filter(|city| !city.is_empty()).map(String::from).collect()
    };
    let mut cities = names(&settings.vpn_fallback_cities);
    if cities.is_empty() {
        cities = names(&settings.vpn_location);
        cities.truncate(1); // VPN_LOCATION is "City, Country"
        if let Some(city) = cities.first() {
            info!("No VPN_FALLBACK_CITIES: only servers in {city} are used. Run the installer again for more cities.");
        }
    }
    if cities.is_empty() {
        return Err(Some("no city to pick servers from (VPN_FALLBACK_CITIES)."));
    }
    Ok(cities)
}

impl<V: Vpn> Switcher<V> {
    pub fn new(cities: Vec<String>, vpn: V) -> Self {
        Self {
            vpn,
            cities,
            current: None,
            fails: 0,
            cooldown: HashMap::new(),
            strikes: HashMap::new(),
            up_since: HashMap::new(),
            unknown: HashSet::new(),
            relays: None,
            no_server_logged: false,
            reconnect_logged: false,
            reconnect_error: None,
        }
    }

    /// Mullvad's server list, at most RELAYS_MAX_AGE old (or fetched now). None if it can't be fetched.
    async fn relays(&mut self, fresh: bool) -> Option<Vec<Relay>> {
        if let Some((fetched, relays)) = &self.relays
            && !fresh
            && fetched.elapsed() < RELAYS_MAX_AGE
        {
            return Some(relays.clone());
        }
        let answer = self.vpn.relays().await;
        let list = answer.and_then(|answer| answer.as_array().cloned().ok_or("unexpected answer".to_string()));
        let list = list.inspect_err(|e| warn!("Could not get Mullvad's server list: {e}")).ok()?;
        let relays: Vec<Relay> = list
            .iter()
            .filter_map(|relay| {
                Some(Relay {
                    hostname: relay["hostname"].as_str()?.to_string(),
                    city: relay["city_name"].as_str().unwrap_or_default().to_lowercase(),
                    active: relay["active"] == true,
                })
            })
            .collect();
        self.relays = Some((Instant::now(), relays.clone()));
        Some(relays)
    }

    /// Every server in the chosen cities, best first: by city order, then by name.
    fn preference(&self, relays: &[Relay]) -> Vec<String> {
        let in_city = |city: &String| {
            let city = city.to_lowercase();
            let mut names: Vec<String> =
                relays.iter().filter(|relay| relay.city == city).map(|relay| relay.hostname.clone()).collect();
            names.sort();
            names
        };
        self.cities.iter().flat_map(in_city).collect()
    }

    /// Call after each VPN check with whether pings through the VPN worked. Returns true if gluetun was told to
    /// reconnect or to use another server, so the bot should check again soon.
    pub async fn tick(&mut self, vpn_ok: bool) -> bool {
        // After a failed check, only judge the server if Mullvad's site answers right now: if this machine's own
        // internet is down, the VPN looks down too, and switching wouldn't help
        let Some(relays) = self.relays(!vpn_ok).await else {
            // Don't judge any server, just keep gluetun on the current one
            if let Some(current) = self.current.clone() {
                if !vpn_ok {
                    return self.reconnect("Mullvad's server list can't be fetched either").await;
                }
                self.pin(&current, false).await;
            }
            return false;
        };
        let now = Instant::now();
        let active: HashSet<String> = relays.iter().filter(|r| r.active).map(|r| r.hostname.clone()).collect();
        self.up_since.retain(|hostname, _| active.contains(hostname));
        for hostname in &active {
            self.up_since.entry(hostname.clone()).or_insert(now);
        }
        let ordered = self.preference(&relays);

        let mut reason = None;
        // Only servers that may be used are tried; this one is passed over on top of that
        let mut skip = None;
        let mut better_only = false;
        match self.current.clone() {
            None => reason = Some("start".to_string()),
            Some(current) if !active.contains(&current) => {
                reason = Some(format!("{current} is listed as offline on Mullvad's site"));
                skip = Some(current);
            }
            Some(current) if !vpn_ok => {
                self.fails += 1;
                if self.fails >= FAILS_BEFORE_SWITCH {
                    reason = Some(format!("pings through {current} failed {} checks in a row", self.fails));
                    let strikes = self.strikes.entry(current.clone()).or_insert(0);
                    let wait = COOLDOWN.saturating_mul(1 << (*strikes).min(10)).min(MAX_COOLDOWN);
                    *strikes += 1;
                    self.cooldown.insert(current.clone(), now + wait);
                    self.up_since.insert(current, now); // Only "up for a while" again from now on
                }
            }
            Some(current) => {
                self.fails = 0;
                self.reconnect_logged = false;
                self.strikes.remove(&current);
                better_only = true;
            }
        }
        let usable = |hostname: &&String| {
            active.contains(*hostname)
                && !self.unknown.contains(*hostname)
                && self.cooldown.get(*hostname).is_none_or(|until| *until <= now)
                && Some(*hostname) != skip.as_ref()
        };
        let mut targets: Vec<String> = Vec::new();
        if better_only {
            let stable = |hostname: &&String| now - self.up_since[*hostname] >= STABLE_BEFORE_RETURN;
            let better = ordered.iter().take_while(|hostname| Some(*hostname) != self.current.as_ref());
            targets = better.filter(usable).filter(stable).cloned().collect();
            reason = targets.first().map(|best| format!("back to {best}, which has been up for a while"));
        } else if reason.is_some() {
            targets = ordered.iter().filter(usable).cloned().collect();
        }

        let Some(reason) = reason else {
            if !vpn_ok {
                return self.reconnect("pings through it failed").await; // First failure: same server again
            }
            if let Some(current) = self.current.clone() {
                self.pin(&current, true).await; // A no-op for gluetun unless it restarted and forgot
            }
            return false;
        };
        if targets.is_empty() {
            if !self.no_server_logged {
                let staying = self.current.as_deref().unwrap_or("gluetun's choice");
                let cities = self.cities.join(", ");
                warn!("No other Mullvad server in {cities} is available ({reason}); staying on {staying}");
                self.no_server_logged = true;
            }
            if let Some(current) = self.current.clone() {
                if !vpn_ok {
                    return self.reconnect("pings through it failed, and there's no other server to use").await;
                }
                self.pin(&current, true).await;
            }
            return false;
        }

        for hostname in targets {
            match self.pin(&hostname, false).await {
                Pin::Error => return false, // gluetun can't be reached right now; try again at the next check
                Pin::Unknown => {}
                Pin::Done => {
                    match &self.current {
                        None => info!("Using Mullvad server {hostname}"),
                        Some(old) => warn!("Switched Mullvad server from {old} to {hostname}: {reason}"),
                    }
                    self.current = Some(hostname);
                    self.fails = 0;
                    self.no_server_logged = false;
                    return true;
                }
            }
        }
        if self.current.is_some() && !vpn_ok {
            return self.reconnect("pings through it failed, and gluetun knows no other server").await;
        }
        false
    }

    /// Makes gluetun connect to its server again. Returns true if it was asked to.
    async fn reconnect(&mut self, why: &str) -> bool {
        if let Err(e) = self.vpn.reconnect().await {
            if self.reconnect_error.as_ref() != Some(&e) {
                warn!("Could not reconnect the VPN: {e}");
                self.reconnect_error = Some(e);
            }
            return false;
        }
        self.reconnect_error = None;
        if !self.reconnect_logged {
            info!("Reconnecting the VPN to {}: {why}", self.current.as_deref().unwrap_or("its server"));
            self.reconnect_logged = true;
        }
        true
    }

    /// Tells gluetun to use hostname.
    async fn pin(&mut self, hostname: &str, quiet: bool) -> Pin {
        match self.vpn.set_server(hostname).await {
            Ok(true) => Pin::Done,
            Ok(false) => {
                warn!("The VPN doesn't know Mullvad server {hostname} yet (its server list is older); skipping it");
                self.unknown.insert(hostname.to_string());
                if self.current.as_deref() == Some(hostname) {
                    self.current = None;
                }
                Pin::Unknown
            }
            Err(e) => {
                if quiet {
                    debug!("Could not tell the VPN to use {hostname}: {e}");
                } else {
                    warn!("Could not tell the VPN to use {hostname}: {e}");
                }
                Pin::Error
            }
        }
    }
}
