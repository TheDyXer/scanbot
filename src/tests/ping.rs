use std::net::Ipv4Addr;
use std::time::Duration;

use serde_json::{Value, json};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, UdpSocket};

use crate::ping::{Status, ping, pinger_app};
use crate::scan::{App, Services};
use crate::targets::Edition;

const WAIT: Duration = Duration::from_millis(500);

fn varint(mut n: usize) -> Vec<u8> {
    let mut out = vec![];
    while n >= 0x80 {
        out.push(n as u8 | 0x80);
        n >>= 7;
    }
    out.push(n as u8);
    out
}

/// A Java server that sends `reply` (a status as JSON, or raw bytes) in small pieces. Returns its port.
async fn java_server(reply: Vec<u8>) -> u16 {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    tokio::spawn(async move {
        let (mut client, _) = listener.accept().await.unwrap();
        // The handshake (length, packet 0, protocol, "127.0.0.1", port, state 1) and the request
        let mut request = [0; 18];
        client.read_exact(&mut request).await.unwrap();
        let handshake = [&[15, 0, 47, 9][..], b"127.0.0.1", &port.to_be_bytes(), &[1, 1, 0]].concat();
        assert_eq!(request[..], handshake[..]);
        for piece in reply.chunks(700) {
            client.write_all(piece).await.unwrap();
        }
        tokio::time::sleep(WAIT * 2).await;
    });
    port
}

fn packet(status: &Value) -> Vec<u8> {
    let text = status.to_string().into_bytes();
    let body = [vec![0], varint(text.len()), text].concat();
    [varint(body.len()), body].concat()
}

fn vanilla() -> Value {
    json!({"version": {"name": "1.21.4", "protocol": 769}, "enforcesSecureChat": true, "favicon": "x".repeat(20_000),
           "players": {"online": 3, "max": 20, "sample": [{"name": "Steve", "id": "a"}, {"name": "", "id": "b"}]},
           "description": {"text": "§aHello ", "extra": [{"text": "wor"}, "ld", {"text": "!", "bold": true}]}})
}

#[tokio::test]
async fn a_java_server_is_pinged() {
    let port = java_server(packet(&vanilla())).await;
    let status = ping(Ipv4Addr::LOCALHOST, port, Edition::Java, WAIT).await.unwrap();
    assert!(status.latency.is_some());
    let expected = Status {
        players: 3,
        max: 20,
        names: vec!["Steve".into()],
        version: Some("1.21.4".into()),
        motd: "Hello world!".into(),
        protocol: Some(769),
        secure_chat: Some(true),
        modded: Some(false),
        latency: status.latency,
        ..Default::default()
    };
    assert_eq!(status, expected);
}

#[tokio::test]
async fn servers_that_dont_answer_like_minecraft_are_offline() {
    let huge = [varint(500_000_000), vec![0; 100]].concat();
    let long_text = [vec![5, 0, 100], vec![0; 3]].concat();
    for reply in
        [vec![], b"HTTP/1.1 400 Bad Request\r\n\r\n".to_vec(), huge, long_text, packet(&json!({"version": {}}))]
    {
        let port = java_server(reply).await;
        assert_eq!(ping(Ipv4Addr::LOCALHOST, port, Edition::Java, WAIT).await, None);
    }
    let closed = TcpListener::bind("127.0.0.1:0").await.unwrap().local_addr().unwrap().port();
    assert_eq!(ping(Ipv4Addr::LOCALHOST, closed, Edition::Java, WAIT).await, None);
}

#[test]
fn modded_servers_are_recognised() {
    let with = |key: &str, value: Value| {
        let mut status = vanilla();
        status[key] = value;
        let status = Status::from_java(&status).unwrap();
        (status.modded, status.mod_count)
    };
    assert_eq!(with("forgeData", json!({"mods": [{"modId": "a"}, {"modId": "b"}]})), (Some(true), Some(2)));
    assert_eq!(with("modinfo", json!({"type": "FML", "modList": [{"modid": "a"}]})), (Some(true), Some(1)));
    assert_eq!(with("isModded", json!(true)), (Some(true), None));
    // Newer Forge versions pack the list: 15 bits to a character, after two with its size
    let bytes = [0u8, 1, 44]; // Not truncated, 300 mods
    let bits = bytes.iter().rev().fold(0u32, |bits, byte| bits << 8 | u32::from(*byte));
    let packed: String = [3, 0, bits & 0x7fff, bits >> 15].map(|c| char::from_u32(c).unwrap()).iter().collect();
    assert_eq!(with("forgeData", json!({"mods": [], "d": packed})), (Some(true), Some(300)));
}

#[test]
fn hidden_player_counts_are_zero() {
    let mut status = vanilla();
    status["players"] = json!({"online": -1, "max": -1});
    let status = Status::from_java(&status).unwrap();
    assert_eq!((status.players, status.max), (0, 0));
}

fn bedrock_packet(text: &str) -> Vec<u8> {
    [&[0x1c][..], &[0; 32], &(text.len() as u16).to_be_bytes(), text.as_bytes()].concat()
}

#[tokio::test]
async fn a_bedrock_server_is_pinged() {
    let server = UdpSocket::bind("127.0.0.1:0").await.unwrap();
    let port = server.local_addr().unwrap().port();
    tokio::spawn(async move {
        let mut request = [0; 100];
        let (size, client) = server.recv_from(&mut request).await.unwrap();
        assert_eq!((size, request[0]), (33, 1));
        let answer = "MCPE;§6My §lServer;766;1.21.50;64;100;123;Bedrock level;Survival;1;19132;19133;";
        server.send_to(&bedrock_packet(answer), client).await.unwrap();
    });
    let status = ping(Ipv4Addr::LOCALHOST, port, Edition::Bedrock, WAIT).await.unwrap();
    assert_eq!((status.players, status.max, &status.motd[..]), (64, 100, "My Server"));
    assert_eq!((status.version.as_deref(), status.protocol), (Some("1.21.50"), Some(766)));
    assert_eq!((status.gamemode.as_deref(), status.map.as_deref()), (Some("Survival"), Some("Bedrock level")));
    assert_eq!(status.brand.as_deref(), Some("MCPE"));
    // Older servers send only the first six
    let short = Status::from_bedrock(&bedrock_packet("MCPE;Old;100;1.0;1;5")).unwrap();
    assert_eq!((short.players, short.map), (1, None));
    for junk in [&b""[..], &[0x1c; 20], &bedrock_packet("hello"), &bedrock_packet("MCPE;x;y;z;a;b")] {
        assert_eq!(Status::from_bedrock(junk), None);
    }
}

#[test]
fn the_pingers_answers_are_checked() {
    let answer = json!({"online": true, "players": 1, "max": 2, "names": ["a", 5], "version": "1.21", "motd": "",
                        "latency": true, "protocol": "769", "secure_chat": 1, "mod_count": 2.5, "gamemode": 7,
                        "icon": "from a newer pinger"});
    let status = Status::from_pinger(&answer).unwrap();
    let expected =
        Status { players: 1, max: 2, names: vec!["a".into()], version: Some("1.21".into()), ..Default::default() };
    assert_eq!(status, expected);
    assert_eq!(Status::from_pinger(&json!({"online": false})), None);
}

#[tokio::test]
async fn the_pinger_answers_and_refuses_bad_requests() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, pinger_app()).await });
    let http = crate::net::local_client();
    assert_eq!(http.get(format!("{url}/health")).send().await.unwrap().text().await.unwrap(), "ok");
    for (body, error) in [
        (json!({"edition": "pocket", "ip": "1.2.3.4", "port": 1}).to_string(), "edition must be java or bedrock"),
        (json!({"edition": "java", "ip": "play.example.com", "port": 1}).to_string(), "ip must be an IPv4 address"),
        (json!({"edition": "java", "ip": "127.0.0.1", "port": 1}).to_string(), "only public addresses are pinged"),
        (json!({"edition": "java", "ip": "1.2.3.4", "port": 65536}).to_string(), "port must be 1-65535"),
        (
            json!({"edition": "java", "ip": "1.2.3.4", "port": 1, "timeout": 11}).to_string(),
            "timeout must be between 0 and 10 seconds",
        ),
        ("nonsense".into(), "expected a JSON object"),
    ] {
        let answer = http.post(format!("{url}/ping")).body(body).send().await.unwrap();
        assert_eq!(answer.status(), 400);
        assert_eq!(answer.json::<Value>().await.unwrap()["error"], error);
    }
}

#[test]
fn the_probe_servers_are_public_names() {
    let services = Services::default();
    for server in services.java_probes.iter().chain(&services.bedrock_probes) {
        assert!(crate::targets::is_public_entry(server) && server.parse::<Ipv4Addr>().is_err());
    }
}

#[tokio::test]
async fn private_addresses_are_never_pinged() {
    let dns = crate::net::Dns::for_tests();
    let app = App::new(super::settings(), Services::default(), dns, None);
    for entry in ["127.0.0.1", "10.0.0.1:25565", "localhost", "router.lan"] {
        for edition in [Edition::Java, Edition::Bedrock] {
            assert!(app.check_direct(entry, edition).await.is_err(), "{entry}");
        }
    }
}
