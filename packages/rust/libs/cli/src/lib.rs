//! Command dispatch for the `stockhouse` binary.

mod args;
mod commands;
mod push;
mod session;

use std::io::Write;
use std::process::ExitCode;

pub use args::{Parsed, UsageError, parse};
pub use commands::guard_hook;

/// Exit status for usage and configuration errors.
pub const EXIT_USAGE: u8 = 2;

const USAGE: &str = "usage: stockhouse <command>
  proxy --config <file>
  uploader --config <file> [--once]
    Server zstd_level (0–19, default 3, 0 disables negotiated v3 compression)
    Level 19 uses about 20 MiB per slot and processes about 2–4 MB/s per slot.
  push [PATH...] [--stdin]
  post-build-hook --queue <dir>
  status --queue <dir> | status --config <auth.toml>
  lease --config <file>
  login --config <auth.toml> [--device]
  logout --config <auth.toml>
  refresh --config <auth.toml>
  --version";

/// The binary entry point.
pub fn main(args: Vec<String>) -> ExitCode {
    let env = |name: &str| std::env::var(name).ok();
    ExitCode::from(run(
        &args,
        &env,
        &mut std::io::stdout(),
        &mut std::io::stderr(),
    ))
}

/// Runs a command with injected environment and output streams.
pub fn run(
    args: &[String],
    env: &dyn Fn(&str) -> Option<String>,
    out: &mut dyn Write,
    err: &mut dyn Write,
) -> u8 {
    if matches!(args, [_, flag] if flag == "--help")
        || matches!(args, [_, command, flag] if command == "uploader" && flag == "--help")
    {
        let _ = writeln!(out, "{USAGE}");
        return 0;
    }
    match args::parse(args.get(1..).unwrap_or_default()) {
        Ok(parsed) => commands::dispatch(parsed, env, out, err),
        Err(error) => {
            let _ = writeln!(err, "stockhouse: {error}\n{USAGE}");
            EXIT_USAGE
        }
    }
}
