import { defineOpenCliAdapter, runLinJson } from "./_adapter.ts";

export default defineOpenCliAdapter({
  site: "lin",
  name: "query",
  description: "Execute a read-only LinQL pipe query and return structured rows",
  browser: false,
  args: [
    { name: "linql", positional: true, required: true, help: "LinQL pipe query (e.g. 'docs | take 10')" },
    { name: "data", short: "d", required: false, help: "Optional durable --data directory" },
    { name: "cold", type: "bool", default: false, help: "Enable cold tier" },
    { name: "limit", type: "int", default: 100, help: "Max rows to return" },
  ],
  func: async ({ args }) => {
    const payload = JSON.stringify({
      query: String(args.linql),
      limit: Number(args.limit ?? 100),
    });
    const res = await runLinJson<Record<string, any>>(
      ["call", "lin_query", "--args", payload],
      args.data ? String(args.data) : undefined,
      Boolean(args.cold),
    );
    return res.data?.rows ?? res;
  },
});
