// Copyright Motia LLC and/or licensed to Motia LLC under one or more
// contributor license agreements. Licensed under the Elastic License 2.0;
// you may not use this file except in compliance with the Elastic License 2.0.
// This software is patent protected. We welcome discussions - reach out at team@iii.dev
// See LICENSE and PATENTS files for details.

use super::super::adapters::ExternalChange;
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
    assert!(err.message.contains("open.yaml"), "{}", err.message);
    assert_eq!(std::fs::read(&path).unwrap(), broken);
    assert_eq!(f.value("open").await, json!({"n": 1}));
}

async fn next_change(rx: &mut mpsc::UnboundedReceiver<ExternalChange>) -> ExternalChange {
    tokio::time::timeout(Duration::from_secs(5), rx.recv())
        .await
        .expect("watcher event")
        .unwrap()
}

#[tokio::test]
async fn saves_preserve_incomplete_edits_and_the_last_writer_list() {
    let f = fixture().await;
    let mut billing = f.connect(None, Some("billing"));
    owned_entry(&f, &mut billing).await;
    let path = f.dir.path().join("billing.yaml");
    let (tx, mut rx) = mpsc::unbounded_channel();
    f.worker.store.adapter().watch(tx).await.unwrap();
    for (index, edit) in [
        "",
        "# editing",
        "name: billing\ndescription: test\nvalue: 1\n",
    ]
    .into_iter()
    .enumerate()
    {
        std::fs::write(&path, edit).unwrap();
        for (function, input) in [
            ("configuration::set", set("billing", 2, true)),
            (
                "configuration::register",
                register("billing", 2, Some(json!(["self"]))),
            ),
            ("configuration::ensure", ensure("billing", None)),
        ] {
            let err = f
                .call(&mut billing, function, input)
                .await
                .expect_err("incomplete file");
            assert_eq!(err.code, "ADAPTER_ERROR", "{}", err.message);
            assert!(err.message.contains("billing.yaml"));
            assert_eq!(std::fs::read(&path).unwrap(), edit.as_bytes());
        }
        // A different id gives us a positive signal for each completed scan.
        let marker = format!("scan-{index}");
        std::fs::write(
            f.dir.path().join(format!("{marker}.yaml")),
            format!("id: {marker}\nname: marker\ndescription: test\nvalue: 0\n"),
        )
        .unwrap();
        let event = next_change(&mut rx).await;
        assert_eq!(event.id(), marker);
        let cached = f
            .worker
            .store
            .adapter()
            .get("billing")
            .await
            .unwrap()
            .unwrap();
        assert_eq!(cached.writers, Some(vec!["billing".into()]));
        assert_eq!(f.writers("billing").await, cached.writers);
        assert_eq!(f.value("billing").await, json!({"n": 1}));
    }
    f.worker.destroy().await.unwrap();
}

#[tokio::test]
async fn watcher_keeps_cached_entries_until_broken_files_are_repaired_or_removed() {
    let dir = tempfile::tempdir().unwrap();
    let legacy = dir.path().join("old.yaml");
    let document = |n: i64| {
        format!("id: moved\nname: moved\ndescription: test\nvalue: {n}\nwriters: [billing]\n")
    };
    std::fs::write(&legacy, document(1)).unwrap();
    let f = fixture_in(dir).await;
    f.worker.store.prime_from_adapter().await.unwrap();
    let mut billing = f.connect(None, Some("billing"));
    owned_entry(&f, &mut billing).await;
    let path = f.dir.path().join("billing.yaml");
    let (tx, mut rx) = mpsc::unbounded_channel();
    f.worker.store.adapter().watch(tx).await.unwrap();

    for file in [&path, &legacy] {
        std::fs::write(file, "value: [unclosed\n").unwrap();
    }
    // A separate valid edit confirms the watcher scanned both broken files.
    write_open_file(&f, "open.yaml");
    let event = next_change(&mut rx).await;
    assert_eq!(event.id(), "open");
    f.worker.handle_external_change(event).await;
    for id in ["billing", "moved"] {
        let cached = f.worker.store.adapter().get(id).await.unwrap().unwrap();
        assert_eq!(cached.writers, Some(vec!["billing".into()]));
        assert_eq!(cached.value, f.value(id).await);
    }
    let err = f
        .call(&mut billing, "configuration::set", set("billing", 2, true))
        .await
        .expect_err("unparsable edit");
    assert_eq!(err.code, "ADAPTER_ERROR");
    assert!(err.message.contains("billing.yaml"));

    std::fs::write(&legacy, document(2)).unwrap();
    let event = next_change(&mut rx).await;
    assert_eq!(event.id(), "moved");
    f.worker.handle_external_change(event).await;
    assert_eq!(f.value("moved").await, json!(2));

    std::fs::remove_file(&path).unwrap();
    let event = next_change(&mut rx).await;
    assert_eq!(event.id(), "billing");
    f.worker.handle_external_change(event).await;
    assert!(f.worker.store.get("billing").await.is_none());
    f.worker.destroy().await.unwrap();
}
