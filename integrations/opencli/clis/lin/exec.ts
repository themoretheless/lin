import { defineOpenCliAdapter, runLinJson } from "./_adapter.ts";

export default defineOpenCliAdapter({
  site: "lin",
  name: "exec",
  description: "Execute a sandboxed Lin Code Mode script (async TypeScript/JS, in-process LinQL, or JSON pipeline)",
  browser: false,
  args: [
    { name: "code", short: "e", required: false, help: "Inline TypeScript/JS, LinQL, or JSON pipeline" },
    { name: "file", short: "f", required: false, help: "Script file path (.ts, .js, .linql, .json)" },
    { name: "data", short: "d", required: false, help: "Optional durable --data directory" },
    { name: "cold", type: "bool", default: false, help: "Enable cold tier" },
    { name: "lang", default: "auto", help: "Language: auto | typescript | javascript | linql | pipeline" },
    { name: "input", short: "i", required: false, help: "JSON object exposed as `input` / `:param`" },
    { name: "read-only", type: "bool", default: false, help: "Block mutating tools, DML, and stash writes" },
  ],
  func: async ({ args }) => {
    const cliArgs = ["codemode", "--lang", String(args.lang ?? "auto")];
    if (args.code) cliArgs.push("-e", String(args.code));
    else if (args.file) cliArgs.push("-f", String(args.file));
    else throw new Error("Provide --code (-e) or --file (-f)");
    if (args.input) cliArgs.push("--input", String(args.input));
    if (args["read-only"]) cliArgs.push("--read-only");
    return runLinJson(cliArgs, args.data ? String(args.data) : undefined, Boolean(args.cold));
  },
});
