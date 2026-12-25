// Copyright Motia LLC and/or licensed to Motia LLC under one or more
// contributor license agreements. Licensed under the Elastic License 2.0;
// you may not use this file except in compliance with the Elastic License 2.0.
// This software is patent protected. We welcome discussions - reach out at team@iii.dev
// See LICENSE and PATENTS files for details.

use super::super::adapters::ExternalChange;
use super::*;

pub(super) fn edit_writers(f: &Fixture, id: &str, writers: Option<Value>) {
    let mut file = f.file(id);
    if let Some(list) = writers {
        file["writers"] = list;
    } else {
        file.as_object_mut().unwrap().remove("writers");
    }
    std::fs::write(
        f.dir.path().join(format!("{id}.yaml")),
        serde_yaml::to_string(&file).unwrap(),
    )
    .unwrap();
}

#[tokio::test]
async fn writers_added_to_the_file_are_enforced() {
    let f = fixture().await;
    let mut billing = f.connect(None, Some("billing"));
    let mut other = f.connect(None, Some("other"));
    f.call(
        &mut billing,
        "configuration::register",
        register("billing", 1, None),
    )
    .await
    .unwrap();
    f.worker.initialize().await.expect("watcher");

    std::fs::write(
        f.dir.path().join("billing.yaml"),
        "id: billing\nname: billing\ndescription: test\nvalue:\n  n: 1\nwriters:\n  - billing\n",
    )
    .unwrap();
    tokio::time::timeout(Duration::from_secs(5), async {
        while f.writers("billing").await.is_none() {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("the watcher applied the edit");

    refused(
        f.call(&mut other, "configuration::set", set("billing", 2, true))
            .await,
        "NOT_A_WRITER",
        "billing",
    );
    f.call(&mut billing, "configuration::set", set("billing", 3, true))
        .await
        .expect("named in the file");
    assert_eq!(f.file("billing")["writers"], json!(["billing"]));
    f.worker.destroy().await.unwrap();
}

#[tokio::test]
async fn set_preserves_writers_added_before_the_first_scan() {
    let (f, mut caller) = open_entry().await;
    edit_writers(&f, "open", Some(json!(["next"])));
    f.call(&mut caller, "configuration::set", set("open", 2, true))
        .await
        .unwrap();
    assert_eq!(f.file("open")["writers"], json!(["next"]));
    assert_eq!(f.file("open")["value"], json!({"n": 2}));
    assert_eq!(f.writers("open").await, None);
}

#[tokio::test]
async fn saves_preserve_an_unscanned_replacement_or_removal() {
    for writers in [Some(json!(["next"])), None] {
        let f = fixture().await;
        let mut billing = f.connect(None, Some("billing"));
        owned_entry(&f, &mut billing).await;
        edit_writers(&f, "billing", writers.clone());
        for (function, input) in [
            ("configuration::register", register("billing", 2, None)),
            ("configuration::ensure", ensure("billing", None)),
            ("configuration::set", set("billing", 3, true)),
        ] {
            f.call(&mut billing, function, input).await.unwrap();
            assert_eq!(
                f.file("billing").get("writers"),
                writers.as_ref(),
                "{function}"
            );
            assert_eq!(f.writers("billing").await, Some(vec!["billing".into()]));
        }
        let conflict = register("billing", 4, Some(json!(["replacement"])));
        refused(
            f.call(&mut billing, "configuration::register", conflict)
                .await,
            "ADAPTER_ERROR",
            "billing",
        );
        assert_eq!(f.file("billing").get("writers"), writers.as_ref());
    }
}

/// The entry was loaded from `legacy.yaml`, so its first save creates
/// `billing.yaml`, which wins from then on.
async fn first_save_preserves_an_unscanned_edit(function: &str, input: Value) {
    for writers in [Some("next"), None] {
        let dir = tempfile::tempdir().unwrap();
        let legacy = dir.path().join("legacy.yaml");
        write_billing_file(dir.path(), "legacy.yaml", 1, "billing");
        // `set` needs the schema.
        let mut loaded = std::fs::read_to_string(&legacy).unwrap();
        loaded.push_str("schema: {type: object}\n");
        std::fs::write(&legacy, loaded).unwrap();
        let f = fixture_in(dir).await;
        f.worker.store.prime_from_adapter().await.unwrap();
        let mut billing = f.connect(None, Some("billing"));

        // The save cannot tell what a broken edit did to the list.
        std::fs::write(&legacy, "value: [unclosed\n").unwrap();
        refused(
            f.call(&mut billing, function, input.clone()).await,
            "ADAPTER_ERROR",
            "legacy.yaml",
        );
        assert!(!f.dir.path().join("billing.yaml").exists());

        if let Some(writer) = writers {
            write_billing_file(f.dir.path(), "legacy.yaml", 1, writer);
        } else {
            let open = "id: billing\nname: billing\ndescription: test\nvalue: {n: 1}\n";
            std::fs::write(&legacy, open).unwrap();
        }
        f.call(&mut billing, function, input.clone()).await.unwrap();
        assert!(f.dir.path().join("billing.yaml").exists());
        assert_eq!(f.writers("billing").await, Some(vec!["billing".into()]));

        let Fixture { dir, .. } = f;
        let f = fixture_in(dir).await;
        f.worker.store.prime_from_adapter().await.unwrap();
        let expected = writers.map(|writer| vec![writer.to_string()]);
        assert_eq!(f.writers("billing").await, expected);
    }
}

#[tokio::test]
async fn first_register_preserves_an_unscanned_edit_in_a_file_with_another_name() {
    first_save_preserves_an_unscanned_edit("configuration::register", register("billing", 2, None))
        .await;
}

#[tokio::test]
async fn first_ensure_preserves_an_unscanned_edit_in_a_file_with_another_name() {
    first_save_preserves_an_unscanned_edit("configuration::ensure", ensure("billing", None)).await;
}

#[tokio::test]
async fn first_set_preserves_an_unscanned_edit_in_a_file_with_another_name() {
    first_save_preserves_an_unscanned_edit("configuration::set", set("billing", 2, true)).await;
}

#[tokio::test]
async fn migration_cannot_overwrite_a_pending_destination_list() {
    let f = fixture().await;
    let mut billing = f.connect(None, Some("billing"));
    owned_entry(&f, &mut billing).await;
    f.call(
        &mut billing,
        "configuration::register",
        register("old", 2, Some(json!(["self"]))),
    )
    .await
    .unwrap();
    edit_writers(&f, "billing", Some(json!(["next"])));
    refused(
        f.call(
            &mut billing,
            "configuration::migrate",
            migrate("old", "billing"),
        )
        .await,
        "ADAPTER_ERROR",
        "billing",
    );
    assert_eq!(f.file("billing")["writers"], json!(["next"]));
    assert_eq!(f.file("old")["value"], json!({"n":2}));
}

#[tokio::test]
async fn queued_writer_edit_takes_effect_when_accepted() {
    let f = fixture().await;
    let mut billing = f.connect(None, Some("billing"));
    let mut next = f.connect(None, Some("next"));
    owned_entry(&f, &mut billing).await;
    let (tx, mut rx) = mpsc::unbounded_channel();
    f.worker.store.adapter().watch(tx).await.unwrap();
    edit_writers(&f, "billing", Some(json!(["next"])));
    let change = tokio::time::timeout(Duration::from_secs(5), rx.recv())
        .await
        .unwrap()
        .unwrap();
    refused(
        f.call(&mut next, "configuration::set", set("billing", 2, false))
            .await,
        "NOT_A_WRITER",
        "billing",
    );
    f.call(&mut billing, "configuration::set", set("billing", 2, true))
        .await
        .unwrap();
    assert_eq!(f.writers("billing").await, Some(vec!["billing".into()]));
    assert_eq!(f.file("billing")["writers"], json!(["next"]));
    f.worker.handle_external_change(change).await;
    // The save superseded the queued value. Apply the scan of the saved document.
    let saved = tokio::time::timeout(Duration::from_secs(5), rx.recv())
        .await
        .unwrap()
        .unwrap();
    f.worker.handle_external_change(saved).await;
    assert_eq!(f.writers("billing").await, Some(vec!["next".into()]));
    assert_eq!(f.value("billing").await, json!({"n": 2}));
    refused(
        f.call(&mut billing, "configuration::set", set("billing", 3, false))
            .await,
        "NOT_A_WRITER",
        "billing",
    );
    f.call(&mut next, "configuration::set", set("billing", 4, true))
        .await
        .unwrap();
}

pub(super) async fn reject_edit(f: &Fixture) -> mpsc::UnboundedReceiver<ExternalChange> {
    let (tx, mut rx) = mpsc::unbounded_channel();
    f.worker.store.adapter().watch(tx).await.unwrap();
    let mut file = f.file("billing");
    file["writers"] = json!(["next"]);
    file["value"] = json!({"n": "invalid"});
    std::fs::write(
        f.dir.path().join("billing.yaml"),
        serde_yaml::to_string(&file).unwrap(),
    )
    .unwrap();
    let change = tokio::time::timeout(Duration::from_secs(5), rx.recv())
        .await
        .unwrap()
        .unwrap();
    f.worker.handle_external_change(change).await;
    assert_eq!(f.value("billing").await, json!({"n": 1}));
    assert_eq!(f.writers("billing").await, Some(vec!["billing".into()]));
    rx
}

#[tokio::test]
async fn rejected_value_keeps_the_accepted_writers() {
    let f = fixture().await;
    let mut billing = f.connect(None, Some("billing"));
    let mut next = f.connect(None, Some("next"));
    owned_entry(&f, &mut billing).await;
    reject_edit(&f).await;
    refused(
        f.call(&mut next, "configuration::set", set("billing", 2, false))
            .await,
        "NOT_A_WRITER",
        "billing",
    );
    f.call(&mut billing, "configuration::set", set("billing", 3, false))
        .await
        .unwrap();
}

#[tokio::test]
async fn migration_cannot_erase_destination_writers_after_a_source_edit() {
    let f = fixture().await;
    let mut billing = f.connect(None, Some("billing"));
    owned_entry(&f, &mut billing).await;
    f.call(
        &mut billing,
        "configuration::register",
        register("old", 2, Some(json!(["self"]))),
    )
    .await
    .unwrap();
    edit_writers(&f, "old", None);
    refused(
        f.call(
            &mut billing,
            "configuration::migrate",
            migrate("old", "billing"),
        )
        .await,
        "ADAPTER_ERROR",
        "old",
    );
    assert_eq!(f.file("billing")["writers"], json!(["billing"]));
    assert_eq!(f.file("old")["value"], json!({"n":2}));
}

#[tokio::test]
async fn a_literal_self_in_the_file_warns_and_names_nobody() {
    use std::io::{Read, Seek};
    let mut log = tempfile::tempfile().unwrap();
    let subscriber = tracing_subscriber::fmt()
        .with_ansi(false)
        .with_writer(log.try_clone().unwrap())
        .finish();
    let _guard = tracing::subscriber::set_default(subscriber);
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(
        dir.path().join("demo.yaml"),
        "id: demo\nname: demo\ndescription: test\nvalue: 1\nwriters: [self]\n",
    )
    .unwrap();
    let f = fixture_in(dir).await;
    f.worker.store.prime_from_adapter().await.unwrap();
    let mut caller = f.connect(None, Some("self"));
    refused(
        f.call(&mut caller, "configuration::set", set("demo", 2, false))
            .await,
        "NOT_A_WRITER",
        "demo",
    );
    log.rewind().unwrap();
    let mut messages = String::new();
    log.read_to_string(&mut messages).unwrap();
    assert!(messages.contains("names no worker"), "{messages}");
}

#[tokio::test]
async fn persistent_set_after_rejection_reapplies_the_saved_writers() {
    let f = fixture().await;
    let mut billing = f.connect(None, Some("billing"));
    owned_entry(&f, &mut billing).await;
    let mut rx = reject_edit(&f).await;

    f.call(&mut billing, "configuration::set", set("billing", 3, true))
        .await
        .unwrap();
    let change = tokio::time::timeout(Duration::from_secs(5), rx.recv())
        .await
        .expect("the watcher rechecks the saved list")
        .unwrap();
    f.worker.handle_external_change(change).await;
    assert_eq!(f.file("billing")["writers"], json!(["next"]));
    assert_eq!(f.writers("billing").await, Some(vec!["next".into()]));
    assert_eq!(f.value("billing").await, json!({"n": 3}));
}

async fn write_and_scan(
    f: &Fixture,
    file: &Value,
    rx: &mut mpsc::UnboundedReceiver<ExternalChange>,
) -> ExternalChange {
    std::fs::write(
        f.dir.path().join("billing.yaml"),
        serde_yaml::to_string(file).unwrap(),
    )
    .unwrap();
    next_scan(rx).await
}

async fn next_scan(rx: &mut mpsc::UnboundedReceiver<ExternalChange>) -> ExternalChange {
    tokio::time::timeout(Duration::from_secs(5), rx.recv())
        .await
        .expect("the watcher scanned the edit")
        .unwrap()
}

#[tokio::test]
async fn an_accepted_edit_does_not_let_in_a_later_invalid_one() {
    let f = fixture().await;
    let mut billing = f.connect(None, Some("billing"));
    owned_entry(&f, &mut billing).await;
    let (tx, mut rx) = mpsc::unbounded_channel();
    f.worker.store.adapter().watch(tx).await.unwrap();

    let mut file = f.file("billing");
    file["value"] = json!({"n": 2});
    let valid = write_and_scan(&f, &file, &mut rx).await;
    file["value"] = json!({"n": "invalid"});
    file["writers"] = json!(["next"]);
    let invalid = write_and_scan(&f, &file, &mut rx).await;
    for change in [valid, invalid] {
        f.worker.handle_external_change(change).await;
        assert_eq!(f.value("billing").await, json!({"n": 1}));
        assert_eq!(f.writers("billing").await, Some(vec!["billing".into()]));
    }

    file["value"] = json!({"n": 3});
    let repaired = write_and_scan(&f, &file, &mut rx).await;
    f.worker.handle_external_change(repaired).await;
    assert_eq!(f.value("billing").await, json!({"n": 3}));
    assert_eq!(f.writers("billing").await, Some(vec!["next".into()]));
}

#[tokio::test]
async fn a_queued_delete_does_not_let_in_an_invalid_recreated_file() {
    for with_schema in [false, true] {
        let f = fixture().await;
        let mut billing = f.connect(None, Some("billing"));
        owned_entry(&f, &mut billing).await;
        let (tx, mut rx) = mpsc::unbounded_channel();
        f.worker.store.adapter().watch(tx).await.unwrap();

        let mut file = f.file("billing");
        std::fs::remove_file(f.dir.path().join("billing.yaml")).unwrap();
        let deleted = next_scan(&mut rx).await;
        assert!(matches!(deleted, ExternalChange::Deleted { .. }));
        // A migrated file carries a schema, which can be out of date.
        if with_schema {
            file["schema"] = json!({});
        }
        file["value"] = json!({"n": "invalid"});
        file["writers"] = json!(["next"]);
        let recreated = write_and_scan(&f, &file, &mut rx).await;
        for change in [deleted, recreated] {
            f.worker.handle_external_change(change).await;
            assert_eq!(f.value("billing").await, json!({"n": 1}));
            assert_eq!(f.writers("billing").await, Some(vec!["billing".into()]));
        }

        file["value"] = json!({"n": 3});
        let repaired = write_and_scan(&f, &file, &mut rx).await;
        f.worker.handle_external_change(repaired).await;
        assert_eq!(f.value("billing").await, json!({"n": 3}));
        assert_eq!(f.writers("billing").await, Some(vec!["next".into()]));
        let mut next = f.connect(None, Some("next"));
        for _ in 0..2 {
            f.call(&mut next, "configuration::set", set("billing", 4, true))
                .await
                .expect("the schema is still known");
        }
        f.call(
            &mut next,
            "configuration::migrate",
            migrate("missing", "billing"),
        )
        .await
        .unwrap();
        let kept = f.worker.store.schema_view("billing").await.unwrap();
        assert_eq!(kept.schema, schema());
    }
}

#[tokio::test]
async fn a_broken_file_keeps_its_list_and_then_its_id() {
    let dir = tempfile::tempdir().unwrap();
    write_billing_file(dir.path(), "legacy.yaml", 1, "billing");
    let f = fixture_in(dir).await;
    f.worker.store.prime_from_adapter().await.unwrap();
    let mut billing = f.connect(None, Some("billing"));
    f.call(
        &mut billing,
        "configuration::register",
        register("billing", 2, Some(json!(["next"]))),
    )
    .await
    .unwrap();
    let (tx, mut rx) = mpsc::unbounded_channel();
    f.worker.store.adapter().watch(tx).await.unwrap();
    std::fs::write(f.dir.path().join("billing.yaml"), "value: [unclosed\n").unwrap();
    write_open_file(&f, "open.yaml");
    assert_eq!(next_scan(&mut rx).await.id(), "open");
    let cached = f.worker.store.adapter().get("billing").await.unwrap();
    assert_eq!(cached.unwrap().writers, Some(vec!["next".into()]));

    // At startup there is no cached entry to keep, so the other file applies.
    let Fixture { dir, .. } = f;
    let f = fixture_in(dir).await;
    f.worker.store.prime_from_adapter().await.unwrap();
    assert_eq!(f.value("billing").await, json!({"n": 1}));
    assert_eq!(f.writers("billing").await, Some(vec!["billing".into()]));

    let mut billing = f.connect(None, Some("billing"));
    f.call(&mut billing, "configuration::set", set("billing", 3, false))
        .await
        .expect("listed in the other file");
    refused(
        f.call(
            &mut billing,
            "configuration::register",
            register("billing", 3, None),
        )
        .await,
        "ADAPTER_ERROR",
        "billing",
    );

    // Without another file, nobody can write the id.
    let Fixture { dir, .. } = f;
    std::fs::remove_file(dir.path().join("legacy.yaml")).unwrap();
    let f = fixture_in(dir).await;
    f.worker.store.prime_from_adapter().await.unwrap();
    assert!(f.worker.store.get("billing").await.is_none());
    let mut billing = f.connect(None, Some("billing"));
    refused(
        f.call(
            &mut billing,
            "configuration::register",
            register("billing", 3, None),
        )
        .await,
        "ADAPTER_ERROR",
        "billing",
    );
    let mut other = f.connect(None, Some("other"));
    refused(
        f.call(&mut other, "configuration::set", set("billing", 4, false))
            .await,
        "ADAPTER_ERROR",
        "billing",
    );
    assert!(f.worker.store.get_active("billing").await.is_none());
}

fn write_billing_file(dir: &std::path::Path, filename: &str, n: i64, writer: &str) {
    std::fs::write(
        dir.join(filename),
        format!(
            "id: billing\nname: billing\ndescription: test\nvalue: {{n: {n}}}\nwriters: [{writer}]\n"
        ),
    )
    .unwrap();
}

#[tokio::test]
async fn the_file_named_for_the_id_wins_until_it_is_removed() {
    let dir = tempfile::tempdir().unwrap();
    // Directory order is unspecified. A unit test covers both orders.
    for letter in 'a'..='z' {
        write_billing_file(dir.path(), &format!("{letter}.yaml"), 1, "old");
    }
    write_billing_file(dir.path(), "billing.yaml", 2, "billing");
    let f = fixture_in(dir).await;
    f.worker.store.prime_from_adapter().await.unwrap();
    assert_eq!(f.value("billing").await, json!({"n": 2}));
    assert_eq!(f.writers("billing").await, Some(vec!["billing".into()]));

    let (tx, mut rx) = mpsc::unbounded_channel();
    f.worker.store.adapter().watch(tx).await.unwrap();
    std::fs::remove_file(f.dir.path().join("billing.yaml")).unwrap();
    let change = next_scan(&mut rx).await;
    f.worker.handle_external_change(change).await;
    assert_eq!(f.value("billing").await, json!({"n": 1}));
    assert_eq!(f.writers("billing").await, Some(vec!["old".into()]));
}

/// The document 0.28.1 reads and writes. It ignores `writers` on load, so a
/// save drops the list.
#[derive(serde::Deserialize, serde::Serialize)]
struct EntryBeforeWriters {
    id: String,
    name: String,
    description: String,
    value: Value,
    #[serde(skip_serializing_if = "Option::is_none")]
    metadata: Option<Value>,
}

#[tokio::test]
async fn writers_dropped_by_an_older_engine_stay_off_until_restored_in_the_file() {
    let f = fixture().await;
    let mut billing = f.connect(None, Some("billing"));
    owned_entry(&f, &mut billing).await;
    let Fixture { dir, .. } = f;

    let path = dir.path().join("billing.yaml");
    let mut older: EntryBeforeWriters =
        serde_yaml::from_slice(&std::fs::read(&path).unwrap()).unwrap();
    older.value = json!({"n": 2});
    std::fs::write(&path, serde_yaml::to_string(&older).unwrap()).unwrap();

    let f = fixture_in(dir).await;
    f.worker.store.prime_from_adapter().await.unwrap();
    let mut billing = f.connect(None, Some("billing"));
    f.call(
        &mut billing,
        "configuration::register",
        register("billing", 3, Some(json!(["self"]))),
    )
    .await
    .unwrap();
    assert_eq!(f.writers("billing").await, None);
    edit_writers(&f, "billing", Some(json!(["billing"])));
    let Fixture { dir, .. } = f;

    let f = fixture_in(dir).await;
    f.worker.store.prime_from_adapter().await.unwrap();
    let mut other = f.connect(None, Some("other"));
    refused(
        f.call(&mut other, "configuration::set", set("billing", 4, false))
            .await,
        "NOT_A_WRITER",
        "billing",
    );
}
