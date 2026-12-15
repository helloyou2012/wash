#![cfg_attr(all(windows, feature = "ui"), windows_subsystem = "windows")]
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
        Some("--shell") => {
            ensure_console();
            exit_code(wash_shell::run_cli(&args[1..]))
        }
        Some("-c") | Some("--command") => {
            ensure_console();
            exit_code(wash_shell::run_cli(&args))
        }
        Some("--version") | Some("-V") => {
            ensure_console();
            println!("wash {}", env!("CARGO_PKG_VERSION"));
            ExitCode::SUCCESS
        }
        Some("--help") | Some("-h") => {
            ensure_console();
            print!("{HELP}");
            ExitCode::SUCCESS
        }
        Some("--ui") => launch_ui(&args[1..]),
        Some(flag) if flag.starts_with('-') && flag != "-" => {
            // Other shell flags (-i, -e, -u, -x, -o ...) belong to the engine.
            ensure_console();
            exit_code(wash_shell::run_cli(&args))
        }
        None => launch_ui(&[]),
        Some(_) => {
            ensure_console();
            exit_code(wash_shell::run_cli(&args))
        }
    }
}


/// In UI builds the binary uses the Windows GUI subsystem so that launching
/// `wash` does not open a console window. CLI invocations (`--shell`, `-c`,
/// script files, `--help`, ...) call this first to attach to the parent
/// terminal's console (or allocate one when started from Explorer) and make
/// sure Rust's standard streams point at the console.
#[cfg(all(windows, feature = "ui"))]
fn ensure_console() {
    use std::ffi::OsStr;
    use std::os::windows::ffi::OsStrExt;
    use windows_sys::Win32::Foundation::{
        GENERIC_READ, GENERIC_WRITE, HANDLE, INVALID_HANDLE_VALUE,
    };
    use windows_sys::Win32::Storage::FileSystem::{
        CreateFileW, FILE_SHARE_READ, FILE_SHARE_WRITE, OPEN_EXISTING,
    };
    use windows_sys::Win32::System::Console::{
        AllocConsole, AttachConsole, GetConsoleWindow, GetStdHandle, SetStdHandle, ATTACH_PARENT_PROCESS,
        STD_ERROR_HANDLE, STD_INPUT_HANDLE, STD_OUTPUT_HANDLE,
    };

    unsafe fn fix_handle(std_id: u32, name: &str) {
        let current: HANDLE = GetStdHandle(std_id);
        if !current.is_null() && current != INVALID_HANDLE_VALUE {
            return;
        }
        let wide: Vec<u16> = OsStr::new(name).encode_wide().chain(std::iter::once(0)).collect();
        let handle = CreateFileW(
            wide.as_ptr(),
            GENERIC_READ | GENERIC_WRITE,
            FILE_SHARE_READ | FILE_SHARE_WRITE,
            std::ptr::null(),
            OPEN_EXISTING,
            0,
            std::ptr::null_mut(),
        );
        if !handle.is_null() && handle != INVALID_HANDLE_VALUE {
            SetStdHandle(std_id, handle);
        }
    }

    // SAFETY: plain Win32 console/file calls with valid pointers; failures are
    // tolerated (the shell still works with redirected/absent streams).
    unsafe {
        if GetConsoleWindow().is_null() && AttachConsole(ATTACH_PARENT_PROCESS) == 0 {
            AllocConsole();
        }
        fix_handle(STD_OUTPUT_HANDLE, "CONOUT$");
        fix_handle(STD_ERROR_HANDLE, "CONOUT$");
        fix_handle(STD_INPUT_HANDLE, "CONIN$");
    }
}

#[cfg(not(all(windows, feature = "ui")))]
fn ensure_console() {}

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
