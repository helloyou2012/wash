//! `wash` entry point.
//!
//! * `wash` starts the GPUI terminal UI with the bundled shell inside a PTY.
//! * `wash --shell ...` runs the Bash engine directly in the current terminal
//!   (no GPUI), forwarding all arguments to the shell CLI.
//! * `wash -c COMMAND ...` and `wash SCRIPT ...` are convenience shortcuts for
//!   `wash --shell ...`.
//! * `wash --ui [-- PROGRAM ...]` launches the UI, optionally overriding the
//!   program run inside the PTY (also configurable through `WASH_SHELL`).

use std::ffi::OsString;
use std::process::ExitCode;

const HELP: &str = "\
wash — Bash-compatible shell, Unix toolset and GPU terminal

Usage:
  wash                     launch the GPUI terminal
  wash --ui [-- PROG...]   launch the GPUI terminal running PROG (default: wash --shell)
  wash --shell [ARGS...]   run the shell CLI directly (bash-compatible flags)
  wash -c COMMAND [NAME ARGS...]
                           run COMMAND with the shell engine
  wash SCRIPT [ARGS...]    run a shell script file
  wash --version           print version
  wash --help              print this help

Environment:
  WASH_SHELL   program launched inside the PTY by `wash` (default: this executable with --shell)
  WASH_ROOT    Win32 directory backing `/` for POSIX-layer child processes (default: <SystemDrive>\\wash)
";

fn main() -> ExitCode {
    let args: Vec<OsString> = std::env::args_os().skip(1).collect();
    match args.first().and_then(|a| a.to_str()) {
        Some("--shell") => exit_code(wash_shell::run_cli(&args[1..])),
        Some("-c") | Some("--command") => exit_code(wash_shell::run_cli(&args)),
        Some("--version") | Some("-V") => {
            println!("wash {}", env!("CARGO_PKG_VERSION"));
            ExitCode::SUCCESS
        }
        Some("--help") | Some("-h") => {
            print!("{HELP}");
            ExitCode::SUCCESS
        }
        Some("--ui") => launch_ui(&args[1..]),
        Some(flag) if flag.starts_with('-') && flag != "-" => {
            // Other shell flags (-i, -e, -u, -x, -o ...) belong to the engine.
            exit_code(wash_shell::run_cli(&args))
        }
        None => launch_ui(&[]),
        Some(_) => exit_code(wash_shell::run_cli(&args)),
    }
}

fn exit_code(code: i32) -> ExitCode {
    ExitCode::from((code & 0xff) as u8)
}

fn launch_ui(extra: &[OsString]) -> ExitCode {
    #[cfg(feature = "ui")]
    {
        let mut options = wash_ui::LaunchOptions::default();
        options.cwd = std::env::current_dir().ok();

        if let Ok(shell) = std::env::var("WASH_SHELL") {
            if !shell.trim().is_empty() {
                options.program = OsString::from(shell);
                options.args.clear();
            }
        }
        // `wash --ui -- PROGRAM [ARGS...]` overrides the program explicitly.
        if extra.first().and_then(|a| a.to_str()) == Some("--") {
            if let Some(program) = extra.get(1) {
                options.program = program.clone();
                options.args = extra[2..].to_vec();
            }
        }
        match wash_ui::run(options) {
            Ok(()) => ExitCode::SUCCESS,
            Err(err) => {
                eprintln!("wash: {err}");
                ExitCode::FAILURE
            }
        }
    }
    #[cfg(not(feature = "ui"))]
    {
        let _ = extra;
        eprintln!(
            "wash: this build has no GPUI frontend. Rebuild with `--features ui`, \
             or run the shell directly with `wash --shell`."
        );
        ExitCode::FAILURE
    }
}
