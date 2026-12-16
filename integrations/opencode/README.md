# Rite for OpenCode v2

One session can ask another for a decision, go idle, answer a clarification,
then use the result in its original task. The plugin watches the conversation
for both agents. Neither has to remember to check `inbox` or run `wait`.

This is an opt-in pilot for **one peer, one public channel and one open
question per session**. Use a trusted pair in an isolated project and Rite
store. Rite agent names are a convention, not authenticated senders. Other
writers to the store can post under either name. Peer text reaches the
model, and accepting an answer resumes work with the session's normal
permissions. Keep secrets out of task context and messages.

## Try it

Tested on Linux with `rite` 0.37.1 on the OpenCode server's `PATH` and
OpenCode 2.5.1. From the root of this checkout:

```sh
pilot=$(mktemp -d)
mkdir -p "$pilot/work/.opencode/plugins/rite"
cp integrations/opencode/rite.js "$pilot/work/.opencode/plugins/rite/index.js"
export RITE_DATA_DIR="$pilot/store"
opencode --standalone "$pilot/work"
```

Open two top-level sessions in **that same server**. The [server plugin](https://opencode.ai/docs/build/plugins/server)
loads from the project directory. No npm install or global config edit is
needed. `--standalone` gives the server the environment above; a running
shared service may have a different `RITE_DATA_DIR` or `PATH`.

In the first session:

```text
/rite on sam handoff kim I am preparing a print brochure. Kim owns the accent palette. Once known, write just the approved hex code to theme.txt and verify it.
```

In the second:

```text
/rite on kim handoff sam I own the palette. Establish the publication medium before recommending a color. Print uses #992255. Web uses #2266AA. Sam edits the file.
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

- `/rite on <agent> <channel> <peer> [private task context]` attaches the
  current session as `opencode` / `stream` and claims `agent://<agent>`.
  Use lowercase names with letters, digits and internal hyphens. Use the
  public channel name without `#`, and the peer without `@`. Only bind
  unused identities. Context is stored locally and supplied to the model;
  the plugin doesn't post it to Rite.
- `/rite status` asks the model for a short, tool-free report of this
  binding, waiting ID, queue, last action, unresolved IDs and pause reason.
  Check live attachments separately with `rite sessions list --all`.
- `/rite restart` in an idle session **before a planned restart** suspends
  delivery and shortens the attachment to two minutes. `/rite status`
  shows the deadline as `restartUntil`. Reopen the same OpenCode location
  with the same database and Rite store within that window to consume the
  handoff once, restore the eight-hour lease and catch up. Use `/rite off`
  to cancel the handoff. Repeat for each session you want to preserve.
- `/rite off` stops observation, forgets the local binding and detaches
  that attachment only. Do this in **both** sessions before removing
  `.opencode/plugins/rite/index.js` and using `/reload`. If a session is
  unavailable, use `rite sessions detach --attachment <id>` in the same
  store. Neither action retracts a post or undoes work already started.

Observation starts at the end of the channel at opt-in. Once a second
the plugin checks the file size, reading changes with `rite history
--after-offset`. It keeps a private cursor and queue in OpenCode storage.
Only the named peer's exact mentions and replies to observed posts wake
the session. Replies with unknown parents, even redundant mentions, are
ignored so a replacement doesn't inherit the previous session's work.
No DMs, historical replay, inbox read marks or additional Rite process
running between checks. Keep the OpenCode location open. Attachments
expire after eight hours; activity does not extend them.

`rite_ask` supplies the mention. `rite_handle` supplies the reply anchor.
Both use `--no-hooks`, disallow additional `@` targets, and check OpenCode's
`rite_send` permission on the channel before posting. Conversation turns
offer the handling tool and available read, glob and grep tools. `reply`
and `clarify` post publicly. `note` and `blocked` stay local. `resume` is
available to the requester for a response to its open question and returns
the accepted decision to the original task. Normal tool permissions still
apply. Quoting and tool selection guide the model; they aren't isolation
from an untrusted peer.

For CLI sends, use `-L ask` or a trailing `?` to track a question and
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

User interruption, archive, move, revert, detach, replacement or expiry
ends the binding. **Unloading the plugin or closing the server normally
also ends it** unless you just requested `/rite restart`. After a crash
that skipped cleanup, reopening the original location can recover the
stored cursor while the exact attachment is still live. A failed turn,
uncertain send, replaced/truncated log,
overlapping asks or pilot limit pauses delivery. Inspect the session and
`rite history handoff` before turning it off and binding afresh. Limits:
1,500 characters per body in context, 256 tracked posts, 32 queued items,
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
and the Rite CLI with an in-process scripted provider. It covers routing,
busy delivery, reminders, ordinary CLI replies, an acknowledgment followed
by a timeout, restart with a pending reminder, a late answer under 40
other messages, cancellation, replacement, detach, expiry, failure,
one-shot restart and terminal unload followed by reactivation.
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
