// Persistent worker for scripts/bench-peers.py. Timers exclude JSON IPC/setup.
use lin::{Cell, Db, HashingEmbedder};
use serde_json::{Value, json};
use std::hint::black_box;
use std::io::{self, BufRead, Write};
use std::sync::Arc;
use std::time::Instant;

fn runtime_features_json() -> Value {
    let mut map = serde_json::Map::new();
    for (k, v) in lin::active_runtime_features() {
        map.insert(k.to_string(), Value::Bool(v));
    }
    Value::Object(map)
}

fn rusage_json() -> Value {
    let (steady_rss_bytes, peak_rss_bytes, cpu_time_ns) = lin::process_rusage_snapshot();
    json!({
        "steady_rss_bytes": steady_rss_bytes,
        "peak_rss_bytes": peak_rss_bytes,
        "cpu_time_ns": cpu_time_ns,
    })
}

fn median_f64(values: &[f64]) -> f64 {
    if values.is_empty() {
        return 0.0;
    }
    let mut sorted = values.to_vec();
    sorted.sort_by(|a, b| a.total_cmp(b));
    let mid = sorted.len() / 2;
    if sorted.len() % 2 == 1 {
        sorted[mid]
    } else {
        (sorted[mid - 1] + sorted[mid]) * 0.5
    }
}

fn canonical(rows: &[lin::Row], fields: &[String]) -> Value {
    Value::Array(
        rows.iter()
            .map(|row| {
                Value::Array(
                    fields
                        .iter()
                        .map(|field| {
                            let cell = if field == "$count" {
                                row.values().next()
                            } else {
                                row.get(field)
                            };
                            match cell {
                                Some(cell) if let Some(text) = cell.text() => json!(text),
                                Some(Cell::Int(v)) | Some(Cell::Time(v)) => json!(v),
                                Some(Cell::Float(v)) => json!(v),
                                Some(Cell::Bool(v)) => json!(v),
                                _ => Value::Null,
                            }
                        })
                        .collect(),
                )
            })
            .collect(),
    )
}

fn hash_row_fields(mut h: u64, row: &lin::Row, fields: &[&str]) -> u64 {
    for &f in fields {
        h ^= 0xff;
        h = h.wrapping_mul(0x100000001b3);
        match row.get(f) {
            Some(c) if let Some(t) = c.text() => {
                for &b in t.as_bytes() {
                    h ^= u64::from(b);
                    h = h.wrapping_mul(0x100000001b3);
                }
            }
            Some(Cell::Int(v)) | Some(Cell::Time(v)) => {
                for b in v.to_le_bytes() {
                    h ^= u64::from(b);
                    h = h.wrapping_mul(0x100000001b3);
                }
            }
            _ => {}
        }
    }
    h
}

fn hash_expected_doc(mut h: u64, i: usize, timestamp: i64) -> u64 {
    let id = format!("d-{i}");
    let uri = format!("bench://{i}");
    let wing = if i % 2 == 0 { "rag" } else { "sys" };
    let title = if i % 10 == 0 {
        format!("doc {i} wal note")
    } else {
        format!("doc {i} plain")
    };
    let body = format!("body {i}");
    for s in [id.as_str(), uri.as_str(), wing, title.as_str()] {
        h ^= 0xff;
        h = h.wrapping_mul(0x100000001b3);
        for &b in s.as_bytes() {
            h ^= u64::from(b);
            h = h.wrapping_mul(0x100000001b3);
        }
    }
    h ^= 0xff;
    h = h.wrapping_mul(0x100000001b3);
    for b in timestamp.to_le_bytes() {
        h ^= u64::from(b);
        h = h.wrapping_mul(0x100000001b3);
    }
    h ^= 0xff;
    h = h.wrapping_mul(0x100000001b3);
    for &b in body.as_bytes() {
        h ^= u64::from(b);
        h = h.wrapping_mul(0x100000001b3);
    }
    h
}

fn seed(n: usize) -> Result<(Db, f64, f64), lin::Error> {
    let t_cold = Instant::now();
    let mut db = Db::empty();
    let cold_open_ns = t_cold.elapsed().as_nanos() as f64;

    let t_seed = Instant::now();
    db.run("index docs [wing]")?;
    for start in (0..n).step_by(500) {
        let records = (start..(start + 500).min(n))
            .map(|i| {
                let title = if i % 10 == 0 {
                    format!("doc {i} wal note")
                } else {
                    format!("doc {i} plain")
                };
                format!(
                    r#"{{ id: "d-{i}", uri: "bench://{i}", wing: "{}", title: {}, body: "body {i}" }}"#,
                    if i % 2 == 0 { "rag" } else { "sys" },
                    json!(title)
                )
            })
            .collect::<Vec<_>>();
        db.run(&format!("insert docs [{}]", records.join(",")))?;
    }
    let users = (n / 10).max(1);
    for start in (0..users).step_by(500) {
        let records = (start..(start + 500).min(users))
            .map(|i| format!(r#"{{ id: "u-{i}", email: "u{i}@bench.local" }}"#))
            .collect::<Vec<_>>();
        db.run(&format!("insert users [{}]", records.join(",")))?;
    }
    for start in (0..n).step_by(500) {
        let records = (start..(start + 500).min(n))
            .map(|i| {
                format!(
                    r#"{{ id: "o-{i}", user_id: "u-{}", total: {} }}"#,
                    i % users,
                    i % 200
                )
            })
            .collect::<Vec<_>>();
        db.run(&format!("insert orders [{}]", records.join(",")))?;
    }
    let seed_ns = t_seed.elapsed().as_nanos() as f64;
    Ok((db, cold_open_ns, seed_ns))
}

fn measure_insert_ext(
    n: usize,
    samples: usize,
    timestamp: i64,
    chunked_stream: bool,
) -> Result<Value, Box<dyn std::error::Error>> {
    if n == 0 || samples == 0 {
        return Err("empty insert measurement".into());
    }
    let use_stream_digest = chunked_stream || n > 100_000;

    let t_input = Instant::now();
    let mut sources = Vec::with_capacity(n.div_ceil(10_000));
    let mut expected = if use_stream_digest {
        Vec::new()
    } else {
        Vec::with_capacity(n)
    };
    let mut expected_digest: u64 = 0xcbf2_9ce4_8422_2325;

    for chunk_start in (0..n).step_by(10_000) {
        let chunk_end = (chunk_start + 10_000).min(n);
        let mut chunk_recs = Vec::with_capacity(chunk_end - chunk_start);
        for i in chunk_start..chunk_end {
            let id = format!("d-{i}");
            let uri = format!("bench://{i}");
            let wing = if i % 2 == 0 { "rag" } else { "sys" };
            let title = if i % 10 == 0 {
                format!("doc {i} wal note")
            } else {
                format!("doc {i} plain")
            };
            let body = format!("body {i}");
            chunk_recs.push(format!(
                r#"{{id:{},uri:{},wing:{},title:{},body:{},layer:"wiki",ts:timestamp({timestamp})}}"#,
                json!(id),
                json!(uri),
                json!(wing),
                json!(title),
                json!(body)
            ));
            if use_stream_digest {
                expected_digest = hash_expected_doc(expected_digest, i, timestamp);
            } else {
                expected.push(json!([id, uri, wing, title, timestamp, body]));
            }
        }
        sources.push(format!("insert docs [{}]", chunk_recs.join(",")));
    }
    let input_construct_ns = t_input.elapsed().as_nanos() as f64;

    let fields = ["id", "uri", "wing", "title", "ts", "body"].map(String::from);
    let field_refs = ["id", "uri", "wing", "title", "ts", "body"];
    let mut timings = Vec::with_capacity(samples);
    let mut prep_timings = Vec::with_capacity(samples);
    let mut cold_timings = Vec::with_capacity(samples);
    let mut result = Value::Null;
    let mut actual_ops = 0usize;

    let (_, _, cpu_before) = lin::process_rusage_snapshot();

    for _ in 0..samples {
        let t_cold = Instant::now();
        let mut db = Db::empty();
        if n > 100_000 {
            let mut q = lin::Quotas::default();
            q.max_rows = q.max_rows.max(n + 10_000);
            q.max_tx_mutations = q.max_tx_mutations.max(n + 10_000);
            db = db.with_quotas(q);
        }
        cold_timings.push(t_cold.elapsed().as_nanos() as f64);

        db.run("index docs [wing, ts]")?;
        let t_prep = Instant::now();
        let prepared = sources
            .iter()
            .map(|source| db.prepare(source))
            .collect::<Result<Vec<_>, _>>()?;
        prep_timings.push(t_prep.elapsed().as_nanos() as f64);

        let start = Instant::now();
        let affected = if prepared.len() == 1 {
            black_box(prepared[0].run(&mut db)?).done.n
        } else {
            let mut tx = db.transaction()?;
            let mut affected = 0;
            for statement in &prepared {
                affected += black_box(tx.run_prepared(statement)?).done.n;
            }
            tx.commit()?;
            affected
        };
        timings.push(start.elapsed().as_nanos() as f64);
        actual_ops += 1;

        if affected != n {
            return Err("insert affected count mismatch".into());
        }
        let rows = db.store.collection("docs");
        if rows.len() != n
            || rows
                .iter()
                .any(|r| r.get("embedding").and_then(Cell::as_vec).is_none())
        {
            return Err("insert rows or default embeddings missing".into());
        }
        if use_stream_digest {
            let mut got_digest: u64 = 0xcbf2_9ce4_8422_2325;
            for r in rows {
                got_digest = hash_row_fields(got_digest, r, &field_refs);
            }
            if got_digest != expected_digest {
                return Err("chunked stream insert digest mismatch".into());
            }
            let head = canonical(&rows[..1], &fields);
            let tail = canonical(&rows[n - 1..], &fields);
            result = json!({
                "stream_validated_rows": n,
                "digest": got_digest,
                "first": head[0],
                "last": tail[0],
            });
        } else {
            result = canonical(rows, &fields);
            if result != Value::Array(expected.clone()) {
                return Err("insert exact values mismatch".into());
            }
        }
    }

    let (steady_rss_bytes, peak_rss_bytes, cpu_after) = lin::process_rusage_snapshot();
    Ok(json!({
        "samples_ns": timings,
        "execute_samples_ns": timings,
        "prepare_ns": median_f64(&prep_timings),
        "input_construct_ns": input_construct_ns,
        "cold_open_ns": median_f64(&cold_timings),
        "cpu_exec_ns": median_f64(&timings),
        "actual_ops": actual_ops,
        "result": result,
        "chunked_stream": use_stream_digest,
        "statement_rows_limit": 10_000,
        "statements": sources.len(),
        "api": if sources.len() == 1 { "prepared run" } else { "prepared chunks in one memory transaction" },
        "runtime_features": runtime_features_json(),
        "steady_rss_bytes": steady_rss_bytes,
        "peak_rss_bytes": peak_rss_bytes,
        "cpu_time_ns": cpu_after.saturating_sub(cpu_before),
    }))
}

#[allow(dead_code)]
fn measure_insert(
    n: usize,
    samples: usize,
    timestamp: i64,
) -> Result<Value, Box<dyn std::error::Error>> {
    measure_insert_ext(n, samples, timestamp, false)
}

fn measure_extended_case(
    case: &str,
    n: usize,
    samples: usize,
    timestamp: i64,
    embed_dim: usize,
) -> Result<Value, Box<dyn std::error::Error>> {
    if n == 0 || samples == 0 {
        return Err("empty extended measurement".into());
    }
    let (_, _, cpu_before) = lin::process_rusage_snapshot();

    match case {
        "insert_wide" => {
            let t_input = Instant::now();
            let mut fields = vec![
                "id".to_string(),
                "uri".to_string(),
                "wing".to_string(),
                "title".to_string(),
                "ts".to_string(),
                "body".to_string(),
            ];
            let mut schema_parts = vec![
                "id: text".to_string(),
                "uri: text".to_string(),
                "wing: text".to_string(),
                "title: text".to_string(),
                "ts: time".to_string(),
                "body: text".to_string(),
            ];
            for c in 0..18 {
                let cname = format!("c{c:02}");
                schema_parts.push(format!("{cname}: text"));
                fields.push(cname);
            }
            let schema_decl = format!(
                "col wide_docs {{ {} }}\nindex wide_docs [wing, ts]",
                schema_parts.join(", ")
            );
            let mut expected = Vec::with_capacity(n);
            let mut sources = Vec::with_capacity(n.div_ceil(2_000));
            for chunk_start in (0..n).step_by(2_000) {
                let chunk_end = (chunk_start + 2_000).min(n);
                let mut recs = Vec::with_capacity(chunk_end - chunk_start);
                for i in chunk_start..chunk_end {
                    let id = format!("w-{i}");
                    let uri = format!("wide://{i}");
                    let wing = if i % 2 == 0 { "rag" } else { "sys" };
                    let title = format!("wide title {i}");
                    let body = format!("wide body {i}");
                    let mut row_vals = vec![
                        json!(id),
                        json!(uri),
                        json!(wing),
                        json!(title),
                        json!(timestamp),
                        json!(body),
                    ];
                    let mut extra_kv = String::new();
                    for c in 0..18 {
                        let cv = format!("v_{c:02}_{}", i % 32);
                        extra_kv.push_str(&format!(", c{c:02}: {}", json!(cv)));
                        row_vals.push(json!(cv));
                    }
                    recs.push(format!(
                        r#"{{ id: {}, uri: {}, wing: {}, title: {}, ts: timestamp({timestamp}), body: {}{extra_kv} }}"#,
                        json!(id),
                        json!(uri),
                        json!(wing),
                        json!(title),
                        json!(body)
                    ));
                    expected.push(Value::Array(row_vals));
                }
                sources.push(format!("insert wide_docs [{}]", recs.join(",")));
            }
            let input_construct_ns = t_input.elapsed().as_nanos() as f64;
            let mut timings = Vec::with_capacity(samples);
            let mut prep_timings = Vec::with_capacity(samples);
            let mut cold_timings = Vec::with_capacity(samples);
            let mut result = Value::Null;
            let mut actual_ops = 0usize;

            for _ in 0..samples {
                let t_cold = Instant::now();
                let mut db = Db::empty();
                cold_timings.push(t_cold.elapsed().as_nanos() as f64);
                db.run(&schema_decl)?;

                let t_prep = Instant::now();
                let prepared: Vec<_> = sources
                    .iter()
                    .map(|s| db.prepare(s))
                    .collect::<Result<_, _>>()?;
                prep_timings.push(t_prep.elapsed().as_nanos() as f64);

                let start = Instant::now();
                let mut affected = 0usize;
                if prepared.len() == 1 {
                    affected += black_box(prepared[0].run(&mut db)?).done.n;
                } else {
                    let mut tx = db.transaction()?;
                    for stmt in &prepared {
                        affected += black_box(tx.run_prepared(stmt)?).done.n;
                    }
                    tx.commit()?;
                }
                timings.push(start.elapsed().as_nanos() as f64);
                actual_ops += 1;

                if affected != n {
                    return Err("wide insert affected count mismatch".into());
                }
                let rows = db.store.collection("wide_docs");
                result = canonical(rows, &fields);
                if result != Value::Array(expected.clone()) {
                    return Err("wide insert 24-column readback mismatch".into());
                }
            }
            let (steady_rss_bytes, peak_rss_bytes, cpu_after) = lin::process_rusage_snapshot();
            Ok(json!({
                "samples_ns": timings,
                "execute_samples_ns": timings,
                "prepare_ns": median_f64(&prep_timings),
                "input_construct_ns": input_construct_ns,
                "cold_open_ns": median_f64(&cold_timings),
                "cpu_exec_ns": median_f64(&timings),
                "actual_ops": actual_ops,
                "columns": 24,
                "result": result,
                "runtime_features": runtime_features_json(),
                "steady_rss_bytes": steady_rss_bytes,
                "peak_rss_bytes": peak_rss_bytes,
                "cpu_time_ns": cpu_after.saturating_sub(cpu_before),
            }))
        }
        "insert_skewed" => {
            let t_input = Instant::now();
            let mut recs = Vec::with_capacity(n);
            let mut hot_expected = 0i64;
            let mut cold0_expected = 0i64;
            for i in 0..n {
                let wing = if i % 20 < 19 {
                    hot_expected += 1;
                    "hot_rag".to_string()
                } else {
                    let b = (i / 20) % 10;
                    if b == 0 {
                        cold0_expected += 1;
                    }
                    format!("cold_{b}")
                };
                recs.push(format!(
                    r#"{{ id: "sk-{i}", uri: "skew://{i}", wing: "{wing}", title: "skew {i}", body: "body {i}", ts: timestamp({timestamp}) }}"#
                ));
            }
            let sources: Vec<_> = recs
                .chunks(5_000)
                .map(|ch| format!("insert docs [{}]", ch.join(",")))
                .collect();
            let input_construct_ns = t_input.elapsed().as_nanos() as f64;
            let mut timings = Vec::with_capacity(samples);
            let mut prep_timings = Vec::with_capacity(samples);
            let mut cold_timings = Vec::with_capacity(samples);
            let mut actual_ops = 0usize;
            let mut result = Value::Null;

            for _ in 0..samples {
                let t_cold = Instant::now();
                let mut db = Db::empty();
                cold_timings.push(t_cold.elapsed().as_nanos() as f64);
                db.run("index docs [wing, ts]")?;

                let t_prep = Instant::now();
                let prepared: Vec<_> = sources
                    .iter()
                    .map(|s| db.prepare(s))
                    .collect::<Result<_, _>>()?;
                let q_hot = db.prepare(r#"docs | wing == "hot_rag" | count"#)?;
                let q_cold0 = db.prepare(r#"docs | wing == "cold_0" | count"#)?;
                prep_timings.push(t_prep.elapsed().as_nanos() as f64);

                let start = Instant::now();
                if prepared.len() == 1 {
                    black_box(prepared[0].run(&mut db)?);
                } else {
                    let mut tx = db.transaction()?;
                    for stmt in &prepared {
                        black_box(tx.run_prepared(stmt)?);
                    }
                    tx.commit()?;
                }
                let hot_got = q_hot.run(&mut db)?.scalar()?;
                let cold0_got = q_cold0.run(&mut db)?.scalar()?;
                timings.push(start.elapsed().as_nanos() as f64);
                actual_ops += 1;

                if hot_got != Cell::Int(hot_expected) || cold0_got != Cell::Int(cold0_expected) {
                    return Err("skewed key indexed readback mismatch".into());
                }
                result = json!([[hot_expected, cold0_expected]]);
            }
            let (steady_rss_bytes, peak_rss_bytes, cpu_after) = lin::process_rusage_snapshot();
            Ok(json!({
                "samples_ns": timings,
                "execute_samples_ns": timings,
                "prepare_ns": median_f64(&prep_timings),
                "input_construct_ns": input_construct_ns,
                "cold_open_ns": median_f64(&cold_timings),
                "cpu_exec_ns": median_f64(&timings),
                "actual_ops": actual_ops,
                "result": result,
                "runtime_features": runtime_features_json(),
                "steady_rss_bytes": steady_rss_bytes,
                "peak_rss_bytes": peak_rss_bytes,
                "cpu_time_ns": cpu_after.saturating_sub(cpu_before),
            }))
        }
        "insert_large_embed" => {
            let dim = if embed_dim == 1536 { 1536 } else { 768 };
            let t_input = Instant::now();
            let pad = "lorem ipsum vector semantic chunk ".repeat(64); // 2176 bytes
            let mut recs = Vec::with_capacity(n);
            let mut expected = Vec::with_capacity(n);
            for i in 0..n {
                let id = format!("emb-{i}");
                let body = format!("doc-{i} {pad}");
                let body_len = body.len() as i64;
                recs.push(format!(
                    r#"{{ id: {}, uri: "emb://{i}", wing: "rag", title: "embed doc {i}", body: {} }}"#,
                    json!(id),
                    json!(body)
                ));
                expected.push(json!([id, dim as i64, body_len]));
            }
            let sources: Vec<_> = recs
                .chunks(1_000)
                .map(|ch| format!("insert docs [{}]", ch.join(",")))
                .collect();
            let input_construct_ns = t_input.elapsed().as_nanos() as f64;
            let mut timings = Vec::with_capacity(samples);
            let mut prep_timings = Vec::with_capacity(samples);
            let mut cold_timings = Vec::with_capacity(samples);
            let mut actual_ops = 0usize;
            let mut result = Value::Null;

            for _ in 0..samples {
                let t_cold = Instant::now();
                let mut db = Db::empty().with_embedder(Arc::new(HashingEmbedder::new(
                    format!("bench/{dim}"),
                    dim,
                )));
                cold_timings.push(t_cold.elapsed().as_nanos() as f64);

                let t_prep = Instant::now();
                let prepared: Vec<_> = sources
                    .iter()
                    .map(|s| db.prepare(s))
                    .collect::<Result<_, _>>()?;
                prep_timings.push(t_prep.elapsed().as_nanos() as f64);

                let start = Instant::now();
                if prepared.len() == 1 {
                    black_box(prepared[0].run(&mut db)?);
                } else {
                    let mut tx = db.transaction()?;
                    for stmt in &prepared {
                        black_box(tx.run_prepared(stmt)?);
                    }
                    tx.commit()?;
                }
                timings.push(start.elapsed().as_nanos() as f64);
                actual_ops += 1;

                let rows = db.store.collection("docs");
                if rows.len() != n {
                    return Err("large_embedding row count mismatch".into());
                }
                let mut got_summary = Vec::with_capacity(n);
                for r in rows {
                    let id = r.get("id").and_then(Cell::text).ok_or("missing id")?;
                    let v = r
                        .get("embedding")
                        .and_then(Cell::as_vec)
                        .ok_or("missing embedding")?;
                    let b = r.get("body").and_then(Cell::text).ok_or("missing body")?;
                    if v.len() != dim {
                        return Err("embedding dim mismatch".into());
                    }
                    got_summary.push(json!([id, v.len() as i64, b.len() as i64]));
                }
                result = Value::Array(got_summary);
                if result != Value::Array(expected.clone()) {
                    return Err("large_embedding readback mismatch".into());
                }
            }
            let (steady_rss_bytes, peak_rss_bytes, cpu_after) = lin::process_rusage_snapshot();
            Ok(json!({
                "samples_ns": timings,
                "execute_samples_ns": timings,
                "prepare_ns": median_f64(&prep_timings),
                "input_construct_ns": input_construct_ns,
                "cold_open_ns": median_f64(&cold_timings),
                "cpu_exec_ns": median_f64(&timings),
                "actual_ops": actual_ops,
                "embed_dim": dim,
                "result": result,
                "runtime_features": runtime_features_json(),
                "steady_rss_bytes": steady_rss_bytes,
                "peak_rss_bytes": peak_rss_bytes,
                "cpu_time_ns": cpu_after.saturating_sub(cpu_before),
            }))
        }
        "mutation_churn" => {
            let t_input = Instant::now();
            let base_recs: Vec<String> = (0..n)
                .map(|i| {
                    let wing = if i % 2 == 0 { "rag" } else { "sys" };
                    format!(
                        r#"{{ id: "mc-{i}", uri: "churn://{i}", wing: "{wing}", title: "init {i}", body: "body {i}" }}"#
                    )
                })
                .collect();
            let wave_insert_n = (n / 4).max(1);
            let wave_recs: Vec<String> = (0..wave_insert_n)
                .map(|k| {
                    let idx = n + k;
                    format!(
                        r#"{{ id: "mc-{idx}", uri: "churn://{idx}", wing: "rag", title: "wave {idx}", body: "wave body {idx}" }}"#
                    )
                })
                .collect();
            let seed_sql = format!("insert docs [{}]", base_recs.join(","));
            let wave_insert_sql = format!("insert docs [{}]", wave_recs.join(","));
            let input_construct_ns = t_input.elapsed().as_nanos() as f64;

            let fields = ["id", "wing", "title"].map(String::from);
            let mut timings = Vec::with_capacity(samples);
            let mut prep_timings = Vec::with_capacity(samples);
            let mut cold_timings = Vec::with_capacity(samples);
            let mut actual_ops = 0usize;
            let mut result = Value::Null;

            for _ in 0..samples {
                let t_cold = Instant::now();
                let mut db = Db::empty();
                cold_timings.push(t_cold.elapsed().as_nanos() as f64);
                db.run("index docs [wing]")?;
                db.run(&seed_sql)?;

                // Build CAS update & delete statements using current row hashes before timed churn wave
                let t_prep = Instant::now();
                let prep_wave_ins = db.prepare(&wave_insert_sql)?;
                let hashes: Vec<String> = db
                    .store
                    .collection("docs")
                    .iter()
                    .take(n)
                    .map(|r| {
                        r.get("hash")
                            .and_then(Cell::text)
                            .ok_or("missing hash")
                            .map(str::to_string)
                    })
                    .collect::<Result<_, _>>()?;
                let mut prep_updates = Vec::new();
                let mut prep_deletes = Vec::new();
                for (i, h) in hashes.iter().enumerate() {
                    if i % 3 == 0 {
                        let u_src = format!(
                            r#"update docs [id == "mc-{i}"] cas "{h}" {{ wing: "churned", title: "updated {i}" }}"#
                        );
                        prep_updates.push(db.prepare(&u_src)?);
                    } else if i % 5 == 0 {
                        let d_src = format!(r#"delete docs [id == "mc-{i}"] cas "{h}""#);
                        prep_deletes.push(db.prepare(&d_src)?);
                    }
                }
                prep_timings.push(t_prep.elapsed().as_nanos() as f64);

                let start = Instant::now();
                {
                    let mut tx = db.transaction()?;
                    black_box(tx.run_prepared(&prep_wave_ins)?);
                    for u in &prep_updates {
                        black_box(tx.run_prepared(u)?);
                    }
                    for d in &prep_deletes {
                        black_box(tx.run_prepared(d)?);
                    }
                    tx.commit()?;
                }
                timings.push(start.elapsed().as_nanos() as f64);
                actual_ops += 1;

                let after_handle =
                    db.run("docs | sort id asc | { id, wing, title } | take all")?;
                result = canonical(&after_handle.rows, &fields);
            }

            let (steady_rss_bytes, peak_rss_bytes, cpu_after) = lin::process_rusage_snapshot();
            Ok(json!({
                "samples_ns": timings,
                "execute_samples_ns": timings,
                "prepare_ns": median_f64(&prep_timings),
                "input_construct_ns": input_construct_ns,
                "cold_open_ns": median_f64(&cold_timings),
                "cpu_exec_ns": median_f64(&timings),
                "actual_ops": actual_ops,
                "result": result,
                "runtime_features": runtime_features_json(),
                "steady_rss_bytes": steady_rss_bytes,
                "peak_rss_bytes": peak_rss_bytes,
                "cpu_time_ns": cpu_after.saturating_sub(cpu_before),
            }))
        }
        other => Err(format!("unsupported extended case: {other}").into()),
    }
}

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let stdin = io::stdin();
    let mut out = io::stdout().lock();
    let mut db = None;
    for line in stdin.lock().lines() {
        let request: Value = serde_json::from_str(&line?)?;
        if let Some(ext_case) = request.get("extended_case").and_then(Value::as_str) {
            let n = request["rows"].as_u64().ok_or("rows missing")? as usize;
            let samples = request["samples"].as_u64().ok_or("samples missing")? as usize;
            let timestamp = request
                .get("timestamp_ms")
                .and_then(Value::as_i64)
                .unwrap_or(1_700_000_000_000);
            let embed_dim = request
                .get("embed_dim")
                .and_then(Value::as_u64)
                .unwrap_or(768) as usize;
            writeln!(
                out,
                "{}",
                measure_extended_case(ext_case, n, samples, timestamp, embed_dim)?
            )?;
        } else if let Some(n) = request.get("insert_rows").and_then(Value::as_u64) {
            let samples = request["samples"].as_u64().ok_or("samples missing")?;
            let timestamp = request["timestamp_ms"]
                .as_i64()
                .ok_or("timestamp missing")?;
            let chunked_stream = request
                .get("chunked_stream")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            writeln!(
                out,
                "{}",
                measure_insert_ext(n as usize, samples as usize, timestamp, chunked_stream)?
            )?;
        } else if request.get("worker_version").and_then(Value::as_bool) == Some(true) {
            let t_cold = Instant::now();
            let _empty = black_box(Db::empty());
            let cold_open_ns = t_cold.elapsed().as_nanos() as f64;
            let (steady_rss_bytes, peak_rss_bytes, cpu_time_ns) = lin::process_rusage_snapshot();
            writeln!(
                out,
                "{}",
                json!({
                    "version": lin::VERSION,
                    "cold_open_ns": cold_open_ns,
                    "runtime_features": runtime_features_json(),
                    "steady_rss_bytes": steady_rss_bytes,
                    "peak_rss_bytes": peak_rss_bytes,
                    "cpu_time_ns": cpu_time_ns,
                })
            )?;
        } else if let Some(n) = request.get("rows").and_then(Value::as_u64) {
            let (seeded, cold_open_ns, seed_ns) = seed(n as usize)?;
            db = Some(seeded);
            let rusage = rusage_json();
            writeln!(
                out,
                "{}",
                json!({
                    "ready": true,
                    "version": lin::VERSION,
                    "cold_open_ns": cold_open_ns,
                    "seed_ns": seed_ns,
                    "runtime_features": runtime_features_json(),
                    "steady_rss_bytes": rusage["steady_rss_bytes"],
                    "peak_rss_bytes": rusage["peak_rss_bytes"],
                    "cpu_time_ns": rusage["cpu_time_ns"],
                })
            )?;
        } else {
            let db = db.as_mut().ok_or("worker not initialized")?;
            let (_, _, cpu_before) = lin::process_rusage_snapshot();
            let src = request["source"].as_str().ok_or("source missing")?;
            let t_prep = Instant::now();
            let query = db.prepare(src)?;
            let prepare_ns = t_prep.elapsed().as_nanos() as f64;

            let iterations = request["iterations"].as_u64().ok_or("iterations missing")?;
            let samples = request["samples"].as_u64().ok_or("samples missing")?;
            if iterations == 0 || samples == 0 {
                return Err("empty measurement".into());
            }
            let fields: Vec<String> = serde_json::from_value(request["fields"].clone())?;
            if samples >= 8 && std::env::var_os("LIN_PROJECTION_POSTWRITE").is_some() {
                db.run(r#"update docs[id == "d-0"] cas each { title:"postwrite marker" }"#)?;
                let primed = query.run_batch(db)?;
                assert_eq!(primed.cols[1].text_at(0), Some("postwrite marker"));
                drop(primed);
                db.run(r#"update docs[id == "d-0"] cas each { title:"doc 0 wal note" }"#)?;
            }
            let first_start = Instant::now();
            let initial = query.run_batch(db)?;
            let first_ns = first_start.elapsed().as_nanos();
            if let Some(path) = std::env::var_os("LIN_PROJECTION_FIRST") {
                use std::io::Write;
                let mut f = std::fs::OpenOptions::new().append(true).create(true).open(path)?;
                writeln!(f, "{first_ns}")?;
            }
            let initial_rows = initial.n();
            if samples >= 8 && std::env::var_os("LIN_PROJECTION_POSTWRITE").is_some() {
                assert_eq!(initial.cols[1].text_at(0), Some("doc 0 wal note"));
            }
            drop(initial);
            let second_start = Instant::now();
            let second = query.run_batch(db)?;
            let second_ns = second_start.elapsed().as_nanos();
            assert_eq!(initial_rows, second.n());
            let before = canonical(&second.to_rows(), &fields);
            drop(second);
            for _ in 0..3 {
                black_box(query.run_batch(db)?);
            }
            let mut timings = Vec::with_capacity(samples as usize);
            let mut builds = Vec::new();
            let mut drops = Vec::new();
            let mut actual_ops = 0u64;
            for _ in 0..samples {
                let start = Instant::now();
                let mut build = 0u128;
                let mut release = 0u128;
                for _ in 0..iterations {
                    let begin = Instant::now();
                    let batch = black_box(query.run_batch(db)?);
                    let ready = Instant::now();
                    drop(batch);
                    release += ready.elapsed().as_nanos();
                    build += ready.duration_since(begin).as_nanos();
                    actual_ops += 1;
                }
                builds.push(build / iterations as u128);
                drops.push(release / iterations as u128);
                timings.push(start.elapsed().as_nanos() as f64 / iterations as f64);
            }
            if samples >= 8 {
                use std::io::Write as _;
                let mut profile = std::fs::OpenOptions::new().append(true).create(true)
                    .open(std::env::var("LIN_COLUMN_PROFILE")?)?;
                writeln!(profile, "{}", json!({"rows": before.as_array().ok_or("expected canonical row array")?.len(), "initial_request_ns": first_ns, "second_request_ns": second_ns, "build_ns": builds, "drop_ns": drops}))?;
            }
            let after = canonical(&query.run_batch(db)?.to_rows(), &fields);
            if before != after {
                return Err("result changed during measurement".into());
            }
            let (steady_rss_bytes, peak_rss_bytes, cpu_after) = lin::process_rusage_snapshot();
            writeln!(
                out,
                "{}",
                json!({
                    "samples_ns": timings,
                    "execute_samples_ns": timings,
                    "prepare_ns": prepare_ns,
                    "cpu_exec_ns": median_f64(&timings),
                    "actual_ops": actual_ops,
                    "result": after,
                    "steady_rss_bytes": steady_rss_bytes,
                    "peak_rss_bytes": peak_rss_bytes,
                    "cpu_time_ns": cpu_after.saturating_sub(cpu_before),
                })
            )?;
        }
        out.flush()?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hundred_thousand_native_rows_respect_default_statement_quotas() {
        // A single AST for this fixture exceeds the default 8 MiB quota.
        // Exact six-field readback and default embeddings are checked by measure_insert.
        let measured = measure_insert(100_000, 1, 123456).unwrap();
        assert_eq!(measured["statements"], 10);
        assert_eq!(measured["samples_ns"].as_array().unwrap().len(), 1);
        assert_eq!(measured["result"].as_array().unwrap().len(), 100_000);
        assert_eq!(measured["result"][99_999][0], "d-99999");
        assert_eq!(measured["result"][99_999][4], 123456);
    }
}
