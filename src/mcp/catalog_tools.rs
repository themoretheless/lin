//! Tool catalog definitions, domain classification, and JSON Schemas for the Lin MCP server.

use crate::mcp::types::{ToolAnnotations, ToolDef};
use serde_json::json;

#[must_use]
pub fn infer_tool_domain(name: &str) -> &'static str {
    if matches!(
        name,
        "lin_query" | "lin_explain" | "lin_scalar" | "lin_batch" | "lin_check_syntax"
    ) {
        "query"
    } else if matches!(
        name,
        "lin_execute" | "lin_transaction" | "lin_insert_rows" | "lin_upsert_property_edge"
    ) {
        "dml"
    } else if matches!(
        name,
        "lin_search" | "lin_graph_hop" | "lin_graph_edges" | "lin_graph_rag" | "lin_graph_algo"
    ) {
        "search"
    } else if matches!(
        name,
        "lin_catalog" | "lin_collections" | "lin_collection_info" | "lin_indexes" | "lin_relations"
    ) {
        "schema"
    } else if matches!(
        name,
        "lin_stats" | "lin_health" | "lin_inspect_wal" | "lin_inspect_storage"
    ) {
        "inspect"
    } else if matches!(
        name,
        "lin_checkpoint"
            | "lin_backup_export"
            | "lin_backup_verify"
            | "lin_import_rows"
            | "lin_export_rows"
            | "lin_cold_cluster"
            | "lin_cold_compact"
            | "lin_pitr_time_travel"
    ) {
        "ops"
    } else if name.starts_with("lin_code_") {
        "codemode"
    } else {
        "query"
    }
}

#[must_use]
pub fn build_backend_tool_catalog() -> Vec<ToolDef> {
    let mut out = Vec::with_capacity(31);
    out.extend(query_tools());
    out.extend(dml_tools());
    out.extend(search_graph_tools());
    out.extend(schema_tools());
    out.extend(inspect_tools());
    out.extend(ops_tools());
    out
}

fn query_tools() -> Vec<ToolDef> {
    vec![
        ToolDef::new(
            "lin_query",
            "Execute a read-only LinQL pipe query (with optional `:param` / `$param` bindings) and return projected rows, generation `gen`, and execution latency.",
            json!({
                "type": "object",
                "additionalProperties": false,
                "required": ["query"],
                "properties": {
                    "query": {
                        "type": "string",
                        "description": "Read-only LinQL pipe query (e.g. `docs | wing == \"rag\" | { id, title } | take 10`)."
                    },
                    "params": {
                        "type": "object",
                        "description": "Optional map of named parameter bindings (`:name` or `$name` in query)."
                    },
                    "limit": {
                        "type": "integer",
                        "minimum": 1,
                        "maximum": 10000,
                        "default": 500,
                        "description": "Maximum rows returned in JSON response."
                    },
                    "explain": {
                        "type": "boolean",
                        "default": false,
                        "description": "Include compiled query execution plan alongside rows."
                    }
                }
            }),
        )
        .with_title("Run Read-Only LinQL Query")
        .with_annotations(ToolAnnotations::read_only()),
        ToolDef::new(
            "lin_explain",
            "Compile and explain a LinQL query or statement plan as text, Mermaid flowchart, or Graphviz DOT without mutating the database.",
            json!({
                "type": "object",
                "additionalProperties": false,
                "required": ["query"],
                "properties": {
                    "query": {
                        "type": "string",
                        "description": "LinQL query or statement to compile and explain."
                    },
                    "format": {
                        "type": "string",
                        "enum": ["text", "mermaid", "dot"],
                        "default": "text",
                        "description": "Plan output format."
                    }
                }
            }),
        )
        .with_title("Explain LinQL Plan")
        .with_annotations(ToolAnnotations::read_only()),
        ToolDef::new(
            "lin_scalar",
            "Evaluate a read-only LinQL scalar/aggregation query (`count`, `sum`, `avg`, `min`, `max`, or 1x1 projection) and return the single scalar value.",
            json!({
                "type": "object",
                "additionalProperties": false,
                "required": ["query"],
                "properties": {
                    "query": {
                        "type": "string",
                        "description": "Read-only LinQL query producing a single 1-row, 1-column scalar (e.g. `docs | count`)."
                    },
                    "params": {
                        "type": "object",
                        "description": "Optional named parameter bindings."
                    }
                }
            }),
        )
        .with_title("Evaluate LinQL Scalar")
        .with_annotations(ToolAnnotations::read_only()),
        ToolDef::new(
            "lin_batch",
            "Execute a read-only LinQL analytical query over the vectorized columnar `RecordBatch` engine, returning column names, physical representations, null counts, and columnar values.",
            json!({
                "type": "object",
                "additionalProperties": false,
                "required": ["query"],
                "properties": {
                    "query": {
                        "type": "string",
                        "description": "Read-only analytical LinQL query."
                    },
                    "max_rows": {
                        "type": "integer",
                        "minimum": 1,
                        "maximum": 10000,
                        "default": 1000,
                        "description": "Maximum rows to serialize per column."
                    }
                }
            }),
        )
        .with_title("Run Vectorized Columnar Batch Query")
        .with_annotations(ToolAnnotations::read_only()),
        ToolDef::new(
            "lin_check_syntax",
            "Parse, typecheck, and inspect the static output schema and read/write classification of a LinQL statement or batch without executing it.",
            json!({
                "type": "object",
                "additionalProperties": false,
                "required": ["source"],
                "properties": {
                    "source": {
                        "type": "string",
                        "description": "LinQL statement or semicolon-separated program."
                    }
                }
            }),
        )
        .with_title("Validate & Typecheck LinQL")
        .with_annotations(ToolAnnotations::read_only()),
    ]
}

fn dml_tools() -> Vec<ToolDef> {
    vec![
        ToolDef::new(
            "lin_execute",
            "Execute any LinQL statement or semicolon-separated program (DML `insert`/`update`/`delete`/`append`, DDL `col`/`index`/`rel`/`constraint`, or queries) and return rows, affected count, and new generation.",
            json!({
                "type": "object",
                "additionalProperties": false,
                "required": ["statement"],
                "properties": {
                    "statement": {
                        "type": "string",
                        "description": "LinQL statement or semicolon-separated program."
                    },
                    "params": {
                        "type": "object",
                        "description": "Optional named parameter bindings."
                    },
                    "returning": {
                        "type": "boolean",
                        "default": false,
                        "description": "When true on single DML mutations, return pre-mutation `old_rows` and post-mutation `new_rows`."
                    }
                }
            }),
        )
        .with_title("Execute LinQL Statement / DML / DDL")
        .with_annotations(ToolAnnotations::mutating(true, false)),
        ToolDef::new(
            "lin_transaction",
            "Execute an array of LinQL statements inside an atomic all-or-nothing transaction (`Db::transaction`), rolling back all catalog, index, FTS, and row changes on error or `dry_run: true`.",
            json!({
                "type": "object",
                "additionalProperties": false,
                "required": ["statements"],
                "properties": {
                    "statements": {
                        "type": "array",
                        "minItems": 1,
                        "maxItems": 256,
                        "items": { "type": "string" },
                        "description": "Ordered list of LinQL statements executed atomically."
                    },
                    "dry_run": {
                        "type": "boolean",
                        "default": false,
                        "description": "Execute and validate every statement, capture receipts, then roll back before committing."
                    }
                }
            }),
        )
        .with_title("Execute Atomic LinQL Transaction")
        .with_annotations(ToolAnnotations::mutating(true, false)),
        ToolDef::new(
            "lin_insert_rows",
            "Bulk-insert structured JSON row objects into a Lin collection using typed catalog validation and single-commit WAL group batching.",
            json!({
                "type": "object",
                "additionalProperties": false,
                "required": ["collection", "rows"],
                "properties": {
                    "collection": {
                        "type": "string",
                        "description": "Target collection name (e.g. `docs`, `orders`, `users`, or custom catalog collection)."
                    },
                    "rows": {
                        "type": "array",
                        "minItems": 1,
                        "maxItems": 10000,
                        "items": { "type": "object" },
                        "description": "Array of row objects mapping field names to JSON values."
                    }
                }
            }),
        )
        .with_title("Bulk Insert Structured Rows")
        .with_annotations(ToolAnnotations::mutating(false, false)),
        ToolDef::new(
            "lin_upsert_property_edge",
            "Insert or update an ACID-durable Property Graph 2.0 edge `(rel, from, to)` carrying a numeric `weight` and structured JSON properties.",
            json!({
                "type": "object",
                "additionalProperties": false,
                "required": ["rel", "from", "to"],
                "properties": {
                    "rel": {
                        "type": "string",
                        "description": "Edge relation name (e.g. `cites`, `wikilink`, `depends_on`)."
                    },
                    "from": {
                        "type": "string",
                        "description": "Source vertex ID."
                    },
                    "to": {
                        "type": "string",
                        "description": "Target vertex ID."
                    },
                    "weight": {
                        "type": "number",
                        "default": 1.0,
                        "description": "Non-negative finite edge weight (`1.0` default)."
                    },
                    "props": {
                        "type": "object",
                        "description": "Optional JSON key/value properties attached to the edge."
                    }
                }
            }),
        )
        .with_title("Upsert Property Graph Edge")
        .with_annotations(ToolAnnotations::mutating(false, true)),
    ]
}

fn search_graph_tools() -> Vec<ToolDef> {
    vec![
        ToolDef::new(
            "lin_search",
            "Run full-text BM25F/WAND (`bm25`), lexical/DSL (`lex`), cosine vector/HNSW (`vec`), or Reciprocal Rank Fusion (`hybrid`) search on a collection with optional LinQL filter and field projection.",
            json!({
                "type": "object",
                "additionalProperties": false,
                "required": ["query"],
                "properties": {
                    "collection": {
                        "type": "string",
                        "default": "docs",
                        "description": "Collection to search (defaults to `docs`)."
                    },
                    "query": {
                        "type": "string",
                        "description": "Search text or FTS v3 DSL (`+must -not \"exact phrase\"~3 title:term`)."
                    },
                    "mode": {
                        "type": "string",
                        "enum": ["hybrid", "lex", "bm25", "vec"],
                        "default": "hybrid",
                        "description": "Search ranking mode."
                    },
                    "filter": {
                        "type": "string",
                        "description": "Optional LinQL predicate filter applied before/with search (e.g. `wing == \"rag\"`)."
                    },
                    "fields": {
                        "type": "array",
                        "items": { "type": "string" },
                        "description": "Optional list of fields to project."
                    },
                    "limit": {
                        "type": "integer",
                        "minimum": 1,
                        "maximum": 500,
                        "default": 10,
                        "description": "Maximum top-ranked hits to return."
                    }
                }
            }),
        )
        .with_title("Hybrid / FTS / Vector Search")
        .with_annotations(ToolAnnotations::read_only()),
        ToolDef::new(
            "lin_graph_hop",
            "Traverse graph edges (`hop` depth `1..=6`, forward or reverse) starting from a seed document/vertex ID or filter predicate.",
            json!({
                "type": "object",
                "additionalProperties": false,
                "required": ["rel"],
                "properties": {
                    "collection": {
                        "type": "string",
                        "default": "docs",
                        "description": "Starting vertex collection (defaults to `docs`)."
                    },
                    "start_id": {
                        "type": "string",
                        "description": "Exact starting `id` value (mutually optional with `filter`)."
                    },
                    "filter": {
                        "type": "string",
                        "description": "Starting LinQL predicate when traversing from multiple seeds."
                    },
                    "rel": {
                        "type": "string",
                        "description": "Edge relation name (e.g. `wikilink`, `cites`, `parent`)."
                    },
                    "depth": {
                        "type": "integer",
                        "minimum": 1,
                        "maximum": 6,
                        "default": 1,
                        "description": "Maximum hop traversal depth."
                    },
                    "reverse": {
                        "type": "boolean",
                        "default": false,
                        "description": "Traverse incoming (`<-`) edges instead of outgoing (`->`)."
                    },
                    "fields": {
                        "type": "array",
                        "items": { "type": "string" },
                        "description": "Optional projected fields on reached target rows."
                    },
                    "limit": {
                        "type": "integer",
                        "minimum": 1,
                        "maximum": 1000,
                        "default": 100,
                        "description": "Maximum reached vertices to return."
                    }
                }
            }),
        )
        .with_title("Traverse Graph Hops")
        .with_annotations(ToolAnnotations::read_only()),
        ToolDef::new(
            "lin_graph_edges",
            "List stored graph edges (`from`, `rel`, `to`) filtered by relation, source vertex, or target vertex.",
            json!({
                "type": "object",
                "additionalProperties": false,
                "properties": {
                    "rel": {
                        "type": "string",
                        "description": "Optional relation name filter."
                    },
                    "from": {
                        "type": "string",
                        "description": "Optional source vertex ID filter."
                    },
                    "to": {
                        "type": "string",
                        "description": "Optional target vertex ID filter."
                    },
                    "limit": {
                        "type": "integer",
                        "minimum": 1,
                        "maximum": 5000,
                        "default": 200,
                        "description": "Maximum edges to return."
                    }
                }
            }),
        )
        .with_title("Inspect Graph Edges")
        .with_annotations(ToolAnnotations::read_only()),
        ToolDef::new(
            "lin_graph_rag",
            "Run tri-modal GraphRAG retrieval (`BM25F/WAND` + `HNSW` vector + `Personalized PageRank` graph centrality) with score decomposition and UTF-8 snippet highlighting.",
            json!({
                "type": "object",
                "additionalProperties": false,
                "required": ["query"],
                "properties": {
                    "collection": {
                        "type": "string",
                        "default": "docs",
                        "description": "Target document collection (defaults to `docs`)."
                    },
                    "query": {
                        "type": "string",
                        "description": "Retrieval query string."
                    },
                    "rel": {
                        "type": "string",
                        "default": "wikilink",
                        "description": "Edge relation name for Personalized PageRank (defaults to `wikilink`)."
                    },
                    "limit": {
                        "type": "integer",
                        "minimum": 1,
                        "maximum": 200,
                        "default": 10,
                        "description": "Maximum ranked GraphRAG hits to return."
                    }
                }
            }),
        )
        .with_title("Tri-Modal GraphRAG Retrieval")
        .with_annotations(ToolAnnotations::read_only()),
        ToolDef::new(
            "lin_graph_algo",
            "Execute Graph Engine 2.0 analytics (`pagerank`, `ppr`, `connected_components`, `wcoj_triangles`, `shortest_property_path`) over CSR / Cold `mmap`.",
            json!({
                "type": "object",
                "additionalProperties": false,
                "required": ["algorithm"],
                "properties": {
                    "algorithm": {
                        "type": "string",
                        "enum": ["pagerank", "ppr", "connected_components", "wcoj_triangles", "shortest_property_path"],
                        "description": "Graph algorithm to run."
                    },
                    "collection": {
                        "type": "string",
                        "default": "docs",
                        "description": "Vertex collection for RLS filtering (`docs` default)."
                    },
                    "rel": {
                        "type": "string",
                        "default": "wikilink",
                        "description": "Edge relation name (`wikilink` default)."
                    },
                    "seeds": {
                        "type": "array",
                        "items": { "type": "string" },
                        "description": "Anchor vertex IDs for `ppr` (Personalized PageRank)."
                    },
                    "start": {
                        "type": "string",
                        "description": "Start vertex ID for `shortest_property_path`."
                    },
                    "goal": {
                        "type": "string",
                        "description": "Goal vertex ID for `shortest_property_path`."
                    },
                    "limit": {
                        "type": "integer",
                        "minimum": 1,
                        "maximum": 1000,
                        "default": 25,
                        "description": "Maximum ranked vertices or triangles to return."
                    }
                }
            }),
        )
        .with_title("Run Graph Analytics & WCOJ")
        .with_annotations(ToolAnnotations::read_only()),
    ]
}

fn schema_tools() -> Vec<ToolDef> {
    vec![
        ToolDef::new(
            "lin_catalog",
            "Introspect the full typed database catalog: schema hash, active embedder, collections, fields, scalar indexes, FTS fields, graph relations, and foreign keys.",
            json!({
                "type": "object",
                "additionalProperties": false,
                "properties": {}
            }),
        )
        .with_title("Inspect Full Database Catalog")
        .with_annotations(ToolAnnotations::read_only()),
        ToolDef::new(
            "lin_collections",
            "List all collections in the database with row counts, append-only mode, cold-tier cluster keys, FTS fields, and secondary index counts.",
            json!({
                "type": "object",
                "additionalProperties": false,
                "properties": {}
            }),
        )
        .with_title("List Collections & Row Counts")
        .with_annotations(ToolAnnotations::read_only()),
        ToolDef::new(
            "lin_collection_info",
            "Inspect detailed schema, field types, unique constraints, FTS configuration, indexes, cluster key, and optional sample rows for a single collection.",
            json!({
                "type": "object",
                "additionalProperties": false,
                "required": ["collection"],
                "properties": {
                    "collection": {
                        "type": "string",
                        "description": "Collection name."
                    },
                    "sample_rows": {
                        "type": "integer",
                        "minimum": 0,
                        "maximum": 50,
                        "default": 5,
                        "description": "Number of sample rows to include."
                    }
                }
            }),
        )
        .with_title("Inspect Single Collection")
        .with_annotations(ToolAnnotations::read_only()),
        ToolDef::new(
            "lin_indexes",
            "List all scalar B-tree indexes, unique indexes, partial indexes, and full-text search (FTS) configurations.",
            json!({
                "type": "object",
                "additionalProperties": false,
                "properties": {
                    "collection": {
                        "type": "string",
                        "description": "Optional collection name filter."
                    }
                }
            }),
        )
        .with_title("List Scalar & FTS Indexes")
        .with_annotations(ToolAnnotations::read_only()),
        ToolDef::new(
            "lin_relations",
            "List all declared graph edge relations (`rel`), inverse relations, and relational foreign keys (`fk`).",
            json!({
                "type": "object",
                "additionalProperties": false,
                "properties": {}
            }),
        )
        .with_title("List Graph Relations & Foreign Keys")
        .with_annotations(ToolAnnotations::read_only()),
    ]
}

fn inspect_tools() -> Vec<ToolDef> {
    vec![
        ToolDef::new(
            "lin_stats",
            "Return database runtime statistics: generation `gen`, row/fact/edge counts, WAL bytes, reopen phase timings, quotas, sync mode, and cold-tier status.",
            json!({
                "type": "object",
                "additionalProperties": false,
                "properties": {}
            }),
        )
        .with_title("Database Runtime Statistics")
        .with_annotations(ToolAnnotations::read_only()),
        ToolDef::new(
            "lin_health",
            "Report database health, readiness, durable lock status, and crash-recovery dry-run state.",
            json!({
                "type": "object",
                "additionalProperties": false,
                "properties": {}
            }),
        )
        .with_title("Database Health & Readiness")
        .with_annotations(ToolAnnotations::read_only()),
        ToolDef::new(
            "lin_inspect_wal",
            "Non-mutating byte-level inspection of a durable WAL file (`log`), reporting frame codecs, generations, byte offsets, and CRC32C validity.",
            json!({
                "type": "object",
                "additionalProperties": false,
                "properties": {
                    "path": {
                        "type": "string",
                        "description": "Optional explicit WAL file path (defaults to `<data_dir>/log` when durable)."
                    },
                    "max_frames": {
                        "type": "integer",
                        "minimum": 1,
                        "maximum": 5000,
                        "default": 200,
                        "description": "Maximum frame entries to include."
                    }
                }
            }),
        )
        .with_title("Inspect WAL Frames & Checksums")
        .with_annotations(ToolAnnotations::read_only()),
        ToolDef::new(
            "lin_inspect_storage",
            "Non-mutating inspection of a durable Lin data directory (`head`, `snapshot` `LIN\\x04`+`LCRC`, `log` WAL frames, and crash-recovery dry-run plan).",
            json!({
                "type": "object",
                "additionalProperties": false,
                "properties": {
                    "dir": {
                        "type": "string",
                        "description": "Optional explicit data directory path (defaults to active durable data_dir)."
                    }
                }
            }),
        )
        .with_title("Inspect Durable Storage Layout")
        .with_annotations(ToolAnnotations::read_only()),
    ]
}

fn ops_tools() -> Vec<ToolDef> {
    vec![
        ToolDef::new(
            "lin_checkpoint",
            "Force a durable snapshot checkpoint (`LIN\\x04` + `LCRC` trailer) and compact the write-ahead log.",
            json!({
                "type": "object",
                "additionalProperties": false,
                "properties": {}
            }),
        )
        .with_title("Checkpoint Snapshot & Compact WAL")
        .with_annotations(ToolAnnotations::mutating(false, true)),
        ToolDef::new(
            "lin_backup_export",
            "Export a self-contained portable backup (`LIN\\x04` MessagePack + CRC32C) to a file path.",
            json!({
                "type": "object",
                "additionalProperties": false,
                "required": ["path"],
                "properties": {
                    "path": {
                        "type": "string",
                        "description": "Destination backup file path."
                    }
                }
            }),
        )
        .with_title("Export Portable Backup")
        .with_annotations(ToolAnnotations::mutating(false, true)),
        ToolDef::new(
            "lin_backup_verify",
            "Verify a portable backup file's magic header, MessagePack integrity, CRC32C checksum, generation, and collection counts without modifying the active database.",
            json!({
                "type": "object",
                "additionalProperties": false,
                "required": ["path"],
                "properties": {
                    "path": {
                        "type": "string",
                        "description": "Backup file path to verify."
                    }
                }
            }),
        )
        .with_title("Verify Portable Backup")
        .with_annotations(ToolAnnotations::read_only()),
        ToolDef::new(
            "lin_import_rows",
            "Stream-import JSONL or RFC-4180 CSV data (from inline `content` or `path`) into a collection with bounded batch commits.",
            json!({
                "type": "object",
                "additionalProperties": false,
                "required": ["collection", "format"],
                "properties": {
                    "collection": {
                        "type": "string",
                        "description": "Target collection name."
                    },
                    "format": {
                        "type": "string",
                        "enum": ["jsonl", "csv"],
                        "description": "Input data format."
                    },
                    "path": {
                        "type": "string",
                        "description": "Filesystem path to JSONL or CSV input file."
                    },
                    "content": {
                        "type": "string",
                        "description": "Inline JSONL or CSV text (used when `path` is omitted)."
                    },
                    "batch_size": {
                        "type": "integer",
                        "minimum": 1,
                        "maximum": 65536,
                        "default": 1024,
                        "description": "Rows per commit batch."
                    }
                }
            }),
        )
        .with_title("Import JSONL / CSV Rows")
        .with_annotations(ToolAnnotations::mutating(false, false)),
        ToolDef::new(
            "lin_export_rows",
            "Execute a read-only LinQL query and export results as JSONL or RFC-4180 CSV (returned inline or written to `path`).",
            json!({
                "type": "object",
                "additionalProperties": false,
                "required": ["query", "format"],
                "properties": {
                    "query": {
                        "type": "string",
                        "description": "Read-only LinQL query to export."
                    },
                    "format": {
                        "type": "string",
                        "enum": ["jsonl", "csv"],
                        "description": "Target export format."
                    },
                    "path": {
                        "type": "string",
                        "description": "Optional destination file path. When omitted, returns formatted text inline (bounded to 1 MiB)."
                    }
                }
            }),
        )
        .with_title("Export Query to JSONL / CSV")
        .with_annotations(ToolAnnotations::read_only()),
        ToolDef::new(
            "lin_cold_cluster",
            "Read, set, or clear the cold-tier zone-map clustering key for a collection (`--cold` durable mode).",
            json!({
                "type": "object",
                "additionalProperties": false,
                "required": ["collection"],
                "properties": {
                    "collection": {
                        "type": "string",
                        "description": "Collection name."
                    },
                    "field": {
                        "type": "string",
                        "description": "Field name to cluster cold segments by (omit to inspect current cluster key)."
                    },
                    "clear": {
                        "type": "boolean",
                        "default": false,
                        "description": "Clear the active cluster key when true."
                    }
                }
            }),
        )
        .with_title("Configure Cold-Tier Cluster Key")
        .with_annotations(ToolAnnotations::mutating(false, true)),
        ToolDef::new(
            "lin_cold_compact",
            "Compact cold-tier `mmap` segments for a collection, rewriting sorted zone maps and pruning tombstones (`--cold` durable mode).",
            json!({
                "type": "object",
                "additionalProperties": false,
                "required": ["collection"],
                "properties": {
                    "collection": {
                        "type": "string",
                        "description": "Collection name to compact."
                    }
                }
            }),
        )
        .with_title("Compact Cold-Tier Collection")
        .with_annotations(ToolAnnotations::mutating(false, true)),
        ToolDef::new(
            "lin_pitr_time_travel",
            "Verify the `LIN\\x07` rolling WAL hash chain (`verify_chain`), query historical state at `target_gen` via Point-in-Time Recovery (`query_at_gen`), or clone a durable database at `target_gen` (`clone_at_gen`).",
            json!({
                "type": "object",
                "additionalProperties": false,
                "required": ["action"],
                "properties": {
                    "action": {
                        "type": "string",
                        "enum": ["verify_chain", "query_at_gen", "clone_at_gen"],
                        "description": "WAL v7 / PITR operation."
                    },
                    "target_gen": {
                        "type": "integer",
                        "minimum": 0,
                        "description": "Historical generation `gen` for `query_at_gen` or `clone_at_gen`."
                    },
                    "query": {
                        "type": "string",
                        "description": "Read-only LinQL query to evaluate at `target_gen` (`query_at_gen`)."
                    },
                    "dst_dir": {
                        "type": "string",
                        "description": "Destination directory path for `clone_at_gen`."
                    },
                    "limit": {
                        "type": "integer",
                        "minimum": 1,
                        "maximum": 5000,
                        "default": 200,
                        "description": "Maximum rows returned for `query_at_gen`."
                    }
                }
            }),
        )
        .with_title("WAL v7 Chain Verify & PITR Time-Travel")
        // `clone_at_gen` writes a whole database copy; a multi-action tool cannot advertise
        // itself read-only just because some actions are (Code Mode gates on this hint).
        .with_annotations(ToolAnnotations::mutating(false, false)),
    ]
}
