use super::TempDir;
use crate::api::Server;
use crate::jobs::*;
use crate::targets::Edition;

/// What the Python bot saved for a running scan (written by its jobs.py), so an update carries it on.
const PYTHON_JOB: &str = include_str!("python_job.json");

fn job(owner: u64, status: JobStatus, finished: &str) -> Job {
    let mut job = Job::new(owner, Edition::Java, true, Source::default(), 1);
    (job.status, job.persistent) = (status, true);
    job.finished_at = Some(finished.to_string()).filter(|f| !f.is_empty());
    job
}

fn store(folder: &TempDir) -> JobStore {
    JobStore::open(&folder.0).unwrap()
}

#[test]
fn a_saved_job_reads_back_the_same() {
    let folder = TempDir::new();
    let store = store(&folder);
    let mut job = job(5, JobStatus::Running, "");
    job.cursor = Cursor { part: 1, phase: Phase::Api, index: 7 };
    job.timings.direct = Some((10, 1.5));
    job.results.insert("b.example".into(), Server { ip: "b.example".into(), players: 3, ..Default::default() });
    job.results.insert("a.example".into(), Server { latency: Some(1.5), ..Default::default() });
    job.networks.insert("1.2.3.4".into(), (8400, "Telekom".into()));
    job.source.spans = Some(vec![[1, 2], [5, 9]]);
    assert!(store.save(&mut job));
    job.persistent = false; // Not saved: it's about this run
    let read = store.all(None);
    assert_eq!(read, [job]);
    let order: Vec<&String> = read[0].results.keys().collect(); // Comparing two maps doesn't look at it
    assert_eq!(order, ["b.example", "a.example"]);
}

#[test]
fn a_scan_saved_by_the_python_bot_is_understood() {
    let folder = TempDir::new();
    let store = store(&folder);
    std::fs::write(folder.0.join("jobs/20261001T031500Z-42-ab12.json"), PYTHON_JOB).unwrap();
    let job = store.unfinished().remove(0);
    assert_eq!((job.owner_id, job.edition, job.status), (42, Edition::Java, JobStatus::Interrupted));
    assert_eq!(job.cursor, Cursor { part: 0, phase: Phase::Api, index: 3 });
    assert_eq!((job.source.kind, &job.source.description[..]), (SourceKind::File, "ips.txt"));
    assert_eq!((job.channel_id, job.guild_id, job.progress_message_id), (Some(100), Some(10), Some(777)));
    assert_eq!((job.timings.direct, job.timings.api), (Some((5, 2.5)), None));
    let server = &job.results["1.2.3.4"];
    assert_eq!((server.players, server.latency, server.source.as_deref()), (3, Some(45.7), Some("direct")));
    assert_eq!(server.mod_count, None);
    assert_eq!(job.networks["1.2.3.4"], (8400, "Telekom Srbija".to_string()));
    assert_eq!(job.locations.len(), 1); // The one that was null is left out
}

#[test]
fn the_id_sorts_by_time_and_names_the_owner() {
    let id = job(123, JobStatus::Queued, "").id;
    let parts: Vec<&str> = id.split('-').collect();
    assert_eq!((parts[0].len(), parts[1], parts[2].len()), (16, "123", 4), "{id}");
}

#[test]
fn files_that_cant_be_read_are_set_aside_and_newer_ones_left_alone() {
    let folder = TempDir::new();
    let (store, jobs) = (store(&folder), folder.0.join("jobs"));
    std::fs::write(jobs.join("a-1-x.json"), "{not json").unwrap();
    std::fs::write(jobs.join("b-1-x.json"), r#"{"version": 2, "id": "b"}"#).unwrap();
    let mut future = serde_json::to_value(job(1, JobStatus::Queued, "")).unwrap();
    future["something_new"] = true.into();
    std::fs::write(jobs.join("c-1-x.json"), future.to_string()).unwrap();
    assert_eq!(store.all(None).len(), 1);
    assert!(jobs.join("a-1-x.json.broken").exists() && jobs.join("b-1-x.json").exists());
}

#[test]
fn the_list_is_read_back_and_deleted_with_the_job() {
    let folder = TempDir::new();
    let (store, mut job) = (store(&folder), job(1, JobStatus::Queued, ""));
    let list = vec!["1.2.3.4".to_string(), "play.example.com:25566".to_string()];
    assert!(store.write_list(&job, &list) && store.save(&mut job));
    assert_eq!(store.read_list(&job), Some(list));
    store.delete(&job);
    assert_eq!(store.read_list(&job), None);
    assert_eq!(std::fs::read_dir(folder.0.join("jobs")).unwrap().count(), 0);
}

#[test]
fn pruning_keeps_each_users_newest_ended_jobs_and_every_unfinished_one() {
    let folder = TempDir::new();
    let store = store(&folder);
    for day in 1..=4 {
        store.save(&mut job(1, JobStatus::Done, &format!("2026-10-0{day}T00:00:00Z")));
    }
    store.save(&mut job(1, JobStatus::Abandoned, "2026-09-01T00:00:00Z"));
    store.save(&mut job(1, JobStatus::Interrupted, ""));
    store.save(&mut job(11, JobStatus::Stopped, "2026-01-01T00:00:00Z")); // Another user's
    let finished = |owner| -> Vec<String> {
        store.finished_for(owner).iter().map(|job| job.finished_at.clone().unwrap()[..10].to_string()).collect()
    };
    assert_eq!(finished(1), ["2026-10-04", "2026-10-03", "2026-10-02", "2026-10-01"]);
    std::fs::write(folder.0.join("jobs/half.json.tmp"), "").unwrap();
    store.prune_all(2);
    assert_eq!((finished(1), finished(11).len()), (vec!["2026-10-04".to_string(), "2026-10-03".to_string()], 1));
    assert_eq!((store.all(None).len(), store.unfinished().len()), (4, 1));
    assert!(!folder.0.join("jobs/half.json.tmp").exists());
}

#[test]
fn an_unusable_folder_means_no_store() {
    let folder = TempDir::new();
    let file = folder.0.join("file");
    std::fs::write(&file, "").unwrap();
    assert!(JobStore::open(&file).is_none());
    // A folder that disappears later doesn't end the scan
    let store = store(&folder);
    std::fs::remove_dir_all(folder.0.join("jobs")).unwrap();
    assert!(!store.save(&mut job(1, JobStatus::Running, "")));
    assert_eq!(store.all(None), []);
}

#[test]
fn the_api_list_comes_out_the_same_after_a_restart() {
    let ips: Vec<String> = ["a.example", "b.example", "c.example", "d.example"].map(String::from).to_vec();
    let mut job = job(1, JobStatus::Running, "");
    let found = |source: &str| Server { source: Some(source.into()), ..Default::default() };
    job.results.insert("a.example".into(), found("direct"));
    job.results.insert("c.example".into(), found("mcstatus.io")); // Found in the API phase, so it's in its list
    job.blocked.push("d.example".into());
    assert_eq!(job.retry_list(&ips), ["b.example", "c.example"]);
}
