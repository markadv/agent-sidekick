//! `status` and `restart`: one control line to the running server, one reply line back.

use std::time::Duration;

use interprocess::local_socket::tokio::Stream;
use serde_json::Value;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

use crate::daemon::{control_line, dial, ControlRequest, DialError, StatusReport};
use crate::runtime::load_sidekick_config;

pub fn run_status() -> i32 {
    let runtime = match tokio::runtime::Builder::new_current_thread().enable_all().build() {
        Ok(runtime) => runtime,
        Err(error) => {
            eprintln!("agent-sidekick: {error}");
            return 1;
        }
    };
    let code = runtime.block_on(status());
    runtime.shutdown_background();
    code
}

pub fn run_restart(force: bool) -> i32 {
    let runtime = match tokio::runtime::Builder::new_current_thread().enable_all().build() {
        Ok(runtime) => runtime,
        Err(error) => {
            eprintln!("agent-sidekick: {error}");
            return 1;
        }
    };
    let code = runtime.block_on(restart(force));
    runtime.shutdown_background();
    code
}

async fn status() -> i32 {
    let config = match load_sidekick_config() {
        Ok(config) => config,
        Err(message) => {
            eprintln!("{message}");
            return 1;
        }
    };
    let stream = match dial(&config.socket_path).await {
        Ok(stream) => stream,
        Err(DialError::NoServer) => {
            println!("not running");
            return 1;
        }
        Err(DialError::Refused(message)) => {
            eprintln!("agent-sidekick: {message}");
            return 1;
        }
    };
    let Some(line) = reply_line(stream, ControlRequest::Status).await else {
        eprintln!("agent-sidekick: no status reply");
        return 1;
    };
    let Ok(report) = serde_json::from_str::<StatusReport>(line.trim()) else {
        eprintln!("agent-sidekick: no status reply");
        return 1;
    };
    print!("{}", format_status(&report));
    0
}

async fn restart(force: bool) -> i32 {
    let config = match load_sidekick_config() {
        Ok(config) => config,
        Err(message) => {
            eprintln!("{message}");
            return 1;
        }
    };
    let stream = match dial(&config.socket_path).await {
        Ok(stream) => stream,
        Err(DialError::NoServer) => {
            println!("not running");
            return 0;
        }
        Err(DialError::Refused(message)) => {
            eprintln!("agent-sidekick: {message}");
            return 1;
        }
    };
    let Some(line) = reply_line(stream, ControlRequest::Restart { force }).await else {
        eprintln!("agent-sidekick: no restart reply");
        return 1;
    };
    let mut turns_in_flight = None;
    if let Ok(value) = serde_json::from_str::<Value>(line.trim()) {
        if value.get("ok").and_then(Value::as_bool) == Some(true) {
            turns_in_flight = value.get("turns_in_flight").and_then(Value::as_u64);
        }
    }
    let Some(turns_in_flight) = turns_in_flight else {
        eprintln!("agent-sidekick: no restart reply");
        return 1;
    };
    if force {
        println!("stopping now");
    } else if turns_in_flight == 0 {
        println!("draining: exits now");
    } else {
        println!("draining: exits after {turns_in_flight} turns in flight finish");
    }
    0
}

async fn reply_line(mut stream: Stream, request: ControlRequest) -> Option<String> {
    if stream.write_all(control_line(request).as_bytes()).await.is_err() {
        return None;
    }
    let mut reader = BufReader::new(stream);
    let mut line = String::new();
    match tokio::time::timeout(Duration::from_secs(5), reader.read_line(&mut line)).await {
        Ok(Ok(0)) | Ok(Err(_)) | Err(_) => None,
        Ok(Ok(_)) => Some(line),
    }
}

fn format_status(report: &StatusReport) -> String {
    let rss = match report.rss_bytes {
        Some(bytes) => format!("{:.1} MB", bytes as f64 / 1_048_576.0),
        None => "unknown".to_owned(),
    };
    format!(
        "version: {}\npid: {}\nuptime: {}s\nconnections: {}\nlanes: {} ({} orphaned)\nturns in flight: {}\nrss: {}\ndraining: {}\n",
        report.version,
        report.pid,
        report.uptime_s,
        report.connections,
        report.lanes,
        report.orphans,
        report.turns_in_flight,
        rss,
        if report.draining { "yes" } else { "no" },
    )
}

/// This process's resident memory, for `status`. None where the OS call is not wired (Windows).
pub fn current_rss_bytes() -> Option<u64> {
    #[cfg(target_os = "linux")]
    {
        // statm: size resident shared ...; resident is in pages.
        let statm = std::fs::read_to_string("/proc/self/statm").ok()?;
        let pages: u64 = statm.split_whitespace().nth(1)?.parse().ok()?;
        // SAFETY: sysconf has no preconditions.
        let page = unsafe { libc::sysconf(libc::_SC_PAGESIZE) };
        u64::try_from(page).ok().map(|page| pages * page)
    }
    #[cfg(target_os = "macos")]
    {
        let mut info: libc::proc_taskinfo = unsafe { std::mem::zeroed() };
        let size = std::mem::size_of::<libc::proc_taskinfo>() as libc::c_int;
        // SAFETY: info is a zeroed proc_taskinfo of the size passed.
        let written = unsafe {
            libc::proc_pidinfo(
                std::process::id() as libc::c_int,
                libc::PROC_PIDTASKINFO,
                0,
                (&mut info as *mut libc::proc_taskinfo).cast(),
                size,
            )
        };
        (written == size).then_some(info.pti_resident_size)
    }
    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn formats_status_with_known_and_unknown_rss() {
        let mut report = StatusReport {
            version: "0.1.0".to_owned(),
            pid: 42,
            connections: 2,
            lanes: 4,
            turns_in_flight: 5,
            orphans: 1,
            uptime_s: 3,
            rss_bytes: Some(2_621_440),
            draining: true,
        };
        assert_eq!(
            format_status(&report),
            "version: 0.1.0\npid: 42\nuptime: 3s\nconnections: 2\nlanes: 4 (1 orphaned)\nturns in flight: 5\nrss: 2.5 MB\ndraining: yes\n"
        );
        report.rss_bytes = None;
        report.draining = false;
        assert_eq!(
            format_status(&report),
            "version: 0.1.0\npid: 42\nuptime: 3s\nconnections: 2\nlanes: 4 (1 orphaned)\nturns in flight: 5\nrss: unknown\ndraining: no\n"
        );
    }
}
