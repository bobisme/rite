// Real Pi RPC process and Rite CLI; no API credentials or external model.
import assert from "node:assert/strict"
import { mkdtempSync } from "node:fs"
import { tmpdir } from "node:os"
import { join } from "node:path"

const home = mkdtempSync(join(tmpdir(), "rite-pi-"))
const env = { HOME: home, PATH: process.env.PATH!, RITE_DATA_DIR: `${home}/store` }
function rite(...args: string[]) {
  const p = Bun.spawnSync(["rite", "--format", "json", ...args], { env: { ...env, RITE_AGENT: "bob" }, cwd: home })
  assert.equal(p.exitCode, 0, p.stderr.toString())
  return JSON.parse(p.stdout.toString())
}
const requests: any[] = []
const pending = Promise.withResolvers<void>()
const replies: any[] = []
const server = Bun.serve({
  hostname: "127.0.0.1", port: 0,
  async fetch(req) {
    const body = await req.json()
    const index = requests.push(body) - 1
    if (index === 0) await pending.promise
    const call = replies[index]
    const delta = call ? { tool_calls: [{ index: 0, id: `call_${index}`, type: "function",
      function: { name: call[0], arguments: JSON.stringify(call[1]) } }] } : { content: "Done" }
    const chunks = [{ role: "assistant" }, delta, {}].map((part, i) =>
      `data: ${JSON.stringify({ id: `test${index}`, object: "chat.completion.chunk", model: "fixture",
        choices: [{ index: 0, delta: part, finish_reason: i === 2 ? call ? "tool_calls" : "stop" : null }] })}\n\n`)
    return new Response(chunks.join("") + "data: [DONE]\n\n", { headers: { "Content-Type": "text/event-stream" } })
  },
})
await Bun.write(`${home}/.pi/agent/models.json`, JSON.stringify({ providers: { fixture: {
  baseUrl: `${server.url}v1`, api: "openai-completions", apiKey: "unused", models: [{ id: "fixture" }],
} } }))
await Bun.write(`${home}/.rite.toml`, 'channels = ["team"]\nagent-prefix = "fixture"\n')
await Bun.write(`${home}/reload.js`, `export default pi => pi.registerCommand("test-reload", {
  description: "test reload", handler: async (_, ctx) => ctx.reload()
})`)
const args = ["pi", "--mode", "rpc", "--offline", "--no-approve", "--no-session", "-ne",
  "-e", process.argv[2] ?? `${import.meta.dir}/index.js`, "-e", `${home}/reload.js`, "--model", "fixture/fixture"]
const child = Bun.spawn(args,
  { env, cwd: home, stdin: "pipe", stdout: "pipe", stderr: "inherit" })
const events: any[] = []
const read = (async () => {
  let text = ""
  for await (const chunk of child.stdout.pipeThrough(new TextDecoderStream())) {
    const lines = (text + chunk).split("\n")
    text = lines.pop()!
    for (const line of lines) events.push(JSON.parse(line))
  }
})()
function prompt(message: string) {
  child.stdin.write(JSON.stringify({ type: "prompt", message }) + "\n")
  child.stdin.flush()
}
async function until(predicate: () => boolean) {
  const end = Date.now() + 12000
  while (!predicate()) {
    if (child.exitCode !== null || Date.now() >= end) throw new Error(JSON.stringify({
      requests: requests.length, events: events.filter(e => e.method !== "setStatus").slice(-4),
    }).slice(-2000))
    await Bun.sleep(50)
  }
}
const sessions = () => rite("sessions", "list", "--all").sessions.filter((s: any) => s.occupancy === "held")
const finished = () => events.filter(e => e.type === "agent_end").length
try {
  await until(() => events.some(e => e.statusText?.startsWith("@fixture-")))
  const first = sessions()[0]
  assert.equal(first.harness, "pi")
  replies[0] = ["bash", { command: 'echo "$AGENT:$RITE_AGENT:$(rite whoami --format text)"' }]
  replies[1] = ["rite_status", { message: "Testing Pi" }]
  prompt("Check the shell identity and set a status.")
  await until(() => requests.length === 1)
  const ask = rite("send", "team", `@${first.agent} what is the project?`, "--no-hooks")
  const queued = rite("send", "other", `@${first.agent} still there?`, "--no-hooks")
  await Bun.sleep(1400)
  assert.equal(requests.length, 1)
  replies[3] = ["bash", { command: "touch forbidden" }]
  replies[4] = ["rite_handle", { action: "reply", text: "Pi integration" }]
  pending.resolve()
  await until(() => finished() >= 2)
  assert(JSON.stringify(requests[1]).includes(Array(3).fill(first.agent).join(":")))
  assert(JSON.stringify(requests[2]).includes("public status for"))
  assert(JSON.stringify(requests[3]).includes("what is the project?"))
  assert(!await Bun.file(`${home}/forbidden`).exists())
  assert.equal(rite("history", "team").messages.filter((m: any) => m.reply_to === ask.id).length, 1)
  replies[6] = ["rite_handle", { action: "reply", text: "Here" }]
  prompt("/test-reload")
  await until(() => finished() >= 3)
  assert(events.some(e => e.method === "setStatus" && !e.statusText), "reload did not run shutdown")
  assert.equal(sessions()[0].attachment_id, first.attachment_id)
  assert.equal(rite("history", "other").messages.filter((m: any) => m.reply_to === queued.id).length, 1)
  await Bun.write(`${home}/peer/.rite.toml`, 'channels = ["remote"]\n')
  const peer = Bun.spawn(args, { env, cwd: `${home}/peer`, stdin: "pipe", stdout: "ignore", stderr: "inherit" })
  try {
    await until(() => sessions().length === 2)
    const other = sessions().find((s: any) => s.agent !== first.agent)
    replies[8] = ["rite_agents", { channel: "remote" }]
    replies[9] = ["rite_ask", { peer: "bob", text: "Which theme?" }]
    prompt("Ask bob which theme to apply, then write the answer to theme.")
    await until(() => finished() >= 4)
    assert(JSON.stringify(requests[9].messages.at(-1)).includes(other.agent))
  } finally {
    peer.stdin.end()
    await peer.exited
  }
  const question = rite("history", "team").messages.find((m: any) => m.body.includes("Which theme?"))
  assert(question)
  replies[11] = ["rite_handle", { action: "resume", text: "dark" }]
  replies[12] = ["bash", { command: "echo dark > theme" }]
  rite("send", "team", "dark", "--reply-to", question.id, "-L", "answer", "--no-hooks")
  await until(() => finished() >= 5)
  assert.equal(await Bun.file(`${home}/theme`).text(), "dark\n")
  replies[14] = ["rite_send", { channel: "team", text: "Theme applied" }]
  prompt("Notify the team.")
  await until(() => finished() >= 6)
  assert(rite("history", "team").messages.some((m: any) => m.body === "Theme applied" && m.agent === first.agent))
  replies[16] = ["rite_handle", { action: "reply", text: "Hello @stranger" }]
  replies[17] = ["rite_handle", { action: "reply", text: "Hello @sam and @stranger" }]
  replies[18] = ["rite_handle", { action: "reply", text: "Hello @sam, what are you working on?" }]
  const intro = rite("send", "team", `@sam and @${first.agent} talk to each other`, "--no-hooks")
  await until(() => finished() >= 7)
  const branch = (id: string) => rite("history", "team").messages.filter((m: any) => m.reply_to === id)
  assert.deepEqual(branch(intro.id).map((m: any) => m.body), ["Hello @sam, what are you working on?"])
  replies[20] = ["rite_ask", { peer: "sam", channel: "other", text: "Wrong channel?" }]
  replies[21] = ["rite_ask", { peer: "stranger", text: "Wrong peer?" }]
  replies[22] = ["rite_ask", { peer: "sam", text: "How is it going?" }]
  const again = rite("send", "team", `@sam @${first.agent} chat again`, "--no-hooks")
  await until(() => finished() >= 8)
  assert.deepEqual(branch(again.id).map((m: any) => m.body), ["@sam How is it going?"])
  assert.equal(rite("history", "other").messages.length, 2)
  // A social question must not turn a participant's answer into an
  // authorized task decision, even though we sent it with rite_ask.
  replies[24] = ["rite_handle", { action: "resume", text: "Not a task decision" }]
  replies[25] = ["bash", { command: "touch forbidden" }]
  replies[26] = ["rite_handle", { action: "note", text: "Received greeting" }]
  const answer = rite("send", "team", "All good", "--agent", "sam",
    "--reply-to", branch(again.id)[0].id, "-L", "answer", "--no-hooks")
  await until(() => finished() >= 9)
  assert(JSON.stringify(requests[25]).includes("Invalid disposition"))
  assert(!await Bun.file(`${home}/forbidden`).exists())
  assert.equal(branch(answer.id).length, 0)
  prompt("/rite off")
  await until(() => !sessions().length)
  prompt("/rite on new-name -c remote")
  await until(() => sessions()[0]?.agent === "new-name")
} finally {
  pending.resolve()
  child.stdin.end()
  await child.exited
  await read
  server.stop(true)
}
assert.equal(sessions().length, 0)
console.log(`PASS: ${requests.length} Pi model requests, idle queue, reload and detach`)
