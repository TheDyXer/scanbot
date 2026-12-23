//! `fake` has a stand-in for Discord and the other services; `bot` runs the whole bot against it. The other files test
//! one part each.
mod api;
mod bot;
mod fake;
mod geo;
mod jobs;
mod ping;
mod registry;
mod report;
mod settings;
mod targets;
mod vpn;

use std::path::{Path, PathBuf};

use crate::arguments;
use crate::config::Settings;

/// The bot's settings with these environment variables.
fn settings_with(variables: &[(&str, &str)]) -> Result<Settings, String> {
    let env = |name: &str| variables.iter().find(|(n, _)| *n == name).map(|(_, value)| value.to_string());
    Settings::load(&env, Path::new("/app"))
}

fn settings() -> Settings {
    settings_with(&[]).unwrap()
}

/// A folder that's deleted at the end of the test.
struct TempDir(PathBuf);

impl TempDir {
    fn new() -> Self {
        let path = std::env::temp_dir().join(format!("scanbot-test-{:016x}", fastrand::u64(..)));
        std::fs::create_dir_all(&path).unwrap();
        Self(path)
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

#[test]
fn commands_from_before_the_rust_version_still_work() {
    let run = |args: &[&str]| arguments(args.iter().map(|arg| arg.to_string()).collect());
    let health = "import urllib.request; urllib.request.urlopen('http://127.0.0.1:8765/health', timeout=3)";
    assert_eq!(run(&["python", "/app/bot.py"]), [""; 0]);
    assert_eq!(run(&["python", "/app/pinger.py"]), ["pinger"]);
    assert_eq!(run(&["/usr/local/bin/python", "-c", health])[0], "health");
    assert_eq!(run(&["python", "-c", "socket.create_connection((\"9.9.9.9\", port), 5)"])[0], "dns-check");
    let select = ["python", "/app/vpn_select.py", "--provider", "mullvad", "--cities"];
    assert_eq!(run(&select), ["vpn-select", "--provider", "mullvad", "--cities"]);
    assert_eq!(run(&["python"]), ["python"]); // Not a command: main says which there are
    assert_eq!(run(&["/app/scanbot", "pinger"]), ["pinger"]);
    assert_eq!(run(&["/app/scanbot"]), [""; 0]);
}
