#![cfg(windows)]

#[path = "support/pipe_access.rs"]
mod pipe_access;
#[path = "support/stdio_client.rs"]
mod stdio_client;

use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use serde_json::json;
use sha2::{Digest, Sha256};
use stdio_client::{fake_acp_entry, sidekick_bin, write_setup, Setup};

struct Serve(Child);

impl Drop for Serve {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn sidekick(dir: &std::path::Path, env: &[(String, String)], subcommand: &str) -> Command {
    let mut command = Command::new(sidekick_bin());
    command.arg(subcommand).current_dir(dir).envs(env.iter().cloned()).stdout(Stdio::piped()).stderr(Stdio::null());
    command
}

#[test]
fn the_serve_pipe_admits_only_the_first_instance_and_the_current_user() {
    let dir = tempfile::tempdir().expect("temp dir");
    let socket = dir.path().join("state").join("sidekick.sock").to_string_lossy().into_owned();
    let env = write_setup(
        dir.path(),
        Setup::new(json!([fake_acp_entry("fake", &[], None)]))
            .config(json!({ "idle_exit_ms": 30_000, "socket_path": socket })),
    );
    let _serve = Serve(sidekick(dir.path(), &env, "serve").stdout(Stdio::null()).spawn().expect("serve starts"));
    let deadline = Instant::now() + Duration::from_secs(20);
    while !String::from_utf8_lossy(&sidekick(dir.path(), &env, "status").output().expect("status runs").stdout).contains("pid: ") {
        assert!(Instant::now() < deadline, "serve answers status within 20 s");
        std::thread::sleep(Duration::from_millis(100));
    }

    let digest = Sha256::digest(socket.as_bytes());
    let hex: String = digest.iter().take(6).map(|byte| format!("{byte:02x}")).collect();
    pipe_access::assert_pipe_admits_only_current_user(&format!("agent-sidekick-{hex}"));
}
