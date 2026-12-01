import { defineOpenCliAdapter, runLinJson } from "./_adapter.ts";

export default defineOpenCliAdapter({
  site: "lin",
  name: "search",
  description: "Run hybrid, BM25 lex, or cosine vector search on a Lin collection",
  browser: false,
  args: [
    { name: "text", positional: true, required: true, help: "Search query text" },
    { name: "collection", short: "c", default: "docs", help: "Target collection" },
    { name: "mode", short: "m", default: "hybrid", help: "Ranking mode: hybrid | lex | vec" },
    { name: "limit", type: "int", default: 10, help: "Max hits" },
    { name: "data", short: "d", required: false, help: "Optional durable --data directory" },
  ],
  func: async ({ args }) => {
    const res = await runLinJson<Record<string, any>>(
      [
        "call",
        "lin_search",
        "--set",
        `collection=${String(args.collection ?? "docs")}`,
        "--set",
        `query=${String(args.text)}`,
        "--set",
        `mode=${String(args.mode ?? "hybrid")}`,
        "--set",
        `limit=${Number(args.limit ?? 10)}`,
      ],
      args.data ? String(args.data) : undefined,
    );
    return res.data?.rows ?? res;
  },
});
