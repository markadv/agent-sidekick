//! `serve`: binds the socket, runs the pool, one MCP server per hello connection, answers
//! control requests, drains and exits.

#[cfg(unix)]
use std::fs;
use std::fs::{OpenOptions, TryLockError};
#[cfg(unix)]
use std::io;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use interprocess::local_socket::tokio::prelude::*;
use interprocess::local_socket::ListenerOptions;
use rmcp::ServiceExt;
use serde_json::json;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio_util::sync::CancellationToken;

use crate::config::roles::Roles;
use crate::daemon::control::current_rss_bytes;
use crate::daemon::{
    dial, is_newer, lock_path, parse_first_line, prepare_socket_dir, socket_name, ControlRequest,
    FirstLine, StatusReport, VERSION,
};
use crate::pool::Pool;
use crate::runtime::{load_runtime, load_sidekick_config};
use crate::tools::Owed;
use crate::watch::{unknown_run_line, WatchMsg};

struct ServeState {
    pool: Pool,
    roles: Arc<Roles>,
    owed: Option<Owed>,
    default_timeout_ms: u64,
    idle_exit_ms: u64,
    started: Instant,
    connections: AtomicUsize,
    next_owner: AtomicUsize,
    drain_when_idle: AtomicBool,
    draining: AtomicBool,
    force: AtomicBool,
    stop: CancellationToken,
}

/// Streams one run's feed to a watcher until its final state, starting with the state it is in now;
/// an unknown token gets one error line.
async fn stream_watch(
    pool: &Pool,
    token: &str,
    out: &mut (impl AsyncWriteExt + Unpin),
) {
    let Some((current, mut feed)) = pool.watch(token) else {
        let _ = out.write_all(unknown_run_line().as_bytes()).await;
        return;
    };
    if out.write_all(WatchMsg::State(current).wire().as_bytes()).await.is_err() || current.is_final() {
        return;
    }
    loop {
        match feed.recv().await {
            Ok(message) => {
                if out.write_all(message.wire().as_bytes()).await.is_err() {
                    return;
                }
                if matches!(message, WatchMsg::State(state) if state.is_final()) {
                    return;
                }
            }
            Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => {}
            Err(tokio::sync::broadcast::error::RecvError::Closed) => return,
        }
    }
}

/// Exit code: 0 after a clean stop or when another serve already holds the socket, 1 on a
/// refused socket dir, a config error or a failed bind.
pub fn run_serve() -> i32 {
    let config = match load_sidekick_config() {
        Ok(config) => config,
        Err(message) => {
            eprintln!("{message}");
            return 1;
        }
    };
    if let Err(message) = prepare_socket_dir(&config.socket_path) {
        eprintln!("{message}");
        return 1;
    }

    let socket = config.socket_path.clone();
    let lock_path = lock_path(&socket);
    let mut options = OpenOptions::new();
    options.read(true).write(true).create(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let lock_file = match options.open(&lock_path) {
        Ok(file) => file,
        Err(error) => {
            eprintln!(
                "agent-sidekick: cannot open {}: {error}",
                lock_path.display()
            );
            return 1;
        }
    };

    let lock_started = Instant::now();
    let mut probe_runtime = None;
    loop {
        match lock_file.try_lock() {
            Ok(()) => break,
            Err(TryLockError::WouldBlock) => {
                if probe_runtime.is_none() {
                    probe_runtime = tokio::runtime::Builder::new_current_thread()
                        .enable_all()
                        .build()
                        .ok();
                }
                let running = probe_runtime
                    .as_ref()
                    .is_some_and(|runtime| runtime.block_on(dial(&socket)).is_ok());
                if running {
                    return 0;
                }
                if lock_started.elapsed() >= Duration::from_secs(10) {
                    eprintln!(
                        "agent-sidekick: socket lock held for 10 s: {}",
                        lock_path.display()
                    );
                    return 1;
                }
                std::thread::sleep(Duration::from_millis(100));
            }
            Err(error) => {
                eprintln!(
                    "agent-sidekick: cannot lock {}: {error}",
                    lock_path.display()
                );
                return 1;
            }
        }
    }

    let runtime =
        match load_runtime("run agent-sidekick restart, then /mcp and reconnect agent-sidekick") {
            Ok(runtime) => runtime,
            Err(message) => {
                eprintln!("{message}");
                return 1;
            }
        };

    #[cfg(unix)]
    match fs::remove_file(&socket) {
        Ok(()) => {}
        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
        Err(error) => {
            eprintln!(
                "agent-sidekick: cannot remove stale socket {}: {error}",
                socket.display()
            );
            return 1;
        }
    }

    let executor = match tokio::runtime::Runtime::new() {
        Ok(executor) => executor,
        Err(error) => {
            eprintln!("agent-sidekick: {error}");
            return 1;
        }
    };

    let name = match socket_name(&socket) {
        Ok(name) => name,
        Err(error) => {
            eprintln!(
                "agent-sidekick: cannot name socket {}: {error}",
                socket.display()
            );
            return 1;
        }
    };
    // The tokio listener registers with the reactor, so it is made inside the runtime.
    let created = {
        let _enter = executor.enter();
        ListenerOptions::new().name(name).create_tokio()
    };
    let listener = match created {
        Ok(listener) => listener,
        Err(error) => {
            eprintln!(
                "agent-sidekick: cannot bind socket {}: {error}",
                socket.display()
            );
            return 1;
        }
    };
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        if let Err(error) = fs::set_permissions(&socket, fs::Permissions::from_mode(0o600)) {
            eprintln!(
                "agent-sidekick: cannot secure socket {}: {error}",
                socket.display()
            );
            return 1;
        }
    }

    let crate::runtime::Runtime {
        pool, roles, owed, ..
    } = runtime;
    let state = Arc::new(ServeState {
        pool,
        roles,
        owed,
        default_timeout_ms: config.default_timeout_ms as u64,
        idle_exit_ms: config.idle_exit_ms as u64,
        started: Instant::now(),
        connections: AtomicUsize::new(0),
        next_owner: AtomicUsize::new(0),
        drain_when_idle: AtomicBool::new(false),
        draining: AtomicBool::new(false),
        force: AtomicBool::new(false),
        stop: CancellationToken::new(),
    });

    executor.block_on(async move {
        let accept_stop = state.stop.child_token();
        let monitor_state = Arc::clone(&state);
        #[cfg(unix)]
        let monitor_socket = socket.clone();
        let monitor_accept_stop = accept_stop.clone();
        let monitor = tokio::spawn(async move {
            let tick_ms = (monitor_state.idle_exit_ms / 4).clamp(10, 1000);
            let shutdown = crate::util::shutdown_signal();
            tokio::pin!(shutdown);
            let mut idle_since: Option<Instant> = None;
            let mut drain_started = false;
            loop {
                tokio::select! {
                    _ = &mut shutdown => break,
                    _ = tokio::time::sleep(Duration::from_millis(tick_ms)) => {}
                }

                let turns = monitor_state.pool.busy_lanes().len();
                if monitor_state.force.load(Ordering::Relaxed) {
                    break;
                }
                if monitor_state.drain_when_idle.load(Ordering::Relaxed) && turns == 0 {
                    monitor_state.draining.store(true, Ordering::Relaxed);
                }
                if monitor_state.draining.load(Ordering::Relaxed) {
                    if !drain_started {
                        drain_started = true;
                        monitor_state.pool.set_draining(true);
                        monitor_accept_stop.cancel();
                        #[cfg(unix)]
                        match fs::remove_file(&monitor_socket) {
                            Ok(()) => {}
                            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
                            Err(error) => {
                                eprintln!("agent-sidekick: cannot remove socket {}: {error}", monitor_socket.display());
                            }
                        }
                    }
                    if turns == 0 {
                        break;
                    }
                    idle_since = None;
                    continue;
                }

                if monitor_state.connections.load(Ordering::Relaxed) == 0 && turns == 0 {
                    let idle = idle_since.get_or_insert_with(Instant::now);
                    if idle.elapsed() >= Duration::from_millis(monitor_state.idle_exit_ms) {
                        break;
                    }
                } else {
                    idle_since = None;
                }
            }
            monitor_state.stop.cancel();
        });

        loop {
            tokio::select! {
                _ = accept_stop.cancelled() => break,
                accepted = listener.accept() => {
                    match accepted {
                        Ok(stream) => {
                            let state = Arc::clone(&state);
                            tokio::spawn(async move {
                                #[allow(deprecated)]
                                let (recv_half, mut send_half) = stream.split();
                                let mut reader = BufReader::new(recv_half);
                                let mut first_line = String::new();
                                let first = match tokio::time::timeout(
                                    Duration::from_secs(5),
                                    reader.read_line(&mut first_line),
                                )
                                .await
                                {
                                    Ok(Ok(0)) => return,
                                    Ok(Ok(_)) => match parse_first_line(&first_line) {
                                        Ok(first) => first,
                                        Err(_) => return,
                                    },
                                    Ok(Err(_)) | Err(_) => return,
                                };

                                match first {
                                    FirstLine::Hello { version, cwd, terminal } => {
                                        state.connections.fetch_add(1, Ordering::Relaxed);
                                        if is_newer(&version, VERSION) {
                                            state.drain_when_idle.store(true, Ordering::Relaxed);
                                        }
                                        let owner = format!(
                                            "conn-{}",
                                            state.next_owner.fetch_add(1, Ordering::Relaxed) + 1
                                        );
                                        if let Some(terminal) = &terminal {
                                            state.pool.set_terminal(&owner, terminal);
                                        }
                                        let tools = crate::tools::Tools::new(
                                            state.pool.for_owner(&owner),
                                            state.default_timeout_ms,
                                            cwd,
                                            Some(Arc::clone(&state.roles)),
                                            state.owed.as_ref().map(Arc::clone),
                                        );
                                        let served = match tools.serve((reader, send_half)).await {
                                            Ok(served) => served,
                                            Err(error) => {
                                                eprintln!("agent-sidekick: {error}");
                                                state.pool.release(&owner);
                                                state.pool.clear_terminal(&owner);
                                                state.connections.fetch_sub(1, Ordering::Relaxed);
                                                return;
                                            }
                                        };
                                        let cancel = served.cancellation_token();
                                        tokio::select! {
                                            _ = served.waiting() => {}
                                            _ = state.stop.cancelled() => cancel.cancel(),
                                        }
                                        state.pool.release(&owner);
                                        state.pool.clear_terminal(&owner);
                                        state.connections.fetch_sub(1, Ordering::Relaxed);
                                    }
                                    FirstLine::Watch { token } => {
                                        stream_watch(&state.pool, &token, &mut send_half).await;
                                        let _ = send_half.shutdown().await;
                                    }
                                    FirstLine::Control(ControlRequest::Status) => {
                                        let (lanes, orphans) = state.pool.lane_counts();
                                        let report = StatusReport {
                                            version: VERSION.to_owned(),
                                            pid: std::process::id(),
                                            connections: state.connections.load(Ordering::Relaxed),
                                            lanes,
                                            turns_in_flight: state.pool.busy_lanes().len(),
                                            orphans,
                                            uptime_s: state.started.elapsed().as_secs(),
                                            rss_bytes: current_rss_bytes(),
                                            draining: state.draining.load(Ordering::Relaxed),
                                        };
                                        if let Ok(line) = serde_json::to_string(&report) {
                                            let _ = send_half.write_all(line.as_bytes()).await;
                                            let _ = send_half.write_all(b"\n").await;
                                        }
                                        let _ = send_half.shutdown().await;
                                    }
                                    FirstLine::Control(ControlRequest::Restart { force }) => {
                                        state.draining.store(true, Ordering::Relaxed);
                                        if force {
                                            state.force.store(true, Ordering::Relaxed);
                                        }
                                        let reply = json!({
                                            "ok": true,
                                            "turns_in_flight": state.pool.busy_lanes().len(),
                                        });
                                        let _ = send_half.write_all(reply.to_string().as_bytes()).await;
                                        let _ = send_half.write_all(b"\n").await;
                                        let _ = send_half.shutdown().await;
                                    }
                                }
                            });
                        }
                        Err(error) => {
                            eprintln!("agent-sidekick: socket accept failed: {error}");
                        }
                    }
                }
            }
        }
        drop(listener);

        // A drain ends the accept loop early; the monitor decides when to stop (turns at zero).
        let _ = monitor.await;
        #[cfg(unix)]
        match fs::remove_file(&socket) {
            Ok(()) => {}
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => {
                eprintln!("agent-sidekick: cannot remove socket {}: {error}", socket.display());
            }
        }
        state.pool.shutdown().await;
        0
    })
}

#[cfg(test)]
mod tests {
    use super::stream_watch;
    use crate::pool::harness::harness;
    use crate::pool::{lock, Pool, SendOptions, WatcherLauncher};
    use std::sync::{Arc, Mutex};

    #[tokio::test(flavor = "multi_thread")]
    async fn a_settled_runs_watcher_reads_its_final_state_and_the_stream_ends() {
        let mut h = harness();
        let tokens: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
        let sink = Arc::clone(&tokens);
        let launcher: WatcherLauncher = Arc::new(move |launch| lock(&sink).push(launch.token.clone()));
        h.deps.launch_watcher = Some(launcher);
        let pool = Pool::new(h.deps);
        pool.set_terminal("local", "t1z");
        pool.send("/repo", "go", SendOptions::default()).await;
        let token = lock(&tokens).last().cloned().expect("one launch");

        let mut out: Vec<u8> = Vec::new();
        stream_watch(&pool, &token, &mut out).await;

        assert_eq!(String::from_utf8(out).unwrap(), "{\"state\":\"done\"}\n");
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn an_unknown_token_gets_one_unknown_run_line() {
        let pool = Pool::new(harness().deps);

        let mut out: Vec<u8> = Vec::new();
        stream_watch(&pool, "0-0", &mut out).await;

        assert_eq!(String::from_utf8(out).unwrap(), "{\"error\":\"unknown run\"}\n");
    }
}
