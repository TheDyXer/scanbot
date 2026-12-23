use super::{settings, settings_with};
use crate::config::{DnsMode, commas, show_number};
use crate::discord::{Request, ScanOptions, confirm_command, rough_duration, slash_commands, start_notes};
use crate::targets::{Edition, Loaded, ParsedList, Target};

#[test]
fn the_defaults() {
    let s = settings_with(&[("MAX_IPS_PER_SCAN", ""), ("API_DELAY", "  ")]).unwrap(); // Compose passes unset ones as empty
    assert_eq!((s.max_ips, s.max_scans, s.direct_concurrency, s.direct_concurrency_total), (30_000, 5, 300, 600));
    assert_eq!((s.direct_timeout, s.api_delay, s.mcsrvstat_delay, s.geo_delay), (3.0, 0.2, 0.5, 4.0));
    assert_eq!((s.progress_interval, s.direct_recheck, s.checkpoint_interval, s.keep_finished), (3, 300, 10, 5));
    assert_eq!((s.max_campaign_addresses, s.max_campaigns, s.max_file_bytes), (2_000_000, 1, 20_000_000));
    assert_eq!((s.api_query, s.slash_only, s.dns, s.vpn()), (true, false, DnsMode::Auto, false));
    assert!(s.geo_asn_db_path.ends_with("app/dbip-asn-lite.mmdb") && s.state_dir.ends_with("app/state"));
}

#[test]
fn values_from_the_environment_are_used() {
    let s = settings_with(&[
        ("DIRECT_CONCURRENCY", " 50 "),
        ("DIRECT_TIMEOUT", "2.5"),
        ("API_QUERY", "Off"),
        ("SLASH_ONLY", "yes"),
        ("DNS_TRANSPORT", " DoH "),
        ("PINGER_URL", "http://gluetun:8765/"),
        ("VPN_FALLBACK_CITIES", "\"A,B\""),
        ("STATE_DIR", "/state"),
    ])
    .unwrap();
    assert_eq!((s.direct_concurrency, s.direct_concurrency_total, s.direct_timeout), (50, 100, 2.5));
    assert_eq!((s.api_query, s.slash_only, s.dns, s.vpn()), (false, true, DnsMode::Doh, true));
    assert_eq!((&s.pinger_url[..], &s.vpn_fallback_cities[..]), ("http://gluetun:8765", "A,B"));
    assert_eq!(s.state_dir, std::path::Path::new("/state"));
}

#[test]
fn bad_values_name_the_variable_the_range_and_the_value() {
    for (name, value, message) in [
        ("MAX_IPS_PER_SCAN", "0", "MAX_IPS_PER_SCAN must be a whole number from 1 to 1,000,000, not '0'"),
        ("MAX_IPS_PER_SCAN", "3.5", "MAX_IPS_PER_SCAN must be a whole number from 1 to 1,000,000, not '3.5'"),
        ("API_DELAY", "nan", "API_DELAY must be a number from 0.05 to 60, not 'nan'"),
        ("API_DELAY", "fast", "API_DELAY must be a number from 0.05 to 60, not 'fast'"),
        ("KEEP_FINISHED_PER_USER", "1", "KEEP_FINISHED_PER_USER must be a whole number from 2 to 1,000, not '1'"),
        (
            "DIRECT_TIMEOUT",
            "11",
            "DIRECT_TIMEOUT must be a number from 0.5 to 10, not '11' (the pinger waits at most 10 seconds)",
        ),
        ("API_QUERY", "maybe", "API_QUERY must be on or off, not 'maybe'"),
        ("DNS_TRANSPORT", "udp", "DNS_TRANSPORT must be one of auto, dot, doh, not 'udp'"),
    ] {
        assert_eq!(settings_with(&[(name, value)]).unwrap_err(), message);
    }
}

#[test]
fn numbers_read_well() {
    assert_eq!(
        [commas(0u64), commas(999u64), commas(1000u64), commas(1_234_567u64)],
        ["0", "999", "1,000", "1,234,567"]
    );
    assert_eq!([show_number(3.0), show_number(0.2), show_number(0.1 + 0.2)], ["3", "0.2", "0.3"]);
    let durations = [1.0, 90.0, 3600.0, 12_360.0, 187_200.0].map(rough_duration);
    assert_eq!(durations, ["1 m", "2 m", "1 h 0 m", "3 h 26 m", "2 d 4 h"]);
}

#[test]
fn commands_with_a_prefix_are_understood() {
    let parse = |text| Request::from_text(text).unwrap();
    let scan = |text| match parse(text) {
        Ok(Request::Scan(ScanOptions { target, edition, api, confirm })) => {
            (target.map(|t| t.value), edition, format!("{api:?}"), confirm)
        }
        other => panic!("{text}: {other:?}"),
    };
    let target = |value: &str| Some(value.to_string());
    assert_eq!(scan("scan"), (None, Edition::Java, "Auto".into(), false));
    assert_eq!(scan("check bedrock off"), (None, Edition::Bedrock, "Off".into(), false));
    assert_eq!(scan("scan asn:AS8400"), (target("AS8400"), Edition::Java, "Auto".into(), false));
    assert_eq!(scan("scan 1.2.3.* bedrock on"), (target("1.2.3.*"), Edition::Bedrock, "On".into(), false));
    assert_eq!(scan("scan  asn:AS8400 java auto yes"), (target("AS8400"), Edition::Java, "Auto".into(), true));
    assert!(parse("scan pocket").unwrap_err().contains("The edition must be `java` or `bedrock`"));
    assert!(parse("scan java maybe").unwrap_err().contains("The API option must be"));
    assert!(parse("scan asn:AS1 yes").unwrap_err().contains("`yes` comes after the edition"));
    assert!(matches!(parse("rescan off"), Ok(Request::Rescan(None, api)) if format!("{api:?}") == "Off"));
    assert!(matches!(parse("rescan bedrock"), Ok(Request::Rescan(Some(Edition::Bedrock), _))));
    assert_eq!(parse("stop"), Ok(Request::StopOwn));
    assert_eq!(parse("stop all"), Ok(Request::StopAll));
    assert_eq!(parse("stop <@!42>"), Ok(Request::StopUser("42".into())));
    assert_eq!(Request::from_text("play music"), None);
}

#[test]
fn the_command_to_start_a_campaign_is_written_the_way_the_user_wrote_theirs() {
    let command = |text, prefix| match Request::from_text(text) {
        Some(Ok(Request::Scan(options))) => confirm_command(prefix, &options),
        other => panic!("{other:?}"),
    };
    assert_eq!(command("scan asn:AS1", None), "/scan target:asn:AS1 confirm:yes");
    assert_eq!(command("scan bedrock on", None), "/scan file:(the same file) edition:bedrock api:on confirm:yes");
    assert_eq!(command("scan 1.2.0.0/16", Some("!")), "!scan cidr:1.2.0.0/16 java auto yes");
    assert_eq!(command("scan", Some("!")), "!scan java auto yes (with the same file attached)");
}

#[test]
fn the_start_message_says_what_happened_to_the_list() {
    let parsed = ParsedList {
        invalid: 1,
        duplicates: 3,
        blocked: 2,
        expanded_lines: 1,
        expanded_addresses: 1254,
        ..Default::default()
    };
    let loaded = Loaded { parsed, source: Some("AS1 (1 prefix)".into()), ..Default::default() };
    assert_eq!(
        start_notes(&loaded),
        " from AS1 (1 prefix) (expanded 1 range line(s) into 1,254 addresses, skipped 1 invalid line(s), skipped 2 \
         private or local address(es), removed 3 duplicate(s))"
    );
    assert_eq!(start_notes(&Loaded::default()), "");
}

#[test]
fn discord_accepts_the_slash_commands() {
    // Discord's limits: 100 characters for a description, required options first
    let commands = serde_json::to_value(slash_commands()).unwrap();
    let names: Vec<&str> = commands.as_array().unwrap().iter().map(|c| c["name"].as_str().unwrap()).collect();
    assert_eq!(names, ["help", "stop", "scan", "rescan", "diff"]);
    for command in commands.as_array().unwrap() {
        for item in command["options"].as_array().into_iter().flatten().chain([command]) {
            let length = item["description"].as_str().unwrap().chars().count();
            assert!((1..=100).contains(&length), "{item}");
        }
    }
    assert!(Target::parse("cidr:1.2.3.0/24").is_some() && !settings().vpn());
}
