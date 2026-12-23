// Copyright Motia LLC and/or licensed to Motia LLC under one or more
// contributor license agreements. Licensed under the Elastic License 2.0;
// you may not use this file except in compliance with the Elastic License 2.0.
// This software is patent protected. We welcome discussions - reach out at team@iii.dev
// See LICENSE and PATENTS files for details.

use super::*;

#[tokio::test]
async fn malformed_writers_at_startup_keep_the_entry_and_warn() {
    use std::io::{Read, Seek};
    let mut log = tempfile::tempfile().unwrap();
    let subscriber = tracing_subscriber::fmt()
        .with_ansi(false)
        .with_writer(log.try_clone().unwrap())
        .finish();
    let _guard = tracing::subscriber::set_default(subscriber);
    let dir = tempfile::tempdir().unwrap();
    let cases = [
        ("scalar", "billing"),
        ("null-list", "null"),
        ("mixed", "[billing, 42]"),
        ("mapping", "{billing: true}"),
    ];
    for (id, writers) in cases {
        std::fs::write(
            dir.path().join(format!("{id}.yaml")),
            format!("id: {id}\nname: 123\ndescription: test\nvalue: 1\nwriters: {writers}\n"),
        )
        .unwrap();
    }
    let f = fixture_in(dir).await;
    f.worker.store.prime_from_adapter().await.unwrap();
    let mut caller = f.connect(None, Some("billing"));
    log.rewind().unwrap();
    let mut messages = String::new();
    log.read_to_string(&mut messages).unwrap();
    for (id, _) in cases {
        let entry = f.worker.store.get(id).await.expect("entry");
        assert_eq!(entry.name, "123");
        assert_eq!(entry.value, json!(1));
        assert_eq!(f.writers(id).await, Some(vec![]));
        refused(
            f.call(&mut caller, "configuration::set", set(id, 2, false))
                .await,
            "NOT_A_WRITER",
            id,
        );
        assert!(
            messages.lines().any(|line| {
                line.contains("WARN") && line.contains(id) && line.contains("writers")
            }),
            "{messages}"
        );
    }
}

#[tokio::test]
async fn malformed_writers_edit_keeps_the_entry_and_revokes_worker_writes() {
    let f = fixture().await;
    let mut billing = f.connect(None, Some("billing"));
    owned_entry(&f, &mut billing).await;
    let (tx, mut rx) = mpsc::unbounded_channel();
    f.worker.store.adapter().watch(tx).await.unwrap();
    files::edit_writers(&f, "billing", Some(json!("billing")));
    let change = tokio::time::timeout(Duration::from_secs(5), rx.recv())
        .await
        .unwrap()
        .unwrap();
    f.worker.handle_external_change(change).await;
    assert_eq!(f.value("billing").await, json!({"n": 1}));
    assert_eq!(f.writers("billing").await, Some(vec![]));
    refused(
        f.call(&mut billing, "configuration::set", set("billing", 2, true))
            .await,
        "NOT_A_WRITER",
        "billing",
    );
}

#[tokio::test]
async fn a_pending_null_writers_field_is_neither_absent_nor_overwritten() {
    let (f, mut caller) = open_entry().await;
    files::edit_writers(&f, "open", Some(Value::Null));
    for (function, input) in [
        ("configuration::set", set("open", 2, true)),
        ("configuration::migrate", migrate("open", "other")),
        ("configuration::migrate", migrate("missing", "open")),
    ] {
        refused(
            f.call(&mut caller, function, input).await,
            "ADAPTER_ERROR",
            "open",
        );
        assert_eq!(f.file("open").get("writers"), Some(&Value::Null));
        assert_eq!(f.value("open").await, json!({"n": 1}));
    }
}

#[tokio::test]
async fn a_save_leaves_an_unparsable_file_untouched() {
    let (f, mut caller) = open_entry().await;
    let path = f.dir.path().join("open.yaml");
    let broken: &[u8] = b"value: [unclosed\n";
    std::fs::write(&path, broken).unwrap();
    let err = f
        .call(&mut caller, "configuration::set", set("open", 2, true))
        .await
        .expect_err("refused");
    assert_eq!(err.code, "ADAPTER_ERROR", "{}", err.message);
    assert_eq!(std::fs::read(&path).unwrap(), broken);
    assert_eq!(f.value("open").await, json!({"n": 1}));
}
