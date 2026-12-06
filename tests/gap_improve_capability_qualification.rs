//! Regression coverage for catalog-aware capabilities on typed graph relations.

use lin::Db;
use lin::error::ErrorCode;
use lin::security::{CapabilityPolicy, CollectionCapability};

fn typed_edge_db() -> Db {
    let mut db = Db::empty();
    db.run(
        "col authors { id: text }\n\
         col books { id: text, title: text }\n\
         rel authored: authors -> books { role: text }",
    )
    .unwrap();
    db.run(
        r#"insert authors [ { id: "a1" }, { id: "a2" } ]
           insert books [ { id: "b1", title: "One" }, { id: "b2", title: "Two" } ]
           insert docs { id: "a1", uri: "raw://a1", title: "Author key", layer: "wiki" }
           append edge authored "a1" -> "b1" { role: "writer" }"#,
    )
    .unwrap();
    db
}

fn policy(entries: &[(&str, CollectionCapability)]) -> CapabilityPolicy {
    let mut policy = CapabilityPolicy::default();
    for (collection, capability) in entries {
        policy
            .per_collection
            .insert((*collection).to_string(), *capability);
    }
    policy
}

#[test]
fn typed_edge_mutations_require_both_endpoint_collections() {
    for statement in [
        r#"append edge authored "a2" -> "b2" { role: "writer" }"#,
        r#"update edge authored "a1" -> "b1" { role: "editor" }"#,
        r#"delete edge authored "a1" -> "b1""#,
    ] {
        let mut db = typed_edge_db();
        db.set_capability_policy(Some(policy(&[("docs", CollectionCapability::all())])));
        let err = db.run(statement).unwrap_err();
        assert_eq!(
            err.code(),
            ErrorCode::PermissionDenied,
            "{statement}: {err}"
        );
    }
}

#[test]
fn typed_edge_mutations_accept_endpoint_capabilities_without_docs() {
    let mut db = typed_edge_db();
    db.set_capability_policy(Some(policy(&[
        ("authors", CollectionCapability::read_write()),
        ("books", CollectionCapability::read_write()),
    ])));
    db.run(r#"append edge authored "a2" -> "b2" { role: "writer" }"#)
        .unwrap();
    db.run(r#"update edge authored "a2" -> "b2" { role: "editor" }"#)
        .unwrap();
    db.run(r#"delete edge authored "a2" -> "b2""#).unwrap();
}

#[test]
fn typed_graph_queries_use_relation_endpoint_capabilities() {
    let mut db = typed_edge_db();
    db.set_capability_policy(Some(policy(&[
        ("authors", CollectionCapability::read_only()),
        ("books", CollectionCapability::read_only()),
    ])));
    for query in [
        r#"authors | id == "a1" | hop authored"#,
        r#"authors | id == "a1" | match a -authored-> b"#,
        r#"authors | graph authored"#,
        r#"authors | shortest_path authored to "b1""#,
        r#"authors | graph_algo pagerank authored"#,
    ] {
        db.run(query).unwrap();
    }
}

#[test]
fn graph_edge_output_cannot_bypass_endpoint_capabilities() {
    let mut db = typed_edge_db();
    db.set_capability_policy(Some(policy(&[("docs", CollectionCapability::read_only())])));
    for query in [
        r#"docs | graph authored"#,
        r#"docs | shortest_path authored to "b1""#,
    ] {
        let err = db.run(query).unwrap_err();
        assert_eq!(err.code(), ErrorCode::PermissionDenied, "{query}: {err}");
    }
}
