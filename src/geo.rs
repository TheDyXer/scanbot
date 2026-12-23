//! Countries and networks (AS numbers) of IP addresses: DB-IP's offline databases first, ip-api.com for what they
//! don't know.
use std::collections::BTreeMap;
use std::io::Read;
use std::net::IpAddr;
use std::path::{Path, PathBuf};
use std::sync::{Arc, LazyLock};
use std::time::{Duration, SystemTime};

use chrono::{DateTime, Datelike, Days, Utc};
use parking_lot::RwLock;
use regex::Regex;
use serde_json::{Value, json};
use tokio_util::sync::CancellationToken;
use tracing::{error, info, warn};

use crate::api::Pacer;
use crate::config::Settings;
use crate::net::reason;

const CHECK_INTERVAL: Duration = Duration::from_secs(86_400); // Between checks of the databases' age

/// IP -> country code
pub type Locations = BTreeMap<String, String>;
/// IP -> (AS number, organisation)
pub type Networks = BTreeMap<String, (u32, String)>;

type Reader = maxminddb::Reader<Vec<u8>>;

/// One of DB-IP's Lite databases (CC BY 4.0).
struct Database {
    label: &'static str,
    path: PathBuf,
    url: String,
    missing: &'static str,
    open: RwLock<Option<Arc<Reader>>>,
}

impl Database {
    /// Days since the file was built, or None if it's missing or unreadable.
    fn age_days(&self) -> Option<u64> {
        let built = Reader::open_readfile(&self.path).ok()?.metadata().build_time().ok()?;
        Some(SystemTime::now().duration_since(built).unwrap_or_default().as_secs() / 86_400)
    }

    fn writable(&self) -> bool {
        let probe = self.path.with_extension("mmdb.tmp");
        let writable = std::fs::File::create(&probe).is_ok();
        let _ = std::fs::remove_file(&probe);
        writable
    }

    /// Downloads this month's database, or last month's if this month's isn't published yet.
    async fn update(&self, http: &reqwest::Client) {
        let today = Utc::now().date_naive();
        let last_month = today - Days::new(today.day().into());
        for month in [today, last_month].map(|day| day.format("%Y-%m").to_string()) {
            match self.download(http, &month).await {
                Ok(None) => {}
                Ok(Some(data)) => {
                    // Write next to the old file, then swap, so a failed write never leaves half a database
                    let new = self.path.with_extension("mmdb.tmp");
                    match std::fs::write(&new, data).and_then(|()| std::fs::rename(&new, &self.path)) {
                        Ok(()) => info!("Downloaded the DB-IP {} database for {month}", self.label),
                        // e.g. a read-only install folder; keep using the old database if there is one
                        Err(e) => {
                            warn!("Could not save the {} database to {}: {e}", self.label, self.path.display());
                        }
                    }
                    return;
                }
                Err(e) => warn!("The {} database download failed: {e}", self.label),
            }
        }
    }

    /// None if there's no database for that month.
    async fn download(&self, http: &reqwest::Client, month: &str) -> Result<Option<Vec<u8>>, String> {
        let url = self.url.replace("{month}", month);
        let response = http.get(url).timeout(Duration::from_secs(120)).send().await.map_err(|e| reason(&e))?;
        if response.status() != 200 {
            return Ok(None);
        }
        let packed = response.bytes().await.map_err(|e| reason(&e))?;
        let mut data = Vec::new();
        flate2::read::GzDecoder::new(&packed[..]).read_to_end(&mut data).map_err(|e| e.to_string())?;
        Ok(Some(data))
    }

    /// Opens the database, downloading or refreshing it first if needed.
    async fn load(&self, http: &reqwest::Client, max_age: u64) {
        if self.age_days().is_none_or(|age| age > max_age) {
            self.update(http).await;
        }
        match Reader::open_readfile(&self.path) {
            Ok(reader) => {
                let built = reader.metadata().build_time().map(DateTime::<Utc>::from).unwrap_or_default();
                let label = self.label[..1].to_uppercase() + &self.label[1..];
                info!("{label} database loaded (DB-IP, built {})", built.format("%Y-%m-%d"));
                *self.open.write() = Some(Arc::new(reader));
            }
            Err(e) if self.open.read().is_none() => warn!("No {} database ({e}); {}", self.label, self.missing),
            Err(e) => warn!("Couldn't open the new {} database ({e}); still using the old one.", self.label),
        }
    }

    fn lookup<T: serde::de::DeserializeOwned>(&self, ip: &str, field: &str, subfield: Option<&str>) -> Option<T> {
        let database = self.open.read().clone()?;
        let record = database.lookup(ip.parse::<IpAddr>().ok()?).ok()?.decode::<Value>().ok()??;
        let value = subfield.map_or(&record[field], |subfield| &record[field][subfield]);
        serde_json::from_value(value.clone()).ok()
    }
}

pub struct Geo {
    http: reqwest::Client,
    batch_url: String,
    pacer: Pacer,
    max_age_days: u64,
    countries: Database,
    networks: Database,
}

impl Geo {
    /// `batch_url`: ip-api.com's batch endpoint. `database_url`: where DB-IP's files are.
    pub fn new(http: reqwest::Client, batch_url: &str, database_url: &str, settings: &Settings) -> Self {
        let database = |label, path: &Path, kind, missing| Database {
            label,
            path: path.to_path_buf(),
            url: format!("{database_url}/dbip-{kind}-lite-{{month}}.mmdb.gz"),
            missing,
            open: RwLock::new(None),
        };
        Self {
            http,
            batch_url: batch_url.to_string(),
            pacer: Pacer::new("ip-api.com", settings.geo_delay),
            max_age_days: settings.geo_db_max_age_days,
            countries: database("country", &settings.geo_db_path, "country", "flags come from ip-api.com only."),
            networks: database(
                "network",
                &settings.geo_asn_db_path,
                "asn",
                "networks come from ip-api.com, for the IPs it's asked about.",
            ),
        }
    }

    pub async fn load(&self) {
        self.countries.load(&self.http, self.max_age_days).await;
        self.networks.load(&self.http, self.max_age_days).await;
    }

    /// Checks the databases once a day, so a bot that runs for months still gets DB-IP's monthly updates.
    pub async fn watch(&self) {
        loop {
            tokio::time::sleep(CHECK_INTERVAL).await;
            for database in [&self.countries, &self.networks] {
                // Not writable with Docker: the databases are part of the image, which the weekly rebuild keeps fresh
                if database.age_days().is_none_or(|age| age > self.max_age_days) && database.writable() {
                    database.load(&self.http, self.max_age_days).await;
                }
            }
        }
    }

    /// Countries and networks of these addresses, from the offline databases. The network database only counts when
    /// it's open, so a failed download doesn't send every server to ip-api.com. Returns the unknown addresses too.
    pub fn lookup(&self, addresses: &[String]) -> (Locations, Networks, Vec<String>) {
        let (mut locations, mut networks, mut unknown) = (Locations::new(), Networks::new(), Vec::new());
        let has_networks = self.networks.open.read().is_some();
        for ip in addresses {
            let country: Option<String> = self.countries.lookup(ip, "country", Some("iso_code"));
            let network: Option<u32> = self.networks.lookup(ip, "autonomous_system_number", None);
            if country.is_none() || (has_networks && network.is_none()) {
                unknown.push(ip.clone());
            }
            if let Some(country) = country {
                locations.insert(ip.clone(), country);
            }
            if let Some(number) = network {
                let name = self.networks.lookup(ip, "autonomous_system_organization", None).unwrap_or_default();
                networks.insert(ip.clone(), (number, name));
            }
        }
        (locations, networks, unknown)
    }

    /// Asks ip-api.com about these addresses, at most 100 per request, and adds what's still missing. A rate limit, a
    /// server error or a network hiccup gets one more try; after that, those IPs get no flag.
    pub async fn ask_ip_api(
        &self,
        ips: &[String],
        locations: &mut Locations,
        networks: &mut Networks,
        stop: &CancellationToken,
    ) {
        for chunk in ips.chunks(100) {
            let query: Vec<Value> =
                chunk.iter().map(|ip| json!({"query": ip, "fields": "query,countryCode,as,isp"})).collect();
            for attempt in 0..2 {
                // Other scans may be using ip-api.com too, so wait for our turn
                tokio::select! {
                    () = stop.cancelled() => return,
                    () = self.pacer.wait() => {}
                }
                let (problem, retry) = match self.batch(&query).await {
                    Ok(answers) => {
                        for answer in answers {
                            // Like {"query": "1.2.3.4", "countryCode": "US", "as": "AS3320 ...", "isp": "..."}
                            let Some(ip) = answer["query"].as_str() else { continue };
                            if let Some(code) = answer["countryCode"].as_str() {
                                locations.entry(ip.to_string()).or_insert_with(|| code.to_string());
                            }
                            if let Some(network) = parse_as(&answer["as"], &answer["isp"]) {
                                networks.entry(ip.to_string()).or_insert(network);
                            }
                        }
                        break;
                    }
                    Err(problem) => problem,
                };
                if retry && attempt == 0 {
                    info!("Geolocation failed ({problem}); retrying once");
                } else {
                    warn!("Geolocation failed: {problem}");
                    break;
                }
            }
        }
    }

    /// An error is the problem, and whether it's worth another try.
    async fn batch(&self, query: &[Value]) -> Result<Vec<Value>, (String, bool)> {
        let request = self.http.post(&self.batch_url).json(query).timeout(Duration::from_secs(10));
        let response = request.send().await.map_err(|e| (reason(&e), true))?;
        let status = response.status().as_u16();
        if status != 200 {
            return Err((format!("HTTP {status}"), status == 429 || status >= 500));
        }
        response.json().await.map_err(|e| (reason(&e), true))
    }
}

/// ip-api.com's "as" field, like "AS8400 Telekom Srbija a.d.", as (8400, "Telekom Srbija a.d.").
pub fn parse_as(value: &Value, isp: &Value) -> Option<(u32, String)> {
    static AS: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^AS([0-9]+)\s*(.*)$").unwrap());
    let parts = AS.captures(value.as_str()?.trim())?;
    let name = Some(parts[2].trim()).filter(|name| !name.is_empty()).or(isp.as_str()).unwrap_or("");
    Some((parts[1].parse().ok()?, name.trim().to_string()))
}

/// Keeps the databases fresh in the background.
pub fn spawn_watcher(geo: Arc<Geo>) {
    tokio::spawn(async move {
        geo.watch().await;
        error!("The database watcher ended");
    });
}
