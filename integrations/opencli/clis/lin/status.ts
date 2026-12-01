import { defineOpenCliAdapter, runLinJson } from "./_adapter.ts";

export default defineOpenCliAdapter({
  site: "lin",
  name: "status",
  description: "Inspect Lin database health, generation, row/edge counts, and collection summary",
  browser: false,
  args: [
    { name: "data", positional: true, required: false, help: "Optional durable --data directory" },
    { name: "cold", type: "bool", default: false, help: "Enable cold tier" },
  ],
  columns: ["status", "mode", "gen", "total_rows", "collections", "edges", "log_bytes"],
  func: async ({ args }) => {
    const dir = args.data ? String(args.data) : undefined;
    const cold = Boolean(args.cold);
    const [healthRes, statsRes] = await Promise.all([
      runLinJson<Record<string, any>>(["call", "lin_health"], dir, cold),
      runLinJson<Record<string, any>>(["call", "lin_stats"], dir, cold),
    ]);
    const h = healthRes.data ?? {};
    const s = statsRes.data ?? {};
    return [
      {
        status: h.status ?? "unknown",
        mode: s.mode ?? "memory",
        gen: s.gen ?? 0,
        total_rows: s.total_rows ?? 0,
        collections: s.collections ?? 0,
        edges: s.edges ?? 0,
        log_bytes: s.log_bytes ?? 0,
      },
    ];
  },
});
