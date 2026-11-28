use std::{env, error::Error, time::Instant};
use tiberius::{AuthMethod, Client, Config, IntoSql, TokenRow};
use tokio::net::TcpStream;
use tokio_util::compat::TokioAsyncWriteCompatExt;

fn main() -> Result<(), Box<dyn Error>> {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?
        .block_on(measure())
}

async fn measure() -> Result<(), Box<dyn Error>> {
    let n = env::args()
        .nth(1)
        .ok_or("missing row count")?
        .parse::<usize>()?;
    let mut config = Config::new();
    config.host(env::var("LIN_BENCH_MSSQL_HOST")?);
    config.port(env::var("LIN_BENCH_MSSQL_PORT")?.parse()?);
    config.database(env::var("LIN_BENCH_MSSQL_DATABASE")?);
    config.authentication(AuthMethod::sql_server(
        env::var("LIN_BENCH_MSSQL_USER")?,
        env::var("LIN_BENCH_MSSQL_PASSWORD")?,
    ));
    config.trust_cert();
    let socket = TcpStream::connect(config.get_addr()).await?;
    socket.set_nodelay(true)?;
    let mut db = Client::connect(config, socket.compat_write()).await?;
    let rows: Vec<_> = (0..n)
        .map(|i| {
            (
                format!("d-{i}"),
                format!("bench://{i}"),
                if i % 2 == 0 { "rag" } else { "sys" },
                format!("doc {i} {}", if i % 10 == 0 { "wal note" } else { "plain" }),
                format!("body {i}"),
            )
        })
        .collect();
    let start = Instant::now();
    for chunk in rows.chunks(10000) {
        db.simple_query("BEGIN TRANSACTION")
            .await?
            .into_results()
            .await?;
        let mut bulk = db.bulk_insert("dbo.docs").await?;
        for (id, uri, wing, title, body) in chunk {
            let mut row = TokenRow::new();
            for text in [id.as_str(), uri.as_str(), *wing, title.as_str()] {
                row.push(text.into_sql());
            }
            row.push(123456_i64.into_sql());
            row.push(body.as_str().into_sql());
            row.push("wiki".into_sql());
            bulk.send(row).await?;
        }
        bulk.finalize().await?;
        db.simple_query("COMMIT TRANSACTION")
            .await?
            .into_results()
            .await?;
    }
    println!("{}", start.elapsed().as_nanos());
    Ok(())
}
