use std::net::Ipv4Addr;
use std::sync::Arc;

use serde_json::{Value, json};

use super::TempDir;
use super::fake::*;
use crate::jobs::{Job, JobStatus, Phase};

const ONE: u64 = 1;
const TWO: u64 = 2;

fn jobs(world: &World) -> Vec<Job> {
    world.app.store.as_ref().unwrap().all(None)
}

/// "11.0.0.1" to "11.0.0.count"
fn addresses(count: u32) -> Vec<String> {
    (1..=count).map(|i| Ipv4Addr::from(0x0b00_0000 + i).to_string()).collect()
}

fn text(file: &(String, Vec<u8>)) -> String {
    String::from_utf8(file.1.clone()).unwrap()
}

// --- One scan ---

#[tokio::test]
async fn a_scan_pings_every_server_and_asks_the_api_about_the_rest() {
    let world = World::new().await;
    world.servers(&[("5.5.5.1", 7), ("5.5.5.2", 0)]);
    world.fake.answer("mcstatus/java/5.5.5.3", &[(200, mcstatus("5.5.5.3", 2))]);
    let list = ["# servers", "5.5.5.1", "5.5.5.2:25570", "5.5.5.3", "5.5.5.4", "5.5.5.4", "10.0.0.1", "oops!"];
    world.scan(ONE, &list, &[]);
    let results = world.wait("Scan Complete").await;
    let start = world.find("🚀 **Scan started** by <@1> on 4 IPs").unwrap();
    assert!(start.reply && !results.reply); // Results still arrive after a slash command's 15 minutes
    assert!(
        start
            .text
            .contains("(skipped 1 invalid line(s), skipped 1 private or local address(es), removed 1 duplicate(s))")
    );
    for part in [
        "🟢 2 with players · ⚪ 1 empty · 🔎 4 IPs",
        "🇷🇸 **5.5.5.1** | Players: 7/20 | Ver: 1.21 · 12 ms\n   └ 📝 hi",
        "🇷🇸 **5.5.5.3** | Players: 2/20 | Ver: 1.20\n   └ 📝 from the API",
        "**5.5.5.2:25570** | Players: 0/20",
        "(direct ",
    ] {
        assert!(results.text.contains(part), "{part}\nisn't in\n{}", results.text);
    }
    assert_eq!(world.pings(), ["java 5.5.5.1:25565", "java 5.5.5.2:25570", "java 5.5.5.3:25565", "java 5.5.5.4:25565"]);
    assert_eq!(world.fake.asked("mcstatus"), ["java/5.5.5.3?timeout=3", "java/5.5.5.4?timeout=3"]);
    assert!(world.find("✅ **Done.** <@1> found 3 online servers.").is_some());
    world.until("the bot is idle", |fakes| fakes.activity == "Idle | Waiting for IPs").await;
    let job = jobs(&world).remove(0);
    assert_eq!((job.status, job.results.len(), job.channel_id), (JobStatus::Done, 3, Some(CHANNEL)));
    assert_eq!(world.app.store.as_ref().unwrap().read_list(&job), None);
}

#[tokio::test]
async fn long_results_arrive_as_files() {
    let world = World::new().await;
    let list = addresses(150);
    let list: Vec<&str> = list.iter().map(String::as_str).collect();
    world.servers(&list.iter().map(|ip| (*ip, 1)).collect::<Vec<_>>());
    world.scan(ONE, &list, &[]);
    let results = world.wait("📎 Full results are in the attached files.").await;
    let names: Vec<&str> = results.files.iter().map(|f| &f.0[..]).collect();
    assert_eq!(names, ["scan_results.txt", "scan_results.csv", "scan_results.json"]);
    assert!(text(&results.files[0]).contains("└ 🌐 AS8400 Telekom Srbija"));
    assert_eq!(text(&results.files[1]).lines().count(), 151);
    assert_eq!(serde_json::from_str::<Vec<Value>>(&text(&results.files[2])).unwrap().len(), 150);
}

#[tokio::test]
async fn bedrock_scans_use_udp_pings_and_the_bedrock_api() {
    let world = World::new().await;
    world.servers(&[("5.5.5.1", 7)]);
    world.scan(ONE, &["5.5.5.1", "5.5.5.2"], &[("edition", "bedrock")]);
    assert!(world.wait("Scan Complete").await.text.contains("**Scan Complete!** (Bedrock)"));
    assert!(world.find("on 2 Bedrock IPs").is_some());
    assert_eq!(world.pings(), ["bedrock 5.5.5.1:19132", "bedrock 5.5.5.2:19132"]);
    assert_eq!(world.fake.asked("mcstatus"), ["bedrock/5.5.5.2?timeout=3"]);
}

#[tokio::test]
async fn with_the_api_off_only_direct_pings_count() {
    let world = World::new().await;
    world.servers(&[("5.5.5.1", 7)]);
    world.scan(ONE, &["5.5.5.1", "5.5.5.2", "5.5.5.3"], &[("api", "off")]);
    let results = world.wait("Scan Complete").await;
    assert!(results.text.contains("ℹ️ 2 didn't answer a direct ping and weren't retried through the API"));
    assert!(world.find("ℹ️ **API retry is off:**").is_some());
    assert!(world.fake.asked("mcstatus").is_empty());
}

#[tokio::test]
async fn servers_no_service_could_check_are_reported() {
    let world = World::new().await;
    world.fake.answer("mcstatus/java/5.5.5.1", &[(500, Value::Null)]);
    world.fake.answer("mcsrvstat/5.5.5.1", &[(500, Value::Null)]);
    world.scan(ONE, &["5.5.5.1"], &[]);
    let results = world.wait("No working servers found").await;
    assert!(results.text.contains("❔ 1 couldn't be checked: mcstatus.io and mcsrvstat.us didn't answer"));
}

#[tokio::test]
async fn mistakes_get_a_plain_answer() {
    let world = World::with(|s| s.max_file_bytes = 1000).await;
    world.file("latin1.txt", b"caf\xe9.example.com".to_vec());
    world.file("list.exe", "1.2.3.4");
    world.file("big.txt", "x".repeat(2000));
    world.file("empty.txt", "10.0.0.1\n");
    for (options, reply) in [
        (vec![], "❌ Attach a `.txt` file, or give a target:"),
        (vec![("file", "empty.txt"), ("target", "asn:AS1")], "❌ Give a file or a target, not both."),
        (vec![("file", "list.exe")], "❌ Must be a `.txt` file."),
        (vec![("file", "big.txt")], "❌ That file is too big (2 KB)."),
        (vec![("file", "latin1.txt")], "❌ The file isn't UTF-8 text."),
        (
            vec![("file", "empty.txt")],
            "⚠️ No valid IPs in the file. (1 private or local address(es) are never scanned)",
        ),
        (vec![("target", "nonsense")], "❌ `nonsense` isn't a scan target."),
        (vec![("target", "country:Serbia")], "isn't a two-letter country code"),
    ] {
        world.slash(ONE, "scan", &options);
        assert!(world.wait(reply).await.reply, "{reply}");
        // Each refusal frees the user's slot for the next try
        while !world.app.registry.lock().scans.is_empty() {
            tokio::task::yield_now().await;
        }
    }
    assert!(jobs(&world).is_empty() && world.pings().is_empty());
}

#[tokio::test]
async fn a_byte_order_mark_and_an_uppercase_extension_are_fine() {
    let world = World::new().await;
    world.file("LIST.TXT", b"\xef\xbb\xbf5.5.5.1\r\n5.5.5.2".to_vec());
    world.slash(ONE, "scan", &[("file", "LIST.TXT")]);
    world.wait("No working servers found").await;
    assert_eq!(world.pings().len(), 2);
}

#[tokio::test]
async fn results_go_to_the_reply_when_the_channel_is_off_limits() {
    let world = World::new().await;
    world.fake.state.lock().read_only.insert(CHANNEL);
    world.servers(&[("5.5.5.1", 1)]);
    world.scan(ONE, &["5.5.5.1"], &[]);
    assert!(world.wait("Scan Complete").await.reply);
}

// --- Commands with a prefix ---

#[tokio::test]
async fn commands_work_with_a_prefix_too() {
    let world = World::new().await;
    world.servers(&[("5.5.5.1", 1)]);
    world.file("ips.txt", "5.5.5.1");
    world.say(ONE, CHANNEL, "!scan java off", Some("ips.txt"));
    world.wait("Scan Complete").await;
    world.clear();
    world.say(ONE, CHANNEL, "!scan pocket", Some("ips.txt"));
    world.wait("❌ The edition must be `java` or `bedrock`").await;
    world.say(ONE, CHANNEL, "!help", None);
    assert!(world.wait("Scanbot Help").await.text.contains("Only one campaign runs at a time"));
    world.say(ONE, 901, "!stop", None); // In a DM
    assert_eq!(world.wait("⚠️ **You don't have a scan running.**").await.channel, 901);
    let names: Vec<String> =
        world.fake.state.lock().commands.as_array().unwrap().iter().map(|c| c["name"].to_string()).collect();
    assert_eq!(names.len(), 5, "{names:?}");
}

#[tokio::test]
async fn slash_only_answers_to_a_mention_instead_of_the_prefix() {
    let world = World::with(|s| s.slash_only = true).await;
    world.say(ONE, CHANNEL, "!stop", None);
    world.say(ONE, CHANNEL, "<@1000> help", None);
    world.wait("Scanbot Help").await;
    assert!(world.find("You don't have a scan running").is_none());
}

// --- Several people ---

#[tokio::test]
async fn two_people_scan_at_the_same_time_but_one_person_only_once() {
    let world = World::new().await;
    world.hold(&["5.5.5.1", "5.5.5.2"]);
    world.servers(&[("5.5.5.1", 1), ("5.5.5.2", 2)]);
    world.scan(ONE, &["5.5.5.1"], &[]);
    world.scan(TWO, &["5.5.5.2"], &[]);
    world.until("both run", |fakes| fakes.pings.len() == 2 && fakes.activity == "Scanning · 2 running").await;
    world.scan(ONE, &["5.5.5.1"], &[]);
    world.wait("⏳ **You already have a scan running or queued.**").await;
    world.release();
    world.until("both are done", |f| f.messages.iter().filter(|m| m.text.contains("Scan Complete")).count() == 2).await;
}

#[tokio::test]
async fn extra_scans_wait_in_a_queue_and_can_be_cancelled() {
    let world = World::with(|s| s.max_scans = 1).await;
    world.hold(&["5.5.5.1"]);
    world.servers(&[("5.5.5.1", 1), ("5.5.5.4", 4)]);
    world.scan(ONE, &["5.5.5.1"], &[]);
    world.until("it runs", |fakes| fakes.pings.len() == 1).await;
    world.scan(TWO, &["5.5.5.2"], &[]);
    world.wait("🕒 **Queued** (#1). All 1 scan slots are busy; your scan of 1 IPs starts automatically").await;
    world.scan(4, &["5.5.5.4"], &[]);
    world.wait("🕒 **Queued** (#2).").await;
    world.until("the queue shows", |fakes| fakes.activity == "Scanning · 1 running, 2 queued").await;
    world.slash(TWO, "stop", &[]);
    world.wait("🛑 **Scan cancelled** before it started.").await;
    world.release();
    world.wait("🚀 **Scan started** by <@4>").await;
    world.until("the last one is done", |f| f.messages.iter().any(|m| m.text.contains("**5.5.5.4**"))).await;
    assert_eq!(world.pings(), ["java 5.5.5.1:25565", "java 5.5.5.4:25565"]);
    assert_eq!(jobs(&world).len(), 2); // The cancelled one left nothing behind
}

#[tokio::test]
async fn stopping_a_scan_posts_what_it_found() {
    let world = World::with(|s| s.direct_concurrency = 1).await;
    world.servers(&[("5.5.5.1", 1)]);
    world.hold(&["5.5.5.2"]);
    world.scan(ONE, &["5.5.5.1", "5.5.5.2", "5.5.5.3"], &[]);
    world.until("it's at the second server", |fakes| fakes.pings.len() == 2).await;
    world.slash(ONE, "stop", &[]);
    world.wait("🛑 **Stop requested.**").await;
    world.release();
    let results = world.wait("🛑 **Scan stopped** — partial results").await;
    assert!(results.text.contains("**5.5.5.1**") && !results.text.contains("restarting"));
    assert_eq!(world.pings().len(), 2);
    assert_eq!((jobs(&world)[0].status, jobs(&world)[0].stopped_by), (JobStatus::Stopped, Some(ONE)));
}

#[tokio::test]
async fn only_moderators_stop_other_peoples_scans() {
    let world = World::with(|s| s.max_scans = 1).await;
    world.hold(&["5.5.5.1"]);
    world.scan(ONE, &["5.5.5.1"], &[]);
    world.until("it runs", |fakes| fakes.pings.len() == 1).await;
    world.scan(TWO, &["5.5.5.2"], &[]);
    world.wait("**Queued**").await;
    world.slash(TWO, "stop", &[("user", "1")]);
    world.wait("❌ Only moderators").await;
    world.clear();
    world.say(TWO, CHANNEL, "!stop all", None);
    world.wait("❌ Only moderators").await;
    world.slash(MODERATOR, "stop", &[("user", "55")]);
    world.wait("⚠️ **<@55> has no scan running here.**").await;
    world.say(MODERATOR, THREAD, "!stop user2", None); // By name, from a thread
    world.wait("🛑 **Stopping 1 scan(s)** (<@2>).").await;
    world.wait("🛑 <@2>, your queued scan was cancelled by <@3>.").await;
    world.slash(MODERATOR, "stop", &[("all", "all")]);
    world.wait("🛑 **Stopping 1 scan(s)** (<@1>).").await;
    world.release();
    world.wait("🛑 **Scan stopped**").await;
    world.until("the bot is idle", |fakes| fakes.activity.starts_with("Idle")).await;
    world.slash(MODERATOR, "stop", &[("all", "all")]);
    world.wait("⚠️ **No scans are running in this server.**").await;
}

// --- Targets and campaigns ---

#[tokio::test]
async fn an_as_number_is_scanned_as_a_campaign_after_a_preview() {
    let world = World::with(|s| s.max_ips = 100).await;
    let prefixes =
        json!({"status": "ok", "data": {"prefixes": [{"prefix": "11.0.0.0/24"}, {"prefix": "10.0.0.0/30"}]}});
    world.fake.answer("ripestat/announced-prefixes/data.json", &[(200, prefixes)]);
    world.servers(&[("11.0.0.5", 5), ("11.0.0.250", 9)]);
    world.slash(ONE, "scan", &[("target", "asn:8400")]);
    let preview = world.wait("📋 **Campaign preview:**").await.text;
    for part in [
        "AS8400 (2 prefixes) has 254 addresses (2 private or local ones are skipped): 3 parts of up to 100",
        "with direct pings only: a server that doesn't answer counts as offline.",
        "▶️ To start it: `/scan target:asn:8400 confirm:yes`",
        "ℹ️ With `api:on`",
    ] {
        assert!(preview.contains(part), "{part}\nisn't in\n{preview}");
    }
    assert!(world.pings().is_empty());
    world.slash(ONE, "scan", &[("target", "asn:8400"), ("confirm", "yes")]);
    let results = world.wait("Scan Complete").await;
    assert!(world.find("🚀 **Campaign started** by <@1>: 254 IPs from AS8400 (2 prefixes)").is_some());
    assert!(results.text.contains("(campaign: AS8400 (2 prefixes), 3 parts)") && results.text.contains("🔎 254 IPs"));
    assert!(results.text.contains("**11.0.0.5**") && results.text.contains("**11.0.0.250**"));
    assert_eq!(world.pings().len(), 254);
    assert!(world.fake.asked("mcstatus").is_empty()); // Campaigns don't ask the API unless told to
    let asked = "announced-prefixes/data.json?resource=AS8400&sourceapp=scanbot";
    assert_eq!(world.fake.asked("ripestat"), [asked]); // Once for the preview and the confirmed run
    assert_eq!(jobs(&world)[0].source.spans.as_ref().unwrap().len(), 2);
}

#[tokio::test]
async fn ripestat_problems_are_explained() {
    let world = World::new().await;
    let error = json!({"status": "error", "data": {}});
    let empty = json!({"status": "ok", "data": {"resources": {"ipv4": []}}});
    let as_calls =
        [(500, Value::Null), (200, error), (200, "not json".into()), (200, json!({"status": "ok", "data": {}}))];
    world.fake.answer("ripestat/announced-prefixes/data.json", &as_calls);
    world.fake.answer("ripestat/country-resource-list/data.json", &[(200, empty)]);
    for (target, reply) in [
        ("asn:AS1", "❌ RIPEstat answered HTTP 500 for AS1. Try again later."),
        ("asn:AS1", "❌ RIPEstat couldn't look up AS1. Try again later."),
        ("asn:AS1", "❌ RIPEstat didn't answer ("),
        ("asn:AS1", "❌ AS1 announces no IPv4 prefixes."),
        ("country:xx", "❌ No IPv4 space is registered to XX."),
    ] {
        while !world.app.registry.lock().scans.is_empty() {
            tokio::task::yield_now().await;
        }
        world.slash(ONE, "scan", &[("target", target)]);
        world.wait(reply).await;
    }
    let asked = world.fake.asked("ripestat").pop().unwrap();
    assert_eq!(asked, "country-resource-list/data.json?resource=XX&v4_format=prefix&sourceapp=scanbot");
}

#[tokio::test]
async fn a_second_campaign_waits_while_normal_scans_go_ahead() {
    let world = World::with(|s| s.max_ips = 2).await;
    world.hold(&["5.5.5.1"]);
    world.scan(ONE, &["5.5.5.1", "5.5.5.2", "5.5.5.3"], &[("confirm", "yes")]);
    world.until("it runs", |fakes| !fakes.pings.is_empty()).await;
    world.scan(TWO, &["6.6.6.1", "6.6.6.2", "6.6.6.3"], &[("confirm", "yes")]);
    world.wait("🕒 **Queued** (#1). A campaign is already running (only one runs at a time), so your campaign").await;
    world.scan(4, &["7.7.7.1"], &[]);
    world.until("the normal scan is done", |f| f.messages.iter().any(|m| m.text.contains("· <@4>"))).await;
    world.release();
    world.until("the campaign got its turn", |fakes| fakes.pings.iter().any(|p| p.contains("6.6.6.3"))).await;
}

// --- The VPN ---

#[tokio::test]
async fn while_the_vpn_is_down_scans_use_the_api_only() {
    let fake = Fake::start().await;
    fake.state.lock().vpn_down = true;
    let world = World::connect(fake, Arc::new(TempDir::new()), |_| {}).await;
    world.until("the status shows it", |fakes| fakes.activity == "Idle | Waiting for IPs · VPN down").await;
    world.scan(ONE, &["5.5.5.1"], &[("api", "off")]);
    world.wait("❌ `api:off` would check nothing: the VPN is down").await;
    while !world.app.registry.lock().scans.is_empty() {
        tokio::task::yield_now().await;
    }
    world.scan(ONE, &["5.5.5.1"], &[]);
    let results = world.wait("No working servers found").await;
    assert!(results.text.contains("⚠️ The VPN was down") && results.text.contains("IPs/sec (API)"));
    assert!(world.find("⚠️ **The VPN is down:** checking every server through the API only").is_some());
    assert!(world.pings().is_empty());
}

#[tokio::test]
async fn without_a_vpn_or_direct_pings_only_the_api_is_used() {
    // The bot pings the probe itself here, and gives up at once
    let world = World::with(|s| {
        s.pinger_url.clear();
        s.direct_timeout = 0.001;
    })
    .await;
    world.scan(ONE, &["5.5.5.1"], &[("api", "off")]);
    world.wait("❌ `api:off` would check nothing: direct pings don't work from this network.").await;
    assert!(world.fake.state.lock().activity.ends_with("Waiting for IPs"));
}

// --- Restarts ---

#[tokio::test]
async fn a_restarted_scan_carries_on_and_posts_everything_it_found() {
    let world = World::with(|s| s.direct_concurrency = 1).await;
    world.servers(&[("5.5.5.1", 1), ("5.5.5.3", 3)]);
    world.hold(&["5.5.5.2"]);
    world.scan(ONE, &["5.5.5.1", "5.5.5.2", "5.5.5.3", "5.5.5.4"], &[]);
    world.until("it's at the second server", |fakes| fakes.pings.len() == 2).await;
    let app = world.app.clone();
    let shutdown = tokio::spawn(async move { app.shutdown("SIGTERM").await });
    world.until("the status shows it", |fakes| fakes.activity.starts_with("Restarting")).await;
    world.scan(TWO, &["5.5.5.9"], &[]);
    world.wait("⏳ **The bot is restarting.**").await;
    world.release();
    shutdown.await.unwrap();
    world.wait("⏸️ **Paused:** the bot is restarting. <@1>'s scan carries on once it's back").await;
    assert!(world.find("partial results").is_none());
    let job = jobs(&world).remove(0);
    assert_eq!((job.status, job.cursor.phase, job.cursor.index), (JobStatus::Interrupted, Phase::Direct, 2));
    world.pings();

    let world = world.restart(|_| {}).await;
    let results = world.wait("Scan Complete").await;
    assert!(results.text.contains("**5.5.5.1**") && results.text.contains("**5.5.5.3**"));
    assert!(results.text.contains("(resumed once after the bot restarted)"));
    assert!(!results.reply && results.channel == CHANNEL);
    assert_eq!(world.pings(), ["java 5.5.5.3:25565", "java 5.5.5.4:25565"]); // Only the rest
    let resumed = world.find("🔄 **Scan resumed** after a restart: <@1>'s scan of 4 IPs").unwrap();
    assert!(resumed.text.ends_with("2 of 4 were pinged before the restart, 1 found so far."), "{}", resumed.text);
    assert!(world.find("⏩ The bot restarted; this scan's progress continues below.").is_some());
}

#[tokio::test]
async fn a_queued_scan_starts_after_the_restart() {
    let world = World::with(|s| s.max_scans = 1).await;
    world.hold(&["5.5.5.1"]);
    world.scan(ONE, &["5.5.5.1"], &[]);
    world.until("it runs", |fakes| fakes.pings.len() == 1).await;
    world.scan(TWO, &["5.5.5.2"], &[]);
    world.wait("**Queued**").await;
    let app = world.app.clone();
    let shutdown = tokio::spawn(async move { app.shutdown("SIGTERM").await });
    world.wait("⏸️ <@2>, the bot is restarting, so your queued scan starts once it's back").await;
    world.release();
    shutdown.await.unwrap();
    let world = world.restart(|s| s.max_scans = 1).await;
    world.until("both are done", |f| f.messages.iter().filter(|m| m.text.contains("No working")).count() == 2).await;
    assert!(world.find("🚀 **Scan started** by <@2>").is_some());
}

#[tokio::test]
async fn a_scan_saved_by_the_python_bot_carries_on() {
    let folder = Arc::new(TempDir::new());
    let jobs_dir = folder.0.join("state/jobs");
    std::fs::create_dir_all(&jobs_dir).unwrap();
    let list = "1.2.3.4\nevil.example\n1.2.3.5\n1.2.3.6\n1.2.3.7\n1.2.3.8\n";
    std::fs::write(jobs_dir.join("20261001T031500Z-42-ab12.json"), include_str!("python_job.json")).unwrap();
    std::fs::write(jobs_dir.join("20261001T031500Z-42-ab12.list.txt"), list).unwrap();
    let world = World::connect(Fake::start().await, folder, |_| {}).await;
    let results = world.wait("Scan Complete").await;
    // Its API phase had checked 1.2.3.5, 1.2.3.6 and 1.2.3.7
    assert_eq!(world.fake.asked("mcstatus"), ["java/1.2.3.8?timeout=3"]);
    assert!(results.text.contains("**1.2.3.4**") && results.text.contains("**1.2.3.5**"));
    assert!(world.find("direct pings were done before the restart, and 3 of 4 API checks; 2 found so far.").is_some());
}

#[tokio::test]
async fn a_resumed_scan_moves_to_a_dm_when_its_channel_is_gone() {
    let world = World::new().await;
    world.hold(&["5.5.5.1"]);
    world.scan(ONE, &["5.5.5.1"], &[]);
    world.scan(TWO, &["5.5.5.1"], &[]);
    world.until("both run", |fakes| fakes.pings.len() == 2).await;
    let app = world.app.clone();
    let shutdown = tokio::spawn(async move { app.shutdown("SIGTERM").await });
    world.until("it's stopping", |fakes| fakes.activity.starts_with("Restarting")).await;
    world.release();
    shutdown.await.unwrap();
    world.fake.state.lock().gone.extend([CHANNEL, 902]); // And user 2 can't be sent a DM
    let world = world.restart(|_| {}).await;
    assert_eq!(world.wait("⏩ The channel your scan was started in is gone").await.channel, 901);
    assert_eq!(world.wait("No working servers found").await.channel, 901);
    while !world.app.registry.lock().scans.is_empty() {
        tokio::task::yield_now().await;
    }
    let status = |owner| jobs(&world).into_iter().find(|job| job.owner_id == owner).unwrap().status;
    assert_eq!((status(ONE), status(TWO)), (JobStatus::Done, JobStatus::Abandoned));
}

#[tokio::test]
async fn scans_that_cant_be_saved_post_what_they_found_before_a_restart() {
    let folder = Arc::new(TempDir::new());
    std::fs::write(folder.0.join("state"), "").unwrap(); // A file where the folder should be
    let world = World::connect(Fake::start().await, folder, |s| s.direct_concurrency = 1).await;
    world.servers(&[("5.5.5.1", 1)]);
    world.hold(&["5.5.5.2"]);
    world.scan(ONE, &["5.5.5.1", "5.5.5.2", "5.5.5.3"], &[]);
    world.until("it's at the second server", |fakes| fakes.pings.len() == 2).await;
    let app = world.app.clone();
    let shutdown = tokio::spawn(async move { app.shutdown("SIGTERM").await });
    world.until("it's stopping", |fakes| fakes.activity.starts_with("Restarting")).await;
    world.release();
    shutdown.await.unwrap();
    let results = world.wait("🛑 **Scan stopped** — partial results").await;
    assert!(results.text.contains("**5.5.5.1**") && results.text.contains("🔄 The bot is restarting"));
}

// --- /rescan and /diff ---

#[tokio::test]
async fn rescan_checks_the_servers_that_were_online_and_diff_compares() {
    let world = World::new().await;
    world.slash(ONE, "rescan", &[]);
    world.wait("⚠️ You have no finished scan to rescan. (The bot keeps your last 5 scans.)").await;
    world.slash(ONE, "diff", &[]);
    world.wait("⚠️ You have no finished scans to compare yet.").await;
    world.servers(&[("5.5.5.1", 1), ("5.5.5.2", 2)]);
    world.scan(ONE, &["5.5.5.1:25570", "5.5.5.2", "5.5.5.3"], &[("api", "off")]);
    world.wait("Scan Complete").await;
    world.until("it's idle", |fakes| fakes.activity.starts_with("Idle")).await;
    world.slash(ONE, "diff", &[]);
    world.wait("⚠️ Your last scan is your only finished Java scan").await;
    world.pings();
    world.clear();

    // Finished times are in whole seconds, and /diff takes the last two
    tokio::time::sleep(std::time::Duration::from_millis(1100)).await;
    world.servers(&[("5.5.5.1", 11)]);
    world.fake.state.lock().servers.remove("5.5.5.2");
    world.slash(ONE, "rescan", &[]);
    world.wait("Scan Complete").await;
    assert!(world.find("on 2 IPs (the servers your scan of <t:").is_some());
    assert_eq!(world.pings(), ["java 5.5.5.1:25570", "java 5.5.5.2:25565"]);
    assert!(world.fake.asked("mcstatus").is_empty()); // The API stays off, as last time
    world.until("it's idle", |fakes| fakes.activity.starts_with("Idle")).await;
    world.slash(ONE, "diff", &[]);
    let diff = world.wait("📊 **Diff** · <@1>").await;
    assert!(diff.text.contains("🆕 0 new · 💤 1 gone · 🔁 1 changed · ⚪ 0 unchanged"), "{}", diff.text);
    assert_eq!(diff.files[0].0, "diff.csv");
    world.slash(TWO, "rescan", &[("edition", "bedrock")]);
    world.wait("⚠️ You have no finished Bedrock scan to rescan.").await;
}
