//! Pings Minecraft servers, over the Java status protocol and Bedrock's RakNet ping.
//!
//! The bot calls `ping()` itself when there's no VPN. With the VPN, `scanbot pinger` runs inside the VPN container, so
//! the pings are the only thing that leaves through the tunnel. It only ever gets IP addresses: the bot looks names up
//! (through Quad9) and checks them first.
use std::io;
use std::net::{Ipv4Addr, SocketAddr};
use std::sync::LazyLock;
use std::time::Duration;

use axum::Router;
use axum::http::StatusCode;
use axum::routing::{get, post};
use regex::Regex;
use serde::Serialize;
use serde_json::{Value, json};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpSocket, TcpStream, UdpSocket};
use tokio::time::{Instant, timeout};
use tracing::info;

use crate::targets::{Edition, is_public};

pub const MAX_TIMEOUT: f64 = 10.0; // Seconds; the bot asks for its DIRECT_TIMEOUT
const PINGER_PORT: u16 = 8765;
const BACKLOG: u32 = 1024; // Connections waiting to be accepted: the bot opens up to DIRECT_CONCURRENCY_TOTAL at once
const OPEN_FILES: u64 = 65536; // What the pinger asks for: every ping in flight holds two sockets
const MAX_STATUS_BYTES: usize = 1 << 20; // A status with a big icon and mod list is far smaller

/// What a server says about itself. Fields it didn't report are None.
#[derive(Clone, Debug, Default, PartialEq, Serialize)]
pub struct Status {
    pub players: i64,
    pub max: i64,
    pub names: Vec<String>,
    pub version: Option<String>,
    pub motd: String,
    /// Milliseconds
    pub latency: Option<f64>,
    pub protocol: Option<i64>,
    pub secure_chat: Option<bool>,
    pub modded: Option<bool>,
    pub mod_count: Option<u64>,
    pub gamemode: Option<String>,
    pub map: Option<String>,
    pub brand: Option<String>,
}

/// A player count as a whole number, 0 if it's missing or not a number. Some servers send -1 to hide their counts;
/// that's shown as 0 too, so the server is listed with the empty ones instead of in no list at all.
pub fn count(value: &Value) -> i64 {
    let number = match value {
        Value::Number(n) => n.as_i64().or_else(|| n.as_f64().map(|f| f as i64)),
        Value::String(s) => s.trim().parse().ok(),
        _ => None,
    };
    number.unwrap_or(0).max(0)
}

pub fn text(value: &Value) -> Option<String> {
    value.as_str().filter(|s| !s.is_empty()).map(String::from)
}

impl Status {
    /// The pinger's answer, with fields of the wrong type dropped: the pinger may be an older or newer version.
    pub fn from_pinger(data: &Value) -> Option<Self> {
        if data["online"] != true {
            return None;
        }
        Some(Self {
            players: count(&data["players"]),
            max: count(&data["max"]),
            names: data["names"].as_array().into_iter().flatten().filter_map(text).collect(),
            version: text(&data["version"]),
            motd: data["motd"].as_str().unwrap_or_default().to_string(),
            latency: data["latency"].as_f64(),
            protocol: data["protocol"].as_i64(),
            secure_chat: data["secure_chat"].as_bool(),
            modded: data["modded"].as_bool(),
            mod_count: data["mod_count"].as_u64(),
            gamemode: text(&data["gamemode"]),
            map: text(&data["map"]),
            brand: text(&data["brand"]),
        })
    }

    /// A Java server's status JSON. None if it lacks what every server sends: a version and player counts.
    pub fn from_java(data: &Value) -> Option<Self> {
        let (players, version) = (&data["players"], &data["version"]);
        let (online, max) = (players.get("online")?, players.get("max")?);
        let mods = ["forgeData", "modinfo"].iter().map(|key| &data[key]).find(|v| v.is_object()).map(mod_count);
        Some(Self {
            players: count(online),
            max: count(max),
            names: players["sample"].as_array().into_iter().flatten().filter_map(|p| text(&p["name"])).collect(),
            version: text(version.get("name")?),
            motd: plain_motd(&data["description"]),
            protocol: version["protocol"].as_i64(),
            secure_chat: data["enforcesSecureChat"].as_bool(),
            modded: Some(mods.is_some() || data["isModded"] == true), // NeoForge sends isModded
            mod_count: mods.flatten(),
            ..Default::default()
        })
    }

    /// A Bedrock server's answer: a packet whose text is "MCPE;motd;protocol;version;players;max;id;map;gamemode;...".
    pub fn from_bedrock(packet: &[u8]) -> Option<Self> {
        let length = u16::from_be_bytes(packet.get(33..35)?.try_into().ok()?) as usize;
        let text = std::str::from_utf8(&packet[35..packet.len().min(35 + length)]).ok()?;
        let fields: Vec<&str> = text.split(';').collect();
        let number = |i: usize| fields.get(i)?.trim().parse::<i64>().ok();
        let field = |i: usize| fields.get(i).map(|s| s.to_string());
        Some(Self {
            players: number(4)?.max(0),
            max: number(5)?.max(0),
            version: field(3),
            motd: strip_codes(fields.get(1)?),
            protocol: Some(number(2)?),
            gamemode: field(8),
            map: field(7),
            brand: field(0),
            ..Default::default()
        })
    }
}

/// How many mods a Forge server lists. Newer versions pack the list into a string, 15 bits to a character: two
/// characters with its size, then a flag byte and the number of mods.
fn mod_count(forge: &Value) -> Option<u64> {
    if let Some(packed) = forge["d"].as_str() {
        let mut chars = packed.chars().skip(2).map(u32::from);
        let bits = chars.next()? | chars.next()? << 15;
        return Some(u64::from((bits >> 8 & 0xff) << 8 | bits >> 16 & 0xff));
    }
    ["mods", "modList"].iter().find_map(|key| forge[key].as_array()).map(|mods| mods.len() as u64)
}

/// Without the § and & colour and formatting codes.
fn strip_codes(text: &str) -> String {
    static CODES: LazyLock<Regex> = LazyLock::new(|| Regex::new("[§&][0-9A-Za-z]").unwrap());
    CODES.replace_all(text, "").into_owned()
}

/// A MOTD as plain text. It's a string, or a tree of components with `text` and `extra`.
fn plain_motd(motd: &Value) -> String {
    match motd {
        Value::String(s) => strip_codes(s),
        Value::Array(parts) => parts.iter().map(plain_motd).collect(),
        Value::Object(part) => ["text", "extra"].iter().filter_map(|key| part.get(*key)).map(plain_motd).collect(),
        _ => String::new(),
    }
}

/// Pings ip:port once. None if it doesn't answer (or not with a Minecraft status).
pub async fn ping(ip: Ipv4Addr, port: u16, edition: Edition, wait: Duration) -> Option<Status> {
    let result = match edition {
        Edition::Java => ping_java((ip, port).into(), wait).await,
        Edition::Bedrock => ping_bedrock((ip, port).into(), wait).await,
    };
    let (status, latency) = result.ok()?;
    let latency = Some((latency.as_secs_f64() * 10_000.0).round() / 10.0);
    status.map(|status| Status { latency, ..status })
}

fn varint(mut n: u32, out: &mut Vec<u8>) {
    while n >= 0x80 {
        out.push(n as u8 | 0x80);
        n >>= 7;
    }
    out.push(n as u8);
}

async fn read_varint(stream: &mut (impl AsyncReadExt + Unpin)) -> io::Result<usize> {
    let mut n = 0;
    for shift in (0..35).step_by(7) {
        let byte = stream.read_u8().await?;
        n |= ((byte & 0x7f) as usize) << shift;
        if byte & 0x80 == 0 {
            return Ok(n);
        }
    }
    Err(io::ErrorKind::InvalidData.into())
}

async fn ping_java(address: SocketAddr, wait: Duration) -> io::Result<(Option<Status>, Duration)> {
    let mut stream = timeout(wait, TcpStream::connect(address)).await??;
    let host = address.ip().to_string();
    // Handshake: packet 0, protocol version 47 (servers answer any), host, port, next state 1 (status)
    let mut handshake = vec![0, 47];
    varint(host.len() as u32, &mut handshake);
    handshake.extend(host.as_bytes());
    handshake.extend(address.port().to_be_bytes());
    handshake.push(1);
    let mut packet = Vec::new();
    varint(handshake.len() as u32, &mut packet);
    packet.extend(handshake);
    packet.extend([1, 0]); // The status request: a packet with nothing but its number
    timeout(wait, stream.write_all(&packet)).await??;

    let sent = Instant::now();
    let body = timeout(wait, async {
        let mut stream = tokio::io::BufReader::new(&mut stream);
        let size = read_varint(&mut stream).await?;
        if size > MAX_STATUS_BYTES {
            return Err(io::ErrorKind::InvalidData.into());
        }
        let mut body = vec![0; size];
        stream.read_exact(&mut body).await?;
        io::Result::Ok(body)
    })
    .await??;
    let latency = sent.elapsed();
    let mut body = &body[..];
    let (packet_number, length) = (read_varint(&mut body).await?, read_varint(&mut body).await?);
    if packet_number != 0 || length > body.len() {
        return Err(io::ErrorKind::InvalidData.into());
    }
    let data: Value = serde_json::from_slice(&body[..length])?;
    Ok((Status::from_java(&data), latency))
}

/// See https://minecraft.wiki/w/RakNet#Unconnected_Ping
const BEDROCK_PING: &[u8] =
    b"\x01\0\0\0\0\0\0\0\0\x00\xff\xff\x00\xfe\xfe\xfe\xfe\xfd\xfd\xfd\xfd\x12\x34\x56\x78\0\0\0\0\0\0\0\0";

async fn ping_bedrock(address: SocketAddr, wait: Duration) -> io::Result<(Option<Status>, Duration)> {
    let socket = UdpSocket::bind((Ipv4Addr::UNSPECIFIED, 0)).await?;
    socket.connect(address).await?; // Only answers from this address are received
    let sent = Instant::now();
    socket.send(BEDROCK_PING).await?;
    let mut packet = [0; 2048];
    let size = timeout(wait, socket.recv(&mut packet)).await??;
    Ok((Status::from_bedrock(&packet[..size]), sent.elapsed()))
}

// --- The pinger in the VPN container ---

/// Checks a /ping request. Checked no matter who sent it: only public addresses are ever pinged.
fn parse_request(data: &Value) -> Result<(Ipv4Addr, u16, Edition, Duration), &'static str> {
    let edition = data["edition"].as_str().and_then(Edition::parse).ok_or("edition must be java or bedrock")?;
    let ip = data["ip"].as_str().and_then(|ip| ip.parse().ok()).ok_or("ip must be an IPv4 address")?;
    if !is_public(ip) {
        return Err("only public addresses are pinged");
    }
    let port = data["port"].as_u64().and_then(|p| u16::try_from(p).ok()).filter(|p| *p > 0);
    let port = port.ok_or("port must be 1-65535")?;
    let wait = data.get("timeout").map_or(Some(3.0), Value::as_f64).filter(|t| *t > 0.0 && *t <= MAX_TIMEOUT);
    let wait = wait.ok_or("timeout must be between 0 and 10 seconds")?;
    Ok((ip, port, edition, Duration::from_secs_f64(wait)))
}

async fn handle_ping(body: String) -> (StatusCode, axum::Json<Value>) {
    let request = serde_json::from_str(&body).map_err(|_| "expected a JSON object");
    let (ip, port, edition, wait) = match request.and_then(|data| parse_request(&data)) {
        Ok(request) => request,
        Err(e) => return (StatusCode::BAD_REQUEST, axum::Json(json!({"error": e}))),
    };
    let answer = match ping(ip, port, edition, wait).await {
        Some(status) => {
            let mut answer = json!(status);
            answer["online"] = true.into();
            answer
        }
        None => json!({"online": false}),
    };
    (StatusCode::OK, axum::Json(answer))
}

fn pinger_port() -> u16 {
    std::env::var("PINGER_PORT").ok().and_then(|p| p.parse().ok()).unwrap_or(PINGER_PORT)
}

pub fn pinger_app() -> Router {
    Router::new().route("/ping", post(handle_ping)).route("/health", get(|| async { "ok" }))
}

pub async fn run_pinger() -> io::Result<()> {
    let port = pinger_port();
    let files = raise_file_limit(OPEN_FILES).map_or("any number of".to_string(), |n| n.to_string());
    let socket = TcpSocket::new_v4()?;
    #[cfg(unix)] // On Windows this would let two programs share the port
    socket.set_reuseaddr(true)?;
    socket.bind((Ipv4Addr::UNSPECIFIED, port).into())?;
    let listener = socket.listen(BACKLOG)?;
    info!("Pinger listening on :{port} (pings leave through the VPN), {files} files can be open at once");
    let stop = async {
        crate::stop_signal().await;
    };
    axum::serve(listener, pinger_app()).with_graceful_shutdown(stop).await
}

/// For the container's health check: whether the pinger in this container answers.
pub async fn healthy() -> bool {
    let request = crate::net::local_client().get(format!("http://127.0.0.1:{}/health", pinger_port()));
    request.timeout(Duration::from_secs(3)).send().await.is_ok_and(|r| r.status() == 200)
}

/// Raises this process's open-file limit to `wanted`, or as far as the hard limit allows: every ping in flight holds a
/// socket. Returns the limit now, or None where there is no such limit.
#[cfg(unix)]
pub fn raise_file_limit(wanted: u64) -> Option<u64> {
    use rustix::process::{Resource, Rlimit, getrlimit, setrlimit};
    let limit = getrlimit(Resource::Nofile);
    let soft = limit.current?;
    let target = limit.maximum.map_or(wanted, |hard| hard.min(wanted));
    let raised =
        target > soft && setrlimit(Resource::Nofile, Rlimit { current: Some(target), maximum: limit.maximum }).is_ok();
    Some(if raised { target } else { soft })
}

#[cfg(not(unix))]
pub fn raise_file_limit(_wanted: u64) -> Option<u64> {
    None
}
