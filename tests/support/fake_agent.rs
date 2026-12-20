//! Test-only stand-in for the codex, claude and ACP agent CLIs.
//! `fake-agent <codex|claude|acp> [args...]` behaves like
//! ts/test/fixtures/fake-<mode>.mjs given the same args, env and stdin.

mod fake_acp;
mod fake_claude;
mod fake_codex;

fn main() {
    let mut args = std::env::args().skip(1);
    let mode = args.next().unwrap_or_default();
    let rest: Vec<String> = args.collect();
    let code = match mode.as_str() {
        "codex" => fake_codex::run(rest),
        "claude" => fake_claude::run(rest),
        "acp" => fake_acp::run(rest),
        other => {
            eprintln!("fake-agent: unknown mode {other:?}; expected codex, claude or acp");
            2
        }
    };
    std::process::exit(code);
}
