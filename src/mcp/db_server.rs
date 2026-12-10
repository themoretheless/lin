//! Embedded Lin database MCP server (`McpHandler` implementation): tools, resources,
//! resource templates, prompts, and completions.

use crate::ast::Value as AstValue;
use crate::batch::{Column, RecordBatch};
use crate::exec::{Db, Handle, OpenOpts};
use crate::graph::GraphFmt;
use crate::mcp::catalog_tools::build_backend_tool_catalog;
use crate::mcp::context::RequestContext;
use crate::mcp::router::{McpHandler, RpcError};
use crate::mcp::types::{
    CallToolResult, CompleteParams, CompletionRef, CompletionValues, ContentBlock, GetPromptResult,
    McpServerConfig, PromptArgument, PromptDef, PromptMessage, ResourceContents, ResourceDef,
    ResourceTemplateDef, ToolDef,
};
use crate::store::{Cell, Row};
use serde_json::{Map, Value, json};
use std::collections::BTreeSet;
use std::io::Cursor;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

pub const LANGUAGE_RESOURCE_URI: &str = "lin://language";
pub const CATALOG_RESOURCE_URI: &str = "lin://catalog";
pub const STATS_RESOURCE_URI: &str = "lin://stats";
pub const HEALTH_RESOURCE_URI: &str = "lin://health";
pub const COLLECTION_TEMPLATE_URI: &str = "lin://collections/{name}";
pub const ROWS_TEMPLATE_URI: &str = "lin://collections/{name}/rows";

#[derive(Clone, Debug, Default)]
pub struct LinMcpOptions {
    pub data_dir: Option<PathBuf>,
    pub cold: bool,
    pub follower: bool,
    pub read_only: bool,
    pub empty: bool,
    pub page_size: Option<usize>,
}

pub struct LinMcpServer {
    db: Mutex<Db>,
    data_dir: Option<PathBuf>,
    cold: bool,
    follower: bool,
    read_only: bool,
    config: McpServerConfig,
    tools: Vec<ToolDef>,
}

impl std::fmt::Debug for LinMcpServer {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("LinMcpServer")
            .field("data_dir", &self.data_dir)
            .field("cold", &self.cold)
            .field("follower", &self.follower)
            .field("read_only", &self.read_only)
            .field("tools_count", &self.tools.len())
            .finish_non_exhaustive()
    }
}

impl LinMcpServer {
    pub fn open(opts: LinMcpOptions) -> Result<Self, crate::Error> {
        let mut db = match &opts.data_dir {
            Some(dir) => {
                if opts.follower {
                    if opts.cold {
                        return Err(crate::Error::runtime(
                            "--cold is not supported with --follower",
                        ));
                    }
                    Db::open_follower(dir)?
                } else if opts.read_only {
                    Db::builder()
                        .data_dir(dir)
                        .cold(opts.cold)
                        .read_only(true)
                        .build()?
                } else if opts.cold {
                    Db::open_with(
                        dir,
                        OpenOpts {
                            cold: true,
                            ..OpenOpts::default()
                        },
                    )?
                } else {
                    Db::open(dir)?
                }
            }
            None => {
                if opts.follower {
                    return Err(crate::Error::runtime("--follower requires --data <dir>"));
                }
                if opts.empty {
                    Db::empty()
                } else {
                    Db::fixture()
                }
            }
        };

        if opts.read_only && opts.data_dir.is_none() {
            // Preserve fixture or empty state while marking read-only via capability policy.
            db.read_only = true;
            db.set_capability_policy(Some(crate::security::CapabilityPolicy::strict_read_only()));
        }

        let effective_ro = opts.read_only || opts.follower;
        Ok(Self::from_db_inner(
            db,
            opts.data_dir,
            opts.cold,
            opts.follower,
            effective_ro,
            opts.page_size,
        ))
    }

    #[must_use]
    pub fn from_db(db: Db) -> Self {
        let ro = db.read_only || db.follower;
        let fol = db.follower;
        let data_dir = db.store.data_dir.clone();
        Self::from_db_inner(db, data_dir, false, fol, ro, None)
    }

    #[must_use]
    pub fn fixture() -> Self {
        Self::from_db(Db::fixture())
    }

    fn from_db_inner(
        db: Db,
        data_dir: Option<PathBuf>,
        cold: bool,
        follower: bool,
        read_only: bool,
        page_size: Option<usize>,
    ) -> Self {
        let mut cfg = McpServerConfig::new("lin", crate::VERSION)
            .with_title("Lin Database Engine MCP Server")
            .with_instructions(
                "Lin is a typed pipe-dialect database engine (not SQL). Use `|` pipes (`docs | wing == \"rag\" | { id, title } | take 10`), `search`, `hop`, `summarize`, and typed DML (`insert`, `update`, `delete`). Read `lin://language` and `lin://catalog` for dialect syntax and active schema.",
            );
        if let Some(ps) = page_size {
            cfg = cfg.with_page_size(ps);
        }
        Self {
            db: Mutex::new(db),
            data_dir,
            cold,
            follower,
            read_only,
            config: cfg,
            tools: build_backend_tool_catalog(),
        }
    }

    pub fn with_db<R>(&self, f: impl FnOnce(&mut Db) -> Result<R, String>) -> Result<R, String> {
        let mut guard = self
            .db
            .lock()
            .map_err(|_| "Lin MCP database mutex poisoned".to_owned())?;
        f(&mut guard)
    }

    pub fn close_cleanly(&self) -> Result<(), String> {
        self.with_db(|db| db.close().map_err(format_lin_err))
    }

    fn ensure_writable(&self, tool_name: &str) -> Result<(), String> {
        if self.read_only || self.follower {
            return Err(format!(
                "tool `{tool_name}` blocked: database is opened in read-only/follower mode"
            ));
        }
        Ok(())
    }

    fn validate_mcp_file_path(&self, db: &Db, raw_path: &str) -> Result<PathBuf, String> {
        let mut policy = db.capability_policy().cloned().unwrap_or_default();
        if policy.allowed_import_root.is_none() {
            let Some(ref dir) = self.data_dir else {
                return Err(
                    "file path operations require a durable `--data` directory or explicit `CapabilityPolicy::allowed_import_root`"
                        .to_owned(),
                );
            };
            let sandbox_root = dir
                .parent()
                .filter(|p| {
                    !p.as_os_str().is_empty() && *p != Path::new("/") && *p != Path::new(".")
                })
                .map(Path::to_path_buf)
                .unwrap_or_else(|| dir.clone());
            policy.allowed_import_root = Some(sandbox_root);
        }
        policy
            .validate_sandboxed_path(Path::new(raw_path))
            .map_err(format_lin_err)
    }

    fn ensure_within_active_data_dir(
        &self,
        candidate: &Path,
        tool_name: &str,
    ) -> Result<(), String> {
        let Some(ref active) = self.data_dir else {
            if self.read_only || self.follower {
                return Err(format!(
                    "tool `{tool_name}` blocked: arbitrary filesystem inspection is disabled in read-only mode"
                ));
            }
            return Ok(());
        };
        let active_canon = active.canonicalize().unwrap_or_else(|_| active.clone());
        let cand_canon = candidate
            .canonicalize()
            .or_else(|_| {
                candidate
                    .parent()
                    .and_then(|p| p.canonicalize().ok())
                    .and_then(|p| candidate.file_name().map(|f| p.join(f)))
                    .ok_or(())
            })
            .unwrap_or_else(|_| candidate.to_path_buf());
        if !cand_canon.starts_with(&active_canon) {
            return Err(format!(
                "tool `{tool_name}` blocked: path must reside within the active database directory"
            ));
        }
        Ok(())
    }

    fn exec_tool(
        &self,
        ctx: &RequestContext,
        name: &str,
        args: &Map<String, Value>,
    ) -> Result<Value, String> {
        if ctx.is_cancelled() {
            return Err("request cancelled".to_owned());
        }
        match name {
            "lin_query" => self.tool_query(args),
            "lin_explain" => self.tool_explain(args),
            "lin_scalar" => self.tool_scalar(args),
            "lin_batch" => self.tool_batch(args),
            "lin_check_syntax" => self.tool_check_syntax(args),
            "lin_execute" => self.tool_execute(ctx, args),
            "lin_transaction" => self.tool_transaction(ctx, args),
            "lin_insert_rows" => self.tool_insert_rows(ctx, args),
            "lin_upsert_property_edge" => self.tool_upsert_property_edge(ctx, args),
            "lin_search" => self.tool_search(args),
            "lin_graph_hop" => self.tool_graph_hop(args),
            "lin_graph_edges" => self.tool_graph_edges(args),
            "lin_graph_rag" => self.tool_graph_rag(args),
            "lin_graph_algo" => self.tool_graph_algo(args),
            "lin_catalog" => self.tool_catalog(),
            "lin_collections" => self.tool_collections(),
            "lin_collection_info" => self.tool_collection_info(args),
            "lin_indexes" => self.tool_indexes(args),
            "lin_relations" => self.tool_relations(),
            "lin_stats" => self.tool_stats(),
            "lin_health" => self.tool_health(),
            "lin_inspect_wal" => self.tool_inspect_wal(args),
            "lin_inspect_storage" => self.tool_inspect_storage(args),
            "lin_checkpoint" => self.tool_checkpoint(ctx),
            "lin_backup_export" => self.tool_backup_export(args),
            "lin_backup_verify" => self.tool_backup_verify(args),
            "lin_import_rows" => self.tool_import_rows(ctx, args),
            "lin_export_rows" => self.tool_export_rows(args),
            "lin_cold_cluster" => self.tool_cold_cluster(args),
            "lin_cold_compact" => self.tool_cold_compact(ctx, args),
            "lin_pitr_time_travel" => self.tool_pitr_time_travel(args),
            other => Err(format!("Unknown tool: {other}")),
        }
    }

    fn tool_query(&self, args: &Map<String, Value>) -> Result<Value, String> {
        let query = req_str(args, "query")?;
        let limit = opt_usize(args, "limit", 500, 1, 10_000)?;
        let want_explain = opt_bool(args, "explain", false)?;
        let params_obj = opt_obj(args, "params")?;

        self.with_db(|db| {
            let prepared = db.prepare_named(query).map_err(format_lin_err)?;
            let info = db.prepare(query).ok().map(|p| p.schema_info(db));
            if let Some(ref schema_info) = info
                && !schema_info.is_read_only
            {
                return Err("`lin_query` accepts read-only queries only; use `lin_execute` or `lin_transaction` for DML/DDL mutations".to_owned());
            }
            let bound_pairs = build_named_params_for(params_obj, prepared.parameter_names())?;
            let pair_refs: Vec<(&str, AstValue)> = bound_pairs
                .iter()
                .map(|(k, v)| (k.as_str(), v.clone()))
                .collect();
            let handle = if pair_refs.is_empty() && prepared.parameter_names().is_empty() {
                let rdb = db.reader();
                let prep = rdb.prepare(query).map_err(format_lin_err)?;
                if !prep.schema_info(db).is_read_only {
                    return Err("`lin_query` accepts read-only queries only; use `lin_execute` for mutations".to_owned());
                }
                prep.run_read(&rdb).map_err(format_lin_err)?
            } else {
                let rdb = db.reader();
                prepared
                    .query_read(&rdb, &pair_refs)
                    .map_err(format_lin_err)?
            };
            let plan_text = if want_explain {
                let mut stmts = crate::parse::parse_program_with_limits(
                    query,
                    db.quotas.max_query_bytes,
                    db.quotas.max_ast_depth,
                )
                .map_err(format_lin_err)?;
                for s in &mut stmts {
                    if let crate::ast::Stmt::Query(q) = s
                        && q.explain == Some(crate::ast::ExplainKind::Run)
                    {
                        q.explain = Some(crate::ast::ExplainKind::Tree);
                    }
                }
                let rdb = db.reader();
                Some(rdb.explain_stmts(stmts, None, None).map_err(format_lin_err)?)
            } else {
                None
            };
            Ok(handle_to_json(&handle, limit, plan_text))
        })
    }

    fn tool_explain(&self, args: &Map<String, Value>) -> Result<Value, String> {
        let query = req_str(args, "query")?;
        let fmt_str = opt_str(args, "format")?.unwrap_or("text");
        let fmt = match fmt_str {
            "text" => None,
            "mermaid" => Some(GraphFmt::Mermaid),
            "dot" => Some(GraphFmt::Dot),
            other => {
                return Err(format!(
                    "unsupported explain `format` `{other}` (expected text|mermaid|dot)"
                ));
            }
        };
        self.with_db(|db| {
            let rdb = db.reader();
            let prep = rdb.prepare(query).map_err(format_lin_err)?;
            if !prep.schema_info(db).is_read_only {
                return Err(
                    "`lin_explain` accepts read-only queries only; DML/DDL statements are forbidden"
                        .to_owned(),
                );
            }
            let mut stmts = crate::parse::parse_program_with_limits(
                query,
                db.quotas.max_query_bytes,
                db.quotas.max_ast_depth,
            )
            .map_err(format_lin_err)?;
            for s in &mut stmts {
                if let crate::ast::Stmt::Query(q) = s
                    && q.explain == Some(crate::ast::ExplainKind::Run)
                {
                    return Err(
                        "`lin_explain` compiles and formats static plans only; `explain run` is forbidden (use `lin_query` with `explain: true`)"
                            .to_owned(),
                    );
                }
            }
            let plan = rdb.explain_stmts(stmts, fmt, None).map_err(format_lin_err)?;
            Ok(json!({
                "format": fmt_str,
                "plan": plan,
            }))
        })
    }

    fn tool_scalar(&self, args: &Map<String, Value>) -> Result<Value, String> {
        let query = req_str(args, "query")?;
        let params_obj = opt_obj(args, "params")?;
        self.with_db(|db| {
            let rdb = db.reader();
            let cell = if let Some(p_obj) = params_obj
                && !p_obj.is_empty()
            {
                let prepared = db.prepare_named(query).map_err(format_lin_err)?;
                let pairs = build_named_params_for(Some(p_obj), prepared.parameter_names())?;
                let refs: Vec<(&str, AstValue)> =
                    pairs.iter().map(|(k, v)| (k.as_str(), v.clone())).collect();
                prepared
                    .query_read(&rdb, &refs)
                    .and_then(|h| h.scalar())
                    .map_err(format_lin_err)?
            } else {
                let prep = rdb.prepare(query).map_err(format_lin_err)?;
                prep.scalar_read(&rdb).map_err(format_lin_err)?
            };
            Ok(json!({
                "value": cell_to_json(&cell),
                "gen": rdb.stats().r#gen,
            }))
        })
    }

    fn tool_batch(&self, args: &Map<String, Value>) -> Result<Value, String> {
        let query = req_str(args, "query")?;
        let max_rows = opt_usize(args, "max_rows", 1000, 1, 10_000)?;
        self.with_db(|db| {
            let rdb = db.reader();
            let prep = rdb.prepare(query).map_err(format_lin_err)?;
            if !prep.schema_info(db).is_read_only {
                return Err("`lin_batch` accepts read-only analytical queries only".to_owned());
            }
            let batch = prep.run_batch_read(&rdb).map_err(format_lin_err)?;
            Ok(record_batch_to_json(&batch, max_rows, rdb.stats().r#gen))
        })
    }

    fn tool_check_syntax(&self, args: &Map<String, Value>) -> Result<Value, String> {
        let source = req_str(args, "source")?;
        self.with_db(|db| match db.prepare(source) {
            Ok(prep) => {
                let info = prep.schema_info(db);
                let fields: Vec<Value> = info
                    .output_fields
                    .iter()
                    .map(|(n, ty)| json!({ "name": n, "type": ty }))
                    .collect();
                Ok(json!({
                    "valid": true,
                    "read_only": info.is_read_only,
                    "target_collection": info.target_collection,
                    "output_fields": fields,
                    "catalog_hash": format!("{:016x}", info.catalog_hash),
                }))
            }
            Err(single_err) => match crate::parse::parse_statement_batch(source) {
                Ok(stmts) if stmts.len() > 1 => {
                    match crate::check::check_program(&stmts, &db.catalog) {
                        Ok(_) => {
                            let read_only = stmts.iter().all(|s| {
                                matches!(
                                    s,
                                    crate::ast::Stmt::Query(_)
                                        | crate::ast::Stmt::Let { .. }
                                        | crate::ast::Stmt::IdbSlice { .. }
                                )
                            });
                            Ok(json!({
                                "valid": true,
                                "read_only": read_only,
                                "statement_count": stmts.len(),
                                "output_fields": [],
                                "catalog_hash": format!("{:016x}", db.catalog.hash_u64()),
                            }))
                        }
                        Err(chk_err) => Ok(json!({
                            "valid": false,
                            "error": error_to_json(&chk_err),
                        })),
                    }
                }
                _ => Ok(json!({
                    "valid": false,
                    "error": error_to_json(&single_err),
                })),
            },
        })
    }

    fn tool_execute(
        &self,
        ctx: &RequestContext,
        args: &Map<String, Value>,
    ) -> Result<Value, String> {
        let stmt = req_str(args, "statement")?;
        let returning = opt_bool(args, "returning", false)?;
        let params_obj = opt_obj(args, "params")?;

        let result = self.with_db(|db| {
            let single_prep = db.prepare(stmt).ok();
            let is_ro_stmt = single_prep
                .as_ref()
                .is_some_and(|p| p.schema_info(db).is_read_only);
            if !is_ro_stmt {
                self.ensure_writable("lin_execute")?;
            }
            if returning {
                let receipt = db.execute_returning(stmt).map_err(format_lin_err)?;
                let old_rows: Vec<Value> = receipt.old_rows.iter().map(row_to_json).collect();
                let new_rows: Vec<Value> = receipt.new_rows.iter().map(row_to_json).collect();
                return Ok((
                    !is_ro_stmt,
                    json!({
                        "affected": receipt.affected,
                        "old_rows": old_rows,
                        "new_rows": new_rows,
                        "gen": db.r#gen(),
                    }),
                ));
            }
            if let Some(p_obj) = params_obj
                && !p_obj.is_empty()
            {
                let prepared = db.prepare_named(stmt).map_err(format_lin_err)?;
                let pairs = build_named_params_for(Some(p_obj), prepared.parameter_names())?;
                let refs: Vec<(&str, AstValue)> =
                    pairs.iter().map(|(k, v)| (k.as_str(), v.clone())).collect();
                let handle = prepared.query(db, &refs).map_err(format_lin_err)?;
                return Ok((!is_ro_stmt, handle_to_json(&handle, 1000, None)));
            }
            match db.run(stmt) {
                Ok(handle) => Ok((!is_ro_stmt, handle_to_json(&handle, 1000, None))),
                Err(run_err) => {
                    if stmt.contains(';')
                        && let Ok(stmts) = crate::parse::parse_statement_batch(stmt)
                        && stmts.len() > 1
                    {
                        let batch_rec = db.execute_batch(stmt).map_err(format_lin_err)?;
                        let total_rows = batch_rec.last_rows.len();
                        let rows_json: Vec<Value> = batch_rec
                            .last_rows
                            .iter()
                            .take(1000)
                            .map(row_to_json)
                            .collect();
                        return Ok((
                            true,
                            json!({
                                "rows": rows_json,
                                "returned_rows": rows_json.len(),
                                "total_rows": total_rows,
                                "truncated": total_rows > 1000,
                                "gen": batch_rec.committed_generation,
                                "n": batch_rec.total_rows_affected,
                                "statement_count": batch_rec.statement_count,
                                "elapsed_ms": (batch_rec.elapsed_us as f64) / 1000.0,
                            }),
                        ));
                    }
                    Err(format_lin_err(run_err))
                }
            }
        })?;

        if result.0 {
            ctx.notify_resource_updated(STATS_RESOURCE_URI);
            ctx.notify_resource_updated(CATALOG_RESOURCE_URI);
        }
        Ok(result.1)
    }

    fn tool_transaction(
        &self,
        ctx: &RequestContext,
        args: &Map<String, Value>,
    ) -> Result<Value, String> {
        let dry_run = opt_bool(args, "dry_run", false)?;
        if !dry_run {
            self.ensure_writable("lin_transaction")?;
        }
        let Some(arr) = args.get("statements").and_then(Value::as_array) else {
            return Err("`statements` must be a non-empty array of LinQL strings".to_owned());
        };
        if arr.is_empty() || arr.len() > 256 {
            return Err("`statements` must contain 1..=256 items".to_owned());
        }
        let mut stmts = Vec::with_capacity(arr.len());
        for (idx, v) in arr.iter().enumerate() {
            let Some(s) = v.as_str() else {
                return Err(format!("`statements[{idx}]` must be a string"));
            };
            stmts.push(s);
        }

        let res = self.with_db(|db| {
            let base_gen = db.r#gen();
            let mut tx = db.transaction().map_err(format_lin_err)?;
            let mut step_receipts = Vec::with_capacity(stmts.len());
            for (idx, src) in stmts.iter().enumerate() {
                if ctx.is_cancelled() {
                    let _ = tx.rollback();
                    return Err("transaction cancelled".to_owned());
                }
                match tx.run(src) {
                    Ok(h) => {
                        let sample: Vec<Value> = h.rows.iter().take(100).map(row_to_json).collect();
                        step_receipts.push(json!({
                            "step": idx,
                            "n": h.done.n,
                            "returned_rows": sample.len(),
                            "rows": sample,
                            "message": h.message,
                        }));
                    }
                    Err(e) => {
                        let _ = tx.rollback();
                        return Err(format!(
                            "transaction step {idx} failed (rolled back): {}",
                            e.message
                        ));
                    }
                }
            }
            if dry_run {
                tx.rollback().map_err(format_lin_err)?;
                Ok((
                    false,
                    json!({
                        "committed": false,
                        "dry_run": true,
                        "base_gen": base_gen,
                        "gen": db.r#gen(),
                        "steps": step_receipts,
                    }),
                ))
            } else {
                tx.commit().map_err(format_lin_err)?;
                Ok((
                    true,
                    json!({
                        "committed": true,
                        "dry_run": false,
                        "base_gen": base_gen,
                        "gen": db.r#gen(),
                        "steps": step_receipts,
                    }),
                ))
            }
        })?;

        if res.0 {
            ctx.notify_resource_updated(STATS_RESOURCE_URI);
            ctx.notify_resource_updated(CATALOG_RESOURCE_URI);
        }
        Ok(res.1)
    }

    fn tool_insert_rows(
        &self,
        ctx: &RequestContext,
        args: &Map<String, Value>,
    ) -> Result<Value, String> {
        self.ensure_writable("lin_insert_rows")?;
        let collection = req_str(args, "collection")?;
        validate_ident(collection, "collection")?;
        let Some(rows_arr) = args.get("rows").and_then(Value::as_array) else {
            return Err("`rows` must be a non-empty array of JSON objects".to_owned());
        };
        if rows_arr.is_empty() || rows_arr.len() > 10_000 {
            return Err("`rows` must contain 1..=10000 objects".to_owned());
        }
        let batch = json_objects_to_record_batch(rows_arr)?;
        let out = self.with_db(|db| {
            let done = db
                .insert_batch(collection, &batch)
                .map_err(format_lin_err)?;
            Ok(json!({
                "collection": collection,
                "inserted": done.n,
                "gen": done.r#gen,
            }))
        })?;
        ctx.notify_resource_updated(STATS_RESOURCE_URI);
        Ok(out)
    }

    fn tool_search(&self, args: &Map<String, Value>) -> Result<Value, String> {
        let collection = opt_str(args, "collection")?.unwrap_or("docs");
        validate_ident(collection, "collection")?;
        let query = req_str(args, "query")?;
        let mode = opt_str(args, "mode")?.unwrap_or("hybrid");
        if !matches!(mode, "hybrid" | "lex" | "bm25" | "vec") {
            return Err(format!(
                "invalid search `mode` `{mode}` (expected hybrid|lex|bm25|vec)"
            ));
        }
        let limit = opt_usize(args, "limit", 10, 1, 500)?;
        let filter = opt_str(args, "filter")?;
        let fields = opt_str_list(args, "fields")?;

        let mut linql = String::from(collection);
        if let Some(pred) = filter
            && !pred.trim().is_empty()
        {
            validate_single_filter_pred(pred.trim())?;
            linql.push_str(" | ");
            linql.push_str(pred.trim());
        }
        let mode_kw = match mode {
            "lex" => "search lex ",
            "bm25" => "search bm25 ",
            "vec" => "search vec ",
            _ => "search ",
        };
        linql.push_str(" | ");
        linql.push_str(mode_kw);
        linql.push_str(&quote_linql_str(query));
        if let Some(ref cols) = fields
            && !cols.is_empty()
        {
            for col in cols {
                validate_field_ident(col)?;
            }
            linql.push_str(" | { ");
            linql.push_str(&cols.join(", "));
            linql.push_str(" }");
        }
        linql.push_str(&format!(" | take {limit}"));

        self.with_db(|db| {
            let rdb = db.reader();
            let h = rdb.run(&linql).map_err(format_lin_err)?;
            let mut res = handle_to_json(&h, limit, None);
            if let Some(obj) = res.as_object_mut() {
                obj.insert("linql".to_owned(), Value::String(linql));
                obj.insert("mode".to_owned(), Value::String(mode.to_owned()));
            }
            Ok(res)
        })
    }

    fn tool_graph_hop(&self, args: &Map<String, Value>) -> Result<Value, String> {
        let collection = opt_str(args, "collection")?.unwrap_or("docs");
        validate_ident(collection, "collection")?;
        let rel = req_str(args, "rel")?;
        validate_ident(rel, "rel")?;
        let depth = opt_usize(args, "depth", 1, 1, 6)?;
        let reverse = opt_bool(args, "reverse", false)?;
        let limit = opt_usize(args, "limit", 100, 1, 1000)?;
        let start_id = opt_str(args, "start_id")?;
        let filter = opt_str(args, "filter")?;
        let fields = opt_str_list(args, "fields")?;

        let mut linql = String::from(collection);
        if let Some(id_val) = start_id {
            linql.push_str(" | id == ");
            linql.push_str(&quote_linql_str(id_val));
        } else if let Some(pred) = filter
            && !pred.trim().is_empty()
        {
            validate_single_filter_pred(pred.trim())?;
            linql.push_str(" | ");
            linql.push_str(pred.trim());
        }
        if reverse {
            if depth == 1 {
                linql.push_str(&format!(" | match <-{rel}- peer"));
            } else {
                linql.push_str(&format!(" | match <-{rel}*1..{depth}- peer"));
            }
        } else if depth == 1 {
            linql.push_str(&format!(" | hop {rel}"));
        } else {
            linql.push_str(&format!(" | hop {rel} depth={depth}"));
        }
        if let Some(ref cols) = fields
            && !cols.is_empty()
        {
            for col in cols {
                validate_field_ident(col)?;
            }
            linql.push_str(" | { ");
            if reverse {
                let prefixed: Vec<String> = cols
                    .iter()
                    .map(|c| {
                        if c.starts_with("peer.") {
                            c.clone()
                        } else {
                            format!("peer.{c}")
                        }
                    })
                    .collect();
                linql.push_str(&prefixed.join(", "));
            } else {
                linql.push_str(&cols.join(", "));
            }
            linql.push_str(" }");
        }
        linql.push_str(&format!(" | take {limit}"));

        self.with_db(|db| {
            let rdb = db.reader();
            let h = rdb.run(&linql).map_err(format_lin_err)?;
            let mut res = handle_to_json(&h, limit, None);
            if reverse && let Some(rows_arr) = res.get_mut("rows").and_then(Value::as_array_mut) {
                for row_val in rows_arr.iter_mut() {
                    if let Some(row_obj) = row_val.as_object_mut() {
                        let mut stripped = Map::new();
                        for (k, v) in row_obj.iter() {
                            if let Some(rest) = k.strip_prefix("peer.") {
                                stripped.insert(rest.to_owned(), v.clone());
                            }
                        }
                        if !stripped.is_empty() {
                            *row_obj = stripped;
                        }
                    }
                }
            }
            if let Some(obj) = res.as_object_mut() {
                obj.insert("linql".to_owned(), Value::String(linql));
            }
            Ok(res)
        })
    }

    fn tool_graph_edges(&self, args: &Map<String, Value>) -> Result<Value, String> {
        let rel_filter = opt_str(args, "rel")?;
        let from_filter = opt_str(args, "from")?;
        let to_filter = opt_str(args, "to")?;
        let limit = opt_usize(args, "limit", 200, 1, 5000)?;

        self.with_db(|db| {
            let (base_rel, is_rev, from_col, to_col) = if let Some(r) = rel_filter {
                let (base, rev) = db.catalog.resolve_reverse_chain(r);
                // Columns come from the declared name: a `reverse` alias mirrors its base once
                // per flip, so its own definition names the collections on each logical side.
                // The chain only decides which stored relation the edges live in.
                let (fc, tc) = db
                    .catalog
                    .rel(r)
                    .map(|def| {
                        let fc = def
                            .from_col
                            .as_deref()
                            .filter(|&c| c != "any")
                            .unwrap_or("docs")
                            .to_owned();
                        let tc = def
                            .to_col
                            .as_deref()
                            .filter(|&c| c != "any")
                            .unwrap_or("docs")
                            .to_owned();
                        (fc, tc)
                    })
                    .unwrap_or_else(|| ("docs".to_owned(), "docs".to_owned()));
                (Some(base.to_owned()), rev, fc, tc)
            } else {
                (None, false, "docs".to_owned(), "docs".to_owned())
            };
            db.require_read_col(&from_col).map_err(format_lin_err)?;
            if to_col != from_col {
                db.require_read_col(&to_col).map_err(format_lin_err)?;
            }
            let rls_now = crate::store::now_ms();
            let check_edge = |edge: &crate::store::Edge| -> Option<Value> {
                if let Some(ref want_rel) = base_rel
                    && edge.rel != *want_rel
                {
                    return None;
                }
                let (eff_from, eff_to, eff_rel) = if is_rev {
                    (
                        edge.to.as_str(),
                        edge.from.as_str(),
                        rel_filter.unwrap_or(edge.rel.as_str()),
                    )
                } else {
                    (edge.from.as_str(), edge.to.as_str(), edge.rel.as_str())
                };
                if let Some(f) = from_filter
                    && eff_from != f
                {
                    return None;
                }
                if let Some(t) = to_filter
                    && eff_to != t
                {
                    return None;
                }
                let (e_from_col, e_to_col) = if rel_filter.is_some() {
                    (from_col.as_str(), to_col.as_str())
                } else if let Some(def) = db.catalog.rel(eff_rel) {
                    (
                        def.from_col
                            .as_deref()
                            .filter(|&c| c != "any")
                            .unwrap_or("docs"),
                        def.to_col
                            .as_deref()
                            .filter(|&c| c != "any")
                            .unwrap_or("docs"),
                    )
                } else {
                    ("docs", "docs")
                };
                if db.require_read_col(e_from_col).is_err()
                    || db.require_read_col(e_to_col).is_err()
                {
                    return None;
                }
                if (db.has_active_graph_rls(e_from_col)
                    && !db.vertex_passes_rls(e_from_col, eff_from, rls_now))
                    || (db.has_active_graph_rls(e_to_col)
                        && !db.vertex_passes_rls(e_to_col, eff_to, rls_now))
                {
                    return None;
                }
                Some(json!({
                    "from": eff_from,
                    "rel": eff_rel,
                    "to": eff_to,
                }))
            };

            let total_edges = db.store.total_edge_count();
            let mut matched = Vec::new();
            for edge in db.store.edges.iter() {
                if let Some(v) = check_edge(edge) {
                    matched.push(v);
                    if matched.len() >= limit {
                        break;
                    }
                }
            }
            if matched.len() < limit
                && let Some(ref cg) = db.store.cold_graph
            {
                for edge in cg.materialize_edges() {
                    if let Some(v) = check_edge(&edge) {
                        matched.push(v);
                        if matched.len() >= limit {
                            break;
                        }
                    }
                }
            }
            Ok(json!({
                "total_edges": total_edges,
                "returned": matched.len(),
                "edges": matched,
            }))
        })
    }

    fn tool_catalog(&self) -> Result<Value, String> {
        self.with_db(|db| Ok(catalog_introspection_json(db)))
    }

    fn tool_collections(&self) -> Result<Value, String> {
        self.with_db(|db| {
            let info = crate::migration::inspect_db_catalog(db);
            let mut items = Vec::with_capacity(info.collections.len());
            for (name, col) in &info.collections {
                let row_count = db.store.get_col_count(name);
                let cluster_key = db.cluster_key(name);
                items.push(json!({
                    "name": name,
                    "rows": row_count,
                    "append_only": col.append_only,
                    "field_count": col.fields.len(),
                    "fts_fields": col.fts_fields,
                    "indexes": col.indexes,
                    "cluster_key": cluster_key,
                }));
            }
            Ok(json!({
                "schema_hash": info.schema_hash,
                "collections": items,
            }))
        })
    }

    fn tool_collection_info(&self, args: &Map<String, Value>) -> Result<Value, String> {
        let collection = req_str(args, "collection")?;
        validate_ident(collection, "collection")?;
        let sample_n = opt_usize(args, "sample_rows", 5, 0, 50)?;
        self.with_db(|db| collection_detail_json(db, collection, sample_n))
    }

    fn tool_indexes(&self, args: &Map<String, Value>) -> Result<Value, String> {
        let col_filter = opt_str(args, "collection")?;
        self.with_db(|db| {
            let info = crate::migration::inspect_db_catalog(db);
            let scalar: Vec<Value> = info
                .scalar_indexes
                .values()
                .filter(|ix| col_filter.is_none_or(|c| ix.collection == c))
                .map(|ix| {
                    json!({
                        "label": ix.label,
                        "collection": ix.collection,
                        "unique": ix.unique,
                        "fields": ix.fields,
                        "partial_pred": ix.partial_pred,
                    })
                })
                .collect();
            let fts: Map<String, Value> = info
                .fts_fields
                .into_iter()
                .filter(|(c, _)| col_filter.is_none_or(|want| c == want))
                .map(|(k, v)| (k, json!(v)))
                .collect();
            Ok(json!({
                "schema_hash": info.schema_hash,
                "scalar_indexes": scalar,
                "fts_fields": fts,
            }))
        })
    }

    fn tool_relations(&self) -> Result<Value, String> {
        self.with_db(|db| {
            let info = crate::migration::inspect_db_catalog(db);
            let rels: Vec<Value> = info
                .relations
                .values()
                .map(|r| {
                    json!({
                        "name": r.name,
                        "stub": r.stub,
                        "reverse_of": r.reverse_of,
                    })
                })
                .collect();
            let fks: Vec<Value> = info
                .foreign_keys
                .iter()
                .map(|fk| {
                    json!({
                        "from_collection": fk.from_col,
                        "from_field": fk.from_field,
                        "to_collection": fk.to_col,
                        "to_field": fk.to_field,
                        "session": fk.session,
                    })
                })
                .collect();
            Ok(json!({
                "relations": rels,
                "foreign_keys": fks,
                "total_edges": db.store.total_edge_count(),
            }))
        })
    }

    fn tool_stats(&self) -> Result<Value, String> {
        self.with_db(|db| Ok(stats_json(db, self.data_dir.as_deref(), self.follower)))
    }

    fn tool_health(&self) -> Result<Value, String> {
        self.with_db(|db| {
            Ok(health_json(
                db,
                self.data_dir.as_deref(),
                self.follower,
                self.read_only,
            ))
        })
    }

    fn tool_inspect_wal(&self, args: &Map<String, Value>) -> Result<Value, String> {
        let max_frames = opt_usize(args, "max_frames", 200, 1, 5000)?;
        let wal_path = if let Some(explicit) = opt_str(args, "path")? {
            let validated = self.with_db(|db| self.validate_mcp_file_path(db, explicit))?;
            self.ensure_within_active_data_dir(&validated, "lin_inspect_wal")?;
            validated
        } else if let Some(ref dir) = self.data_dir {
            crate::persist::log_path(dir)
        } else {
            return Ok(json!({
                "mode": "memory",
                "exists": false,
                "frame_count": 0,
                "valid_prefix_bytes": 0,
                "frames": [],
            }));
        };
        if !wal_path.exists() {
            return Ok(json!({
                "exists": false,
                "path": wal_path.display().to_string(),
                "frame_count": 0,
                "valid_prefix_bytes": 0,
                "frames": [],
            }));
        }
        let rep = crate::persist::inspect_wal_file(&wal_path).map_err(format_lin_err)?;
        let total = rep.frames.len();
        let frames: Vec<Value> = rep
            .frames
            .iter()
            .take(max_frames)
            .map(|f| {
                json!({
                    "frame_index": f.frame_index,
                    "byte_offset": f.byte_offset,
                    "byte_len": f.byte_len,
                    "codec": f.codec,
                    "gen": f.r#gen,
                    "next_id": f.next_id,
                    "pack_kind": f.pack_kind,
                    "crc_valid": f.crc_valid,
                })
            })
            .collect();
        Ok(json!({
            "exists": true,
            "path": wal_path.display().to_string(),
            "frame_count": total,
            "returned_frames": frames.len(),
            "valid_prefix_bytes": rep.valid_prefix_bytes,
            "damaged_offset": rep.damaged_offset,
            "damaged_reason": rep.damaged_reason,
            "frames": frames,
        }))
    }

    fn tool_inspect_storage(&self, args: &Map<String, Value>) -> Result<Value, String> {
        let dir = if let Some(explicit) = opt_str(args, "dir")? {
            let validated = self.with_db(|db| self.validate_mcp_file_path(db, explicit))?;
            self.ensure_within_active_data_dir(&validated, "lin_inspect_storage")?;
            validated
        } else if let Some(ref active) = self.data_dir {
            active.clone()
        } else {
            return Ok(json!({
                "mode": "memory",
                "exists": false,
                "note": "Server is running in-memory without a durable `--data` directory; pass `dir` to inspect an on-disk store.",
            }));
        };
        let snap_path = crate::persist::snapshot_path(&dir);
        let wal_path = crate::persist::log_path(&dir);
        let snap_rep = crate::persist::inspect_snapshot_file(&snap_path).map_err(format_lin_err)?;
        let wal_rep = if wal_path.exists() {
            Some(crate::persist::inspect_wal_file(&wal_path).map_err(format_lin_err)?)
        } else {
            None
        };
        let recovery = crate::persist::dry_run_recovery(&dir).map_err(format_lin_err)?;
        let head = crate::persist::read_head(&dir).ok().flatten();
        Ok(json!({
            "dir": dir.display().to_string(),
            "exists": dir.exists(),
            "head": head.map(|h| json!({
                "gen": h.r#gen,
                "catalog_hash": h.catalog_hash,
                "embed_id": h.embed_id,
            })),
            "snapshot": {
                "exists": snap_rep.exists,
                "byte_len": snap_rep.byte_len,
                "format_version": snap_rep.format_version,
                "crc_trailer_present": snap_rep.crc_trailer_present,
                "crc_valid": snap_rep.crc_valid,
                "gen": snap_rep.r#gen,
                "collection_count": snap_rep.collection_count,
                "cold_collections": snap_rep.cold_collections,
            },
            "wal": wal_rep.as_ref().map(|w| json!({
                "exists": true,
                "frame_count": w.frames.len(),
                "valid_prefix_bytes": w.valid_prefix_bytes,
                "damaged_offset": w.damaged_offset,
                "damaged_reason": w.damaged_reason,
            })).unwrap_or_else(|| json!({
                "exists": false,
                "frame_count": 0,
                "valid_prefix_bytes": 0,
            })),
            "recovery_dry_run": {
                "snapshot_gen": recovery.snapshot_gen,
                "head_gen": recovery.head_gen,
                "replayable_frames": recovery.replayable_frames,
                "final_gen": recovery.final_gen,
                "truncate_to_offset": recovery.truncate_to_offset,
                "damaged_offset": recovery.damaged_offset,
                "decision_log": recovery.decision_log,
            }
        }))
    }

    fn tool_checkpoint(&self, ctx: &RequestContext) -> Result<Value, String> {
        self.ensure_writable("lin_checkpoint")?;
        let out = self.with_db(|db| {
            db.checkpoint().map_err(format_lin_err)?;
            let s = db.stats();
            Ok(json!({
                "checkpointed": true,
                "gen": s.r#gen,
                "log_bytes": s.log_bytes,
                "writes_since_snapshot": s.writes_since_snapshot,
            }))
        })?;
        ctx.notify_resource_updated(STATS_RESOURCE_URI);
        Ok(out)
    }

    fn tool_backup_export(&self, args: &Map<String, Value>) -> Result<Value, String> {
        self.ensure_writable("lin_backup_export")?;
        let path = req_str(args, "path")?;
        self.with_db(|db| {
            let safe_path = self.validate_mcp_file_path(db, path)?;
            db.export_backup(&safe_path).map_err(format_lin_err)?;
            let bytes = std::fs::metadata(&safe_path).map_or(0, |m| m.len());
            Ok(json!({
                "exported": true,
                "path": path,
                "bytes": bytes,
                "gen": db.r#gen(),
            }))
        })
    }

    fn tool_backup_verify(&self, args: &Map<String, Value>) -> Result<Value, String> {
        let path = req_str(args, "path")?;
        let safe_path = self.with_db(|db| self.validate_mcp_file_path(db, path))?;
        if self.read_only || self.follower {
            self.ensure_within_active_data_dir(&safe_path, "lin_backup_verify")?;
        }
        let snap = crate::persist::read_backup(&safe_path).map_err(format_lin_err)?;
        let total_rows: usize = snap.collections.values().map(Vec::len).sum();
        Ok(json!({
            "valid": true,
            "path": path,
            "gen": snap.r#gen,
            "catalog_hash": snap.catalog_hash,
            "embed_id": snap.embed_id,
            "collections": snap.collections.len(),
            "rows": total_rows,
            "edges": snap.edges.len(),
        }))
    }

    fn tool_import_rows(
        &self,
        ctx: &RequestContext,
        args: &Map<String, Value>,
    ) -> Result<Value, String> {
        self.ensure_writable("lin_import_rows")?;
        let collection = req_str(args, "collection")?;
        validate_ident(collection, "collection")?;
        let fmt = req_str(args, "format")?;
        if fmt != "jsonl" && fmt != "csv" {
            return Err(format!(
                "unsupported import `format` `{fmt}` (expected jsonl|csv)"
            ));
        }
        let batch_size = opt_usize(args, "batch_size", 1024, 1, 65_536)?;
        let path_opt = opt_str(args, "path")?;
        let content_opt = opt_str(args, "content")?;
        if path_opt.is_none() && content_opt.is_none() {
            return Err("`lin_import_rows` requires either `path` or inline `content`".to_owned());
        }

        let limits = crate::io_formats::ImportLimits {
            batch_size,
            ..crate::io_formats::ImportLimits::default()
        };
        let mapping = crate::io_formats::ImportSchemaMapping::default();
        let cancel_tok = ctx.cancel_token().clone();

        let out = self.with_db(|db| {
            let mut progress = |bytes: u64, rows: usize| {
                ctx.report_progress(
                    rows as f64,
                    None,
                    Some(&format!("imported {rows} rows ({bytes} B)")),
                );
            };
            let is_cancelled = || cancel_tok.is_cancelled();
            let receipt = if let Some(path) = path_opt {
                let safe_path = self.validate_mcp_file_path(db, path)?;
                let f =
                    std::fs::File::open(&safe_path).map_err(|e| format!("open `{path}`: {e}"))?;
                let mut reader = std::io::BufReader::new(f);
                if fmt == "jsonl" {
                    crate::io_formats::import_jsonl_reader(
                        db,
                        collection,
                        &mut reader,
                        &limits,
                        &mapping,
                        None,
                        &mut progress,
                        &is_cancelled,
                    )
                } else {
                    crate::io_formats::import_csv_reader(
                        db,
                        collection,
                        &mut reader,
                        &limits,
                        &mapping,
                        None,
                        &mut progress,
                        &is_cancelled,
                    )
                }
                .map_err(format_lin_err)?
            } else {
                let inline = content_opt.unwrap_or("");
                let mut cursor = Cursor::new(inline.as_bytes());
                if fmt == "jsonl" {
                    crate::io_formats::import_jsonl_reader(
                        db,
                        collection,
                        &mut cursor,
                        &limits,
                        &mapping,
                        None,
                        &mut progress,
                        &is_cancelled,
                    )
                } else {
                    crate::io_formats::import_csv_reader(
                        db,
                        collection,
                        &mut cursor,
                        &limits,
                        &mapping,
                        None,
                        &mut progress,
                        &is_cancelled,
                    )
                }
                .map_err(format_lin_err)?
            };
            Ok(json!({
                "collection": collection,
                "format": fmt,
                "imported_rows": receipt.imported_rows,
                "skipped_rows": receipt.skipped_rows,
                "rejected_rows": receipt.rejected_rows,
                "bytes_read": receipt.bytes_read,
                "batches_committed": receipt.batches_committed,
                "gen": db.r#gen(),
            }))
        })?;
        ctx.notify_resource_updated(STATS_RESOURCE_URI);
        Ok(out)
    }

    fn tool_export_rows(&self, args: &Map<String, Value>) -> Result<Value, String> {
        let query = req_str(args, "query")?;
        let fmt = req_str(args, "format")?;
        if fmt != "jsonl" && fmt != "csv" {
            return Err(format!(
                "unsupported export `format` `{fmt}` (expected jsonl|csv)"
            ));
        }
        let path_opt = opt_str(args, "path")?;
        if path_opt.is_some() {
            self.ensure_writable("lin_export_rows")?;
        }

        self.with_db(|db| {
            let prep = db.prepare(query).map_err(format_lin_err)?;
            if !prep.schema_info(db).is_read_only {
                return Err("`lin_export_rows` requires a read-only LinQL query".to_owned());
            }
            if let Some(path) = path_opt {
                let safe_path = self.validate_mcp_file_path(db, path)?;
                let count = if fmt == "jsonl" {
                    crate::io_formats::export_jsonl_path(db, query, &safe_path)
                } else {
                    crate::io_formats::export_csv_path(db, query, &safe_path)
                }
                .map_err(format_lin_err)?;
                return Ok(json!({
                    "format": fmt,
                    "rows_exported": count,
                    "path": path,
                }));
            }
            let mut buf = Vec::new();
            let count = if fmt == "jsonl" {
                crate::io_formats::export_jsonl_writer(db, query, &mut buf)
            } else {
                crate::io_formats::export_csv_writer(db, query, &mut buf)
            }
            .map_err(format_lin_err)?;
            const MAX_INLINE_EXPORT: usize = 1024 * 1024;
            let truncated = buf.len() > MAX_INLINE_EXPORT;
            if truncated {
                buf.truncate(MAX_INLINE_EXPORT);
            }
            let content = String::from_utf8_lossy(&buf).into_owned();
            Ok(json!({
                "format": fmt,
                "rows_exported": count,
                "truncated": truncated,
                "content": content,
            }))
        })
    }

    fn tool_cold_cluster(&self, args: &Map<String, Value>) -> Result<Value, String> {
        let collection = req_str(args, "collection")?;
        validate_ident(collection, "collection")?;
        let clear = opt_bool(args, "clear", false)?;
        let field = opt_str(args, "field")?;
        if clear || field.is_some() {
            self.ensure_writable("lin_cold_cluster")?;
        }
        self.with_db(|db| {
            if clear {
                db.set_cluster_key(collection, None)
                    .map_err(format_lin_err)?;
            } else if let Some(f) = field {
                db.set_cluster_key(collection, Some(f))
                    .map_err(format_lin_err)?;
            }
            Ok(json!({
                "collection": collection,
                "cluster_key": db.cluster_key(collection),
                "disk_backed": db.store.is_disk_backed(collection),
                "cold": db.stats().cold,
            }))
        })
    }

    fn tool_cold_compact(
        &self,
        ctx: &RequestContext,
        args: &Map<String, Value>,
    ) -> Result<Value, String> {
        self.ensure_writable("lin_cold_compact")?;
        let collection = req_str(args, "collection")?;
        validate_ident(collection, "collection")?;
        let out = self.with_db(|db| {
            db.compact_collection(collection).map_err(format_lin_err)?;
            Ok(json!({
                "collection": collection,
                "compacted": true,
                "gen": db.r#gen(),
            }))
        })?;
        ctx.notify_resource_updated(STATS_RESOURCE_URI);
        Ok(out)
    }

    fn tool_upsert_property_edge(
        &self,
        ctx: &RequestContext,
        args: &Map<String, Value>,
    ) -> Result<Value, String> {
        self.ensure_writable("lin_upsert_property_edge")?;
        let rel = req_str(args, "rel")?;
        validate_ident(rel, "rel")?;
        let from = req_str(args, "from")?;
        let to = req_str(args, "to")?;
        let weight = match args.get("weight") {
            None | Some(Value::Null) => 1.0,
            Some(Value::Number(n)) => n
                .as_f64()
                .ok_or_else(|| "`weight` must be a finite number".to_owned())?,
            Some(_) => return Err("`weight` must be a number".to_owned()),
        };
        let props = match args.get("props") {
            None | Some(Value::Null) => json!({}),
            Some(v @ Value::Object(_)) => v.clone(),
            Some(_) => return Err("`props` must be a JSON object".to_owned()),
        };
        let out = self.with_db(|db| {
            db.upsert_property_edge(rel, from, to, weight, props.clone())
                .map_err(format_lin_err)?;
            Ok(json!({
                "rel": rel,
                "from": from,
                "to": to,
                "weight": weight,
                "props": props,
                "gen": db.r#gen(),
            }))
        })?;
        ctx.notify_resource_updated(STATS_RESOURCE_URI);
        Ok(out)
    }

    fn tool_graph_rag(&self, args: &Map<String, Value>) -> Result<Value, String> {
        let collection = opt_str(args, "collection")?.unwrap_or("docs");
        validate_ident(collection, "collection")?;
        let query = req_str(args, "query")?;
        let rel = opt_str(args, "rel")?.unwrap_or("wikilink");
        validate_ident(rel, "rel")?;
        let limit = opt_usize(args, "limit", 10, 1, 200)?;
        self.with_db(|db| {
            let hits = db
                .graph_rag(
                    collection,
                    query,
                    rel,
                    &crate::graph_analytics::GraphRagConfig::default(),
                    limit,
                )
                .map_err(format_lin_err)?;
            let items: Vec<Value> = hits
                .iter()
                .map(|h| {
                    json!({
                        "key": h.key,
                        "total_score": h.total_score,
                        "bm25_score": h.bm25_score,
                        "vec_score": h.vec_score,
                        "graph_ppr_score": h.graph_ppr_score,
                        "highlighted_snippet": h.highlighted_snippet,
                        "row": row_to_json(&h.row),
                    })
                })
                .collect();
            Ok(json!({
                "collection": collection,
                "query": query,
                "rel": rel,
                "returned_hits": items.len(),
                "hits": items,
                "gen": db.r#gen(),
            }))
        })
    }

    fn tool_graph_algo(&self, args: &Map<String, Value>) -> Result<Value, String> {
        let algo = req_str(args, "algorithm")?;
        let collection = opt_str(args, "collection")?.unwrap_or("docs");
        validate_ident(collection, "collection")?;
        let rel = opt_str(args, "rel")?.unwrap_or("wikilink");
        validate_ident(rel, "rel")?;
        let limit = opt_usize(args, "limit", 25, 1, 1000)?;
        self.with_db(|db| {
            if algo != "shortest_property_path"
                && collection != "docs"
                && db.has_active_graph_rls(collection)
            {
                return Err(format!(
                    "RLS on `{collection}` is not supported by `{algo}` analytics; run it on `docs` or use `shortest_property_path`"
                ));
            }
            match algo {
            "pagerank" => {
                let ranked = db
                    .pagerank(
                        rel,
                        crate::graph_analytics::PageRankConfig::default(),
                        limit,
                    )
                    .map_err(format_lin_err)?;
                let vertices: Vec<Value> = ranked
                    .into_iter()
                    .map(|rv| json!({ "vertex": rv.vertex.as_ref(), "score": rv.score }))
                    .collect();
                Ok(json!({ "algorithm": "pagerank", "rel": rel, "vertices": vertices }))
            }
            "ppr" => {
                let seeds_vec = opt_str_list(args, "seeds")?.unwrap_or_default();
                if seeds_vec.is_empty() {
                    return Err("`ppr` requires non-empty `seeds` array".to_owned());
                }
                let seed_refs: Vec<(&str, f64)> =
                    seeds_vec.iter().map(|s| (s.as_str(), 1.0)).collect();
                let ranked = db
                    .personalized_pagerank(
                        rel,
                        &seed_refs,
                        crate::graph_analytics::PageRankConfig::default(),
                        limit,
                    )
                    .map_err(format_lin_err)?;
                let vertices: Vec<Value> = ranked
                    .into_iter()
                    .map(|rv| json!({ "vertex": rv.vertex.as_ref(), "score": rv.score }))
                    .collect();
                Ok(json!({ "algorithm": "ppr", "rel": rel, "vertices": vertices }))
            }
            "connected_components" => {
                let rep = db.connected_components(rel).map_err(format_lin_err)?;
                let assignments: Vec<Value> = rep
                    .assignments
                    .into_iter()
                    .take(limit)
                    .map(|(v, c)| json!({ "vertex": v.as_ref(), "component": c }))
                    .collect();
                Ok(json!({
                    "algorithm": "connected_components",
                    "rel": rel,
                    "num_vertices": rep.num_vertices,
                    "num_components": rep.num_components,
                    "largest_component_size": rep.largest_component_size,
                    "assignments": assignments,
                }))
            }
            "wcoj_triangles" => {
                let tris = db
                    .wcoj_triangles(rel, rel, rel, Some(limit))
                    .map_err(format_lin_err)?;
                let out_tris: Vec<Value> = tris
                    .into_iter()
                    .map(|(a, b, c)| json!([a.as_ref(), b.as_ref(), c.as_ref()]))
                    .collect();
                Ok(json!({
                    "algorithm": "wcoj_triangles",
                    "rel": rel,
                    "count": db.wcoj_triangle_count(rel, rel, rel),
                    "triangles": out_tris,
                }))
            }
            "shortest_property_path" => {
                let start = req_str(args, "start")?;
                let goal = req_str(args, "goal")?;
                let path = db
                    .shortest_property_path(
                        collection,
                        rel,
                        start,
                        goal,
                        crate::exec::graph_ops::GraphPathBudget::default(),
                    )
                    .map_err(format_lin_err)?;
                Ok(json!({
                    "algorithm": "shortest_property_path",
                    "found": path.is_some(),
                    "path": path,
                }))
            }
            other => Err(format!(
                "unsupported `algorithm` `{other}` (expected pagerank|ppr|connected_components|wcoj_triangles|shortest_property_path)"
            )),
            }
        })
    }

    fn tool_pitr_time_travel(&self, args: &Map<String, Value>) -> Result<Value, String> {
        let action = req_str(args, "action")?;
        match action {
            "verify_chain" => self.with_db(|db| {
                if let Some(policy) = db.capability_policy() {
                    policy
                        .check_stmt_allowed("query", Some("docs"))
                        .map_err(format_lin_err)?;
                }
                let rep = db.verify_wal_chain().map_err(format_lin_err)?;
                serde_json::to_value(rep).map_err(|e| e.to_string())
            }),
            "query_at_gen" => {
                let Some(dir) = self.data_dir.clone() else {
                    return Err("`query_at_gen` requires a durable `--data` directory".to_owned());
                };
                let target_gen = args
                    .get("target_gen")
                    .and_then(Value::as_u64)
                    .ok_or_else(|| "`query_at_gen` requires integer `target_gen`".to_owned())?;
                let query = req_str(args, "query")?;
                let limit = opt_usize(args, "limit", 200, 1, 5000)?;
                let (base_policy, active_filters) = self.with_db(|db| {
                    let filters: Vec<(String, crate::ast::Pred, Option<String>)> = db
                        .catalog
                        .collections
                        .iter()
                        .filter_map(|(cname, col)| {
                            col.filter
                                .as_ref()
                                .map(|f| (cname.clone(), f.clone(), col.filter_src.clone()))
                        })
                        .collect();
                    Ok((db.capability_policy().cloned(), filters))
                })?;
                let mut hist_db = Db::open_at_gen(&dir, target_gen).map_err(format_lin_err)?;
                // Propagate live RLS filters from the active catalog unless the caller holds
                // explicit `allow_bypass_rls`, preventing time-travel bypass of newer RLS policies!
                let can_bypass_rls = base_policy
                    .as_ref()
                    .is_some_and(|p| p.allow_bypass_rls);
                if !can_bypass_rls {
                    for (cname, pred, src) in active_filters {
                        if let Some(col) = hist_db.catalog.collections.get_mut(&cname) {
                            col.filter = Some(pred);
                            col.filter_src = src;
                        }
                    }
                }
                hist_db.set_capability_policy(base_policy);
                let rdb = hist_db.reader();
                let prep = rdb.prepare(query).map_err(format_lin_err)?;
                if !prep.schema_info(&hist_db).is_read_only {
                    return Err("`query_at_gen` accepts read-only LinQL queries only".to_owned());
                }
                let handle = prep.run_read(&rdb).map_err(format_lin_err)?;
                let mut out = handle_to_json(&handle, limit, None);
                if let Some(obj) = out.as_object_mut() {
                    obj.insert("target_gen".to_owned(), Value::from(target_gen));
                }
                Ok(out)
            }
            "clone_at_gen" => {
                self.ensure_writable("lin_pitr_time_travel")?;
                let Some(dir) = self.data_dir.clone() else {
                    return Err("`clone_at_gen` requires a durable `--data` directory".to_owned());
                };
                let target_gen = args
                    .get("target_gen")
                    .and_then(Value::as_u64)
                    .ok_or_else(|| "`clone_at_gen` requires integer `target_gen`".to_owned())?;
                let dst_raw = req_str(args, "dst_dir")?;
                let safe_dst = self.with_db(|db| {
                    if let Some(policy) = db.capability_policy() {
                        policy
                            .check_stmt_allowed("backup", None)
                            .map_err(format_lin_err)?;
                        if !policy.per_collection.is_empty() {
                            return Err(
                                "permission denied: `clone_at_gen` forbidden under scoped per-collection policy"
                                    .to_owned(),
                            );
                        }
                    }
                    let has_active_rls = db
                        .catalog
                        .collections
                        .values()
                        .any(|c| c.filter.is_some());
                    let can_bypass_rls = db
                        .capability_policy()
                        .is_some_and(|p| p.allow_bypass_rls);
                    if has_active_rls && !can_bypass_rls {
                        return Err(
                            "permission denied: `clone_at_gen` forbidden while Row-Level Security filters are active"
                                .to_owned(),
                        );
                    }
                    self.validate_mcp_file_path(db, dst_raw)
                })?;
                let mut cloned =
                    Db::clone_at_gen(&dir, &safe_dst, target_gen).map_err(format_lin_err)?;
                let cloned_gen = cloned.r#gen();
                cloned.close().map_err(format_lin_err)?;
                Ok(json!({
                    "cloned": true,
                    "target_gen": target_gen,
                    "gen": cloned_gen,
                    "dst_dir": safe_dst.display().to_string(),
                }))
            }
            other => Err(format!(
                "unsupported `action` `{other}` (expected verify_chain|query_at_gen|clone_at_gen)"
            )),
        }
    }
}

impl McpHandler for LinMcpServer {
    fn config(&self) -> McpServerConfig {
        self.config.clone()
    }

    fn list_tools(&self) -> Vec<ToolDef> {
        self.tools.clone()
    }

    fn call_tool(
        &self,
        ctx: &RequestContext,
        name: &str,
        arguments: Value,
    ) -> Result<CallToolResult, String> {
        let empty = Map::new();
        let args = match &arguments {
            Value::Null => &empty,
            Value::Object(map) => map,
            _ => return Err("tool arguments must be a JSON object".to_owned()),
        };
        let payload = self.exec_tool(ctx, name, args)?;
        Ok(CallToolResult::structured(payload))
    }

    fn list_resources(&self) -> Vec<ResourceDef> {
        vec![
            ResourceDef {
                uri: LANGUAGE_RESOURCE_URI.to_owned(),
                name: "lin_language_reference".to_owned(),
                title: Some("LinQL Pipe Query & DML Language Reference".to_owned()),
                description: Some(
                    "Concise syntax and semantics cheat-sheet for LinQL pipes, search, graph hops, aggregations, and schema DDL."
                        .to_owned(),
                ),
                mime_type: Some("text/markdown".to_owned()),
                size: None,
            },
            ResourceDef {
                uri: CATALOG_RESOURCE_URI.to_owned(),
                name: "lin_catalog".to_owned(),
                title: Some("Active Database Catalog & Schema".to_owned()),
                description: Some(
                    "JSON introspection of all collections, field types, indexes, FTS fields, graph relations, and foreign keys."
                        .to_owned(),
                ),
                mime_type: Some("application/json".to_owned()),
                size: None,
            },
            ResourceDef {
                uri: STATS_RESOURCE_URI.to_owned(),
                name: "lin_stats".to_owned(),
                title: Some("Database Runtime Counters & Quotas".to_owned()),
                description: Some(
                    "Current generation `gen`, row/edge/fact counts, WAL size, sync mode, and active quotas."
                        .to_owned(),
                ),
                mime_type: Some("application/json".to_owned()),
                size: None,
            },
            ResourceDef {
                uri: HEALTH_RESOURCE_URI.to_owned(),
                name: "lin_health".to_owned(),
                title: Some("Database Health & Readiness".to_owned()),
                description: Some(
                    "Health, lock state, and non-mutating crash recovery status."
                        .to_owned(),
                ),
                mime_type: Some("application/json".to_owned()),
                size: None,
            },
        ]
    }

    fn list_resource_templates(&self) -> Vec<ResourceTemplateDef> {
        vec![
            ResourceTemplateDef {
                uri_template: COLLECTION_TEMPLATE_URI.to_owned(),
                name: "lin_collection_schema".to_owned(),
                title: Some("Collection Schema & Sample".to_owned()),
                description: Some(
                    "Schema, indexes, row count, and sample rows for `lin://collections/{name}`."
                        .to_owned(),
                ),
                mime_type: Some("application/json".to_owned()),
            },
            ResourceTemplateDef {
                uri_template: ROWS_TEMPLATE_URI.to_owned(),
                name: "lin_collection_rows".to_owned(),
                title: Some("Collection First 50 Rows".to_owned()),
                description: Some(
                    "First 50 rows of collection `lin://collections/{name}/rows`.".to_owned(),
                ),
                mime_type: Some("application/json".to_owned()),
            },
        ]
    }

    fn read_resource(
        &self,
        _ctx: &RequestContext,
        uri: &str,
    ) -> Result<Vec<ResourceContents>, RpcError> {
        match uri {
            LANGUAGE_RESOURCE_URI => Ok(vec![ResourceContents::text(
                uri,
                "text/markdown",
                LINQL_REFERENCE_MARKDOWN,
            )]),
            CATALOG_RESOURCE_URI => {
                let val = self.tool_catalog().map_err(RpcError::invalid_params)?;
                Ok(vec![ResourceContents::json(uri, &val)])
            }
            STATS_RESOURCE_URI => {
                let val = self.tool_stats().map_err(RpcError::invalid_params)?;
                Ok(vec![ResourceContents::json(uri, &val)])
            }
            HEALTH_RESOURCE_URI => {
                let val = self.tool_health().map_err(RpcError::invalid_params)?;
                Ok(vec![ResourceContents::json(uri, &val)])
            }
            _ => {
                if let Some(rest) = uri.strip_prefix("lin://collections/") {
                    if let Some(col_name) = rest.strip_suffix("/rows") {
                        validate_ident(col_name, "collection").map_err(RpcError::invalid_params)?;
                        let val = self
                            .with_db(|db| {
                                let rdb = db.reader();
                                let q = format!("{col_name} | take 50");
                                let h = rdb.run(&q).map_err(format_lin_err)?;
                                Ok(handle_to_json(&h, 50, None))
                            })
                            .map_err(RpcError::invalid_params)?;
                        return Ok(vec![ResourceContents::json(uri, &val)]);
                    }
                    if !rest.is_empty() && !rest.contains('/') {
                        validate_ident(rest, "collection").map_err(RpcError::invalid_params)?;
                        let val = self
                            .with_db(|db| collection_detail_json(db, rest, 5))
                            .map_err(RpcError::invalid_params)?;
                        return Ok(vec![ResourceContents::json(uri, &val)]);
                    }
                }
                Err(RpcError::resource_not_found(uri))
            }
        }
    }

    fn list_prompts(&self) -> Vec<PromptDef> {
        vec![
            PromptDef {
                name: "lin_write_query".to_owned(),
                title: Some("Author & Explain a LinQL Pipe Query".to_owned()),
                description: Some(
                    "Inspect the active Lin catalog and construct an idiomatic, index-backed LinQL pipe query."
                        .to_owned(),
                ),
                arguments: vec![
                    PromptArgument {
                        name: "question".to_owned(),
                        description: Some("Analytical, search, or graph question to answer".to_owned()),
                        required: true,
                    },
                    PromptArgument {
                        name: "collection".to_owned(),
                        description: Some("Optional primary collection name".to_owned()),
                        required: false,
                    },
                ],
            },
            PromptDef {
                name: "lin_diagnose_storage".to_owned(),
                title: Some("Diagnose Lin Storage, WAL & Indexes".to_owned()),
                description: Some(
                    "Run non-mutating health, stats, catalog, and WAL/snapshot checks to audit database state."
                        .to_owned(),
                ),
                arguments: Vec::new(),
            },
        ]
    }

    fn get_prompt(
        &self,
        _ctx: &RequestContext,
        name: &str,
        arguments: Value,
    ) -> Result<GetPromptResult, RpcError> {
        match name {
            "lin_write_query" => {
                let question = arguments
                    .get("question")
                    .and_then(Value::as_str)
                    .unwrap_or("summarize top records");
                let col_hint = arguments
                    .get("collection")
                    .and_then(Value::as_str)
                    .map(|c| format!(" targeting collection `{c}`"))
                    .unwrap_or_default();
                let text = format!(
                    "Write and verify a LinQL pipe query{col_hint} for: {question}\n\n\
                     Steps:\n\
                     1. Read `lin://catalog` (or call `lin_collections` / `lin_collection_info`) and `lin://language` — remember Lin uses pipe syntax (`collection | pred | {{ fields }} | sort field desc | take N`), NOT SQL.\n\
                     2. Validate syntax and plan index usage with `lin_explain`.\n\
                     3. Execute with `lin_query` (or `lin_batch` for analytical scans) and summarize the findings."
                );
                Ok(GetPromptResult {
                    description: Some("LinQL query authoring workflow".to_owned()),
                    messages: vec![PromptMessage {
                        role: "user".to_owned(),
                        content: ContentBlock::Text { text },
                    }],
                })
            }
            "lin_diagnose_storage" => {
                let text = "Audit the active Lin database instance without mutating data:\n\
                    1. Call `lin_health` and `lin_stats` to inspect generation `gen`, row/edge counts, WAL size, and quotas.\n\
                    2. Call `lin_indexes` and `lin_inspect_storage` / `lin_inspect_wal` (when durable) to verify CRC32C checksums and crash-recovery readiness.\n\
                    3. Report any damaged frames, unindexed hot predicates, or compaction opportunities."
                    .to_owned();
                Ok(GetPromptResult {
                    description: Some("Non-mutating Lin storage diagnostic workflow".to_owned()),
                    messages: vec![PromptMessage {
                        role: "user".to_owned(),
                        content: ContentBlock::Text { text },
                    }],
                })
            }
            _ => Err(RpcError::invalid_params(format!("unknown prompt: {name}"))),
        }
    }

    fn complete(
        &self,
        _ctx: &RequestContext,
        params: &CompleteParams,
    ) -> Result<CompletionValues, RpcError> {
        let prefix = params.argument.value.as_str();
        let candidates: Vec<String> = match &params.target {
            CompletionRef::Resource { uri } if uri.contains("collections") => self
                .with_db(|db| Ok(db.catalog.collections.keys().cloned().collect()))
                .unwrap_or_default(),
            CompletionRef::Prompt { name }
                if name == "lin_write_query" && params.argument.name == "collection" =>
            {
                self.with_db(|db| Ok(db.catalog.collections.keys().cloned().collect()))
                    .unwrap_or_default()
            }
            _ => Vec::new(),
        };
        Ok(CompletionValues::from_candidates(candidates, prefix))
    }
}

pub const LINQL_REFERENCE_MARKDOWN: &str = r#"# LinQL Pipe Language Quick Reference

Lin uses a typed Kusto-inspired pipe dialect (`|`), **not SQL**.

## 1. Queries & Filtering
```linql
docs | wing == "rag" and ts > ago 7d | { id, title, room } | sort ts desc | take 10
docs | title has_ci "wal" | count
orders | total > 50.0 | join users on user_id | { id, users.email, total } | sort total desc | take 10
orders | summarize { n: count(), revenue: sum(total) } by [ user_id ]
```

## 2. Full-Text (BM25F / WAND / FTS v3 DSL), Vector & Hybrid Search
```linql
docs | search "wal shipping" | take 5
docs | search bm25 "title:wal +fsync -corrupt \"group commit\"~3" | { id, title } | take 10
docs | search lex "checkpoint*" | { id, title } | take 10
docs | search vec "distributed consensus" | take 5
```

## 3. Graph Traversal (`hop` & `match`) & GraphRAG
```linql
docs | id == "doc-1" | hop wikilink depth=2 | { id, title }
docs | id == "doc-1" | match <-wikilink- src | { src.id, src.title }
```
For tri-modal GraphRAG (`BM25F + HNSW + Personalized PageRank`), `PageRank` / `WCOJ` triangles, Property Graph edges, and WAL v7 PITR time-travel, call `lin_graph_rag`, `lin_graph_algo`, `lin_upsert_property_edge`, and `lin_pitr_time_travel`.

## 4. Schema DDL & Mutations (`insert`, `update`, `delete`, `append`)
```linql
col metrics { host: text, latency_ms: f64, ok: bool, ts: time }
index metrics[host, ts]
insert metrics [{ host: "n1", latency_ms: 4.2, ok: true, ts: 1700000000000 }]
update docs[id == "d1"] { room: "core" }
delete docs[id == "d1"]
append edge wikilink "d1" -> "d2"
```

## 5. Named Parameters
Bind parameters safely via `params` (`:target_wing` or `$target_wing`):
```linql
docs | wing == :target_wing | { id, title, room } | take 10
```
"#;

fn req_str<'a>(args: &'a Map<String, Value>, key: &str) -> Result<&'a str, String> {
    args.get(key)
        .and_then(Value::as_str)
        .filter(|s| !s.trim().is_empty())
        .ok_or_else(|| format!("missing required non-empty string `{key}`"))
}

fn opt_str<'a>(args: &'a Map<String, Value>, key: &str) -> Result<Option<&'a str>, String> {
    match args.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(s)) => Ok(Some(s.as_str())),
        Some(_) => Err(format!("`{key}` must be a string")),
    }
}

fn opt_bool(args: &Map<String, Value>, key: &str, default: bool) -> Result<bool, String> {
    match args.get(key) {
        None | Some(Value::Null) => Ok(default),
        Some(Value::Bool(b)) => Ok(*b),
        Some(_) => Err(format!("`{key}` must be a boolean")),
    }
}

fn opt_usize(
    args: &Map<String, Value>,
    key: &str,
    default: usize,
    min: usize,
    max: usize,
) -> Result<usize, String> {
    match args.get(key) {
        None | Some(Value::Null) => Ok(default),
        Some(Value::Number(n)) => {
            let Some(u) = n.as_u64() else {
                return Err(format!("`{key}` must be a non-negative integer"));
            };
            let v = usize::try_from(u).map_err(|_| format!("`{key}` is out of range"))?;
            if v < min || v > max {
                return Err(format!("`{key}` must be in {min}..={max}, got {v}"));
            }
            Ok(v)
        }
        Some(_) => Err(format!("`{key}` must be an integer")),
    }
}

fn opt_obj<'a>(
    args: &'a Map<String, Value>,
    key: &str,
) -> Result<Option<&'a Map<String, Value>>, String> {
    match args.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::Object(m)) => Ok(Some(m)),
        Some(_) => Err(format!("`{key}` must be a JSON object")),
    }
}

fn opt_str_list(args: &Map<String, Value>, key: &str) -> Result<Option<Vec<String>>, String> {
    match args.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::Array(arr)) => {
            let mut out = Vec::with_capacity(arr.len());
            for v in arr {
                let Some(s) = v.as_str() else {
                    return Err(format!("`{key}` must be an array of strings"));
                };
                out.push(s.to_owned());
            }
            Ok(Some(out))
        }
        Some(_) => Err(format!("`{key}` must be an array of strings")),
    }
}

fn validate_ident(raw: &str, label: &str) -> Result<(), String> {
    let ok = !raw.is_empty()
        && raw.len() <= 128
        && raw
            .bytes()
            .enumerate()
            .all(|(i, b)| b.is_ascii_alphabetic() || b == b'_' || (i > 0 && b.is_ascii_digit()));
    if ok {
        Ok(())
    } else {
        Err(format!("invalid {label} identifier `{raw}`"))
    }
}

fn validate_field_ident(raw: &str) -> Result<(), String> {
    for part in raw.split('.') {
        validate_ident(part, "field")?;
    }
    Ok(())
}

fn validate_single_filter_pred(pred_src: &str) -> Result<(), String> {
    let probe = format!("docs | {pred_src}");
    let stmts = crate::parse::parse_program(&probe)
        .map_err(|e| format!("invalid `filter` predicate: {}", e.message))?;
    if stmts.len() != 1 {
        return Err("`filter` must be a single predicate expression (`;` is forbidden)".to_owned());
    }
    match &stmts[0] {
        crate::ast::Stmt::Query(q)
            if q.explain.is_none()
                && !q.ignore_filter
                && q.steps.len() == 1
                && matches!(q.steps[0], crate::ast::Step::Filter(_)) =>
        {
            Ok(())
        }
        _ => Err(
            "`filter` must be a single boolean predicate expression (pipe steps like `| union` or `| join` are forbidden)"
                .to_owned(),
        ),
    }
}

fn quote_linql_str(s: &str) -> String {
    serde_json::to_string(s).unwrap_or_else(|_| format!("\"{}\"", s.replace('"', "\\\"")))
}

fn build_named_params_for(
    params_obj: Option<&Map<String, Value>>,
    declared: &[String],
) -> Result<Vec<(String, AstValue)>, String> {
    let Some(map) = params_obj else {
        return Ok(Vec::new());
    };
    let mut out = Vec::with_capacity(map.len());
    for (k, v) in map {
        let clean = k.trim_start_matches([':', '$']).to_owned();
        if !declared.is_empty() && !declared.iter().any(|d| d == &clean) {
            continue;
        }
        if declared.is_empty() {
            continue;
        }
        let ast_val = json_to_ast_value(v)?;
        out.push((clean, ast_val));
    }
    Ok(out)
}

fn json_to_ast_value(val: &Value) -> Result<AstValue, String> {
    match val {
        Value::Bool(b) => Ok(AstValue::Bool(*b)),
        Value::Number(n) => {
            if let Some(i) = n.as_i64() {
                Ok(AstValue::Int(i))
            } else if let Some(f) = n.as_f64() {
                Ok(AstValue::Float(f))
            } else {
                Err(format!("unsupported numeric parameter `{n}`"))
            }
        }
        Value::String(s) => Ok(AstValue::String(Arc::from(s.as_str()))),
        Value::Null | Value::Array(_) | Value::Object(_) => Err(
            "LinQL named parameters support scalar values (string, integer, float, boolean); use `in [...]` literals for lists or `is null` for null checks".to_owned(),
        ),
    }
}

fn json_objects_to_record_batch(rows: &[Value]) -> Result<RecordBatch, String> {
    let mut col_names_set = BTreeSet::new();
    for (idx, item) in rows.iter().enumerate() {
        let Some(obj) = item.as_object() else {
            return Err(format!("`rows[{idx}]` must be a JSON object"));
        };
        for key in obj.keys() {
            validate_ident(key, "column")?;
            col_names_set.insert(key.clone());
        }
    }
    let names: Vec<String> = col_names_set.into_iter().collect();
    let mut batch = RecordBatch::with_capacity(names.clone(), rows.len());
    for (row_idx, item) in rows.iter().enumerate() {
        let obj = item.as_object().expect("checked object");
        for (col_idx, name) in names.iter().enumerate() {
            let cell = match obj.get(name) {
                None | Some(Value::Null) => Cell::Null,
                Some(Value::Bool(b)) => Cell::Bool(*b),
                Some(Value::Number(n)) => {
                    if let Some(i) = n.as_i64() {
                        Cell::Int(i)
                    } else if let Some(f) = n.as_f64() {
                        Cell::Float(f)
                    } else {
                        return Err(format!("invalid number at `rows[{row_idx}].{name}`"));
                    }
                }
                Some(Value::String(s)) => Cell::from_text(s),
                Some(other) => {
                    return Err(format!(
                        "unsupported value kind at `rows[{row_idx}].{name}`: {other}"
                    ));
                }
            };
            batch.cols[col_idx].push(cell);
        }
    }
    Ok(batch)
}

pub(crate) fn cell_to_json(cell: &Cell) -> Value {
    match cell {
        Cell::Null => Value::Null,
        Cell::Bool(b) => Value::Bool(*b),
        Cell::Int(n) | Cell::Time(n) => Value::Number((*n).into()),
        Cell::Float(f) => serde_json::Number::from_f64(*f)
            .map(Value::Number)
            .unwrap_or(Value::Null),
        Cell::Text(s) => Value::String(s.to_string()),
        Cell::SmallText(s) => Value::String(s.as_str().to_string()),
        Cell::Vec(v) => Value::Array(
            v.iter()
                .map(|&x| {
                    serde_json::Number::from_f64(f64::from(x))
                        .map(Value::Number)
                        .unwrap_or(Value::Null)
                })
                .collect(),
        ),
    }
}

pub(crate) fn row_to_json(row: &Row) -> Value {
    let mut map = Map::new();
    for (k, v) in row {
        if !matches!(v, Cell::Null) {
            map.insert(k.clone(), cell_to_json(v));
        }
    }
    Value::Object(map)
}

fn handle_to_json(h: &Handle, limit: usize, plan: Option<String>) -> Value {
    let total_rows = h.rows.len();
    let truncated = total_rows > limit;
    let rows_json: Vec<Value> = h.rows.iter().take(limit).map(row_to_json).collect();
    let mut out = json!({
        "rows": rows_json,
        "returned_rows": rows_json.len(),
        "total_rows": total_rows,
        "truncated": truncated,
        "gen": h.done.r#gen,
        "n": h.done.n,
        "elapsed_ms": h.ms,
        "message": h.message,
    });
    if let Some(p) = plan
        && let Some(obj) = out.as_object_mut()
    {
        obj.insert("plan".to_owned(), Value::String(p));
    }
    out
}

fn record_batch_to_json(batch: &RecordBatch, max_rows: usize, generation: u64) -> Value {
    let n = batch.n();
    let take_n = n.min(max_rows);
    let mut cols_json = Vec::with_capacity(batch.names.len());
    for (name, col) in batch.names.iter().zip(&batch.cols) {
        let encoding = match col {
            Column::Nulls { .. } => "nulls",
            Column::Int { .. } => "int64",
            Column::Float { .. } => "float64",
            Column::Bool { .. } => "bool",
            Column::Time { .. } => "timestamp_ms",
            Column::Text { .. } => "utf8",
            Column::TaggedText(_) => "tagged_utf8",
            Column::Dict { .. } => "dict_utf8",
            Column::Cells(_) => "cells",
        };
        let mut null_count = 0usize;
        let mut values = Vec::with_capacity(take_n);
        for i in 0..take_n {
            let cell = col.get(i);
            if matches!(cell, Cell::Null) {
                null_count += 1;
            }
            values.push(cell_to_json(&cell));
        }
        cols_json.push(json!({
            "name": name,
            "encoding": encoding,
            "nulls_in_slice": null_count,
            "values": values,
        }));
    }
    json!({
        "row_count": n,
        "returned_rows": take_n,
        "truncated": n > take_n,
        "byte_size": batch.byte_size(),
        "gen": generation,
        "columns": cols_json,
    })
}

fn catalog_introspection_json(db: &Db) -> Value {
    let info = crate::migration::inspect_db_catalog(db);
    let mut collections = Map::new();
    for (name, col) in &info.collections {
        let mut fields = Map::new();
        for (fname, fty) in &col.fields {
            fields.insert(fname.clone(), Value::String(fty.name().to_owned()));
        }
        collections.insert(
            name.clone(),
            json!({
                "rows": db.store.get_col_count(name),
                "append_only": col.append_only,
                "fields": fields,
                "unique_fields": col.unique_fields,
                "fts_fields": col.fts_fields,
                "indexes": col.indexes,
                "filter": col.filter_src,
                "cluster_key": db.cluster_key(name),
            }),
        );
    }
    let indexes: Vec<Value> = info
        .scalar_indexes
        .values()
        .map(|ix| {
            json!({
                "label": ix.label,
                "collection": ix.collection,
                "unique": ix.unique,
                "fields": ix.fields,
                "partial_pred": ix.partial_pred,
            })
        })
        .collect();
    let relations: Vec<Value> = info
        .relations
        .values()
        .map(|r| {
            json!({
                "name": r.name,
                "stub": r.stub,
                "reverse_of": r.reverse_of,
            })
        })
        .collect();
    let fks: Vec<Value> = info
        .foreign_keys
        .iter()
        .map(|fk| {
            json!({
                "from_collection": fk.from_col,
                "from_field": fk.from_field,
                "to_collection": fk.to_col,
                "to_field": fk.to_field,
                "session": fk.session,
            })
        })
        .collect();
    json!({
        "schema_hash": info.schema_hash,
        "embedder_id": info.embedder_id,
        "collections": collections,
        "scalar_indexes": indexes,
        "fts_fields": info.fts_fields,
        "relations": relations,
        "foreign_keys": fks,
    })
}

fn collection_detail_json(db: &mut Db, collection: &str, sample_n: usize) -> Result<Value, String> {
    let info = crate::migration::inspect_db_catalog(db);
    let Some(col) = info.collections.get(collection) else {
        return Err(format!("unknown collection `{collection}`"));
    };
    let mut fields = Map::new();
    for (fname, fty) in &col.fields {
        fields.insert(fname.clone(), Value::String(fty.name().to_owned()));
    }
    let samples = if sample_n > 0 {
        let rdb = db.reader();
        let q = format!("{collection} | take {sample_n}");
        rdb.run(&q)
            .map(|h| h.rows.iter().map(row_to_json).collect::<Vec<_>>())
            .unwrap_or_default()
    } else {
        Vec::new()
    };
    Ok(json!({
        "name": collection,
        "rows": db.store.get_col_count(collection),
        "append_only": col.append_only,
        "fields": fields,
        "unique_fields": col.unique_fields,
        "fts_fields": col.fts_fields,
        "indexes": col.indexes,
        "filter": col.filter_src,
        "cluster_key": db.cluster_key(collection),
        "sample_rows": samples,
    }))
}

fn stats_json(db: &Db, data_dir: Option<&Path>, follower: bool) -> Value {
    let s = db.stats();
    let q = &db.quotas;
    json!({
        "version": crate::VERSION,
        "mode": if data_dir.is_some() { "durable" } else { "memory" },
        "data_dir": data_dir.map(|d| d.display().to_string()),
        "gen": s.r#gen,
        "docs": s.docs,
        "facts": s.facts,
        "edges": s.edges,
        "total_rows": db.store.row_count(),
        "collections": db.catalog.collections.len(),
        "next_id": s.next_id,
        "log_bytes": s.log_bytes,
        "writes_since_snapshot": s.writes_since_snapshot,
        "sync_normal": s.sync_normal,
        "cold": s.cold,
        "follower": follower,
        "reopen_ms": s.reopen_ms,
        "quotas": {
            "max_rows": q.max_rows,
            "max_edges": q.max_edges,
            "max_log_bytes": q.max_log_bytes,
            "max_query_bytes": q.max_query_bytes,
            "max_output_bytes": q.max_output_bytes,
        }
    })
}

fn health_json(db: &Db, data_dir: Option<&Path>, follower: bool, read_only: bool) -> Value {
    let s = db.stats();
    match data_dir {
        None => json!({
            "status": "healthy",
            "ready": true,
            "mode": "memory",
            "version": crate::VERSION,
            "gen": s.r#gen,
            "docs": s.docs,
            "cold": s.cold,
            "follower": follower,
            "read_only": read_only,
        }),
        Some(dir) => {
            let recovery = crate::persist::dry_run_recovery(dir).ok();
            let damaged = recovery
                .as_ref()
                .is_some_and(|r| r.damaged_offset.is_some() && r.truncate_to_offset.is_none());
            json!({
                "status": if damaged { "unhealthy" } else { "healthy" },
                "ready": !damaged,
                "mode": "durable",
                "dir": dir.display().to_string(),
                "version": crate::VERSION,
                "gen": s.r#gen,
                "log_bytes": s.log_bytes,
                "cold": s.cold,
                "follower": follower,
                "read_only": read_only,
                "replayable_frames": recovery.as_ref().map(|r| r.replayable_frames),
                "damaged_offset": recovery.as_ref().and_then(|r| r.damaged_offset),
            })
        }
    }
}

fn error_to_json(err: &crate::Error) -> Value {
    let phase = match err.phase {
        crate::error::Phase::Compile => "compile",
        crate::error::Phase::Runtime => "runtime",
    };
    json!({
        "code": err.code().as_str(),
        "phase": phase,
        "message": err.message,
    })
}

fn format_lin_err(err: crate::Error) -> String {
    format!("[{}] {}", err.code().as_str(), err.message)
}
