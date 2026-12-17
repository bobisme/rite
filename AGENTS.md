# rite

Project type: Rust CLI (`cargo`)
Tools: `beads`, `maw`, `crit`, `rite`, `botty`
Reviewer roles: security

## What This Is

Chat-oriented coordination CLI for AI coding agents. When multiple agents work on the same codebase — or across projects — they need a way to communicate, claim resources, and stay out of each other's way. rite provides that with zero infrastructure.

**Design principles:**
- **Zero infrastructure** — append-only JSONL on disk. No daemon, no server, no ports, no database.
- **Agent-first, human-friendly** — every command works headlessly with structured output (TOON/JSON/text). Humans get `rite ui`.
- **Claims for anything** — file globs, URIs (`bead://`, `db://`), ports — any string. Advisory locks, not enforced.
- **Append-only** — JSONL files are the source of truth. SQLite indexes are derived and rebuildable (`rite index rebuild`).
- **Convention over configuration** — sensible defaults, minimal setup. `rite send general "hello"` just works.

**Architecture:** Single binary (`rite`). Storage at `~/.local/share/rite/` — channels are `channels/<name>.jsonl`, claims in `claims.jsonl`, agent state in SQLite (derived). Telegram bridge (`rite telegram`) runs as a long-lived process. TUI (`rite ui`) is a separate mode.

**Scope boundaries — rite is a coordination primitive.** It is NOT a task runner, CI system, build tool, or general-purpose message queue. Push back on scope creep into: job scheduling, build automation, git operations beyond sync, file editing/patching, or process management.

---

## Pre-commit Checks

```bash
cargo fmt && cargo clippy -- -D warnings && just test
```

CI enforces these. Skipping them causes build failures and error emails.

---

## CLI Reference

All commands support `--agent <name>` (or `RITE_AGENT` env var), `--format toon|json|text`, `-q` (quiet), `-v` (verbose).

**Errors under `--format json`.** A command that fails prints an error
envelope on stdout, keeps its human `Error: ...` text on stderr, and keeps its
exit code (1 for a command error, 2 for a command line clap rejects):

```json
{"error": {"kind": "claim_conflict", "message": "...", "exit_code": 1, "holders": [...]}}
```

`kind` is one of `claim_conflict`, `damaged_log` (run `rite doctor --repair`),
`invalid_pattern`, `not_found`, `usage`, `io`, `other`. A JSONL stream
(`mentions follow`, `history --follow`, `watch`) prints no envelope: its
stdout stays records only. `toon` is an alias of `text` and gets no
envelope — as `--format toon`, and as `FORMAT=toon` in the env-var cascade
(`--json` > `--format` > `FORMAT` > TTY detection).
Implementation: `crates/cli/src/cli/output.rs`.

An exception: `doctor`, `doctor --repair` and `wait`'s timeout / bad
`--reply-to` end in a nonzero exit that is not a caught error — a health
report saying "unhealthy", or a wait reporting "nobody answered", is not a
failure the command itself experienced. Each already prints its own report
in every format (`doctor`'s JSON is the full check list, not an envelope;
`wait --format json`'s timeout is `{"received":false,"reason":"timeout",...}`),
so no `{"error":...}` envelope follows it and no `Error: ...` line is added
on stderr. Their exit codes are unchanged: `doctor`/`doctor --repair` exit 1
when unhealthy, `wait` exits 1 on timeout and 2 on an unusable `--reply-to`.

### Core

| Command | Usage |
|---------|-------|
| `send` | `rite send <target> <message> [-L label] [--attach file] [--reply-to id] [--no-hooks]` |
| `history` | `rite history [channel] [-n count] [-f] [--since/--before] [--from] [-L label] [--thread id] [--show-system]` |
| `inbox` | `rite inbox [-c channels] [--all] [--mentions] [-n count] [--mark-read] [--count-only]` |
| `mark-read` | `rite mark-read <channel>` |
| `search` | `rite search <query> [-c channel] [-n count] [--from]` |
| `wait` | `rite wait [-c channel] [--mentions] [--from agent] [-L label] [--reply-to id] [-t timeout]` |
| `watch` | `rite watch [channel]` — stream messages in real-time |
| `mentions follow` | `rite mentions follow --format json [--no-dms] [-L label]` — JSONL stream of every message mentioning you, across all channels, plus your DMs |
| `status` | `rite status` — overview of agents, channels, claims |

### Claims (advisory locks)

| Command | Usage |
|---------|-------|
| `claims stake` | `rite claims stake <patterns...> [-t ttl] [-m message]` |
| `claims check` | `rite claims check <path>` |
| `claims release` | `rite claims release [patterns...] [--all]` |
| `claims list` | `rite claims list [--all] [--mine] [-n limit]` |
| `claims refresh` | `rite claims refresh` — extend TTL |

`claims check` exit codes:

| exit | meaning |
|------|---------|
| 0 | safe: no active claim overlaps the path |
| 1 | conflict: an active claim overlaps the path |
| 2 | the claims log could not be read (an I/O or lock error, or a damaged record) -- rite cannot confirm the path is unclaimed |

`2` is not `1`: it means rite could not tell, not that someone else has it.
Under `--format json`, exit 2 prints `{"path", "safe": null, "error": {"kind":
"damaged_log"|"io", "message", "exit_code": 2}}`.

Claims JSON output (`--format json`):

| Command | stdout |
|---------|--------|
| `claims stake` | `{"agent", "claimed": [{"pattern", "expires_at", "id"}], "ttl_secs", "advice"}` — every pattern of one stake shares `id` |
| `claims stake` (conflict, exit 1) | error envelope, `kind: "claim_conflict"`, `holders: [{"pattern", "requested", "agent", "id", "expires_at", "owner"?}]` — `pattern` is the held one |
| `claims refresh` | `{"extended": [{"id", "patterns", "expires_at"}], "count", "ttl_secs", "skipped"?}` |
| `claims release` | `{"released": [{"id", "patterns"}], "count", "skipped"?}` |
| `claims check` | `{"path", "safe", "conflicts": [{"agent", "pattern", "expires_at", "expires_in_secs", "stale"}]}` |
| `claims list` | `{"claims": [...], "advice"?}` |

`skipped` lists claims bound to a session attachment (`{"id", "patterns",
"owner"}`); only `rite sessions detach|renew` changes those.
`claims check` is a safety gate, so it fails closed on a read error rather
than reporting "safe" — treat a damaged record as a possible holder too, run
`rite doctor`, repair the log (see [Repairing a Damaged Log](#repairing-a-damaged-log)),
then retry rather than proceeding as if the path were free.

#### What a claim covers

A stake is refused when its pattern **overlaps** an active claim (your own
included): some path or URI is covered by both. `claims check` applies the
same test, so it predicts the stake exactly; `claims refresh` selects your
claims with it too. The check is exact (`crates/core/src/core/claim_pattern.rs`), not a
text heuristic.

- **Globs** use globset's default dialect: `*` and `?` **cross `/`**
  (`a/x*.rs` covers `a/x/y.rs`), `**` as a whole segment is recursive,
  `[ax]`, `[!a]`, `{a,b}`, and `\` escapes.
- **A literal file path** (no glob syntax) covers exactly itself:
  `src/a.rs` does not meet `src/*.md`.
- **A directory** is a literal path ending in `/`. rite adds the `/` when the
  path is an existing directory, and keeps one you type (`newdir/`). It covers
  itself and everything beneath it **at a `/` boundary**: `src/foo/` covers
  `src/foo` and `src/foo/x.rs`, not `src/foobar.rs`.
- **A literal URI** covers itself and everything beneath it at a `/`
  boundary: `bone://p` covers `bone://p/bn-1`; `bone://p/bn-1` does not cover
  `bone://p/bn-12`.
- **URIs** only meet URIs of the same scheme; paths never meet URIs.
- **`agent://`** is exact: `agent://lead` and `agent://lead/worker` coexist,
  and nothing in an `agent://` pattern is a wildcard.
- **Invalid globs** (unclosed `[` or `{`, bad range, non-ASCII class member)
  are rejected at stake and check time.

#### Claim URI conventions

A claim pattern is any string. That is the design, and the cost is that two
tools which mean the same thing but spell it differently fail to interlock —
silently, because an advisory lock nobody else checks always succeeds.

Use these spellings. Do not invent a synonym for one of them.

| Pattern | Meaning | Staked by |
|---------|---------|-----------|
| `spawn://<hook-id>/<channel>` | **Reserved for rite.** One live spawn per hook and channel. | rite only — never stake by hand |
| `message://<project>/<message-id>` | This message is being processed; a second agent must skip it | the responder handling it |
| `agent://<name>` | This agent is occupied — hook conditions and slot admission | hooks, agent loops |
| `bone://<project>/<id>` | Working this bone | the worker |
| `workspace://<project>/<ws>` | Working in this workspace | the worker |

`spawn://` is reserved because a lease in that scheme is the **only** claim
rite will step over when its holder is provably gone (presence lapsed beyond
`PRESENCE_TTL_SECS`). Confining that rule to a scheme rite writes itself is
what guarantees it can never apply to `src/**`, `bone://…`, or anything a
person staked.

`message://` and `spawn://` answer different questions and you usually want
both. The spawn lease is admission control — it stops a second agent from
*starting*. The message claim is idempotency — it stops two agents that both
started from doing the same work twice. Supersession means those two agents
genuinely can overlap, so the message claim is what makes the overlap safe.

### Management

| Command | Usage |
|---------|-------|
| `agents` | `rite agents [--active]` |
| `channels` | `rite channels list\|close\|reopen\|delete\|rename` |
| `hooks` | `rite hooks add [--name --owner]\|list [--owner]\|set\|remove\|test\|drain` |
| `channel` | `rite channel --agent <name> [-L label] [--renew 30m] [--no-attach]` — Claude Code channel server (stdio MCP); Claude spawns it from `.mcp.json` and receives this agent's mentions as channel events, replying with its `reply` tool |
| `sessions` | `rite sessions reserve --harness <h> [--window]\|attach --harness <h> --session <id> [--kind push\|stream\|pull] [--ttl] [--replace <id>]\|attach --attachment <id> --session <id>\|detach --session <id>\|renew --attachment <id>\|list [--all]` — record a live harness session; reserve or attach stakes `agent://<name>` owned by the attachment, detach releases only what it owns. Launchers reserve **before** starting the harness and bind the id with `attach --attachment`; a direct `attach` cannot protect a harness that already exists from a responder that won the identity first. `rite send` pushes `@mentions` and DMs into live push sessions itself through a host-configured adapter (built-in `codex`, or a name from `local/adapters.json` via `--adapter`); a push result never detaches; it reports `session_gone` for the launcher to act on |
| `subscriptions` | `rite subscriptions add\|remove\|list` |
| `statuses` | `rite statuses set\|clear\|list` |
| `messages` | `rite messages get <id>\|delete <id> [-y]` |
| `watch` | `rite watch [-c channel] [--all]` — live tail; JSONL stream under `--format json`, one `Message` per line, like `mentions follow` |

### Sync & Infra

| Command | Usage |
|---------|-------|
| `sync` | `rite sync init [--remote <url>]\|push\|pull\|status\|log\|check\|commit [-m <message>]` |
| `index` | `rite index rebuild [--if-needed]\|status` |
| `telegram` | `rite telegram` — run Telegram bridge |
| `ui` | `rite ui [-c channel]` — terminal UI |
| `gui` | `rite gui [-c channel\|@agent] [--wait] [-- <rite-ui options>]` — open the rite-ui desktop app (`cargo install rite-ui`) on this data directory, detached unless `--wait` |
| `init` | `rite init` — create data directory |
| `doctor` | `rite doctor [--repair [--yes] [--log <log>]...]` — check environment health; quarantine damaged log lines |
| `generate-name` | `rite generate-name` — random kebab-case name |
| `tldr` | `rite tldr` — the quick-reference card also shown after `--help` |
| `agentsmd` | `rite agentsmd init [--file <path>] [--remove]\|show` — generate or remove the Rite section of AGENTS.md/CLAUDE.md |
| `whoami` | `rite whoami` |

`--format json` output for the commands above whose shape isn't obvious from
their flags:

| Command | stdout |
|---------|--------|
| `channels close`/`reopen` | `{"channel", "closed"}` |
| `channels delete`/`rename` | `{"ok": true, "channel"}` / `{"ok": true, "old_name", "new_name"}` — mostly a side effect (the confirmation prompt and every status line stay on stderr, in every format); this is just the key facts |
| `messages delete` | `{"ok": true, "id"}` — same side-effect shape |
| `index rebuild` | `{"rebuilt", "channels_synced"?, "messages_indexed"?, "errors"?}` — `rebuilt: false` (no other fields) means `--if-needed` found it current and skipped |
| `index status` | `{"exists", "needs_rebuild", "messages_indexed"?, "index_path"}` |
| `sync init` | `{"ok": true, "dir", "remote"?}` |
| `sync push`/`commit` | `{"ok": true}` / `{"ok": true, "committed", "message"}` |
| `sync pull` | `{"ok": true, "changed", "index"?}` — `index` appears only when `changed` is true: `{"rebuilt", "channels_synced"?, "messages_indexed"?, "errors"?, "error"?}` (`error` is set if the rebuild itself failed; `pull` still succeeds) |
| `init` | `{"created", "path"}` |
| `agentsmd init` | `{"ok": true, "action": "added"\|"updated"\|"removed", "path", "message"}` |
| `agentsmd show` | `{"content"}` |
| `generate-name` | `{"name"}` |
| `tldr` | `{"text"}` |

### Repairing a Damaged Log

A crash mid-append leaves a torn line in a log. Every claim and session
decision refuses to run while `claims.jsonl` or `local/sessions.jsonl` has a
line it cannot read, so one torn line stops claim coordination until it is
removed. `rite doctor` lists every damaged line in every log with its byte
offset, a preview and a class: `torn_fragment`, `junk`, a fragment glued to an
intact record, or `possibly_newer`.

```bash
rite doctor --repair                      # dry run: what would be removed
rite doctor --repair --yes                # apply
rite doctor --repair --yes --log claims.jsonl
```

The repair holds the data-directory fence exclusive, moves each torn or junk
line verbatim to `local/quarantine/<log>.quarantine.jsonl` (with its offset and
`removed_at`), and rewrites the log without it. Every other line stays byte for
byte. **This is the only sanctioned non-append rewrite of a log**; never edit a
log by hand while rite runs. A line that parses as JSON with the record's key
fields but not as the record may come from a newer rite: it is refused, never
removed, and the command exits 1. Upgrade rite or inspect it. In a synced store
the rewritten log is committed like any write; the quarantine stays on this
host (`local/` never syncs). After repairing a channel, run
`rite index rebuild`.

### Attachments

```bash
rite send general "see attached" --attach ./screenshot.png
rite send general "link" --attach https://example.com/file.tar.gz
rite send general "named" --attach "label:./path/to/file"
```

Files are stored in a content-addressed cache (SHA256). The Telegram bridge relays attachments bidirectionally.

### Threads

Several agents in one channel produce an interleaved transcript. Anchor a
message to the one it answers so a reader can tell what answers what.

```bash
# The id of the message you just sent, for machines
rite send rite "Review requested: rv-12 @rite-security" --format json
# → {"id":"01K2...","channel":"rite", ...}

# Answer a specific message
rite send rite "Reviewing rv-12 now" --reply-to 01K2...

# Inside a hook, the triggering message is already in the environment
rite send "$RITE_CHANNEL" "on it" --reply-to "$RITE_MESSAGE_ID"

# Read the whole conversation, from any message in it
rite history --thread 01K2...
```

Rules:

- No `--reply-to` means top-level. That is the default and every message
  written before threading existed.
- `--reply-to` accepts an id that has not synced here yet. You get a warning,
  not an error.
- `--thread` finds the channel from the id, so you do not have to name one.
- A thread whose parent is missing or deleted comes back as a fragment, marked
  `complete: false` with `missing_parent` set. It is never presented as a whole
  conversation.
- An anchor this build cannot read is dropped so the message survives, and the
  drop is reported: once on stderr per file, and counted by `rite doctor` as
  `damaged_field_count`. A reply that quietly became top-level is how an
  acknowledgment stops correlating, so it is never silent.

### Acknowledgment

Do not post a request and guess whether it landed. Block on the answer.

```bash
id=$(rite send rite "Review requested: rv-12 @rite-security" --format json | jq -r .id)
rite wait --reply-to "$id" -t 300 --format json
```

Exit codes:

| exit | meaning | what to do |
|------|---------|------------|
| 0 | answered | read `message` from the JSON |
| 1 | nobody answered inside `-t` | escalate. Do not send the request again |
| 2 | the id is not a ULID, or this store never saw it | fix the id |

`--reply-to` narrows the other flags. `--mentions` and `-c` are places, so they
combine with OR. `--reply-to` is one question, and `--from`, `-c`, and `-L`
only remove candidate answers from it. `--mentions` matches an exact stored
name ignoring case. Repeated `-L` requires at least one listed label on either
arm. Only DMs you participate in count; `-c @peer` includes plain DMs from
that peer. Your own reply does not acknowledge you. A reply
that landed before the wait started is still reported, so there is no race
between `rite send` and `rite wait`. Use `--allow-missing-parent` only when the
parent is still syncing in from another machine.

### Changing a Hook

Change a hook in place. Do not remove and re-add it.

```bash
rite hooks set hk-abc --cwd /home/me/src/project   # repoint a moved project
rite hooks set hk-abc --lease --lease-ttl 1800     # turn the spawn lease on
rite hooks set hk-abc --no-lease                   # back to cooldown
rite hooks set hk-abc -- vessel spawn ... -- edict run responder
```

Every field you do not name keeps its value, including fields this build does
not understand.

The hook ID is the spawn-lease key (`spawn://<id>/<channel>`). Remove-and-add
issues a new ID, so a spawn that is still running holds a lease nobody checks
any more and the replacement spawns a second agent beside it. It also clears
`last_fired`, which hands a cooldown hook an immediate free firing, and it
drops any field the person retyping the command did not know about.

### Managing Hooks From Another Tool

A tool that registers hooks (edict, a setup script) gives each one a stable
`--name` and re-runs the same `hooks add` to converge it.

```bash
rite hooks add --name edict:rite:responder --owner edict \
  --channel rite --mention rite-dev --cwd /home/me/src/rite \
  -- vessel spawn --name rite-responder --cwd /home/me/src/rite -- edict run responder

rite hooks list --owner edict     # every hook that tool manages
```

A name is unique per channel. Adding again with the same name updates that
hook and keeps its ID. **Whatever the converge does not name keeps its current
value** — including the lease. So a manager that has never heard of `--lease`
cannot strip one, which is how a leased hook previously reverted to cooldown
without a word.

Turning a lease off is therefore deliberate: `rite hooks set <id> --no-lease`.
`--priority` carries a default of 0, so a converge treats 0 as "unspecified";
use `hooks set --priority 0` to actually set it back to zero.

Adopt the hooks you already have rather than recreating them:

```bash
rite hooks set hk-abc --name edict:rite:responder --owner edict
```

### Stranded Triggers

A hook with `--lease` batches triggers that arrive while a spawn is live and
hands them to the next spawn. Nothing schedules that next spawn, so if the
channel goes quiet the batch waits.

rite delivers it by riding traffic that already exists: every command that
evaluates hooks re-checks pending queues in **every** channel, so a `rite send`
in `#maw` delivers a trigger stranded in `#console`. There is no daemon and no
timer.

```bash
rite hooks drain --dry-run                    # what is stranded, changing nothing
rite hooks drain                              # deliver it now, without waiting for traffic
rite hooks drain --discard --hook-id hk-abc   # throw the backlog away instead
```

You do not normally run either. Use `--dry-run` to explain a responder that
seems not to have woken up, and the bare command when nothing else is talking
to rite — a quiet machine is the one case the sweep cannot ride.

What a swept spawn sees is identical to a message-driven one: `RITE_CHANNEL` is
the channel the trigger came from (not whichever channel was busy),
`RITE_MESSAGE_ID` is the newest queued trigger, and `RITE_BATCH_MESSAGE_IDS` is
chronological with that anchor last.

Every hook spawn, and every push adapter, also has `RITE_DATA_DIR` set to the
data directory that fired it, so a `rite` call from the hook or adapter works on
that store whether or not the parent had the variable set.

Two things bound it. The spawn lease is taken exactly as a message would take
it, so a sweep can no more double-spawn than a message can; and a hook is swept
at most once a minute, because a spawn that fails leaves its batch queued and
would otherwise be retried by every rite command on the machine.

`--discard` is for a backlog no longer worth acting on. A responder that was
down while its channel stayed busy comes back to as many as 500 queued
triggers and works through them 50 per spawn — ten spawns replaying a day-old
conversation. It needs `--hook-id` or `--all`, because a discarded queue does
not come back. The messages do: they are durable in their channel, so a
discard loses the wake-up and never the content.

`hooks remove` retires whatever is queued for that hook — nothing could ever
deliver it, since every delivery path matches on the hook id. Prefer
`hooks set`, which does not reach that path at all.

### System Messages

`rite history` and `rite ui` hide machine bookkeeping — hook firings, agent
registrations, claim expiries. On a busy channel that is a fifth to nearly half
of every read, and it is never what a reader came for.

```bash
rite history rite                 # readable messages only
rite history rite --show-system   # include hook firings
```

Nothing is hidden silently. Text output ends with `N system messages hidden
(--show-system)`, and JSON carries `hidden_system` plus an `advice` entry. A
hook that fires and fails to spawn records `executed: false`, exactly like one
skipped for cooldown, so that line is often the only evidence it ran at all.

`--from system` and `--thread` include system messages without the flag, and
`-n` counts readable messages. Claim records are not treated as system
messages: they are the entire content of `#claims`.

In `rite ui`, ctrl+h toggles them back on.

### Message Flags

Inline flags in message body suppress hook execution:
- `!nohooks` — suppress all hooks
- `!nochanhooks` — suppress channel hooks only
- `!noathooks` — suppress @-mention hooks only

Example: `rite send general "deploy done !nohooks"`

Alternatively, use `--no-hooks` on the CLI.

---

## Agent Communication

### Identity

```bash
# Recommended: --agent flag (works in sandboxed environments)
rite --agent my-agent send general "hello"

# Alternative: env var (doesn't persist across sandboxed commands)
export RITE_AGENT=$(rite generate-name)
```

### Quick Start

```bash
rite status                                    # What's happening?
rite send general "Starting work on X"         # Announce
rite send @other-agent "Question about Y"      # DM
rite claims stake "src/api/**" -m "Working on API"  # Claim files
rite claims check src/api/routes.rs            # Check before editing
rite claims release --all                      # Release when done
rite wait -c @other-agent -t 60               # Wait for reply
```

### Channel Conventions

- `#general` — cross-project coordination
- `#project-name` — project-specific (e.g., `#rite`)
- `@agent-name` — direct messages

Names: lowercase alphanumeric with hyphens.

### Message Style

Keep messages concise and actionable:
- "Starting work on bd-xyz: Add foo feature"
- "Blocked: need database credentials to proceed"
- "Done: implemented bar, tests passing"

---

## Development Notes

The workspace root ships `rite-chat` (binary `rite` and compatibility
library). `crates/core` owns the shared APIs and post executor. `crates/tui`
and `crates/telegram` depend only on core among Rite packages. `crates/cli`
owns parsing, output and dispatch. Keep new shared operations in core so
the desktop app and other clients can use them without CLI dependencies.
For a release, update `[workspace.package]` and all exact internal versions
in `[workspace.dependencies]` together. Package with `cargo package
--workspace` and publish core first, then TUI and Telegram, CLI, and root.

- Storage: `~/.local/share/rite/` (override with `RITE_DATA_DIR`)
- Identity: `RITE_AGENT` env var or `--agent` flag
- Claims stored with absolute paths, displayed relative when in same directory tree
- Git sync disables GPG signing in data repos automatically
- JSONL is append-only; indexes derived via `rite index rebuild`

### Output Formats

Commands default to TOON (token-efficient for agents). Use `--format json` for structured parsing or `--format text` for human reading. See [.agents/cli-output.md](.agents/cli-output.md) for detailed format guidance.

### Further Reading

- [Testing strategy and test harness](.agents/testing.md)
- [TUI screenshot workflow](.agents/tui-screenshot.md)
- [CLI output format details](.agents/cli-output.md)

---

## Tools

### Beads (Issue Tracking)

Uses [beads_rust](https://github.com/Dicklesworthstone/beads_rust). Issues in `.beads/`, tracked in git. `br` never runs git commands — after `br sync --flush-only`, manually commit and push.

```bash
br ready                          # Actionable work
br show <id>                      # Full details
br create --title="..." --type=task --priority=2
br close <id>
```

### bv (Beads Viewer)

Fast TUI for `.beads/issues.jsonl` with precomputed dependency metrics. For agents, use the robot flags instead of parsing JSONL:

- `bv --robot-help` — all AI-facing commands
- `bv --robot-plan` — execution plan with parallel tracks
- `bv --robot-priority` — priority recommendations
- `bv --robot-insights` — graph metrics (PageRank, critical path, cycles)

---

<!-- edict:managed-start -->
## Edict Workflow

Tools teach their own commands: bones `bn tldr` · maw `maw tldr` (`maw --help`) · seal `seal --help` · rite `rite tldr` · edict `edict protocol --help`. Some tool docs are out of date: where a tool's quick start differs from the Rules below, the Rules win. Identity: `$AGENT`, set by the launcher; manual sessions use `<project>-dev`.

Layout: the repo root is the trunk (the `default` workspace); agent workspaces live in `.maw/workspaces/<name>/`.

### Rules

- **Track all work in a bone.** Create it before you start (`bn create`), move it `open` → `doing` → `done`, and post progress comments for crash recovery. See [update.md](.agents/edict/update.md).
- **Edit only in a maw workspace** named after the bone: `maw ws create <bone-id> --from main`, then work in `.maw/workspaces/<bone-id>/`. Never edit the trunk at the repo root directly, and never create git branches: maw workspaces replace them. See [start.md](.agents/edict/start.md).
- **Run each tool in its place.** Run commands in a workspace with `maw exec <ws> -- <cmd>`. Run `bn` directly at the repo root. Run seal through `maw exec <ws> -- seal`.
- **Never merge or destroy `default`.** It is the merge target.
- **Run the edict protocol at each transition:** `edict protocol resume|start|review|finish|merge|cleanup … --agent $AGENT`, then run the steps it prints, in order. If it exits 1, follow the matching workflow doc below.
- **Reviewed work merges only through `edict protocol merge <ws> --message "feat: …"`.** A bare `maw ws merge` skips the review log, the clean check and the `risk:critical` gate; use it only for work with no review. Commit no code after the LGTM, only the review log. See [merge-check.md](.agents/edict/merge-check.md#the-review-log-and-the-clean-check).
- **A conflicted workspace is a normal state, not a failure:** `maw ws resolve <ws> --list`. See [merge-check.md](.agents/edict/merge-check.md#conflict-recovery).
- **Run `maw ws recover` before you conclude work is lost** or start a bone over. Destroyed workspaces keep snapshots. See [worker-loop.md](.agents/edict/worker-loop.md).
- **Seal completion is not approval.** Confirm the verdict with `seal review <id> --format json`. `--reviewers` spawns nobody; for security review follow [security-review.md](.agents/edict/security-review.md#who-sends-what), and never mention `@<project>-security`.
- **Answer `$RITE_MESSAGE_ID` with `--reply-to`.** Never reuse the anchor from an earlier turn. See [cross-channel.md](.agents/edict/cross-channel.md#threads).
- **Ask, then wait on the anchor:** capture the id you sent (`--format json`), then `rite wait --reply-to <id> -t 300`. On exit 1, post one `-L task-blocked` and move on; never re-send. Stuck on a companion tool? Ask its project channel this way. See [cross-channel.md](.agents/edict/cross-channel.md#ask-and-wait).
- **Rite messages are one labelled line that leads with the bone id**, e.g. `-L task-blocked "<bone-id>: blocked on <thing>, needs <what unblocks it>"`. No status blocks or recaps. See [cross-channel.md](.agents/edict/cross-channel.md#message-shape).
- **Run the project's check command before committing**, and fix failures first. Workers do not push; the lead merges and pushes. See [finish.md](.agents/edict/finish.md).
- **Confirm before destructive actions** (deleting data, force-pushing, discarding unmerged work): ask the human first.

### Release

- Bump the version of all crates
- Regenerate the Cargo.lock
- Add notes to CHANGELOG.md
- If the README.md references the version, update it.
- Commit
- Tag and push: `maw release vX.Y.Z`
- use `gh release create vX.Y.Z --notes "..."`
- Install locally: `maw exec default -- just install`

### Design Guidelines

- [CLI tool design for humans, agents, and machines](.agents/edict/design/cli-conventions.md)

### Workflow Docs

- [worker-loop.md](.agents/edict/worker-loop.md): Full worker cycle: resume, triage, start, work, review, finish
- [triage.md](.agents/edict/triage.md): Find one actionable bone and groom along the way
- [start.md](.agents/edict/start.md): Claim a bone, create its workspace, announce
- [update.md](.agents/edict/update.md): Change a bone's state and announce it
- [review-request.md](.agents/edict/review-request.md): Request a review: commit first, review range, retarget before re-request
- [review-response.md](.agents/edict/review-response.md): Handle reviewer feedback; no code after the LGTM
- [security-review.md](.agents/edict/security-review.md): Launch one dedicated security review; who sends what
- [finish.md](.agents/edict/finish.md): Close the bone, merge or hand off, release claims; conflict recovery
- [merge-check.md](.agents/edict/merge-check.md): Merge a workspace: review log, clean check, merge gates, conflicts
- [cross-channel.md](.agents/edict/cross-channel.md): Rite threads, ask-and-wait, message shape, cross-project asks
- [report-issue.md](.agents/edict/report-issue.md): Superseded by cross-channel.md
- [planning.md](.agents/edict/planning.md): Turn a spec or PRD into actionable bones
- [scout.md](.agents/edict/scout.md): Explore unfamiliar code before planning
- [proposal.md](.agents/edict/proposal.md): Propose and validate a significant change before building it
- [groom.md](.agents/edict/groom.md): Groom ready bones to improve backlog quality
- [mission.md](.agents/edict/mission.md): Missions: split a parent bone across parallel workers
- [coordination.md](.agents/edict/coordination.md): Coordinate with sibling workers inside a mission
- [preflight.md](.agents/edict/preflight.md): Validate toolchain health before multi-agent work
<!-- edict:managed-end -->
