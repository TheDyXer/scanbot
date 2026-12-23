//! The Discord side: the commands (as slash commands and with a prefix), and posting messages.
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use parking_lot::RwLock;
use serenity::all::{
    ActivityData, Attachment, Cache, ChannelId, Command, CommandDataOptionValue, CommandInteraction, CommandOptionType,
    Context, CreateAllowedMentions, CreateAttachment, CreateCommand, CreateCommandOption, CreateEmbed,
    CreateEmbedFooter, CreateInteractionResponse, CreateInteractionResponseFollowup, CreateInteractionResponseMessage,
    CreateMessage, EditMessage, EventHandler, GatewayIntents, GuildId, Http, HttpBuilder, Interaction, MessageId,
    Permissions, Ready, UserId,
};
use serenity::async_trait;
use serenity::http::HttpError;
use tracing::{error, info, warn};

use crate::config::{Settings, commas};
use crate::jobs::{Job, Source, SourceKind};
use crate::report::{self, Message};
use crate::scan::{App, Scan, StopReason};
use crate::targets::{self, Edition, Loaded, TARGET_EXAMPLES, Target, TargetKind};

const UPLOAD_LIMIT: usize = 10 * 1024 * 1024; // What Discord accepts per message, unless the server is boosted

/// The connection to Discord. Empty until the bot has logged in.
#[derive(Default)]
pub struct Gateway {
    context: RwLock<Option<Context>>,
    ready: AtomicBool,
}

impl Gateway {
    pub fn set_status(&self, text: &str) {
        if let Some(context) = &*self.context.read() {
            context.set_activity(Some(ActivityData::playing(text)));
        }
    }

    /// Where a resumed scan posts: the channel it was started in, or else a DM to its owner. An error says why neither
    /// works.
    pub async fn resume_context(&self, job: &Job) -> Result<Ctx, String> {
        let context = self.context.read().clone().ok_or("the bot isn't connected")?;
        let mut channel = job.channel_id.map(ChannelId::new);
        if let Some(id) = channel
            && context.http.get_channel(id).await.is_err()
        {
            channel = None; // Deleted, or the bot can't see it any more
        }
        let channel = match channel {
            Some(channel) => channel,
            None => {
                let problem = |e| format!("its channel is gone and its owner can't be sent a DM ({e})");
                let dm = UserId::new(job.owner_id).create_dm_channel(&context.http).await.map_err(problem)?.id;
                let text = "⏩ The channel your scan was started in is gone, or the bot can't see it any more, so it \
                            carries on here.";
                dm.say(&context.http, text).await.map_err(problem)?;
                dm
            }
        };
        let guild = job.guild_id.map(GuildId::new);
        Ok(Ctx {
            http: context.http.clone(),
            author: job.owner_id,
            author_name: job.owner_id.to_string(),
            guild: job.guild_id,
            moderator: false,
            upload_limit: upload_limit(&context.cache, guild),
            channel,
            reply: Reply::Dm,
        })
    }
}

/// How a command is answered.
enum Reply {
    /// A slash command, already deferred
    Interaction(Box<CommandInteraction>),
    /// A command with a prefix ("!")
    Message(String),
    /// No command: a scan resumed after a restart. What can't be posted in the channel goes to its owner's DMs.
    Dm,
}

/// A message the bot posted.
#[derive(Clone, Copy)]
pub struct Posted {
    channel: ChannelId,
    pub id: MessageId,
}

/// Who asked for something, and where to answer.
pub struct Ctx {
    http: Arc<Http>,
    pub author: u64,
    pub author_name: String,
    pub guild: Option<u64>,
    /// Manage Messages in a server lets someone stop other people's scans there
    pub moderator: bool,
    /// How many bytes the bot may upload in one message here
    pub upload_limit: usize,
    channel: ChannelId,
    reply: Reply,
}

/// The server's limit (higher if it's boosted), minus headroom.
pub fn upload_limit(cache: &Cache, guild: Option<GuildId>) -> usize {
    let tier = guild.and_then(|id| cache.guild(id).map(|guild| u8::from(guild.premium_tier)));
    let limit = match tier {
        Some(2) => 50 * 1024 * 1024,
        Some(3) => 100 * 1024 * 1024,
        _ => UPLOAD_LIMIT,
    };
    limit / 10 * 9
}

fn attachments(message: &Message) -> Vec<CreateAttachment> {
    message.files.iter().map(|(name, data)| CreateAttachment::bytes(data.clone(), name)).collect()
}

impl Ctx {
    async fn post_in(&self, channel: ChannelId, message: &Message) -> serenity::Result<Posted> {
        let builder = CreateMessage::new().content(&message.text).files(attachments(message));
        let sent = channel.send_message(&self.http, builder).await?;
        Ok(Posted { channel: sent.channel_id, id: sent.id })
    }

    async fn answer(&self, message: &Message) -> serenity::Result<Posted> {
        match &self.reply {
            Reply::Interaction(command) => {
                let builder =
                    CreateInteractionResponseFollowup::new().content(&message.text).files(attachments(message));
                let sent = command.create_followup(&self.http, builder).await?;
                Ok(Posted { channel: sent.channel_id, id: sent.id })
            }
            Reply::Message(_) => self.post_in(self.channel, message).await,
            Reply::Dm => {
                let dm = UserId::new(self.author).create_dm_channel(&self.http).await?;
                self.post_in(dm.id, message).await
            }
        }
    }

    /// Answers the command.
    pub async fn send(&self, message: impl Into<Message>) {
        if let Err(e) = self.answer(&message.into()).await {
            warn!("Couldn't answer {}: {e}", self.author_name);
        }
    }

    /// Posts to the channel itself instead of replying to the interaction. A slash command's reply stops working 15
    /// minutes after it was used, and a big scan can take longer than that. Falls back to replying if the bot isn't
    /// allowed to post in the channel.
    pub async fn post(&self, message: Message) -> Option<Posted> {
        let result = match self.post_in(self.channel, &message).await {
            Err(serenity::Error::Http(HttpError::UnsuccessfulRequest(e))) if e.status_code == 403 => {
                self.answer(&message).await
            }
            result => result,
        };
        result.inspect_err(|e| warn!("Couldn't post in channel {}: {e}; message lost", self.channel)).ok()
    }

    /// Answers the command, or posts in the channel if it's too `late` for that.
    pub async fn tell(&self, text: impl Into<Message>, late: bool) {
        if late {
            self.post(text.into()).await;
        } else {
            self.send(text).await;
        }
    }

    pub async fn edit(&self, message: Posted, text: &str) {
        let builder = EditMessage::new().content(text);
        if let Err(e) = message.channel.edit_message(&self.http, message.id, builder).await {
            warn!("Could not update progress message: {e}");
        }
    }

    /// Edits a message from before a restart. It may be gone, or in a channel the scan no longer posts to.
    pub async fn edit_in_channel(&self, message: u64, text: &str) {
        let builder = EditMessage::new().content(text);
        let _ = self.channel.edit_message(&self.http, MessageId::new(message), builder).await;
    }
}

impl From<&str> for Message {
    fn from(text: &str) -> Self {
        text.to_string().into()
    }
}

// --- Commands ---

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ApiOption {
    On,
    Off,
    /// On for a scan, off for a campaign; for a rescan, as last time
    Auto,
}

impl ApiOption {
    fn parse(text: &str) -> Option<Self> {
        match text {
            "on" => Some(Self::On),
            "off" => Some(Self::Off),
            "auto" => Some(Self::Auto),
            _ => None,
        }
    }

    fn name(self) -> &'static str {
        match self {
            Self::On => "on",
            Self::Off => "off",
            Self::Auto => "auto",
        }
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct ScanOptions {
    pub target: Option<Target>,
    pub edition: Edition,
    pub api: ApiOption,
    /// Start a campaign, after its preview
    pub confirm: bool,
}

#[derive(Clone, Debug, PartialEq)]
pub enum Request {
    Help,
    Scan(ScanOptions),
    Rescan(Option<Edition>, ApiOption),
    Diff,
    StopOwn,
    StopAll,
    /// Someone's scan, by ID or by name
    StopUser(String),
}

const BAD_API: &str = "❌ The API option must be `on`, `off` or `auto`, for example `!scan java off`.";

impl Request {
    /// A command with a prefix: what comes after the "!". None if it isn't one of the bot's; an error is the reply.
    pub fn from_text(text: &str) -> Option<Result<Self, &'static str>> {
        let (name, rest) = text.split_once(char::is_whitespace).unwrap_or((text, ""));
        let mut words = rest.split_whitespace().peekable();
        let api = |word: Option<&str>| word.map_or(Some(ApiOption::Auto), ApiOption::parse).ok_or(BAD_API);
        Some(match name {
            "help" => Ok(Self::Help),
            "diff" => Ok(Self::Diff),
            "scan" | "check" => {
                // A word that isn't a target is left for the edition (`!scan bedrock`)
                let target = words.peek().and_then(|word| Target::parse(word));
                if target.is_some() {
                    words.next();
                }
                let edition = match words.next() {
                    None => Ok(Edition::Java),
                    Some(word) if word.eq_ignore_ascii_case("yes") => Err(
                        "❌ With `!scan`, `yes` comes after the edition and the API option: `!scan asn:AS8400 java auto \
                         yes`.",
                    ),
                    Some(word) => Edition::parse(word)
                        .ok_or("❌ The edition must be `java` or `bedrock`, for example `!scan bedrock`."),
                };
                edition.and_then(|edition| {
                    let api = api(words.next())?;
                    Ok(Self::Scan(ScanOptions { target, edition, api, confirm: words.next() == Some("yes") }))
                })
            }
            "rescan" => {
                let edition = words.peek().and_then(|word| Edition::parse(word));
                if edition.is_some() {
                    words.next();
                }
                api(words.next()).map(|api| Self::Rescan(edition, api))
            }
            "stop" => Ok(match rest.trim() {
                "" => Self::StopOwn,
                "all" => Self::StopAll,
                user => Self::StopUser(user.trim_matches(['<', '@', '!', '>']).to_string()),
            }),
            _ => return None,
        })
    }

    /// A slash command, and the file attached to it.
    fn from_command(command: &CommandInteraction) -> Option<(Self, Option<Attachment>)> {
        let option = |name: &str| command.data.options.iter().find(|o| o.name == name).map(|o| &o.value);
        let text = |name| option(name).and_then(CommandDataOptionValue::as_str);
        let edition = text("edition").and_then(Edition::parse);
        let api = text("api").and_then(ApiOption::parse).unwrap_or(ApiOption::Auto);
        let mut file = None;
        let request = match command.data.name.as_str() {
            "help" => Self::Help,
            "diff" => Self::Diff,
            "rescan" => Self::Rescan(edition, api),
            "scan" => {
                file = option("file")
                    .and_then(CommandDataOptionValue::as_attachment_id)
                    .and_then(|id| command.data.resolved.attachments.get(&id).cloned());
                Self::Scan(ScanOptions {
                    target: text("target").map(|text| Target::parse(text).unwrap_or_else(|| Target::invalid(text))),
                    edition: edition.unwrap_or(Edition::Java),
                    api,
                    confirm: text("confirm") == Some("yes"),
                })
            }
            "stop" => match option("user").and_then(CommandDataOptionValue::as_user_id) {
                _ if text("all").is_some() => Self::StopAll,
                Some(user) => Self::StopUser(user.to_string()),
                None => Self::StopOwn,
            },
            _ => return None,
        };
        Some((request, file))
    }
}

/// The slash commands, as Discord shows them.
pub fn slash_commands() -> Vec<CreateCommand> {
    let choice = |name: &str, description: &str, choices: &[&str]| {
        let option = CreateCommandOption::new(CommandOptionType::String, name, description);
        choices.iter().fold(option, |option, choice| option.add_string_choice(*choice, *choice))
    };
    let command = |name: &str, description: &str| CreateCommand::new(name).description(description);
    vec![
        command("help", "Show the commands and how to use them"),
        command("stop", "Stop your scan. Moderators can stop someone else's, or all of them")
            .add_option(choice("all", "Moderators: stop every scan in this server", &["all"]))
            .add_option(CreateCommandOption::new(
                CommandOptionType::User,
                "user",
                "Moderators: stop this person's scan",
            )),
        command("scan", "Check Minecraft servers from a .txt file, an AS number, a country or an IP range")
            .add_option(CreateCommandOption::new(
                CommandOptionType::Attachment,
                "file",
                "A .txt file with one IP, hostname or IP range per line",
            ))
            .add_option(choice("target", "Instead of a file: asn:AS8400, country:RS or cidr:1.2.3.0/24", &[]))
            .add_option(choice("edition", "Minecraft edition of the servers (default: java)", &["java", "bedrock"]))
            .add_option(choice(
                "api",
                "off: no mcstatus.io retry for servers that don't answer a direct ping (auto: on, off for a campaign)",
                &["on", "off", "auto"],
            ))
            .add_option(choice(
                "confirm",
                "yes: start a campaign (a list or target bigger than one scan) after its preview",
                &["yes"],
            )),
        command("rescan", "Check again the servers your last scan found online")
            .add_option(choice(
                "edition",
                "Rescan your last scan of this edition (default: your last scan)",
                &["java", "bedrock"],
            ))
            .add_option(choice(
                "api",
                "off: no mcstatus.io retry for servers that don't answer a direct ping (auto: as last time)",
                &["on", "off", "auto"],
            )),
        command("diff", "Compare your last two scans: which servers are new, gone or changed"),
    ]
}

fn help_embed(settings: &Settings) -> CreateEmbed {
    let (max_ips, cap) = (settings.max_ips, settings.campaign_cap());
    let campaign_slots = match settings.max_campaigns {
        1 => "Only one campaign runs at a time; others wait in the queue while normal scans go on.".to_string(),
        max => format!("At most {max} campaigns run at a time; others wait in the queue while normal scans go on."),
    };
    let campaigns = if cap > max_ips {
        format!(
            "A list or target with up to {} addresses runs as a campaign: in parts of {}, one after another, with one \
             result at the end. `/scan` first shows how long it may take; run it again with `confirm:yes` to start \
             (`!scan asn:AS8400 java auto yes`). {campaign_slots}",
            commas(cap),
            commas(max_ips)
        )
    } else {
        "Campaigns are switched off on this bot.".to_string()
    };
    let fields = [
        (
            "/scan [file] [target] [edition] [api] [confirm]  (or !scan [target] [edition] [api] [yes])".to_string(),
            format!(
                "Scans a list of Minecraft server IPs from a `.txt` file: one IP, hostname or range (`1.2.3.0/24`, \
                 `1.2.3.10-1.2.3.20`, `1.2.3.*`) per line. `edition` is `java` (default) or `bedrock`.\nInstead of a \
                 file, `target:` scans an AS number's or a country's addresses, or a range: {TARGET_EXAMPLES} (`!scan \
                 asn:AS8400 bedrock`). At most {max_ips} addresses.\n`api` is `on`, `off` or `auto` (default: on for a \
                 scan, off for a campaign): with `off`, a server that doesn't answer a direct ping counts as offline \
                 instead of being retried through mcstatus.io, which is much faster for long lists of mostly dead \
                 addresses.\nUp to {} people can scan at once, one scan each; more wait in a queue. If the bot restarts \
                 (for an update), scans carry on where they left off.",
                settings.max_scans
            ),
        ),
        (format!("Campaigns: more than {max_ips} addresses"), campaigns),
        (
            "/rescan [edition] [api]  and  /diff".to_string(),
            "`/rescan` checks again the servers your last scan found online. `/diff` compares your last two scans of the \
             same edition: which servers are new, gone or have more or fewer players."
                .to_string(),
        ),
        (
            "/stop  (or !stop)".to_string(),
            "Stops your scan and posts what it found so far, or cancels it if it's still queued.\nModerators (**Manage \
             Messages**) can stop someone else's scan with `/stop user:@name` (`!stop @name`), or every scan in the \
             server with `/stop all:all` (`!stop all`)."
                .to_string(),
        ),
        ("/help  (or !help)".to_string(), "Displays this help message.".to_string()),
    ];
    CreateEmbed::new()
        .title("📖 Scanbot Help")
        .description("Here are all available commands:")
        .colour(0x3498db)
        .fields(fields.map(|(name, value)| (name, value, false)))
        .footer(CreateEmbedFooter::new(format!(
            "Attach a .txt file with IPs (one per line, max {max_ips}) to use /scan.\nCountry flags and networks: IP \
             Geolocation by DB-IP (db-ip.com). AS and country targets: RIPEstat (stat.ripe.net)"
        )))
}

/// "3 h 26 m", "45 m", "2 d 4 h": how long something may take.
pub fn rough_duration(seconds: f64) -> String {
    let minutes = (seconds / 60.0).round_ties_even().max(1.0) as u64;
    let (days, hours, minutes) = (minutes / 1440, minutes % 1440 / 60, minutes % 60);
    match (days, hours) {
        (0, 0) => format!("{minutes} m"),
        (0, _) => format!("{hours} h {minutes} m"),
        _ => format!("{days} d {hours} h"),
    }
}

/// The command that starts the campaign just previewed, written the way the user wrote theirs. `prefix` is None for a
/// slash command.
pub fn confirm_command(prefix: Option<&str>, options: &ScanOptions) -> String {
    let ScanOptions { target, edition, api, .. } = options;
    let target = target.as_ref().map(|t| format!("{}:{}", t.kind_name(), t.value).replace('`', ""));
    match (prefix, target) {
        (None, target) => {
            let what = target.map_or("file:(the same file)".to_string(), |target| format!("target:{target}"));
            let edition = if *edition == Edition::Java { "" } else { " edition:bedrock" };
            let api = if *api == ApiOption::Auto { String::new() } else { format!(" api:{}", api.name()) };
            format!("/scan {what}{edition}{api} confirm:yes")
        }
        (Some(prefix), Some(target)) => format!("{prefix}scan {target} {} {} yes", edition.name(), api.name()),
        (Some(prefix), None) => {
            format!("{prefix}scan {} {} yes (with the same file attached)", edition.name(), api.name())
        }
    }
}

impl App {
    async fn handle(self: &Arc<Self>, ctx: Ctx, request: Request, file: Option<Attachment>) {
        match request {
            Request::Help => self.help(&ctx).await,
            Request::StopOwn => self.stop_own(&ctx).await,
            Request::StopAll => self.stop_others(&ctx, None).await,
            Request::StopUser(user) if user == ctx.author.to_string() => self.stop_own(&ctx).await,
            Request::StopUser(user) => self.stop_others(&ctx, Some(user)).await,
            Request::Scan(options) => {
                let ctx = &ctx;
                self.start_scan(ctx, |scan| async move { self.run_scan(ctx, &scan, file, options).await }).await;
            }
            Request::Rescan(edition, api) => {
                if self.store.is_none() {
                    return ctx.send(no_store("rescan")).await;
                }
                let ctx = &ctx;
                self.start_scan(ctx, |scan| async move { self.run_rescan(ctx, &scan, edition, api).await }).await;
            }
            Request::Diff => self.diff(&ctx).await,
        }
    }

    async fn help(&self, ctx: &Ctx) {
        let embed = help_embed(&self.settings);
        let result = match &ctx.reply {
            Reply::Interaction(command) => {
                command.create_followup(&ctx.http, CreateInteractionResponseFollowup::new().embed(embed)).await
            }
            _ => ctx.channel.send_message(&ctx.http, CreateMessage::new().embed(embed)).await,
        };
        if let Err(e) = result {
            warn!("Couldn't post the help: {e}");
        }
    }

    async fn stop_own(&self, ctx: &Ctx) {
        let started = {
            let mut registry = self.registry.lock();
            let scan = registry.scans.get(&ctx.author).cloned();
            scan.map(|scan| {
                let started = scan.started();
                registry.request_stop(&scan, Some(ctx.author), StopReason::User);
                started
            })
        };
        ctx.send(match started {
            None => "⚠️ **You don't have a scan running.**",
            Some(true) => "🛑 **Stop requested.** Your scan will stop shortly and post what it found so far...",
            Some(false) => "🛑 **Scan cancelled** before it started.",
        })
        .await;
    }

    /// For moderators: stops someone's scan (by ID or name), or every scan in this server.
    async fn stop_others(&self, ctx: &Ctx, user: Option<String>) {
        if ctx.guild.is_none() || !ctx.moderator {
            return ctx
                .send("❌ Only moderators (**Manage Messages** permission) can stop other people's scans.")
                .await;
        }
        let owners: Vec<String> = {
            let mut registry = self.registry.lock();
            let wanted = |scan: &&Arc<Scan>| {
                scan.guild == ctx.guild
                    && user.as_ref().is_none_or(|user| {
                        scan.owner.to_string() == *user || scan.owner_name.eq_ignore_ascii_case(user)
                    })
            };
            let scans: Vec<Arc<Scan>> = registry.scans.values().filter(wanted).cloned().collect();
            for scan in &scans {
                registry.request_stop(scan, Some(ctx.author), StopReason::User);
            }
            scans.iter().map(|scan| format!("<@{}>", scan.owner)).collect()
        };
        ctx.send(match user {
            _ if !owners.is_empty() => format!(
                "🛑 **Stopping {} scan(s)** ({}). Running scans stop shortly and post what they found so far.",
                owners.len(),
                owners.join(", ")
            ),
            None => "⚠️ **No scans are running in this server.**".to_string(),
            Some(user) if user.parse::<u64>().is_ok() => format!("⚠️ **<@{user}> has no scan running here.**"),
            Some(_) => "⚠️ **Nobody by that name has a scan running here.**".to_string(),
        })
        .await;
    }

    /// The attached list as text, or the reply that says what's wrong with it.
    async fn read_list_file(&self, file: &Attachment) -> Result<String, String> {
        if !file.filename.to_lowercase().ends_with(".txt") {
            return Err("❌ Must be a `.txt` file.".to_string());
        }
        if u64::from(file.size) > self.settings.max_file_bytes {
            return Err(format!(
                "❌ That file is too big ({} KB). The limit is {} MB.",
                commas(file.size / 1000),
                self.settings.max_file_bytes / 1_000_000
            ));
        }
        let download = async {
            let response = self.http.get(&file.url).timeout(Duration::from_secs(60)).send().await?;
            response.error_for_status()?.bytes().await
        };
        let content = download.await.map_err(|e| {
            warn!("Couldn't download {} from Discord: {}", file.filename, crate::net::reason(&e));
            "❌ Couldn't download the attachment from Discord. Please try again."
        })?;
        let content = content.strip_prefix(b"\xef\xbb\xbf").unwrap_or(&content); // Some editors add a BOM
        String::from_utf8(content.to_vec())
            .map_err(|_| "❌ The file isn't UTF-8 text. Save it as plain UTF-8 text, one server per line.".to_string())
    }

    /// What to scan, from the attached file or the target, or the reply that says what's wrong. Runs before the scan is
    /// queued, so mistakes are answered at once.
    async fn load_addresses(
        self: &Arc<Self>,
        file: Option<&Attachment>,
        options: &ScanOptions,
    ) -> Result<Loaded, String> {
        match (file, &options.target) {
            (None, None) => Err(format!("❌ Attach a `.txt` file, or give a target: {TARGET_EXAMPLES}.")),
            (Some(_), Some(_)) => Err("❌ Give a file or a target, not both.".to_string()),
            (None, Some(target)) => {
                let networks = if matches!(target.kind, TargetKind::Asn | TargetKind::Country) {
                    let resource = targets::resource_name(target).map_err(|e| format!("❌ {e}"))?;
                    self.target_networks(target, &resource).await.map_err(|e| format!("❌ {e}"))?
                } else {
                    Arc::default()
                };
                targets::expand_target(target, &networks, &self.settings)
            }
            (Some(file), None) => {
                let text = self.read_list_file(file).await?;
                // In a thread: a list near the size limit takes a moment, which would hold up other scans
                let (app, edition) = (self.clone(), options.edition);
                let parse = move || targets::parse_list(&text, edition, app.settings.campaign_cap(), &app.settings);
                let parsed = tokio::task::spawn_blocking(parse).await.map_err(|e| {
                    error!("Reading {} failed: {e}", file.filename);
                    "❌ Something went wrong. Please try again."
                })??;
                Ok(Loaded { parsed, ..Default::default() })
            }
        }
    }

    async fn run_scan(self: &Arc<Self>, ctx: &Ctx, scan: &Arc<Scan>, file: Option<Attachment>, options: ScanOptions) {
        let loaded = match self.load_addresses(file.as_ref(), &options).await {
            Ok(loaded) => loaded,
            Err(reply) => return ctx.send(reply).await,
        };
        let (total, parsed, source) = (loaded.total(), &loaded.parsed, loaded.source.as_deref());
        if total == 0 {
            let note = match parsed.blocked {
                0 => String::new(),
                blocked => format!(" ({blocked} private or local address(es) are never scanned)"),
            };
            return ctx.send(format!("⚠️ No valid IPs in {}.{note}", source.unwrap_or("the file"))).await;
        }
        let parts = loaded.parts(self.settings.max_ips);
        let campaign = parts > 1;
        // auto: a scan retries through the API, a campaign doesn't (hours of API checks would slow everyone's scans)
        let api_retry = match options.api {
            ApiOption::On => true,
            ApiOption::Off => false,
            ApiOption::Auto => !campaign,
        };

        // api:off only checks servers with direct pings, so there's nothing to do while they don't work. Checked before
        // queueing, so nobody waits in line for a refusal, and again once it's their turn.
        if !api_retry && !self.direct_pings_work(options.edition).await {
            return ctx.send(self.no_direct_reply(campaign && options.api == ApiOption::Auto)).await;
        }
        let file_name = file.as_ref().map(|file| file.filename.as_str());
        if campaign && !options.confirm {
            let what = source.or(file_name).unwrap_or("Your list");
            return self.campaign_preview(ctx, &loaded, what, parts, &options, api_retry).await;
        }

        let description = source.or(file_name).unwrap_or("the file").to_string();
        let kind = if options.target.is_some() { SourceKind::Target } else { SourceKind::File };
        let notes = start_notes(&loaded);
        let saved = Source { kind, description, spans: loaded.spans, port: loaded.port, parent: None };
        let job = Job { notes, ..Job::new(ctx.author, options.edition, api_retry, saved, total) };
        self.launch(ctx, scan, job, parts, loaded.parsed.addresses).await;
    }

    async fn launch(&self, ctx: &Ctx, scan: &Arc<Scan>, mut job: Job, parts: usize, ips: Vec<String>) {
        job.guild_id = ctx.guild;
        job.channel_id = Some(ctx.channel.get());
        (job.parts, job.part_size) = (parts, self.settings.max_ips);
        scan.set_job(&job);
        self.save_new(&mut job, &ips);
        self.run_job(ctx, scan, job, &ips, None).await;
    }

    /// Says how big a campaign is and how long it may take, and how to start it. Nothing is started.
    async fn campaign_preview(
        &self,
        ctx: &Ctx,
        loaded: &Loaded,
        what: &str,
        parts: usize,
        options: &ScanOptions,
        api_retry: bool,
    ) {
        let settings = &self.settings;
        let direct_ok = self.direct_pings_work(options.edition).await;
        let total = loaded.total();
        let private = match loaded.parsed.blocked {
            0 => String::new(),
            blocked => format!(" ({} private or local ones are skipped)", commas(blocked)),
        };
        let mut lines = vec![format!(
            "📋 **Campaign preview:** {what} has {} addresses{private}: {parts} parts of up to {}, scanned one after \
             another in one slot, with one result at the end.",
            commas(total),
            commas(settings.max_ips)
        )];
        // The most it may take: as if no server answered, so every direct ping waits out its timeout and, with the API,
        // every server is checked through it too
        let api_time = total as f64 * settings.api_delay;
        let direct_time = total as f64 * settings.direct_timeout / settings.direct_concurrency as f64;
        lines.push(if !direct_ok {
            format!(
                "⏱️ Up to about **{}**: direct pings don't work right now, so every server is checked through \
                 mcstatus.io, 5 a second shared with everyone's scans.",
                rough_duration(api_time)
            )
        } else if api_retry {
            format!(
                "⏱️ Up to about **{}**: direct pings, then a mcstatus.io check of every server that doesn't answer, 5 a \
                 second shared with everyone's scans (it slows their API checks).",
                rough_duration(direct_time + api_time)
            )
        } else {
            format!(
                "⏱️ Up to about **{}** with direct pings only: a server that doesn't answer counts as offline.",
                rough_duration(direct_time)
            )
        });
        {
            let registry = self.registry.lock();
            if registry.campaigns_full() {
                lines.push(format!(
                    "🕒 {}: this one would wait in the queue until one ends.",
                    registry.campaigns_running_text()
                ));
            }
        }
        let prefix = if let Reply::Message(prefix) = &ctx.reply { Some(prefix.as_str()) } else { None };
        lines.push(format!("▶️ To start it: `{}`", confirm_command(prefix, options)));
        if direct_ok && !api_retry {
            lines.push(format!(
                "ℹ️ With `api:on`, every server that doesn't answer would also be checked through mcstatus.io: up to \
                 about {} more, and it slows everyone's API checks while it runs.",
                rough_duration(api_time)
            ));
        }
        ctx.send(lines.join("\n")).await;
    }

    /// Scans again the servers the user's last finished scan (of that edition) found online.
    async fn run_rescan(&self, ctx: &Ctx, scan: &Arc<Scan>, edition: Option<Edition>, api: ApiOption) {
        let finished = self.store.as_ref().map(|store| store.finished_for(ctx.author)).unwrap_or_default();
        let Some(parent) = finished.into_iter().find(|job| edition.is_none_or(|e| e == job.edition)) else {
            let which = edition.map(|e| format!("{} ", e.label())).unwrap_or_default();
            let kept = self.settings.keep_finished;
            return ctx
                .send(format!("⚠️ You have no finished {which}scan to rescan. (The bot keeps your last {kept} scans.)"))
                .await;
        };
        let when = parent.discord_time();
        let entries: Vec<String> = parent.results.keys().cloned().collect(); // Names and ports as written in its list
        if entries.is_empty() {
            return ctx
                .send(format!("⚠️ Your scan of {when} found no online servers, so there's nothing to rescan."))
                .await;
        }
        let api_retry = match api {
            ApiOption::On => true,
            ApiOption::Off => false,
            ApiOption::Auto => parent.api_retry,
        };
        if !api_retry && !self.direct_pings_work(parent.edition).await {
            return ctx.send(self.no_direct_reply(false)).await;
        }
        let source = Source {
            kind: SourceKind::Rescan,
            description: format!("rescan of {when}"),
            parent: Some(parent.id),
            ..Default::default()
        };
        let notes = format!(" (the servers your scan of {when} found online)");
        let job = Job { notes, ..Job::new(ctx.author, parent.edition, api_retry, source, entries.len()) };
        // More online servers than one scan takes (a big campaign's): parts, without a preview, since they're known
        let parts = entries.len().div_ceil(self.settings.max_ips);
        self.launch(ctx, scan, job, parts, entries).await;
    }

    async fn diff(&self, ctx: &Ctx) {
        let Some(store) = &self.store else {
            return ctx.send(no_store("compare")).await;
        };
        let finished = store.finished_for(ctx.author);
        let Some(newer) = finished.first() else {
            return ctx.send("⚠️ You have no finished scans to compare yet.").await;
        };
        let Some(older) = finished[1..].iter().find(|job| job.edition == newer.edition) else {
            return ctx
                .send(format!(
                    "⚠️ Your last scan is your only finished {} scan, so there's nothing to compare it with yet. Scan \
                     again (or use `/rescan`), then try `/diff`.",
                    newer.edition.label()
                ))
                .await;
        };
        for message in report::diff_messages(newer, older, ctx.upload_limit) {
            ctx.send(message).await;
        }
    }
}

fn no_store(what: &str) -> String {
    format!(
        "❌ This bot doesn't keep scan results (it has no state folder, see STATE_DIR), so there's nothing to {what}."
    )
}

/// What the start message says about the list: where it came from, expanded ranges, skipped lines, duplicates.
pub fn start_notes(loaded: &Loaded) -> String {
    let parsed = &loaded.parsed;
    let mut notes = Vec::new();
    if parsed.expanded_lines > 0 {
        notes.push(format!(
            "expanded {} range line(s) into {} addresses",
            parsed.expanded_lines,
            commas(parsed.expanded_addresses)
        ));
    }
    for (count, before, after) in [
        (parsed.invalid, "skipped", "invalid line(s)"),
        (parsed.blocked, "skipped", "private or local address(es)"),
        (parsed.duplicates, "removed", "duplicate(s)"),
    ] {
        if count > 0 {
            notes.push(format!("{before} {count} {after}"));
        }
    }
    let source = loaded.source.as_ref().map(|source| format!(" from {source}")).unwrap_or_default();
    if notes.is_empty() { source } else { format!("{source} ({})", notes.join(", ")) }
}

// --- Events ---

pub struct Handler(pub Arc<App>);

/// Discord's REST API. MOTDs and player names come from strangers' servers, so nothing the bot posts may ping anyone.
pub fn http(token: &str) -> HttpBuilder {
    HttpBuilder::new(token).default_allowed_mentions(CreateAllowedMentions::new())
}

pub fn intents(slash_only: bool) -> GatewayIntents {
    let intents = GatewayIntents::GUILDS | GatewayIntents::GUILD_MESSAGES | GatewayIntents::DIRECT_MESSAGES;
    if slash_only { intents } else { intents | GatewayIntents::MESSAGE_CONTENT }
}

#[async_trait]
impl EventHandler for Handler {
    async fn ready(&self, context: Context, ready: Ready) {
        let app = &self.0;
        let first = !app.gateway.ready.swap(true, Ordering::Relaxed); // It comes again after reconnects
        *app.gateway.context.write() = Some(context.clone());
        // Before any await, so a /scan arriving now can't take a resumed scan's place
        let pending = if first { app.register_resumable() } else { vec![] };
        if first {
            match Command::set_global_commands(&context.http, slash_commands()).await {
                Ok(synced) => info!("Synced {} slash command(s)", synced.len()),
                Err(e) => warn!("Could not sync slash commands: {e}"),
            }
            crate::watch::start(app).await;
        }
        info!("Logged in as {}", ready.user.name);
        if !pending.is_empty() {
            info!("Resuming {} scan(s) saved before the restart", pending.len());
        }
        for (scan, job, place) in pending {
            tokio::spawn(app.clone().run_resumed(scan, job, place));
        }
        app.update_presence();
    }

    async fn interaction_create(&self, context: Context, interaction: Interaction) {
        let Interaction::Command(command) = interaction else { return };
        let Some((request, file)) = Request::from_command(&command) else { return };
        // A slash command must be answered within 3 seconds
        let wait = CreateInteractionResponse::Defer(CreateInteractionResponseMessage::new());
        if let Err(e) = command.create_response(&context.http, wait).await {
            warn!("Couldn't answer /{} in time: {e}", command.data.name);
            return;
        }
        let permissions = command.member.as_ref().and_then(|member| member.permissions).unwrap_or_default();
        let ctx = Ctx {
            http: context.http.clone(),
            author: command.user.id.get(),
            author_name: command.user.name.clone(),
            guild: command.guild_id.map(GuildId::get),
            moderator: permissions.contains(Permissions::MANAGE_MESSAGES),
            upload_limit: upload_limit(&context.cache, command.guild_id),
            channel: command.channel_id,
            reply: Reply::Interaction(Box::new(command)),
        };
        self.0.handle(ctx, request, file).await;
    }

    async fn message(&self, context: Context, message: serenity::all::Message) {
        if message.author.bot {
            return;
        }
        let me = context.cache.current_user().clone();
        let (text, prefix) = if self.0.settings.slash_only {
            let mentions = [format!("<@{}>", me.id), format!("<@!{}>", me.id)];
            let text = mentions.iter().find_map(|mention| message.content.strip_prefix(mention));
            (text.map(str::trim_start), format!("@{} ", me.name))
        } else {
            (message.content.strip_prefix('!'), "!".to_string())
        };
        let Some(request) = text.and_then(Request::from_text) else { return };
        let moderator = message.guild(&context.cache).is_some_and(|guild| {
            // A thread has its parent channel's permissions
            let id = guild.threads.iter().find(|t| t.id == message.channel_id).and_then(|thread| thread.parent_id);
            let channel = guild.channels.get(&id.unwrap_or(message.channel_id));
            channel.zip(message.member.as_ref()).is_some_and(|(channel, member)| {
                let permissions = guild.partial_member_permissions_in(channel, message.author.id, member);
                permissions.contains(Permissions::MANAGE_MESSAGES)
            })
        });
        let ctx = Ctx {
            http: context.http.clone(),
            author: message.author.id.get(),
            author_name: message.author.name.clone(),
            guild: message.guild_id.map(GuildId::get),
            moderator,
            upload_limit: upload_limit(&context.cache, message.guild_id),
            channel: message.channel_id,
            reply: Reply::Message(prefix),
        };
        match request {
            Ok(request) => self.0.handle(ctx, request, message.attachments.into_iter().next()).await,
            Err(reply) => ctx.send(reply).await,
        }
    }
}
