mod acp;
#[cfg(test)]
mod acp_tests;
mod agent_client;
mod apply_patch;
mod cli;
mod config;
mod daemon;
mod events;
mod model_routing;
mod policy;
mod pool;
mod run_event;
mod runtime;
mod tools;
mod transports;
mod types;
mod usage_limit;
mod util;
mod verdict_owed;
mod watch;

use clap::{CommandFactory, Parser, Subcommand};

#[derive(Parser)]
#[command(name = "agent-sidekick")]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

#[derive(Debug, Eq, PartialEq, Subcommand)]
enum Command {
    Connect,
    Serve,
    Stdio,
    Status,
    Restart {
        #[arg(long)]
        force: bool,
    },
    PolicyHook,
    /// Print the Pi extension that asks the policy before each tool; save it in Pi's extensions folder.
    PiExtension,
    /// Herdr sub-agent watcher for one run; `hc run` starts it, not a person.
    Watch {
        #[arg(long)]
        socket: std::path::PathBuf,
        token: String,
        #[arg(long)]
        app: Option<String>,
    },
}

fn parse(args: &[&str]) -> Result<Command, String> {
    if args.is_empty() {
        let mut command = Cli::command();
        return Err(command.render_usage().to_string());
    }
    let argv = std::iter::once("agent-sidekick").chain(args.iter().copied());
    Cli::try_parse_from(argv)
        .map(|cli| cli.command)
        .map_err(|error| {
            let first = args[0];
            let command_error = error.kind() == clap::error::ErrorKind::InvalidSubcommand
                || error.kind() == clap::error::ErrorKind::UnknownArgument;
            let known = Cli::command()
                .get_subcommands()
                .any(|command| command.get_name() == first);
            if command_error && !first.starts_with('-') && !known {
                return format!("unknown command {first}");
            }
            error.to_string()
        })
}

fn main() {
    let owned_args: Vec<String> = std::env::args().skip(1).collect();
    let args: Vec<&str> = owned_args.iter().map(String::as_str).collect();
    let command = match parse(&args) {
        Ok(command) => command,
        Err(message) => {
            eprintln!("{message}");
            std::process::exit(2);
        }
    };
    match command {
        Command::Connect => std::process::exit(daemon::connect::run_connect()),
        Command::Serve => std::process::exit(daemon::serve::run_serve()),
        Command::Stdio => std::process::exit(run_stdio()),
        Command::Status => std::process::exit(daemon::control::run_status()),
        Command::Restart { force } => std::process::exit(daemon::control::run_restart(force)),
        Command::PolicyHook => std::process::exit(policy::hook::run_from_process()),
        Command::PiExtension => print!("{}", include_str!("../extensions/pi/agent-sidekick.ts")),
        Command::Watch { socket, token, app } => std::process::exit(watch::run_watch(&socket, &token, app.as_deref())),
    }
}

// What a session runs to load a rebuilt binary: stdio is its own copy.
const STDIO_RELOAD: &str = "run /mcp and reconnect agent-sidekick";

/// MCP over this process's stdin and stdout, with the launch folder as the default cwd. Ends
/// when the client closes stdin or on SIGINT/SIGTERM, after the pool shuts its lanes down.
fn run_stdio() -> i32 {
    let runtime = match runtime::load_runtime(STDIO_RELOAD) {
        Ok(runtime) => runtime,
        Err(message) => {
            eprintln!("{message}");
            return 1;
        }
    };
    let default_cwd = std::env::current_dir().ok().map(|dir| dir.to_string_lossy().into_owned());
    let tools = tools::Tools::new(
        runtime.pool.for_owner(pool::LOCAL_OWNER),
        runtime.config.default_timeout_ms as u64,
        default_cwd,
        Some(runtime.roles),
        runtime.owed,
    );
    let executor = match tokio::runtime::Runtime::new() {
        Ok(executor) => executor,
        Err(error) => {
            eprintln!("agent-sidekick: {error}");
            return 1;
        }
    };
    executor.block_on(async move {
        use rmcp::ServiceExt;
        let served = match tools.serve(rmcp::transport::stdio()).await {
            Ok(served) => served,
            Err(error) => {
                eprintln!("agent-sidekick: {error}");
                runtime.pool.shutdown().await;
                return 1;
            }
        };
        tokio::select! {
            _ = served.waiting() => {}
            _ = util::shutdown_signal() => {}
        }
        runtime.pool.shutdown().await;
        0
    })
}

#[cfg(test)]
mod tests {
    use super::{parse, Command};

    #[test]
    fn restart_force() {
        assert_eq!(
            parse(&["restart", "--force"]),
            Ok(Command::Restart { force: true })
        );
    }

    #[test]
    fn watch_takes_a_token() {
        assert_eq!(
            parse(&["watch", "--socket", "/tmp/s.sock", "42-1"]),
            Ok(Command::Watch { socket: "/tmp/s.sock".into(), token: "42-1".to_owned(), app: None })
        );
    }

    #[test]
    fn watch_takes_an_app() {
        assert_eq!(
            parse(&["watch", "--app", "codex", "--socket", "/tmp/s.sock", "42-1"]),
            Ok(Command::Watch { socket: "/tmp/s.sock".into(), token: "42-1".to_owned(), app: Some("codex".to_owned()) })
        );
    }

    #[test]
    fn unknown_service_command() {
        let error = parse(&["service", "install"]).unwrap_err();
        assert!(error.contains("unknown command service"));
    }

    #[test]
    fn no_args_usage() {
        let error = parse(&[]).unwrap_err();
        assert!(error.contains("Usage: agent-sidekick"));
    }
}
