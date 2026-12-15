# Known limitations and platform status

wash targets **Windows x64 and Windows ARM64** as its primary platforms
(`x86_64-pc-windows-msvc` and `aarch64-pc-windows-msvc`; ConPTY, Job Objects
and the Win32 path dialect are the reason the project exists). A complete Unix PTY
backend and Unix code paths are kept so that the engine, tools, terminal state
machine and integration can be developed and tested on macOS/Linux.

## Verification status

| Component | macOS/Linux | Windows x64 / ARM64 |
|---|---|---|
| `wash-uucore` | built + tested (19 tests) | type-checked for both targets (`cargo check --tests --target`); Win32 path translation is pure and unit tested everywhere |
| `wash-tool-*` (24 tools) | built + tested (unit tests per tool) | all crates and test targets type-check for both targets; `ps`, `kill`, `which`, `env`, `sleep` contain `cfg(windows)` implementations |
| `wash-shell` | built + 104 tests | type-checks for both targets, including the `cfg(windows)` argument-rewriting path |
| `wash-vt` | built + 123 tests | platform independent; type-checks for both targets |
| `wash-pty` | built + 12 integration tests | raw ConPTY backend type-checks for both targets against `windows-sys` 0.59; not executed on a Windows host in this environment |
| `wash-ui` (GPUI 0.3) | type-checked against gpui 0.3 with `runtime_shaders` | type-checked only as part of the macOS build; GPUI selects its Direct3D 11 / DirectWrite backend on Windows through `gpui_platform` |
| `wash` | built + 7 cross-layer tests | `ConPTY → wash-vt → wash-ui` chain; Windows smoke tests are in `crates/wash/tests/windows_smoke.rs` for CI |

Verification performed in this environment: `cargo test --workspace --exclude wash-ui`
passes (560 tests) on macOS; `cargo check --tests --target x86_64-pc-windows-msvc`
and `cargo check --tests --target aarch64-pc-windows-msvc` for the whole workspace
excluding `wash-ui` both succeed; `wash --features ui` type-checks against GPUI
0.3.0.

The Windows-only code was written against the native APIs and type-checked for
both `x86_64-pc-windows-msvc` and `aarch64-pc-windows-msvc`, but linking and
running on a Windows host are done by GitHub Actions (`ci.yml` / `release.yml`).
Bugs in handle lifetime or console behaviour on real ConPTY should be expected
to need live debugging once the Windows jobs run.

## Shell engine (`wash-shell`)

Implemented: lexer, recursive-descent parser, full expansion order (brace,
tilde, parameter/command/arithmetic, IFS splitting with quote provenance,
glob), arithmetic evaluator, in-process subshells, OS-pipe pipelines,
redirections (`> >> < <> >| >& <& &> &>> << <<- <<<`, fd duplication, `exec`),
functions, arrays (indexed and associative), traps (`EXIT`, `ERR`, `DEBUG`,
`RETURN`), options (`-e -u -x -f -a -C -n -v -B -o pipefail`, `shopt`
options), background jobs, aliases, and ~45 builtins. The optional
`inprocess-tools` feature dispatches bundled tools as in-process builtins.

Not implemented / deviations:

* Process substitution `<(cmd)` / `>(cmd)`, `coproc`, and extglob patterns are
  not supported.
* `[[ =~ ]]` uses the Rust `regex` crate (no backreferences).
* `trap` stores and lists signal names, but only `EXIT`, `ERR`, `DEBUG` and
  `RETURN` traps execute; OS signal handlers are not installed. There is no
  job control (`fg`/`bg` report no job control, `%N` job specs unsupported,
  `set -m` inert).
* `read -t` accepts a timeout but does not enforce it; `set -k` and `lastpipe`
  are ignored.
* Nested `declare -a arr=(…)` on one command is not parsed; use `arr=(…)`
  separately. Associative subscripts in arithmetic are numeric.
* Alias expansion happens at execution time (like bash, aliases are off in
  non-interactive shells unless `expand_aliases` is set; the REPL enables it).
* Here-doc delimiter matching does not apply backslash-newline continuation;
  an unterminated here-doc is accepted at EOF.
* `declare -f` prints a single-line unparsed body.
* No line editor: interactive input relies on the terminal's canonical mode
  (the ConPTY/PTY line discipline), not a readline implementation.
* Bash bug-for-bug compatibility is not a goal; behaviour targets the
  documented Bash semantics.

## Unix tools

General: 24 tool crates share `wash-uucore`. Each `run` function is pure with
respect to `ToolContext`; standalone binaries and (for tools in the
`inprocess-tools` bridge) in-process builtins call the same code.

| Tool | Notes / limitations |
|---|---|
| `echo` `printf` `cat` `touch` `mkdir` `rm` `cp` `mv` `wc` `head` `tail` `tr` | `-i` prompts are not implemented (non-interactive assumption); `cp`/`mv` support `-f -n -u -v -r -p -d/-P -L -s -l`; `ls` shows numeric uid/gid, link count is always 1, inode 0, column layout uses a fixed 80-column assumption; `touch -d` accepts `YYYY-MM-DD [HH:MM:SS]` and `@epoch` only; `rm --preserve-root` protection is not enforced beyond the filesystem's own refusals; `tr -t` is parsed but not applied |
| `grep` | BRE/ERE/fixed-string matching, recursive search, context, `-o`, `-c`, `-l/-L`, `-q`, `-m`, `-z`, binary handling, colours. No `-P`; `-i` folds ASCII only; `--include`/`--exclude`/`--binary-files` long options are absent; regex backreferences (`\1`) are rejected with exit 2 |
| `cut` | `-b -c -f -d -s --complement --output-delimiter -z`; `-c` counts Unicode scalars for valid UTF-8 and bytes otherwise |
| `sort` | `-r -n -g -h -V -f -d -i -b -u -s -c -C -m -o -t -k -z`; `-k` supports `F[.C][OPTS][,F[.C][OPTS]]`; `-m` sorts the merged input stably instead of streaming merge; `-R` rejected; numeric parsing has no thousands separators |
| `uniq` | `-c -d -D[=METHOD] -u -i -f -s -w -z --group[=METHOD]`; only compares adjacent lines |
| `sed` | Full interpreter with addresses, ranges, blocks, `s` flags (`g p N i I m M w`), hold space, `b/t/T`, `a/i/c/r/R/w/W`, `y`, `q/Q`, `-n -E -e -f -i[SUFFIX] -s -z -l`. Byte-oriented regex (ASCII case folding); pattern backreferences (`\1`) rejected; `e` command/flag unsupported; GNU `\U \L \u \l \E` replacement case conversion not implemented |
| `awk` | Complete lexer/parser/evaluator: `BEGIN/END`, patterns/ranges, fields and NF rebuild, StrNum comparisons, arrays, user functions, `split/sub/gsub/match/sprintf`, math, `getline` (all forms), file/pipe redirections, `system`. No `gensub`, `FIELDWIDTHS`, `PROCINFO`, `RT`, `IGNORECASE`, time or bit functions; regex backreferences rejected; `system()` and `| cmd` children inherit the real process stdio (not `ToolContext` streams when embedded) |
| `ps` | Linux reads `/proc` directly; macOS uses `/bin/ps` for the process snapshot and formats columns in-process; Windows uses a Toolhelp32 snapshot. On macOS `STIME`, `PRI`, `NI`, `%CPU`, `%MEM` are placeholders; default listing shows all visible processes rather than POSIX terminal filtering |
| `kill` | Platform signal tables for Linux, macOS and generic Unix; `-l`, `-s`, `-n`, `-SIG`, negative PIDs. Windows maps TERM/KILL to `TerminateProcess` and `0` to an existence probe |
| `sleep` | `s/m/h/d` suffixes, fractional durations, EINTR-safe deadline loop |
| `env` | `-i -u -0 -C --`, assignments, child execution by default; as a standalone process the child inherits real stdio directly (no pumping, no hang); when invoked in-process with virtual streams it pipes and pumps them. `-S` is unsupported |
| `which` | `-a -s`, PATH search using the context environment, PATHEXT on Windows, execute-bit check on Unix |

## Terminal state machine (`wash-vt`)

* Resizing truncates or pads the grid and history; it does **not** reflow
  wrapped lines.
* `XTWINOPS` (`CSI t`), `?1046`, UTF-8/urxvt mouse encodings (`?1005`,
  `?1015`) and some miscellaneous window sequences are ignored.
* `?47`/`?1047` share the primary cursor and home it on entry; only `?1049`
  saves and restores the primary cursor.
* `?9`/`?1000` map to `MouseMode::X10` (press events only); `?1002` →
  `ButtonEvent`, `?1003` → `AnyEvent`.
* `DECSTR` (soft reset) leaves the alternate screen and resets all modes,
  including mouse tracking and bracketed paste.

## PTY (`wash-pty`)

* Windows: raw ConPTY; `CreatePseudoConsole`, `UpdateProcThreadAttribute`,
  `CreateProcessW`, Job Object with `KILL_ON_JOB_CLOSE`, `ResizePseudoConsole`,
  `ClosePseudoConsole`. Verified by type-checking against `windows-sys` 0.59
  off-target; runtime behaviour on Windows is unverified here.
* Unix: `openpty` + `setsid` + `TIOCSCTTY`; the reader thread uses a 50 ms poll
  interval on the master fd (bounded latency for teardown); the process group
  is killed when the root exits or the session is dropped.

## Frontend (`wash-ui`)

* Built on GPUI 0.3 (pre-1.0 API). Painting goes through `gpui::canvas`.
  GPUI rebuilds the scene every frame, so all visible rows are repainted on
  every frame; the VT layer still tracks dirty rows for frontends that can
  retain output.
* Selection supports click-drag within the visible viewport in Line
  (reading-order, default) or Block (rectangular) style, toggled in the
  top-right toolbar. Copy uses `Cmd+C` (macOS) or `Ctrl+C` when a selection
  exists / `Ctrl+Shift+C`; paste uses `Cmd+V`, `Ctrl+V`, `Ctrl+Shift+V` or a
  right click. `Ctrl+C` without a selection is sent to the PTY as usual.
  No mouse reporting to applications yet (the VT layer can encode it).
* OSC 52 clipboard *stores* are honoured; clipboard *queries* are ignored.
* Cursor blink is not animated (the cursor is drawn steady).
* The UI does not implement terminal reflow on resize (the VT layer does not).
