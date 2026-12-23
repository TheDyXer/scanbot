use std::time::Instant;

use super::{settings, settings_with};
use crate::config::Settings;
use crate::targets::*;

fn parse(text: &str) -> ParsedList {
    parse_list(text, Edition::Java, 30_000, &settings()).unwrap()
}

fn parse_bedrock(text: &str) -> ParsedList {
    parse_list(text, Edition::Bedrock, 30_000, &settings()).unwrap()
}

fn parse_max(text: &str, max: &str) -> Result<ParsedList, String> {
    let settings = settings_with(&[("MAX_IPS_PER_SCAN", max)]).unwrap();
    parse_list(text, Edition::Java, settings.max_ips, &settings)
}

/// (invalid, duplicates, blocked)
fn counts(list: &ParsedList) -> (usize, usize, usize) {
    (list.invalid, list.duplicates, list.blocked)
}

// --- Plain lines ---

#[test]
fn ports_outside_1_to_65535_are_invalid_lines() {
    for entry in ["1.2.3.4:0", "1.2.3.4:65536", "1.2.3.4:99999", "play.example.com:0", "1.2.3.4:", "10.0.0.1:0"] {
        let list = parse(entry);
        assert_eq!((list.addresses.len(), counts(&list)), (0, (1, 0, 0)), "{entry}");
    }
    assert_eq!(parse("1.2.3.4:1\n1.2.3.4:65535").addresses, ["1.2.3.4:1", "1.2.3.4:65535"]);
}

#[test]
fn different_spellings_of_a_server_are_duplicates() {
    let list = parse("Play.Example.com\nplay.example.com\nplay.example.com.");
    assert_eq!((list.addresses, list.duplicates), (vec!["Play.Example.com".to_string()], 2));
    // The first spelling is kept as it was written
    assert_eq!(parse("1.2.3.4\n1.2.3.4:25565").addresses, ["1.2.3.4"]);
    assert_eq!(parse("1.2.3.4:25565\n1.2.3.4").addresses, ["1.2.3.4:25565"]);
    assert_eq!(parse("1.2.3.4:80\n1.2.3.4:080").addresses, ["1.2.3.4:80"]);
    assert_eq!(parse("1.2.3.4\n1.2.3.4:25566").duplicates, 0);
}

#[test]
fn a_java_hostname_with_the_default_port_is_a_different_server() {
    // Without a port, the name's SRV record is followed, which may point to another port or host
    assert_eq!(parse("play.example.com\nplay.example.com:25565").duplicates, 0);
    // Bedrock has no SRV records
    assert_eq!(parse_bedrock("play.example.com\nplay.example.com:19132").duplicates, 1);
    assert_eq!(parse_bedrock("1.2.3.4:19132\n1.2.3.4").addresses, ["1.2.3.4:19132"]);
    assert_eq!(parse_bedrock("1.2.3.4\n1.2.3.4:25565").duplicates, 0);
}

#[test]
fn every_kind_of_line_is_counted_once() {
    let text = "# comment\n\n  Play.Example.com  \r\nplay.example.com\n1.2.3.4:99999\nnot a server\n1.2.3.4\n\
                1.2.3.4:25565\n10.0.0.1\n10.0.0.1\nlocalhost\nrouter.lan\n";
    let list = parse(text);
    assert_eq!(list.addresses, ["Play.Example.com", "1.2.3.4"]);
    assert_eq!(counts(&list), (2, 2, 4));
}

#[test]
fn typos_that_look_like_addresses_are_invalid_not_hostnames() {
    for line in ["1.2.3.999", "1.2.3.4-9", "1234", "1.2.3.4.5", "01.2.3.4"] {
        assert_eq!(parse(line).invalid, 1, "{line}");
    }
    let names = "mc.example.com\nplay.my-server.net:25566\nxn--mc-8ka.de";
    assert_eq!(parse(names).addresses.join("\n"), names);
}

#[test]
fn private_and_local_addresses_are_never_scanned() {
    for entry in [
        "10.0.0.1",
        "172.16.5.4",
        "192.168.1.1:25565",
        "127.0.0.1",
        "169.254.1.1",
        "100.64.0.1",
        "0.0.0.0",
        "224.0.0.1",
        "255.255.255.255",
        "198.18.0.1",
        "192.0.2.1",
        "203.0.113.9",
        "localhost",
        "router",
        "nas.local",
        "pi.lan:25565",
        "db.internal",
        "x.home.arpa",
        "a.localhost.",
    ] {
        assert!(!is_public_entry(entry), "{entry}");
    }
    for entry in ["1.2.3.4", "8.8.8.8:25565", "172.32.0.1", "100.128.0.1", "play.example.com", "local.example.com"] {
        assert!(is_public_entry(entry), "{entry}");
    }
}

// --- Range lines ---

#[test]
fn networks_ranges_and_wildcards_are_expanded() {
    assert_eq!(parse("1.2.3.0/30").addresses, ["1.2.3.1", "1.2.3.2"]); // Not its network and broadcast address
    assert_eq!(parse("1.2.3.5/30").addresses, ["1.2.3.5", "1.2.3.6"]);
    assert_eq!(parse("1.2.3.4/31").addresses, ["1.2.3.4", "1.2.3.5"]);
    assert_eq!(parse("1.2.3.9/32").addresses, ["1.2.3.9"]);
    assert_eq!(parse("1.2.3.255-1.2.4.1").addresses, ["1.2.3.255", "1.2.4.0", "1.2.4.1"]);
    let wildcard = parse("1.2.3.*");
    assert_eq!((wildcard.expanded_lines, wildcard.expanded_addresses), (1, 254));
    assert_eq!((&wildcard.addresses[0][..], &wildcard.addresses[253][..]), ("1.2.3.1", "1.2.3.254"));
    assert_eq!(parse("1.2.3.0/30:25570").addresses, ["1.2.3.1:25570", "1.2.3.2:25570"]);
    assert_eq!(parse("1.2.3.1-1.2.3.2:19133").addresses, ["1.2.3.1:19133", "1.2.3.2:19133"]);
    assert_eq!(parse("1.2.3.*:25566").addresses[0], "1.2.3.1:25566");
}

#[test]
fn private_networks_count_once_and_are_never_expanded() {
    for line in ["10.0.0.0/8", "100.64.0.0/10", "192.168.1.0/24", "127.0.0.1-127.0.0.9", "172.16.0.*"] {
        let list = parse(line);
        assert_eq!((list.addresses.len(), list.blocked, list.expanded_lines), (0, 1, 0), "{line}");
    }
    let list = parse("9.255.255.254-10.0.0.1");
    assert_eq!(list.addresses, ["9.255.255.254", "9.255.255.255"]);
    assert_eq!((list.blocked, list.expanded_addresses), (2, 2));
}

#[test]
fn broken_range_lines_are_invalid() {
    for line in [
        "1.2.3.9-1.2.3.1",
        "1.2.3.0/33",
        "1.2.3.256/24",
        "2001:db8::/32",
        "1.2.3.0/30:70000",
        "1.2.3.0/30:0",
        "1.2.3.300-1.2.3.400",
        "01.2.3.0/24",
        "1.2.300.*",
    ] {
        let list = parse(line);
        assert_eq!((list.addresses.len(), list.invalid), (0, 1), "{line}");
    }
}

#[test]
fn expanded_addresses_are_deduplicated_against_plain_lines() {
    let list = parse("1.2.3.1\n1.2.3.0/30\n1.2.3.2:25565");
    assert_eq!((list.addresses.join(" "), list.duplicates), ("1.2.3.1 1.2.3.2".to_string(), 2));
    assert_eq!(parse_bedrock("1.2.3.0/30\n1.2.3.1:19132").duplicates, 1);
}

// --- Limits ---

#[test]
fn a_range_line_bigger_than_a_scan_is_refused_naming_it() {
    let error = parse_list("1.1.1.1\n# a comment\n11.0.0.0/8\n", Edition::Java, 2_000_000, &settings()).unwrap_err();
    assert_eq!(
        error,
        "❌ **Too many IPs:** line 3 (`11.0.0.0/8`) has 16,777,214 addresses; a range line in a list may have at most \
         30000."
    );
    // One that a campaign could take points to a target
    let error = parse_list("11.0.0.0/16", Edition::Java, 2_000_000, &settings()).unwrap_err();
    assert!(
        error.ends_with("Scan it with `/scan target:cidr:11.0.0.0/16` instead: a target that big runs as a campaign.")
    );
}

#[test]
fn the_line_that_takes_the_list_past_the_limit_is_named() {
    let error = parse_max("1.2.3.0/29\n1.2.4.0/29\n1.2.5.0/29", "10").unwrap_err();
    assert_eq!(
        error,
        "❌ **Too many IPs:** line 2 (`1.2.4.0/29`) takes the list past 10 addresses, the most a scan takes."
    );
    // Exactly the limit is fine, and duplicates don't count
    assert_eq!(parse_max("1.2.3.0/29\n1.2.4.0/29\n1.2.3.1", "12").unwrap().addresses.len(), 12);
}

#[test]
fn a_small_file_repeating_a_big_range_is_refused_at_once() {
    let began = Instant::now();
    let error = |text: String| parse_list(&text, Edition::Java, 2_000_000, &settings()).unwrap_err();
    let repeated = error("1.1.0.0/18\n".repeat(181_818));
    assert!(repeated.contains("the range lines up to line 4 (`1.1.0.0/18`) cover 65,528 addresses"), "{repeated}");
    assert!(repeated.contains("a scan takes at most 30000"));
    let shifted = (0..80_000).map(|i| format!("1.1.0.{0}-1.1.63.{0}\n", i % 250)).collect();
    assert!(error(shifted).contains("up to line 4 "));
    assert!(error("1.1.0.0/30\n".repeat(181_818)).contains("up to line 30001 "));
    assert!(began.elapsed().as_secs() < 5);
    // Ordinary overlaps and repeats are fine
    let list = parse("1.2.0.0/18\n1.2.0.0/19\n1.2.3.*");
    assert_eq!((list.addresses.len(), list.duplicates), (16_382, 8_190 + 254));
    assert_eq!(parse(&"1.1.1.1\n".repeat(250_000)).duplicates, 249_999);
}

// --- Targets ---

fn target(text: &str) -> Target {
    Target::parse(text).unwrap_or_else(|| panic!("{text} is a target"))
}

fn expand(text: &str, networks: &[(u32, u32)], settings: &Settings) -> Result<Loaded, String> {
    expand_target(&target(text), networks, settings)
}

#[test]
fn targets_are_recognised() {
    for (text, kind, value) in [
        ("asn:AS8400", TargetKind::Asn, "AS8400"),
        ("ASN: 8400", TargetKind::Asn, "8400"),
        ("Country:rs", TargetKind::Country, "rs"),
        ("cidr:1.2.3.0/24", TargetKind::Cidr, "1.2.3.0/24"),
        ("1.2.3.0/24:25570", TargetKind::Cidr, "1.2.3.0/24:25570"),
        ("1.2.3.*", TargetKind::Cidr, "1.2.3.*"),
        ("1.2.3.0/99", TargetKind::Cidr, "1.2.3.0/99"),
    ] {
        assert_eq!(Target::parse(text), Some(Target { kind, value: value.to_string() }), "{text}");
    }
    for text in ["java", "bedrock", "AS8400", "1.2.3.4", "foo:bar"] {
        assert_eq!(Target::parse(text), None, "{text}");
    }
}

#[test]
fn as_numbers_and_country_codes_are_checked() {
    for value in ["asn:AS8400", "asn:as8400", "asn:8400", "asn: AS8400 "] {
        assert_eq!(resource_name(&target(value)).unwrap(), "AS8400");
    }
    assert_eq!(resource_name(&target("country:rs")).unwrap(), "RS");
    for value in ["foo", "AS", "AS-8400", "AS99999999999", "0", "AS4294967296", "AS+1", "é8", "`x`"] {
        let error = resource_name(&target(&format!("asn:{value}"))).unwrap_err();
        assert!(error.contains("isn't an AS number"), "{value}");
        assert_eq!(error.matches('`').count(), 4, "{error}"); // Input can't break out of its backticks
    }
    for value in ["XYZ", "R1", "", "Serbia"] {
        assert!(resource_name(&target(&format!("country:{value}"))).is_err(), "{value}");
    }
}

#[test]
fn a_cidr_target_is_its_hosts() {
    let loaded = expand("cidr:1.2.3.0/30:25570", &[], &settings()).unwrap();
    assert_eq!(loaded.parsed.addresses, ["1.2.3.1:25570", "1.2.3.2:25570"]);
    assert_eq!(loaded.source.as_deref(), Some("`cidr:1.2.3.0/30:25570`"));
}

#[test]
fn bad_targets_get_helpful_replies() {
    let reply = |text| expand(text, &[], &settings()).unwrap_err();
    assert!(reply("cidr:nonsense").contains("`nonsense` isn't a network, range or wildcard"));
    assert!(reply("cidr:10.0.0.0/8").contains("is a private or local range"));
    assert!(reply("cidr:11.0.0.0/8").contains("has 16,777,214 addresses; a campaign takes at most 2000000."));
    let invalid = expand_target(&Target::invalid(" foo `bar` "), &[], &settings()).unwrap_err();
    assert!(invalid.starts_with("❌ `foo 'bar'` isn't a scan target."), "{invalid}");
}

#[test]
fn overlapping_and_neighbouring_networks_are_merged() {
    let networks = |prefixes: &[&str]| -> Vec<String> {
        let found = ipv4_networks(prefixes.iter().copied());
        found.into_iter().map(|(address, prefix)| format!("{}/{prefix}", std::net::Ipv4Addr::from(address))).collect()
    };
    let announced = ["1.2.0.0/24", "1.2.1.0/24", "1.2.0.0/23", "5.6.7.0/24", "2001:db8::/32", "junk"];
    assert_eq!(networks(&announced), ["1.2.0.0/23", "5.6.7.0/24"]);
    // Neighbours that aren't one network stay two: 1.2.1.0 and 1.2.2.0
    assert_eq!(networks(&["1.2.1.0/24", "1.2.2.0/24"]), ["1.2.1.0/24", "1.2.2.0/24"]);
    assert_eq!(networks(&["0.0.0.0/0"]), ["0.0.0.0/0"]);
    assert_eq!(networks(&["255.255.255.255/32"]), ["255.255.255.255/32"]);
}

#[test]
fn the_parts_of_a_campaign_are_exactly_the_whole_target_in_order() {
    let settings = settings_with(&[("MAX_IPS_PER_SCAN", "100")]).unwrap();
    // 9.255.255.0/24 (254 public), 10.0.0.0/30 (private) and 11.0.0.0/25 (126)
    let networks = [(0x09ff_ff00, 24), (0x0a00_0000, 30), (0x0b00_0000, 25)];
    let loaded = expand("asn:AS1", &networks, &settings).unwrap();
    assert_eq!((loaded.total(), loaded.parsed.blocked, loaded.parts(100)), (254 + 126, 2, 4));
    assert_eq!(loaded.source.as_deref(), Some("AS1 (3 prefixes)"));
    let spans = loaded.spans.unwrap();
    let whole = span_entries(&spans, 0, span_count(&spans), None);
    assert_eq!(whole.len(), 380);
    let parts: Vec<String> = (0..4).flat_map(|part| span_entries(&spans, part * 100, (part + 1) * 100, None)).collect();
    assert_eq!(parts, whole);
    // A part far into a huge target comes at once
    let huge = [[0x0b00_0000, 0x0bff_ffff]];
    assert_eq!(span_entries(&huge, 16_000_000, 16_000_002, Some(1)), ["11.244.36.0:1", "11.244.36.1:1"]);
}
