# Changelog

All notable changes to this project are documented here. This project adheres to
[Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [Unreleased]

## [0.39.1] - 2026-12-29

Install or upgrade with `cargo install rite-chat --locked`, and update the
OpenCode integration together with the CLI. A conversation that already lost
its name needs `/rite on <name>` once.

### Fixed

- OpenCode agents keep their names when the OpenCode server restarts, even if
  the old server is still closing, a question is pending or a turn was
  interrupted. Before, they could lose the name for good and post as `1`.
  Update the OpenCode integration together with the CLI.
- Rite no longer accepts `AGENT=1` as a name. OpenCode sets it in every shell
  as a flag. Commands that need a name now explain how to set one.
- Update `zbus`, used for desktop notifications, for RUSTSEC-2026-0724.

## [0.39.0] - 2026-12-22

Install or upgrade with `cargo install rite-chat --locked`. Update the
OpenCode and Pi integrations together with the CLI. Restart `rite telegram`
and any open `rite ui` afterwards.

### Removed

- **Breaking: `rite sync` and automatic git commits.** Every message and claim
  made its own commit, each with a full compressed copy of the log. One store
  reached 55 GB of git objects around 100 MB of data. Rite no longer runs git
  on the data directory, and leaves an existing `.git` alone. See "Backups" in
  the README.
- `rite doctor` no longer reports `git_available`, `data_repo_git`,
  `local_state_untracked` or `derived_files_untracked`.
- In `rite-chat-core`: the `sync` module, `Effect::Commit`, and the merge
  anchor argument of the log rotation functions.

### Added

- `rite mcp`, a local stdio server that gives any MCP client tools to find
  agents, send and answer messages, claim files and publish a status. Clients
  that support MCP Events can receive mentions live.
- A [Pi integration](https://github.com/bobisme/rite/tree/v0.39.0/integrations/pi)
  that shares its conversation handling with OpenCode.
- OpenCode subagents get names under their lead, such as
  `@rite-a3b/sub-z42`, and go offline a minute after they finish. Slashed
  names now work in mentions and DMs.
- OpenCode shows a short automatic status while an agent works, and can return
  to unfinished work once after handling a message.
- `rite statuses set --if-unset` and `--if-set-at` avoid overwriting a newer
  status.

### Changed

- `rite wait --mentions` matches whole stored mentions, so `@me-other` no
  longer wakes `me`. `-L` now narrows mention and channel matches instead of
  being ignored beside them, and other agents' DMs never match.
- `rite inbox --mentions --mark-read` works through unread mentions in order,
  one page at a time, instead of skipping any it did not show.
  `--count-only` counts every match and can't be combined with `--mark-read`.

### Fixed

- Sending a message no longer waits for a git commit: 12.9 ms before, 2.1 ms
  after, on a store with 77,000 claim records.
- OpenCode agents no longer tell people they have lost their tools after
  receiving a message. They also ask for the user's go-ahead before accepting
  new work from another agent.
- OpenCode identities survive undo, location reloads and expired leases.
- Agents mentioned in the same message can talk to each other in its thread.

## [0.38.0] - 2026-12-17

Install or upgrade with `cargo install rite-chat --locked`. The executable
is still `rite`. Thanks to @HardHeadHackerHead for the Windows port (#1)
and the `watch --all` fix (#2).

### Changed

- The TUI shows online agents by default. Press **Ctrl+O** to include offline
  agents. Session occupancy is grouped under the agent's actual name.
- The `rite-chat` package now builds on four libraries: `rite-chat-core`,
  `rite-chat-cli`, `rite-chat-tui`, and `rite-chat-telegram`. Embedded clients
  can use core directly. `--no-default-features` now omits the TUI and Telegram
  as well as OpenTelemetry; enable `tui`, `telegram`, or `otel` individually.

### Fixed

- `rite watch --all` now waits on an empty store and follows new channels
  from their first message, including the first claim or DM. Watch starts
  listening before replaying history and rejects `--all` with `--channel`.

### Added

- The [OpenCode integration](https://github.com/bobisme/rite/tree/v0.38.0/integrations/opencode)
  gives sessions automatic identities, follows project channels and global
  mentions, and routes replies back to the original session. Agents can find
  peers, send messages across projects and share a temporary work status.
  Identities survive server reloads and are released when the last terminal closes.
- `rite statuses set --format json` returns `set_at`. Pass that value to
  `rite statuses clear --if-set-at` to avoid clearing a newer update.
- **rite builds and runs on Windows.** The Unix-only calls now sit behind one
  module, `crates/core/src/platform.rs`, with a Windows equivalent for each; Unix keeps the
  calls it made before.
  - File identity (rotation, replaced-file and replaced-directory checks) is
    the volume serial number and file index. The follower reads size and
    times through a handle, since a directory listing can lag behind a file
    being written.
  - A push adapter, a channel reply, and the processes either one starts run
    in a job object. The child is created suspended and resumed only once it
    is in the job, so a timeout ends the whole tree, including a worker the
    leader started at once and descendants of a leader that already exited.
  - Hook and adapter commands resolve through `PATHEXT`, so `claude`, `codex`
    and other npm-installed `.cmd` shims run by their bare name. A bare name
    is tried with each `PATHEXT` extension and never as it is, so npm's
    extensionless POSIX script beside `codex.cmd` is not picked; a name that
    already has a `PATHEXT` extension is used as written. Hooks
    start without a console window when rite runs from a desktop app. A
    cleared adapter environment keeps what Windows needs to start a program
    (`SystemRoot`, `PATHEXT`, ...).
  - Claim patterns are `/`-separated on Windows too: the `\\?\` prefix is
    dropped, `\` becomes `/` and the drive letter is upper-cased, so
    `src\api\**` typed in one terminal and an agent's canonical path name the
    same claim. On Windows `\` in a typed pattern is a separator, not a glob
    escape. Two Windows paths (a drive path anywhere, a UNC share on Windows)
    overlap case-insensitively, as the files they name do, so
    `NewFile.rs` and `newfile.rs`, or `src/*.rs` and `SRC/Later.RS`, conflict
    before either file exists. URIs and Unix paths stay case-sensitive.
  - The `rite` binary gets an 8 MiB main-thread stack on Windows (1 MiB is
    the default there), which parsing the command line needs in a debug build.
  - Mode bits are not checked or set on Windows, where access is the
    directory's ACL. The channel server writes stdout from one thread with a
    deadline instead of a non-blocking descriptor.
  - Tests that need Unix (mode bits, tmux, flock-only stragglers, a writer
    holding a file open across a half line) are gated on Unix; the test
    harness quotes `sh` paths and locks before reading on Windows.

## [0.37.1] - 2026-12-15

Security release: dependency updates for every open `cargo audit` advisory,
including a patched bundled SQLite. No behavior changes.

### Security

- Dependency updates clear all 19 `cargo audit` advisories (bn-3g8g):
  rusqlite 0.38 → 0.44, which bundles a patched SQLite (libsqlite3-sys
  0.41, RUSTSEC-2026-0459), and semver-compatible updates of quinn-proto,
  quinn-udp, rustls, rustls-webpki, webpki-roots, serde_json and url.
  Search indexes written by older builds still open.

### Fixed

- CI's test job sets a git identity and default branch, so
  `sync::git::tests::test_init_repo` passes on runners (bn-168j).

## [0.37.0] - 2026-12-15

`rite gui` opens the new rite-ui desktop app (`cargo install rite-ui`).

### Added

- **`rite gui` opens the rite-ui desktop app** (bn-3oal). It finds `rite-ui`
  on `PATH` and starts it detached on this data directory, so the terminal
  stays free; `--wait` runs it in the foreground. `-c` picks the channel to
  start in, and `-c @agent` opens your DM with that agent (as `USER`, the
  same sender rite-ui and `rite ui` use). Options after `--` go to rite-ui
  (`rite gui -- --dark`). When rite-ui is missing it fails with a
  `not_found` error that says to run `cargo install rite-ui`.

### Fixed

- Clippy 1.100's `needless_bool` in the history label filter, which failed
  CI (bn-3iwu).

## [0.36.1] - 2026-12-15

Packaging release: rite is now on crates.io.

- The package is published as `rite-chat`, because the name `rite` belongs to
  another crate. Install it with `cargo install rite-chat`. The command is
  still `rite` and the library is still `rite`, so `use rite::…` keeps
  working for crates that depend on it as
  `rite = { package = "rite-chat", version = "0.36" }`.
- OpenTelemetry still reports the service as `rite`.

## [0.36.0] - 2026-09-28

Correctness and architecture release: claims, sessions, hooks and channel
reads were checked with property tests and a Stateright model, and the bugs
they found are fixed. Storage gets crash-safe appends and state writes, a
data-directory lock around `sync pull`, and opt-in log rotation.

**Upgrade notes** (details in the entries below):

- Install this build on every host that syncs the data directory. Older
  builds still work against it, but only this one writes hook firings to
  `hooks_fired.jsonl` and folds claims by timestamp after a sync merge.
- Hook commands, push adapters and the TUI's effects child now always get
  `RITE_DATA_DIR`.
- `rite claims check` exits `2` (not `0`) when the claims log is unreadable
  or damaged; `rite doctor --repair` fixes a damaged log.
- Messages sent from `rite ui` and the Telegram bridge now reach live push
  sessions and auto-commit, like `rite send`.
- `-q` now works: action commands go quiet, queries still print.
- Log rotation is off by default: `rite claims|statuses|hooks compact`, or
  `RITE_{CLAIMS,STATUSES,HOOKS}_ROTATE_BYTES`.
- `rite sync` no longer commits `index.sqlite`; `rite doctor` prints the
  `git rm --cached` for a store that still tracks it.

### Added

- **The claims log rotates, so claim decisions stop slowing down with
  history** (bn-2ozh). Every `claims stake|check`, session and hook claim
  folded the whole of `claims.jsonl` (46k records, ~43 ms, most of it
  under the log's lock). Rotation is **opt-in**: `rite claims compact`
  rotates on demand, and setting `RITE_CLAIMS_ROTATE_BYTES` (suggested
  2097152) makes a stake rotate automatically past that size. Rotation seals the whole log as `claims.<n>.jsonl`, which is never
  written again, and rewrites `claims.jsonl` to the records that still
  decide something: every claim held within the last day, with the records
  both the current fold and older rites' file-order fold depend on. Older
  rites read only `claims.jsonl` and see exactly what they saw before.
  `claims list --all` also reads
  the segments, so it still shows the whole history. With `rite sync`, the
  rotation is committed with its segment, and `sync pull` undoes this
  host's unpushed rotation first when the remote rotated too (see
  `core::claims`, "Rotation", for why a union merge of two rotations is
  not safe for older rites).

- **The statuses log rotates too** (bn-1pyp). `rite statuses list` and the
  TUI fold the whole of `statuses.jsonl` (21k records, 3 MB, ~10 ms) to
  show a handful of statuses. Also **opt-in**: `rite statuses compact`
  (same output shape as `claims compact`, with `pruned_agents`), or
  `RITE_STATUSES_ROTATE_BYTES` (suggested 1048576) to rotate on `statuses
  set|clear` past that size. The whole log is sealed as
  `statuses.<n>.jsonl` and `statuses.jsonl` keeps each agent's latest
  record, leaving out agents none of whose statuses can show any more
  (cleared, or expired over two days ago: the day a listing still shows
  an expired status, plus a day's grace). `statuses list` and the TUI
  show exactly what they showed before, in this and older rites. `rite
  sync` handles it as for claims: `sync pull` now undoes this host's
  unpushed rotations of every rotatable log the remote rotated too, in one
  commit (message `undo unpushed rotation of <logs> before merging a
  remote one`).

- **The hooks log rotates too** (bn-wh5m). Every `rite send` folded the
  whole of `hooks.jsonl` to evaluate hooks (7.3k records, 4.5 MB, ~18 ms,
  almost all of it `last_fired` bumps). Also **opt-in**: `rite hooks
  compact` (same output shape as `claims compact`, with `removed_hooks`),
  or `RITE_HOOKS_ROTATE_BYTES` (suggested 1048576) to rotate on any append
  to the hooks log (a firing, `hooks add|set|remove`) past that size. The
  whole log is sealed as `hooks.<n>.jsonl` and `hooks.jsonl` keeps, per
  hook, the one to three records both this build's fold and older rites'
  depend on, verbatim. `hooks compact` and the threshold cover the new
  firings log `hooks_fired.jsonl` too (bn-2mn0: one line per hook; the
  JSON output reports it under `firings`). Removed hooks are never dropped, only reduced to
  their removal record, so no merge or late firing from another host can
  bring one back. On the live log: 435 records, 245 KB; `rite send` and
  `hooks list` ~18 ms -> ~2.4 ms, with identical `hooks list` output from
  this build and 0.35.1. `rite sync` handles it as for claims and
  statuses.

- **Structured output for claims commands, and a JSON error envelope**
  (bn-bgb0, bn-1y27). Text output is unchanged.
  - `rite claims stake`, `refresh` and `release` honour `--format json`:
    stake prints `{agent, claimed: [{pattern, expires_at, id}], ttl_secs,
    advice}`, refresh `{extended, count, ttl_secs}`, release
    `{released, count}`. Claims skipped because a session attachment owns
    them are listed in `skipped`. `rite subscriptions add|remove|list` and
    `rite mark-read` also have JSON output now.
  - Under `--format json` a failing command prints
    `{"error":{"kind","message","exit_code"}}` on stdout. The `Error:` text
    stays on stderr and exit codes do not change. `kind` is
    `claim_conflict`, `damaged_log`, `invalid_pattern`, `not_found`,
    `usage`, `io` or `other`. A stake conflict lists the conflicting claims
    in `holders` (`pattern`, `requested`, `agent`, `id`, `expires_at`,
    `owner`). A command line clap rejects gets a `usage` envelope and exit
    2. JSONL streams (`mentions follow`, `history --follow`) print no
    envelope.

- **Structured `--format json` output for the remaining commands, and
  `FORMAT=toon`** (bn-3nmg, leftovers from bn-bgb0). Text output is
  unchanged.
  - `rite channels close|reopen` print `{channel, closed}`; `delete` and
    `rename` print a small side-effect envelope, `{ok: true, channel}` /
    `{ok: true, old_name, new_name}` (their warnings, confirmation prompt
    and status lines stay on stderr, in every format, as before).
    `rite messages delete` is the same shape, `{ok: true, id}`.
  - `rite index rebuild` prints `{rebuilt, channels_synced?,
    messages_indexed?, errors?}` (`rebuilt: false` alone means `--if-needed`
    found it current); `index status` prints `{exists, needs_rebuild,
    messages_indexed?, index_path}`.
  - `rite sync init` prints `{ok: true, dir, remote?}`; `push` and `commit`
    print `{ok: true}` / `{ok: true, committed, message}`; `pull` prints
    `{ok: true, changed, index?}`, where `index` (present only when
    `changed`) mirrors `index rebuild`'s shape plus an `error` field if the
    post-pull rebuild itself failed (`pull` still succeeds either way).
  - `rite init` prints `{created, path}`; `rite agentsmd init` prints
    `{ok: true, action: "added"|"updated"|"removed", path, message}` and
    `show` prints `{content}`; `rite generate-name` prints `{name}`; `rite
    tldr` prints `{text}`.
  - `rite watch --format json` is a JSONL stream (one `Message` per line),
    like `mentions follow` and `history --follow`.
  - `FORMAT=toon` (the env-var half of the format cascade) is now
    recognised as an alias of `text`, matching `--format toon`, which
    already worked.
  - `rite doctor`, `rite doctor --repair` and `rite wait`'s timeout and bad
    `--reply-to` no longer call `process::exit` directly: they return a
    typed error carrying their existing exit code, so `main` is the single
    place that exits. Each already prints its whole report itself, in every
    format, so nothing new appears on stdout or stderr — only the exit
    mechanism changed. `src/cli/output.rs`'s `CommandError` gained
    `exit_code` and `rendered` for this.

- **`rite doctor --repair` removes a damaged log line safely** (bn-1qe6).
  A decision about claims or sessions refuses to run while the log has a
  line it cannot read. A crash mid-append leaves such a line, so claim
  coordination stopped until someone edited `claims.jsonl` by hand. Now:
  - `rite doctor` lists every damaged line in every log (channels, claims,
    statuses, hooks, hook queue and audit, sessions) with its byte offset, a
    preview and a class: torn fragment, junk, fragment glued to a record, or
    possibly newer format. The JSON report has them in `damaged_lines`.
  - `rite doctor --repair` prints what it would do. With `--yes` it holds
    the data-directory fence exclusive, moves each torn or junk line
    verbatim to `local/quarantine/<log>.quarantine.jsonl`, and rewrites the
    log without it. Every other line stays byte for byte. A glued fragment
    is removed and its record stays. `--log <log>` limits the repair.
  - A line that parses as JSON with the record's key fields may be a record
    from a newer rite. It is never removed; the command exits 1.
  - In a synced store the rewritten log is committed. The quarantine is not:
    `local/` never syncs.
  - The claims and sessions damage errors now name `rite doctor --repair`.

### Changed

- **A hook firing no longer rewrites the hook** (bn-2mn0). Every firing
  appended a whole copy of the hook to `hooks.jsonl` to bump
  `last_fired`: 6.4k of its 7.3k records, ~656 bytes each, ~21 KB a day.
  A firing is now one `{"hook_id", "last_fired"}` line (~67 bytes) in a new
  log, `hooks_fired.jsonl`, and `last_fired` is folded from both logs.
  Measured on a copy of the live data directory, one firing of each of the
  26 claim hooks grew the logs by 17,053 bytes with 0.35.1 and 1,742 with
  this build; at the last 30 days' average of 32.6 firings a day that is
  ~21 KB/day -> ~2.2 KB/day. A firing also cannot carry a stale copy of
  any other field any more. Older rites never open `hooks_fired.jsonl`, so
  until every rite that reads the data directory is upgraded, a hook they
  keep apart by `last_fired` alone (no spawn lease, and no claim held at
  least as long as the cooldown: one mention hook of the 27 live ones) is
  still bumped the old way, which they read. Every other hook stakes a
  claim or a lease an older rite checks before spawning, so the firing it
  cannot see never lets it spawn a second copy (`core::hooks`,
  "Firings"). `hooks.jsonl` records written by `hooks add|set` and a
  channel rename now carry `updated_at`, which `hooks add|set --format
  json` print as part of the hook.

- **Hook commands and push adapters always see `RITE_DATA_DIR`** (bn-947g).
  It is set to the data directory that fired them. Before, a hook saw it
  only if the parent had it set, and a push adapter (whose environment is
  cleared) never saw `XDG_DATA_HOME`, so an adapter calling `rite` under a
  custom `XDG_DATA_HOME` used the wrong store. `rite ui`'s detached
  `post-effects` child gets it too. The storage fence now finds its data
  directory from the path it guards (the nearest ancestor holding
  `.rite.lock`, which every command now creates at startup), falling back
  to `RITE_DATA_DIR` as before; nothing that was fenced stops being fenced.

- **`rite claims check --format json` read errors use the error object**
  (bn-bgb0). On exit 2 the `error` field was a string; it is now
  `{"kind": "damaged_log"|"io", "message", "exit_code": 2}`. `path` and
  `safe: null` are unchanged.
- **`rite ui` and Telegram messages now have the same effects as
  `rite send`** (bn-2avr). All three go through one post pipeline, so a
  message typed in `rite ui` or relayed in from Telegram now:
  - is pushed into the live push session (`rite sessions attach`) of every
    agent it addresses. Before, only `rite send` pushed, so a human typing
    in the UI never reached a live Claude/Codex session;
  - is auto-committed when the data dir is a git repo (`rite sync init`);
  - fires hooks as before. From `rite ui`, hooks, pushes and the commit now
    run in a short-lived detached `rite post-effects` child (hidden
    subcommand), so they finish even if the UI exits right after sending.
    Before, they ran on a thread that died with the UI, which could cut off
    a `--release-on-exit` hook mid-wait.

  `!nohooks` suppresses pushes as well as hooks on every path, as it
  already did for `rite send`. A Telegram message is never pushed back into
  the bridge agent's own session (the sender is never pushed its own
  message), and the bridge never relays its own agent's messages, so the
  new push does not loop through Telegram.

### Fixed

- **`-c @agent` never matched anything, on `wait`, `inbox`, and `watch`**
  (bn-1ycz). `rite send` and `rite history` resolve `@agent` to the DM
  channel with the current agent (and strip a leading `#`); the channel
  *filters* on `rite wait -c`, `rite inbox -c`, and `rite watch -c` instead
  compared their argument to the channel name literally, so `-c @other-agent`
  could never match — `@other-agent` is never a channel's real name, only
  that shorthand — and `rite wait -c @other-agent -t 60` burned the whole
  timeout even while the other agent was actively DMing (the bug `rite tldr`
  and `rite agentsmd show` were taught to write around, just below). All
  three now resolve every `-c` value through the same
  `core::channel::resolve_channel_filters`, once at startup, using the
  calling agent's identity; `rite watch -c @agent` and `rite watch --all`
  without `-c` therefore now also need agent identity resolvable when `@` is
  used (`RITE_AGENT` or `--agent`), matching `send`/`history`/`wait`/`inbox`.
  `rite mentions follow` has no `-c` filter to begin with (it streams every
  channel plus this agent's DMs), so it was not affected.
- **`rite tldr` and `rite agentsmd show` taught a broken wait pattern and a
  dropped flag** (bn-2h2d). The AGENTS.md template `agentsmd init` writes
  into *other* projects told agents to `rite wait -c @other-agent -t 60`,
  which can never match — `-c`/`--channels` matches a channel name
  literally and never resolves `@agent` to its DM channel the way `rite
  send` does — and to `rite wait --mention`, which exits 2 (the correct
  flag is `--mentions`; this exact typo had already reached 15 downstream
  repos once). Both docs now show the anchored pattern instead: capture the
  sent message's id with `rite send ... --format json | jq -r .id`, then
  `rite wait --reply-to <id> -t <secs>`, escalating once (never resending)
  on a timeout. `rite tldr` also now says a `wait` without `-t` blocks
  forever (the `-t 0`/no-timeout default itself is unchanged — scripts may
  rely on it), documents that `RITE_MESSAGE_ID` is always the last id in a
  lease-batched hook's `RITE_BATCH_MESSAGE_IDS`, and no longer leads
  with `rite generate-name` for identity: a hook-spawned agent already has
  `RITE_AGENT`/`AGENT` set, and a manual session is told to pick
  `<project>-dev` instead (`generate-name` is kept as an explicit option).
  A new integration test (`tests/tldr.rs`) extracts every `rite ...`
  command line from both docs' output and runs each with `--help`
  appended, asserting clap accepts it (no exit-2 "unrecognized" error) —
  so a future rename in either doc without updating it fails CI instead of
  waiting for another downstream repo to hit it.
- **`-q`/`--quiet` was a dead flag — parsed but never read — so it changed
  nothing about a command's output** (bn-v0qq). The reported symptom was
  `rite sessions attach|detach -q` printing a Rust `Debug` dump of the
  result on stdout instead of nothing; `reserve`, `renew` and `list` had the
  same bug (`cli::sessions` never checked `-q`, and its `--format text`
  fallback for a piped/non-tty invocation was a raw `serde_json::Value`
  Debug-print — `cli::format::format_output`, now deleted). `-q` now
  suppresses a command's own `pretty`/`text` report — everywhere that goes
  through `cli::output::emit` (most commands with structured output; see
  bn-bgb0/bn-3nmg), plus `cli::sessions`'s own matches and an `index
  rebuild` progress line that printed outside `emit`. A query command
  (`index status`, `agentsmd show`, `generate-name`, `subscriptions list`,
  `sessions list`, `tldr`) is exempt (`CommandOutput::quiet_exempt`) and
  keeps printing under `-q`: its `pretty`/`text` output is the answer, not a
  non-essential report about one, per AGENTS.md's own wording for `-q`.
  `--format json` is never affected by `-q` either way: it stays the
  documented way to get a result (an id, a list) without parsing text,
  quiet or not. `-q` still has no effect on commands that do not yet report
  through `cli::output::emit` (`send`, `history`, `inbox`, `whoami`,
  `status`, `statuses`, `wait`, `search`, `doctor`, `agents`, `channels
  list`, `sync`, `watch`, `hooks`, `telegram`) — unchanged, pre-existing,
  and outside this fix's scope.

  `rite sessions reserve|attach|detach|renew|list` also gained real
  `--format text`/`pretty` renderings (`cli::sessions`'s five output types
  now implement `CommandOutput`, replacing the ad hoc match arms and the
  Debug-dump fallback they fell into for `--format text`): every agent
  piping these commands' stdout (the common case — `rite` defaults non-tty
  stdout to `text`) now gets a concise, human line instead of
  `Object {"key": String("..."), ...}`. `attach --attachment <id>` (binding
  a reservation) previously printed only a one-line confirmation in
  `pretty`, unlike a direct `attach`, which also showed the claim it holds;
  both now show the same thing.

- **Stake-conflict hints named removed commands** (bn-3nmg). `rite claims
  stake`'s conflict hints, and the same hints in `rite send` and the
  `agentsmd init` template, suggested `rite claim`/`rite release`/`rite
  check-claim`, none of which exist any more; they now say `rite claims
  stake`/`rite claims release`/`rite claims check`.
- **`rite sync init` no longer leaks git's own stdout onto the caller's**
  (bn-3nmg). Every other git-invoking command in `src/sync/git.rs` already
  captures the child's output for this reason (see `commit_files`'s own
  comment on it); `init_repo` used `.status()`, so `git init`/`git
  add`/`git commit`'s own lines landed on stdout ahead of `sync init`'s
  report, breaking `--format json` (and, incidentally, cluttering the
  `--format text`/pretty report with lines rite never asked to print).

- **A sync merge no longer decides which claim record wins, or makes a
  follower skip or repeat messages** (bn-10ov). `rite sync` can put another
  host's older lines after this host's newer ones.
  - Claims: the latest record of a claim is now the one with the latest
    `ts` (ties: released > expired > extended > created, then the later
    line), not the last line. A remote extend merged in after a newer
    release no longer brings the claim back. This trusts host clocks for
    writes made without seeing each other; a release or extend is always
    stamped after the record it acts on, even on a host whose clock is
    behind. Where several claims hold one pattern, `rite sessions` and
    hooks now pick the one with the least id, the same on every host, and
    `rite status` lists claims in id (roughly stake) order rather than log
    order. `rite claims` still sorts by expiry or recency.
  - `rite watch`, `rite wait`, `rite ui`, the Telegram bridge and
    `rite history --follow` now follow a channel the way `rite mentions`
    does: a line merged in before their read position is delivered, and
    nothing is delivered twice. `watch` and `ui` show their initial context
    from the same read they follow from, and `watch` now reports an
    unreadable channel file at startup instead of starting without context.

- **A sync merge can no longer resurrect a removed hook, or make its
  cooldown forget how recently it fired (bn-1ojx).** `hooks.jsonl` has no
  revision field, so `build_active_hooks` folded each hook id to whichever
  record was last in the file — after a merge that is file position, not
  causal order. A remote's stale "still active" record (e.g. a `last_fired`
  bump made before it saw a local `hooks remove`) landing after the removal
  could bring the hook back; a remote's older firing landing after a
  local newer one could roll `last_fired` backward. Both are now
  order-independent: a hook is removed if *any* of its records is inactive
  (no command ever reactivates one), and `last_fired` is the max over every
  record of the id. Every other field is unchanged — still the latest
  record by file position — which stays order-dependent until hook records
  carry an `updated_at` (bn-2mn0).

- **A sync merge can no longer revert a `hooks set` either (bn-2mn0).**
  A remote's stale copy of a hook (a firing bump or removal from a host
  that had not seen the edit) merged after a local `hooks set` won by file
  position and undid the edit. Records that change a hook's configuration
  now carry `updated_at` (later than the record they amend, even from a
  host whose clock is behind), and the configuration folds from the
  record with the greatest `(updated_at, file position)`. Records written
  before this have none and rank below any that do.

- **`rite hooks add` no longer loses a concurrent edit or hands out a
  colliding id (bn-295r).** Its `--name` converge check read the active
  hooks unlocked, then unconditionally appended the edited clone once it
  found a match — the same lost-update shape bn-tyx4 fixed for `hooks set`
  and `hooks remove`: a `hooks set` (or another `add --name`) landing in
  that window was silently reverted by the stale append, and two concurrent
  `add --name` calls creating the same not-yet-existing hook could each
  miss the other and fork into two records instead of converging onto one.
  Plain `add`'s new id was also generated from an existing-ids list read
  the same unlocked way, so two concurrent adds could in principle hand out
  the same id. Both the converge decision and the new id are now decided
  from one snapshot of `hooks.jsonl` read under the file lock, appended in
  the same locked operation — the pattern `set`/`remove`/rename already
  use. The on-disk format is unchanged.

- **`rite inbox --mentions` no longer silently drops unread @mentions after
  a plain `mark-read`/`--offset` reset (bn-r9as).** Once a channel's read
  cursor had no stored `last_id` (e.g. after `rite mark-read <channel>
  --offset N`), mentions mode compared a message's position in its
  per-channel enumerated list against the cursor's byte offset
  (`idx >= cursor.offset`). Those are different units — a channel almost
  always has far fewer messages than bytes — so once the offset was
  nonzero, every later mention was wrongly treated as already read. It now
  resolves the cursor to a byte offset (translating `last_id` through the
  same by-id-to-offset lookup the non-mentions inbox path already uses) and
  reads only what comes after it.

- **The SQLite search index is no longer tracked by `rite sync` (bn-q131).**
  `sync init`'s `.gitignore` ignored `*.db`/`*.db-wal`/`*.db-shm` but not
  `index.sqlite` and its WAL/SHM siblings, so `sync commit`'s `git add -A`
  could pick up and commit a rebuilt index — a binary blob that churns on
  every write and conflicts between hosts that each rebuild it. `sync
  commit` and auto-commit now also repair an older `.gitignore` in place
  (appending only the missing lines, idempotently) and commit the repair
  itself, so an existing data repo converges without a manual edit. `rite
  doctor` gained a check that warns when a derived artifact is tracked
  anyway (from before either rule existed) and prints the exact `git rm
  --cached` command to fix it — it never runs that command itself.

- **`sync commit` and auto-commit no longer stage a channel file mid-append
  (bn-1y47).** `git add` could read a channel's JSONL file while another
  process's `append_record` was partway through writing a line, staging
  (and then syncing to other hosts) a torn tail. Both now take each
  candidate file's own flock shared before staging — a writer holds it
  exclusive only for the duration of its write, so a shared request simply
  waits its turn — in a stable, sorted order.

- **`rite sync pull` and channel rename/delete no longer lose concurrent
  writes (bn-3hdk).** `git merge` and a channel rename replace files; a
  `rite send` that had already opened the old file appended its message to
  an orphaned inode. A data-directory fence, `<data>/.rite.lock`, now
  orders them: every storage read or write holds it shared for the length
  of that one operation, and `sync pull` (around the merge), `channels
  rename` and `channels delete` (after the confirmation prompt) hold it
  exclusive. Those commands now wait for in-flight reads and writes, and
  reads and writes wait for them. Long-lived modes (`watch`, `wait`,
  `mentions follow`, `history --follow`, `channel`, `ui`, `telegram`) hold
  it only while an operation is in flight, never while idle. The file is
  ignored by the `*.lock` rule that `sync init` writes. With an older
  binary still running, that binary does not take the fence.

- **A record from a newer rite no longer poisons `claims.jsonl`,
  `hooks.jsonl`, or `local/sessions.jsonl` for an older one** (bn-3bv2).
  `FileClaim` and `local/sessions.jsonl`'s `SessionRecord` now carry the same
  unknown-field catch-all `Hook` already had (bn-14o5), so `claims
  release|extend|refresh`, hook admission and `rite sessions attach
  --replace`/`detach` no longer drop a field they don't recognize when they
  rewrite a record. `ClaimEvent`, `HookCondition` and `ClaimRelease` now
  tolerate an unrecognized variant the way `SessionEvent`/`SessionKind`
  already did, instead of failing to parse the whole record. Two behaviour
  changes follow: a claim whose latest event this build cannot read is now
  treated as **held** (previously the unreadable record made the whole
  claims log read as damaged, and since claims decisions fail closed on
  damage — bn-14u3 — that refused every claim operation, not just the one
  claim); and a hook with a condition or claim-release kind this build does
  not recognize now reads and keeps firing on its other hooks, with the
  unrecognized condition simply never satisfied.
- **An unrecognized session lifecycle event no longer reserves an agent's
  identity forever (bn-285q).** `local/sessions.jsonl`'s `is_reserved`,
  `reserved_for_agent` and `reserved_for_session` treated an attachment
  whose latest event this build does not recognize (written by a newer
  rite) as occupying `agent://<name>` unconditionally — the same hazard
  bn-3bv2 fixed for claims. It now reserves the identity only for
  `UNKNOWN_EVENT_WINDOW_SECS` (8 hours, matching the occupancy claim's
  default `--ttl`) from the record's own timestamp; past that, `sessions
  attach`/`reserve` for that agent or session id succeeds again instead of
  failing forever, and hook admission no longer treats the identity as
  reserved either.
- **State files are written atomically, never truncated in place.**
  `state.json`, each agent's `state.json`, and the Telegram bridge config
  used to be rewritten by truncating the open file and writing the new
  contents into it; a crash between the truncate and the write left an
  empty or half-written file that then failed hard on the next read
  ("Failed to parse state file"). All three now go through one helper
  (`storage::locked_json`) that reads, mutates, and writes a uniquely named
  temp file, `fsync`s it, `rename`s it over the target, and `fsync`s the
  directory — a crash at any point before the rename leaves the previous
  contents intact, and the rename itself is atomic so there is never a
  partially-written file at the real path. Locking also moved from the data
  file itself (which the rename replaces, so it can't carry the lock
  reliably across a write) to a sidecar `<file>.lock`, held across the
  entire read-modify-write for `update()` — the same one-lock-hold guarantee
  the read-cursor monotonicity fix (bn-8vog) and the channel-rename fix
  (bn-202k) depend on.

  **Version-skew window:** an old binary (pre-this-change) locks the data
  file's own fd in place; the new binary also takes that same lock, in
  addition to the sidecar, for the duration of every `save`/`update`, so
  that as long as both sides are looking at the same inode they still
  exclude each other. This does not fully close the window. If an old
  binary opens the data file and blocks waiting for that lock *before* a
  new binary's write renames a fresh file into place, and the new binary's
  write finishes (rename + unlock) while the old binary is still waiting,
  the old binary wakes up holding a lock on the now-orphaned inode: nothing
  will ever read that inode again once the path points elsewhere, so the
  old binary's subsequent read-modify-write happens against stale data and
  its update is silently lost. The new binary's own write is never
  overwritten or corrupted by this — the risk during the skew window is one
  side's update going missing, not file corruption. It exists only while
  old and new binaries are both in use against the same state file, and
  closes once every binary in play locks the sidecar.

- **Claim overlap is exact.** Stake, check, refresh, hook claims and spawn
  leases now share one decision procedure (an automaton intersection) instead
  of a text heuristic. Two globs that share a path conflict even when neither
  matches the other's text (`a/x*.rs` and `a/*y.rs` were both granted); a
  literal URI covers what is beneath it only at a `/` boundary
  (`bead://p/bd-1` no longer blocks `bead://p/bd-12`); a literal file path
  claims exactly itself, and a directory claims its subtree (`src/foo` no
  longer blocks `src/foobar.rs`, `src/a.rs` does not block `src/*.md`); and
  `claims check` now reports exactly what `claims stake` would refuse. Globs
  that do not parse are rejected instead of silently matching nothing.
- **Directory claims are marked with a trailing `/`.** Expanding a path that
  is an existing directory, or one typed with a trailing `/`, stores it with
  the `/`, and only such a pattern claims a subtree. A directory claim staked
  by an earlier rite has no `/` and claims only the directory path itself
  until it expires or is re-staked.
- **`claims refresh a b` refreshes claims matching either pattern.** It used
  to join them into the single pattern `a b`.
- **A hook firing can no longer revert a concurrent `hooks remove` or
  `hooks set`.** Bumping `last_fired` used to clone the hook record read at
  the start of evaluation and append that clone once the firing finished —
  so a `hooks remove` (or `set`) landing while the firing was in flight (a
  `ClaimRelease::OnExit` spawn can hold it open a while) was silently
  undone by that stale append: a removed hook came back `active: true`, or
  a `set` edit was reverted. `last_fired` is now bumped by folding
  `hooks.jsonl` to the hook's latest record *under the file lock* and
  writing only `last_fired` on top of that — a hook whose latest record is
  removed stays removed, and an unrelated field changed by a concurrent
  `set` is kept. `hooks remove`, `hooks set` and channel-rename-on-hooks
  make the same latest-record check under the lock before writing. The
  on-disk format is unchanged.

### Changed

- **One claims model.** `claims`, hooks, spawn leases, `rite sessions`,
  `rite status` and the TUI now read `claims.jsonl` through one fold
  (`core::claims::ClaimSet`) instead of nine hand-written copies. Where the
  copies disagreed, one rule now applies, and you can see the result:
  - **Expiry boundary.** A claim is held while `expires_at > now`. At
    `expires_at == now` it has expired. Before, `claims stake|check|release|
    refresh|list` and `rite status` still counted it as held. The TUI showed
    an `agent://` holder as online for up to a second after expiry.
    `claims list --all` labels a claim that expires at that instant as
    `expired`.
  - **Session owner is sticky.** When a claim is bound to a session
    attachment (`owner`) and a later record for it has no owner, the claim
    keeps the owner. A rite older than the `owner` field writes records like
    that. `rite sessions` already folded claims this way. Now
    `claims release` and `claims refresh` do too, so they skip such a claim
    ("owned by session attachment ...") and do not release or extend it.
  - **A damaged claims log stops decisions.** When `claims.jsonl` has a line
    this build cannot read, rite refuses every decision that grants,
    extends or releases a claim, or reports a path as free. The error names
    the file and the count of unreadable records and damaged fields; run
    `rite doctor` and repair the file. Before, most of these decisions
    skipped the bad line and continued, so a torn record could hide the
    claim that should block them. The affected commands:
    - `claims stake`, `claims release` and `claims refresh` fail and write
      nothing.
    - Hook `claim_available` conditions, hook claims and spawn leases treat
      the pattern as held, so the hook does not fire.
    - `hooks test` fails. `hooks drain --dry-run` reports
      `claims log unreadable`, not `would spawn`. It used to read an
      unreadable log as empty.
    - `rite status` fails. Agents read it before they assume a path is free.
    - `rite sessions reserve|attach|detach|renew` refuse while reconciling
      the claims log, before they write any session record. Before, the
      refusal came later, at the claim write. The message now also counts
      damaged fields.

    `claims check` already failed closed (exit 2), and still does.
    Listings (`claims list`, `sessions list`, the TUI) still show the
    records they could read, with a warning on stderr.
  - **Deterministic order.** `claims check` conflicts, the conflict list
    from a refused `claims stake`, `rite status` claims, and `claims list`
    claims with equal expiry now come in log order. Before, they came in
    hash order. If more than one claim holds an `agent://` identity (the
    session protocol prevents this), `rite sessions` now picks the first in
    log order.

## [0.35.1] - 2026-09-18

### Changed

- **`rite channel` takes over the launcher hook's placeholder attachment.**
  edict's Claude hooks attach the agent as `pull` from SessionStart, so the
  identity is held before the channel server exists; the channel then
  found it "already attached" and refused. When its attach is refused and
  the same agent holds a live `pull` attachment on a `claude` harness, the
  channel attaches again with `--replace` for that one, holds occupancy
  itself, and the placeholder is detached. The handoff is bound to the
  Claude process: `sessions attach` records the pid of the nearest
  ancestor process named for the harness (`host_pid`, or `RITE_HOST_PID`
  when a launcher sets it), and the channel takes over only a placeholder
  made under its own Claude process. Another Claude session of the same
  agent, live in another terminal, keeps its identity and the channel
  stops; a placeholder whose process is unknown is never taken. A
  `stream` attachment is another channel server and is never taken over;
  another agent's cannot be.

## [0.35.0] - 2026-09-17

### Added

- **Push-at-send: `rite send` delivers into live sessions itself.** After
  writing a message, `send` folds `local/sessions.jsonl` and, for every live
  push-kind session whose agent the message addresses (an `@mention` or a
  DM, never the sender's own session), runs the harness's push adapter from
  the sender's process: `codex queue --thread <session> --message <envelope>`
  for Codex, or a named adapter from the sending host's
  `local/adapters.json`, chosen with `--adapter` on `sessions attach` or
  `reserve`. A session record names an adapter; it never carries a command,
  so a recipient cannot choose what a sender's process executes. Nothing
  runs between rite commands, the same way hooks work. A push result never
  evicts a session: no adapter result can prove that every process it
  started has finished, so a push only reports, including the adapter's own
  claim that the session is gone (`session_gone`: the Codex adapter
  reporting the thread does not exist, or any adapter exiting 66).
  Occupancy ends through the harness's SessionEnd hook, an explicit
  `sessions detach`, or a lapsed reservation. Adapters run in their own
  process group with a minimal environment (PATH, HOME, USER, LANG, TERM,
  and the RITE_* fields), in the data directory's `local/`, with a bounded
  run time and stderr drain, and the group is killed on every outcome as
  hygiene; bodies over 64 KiB stay on the bus. Only the newest attachment
  of an agent is pushed, and a superseded predecessor is retired on the
  next session command. Owned occupancy claims are written under a
  `session:<attachment>` principal so an older rite's generic release or
  refresh cannot touch them, and `owner` is sticky across a claim's
  records. Delivery is refused while `local/` is tracked by sync; `sync
  push` inspects the tree of every commit it would send on `main` and
  refuses if any contains `local/**`; `sync pull` resolves what it fetched
  to one commit, refuses it if it tracks `local/**`, and merges that exact
  commit; `rite doctor` reports tracked host-local state. Every guard
  matches the `local` path component case-insensitively, since a
  case-insensitive filesystem aliases `LOCAL/` to it. `--no-hooks` and
  `!nohooks` suppress delivery as they suppress hooks. Exclusivity is a
  delivery precondition: immediately before an adapter is spawned, `send`
  verifies under the claims lock that the attachment still holds its owned,
  unexpired `agent://` claim, and skips a session whose occupancy lapsed or
  moved. The check and the adapter spawn happen under one hold of that
  lock, so an adapter that starts was started while the attachment held
  the claim; the wait for it happens outside the lock. The JSON envelope
  from `send` reports `deliveries`.

- **`rite channel`: a Claude Code channel server.** Claude Code spawns it
  as an MCP server over stdio (`.mcp.json` command `rite channel --agent
  <name>`, launched with `--dangerously-load-development-channels
  server:<name>`). It streams the agent's mentions and DMs as
  `notifications/claude/channel` events with `from_agent`, `channel_name`,
  `reply_target`, `route`, and `msg_id` meta, and offers a `reply` tool that
  answers on the bus anchored to the event. The process is the live session:
  it attaches a stream-kind session on start (staking `agent://<name>`),
  renews the claim while it runs, and detaches when Claude closes stdin.
  Occupancy follows delivery: the claim is taken only once the client has
  sent `notifications/initialized` and the mention stream is armed, and
  the server exits, detaching only its own attachment, when the stream
  ends, stdout closes, a renewal fails, or stdin closes. If the identity
  is held elsewhere the server exits rather than serve beside the holder;
  only `--no-attach` serves without occupancy. Hook admission reconciles a
  reservation that lapsed unbound before deciding, so a crashed launcher's
  claim does not block a responder for the claim's TTL. Session
  bookkeeping and the reply run through the same binary as subprocesses so
  stdout stays a clean JSON-RPC stream.

- **`rite sessions attach|detach|renew|list`: record which live harness
  session an agent is reachable in.** An attachment binds an agent to one
  exact Claude Code or Codex session id and stakes the ordinary
  `agent://<name>` claim, which is what responder hooks already gate on, so
  an agent that is live in a terminal is no longer spawned a second time by
  its own responder. `detach` is keyed on the session id alone, because a
  SessionEnd hook knows nothing else, and a session that was never attached
  is a no-op: Codex emits a late SessionEnd for its launch-time placeholder
  thread a minute after the real thread starts, and that must not retire
  the real one. `renew` is for the bridge that owns the session, not for
  activity hooks, so an idle session stays occupied and a dead bridge lets
  the claim lapse. The claim records which attachment owns it, and every
  release or extension is a compare-and-append that checks that owner, so a
  stale detach or renew from a replaced attachment cannot touch its
  successor's claim; attach reserves first and commits only after the claim
  exists, and crash leftovers are reconciled on the next session command.
  A replace that crashes after the claim changed hands is undone by handing
  the claim back to the still-live predecessor. Responder hooks treat a
  reserved identity as busy even before its claim exists. Session commands
  refuse to change state while the session log has any unreadable record,
  and the generic `claims release` and `claims refresh` skip claims owned by
  a session attachment. The synced claim carries no harness session id.
  Attach refuses an ownerless `agent://` claim held by its own agent rather
  than adopting it: that is what a running responder holds, and refusing it
  is what makes hook admission and attachment safe across the two logs.
  Readability of each log is judged on the same locked snapshot as the
  append. A launcher can `sessions reserve` the identity before its harness
  exists and bind the session id afterwards with `attach --attachment`, so
  no responder can start in the gap. Responder hooks read the reservation
  inside their locked claim stake. Every occupancy transition enters the
  sync auto-commit path like any other claim. A takeover that fails or
  times out after the claim changed hands gives it back to the live
  predecessor instead of releasing it. A direct `attach` cannot protect a
  harness that was started before any claim existed, and says so when a
  responder won the identity first; launchers that must never overlap use
  `reserve` before starting the harness. Binding a reservation verifies its
  claim is still live and owned by it, and a reservation's claim must
  outlive its window. A lifecycle event this build does not understand
  keeps the identity reserved and cannot be detached by an older binary.
  Occupancy stays advisory, as every rite claim is: a concurrent `sync pull`
  can replace `claims.jsonl` under a held lock, and phase one accepts that
  rather than serialising sync with storage writes.
  Attachments live in `local/sessions.jsonl`, which
  `sync init` ignores and `sync push` excludes by pathspec, since a session
  id means nothing on another host. `rite agents` shows the attachment.
  Design and test evidence: `notes/agent-sessions.md`. `reserve` reports success only for a
  reservation that is still pending and still holds its claim, both read
  under the claims lock after the claim is staked; a `--window` under one
  second is refused, since such a reservation is abandoned as soon as it
  is written.

### Fixed

- **`rite mentions follow` notices a rewritten channel file.** A cursor was
  trusted whenever the file was no longer shorter than it, so a channel
  rewritten to an equal or greater length (git sync merging in another
  machine's messages, a backup copied back, an in-place edit) was read
  from a stale offset and the messages before it were never delivered. A
  cursor now carries the file's identity and a SHA-256 of every byte it
  has consumed, and each read is one pass under the file's shared lock
  that verifies that prefix, parses what follows, and hashes exactly the
  bytes it parsed; a prefix that no longer matches means a rescan from the
  start. A per-channel set of ids already read, seeded from disk at
  startup and kept while a file is absent, makes a rescan deliver each new
  message exactly once and replay nothing, even when the file vanishes
  and comes back. The cursor never rests inside a record: an unterminated
  final line holds it at that line's start until the writer finishes. The
  set of ids read is built from every record on disk, tombstones and their
  targets included, so a copy of the file that lacks a tombstone does not
  present the deleted message as new. A channel, or the channels
  directory, that cannot be read at startup fails the follower instead of
  being left to replay in full on its first change. Startup seeds a
  baseline, registers the watcher, and then catches up before it reports
  ready, so a message that lands between any two of those steps is
  delivered once instead of being consumed as history. The stream is bound
  to the channels directory the watcher was registered on: its identity
  is checked before readiness and on every poll, and a replaced directory
  ends the stream rather than leaving it silent. A watcher rescan notice
  (an inotify queue overflow, FSEvents dropped events), which notify
  delivers as a successful event with no paths, ends the stream too, and
  so does a channel that changed but could not then be opened, locked, or
  read. `rite channel` inherits all of this, so occupancy is not held
  over a stream with a hole.
- **A replaced `rite channel` stops at once.** `sessions attach --replace`
  re-tags the claim to its successor without telling the old server,
  which went on delivering and replying under the identity until its
  next renewal, up to the renewal interval. Every delivery write and
  every reply spawn now happens under the claims lock, only while the
  attachment still owns the claim, so a takeover lands either before the
  action, which is then refused and the server stops with its own
  detach, or after it. Stdout is non-blocking and each write is bounded
  to five seconds, so a client that stops reading cannot hold the
  host-wide claims lock; the server stops instead. The flush of events
  buffered before activation shares one such bound, whatever its length,
  so a client that drains one event just before each deadline cannot hold
  that lock for the whole backlog either.
- **`rite sessions attach --replace` can only replace the caller's own
  attachment.** Naming another agent's live attachment inherited that
  agent's claim id, and the successor's occupancy write re-tagged the
  victim's claim, leaving the victim attached without occupancy. It is now
  refused and the victim is untouched.
- **A `rite channel` reply is bounded.** A hook that waits for its spawn to
  exit can hold `rite send` for as long as that spawn lives; a reply held
  the server's lifecycle for that long, and with it shutdown and occupancy.
  At 30 seconds the reply now reads the destination channel itself for
  the message id it minted for this attempt (a hidden `rite send --id`
  carries it): a reply that is on the bus is reported with its id while
  `send` finishes its hooks on its own, and a `send` still stalled before
  the append is ended so it can never write as this agent after the
  identity has moved on (no hook has run yet at that point, so nothing
  legitimate is lost). Renewal stops as soon as shutdown begins. An id
  given to `send --id` is used once: it is refused if any channel already
  has it, checked under a store-wide fence held across the sweep and the
  destination's append, since a follower
  emits each id exactly once and a reused id would make a new message
  invisible to every reader that saw the first.
- **Sync guards read git listings NUL-delimited.** Git C-quotes a pathname
  with unusual bytes in text output, so a tracked `local/naïve.jsonl`
  appeared as `"local/na\303\257ve.jsonl"` and slipped past the host-local
  gate. `ls-files` and `ls-tree` are read with `-z` now, and the exact
  path is what gets untracked or quarantined.
- **`rite channel` treats an overflow during activation as terminal.** The
  overflow flag was read before the buffer lock that flips delivery on,
  so an event dropped between the two was lost while the server stayed up
  and kept occupancy. The flag is now read under that lock.
- **`rite sync init --remote` goes through the host-local gate.** The
  initial push published whatever `git add '*.jsonl'` staged, including a
  pre-existing `LOCAL/` or `Local/` tree that the case-sensitive ignore
  rule for `local/` does not cover. Init now untracks every case variant
  before its first commit, ignores them, and publishes through the same
  tree and outgoing-history checks as `rite sync push`.

- **A trigger queued behind a spawn lease is no longer stranded when the
  channel goes quiet.** The lease batches triggers that arrive while a spawn is
  live and hands them to the next spawn, but nothing scheduled that next spawn:
  it happened only when a later message fired the same hook. On `#console` a
  review approval sat undelivered for two days behind a lease that had lapsed
  twenty minutes after it was queued. Every command that evaluates hooks now
  re-checks pending queues in **every** channel, so a `rite send` in `#maw`
  delivers a trigger stranded in `#console`. No daemon and no timer: the drain
  rides traffic that already exists. A swept spawn is indistinguishable from a
  message-driven one — `RITE_CHANNEL` is the channel the trigger came from
  rather than whichever channel was busy, and the batch stays chronological
  with the newest trigger as its anchor.
- A leased hook no longer queues messages it was never addressed by. The lease
  is taken before the condition is evaluated, which it has to be, so a mention
  hook queued *every* message in its channel for as long as a spawn was live —
  handing the next spawn a batch that was mostly not its work. Channel hooks
  are unaffected: any message in the channel is what addresses them.
- `rite hooks remove` retires whatever is queued for that hook. Every delivery
  path matches on the hook id, so a queue outliving its hook could never be
  delivered by anything.

### Added

- `rite hooks drain` forces the sweep, and `--dry-run` reports what is stranded
  without taking a lease or spawning anything. The sweep needs traffic to ride;
  this is the escape hatch for a machine where nothing is talking to rite, and
  the way to explain a responder that appears not to have woken up.
- `rite hooks drain --discard` retires a stranded queue instead of delivering
  it, for a backlog no longer worth acting on: a responder that was down while
  its channel stayed busy returns to as many as 500 queued triggers and works
  through them 50 per spawn. Previously the only ways out were `hooks remove`,
  which retires the queue but takes the hook ID and so breaks the spawn lease,
  or hand-editing `hook_queue.jsonl`. Requires `--hook-id` or `--all`, since a
  discarded queue does not come back — though the messages do, being durable in
  their channel all along. Named `--discard` rather than a `hooks clear` verb,
  which reads equally as "delete every hook".

## [0.34.0] - 2026-08-12

Hooks you can change without destroying, and a doctor that notices when one
cannot possibly run.

### Changed

- **`rite history` hides system messages by default.** Hook firings, agent
  registrations, and claim expiries are withheld unless you pass
  `--show-system`. On a busy channel these are a fifth to nearly half of every
  read: measured over the last 500 messages, `#console` was 44% hook-fired
  system lines, `#wraith` 33%, `#maw` 21%, `#rite` 18%. Nothing is hidden
  silently — text output ends with `N system messages hidden (--show-system)`,
  and JSON carries `hidden_system` plus an `advice` entry. `-n` counts readable
  messages, and `--from system` and `--thread` include them without the flag.
  Claim records are deliberately not treated as system messages: they are the
  entire content of `#claims`.
- **`rite ui` hides system messages by default**, matching `history`. `ctrl+h`
  brings them back. That toggle no longer hides claim records, so `#claims`
  does not open on an empty screen.
- `rite hooks add --name <key>` now **updates** an existing hook with that name
  on that channel instead of creating a second one. Nothing passes `--name`
  yet, so no existing hook changes behaviour.

### Added

- `rite hooks set <id>` changes a hook in place, keeping its ID. Every field
  you do not name keeps its value, including fields this build does not
  understand. Previously any change meant `hooks remove` followed by
  `hooks add`, which is not an equivalent operation: the hook ID is the
  spawn-lease key (`spawn://<id>/<channel>`), so a new ID leaves a running
  spawn holding a lease nobody checks and lets the replacement spawn a second
  agent beside it. It also cleared `last_fired`, handing a cooldown hook an
  immediate free firing, and dropped any field the caller did not re-type.
- `rite hooks add --name` and `--owner`, giving a hook a stable identity an
  external tool can converge on, plus `rite hooks list --owner <tool>`.
  A converge preserves anything it does not name — including the lease — so a
  manager that has never heard of `--lease` can no longer strip one. Turning a
  lease off stays deliberate: `rite hooks set <id> --no-lease`.
- `rite doctor` reports hooks that cannot run: a `cwd` that no longer exists,
  or a command that is not on PATH. Warning, not failure, since a hook for a
  project checked out on another machine is legitimate. Eight of forty-two
  live hooks were in this state while doctor reported a healthy environment;
  one had fired against a deleted directory 228 times. A firing that fails to
  spawn records `executed: false`, exactly like a cooldown skip, so nothing
  else distinguishes a dead hook from a quiet one.
- `rite doctor` reports a data directory whose git store is broken. Sync
  commits into that repository on every write, so a corrupt store means every
  commit fails silently while the JSONL — the actual source of truth — stays
  correct. That went unnoticed for about 2.5 days after an unclean shutdown,
  with doctor reporting healthy throughout.

## [0.33.0] - 2026-08-11

Threading, finished. 0.32.0 could record that a message answers another one;
this release lets you block on that answer and read it as an answer.

### Added

- `rite wait --reply-to <id>` blocks until someone answers a specific message,
  so a request no longer has to be posted and guessed about. Exit 0 means
  answered, 1 means nobody replied inside the timeout, 2 means the id is not a
  ULID or this store never saw it. `--reply-to` narrows rather than widens: it
  names one question, and `--from`, `-c`, and `-L` only remove candidate
  answers from it. Your own reply does not acknowledge you. A reply that landed
  before the wait started is still reported, so there is no race between `rite
  send` and `rite wait`. Use `--allow-missing-parent` when the parent is still
  syncing in from another machine.
- `rite ui` renders a reply as a reply. Replies indent under a connector,
  carry a `↩ reply` badge, and show a one-line preview of the parent, so an
  answer to a message far up the transcript reads as an answer rather than a
  non-sequitur. Nesting is capped at four visual levels; deeper replies stay
  legible and report their true depth. A parent that is missing, tombstoned, a
  self-reference, or part of a cycle is badged as such instead of being drawn
  as an ordinary reply.

### Fixed

- `scripts/screenshot-tui.sh` works under niri, and picks its compositor from
  the IPC handle rather than from which binaries are installed — `hyprctl` is
  frequently present on machines not running Hyprland, and it exits 0 even when
  it cannot reach a compositor. With no supported compositor the script now
  fails immediately and points at `vessel`. Output is converted with
  ImageMagick to `images/tui.webp`, which is the file the README actually
  references; the script previously wrote a `.png` nothing used.

### Documentation

- `.agents/tui-screenshot.md` separates the two jobs it used to conflate:
  `vessel` verifies a TUI change and needs no compositor, so it works over SSH
  and in sandboxes; `screenshot-tui.sh` exists only to regenerate the README
  image. Includes the vessel command table, and the two failure modes that read
  exactly like a change that did not land — a stale `target/release/rite`, and
  a missing `RITE_DATA_DIR` pointing the TUI at the live hook fleet.

## [0.32.0] - 2026-08-09

### Added

- `rite mentions follow` — a single-process JSONL stream of every message that
  mentions you, across all channels, plus your DMs. Replaces the one-watcher-
  per-channel approach: one inotify watch, incremental reads with per-channel
  offsets, and constant memory as channels accumulate. Your own DMs stream by
  default; pass `--no-dms` for a mentions-only stream. A mention never routes a
  message out of a DM you are not part of.
- Message threading. `Message` carries an optional `reply_to`; `rite send
  --reply-to <id>` anchors a reply and `rite history --thread <id>` retrieves a
  thread. Missing, unsynced, and tombstoned parents degrade to a labelled
  fragment instead of a silent reparent. Self-references and cycles terminate.
- `rite claims list` and `rite claims check` report a `stale` flag when the
  claim holder's presence has lapsed, so a claim held by a dead agent is
  visible as such. Staleness is a report: nothing auto-releases another agent's
  claim. Presence is derived from activity, with a TTL of three heartbeat
  intervals so one missed beat does not flap an agent offline.
- Hook spawn leases (`rite hooks add --lease`). One live spawn per hook and
  channel, with triggers arriving during a turn batched and deduplicated for
  the next spawn instead of dropped or spawned per message. Opt-in; existing
  cooldown hooks are unchanged. A lease whose holder has provably gone away
  does not block forever.
- `rite send` gained `--format`. JSON and text output now report the new
  message id.

### Fixed

- JSONL readers no longer abort a whole file over one unreadable record. A
  record whose type this build does not recognize is read and preserved; a
  record whose type is known but whose body does not fit is reported as
  damaged. `rite doctor` reports both counts separately, so a future format and
  real corruption are never confused.
- Hook records preserve fields this build does not understand across a rewrite,
  so an older rite firing a hook can no longer silently erase newer
  configuration such as a spawn lease.
- `AGENTS.md` documented a `rite wait --mention` flag that does not exist. The
  flag is `--mentions`.

### Changed

- **`rite send` text output changed.** It previously printed
  `Sent: Message sent to #channel`; it now leads with `id: <ulid>`. Scripts
  parsing the old string need updating. Interactive (TTY) output keeps the
  confirmation line and adds the id.

## [0.31.3] - 2026-06-16

### Fixed

- `history -f` (follow mode) no longer drops messages. The follow cursor is now
  seeded from the initial bounded read's `next_offset` instead of the file's
  current EOF, and any startup backlog is drained before the event loop. With
  `--after-offset` plus a count limit, messages between the bounded read and EOF
  were previously skipped.
- `history --after-id <id> -n <count>` now reports a correct `next_offset`.
  Previously the result was truncated to `count` but `next_offset` pointed at
  EOF, so paginating with `--after-offset` skipped every message between the
  count-th returned message and EOF. `--after-id` now resolves to a byte offset
  and shares the lossless offset-based read path, and the pagination advice hint
  works for both `--after-offset` and `--after-id`.

## [0.31.2] - 2026-05-01

### Added

- `wait --from` conversation filter.

### Fixed

- Fresh-eyes bug sweep.
