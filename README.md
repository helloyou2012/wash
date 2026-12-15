# wash

`wash` is a from-scratch, Bash-compatible shell, Unix toolset and GPU-accelerated
terminal built in Rust. It follows the layering of a "Rust Git Bash" for
**Windows** — the primary and only required target: a Bash language engine, a
uutils-style toolset, a raw ConPTY layer, an ANSI/VT terminal state machine and
a GPUI frontend. A complete Unix PTY backend lets the whole stack also be built
and tested on macOS/Linux during development.

```
wash = wash-shell (Bash engine) + wash-tool-* (24 Unix tools)
     + wash-pty (ConPTY / openpty) + wash-vt (terminal state machine)
     + wash-ui (GPUI 0.3, pre-1.0) + wash (entry point)
```

## Repository layout

| Path | Description |
|---|---|
| `crates/wash-uucore` | Shared tool kernel: `FileSystem` trait + `RealFs`, GNU argument parser, `ToolContext`, path dialect contract, quoting, exit codes |
| `crates/tools/*` | 24 tool crates: `echo printf cat cp mv rm mkdir touch ls grep sed awk cut sort uniq wc tr head tail ps kill sleep env which` |
| `crates/wash-shell` | Bash language engine: lexer, parser/AST, expansion pipeline, arithmetic, globbing, executor, builtins, REPL/CLI |
| `crates/wash-vt` | Terminal state machine on top of `vte`: cell grid, SGR, scrollback, alternate screen, dirty tracking, OSC, input encoders |
| `crates/wash-pty` | PTY sessions: native ConPTY API on Windows, `openpty` on Unix, reader thread, broadcast event hub, waker |
| `crates/wash-ui` | GPUI (0.3) terminal view: canvas painting, keyboard/mouse/scroll/clipboard, PTY wake integration |
| `crates/wash` | `wash` binary: UI launcher and `--shell` CLI driver |
| `docs/architecture.md` | Layer-by-layer design and cross-layer contracts |
| `docs/limitations.md` | Support matrix, known limitations and platform verification status |
| `.github/workflows/` | `ci.yml` (tests + builds for Windows x64/ARM64) and `release.yml` (tagged release packaging and GitHub Release publishing) |
| `.gitignore`, `.editorconfig` | Build/IDE/OS ignores and editor defaults |

## Building

Requirements: Rust (stable, edition 2021; the GPUI dependency uses edition 2024
and therefore requires Rust 1.85+).

```sh
# Shell engine, tools, ConPTY/PTY layer and terminal state machine
cargo build --release -p wash

# Everything including the GPUI terminal (requires the GPUI 0.3 pre-1.0 crates)
cargo build --release -p wash --features ui
# `inprocess-tools` is enabled by default in the `wash` binary: tool-overlapping
# commands such as ls/grep/sed/awk/sort run in-process unless a function,
# builtin or explicit path takes precedence.

# Tests (560 tests across uucore, tools, shell, vt, pty and cross-layer tests)
cargo test --workspace --exclude wash-ui
cargo test -p wash-vt -p wash-pty
cargo test -p wash-shell --features inprocess-tools
```

The workspace `default-members` exclude `wash-ui`, so building or testing the
non-GUI layers never pulls in GPUI's dependency tree.

## Running

```sh
# Run the Bash engine directly (bash-compatible CLI)
cargo run -p wash -- --shell -c 'for x in a b c; do echo "$x"; done'
cargo run -p wash -- --shell script.sh arg1 arg2
cargo run -p wash -- --shell                 # interactive REPL

# Launch the GPUI terminal (build with `--features ui`)
cargo run -p wash --features ui --           # runs `wash --shell` inside a PTY
WASH_SHELL=/bin/bash cargo run -p wash --features ui --   # any program behind the PTY
cargo run -p wash --features ui -- --ui -- /bin/sh        # explicit program

# Individual tools behave like their Unix counterparts
cargo run -p wash-tool-grep -- -rn 'pattern' crates/
echo 'a b c' | cargo run -p wash-tool-awk -- '{ print NF, $2 }'
```

`wash` (the binary) dispatches as follows:

| Invocation | Behaviour |
|---|---|
| `wash` | Launch the GPUI terminal with the bundled shell in a PTY |
| `wash --ui [-- PROG ARGS...]` | Launch the GPUI terminal with an explicit program |
| `wash --shell [ARGS...]` | Run the shell CLI directly (`-c`, script file, `-i`, flags) |
| `wash -c CMD ...` | Shell convenience: run a command string |
| `wash SCRIPT [ARGS...]` | Run a script file |

Environment variables:

* `WASH_SHELL` — program launched inside the PTY by the UI (default: the `wash`
  executable with `--shell`).
* `WASH_ROOT` — Win32 directory that backs `/` for POSIX-layer child processes
  (default `%SystemDrive%\wash`, fallback `C:\wash`).

## Layer highlights

### 1. Shell engine (`wash-shell`)

* Hand-written lexer with full quote/expansion nesting, `$'...'`, backticks,
  `$((...))`, `${...}`, process substitution scanning, comments, line
  continuation and queued heredocs (`<<`, `<<-`, `<<<`).
* Recursive-descent parser with spans: lists, `&&`/`||`, pipelines (`!`,
  `time`), simple commands with prefix assignments and redirections, `if`,
  `for`, C-style `for`, `select`, `while`, `until`, `case` (`;;`, `;&`,
  `;;&`), `{ }`, `( )`, `(( ))`, `[[ ]]`, function definitions, `coproc`.
* Expansion in Bash order: brace → tilde → parameter/command/arithmetic →
  field splitting on `IFS` → pathname expansion → quote removal. The piece
  model tracks quoting per atom so `$x`, `"$x"`, `$@`, `"$@"`, `$*` and `"$*"`
  behave like Bash. See `docs/architecture.md`.
* Arithmetic evaluator with C precedence, assignments, `++`/`--`, ternary,
  `**`, `base#digits`, arrays and recursive variable evaluation.
* Executor with **in-process subshells** (`ShellState::clone`; no `fork`),
  real OS pipes for pipelines, thread-run builtin stages, complete
  redirections (fd duplication, `&>`, noclobber, heredocs, here-strings,
  `exec`), background jobs, traps, `set -e/-u/-x/-f/-o pipefail`, arrays,
  aliases, functions and `shopt`.
* Dozens of builtins: `cd pwd echo printf test [ export unset set shift read
  eval exec exit return break continue source . local declare typeset let
  trap alias unalias type command builtin shopt wait jobs kill pushd popd
  dirs umask getopts mapfile readarray history help` and more.
* Optional `inprocess-tools` feature runs tool-overlapping commands
  (`ls`, `grep`, `sed`, `awk`, ...) in-process through the same
  `wash-tool-*::run` entry point used by the standalone binaries, adapting
  the shell's IO targets and exported environment.

### 2. Unix toolset (`wash-uucore` + `wash-tool-*`)

* Every tool is a library function `run(&mut ToolContext) -> ToolResult` plus a
  thin binary. Tools never touch `std::fs`, process cwd or process env
  directly; all I/O goes through `&dyn FileSystem` and `ToolContext`.
* GNU-style argument parsing: clustered short options, attached/separate
  values, optional values, `--`, permutation.
* Deterministic **path dialect contract** (see `docs/architecture.md`):
  POSIX-layer children get verbatim arguments and map paths internally;
  native Win32 children get unquoted POSIX paths translated to `C:\...`;
  quoted arguments are never rewritten; the only device translation is the
  exact token `/dev/null` → `nul`.

### 3. PTY (`wash-pty`)

* **Windows**: raw `CreatePseudoConsole` + `CreateProcessW` with
  `STARTUPINFOEXW`/`PROC_THREAD_ATTRIBUTE_PSEUDOCONSOLE`, Job Object with
  `KILL_ON_JOB_CLOSE`, `ResizePseudoConsole`, `ClosePseudoConsole`. No
  `portable-pty`/`conpty-oxide`.
* **Unix**: `openpty` + `setsid` + `TIOCSCTTY`, `TIOCSWINSZ` resize, `killpg`
  cleanup.
* Dedicated reader thread, broadcast event hub (`Data`, `Exited`),
  `Data`-before-`Exited` ordering, waker callback, concurrent input writes.

### 4. Terminal state machine (`wash-vt`)

* `vte` byte parser + full semantic layer: wide chars/spacers with repair on
  overwrite, combining marks, SGR (16/256/truecolor, colon subparameters),
  scroll regions, deferred wrap, insert mode, charsets/DEC line drawing,
  alternate screen, bounded scrollback ring, OSC 0/2/7/8/52, DA/DSR/CPR
  responses, DEC private modes.
* **Precise dirty-row tracking** (`Dirty { full, rows }`) consumed by the renderer and available to any frontend; the GPUI canvas repaints all visible rows each frame because GPUI does not retain canvas output between frames.
* Robust against arbitrary/truncated input; payloads are length-capped.

### 5. GPUI frontend (`wash-ui`)

* `TerminalView` owns the `Terminal` and `PtySession`, paints through
  `gpui::canvas` (background quads merged per run, text shaped in monospace
  runs, wide cells painted individually, decorations and cursor as quads).
  Every visible row is repainted each frame because GPUI rebuilds the scene
  from scratch rather than retaining previous canvas output.
* Keyboard input is mapped to terminal bytes via `wash_vt::encode_key`
  (application cursor keys, Ctrl/Alt combos, function keys), wheel scrolling,
  and resize → `TIOCSWINSZ`/`ResizePseudoConsole`.
* Mouse text selection is a reading-order **line selection** (rows are major,
  columns minor, with the drag anchor tracked separately so dragging backwards
  selects the exact rows covered). `Ctrl+C` copies when a selection exists
  (otherwise it is sent to the PTY as the interrupt), `Ctrl+V` or a right click
  pastes through `encode_paste` (bracketed-paste aware); `Ctrl+Shift+C` /
  `Ctrl+Shift+V` also work. macOS uses `Cmd+C`/`Cmd+V`.
* The cursor is drawn as a steady thin vertical bar; it never replaces the
  foreground/background of the cell underneath, so the character under the
  cursor stays readable and selectable.
* On Windows the binary is a console-subsystem executable. Launching the UI
  calls `FreeConsole` first, so the console window created by Explorer closes
  (or the process simply detaches when started from PowerShell/cmd without
  closing the parent terminal). CLI invocations keep the console; a ConPTY
  child detects its pseudoconsole through `GetConsoleMode` on its standard
  handles instead of `GetConsoleWindow` (which is NULL under ConPTY) and never
  allocates a second console window.
* **Wake model**: the PTY reader's waker sends on an async channel; a
  foreground task drains all pending events, feeds the terminal, answers
  terminal queries and calls `cx.notify()`. Typing does not force a repaint
  before the PTY echoes.

## Testing

* `cargo test -p wash-uucore` — filesystem, args, path dialects, quoting.
* `cargo test -p wash-vt` — parser/grid semantics, dirty tracking, input
  encoding.
* `cargo test -p wash-pty` — real PTY sessions on Unix (output, input, exit
  codes, resize, env/cwd, large output, cleanup).
* `cargo test -p wash-tool-<name>` — per-tool unit tests.
* `cargo test -p wash-shell` — language/expansion/executor/builtin tests.
* `cargo test -p wash --test integration` — cross-layer checks (shell + tools,
  path dialect on real processes).

## Release builds (GitHub Actions)

Two workflows live in `.github/workflows/`:

* `ci.yml` — on pushes, pull requests and manual dispatch, type-checks every
  test target, runs the portable tests, and builds the GPUI terminal plus all
  tool binaries for **Windows x64** (`x86_64-pc-windows-msvc`, `windows-latest`)
  and **Windows ARM64** (`aarch64-pc-windows-msvc`, `windows-11-arm`).
* `release.yml` — on a `v*` tag push it builds both architectures, packages
  portable archives `wash-windows-x64.zip` / `wash-windows-arm64.zip` (each
  containing `wash.exe`, the 24 standalone tools, README and docs) with
  SHA-256 checksums, then builds per-user NSIS installers
  `wash-windows-x64-setup.exe` / `wash-windows-arm64-setup.exe` from
  `packaging/installer.nsi`, and publishes all archives, installers and
  checksums to the matching GitHub Release using `GITHUB_TOKEN`.

To cut a release:

```sh
git tag v0.1.0
git push origin v0.1.0
```

The ARM64 job uses GitHub's `windows-11-arm` hosted runner. If your repository
plan cannot use it, change that matrix entry's `runner` to `windows-latest` —
the workflow then cross-compiles `aarch64-pc-windows-msvc` from the x64 runner.

## Platform notes and limitations

**Primary target: Windows (x64 and ARM64).** The Windows-specific pieces are:

* `wash-pty` — raw ConPTY (`CreatePseudoConsole`, `STARTUPINFOEXW` +
  `PROC_THREAD_ATTRIBUTE_PSEUDOCONSOLE`, `CreateProcessW`, Job Object with
  `KILL_ON_JOB_CLOSE`, `ResizePseudoConsole`, `ClosePseudoConsole`).
* `wash-uucore::path` + `wash-shell` — the deterministic per-child path
  dialect contract (POSIX-layer children keep `/tmp` and `/dev/null`; native
  Win32 children get unquoted POSIX paths translated to `C:\...`; quoted
  arguments are never rewritten; the only device translation is exact
  `/dev/null` → `nul`).
* `ps`, `kill`, `which`, `env`, `sleep` — `cfg(windows)` implementations
  (Toolhelp32 snapshots, `TerminateProcess`, `PATHEXT`, etc.).
* `wash-ui` — GPUI 0.3 (pre-1.0) selects its Direct3D 11 / DirectWrite backend
  on Windows; the UI code is platform independent.

A complete Unix `openpty` backend and Unix code paths are retained so the
engine, tools, terminal state machine and integration tests can run on
macOS/Linux; all automated tests in this repository were executed on macOS in
this environment. The Windows code was written against the native APIs and
type-checked where the toolchain allowed, but not executed on a Windows host
here.

See [`docs/limitations.md`](docs/limitations.md) for per-component feature
limits (shell extensions not implemented, tool options missing, VT sequences
ignored, GPUI view features not present yet).
