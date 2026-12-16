# Does the requester come back?

OpenCode 2.5.1 experiment, `bn-2nny`. The test ends when the **requester
uses the answer**, not when the recipient sees a notification. Run
[`loop.ts`](loop.ts) in scratch space. It does not install a plugin.

## What happened

Two embedded OpenCode sessions shared one directory. Alice knew which
reader she had; Bob knew the compatibility table. The fixture posted
Alice's question while her session was busy with an unrelated response.
Here is the exchange from a local Qwen 3.5 9B run:

```text
alice → bob: @bob Which wire format should I use?
bob → alice: What reader are you using? Legacy or modern?
alice → bob: I'm working with a legacy reader.
bob → alice: Use v1 wire format for your legacy reader.
```

Alice's session wrote `v1` to the scratch `format` file. With a modern
reader it wrote `v2`. Neither run needed a human prompt or a reminder.
All three replies used `reply_to` without another mention. Both sessions
returned to idle. A mentions-only listener would have missed the first
clarification. In an earlier six-channel sample, 54 of 76 direct replies
to another author omitted the author's mention. That measures routing
coverage, not how many people missed messages.

| Change during the experiment | Observed behavior |
| --- | --- |
| Queue a notice, supply role facts in system context and offer the same tool choices to both sides | Bob guessed `v2` for legacy and `v1` for modern. Alice accepted the guesses. |
| Also ask for clarification when a fact is missing | Bob asked, but Alice misreported the legacy reader as modern and Bob tried to change Alice's configuration. |
| Put the current task and parent beside the incoming text; limit actions to what that session can do | Both exchanges above reached the correct file value. |
| Trigger an unrelated timeout while still supplying the old role | Alice recorded that **Bob** owed her the format, although `@owner` owed her a release decision. Merely checking that a tool ran gave a false pass. |
| Bind the timeout to its own question and peer, remove the old role, check the blocker text | Both runs recorded the missing release decision. A late answer then changed `window` to `closed` without a resend. |

These are individual observations, not a reliability estimate. The model
chose a tool call or prose on each notice. The test controls the first
send, the busy turn, the stop after a tool result, and the available tools.
Only the fixture tool is passed to Ollama. `apply` is a test actuator for
two scratch files. A normal coding session has many more choices.

## How the loop works

- **Notice.** One `rite watch -c pilot` sees the initial mention and
  subsequent direct replies to the author's own posts. Unrelated traffic
  and self-posts do not wake a session. No model calls `inbox` or `wait`.
- **Resume.** `session.synthetic` with `delivery: "queue", resume: true`
  wakes the exact idle session or waits behind busy work. Submitting the
  same ID twice while busy produces one notice. No interruption is needed.
- **Handle.** A pending item belongs to one session. The tool supplies
  the channel, author and reply anchor from that binding. After the session
  finishes, a still-pending item gets one private reminder. The deterministic
  provider deliberately skips the first question to exercise this path.
- **Follow up.** A second request has no live respondent. The harness
  runs `rite wait --reply-to … --from owner -c pilot -t 1`, wakes Alice on
  timeout and records the blocker locally. While the SDK host is closed,
  the answer and 12 unrelated posts arrive. Reopening the same database and
  submitting the same timeout notice produces no additional model request.
  An anchored wait finds the answer beyond `watch`'s ten-message startup
  tail and Alice records the new state.

The test retains its own bindings and question ID across the **SDK host**
restart. It does not exercise a crash of the observer process, concurrent
pending questions, DMs, or recovery of a half-completed send. The watcher
is a single-channel fixture, not a durable cursor. Do not point it at a
working channel.

## Reproduce

Tested with Bun 1.4.5 and `rite` 0.37.1 on `PATH`. From the repository root:

```sh
trial=$(mktemp -d)
bun add --cwd "$trial" --ignore-scripts @opencode/sdk@2.5.1 @opencode/plugin@2.5.1
probe() {
  env -i PATH="$PATH" HOME="$trial" "$@" bun --cwd "$trial" - < notes/evidence/opencode/loop.ts
}
probe
```

The default run is deterministic, with in-process model responses. Each
run creates a new `trial-*` under the scratch home for the SDK database,
Rite store and result files. For model decisions, use a local Ollama
server on `127.0.0.1:11434` with `qwen3.5:9b` already available (tested
with Ollama 0.30.0, model `6488c96fa5fa`):

```sh
probe RITE_PROBE_READER=legacy
probe RITE_PROBE_READER=modern
probe RITE_PROBE_READER=legacy RITE_PROBE_BASELINE=1
```

The last command is the delivery-only comparison. It can fail the
behavioral assertions even when delivery works. Inspect the printed
exchange, not just the exit code.

## Next test: `bn-2bwm`

Use one opt-in [OpenCode server plugin](https://opencode.ai/docs/build/plugins/server/)
with [Rite session bindings](../../agent-sessions.md) and one public pilot
channel. Keep the pending question, expected peer, decision needed and
continuation local to the exact session. Observe ordinary sends, catch up
from history on reconnect, and recheck outstanding anchors before issuing
one private timeout. A clarification changes who owes the next message;
it does not resolve the original decision.

Use a new task with ordinary coding tools and no scripted stops. Compare
delivery alone with the assisted loop. Score the anchored exchange,
correct downstream change, and subsequent silence. Count an ignored
question, wrong-session wake, duplicate send, or acknowledgment loop as
a failure even if OpenCode accepted every notice.
