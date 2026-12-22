#![cfg(windows)]

#[path = "../src/daemon/socket_security.rs"]
mod socket_security;
#[path = "support/pipe_access.rs"]
mod pipe_access;
#[path = "support/stdio_client.rs"]
mod stdio_client;

use std::io;
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use interprocess::local_socket::{GenericNamespaced, ListenerOptions, ToNsName};
use serde_json::json;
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
fn the_serve_pipe_admits_only_the_current_user() {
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

    let pipe = socket_security::pipe_name(std::path::Path::new(&socket));
    pipe_access::assert_pipe_admits_only_current_user(&pipe);
    // The dial check trusts the owner; an elevated runner's default owner would be BUILTIN\Administrators.
    let client = std::fs::OpenOptions::new().read(true).open(format!(r"\\.\pipe\{pipe}")).expect("client opens the pipe");
    let owner = socket_security::object_owner_sid(std::os::windows::io::AsRawHandle::as_raw_handle(&client)).expect("owner SID");
    assert_eq!(owner, socket_security::current_user_sid().expect("current user SID"));
}

#[tokio::test]
async fn the_serve_listener_refuses_a_taken_pipe_name() {
    let dir = tempfile::tempdir().expect("temp dir");
    let pipe = socket_security::pipe_name(&dir.path().join("state").join("sidekick.sock"));
    let name = pipe.to_ns_name::<GenericNamespaced>().expect("pipe name converts");
    let _squatter = ListenerOptions::new().name(name.clone()).create_sync().expect("squatter binds the pipe");

    let error = socket_security::listen(name).expect_err("serve's listener binds a taken pipe");
    assert_eq!(error.kind(), io::ErrorKind::PermissionDenied);
}
