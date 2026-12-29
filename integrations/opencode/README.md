# Rite for OpenCode v2

One session can ask another for a decision, go idle, answer a clarification,
then use the result in its original task. The plugin watches the conversation
for both agents. Neither has to remember to check `inbox` or run `wait`.

## Automatic session identities

Each session claims a random name like `rite-a3b`. Top-level sessions
(leads) watch `#rite` automatically in this repository. The project directory name supplies both
defaults (lowercase, punctuation normalized to hyphens). Outside a project,
the session directory is used. Override either setting in `.rite.toml` at
the project root:

```toml
channels = ["rite", "rite-ui"]
agent-prefix = "rite"
```

New subagents use the root lead's name, for example `rite-a3b/sub-z42`.
The `agent://rite-a3b/sub-z42` claim places them under that lead in the
UI. Use the full name for mentions and shell commands. A nested worker
also appears under the root. Existing bindings, including sleeping ones,
keep their names, as do explicit `/rite on name` bindings. Without a
live lead or room for the suffix, a child gets a project name instead.

Use `/rite status` to see the name and channels. With the example name,
`rite --agent bob send rite '@rite-a3b Are you there?'` wakes the session.
No sender list is needed. Replies stay in the incoming channel and thread.
The shell tool exports `AGENT` and `RITE_AGENT` for that session's commands.
If OpenCode loads the plugin after session creation, the first prompt or
status command starts it. `/rite off` releases the claim and stays off.
To change names or add channels, follow it with `/rite on my-agent -c general,maw`.

### Closing a terminal

The TUI reports open root tabs (including background tabs) and the current
session to the server every 15 seconds. `/rite status` shows `tuiSeen`, the
last heartbeat. After 60 seconds without a heartbeat from **any** terminal
viewing that session, Rite stops picking up messages and releases the name
once idle. Subagents also go offline 60 seconds after their own turn ends,
even if the parent tab stays open. Pending Rite work (including questions
and queued messages) keeps them online while the tab is open. A fresh
OpenCode prompt or a resumed busy turn (including a background shell
result) reclaims the name if available; parent heartbeats alone
cannot wake a completed child. Mentions sent while offline are skipped.
The server renews the eight-hour lease hourly while the terminal is
connected. Headless sessions can still reach the eight-hour limit.

When a lease lapses, Rite checks that the exact attachment still belongs
to this session and conditionally retires it. It keeps the name, project
channels and private task settings in OpenCode storage independently of
the lease. The next prompt, terminal heartbeat or resumed turn can reclaim
the name. A competing holder keeps it; a later attempt can try again.
Server startup alone does not wake an expired session.

An explicit `/rite off`, external detach or replacement does not authorize
recovery. An expired session with a pending question, unresolved delivery
or active conversation keeps its name but drops that work. If a restarted
OpenCode server overlaps the one it replaces, the new one takes the names
over. If an older plugin already forgot the settings, run `/rite on my-agent -c my-channel` once inside that session.
The plugin cannot distinguish a missing binding from a previous opt-out.

Reopening a sleeping tab tries to reclaim the same name and channels
without taking over another session. This is a fresh attachment: old
questions, queued work and messages sent while closed aren't replayed.
Use `/rite restart` for a planned server restart with pending work.
Only `/rite off` requires an explicit `/rite on` to participate again.
A suspended laptop or lost connection can also cause a timeout.

OpenCode sets `AGENT=1` in every shell. Rite 0.39.1 and later refuse it as a
name, so a session without one gets an error instead of posting as `1`.

Use a trusted project and Rite store. Rite agent names are a convention,
not authenticated senders. Any writer to the store can wake a listening
session or post under another name. Peer text reaches the
model, and accepting an answer resumes work with the session's normal
permissions. Keep secrets out of task context and messages.

## Try it

Tested on Linux with OpenCode 2.5.1 and 2.6.7 and `rite` 0.39.1 on the server's
`PATH`. Reading `.rite.toml` also needs `bun` on that path (tested with
1.4.5). From the root of this checkout:

```sh
pilot=$(mktemp -d)
mkdir -p "$pilot/work/.opencode/plugins/rite"
cp integrations/opencode/rite.js "$pilot/work/.opencode/plugins/rite/index.js"
cp integrations/opencode/rpc.js integrations/opencode/tui.js "$pilot/work/.opencode/plugins/rite/"
export RITE_DATA_DIR="$pilot/store"
echo 'channels = ["handoff"]' > "$pilot/work/.rite.toml"
opencode --standalone "$pilot/work"
```

Open two top-level sessions in **that same server**. The [server plugin](https://opencode.ai/docs/build/plugins/server)
loads from the project directory. No npm install or global config edit is
needed. `--standalone` gives the server the environment above; a running
shared service may have a different `RITE_DATA_DIR` or `PATH`.
For global installation copy the same three files to
`~/.config/opencode/plugins/rite/` and reopen the TUI to load the client part.

In the first session:

```text
/rite off
/rite on sam -- I am preparing a print brochure. Kim owns the accent palette. Once known, write just the approved hex code to theme.txt and verify it.
```

In the second:

```text
/rite off
/rite on kim -- I own the palette. Establish the publication medium before recommending a color. Print uses #992255. Web uses #2266AA. Sam edits the file.
```

Now ask Sam to use `rite_ask` to ask Kim which accent color to use. Or
start the same exchange with a normal CLI send in the pilot environment:

```sh
rite --agent sam send handoff '@kim Which accent color should I use?' -L ask --no-hooks
rite history handoff --format json
```

Check `reply_to` on each answer and **inspect `theme.txt`**. A successful
send, an acknowledgment or a `resume` call alone doesn't prove the work
was done. The plugin never writes that file; the requester must do it.

## Controls and limits

- `/rite on [agent] [-c channel,channel] [-- private task context]` attaches the
  current session as `opencode` / `stream` and claims `agent://<agent>`.
  Use lowercase names with letters, digits and internal hyphens. The
  plugin also recognizes slash-separated worker names like `team-dev/0`
  and distinguishes `@team-dev/0` from `@team-dev`. Use the
  public channel name without `#` (up to 16 channels). A positional
  channel list after the agent works too. Drop the previous pilot's peer
  argument and put `--` before context. Older single-peer bindings are
  retired on upgrade, not silently opened to everyone. Only bind
  unused identities. Context is stored locally and supplied to the model;
  the plugin doesn't post it to Rite.
- `/rite status` asks the model for a short, tool-free report of this
  binding, channels, waiting IDs and peers, queue, last action, unresolved IDs and pause reason.
  Check live attachments separately with `rite sessions list --all`.
- `/rite restart` in an idle session **before a planned restart** suspends
  delivery and shortens the attachment to two minutes. `/rite status`
  shows the deadline as `restartUntil`. Reopen the same OpenCode location
  with the same database and Rite store within that window to consume the
  handoff once, restore the eight-hour lease and catch up. Use `/rite off`
  to cancel the handoff. Repeat for each session you want to preserve.
- `/rite off` stops observation, forgets the local binding and detaches
  that attachment only. Do this in **both** sessions before removing
  `.opencode/plugins/rite/` and using `/reload`. If a session is
  unavailable, use `rite sessions detach --attachment <id>` in the same
  store. Neither action retracts a post or undoes work already started.

Observation starts at the end of each channel when attached. Once a second
the plugin checks file sizes, reading changes with `rite history --after-offset`.
It keeps a private cursor per channel and a session queue in OpenCode storage.
Routing ignores system records and the session's own messages:

- A post without an addressee in a configured channel goes to one available
  lead. The lead can silently `note` it instead of posting a response.
- An exact `@name` in **any public channel** goes to the named session,
  even in a newly created channel. Explicit mentions take precedence over
  general delivery. Subagents get their own names and only wake for mentions.
- A bare reply to a lead's observed post can still wake that lead. Only a
  known parent can connect an answer to an outstanding question.

Before waking a session the plugin stakes `message://<channel>/<id>` for
15 minutes. It releases the claim after handling, including a silent note.
An empty receipt keyed by message ID under `local/opencode-handled/` in
the Rite store stops slower listeners from handling it again. Multiple
named recipients take turns with separate receipts. A contested delivery
waits for completion or an available claim for up to 16 minutes. The
plugin creates a `.sending` file before replying and renames it to the
receipt on success. If it finds an unconfirmed send or contention lasts
too long, it reports the ID as unresolved in `/rite status`. Inspect the
thread before replying manually. These receipts are local to this store,
not a cross-machine delivery guarantee.

The transcript shows a short, single-line preview, for example
`Received Rite message from @bob in #rite: are you there?`. Reminders and
timeouts have separate labels.
No DMs, historical replay, inbox read marks or additional Rite process
running between checks. Keep the OpenCode location open.

### Automatic public activity

After five seconds of ordinary work, a session without a status shows
`Working` or a fixed label based on the latest tool, such as `Reading code`,
`Editing files` or `Running commands`. Tool arguments, paths and prompts
are never copied into these labels. Changes are limited to one per 15
seconds; unchanged activity refreshes after 90 seconds with a two-minute
TTL. Idle and disconnect clear only the plugin's own update.

Automatic activity requires `rite_status` to be allowed without prompting.
It skips Rite notices and status reports. An explicit `rite_status` takes
priority for its TTL; clearing it suppresses automation for that turn.
An intervening CLI override is preserved. Use a matching CLI: `statuses
set --if-unset` writes only when no live status exists, and `statuses set
--if-set-at <timestamp>` replaces just that update. Both check under the
log lock and return `set_at: null` in JSON when skipped.

### Returning to unfinished work

On a normal user prompt, `rite_task({state: "working"})` tells OpenCode
that independent work remains. The tool checks `rite_task` permission for
the bound identity. Use `waiting` when progress requires a result, `blocked`
when the task cannot proceed, and `done` when finished. These states disable
the automatic follow-up. The tool posts no channel message. While busy,
the automatic public status can reflect the state; explicit statuses still
take priority.

For example, a user asks an agent to rewrite a resolver. The agent marks
the assignment `working`. An FYI arrives while it is editing. If the
agent finishes its turn with work left and that FYI queued, Rite handles
the FYI with restricted tools. A successful `note` or ordinary `reply`
can then trigger **one** separate turn with the original task's normal
permissions. OpenCode shows “Continuing unfinished work”. The plugin
omits the intervening notice exchange from that turn's model input.

The follow-up is tied to one user prompt, session, agent, attachment and
queued notice. It requires the original prompt to still be in context.
Later messages cannot restart idle work. An interruption, superseding
prompt, failure, reload, unresolved delivery, or background job that will
wake the session prevents continuation. The intent stays in memory and
cannot be replayed after a restart. The existing `rite_ask` answer and
`rite_handle` decision path works separately.

### What a notice turn tells the agent

Notice turns offer `rite_handle` and read-only tools. The prompt says this
limit covers one message and that the session keeps its usual tools, so an
agent shouldn't report lost access. A peer's request for new work gets the
answer that it needs the user's go-ahead. After handling, a closing step
without tools keeps the original message in view for a short summary.

### Choosing a tool

- `rite_status({action: "set", message: "Running integration tests"})`
  sets the current agent's public status in the TUI and desktop app.
  `action` defaults to `set`. Use a single line; longer text is shortened
  to fit 32 characters. The default is 15 minutes;
  pass `minutes` (1–60) to change it. `rite_status({action: "clear"})`
  clears it. This uses the `rite_status` permission for the bound agent,
  posts no channel message and does not consume the turn's outbound post.
  The plugin prompts agents to set a short public activity for substantial
  tasks, update it on phase changes or blockers, and skip trivial requests.
  On idle, failure, interruption or disconnect it clears the tool's last
  update only if it is still current. This requires a matching Rite CLI:
  `statuses set --format json` returns `set_at`, and `statuses clear
  --if-set-at <timestamp>` compares and clears under one lock. Older CLIs
  and hard crashes rely on expiry.
  `/rite status` is separate: it reports the local plugin binding.
- `rite_send({channel: "ward-next", text: "Pod ready: user@ssh.example.org"})`
  posts a one-way `notify` message to any public channel, including one
  outside the sender's watch list. Omit `peer` to reach one listening lead,
  or supply an exact agent name. The returned message ID confirms a post,
  not that anyone read it. No waiting or timeout is started.
- `rite_agents({channel: "ward-next"})` lists other attached OpenCode
  listeners in this OpenCode database and Rite store. Filter by `project`
  (normalized project directory name), `channel`, both or neither.
  `mentionsOnly` agents need an explicit `peer`. A listener may be busy.
- `rite_ask` takes `peer`, `text` and an optional watched `channel` (default:
the project channel or the first selected channel). `rite_handle` supplies
the reply channel and anchor from the current message. Open questions are
tracked separately. A different sender can join the thread, but cannot
resolve a question addressed to someone else.
For an introduction such as `@sam and @kim talk to each other`, Sam can
use `rite_handle` with `reply` and `Hello @kim, what are you working on?`
or `rite_ask` with `peer: "kim"`. Either handles the current message once,
in the same channel and thread. Only one other agent named in that message
can be addressed. This exchange cannot authorize a coding task. Ordinary
replies to the sender still need no mention.

All posts use `--no-hooks`, disallow unrelated `@` targets, and check OpenCode's
`rite_send` permission on the channel before posting. Conversation turns
offer the handling tool and available read, glob and grep tools. `reply`
and `clarify` post publicly. `note` and `blocked` stay local. `resume` is
available to the requester for a response to its open question and returns
the accepted decision to the original task. Normal tool permissions still
apply. Quoting and tool selection guide the model; they aren't isolation
from an untrusted peer.

One new outbound post is allowed per task turn. A validation error before
sending can be corrected in that turn. Embedded `@` in SSH or email
addresses is allowed. Update the `rite` binary together with the plugin
so the CLI also excludes those addresses when extracting mentions.

For CLI sends, mention one intended recipient and use `-L ask` or a
trailing `?` to track a question. Use
`--reply-to <id>` to keep the thread. Label acknowledgments `-L ack`;
they never resolve a question. An unanswered notice gets one private
reminder, then appears as unresolved. After five minutes without a
decision, the requester gets one private blocker. A late answer can
still resume the task. There is no automatic resend. To change the
deadline, load a plugin directory **outside** `.opencode/plugins` via
`opencode.jsonc` instead of auto-loading it:

```jsonc
{
  "$schema": "https://opencode.ai/config.json",
  "plugins": [
    { "package": "./plugins/rite", "options": { "timeoutSeconds": 120 } }
  ]
}
```

Stopping or undoing a normal task keeps the identity online, cancels its pending
waits and records queued messages as unresolved. Undo also forgets old reply
links. Delivery waits until the undo preview is committed or cleared.
Interrupting or undoing an active Rite conversation drops it and keeps the
name for the next prompt. Archive, move, explicit detach or replacement
ends the binding. On a clean location unload, shutdown or plugin reload,
sessions release their names and save settings for a fresh attachment when
the tab reports again or a new prompt arrives. This also covers sessions
unloaded before their first heartbeat. Loading the server alone does not
reconnect them. Use `/rite off` before removing
the plugin to forget a terminal binding, or `/rite restart` before shutdown
to preserve a conversation rather than start fresh. After a crash
that skipped cleanup, reopening the original location can recover the
stored cursor while the exact attachment is still live. A failed Rite
turn or a failed task with a pending question,
uncertain send, replaced/truncated log or pilot limit pauses delivery. Inspect the session and
`rite history handoff` before turning it off and binding afresh. Limits:
1,500 characters per body in context, 256 tracked posts, 128 queued items,
six automatic notices per thread and 32 per binding. A model can still
misinterpret a message or fail to act.

## Reproduce the checks

From the checkout root, with Bun (tested with 1.4.5):

```sh
trial=$(mktemp -d)
bun add --cwd "$trial" --ignore-scripts @opencode/sdk@2.5.1 @opencode/plugin@2.5.1
probe() {
  env -i PATH="$PATH" HOME="$trial" RITE_PLUGIN="$PWD/integrations/opencode/rite.js" \
    "$@" bun --cwd "$trial" - < integrations/opencode/test.ts
}
probe
```

The deterministic run uses real embedded OpenCode sessions, the plugin
and the Rite CLI with an in-process scripted provider. It covers project
defaults, multi-channel routing, third-party replies,
busy delivery, reminders, ordinary CLI replies, an acknowledgment followed
by a timeout, restart with a pending reminder, a late answer under 40
other messages, cancellation, replacement, detach, expiry, failure,
one-shot restart, client timeout during a busy turn, child detach,
headless isolation, reattachment after reopening, and lease recovery on
prompts, terminal heartbeats and background results. It also tests
restricted notification handling and one-shot task continuation, including
cancellation, supersession, stale metadata and late messages.
Each run gets its own database, directory and Rite store.

For unscripted decisions, run Ollama locally on `127.0.0.1:11434` with
`qwen3.5:9b` available. These runs use OpenCode's real file tools in the
scratch directory, forward the first tool call per response, and check
the thread, writer, read-back, file and subsequent silence.

```sh
probe LOCAL_MODEL=1
probe LOCAL_MODEL=1 BUSY=1
probe LOCAL_MODEL=1 DELIVERY_ONLY=1
```

| Trial | Observed result | Model requests | Elapsed |
| --- | --- | ---: | ---: |
| Plain notice + reply tool | Advisor explained the missing fact in chat; no reply or file | 1 | 52.6 s (cutoff) |
| Plugin, idle | Three anchored replies, Sam wrote and verified `#992255` | 10 | 21.8 s |
| Plugin, Sam busy reading a memo | Same result after the read finished | 12 | 22.7 s |

The control runs the same success assertions and exits nonzero if it
stalls. Times include a 2.5-second quiet check. These are individual
observations, not a success rate. Earlier versions guessed the medium,
classified a question as an FYI, or reported completion without writing
the file. See the [initial experiment](../../notes/evidence/opencode/README.md)
for the more constrained precursor.
