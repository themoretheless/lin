import { defineOpenCliAdapter, runLinJson } from "./_adapter.ts";

export default defineOpenCliAdapter({
  site: "lin",
  name: "tools",
  description: "Search Lin MCP tools by keyword/domain or emit compact TypeScript/LinQL SDK signatures",
  browser: false,
  args: [
    { name: "query", positional: true, required: false, help: "Space-separated search keywords" },
    { name: "domain", short: "d", required: false, help: "Domain filter (query, dml, search, schema, inspect, ops)" },
    { name: "dts", type: "bool", default: false, help: "Return compact TypeScript .d.ts declarations" },
    { name: "linql", type: "bool", default: false, help: "Return LinQL & JSON Pipeline Code Mode reference" },
    { name: "limit", type: "int", default: 25, help: "Maximum matches (1..100)" },
  ],
  columns: ["name", "domain", "read_only", "required_args", "description"],
  func: async ({ args }) => {
    const cliArgs = ["tools"];
    if (args.domain) cliArgs.push("--domain", String(args.domain));
    if (args.dts) cliArgs.push("--dts");
    if (args.linql) cliArgs.push("--linql");
    if (args.limit !== undefined) cliArgs.push("--limit", String(args.limit));
    if (args.query) cliArgs.push("--", String(args.query));
    const res = await runLinJson<Record<string, any>>(cliArgs);
    if (args.dts && res.typescript) {
      return [{ typescript: res.typescript }];
    }
    if (args.linql && res.linql_guide) {
      return [{ linql_guide: res.linql_guide }];
    }
    return (res.tools ?? []).map((t: Record<string, any>) => ({
      name: t.name,
      domain: t.domain,
      read_only: t.read_only,
      required_args: (t.required_args ?? []).join(", "),
      description: t.description,
    }));
  },
});
