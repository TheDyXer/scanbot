//! Background checks, started once the bot has logged in: whether direct pings work (or the VPN's), and the age of the
//! geolocation databases.
use std::sync::Arc;
use std::time::Duration;

use tokio::time::{Instant, sleep};
use tracing::{info, warn};

use crate::geo;
use crate::scan::{App, DirectPings, VPN_CHECK_DOWN, VPN_CHECK_UP};
use crate::targets::Edition;
use crate::vpn_switch::{Gluetun, Switcher, switch_cities};

/// Seconds a reconnected or switched VPN gets before it's checked again
const VPN_SWITCH_SETTLE: Duration = Duration::from_secs(20);

pub async fn start(app: &Arc<App>) {
    geo::spawn_watcher(app.geo.clone());
    if app.settings.vpn() {
        info!(
            "Pings go through the VPN (pinger at {}); Discord, the APIs and DNS use this machine's connection.",
            app.settings.pinger_url
        );
        app.check_vpn().await;
        let switcher = match switch_cities(&app.settings) {
            Ok(cities) => {
                info!("Mullvad server switching is on. Cities, best first: {}", cities.join(", "));
                Some(Switcher::new(cities, Gluetun(app.clone())))
            }
            Err(why) => {
                if let Some(why) = why {
                    info!("Mullvad server switching is off: {why}");
                }
                None
            }
        };
        tokio::spawn(watch_vpn(app.clone(), switcher));
        return;
    }
    let (java, bedrock) = tokio::join!(app.probe(Edition::Java), app.probe(Edition::Bedrock));
    *app.direct.lock() = DirectPings { java, bedrock, probed: Some(Instant::now()) };
    if java {
        info!("Direct pings work; scans use direct pings with API fallback.");
    } else {
        warn!(
            "Direct pings to {} all failed; scans use the mcstatus.io API only (5 checks/second), trying again {}.",
            app.services.java_probes.join(", "),
            every(app.settings.direct_recheck)
        );
    }
    if bedrock {
        info!("Direct Bedrock (UDP) pings work; Bedrock scans use direct pings with API fallback.");
    } else {
        warn!(
            "Direct Bedrock pings to {} all failed; Bedrock scans use the mcstatus.io API only (5 checks/second), \
             trying again {}.",
            app.services.bedrock_probes.join(", "),
            every(app.settings.direct_recheck)
        );
    }
    if !(java && bedrock) {
        tokio::spawn(watch_direct(app.clone()));
    }
}

/// "every 5 minutes", "every 90 seconds"
fn every(seconds: u64) -> String {
    match (seconds / 60, seconds % 60) {
        (1, 0) => "every minute".to_string(),
        (minutes, 0) => format!("every {minutes} minutes"),
        _ => format!("every {seconds} seconds"),
    }
}

/// Without the VPN: tries direct pings again every `direct_recheck` seconds until both editions work, and switches each
/// one back on when it answers (the network was down when the bot started, a firewall rule changed).
async fn watch_direct(app: Arc<App>) {
    loop {
        sleep(Duration::from_secs(app.settings.direct_recheck)).await;
        let before = *app.direct.lock();
        let java = before.java || app.probe(Edition::Java).await;
        let bedrock = before.bedrock || app.probe(Edition::Bedrock).await;
        *app.direct.lock() = DirectPings { java, bedrock, probed: Some(Instant::now()) };
        if java && !before.java {
            info!("Direct pings work now; scans use direct pings with API fallback again.");
        }
        if bedrock && !before.bedrock {
            info!("Direct Bedrock (UDP) pings work now; Bedrock scans use direct pings with API fallback again.");
        }
        if java && bedrock {
            return;
        }
    }
}

/// Checks the VPN, more often while it's down, and reconnects it or switches Mullvad servers.
async fn watch_vpn(app: Arc<App>, mut switcher: Option<Switcher<Gluetun>>) {
    loop {
        let down = app.vpn_down();
        let mut wait = if down { VPN_CHECK_DOWN } else { VPN_CHECK_UP };
        if let Some(switcher) = &mut switcher
            && switcher.tick(!down).await
        {
            wait = VPN_SWITCH_SETTLE; // Check again soon, so scans use the VPN again quickly
        }
        sleep(wait).await;
        app.check_vpn().await;
    }
}
