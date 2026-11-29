use lin::Db;
use std::{fs::File, io::{BufWriter, Write}};

#[test]
fn projection_transcript() {
    let mut db = Db::empty();
    for start in (0..70_000).step_by(500) {
        let docs: Vec<_> = (start..start+500).map(|i| {
            let wing=if i%2==0 { "even" } else { "odd" };
            let title=match i%5 {
                0=>String::new(), 1=>String::from(", title:\"\""),
                2=>String::from(", title:\"é\""), 3=>format!(", title:\"short{i}\""),
                _=>format!(", title:\"Длинная строка документа {i}\""),
            };
            format!(r#"{{id:"doc{i}", uri:"raw://projection/{i}", wing:"{wing}", layer:"raw"{title}}}"#)
        }).collect();
        db.run(&format!("insert docs [{}]",docs.join(","))).unwrap();
    }
    db.run("index docs [wing]").unwrap();
    let mut out=BufWriter::new(File::create(std::env::var("PROJECTION_TRANSCRIPT").unwrap()).unwrap());
    for filter in ["even","odd","absent"] {
        for fields in ["title, id","uri, title","title","title, id, wing"] {
            for range in ["skip 0 | take all","skip 19 | take 4095","skip 18 | take 32769","skip 34999 | take all","take 0"] {
                let q=format!(r#"docs | wing == "{filter}" | {{ {fields} }} | {range}"#);
                let batch=db.run_batch(&q).unwrap();
                writeln!(out,"{q} {}",batch.n()).unwrap();
                for col in &batch.cols {
                    for i in 0..batch.n() {
                        serde_json::to_writer(&mut out,&col.get(i)).unwrap();
                    }
                }
                serde_json::to_writer(&mut out,&batch.to_rows()).unwrap();
                serde_json::to_writer(&mut out,&batch.into_rows()).unwrap();
            }
        }
    }
    out.flush().unwrap();
}
