//! What a scan posts: the results message, the .txt, .csv and .json files, and /diff.
use std::sync::LazyLock;

use regex::{Captures, Regex};
use serde::Serialize;
use serde_json::Value;

use crate::api::Server;
use crate::config::commas;
use crate::geo::{Locations, Networks};
use crate::jobs::{Job, JobStatus, SourceKind};
use crate::targets::Edition;

const INLINE_LIMIT: usize = 1900; // Results longer than this are sent as files
const MESSAGE_LIMIT: usize = 2000; // Discord's

/// A file to upload: its name and content.
pub type File = (String, Vec<u8>);

/// A message to post.
#[derive(Debug, Default, PartialEq)]
pub struct Message {
    pub text: String,
    pub files: Vec<File>,
}

impl From<String> for Message {
    fn from(text: String) -> Self {
        Self { text, files: vec![] }
    }
}

pub fn escape_markdown(text: &str) -> String {
    static MARKDOWN: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(concat!(
            r#"(?m)(?P<url><[^: >]+:/[^ >]+>|(?:https?|steam)://[^\s<]+[^<.,:;"'\]\s])"#,
            r"|[_\\~|*`]|^>(?:>>)?\s|\[.+\]\(.+\)|^#{1,3}|^\s*-"
        ))
        .unwrap()
    });
    let escape = |found: &Captures| {
        let escape = if found.name("url").is_some() { "" } else { "\\" };
        format!("{escape}{}", &found[0])
    };
    MARKDOWN.replace_all(text, escape).into_owned()
}

fn flag(country: Option<&String>) -> String {
    match country {
        Some(code) if !code.is_empty() => {
            code.to_uppercase().chars().filter_map(|c| char::from_u32(u32::from(c) + 127_397)).collect()
        }
        _ => "🏳️".to_string(),
    }
}

fn truncate(text: &str) -> String {
    text.chars().take(MESSAGE_LIMIT).collect()
}

/// Where the servers are: what's known about their addresses.
pub struct Places<'a> {
    pub locations: &'a Locations,
    pub networks: &'a Networks,
}

impl Places<'_> {
    fn country(&self, server: &Server) -> Option<&String> {
        self.locations.get(server.address.as_ref()?)
    }

    fn network(&self, server: &Server) -> Option<&(u32, String)> {
        self.networks.get(server.address.as_ref()?)
    }

    fn flag(&self, server: &Server) -> String {
        flag(self.country(server))
    }

    /// A server in chat.
    fn chat_entry(&self, r: &Server) -> String {
        let names = escape_markdown(&r.names.join(", "));
        self.entry(
            r,
            &format!("**{}**", escape_markdown(&r.ip)),
            &escape_markdown(&r.version),
            "**Users:**",
            escape_markdown,
            &names,
        )
    }

    /// A server in the .txt file, which has room for a line of details.
    fn file_entry(&self, r: &Server) -> String {
        let mut text = self.entry(r, &r.ip, &r.version, "Users:", str::to_string, &r.names.join(", "));
        let details = self.details(r);
        if !details.is_empty() {
            text += &format!("\n   └ 🌐 {details}");
        }
        text + "\n"
    }

    fn entry(
        &self,
        r: &Server,
        ip: &str,
        version: &str,
        users: &str,
        escape: impl Fn(&str) -> String,
        names: &str,
    ) -> String {
        let mut text = format!("{} {ip} | Players: {}/{} | Ver: {version}", self.flag(r), r.players, r.max);
        if let Some(latency) = r.latency {
            text += &format!(" · {} ms", latency.round_ties_even());
        }
        if !r.motd.is_empty() {
            text += &format!("\n   └ 📝 {}", escape(&r.motd));
        }
        if !names.is_empty() {
            text += &format!("\n   └ 👤 {users} {names}");
        }
        text
    }

    /// Network, protocol, software, mods and the like, whatever is known.
    fn details(&self, r: &Server) -> String {
        let mut parts = Vec::new();
        if let Some((number, name)) = self.network(r) {
            parts.push(format!("AS{number} {name}").trim().to_string());
        }
        parts.extend(r.protocol.map(|p| format!("protocol {p}")));
        parts.extend([&r.software, &r.brand, &r.gamemode].into_iter().flatten().filter(|s| !s.is_empty()).cloned());
        parts.extend(r.map.iter().filter(|m| !m.is_empty()).map(|map| format!("map {map}")));
        if r.secure_chat == Some(true) {
            parts.push("secure chat".to_string());
        }
        match r.mod_count {
            Some(mods) if mods > 0 => parts.push(format!("{mods} mods")),
            _ if r.modded == Some(true) => parts.push("modded".to_string()),
            _ => {}
        }
        parts.extend(r.plugins.iter().filter(|p| !p.is_empty()).map(|p| format!("{} plugins", p.len())));
        if r.eula_blocked == Some(true) {
            parts.push("blocked by Mojang".to_string());
        }
        parts.join(" · ")
    }

    fn row<'a>(&'a self, r: &'a Server) -> Row<'a> {
        let network = self.network(r);
        Row {
            ip: &r.ip,
            resolved_ip: r.address.as_deref(),
            country: self.country(r).map(String::as_str).filter(|c| !c.is_empty()),
            players_online: r.players,
            players_max: r.max,
            version: &r.version,
            motd: &r.motd,
            players: &r.names,
            edition: &r.edition,
            latency_ms: r.latency,
            protocol: r.protocol,
            secure_chat: r.secure_chat,
            modded: r.modded,
            mod_count: r.mod_count,
            software: r.software.as_deref(),
            plugins: r.plugins.as_deref(),
            eula_blocked: r.eula_blocked,
            gamemode: r.gamemode.as_deref(),
            map: r.map.as_deref(),
            brand: r.brand.as_deref(),
            asn: network.map(|n| n.0),
            as_name: network.map(|n| n.1.as_str()).filter(|n| !n.is_empty()),
            source: r.source.as_deref(),
        }
    }
}

/// One result under the files' column names, in the columns' order. The first nine were the only ones until October
/// 2026, so new ones go at the end. The CSV and the JSON file use the same names; `players` holds the names,
/// `players_online` the count. In the JSON file lists stay lists, and anything unknown is null.
#[derive(Serialize)]
struct Row<'a> {
    ip: &'a str,
    resolved_ip: Option<&'a str>,
    country: Option<&'a str>,
    players_online: i64,
    players_max: i64,
    version: &'a str,
    motd: &'a str,
    players: &'a [String],
    edition: &'a str,
    latency_ms: Option<f64>,
    protocol: Option<i64>,
    secure_chat: Option<bool>,
    modded: Option<bool>,
    mod_count: Option<u64>,
    software: Option<&'a str>,
    plugins: Option<&'a [String]>,
    eula_blocked: Option<bool>,
    gamemode: Option<&'a str>,
    map: Option<&'a str>,
    brand: Option<&'a str>,
    asn: Option<u32>,
    as_name: Option<&'a str>,
    source: Option<&'a str>,
}

const HEADER: &str = "ip,resolved_ip,country,players_online,players_max,version,motd,players,edition,latency_ms,\
protocol,secure_chat,modded,mod_count,software,plugins,eula_blocked,gamemode,map,brand,asn,as_name,source\r\n";

impl Row<'_> {
    fn csv(&self) -> String {
        csv_line(&[
            cell(self.ip),
            cell(self.resolved_ip),
            cell(self.country),
            cell(self.players_online),
            cell(self.players_max),
            cell(self.version),
            cell(self.motd),
            cell(self.players),
            cell(self.edition),
            cell(self.latency_ms),
            cell(self.protocol),
            cell(self.secure_chat),
            cell(self.modded),
            cell(self.mod_count),
            cell(self.software),
            cell(self.plugins),
            cell(self.eula_blocked),
            cell(self.gamemode),
            cell(self.map),
            cell(self.brand),
            cell(self.asn),
            cell(self.as_name),
            cell(self.source),
        ])
    }
}

/// A CSV cell: empty for unknown, true/false, lists joined with "; ".
///
/// Spreadsheets run cells that start with = + - @ as formulas, and MOTDs, versions and player names come from
/// strangers' servers. A leading ' makes the cell plain text.
pub fn cell(value: impl Serialize) -> String {
    let text = match serde_json::to_value(value).unwrap_or_default() {
        Value::Null => return String::new(),
        Value::String(text) => text,
        Value::Array(items) => items.iter().filter_map(Value::as_str).collect::<Vec<_>>().join("; "),
        other => return other.to_string(),
    };
    if text.starts_with(['=', '+', '-', '@', '\t', '\r']) { format!("'{text}") } else { text }
}

pub fn csv_line(cells: &[String]) -> String {
    let quoted = cells.iter().map(|cell| {
        if cell.contains([',', '"', '\r', '\n']) { format!("\"{}\"", cell.replace('"', "\"\"")) } else { cell.clone() }
    });
    quoted.collect::<Vec<_>>().join(",") + "\r\n"
}

/// The rows as one file, or as several (name_1.ext, name_2.ext, ...) when they wouldn't fit in `limit` bytes. Only
/// splits between rows, and every part is header + rows joined by `joiner` + footer, so each part of a JSON array is a
/// valid array too.
pub fn split_rows(
    (stem, extension): (&str, &str),
    header: &str,
    rows: &[String],
    limit: usize,
    joiner: &str,
    footer: &str,
) -> Vec<File> {
    let fixed = header.len() + footer.len();
    let mut parts: Vec<Vec<&str>> = vec![vec![]];
    let mut size = fixed;
    for row in rows {
        let current = parts.last_mut().expect("there's always a part");
        let added = row.len() + if current.is_empty() { 0 } else { joiner.len() };
        if !current.is_empty() && size + added > limit {
            parts.push(vec![row]);
            size = fixed + row.len();
        } else {
            current.push(row);
            size += added;
        }
    }
    let single = parts.len() == 1;
    let file = |(number, part): (usize, Vec<&str>)| {
        let name = if single { format!("{stem}.{extension}") } else { format!("{stem}_{}.{extension}", number + 1) };
        (name, format!("{header}{}{footer}", part.join(joiner)).into_bytes())
    };
    parts.into_iter().enumerate().map(file).collect()
}

/// Groups files, in order, into messages that each stay within `limit` bytes in total.
pub fn batch_files(files: Vec<File>, limit: usize) -> Vec<Vec<File>> {
    let mut batches: Vec<Vec<File>> = vec![];
    let mut size = 0;
    for file in files {
        match batches.last_mut() {
            Some(batch) if size + file.1.len() <= limit => {
                size += file.1.len();
                batch.push(file);
            }
            _ => {
                size = file.1.len();
                batches.push(vec![file]);
            }
        }
    }
    batches
}

/// The results files (a readable .txt report, a .csv and a .json of every online server) as one batch per message,
/// each within `limit` bytes.
fn result_files(populated: &[&Server], empty: &[&Server], places: &Places, limit: usize) -> Vec<Vec<File>> {
    let mut text = Vec::new();
    if !populated.is_empty() {
        text.push(format!("Servers with Players ({}):\n", populated.len()));
        text.extend(populated.iter().map(|r| places.file_entry(r)));
        text.push("\n".to_string());
    }
    if !empty.is_empty() {
        text.push(format!("Online (Empty) Servers ({}):\n", empty.len()));
        text.extend(empty.iter().map(|r| places.file_entry(r)));
    }
    let rows: Vec<Row> = populated.iter().chain(empty).map(|r| places.row(r)).collect();
    let csv: Vec<String> = rows.iter().map(Row::csv).collect();
    let json: Vec<String> = rows.iter().filter_map(|row| serde_json::to_string(row).ok()).collect();
    let mut files = split_rows(("scan_results", "txt"), "", &text, limit, "", "");
    files.extend(split_rows(("scan_results", "csv"), HEADER, &csv, limit, "", ""));
    files.extend(split_rows(("scan_results", "json"), "[\n", &json, limit, ",\n", "\n]\n"));
    batch_files(files, limit)
}

/// The results' speed line: servers checked per second, timed only while pinging and asking the API. When both phases
/// ran, each one's own rate is shown too (the API phase is capped at 5 a second, shared by all scans, so it sets the
/// pace). The phases are (servers checked, seconds). Empty when there's nothing to show.
pub fn speed_text(direct: Option<(i64, f64)>, api: Option<(i64, f64)>) -> String {
    let timed = |phase: Option<(i64, f64)>| phase.filter(|(_, seconds)| *seconds > 0.0);
    let rate = |(count, seconds)| count as f64 / seconds;
    match (timed(direct), timed(api)) {
        (None, None) => String::new(),
        // Every server goes through the first phase that ran
        (Some(d), Some(a)) => format!(
            "⚡ **Speed:** {:.2} IPs/sec (direct {:.2}/s · API {:.2}/s)",
            rate((d.0, d.1 + a.1)),
            rate(d),
            rate(a)
        ),
        (Some(d), None) => format!("⚡ **Speed:** {:.2} IPs/sec", rate(d)),
        (None, Some(a)) => format!("⚡ **Speed:** {:.2} IPs/sec (API)", rate(a)),
    }
}

/// How a scan ended, for its results message.
#[derive(Default)]
pub struct Ending {
    pub stopped: bool,
    /// Stopped because the bot is restarting, and it can't be resumed
    pub restart: bool,
    pub vpn_was_down: bool,
    /// With api:off: servers that didn't answer a direct ping
    pub not_retried: usize,
}

/// The results as messages: one with everything when it's short, else a summary with everything in files.
pub fn results_messages(job: &Job, ending: &Ending, limit: usize) -> Vec<Message> {
    let places = Places { locations: &job.locations, networks: &job.networks };
    let mut populated: Vec<&Server> = job.results.values().filter(|r| r.players > 0).collect();
    populated.sort_by_key(|r| std::cmp::Reverse(r.players));
    let empty: Vec<&Server> = job.results.values().filter(|r| r.players == 0).collect();

    let mut summary = if job.error {
        "⚠️ **Scan failed** — partial results"
    } else if ending.stopped {
        "🛑 **Scan stopped** — partial results"
    } else {
        "📊 **Scan Complete!**"
    }
    .to_string();
    if job.edition != Edition::Java {
        summary += &format!(" ({})", job.edition.label());
    }
    if job.parts > 1 {
        let place = if job.source.description.is_empty() { "" } else { &format!("{}, ", job.source.description) };
        summary += &format!(" (campaign: {place}{} parts", job.parts);
        if ending.stopped {
            summary += &format!(", stopped in part {}/{}", job.cursor.part + 1, job.parts);
        }
        summary.push(')');
    }
    summary += &format!(" · {}", job.owner_mention); // Several people may be scanning in the same channel
    let seconds = job.elapsed as u64;
    let hours = if seconds >= 3600 { format!("{}h ", seconds / 3600) } else { String::new() };
    summary += &format!(
        "\n🟢 {} with players · ⚪ {} empty · 🔎 {} IPs\n⏱️ **Time:** {hours}{}m {}s",
        populated.len(),
        empty.len(),
        job.total,
        seconds % 3600 / 60,
        seconds % 60
    );
    if job.resumed > 0 {
        let times = if job.resumed == 1 { "once".to_string() } else { format!("{} times", job.resumed) };
        summary += &format!(" (resumed {times} after the bot restarted)");
    }
    let speed = speed_text(job.timings.direct, job.timings.api);
    if !speed.is_empty() && !ending.stopped {
        summary += &format!("\n{speed}");
    }
    if ending.not_retried > 0 {
        let was = if ending.not_retried == 1 { "wasn't" } else { "weren't" };
        summary +=
            &format!("\nℹ️ {} didn't answer a direct ping and {was} retried through the API", ending.not_retried);
    }
    if job.unchecked > 0 {
        let services = if job.edition == Edition::Java { "mcstatus.io and mcsrvstat.us" } else { "mcstatus.io" };
        summary += &format!(
            "\n❔ {} couldn't be checked: {services} didn't answer, so they aren't counted as offline",
            job.unchecked
        );
    }
    if !job.blocked.is_empty() {
        summary +=
            &format!("\n🚫 {} name(s) pointed at private or local addresses and were skipped", job.blocked.len());
    }
    if ending.vpn_was_down {
        summary += "\n⚠️ The VPN was down: every server was checked through the API only";
    }
    if job.error {
        summary += "\n⚠️ The bot hit an error and stopped the scan early (details are in its log).";
    }
    if ending.restart {
        summary += "\n🔄 The bot is restarting (usually for an update), so the rest of the list wasn't checked. \
                    Scan it again in a minute.";
    }

    if job.results.is_empty() {
        return vec![format!("❌ No working servers found.\n{summary}").into()];
    }

    let mut lines = Vec::new();
    if !populated.is_empty() {
        lines.push(format!("**🟢 Servers with Players ({}):**", populated.len()));
        lines.extend(populated.iter().map(|r| places.chat_entry(r)));
        lines.push(String::new());
    }
    if !empty.is_empty() {
        lines.push(format!("**⚪ Online (Empty) Servers ({}):**", empty.len()));
        lines.extend(empty.iter().map(|r| places.chat_entry(r)));
    }
    let everything = format!("{summary}\n\n{}", lines.join("\n"));
    if everything.chars().count() <= INLINE_LIMIT {
        return vec![everything.into()];
    }

    // Too long for one message: summary + top servers in chat, everything in files
    if !populated.is_empty() {
        summary += "\n\n**Top servers:**";
        for r in populated.iter().take(10) {
            summary += &format!("\n{} **{}** | {}/{}", places.flag(r), escape_markdown(&r.ip), r.players, r.max);
        }
    }
    summary += "\n\n📎 Full results are in the attached files.";
    let batches = result_files(&populated, &empty, &places, limit);
    if batches.len() > 1 {
        summary += &format!(" They're too big for one message, so they come in {}.", batches.len());
    }
    with_files(truncate(&summary), batches, "Results")
}

/// The first batch of files goes with the text, the others in messages of their own.
fn with_files(text: String, batches: Vec<Vec<File>>, what: &str) -> Vec<Message> {
    let total = batches.len();
    let mut text = Some(text);
    let message = |(i, files)| Message {
        text: text.take().unwrap_or_else(|| format!("📎 {what}, continued ({}/{total})", i + 1)),
        files,
    };
    batches.into_iter().enumerate().map(message).collect()
}

// --- /diff ---

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Change {
    New,
    Gone,
    Changed,
    Unchanged,
}

impl Change {
    const ALL: [(Self, &str, &str); 4] = [
        (Self::New, "🆕", "new"),
        (Self::Gone, "💤", "gone"),
        (Self::Changed, "🔁", "changed"),
        (Self::Unchanged, "⚪", "unchanged"),
    ];

    fn mark(self) -> &'static str {
        Self::ALL[self as usize].1
    }

    fn name(self) -> &'static str {
        Self::ALL[self as usize].2
    }
}

struct DiffRow<'a> {
    entry: &'a str,
    change: Change,
    before: Option<&'a Server>,
    after: Option<&'a Server>,
}

impl DiffRow<'_> {
    fn delta(&self) -> i64 {
        self.after.map_or(0, |r| r.players) - self.before.map_or(0, |r| r.players)
    }
}

/// Which scan: "<time> (asn:AS8400, 412 online of 823,420)".
fn scan_label(job: &Job) -> String {
    let what = match job.source.kind {
        SourceKind::Rescan => "rescan",
        _ if job.source.description.is_empty() => "scan",
        _ => &job.source.description,
    };
    let stopped = if job.status == JobStatus::Stopped { ", stopped early" } else { "" };
    format!("{} ({what}, {} online of {}{stopped})", job.discord_time(), job.results.len(), commas(job.total))
}

/// /diff's messages: what changed between two scans, with every server in diff.csv.
pub fn diff_messages(newer: &Job, older: &Job, limit: usize) -> Vec<Message> {
    let entries = newer.results.keys().chain(older.results.keys().filter(|key| !newer.results.contains_key(*key)));
    let mut rows: Vec<DiffRow> = entries
        .map(|entry| {
            let (before, after) = (older.results.get(entry), newer.results.get(entry));
            let change = match (before, after) {
                (None, _) => Change::New,
                (_, None) => Change::Gone,
                (Some(b), Some(a)) if b.players != a.players => Change::Changed,
                _ => Change::Unchanged,
            };
            DiffRow { entry, change, before, after }
        })
        .collect();
    rows.sort_by_key(|r| (r.change, -r.after.or(r.before).map_or(0, |s| s.players)));

    let counts = Change::ALL
        .map(|(change, mark, name)| format!("{mark} {} {name}", rows.iter().filter(|r| r.change == change).count()));
    let mut lines = vec![
        format!("📊 **Diff** · {}", newer.owner_mention),
        format!("**Newer:** {}", scan_label(newer)),
        format!("**Older:** {}", scan_label(older)),
        counts.join(" · "),
    ];
    let stopped = match (newer.status == JobStatus::Stopped, older.status == JobStatus::Stopped) {
        (true, true) => Some("Both scans were"),
        (true, false) => Some("The newer scan was"),
        (false, true) => Some("The older scan was"),
        _ => None,
    };
    lines.extend(stopped.map(|which| format!("⚠️ {which} stopped early, so the comparison is partial.")));
    if newer.source.parent.as_ref() != Some(&older.id) && newer.source.description != older.source.description {
        lines.push(
            "ℹ️ The two scans had different lists, so \"gone\" also counts servers the newer scan didn't check."
                .to_string(),
        );
    }
    let mut moved: Vec<&DiffRow> = rows.iter().filter(|r| r.change != Change::Unchanged).collect();
    moved.sort_by_key(|r| std::cmp::Reverse(r.delta().abs()));
    if !moved.is_empty() {
        lines.push("\n**Biggest player changes:**".to_string());
        let players = |server: Option<&Server>| server.map_or("—".to_string(), |r| r.players.to_string());
        lines.extend(moved.iter().take(10).map(|r| {
            format!(
                "{} **{}** {} → {} ({:+})",
                r.change.mark(),
                escape_markdown(r.entry),
                players(r.before),
                players(r.after),
                r.delta()
            )
        }));
    }

    let csv: Vec<String> =
        rows.iter()
            .filter_map(|r| {
                let latest = r.after.or(r.before)?;
                let country = latest.address.as_ref().and_then(|ip| {
                    newer.locations.get(ip).filter(|c| !c.is_empty()).or_else(|| older.locations.get(ip))
                });
                Some(csv_line(&[
                    cell(r.entry),
                    cell(r.change.name()),
                    cell(r.before.map(|s| s.players)),
                    cell(r.after.map(|s| s.players)),
                    cell(latest.max),
                    cell(&latest.version),
                    cell(country),
                ]))
            })
            .collect();
    let header = "ip,change,players_before,players_after,max,version,country\r\n";
    let files = split_rows(("diff", "csv"), header, &csv, limit, "", "");
    with_files(truncate(&lines.join("\n")), batch_files(files, limit), "Diff")
}
