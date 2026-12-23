use serde_json::Value;

use crate::api::Server;
use crate::geo::{Locations, Networks};
use crate::jobs::{Job, JobStatus, Source, SourceKind};
use crate::report::*;
use crate::targets::Edition;

const LIMIT: usize = 9_000_000;

fn server(ip: &str, players: i64) -> Server {
    Server {
        ip: ip.into(),
        edition: "Java".into(),
        address: Some("93.87.0.1".into()),
        players,
        max: 20,
        version: "1.21".into(),
        ..Default::default()
    }
}

fn job(servers: Vec<Server>) -> Job {
    let mut job = Job::new(7, Edition::Java, true, Source::default(), 100);
    job.results = servers.into_iter().map(|s| (s.ip.clone(), s)).collect();
    job
}

fn messages(job: &Job) -> Vec<Message> {
    results_messages(job, &Ending::default(), LIMIT)
}

/// A file among the messages', as text.
fn file(messages: &[Message], name: &str) -> String {
    let mut files = messages.iter().flat_map(|m| &m.files);
    let found = files.find(|(n, _)| n == name).unwrap_or_else(|| panic!("no file {name}"));
    String::from_utf8(found.1.clone()).unwrap()
}

/// Enough servers that the results go into files.
fn many(first: Server) -> Vec<Server> {
    let mut servers = vec![first];
    servers.extend((0..60).map(|i| Server { motd: "A Minecraft Server".into(), ..server(&format!("1.2.3.{i}"), 0) }));
    servers
}

fn rich() -> Server {
    Server {
        ip: "play_server.example.com".into(),
        names: vec!["@steve".into(), "Alex, \"A\"".into()],
        version: "+1.21_*beta*".into(),
        motd: "=HYPERLINK(\"http://evil.example\")".into(),
        latency: Some(44.6),
        protocol: Some(767),
        secure_chat: Some(true),
        modded: Some(true),
        mod_count: Some(12),
        software: Some("=Paper".into()),
        plugins: Some(vec!["WorldEdit".into(), "+evil".into()]),
        eula_blocked: Some(false),
        source: Some("direct".into()),
        ..server("", 5)
    }
}

#[test]
fn short_results_are_one_message() {
    let mut job = job(vec![rich(), server("1.2.3.4", 0)]);
    job.locations = Locations::from([("93.87.0.1".into(), "RS".into())]);
    job.elapsed = 3725.0;
    job.timings.direct = Some((100, 10.0));
    job.timings.api = Some((50, 40.0));
    let messages = messages(&job);
    assert_eq!(messages.len(), 1);
    assert_eq!(
        messages[0].text,
        "📊 **Scan Complete!** · <@7>\n🟢 1 with players · ⚪ 1 empty · 🔎 100 IPs\n⏱️ **Time:** 1h 2m 5s\n\
         ⚡ **Speed:** 2.00 IPs/sec (direct 10.00/s · API 1.25/s)\n\n**🟢 Servers with Players (1):**\n\
         🇷🇸 **play\\_server.example.com** | Players: 5/20 | Ver: +1.21\\_\\*beta\\* · 45 ms\n   \
         └ 📝 =HYPERLINK(\"http://evil.example\")\n   └ 👤 **Users:** @steve, Alex, \"A\"\n\n\
         **⚪ Online (Empty) Servers (1):**\n🇷🇸 **1.2.3.4** | Players: 0/20 | Ver: 1.21"
    );
}

#[test]
fn long_results_go_into_files() {
    let mut job = job(many(rich()));
    job.networks = Networks::from([("93.87.0.1".into(), (8400, "Telekom Srbija".into()))]);
    let messages = messages(&job);
    assert_eq!((messages.len(), messages[0].files.len()), (1, 3));
    assert!(messages[0].text.contains("**Top servers:**\n🏳️ **play\\_server.example.com** | 5/20\n\n📎 Full results"));

    let text = file(&messages, "scan_results.txt");
    assert!(text.contains("play_server.example.com | Players: 5/20 | Ver: +1.21_*beta* · 45 ms\n"));
    let details = "└ 🌐 AS8400 Telekom Srbija · protocol 767 · =Paper · secure chat · 12 mods · 2 plugins\n";
    assert!(text.contains(details), "{text}");

    // Spreadsheets would run what strangers' servers send as formulas
    let csv = file(&messages, "scan_results.csv");
    let lines: Vec<&str> = csv.split("\r\n").collect();
    assert_eq!(
        lines[0],
        "ip,resolved_ip,country,players_online,players_max,version,motd,players,edition,latency_ms,protocol,\
         secure_chat,modded,mod_count,software,plugins,eula_blocked,gamemode,map,brand,asn,as_name,source"
    );
    assert_eq!(
        lines[1],
        "play_server.example.com,93.87.0.1,,5,20,'+1.21_*beta*,\"'=HYPERLINK(\"\"http://evil.example\"\")\",\
         \"'@steve; Alex, \"\"A\"\"\",Java,44.6,767,true,true,12,'=Paper,WorldEdit; +evil,false,,,,8400,\
         Telekom Srbija,direct"
    );
    assert_eq!(lines.len(), 1 + 61 + 1);

    let rows: Vec<Value> = serde_json::from_str(&file(&messages, "scan_results.json")).unwrap();
    assert_eq!((rows.len(), &rows[0]["plugins"][1], &rows[0]["asn"]), (61, &"+evil".into(), &8400.into()));
    assert_eq!(rows[1]["latency_ms"], Value::Null);
}

#[test]
fn cells_that_look_like_formulas_are_defused() {
    for text in ["=1+1", "+1", "-1.example.com", "@steve", "\t=1", "\r=1"] {
        assert_eq!(cell(text), format!("'{text}"));
    }
    assert_eq!(
        (cell(-5), cell(None::<&str>), cell(true), cell("1.2.3.4")),
        ("-5".into(), "".into(), "true".into(), "1.2.3.4".into())
    );
}

#[test]
fn files_are_split_between_rows() {
    let rows: Vec<String> = (0..30).map(|n| format!("{{\"n\":{n},\"motd\":\"{}\"}}", "é".repeat(20))).collect();
    let parts = split_rows(("r", "json"), "[\n", &rows, 300, ",\n", "\n]\n");
    assert!(parts.len() > 1);
    let mut seen = vec![];
    for (i, (name, data)) in parts.iter().enumerate() {
        assert_eq!(name, &format!("r_{}.json", i + 1));
        assert!(data.len() <= 300);
        seen.extend(serde_json::from_slice::<Vec<Value>>(data).unwrap().iter().map(|row| row["n"].as_u64().unwrap()));
    }
    assert_eq!(seen, (0..30).collect::<Vec<u64>>());
    assert_eq!(split_rows(("r", "json"), "[\n", &[], 100, ",\n", "\n]\n"), [("r.json".into(), b"[\n\n]\n".to_vec())]);
    // A row bigger than the limit isn't cut
    let big = split_rows(("r", "txt"), "", &["a".into(), "b".repeat(50), "c".into()], 10, "", "");
    assert_eq!(big.iter().map(|f| f.1.len()).collect::<Vec<_>>(), [1, 50, 1]);
}

#[test]
fn a_huge_scan_is_delivered_in_messages_that_each_fit() {
    let servers =
        (0..5000).map(|i| Server { motd: "é".repeat(40), ..server(&format!("1.2.{}.{}", i / 250, i % 250), i) });
    let messages = results_messages(&job(servers.collect()), &Ending::default(), 200_000);
    assert!(messages.len() > 3);
    for message in &messages {
        assert!(message.files.iter().map(|f| f.1.len()).sum::<usize>() <= 200_000);
        assert!(message.text.chars().count() <= 2000);
    }
    let total = messages.len();
    assert!(messages[0].text.ends_with(&format!("They're too big for one message, so they come in {total}.")));
    assert_eq!(messages[1].text, format!("📎 Results, continued (2/{total})"));
}

#[test]
fn speed_lines() {
    assert_eq!(speed_text(Some((100, 10.0)), None), "⚡ **Speed:** 10.00 IPs/sec");
    assert_eq!(speed_text(None, Some((50, 10.0))), "⚡ **Speed:** 5.00 IPs/sec (API)");
    assert_eq!(speed_text(Some((5, 0.0)), Some((50, 10.0))), "⚡ **Speed:** 5.00 IPs/sec (API)");
    assert_eq!(speed_text(None, None), "");
}

#[test]
fn the_summary_says_how_a_scan_ended() {
    let mut job = job(vec![]);
    job.edition = Edition::Bedrock;
    (job.unchecked, job.resumed, job.blocked) = (3, 2, vec!["evil.example".into()]);
    let ending = Ending { stopped: true, restart: true, vpn_was_down: true, not_retried: 0 };
    let text = &results_messages(&job, &ending, LIMIT)[0].text;
    for part in [
        "❌ No working servers found.\n🛑 **Scan stopped** — partial results (Bedrock) · <@7>",
        "(resumed 2 times after the bot restarted)",
        "❔ 3 couldn't be checked: mcstatus.io didn't answer, so they aren't counted as offline",
        "🚫 1 name(s) pointed at private or local addresses and were skipped",
        "⚠️ The VPN was down: every server was checked through the API only",
        "🔄 The bot is restarting (usually for an update), so the rest of the list wasn't checked.",
    ] {
        assert!(text.contains(part), "{part}\nisn't in\n{text}");
    }
    let text = &results_messages(&job, &Ending { not_retried: 1, ..Default::default() }, LIMIT)[0].text;
    assert!(text.contains("ℹ️ 1 didn't answer a direct ping and wasn't retried through the API"));
    job.error = true;
    assert!(messages(&job)[0].text.contains("⚠️ **Scan failed** — partial results"));
    (job.error, job.parts, job.cursor.part, job.source.description) = (false, 3, 1, "AS1 (2 prefixes)".into());
    let text = &results_messages(&job, &Ending { stopped: true, ..Default::default() }, LIMIT)[0].text;
    assert!(text.contains("(campaign: AS1 (2 prefixes), 3 parts, stopped in part 2/3)"), "{text}");
}

#[test]
fn markdown_is_escaped_except_in_links() {
    assert_eq!(escape_markdown("a_b *c* `d` ||e|| ~f~"), "a\\_b \\*c\\* \\`d\\` \\|\\|e\\|\\| \\~f\\~");
    assert_eq!(escape_markdown("https://x.example/a_b join_us"), "https://x.example/a_b join\\_us");
    assert_eq!(escape_markdown("# big"), "\\# big");
}

// --- /diff ---

fn finished(id: &str, servers: &[(&str, i64)]) -> Job {
    let mut job = job(servers.iter().map(|(ip, players)| server(ip, *players)).collect());
    (job.id, job.status) = (id.into(), JobStatus::Done);
    job.finished_at = Some("2026-10-01T10:00:00Z".into());
    job
}

#[test]
fn diff_counts_new_gone_changed_and_unchanged_servers() {
    let older = finished("a", &[("same.example", 1), ("gone_one.example", 9), ("grew.example", 2)]);
    let mut newer = finished("b", &[("same.example", 1), ("grew.example", 30), ("new.example", 4)]);
    newer.source = Source { kind: SourceKind::Rescan, parent: Some("a".into()), ..Default::default() };
    let messages = diff_messages(&newer, &older, LIMIT);
    assert_eq!(
        messages[0].text,
        "📊 **Diff** · <@7>\n**Newer:** <t:1790848800:f> (rescan, 3 online of 100)\n\
         **Older:** <t:1790848800:f> (scan, 3 online of 100)\n🆕 1 new · 💤 1 gone · 🔁 1 changed · ⚪ 1 unchanged\n\n\
         **Biggest player changes:**\n🔁 **grew.example** 2 → 30 (+28)\n💤 **gone\\_one.example** 9 → — (-9)\n\
         🆕 **new.example** — → 4 (+4)"
    );
    assert_eq!(
        file(&messages, "diff.csv"),
        "ip,change,players_before,players_after,max,version,country\r\nnew.example,new,,4,20,1.21,\r\n\
         gone_one.example,gone,9,,20,1.21,\r\ngrew.example,changed,2,30,20,1.21,\r\n\
         same.example,unchanged,1,1,20,1.21,\r\n"
    );
}

#[test]
fn diff_says_when_the_comparison_is_partial_or_the_lists_differ() {
    let mut older = finished("a", &[("x.example", 1)]);
    let newer = finished("b", &[]);
    older.status = JobStatus::Stopped;
    older.source.description = "AS1".into();
    let text = &diff_messages(&newer, &older, LIMIT)[0].text;
    assert!(text.contains("⚠️ The older scan was stopped early, so the comparison is partial."));
    assert!(text.contains("(AS1, 1 online of 100, stopped early)"));
    assert!(text.contains("ℹ️ The two scans had different lists"));
    // Only the ten biggest changes are listed
    let servers: Vec<(String, i64)> = (0..12).map(|i| (format!("s{i}.example"), i + 1)).collect();
    let servers: Vec<(&str, i64)> = servers.iter().map(|(ip, n)| (ip.as_str(), *n)).collect();
    let text = &diff_messages(&finished("b", &servers), &finished("a", &[]), LIMIT)[0].text;
    assert_eq!(text.matches("— →").count(), 10);
    assert!(text.contains("s11.example") && !text.contains("s1.example"));
}
