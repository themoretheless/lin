pub(super) type Doc = (String, String, String, String, i64, String, String);

pub(super) fn fixture(n: usize) -> Vec<Doc> {
    (0..n)
        .map(|i| {
            let text = if i % 10 == 0 { "wal note" } else { "plain" };
            (
                format!("d-{i}"),
                format!("bench://{i}"),
                if i % 2 == 0 { "rag" } else { "sys" }.into(),
                format!("doc {i} {text}"),
                123456,
                format!("body {i}"),
                "wiki".into(),
            )
        })
        .collect()
}

