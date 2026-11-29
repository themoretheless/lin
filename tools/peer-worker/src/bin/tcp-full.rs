#[path = "common/fixture.rs"]
mod fixture;
use lin::{Cell, ClientOpts, Db, LinServer, OpenOpts, RecordBatch, ServerClient, ServerConfig, SyncMode};
use std::{path::PathBuf, time::Instant};

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let mut args = std::env::args().skip(1);
    let dir = PathBuf::from(args.next().ok_or("missing directory")?);
    let n: usize = args.next().ok_or("missing size")?.parse()?;
    let db = Db::open_with(&dir, OpenOpts { sync: SyncMode::Full, cold: false })?;
    let server = LinServer::start(db, ServerConfig {
        bind_addr: "127.0.0.1:0".into(), ..Default::default()
    })?;
    let client = ServerClient::connect(server.local_addr().to_string(), ClientOpts::default())?;
    client.execute("index docs [wing, ts]")?;
    let names = ["id", "uri", "wing", "title", "ts", "body", "layer"].map(String::from);
    let rows = fixture::fixture(n);
    let start = Instant::now();
    let mut affected = 0;
    for chunk in rows.chunks(10000) {
        let mut batch = RecordBatch::with_capacity(names.to_vec(), chunk.len());
        for (id, uri, wing, title, ts, body, layer) in chunk {
            batch.push_cells([
                Cell::from(id.as_str()), Cell::from(uri.as_str()), Cell::from(wing.as_str()),
                Cell::from(title.as_str()), Cell::Time(*ts), Cell::from(body.as_str()), Cell::from(layer.as_str()),
            ]);
        }
        affected += client.insert_batch("docs", &batch)?.affected;
    }
    let elapsed = start.elapsed().as_nanos();
    assert_eq!(affected, n);
    drop(client);
    drop(server.shutdown()?);
    let db = Db::open(&dir)?;
    let stored = db.store.collection("docs");
    assert_eq!(stored.len(), n);
    for (row, (id, uri, wing, title, ts, body, layer)) in stored.iter().zip(&rows) {
        for (field, expected) in [("id", id), ("uri", uri), ("wing", wing), ("title", title), ("body", body), ("layer", layer)] {
            assert_eq!(row.get(field).and_then(Cell::text), Some(expected.as_str()));
        }
        assert_eq!(row.get("ts"), Some(&Cell::Time(*ts)));
    }
    println!("{elapsed}");
    Ok(())
}
