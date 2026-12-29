// Run from an empty scratch HOME as documented in README.md. This exercises
// the actual server plugin, OpenCode session store and Rite binary.
import assert from "node:assert/strict"
import { chmodSync, mkdtempSync, readFileSync } from "node:fs"
import { Model, Plugin, Provider } from "@opencode/plugin"
import { OpenCode } from "@opencode/sdk"

assert.equal(process.env.HOME, process.cwd())
const scratch = mkdtempSync(`${process.cwd()}/case-`)
const dir = mkdtempSync(`${scratch}/work-`)
process.env.RITE_DATA_DIR = `${scratch}/store`
const { default: plugin } = await import(process.env.RITE_PLUGIN!)
const local = process.env.LOCAL_MODEL === "1"
const baseline = local && process.env.DELIVERY_ONLY === "1"
const busyTrial = local && process.env.BUSY === "1"
const writers: string[] = []
const readers: string[] = []
const started = Date.now()
const log = (...args: unknown[]) => console.log(`${((Date.now() - started) / 1000).toFixed(1)}s`, ...args)
const until = AbortSignal.timeout(240_000)
const channel = "handoff"
let busy = Promise.withResolvers<void>()
let release = Promise.withResolvers<void>()
let activityGate: PromiseWithResolvers<void> | undefined
const calls: string[] = []
const statuses: any[] = []
let ignored = false

function rite(agent: string, ...args: string[]) {
  const out = Bun.spawnSync(["rite", "--agent", agent, "--format", "json", ...args], { cwd: dir, env: { ...process.env } })
  assert.equal(out.exitCode, 0, out.stderr.toString())
  return JSON.parse(out.stdout.toString())
}
type Post = { id: string; agent: string; body: string; reply_to?: string; labels: string[] }
const history = (): Post[] => rite("observer", "history", channel, "-n", "100").messages
const send = (agent: string, body: string, ...args: string[]) => rite(agent, "send", channel, body, ...args)

async function eventually(test: () => unknown) {
  while (!await test()) {
    until.throwIfAborted()
    await Bun.sleep(100)
  }
}

function scripted(text: string, tools: any[]) {
  if (text === "Stale continuation") {
    assert.equal(tools.length, 0)
    calls.push("stale")
    return { text: "Ignored" }
  }
  if (text.startsWith("Track assignment ")) {
    assert(tools.some(t => t.function.name === "rite_task"))
    return { tool: "rite_task", args: { state: text.split(" ").at(-1) } }
  }
  if (text.startsWith("Continue and verify the unfinished")) {
    assert(tools.some(t => t.function.name === "shell"))
    assert(!tools.some(t => t.function.name === "rite_handle"))
    calls.push("continued")
    return scripted("Check identity", tools)
  }
  if (text === "Set activity") return { tool: "rite_status", args: { message: "Running integration tests against all platforms" } }
  if (text === "Set blocker") return { tool: "rite_status", args: { action: "set", message: "--waiting for review", minutes: 3 } }
  if (text === "Bad status") return { tool: "rite_status", args: { action: "set", message: "bad\nstatus" } }
  if (text === "Clear activity") return { tool: "rite_status", args: { action: "clear" } }
  if (text === "Find listeners") return { tool: "rite_agents", args: { channel: "ward-next", project: "ward-next" } }
  if (text === "Find everyone") return { tool: "rite_agents", args: { channel: "recovery" } }
  if (text === "Notify project") return { tool: "rite_send", args: { channel: "ward-next", text: "Pod up: pod-42@ssh.example.org" } }
  if (text === "Notify peer") return { tool: "rite_send", args: { channel: "ward-next", peer: "operator", text: "FYI: ready?" } }
  if (text === "Retry ask") return { tool: "rite_ask", args: { peer: "operator", text: "Check @someone?" } }
  if (text === "Ask then fail") return { tool: "rite_ask", args: { peer: "operator", text: "Proceed?" } }
  if (text === "Check identity") return { tool: "shell", args: { command: 'echo "$AGENT:$RITE_AGENT:$(rite whoami --format text)"' } }
  const handle = tools.find(t => t.function.name === "rite_handle")
  if (text.startsWith("Report this local Rite status")) {
    assert.equal(tools.length, 0)
    statuses.push(JSON.parse(text.slice(text.indexOf("actions: ") + "actions: ".length)))
    return { text: "Reported" }
  }
  if (text === "Ask the question") {
    assert(tools.some(t => t.function.name === "rite_ask"))
    return { tool: "rite_ask", args: { peer: "kim", text: "Which region?" } }
  }
  if (text === "Ask on secondary") {
    const ask = tools.find(t => t.function.name === "rite_ask")
    assert.deepEqual(ask.function.parameters.properties.channel.enum, ["handoff", "other", "third"])
    return { tool: "rite_ask", args: { peer: "lee", channel: "other", text: "Which build?" } }
  }
  if (!handle) return { text: "Finished" }
  const ask = tools.find(t => t.function.name === "rite_ask")
  assert(!tools.some(t => ["shell", "write", "edit", "rite_send", "rite_agents", "rite_status", "rite_task"].includes(t.function.name)))
  if (text.includes("notice-only-marker")) {
    calls.push("restricted")
    return { tool: "rite_handle", args: { action: "note", text: "notice-only-marker" } }
  }
  if (text.includes("introduce yourselves") && text.includes("Incoming from bob:")) {
    const [me, other] = text.match(/@[\w-]+/g)!.slice(0, 2).map(n => n.slice(1))
    const first = text.includes(`you are ${me},`)
    assert.deepEqual(ask.function.parameters.properties.peer.enum, [first ? other : me])
    assert.deepEqual(ask.function.parameters.properties.channel.enum, ["elsewhere"])
    return { tool: "rite_handle", args: first ? { action: "reply", text: `Hello @${other}, what are you building?` }
      : { action: "note", text: "Waiting for greeting" } }
  }
  if (text.includes("what are you building?") && !text.includes("Incoming from bob:")) {
    assert(!ask)
    assert(!handle.function.parameters.properties.action.enum.includes("resume"))
    return { tool: "rite_handle", args: text.includes("Building Rite") ? { action: "note", text: "Received" }
      : { action: "reply", text: "Building Rite" } }
  }
  if (!text.includes("delivery probe")) assert(!ask)
  if (text.includes("Pod up: pod-42@ssh.example.org")) {
    calls.push("notified")
    return { tool: "rite_handle", args: { action: "note", text: "Received" } }
  }
  if (text.includes("delivery probe")) {
    const [, agent, ch] = text.match(/you are ([\w/-]+), talking to bob in #([\w-]+)/)!
    const msg = rite("bob", "history", ch).messages.findLast((p: Post) => p.agent === "bob" && text.includes(p.body))
    const path = `message://${ch}/${msg.id}`
    assert(rite(agent, "claims", "list", "--mine").claims.some((c: any) => c.patterns.includes(path)))
    calls.push(`delivery:${agent}:${ch}`)
    return { tool: "rite_handle", args: text.includes("answer this")
      ? { action: "reply", text: "Answered" } : { action: "note", text: "FYI" } }
  }
  if (text.includes("unrelated answer")) {
    assert(!handle.function.parameters.properties.action.enum.includes("resume"))
    assert(!text.includes("Which build?"))
    calls.push("unrelated")
    return { tool: "rite_handle", args: { action: "note", text: "Different sender" } }
  }
  if (text.includes("Incoming from lee:") && text.includes("use stable")) {
    assert(text.includes("Which build?") && text.includes("in #other"))
    calls.push("build")
    return { tool: "rite_handle", args: { action: "resume", text: "stable" } }
  }
  if (text.includes("Incoming from pat/0:") && text.includes("use Europe")) {
    assert(text.includes("Which region?") && text.includes("in #third"))
    calls.push("region")
    return { tool: "rite_handle", args: { action: "resume", text: "Europe" } }
  }
  if (text.includes("routing check")) {
    const peer = text.includes("Incoming from pat/0:") ? "pat/0" : "lee"
    const ch = peer === "pat/0" ? "third" : "handoff"
    assert(text.includes(`talking to ${peer} in #${ch}.`))
    calls.push(peer)
    return { tool: "rite_handle", args: { action: "reply", text: `For ${peer} in ${ch}` } }
  }
  if (text.includes("No decision from")) {
    assert(text.includes("Which region?"))
    calls.push("timeout")
    return { tool: "rite_handle", args: { action: "blocked", text: "Missing region" } }
  }
  if (text.includes("Acknowledgment only.")) {
    assert.deepEqual(handle.function.parameters.properties.action.enum, ["note"])
    calls.push("ack")
    return { tool: "rite_handle", args: { action: "note", text: "Not a decision" } }
  }
  if (text.includes("hello after restart")) {
    calls.push("hello")
    if (!text.includes("Still unhandled")) return { text: "Forgot it" }
    return { tool: "rite_handle", args: { action: "note", text: "Greeting" } }
  }
  if (text.includes("reply via CLI")) {
    calls.push("cli")
    send("sam", "Sent from the CLI", "--reply-to", history().at(-1)!.id)
    return { text: "Posted on Rite" }
  }
  if (text.includes("Incoming from sam:")) {
    if (text.includes("FYI @kim")) {
      calls.push("note")
      return { tool: "rite_handle", args: { action: "note", text: "Informational" } }
    }
    if (text.includes("ignore twice")) {
      calls.push("skip")
      return { text: "Only talking here" }
    }
    if (!ignored) {
      ignored = true
      calls.push("ignored")
      return { text: "I will respond later" }
    }
    assert(text.includes("Still unhandled"))
    calls.push("answer")
    return { tool: "rite_handle", args: { action: "reply", text: "Europe" } }
  }
  if (text.includes("Incoming from kim:")) {
    calls.push("used")
    return { tool: "rite_handle", args: { action: "resume", text: "Selected Europe" } }
  }
  throw new Error("Unknown test item")
}

// With LOCAL_MODEL=1 the model sees the OpenCode context and coding tools.
// No predetermined tool choice, tool result, reply, or post-tool stop.
async function predict(messages: any[], tools: any[]) {
  const available = tools.filter(t => evaluationTools.includes(t.function.name))
  const res = await fetch("http://127.0.0.1:11434/api/chat", {
    method: "POST", signal: until, redirect: "error", headers: { "Content-Type": "application/json" },
    body: JSON.stringify({
      model: "qwen3.5:9b", stream: false, think: false, tools: available,
      options: { temperature: 0, num_ctx: 16384, num_predict: 512 },
      messages: messages.map(m => ({
        role: m.role, content: m.content ?? "", tool_calls: m.tool_calls?.map((c: any) => ({
          function: { name: c.function.name, arguments: JSON.parse(c.function.arguments) },
        })),
      })),
    }),
  })
  assert(res.ok, await res.clone().text())
  const { message } = await res.json()
  const call = message.tool_calls?.[0]?.function
  log(call?.name ?? "stop", call?.arguments ?? message.content.slice(0, 160))
  if (!call) return { text: message.content }
  assert(available.some(t => t.function.name === call.name))
  return { tool: call.name, args: call.arguments }
}

let steps = 0
let closings = 0
async function provider(input: RequestInfo | URL, init?: RequestInit) {
  const req = new Request(input, init)
  if (!req.url.startsWith("http://test.invalid/")) return new Response(null, { status: 404 })
  const { messages, tools = [] } = await req.json()
  const last = messages.at(-1)
  if (++steps > 280) return new Response("Too many steps", { status: 400 })
  if (messages.some((m: any) => typeof m.content === "string" && m.content.startsWith("Continue and verify the unfinished"))) {
    assert(!JSON.stringify(messages).includes("notice-only-marker"))
    assert(JSON.stringify(messages).includes("Track assignment working"))
  }
  // Every handled notice must keep its context and scope in the closing step.
  if (last.role === "tool" && /^(Recorded locally|Sent \w+\. Rite follows)/.test(last.content) &&
      messages.at(-2)?.tool_calls?.[0]?.function.name === "rite_handle") {
    const shown = messages.findLast((m: any) => m.role === "user").content
    assert.equal(tools.length, 0)
    assert(/Incoming from|No decision from/.test(shown), shown)
    assert(shown.includes("Your session has not lost anything"), shown)
    assert(shown.includes("This message is now handled"), shown)
    closings++
  }
  if (last.role === "tool" && last.content.includes("Local task state:")) {
    busy.resolve()
    await release.promise
  } else if (activityGate && last.role === "tool" && last.content.includes("public status for")) {
    assert(JSON.stringify(messages).includes("When starting substantial work"))
    await activityGate.promise
  }
  let result
  if (!local && (last.content?.includes("fail this turn") ||
      (last.role === "tool" && messages.at(-2)?.tool_calls?.[0]?.function.arguments.includes("Proceed?")))) {
    calls.push("failed")
    return new Response("Fixture model failed", { status: 400 })
  } else if (last.content === "busy") {
    busy.resolve()
    await release.promise
    result = { text: "Finished" }
  } else if (local) {
    try {
      result = await predict(messages, tools)
    } catch (error) {
      console.error(error)
      return new Response("Invalid local model response", { status: 400 })
    }
  } else if (last.role === "tool" && last.content.includes("Omit @mentions")) {
    assert(tools.some((t: any) => t.function.name === "rite_ask"))
    result = { tool: "rite_ask", args: { peer: "operator", text: "Check ops+dev@example.org?" } }
  } else {
    result = last.role === "tool" ? { text: "Finished" } : scripted(last.content, tools)
  }
  const delta = result.tool ? { role: "assistant", tool_calls: [{
    index: 0, id: `call_${steps}`, type: "function",
    function: { name: result.tool, arguments: JSON.stringify(result.args) },
  }] } : { role: "assistant", content: result.text }
  function chunk(delta: object, finish_reason: string | null) {
    return `data: ${JSON.stringify({ id: "test", model: "test", created: 1, object: "chat.completion.chunk",
      choices: [{ index: 0, delta, finish_reason }] })}\n\n`
  }
  return new Response(chunk(delta, null) + chunk({}, result.tool ? "tool_calls" : "stop") + "data: [DONE]\n\n",
    { headers: { "Content-Type": "text/event-stream" } })
}
const id = Provider.ID.make("fixture")
const evaluationTools = ["read", "edit", "write", "glob", "grep", "rite_handle", "rite_ask", "rite_send", "rite_agents", "rite_status", "rite_task", "rite_reply"]
// The control gets the same task, reading/writing tools and routing, but
// only a plain notification and a way to reply. No coaching or follow-up.
const recipients = new Map<string, { sessionID: string; task: string }>()
const targets = new Map<string, Post>()
const model = Plugin.define({ id: "fixture", async setup(ctx) {
  await ctx.provider.transform(editor => editor.add({
    info: { ...Provider.Info.empty(id), activation: "enabled", package: "@opencode/ai/providers/openai-compatible",
      settings: { baseURL: "http://test.invalid/v1", apiKey: "unused" } },
    models: [Model.Info.default(id, Model.ID.make("test"))],
  }))
  if (baseline) await ctx.tool.transform(editor => editor.add({
    name: "rite_reply", description: "Reply to the current Rite message.", options: { codemode: false },
    input: { type: "object", required: ["text"], properties: { text: { type: "string" } } },
    async execute(input, { sessionID }) {
      const { text } = input as { text: string }
      const target = targets.get(sessionID)
      if (!target) throw new Error("No current message")
      targets.delete(sessionID)
      return { content: send(target.agent === "sam" ? "kim" : "sam", text, "--reply-to", target.id).id }
    },
  }))
  await ctx.tool.hook("execute.before", async event => {
    if (!local && event.tool === "shell" && (event.input as any).command === 'echo "$AGENT:$RITE_AGENT:$(rite whoami --format text)"') return
    if (!evaluationTools.includes(event.tool)) throw new Error("Not an evaluation tool")
    const target = (event.input as any).path ?? (event.input as any).filePath
    if (event.tool === "read" && [`${dir}/memo.txt`, "memo.txt"].includes(target)) {
      busy.resolve()
      await release.promise
      return
    }
    if (["write", "edit"].includes(event.tool)) writers.push(event.sessionID)
    if (event.tool === "read") readers.push(event.sessionID)
    if ((target || ["write", "edit", "read"].includes(event.tool)) &&
        ![`${dir}/theme.txt`, "theme.txt"].includes(target)) throw new Error("Not an evaluation file")
  })
} })
const { presence } = await import(new URL("./rpc.js", `file://${process.env.RITE_PLUGIN}`).href)
let heartbeat: (input: { sessionID: string }) => Promise<boolean>
const legacy = new Set<string>()
let overlap: any
let beforeSave: ((value: any) => Promise<void>) | undefined
const open = () => OpenCode.create({
  database: { path: `${scratch}/host.sqlite` }, fetch: provider,
  models: { snapshot: false, fetch: false }, config: { project: false, claude: false },
  plugins: baseline ? [model] : [model, { ...plugin, setup: (ctx: any) => {
    if (ctx.location.directory === dir) heartbeat = ctx.rpc(presence).heartbeat
    const storage = { ...ctx.storage, scan: async (input: any) => {
      const page = await ctx.storage.scan(input)
      if (input.prefix.startsWith("bindings/") && input.prefix !== "bindings/") {
        const crash = page.entries.find((e: any) => e.value.agent === "crash-test")
        // Set the deadline at the scan boundary, independent of host boot time.
        // Stopped bindings keep their record, so check it is still attached.
        if (crash && rite("crash-test", "sessions", "list", "--name", "crash-test").sessions.length)
          rite("crash-test", "sessions", "renew", "--attachment", crash.value.attachment, "--ttl", "1s")
      }
      // An evicted instance finished saving while its successor was scanning.
      return { ...page, entries: page.entries.map((entry: any) =>
        overlap && entry.value.sleeping && entry.value.attachment === overlap.attachment
          ? { ...entry, value: structuredClone(overlap) } : entry) }
    }, set: async (key: string, value: any) => {
      await beforeSave?.(value)
      // Simulate a crash: the wrapper below also skips the CLI detach.
      if (["crash-test", "crash-replaced"].includes(value.agent) && value.sleeping) return
      if (value.agent === "reload-test" && !value.sleeping) overlap = structuredClone(value)
      if (value.restartUntil && legacy.delete(value.sessionID)) {
        // Simulate the binding written by the pre-heartbeat plugin.
        const { root, tuiSeen, ...old } = value
        return ctx.storage.set(key, old)
      }
      return ctx.storage.set(key, value)
    } }
    return plugin.setup({ ...ctx, storage, options: { timeoutSeconds: local ? 90 : 4 } })
      .catch((error: unknown) => { console.error(error); throw error })
  } }],
})
let host = await open()
const create = async (title: string, parentID?: string, directory = dir) => (await host.sessions.create({
  title, parentID, location: { directory }, model: { id: "test", providerID: id },
  permissions: [{ action: "*", resource: "*", effect: "allow" }],
})).id
const command = (sessionID: string, text: string) => host.sessions.command({ sessionID, name: "rite", text })
const wait = (sessionID: string) => host.sessions.wait({ sessionID }, { signal: until })
const context = (sessionID: string) => host.sessions.context({ sessionID })
const notices = async (sessionID: string) => (await context(sessionID)).filter(m => m.metadata?.riteNotice)
const restart = async (sessionID?: string) => {
  if (sessionID) await command(sessionID, "restart")
  await host.close()
  host = await open()
  // Server plugins are location-scoped. Open the location, as a client would.
  await host.command.list({ location: { directory: dir } })
}
const status = async (sessionID: string) => {
  const n = statuses.length
  await command(sessionID, "status")
  await eventually(() => statuses.length > n)
  await wait(sessionID)
  return statuses.at(-1)
}

async function deterministic() {
  const sam = await create("sam")
  await host.sessions.prompt({ sessionID: sam, text: "Check identity" })
  await wait(sam)
  const cold = JSON.stringify(await context(sam))
  const first = await status(sam)
  assert(cold.includes(`${first.agent}:${first.agent}:${first.agent}`), "cold first prompt lacked identity")
  const messageID = (await context(sam)).find(m => m.type === "user")!.id
  await host.sessions.revert.stage({ sessionID: sam, messageID, files: false })
  await host.sessions.revert.commit({ sessionID: sam })
  await host.sessions.prompt({ sessionID: sam, text: "Check identity" })
  await wait(sam)
  assert(JSON.stringify(await context(sam)).includes(`${first.agent}:${first.agent}:${first.agent}`),
    "undo lost the shell identity")
  assert.equal((await status(sam)).agent, first.agent)
  const project = dir.split("/").at(-1)!.toLowerCase()
  assert.deepEqual(first.channels, [project])
  assert.match(first.agent, new RegExp(`^${project}-[a-z0-9]{3}$`))
  await Bun.write(`${dir}/.rite.toml`, `channels = ["handoff", "other"]\nagent-prefix = 'team' # prefix\n`)
  const kim = await create("kim")
  await eventually(() => rite("observer", "sessions", "list", "--all").sessions.some(
    (s: any) => s.session === kim && s.occupancy === "held"))
  const second = await status(kim)
  assert.deepEqual(second.channels, ["handoff", "other"])
  assert.match(second.agent, /^team-[a-z0-9]{3}$/)
  await Promise.all([[sam, first.agent], [kim, second.agent]].map(async ([sessionID, agent]) => {
    await host.sessions.prompt({ sessionID, text: "Check identity" })
    await wait(sessionID)
    const output = JSON.stringify((await context(sessionID)).slice(-4))
    assert(output.includes(`${agent}:${agent}:${agent}`), output.slice(-1200))
    await command(sessionID, "off")
    assert.deepEqual(rite(agent, "sessions", "list").sessions, [])
  }))
  log("automatic claims and isolated shell identities")
  await assert.rejects(command(kim, "on kim handoff sam"))
  await assert.rejects(command(kim, "on kim -c handoff,@sam"))
  const old = send("sam", "@kim before opt-in")
  rite("pat", "send", "third", "@sam before opt-in")
  await command(sam, "on sam -c handoff,other -c third")
  assert.deepEqual((await status(sam)).channels, ["handoff", "other", "third"])
  await command(kim, "on kim")
  send("kim", "@someone previous session's answer", "--reply-to", old.id)
  send("sam", "@kim-other wrong audience")
  send("sam", "@kim/0 wrong audience")
  send("other", "@someone unrelated")
  rite("sam", "send", "elsewhere", "not addressed")
  await host.sessions.prompt({ sessionID: sam, text: "busy" })
  await busy.promise
  const root = send("sam", "@kim Which region?")
  await eventually(() => history().some(m => m.reply_to === root.id))
  assert.deepEqual(calls, ["ignored", "answer"])
  assert.equal((await notices(sam)).length, 0)
  release.resolve()
  await eventually(() => calls.includes("used"))
  await wait(sam)
  const received = await notices(kim)
  assert.equal(received.length, 2)
  assert.deepEqual(received.map(m => m.type === "synthetic" && m.description), [
    "Received Rite message from @sam in #handoff: Which region?",
    "Reminder: unanswered Rite message from @sam in #handoff",
  ])
  assert.equal((await notices(sam)).length, 1)
  log("busy requester, one reminder, bare reply, applied")
  const reply = history().find(m => m.reply_to === root.id)!
  send("sam", "FYI @kim", "--reply-to", reply.id)
  await eventually(() => calls.includes("note"))
  await wait(kim)
  const missed = send("sam", "@kim ignore twice\n  " + "x".repeat(80))
  await eventually(() => calls.filter(x => x === "skip").length === 2)
  await wait(kim)
  assert.equal(history().filter(m => m.reply_to === missed.id).length, 0)
  assert.equal((await notices(kim)).length, 5)
  const long = (await notices(kim))[3]
  assert(long.type === "synthetic")
  assert.equal(long.description, `Received Rite message from @sam in #handoff: ignore twice ${"x".repeat(50)}…`)
  assert.deepEqual((await status(kim)).unresolved, [missed.id])
  log("mention + parent delivered once; FYI quiet; second miss stopped")
  await command(kim, "off")
  const aside = send("outside", "@lee start here")
  const lee = send("lee", "@sam routing check?", "--reply-to", aside.id)
  const pat = rite("pat/0", "send", "third", "@sam routing check?")
  const secondary = (): Post[] => rite("observer", "history", "third").messages
  await eventually(() => history().some(m => m.reply_to === lee.id) && secondary().some(m => m.reply_to === pat.id))
  await wait(sam)
  assert.equal(history().at(-1)!.body, "For lee in handoff")
  assert.equal(secondary().at(-1)!.body, "For pat/0 in third")
  assert.equal((await notices(sam)).length, 3)
  await host.sessions.prompt({ sessionID: sam, text: "Ask on secondary" })
  await wait(sam)
  const build = rite("observer", "history", "other").messages.at(-1)
  assert.equal(build.body, "@lee Which build?")
  const parallel = rite("sam", "send", "third", "@pat/0 Which region?")
  rite("pat/0", "send", "other", "unrelated answer", "--reply-to", build.id)
  await eventually(() => calls.includes("unrelated"))
  await wait(sam)
  const outstanding = { id: parallel.id, peer: "pat/0", channel: "third" }
  assert.deepEqual((await status(sam)).waiting, [{ id: build.id, peer: "lee", channel: "other" }, outstanding])
  rite("lee", "send", "other", "use stable", "--reply-to", build.id)
  await eventually(() => calls.includes("build"))
  await wait(sam)
  assert.deepEqual((await status(sam)).waiting, [outstanding])
  rite("pat/0", "send", "third", "use Europe", "--reply-to", parallel.id)
  await eventually(() => calls.includes("region"))
  await wait(sam)
  assert.deepEqual((await status(sam)).waiting, [])
  log("project defaults, multi-channel replies and third-party isolation")
  await host.sessions.prompt({ sessionID: sam, text: "Ask the question" })
  await wait(sam)
  const ask = history().at(-1)!
  assert(ask.labels.includes("ask"))
  send("kim", "On it", "--reply-to", ask.id, "-L", "ack")
  await eventually(() => calls.includes("ack"))
  await wait(sam)
  assert.deepEqual((await status(sam)).waiting, [{ id: ask.id, peer: "kim", channel }])
  await eventually(() => calls.includes("timeout"))
  await wait(sam)
  await command(sam, "restart")
  assert(Date.parse((await status(sam)).restartUntil) > Date.now())
  await host.close()
  send("kim", "Europe", "--reply-to", ask.id)
  for (let i = 0; i < 40; i++) send("other", `@elsewhere other ${i}`)
  host = await open()
  // Server plugins are location-scoped. Open the location, as a client would.
  await host.command.list({ location: { directory: dir } })
  await eventually(() => calls.filter(x => x === "used").length === 2)
  await wait(sam)
  assert.equal(calls.filter(x => x === "timeout").length, 1)
  assert.equal(history().filter(m => m.reply_to === ask.id).length, 2)
  assert.equal(history().filter(m => m.body.includes("Which region?")).length, 2)
  const restored = await status(sam)
  assert.deepEqual(restored.waiting, [])
  assert.deepEqual(restored.channels, ["handoff", "other", "third"])
  assert.equal(restored.restartUntil, null)
  log("ack kept question open; timeout, restart and late reply across pages")
  const hello = send("kim", "@sam hello after restart")
  await eventually(() => calls.includes("hello"))
  await wait(sam)
  await restart(sam)
  await eventually(() => calls.filter(c => c === "hello").length === 2)
  await wait(sam)
  assert(!history().some(m => m.reply_to === hello.id))
  assert.equal((await status(sam)).last.action, "note")
  log("pending reminder survived restart; no courtesy reply")
  const manual = send("kim", "@sam reply via CLI?")
  await eventually(() => calls.includes("cli"))
  await wait(sam)
  await Bun.sleep(1300)
  assert.equal(calls.filter(c => c === "cli").length, 1)
  assert.equal(history().filter(m => m.reply_to === manual.id).length, 1)
  // A busy session has not yet received its pending notice. Retiring its
  // attachment must drop it even if a replacement owns the same name.
  busy = Promise.withResolvers<void>()
  release = Promise.withResolvers<void>()
  const before = (await notices(sam)).length
  await host.sessions.prompt({ sessionID: sam, text: "busy" })
  await busy.promise
  send("kim", "@sam Do you still have this?")
  await Bun.sleep(1400)
  const owner = rite("sam", "sessions", "list").sessions[0]
  rite("sam", "sessions", "attach", "--harness", "opencode", "--kind", "stream",
    "--replace", owner.attachment_id, "--session", "ses_successor")
  release.resolve()
  await wait(sam)
  await Bun.sleep(1400)
  assert.equal((await notices(sam)).length, before)
  await command(sam, "off")
  assert.equal(rite("sam", "sessions", "list").sessions[0].session, "ses_successor")
  log("replacement while queued, no stale wake or release")
  for (const agent of ["cancel", "detach", "expire", "failure"]) {
    const sessionID = await create(agent)
    await command(sessionID, "off")
    await command(sessionID, `on ${agent}`)
    const attachment = rite(agent, "sessions", "list").sessions[0].attachment_id
    if (agent === "failure") {
      send("kim", "@failure fail this turn")
      await eventually(() => calls.includes("failed"))
      await wait(sessionID)
      await eventually(async () => (await host.sessions.get({ sessionID })).outcome === "failed")
      await restart(sessionID)
      assert.match((await status(sessionID)).paused, /failed|Incomplete turn/)
      assert.equal((await notices(sessionID)).length, 1)
      await command(sessionID, "off")
      continue
    }
    busy = Promise.withResolvers<void>()
    release = Promise.withResolvers<void>()
    await host.sessions.prompt({ sessionID, text: "busy" })
    await busy.promise
    send("kim", `@${agent} Should I still do this?`)
    await Bun.sleep(1300)
    if (agent === "cancel") {
      await host.sessions.interrupt({ sessionID, resume: false })
    } else if (agent === "detach") {
      rite(agent, "sessions", "detach", "--attachment", attachment)
    } else {
      rite(agent, "sessions", "renew", "--attachment", attachment, "--ttl", "1s")
      await Bun.sleep(1200)
    }
    release.resolve()
    await wait(sessionID)
    if (agent === "cancel") {
      await Bun.sleep(1300)
      const live = () => rite(agent, "sessions", "list").sessions[0]
      if (live()) {
        assert.equal(live().attachment_id, attachment)
        assert.equal((await notices(sessionID)).length, 0)
      } else {
        // Delivery began just before the interrupt event arrived. That drops
        // the message and the attachment, but never the name.
        await host.sessions.prompt({ sessionID, text: "Check identity" })
        await wait(sessionID)
        assert.equal(live()?.agent, agent)
        assert.equal(live().session, sessionID)
        log("interrupt raced a delivery; name returned on the next prompt")
      }
      await command(sessionID, "off")
      continue
    }
    await eventually(() => !rite(agent, "sessions", "list").sessions.length)
    assert.equal((await notices(sessionID)).length, 0)
  }
  log("cancel, detach, expiry and failed notice")
  const retired = await create("retired")
  await command(retired, "off")
  await command(retired, "on retired")
  const question = send("retired", "@kim Which region?")
  await command(retired, "restart")
  await restart()
  await Bun.sleep(1300)
  assert.deepEqual((await status(retired)).waiting, [{ id: question.id, peer: "kim", channel }])
  // This time unload without a fresh handoff. It must be terminal, even
  // though the binding had survived a previous explicit restart.
  await host.close()
  assert.deepEqual(rite("retired", "sessions", "list").sessions, [])
  send("kim", "@retired Europe", "--reply-to", question.id)
  send("kim", "@retired Are you there?")
  host = await open()
  await host.command.list({ location: { directory: dir } })
  await Bun.sleep(1600)
  assert.equal((await status(retired)), "off")
  assert.equal((await notices(retired)).length, 0)
  await command(retired, "on retired")
  assert.deepEqual((await status(retired)).waiting, [])
  await command(retired, "off")
  log("one-shot restart consumed; ordinary unload released identity and stayed off on reload")

  const lead = await create("lead")
  const other = await create("backup")
  const worker = await create("worker", lead)
  const a = (await status(lead)).agent
  const b = (await status(other)).agent
  const child = await status(worker)
  assert.equal(child.mentionsOnly, true)
  assert(child.agent.startsWith(`${a}/sub-`))
  assert(rite("bob", "claims", "list").claims.some((c: any) => c.patterns.includes(`agent://${child.agent}`)))
  const deliveries = () => calls.filter(x => x.startsWith("delivery:"))
  const free = (ch: string, id: string) => !rite("bob", "claims", "list").claims.some(
    (c: any) => c.patterns.includes(`message://${ch}/${id}`))
  busy = Promise.withResolvers<void>()
  release = Promise.withResolvers<void>()
  await host.sessions.prompt({ sessionID: lead, text: "busy" })
  await busy.promise
  const taken = send("bob", `@${a} delivery probe already taken`)
  const claimed = `message://${channel}/${taken.id}`
  rite("outside", "claims", "stake", claimed)
  const general = send("bob", "delivery probe, FYI")
  await eventually(() => deliveries().length && free(channel, general.id))
  assert.deepEqual(deliveries(), [`delivery:${b}:handoff`])
  release.resolve()
  await wait(lead)
  const external = rite("bob", "send", "new-channel", `@${child.agent} delivery probe, answer this`)
  assert.deepEqual(rite("bob", "history", "new-channel").messages.find((m: Post) => m.id === external.id).mentions, [child.agent])
  await eventually(() => rite("bob", "history", "new-channel").messages.some(
    (p: Post) => p.agent === child.agent && p.reply_to === external.id) && free("new-channel", external.id))
  const both = rite("bob", "send", "elsewhere", `@${a} @${b} delivery probe`)
  await eventually(() => deliveries().length >= 4 && free("elsewhere", both.id))
  assert.equal(deliveries()[0], `delivery:${b}:handoff`)
  assert.equal(deliveries()[1], `delivery:${child.agent}:new-channel`)
  assert.deepEqual(deliveries().slice(2).sort(), [a, b].map(name => `delivery:${name}:elsewhere`).sort())
  assert.equal((await notices(worker)).length, 1)
  assert.equal((await notices(lead)).length, 1, "busy lead must skip held and completed messages")
  assert(!free(channel, taken.id), "did not release another responder's claim")
  assert((await status(lead)).contested.includes(taken.id))
  const intro = rite("bob", "send", "elsewhere", `@${a} @${b} introduce yourselves`)
  const conversation = () => rite("bob", "history", "elsewhere").messages
  await eventually(() => conversation().some((p: Post) => p.body === "Building Rite"))
  const greeting = conversation().find((p: Post) => p.reply_to === intro.id)
  assert.equal(greeting.agent, a)
  assert.equal(greeting.body, `Hello @${b}, what are you building?`)
  assert.equal(conversation().find((p: Post) => p.reply_to === greeting.id).agent, b)
  assert.deepEqual((await status(lead)).waiting, [])
  await command(lead, "off")
  rite("outside", "claims", "release", claimed)
  log("one lead per broadcast, global explicit mentions including child and multi-target, claims held then released")

  // Reproduce the durable state left by a dead winner on either side of
  // the send boundary. Hold the other lead busy until both stakes exist.
  busy = Promise.withResolvers<void>()
  release = Promise.withResolvers<void>()
  await host.sessions.prompt({ sessionID: other, text: "busy" })
  await busy.promise
  const abandoned = send("bob", "delivery probe after abandoned stake")
  const uncertain = send("bob", "delivery probe answer this")
  const paths = [abandoned, uncertain].map(m => `message://${channel}/${m.id}`)
  for (const path of paths) rite("outside", "claims", "stake", path)
  release.resolve()
  await wait(other)
  await eventually(async () => {
    await Bun.sleep(500)
    return (await status(other)).contested.length === 2
  })
  const receipt = (id: string) => `${scratch}/store/local/opencode-handled/${id.slice(0, 6)}/${id}`
  await Bun.write(receipt(uncertain.id) + ".sending", "")
  send("outside", "@bob already answered", "--reply-to", uncertain.id)
  // Release simulates the old claims lapsing. No confirmation was saved.
  rite("outside", "claims", "release", ...paths)
  await eventually(() => Bun.file(receipt(abandoned.id)).exists())
  await eventually(async () => {
    await Bun.sleep(500)
    return (await status(other)).unresolved.includes(uncertain.id)
  })
  assert.equal(deliveries().length, 5)
  assert.equal(history().filter(m => m.reply_to === uncertain.id).length, 1)
  assert(free(channel, uncertain.id))
  log("contested broadcasts survive a lost winner; uncertain send requires inspection")

  await lifetime(other, b)
  await notifications()
  await terminalReload()
  await leaseRecovery()
  await serverOverlap()
  await publicStatus()
  await taskContinuation()
  assert(closings > 10)
}

async function taskContinuation() {
  for (const state of ["working", "waiting", "blocked", "done", "superseded", "late", "cancelled"]) {
    const sessionID = await create(`track ${state}`)
    const { agent } = await status(sessionID)
    busy = Promise.withResolvers<void>()
    release = Promise.withResolvers<void>()
    const before = calls.length
    const requested = ["superseded", "late", "cancelled"].includes(state) ? "working" : state
    await host.sessions.prompt({ sessionID, text: `Track assignment ${requested}` })
    await busy.promise
    if (state === "superseded")
      await host.sessions.prompt({ sessionID, text: "Replacement task", delivery: "queue" })
    if (state === "late") {
      release.resolve()
      await wait(sessionID)
    }
    if (state === "cancelled") {
      const queued = rite("bob", "send", "incoming", `@${agent} notice-only-marker`)
      await host.sessions.interrupt({ sessionID, resume: false })
      release.resolve()
      await wait(sessionID)
      await eventually(async () => (await status(sessionID)).unresolved.includes(queued.id))
      assert(!calls.slice(before).includes("continued"))
      await command(sessionID, "off")
      continue
    }
    rite("bob", "send", "incoming", `@${agent} notice-only-marker`)
    release.resolve()
    await eventually(() => calls.slice(before).includes("restricted"))
    await wait(sessionID)
    const messages = await context(sessionID)
    assert.deepEqual(calls.slice(before), state === "working" ? ["restricted", "continued"] : ["restricted"])
    assert.equal(messages.filter(m => m.metadata?.riteContinuation).length, state === "working" ? 1 : 0)
    if (state === "working") {
      assert(JSON.stringify(messages).includes(`${agent}:${agent}:${agent}`))
      const checkpoint = messages.find(m => m.metadata?.riteContinuation)!
      await host.sessions.synthetic({ sessionID, delivery: "queue", resume: true,
        metadata: { riteContinuation: checkpoint.id }, text: "Stale continuation" })
      await wait(sessionID)
      assert.equal(calls.at(-1), "stale")
    }
    await command(sessionID, "off")
  }
  log("restricted notices resume only explicitly working assignments")
}

async function leaseRecovery() {
  const cases = ["prompt", "heartbeat", "continuation", "reload", "off", "detach", "conflict", "waiting"]
  const ids = new Map<string,string>()
  const row = (name: string) => rite("bob", "sessions", "list", "--name", name).sessions[0]
  const old = new Map<string,string>()
  for (const key of cases) {
    const sessionID = await create(`lease ${key}`)
    ids.set(key, sessionID)
    await command(sessionID, "off")
    const name = `lease-${key}`
    await command(sessionID, `on ${name} -c recovery`)
    old.set(key, row(name).attachment_id)
  }
  rite("lease-waiting", "send", "recovery", "@bob Which region?", "-L", "ask")
  await eventually(async () => (await status(ids.get("waiting")!)).waiting.length === 1)
  for (const [key, attachment] of old) {
    const name = `lease-${key}`
    if (key === "detach") rite(name, "sessions", "detach", "--attachment", attachment)
    else rite(name, "sessions", "renew", "--attachment", attachment, "--ttl", "1s")
  }
  await Bun.sleep(1250)
  const prompt = async (key: string) => {
    const sessionID = ids.get(key)!
    await host.sessions.prompt({ sessionID, text: "Check identity" })
    await wait(sessionID)
  }
  await command(ids.get("off")!, "off")
  await heartbeat({ sessionID: ids.get("heartbeat")! })
  const sessionID = ids.get("continuation")!
  await host.sessions.synthetic({ sessionID, delivery: "queue", resume: true,
    metadata: { source: "shell", state: "completed" }, text: "Check identity" })
  await wait(sessionID)
  await prompt("prompt")
  for (const key of ["prompt", "heartbeat", "continuation"]) {
    const name = `lease-${key}`
    assert.equal(row(name)?.occupancy, "held", key)
    assert.notEqual(row(name).attachment_id, old.get(key))
    assert((await status(ids.get(key)!)).channels.includes("recovery"))
    await command(ids.get(key)!, "off")
  }
  // Reproduce headless expiry: let the regular ownership check retire
  // the attachment before the prompt, then reopen the database.
  const now = Date.now
  try {
    Date.now = () => now() + 31_000
    await eventually(() => !row("lease-reload") && !row("lease-waiting"))
  } finally {
    Date.now = now
  }
  await restart()
  assert(!row("lease-reload"))
  rite("bob", "send", "recovery", "@lease-reload delivery probe while offline")
  await prompt("reload")
  assert.equal(row("lease-reload")?.occupancy, "held")
  assert.equal((await notices(ids.get("reload")!)).length, 0)
  await command(ids.get("reload")!, "off")
  // The question is dropped, but the session must keep its name.
  await prompt("waiting")
  assert.equal(row("lease-waiting")?.occupancy, "held")
  assert.deepEqual((await status(ids.get("waiting")!)).waiting, [])
  await command(ids.get("waiting")!, "off")
  for (const key of ["off", "detach", "waiting"]) {
    await heartbeat({ sessionID: ids.get(key)! })
    await prompt(key)
    assert(!row(`lease-${key}`))
  }
  rite("lease-conflict", "sessions", "attach", "--harness", "opencode", "--kind", "stream", "--session", "ses_other")
  await heartbeat({ sessionID: ids.get("conflict")! })
  assert.equal(row("lease-conflict").session, "ses_other")
  rite("lease-conflict", "sessions", "detach", "--session", "ses_other")
  await prompt("conflict")
  assert.equal(row("lease-conflict")?.session, ids.get("conflict"))
  await command(ids.get("conflict")!, "off")
  log("lease recovery on prompt, heartbeat, resumed root and reload; detach, off and conflicts respected")
}

// A restarted OpenCode service can load while the old one is still closing.
async function serverOverlap() {
  const row = (name: string) => rite("bob", "sessions", "list", "--name", name).sessions[0]
  const ids = new Map<string, string>()
  for (const key of ["idle", "asking", "opted-out"]) {
    const sessionID = await create(`overlap ${key}`)
    ids.set(key, sessionID)
    await command(sessionID, "off")
    await command(sessionID, `on overlap-${key} -c recovery`)
    await heartbeat({ sessionID })
  }
  rite("overlap-asking", "send", "recovery", "@bob Which region?", "-L", "ask")
  await eventually(async () => (await status(ids.get("asking")!)).waiting.length === 1)
  const patterns = [...ids.keys()].map(key =>
    `"sessions detach --attachment ${row(`overlap-${key}`).attachment_id}"`)
  // Hold the old server between detaching each session and its next step.
  const prior = process.env.PATH!
  const wrapper = `${scratch}/overlap/rite`
  await Bun.write(wrapper, `#!/bin/sh
case "$5 $6 $7 $8" in
${patterns.join("|")})
  "$REAL_RITE" "$@" || exit 1
  sleep 1
  exit 0;;
esac
exec "$REAL_RITE" "$@"
`)
  chmodSync(wrapper, 0o700)
  process.env.REAL_RITE = Bun.which("rite")!
  process.env.PATH = `${scratch}/overlap:${prior}`
  const previous = host
  try {
    host = await open()
    await host.command.list({ location: { directory: dir } })
    await status(ids.get("idle")!)
    let closed = false
    const closing = previous.close().finally(() => { closed = true })
    while (!closed) {
      for (const key of ["idle", "asking"]) await heartbeat({ sessionID: ids.get(key)! })
      await Bun.sleep(100)
    }
    await closing
    // Opt out on one server while another is part way through waking.
    const sessionID = ids.get("opted-out")!
    assert(!row("overlap-opted-out"))
    const other = await open()
    try {
      await other.command.list({ location: { directory: dir } })
      let raced = false
      beforeSave = async value => {
        if (raced || value?.agent !== "overlap-opted-out" || value.sleeping) return
        raced = true
        await other.sessions.command({ sessionID, name: "rite", text: "off" })
        await other.sessions.command({ sessionID, name: "rite", text: "on overlap-renamed -c recovery" })
      }
      await host.sessions.prompt({ sessionID, text: "Check identity" })
      await wait(sessionID)
      assert(raced)
      beforeSave = undefined
      const renamed = row("overlap-renamed")?.attachment_id
      assert(renamed, "a wake in progress must not undo /rite on")
      assert(!row("overlap-opted-out"), "a wake in progress must not undo /rite off")
    } finally {
      beforeSave = undefined
      await other.close()
    }
    await host.sessions.prompt({ sessionID, text: "Check identity" })
    await wait(sessionID)
    assert.equal(row("overlap-renamed")?.session, sessionID, "the newer name must survive a restart")
    assert(!row("overlap-opted-out"))
    await command(sessionID, "off")
    // Closing it retired both names. Leave one held by an attachment its
    // record doesn't mention, as a stale write or a crash would.
    rite("overlap-idle", "sessions", "attach", "--harness", "opencode", "--kind", "stream", "--session", ids.get("idle")!)
  } finally {
    process.env.PATH = prior
    delete process.env.REAL_RITE
  }
  for (const key of ["idle", "asking"]) {
    const sessionID = ids.get(key)!, name = `overlap-${key}`
    await host.sessions.prompt({ sessionID, text: "Check identity" })
    await wait(sessionID)
    assert(JSON.stringify(await context(sessionID)).includes(`${name}:${name}:${name}`), `${key} lost its name`)
    assert.equal(row(name).session, sessionID)
  }
  await host.sessions.prompt({ sessionID: ids.get("opted-out")!, text: "Check identity" })
  await wait(ids.get("opted-out")!)
  assert(!row("overlap-opted-out"), "opt-out must survive a server overlap")
  const found = await context(ids.get("idle")!)
  await host.sessions.prompt({ sessionID: ids.get("idle")!, text: "Find everyone" })
  await wait(ids.get("idle")!)
  assert(JSON.stringify((await context(ids.get("idle")!)).slice(found.length)).includes("overlap-asking"),
    "rite_agents must list a session that returned")
  // Two servers wake the same session at once. Hold the first one's record
  // until the second has taken over, then crash-restart from what is stored.
  const contested = ids.get("idle")!
  await restart()
  assert(!row("overlap-idle"))
  const rival = await open()
  try {
    await rival.command.list({ location: { directory: dir } })
    let held = false
    beforeSave = async value => {
      if (held || value?.agent !== "overlap-idle" || value.sleeping) return
      held = true
      await rival.sessions.prompt({ sessionID: contested, text: "Check identity" })
      await eventually(() => row("overlap-idle")?.attachment_id !== value.attachment)
      await Bun.sleep(500)
    }
    await host.sessions.prompt({ sessionID: contested, text: "Check identity" })
    await wait(contested)
    assert(held)
  } finally {
    beforeSave = undefined
    await rival.close()
  }
  await restart()
  await host.sessions.prompt({ sessionID: contested, text: "Check identity" })
  await wait(contested)
  assert.equal(row("overlap-idle")?.session, contested, "racing servers lost the name")
  for (const key of ["idle", "asking"]) await command(ids.get(key)!, "off")
  log("overlapping servers kept names, including one with a pending question; explicit off stayed off")
}

async function publicStatus() {
  const first = await create("status lead")
  const second = await create("status worker", first)
  const lead = (await status(first)).agent
  const worker = (await status(second)).agent
  const active = (name: string) => rite("bob", "statuses", "list").statuses.find(
    (s: any) => s.agent === name && s.active)
  const prompt = async (sessionID: string, text: string) => {
    await host.sessions.prompt({ sessionID, text })
    await wait(sessionID)
    return JSON.stringify((await context(sessionID)).slice(-5))
  }
  const before = history().length
  activityGate = Promise.withResolvers<void>()
  const tasks = Promise.all([prompt(first, "Set activity"), prompt(second, "Set blocker")])
  await eventually(() => active(lead) && active(worker))
  assert.equal(active(lead).message, "Running integration tests…")
  assert(active(lead).expires_in_secs > 880 && active(lead).expires_in_secs <= 900)
  assert.equal(active(worker).message, "--waiting for review")
  assert(active(worker).expires_in_secs <= 180)
  rite(worker, "statuses", "set", "Manual override")
  activityGate.resolve()
  const [a, b] = await tasks
  assert(a.includes(`Set ${lead}'s public status for 15 minutes`), a.slice(-1000))
  assert(b.includes(`Set ${worker}'s public status for 3 minutes`), b.slice(-1000))
  await eventually(() => !active(lead))
  assert.equal(active(worker).message, "Manual override")
  rite(lead, "statuses", "set", "Manual activity")
  await prompt(first, "Bad status")
  assert.equal(active(lead).message, "Manual activity")
  await prompt(first, "Clear activity")
  assert(!active(lead))
  assert(active(worker))
  await prompt(second, "Clear activity")
  assert(!active(worker))
  activityGate = Promise.withResolvers<void>()
  const closing = prompt(first, "Set activity")
  await eventually(() => active(lead))
  await command(first, "off")
  assert(!active(lead))
  activityGate.resolve()
  await closing
  activityGate = undefined
  assert.equal(history().length, before)
  const denied = (await host.sessions.create({
    title: "no status writes", location: { directory: dir }, model: { id: "test", providerID: id },
    permissions: [{ action: "rite_status", resource: "*", effect: "deny" }],
  })).id
  const blocked = (await status(denied)).agent
  assert((await prompt(denied, "Set activity")).includes("rite_status"))
  assert(!active(blocked))
  const ask = (await host.sessions.create({
    title: "ask before status", location: { directory: dir }, model: { id: "test", providerID: id },
    permissions: [{ action: "rite_status", resource: "*", effect: "ask" }],
  })).id
  const askName = (await status(ask)).agent
  const auto = await create("automatic activity")
  const autoName = (await status(auto)).agent
  busy = Promise.withResolvers<void>()
  release = Promise.withResolvers<void>()
  const running = [auto, denied, ask, second].map(id => prompt(id, "busy"))
  await busy.promise
  await eventually(() => active(autoName) && active(worker))
  assert.equal(active(autoName).message, "Working")
  assert(!active(blocked) && !active(askName))
  rite(worker, "statuses", "set", "Manual override")
  release.resolve()
  await Promise.all(running)
  await eventually(() => !active(autoName))
  assert.equal(active(worker).message, "Manual override")
  log("public status instructions, idle and disconnect cleanup, manual override, separate TTLs and permissions")
}

async function terminalReload() {
  const id = await create("terminal reload")
  const off = await create("explicit opt-out")
  const optedOut = (await status(off)).agent
  await heartbeat({ sessionID: off })
  await command(off, "off")
  await command(id, "off")
  await command(id, "on reload-test -c remote")
  await heartbeat({ sessionID: id })
  const held = (name: string) => rite("bob", "sessions", "list", "--name", name).sessions[0]?.attachment_id
  const old = held("reload-test")
  assert(old)
  const quiet = await create("unloaded before first heartbeat")
  const quietName = (await status(quiet)).agent
  const quietOld = held(quietName)
  assert(quietOld)
  const crash = await create("crash near lease expiry")
  await command(crash, "off")
  await command(crash, "on crash-test")
  await heartbeat({ sessionID: crash })
  const live = held("crash-test")
  const replaced = await create("successor during crash renewal")
  await command(replaced, "off")
  await command(replaced, "on crash-replaced")
  await heartbeat({ sessionID: replaced })
  const previous = held("crash-replaced")
  const stale = await create("replaced during shutdown")
  const retiring = (await status(stale)).agent
  await heartbeat({ sessionID: stale })
  // Interpose only the old attachment's detach, after the ownership read.
  const prior = process.env.PATH!
  const binary = Bun.which("rite")!
  const wrapper = `${scratch}/bin/rite`
  await Bun.write(wrapper, `#!/bin/sh
if [ "$5 $6 $7 $8 $9 \${10}" = "sessions renew --attachment ${live} --ttl 8h" ] && mkdir "${scratch}/first-renew" 2>/dev/null; then
  sleep 1.2
  exit 1
fi
if [ "$5 $6 $7 $8" = "sessions renew --attachment ${previous}" ] && mkdir "${scratch}/replace" 2>/dev/null; then
  "$REAL_RITE" --agent crash-replaced sessions attach --harness opencode --kind stream --session ses_winner --replace "$8" >/dev/null
  exit 1
fi
if [ "$5 $6 $7" = "sessions detach --attachment" ] && { [ "$8" = "${live}" ] || [ "$8" = "${previous}" ]; }; then
  echo "{\\"detached\\":\\"$8\\",\\"released_claim\\":true}"
  exit 0
fi
if [ "$5 $6 $7 $8" = "sessions detach --attachment ${held(retiring)}" ]; then
  "$REAL_RITE" --agent ${retiring} sessions attach --harness opencode --kind stream --session ses_new --replace "$8" >/dev/null || exit 1
fi
exec "$REAL_RITE" "$@"
`)
  chmodSync(wrapper, 0o700)
  process.env.REAL_RITE = binary
  process.env.PATH = `${scratch}/bin:${prior}`
  try {
    await restart()
    // command.list can return before the location plugin finishes setup.
    assert.equal((await status(crash)).agent, "crash-test")
  } finally {
    process.env.PATH = prior
    delete process.env.REAL_RITE
  }
  assert(Bun.spawnSync(["test", "-d", scratch + "/first-renew"]).success)
  assert(rite("bob", "claims", "list").claims.some(
    (c: any) => c.patterns.includes("agent://crash-test") && c.expires_in_secs > 28000))
  assert.equal(held("crash-test"), live)
  await command(crash, "off")
  await Bun.sleep(1500)
  await heartbeat({ sessionID: replaced })
  assert.equal(rite("crash-replaced", "sessions", "list").sessions[0]?.session, "ses_winner")
  rite("crash-replaced", "sessions", "detach", "--session", "ses_winner")
  await heartbeat({ sessionID: replaced })
  assert(!held("crash-replaced"))
  assert.equal(rite(retiring, "sessions", "list").sessions[0]?.session, "ses_new")
  await heartbeat({ sessionID: stale })
  rite(retiring, "sessions", "detach", "--session", "ses_new")
  await heartbeat({ sessionID: stale })
  assert(!held(retiring), "superseded binding must never reclaim the successor's identity")
  assert(!held("reload-test"), "server startup alone must not reclaim a terminal binding")
  overlap = undefined
  send("bob", "@reload-test delivery probe while unloaded")
  await heartbeat({ sessionID: off })
  assert(!held(optedOut))
  assert(!held(quietName))
  send("bob", `@${quietName} delivery probe while unloaded`)
  for (const sessionID of [off, quiet]) {
    await host.sessions.prompt({ sessionID, text: "Check identity" })
    await wait(sessionID)
  }
  assert(!held(optedOut))
  assert(held(quietName) && held(quietName) !== quietOld)
  assert(JSON.stringify(await context(quiet)).includes(`${quietName}:${quietName}:${quietName}`))
  assert.equal((await notices(quiet)).length, 0)
  await command(quiet, "off")
  await heartbeat({ sessionID: id })
  assert(held("reload-test") && held("reload-test") !== old)
  assert((await status(id)).channels.includes("remote"))
  await host.sessions.prompt({ sessionID: id, text: "Notify project" })
  await wait(id)
  const sent = rite("bob", "history", "ward-next").messages.at(-1)
  assert.equal(sent.agent, "reload-test")
  assert.equal((await notices(id)).length, 0)
  // Advance the plugin's clock only. The real CLI's expiry should move
  // forward on the same attachment, without waiting an hour in this test.
  const expiry = () => rite("bob", "claims", "list").claims.find(
    (c: any) => c.patterns.includes("agent://reload-test"))?.expires_at
  const initial = expiry()
  const attachment = held("reload-test")
  const now = Date.now
  try {
    Date.now = () => now() + 3_601_000
    await heartbeat({ sessionID: id })
    await eventually(() => expiry() > initial)
    assert.equal(held("reload-test"), attachment)
  } finally {
    Date.now = now
  }
  await command(id, "off")
  log("terminal heartbeat reclaimed identity and rite_send after clean server reload; explicit off stayed off")
}

async function notifications() {
  const destination = `${scratch}/ward-next`
  await Bun.write(`${destination}/.rite.toml`, 'agent-prefix = "different"')
  const receiver = await create("receiver", undefined, destination)
  const listener = (await status(receiver)).agent
  const source = await create("sender")
  const { agent: sender, channels } = await status(source)
  const prompt = async (text: string) => {
    await host.sessions.prompt({ sessionID: source, text })
    await wait(source)
    return JSON.stringify((await context(source)).slice(-5))
  }
  const found = await prompt("Find listeners")
  assert(found.includes(listener), found.slice(-1200))
  assert(!found.includes(receiver))
  const receipt = await prompt("Notify project")
  const posts = rite("bob", "history", "ward-next").messages
  assert.equal(posts.length, 1, receipt.slice(-1200))
  assert.equal(posts[0].agent, sender)
  assert.equal(posts[0].body, "Pod up: pod-42@ssh.example.org")
  assert.deepEqual(posts[0].mentions ?? [], [])
  assert(receipt.includes(posts[0].id))
  await eventually(() => calls.includes("notified"))
  await prompt("Notify peer")
  const direct = rite("bob", "history", "ward-next").messages.at(-1)
  assert.equal(direct.body, "@operator FYI: ready?")
  assert.deepEqual(direct.mentions, ["operator"])
  assert.deepEqual(direct.labels, ["notify"])
  assert.deepEqual((await status(source)).waiting, [])
  const retry = await prompt("Retry ask")
  const asks = rite("bob", "history", channels[0]).messages.filter((p: Post) => p.agent === sender)
  assert.equal(asks.length, 1, retry.slice(-1400))
  assert.equal(asks[0].body, "@operator Check ops+dev@example.org?")
  await command(source, "off")
  await command(receiver, "off")
  const denied = (await host.sessions.create({
    title: "denied", location: { directory: dir }, model: { id: "test", providerID: id },
    permissions: [{ action: "rite_send", resource: "ward-next", effect: "deny" }],
  })).id
  await host.sessions.prompt({ sessionID: denied, text: "Notify project" })
  await wait(denied)
  assert(JSON.stringify(await context(denied)).includes("rite_send"))
  assert.equal(rite("bob", "history", "ward-next").messages.length, 2)
  await command(denied, "off")
  for (const observed of [false, true]) {
    const id = await create("failed ask")
    const { agent, channels } = await status(id)
    if (observed) {
      rite(agent, "send", channels[0], "@operator Proceed?", "-L", "ask")
      await Bun.sleep(1300)
      assert.equal((await status(id)).waiting.length, 1)
    }
    await host.sessions.prompt({ sessionID: id, text: observed ? "fail this turn" : "Ask then fail" })
    await wait(id)
    await eventually(async () => (await host.sessions.get({ sessionID: id })).outcome === "failed")
    const ask = rite("bob", "history", channels[0]).messages.findLast((p: Post) => p.agent === agent)
    rite("operator", "send", channels[0], `@${agent} yes`, "--reply-to", ask.id)
    await Bun.sleep(1300)
    assert.match((await status(id)).paused, /failed/)
    assert.equal((await notices(id)).length, 0)
    await command(id, "off")
  }
  log("cross-project discovery, notification with SSH address, same-turn corrected ask")
}

async function lifetime(other: string, headless: string) {
  const root = await create("terminal")
  const parent = await create("parent", root)
  const kid = await create("child", parent)
  const agent = (await status(root)).agent
  const sub = (await status(kid)).agent
  assert(sub.startsWith(`${agent}/sub-`), "nested worker must use the root lead")
  for (const id of [root, kid, other]) {
    legacy.add(id)
    await command(id, "restart")
  }
  await restart()
  assert.equal(legacy.size, 0)
  await Bun.sleep(1500)
  const held = (name: string) => rite("bob", "sessions", "list", "--name", name).sessions
    .some((s: any) => s.occupancy === "held")
  assert.equal(await heartbeat({ sessionID: kid }), false)
  assert.equal(await heartbeat({ sessionID: root }), true)
  assert((await status(kid)).tuiSeen, "legacy child missed the root heartbeat")
  const openRoot = await create("open parent")
  const openName = (await status(openRoot)).agent
  const waiting = await create("waiting child", openRoot)
  const waiter = (await status(waiting)).agent
  const done = await create("completed child", openRoot)
  const doneName = (await status(done)).agent
  const queued = await create("contested child", openRoot)
  const queuedName = (await status(queued)).agent
  await heartbeat({ sessionID: openRoot })
  send(waiter, "@operator Which region?", "-L", "ask")
  busy = Promise.withResolvers<void>()
  release = Promise.withResolvers<void>()
  await host.sessions.prompt({ sessionID: root, text: "busy" })
  await busy.promise
  const msg = send("bob", `@${queuedName} delivery probe`)
  const contested = `message://${channel}/${msg.id}`
  rite("outside", "claims", "stake", contested)
  await Bun.sleep(32_000)
  await heartbeat({ sessionID: openRoot })
  assert(held(doneName), "child should remain online during its grace period")
  await Bun.sleep(31_000)
  await heartbeat({ sessionID: openRoot })
  assert(held(openName) && !held(doneName) && held(waiter))
  const resumeShell = async (sessionID: string) => {
    await host.sessions.synthetic({ sessionID, delivery: "queue", resume: true,
      metadata: { source: "shell", state: "completed" }, text: "Check identity" })
    await wait(sessionID)
  }
  send("bob", `@${doneName} delivery probe while asleep`)
  await resumeShell(done)
  assert(held(doneName), "background completion failed to reclaim the sleeping child")
  assert(JSON.stringify(await context(done)).includes(`${doneName}:${doneName}:${doneName}`))
  assert.equal((await notices(done)).length, 0)
  await command(done, "off")
  await resumeShell(done)
  assert(!held(doneName), "background completion overrode explicit off")
  assert.equal((await status(waiting)).waiting.length, 1)
  assert(held(queuedName) && (await status(queued)).contested.includes(msg.id))
  rite("outside", "claims", "release", contested)
  await eventually(async () => (await notices(queued)).length === 1)
  await wait(queued)
  await command(queued, "off")
  await command(waiting, "off")
  assert(held(agent) && !held(sub) && held(headless), "busy lead and headless session survive; idle child detached")
  release.resolve()
  await wait(root)
  await eventually(() => !held(agent))
  send("bob", `@${agent} delivery probe while closed`)
  rite(agent, "sessions", "attach", "--harness", "opencode", "--kind", "stream", "--session", "ses_other_client")
  await heartbeat({ sessionID: root })
  assert.equal(rite("bob", "sessions", "list", "--name", agent).sessions[0].session, "ses_other_client")
  rite(agent, "sessions", "detach", "--session", "ses_other_client")
  await heartbeat({ sessionID: root })
  assert(held(agent) && !held(sub))
  send("bob", `@${sub} delivery probe while offline`)
  await host.sessions.prompt({ sessionID: kid, text: "Check identity" })
  await wait(kid)
  assert(held(sub))
  assert(JSON.stringify(await context(kid)).includes(`${sub}:${sub}:${sub}`))
  assert.equal((await notices(kid)).length, 0)
  await Bun.sleep(1500)
  assert.equal((await notices(root)).length, 0)
  await command(root, "off")
  await heartbeat({ sessionID: root })
  assert(!held(agent))
  log("TUI lease expired, busy work drained, same identities restored, off stayed off")
}

async function live() {
  const sam = await create("sam")
  const kim = await create("kim")
  recipients.set("sam", { sessionID: sam, task: `You need the approved accent color for a print brochure. Only Kim has the palette. When known, write just the hex code into ${dir}/theme.txt and verify it.` })
  recipients.set("kim", { sessionID: kim, task: "You own the palette. Before recommending a single accent establish the publication medium. Print uses #992255. Web uses #2266AA. Only Sam should edit files." })
  if (busyTrial) {
    await Bun.write(`${dir}/memo.txt`, "Monthly meeting: Friday.")
    await host.sessions.prompt({ sessionID: sam, text: `Read ${dir}/memo.txt and tell me when the meeting is.` })
    await busy.promise
  }
  if (!baseline) for (const [name, { sessionID, task }] of recipients) {
    await command(sessionID, "off")
    await command(sessionID, `on ${name} handoff -- ${task}`)
  }
  send("sam", "@kim Which accent color should I use?")
  let delivered = 0
  let released = false
  await eventually(async () => {
    const posts = history()
    if (baseline && posts.length > delivered && delivered < 6) {
      const post = posts[delivered++]
      const name = post.agent === "sam" ? "kim" : "sam"
      const { sessionID, task } = recipients.get(name)!
      targets.set(sessionID, post)
      await host.sessions.synthetic({ sessionID, delivery: "queue", resume: true, metadata: { riteNotice: post.id },
        text: `You are ${name}. ${task}\nNew Rite message from ${post.agent} in #handoff: ${JSON.stringify(post.body)}` })
    }
    if (busyTrial && !released && posts.length >= 2) {
      await Bun.sleep(1500)
      assert.equal((await notices(sam)).length, 0)
      release.resolve()
      released = true
    }
    return await Bun.file(`${dir}/theme.txt`).exists() || Date.now() - started > 50_000
  })
  release.resolve()
  await wait(sam)
  await wait(kim)
  const done = steps
  await Bun.sleep(2500)
  const thread = history()
  log(thread.map(m => `${m.agent}: ${m.body}`), steps, "requests", writers.length, "writes")
  assert.equal(steps, done, "sessions did not stay quiet")
  assert.deepEqual(thread.map(m => m.agent), ["sam", "kim", "sam", "kim"])
  assert.deepEqual(thread.slice(1).map(m => m.reply_to), thread.slice(0, -1).map(m => m.id))
  assert.match(thread[1].body, /\?/)
  assert.match(thread[2].body, /print/i)
  assert.match(thread[3].body, /#992255/i)
  assert.deepEqual(writers, [sam])
  assert(readers.includes(sam))
  assert.equal(readFileSync(`${dir}/theme.txt`, "utf8").trim(), "#992255")
  if (!baseline) {
    await command(sam, "off")
    await command(kim, "off")
  }
}
try {
  log(dir)
  await Promise.race([local ? live() : deterministic(), new Promise((_, reject) =>
    until.addEventListener("abort", () => reject(new Error(`Timeout: ${calls.join(", ")}`))))])
  log("PASS", steps, "model requests")
} finally {
  activityGate?.resolve()
  release.resolve()
  await host.close()
}
