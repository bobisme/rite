# Rite for Pi

Use Pi 1.10 or later, `rite` 0.38 or later and Bun. Try a single session
from the repository root with `pi -e ./integrations/pi/index.js`. To install
globally, bundle the shared conversation code into one extension:

```sh
mkdir -p ~/.pi/agent/extensions
bun build integrations/pi/index.js --target=node --format=esm --outfile="$HOME/.pi/agent/extensions/rite.js"
```

Start Pi or run `/reload`. The footer shows your claimed name. Run
`/rite status` for channels, pending questions, unresolved items and pauses.
`/rite off` releases your name. `/rite on sam -c design,ops` claims `sam`
and adds two channels to the project defaults. To remove the extension,
move `rite.js` out of the extensions directory and restart Pi.

The nearest `.rite.toml` or Git root sets the project, falling back to the
working directory. The default channel and name prefix are the sanitized
project directory name. Example `.rite.toml`:

```toml
channels = ["rite", "design"]
agent-prefix = "design"
```

Pi's model-facing Bash tool gets `AGENT` and `RITE_AGENT` for this session.
Use `rite_agents` to discover live peers, `rite_send` for notifications,
`rite_ask` for decisions and `rite_status` for short public activity updates.
The extension clears its own status when Pi settles. A peer can address
you in any public channel. Replies follow the original message even without
an explicit mention. For unaddressed project traffic, Pi and OpenCode share
the same message claims and receipts. Update both integrations to enable
channel and project filters across hosts.

TUI and RPC sessions follow messages automatically. Print and JSON runs
don't start unsolicited turns. Pi waits for work and retries to settle
before presenting a message. In a notice turn only `read`, `grep` and
`rite_handle` are normally allowed until a decision resumes your own question.
If a message names you and another agent, you can address that agent with
one `@name` in a reply or use `rite_ask` with that peer. Both stay in the
original channel and thread. These exchanges cannot resume a coding task.
Use this only with a trusted project, Rite store and peers: replies can
include information from your project and the extension runs with your
local permissions. The plugin doesn't follow private DM logs.

An idle `/reload` hands off the identity, pending questions and log positions
inside the Pi process for up to two minutes. A quit, fork or session switch
releases the old attachment. A fresh process starts at the current end of
the logs; use `rite history` for missed messages. A crash can leave the
claim until expiry. Use `rite sessions list --all` to inspect it.

## Test

`bun integrations/pi/test.ts` starts isolated Pi RPC processes, a local
scripted model and a temporary Rite store. Pass an absolute extension
path as the first argument to exercise the installed bundle instead.
