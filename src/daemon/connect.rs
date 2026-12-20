//! `connect`: hello to the socket (spawning `serve` when nothing answers), then a line relay
//! between this process's stdio and the socket that re-dials when the server goes away.

use std::collections::HashSet;
use std::path::Path;
use std::process::Stdio;
use std::time::Duration;

use interprocess::local_socket::tokio::{prelude::*, Stream};
use serde_json::{json, Value};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::sync::mpsc;

use crate::daemon::{dial, hello_line, log_path, prepare_socket_dir, DialError};
use crate::runtime::load_sidekick_config;

pub fn run_connect() -> i32 {
    let runtime = match tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
    {
        Ok(runtime) => runtime,
        Err(error) => {
            eprintln!("agent-sidekick: {error}");
            return 1;
        }
    };
    let code = runtime.block_on(connect());
    runtime.shutdown_background();
    code
}

async fn connect() -> i32 {
    let config = match load_sidekick_config() {
        Ok(config) => config,
        Err(message) => {
            eprintln!("{message}");
            return 1;
        }
    };
    let cwd = match std::env::current_dir() {
        Ok(dir) => dir.to_string_lossy().into_owned(),
        Err(error) => {
            eprintln!("agent-sidekick: cannot read the current directory: {error}");
            return 1;
        }
    };
    match relay(&config.socket_path, &cwd).await {
        Ok(()) => 0,
        Err(message) => {
            eprintln!("agent-sidekick: {message}");
            1
        }
    }
}

/// The client's MCP handshake, kept to replay on a re-dialled server: a server that drained for
/// a newer version, or crashed, comes back without the session's `initialize`.
#[derive(Default)]
struct Handshake {
    initialize: Option<(String, String)>,
    initialized: Option<String>,
}

/// Relays stdio lines to the server, re-dialling whenever the server closes while stdin is open.
/// A request still unanswered when a connection ends gets an error response, so the client
/// never waits on a reply that cannot come.
async fn relay(socket: &Path, cwd: &str) -> Result<(), String> {
    let (to_server, mut from_client) = mpsc::unbounded_channel::<String>();
    tokio::spawn(async move {
        let mut lines = BufReader::new(tokio::io::stdin()).lines();
        while let Ok(Some(line)) = lines.next_line().await {
            if to_server.send(line).is_err() {
                break;
            }
        }
    });
    let mut stdout = tokio::io::stdout();
    let mut handshake = Handshake::default();
    let terminal = std::env::var("HC_TERMINAL_ID").ok();
    let mut pending: HashSet<String> = HashSet::new();
    let mut unsent: Option<String> = None;
    loop {
        let stream = dial_or_start(socket).await?;
        #[allow(deprecated)]
        let (recv_half, mut send_half) = stream.split();
        let mut from_server = BufReader::new(recv_half).lines();
        send_line(&mut send_half, &hello_line(Some(cwd), terminal.as_deref())).await?;
        // An initialize that never reached a server is sent as a plain line below, so the client
        // still gets its reply.
        if let Some((id, line)) = handshake
            .initialize
            .as_ref()
            .filter(|(_, line)| unsent.as_ref() != Some(line))
        {
            replay(
                &mut send_half,
                &mut from_server,
                id,
                line,
                handshake.initialized.as_deref(),
            )
            .await?;
        }
        if let Some(line) = unsent.take() {
            if send_line(&mut send_half, &format!("{line}\n"))
                .await
                .is_err()
            {
                unsent = Some(line);
                continue;
            }
        }
        loop {
            tokio::select! {
                line = from_client.recv() => {
                    let Some(line) = line else {
                        // The server sees the end only once the half is shut down and dropped.
                        let _ = send_half.shutdown().await;
                        drop(send_half);
                        let _ = tokio::time::timeout(Duration::from_secs(2), async {
                            while let Ok(Some(line)) = from_server.next_line().await {
                                let _ = stdout.write_all(format!("{line}\n").as_bytes()).await;
                            }
                        })
                        .await;
                        let _ = stdout.flush().await;
                        return Ok(());
                    };
                    note_client_line(&line, &mut handshake, &mut pending);
                    if send_line(&mut send_half, &format!("{line}\n")).await.is_err() {
                        unsent = Some(line);
                        break;
                    }
                }
                line = from_server.next_line() => {
                    let Ok(Some(line)) = line else { break };
                    if let Some(id) = response_id(&line) {
                        pending.remove(&id);
                    }
                    write_stdout(&mut stdout, &line).await?;
                }
            }
        }
        if let Some(line) = &unsent {
            if let Some(id) = request_id(line) {
                pending.remove(&id);
            }
        }
        for id in pending.drain() {
            let error = json!({
                "jsonrpc": "2.0",
                "id": serde_json::from_str::<Value>(&id).unwrap_or(Value::Null),
                "error": { "code": -32603, "message": "agent-sidekick restarted; call the tool again" },
            });
            write_stdout(&mut stdout, &error.to_string()).await?;
        }
    }
}

async fn send_line(send_half: &mut (impl AsyncWriteExt + Unpin), line: &str) -> Result<(), String> {
    send_half
        .write_all(line.as_bytes())
        .await
        .map_err(|error| format!("cannot write to the server: {error}"))
}

async fn write_stdout(stdout: &mut tokio::io::Stdout, line: &str) -> Result<(), String> {
    stdout
        .write_all(format!("{line}\n").as_bytes())
        .await
        .map_err(|error| format!("cannot write stdout: {error}"))?;
    stdout
        .flush()
        .await
        .map_err(|error| format!("cannot write stdout: {error}"))
}

/// Sends the saved `initialize` and drops its reply, which the client already had from the first
/// server, then the saved `notifications/initialized`.
async fn replay<R: tokio::io::AsyncBufRead + Unpin>(
    send_half: &mut (impl AsyncWriteExt + Unpin),
    from_server: &mut tokio::io::Lines<R>,
    id: &str,
    initialize: &str,
    initialized: Option<&str>,
) -> Result<(), String> {
    send_line(send_half, &format!("{initialize}\n")).await?;
    let answered = tokio::time::timeout(Duration::from_secs(5), async {
        while let Ok(Some(line)) = from_server.next_line().await {
            if response_id(&line).as_deref() == Some(id) {
                return true;
            }
        }
        false
    })
    .await;
    if answered != Ok(true) {
        return Err(
            "the restarted server did not answer initialize; run /mcp and reconnect agent-sidekick"
                .to_owned(),
        );
    }
    if let Some(line) = initialized {
        send_line(send_half, &format!("{line}\n")).await?;
    }
    Ok(())
}

fn note_client_line(line: &str, handshake: &mut Handshake, pending: &mut HashSet<String>) {
    let Ok(message) = serde_json::from_str::<Value>(line) else {
        return;
    };
    match message.get("method").and_then(Value::as_str) {
        Some("initialize") => {
            if let Some(id) = request_id(line) {
                handshake.initialize = Some((id, line.to_owned()));
            }
        }
        Some("notifications/initialized") => handshake.initialized = Some(line.to_owned()),
        _ => {}
    }
    if let Some(id) = request_id(line) {
        pending.insert(id);
    }
}

/// The id of a request (a line with `method` and `id`), serialised so numbers and strings differ.
fn request_id(line: &str) -> Option<String> {
    let message = serde_json::from_str::<Value>(line).ok()?;
    message.get("method")?;
    Some(message.get("id")?.to_string())
}

/// The id of a response (a line with `id` and no `method`).
fn response_id(line: &str) -> Option<String> {
    let message = serde_json::from_str::<Value>(line).ok()?;
    if message.get("method").is_some() {
        return None;
    }
    Some(message.get("id")?.to_string())
}

/// Dials the socket, starting `serve` when nothing answers.
async fn dial_or_start(socket: &Path) -> Result<Stream, String> {
    match dial(socket).await {
        Ok(stream) => return Ok(stream),
        Err(DialError::Refused(message)) => return Err(message),
        Err(DialError::NoServer) => {}
    }
    prepare_socket_dir(socket)?;
    let log = log_path(socket);
    let mut options = std::fs::OpenOptions::new();
    options.create(true).append(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let log_file = options
        .open(&log)
        .map_err(|error| format!("cannot open {}: {error}", log.display()))?;
    let stdout_log = log_file
        .try_clone()
        .map_err(|error| format!("cannot open {}: {error}", log.display()))?;
    let exe = std::env::current_exe()
        .map_err(|error| format!("cannot find the current executable: {error}"))?;
    let mut command = std::process::Command::new(&exe);
    command
        .arg("serve")
        .stdin(Stdio::null())
        .stdout(Stdio::from(stdout_log))
        .stderr(Stdio::from(log_file));
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        unsafe {
            command.pre_exec(|| {
                if libc::setsid() == -1 {
                    Err(std::io::Error::last_os_error())
                } else {
                    Ok(())
                }
            });
        }
    }
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        command.creation_flags(0x00000008 | 0x00000200);
    }
    let mut child = command
        .spawn()
        .map_err(|error| format!("cannot start {}: {error}", exe.display()))?;
    let _ = std::thread::spawn(move || child.wait());
    let started = tokio::time::Instant::now();
    loop {
        tokio::time::sleep(Duration::from_millis(100)).await;
        match dial(socket).await {
            Ok(stream) => return Ok(stream),
            Err(DialError::Refused(message)) => return Err(message),
            Err(DialError::NoServer) => {
                if started.elapsed() >= Duration::from_secs(5) {
                    return Err(format!(
                        "the server did not start within 5 s; see {}",
                        log.display()
                    ));
                }
            }
        }
    }
}
