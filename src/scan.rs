//! Scans: who may start when (slots and the queue), pinging and asking the APIs, and resuming after a restart.
use std::future::Future;
use std::panic::AssertUnwindSafe;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use futures::{FutureExt, StreamExt, stream};
use indexmap::IndexMap;
use parking_lot::Mutex;
use serde_json::{Value, json};
use tokio::sync::Semaphore;
use tokio::time::{Instant, sleep, timeout};
use tokio_util::sync::CancellationToken;
use tracing::{error, info, warn};

use crate::api::{Api, Check, Server};
use crate::config::{Settings, commas, show_number};
use crate::discord::{Ctx, Gateway, Posted};
use crate::geo::Geo;
use crate::jobs::{self, Cursor, Job, JobStatus, JobStore, Phase};
use crate::net::{Blocked, Dns};
use crate::ping::{self, Status};
use crate::report::{self, Ending};
use crate::targets::{Edition, Target, TargetKind, is_public_entry, split_entry};

/// Seconds running scans get to post what they found when the bot is stopped (Docker allows 45)
const SHUTDOWN_GRACE: Duration = Duration::from_secs(35);
/// RIPEstat's answer for a target is kept this long, so confirming a campaign is instant
const TARGET_CACHE: Duration = Duration::from_secs(600);
/// With the VPN: between checks while pings through it fail, and while they work
pub const VPN_CHECK_DOWN: Duration = Duration::from_secs(60);
pub const VPN_CHECK_UP: Duration = Duration::from_secs(300);

/// The outside services' addresses, and the servers pinged at startup to see if direct pings work from this network
/// (one answer is enough). Direct pings connect to the server's IP, so these must answer that way (Hypixel, for one,
/// routes by hostname).
pub struct Services {
    pub mcstatus: String,
    pub mcsrvstat: String,
    pub ip_api: String,
    pub databases: String,
    pub ripestat: String,
    pub mullvad: String,
    pub java_probes: Vec<String>,
    pub bedrock_probes: Vec<String>,
}

impl Default for Services {
    fn default() -> Self {
        let owned = |names: [&str; 3]| names.map(String::from).to_vec();
        Self {
            mcstatus: "https://api.mcstatus.io/v2/status".into(),
            mcsrvstat: "https://api.mcsrvstat.us/3".into(),
            ip_api: "http://ip-api.com/batch".into(),
            databases: "https://download.db-ip.com/free".into(),
            ripestat: "https://stat.ripe.net/data".into(),
            mullvad: "https://api.mullvad.net/www/relays/wireguard/".into(),
            java_probes: owned(["demo.mcstatus.io", "play.cubecraft.net", "play.wynncraft.com"]),
            bedrock_probes: owned(["demo.mcstatus.io", "play.cubecraft.net", "geo.hivebedrock.network"]),
        }
    }
}

// --- Slots and the queue ---

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StopReason {
    /// Someone used /stop on it
    User,
    /// The bot is shutting down
    Restart,
}

/// One user's scan. Each has its own stop switch, so several people can scan at the same time without stopping or
/// overwriting each other.
pub struct Scan {
    pub owner: u64,
    pub owner_name: String,
    /// Server it was started in (None in DMs), for moderators' /stop
    pub guild: Option<u64>,
    pub stop: CancellationToken,
    /// Set when a queued scan may start, or was cancelled
    turn: CancellationToken,
    /// Set once it has finished, results posted, and been forgotten
    done: CancellationToken,
    // These only change while the registry is locked
    running: AtomicBool,
    /// It scans in more than one part, so it holds its slot for hours (a /rescan that big counts too)
    campaign: AtomicBool,
    /// It got somewhere before a restart
    has_progress: AtomicBool,
    /// Who stopped it, and why
    stopped: Mutex<(Option<u64>, Option<StopReason>)>,
}

impl Scan {
    pub fn new(owner: u64, owner_name: &str, guild: Option<u64>) -> Arc<Self> {
        Arc::new(Self {
            owner,
            owner_name: owner_name.to_string(),
            guild,
            stop: CancellationToken::new(),
            turn: CancellationToken::new(),
            done: CancellationToken::new(),
            running: AtomicBool::new(false),
            campaign: AtomicBool::new(false),
            has_progress: AtomicBool::new(false),
            stopped: Mutex::default(),
        })
    }

    pub fn set_job(&self, job: &Job) {
        self.campaign.store(job.parts > 1, Ordering::Relaxed);
        self.has_progress.store(job.has_progress(), Ordering::Relaxed);
    }

    pub fn running(&self) -> bool {
        self.running.load(Ordering::Relaxed)
    }

    fn campaign(&self) -> bool {
        self.campaign.load(Ordering::Relaxed)
    }

    /// Whether it has anything to post when it's stopped.
    pub fn started(&self) -> bool {
        self.running() || self.has_progress.load(Ordering::Relaxed)
    }
}

pub struct Registry {
    max_scans: usize,
    max_campaigns: usize,
    /// User ID -> that user's scan, queued or running
    pub scans: IndexMap<u64, Arc<Scan>>,
    /// Scans waiting for a free slot, oldest first
    pub queue: Vec<Arc<Scan>>,
    /// No new scans, and queued ones don't start
    pub shutting_down: bool,
}

impl Registry {
    pub fn new(settings: &Settings) -> Self {
        Self {
            max_scans: settings.max_scans,
            max_campaigns: settings.max_campaigns,
            scans: IndexMap::new(),
            queue: vec![],
            shutting_down: false,
        }
    }

    pub fn running(&self) -> usize {
        self.scans.values().filter(|s| s.running()).count()
    }

    pub fn running_campaigns(&self) -> usize {
        self.scans.values().filter(|s| s.running() && s.campaign()).count()
    }

    pub fn campaigns_full(&self) -> bool {
        self.running_campaigns() >= self.max_campaigns
    }

    /// Whether a scan could take a slot now: one is free, and for a campaign, not too many of those run.
    fn may_start(&self, scan: &Scan) -> bool {
        self.running() < self.max_scans && !(scan.campaign() && self.campaigns_full())
    }

    /// Starts the scan right away if it may take a slot and no queued scan could take it first, otherwise queues it.
    /// Returns its place in the queue, or 0 if it can start now (or was stopped already). A queued campaign that is
    /// only waiting for a campaign slot doesn't hold up a normal scan.
    pub fn claim_slot(&mut self, scan: &Arc<Scan>) -> usize {
        if scan.stop.is_cancelled() {
            return 0;
        }
        if self.may_start(scan) && !self.queue.iter().any(|queued| self.may_start(queued)) {
            scan.running.store(true, Ordering::Relaxed);
            return 0;
        }
        self.queue.push(scan.clone());
        self.queue.len()
    }

    /// Hands free slots to queued scans, oldest first, passing over campaigns while too many are running.
    fn start_queued(&mut self) {
        while !self.shutting_down
            && let Some(next) = self.queue.iter().position(|scan| self.may_start(scan))
        {
            let scan = self.queue.remove(next);
            scan.running.store(true, Ordering::Relaxed);
            scan.turn.cancel();
        }
    }

    pub fn request_stop(&mut self, scan: &Arc<Scan>, by: Option<u64>, reason: StopReason) {
        let mut stopped = scan.stopped.lock();
        stopped.0 = by;
        if stopped.1 != Some(StopReason::Restart) {
            stopped.1 = Some(reason); // Once the bot is shutting down, that's what the owner needs to hear
        }
        drop(stopped);
        scan.stop.cancel();
        if let Some(place) = self.queue.iter().position(|queued| Arc::ptr_eq(queued, scan)) {
            // Never started: take it out of the queue and wake it up so it can finish
            self.queue.remove(place);
            scan.turn.cancel();
        }
    }

    /// Forgets a finished, stopped or cancelled scan and lets the next queued one start.
    pub fn release(&mut self, scan: &Arc<Scan>) {
        if self.scans.get(&scan.owner).is_some_and(|current| Arc::ptr_eq(current, scan)) {
            self.scans.shift_remove(&scan.owner);
        }
        self.queue.retain(|queued| !Arc::ptr_eq(queued, scan));
        scan.running.store(false, Ordering::Relaxed);
        self.start_queued();
        scan.done.cancel();
    }

    /// How many campaigns are running and how many may, for the queue message and the preview.
    pub fn campaigns_running_text(&self) -> String {
        let running = self.running_campaigns();
        let now = if running == 1 {
            "A campaign is already running".to_string()
        } else {
            format!("{running} campaigns are already running")
        };
        match self.max_campaigns {
            1 => format!("{now} (only one runs at a time)"),
            max => format!("{now} (at most {max} at a time)"),
        }
    }
}

/// Frees a scan's slot when it ends, whatever happens.
struct Slot(Arc<App>, Arc<Scan>);

impl Drop for Slot {
    fn drop(&mut self) {
        self.0.registry.lock().release(&self.1);
        self.0.update_presence();
    }
}

// --- The running scan ---

/// A scan's progress, shared by its pings, its progress message and its saves.
pub struct Live {
    pub job: Job,
    pub phase: String,
    pub done: usize,
    pub total: usize,
    /// Servers of this phase that are checked. They're checked many at once and finish out of order, so a few past the
    /// job's cursor may be checked too; a resumed scan checks those again.
    checked: Vec<bool>,
    offset: usize,
    /// The phase running now, for the speed line
    timing: Option<Timing>,
    began: Instant,
    elapsed_before: f64,
}

struct Timing {
    phase: Phase,
    /// Its figures from before a restart
    before: Option<(i64, f64)>,
    start: usize,
    blocked_before: usize,
    began: Instant,
}

impl Live {
    fn new(job: Job) -> Self {
        Self {
            phase: "Starting".to_string(),
            done: 0,
            total: job.total,
            checked: vec![],
            offset: 0,
            timing: None,
            began: Instant::now(),
            elapsed_before: job.elapsed,
            job,
        }
    }

    pub fn progress_text(&self) -> String {
        let job = &self.job;
        let part =
            if job.parts > 1 { format!("Part {}/{} · ", job.cursor.part + 1, job.parts) } else { String::new() };
        format!(
            "🔎 {} · {part}**{}:** {}/{} · **Found:** {}",
            job.owner_mention,
            self.phase,
            self.done,
            self.total,
            job.results.len()
        )
    }

    /// Starts checking `count` servers, the rest of a list whose first `offset` were checked before a restart.
    fn begin(&mut self, phase: &str, offset: usize, count: usize) {
        self.phase = phase.to_string();
        (self.done, self.total, self.offset) = (offset, offset + count, offset);
        self.checked = vec![false; count];
        self.job.cursor.index = offset;
    }

    fn checked(&mut self, index: usize) {
        self.done += 1;
        self.checked[index] = true;
        while self.checked.get(self.job.cursor.index - self.offset) == Some(&true) {
            self.job.cursor.index += 1;
        }
    }

    /// Times a phase, from here to `stop_timing`. Saved as it goes, so a crash doesn't lose the time it ran.
    fn start_timing(&mut self, phase: Phase) {
        let timings = &self.job.timings;
        self.timing = Some(Timing {
            phase,
            before: if phase == Phase::Direct { timings.direct } else { timings.api },
            start: self.job.cursor.index,
            blocked_before: self.job.blocked.len(),
            began: Instant::now(),
        });
    }

    fn measure(&mut self) {
        let Some(timing) = &self.timing else { return };
        let (count, seconds) = timing.before.unwrap_or_default();
        let blocked = self.job.blocked.len() - timing.blocked_before;
        let checked = self.job.cursor.index as i64 - timing.start as i64 - blocked as i64;
        let figures = Some((count + checked, seconds + timing.began.elapsed().as_secs_f64()));
        match timing.phase {
            Phase::Direct => self.job.timings.direct = figures,
            _ => self.job.timings.api = figures,
        }
    }

    fn stop_timing(&mut self) {
        self.measure();
        self.timing = None;
    }

    /// Brings the job's times up to date, ready to save.
    fn sync(&mut self) {
        self.job.elapsed = self.elapsed_before + self.began.elapsed().as_secs_f64();
        self.measure();
    }
}

/// Whether direct pings work. Java's and Bedrock's are apart: Bedrock's is UDP, so it can work when Java's TCP port is
/// blocked.
#[derive(Clone, Copy, Default)]
pub struct DirectPings {
    pub java: bool,
    pub bedrock: bool,
    /// When the probes last ran
    pub probed: Option<Instant>,
}

/// An `asn:` or `country:` target's networks, and when they were fetched
type CachedTarget = (Instant, Arc<Vec<(u32, u32)>>);

/// The bot: everything its scans share.
pub struct App {
    pub settings: Settings,
    pub services: Services,
    pub dns: Dns,
    /// For everything that reaches the internet
    pub http: reqwest::Client,
    /// For the pinger and gluetun, in the Docker network
    pub local: reqwest::Client,
    pub api: Api,
    pub geo: Arc<Geo>,
    /// Where scans are saved, or None when they can't be
    pub store: Option<JobStore>,
    pub registry: Mutex<Registry>,
    pub direct: Mutex<DirectPings>,
    /// The bot-wide limit on direct pings in flight. Every ping to an address that doesn't answer leaves a
    /// connection-tracking entry behind for a while (in Docker's NAT and in the VPN container), and too many of those
    /// make the machine drop packets, Discord's included.
    ping_slots: Semaphore,
    targets: Mutex<IndexMap<(TargetKind, String), CachedTarget>>,
    /// The connection to Discord, once there is one
    pub gateway: Gateway,
}

impl App {
    pub fn new(settings: Settings, services: Services, dns: Dns, store: Option<JobStore>) -> Arc<Self> {
        let http = dns.http_client();
        Arc::new(Self {
            api: Api::new(http.clone(), &services.mcstatus, &services.mcsrvstat, &settings),
            geo: Arc::new(Geo::new(http.clone(), &services.ip_api, &services.databases, &settings)),
            registry: Mutex::new(Registry::new(&settings)),
            direct: Mutex::default(),
            ping_slots: Semaphore::new(settings.direct_concurrency_total),
            targets: Mutex::default(),
            gateway: Gateway::default(),
            local: crate::net::local_client(),
            http,
            store,
            dns,
            services,
            settings,
        })
    }

    // --- Direct pings ---

    /// The only place a server gets pinged. Without the VPN the bot pings it itself. With it, the pinger in the VPN
    /// container does, and if the pinger can't be reached the answer is None: a ping never falls back to this
    /// machine's own connection.
    async fn ping_server(&self, ip: std::net::Ipv4Addr, port: u16, edition: Edition) -> Option<Status> {
        let wait = self.settings.direct_timeout;
        if !self.settings.vpn() {
            return ping::ping(ip, port, edition, Duration::from_secs_f64(wait)).await;
        }
        let request = json!({"edition": edition, "ip": ip, "port": port, "timeout": wait});
        let request = self.local.post(format!("{}/ping", self.settings.pinger_url)).json(&request);
        let response = request.timeout(Duration::from_secs_f64(wait + 2.0)).send().await.ok()?;
        if response.status() != 200 {
            return None;
        }
        Status::from_pinger(&response.json::<Value>().await.ok()?)
    }

    /// Pings a list entry's server. Returns None if it doesn't answer, and Blocked, without contacting anything, if
    /// it's at a private or local address.
    pub async fn check_direct(&self, entry: &str, edition: Edition) -> Result<Option<Server>, Blocked> {
        if !is_public_entry(entry) {
            return Err(Blocked);
        }
        let (host, port) = split_entry(entry);
        let is_name = host.parse::<std::net::Ipv4Addr>().is_err();
        let (host, port) = match port {
            Some(port) => (host.to_string(), port.parse().unwrap_or(0)),
            // Only a Java hostname can have an SRV record, which says where the server really is
            None if is_name && edition == Edition::Java => {
                let lifetime = Duration::from_secs_f64(self.settings.direct_timeout);
                let Some(found) = self.dns.minecraft_srv(host, lifetime).await else { return Ok(None) };
                found
            }
            None => (host.to_string(), edition.default_port()),
        };
        // Connect to the checked address: pinging by name would resolve it a second time, outside Quad9 and unchecked
        let Some(ip) = self.dns.public_address(&host).await? else { return Ok(None) };
        if port == 0 {
            return Ok(None);
        }
        let status = self.ping_server(ip, port, edition).await;
        Ok(status.map(|status| Server::from_ping(entry, ip.to_string(), edition, status)))
    }

    /// Whether a direct ping to any of the probe servers gets an answer.
    pub async fn probe(&self, edition: Edition) -> bool {
        let java = edition == Edition::Java;
        let servers = if java { &self.services.java_probes } else { &self.services.bedrock_probes };
        let answers = servers.iter().map(|server| self.check_direct(server, edition));
        futures::future::join_all(answers).await.iter().any(|answer| matches!(answer, Ok(Some(_))))
    }

    /// Whether the bot uses the VPN and the last check found pings through it failing.
    pub fn vpn_down(&self) -> bool {
        let direct = *self.direct.lock();
        self.settings.vpn() && direct.probed.is_some() && !(direct.java || direct.bedrock)
    }

    /// With the VPN: probes both editions through the pinger, and logs and shows it when the VPN goes down or comes
    /// back. The first check always logs.
    pub async fn check_vpn(&self) {
        let first = self.direct.lock().probed.is_none(); // Its own statement: vpn_down takes the lock too
        let was_down = self.vpn_down();
        let (java, bedrock) = tokio::join!(self.probe(Edition::Java), self.probe(Edition::Bedrock));
        *self.direct.lock() = DirectPings { java, bedrock, probed: Some(Instant::now()) };
        let down = self.vpn_down();
        if first || down != was_down {
            if down {
                warn!(
                    "Pings through the VPN fail (VPN down or still connecting): scans check every server through the \
                     mcstatus.io API only until it's back. Checking again every {} s.",
                    VPN_CHECK_DOWN.as_secs()
                );
            } else {
                info!("Pings through the VPN work: scans ping servers through it, with API fallback.");
            }
        }
        if !first && down != was_down {
            self.update_presence();
        }
    }

    /// Whether a scan starting now can ping servers directly. With the VPN, a failed check is tried again right away
    /// (unless it just ran), in case the VPN has come back since.
    pub async fn direct_pings_work(&self, edition: Edition) -> bool {
        let probed = self.direct.lock().probed;
        if self.vpn_down() && probed.is_some_and(|at| at.elapsed() > Duration::from_secs(10)) {
            self.check_vpn().await;
        }
        let direct = *self.direct.lock();
        if edition == Edition::Java { direct.java } else { direct.bedrock }
    }

    // --- Shared bits ---

    /// An `asn:` or `country:` target's networks, from RIPEstat, or from its answer of the last few minutes. `resource`
    /// is the target's checked name.
    pub async fn target_networks(&self, target: &Target, resource: &str) -> Result<Arc<Vec<(u32, u32)>>, String> {
        let key = (target.kind, resource.to_string());
        {
            let mut cache = self.targets.lock();
            cache.retain(|_, (fetched, _)| fetched.elapsed() <= TARGET_CACHE);
            if let Some((_, networks)) = cache.get(&key) {
                return Ok(networks.clone());
            }
        }
        let networks =
            crate::targets::ripestat_networks(&self.http, &self.services.ripestat, target.kind, resource).await?;
        let networks = Arc::new(networks);
        let mut cache = self.targets.lock();
        if cache.len() >= 100 {
            cache.shift_remove_index(0);
        }
        cache.insert(key, (Instant::now(), networks.clone()));
        Ok(networks)
    }

    /// Shows how many scans are running and queued, and whether the VPN is down.
    pub fn update_presence(&self) {
        let vpn = if self.vpn_down() { " · VPN down" } else { "" };
        let registry = self.registry.lock();
        let text = match (registry.running(), registry.queue.len()) {
            _ if registry.shutting_down => "Restarting · back in a minute".to_string(),
            (0, _) => format!("Idle | Waiting for IPs{vpn}"),
            (running, 0) => format!("Scanning · {running} running{vpn}"),
            (running, waiting) => format!("Scanning · {running} running, {waiting} queued{vpn}"),
        };
        self.gateway.set_status(&text);
    }

    /// The store, if this job is saved in it.
    fn saving(&self, job: &Job) -> Option<&JobStore> {
        self.store.as_ref().filter(|_| job.persistent)
    }

    fn save(&self, job: &mut Job, status: JobStatus) {
        job.status = status;
        if let Some(store) = self.saving(job) {
            store.save(job);
        }
    }

    /// Saves a new scan before it's queued, so a restart while it waits doesn't lose it either. A big target saves its
    /// spans (in the job), not every address.
    pub fn save_new(&self, job: &mut Job, ips: &[String]) {
        if let Some(store) = &self.store {
            job.persistent = (job.source.spans.is_some() || store.write_list(job, ips)) && store.save(job);
        }
    }

    /// Registers the user's scan (one each) and runs it; /scan and /rescan both start scans this way.
    pub async fn start_scan<F: Future<Output = ()>>(self: &Arc<Self>, ctx: &Ctx, run: impl FnOnce(Arc<Scan>) -> F) {
        let refused = {
            let mut registry = self.registry.lock();
            if registry.shutting_down {
                Err("⏳ **The bot is restarting.** Try again in a minute.")
            } else if registry.scans.contains_key(&ctx.author) {
                Err("⏳ **You already have a scan running or queued.** Use `/stop` to stop it first.")
            } else {
                let scan = Scan::new(ctx.author, &ctx.author_name, ctx.guild);
                registry.scans.insert(ctx.author, scan.clone());
                Ok(scan)
            }
        };
        match refused {
            Err(reply) => ctx.send(reply).await,
            Ok(scan) => {
                let slot = Slot(self.clone(), scan);
                run(slot.1.clone()).await;
            }
        }
    }

    /// Why api:off can't run: it only checks servers with direct pings, and those don't work right now.
    pub fn no_direct_reply(&self, campaign: bool) -> String {
        let vpn = self.settings.vpn();
        if campaign {
            // The user didn't ask for api:off: it's a campaign's default
            let why = if vpn {
                "the VPN is down, so direct pings aren't working right now"
            } else {
                "direct pings don't work from this network"
            };
            return format!(
                "❌ A campaign checks servers only with direct pings unless you add `api:on`, and {why}. With `api:on` \
                 it checks every server through mcstatus.io instead, 5 a second."
            );
        }
        if vpn {
            "❌ `api:off` would check nothing: the VPN is down, so direct pings aren't working right now. Try again in a \
             minute, or scan with the API on (slower)."
        } else {
            "❌ `api:off` would check nothing: direct pings don't work from this network. Scan with the API on instead \
             (5 servers per second)."
        }
        .to_string()
    }

    // --- Running a scan ---

    /// Pings every server directly: `direct_concurrency` at once, and at most `direct_concurrency_total` across all
    /// scans. `ips` may be the rest of a list whose first `offset` entries were checked before a restart.
    pub async fn run_direct(&self, live: &Mutex<Live>, ips: &[String], offset: usize, stop: &CancellationToken) {
        let edition = {
            let mut live = live.lock();
            live.begin("Pinging servers", offset, ips.len());
            live.job.edition
        };
        let check = |(index, ip): (usize, &String)| {
            let ip = ip.clone();
            async move {
                if stop.is_cancelled() {
                    return; // Not checked, so the cursor stops here
                }
                let _slot = self.ping_slots.acquire().await;
                if stop.is_cancelled() {
                    return;
                }
                let result = self.check_direct(&ip, edition).await;
                let live = &mut *live.lock();
                match result {
                    // Not pinged, and not passed on to the API either. (A resumed scan may check it again.)
                    Err(Blocked) if !live.job.blocked.contains(&ip) => live.job.blocked.push(ip),
                    Ok(Some(server)) => {
                        live.job.results.insert(ip, server);
                    }
                    _ => {}
                }
                live.checked(index);
            }
        };
        stream::iter(ips.iter().enumerate()).for_each_concurrent(self.settings.direct_concurrency, check).await;
    }

    /// Checks servers through the APIs, starting one request every `api_delay` seconds. Scans running at the same time
    /// take turns, so together they stay within the limit. A stop cancels the checks in flight: one can take half a
    /// minute (timeouts and retries), and a stop for a restart has to post its results within SHUTDOWN_GRACE.
    pub async fn run_api(
        &self,
        live: &Mutex<Live>,
        phase: &str,
        ips: &[String],
        offset: usize,
        stop: &CancellationToken,
    ) {
        let edition = {
            let mut live = live.lock();
            live.begin(phase, offset, ips.len());
            live.job.edition
        };
        let in_turn = stream::iter(ips.iter().enumerate()).then(async |item| {
            self.api.pacer.wait().await;
            item
        });
        let checks = in_turn.for_each_concurrent(None, async |(index, ip)| {
            let result = self.api.check(ip, edition).await;
            let mut live = live.lock();
            match result {
                Check::Online(server) => {
                    live.job.results.insert(ip.clone(), *server);
                }
                Check::Unchecked => live.job.unchecked += 1,
                Check::Offline => {}
            }
            live.checked(index);
        });
        tokio::select! {
            () = checks => {}
            () = stop.cancelled() => {}
        }
    }

    /// A campaign with api:off checks nothing while direct pings don't work (the VPN is down): it waits, checking again
    /// every VPN_CHECK_DOWN, instead of giving up hours of work. True once they work, false if stopped first.
    async fn wait_for_direct_pings(&self, live: &Mutex<Live>, edition: Edition, stop: &CancellationToken) -> bool {
        while !self.direct_pings_work(edition).await {
            live.lock().phase = if self.settings.vpn() {
                "Waiting for direct pings (the VPN is down)"
            } else {
                "Waiting for direct pings to work again"
            }
            .to_string();
            if timeout(VPN_CHECK_DOWN, stop.cancelled()).await.is_ok() {
                return false;
            }
        }
        true
    }

    /// Edits the progress message every few seconds while a scan runs.
    async fn report_progress(&self, ctx: &Ctx, message: Option<Posted>, live: &Mutex<Live>) {
        let mut last = String::new();
        loop {
            sleep(Duration::from_secs(self.settings.progress_interval)).await;
            let text = live.lock().progress_text();
            if let Some(message) = message
                && text != last
            {
                ctx.edit(message, &text).await;
                last = text;
            }
        }
    }

    /// Saves a running scan's progress every `checkpoint_interval` seconds, when it has changed.
    async fn checkpoints(&self, live: &Mutex<Live>) {
        let mut last = None;
        loop {
            sleep(Duration::from_secs(self.settings.checkpoint_interval)).await;
            let mut live = live.lock();
            let job = &live.job;
            let state = Some((job.cursor, job.results.len(), job.blocked.len(), job.unchecked));
            if state != last {
                live.sync();
                self.save(&mut live.job, JobStatus::Running);
                last = state;
            }
        }
    }

    fn enter(&self, live: &Mutex<Live>, phase: Phase, part: usize) {
        let mut live = live.lock();
        live.job.cursor = Cursor { part, phase, index: 0 };
        live.sync();
        self.save(&mut live.job, JobStatus::Running);
    }

    /// Everything between a scan's start and its results. Returns whether the VPN was down at any point.
    async fn check_servers(
        &self,
        live: &Mutex<Live>,
        ips: &[String],
        mut direct_ok: bool,
        stop: &CancellationToken,
    ) -> bool {
        let (edition, api_retry, parts) = {
            let job = &live.lock().job;
            (job.edition, job.api_retry, job.parts)
        };
        let mut vpn_was_down = false;
        // A campaign runs part by part; any other scan is one part. Each part: direct pings, then the API.
        let mut first_part = true;
        loop {
            let (Cursor { part, phase, index }, part_ips) = {
                let job = &live.lock().job;
                if stop.is_cancelled() || !matches!(job.cursor.phase, Phase::Direct | Phase::Api) {
                    break;
                }
                (job.cursor, job.part_entries(job.cursor.part, ips))
            };
            if parts > 1 {
                if !first_part {
                    direct_ok = self.direct_pings_work(edition).await;
                }
                if !api_retry && !direct_ok {
                    // api:off checks nothing without direct pings: wait for them (the VPN reconnecting)
                    direct_ok = self.wait_for_direct_pings(live, edition, stop).await;
                    if !direct_ok {
                        break; // Stopped while waiting
                    }
                }
            }
            first_part = false;
            let no_vpn = self.settings.vpn() && !direct_ok;
            vpn_was_down |= no_vpn;

            // 1. Direct pings, many at once
            let mut start = index;
            if phase == Phase::Direct {
                if direct_ok {
                    live.lock().start_timing(Phase::Direct);
                    self.run_direct(live, part_ips.get(start..).unwrap_or_default(), start, stop).await;
                    live.lock().stop_timing();
                }
                if stop.is_cancelled() {
                    break;
                }
                self.enter(live, Phase::Api, part);
                start = 0;
            }

            // 2. The APIs for everything that didn't answer
            let retry = if api_retry { live.lock().job.retry_list(&part_ips) } else { vec![] };
            if !retry.is_empty() {
                let pinged = live.lock().job.timings.direct.is_some();
                let phase = if pinged { "Retrying unreachable servers via API" } else { "Checking servers via API" };
                let vpn = if no_vpn { " (VPN down)" } else { "" };
                live.lock().start_timing(Phase::Api);
                let rest = retry.get(start..).unwrap_or_default();
                self.run_api(live, &format!("{phase}{vpn}"), rest, start, stop).await;
                live.lock().stop_timing();
            }
            if stop.is_cancelled() {
                break;
            }
            if part + 1 < parts {
                self.enter(live, Phase::Direct, part + 1);
                let job = &live.lock().job;
                info!(
                    "Campaign by {}: part {} of {parts} done, {} found so far",
                    job.owner_id,
                    part + 1,
                    job.results.len()
                );
            } else {
                self.enter(live, Phase::Geo, part);
            }
        }

        // 3. Countries and networks. Done again in full after a restart: they aren't saved until the scan ends.
        let mut addresses: Vec<String> =
            live.lock().job.results.values().filter_map(|r| r.address.clone()).filter(|a| !a.is_empty()).collect();
        addresses.sort();
        addresses.dedup();
        let (mut locations, mut networks, unknown) = self.geo.lookup(&addresses);
        if !unknown.is_empty() && !stop.is_cancelled() {
            {
                let mut live = live.lock();
                live.phase = "Resolving locations".to_string();
                (live.done, live.total) = (addresses.len() - unknown.len(), addresses.len());
            }
            self.geo.ask_ip_api(&unknown, &mut locations, &mut networks, stop).await;
        }
        {
            let job = &mut live.lock().job;
            (job.locations, job.networks) = (locations, networks);
        }
        if !stop.is_cancelled() {
            self.enter(live, Phase::Send, parts - 1); // A crash while posting posts again after the restart
        }
        vpn_was_down
    }

    /// Runs a scan: waits for a slot, pings the servers, asks the API about the rest, looks up countries and posts the
    /// results. A resumed job (after a restart) carries on from where it had got to. `place` is its place in the queue
    /// if it already has one (`register_resumable`), None to claim a slot here.
    pub async fn run_job(&self, ctx: &Ctx, scan: &Arc<Scan>, mut job: Job, ips: &[String], place: Option<usize>) {
        let owner = job.owner_mention.clone();
        let resumed = place.is_some();
        job.parts = job.parts.max(1);

        // --- Wait for a free slot --- (unless /stop came while the file was being read)
        let place = place.unwrap_or_else(|| self.registry.lock().claim_slot(scan));
        let queued = if place > 0 { "queued " } else { "" };
        // Replies to the command, or posts in the channel when that reply may no longer work: a slash command's reply
        // stops working after 15 minutes, which the queue may have taken, and a resumed scan has no command
        let late = resumed || place > 0;
        if place > 0 {
            let status = if job.has_progress() { job.status } else { JobStatus::Queued };
            self.save(&mut job, status);
            let campaigns = {
                let registry = self.registry.lock();
                (scan.campaign() && registry.campaigns_full()).then(|| registry.campaigns_running_text())
            };
            let text = if resumed {
                format!(
                    "🕒 {owner}, your scan is back in the queue (#{place}) after the restart. It carries on when a slot \
                     frees up; `/stop` cancels it."
                )
            } else if let Some(campaigns) = campaigns {
                format!(
                    "🕒 **Queued** (#{place}). {campaigns}, so your campaign of {} IPs starts automatically when one \
                     ends; normal scans keep their slots meanwhile. `/stop` cancels it.",
                    job.total
                )
            } else {
                format!(
                    "🕒 **Queued** (#{place}). All {} scan slots are busy; your scan of {} IPs starts automatically when \
                     one frees up. `/stop` cancels it.",
                    self.settings.max_scans, job.total
                )
            };
            ctx.tell(text, resumed).await;
            self.update_presence();
            scan.turn.cancelled().await;
        }
        let stopped = scan.stop.is_cancelled();
        let (stopped_by, stop_reason) = *scan.stopped.lock();
        let restarting = stopped && stop_reason == Some(StopReason::Restart);
        if restarting && self.saving(&job).is_some() {
            // The bot is restarting before this scan got its turn: it starts (or carries on) once the bot is back
            if job.has_progress() {
                self.save(&mut job, JobStatus::Interrupted);
            } else {
                self.save(&mut job, JobStatus::Queued);
                let text = format!(
                    "⏸️ {owner}, the bot is restarting, so your {queued}scan starts once it's back (usually within a \
                     minute)."
                );
                ctx.tell(text, late).await;
            }
            return;
        }
        if stopped && !job.has_progress() {
            // Stopped before it started. The owner's own /stop already said so; a moderator's reply may be in another
            // channel, so tell the owner here.
            if restarting {
                let text = format!(
                    "🛑 {owner}, your {queued}scan was cancelled because the bot is restarting. Start it again in a \
                     minute."
                );
                ctx.tell(text, late).await;
            } else if place == 0 {
                ctx.tell("🛑 **Scan cancelled.**", late).await;
            } else if let Some(moderator) = stopped_by.filter(|id| *id != job.owner_id) {
                ctx.post(format!("🛑 {owner}, your queued scan was cancelled by <@{moderator}>.").into()).await;
            }
            self.forget(&job);
            return;
        }

        // Direct pings, unless the startup probe failed. With the VPN, pings only ever go through it: while it's down,
        // every server is checked through the API instead.
        let campaign = job.parts > 1;
        let direct_ok = self.direct_pings_work(job.edition).await;
        let mut refused = false;
        if !job.api_retry && !direct_ok && !stopped && !campaign {
            // They stopped working while this scan was queued (or the bot was down). A campaign waits instead.
            ctx.tell(self.no_direct_reply(false), late).await;
            if !job.has_progress() {
                self.forget(&job);
                return;
            }
            refused = true; // Post what it found before the restart
        }
        if !refused && !stopped {
            ctx.tell(self.start_text(&job, ips, resumed, direct_ok), late).await;
        }
        self.update_presence();
        if resumed && let Some(old) = job.progress_message_id {
            ctx.edit_in_channel(old, "⏩ The bot restarted; this scan's progress continues below.").await;
        }

        let live = Mutex::new(Live::new(job));
        let text = live.lock().progress_text();
        let progress = ctx.post(text.into()).await;
        {
            let job = &mut live.lock().job;
            job.progress_message_id = progress.map(|message| message.id.get());
            self.save(job, JobStatus::Running);
        }
        let mut vpn_was_down = self.settings.vpn() && !direct_ok;
        if !refused {
            let checks = AssertUnwindSafe(self.check_servers(&live, ips, direct_ok, &scan.stop)).catch_unwind();
            let outcome = tokio::select! {
                outcome = checks => outcome,
                () = self.report_progress(ctx, progress, &live) => unreachable!("it runs until the scan ends"),
                () = self.checkpoints(&live) => unreachable!("it runs until the scan ends"),
            };
            match outcome {
                Ok(down) => vpn_was_down |= down,
                Err(_) => {
                    let mut live = live.lock();
                    live.job.error = true;
                    error!(
                        "Scan by {} failed while {} ({}/{}); posting the {} server(s) found so far",
                        ctx.author_name,
                        live.phase.to_lowercase(),
                        live.done,
                        live.total,
                        live.job.results.len()
                    );
                }
            }
        }
        live.lock().sync();
        self.finish(ctx, scan, live.into_inner(), progress, refused, vpn_was_down).await;
    }

    /// A scan's start message.
    fn start_text(&self, job: &Job, ips: &[String], resumed: bool, direct_ok: bool) -> String {
        let (owner, total, notes) = (&job.owner_mention, job.total, &job.notes);
        let campaign = job.parts > 1;
        let label = if job.edition == Edition::Bedrock { "Bedrock " } else { "" };
        let mut text = if resumed && job.has_progress() {
            let (title, kind) = if campaign { ("Campaign", "campaign") } else { ("Scan", "scan") };
            format!(
                "🔄 **{title} resumed** after a restart: {owner}'s {kind} of {total} {label}IPs{notes}. {}",
                resume_note(job, ips)
            )
        } else if campaign {
            format!(
                "🚀 **Campaign started** by {owner}: {} {label}IPs{notes}, in {} parts of up to {}, one after another...",
                commas(total),
                job.parts,
                commas(job.part_size)
            )
        } else {
            format!("🚀 **Scan started** by {owner} on {total} {label}IPs{notes}...")
        };
        if !job.api_retry {
            text += "\nℹ️ **API retry is off:** a server that doesn't answer a direct ping counts as offline.";
        }
        if self.settings.vpn() && !direct_ok {
            text += if job.api_retry || !campaign {
                "\n⚠️ **The VPN is down:** checking every server through the API only, so this is slower."
            } else {
                "\n⏸️ **The VPN is down:** the campaign waits for it before pinging."
            };
        }
        text
    }

    /// Posts a scan's results and saves how it ended, or pauses it when the bot is restarting.
    async fn finish(
        &self,
        ctx: &Ctx,
        scan: &Scan,
        live: Live,
        progress: Option<Posted>,
        refused: bool,
        vpn_was_down: bool,
    ) {
        let (phase, done, total) = (live.phase.to_lowercase(), live.done, live.total);
        let mut job = live.job;
        let (owner, found) = (job.owner_mention.clone(), job.results.len());
        let (stopped_by, stop_reason) = *scan.stopped.lock();
        let stopped = scan.stop.is_cancelled() || job.error || refused;
        let restart = scan.stop.is_cancelled() && stop_reason == Some(StopReason::Restart);
        let head = if restart && !job.error && self.saving(&job).is_some() {
            // Saved instead of posted: it carries on from here once the bot is back
            self.save(&mut job, JobStatus::Interrupted);
            if let Some(message) = progress {
                let text = format!(
                    "⏸️ **Paused:** the bot is restarting. {owner}'s scan carries on once it's back, usually within a \
                     minute ({phase}: {done}/{total}, {found} found so far)."
                );
                ctx.edit(message, &text).await;
            }
            return;
        } else if job.error {
            "⚠️ **Error:** the scan stopped early."
        } else if restart {
            "🛑 **Stopped:** the bot is restarting."
        } else if stopped {
            "🛑 **Stopped.**"
        } else {
            "✅ **Done.**"
        };
        if let Some(message) = progress {
            ctx.edit(message, &format!("{head} {owner} found {found} online servers.")).await;
        }

        // With api:off, the servers that didn't answer a direct ping are offline as far as this scan knows: every one
        // that wasn't found or skipped. (A stopped scan doesn't know how many never got pinged, so it says nothing.)
        let direct = job.results.values().filter(|r| r.source.as_deref() == Some("direct")).count();
        let not_retried =
            if job.api_retry || stopped { 0 } else { job.total.saturating_sub(job.blocked.len() + direct) };
        job.stopped_by = stopped_by;
        if stopped {
            job.finished_at = Some(jobs::now());
            self.save(&mut job, JobStatus::Stopped); // Before posting: a crash now doesn't make it carry on
        }
        let ending = Ending { stopped, restart, vpn_was_down, not_retried };
        for message in report::results_messages(&job, &ending, ctx.upload_limit) {
            ctx.post(message).await;
        }
        if !stopped {
            job.finished_at = Some(jobs::now());
            self.save(&mut job, JobStatus::Done);
        }
        if let Some(store) = self.saving(&job) {
            store.remove_list(&job);
            store.prune(job.owner_id, self.settings.keep_finished);
        }
    }

    /// A scan that never started: nothing worth keeping.
    fn forget(&self, job: &Job) {
        if let Some(store) = self.saving(job) {
            store.delete(job);
        }
    }

    // --- Resuming after a restart ---

    /// Puts the scans saved before a restart back, oldest first: each gets a slot or a place in the queue, in the order
    /// they were started. Returns them with their places.
    pub fn register_resumable(&self) -> Vec<(Arc<Scan>, Job, usize)> {
        let mut pending = Vec::new();
        for mut job in self.store.iter().flat_map(JobStore::unfinished) {
            job.persistent = true;
            let mut registry = self.registry.lock();
            if registry.scans.contains_key(&job.owner_id) {
                drop(registry);
                self.abandon(job, "its owner has an older scan to resume");
                continue;
            }
            let scan = Scan::new(job.owner_id, "", job.guild_id);
            scan.set_job(&job);
            registry.scans.insert(job.owner_id, scan.clone());
            let place = registry.claim_slot(&scan);
            pending.push((scan, job, place));
        }
        pending
    }

    fn abandon(&self, mut job: Job, why: &str) {
        warn!("Can't resume scan {} by user {}: {why}", job.id, job.owner_id);
        job.finished_at = Some(jobs::now());
        self.save(&mut job, JobStatus::Abandoned);
        if let Some(store) = self.saving(&job) {
            store.remove_list(&job);
        }
    }

    /// Resumes one saved scan. Like the /scan command, it always frees its slot, whatever happens.
    pub async fn run_resumed(self: Arc<Self>, scan: Arc<Scan>, mut job: Job, place: usize) {
        let slot = Slot(self.clone(), scan);
        // A big target has no list: its parts come from the spans saved in the job
        let ips = match (&job.source.spans, &self.store) {
            (None, Some(store)) => store.read_list(&job).unwrap_or_default(),
            _ => vec![],
        };
        if ips.is_empty() && job.source.spans.is_none() {
            return self.abandon(job, "its list of addresses is gone");
        }
        match self.gateway.resume_context(&job).await {
            Ok(ctx) => {
                job.resumed += 1;
                self.run_job(&ctx, &slot.1, job, &ips, Some(place)).await;
            }
            Err(why) => self.abandon(job, &why),
        }
    }

    /// Stops the bot cleanly on SIGTERM (Docker, Watchtower, systemd) or Ctrl+C. New scans are refused, and queued and
    /// running ones are saved, so they carry on after the restart (or, when they can't be saved, each posts what it
    /// found so far). Returns when they're all done, or after SHUTDOWN_GRACE.
    pub async fn shutdown(&self, reason: &str) {
        let pending: Vec<Arc<Scan>> = {
            let mut registry = self.registry.lock();
            registry.shutting_down = true;
            let pending: Vec<_> = registry.scans.values().cloned().collect();
            warn!(
                "{reason}: shutting down. {} {} running and {} queued scan(s) first",
                if self.store.is_some() { "Saving" } else { "Stopping" },
                registry.running(),
                registry.queue.len()
            );
            for scan in &pending {
                // One its owner or a moderator already stopped keeps that reason
                if !scan.stop.is_cancelled() {
                    registry.request_stop(scan, None, StopReason::Restart);
                }
            }
            pending
        };
        self.update_presence();
        let all_done = futures::future::join_all(pending.iter().map(|scan| scan.done.cancelled()));
        if timeout(SHUTDOWN_GRACE, all_done).await.is_err() {
            let late: Vec<String> =
                pending.iter().filter(|s| !s.done.is_cancelled()).map(|s| s.owner.to_string()).collect();
            warn!(
                "Scans of user(s) {} didn't finish posting within {} s; closing anyway",
                late.join(", "),
                SHUTDOWN_GRACE.as_secs()
            );
        }
    }

    /// Logs the direct ping settings at startup, and warns about the ones likely to cause trouble.
    pub fn check_settings(settings: &Settings) {
        let s = settings;
        info!(
            "Direct pings: up to {} per scan ({} for all scans together), {} s timeout",
            s.direct_concurrency,
            s.direct_concurrency_total,
            show_number(s.direct_timeout)
        );
        info!(
            "API checks: mcstatus.io every {} s (query {}, {} s server timeout); Java servers it can't check go to mcsrvstat.us, every {} s",
            show_number(s.api_delay),
            if s.api_query { "on" } else { "off" },
            crate::api::SERVER_TIMEOUT,
            show_number(s.mcsrvstat_delay)
        );
        if s.api_delay < 0.2 {
            warn!(
                "API_DELAY is {}: below 0.2, mcstatus.io rate-limits the bot, which makes scans slower, not faster",
                show_number(s.api_delay)
            );
        }
        if s.max_scans > 1 && s.max_scans <= s.max_campaigns {
            warn!(
                "MAX_CONCURRENT_CAMPAIGNS is {}: campaigns can take all {} scan slots for hours, and normal scans then \
                 wait in the queue",
                s.max_campaigns, s.max_scans
            );
        }
        // Each ping in flight holds a socket, and with the VPN a connection to the pinger as well
        let wanted = 2 * s.direct_concurrency_total.min(s.max_scans * s.direct_concurrency) as u64 + 1024;
        if let Some(limit) = ping::raise_file_limit(wanted).filter(|limit| *limit < wanted) {
            warn!(
                "Only {limit} files can be open at once, and these settings need about {wanted}: pings will fail and \
                 count as offline. Raise the limit (ulimits in docker-compose.yml, LimitNOFILE in systemd) or lower \
                 DIRECT_CONCURRENCY"
            );
        }
    }
}

/// How far a resumed scan had got, for its start message.
fn resume_note(job: &Job, ips: &[String]) -> String {
    let found = job.results.len();
    let Cursor { part, phase, index } = job.cursor;
    if !matches!(phase, Phase::Direct | Phase::Api) {
        return format!("Every server was checked before the restart; {found} found.");
    }
    let ips = job.part_entries(part, ips);
    let place = if job.parts > 1 { format!("In part {} of {}: ", part + 1, job.parts) } else { String::new() };
    let index = commas(index);
    if phase == Phase::Direct {
        return format!(
            "{place}{index} of {} were pinged before the restart, {found} found so far.",
            commas(ips.len())
        );
    }
    format!(
        "{place}direct pings were done before the restart, and {index} of {} API checks; {found} found so far.",
        commas(job.retry_list(&ips).len())
    )
}
