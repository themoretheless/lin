---
name: lin-codemode-opencli
description: Agent-first workflow for the Lin pipe database engine using MCP (`2025-11-25` / `2025-06-18`), Code Mode (`lin_code_search` + `lin_code_execute`), `lin` OpenCLI subcommands, and `@jackwener/opencli` adapters (`lin status|tools|query|search|exec`).
---

# Lin MCP, Code Mode & OpenCLI Guide

## 1. MCP Server & Code Mode (`--codemode`)

Launch `lin mcp` over `stdio` or loopback `Streamable HTTP` (`--http-port <port>`):

```bash
# Full 27-tool MCP server over stdio
lin --data .lin mcp

# Compact 2-meta-tool Code Mode MCP server (stdio or loopback HTTP)
lin --data .lin mcp --codemode
lin --data .lin mcp --codemode --http-port 8788
```

Code Mode collapses the 27-tool schema surface into two progressive meta-tools:

1. **`lin_code_search`** — filter capabilities by keyword or domain (`query`, `dml`, `search`, `schema`, `inspect`, `ops`) and load compact TypeScript `.d.ts` or LinQL/Pipeline guides on demand.
2. **`lin_code_execute`** — execute multi-step workflows in a single round-trip:
   - **Async TypeScript / JavaScript (`language: "typescript"`, default)**:
     ```ts
     const cols = await tools.lin_collections();
     const top = await lin.query('docs | wing == "rag" | { id, title, room } | take 5');
     await lin.stash.put("top_docs", top.rows);
     return { collections: cols.collections.length, topCount: top.returned_rows };
     ```
   - **Zero-subprocess In-Process LinQL (`language: "linql"`)**:
     ```linql
     // @linql
     docs | wing == :wing | { id, title, room } | take 5
     ```
   - **Zero-subprocess JSON Pipeline (`language: "pipeline"` or `steps: [...]`)**:
     ```json
     {
       "steps": [
         { "tool": "lin_stats", "as": "st" },
         { "tool": "lin_scalar", "args": { "query": "docs | count" }, "as": "cnt" }
       ],
       "return": { "gen": "$st.gen", "docs": "$cnt.value" }
     }
     ```

## 2. `lin` OpenCLI Subcommands

Every OpenCLI command emits deterministic JSON (`{ "ok": true, ... }` or `{ "ok": false, "error": { ... } }`):

```bash
# Generate and verify OpenCLI 1.0.0-alpha.16 specification
lin opencli -o integrations/opencli/opencli.json
lin opencli --check integrations/opencli/opencli.json

# Progressive tool & TypeScript SDK discovery
lin tools search --dts
lin tools --domain schema --schemas

# Direct in-process MCP tool call with dot-path --set and @file / @json:file
lin --data .lin call lin_query --set 'query=docs | take 5' --set limit=5

# Schema-typed domain RPC wrapper
lin --data .lin rpc schema collections
lin --data .lin rpc query scalar --query 'docs | count'

# Execute Code Mode from CLI
lin codemode -e 'const c = await lin.scalar("docs | count"); return { docs: c };'
lin codemode --lang linql --input '{"w":"rag"}' -e 'docs | wing == :w | { id, title } | take 3'
```

## 3. `@jackwener/opencli` Adapters

Link `integrations/opencli/clis/lin` into `~/.opencli/clis/lin` (or set `OPENCLI_CLI_DIR=integrations/opencli/clis`):

```bash
opencli lin status .lin -f json
opencli lin tools search --dts
opencli lin query 'docs | take 5'
opencli lin search "wal shipping" --mode hybrid
opencli lin exec -e 'return await tools.lin_stats();'
```
