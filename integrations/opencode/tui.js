import { presence } from "./rpc.js"

export default {
  id: "rite",
  setup(ctx) {
    const next = new Map()
    function refresh() {
      const roots = new Set(ctx.ui.tabs.list().map(tab => tab.sessionID))
      const route = ctx.ui.router.current()
      if (route.type === "session") roots.add(ctx.data.session.root(route.sessionID))
      for (const id of next.keys()) if (!roots.has(id)) next.delete(id)
      for (const sessionID of roots) {
        if (next.get(sessionID) > Date.now()) continue
        const location = ctx.data.session.get(sessionID)?.location ?? ctx.location ?? ctx.data.location.default()
        next.set(sessionID, Date.now() + 15_000)
        ctx.client.rpc(presence).heartbeat({ sessionID }, { location, signal: AbortSignal.timeout(10_000) })
          .catch(() => next.delete(sessionID))
      }
    }
    refresh()
    const timer = setInterval(refresh, 1000)
    return () => clearInterval(timer)
  },
}
