//! Discord (its REST API and gateway), the pinger, mcstatus.io, mcsrvstat.us, RIPEstat, ip-api.com, DB-IP, Mullvad and
//! gluetun, all on one local server.
use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::time::Duration;

use axum::Router;
use axum::body::Bytes;
use axum::extract::ws::{Message, WebSocket, WebSocketUpgrade};
use axum::extract::{FromRequest, Multipart, Path, Request, State};
use axum::http::{Method, StatusCode, Uri};
use axum::response::{IntoResponse, Response};
use axum::routing::{any, get, post};
use parking_lot::Mutex;
use serde_json::{Value, json};
use serenity::all::{ClientBuilder, Guild, ShardManager};
use tokio::net::TcpListener;
use tokio::sync::broadcast;

use super::{TempDir, settings};
use crate::config::Settings;
use crate::discord::{self, Handler, intents};
use crate::jobs::JobStore;
use crate::net::Dns;
use crate::scan::{App, Services};

pub const GUILD: u64 = 10;
pub const CHANNEL: u64 = 100;
pub const THREAD: u64 = 101;
const MODERATORS: u64 = 11; // A role with Manage Messages
pub const MODERATOR: u64 = 3;
/// What the startup check pings; it always answers, unless the VPN is down
pub const PROBE: &str = "1.1.1.1";

#[derive(Clone, Debug, Default)]
pub struct Posted {
    pub channel: u64,
    pub id: u64,
    pub text: String,
    pub files: Vec<(String, Vec<u8>)>,
    /// An answer to a slash command, not a message in the channel
    pub reply: bool,
}

#[derive(Default)]
pub struct Fakes {
    pub messages: Vec<Posted>,
    pub commands: Value,
    pub activity: String,
    /// Channels that are gone, and channels the bot may not post in
    pub gone: HashSet<u64>,
    pub read_only: HashSet<u64>,
    /// Attachments: name -> content
    pub files: HashMap<String, Vec<u8>>,
    /// What the pinger answers for an address (offline if it's not here), and the pings it got
    pub servers: HashMap<String, Value>,
    pub pings: Vec<String>,
    /// Pings to these wait until they're taken out
    pub held: HashSet<String>,
    pub vpn_down: bool,
    /// "mcstatus/1.2.3.4" -> (HTTP status, answer), given in turn, the last one repeating. Offline if it's not here.
    pub answers: HashMap<String, Vec<(u16, Value)>>,
    /// Requests to anything but Discord and the pinger, as "name path?query"
    pub requests: Vec<String>,
    pub agents: HashSet<String>,
}

pub struct Fake {
    pub url: String,
    pub state: Mutex<Fakes>,
    events: broadcast::Sender<Value>,
}

type Shared = State<Arc<Fake>>;

/// An online server as the pinger reports it.
pub fn online(players: i64) -> Value {
    json!({"online": true, "players": players, "max": 20, "names": [], "version": "1.21", "motd": "hi", "latency": 12.0})
}

/// An online server as mcstatus.io reports it.
pub fn mcstatus(ip: &str, players: i64) -> Value {
    json!({"online": true, "ip_address": ip, "players": {"online": players, "max": 20, "list": []},
           "version": {"name_clean": "1.20", "protocol": 763}, "motd": {"clean": "from the API"}})
}

fn user(id: u64) -> Value {
    json!({"id": id.to_string(), "username": format!("user{id}"), "discriminator": "0", "avatar": null})
}

fn member(id: u64) -> Value {
    let roles = if id == MODERATOR { vec![MODERATORS.to_string()] } else { vec![] };
    let permissions = if id == MODERATOR { "8192" } else { "0" };
    json!({"user": user(id), "roles": roles, "joined_at": "2026-01-01T00:00:00Z", "deaf": false, "mute": false,
           "flags": 0, "permissions": permissions})
}

fn message(channel: u64, id: u64, author: u64, text: &str) -> Value {
    json!({"id": id.to_string(), "channel_id": channel.to_string(), "author": user(author), "content": text,
           "timestamp": "2026-01-01T00:00:00Z", "edited_timestamp": null, "tts": false, "mention_everyone": false,
           "mentions": [], "mention_roles": [], "attachments": [], "embeds": [], "pinned": false, "type": 0})
}

fn channel(id: u64) -> Value {
    json!({"id": id.to_string(), "type": 0, "guild_id": GUILD.to_string(), "name": "scans", "position": 0,
           "permission_overwrites": []})
}

fn guild() -> Value {
    let role = |id: u64, permissions: &str| {
        json!({"id": id.to_string(), "name": "role", "color": 0, "colors": {"primary_color": 0}, "hoist": false, "position": 0, "managed": false,
               "permissions": permissions, "mentionable": false, "flags": 0})
    };
    let mut thread = channel(THREAD);
    thread["type"] = 11.into();
    thread["parent_id"] = CHANNEL.to_string().into();
    json!({"id": GUILD.to_string(), "name": "Test", "owner_id": "99", "afk_timeout": 60, "verification_level": 0,
           "default_message_notifications": 0, "explicit_content_filter": 0,
           "roles": [role(GUILD, "3072"), role(MODERATORS, "8192")], "emojis": [], "features": [], "mfa_level": 0,
           "system_channel_flags": 0, "premium_tier": 2, "preferred_locale": "en-US", "nsfw_level": 0, "stickers": [],
           "premium_progress_bar_enabled": false, "joined_at": "2026-01-01T00:00:00Z", "large": false,
           "member_count": 3, "voice_states": [], "members": [], "channels": [channel(CHANNEL)],
           "threads": [thread], "presences": [], "stage_instances": [], "guild_scheduled_events": []})
}

impl Fake {
    pub async fn start() -> Arc<Self> {
        // serenity only logs an event it can't read, and the bot would then know no server
        serde_json::from_str::<Guild>(&guild().to_string()).expect("serenity can read the fake server");
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let fake = Arc::new(Self {
            url: format!("http://{}", listener.local_addr().unwrap()),
            state: Mutex::default(),
            events: broadcast::channel(100).0,
        });
        let app = Router::new()
            .route("/", get(gateway))
            .route("/api/v10/{*path}", any(discord_api))
            .route("/files/{name}", get(file))
            .route("/pinger/ping", post(pinger))
            .fallback(service)
            .with_state(fake.clone());
        tokio::spawn(async move { axum::serve(listener, app).await });
        fake
    }

    pub fn services(&self) -> Services {
        let at = |name: &str| format!("{}/{name}", self.url);
        Services {
            mcstatus: at("mcstatus"),
            mcsrvstat: at("mcsrvstat"),
            ip_api: at("ip-api"),
            databases: at("db-ip"),
            ripestat: at("ripestat"),
            mullvad: at("mullvad"),
            java_probes: vec![PROBE.into()],
            bedrock_probes: vec![PROBE.into()],
        }
    }

    pub fn answer(&self, name: &str, answers: &[(u16, Value)]) {
        self.state.lock().answers.insert(name.to_string(), answers.to_vec());
    }

    /// The requests to one of the services, without its name.
    pub fn asked(&self, service: &str) -> Vec<String> {
        let requests = &self.state.lock().requests;
        requests.iter().filter_map(|r| r.strip_prefix(&format!("{service}/"))).map(String::from).collect()
    }
}

async fn gateway(State(fake): Shared, upgrade: WebSocketUpgrade) -> Response {
    let events = fake.events.subscribe();
    upgrade.on_upgrade(|socket| run_gateway(fake, socket, events))
}

async fn run_gateway(fake: Arc<Fake>, mut socket: WebSocket, mut events: broadcast::Receiver<Value>) {
    let mut sequence = 0;
    let mut dispatch = |kind: &str, data: &Value| {
        sequence += 1;
        Message::text(json!({"op": 0, "s": sequence, "t": kind, "d": data}).to_string())
    };
    let hello = json!({"op": 10, "d": {"heartbeat_interval": 40_000}});
    let _ = socket.send(Message::text(hello.to_string())).await;
    loop {
        tokio::select! {
            event = events.recv() => {
                let Ok(event) = event else { return };
                let _ = socket.send(dispatch(event["t"].as_str().unwrap(), &event["d"])).await;
            }
            received = socket.recv() => {
                let Some(Ok(received)) = received else { return };
                let Ok(data) = serde_json::from_slice::<Value>(&received.into_data()) else { continue };
                match data["op"].as_u64() {
                    Some(1) => { let _ = socket.send(Message::text(r#"{"op": 11, "d": null}"#)).await; }
                    Some(2) => {
                        let mut me = user(1000);
                        me["bot"] = true.into();
                        let ready = json!({"v": 10, "user": me, "guilds": [], "session_id": "s",
                                           "resume_gateway_url": "", "application": {"id": "1000", "flags": 0}});
                        let _ = socket.send(dispatch("GUILD_CREATE", &guild())).await;
                        let _ = socket.send(dispatch("READY", &ready)).await;
                    }
                    Some(3) => {
                        let activity = data["d"]["activities"][0]["name"].as_str().unwrap_or_default();
                        fake.state.lock().activity = activity.to_string();
                    }
                    _ => {}
                }
            }
        }
    }
}

/// A request's JSON and files, whether it came as JSON or as a form.
async fn read_body(request: Request) -> (Value, Vec<(String, Vec<u8>)>) {
    let kind = request.headers().get("content-type").and_then(|v| v.to_str().ok()).unwrap_or_default();
    if !kind.starts_with("multipart/") {
        let body = Bytes::from_request(request, &()).await.unwrap();
        return (serde_json::from_slice(&body).unwrap_or_default(), vec![]);
    }
    let (mut data, mut files) = (Value::Null, vec![]);
    let mut form = Multipart::from_request(request, &()).await.unwrap();
    while let Some(field) = form.next_field().await.unwrap() {
        match field.file_name().map(String::from) {
            Some(name) => files.push((name, field.bytes().await.unwrap().to_vec())),
            None => data = serde_json::from_slice(&field.bytes().await.unwrap()).unwrap(),
        }
    }
    (data, files)
}

async fn discord_api(State(fake): Shared, method: Method, Path(path): Path<String>, request: Request) -> Response {
    let (data, files) = read_body(request).await;
    let text = || {
        let embed = &data["embeds"][0]; // The help
        format!(
            "{}{}",
            data["content"].as_str().unwrap_or_default(),
            if embed.is_null() { "".into() } else { embed.to_string() }
        )
    };
    let parts: Vec<&str> = path.split('/').collect();
    if data.get("content").is_some() {
        assert_eq!(data["allowed_mentions"]["parse"], json!([]), "a message could ping people: {data}");
    }
    let number = |i: usize| parts[i].parse::<u64>().unwrap();
    let mut state = fake.state.lock();
    let refused = |status: StatusCode| (status, axum::Json(json!({"code": 1, "message": "no"}))).into_response();
    let answer = match (method.as_str(), parts[0], parts.last().copied().unwrap()) {
        ("GET", "gateway", _) => json!({"url": "ws://unused.invalid"}),
        ("PUT", "applications", _) => {
            state.commands = data;
            json!([])
        }
        ("POST", "interactions", _) => return StatusCode::NO_CONTENT.into_response(),
        ("POST", "users", _) => {
            let id = 900 + data["recipient_id"].as_str().unwrap().parse::<u64>().unwrap();
            if state.gone.contains(&id) {
                return refused(StatusCode::FORBIDDEN);
            }
            json!({"id": id.to_string(), "type": 1, "recipients": [user(id - 900)], "last_message_id": null})
        }
        ("GET", "channels", _) if state.gone.contains(&number(1)) => return refused(StatusCode::NOT_FOUND),
        ("GET", "channels", _) => channel(number(1)),
        ("POST", "webhooks", _) | ("POST", "channels", "messages") => {
            let reply = parts[0] == "webhooks";
            let channel = if reply { CHANNEL } else { number(1) };
            if !reply && state.read_only.contains(&channel) {
                return refused(StatusCode::FORBIDDEN);
            }
            let id = 5000 + state.messages.len() as u64;
            state.messages.push(Posted { channel, id, text: text(), files, reply });
            message(channel, id, 1000, "")
        }
        ("PATCH", "channels", _) => {
            let id = number(3);
            match state.messages.iter_mut().find(|m| m.id == id) {
                Some(posted) => posted.text = text(),
                None => return refused(StatusCode::NOT_FOUND),
            }
            message(number(1), id, 1000, "")
        }
        other => panic!("the fake Discord doesn't know {other:?} {path}"),
    };
    axum::Json(answer).into_response()
}

async fn file(State(fake): Shared, Path(name): Path<String>) -> Response {
    let file = fake.state.lock().files.get(&name).cloned();
    file.map_or(StatusCode::NOT_FOUND.into_response(), IntoResponse::into_response)
}

async fn pinger(State(fake): Shared, axum::Json(request): axum::Json<Value>) -> Response {
    let ip = request["ip"].as_str().unwrap().to_string();
    let port = &request["port"];
    if ip != PROBE {
        fake.state.lock().pings.push(format!("{} {ip}:{port}", request["edition"].as_str().unwrap()));
    }
    while fake.state.lock().held.contains(&ip) {
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    let state = fake.state.lock();
    if state.vpn_down {
        return StatusCode::BAD_GATEWAY.into_response();
    }
    let offline = if ip == PROBE { online(1) } else { json!({"online": false}) };
    axum::Json(state.servers.get(&ip).cloned().unwrap_or(offline)).into_response()
}

/// Everything else answers what the test told it to.
async fn service(State(fake): Shared, uri: Uri, request: Request) -> Response {
    let agent = request.headers().get("user-agent").and_then(|v| v.to_str().ok()).unwrap_or_default().to_string();
    let key = request.headers().get("x-api-key").and_then(|v| v.to_str().ok()).map(String::from);
    let name = uri.path().trim_start_matches('/').to_string();
    let body = Bytes::from_request(request, &()).await.unwrap();
    let mut state = fake.state.lock();
    state.agents.insert(agent);
    let query = uri.query().map(|q| format!("?{q}")).unwrap_or_default();
    let key = key.map(|key| format!(" [{key}]")).unwrap_or_default();
    state.requests.push(format!("{name}{query}{key} {}", String::from_utf8_lossy(&body)).trim_end().to_string());
    let (status, answer) = match state.answers.get_mut(&name) {
        Some(answers) if answers.len() > 1 => answers.remove(0),
        Some(answers) => answers[0].clone(),
        None if name == "ip-api" => {
            let asked: Vec<Value> = serde_json::from_slice(&body).unwrap();
            let country = |q: &Value| json!({"query": q["query"], "countryCode": "RS", "as": "AS8400 Telekom Srbija"});
            (200, asked.iter().map(country).collect())
        }
        None => (200, json!({"online": false})),
    };
    let status = StatusCode::from_u16(status).unwrap();
    match answer {
        Value::String(text) => (status, text).into_response(),
        answer => (status, axum::Json(answer)).into_response(),
    }
}

/// The bot, connected to the fakes.
pub struct World {
    pub fake: Arc<Fake>,
    pub app: Arc<App>,
    pub folder: Arc<TempDir>,
    shards: Arc<ShardManager>,
}

impl World {
    /// A bot whose pings go through the (fake) pinger.
    pub async fn new() -> Self {
        Self::with(|_| {}).await
    }

    pub async fn with(change: impl FnOnce(&mut Settings)) -> Self {
        Self::connect(Fake::start().await, Arc::new(TempDir::new()), change).await
    }

    /// Starts the bot again, with the same saved scans.
    pub async fn restart(self, change: impl FnOnce(&mut Settings)) -> Self {
        self.shards.shutdown_all().await;
        Self::connect(self.fake, self.folder, change).await
    }

    pub async fn connect(fake: Arc<Fake>, folder: Arc<TempDir>, change: impl FnOnce(&mut Settings)) -> Self {
        let mut settings = settings();
        settings.pinger_url = format!("{}/pinger", fake.url);
        settings.state_dir = folder.0.join("state");
        (settings.direct_timeout, settings.api_delay, settings.mcsrvstat_delay) = (30.0, 0.001, 0.001);
        (settings.geo_delay, settings.progress_interval, settings.checkpoint_interval) = (0.0, 1, 1);
        change(&mut settings);
        let store = JobStore::open(&settings.state_dir);
        let intents = intents(settings.slash_only);
        let app = App::new(settings, fake.services(), Dns::for_tests(), store);

        let http = discord::http("token").proxy(&fake.url).ratelimiter_disabled(true).build();
        let mut client = ClientBuilder::new_with_http(http, intents).event_handler(Handler(app.clone())).await.unwrap();
        *client.ws_url.lock().await = fake.url.replace("http://", "ws://");
        let shards = client.shard_manager.clone();
        fake.state.lock().activity.clear();
        tokio::spawn(async move { client.start().await });
        let world = Self { fake, app, folder, shards };
        world.until("the bot is ready", |fakes| !fakes.activity.is_empty()).await;
        world
    }

    /// Waits until something is true, for at most 15 seconds.
    pub async fn until(&self, what: &str, check: impl Fn(&Fakes) -> bool) {
        for _ in 0..3000 {
            if check(&self.fake.state.lock()) {
                return;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        let state = self.fake.state.lock();
        let texts: Vec<&str> = state.messages.iter().map(|m| &m.text[..]).collect();
        panic!(
            "not in 15 seconds: {what}\nactivity: {}\npings: {:?}\nmessages: {texts:#?}",
            state.activity, state.pings
        );
    }

    /// Waits until every scan has ended. Its results arrive before it's saved as done, and the status is also "Idle"
    /// before a scan starts, so neither of those shows it.
    pub async fn scans_ended(&self) {
        self.until("every scan has ended", |_| self.app.registry.lock().scans.is_empty()).await;
    }

    /// Waits for a message with this text, and returns it.
    pub async fn wait(&self, text: &str) -> Posted {
        self.until(text, |fakes| fakes.messages.iter().any(|m| m.text.contains(text))).await;
        self.find(text).unwrap()
    }

    pub fn find(&self, text: &str) -> Option<Posted> {
        self.fake.state.lock().messages.iter().find(|m| m.text.contains(text)).cloned()
    }

    pub fn pings(&self) -> Vec<String> {
        let mut pings = std::mem::take(&mut self.fake.state.lock().pings);
        pings.sort();
        pings
    }

    /// Forgets the messages so far. (Messages that are edited later must stay.)
    pub fn clear(&self) {
        for message in &mut self.fake.state.lock().messages {
            message.text.clear();
        }
    }

    pub fn servers(&self, servers: &[(&str, i64)]) {
        let servers = servers.iter().map(|(ip, players)| (ip.to_string(), online(*players)));
        self.fake.state.lock().servers.extend(servers);
    }

    pub fn hold(&self, ips: &[&str]) {
        self.fake.state.lock().held.extend(ips.iter().map(|ip| ip.to_string()));
    }

    pub fn release(&self) {
        self.fake.state.lock().held.clear();
    }

    fn attachment(&self, name: &str) -> Value {
        let size = self.fake.state.lock().files[name].len();
        let url = format!("{}/files/{name}", self.fake.url);
        json!({"id": "1", "filename": name, "size": size, "url": url, "proxy_url": url})
    }

    pub fn file(&self, name: &str, content: impl Into<Vec<u8>>) {
        self.fake.state.lock().files.insert(name.to_string(), content.into());
    }

    /// Someone uses a slash command.
    pub fn slash(&self, user: u64, name: &str, options: &[(&str, &str)]) {
        let mut resolved = json!({});
        let options: Vec<Value> = options
            .iter()
            .map(|(name, value)| match *name {
                "file" => {
                    resolved["attachments"] = json!({"1": self.attachment(value)});
                    json!({"name": name, "type": 11, "value": "1"})
                }
                "user" => json!({"name": name, "type": 6, "value": value}),
                _ => json!({"name": name, "type": 3, "value": value}),
            })
            .collect();
        self.send(
            "INTERACTION_CREATE",
            json!({"id": "1", "application_id": "1000", "type": 2, "guild_id": GUILD.to_string(),
                   "data": {"id": "1", "name": name, "type": 1, "options": options, "resolved": resolved},
                   "channel_id": CHANNEL.to_string(), "member": member(user), "token": "t", "version": 1,
                   "locale": "en-US", "entitlements": [], "attachment_size_limit": 10_485_760}),
        );
    }

    /// Scans a list with /scan.
    pub fn scan(&self, user: u64, ips: &[&str], options: &[(&str, &str)]) {
        let name = format!("list{user}.txt");
        self.file(&name, ips.join("\n"));
        self.slash(user, "scan", &[&[("file", &name[..])], options].concat());
    }

    /// Someone writes a message.
    pub fn say(&self, user: u64, channel: u64, text: &str, file: Option<&str>) {
        let mut data = message(channel, 1, user, text);
        if channel < 900 {
            data["guild_id"] = GUILD.to_string().into();
            data["member"] = member(user);
        }
        data["attachments"] = file.into_iter().map(|name| self.attachment(name)).collect();
        self.send("MESSAGE_CREATE", data);
    }

    fn send(&self, kind: &str, data: Value) {
        self.fake.events.send(json!({"t": kind, "d": data})).unwrap();
    }
}
