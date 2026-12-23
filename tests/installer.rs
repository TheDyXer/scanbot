//! install.sh: its functions one by one, and whole runs against stand-ins for docker, curl and sleep.
//!
//! The functions are sourced into bash (nothing else in install.sh runs then). For whole runs the stand-ins are scripts
//! on PATH: docker logs every call and answers like a working machine (STUB_* variables change that), curl copies this
//! repository's own files. The installer runs in a new session, so it has no terminal and asks nothing.
#![cfg(unix)]
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

const REPO: &str = env!("CARGO_MANIFEST_DIR");

struct TempDir(PathBuf);

impl TempDir {
    fn new() -> Self {
        let path = std::env::temp_dir().join(format!("scanbot-installer-{:016x}", fastrand::u64(..)));
        std::fs::create_dir_all(&path).unwrap();
        Self(path)
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn read(path: impl AsRef<Path>) -> String {
    std::fs::read_to_string(path).unwrap()
}

fn mode(path: impl AsRef<Path>) -> u32 {
    std::fs::metadata(path).unwrap().permissions().mode() & 0o777
}

/// What a command printed. It must have ended with this exit code.
struct Done {
    out: String,
    err: String,
}

fn finished(output: &Output, code: i32) -> Done {
    let text = |bytes: &[u8]| String::from_utf8(bytes.to_vec()).unwrap();
    let done = Done { out: text(&output.stdout), err: text(&output.stderr) };
    assert_eq!(output.status.code(), Some(code), "{}{}", done.out, done.err);
    done
}

/// Asserts that a text has all of these in it.
#[track_caller]
fn has(text: &str, parts: &[&str]) {
    for part in parts {
        assert!(text.contains(part), "{part:?}\nisn't in\n{text}");
    }
}

/// Asserts that a text has none of these in it.
#[track_caller]
fn lacks(text: &str, parts: &[&str]) {
    for part in parts {
        assert!(!text.contains(part), "{part:?}\nis in\n{text}");
    }
}

// --- Its functions ---

/// Stands in for curl: "downloads" $UPSTREAM to the -o target, or fails like curl -f when it's empty
const CURL_FUNCTION: &str = r#"
curl() {
  local out=""
  while [ $# -gt 0 ]; do
    case "$1" in
      -o) out="$2"; shift 2 ;;
      *) shift ;;
    esac
  done
  [ -n "${UPSTREAM}" ] || return 22
  cp "${UPSTREAM}" "${out}"
}
"#;

/// The compose file as it's downloaded.
fn current() -> String {
    read(format!("{REPO}/docker-compose.yml")).replace("\r\n", "\n")
}

/// A made-up newer version, as a later release might publish it.
fn newer() -> String {
    let newer = current().replacen("  scanbot:\n", "  scanbot:\n    stop_grace_period: 45s\n", 1);
    assert_ne!(newer, current());
    newer
}

/// The compose file after following the README's "delete the watchtower: block".
fn without_watchtower(text: &str) -> String {
    text[..text.find("  # Automatic updates:").unwrap()].trim_end_matches('\n').to_string() + "\n"
}

/// Only the watchtower: service deleted; its comment lines left behind.
fn without_watchtower_service(text: &str) -> String {
    text[..text.find("  watchtower:").unwrap()].to_string()
}

/// An install folder, and install.sh's functions run in it.
struct Functions {
    dir: TempDir,
    folder: PathBuf,
}

impl Functions {
    fn new() -> Self {
        let dir = TempDir::new();
        let folder = dir.0.join("scanbot");
        std::fs::create_dir(&folder).unwrap();
        let new = Self { dir, folder };
        new.write(".env", "# Scanbot settings (read by docker compose)\nTZ=UTC\n");
        new
    }

    fn write(&self, name: &str, text: &str) {
        std::fs::write(self.folder.join(name), text).unwrap();
    }

    fn read(&self, name: &str) -> String {
        read(self.folder.join(name))
    }

    fn exists(&self, name: &str) -> bool {
        self.folder.join(name).exists()
    }

    fn run(&self, script: &str, upstream: Option<&str>) -> Output {
        let file = self.dir.0.join("upstream.yml");
        if let Some(text) = upstream {
            std::fs::write(&file, text).unwrap();
        }
        Command::new("bash")
            .args(["-c", &format!("source \"${{INSTALLER}}\"\n{CURL_FUNCTION}{script}")])
            .current_dir(&self.folder)
            .env("INSTALLER", format!("{REPO}/install.sh"))
            .env("UPSTREAM", if upstream.is_some() { file.as_os_str() } else { "".as_ref() })
            .output()
            .unwrap()
    }

    #[track_caller]
    fn bash(&self, script: &str) -> Done {
        finished(&self.run(script, None), 0)
    }

    #[track_caller]
    fn fetch(&self, upstream: &str) -> Done {
        finished(&self.run("fetch_compose", Some(upstream)), 0)
    }

    fn digest(&self, text: &str) -> String {
        let path = self.dir.0.join("digest-me.yml");
        std::fs::write(&path, text).unwrap();
        self.bash(&format!("compose_digest \"{}\"", path.display())).out.trim().to_string()
    }

    /// Runs a script as root, under sudo by alice (uid 1234) unless `sudo` is false.
    #[track_caller]
    fn as_root(&self, script: &str, sudo: bool) -> Done {
        let user = if sudo {
            "export SUDO_UID=1234 SUDO_GID=1235 SUDO_USER=alice"
        } else {
            "unset SUDO_UID SUDO_GID SUDO_USER"
        };
        self.bash(&format!(
            "id() {{ case \"$1\" in -u|-g) echo 0 ;; esac; }}\nchown() {{ echo \"chown $*\" >> calls; }}\n{user}\n\
             detect_sudo\n{script}"
        ))
    }

    fn calls(&self) -> Vec<String> {
        if self.exists("calls") { self.read("calls").lines().map(String::from).collect() } else { vec![] }
    }
}

#[test]
fn every_published_compose_file_is_known() {
    let f = Functions::new();
    let known = |text: &str| {
        let digest = f.digest(text);
        (f.run(&format!("known_compose_digest {digest}"), None).status.success(), digest)
    };
    let (ok, digest) = known(&current());
    assert!(
        ok,
        "docker-compose.yml changed: add its digest {digest} to KNOWN_COMPOSE_DIGESTS in install.sh, so installs with \
         the old one are still updated"
    );
    let git = |args: &[&str]| {
        let output = Command::new("git").args(["-c", "safe.directory=*", "-C", REPO]).args(args).output().ok()?;
        output.status.success().then(|| String::from_utf8(output.stdout).unwrap())
    };
    if git(&["rev-parse", "--is-shallow-repository"]).is_none_or(|answer| answer.trim() != "false") {
        return eprintln!("skipped the older ones: this needs git and the whole history");
    }
    let commits = git(&["log", "--format=%H", "--", "docker-compose.yml"]).unwrap();
    assert!(!commits.is_empty());
    for commit in commits.lines() {
        assert!(known(&git(&["show", &format!("{commit}:docker-compose.yml")]).unwrap()).0, "{commit}");
    }
}

#[test]
fn the_digest_ignores_spacing_and_a_deleted_watchtower_block_only() {
    let (f, current) = (Functions::new(), current());
    let digest = f.digest(&current);
    let messy = current.replace("services:\n", "services:\n\n\n").replace('\n', "  \r\n");
    assert_eq!(f.digest(&format!("\n{messy}\n\n")), digest);
    assert_eq!(f.digest(&without_watchtower(&current)), digest);
    assert_eq!(f.digest(&without_watchtower_service(&current)), digest);
    assert_ne!(f.digest(&current.replacen("max-size: 10m", "max-size: 50m", 1)), digest);
    assert_ne!(f.digest(&newer()), digest);
}

#[test]
fn the_watchtower_block_is_the_last_thing_in_the_file() {
    // drop_watchtower would also drop comments written after the block, so nothing may follow it
    let current = current();
    let block = &current[current.find("  watchtower:").unwrap()..];
    assert!(block.lines().skip(1).all(|line| line.is_empty() || line.starts_with("    ")), "{block}");
}

#[test]
fn a_new_install_downloads_the_compose_file_and_remembers_its_digest() {
    let (f, current) = (Functions::new(), current());
    has(&f.fetch(&current).out, &["Downloaded docker-compose.yml"]);
    assert_eq!(f.read("docker-compose.yml"), current);
    has(&f.read(".env"), &[&format!("SCANBOT_COMPOSE_DIGEST={}\n", f.digest(&current)), "TZ=UTC\n"]);
    assert!(!f.exists("docker-compose.yml.bak"));
}

#[test]
fn an_unchanged_compose_file_is_left_alone() {
    let (f, current) = (Functions::new(), current());
    f.write("docker-compose.yml", &current);
    has(&f.fetch(&current).out, &["docker-compose.yml is up to date"]);
    assert_eq!(f.read("docker-compose.yml"), current);
    assert!(!f.exists("docker-compose.yml.bak"));
}

#[test]
fn a_compose_file_the_installer_wrote_is_updated_and_the_old_one_backed_up() {
    let (f, current, newer) = (Functions::new(), current(), newer());
    f.fetch(&current);
    has(&f.fetch(&newer).out, &["Updated docker-compose.yml (your old one is docker-compose.yml.bak)"]);
    assert_eq!((f.read("docker-compose.yml"), f.read("docker-compose.yml.bak")), (newer.clone(), current));
    has(&f.read(".env"), &[&format!("SCANBOT_COMPOSE_DIGEST={}\n", f.digest(&newer))]);
    assert_eq!(f.read(".env").matches("SCANBOT_COMPOSE_DIGEST=").count(), 1);
}

#[test]
fn a_published_compose_file_from_before_the_digest_was_kept_is_updated() {
    let f = Functions::new();
    f.write("docker-compose.yml", &current()); // An older install: no digest in .env
    has(&f.fetch(&newer()).out, &["Updated docker-compose.yml"]);
    assert_eq!(f.read("docker-compose.yml"), newer());
}

#[test]
fn a_compose_file_without_the_watchtower_block_stays_without_it() {
    let (f, newer) = (Functions::new(), newer());
    for old in [without_watchtower(&current()), without_watchtower_service(&current())] {
        f.write("docker-compose.yml", &old);
        has(&f.fetch(&newer).out, &["still without the watchtower block"]);
        assert_eq!(f.read("docker-compose.yml"), without_watchtower(&newer));
        lacks(&f.read("docker-compose.yml"), &["watchtower:"]);
        assert_eq!(f.read("docker-compose.yml.bak"), old);
    }
    // And the next update after that still works
    has(&f.fetch(&newer.replace("max-size: 10m", "max-size: 20m")).out, &["still without the watchtower block"]);
    has(&f.read("docker-compose.yml"), &["max-size: 20m"]);
}

#[test]
fn a_changed_compose_file_is_kept_and_the_user_is_told() {
    let (f, current) = (Functions::new(), current());
    f.fetch(&current);
    let edited = current.replacen("max-size: 10m", "max-size: 50m", 1);
    f.write("docker-compose.yml", &edited);
    has(
        &f.fetch(&newer()).out,
        &[
            "docker-compose.yml was changed by hand, so it's kept as it is",
            "mv docker-compose.yml docker-compose.yml.bak",
        ],
    );
    assert_eq!(f.read("docker-compose.yml"), edited);
    assert!(!f.exists("docker-compose.yml.bak"));
    // Still the digest of what the installer wrote
    has(&f.read(".env"), &[&format!("SCANBOT_COMPOSE_DIGEST={}\n", f.digest(&current))]);
}

#[test]
fn a_failed_download_stops_the_installer_and_changes_nothing() {
    let f = Functions::new();
    f.write("docker-compose.yml", &current());
    let done = finished(&f.run("fetch_compose", None), 1);
    has(&done.err, &["Couldn't download docker-compose.yml"]);
    assert_eq!(f.read("docker-compose.yml"), current());
    lacks(&f.read(".env"), &["SCANBOT_COMPOSE_DIGEST"]);
}

#[test]
fn the_state_folder_is_made_for_the_user_the_bot_runs_as() {
    let f = Functions::new();
    assert_eq!(f.bash("make_state_dir").out, "");
    assert!(f.folder.join("state").is_dir());
    // Under sudo without a user in .env, nothing is changed
    f.as_root("make_state_dir", true);
    assert!(f.calls().is_empty());
    f.write(".env", "SCANBOT_UID=1000\nSCANBOT_GID=1001\n");
    f.as_root("make_state_dir", true);
    assert_eq!(f.calls(), ["chown 1000:1001 state"]);
}

#[test]
fn a_state_folder_the_user_cant_write_is_reported_with_the_fix() {
    let (uid, gid) = (rustix::process::getuid().as_raw(), rustix::process::getgid().as_raw());
    if uid == 0 {
        return eprintln!("skipped: root can write everywhere");
    }
    let f = Functions::new();
    let state = f.folder.join("state");
    std::fs::create_dir(&state).unwrap();
    std::fs::set_permissions(&state, PermissionsExt::from_mode(0o555)).unwrap();
    let done = f.bash("make_state_dir");
    has(&done.out, &["The bot can't save scans in", &format!("sudo chown {uid}:{gid}")]);
}

#[test]
fn under_sudo_the_user_who_ran_it_runs_the_bot() {
    let f = Functions::new();
    let show = "echo \"$RUN_UID:$RUN_GID|$SUDO_PREFIX|$DC\"";
    assert_eq!(f.as_root(show, true).out.trim(), "1234:1235|sudo |sudo docker compose");
    assert_eq!(f.as_root(show, false).out.trim(), "0:0||docker compose");
    // sudo -u bob: SUDO_UID is the one who ran sudo, but the installer runs as bob
    let bob = "id() { case \"$1\" in -u|-g) echo 1001 ;; esac; }\ndetect_sudo\necho \"$RUN_UID|$SUDO_PREFIX\"";
    assert_eq!(f.as_root(bob, true).out.trim(), "1001|");
}

#[test]
fn the_installers_files_are_given_to_the_user_and_nothing_else() {
    let f = Functions::new();
    for name in ["docker-compose.yml", "vpn.env", "notes.txt"] {
        f.write(name, "x\n");
    }
    f.as_root("own_files", false); // Without sudo nothing changes hands
    assert!(f.calls().is_empty());
    for name in ["data", "state", "vpn"] {
        std::fs::create_dir(f.folder.join(name)).unwrap();
    }
    f.as_root("own_files", true);
    let owned = [
        "chown 1234:1235 .env",
        "chown 1234:1235 docker-compose.yml",
        "chown 1234:1235 vpn.env",
        "chown -R 1234:1235 data",
        "chown -R 1234:1235 vpn",
        "chown -R 1234:1235 state",
    ];
    assert_eq!(f.calls(), owned);
    f.write("calls", "");
    f.as_root("CREATED_DIR=yes\nown_files", true); // A folder the installer made is the user's too
    assert_eq!(f.calls()[0], "chown 1234:1235 .");
}

#[test]
fn an_install_running_as_root_moves_to_the_user() {
    let f = Functions::new();
    f.write(".env", "SCANBOT_UID=0\nSCANBOT_GID=0\n");
    assert_eq!(f.as_root("migrate_from_root", false).out, ""); // Plain root keeps running as root
    assert_eq!(f.read(".env"), "SCANBOT_UID=0\nSCANBOT_GID=0\n");
    has(&f.as_root("migrate_from_root", true).out, &["The bot now runs as alice instead of root"]);
    has(&f.read(".env"), &["SCANBOT_UID=1234\n", "SCANBOT_GID=1235\n"]);
    lacks(&f.read(".env"), &["SCANBOT_UID=0"]);
}

const MULLVAD_ENV: &str = "VPN_SERVICE_PROVIDER=mullvad\nWIREGUARD_PRIVATE_KEY=new\nSERVER_COUNTRIES=Serbia\n\
                           SERVER_CITIES=Belgrade\n";

/// Rewrites a vpn.env (or makes one) for a kind of VPN. Returns it and what the installer said.
fn rewrite_vpn_env(old: Option<&str>, kind: &str, new: &str) -> (String, String) {
    let f = Functions::new();
    if let Some(old) = old {
        f.write("vpn.env", old);
    }
    f.write("new.env", new);
    let said = f.bash(&format!("write_vpn_env {kind} < new.env")).out;
    assert_eq!(mode(f.folder.join("vpn.env")), 0o600); // Only you can read it
    (f.read("vpn.env"), said)
}

#[test]
fn a_new_vpn_env_for_the_same_provider_keeps_your_own_lines() {
    let old = "VPN_SERVICE_PROVIDER=mullvad\nWIREGUARD_PRIVATE_KEY=old\nSERVER_CITIES=Vienna\n# my port\n\
               WIREGUARD_ENDPOINT_PORT=53\nHEALTH_RESTART_VPN=off\nWIREGUARD_MTU=1300"; // No newline at the end
    let (env, said) = rewrite_vpn_env(Some(old), "mullvad", MULLVAD_ENV);
    let kept = "# Kept from your previous vpn.env\nWIREGUARD_ENDPOINT_PORT=53\nWIREGUARD_MTU=1300\n";
    assert_eq!(env, format!("{MULLVAD_ENV}{kept}"));
    has(&said, &["Kept your own vpn.env settings: WIREGUARD_ENDPOINT_PORT, WIREGUARD_MTU"]);

    let plain = "VPN_SERVICE_PROVIDER=mullvad\nWIREGUARD_PRIVATE_KEY=old\nHEALTH_RESTART_VPN=off\n";
    let (env, said) = rewrite_vpn_env(Some(plain), "mullvad", MULLVAD_ENV);
    assert_eq!(env, MULLVAD_ENV);
    lacks(&said, &["Kept"]);
}

#[test]
fn a_vpn_env_for_another_provider_starts_fresh_and_says_so() {
    let old = "VPN_SERVICE_PROVIDER=protonvpn\nWIREGUARD_ENDPOINT_PORT=53\n";
    let (env, said) = rewrite_vpn_env(Some(old), "mullvad", MULLVAD_ENV);
    assert_eq!(env, MULLVAD_ENV);
    has(&said, &["vpn.env was for protonvpn"]);
    assert_eq!(rewrite_vpn_env(None, "mullvad", MULLVAD_ENV), (MULLVAD_ENV.to_string(), String::new()));
    let custom = "VPN_SERVICE_PROVIDER=custom\nWIREGUARD_ENDPOINT_PORT=51820\nWIREGUARD_PRESHARED_KEY=mine\n";
    let warp = format!("{WARP_MARKER}\nVPN_SERVICE_PROVIDER=custom\n");
    lacks(&rewrite_vpn_env(Some(custom), "warp", &warp).0, &["PRESHARED"]);
}

#[test]
fn warp_keys_are_recognised() {
    let f = Functions::new();
    assert_eq!(f.bash("vpn_env_kind").out.trim(), ""); // No vpn.env
    let custom = "VPN_SERVICE_PROVIDER=custom\nWIREGUARD_ENDPOINT_PORT=";
    for (env, kind) in [
        (format!("{WARP_MARKER}\n{custom}500\n"), "warp"), // By the marker, whatever the port
        (format!("{custom}2408\n"), "warp"),               // By the port: from before the marker
        (format!("{custom}51820\nWIREGUARD_PRESHARED_KEY=mine\n"), "custom"),
    ] {
        f.write("vpn.env", &env);
        assert_eq!(f.bash("vpn_env_kind").out.trim(), kind, "{env}");
    }
}

#[test]
fn a_city_is_found_by_name() {
    let f = Functions::new();
    for (name, found) in [
        ("belgrade", "0|Serbia|Belgrade|Belgrade, Serbia"),
        (" Vienna , austria ", "0|Austria|Vienna|Vienna, Austria"),
        ("Paris", "2|||Paris, France; Paris, USA"),
        ("paris, usa", "0|USA|Paris|Paris, USA"),
        ("Atlantis", "1|||"),
        ("", "1|||"),
    ] {
        let script = format!(
            "rc=0\nfind_city \"$(printf 'Serbia\\tBelgrade\\nFrance\\tParis\\nUSA\\tParis\\nAustria\\tVienna\\n')\" \
             \"{name}\" || rc=$?\necho \"$rc|${{PICK_COUNTRY:-}}|${{PICK_CITY:-}}|${{FOUND:-}}\""
        );
        assert_eq!(f.bash(&script).out.trim(), found, "{name}");
    }
}

// --- Whole runs ---

const WARP_MARKER: &str = "# Cloudflare WARP keys made by install.sh";
/// A well-formed WireGuard private key
const KEY: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa=";

const DOCKER: &str = r##"#!/usr/bin/env bash
# Stand-in for docker: logs every call and answers like a machine where everything works
args="$*"; printf '%s\n' "docker ${args//$'\n'/ }" >> "${STUB_LOG}"  # One line per call
mount_source() {  # The host side of the first -v option
  while [ $# -gt 0 ]; do
    if [ "$1" = -v ]; then printf '%s' "${2%%:*}"; return; fi
    shift
  done
}
case "$1" in
  info)
    if [ "${2:-}" = --format ]; then echo x86_64; fi ;;
  inspect) echo healthy ;;
  run)
    case "$*" in
      *"--device /dev/net/tun"*)
        if [ -n "${STUB_NO_TUN:-}" ]; then
          echo 'docker: Error response from daemon: error gathering device information while adding custom device "/dev/net/tun": no such file or directory.' >&2
          exit 125
        fi ;;
      *"/app/scanbot dns-check") exit "${STUB_DNS:-0}" ;;
      *"/app/scanbot vpn-select"*"--cities"*)
        printf 'Serbia\tBelgrade\nFrance\tParis\nUSA\tParis\nAustria\tVienna\n' ;;
      *"/app/scanbot vpn-select"*)
        if [ -n "${STUB_RANK_FAIL:-}" ]; then
          echo "No VPN server answered a ping. Is ICMP blocked on this network?" >&2
          exit 2
        fi
        printf '1\tAustria\tVienna\t12\n2\tSerbia\tBelgrade\t20\n' ;;
      *wgcf*)
        cat > "$(mount_source "$@")/wgcf-profile.conf" <<'EOF'
[Interface]
PrivateKey = WARPprivateKeyFromWgcfAAAAAAAAAAAAAAAAAAAAA=
Address = 172.16.0.2/32, 2606:4700:110:8a36::1/128
[Peer]
PublicKey = bmXOC+F1FxEMF9dyiK2H5/1SUtzH0JuVo51h2wPfgyo=
Endpoint = engage.cloudflareclient.com:2408
EOF
        ;;
      *getent*) echo "162.159.192.7 engage.cloudflareclient.com" ;;
    esac ;;
  compose)
    shift
    case "$1" in
      ps)
        case "$*" in
          *scanbot*) echo "${STUB_BOT_ID:-}" ;;
          *gluetun*) echo "g1" ;;
        esac ;;
      logs)
        case "$*" in
          *scanbot*)
            if [[ "$*" == *--since* ]]; then printf '%b\n' "${STUB_BOT_LOG_NEW:-${STUB_BOT_LOG}}"
            else printf '%b\n' "${STUB_BOT_LOG}"; fi ;;
          *gluetun*) echo "Public IP address is 1.2.3.4 (Austria)" ;;
          *pinger*) echo "Pinger listening on port 8765" ;;
        esac ;;
    esac ;;
esac
exit 0
"##;

const CURL: &str = r#"#!/usr/bin/env bash
# Stand-in for curl: "downloads" the repository's own copy of the file
out=""; url=""
while [ $# -gt 0 ]; do
  case "$1" in
    -o) out="$2"; shift 2 ;;
    -*) shift ;;
    *) url="$1"; shift ;;
  esac
done
printf '%s\n' "curl ${url}" >> "${STUB_LOG}"
tr -d '\r' < "${STUB_REPO}/$(basename "${url}")" > "${out}"
"#;

// As root: id says 0, chown only logs
const ID_ROOT: &str = r#"#!/usr/bin/env bash
case "$1" in -u|-g) echo 0 ;; *) PATH=/usr/bin:/bin exec id "$@" ;; esac
"#;
const CHOWN: &str = r#"#!/usr/bin/env bash
printf '%s\n' "chown $*" >> "${STUB_LOG}"
"#;

type Env<'a> = &'a [(&'a str, &'a str)];
const SUDO: [(&str, &str); 3] = [("SUDO_UID", "1234"), ("SUDO_GID", "1235"), ("SUDO_USER", "alice")];
const MULLVAD: [(&str, &str); 3] =
    [("SCANBOT_VPN", "mullvad"), ("WIREGUARD_PRIVATE_KEY", KEY), ("WIREGUARD_ADDRESSES", "10.64.1.2/32")];

struct Machine {
    dir: TempDir,
    install: PathBuf,
}

impl Machine {
    fn new() -> Self {
        let dir = TempDir::new();
        std::fs::create_dir(dir.0.join("stubs")).unwrap();
        std::fs::write(dir.0.join("calls.log"), "").unwrap();
        let new = Self { install: dir.0.join("scanbot"), dir };
        new.stub("docker", DOCKER);
        new.stub("curl", CURL);
        new.stub("sleep", "#!/bin/sh\nexit 0\n");
        new
    }

    fn root() -> Self {
        let new = Self::new();
        new.stub("id", ID_ROOT);
        new.stub("chown", CHOWN);
        new
    }

    /// With an install folder and a saved token.
    fn with_token(self) -> Self {
        std::fs::create_dir_all(self.install.join("data")).unwrap();
        self.write("data/token.txt", "a-token\n");
        self
    }

    fn stub(&self, name: &str, text: &str) {
        let path = self.dir.0.join("stubs").join(name);
        std::fs::write(&path, text).unwrap();
        std::fs::set_permissions(&path, PermissionsExt::from_mode(0o755)).unwrap();
    }

    fn run(&self, args: &[&str], env: Env) -> Output {
        let mut command = Command::new("setsid");
        command.args(["--wait", "bash", &format!("{REPO}/install.sh")]).args(args).current_dir(&self.dir.0);
        for (name, _) in std::env::vars() {
            if ["SCANBOT_", "WIREGUARD_", "SUDO_"].iter().any(|p| name.starts_with(p)) || name == "DISCORD_TOKEN" {
                command.env_remove(name);
            }
        }
        let path = format!("{}:{}", self.dir.0.join("stubs").display(), std::env::var("PATH").unwrap());
        command
            .env("PATH", path)
            .env("STUB_LOG", self.dir.0.join("calls.log"))
            .env("STUB_REPO", REPO)
            .env("STUB_BOT_LOG", "Logged in as Scanbot#0001\\nPings through the VPN work (Vienna)")
            .envs(env.iter().copied())
            .output()
            .unwrap()
    }

    #[track_caller]
    fn ok(&self, args: &[&str], env: Env) -> Done {
        finished(&self.run(args, env), 0)
    }

    #[track_caller]
    fn fails(&self, args: &[&str], env: Env) -> Done {
        finished(&self.run(args, env), 1)
    }

    /// The calls to docker, curl and chown with this in them.
    fn called(&self, text: &str) -> Vec<String> {
        read(self.dir.0.join("calls.log")).lines().filter(|call| call.contains(text)).map(String::from).collect()
    }

    fn read(&self, name: &str) -> String {
        read(self.install.join(name))
    }

    fn write(&self, name: &str, text: &str) {
        std::fs::write(self.install.join(name), text).unwrap();
    }
}

#[test]
fn a_first_install_writes_its_files_and_starts_the_bot() {
    let m = Machine::new();
    let done = m.ok(&[], &[("DISCORD_TOKEN", "first-token")]);
    let uid = format!("SCANBOT_UID={}\n", rustix::process::getuid().as_raw());
    has(&m.read(".env"), &[&uid, "SCANBOT_COMPOSE_DIGEST="]);
    lacks(&m.read(".env"), &["DNS_TRANSPORT"]);
    assert_eq!(m.read("data/token.txt"), "first-token\n");
    assert_eq!(mode(m.install.join("data/token.txt")), 0o600);
    assert!(m.install.join("docker-compose.yml").exists() && m.install.join("state").is_dir());
    assert!(!m.called("docker compose up -d --remove-orphans").is_empty());
    has(&done.out, &["Scanbot is running.", "  docker compose logs -f scanbot", "| bash -s -- --token"]);
    has(&done.out, &["DNS-over-TLS (port 853) works from here"]);
    lacks(&done.out, &["sudo"]);
}

#[test]
fn a_network_that_blocks_dns_over_tls_uses_https() {
    let m = Machine::new();
    m.ok(&[], &[("DISCORD_TOKEN", "a-token"), ("STUB_DNS", "1")]);
    has(&m.read(".env"), &["DNS_TRANSPORT=doh"]);
    let m = Machine::new();
    let done = m.ok(&[], &[("DISCORD_TOKEN", "a-token"), ("STUB_DNS", "2")]);
    has(&(done.out + &done.err), &["A container can't reach Quad9"]);
}

#[test]
fn without_a_token_or_a_terminal_it_says_how_to_start_later() {
    let m = Machine::new();
    has(&m.ok(&[], &[]).out, &["No token yet", "&& docker compose up -d"]);
    assert!(m.called("compose up").is_empty());
}

#[test]
fn a_rerun_keeps_the_token_and_the_compose_file() {
    let m = Machine::new();
    m.ok(&[], &[("DISCORD_TOKEN", "a-token")]);
    has(&m.ok(&[], &[]).out, &["Keeping your existing data/token.txt", "docker-compose.yml is up to date"]);
    // Nor does the same token, or --token without a terminal, change anything
    for (args, env) in [(&[][..], &[("DISCORD_TOKEN", "a-token"), ("STUB_BOT_ID", "b1")][..]), (&["--token"], &[])] {
        has(&m.ok(args, env).out, &["Keeping your existing data/token.txt"]);
        assert_eq!(m.read("data/token.txt"), "a-token\n");
    }
    assert!(m.called("restart scanbot").is_empty());
}

#[test]
fn a_new_token_replaces_the_saved_one_and_restarts_the_bot() {
    let m = Machine::new().with_token();
    // The running bot's log still says the old token was rejected: only what it logs after the restart counts
    let env = [
        ("DISCORD_TOKEN", "new-token"),
        ("STUB_BOT_ID", "b1"),
        ("STUB_BOT_LOG", "Improper token: Discord refused it."),
        ("STUB_BOT_LOG_NEW", "Logged in as Scanbot#0001"),
    ];
    has(&m.ok(&[], &env).out, &["Replaced the token", "Scanbot is running."]);
    assert_eq!(m.read("data/token.txt"), "new-token\n");
    assert_eq!(mode(m.install.join("data/token.txt")), 0o600);
    assert!(!m.called("docker compose restart scanbot").is_empty() && !m.called("logs --since").is_empty());
}

#[test]
fn a_rejected_token_points_to_the_token_option() {
    let m = Machine::new().with_token();
    // What the bot really prints
    let main = read(format!("{REPO}/src/main.rs"));
    let refused = main.split('"').find(|text| text.starts_with("Improper token")).unwrap();
    let done = m.fails(&[], &[("STUB_BOT_LOG", &format!("❌ Error: {refused}"))]);
    has(&done.err, &["bash -s -- --token"]);
    assert!(!m.called("docker compose stop scanbot").is_empty());
}

#[test]
fn under_sudo_the_files_belong_to_the_user_and_the_hints_say_sudo() {
    let m = Machine::root();
    let env = [&[("DISCORD_TOKEN", "a-token")][..], &SUDO].concat();
    let done = m.ok(&[], &env);
    has(&m.read(".env"), &["SCANBOT_UID=1234\nSCANBOT_GID=1235\n"]);
    let owned =
        ["1234:1235 .", "1234:1235 .env", "1234:1235 docker-compose.yml", "-R 1234:1235 data", "-R 1234:1235 state"];
    for files in owned {
        assert!(m.called("chown").contains(&format!("chown {files}")), "{files}");
    }
    has(&done.out, &["  sudo docker compose logs -f scanbot", "| sudo bash -s -- --vpn"]);

    let m = Machine::root();
    std::fs::create_dir(&m.install).unwrap(); // A folder that was there already keeps its owner
    m.ok(&[], &env);
    assert!(!m.called("chown").contains(&"chown 1234:1235 .".to_string()));
}

#[test]
fn a_sudo_run_that_stops_early_still_gives_the_files_to_the_user() {
    let m = Machine::root();
    has(&m.ok(&[], &SUDO).out, &["&& sudo docker compose up -d"]); // No token
    assert!(m.called("chown").contains(&"chown 1234:1235 .env".to_string()));
    let m = Machine::root();
    m.fails(&[], &[&[("DISCORD_TOKEN", "a-token"), ("SCANBOT_VPN", "warp"), ("STUB_NO_TUN", "1")][..], &SUDO].concat());
    assert!(m.called("chown").contains(&"chown 1234:1235 .env".to_string()));
}

#[test]
fn an_install_that_ran_the_bot_as_root_moves_to_the_user_on_a_rerun() {
    let m = Machine::root().with_token();
    m.write(".env", "SCANBOT_UID=0\nSCANBOT_GID=0\nTZ=UTC\n");
    has(&m.ok(&[], &SUDO).out, &["The bot now runs as alice instead of root"]);
    has(&m.read(".env"), &["SCANBOT_UID=1234\n"]);
    assert!(m.called("chown").contains(&"chown -R 1234:1235 data".to_string()));
}

#[test]
fn plain_root_runs_the_bot_as_root_and_is_told() {
    let m = Machine::root();
    let done = m.ok(&[], &[("DISCORD_TOKEN", "a-token")]);
    has(&m.read(".env"), &["SCANBOT_UID=0\n"]);
    has(&done.out, &["You're installing as root"]);
    lacks(&done.out, &["sudo docker compose"]);
    assert!(!m.called("chown").iter().any(|call| call.contains("-R") || call.ends_with(" .env")));
}

#[test]
fn mullvad_with_the_fastest_city() {
    let m = Machine::new().with_token();
    let done = m.ok(&[], &MULLVAD);
    has(
        &m.read("vpn.env"),
        &[
            "VPN_SERVICE_PROVIDER=mullvad\n",
            &format!("WIREGUARD_PRIVATE_KEY={KEY}\n"),
            "WIREGUARD_ADDRESSES=10.64.1.2/32\n",
            "SERVER_COUNTRIES=Austria\n",
            "SERVER_CITIES=Vienna\n",
            "HEALTH_RESTART_VPN=off\n",
        ],
    );
    let compose = "COMPOSE_FILE=docker-compose.yml:docker-compose.vpn.yml";
    has(&m.read(".env"), &["VPN_FALLBACK_CITIES=\"Vienna,Belgrade\"", compose]);
    has(&done.out, &["VPN connected", "Pinger ready"]);
    // Without a terminal, "no VPN" keeps the files
    has(&m.ok(&["--vpn"], &[("SCANBOT_VPN", "none")]).out, &["Kept the VPN files"]);
    assert!(m.install.join("vpn.env").exists());
    lacks(&m.read(".env"), &["COMPOSE_FILE="]);
}

#[test]
fn a_vpn_rerun_keeps_your_own_lines_for_the_same_provider_only() {
    let m = Machine::new().with_token();
    m.ok(&[], &MULLVAD);
    m.write("vpn.env", &(m.read("vpn.env") + "WIREGUARD_ENDPOINT_PORT=53\n"));
    let done = m.ok(&["--vpn"], &MULLVAD);
    has(&m.read("vpn.env"), &["# Kept from your previous vpn.env\nWIREGUARD_ENDPOINT_PORT=53\n"]);
    assert_eq!(m.read("vpn.env").matches("HEALTH_RESTART_VPN=off").count(), 1);
    has(&done.out, &["Kept your own vpn.env settings: WIREGUARD_ENDPOINT_PORT"]);

    let proton = [("SCANBOT_VPN", "protonvpn"), ("SCANBOT_VPN_FREE", "yes"), ("WIREGUARD_PRIVATE_KEY", KEY)];
    let done = m.ok(&["--vpn"], &proton);
    has(&m.read("vpn.env"), &["VPN_SERVICE_PROVIDER=protonvpn\n", "FREE_ONLY=on\n"]);
    lacks(&m.read("vpn.env"), &["ENDPOINT_PORT"]);
    has(&done.out, &["vpn.env was for mullvad"]);
}

#[test]
fn no_tun_device_stops_it_before_the_keys_are_needed() {
    let m = Machine::new().with_token();
    let done = m.fails(&[], &[("SCANBOT_VPN", "mullvad"), ("STUB_NO_TUN", "1")]);
    has(&done.err, &["sudo modprobe tun"]);
    assert!(m.called("vpn-select").is_empty() && !m.install.join("vpn.env").exists());
}

#[test]
fn a_named_city_skips_the_ping_test() {
    let m = Machine::new().with_token();
    let done = m.ok(&[], &[&[("SCANBOT_VPN_CITY", "belgrade")][..], &MULLVAD].concat());
    has(&m.read("vpn.env"), &["SERVER_COUNTRIES=Serbia\nSERVER_CITIES=Belgrade\n"]);
    assert!(m.called("vpn-select").iter().all(|call| call.contains("--cities")));
    has(&m.read(".env"), &["VPN_FALLBACK_CITIES=\"Belgrade\""]);
    has(&done.out, &["Without the ping test it stays in that city"]);
}

#[test]
fn a_city_in_two_countries_needs_its_country() {
    let m = Machine::new().with_token();
    let done = m.fails(&[], &[&[("SCANBOT_VPN_CITY", "Paris")][..], &MULLVAD].concat());
    has(&done.err, &["Paris, France; Paris, USA"]);
    m.ok(&["--vpn"], &[&[("SCANBOT_VPN_CITY", "Paris, USA")][..], &MULLVAD].concat());
    has(&m.read("vpn.env"), &["SERVER_COUNTRIES=USA\nSERVER_CITIES=Paris\n"]);
}

#[test]
fn a_failed_ping_test_without_a_terminal_asks_for_a_named_city() {
    let m = Machine::new().with_token();
    let done = m.fails(&[], &[&[("STUB_RANK_FAIL", "1")][..], &MULLVAD].concat());
    has(&done.out, &["Couldn't test the Mullvad locations"]);
    has(&done.err, &["Set SCANBOT_VPN_CITY"]);
}

#[test]
fn warp_keys_survive_a_changed_port_and_mtu() {
    let m = Machine::new().with_token();
    m.ok(&[], &[("SCANBOT_VPN", "warp")]);
    let env = m.read("vpn.env");
    assert!(env.starts_with(&format!("{WARP_MARKER}\n")));
    has(&env, &["WIREGUARD_ENDPOINT_PORT=2408\n"]);
    m.write("vpn.env", &env.replace("PORT=2408", "PORT=500").replace("MTU=1280", "MTU=1200"));
    let done = m.ok(&["--vpn"], &[("SCANBOT_VPN", "warp")]);
    has(&done.out, &["Keeping your existing Cloudflare WARP keys"]);
    has(&m.read("vpn.env"), &["WIREGUARD_ENDPOINT_PORT=500\n", "WIREGUARD_MTU=1200\n"]);
    assert_eq!(m.called("wgcf").len(), 1);
}

#[test]
fn a_custom_vpn_env_is_warp_only_with_warps_port() {
    let custom =
        |port| format!("VPN_SERVICE_PROVIDER=custom\nWIREGUARD_ENDPOINT_PORT={port}\nWIREGUARD_PRIVATE_KEY={KEY}\n");
    // Older WARP keys get the marker and are kept
    let m = Machine::new().with_token();
    m.write("vpn.env", &custom(2408));
    m.ok(&["--vpn"], &[("SCANBOT_VPN", "warp")]);
    assert!(m.read("vpn.env").starts_with(&format!("{WARP_MARKER}\n")) && m.called("wgcf").is_empty());
    // A file you wrote yourself gets new keys
    let m = Machine::new().with_token();
    m.write("vpn.env", &custom(51820));
    m.ok(&["--vpn"], &[("SCANBOT_VPN", "warp")]);
    assert_eq!(m.called("wgcf").len(), 1);
    lacks(&m.read("vpn.env"), &[KEY]);
}
