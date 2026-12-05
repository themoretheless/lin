import { defineOpenCliAdapter, runLinJson } from "./_adapter.ts";

export default defineOpenCliAdapter({
  site: "lin",
  name: "search",
  description: "Run hybrid, BM25 lex, or cosine vector search on a Lin collection",
  browser: false,
  args: [
    { name: "text", positional: true, required: true, help: "Search query text" },
    { name: "collection", short: "c", default: "docs", help: "Target collection" },
    { name: "mode", short: "m", default: "hybrid", help: "Ranking mode: hybrid | lex | bm25 | vec" },
    { name: "limit", type: "int", default: 10, help: "Max hits" },
    { name: "data", short: "d", required: false, help: "Optional durable --data directory" },
  ],
  func: async ({ args }) => {
    const payload = JSON.stringify({
      collection: String(args.collection ?? "docs"),
      query: String(args.text),
      mode: String(args.mode ?? "hybrid"),
      limit: Number(args.limit ?? 10),
    });
    const res = await runLinJson<Record<string, any>>(
      ["call", "lin_search", "--args", payload],
      args.data ? String(args.data) : undefined,
    );
    return res.data?.rows ?? res;
  },
});
