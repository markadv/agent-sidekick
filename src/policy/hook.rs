use interprocess::local_socket::{
    tokio::{prelude::*, Stream},
    Name,
};
#[cfg(unix)]
use interprocess::local_socket::GenericFilePath;
#[cfg(windows)]
use interprocess::local_socket::GenericNamespaced;
use serde_json::Value;
use std::io::{Read, Write};
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};

const TIMEOUT: Duration = Duration::from_millis(5000);

pub struct HookOutcome {
    pub code: i32,
    pub stdout: String,
    pub stderr: String,
}

fn deny_outcome(reason: &str) -> HookOutcome {
    let verdict = serde_json::json!({
        "hookSpecificOutput": {
            "hookEventName": "PreToolUse",
            "permissionDecision": "deny",
            "permissionDecisionReason": reason,
        }
    });
    HookOutcome {
        code: 2,
        stdout: format!("{verdict}\n"),
        stderr: format!("{reason}\n"),
    }
}

#[cfg(unix)]
fn socket_name(socket: &str) -> std::io::Result<Name<'_>> {
    socket.to_fs_name::<GenericFilePath>()
}

#[cfg(windows)]
fn socket_name(socket: &str) -> std::io::Result<Name<'_>> {
    let path = std::path::Path::new(socket);
    let pipe = path
        .parent()
        .and_then(|parent| parent.file_name())
        .unwrap_or_else(|| path.as_os_str());
    pipe.to_ns_name::<GenericNamespaced>()
}

fn handle_reply(reply: &[u8]) -> HookOutcome {
    let text = String::from_utf8_lossy(reply);
    let trimmed = text.trim();
    let verdict = serde_json::from_str::<Value>(trimmed).ok();
    let output = verdict
        .as_ref()
        .and_then(|value| value.get("hookSpecificOutput"));
    let decision = output
        .and_then(|value| value.get("permissionDecision"))
        .and_then(Value::as_str);

    if decision == Some("allow") {
        return HookOutcome {
            code: 0,
            stdout: format!("{trimmed}\n"),
            stderr: String::new(),
        };
    }

    let reason = if decision == Some("deny") {
        output
            .and_then(|value| value.get("permissionDecisionReason"))
            .and_then(Value::as_str)
            .unwrap_or("denied by bridge policy")
    } else {
        "policy socket returned no usable verdict"
    };
    deny_outcome(reason)
}

pub async fn run_hook(payload: Vec<u8>, socket: Option<String>) -> HookOutcome {
    let Some(socket) = socket.filter(|value| !value.is_empty()) else {
        return deny_outcome("policy hook failed: SIDEKICK_POLICY_SOCKET is not set");
    };

    let exchange = async {
        let name = socket_name(&socket)?;
        let mut stream = Stream::connect(name).await?;
        stream
            .write_all(&(payload.len() as u32).to_be_bytes())
            .await?;
        stream.write_all(&payload).await?;
        let mut reply = Vec::new();
        stream.read_to_end(&mut reply).await?;
        Ok::<Vec<u8>, std::io::Error>(reply)
    };

    let reply = match tokio::time::timeout(TIMEOUT, exchange).await {
        Ok(Ok(reply)) => reply,
        Ok(Err(err)) => return deny_outcome(&format!("policy socket failed: {err}")),
        Err(_) => return deny_outcome("policy socket timed out after 5000ms"),
    };
    handle_reply(&reply)
}

pub fn run_from_process() -> i32 {
    let outcome = std::panic::catch_unwind(|| {
        let mut payload = Vec::new();
        let mut stdin = std::io::stdin();
        if let Err(err) = stdin.read_to_end(&mut payload) {
            return deny_outcome(&format!("policy hook failed: {err}"));
        }
        let socket = std::env::var("SIDEKICK_POLICY_SOCKET").ok();
        let runtime = match tokio::runtime::Builder::new_current_thread().enable_all().build() {
            Ok(runtime) => runtime,
            Err(err) => return deny_outcome(&format!("policy hook failed: {err}")),
        };
        runtime.block_on(run_hook(payload, socket))
    })
    .unwrap_or_else(|_| deny_outcome("policy hook failed: panic"));

    let mut stderr = std::io::stderr();
    let _ = stderr.write_all(outcome.stderr.as_bytes());
    let _ = stderr.flush();
    let mut stdout = std::io::stdout();
    let _ = stdout.write_all(outcome.stdout.as_bytes());
    let _ = stdout.flush();
    outcome.code
}

#[cfg(test)]
mod tests {
    use super::run_hook;
    use interprocess::local_socket::{tokio::prelude::*, tokio::Listener, ListenerOptions};
    use std::time::{Duration, Instant};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    const PAYLOAD: &[u8] = br#"{"tool_name":"Bash","tool_input":{"command":"ls"}}"#;

    fn fresh_socket() -> (tempfile::TempDir, String) {
        let dir = tempfile::tempdir().unwrap();
        let socket = dir.path().join("policy.sock").to_str().unwrap().to_owned();
        (dir, socket)
    }

    fn listener_for(socket: &str) -> Listener {
        let name = super::socket_name(socket).unwrap();
        ListenerOptions::new().name(name).create_tokio().unwrap()
    }

    fn spawn_reply_server(listener: Listener, reply: &'static str) -> tokio::task::JoinHandle<()> {
        tokio::spawn(async move {
            let mut conn = listener.accept().await.unwrap();
            let mut length = [0; 4];
            conn.read_exact(&mut length).await.unwrap();
            let mut payload = vec![0; u32::from_be_bytes(length) as usize];
            conn.read_exact(&mut payload).await.unwrap();
            assert_eq!(payload.as_slice(), PAYLOAD);
            conn.write_all(reply.as_bytes()).await.unwrap();
            drop(conn);
        })
    }

    #[tokio::test]
    async fn allow_verdict_exits_zero_and_prints_the_reply_line() {
        let (_dir, socket) = fresh_socket();
        let reply = concat!(
            r#"{"hookSpecificOutput":{"hookEventName":"PreToolUse","permissionDecision":"allow"}}"#,
            "\n"
        );
        let server = spawn_reply_server(listener_for(&socket), reply);

        let outcome = run_hook(PAYLOAD.to_vec(), Some(socket)).await;

        assert_eq!(outcome.code, 0);
        assert_eq!(outcome.stdout, reply);
        assert_eq!(outcome.stderr, "");
        server.await.unwrap();
    }

    #[tokio::test]
    async fn deny_verdict_exits_two_and_prints_the_reason() {
        let (_dir, socket) = fresh_socket();
        let reply = concat!(
            r#"{"hookSpecificOutput":{"hookEventName":"PreToolUse","permissionDecision":"deny","permissionDecisionReason":"command is a git push"}}"#,
            "\n"
        );
        let server = spawn_reply_server(listener_for(&socket), reply);

        let outcome = run_hook(PAYLOAD.to_vec(), Some(socket)).await;

        assert_eq!(outcome.code, 2);
        assert_eq!(
            outcome.stdout,
            concat!(
                r#"{"hookSpecificOutput":{"hookEventName":"PreToolUse","permissionDecision":"deny","permissionDecisionReason":"command is a git push"}}"#,
                "\n"
            )
        );
        assert_eq!(outcome.stderr, "command is a git push\n");
        server.await.unwrap();
    }

    #[tokio::test]
    async fn missing_socket_file_exits_two_with_a_deny() {
        let (_dir, socket) = fresh_socket();

        let outcome = run_hook(PAYLOAD.to_vec(), Some(socket)).await;

        assert_eq!(outcome.code, 2);
        assert!(outcome.stderr.starts_with("policy socket failed: "));
        assert!(outcome.stdout.contains(r#""permissionDecision":"deny""#));
        assert!(outcome.stdout.contains("policy socket failed: "));
    }

    #[tokio::test]
    async fn unanswered_socket_times_out_closed_in_under_six_seconds() {
        let (_dir, socket) = fresh_socket();
        let listener = listener_for(&socket);
        let server = tokio::spawn(async move {
            let mut conn = listener.accept().await.unwrap();
            let mut length = [0; 4];
            conn.read_exact(&mut length).await.unwrap();
            let mut payload = vec![0; u32::from_be_bytes(length) as usize];
            conn.read_exact(&mut payload).await.unwrap();
            assert_eq!(payload.as_slice(), PAYLOAD);
            std::future::pending::<()>().await;
        });

        let started = Instant::now();
        let outcome = run_hook(PAYLOAD.to_vec(), Some(socket)).await;
        let elapsed = started.elapsed();

        assert_eq!(outcome.code, 2);
        assert_eq!(outcome.stderr, "policy socket timed out after 5000ms\n");
        assert!(outcome.stdout.contains("policy socket timed out after 5000ms"));
        assert!(elapsed < Duration::from_secs(6));
        server.abort();
    }

    #[tokio::test]
    async fn empty_reply_is_denied_as_no_usable_verdict() {
        let (_dir, socket) = fresh_socket();
        let server = spawn_reply_server(listener_for(&socket), "");

        let outcome = run_hook(PAYLOAD.to_vec(), Some(socket)).await;

        assert_eq!(outcome.code, 2);
        assert_eq!(outcome.stderr, "policy socket returned no usable verdict\n");
        assert_eq!(
            outcome.stdout,
            concat!(
                r#"{"hookSpecificOutput":{"hookEventName":"PreToolUse","permissionDecision":"deny","permissionDecisionReason":"policy socket returned no usable verdict"}}"#,
                "\n"
            )
        );
        server.await.unwrap();
    }
}
