// Pi 1.10+. Only the host lifecycle differs; routing, receipts, claims,
// reply handling and status ownership are shared with the OpenCode plugin.
import { existsSync } from "node:fs"
import { dirname, join } from "node:path"
import { setupRite } from "../opencode/rite.js"

// /reload replaces modules in the same Pi process. Never import conversation
// authority from a session transcript (which can be forked or edited).
const reloads = globalThis[Symbol.for("rite.pi.reload")] ??= new Map()
const noticeType = "rite-notice"

function projectRoot(cwd) {
  for (let dir = cwd; dir !== dirname(dir); dir = dirname(dir)) {
    if (existsSync(join(dir, ".rite.toml")) || existsSync(join(dir, ".git"))) return dir
  }
  return cwd
}

export default function riteExtension(pi) {
  let runtime, sessionID, timer, data, closing, notice, allowed, failed, prompt, lastBadge
  const tools = {}
  const current = () => runtime?.current(sessionID)
  const report = (ctx, error) => ctx.ui.notify(`Rite: ${error.message}`, "warning")
  const badge = ctx => {
    const s = current()?.s
    const value = s ? `@${s.agent}${s.paused ? " (paused)" : ""}` : undefined
    if (value !== lastBadge) ctx.ui.setStatus("rite", value)
    lastBadge = value
  }

  pi.on("session_start", async (event, ctx) => {
    closing = false
    sessionID = ctx.sessionManager.getSessionId()
    const location = { directory: ctx.cwd, project: { directory: projectRoot(ctx.cwd) } }
    data = (event.reason === "reload" && reloads.get(sessionID)) || new Map()
    reloads.delete(sessionID)
    const storage = {
      get: key => data.get(key),
      set: (key, value) => data.set(key, structuredClone(value)),
      remove: key => data.delete(key),
      scan: ({ prefix }) => ({ entries: [...data].filter(([key]) => key.startsWith(prefix))
        .map(([key, value]) => ({ key, value })) }),
    }
    const busy = () => !ctx.isIdle() || ctx.hasPendingMessages()
    runtime = await setupRite({
      location, storage, options: {},
      session: {
        get: () => ({ id: sessionID, location, time: { busy: Number(busy()) } }),
        // Only idle bindings are handed off; no persisted Pi inbox to replay.
        context: () => [],
        synthetic(message) {
          if (message.metadata.riteStatus) {
            ctx.ui.notify(message.text.slice(message.text.indexOf(": ") + 2), "info")
            return
          }
          // A user prompt can start while the message claim is being taken.
          if (closing || busy()) throw new Error("Delivery deferred until Pi is idle")
          pi.sendMessage({ customType: noticeType, content: message.text,
            details: { id: message.id }, display: true }, { triggerTurn: true, deliverAs: "followUp" })
        },
      },
    }, true)
    runtime.registerTools({ add(tool) {
      tools[tool.name] = tool
      pi.registerTool({
        name: tool.name, label: tool.name, description: tool.description, parameters: tool.input,
        async execute(id, input, signal) {
          if (closing || !allowed?.[tool.name]) throw new Error("Rite tool unavailable in this turn")
          const result = await tool.execute(input, { sessionID, id, signal: signal ?? new AbortController().signal })
          return { content: [{ type: "text", text: result.content }], details: {} }
        },
      })
    } })
    try {
      await runtime.serial(() => runtime.start(sessionID))
    } catch (error) { report(ctx, error) }
    let lastError
    async function pump() {
      if (closing) return
      try {
        await runtime.serial(async () => {
          const c = current()
          if (!c) return
          // One-shot processes get identity and tools, never unsolicited turns.
          if (ctx.mode === "tui" || ctx.mode === "rpc") await c.tick()
        })
        lastError = undefined
        badge(ctx)
      } catch (error) {
        if (lastError !== error.message) report(ctx, error)
        lastError = error.message
      }
      if (!closing) {
        timer = setTimeout(pump, 1000)
        timer.unref()
      }
    }
    await pump()
  })

  pi.registerCommand("rite", {
    description: "Rite: status | off | on [name] [-c channel,channel] [-- private task context]",
    async handler(args, ctx) {
      const text = args.trim() || "status"
      if (!runtime || closing || !["on", "off", "status"].includes(text.split(/\s+/)[0]))
        return ctx.ui.notify("Use /rite status, /rite off or /rite on", "warning")
      try {
        await runtime.serial(() => runtime.command({ sessionID, prompt: { text } }))
        badge(ctx)
      } catch (error) { report(ctx, error) }
    },
  })

  pi.on("before_agent_start", async (event, ctx) => {
    failed = false
    prompt = undefined
    allowed = {}
    notice = event.messageType === "custom" && event.message.customType === noticeType
      ? event.message.details?.id : undefined
    const last = { role: "user", id: notice, metadata: { riteNotice: notice } }
    const request = { sessionID, messages: [last], system: [], tools: { ...tools, read: {}, grep: {} } }
    try {
      await runtime.prepare(request)
      allowed = request.tools
      if (notice && last.content) {
        // Inject peer text only for the active notice, not in the persisted transcript.
        prompt = last.content[0].text
      }
      if (request.system.length)
        return { systemPrompt: [event.systemPrompt, ...request.system.map(p => p.text)].join("\n") }
    } catch (error) { report(ctx, error) }
  })

  pi.on("context", event => {
    if (!notice || !prompt) return
    return { messages: event.messages.map(m => m.role === "custom" && m.customType === noticeType &&
      m.details?.id === notice ? { ...m, content: prompt } : m) }
  })

  pi.on("tool_call", async event => {
    const c = current()
    const resumed = notice && c?.s.resume?.notice === notice
    if (notice && !resumed && (!c || !Object.hasOwn(allowed, event.toolName)))
      return { block: true, reason: "A Rite notice is not a coding assignment" }
    if (event.toolName === "bash" && c) {
      if (!await runtime.owns(c.s) || c.stopped)
        return { block: true, reason: "Rite attachment lost" }
      event.input.command = `export AGENT=${c.s.agent} RITE_AGENT=${c.s.agent}\n${event.input.command}`
    }
  })

  pi.on("agent_end", event => {
    failed = event.messages.at(-1)?.stopReason === "error"
  })
  pi.on("agent_settled", async (event, ctx) => {
    allowed = undefined
    notice = undefined
    await runtime.serial(async () => {
      const c = current()
      if (!c) return
      if ((failed || event.aborted) && (c.s.active || c.s.resume)) await c.stop()
      else await c.idle()
      badge(ctx)
    })
  })
  pi.on("session_shutdown", async (event, ctx) => {
    closing = true
    clearTimeout(timer)
    if (!runtime) return
    try {
      await runtime.serial(async () => {
        const c = current()
        if (event.reason !== "reload" || c?.s.active || c?.s.resume) return
        if (c) await c.restart()
        reloads.set(sessionID, data)
      })
    } finally {
      await runtime.close()
      ctx.ui.setStatus("rite", undefined)
    }
  })
}
