//! Settings from the environment (docker-compose.yml passes them on from .env). A value out of range stops the bot at
//! startup, naming the variable and the allowed range.
use std::path::{Path, PathBuf};

use crate::ping::MAX_TIMEOUT;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DnsMode {
    Auto,
    Dot,
    Doh,
}

#[derive(Clone, Debug)]
pub struct Settings {
    pub geo_db_path: PathBuf,
    pub geo_asn_db_path: PathBuf,
    /// Running and recent scans are saved here, so that a restart resumes them. With Docker: ./state, at /state
    pub state_dir: PathBuf,
    pub geo_db_max_age_days: u64,
    pub max_ips: usize,
    /// Scans running at the same time (one per user); more wait in a queue
    pub max_scans: usize,
    /// Direct pings in flight at the same time per scan, and for all scans together. Pings to addresses that don't
    /// answer wait out `direct_timeout`, so on mostly dead ranges a scan checks about this many per timeout.
    pub direct_concurrency: usize,
    pub direct_concurrency_total: usize,
    pub direct_timeout: f64,
    /// mcstatus.io allows 5 requests a second per IP, shared by all scans
    pub api_delay: f64,
    /// Whether mcstatus.io also asks Java servers over the query protocol: software, plugins, full player lists
    pub api_query: bool,
    /// mcsrvstat.us publishes no limit, so the bot asks it at most twice a second, shared by all scans
    pub mcsrvstat_delay: f64,
    /// ip-api.com's batch endpoint allows 15 requests a minute, shared by all scans
    pub geo_delay: f64,
    pub progress_interval: u64,
    /// Without the VPN: seconds between new tries of direct pings while they don't work
    pub direct_recheck: u64,
    /// Seconds between saves of a running scan's progress: a crash loses at most this much of a scan
    pub checkpoint_interval: u64,
    /// Ended scans kept on disk per user, with their results
    pub keep_finished: usize,
    /// The most addresses a campaign scans. A list or target bigger than `max_ips` runs as a campaign: in parts of
    /// `max_ips`, one after another in one slot, after a preview. Below `max_ips`: no campaigns.
    pub max_campaign_addresses: usize,
    /// Each campaign holds a scan slot for hours, so the other slots stay free for normal scans
    pub max_campaigns: usize,
    pub max_file_bytes: u64,
    /// With the VPN, pings are sent by the pinger inside the VPN container; everything else uses this machine's
    /// connection. Set by docker-compose.vpn.yml; empty means the bot pings servers itself.
    pub pinger_url: String,
    pub gluetun_url: String,
    pub gluetun_api_key: String,
    pub vpn_provider: String,
    pub vpn_location: String,
    pub vpn_fallback_cities: String,
    /// Slash commands need no privileged intent. The Message Content intent is only for the ! commands, so
    /// SLASH_ONLY=1 lets the bot run with that switch off in the Developer Portal.
    pub slash_only: bool,
    pub dns: DnsMode,
}

/// 30000 -> "30,000"
pub fn commas(n: impl TryInto<u64>) -> String {
    let digits = n.try_into().unwrap_or(0).to_string();
    let mut out = String::new();
    for (i, digit) in digits.chars().enumerate() {
        if i > 0 && (digits.len() - i).is_multiple_of(3) {
            out.push(',');
        }
        out.push(digit);
    }
    out
}

/// 0.2 -> "0.2", 3.0 -> "3", 30000.0 -> "30,000"
pub fn show_number(n: f64) -> String {
    if n.fract() == 0.0 && n >= 0.0 { commas(n as u64) } else { format!("{}", (n * 1e6).round() / 1e6) }
}

struct Env<'a>(&'a dyn Fn(&str) -> Option<String>);

impl Env<'_> {
    /// Compose passes unset variables on as empty ones, so empty means unset
    fn get(&self, name: &str) -> String {
        (self.0)(name).unwrap_or_default().trim().to_string()
    }

    fn number(&self, name: &str, default: f64, min: f64, max: f64, whole: bool, why: &str) -> Result<f64, String> {
        let raw = self.get(name);
        if raw.is_empty() {
            return Ok(default);
        }
        let text = raw.replace('_', "");
        let value = if whole { text.parse::<i64>().ok().map(|n| n as f64) } else { text.parse().ok() };
        value.filter(|v| (min..=max).contains(v)).ok_or_else(|| {
            let kind = if whole { "a whole number" } else { "a number" };
            format!("{name} must be {kind} from {} to {}, not '{raw}'{why}", show_number(min), show_number(max))
        })
    }

    fn int(&self, name: &str, default: u64, min: u64, max: u64) -> Result<u64, String> {
        self.number(name, default as f64, min as f64, max as f64, true, "").map(|n| n as u64)
    }

    fn size(&self, name: &str, default: usize, min: u64, max: u64) -> Result<usize, String> {
        self.int(name, default as u64, min, max).map(|n| n as usize)
    }

    fn float(&self, name: &str, default: f64, min: f64, max: f64) -> Result<f64, String> {
        self.number(name, default, min, max, false, "")
    }

    fn switch(&self, name: &str, default: bool) -> Result<bool, String> {
        let raw = self.get(name);
        match raw.to_lowercase().as_str() {
            "" => Ok(default),
            "1" | "true" | "yes" | "on" => Ok(true),
            "0" | "false" | "no" | "off" => Ok(false),
            _ => Err(format!("{name} must be on or off, not '{raw}'")),
        }
    }

    fn path(&self, name: &str, folder: &Path, file: &str) -> PathBuf {
        let value = self.get(name);
        if value.is_empty() { folder.join(file) } else { value.into() }
    }

    fn url(&self, name: &str) -> String {
        self.get(name).trim_end_matches('/').to_string()
    }

    fn quoted(&self, name: &str) -> String {
        self.get(name).trim_matches('"').to_string()
    }
}

impl Settings {
    /// `folder`: where the databases and saved scans are unless set otherwise (next to the program).
    pub fn load(env: &dyn Fn(&str) -> Option<String>, folder: &Path) -> Result<Self, String> {
        let env = Env(env);
        let direct_concurrency = env.size("DIRECT_CONCURRENCY", 300, 1, 2000)?;
        Ok(Self {
            geo_db_path: env.path("GEO_DB_PATH", folder, "dbip-country-lite.mmdb"),
            geo_asn_db_path: env.path("GEO_ASN_DB_PATH", folder, "dbip-asn-lite.mmdb"),
            state_dir: env.path("STATE_DIR", folder, "state"),
            geo_db_max_age_days: env.int("GEO_DB_MAX_AGE_DAYS", 40, 1, 3650)?,
            max_ips: env.size("MAX_IPS_PER_SCAN", 30_000, 1, 1_000_000)?,
            max_scans: env.size("MAX_CONCURRENT_SCANS", 5, 1, 50)?,
            direct_concurrency,
            direct_concurrency_total: env.size("DIRECT_CONCURRENCY_TOTAL", 2 * direct_concurrency, 1, 20_000)?,
            direct_timeout: env.number(
                "DIRECT_TIMEOUT",
                3.0,
                0.5,
                MAX_TIMEOUT,
                false,
                &format!(" (the pinger waits at most {MAX_TIMEOUT} seconds)"),
            )?,
            api_delay: env.float("API_DELAY", 0.2, 0.05, 60.0)?,
            api_query: env.switch("API_QUERY", true)?,
            mcsrvstat_delay: env.float("MCSRVSTAT_DELAY", 0.5, 0.1, 60.0)?,
            geo_delay: env.float("GEO_DELAY", 4.0, 0.0, 600.0)?,
            progress_interval: env.int("PROGRESS_INTERVAL", 3, 2, 600)?,
            direct_recheck: env.int("DIRECT_RECHECK", 300, 10, 86_400)?,
            checkpoint_interval: env.int("CHECKPOINT_INTERVAL", 10, 2, 600)?,
            keep_finished: env.size("KEEP_FINISHED_PER_USER", 5, 2, 1000)?,
            max_campaign_addresses: env.size("MAX_CAMPAIGN_ADDRESSES", 2_000_000, 1, 20_000_000)?,
            max_campaigns: env.size("MAX_CONCURRENT_CAMPAIGNS", 1, 1, 50)?,
            max_file_bytes: env.int("MAX_FILE_BYTES", 20_000_000, 100_000, 1_000_000_000)?,
            pinger_url: env.url("PINGER_URL"),
            gluetun_url: env.url("GLUETUN_URL"),
            gluetun_api_key: env.get("GLUETUN_API_KEY"),
            vpn_provider: env.quoted("VPN_PROVIDER"),
            vpn_location: env.quoted("VPN_LOCATION"),
            vpn_fallback_cities: env.quoted("VPN_FALLBACK_CITIES"),
            slash_only: matches!(env.get("SLASH_ONLY").to_lowercase().as_str(), "1" | "true" | "yes" | "on"),
            dns: match env.get("DNS_TRANSPORT").to_lowercase().as_str() {
                "" | "auto" => DnsMode::Auto,
                "dot" => DnsMode::Dot,
                "doh" => DnsMode::Doh,
                other => return Err(format!("DNS_TRANSPORT must be one of auto, dot, doh, not '{other}'")),
            },
        })
    }

    /// Whether pings go through the VPN's pinger. They never fall back to this machine's own connection.
    pub fn vpn(&self) -> bool {
        !self.pinger_url.is_empty()
    }

    /// The most addresses one list or target may have: a campaign's, or a scan's when campaigns are off.
    pub fn campaign_cap(&self) -> usize {
        self.max_ips.max(self.max_campaign_addresses)
    }
}
