//! Discord bot that scans lists of Minecraft Java and Bedrock servers.
//!
//!     scanbot                 the bot
//!     scanbot pinger          the pinger, run inside the VPN container
//!     scanbot health          whether the pinger in this container answers (for its health check)
//!     scanbot vpn-select ...  the fastest VPN locations (for install.sh)
//!     scanbot dns-check       whether Quad9 can be reached (for install.sh): 0 on port 853, 1 only on 443, 2 not at all
mod api;
mod config;
mod discord;
mod geo;
mod jobs;
mod net;
mod ping;
mod report;
mod scan;
mod targets;
mod vpn_select;
mod vpn_switch;
mod watch;

#[cfg(test)]
mod tests;

use std::path::{Path, PathBuf};
use std::process::ExitCode;

use serenity::all::{ClientBuilder, GatewayError};
use tracing::{info, warn};
use tracing_subscriber::filter::{LevelFilter, Targets};
use tracing_subscriber::fmt::time::ChronoLocal;
use tracing_subscriber::prelude::*;

use config::Settings;
use jobs::JobStore;
use net::Dns;
use scan::{App, Services};

#[tokio::main]
async fn main() -> ExitCode {
    let args = arguments(std::env::args().collect());
    let result = match args.first().map(String::as_str) {
        None => {
            start_logging();
            run_bot().await
        }
        Some("pinger") => {
            start_logging();
            ping::run_pinger().await.map_err(|e| format!("the pinger can't run: {e}"))
        }
        Some("health") => return ExitCode::from(u8::from(!ping::healthy().await)),
        Some("vpn-select") => return vpn_select::run(&args[1..]).await.into(),
        Some("dns-check") => return net::dns_check().await.into(),
        Some(other) => Err(format!("unknown command {other}. Use pinger, health, vpn-select, dns-check, or none")),
    };
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("❌ Error: {e}");
            ExitCode::FAILURE
        }
    }
}

/// What the program was asked to do. Compose files and installers from before the Rust version run the image's `python`,
/// which is this program: their commands mean the same as before.
fn arguments(mut args: Vec<String>) -> Vec<String> {
    let program = if args.is_empty() { String::new() } else { args.remove(0) };
    if Path::new(&program).file_name().is_none_or(|name| name != "python") {
        return args;
    }
    let command = match args.first().map(String::as_str) {
        Some("/app/bot.py") => return vec![],
        Some("/app/pinger.py") => "pinger",
        Some("/app/vpn_select.py") => "vpn-select",
        Some("-c") if args.iter().any(|code| code.contains(":8765/health")) => "health",
        Some("-c") if args.iter().any(|code| code.contains("9.9.9.9")) => "dns-check",
        _ => "python",
    };
    [vec![command.to_string()], args.split_off(args.len().min(1))].concat()
}

fn start_logging() {
    // The bot's own messages, and only the problems of the libraries it uses
    let filter = Targets::new().with_default(LevelFilter::WARN).with_target("scanbot", LevelFilter::INFO);
    let format = tracing_subscriber::fmt::layer()
        .with_timer(ChronoLocal::new("%Y-%m-%d %H:%M:%S".to_string()))
        .with_ansi(std::io::IsTerminal::is_terminal(&std::io::stderr()))
        .with_writer(std::io::stderr);
    tracing_subscriber::registry().with(filter).with(format).init();
}

/// Waits until the bot is told to stop: SIGTERM (Docker, Watchtower, systemd) or Ctrl+C.
async fn stop_signal() -> &'static str {
    #[cfg(unix)]
    {
        use tokio::signal::unix::{SignalKind, signal};
        let mut terminate = signal(SignalKind::terminate()).expect("SIGTERM can be caught");
        tokio::select! {
            _ = terminate.recv() => "SIGTERM",
            _ = tokio::signal::ctrl_c() => "SIGINT",
        }
    }
    #[cfg(not(unix))]
    {
        let _ = tokio::signal::ctrl_c().await;
        "Ctrl+C"
    }
}

/// The DISCORD_TOKEN environment variable, or token.txt in the working folder.
fn read_token() -> Result<String, String> {
    let token = std::env::var("DISCORD_TOKEN").unwrap_or_default().trim().to_string();
    if !token.is_empty() {
        return Ok(token);
    }
    let path = std::path::absolute("token.txt").unwrap_or_else(|_| PathBuf::from("token.txt"));
    match std::fs::read_to_string(&path) {
        Ok(text) if !text.trim().is_empty() => Ok(text.trim().to_string()),
        Err(e) if e.kind() != std::io::ErrorKind::NotFound => Err(format!("can't read {}: {e}", path.display())),
        _ => Err(format!("no Discord token. Set DISCORD_TOKEN or put the token in {}.", path.display())),
    }
}

/// Opens the folder scans are saved in. Without it, a restart ends running scans.
fn open_store(settings: &Settings) -> Option<JobStore> {
    let store = JobStore::open(&settings.state_dir)?;
    store.prune_all(settings.keep_finished);
    let waiting = match store.unfinished().len() {
        0 => String::new(),
        n => format!("; {n} unfinished scan(s) resume after login"),
    };
    info!("Scans are saved in {}{waiting}", settings.state_dir.display());
    Some(store)
}

async fn run_bot() -> Result<(), String> {
    let program = std::env::current_exe().map_err(|e| e.to_string())?;
    let folder = program.parent().unwrap_or(Path::new("."));
    let settings = Settings::load(&|name| std::env::var(name).ok(), folder)?;
    let token = read_token()?;
    App::check_settings(&settings);
    let dns = Dns::choose(settings.dns).await?;
    let store = open_store(&settings);
    let intents = discord::intents(settings.slash_only);
    let app = App::new(settings, Services::default(), dns.clone(), store);
    app.geo.load().await;

    let http = discord::http(&token).client(app.http.clone()).build();
    let client = ClientBuilder::new_with_http(http, intents).event_handler(discord::Handler(app.clone())).await;
    let mut client = client.map_err(|e| format!("can't connect to Discord: {e}"))?;
    let relay = net::gateway_relay(dns).await.map_err(|e| format!("can't open a local port: {e}"))?;
    *client.ws_url.lock().await = relay;

    let shards = client.shard_manager.clone();
    let stop = async {
        let signal = stop_signal().await;
        tokio::select! {
            () = app.shutdown(signal) => {}
            again = stop_signal() => warn!("{again} again: closing now"),
        }
        shards.shutdown_all().await;
    };
    tokio::select! {
        result = client.start() => result.map_err(|e| login_problem(&e)),
        () = stop => Ok(()),
    }
}

fn login_problem(error: &serenity::Error) -> String {
    match error {
        serenity::Error::Gateway(GatewayError::DisallowedGatewayIntents) => {
            "Discord refused the Message Content intent. Turn it on in the Developer Portal (your application > Bot > \
             Privileged Gateway Intents), or set SLASH_ONLY=1 to run without the ! commands."
                .to_string()
        }
        serenity::Error::Gateway(GatewayError::InvalidAuthentication) => refused_token(),
        serenity::Error::Http(e) if e.status_code().is_some_and(|status| status == 401) => refused_token(),
        e => format!("the connection to Discord ended: {e}"),
    }
}

fn refused_token() -> String {
    // install.sh looks for "Improper token"
    "Improper token: Discord refused it. Copy it again from the Developer Portal (your application > Bot > Reset Token)."
        .to_string()
}
