//! install.sh against a fake `curl`: what it asks for, and what it says when no release is found.
#![cfg(unix)]

use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::process::Command;

const NOT_FOUND: &str = "Could not find the latest release. Check your connection, or open https://github.com/markadv/agent-sidekick/releases\n";

/// Logs its last argument, the URL. A HEAD request prints FAKE_LATEST and exits FAKE_EXIT; a download fails.
const FAKE_CURL: &str = r#"#!/bin/sh
for url; do :; done
echo "$url" >> "$FAKE_LOG"
case "$1" in *I*) printf %s "$FAKE_LATEST"; exit "$FAKE_EXIT" ;; esac
exit 22
"#;

struct Run {
    success: bool,
    stderr: String,
    requests: Vec<String>,
}

fn install(latest_url: &str, curl_exit: &str) -> Run {
    let home = tempfile::tempdir().expect("temporary home");
    let bin = home.path().join("fake-bin");
    fs::create_dir(&bin).expect("fake bin folder");
    let curl = bin.join("curl");
    fs::write(&curl, FAKE_CURL).expect("fake curl is written");
    fs::set_permissions(&curl, fs::Permissions::from_mode(0o755)).expect("fake curl is executable");
    let log = home.path().join("requests");
    let path = std::env::var("PATH").expect("PATH is set");
    let output = Command::new("sh")
        .arg(concat!(env!("CARGO_MANIFEST_DIR"), "/install.sh"))
        .env("HOME", home.path())
        .env("PATH", format!("{}:{path}", bin.display()))
        .env("FAKE_LOG", &log)
        .env("FAKE_LATEST", latest_url)
        .env("FAKE_EXIT", curl_exit)
        .output()
        .expect("install.sh runs");
    Run {
        success: output.status.success(),
        stderr: String::from_utf8(output.stderr).expect("stderr is UTF-8"),
        requests: fs::read_to_string(&log)
            .expect("curl was called")
            .lines()
            .map(str::to_owned)
            .collect(),
    }
}

#[test]
fn without_a_latest_release_it_says_so_and_downloads_nothing() {
    for (case, latest_url, curl_exit) in [
        ("curl fails", "https://github.com/markadv/agent-sidekick/releases/tag/v1.2.3", "6"),
        ("no release", "https://github.com/markadv/agent-sidekick/releases", "0"),
    ] {
        let run = install(latest_url, curl_exit);

        assert!(!run.success, "{case}");
        assert_eq!(run.stderr, NOT_FOUND, "{case}");
        assert_eq!(
            run.requests,
            ["https://github.com/markadv/agent-sidekick/releases/latest"],
            "{case}"
        );
    }
}

#[test]
fn a_release_tag_is_the_one_it_downloads() {
    let run = install("https://github.com/markadv/agent-sidekick/releases/tag/v1.2.3", "0");

    assert_eq!(run.requests.len(), 2, "{:?}", run.requests);
    assert!(
        run.requests[1].starts_with(
            "https://github.com/markadv/agent-sidekick/releases/download/v1.2.3/agent-sidekick-v1.2.3-"
        ),
        "{}",
        run.requests[1]
    );
}
