// OpenCode 2.5.1 harness experiment, not an installed plugin. Run as in README.md.
import assert from "node:assert/strict"
import { mkdtempSync, readFileSync, writeFileSync } from "node:fs"
import { OpenCode } from "@opencode/sdk"
import { Model, Plugin, Provider } from "@opencode/plugin"

assert.equal(process.env.HOME, process.cwd(), "Run in a fresh scratch HOME")
const scratch = mkdtempSync(`${process.cwd()}/trial-`)
const env = { PATH: process.env.PATH, HOME: process.cwd(), RITE_DATA_DIR: `${scratch}/bus` }
const reader = process.env.RITE_PROBE_READER
assert(!reader || reader === "legacy" || reader === "modern")
const baseline = process.env.RITE_PROBE_BASELINE === "1"
const roles = {
  alice: `You are Alice. You asked Bob which wire format to use for a ${reader || "legacy"} reader. ` +
    "Only Bob has the compatibility table. Once you know, apply the format locally.",
  bob: "You are Bob. Recommend a single wire format only after establishing the client's reader. " +
    "Legacy readers need v1; modern readers need v2.",
}
const channel = "pilot"
type Post = { id: string; agent: string; body: string; mentions?: string[]; reply_to?: string; meta?: unknown }
type Turn = { action: "reply" | "apply" | "blocked"; text: string }
type Pending = { agent: keyof typeof roles; id: string; kind: "message" | "overdue" | "late" }
const sessions = new Map<string, string>()
const pending = new Map<string, Pending>()
const handled: (Turn & { id: string })[] = []
const deadline = AbortSignal.timeout(reader ? 120_000 : 20_000)

function actions(item: Pending) {
  if (item.kind === "overdue") return ["blocked"]
  return item.agent === "alice" ? ["reply", "apply"] : ["reply"]
}

function rite(agent: string, ...args: string[]) {
  const proc = Bun.spawnSync(["rite", "--agent", agent, "--format", "json", ...args], { env })
  assert.equal(proc.exitCode, 0, proc.stderr.toString())
  return JSON.parse(proc.stdout.toString())
}

// Optional one-step predictions against a local model. The fixture supplies
// only the experiment's tool, never a shell, file tools, or a real store.
async function predict(messages: any[], tool: any): Promise<Turn | undefined> {
  const response = await fetch("http://127.0.0.1:11434/api/chat", {
    method: "POST", signal: deadline, redirect: "error",
    headers: { "Content-Type": "application/json" },
    body: JSON.stringify({
      model: "qwen3.5:9b", stream: false, think: false, tools: [tool],
      options: { temperature: 0, num_ctx: 8192, num_predict: 256 },
      messages: messages.map(m => ({
        role: m.role, content: m.content ?? "",
        tool_calls: m.tool_calls?.map((call: any) => ({
          function: { name: call.function.name, arguments: JSON.parse(call.function.arguments) },
        })),
      })),
    }),
  })
  if (!response.ok) throw new Error(await response.text())
  const { message } = await response.json()
  if (!message.tool_calls?.length) {
    console.log("Prose only:", message.content)
    return
  }
  assert.equal(message.tool_calls.length, 1)
  const call = message.tool_calls[0].function
  assert.equal(call.name, "rite_handle")
  return call.arguments
}

// The unrelated busy turn and post-tool stops are controlled in both modes.
const busy = Promise.withResolvers<void>()
const finishWork = Promise.withResolvers<void>()
const request = "@bob Which wire format should I use?"
const clarify = "Which client?"
const detail = "The legacy reader."
const answer = "Use v1."
const calls: string[] = []
async function fixture(input: RequestInfo | URL, init?: RequestInit) {
  const req = new Request(input, init)
  if (req.url !== "http://fixture.invalid/v1/chat/completions") return new Response(null, { status: 404 })
  const { messages, tools } = await req.json()
  const last = messages.at(-1)
  const content = last.content ?? ""
  let turn: Turn | undefined
  if (last.role === "tool") {
    calls.push("after tool")
  } else if (content.includes("anchor=")) {
    const tool = tools.find((tool: any) => tool.function.name === "rite_handle")
    assert(tool)
    if (reader) {
      turn = await predict(messages, tool)
    } else if (content.includes("OVERDUE")) {
      turn = { action: "blocked", text: "Waiting for the release window decision" }
    } else if (content.includes("LATE ANSWER")) {
      turn = { action: "apply", text: "closed" }
    } else {
      // Match the new item, not the quoted parent.
      const { body } = JSON.parse(content.split(" Data: ").at(-1))
      if (body === request && !content.startsWith("REMINDER")) {
        calls.push("forgot to reply") // Deliberately finish without using the tool.
      } else if (body === request) {
        turn = { action: "reply", text: clarify }
      } else if (body === clarify) {
        turn = { action: "reply", text: detail }
      } else if (body === detail) {
        turn = { action: "reply", text: answer }
      } else if (body === answer) {
        turn = { action: "apply", text: "v1" }
      }
    }
  } else if (content.includes("unrelated work")) {
    calls.push("busy")
    busy.resolve()
    await finishWork.promise
    calls.push("finished work")
  }
  calls.push(turn?.action ?? "stop")
  const delta = turn ? {
    role: "assistant",
    tool_calls: [{ index: 0, id: `call_${calls.length}`, type: "function",
      function: { name: "rite_handle", arguments: JSON.stringify(turn) } }],
  } : { role: "assistant", content: "Finished this turn." }
  function chunk(delta: object, finish_reason: string | null) {
    const data = { id: "fixture", object: "chat.completion.chunk", created: 1, model: "script",
      choices: [{ index: 0, delta, finish_reason }] }
    return `data: ${JSON.stringify(data)}\n\n`
  }
  const stream = chunk(delta, null) + chunk({}, turn ? "tool_calls" : "stop") + "data: [DONE]\n\n"
  return new Response(stream, { headers: { "Content-Type": "text/event-stream" } })
}

const providerID = Provider.ID.make("fixture")
const plugin = Plugin.define({
  id: "rite-loop-probe",
  async setup(ctx) {
    await ctx.provider.transform(editor => editor.add({
      info: { ...Provider.Info.empty(providerID), activation: "enabled",
        package: "@opencode/ai/providers/openai-compatible",
        settings: { baseURL: "http://fixture.invalid/v1", apiKey: "unused" } },
      models: [Model.Info.default(providerID, Model.ID.make("script"))],
    }))
    await ctx.session.hook("context", event => {
      const item = pending.get(event.sessionID)
      if (!item) return
      if (item.kind === "message") event.system.push({ type: "text", text: roles[item.agent] })
      const tool = event.tools.rite_handle
      if (item.kind === "late") tool.description =
        "reply asks the peer for clarification. apply records the window state locally (text: open or closed)."
      if (!baseline) {
        tool.input = { ...tool.input, properties: {
          action: { type: "string", enum: actions(item) }, text: { type: "string" },
        } }
      }
    })
    await ctx.tool.transform(editor => editor.add({
      name: "rite_handle",
      description: "Handle the current Rite item. reply sends text to the peer, automatically threaded. " +
        "apply sets the local wire format (text: v1 or v2) silently. blocked records why an overdue ask is blocked locally.",
      options: { codemode: false },
      input: {
        type: "object", required: ["action", "text"], additionalProperties: false,
        properties: { action: { type: "string", enum: ["reply", "apply", "blocked"] },
          text: { type: "string" } },
      },
      async execute(input, { sessionID }) {
        const turn = input as Turn
        const item = pending.get(sessionID)
        assert(item && actions(item).includes(turn.action))
        const { agent, id } = item
        assert(turn.text.trim().length > 0)
        if (turn.action === "reply") {
          rite(agent, "send", channel, "--reply-to", id, "--", turn.text)
        } else if (turn.action === "apply") {
          const late = item.kind === "late"
          assert.match(turn.text, late ? /^(open|closed)$/ : /^v[12]$/)
          writeFileSync(`${scratch}/${late ? "window" : "format"}`, turn.text, { flag: "wx" })
        }
        pending.delete(sessionID)
        handled.push({ ...turn, id })
        return { content: "Handled" }
      },
    }))
  },
})

const open = () => OpenCode.create({
  database: { path: `${scratch}/host.sqlite` }, plugins: [plugin], fetch: fixture,
  models: { snapshot: false, fetch: false }, config: { project: false, claude: false },
})
let host = await open()
const posts = new Map<string, Post>()
let reminders = 0

async function deliver(agent: keyof typeof roles, post: Post, ask?: { peer: string; question: Post }) {
  const sessionID = sessions.get(agent)!
  assert(!pending.has(sessionID))
  const kind = !ask ? "message" : ask.question.id === post.id ? "overdue" : "late"
  pending.set(sessionID, { agent, id: post.id, kind })
  let instruction = "Rite peer message. Reply on Rite if the peer needs information, or apply the decision locally. No courtesy replies."
  if (ask && kind === "overdue") {
    instruction = `OVERDUE: Separate thread. You are ${agent}. No answer from @${ask.peer} to your question ` +
      `${JSON.stringify(post.body)}. Record the specific missing decision privately with blocked; do not resend.`
  } else if (ask) {
    assert.equal(post.agent, ask.peer)
    assert.equal(post.reply_to, ask.question.id)
    instruction = `LATE ANSWER from @${ask.peer}. Your blocked question was ${JSON.stringify(ask.question.body)}. ` +
      "If resolved, apply the window state locally. Do not send thanks."
  } else if (!baseline) {
    const parent = post.reply_to && posts.get(post.reply_to)
    instruction = `${roles[agent]}\n` +
      (parent ? `Your message: ${JSON.stringify(parent.body)}\n` : "") +
      `Incoming Rite message from ${post.agent}. If a necessary fact is missing, reply with one short ` +
      "clarifying question without guessing or recommending anything yet. " +
      (agent === "alice"
        ? "Answer questions with the facts you know. Apply a definitive recommendation locally without sending thanks."
        : "When you have the necessary facts, reply with the recommendation.")
  }
  for (const attempt of [0, 1]) {
    const notice = {
      sessionID, id: `msg_rite_${sessionID}_${post.id}_${attempt}`,
      delivery: "queue" as const, resume: true,
      text: `${attempt ? "REMINDER: still pending. " : ""}${instruction} anchor=${post.id}. Use rite_handle once.` +
        (kind === "overdue" ? "" : ` Data: ${JSON.stringify({ from: post.agent, body: post.body })}`),
    }
    await host.sessions.synthetic(notice)
    if (attempt) reminders++
    if (agent === "alice" && handled.length === 1 && !attempt) {
      assert(!calls.includes("finished work"))
      // A duplicate submission while still queued must not add another turn.
      await host.sessions.synthetic(notice)
      assert(!calls.includes("finished work"))
      finishWork.resolve()
    }
    await host.sessions.wait({ sessionID }, { signal: deadline })
    if (!pending.has(sessionID)) return notice
  }
  throw new Error(`Still pending after one reminder: ${post.id} (${calls.join(", ")})`)
}

async function conversation() {
  for (const agent of ["alice", "bob"] as const) {
    const session = await host.sessions.create({
      title: agent, location: { directory: process.cwd() }, model: { providerID, id: "script" },
    })
    sessions.set(agent, session.id)
  }
  await host.sessions.prompt({ sessionID: sessions.get("alice")!, text: "Do unrelated work" })
  await busy.promise
  rite("other", "send", channel, "Unrelated chatter")
  const root = rite("alice", "send", channel, request)
  // The initial question predates the watcher. watch replays ten records.
  // This is a bounded fixture, not a recovery strategy for production.
  const watch = Bun.spawn(["rite", "--agent", "observer", "watch", "-c", channel, "--format", "json"],
    { env, stdout: "pipe", stderr: "inherit", stdin: "ignore" })
  const stop = () => watch.kill()
  deadline.addEventListener("abort", stop)
  try {
    let buffer = ""
    for await (const chunk of watch.stdout.pipeThrough(new TextDecoderStream())) {
      const lines = (buffer + chunk).split("\n")
      buffer = lines.pop()!
      for (const line of lines) {
        const post: Post = JSON.parse(line)
        if (post.meta || posts.has(post.id)) continue
        posts.set(post.id, post)
        const parent = post.reply_to && posts.get(post.reply_to)
        for (const agent of ["alice", "bob"] as const) {
          if (agent === post.agent) continue
          if (post.mentions?.includes(agent) || (parent && parent.agent === agent)) {
            console.log(`${post.agent} → ${agent}: ${post.body}`)
            await deliver(agent, post)
          }
        }
        assert(handled.length < 4 || handled.at(-1)?.action === "apply", "Exceeded the four-message budget")
        if (handled.at(-1)?.action === "apply") {
          const thread: Post[] = rite("alice", "history", "--thread", root.id).messages
          assert.deepEqual(thread.map(m => m.agent), ["alice", "bob", "alice", "bob"])
          assert.match(thread[2].body.toLowerCase(), new RegExp(reader || "legacy"))
          const expected = reader === "modern" ? "v2" : "v1"
          assert(thread[3].body.includes(expected))
          assert.equal(readFileSync(`${scratch}/format`, "utf8"), expected)
          assert.deepEqual(thread.slice(1).map(m => m.reply_to), thread.slice(0, -1).map(m => m.id))
          assert(thread.slice(1).every(m => !m.mentions?.length))
          assert.deepEqual(handled.map(t => t.id), thread.map(m => m.id))
          if (!reader) assert.equal(reminders, 1)
          assert.equal(pending.size, 0)
          assert(calls.includes("finished work"))
          let count = 0
          for (const sessionID of sessions.values()) {
            const context = await host.sessions.context({ sessionID })
            assert.equal(context.at(-1)?.type, "idle")
            count += context.filter(m => m.type === "synthetic").length
          }
          assert.equal(count, 4 + reminders)
          console.log(`PASS: busy turn finished, ${reminders} reminders, three bare replies, applied ${expected}, both idle`)
          return
        }
      }
    }
    throw new Error("Watcher stopped before completion")
  } finally {
    deadline.removeEventListener("abort", stop)
    stop()
    await watch.exited
  }
}

async function waitForAnswer(id: string, peer: string) {
  const wait = Bun.spawn(["rite", "--agent", "alice", "--format", "json", "wait",
    "--reply-to", id, "--from", peer, "-c", channel, "-t", "1"],
    { env, stdout: "pipe", stderr: "inherit", stdin: "ignore" })
  const status = await new Response(wait.stdout).json()
  assert.equal(await wait.exited, status.received ? 0 : 1)
  return status
}

async function silence() {
  const peer = "owner"
  const body = `@${peer} Is the release window open?`
  const { id } = rite("alice", "send", channel, body)
  const ask = { peer, question: { id, body, agent: "alice" } }
  const status = await waitForAnswer(id, peer)
  assert.equal(status.reason, "timeout")
  const notice = await deliver("alice", ask.question, ask)
  const blocker = handled.at(-1)!
  assert.equal(blocker.id, id)
  assert.equal(blocker.action, "blocked")
  assert.match(blocker.text, /release|window/i)
  assert.doesNotMatch(blocker.text, /bob|wire format|reader/i)
  console.log(`PASS: unanswered ask to @${peer} → private blocker: ${blocker.text}`)

  // Close and reopen the embedded host with its database, then submit the
  // same notice again as if we had lost the admission acknowledgement.
  await host.close()
  const late = rite(peer, "send", channel, "No, the window is closed.", "--reply-to", id)
  for (let i = 0; i < 12; i++) rite("other", "send", channel, `Chatter ${i}`)
  host = await open()
  const before = calls.length
  await host.sessions.synthetic(notice)
  await host.sessions.wait({ sessionID: notice.sessionID }, { signal: deadline })
  const context = await host.sessions.context({ sessionID: notice.sessionID })
  assert.equal(context.filter(m => m.id === notice.id).length, 1)
  assert.equal(calls.length, before, "Replay generated an extra model request")
  console.log("PASS: same notice after host restart, no extra model request")

  // The observer is gone and the answer is outside watch's ten-message tail.
  const { message } = await waitForAnswer(id, peer)
  assert.equal(message.id, late.id)
  assert(!message.mentions?.length)
  await deliver("alice", message, ask)
  assert.equal(readFileSync(`${scratch}/window`, "utf8"), "closed")
  assert.equal(rite("alice", "history", channel).messages.filter((m: Post) => m.body === body).length, 1)
  assert.deepEqual(rite("alice", "history", "--thread", id).messages.map((m: Post) => m.id), [id, late.id])
  console.log("PASS: recovered late answer beyond watch tail, recorded closed, no resend or thanks")
}

try {
  await Promise.race([conversation().then(silence), new Promise((_, reject) => deadline.addEventListener("abort", () =>
    reject(new Error(`Timeout: ${calls.join(", ")}`))))])
} finally {
  finishWork.resolve()
  await host.close()
}
