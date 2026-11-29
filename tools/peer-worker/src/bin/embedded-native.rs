use std::{env, error::Error, time::Instant};
type Doc = (String, String, String, String, i64, String);
type Result<T> = std::result::Result<T, Box<dyn Error>>;
const DDL: &str = "CREATE TABLE docs(id VARCHAR PRIMARY KEY,uri VARCHAR UNIQUE,wing VARCHAR,title VARCHAR,ts BIGINT,body VARCHAR); CREATE INDEX docs_wing_ts ON docs(wing,ts)";
const READ: &str = "SELECT id,uri,wing,title,ts,body FROM docs ORDER BY id";
fn main() -> Result<()> {
    let args: Vec<_> = env::args().collect();
    let n = args[2].parse::<usize>()?;
    let mut rows: Vec<Doc> = (0..n)
        .map(|i| {
            (
                format!("d-{i}"),
                format!("bench://{i}"),
                if i % 2 == 0 { "rag" } else { "sys" }.into(),
                format!("doc {i} {}", if i % 10 == 0 { "wal note" } else { "plain" }),
                123456,
                format!("body {i}"),
            )
        })
        .collect();
    match env::var("LIN_BENCH_KEY_ORDER").as_deref() {
        Ok("late") => rows.swap(n - 2, n - 1),
        Ok("shuffled") => {
            let mut state = 19u64;
            for i in (1..n).rev() {
                state = state.wrapping_mul(6364136223846793005).wrapping_add(1);
                rows.swap(i, ((state >> 32) as usize) % (i + 1));
            }
        }
        _ => {}
    }
    let mut expected = rows.clone();
    expected.sort_unstable();
    let mut times = Vec::new();
    for sample in 0..args[3].parse()? {
        let start;
        let elapsed;
        match args[1].as_str() {
            "lin-memory" | "lin-wal" => {
                use lin::{Cell, Db, RecordBatch};
                let path = std::path::Path::new(&args[4]).join(format!("db-{sample}"));
                let durable = args[1] == "lin-wal";
                let mut db = if durable {
                    Db::open_with(
                        &path,
                        lin::OpenOpts {
                            sync: lin::SyncMode::Full,
                            cold: false,
                        },
                    )?
                } else {
                    Db::empty()
                };
                db.set_wal_dictionary(Some(std::env::var_os("LIN_BENCH_DICT").is_some()));
                db.run("index docs [wing, ts]")?;
                eprintln!("LIN_TRACE_BEGIN");
                start = Instant::now();
                let names = ["id", "uri", "wing", "title", "ts", "body", "layer"].map(String::from);
                let mut batch = RecordBatch::with_capacity(names.to_vec(), n);
                for (id, uri, wing, title, ts, body) in &rows {
                    batch.push_cells([
                        Cell::from(id.as_str()),
                        Cell::from(uri.as_str()),
                        Cell::from(wing.as_str()),
                        Cell::from(title.as_str()),
                        Cell::Time(*ts),
                        Cell::from(body.as_str()),
                        Cell::from("wiki"),
                    ]);
                }
                let prepared = start.elapsed();
                let done = db.insert_batch("docs", &batch)?;
                elapsed = start.elapsed();
                eprintln!("LIN_TRACE_END");
                eprintln!("lin {} {}", prepared.as_nanos(), (elapsed - prepared).as_nanos());
                assert_eq!(done.n, n);
                if durable {
                    if let Some(target) = std::env::var_os("LIN_BENCH_EXPORT_WAL") {
                        std::fs::copy(lin::persist::log_path(&path), target)?;
                    }
                    let recovery = path.join("recovery");
                    std::fs::create_dir(&recovery)?;
                    for file in [
                        lin::persist::log_path(&path),
                        lin::persist::head_path(&path),
                        lin::persist::snapshot_path(&path),
                    ] {
                        if file.exists() {
                            std::fs::copy(&file, recovery.join(file.file_name().unwrap()))?;
                        }
                    }
                    db = Db::open(&recovery)?;
                }
                let actual = db.store.collection("docs");
                if let Some(file) = std::env::var_os("LIN_BENCH_VECTOR_BITS") {
                    use std::io::Write;
                    let mut out = std::io::BufWriter::new(std::fs::File::create(file)?);
                    for row in actual.iter() {
                        let vector = row.get("embedding").and_then(Cell::as_vec).unwrap();
                        out.write_all(&(vector.len() as u64).to_le_bytes())?;
                        for value in vector { out.write_all(&value.to_bits().to_le_bytes())?; }
                    }
                    out.flush()?;
                }
                if let Some(file) = env::var_os("LIN_EXPORT_EXTRA") {
                    let mut extra = Vec::with_capacity(n);
                    for row in actual.iter() {
                        let vector = row.get("embedding").and_then(Cell::as_vec).unwrap();
                        let mut sparse = u32::try_from(vector.len())?.to_le_bytes().to_vec();
                        for (i, value) in vector.iter().enumerate() {
                            if value.to_bits() != 0 {
                                sparse.extend_from_slice(&u16::try_from(i)?.to_le_bytes());
                                sparse.extend_from_slice(&value.to_bits().to_le_bytes());
                            }
                        }
                        extra.push((row.get("id").and_then(Cell::text).unwrap(),
                                    row.get("layer").and_then(Cell::text).unwrap(),
                                    row.get("hash").and_then(Cell::text).unwrap(), sparse));
                    }
                    serde_json::to_writer(std::fs::File::create(file)?, &extra)?;
                }
                assert_eq!(actual.len(), rows.len());
                for (row, (id, uri, wing, title, ts, body)) in actual.iter().zip(&rows) {
                    for (name, value) in [
                        ("id", id),
                        ("uri", uri),
                        ("wing", wing),
                        ("title", title),
                        ("body", body),
                    ] {
                        assert_eq!(row.get(name).and_then(Cell::text), Some(value.as_str()));
                    }
                    assert_eq!(row.get("ts"), Some(&Cell::Time(*ts)));
                    assert!(row.get("embedding").and_then(Cell::as_vec).is_some());
                }
            }
            #[cfg(feature = "duckdb-client")]
            "duckdb" => {
                let mut db = duckdb::Connection::open_in_memory()?;
                db.execute_batch(DDL)?;
                eprintln!("LIN_TRACE_BEGIN");
                start = Instant::now();
                let tx = db.transaction()?;
                {
                    let mut app = tx.appender("docs")?;
                    for (id, uri, wing, title, ts, body) in &rows {
                        app.append_row(duckdb::params![id, uri, wing, title, ts, body])?;
                    }
                    app.flush()?;
                }
                tx.commit()?;
                elapsed = start.elapsed();
                eprintln!("LIN_TRACE_END");
                let got = db
                    .prepare(READ)?
                    .query_map([], |r| {
                        Ok((
                            r.get(0)?,
                            r.get(1)?,
                            r.get(2)?,
                            r.get(3)?,
                            r.get(4)?,
                            r.get(5)?,
                        ))
                    })?
                    .collect::<std::result::Result<Vec<Doc>, _>>()?;
                assert_eq!(got, expected);
            }
            "sqlite" | "sqlite-fts" | "sqlite-memory" => {
                let path = std::path::Path::new(&args[4]).join(format!("db-{sample}"));
                let full_text = args[1] == "sqlite-fts";
                let durable = args[1] != "sqlite-memory";
                let mut db = if durable {
                    let db = rusqlite::Connection::open(&path)?;
                    db.execute_batch("PRAGMA journal_mode=WAL; PRAGMA synchronous=FULL;")?;
                    assert_eq!(
                        db.query_row("PRAGMA journal_mode", [], |r| r.get::<_, String>(0))?,
                        "wal"
                    );
                    assert_eq!(
                        db.query_row("PRAGMA synchronous", [], |r| r.get::<_, i64>(0))?,
                        2
                    );
                    db
                } else {
                    rusqlite::Connection::open_in_memory()?
                };
                let input = std::path::PathBuf::from(env::var("LIN_EXTRA_DIR")?).join(format!("{n}.json"));
                let extra: Vec<(String,String,String,Vec<u8>)> = serde_json::from_reader(std::io::BufReader::new(std::fs::File::open(input)?))?;
                assert_eq!(extra.len(), n);
                for (doc, fields) in rows.iter().zip(&extra) { assert_eq!(doc.0, fields.0); }
                db.execute_batch(DDL)?;
                db.execute_batch("ALTER TABLE docs ADD layer TEXT; ALTER TABLE docs ADD hash TEXT; ALTER TABLE docs ADD embedding BLOB")?;
                if full_text {
                    db.execute_batch("CREATE VIRTUAL TABLE docs_fts USING fts5(title,body,content='docs',content_rowid='rowid',detail=none,columnsize=0)")?;
                }
                db.prepare_cached("INSERT INTO docs VALUES(?,?,?,?,?,?,?,?,?)")?;
                eprintln!("LIN_TRACE_BEGIN");
                start = Instant::now();
                let tx = db.transaction()?;
                {
                    let mut ins = tx.prepare_cached("INSERT INTO docs VALUES(?,?,?,?,?,?,?,?,?)")?;
                    for ((id, uri, wing, title, ts, body), (_,layer,hash,embedding)) in rows.iter().zip(&extra) {
                        ins.execute(rusqlite::params![id, uri, wing, title, ts, body,layer,hash,embedding])?;
                    }
                }
                if full_text {
                    tx.execute_batch("INSERT INTO docs_fts(rowid,title,body) SELECT rowid,title,body FROM docs")?;
                }
                let inserted = start.elapsed();
                tx.commit()?;
                elapsed = start.elapsed();
                eprintln!("LIN_TRACE_END");
                eprintln!("sqlite {} {}", inserted.as_nanos(), (elapsed - inserted).as_nanos());
                if durable {
                    drop(db);
                    db = rusqlite::Connection::open(path)?;
                }
                let got = db
                    .prepare(READ)?
                    .query_map([], |r| {
                        Ok((
                            r.get(0)?,
                            r.get(1)?,
                            r.get(2)?,
                            r.get(3)?,
                            r.get(4)?,
                            r.get(5)?,
                        ))
                    })?
                    .collect::<std::result::Result<Vec<Doc>, _>>()?;
                assert_eq!(got, expected);
                if full_text {
                    db.execute_batch("INSERT INTO docs_fts(docs_fts,rank) VALUES('integrity-check',1)")?;
                    let hits: usize = db.query_row("SELECT count(*) FROM docs_fts WHERE docs_fts MATCH 'wal'", [], |r| r.get(0))?;
                    assert_eq!(hits, n.div_ceil(10));
                }
                let mut verify = db.prepare("SELECT layer, hash, embedding FROM docs WHERE id=?")?;
                for (id, layer, hash, blob) in &extra {
                    let got: (String,String,Vec<u8>) = verify.query_row([id], |r| Ok((r.get(0)?,r.get(1)?,r.get(2)?)))?;
                    assert_eq!((&got.0,&got.1,&got.2),(layer,hash,blob));
                }
            }
            _ => return Err("unknown engine".into()),
        }
        times.push(elapsed.as_nanos() as u64);
    }
    println!("{}", serde_json::to_string(&times)?);
    Ok(())
}
