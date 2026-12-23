//! Scans as jobs on disk, so that a restart (an update, a crash, a reboot) resumes them instead of losing them.
//!
//! Each job is two files in <state folder>/jobs/: <id>.json, rewritten whole (atomically) whenever the scan saves its
//! progress, and <id>.list.txt, the addresses to scan, written once and deleted when the scan ends. The format is the
//! one the bot had when it was written in Python, so an update picks up the scans of the old version.
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};

use chrono::{DateTime, Utc};
use indexmap::IndexMap;
use serde::{Deserialize, Serialize};
use tracing::warn;

use crate::api::Server;
use crate::geo::{Locations, Networks};
use crate::targets::{Edition, Spans, span_entries};

const FORMAT_VERSION: u64 = 1;

pub fn now() -> String {
    Utc::now().format("%Y-%m-%dT%H:%M:%SZ").to_string()
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum JobStatus {
    // Resumed after a restart
    Queued,
    Running,
    Interrupted,
    // Kept a while (KEEP_FINISHED_PER_USER), then deleted
    Done,
    Stopped,
    Abandoned,
}

impl JobStatus {
    pub fn ended(self) -> bool {
        matches!(self, Self::Done | Self::Stopped | Self::Abandoned)
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Phase {
    #[default]
    Direct,
    Api,
    Geo,
    Send,
}

/// How far a scan got: the part, the phase and, in the first two phases, how many entries of that phase's list are done
/// (every entry before `index` is, some after it may be too). Direct pings and API checks run part by part; looking up
/// locations and sending happen once, at the end.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Cursor {
    pub part: usize,
    pub phase: Phase,
    pub index: usize,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum SourceKind {
    #[default]
    File,
    Target,
    Rescan,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Source {
    pub kind: SourceKind,
    pub description: String,
    /// A target too big for one scan (a campaign): the address ranges to scan, and the port
    #[serde(skip_serializing_if = "Option::is_none")]
    pub spans: Option<Spans>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub port: Option<u16>,
    /// A rescan: the scan it repeats
    #[serde(skip_serializing_if = "Option::is_none")]
    pub parent: Option<String>,
}

/// Servers checked and seconds taken, per phase
#[derive(Clone, Copy, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Timings {
    pub direct: Option<(i64, f64)>,
    pub api: Option<(i64, f64)>,
}

fn one() -> usize {
    1
}

fn version() -> u64 {
    FORMAT_VERSION
}

/// The Python bot saved null for an address ip-api.com had no country for.
fn without_nulls<'de, D: serde::Deserializer<'de>>(data: D) -> Result<Locations, D::Error> {
    let locations = std::collections::BTreeMap::<String, Option<String>>::deserialize(data)?;
    Ok(locations.into_iter().filter_map(|(ip, code)| Some((ip, code?))).collect())
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Job {
    pub id: String,
    pub owner_id: u64,
    pub owner_mention: String,
    /// Server it was started in (None in DMs)
    pub guild_id: Option<u64>,
    /// Where its messages go
    pub channel_id: Option<u64>,
    pub edition: Edition,
    pub api_retry: bool,
    pub source: Source,
    /// Addresses in the list
    pub total: usize,
    /// The start message's notes: expanded ranges, skipped lines, duplicates
    #[serde(default)]
    pub notes: String,
    pub status: JobStatus,
    #[serde(default)]
    pub progress_message_id: Option<u64>,
    /// A campaign (a list or target bigger than one scan) runs in `parts` of `part_size` addresses, one after another
    #[serde(default = "one")]
    pub parts: usize,
    #[serde(default)]
    pub part_size: usize,
    #[serde(default)]
    pub cursor: Cursor,
    /// Entries skipped: names of private addresses
    #[serde(default)]
    pub blocked: Vec<String>,
    /// Servers no API could check
    #[serde(default)]
    pub unchecked: usize,
    /// List entry -> online server
    #[serde(default)]
    pub results: IndexMap<String, Server>,
    /// Saved when the scan ends
    #[serde(default, deserialize_with = "without_nulls")]
    pub locations: Locations,
    #[serde(default)]
    pub networks: Networks,
    #[serde(default)]
    pub timings: Timings,
    /// Seconds it has run, over all its runs
    #[serde(default)]
    pub elapsed: f64,
    /// Times it was resumed after a restart
    #[serde(default)]
    pub resumed: usize,
    #[serde(default)]
    pub stopped_by: Option<u64>,
    /// It stopped because the bot hit an error
    #[serde(default)]
    pub error: bool,
    #[serde(default)]
    pub created_at: String,
    #[serde(default)]
    pub updated_at: String,
    #[serde(default)]
    pub finished_at: Option<String>,
    #[serde(default = "version")]
    pub version: u64,
    /// Whether it's saved on disk (it isn't when there's no store, or its list couldn't be written)
    #[serde(skip)]
    pub persistent: bool,
}

impl Job {
    /// A new scan's job. Its id sorts by time and names the owner: 20261001T031500Z-123456789-ab12.
    pub fn new(owner_id: u64, edition: Edition, api_retry: bool, source: Source, total: usize) -> Self {
        let created = Utc::now();
        Self {
            id: format!("{}-{owner_id}-{:04x}", created.format("%Y%m%dT%H%M%SZ"), fastrand::u16(..)),
            owner_id,
            owner_mention: format!("<@{owner_id}>"),
            guild_id: None,
            channel_id: None,
            edition,
            api_retry,
            source,
            total,
            notes: String::new(),
            status: JobStatus::Queued,
            progress_message_id: None,
            parts: 1,
            part_size: 0,
            cursor: Cursor::default(),
            blocked: vec![],
            unchecked: 0,
            results: IndexMap::new(),
            locations: Locations::new(),
            networks: Networks::new(),
            timings: Timings::default(),
            elapsed: 0.0,
            resumed: 0,
            stopped_by: None,
            error: false,
            created_at: now(),
            updated_at: now(),
            finished_at: None,
            version: FORMAT_VERSION,
            persistent: false,
        }
    }

    /// Whether it got anywhere before a restart.
    pub fn has_progress(&self) -> bool {
        !self.results.is_empty() || !self.blocked.is_empty() || self.cursor != Cursor::default()
    }

    /// When it ended (or was started, if it hasn't): sorts by time.
    fn ended_at(&self) -> (&str, &str) {
        (self.finished_at.as_deref().unwrap_or(&self.created_at), &self.id)
    }

    /// That time as a Discord timestamp: each reader sees it in their own time zone.
    pub fn discord_time(&self) -> String {
        match self.ended_at().0.parse::<DateTime<Utc>>() {
            Ok(moment) => format!("<t:{}:f>", moment.timestamp()),
            Err(_) => "an earlier time".to_string(),
        }
    }

    /// The addresses of one part (a scan that isn't a campaign has one part: all of `ips`).
    pub fn part_entries(&self, part: usize, ips: &[String]) -> Vec<String> {
        let start = part * self.part_size;
        if let Some(spans) = &self.source.spans {
            span_entries(spans, start, start + self.part_size, self.source.port)
        } else if self.parts <= 1 || self.part_size == 0 {
            ips.to_vec()
        } else {
            ips.iter().skip(start).take(self.part_size).cloned().collect()
        }
    }

    /// What the API phase checks: every entry the direct pings didn't find, except names of private addresses. Worked
    /// out from what's saved instead of saved itself, so it comes out the same after a restart.
    pub fn retry_list(&self, ips: &[String]) -> Vec<String> {
        let blocked: std::collections::HashSet<&String> = self.blocked.iter().collect();
        let direct = |ip| self.results.get(ip).is_some_and(|r| r.source.as_deref() == Some("direct"));
        ips.iter().filter(|ip| !blocked.contains(ip) && !direct(*ip)).cloned().collect()
    }
}

/// The jobs folder. Every method that writes logs a failure instead of returning it: a full disk mustn't end a scan.
pub struct JobStore {
    jobs_dir: PathBuf,
    /// Warn once, not on every save
    save_failed: AtomicBool,
}

/// Read on its own, first: the rest of a newer version's file may not fit `Job`.
fn saved_by_newer(bytes: &[u8]) -> bool {
    #[derive(Deserialize)]
    struct Saved {
        version: serde_json::Value,
    }
    let saved = serde_json::from_slice::<Saved>(bytes);
    saved.is_ok_and(|saved| saved.version.as_u64().is_some_and(|v| v > FORMAT_VERSION))
}

/// Writes the whole file or nothing: a crash halfway leaves the old one.
fn write(path: &Path, text: &str) -> io::Result<()> {
    let new = PathBuf::from(format!("{}.tmp", path.display()));
    fs::write(&new, text)?;
    fs::rename(&new, path)
}

fn remove(path: &Path) {
    match fs::remove_file(path) {
        Err(e) if e.kind() != io::ErrorKind::NotFound => warn!("Couldn't delete {}: {e}", path.display()),
        _ => {}
    }
}

fn how_to_fix() -> String {
    #[cfg(unix)]
    let docker = {
        let (user, group) = (rustix::process::getuid().as_raw(), rustix::process::getgid().as_raw());
        format!(
            "With Docker, run this in the scanbot folder:  sudo mkdir -p state && sudo chown {user}:{group} state  \
             (the installer does it too), then restart the bot. "
        )
    };
    #[cfg(not(unix))]
    let docker = "";
    format!("{docker}Without Docker, set STATE_DIR to a folder the bot can write to.")
}

impl JobStore {
    /// The store in `directory`, or None, after one warning saying how to fix it, if it can't be written.
    pub fn open(directory: &Path) -> Option<Self> {
        let jobs_dir = directory.join("jobs");
        let probe = jobs_dir.join(format!(".write-test-{}", std::process::id()));
        let writable =
            fs::create_dir_all(&jobs_dir).and_then(|()| fs::write(&probe, "ok")).and_then(|()| fs::remove_file(&probe));
        if let Err(e) = writable {
            warn!(
                "Scans can't be saved in {} ({e}), so a restart ends them instead of resuming them. {}",
                directory.display(),
                how_to_fix()
            );
            return None;
        }
        Some(Self { jobs_dir, save_failed: AtomicBool::new(false) })
    }

    fn path(&self, job: &Job, suffix: &str) -> PathBuf {
        self.jobs_dir.join(format!("{}{suffix}", job.id))
    }

    fn list_path(&self, job: &Job) -> PathBuf {
        self.path(job, ".list.txt")
    }

    /// Saves the job. Returns false (after one warning) if it couldn't.
    pub fn save(&self, job: &mut Job) -> bool {
        job.updated_at = now();
        let text = serde_json::to_string(job).expect("a job is always valid JSON");
        let result = write(&self.path(job, ".json"), &text);
        let failed_before = self.save_failed.swap(result.is_err(), Ordering::Relaxed);
        if let Err(e) = &result
            && !failed_before
        {
            warn!("Couldn't save scan {} ({e}); it won't resume after a restart", job.id);
        }
        result.is_ok()
    }

    pub fn write_list(&self, job: &Job, entries: &[String]) -> bool {
        let result = write(&self.list_path(job), &(entries.join("\n") + "\n"));
        if let Err(e) = &result {
            warn!("Couldn't save the list of scan {} ({e}); it won't resume after a restart", job.id);
        }
        result.is_ok()
    }

    /// The job's addresses, or None if the file is gone.
    pub fn read_list(&self, job: &Job) -> Option<Vec<String>> {
        Some(fs::read_to_string(self.list_path(job)).ok()?.lines().map(String::from).collect())
    }

    pub fn remove_list(&self, job: &Job) {
        remove(&self.list_path(job));
    }

    pub fn delete(&self, job: &Job) {
        remove(&self.path(job, ".json"));
        self.remove_list(job);
    }

    fn names(&self) -> Vec<String> {
        match fs::read_dir(&self.jobs_dir) {
            Ok(files) => files.flatten().filter_map(|f| f.file_name().into_string().ok()).collect(),
            Err(e) => {
                warn!("Couldn't read the scans in {}: {e}", self.jobs_dir.display());
                vec![]
            }
        }
    }

    /// Every job, or one user's, oldest first. A file that can't be read is renamed to .broken and skipped. The file
    /// names carry the owner (see `Job::new`), so one user's jobs are found without reading anyone else's.
    pub fn all(&self, owner_id: Option<u64>) -> Vec<Job> {
        let mut found = Vec::new();
        for name in self.names() {
            if !name.ends_with(".json") || owner_id.is_some_and(|id| !name.contains(&format!("-{id}-"))) {
                continue;
            }
            let path = self.jobs_dir.join(&name);
            let read = fs::read(&path).map_err(|e| e.to_string());
            if read.as_ref().is_ok_and(|bytes| saved_by_newer(bytes)) {
                warn!("Skipping {name}: it was saved by a newer version of the bot");
                continue;
            }
            // Straight into a Job: a Value in between would sort its servers by name
            match read.and_then(|bytes| serde_json::from_slice(&bytes).map_err(|e| e.to_string())) {
                Ok(job) => found.push(job),
                Err(e) => {
                    warn!("Couldn't read {name} ({e}); renamed it to {name}.broken and skipped it");
                    let _ = fs::rename(&path, self.jobs_dir.join(format!("{name}.broken")));
                }
            }
        }
        found.sort_by(|a: &Job, b| (&a.created_at, &a.id).cmp(&(&b.created_at, &b.id)));
        found
    }

    /// Jobs to resume after a restart, oldest first.
    pub fn unfinished(&self) -> Vec<Job> {
        self.all(None).into_iter().filter(|job| !job.status.ended()).collect()
    }

    /// A user's done and stopped jobs, newest first.
    pub fn finished_for(&self, owner_id: u64) -> Vec<Job> {
        let mut jobs = self.all(Some(owner_id));
        jobs.retain(|job| job.owner_id == owner_id && matches!(job.status, JobStatus::Done | JobStatus::Stopped));
        jobs.sort_by(|a, b| b.ended_at().cmp(&a.ended_at()));
        jobs
    }

    /// Deletes a user's ended jobs beyond the newest `keep`. Unfinished ones are never deleted.
    pub fn prune(&self, owner_id: u64, keep: usize) {
        self.prune_jobs(self.all(Some(owner_id)), owner_id, keep);
    }

    fn prune_jobs(&self, mut jobs: Vec<Job>, owner_id: u64, keep: usize) {
        jobs.retain(|job| job.owner_id == owner_id && job.status.ended());
        jobs.sort_by(|a, b| b.ended_at().cmp(&a.ended_at()));
        for job in jobs.iter().skip(keep) {
            self.delete(job);
        }
    }

    /// At startup: prunes every user's jobs, and deletes leftovers (half-written files, lists of ended jobs).
    pub fn prune_all(&self, keep: usize) {
        let mut by_owner: IndexMap<u64, Vec<Job>> = IndexMap::new();
        for job in self.all(None) {
            if job.status.ended() {
                self.remove_list(&job);
            }
            by_owner.entry(job.owner_id).or_default().push(job);
        }
        for (owner_id, jobs) in by_owner {
            self.prune_jobs(jobs, owner_id, keep);
        }
        for name in self.names().iter().filter(|name| name.ends_with(".tmp")) {
            remove(&self.jobs_dir.join(name));
        }
    }
}
