use std::sync::Arc;
use std::time::Duration;

use serde_json::{Value, json};
use tokio::time::{Instant, advance};

use super::fake::{Fake, mcstatus};
use super::settings;
use crate::api::{Api, Check, Pacer, Server};
use crate::config::Settings;
use crate::net::{Dns, USER_AGENT};
use crate::targets::Edition;

/// The shape of a live mcsrvstat.us v3 answer (checked against api.mcsrvstat.us/3/demo.mcstatus.io, October 2026)
fn mcsrvstat() -> Value {
    json!({
        "online": true, "ip": "5.6.7.8", "port": 25565, "hostname": "play.example.com", "version": "§aPaper 1.21.4",
        "protocol": {"version": 769, "name": "1.21.4"},
        "players": {"online": 2, "max": 100, "list": [{"name": "Alex", "uuid": "a"}, {"name": "Steve", "uuid": "b"}]},
        "motd": {"raw": ["§a&gt;&gt;&gt; Welcome"], "clean": ["&gt;&gt;&gt; Welcome", "  to the server "]},
        "mods": [{"name": "forge", "version": "1"}], "plugins": [{"name": "EssentialsX", "version": "2.20"}],
        "software": "Paper", "eula_blocked": false, "debug": {"cachehit": false}
    })
}

async fn api(change: impl FnOnce(&mut Settings)) -> (Arc<Fake>, Api) {
    let fake = Fake::start().await;
    let mut settings = settings();
    (settings.api_delay, settings.mcsrvstat_delay) = (0.001, 0.001);
    change(&mut settings);
    let services = fake.services();
    let api = Api::new(Dns::for_tests().http_client(), &services.mcstatus, &services.mcsrvstat, &settings);
    (fake, api)
}

/// Where the answer came from.
fn source(check: Check) -> String {
    match check {
        Check::Online(server) => server.source.unwrap(),
        other => format!("{other:?}"),
    }
}

const FAILS: (u16, Value) = (500, Value::Null);
const LIMITED: (u16, Value) = (429, Value::Null);

#[tokio::test]
async fn requests_have_a_short_timeout_the_query_switch_and_a_user_agent() {
    let (fake, api) = api(|s| s.api_query = false).await;
    assert_eq!(api.check("a.example", Edition::Java).await, Check::Offline);
    assert_eq!(api.check("b.example:19133", Edition::Bedrock).await, Check::Offline);
    let asked = ["java/a.example?timeout=3&query=false", "bedrock/b.example:19133?timeout=3"];
    assert_eq!(fake.asked("mcstatus"), asked);
    assert!(fake.asked("mcsrvstat").is_empty()); // An offline answer is final
    assert_eq!(fake.state.lock().agents.iter().collect::<Vec<_>>(), [USER_AGENT]);
}

#[tokio::test]
async fn a_rate_limited_server_is_tried_again_and_then_goes_to_mcsrvstat() {
    let (fake, api) = api(|_| {}).await;
    fake.answer("mcstatus/java/a.example", &[LIMITED, (200, mcstatus("1.2.3.4", 3))]);
    assert_eq!(source(api.check("a.example", Edition::Java).await), "mcstatus.io");
    fake.answer("mcstatus/java/b.example", &[LIMITED]);
    fake.answer("mcsrvstat/b.example", &[LIMITED, (200, mcsrvstat())]);
    assert_eq!(source(api.check("b.example", Edition::Java).await), "mcsrvstat.us");
    assert_eq!((fake.asked("mcstatus").len(), fake.asked("mcsrvstat").len()), (2 + 3, 2));
}

#[tokio::test]
async fn servers_neither_service_can_check_are_unchecked() {
    let (fake, api) = api(|_| {}).await;
    fake.answer("mcstatus/java/a.example", &[FAILS]);
    fake.answer("mcsrvstat/a.example", &[FAILS]);
    assert_eq!(api.check("a.example", Edition::Java).await, Check::Unchecked);
    // mcsrvstat.us can say offline; Bedrock servers have no second opinion; a refused address is offline
    fake.answer("mcstatus/java/b.example", &[FAILS]);
    fake.answer("mcstatus/bedrock/c.example", &[FAILS]);
    fake.answer("mcstatus/java/d.example", &[(400, json!({"error": "bad address"}))]);
    assert_eq!(api.check("b.example", Edition::Java).await, Check::Offline);
    assert_eq!(api.check("c.example", Edition::Bedrock).await, Check::Unchecked);
    assert_eq!(api.check("d.example", Edition::Java).await, Check::Offline);
    assert_eq!(fake.asked("mcsrvstat"), ["a.example", "b.example"]);
}

#[tokio::test]
async fn five_failures_in_a_row_send_java_servers_to_mcsrvstat_until_mcstatus_answers() {
    let (fake, api) = api(|_| {}).await;
    for i in 0..7 {
        fake.answer(&format!("mcstatus/java/s{i}.example"), &[FAILS]);
        api.check(&format!("s{i}.example"), Edition::Java).await;
    }
    assert_eq!((fake.asked("mcstatus").len(), fake.asked("mcsrvstat").len()), (5, 7));
    // Bedrock servers keep asking mcstatus.io, and an answer ends the pause
    api.check("bedrock.example", Edition::Bedrock).await;
    api.check("java.example", Edition::Java).await;
    assert_eq!(fake.asked("mcstatus").last().unwrap(), "java/java.example?timeout=3");
}

/// How long the pacer makes the next request wait after one now.
async fn spacing(pacer: &Pacer) -> u128 {
    pacer.wait().await;
    let began = Instant::now();
    pacer.wait().await;
    began.elapsed().as_millis()
}

#[tokio::test(start_paused = true)]
async fn rate_limits_double_the_spacing_up_to_eight_times_and_wear_off() {
    let pacer = Pacer::new("mcstatus.io", 0.2);
    assert_eq!(spacing(&pacer).await, 200);
    let sent = Instant::now();
    advance(Duration::from_millis(10)).await;
    pacer.slow_down(sent);
    pacer.slow_down(sent); // Sent before the slowdown too: one burst of refusals counts once
    assert_eq!(spacing(&pacer).await, 400);
    for expected in [800, 1600, 1600] {
        pacer.slow_down(Instant::now());
        assert_eq!(spacing(&pacer).await, expected);
    }
    advance(Duration::from_secs(60)).await;
    assert_eq!(spacing(&pacer).await, 200);
}

#[tokio::test(start_paused = true)]
async fn concurrent_scans_take_turns() {
    let pacer = Pacer::new("mcstatus.io", 0.2);
    let began = Instant::now();
    futures::future::join_all((0..11).map(|_| pacer.wait())).await;
    assert_eq!(began.elapsed().as_millis(), 2000);
}

#[test]
fn an_mcstatus_answer_is_read() {
    let data = json!({
        "online": true, "ip_address": "144.172.67.4", "eula_blocked": false, "software": "Paper",
        "version": {"name_clean": "1.20.1", "protocol": 47},
        "players": {"online": 71, "max": 100, "list": [{"name_clean": "Steve"}, {"name": "Alex"}, "Jeb", {}]},
        "motd": {"clean": " two\nlines "}, "mods": [{"name": "ae2"}, {"name": "jei"}],
        "plugins": [{"name": "WorldEdit", "version": "7"}, {"version": "x"}]
    });
    let server = Server::from_mcstatus("demo.example", &data, Edition::Java).unwrap();
    assert_eq!((server.address.as_deref(), server.players, server.max), (Some("144.172.67.4"), 71, 100));
    assert_eq!((server.names.join(" "), &server.motd[..]), ("Steve Alex Jeb".into(), "two  lines"));
    assert_eq!((server.software.as_deref(), server.plugins), (Some("Paper"), Some(vec!["WorldEdit".to_string()])));
    assert_eq!((server.modded, server.mod_count, server.eula_blocked), (Some(true), Some(2), Some(false)));
    assert_eq!((server.protocol, server.brand), (Some(47), None));

    let data = json!({"online": true, "players": {}, "version": {"name": "1.21.50"}, "gamemode": "Survival", "edition": "MCPE"});
    let server = Server::from_mcstatus("b.example", &data, Edition::Bedrock).unwrap();
    assert_eq!((&server.version[..], &server.edition[..]), ("1.21.50", "Bedrock"));
    assert_eq!(
        (server.gamemode.as_deref(), server.brand.as_deref(), server.modded),
        (Some("Survival"), Some("MCPE"), None)
    );
}

#[test]
fn an_mcsrvstat_answer_is_read() {
    let server = Server::from_mcsrvstat("play.example.com", &mcsrvstat()).unwrap();
    assert_eq!((server.address.as_deref(), server.players, server.max), (Some("5.6.7.8"), 2, 100));
    assert_eq!((&server.version[..], &server.motd[..]), ("Paper 1.21.4", ">>> Welcome  to the server"));
    assert_eq!((server.names.join(" "), server.protocol), ("Alex Steve".into(), Some(769)));
    // Offline answers still carry an `ip`
    assert_eq!(Server::from_mcsrvstat("x", &json!({"online": false, "ip": "127.0.0.1"})), None);
}

#[test]
fn odd_answers_are_tolerated() {
    let odd = json!({"online": true, "players": {"online": "3", "max": -1, "list": "x"}, "version": 7, "motd": [],
                     "protocol": "x", "plugins": 5, "mods": null, "software": 1});
    for server in [Server::from_mcstatus("x", &odd, Edition::Java).unwrap(), Server::from_mcsrvstat("x", &odd).unwrap()]
    {
        assert_eq!((server.players, server.max, &server.version[..], &server.motd[..]), (3, 0, "Unknown", ""));
        assert_eq!((server.plugins, server.modded, server.software), (None, None, None));
    }
}
