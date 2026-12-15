# wash architecture

`wash` is a from-scratch, Bash-compatible shell, Unix toolset and GPU terminal
for Windows (with a full Unix PTY backend so the stack also runs and is tested
on macOS/Linux). It is split into six layers that can each be built, tested and
replaced independently.

```
┌──────────────────────────────────────────────────────────────────────┐
│ Layer 5  wash-ui (GPUI)          window, input, glyphs, wake-ups    │
│            ▲  grid rows / dirty lines          │ key & mouse bytes  │
│ Layer 4  wash-vt                 vte parser + grid/scrollback       │
│            ▲  bytes                            │ resize            │
│ Layer 3  wash-pty                ConPTY (Windows) / pty (Unix)      │
│            ▲  conin / conout                   │ write, resize     │
│ Layer 1+2 wash-shell + tools     child process inside the PTY       │
└──────────────────────────────────────────────────────────────────────┘
```

The shell **never talks to the UI**. It is a normal child process attached to
the pseudo terminal. Its byte stream travels `PTY → wash-vt → wash-ui`. The
program behind the PTY is configurable (`WASH_SHELL` or the `LaunchOptions`
passed to `wash-ui`), so `wsl.exe`, `bash.exe`, `pwsh.exe` or any other
terminal program can replace the bundled shell without touching the frontend.

## Crates

| Crate | Layer | Responsibility |
|---|---|---|
| `wash-uucore` | 2 | Shared tool kernel: `FileSystem` trait + `RealFs`, GNU option parser, `ToolContext`, path dialect contract, quoting, errors/exit codes |
| `wash-tool-*` (24 crates) | 2 | One crate per Unix utility; each exposes `run(&mut ToolContext) -> ToolResult` and a thin `main` calling `wash_uucore::tool_main` |
| `wash-shell` | 1 | Bash language engine: lexer, recursive-descent parser, AST, expansion pipeline, arithmetic evaluator, glob/pattern matcher, in-process subshell executor, pipelines/redirections, builtins, interactive REPL |
| `wash-vt` | 4 | VT parser glue (`vte`), cell grid, wide chars, SGR, scroll regions, alternate screen, scrollback ring, precise dirty-line tracking, OSC/DEC modes, response queue, input encoders |
| `wash-pty` | 3 | Pseudo-terminal sessions: raw ConPTY API on Windows (CreatePseudoConsole + CreateProcessW + attribute list + Job Object), `openpty` + process group on Unix; dedicated reader thread, broadcast event hub, waker |
| `wash-ui` | 5 | GPUI (pre-1.0, 0.3.x) terminal view: canvas painting of cell grid, keyboard/mouse/clipboard input, resize, PTY wake integration |
| `wash` | 6 | Entry point: `wash` starts the terminal UI; `wash --shell ...` runs the shell CLI directly |

## Layer 1 — Bash engine

### Pipeline

`source → Lexer → Token stream → Parser → AST → Executor (with Expander) → status`

* **Lexer** (`lexer.rs`) is a hand-written scanner. Words keep their raw text
  plus span; operators (`|`, `&&`, `||`, `;`, `;;`, `;&`, `;;&`, `&`, `(`, `)`,
  redirections, `((`) are recognised only outside quotes and nested
  expansions. Heredoc bodies are read when the newline ending the command line
  is reached and stored in `Script::heredocs`.
* **Parser** (`parser.rs`) is recursive descent producing spanned AST nodes:
  and-or lists, pipelines (with `!`/`time`), simple commands with prefix
  assignments and redirections, compound commands (`if`, `for`, C-style `for`,
  `select`, `while`, `until`, `case`, `{ }`, `( )`, `(( ))`, `[[ ]]`),
  function definitions and coprocesses.
* **Expansion** (`expand.rs`, `pattern.rs`, `glob.rs`, `arith.rs`)
  follows the POSIX/Bash order strictly:
  1. brace expansion (`{a,b}`, `{1..10..2}`)
  2. tilde expansion (`~`, `~user`, `~+`, `~-`, `~N`; also after `=`/`:` in
     assignment values)
  3. parameter, command and arithmetic expansion, left to right, with quote
     context preserved
  4. field splitting on `IFS` (only for unquoted expansion results; `"$@"`
     produces one field per positional parameter and preserves empty ones)
  5. pathname expansion (`*`, `?`, `[...]`, `**` with `globstar`, leading-dot
     rules, `nullglob`/`failglob`/`dotglob`/`nocaseglob`)
  6. quote removal (already implicit in the piece model)

  Expansion internally yields `Vec<Atom>` where each atom records whether it is
  literal, quoted, unquoted-expansion text, or an explicit field separator.
  This is what makes `x="a b"; cmd $x` vs `cmd "$x"` vs `"$@"` come out right.
* **Arithmetic** (`arith.rs`) is a standalone recursive-descent evaluator with
  C precedence, assignments, `++`/`--`, ternary, `**`, base# digits, array
  subscripts and recursive variable evaluation.
* **Executor** (`executor.rs`, `state.rs`, `io.rs`): subshells are **in-process
  clones** of `ShellState` (no `fork()`), which is the only portable model on
  Windows. Subshell and pipeline stages are run on threads with cloned state;
  external commands use `std::process::Command` (which calls `CreateProcess`
  on Windows) with OS anonymous pipes (`std::io::pipe()`). The shell never
  relies on process-global cwd or environment.

### Redirections and IO

`io.rs` models stdin/stdout/stderr as targets:
`Inherit | File | Pipe(PipeReader/PipeWriter) | Data(Vec<u8>) | Capture | Null`.
Builtins write through the current targets; external children receive
`Stdio` derived from them. Redirections apply left to right, which makes
`cmd >f 2>&1` and `cmd 2>&1 >f` differ correctly.

### Builtins

Implemented in-process in `builtins.rs`: `:` `true` `false` `cd` `pwd` `clear` (`cls`) `echo` `printf` `test`
`[` `export` `unset` `set` `shift` `read` `eval` `exec` `exit` `return`
`break` `continue` `.`/`source` `local` `declare`/`typeset` `let` `trap`
`alias`/`unalias` `type` `command` `builtin` `shopt` `wait` `jobs` `kill`
`dirs`/`pushd`/`popd` `umask` `getopts` `readarray`/`mapfile` `history`
`help`.

Tools that overlap with Unix utilities (`ls`, `grep`, `sed`, `awk`, ...) are
always available as external binaries; the optional `inprocess-tools` feature
adds an in-process builtin bridge that runs the same `wash-tool-*` `run`
function against the shell's IO targets, cwd and exported environment
snapshot. This gives the "builtin when possible, external otherwise" behaviour
without maintaining two implementations.

## Layer 2 — Unix toolset

### `wash-uucore`

* **`FileSystem` trait** — all tool I/O goes through it, never `std::fs`.
  `RealFs` is the host implementation; tests and future sandboxes can supply
  an in-memory implementation. Streaming (`open_read`/`open_write`), metadata
  (kind, length, mode, uid, gid, mtime/atime/ctime), directories, links,
  permissions and timestamps are covered.
* **Argument parser** — GNU short/long options, clustering, attached and
  separate values, optional values, `--`, and GNU permutation. Parsing keeps
  option order for repeatable options (`-e`, `-k`, ...).
* **Path dialect contract** (see below).
* **`ToolContext`** — name, args, streams, `&dyn FileSystem`, cwd and an
  environment snapshot. Tools are pure functions of this context. A standalone
  binary and a shell builtin call the exact same `run` function.

### Path dialect contract

MSYS2 rewrites arguments by guessing whether they look like paths. wash uses a
deterministic, per-child contract implemented in `wash_uucore::path`:

| Child kind | Unquoted `/tmp/x` | Unquoted `/dev/null` | Quoted args | Implementation |
|---|---|---|---|---|
| `PathDialect::Posix` (wash tools, bundled utilities) | passed verbatim; tool maps it to the host namespace via `resolve_cli_path` | passed verbatim; mapped to `nul` only when touching the host FS | verbatim | `/tmp` → `$WASH_ROOT/tmp` (Windows), identity on Unix |
| `PathDialect::Win32` (native Win32 programs) | rewritten to `C:\wash\tmp\x` | rewritten to exact token `nul` | **never rewritten** | shell calls `translate_args(args_with_quote_provenance, dialect)` |

Drive forms `/c/...` and `/cygdrive/c/...` map to `C:\...`; everything else maps
under the POSIX root (`WASH_ROOT`, default `%SystemDrive%\wash`, fallback
`C:\wash`). The mapping is purely lexical and never probes the filesystem.
`win32_to_posix` supplies the inverse for `PWD`/`HOME` exported to POSIX-layer
programs.

Quote provenance is produced by the shell's expander: an argument is `quoted`
if any part of it came from a quoted context. Quoted arguments are frozen.

### Tools

24 crates live under `crates/tools/` and build binaries named after the
utilities:

* base: `echo printf cat cp mv rm mkdir touch ls`
* text: `grep sed awk cut sort uniq wc tr head tail`
* system: `ps kill sleep env which`

Every binary is `<name> (wash) 0.1.0` and supports `--help`/`--version` where
meaningful. Exit codes follow `0` success, `1` runtime failure, `2` usage.

## Layer 3 — PTY (`wash-pty`)

### Windows: raw ConPTY

1. two anonymous pipes: `conin` (host writes → ConPTY reads) and `conout`
   (ConPTY writes → host reads);
2. `CreatePseudoConsole({cols, rows}, conin_read, conout_write, 0, &hpc)` and
   close the two ConPTY-side ends in the parent;
3. `InitializeProcThreadAttributeList` / `UpdateProcThreadAttribute` with
   `PROC_THREAD_ATTRIBUTE_PSEUDOCONSOLE = hpc`, placed in a `STARTUPINFOEXW`;
4. `CreateProcessW` with `EXTENDED_STARTUPINFO_PRESENT` (+
   `CREATE_UNICODE_ENVIRONMENT` when a custom environment block is given);
5. the child is assigned to a Job Object with
   `JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE` so descendants die with the root;
6. `ResizePseudoConsole` on resize, `ClosePseudoConsole` once at teardown.

### Unix: `openpty`

`nix::pty::openpty` creates the pair; the child is started with the slave as
stdin/stdout/stderr, `setsid()`, and `TIOCSCTTY` so it owns the terminal. The
master is used for reads (dedicated thread), writes (mutex), `TIOCSWINSZ`
resizes and `killpg` termination.

### Concurrency and lifetime

* A dedicated **reader thread** drains the output pipe continuously and never
  blocks the UI thread. Whether the host stalls writing input is independent:
  writes are direct to the input handle.
* Events (`Data(Vec<u8>)`, `Exited { code }`) are published through a broadcast
  hub so subscribers never steal each other's events. `Data` is always
  delivered before `Exited`, and `Exited` exactly once.
* After every queued event the configured **waker** is invoked. The GPUI view
  uses it to wake the foreground executor and schedule one frame in which all
  pending bytes are fed to `wash-vt`.
* When the root process exits the job is terminated (Windows) / the process
  group is killed (Unix), the pseudo console is closed, the reader observes EOF
  and emits `Exited`.

## Layer 4 — terminal state machine (`wash-vt`)

`vte` performs byte-level VT parsing (Paul Williams state machine + UTF-8
decoding) and calls `Perform` callbacks. `Terminal` implements the semantics:

* **Grid** — `rows × cols` cells with `symbol` (compact string; combining marks
  appended), `fg`, `bg`, `ul_color`, `attrs` bitflags, `width` (1, 2 for a wide
  lead cell, 0 for its spacer), hyperlink id. Blank cells use `" "`.
* **Wide characters** use `unicode-width`; overwriting half of a wide cell
  blanks the other half; erasing never leaves orphan spacers.
* **Cursor & wrapping** — deferred wrap (pending-wrap) semantics at the last
  column, origin mode, insert mode, tab stops, scroll regions, save/restore.
* **Alternate screen** (`?47`, `?1047`, `?1048`, `?1049`) with cursor save and
  clean alt grid; no scrollback while active.
* **Scrollback** — bounded ring; full-screen scrolling pushes lines into
  history with a wrapped flag; `scroll_offset` exposes history through the
  same `row(y)` API the renderer uses for the live viewport.
* **SGR** — all classic attributes, 16/256/truecolor foreground, background and
  underline color, colon and semicolon sub-parameter forms.
* **OSC** — title (0/2), cwd (7), hyperlinks (8, with link table), clipboard
  (52, base64; `?` produces a query event). Payloads are length-capped so a
  hostile program cannot exhaust memory.
* **Responses** — DA1/DA2, DSR/CPR, DECRQM are queued and drained by the UI,
  which writes them back into the PTY input.
* **Dirty tracking** — `Dirty { full, rows }` records exactly which viewport
  rows changed: a print marks its row, a cursor move marks old and new rows,
  scrolls/clears mark affected rows, screen switches/resizes mark `full`. The
  renderer never repaints the whole grid for a single line of output.
* **Robustness** — arbitrary bytes, truncated sequences and zero-sized resizes
  never panic.

`input.rs` encodes keys, paste and mouse events into terminal bytes using the
current modes (application cursor keys, bracketed paste, SGR mouse, X10 mouse,
focus events).

## Layer 5 — GPUI frontend (`wash-ui`)

GPUI 0.3 (pre-1.0) is used through `gpui_platform::application()`.

* The view (`TerminalView`) owns a `wash_vt::Terminal`, the `PtySession`, its
  event subscription, focus handle, geometry and selection state.
* **Painting** goes through `gpui::canvas`: the paint closure borrows the
  entity, walks every visible row (GPUI rebuilds the painted scene each frame
  and does not retain canvas output from earlier frames; the terminal's dirty
  tracker is still drained so it cannot grow without bound), draws
  background quads per background run, then shapes and paints foreground text
  runs in a monospace font. Wide cells are painted individually at their cell
  origin so the 2-column advance is honoured regardless of fallback-font
  metrics. Cursor, underline/strikethrough/overline attributes and selection
  are drawn as cell-aligned quads.
* **Input**: `on_key_down` maps GPUI keystrokes to `wash_vt::KeyInput` and
  writes the encoded bytes to the PTY. Mouse drags select text in reading
  order (row-major); the drag anchor is stored separately from the selection
  range so multi-row drags in either direction copy exactly the rows covered.
  `Cmd+C`/`Cmd+V` (macOS) and `Ctrl+C` (with a selection) / `Ctrl+V` / right
  click / `Ctrl+Shift+C`/`Ctrl+Shift+V` copy and paste through `encode_paste`
  (bracketed paste aware); `Ctrl+C` without a selection is sent to the PTY.
  The cursor is painted as a thin vertical bar and never changes cell colours.
  to the PTY. Scroll wheel drives `Terminal::scroll_lines`; any key press snaps
  back to the bottom.
* **Wake-ups**: the PTY waker sends on an async channel; a foreground task
  awaits it, drains all available `PtyEvent`s into the terminal, drains
  terminal responses back to the PTY and calls `cx.notify()`. No polling
  timer is required for output, and input does not force an extra frame before
  the PTY echoes it.
* **OSC 52** clipboard stores are forwarded to `cx.write_to_clipboard`.
* On resize, the window bounds are converted to columns/rows and both the
  terminal and the PTY are resized.

## Layer 6 — integration and process model

```
GPUI main thread ── owns TerminalView { Terminal, PtySession } ── renders
        ▲ wake channel                         │ PTY write (input, responses)
        │                                      ▼
PTY reader thread ── PtyEvent::Data ──▶ foreground task feeds wash-vt
        ▲
        │ conout pipe
wash-shell (child process) + tools  ◀──── conin pipe ──── GPUI
```

`wash` (no arguments) launches the UI with the bundled shell. The bundled
shell is the current executable run with `--shell`, so no installation step is
needed; set `WASH_SHELL` to launch a different program (for example
`/bin/bash` or `wsl.exe`). `wash --shell ...` runs the Bash engine directly in
the current terminal without GPUI, which is useful for scripting and tests.
