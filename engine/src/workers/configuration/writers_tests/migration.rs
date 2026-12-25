// Copyright Motia LLC and/or licensed to Motia LLC under one or more
// contributor license agreements. Licensed under the Elastic License 2.0;
// you may not use this file except in compliance with the Elastic License 2.0.
// This software is patent protected. We welcome discussions - reach out at team@iii.dev
// See LICENSE and PATENTS files for details.

use super::*;

#[tokio::test]
async fn migrate_needs_a_writer_of_the_source_and_carries_its_writers() {
    let f = fixture().await;
    let mut billing = f.connect(None, Some("billing"));
    let mut other = f.connect(None, Some("other"));
    owned_entry(&f, &mut billing).await;
    refused(
        f.call(
            &mut other,
            "configuration::migrate",
            migrate("billing", "billing-v2"),
        )
        .await,
        "NOT_A_WRITER",
        "billing",
    );
    let moved = f
        .call(
            &mut billing,
            "configuration::migrate",
            migrate("billing", "billing-v2"),
        )
        .await
        .expect("migrate");
    assert_eq!(moved["action"], "migrated");
    assert_eq!(f.writers("billing-v2").await, Some(vec!["billing".into()]));
    assert_eq!(f.file("billing-v2")["writers"], json!(["billing"]));
    refused(
        f.call(&mut other, "configuration::set", set("billing-v2", 2, true))
            .await,
        "NOT_A_WRITER",
        "billing-v2",
    );
}

#[tokio::test]
async fn migrate_needs_a_writer_of_the_destination() {
    let f = fixture().await;
    let mut billing = f.connect(None, Some("billing"));
    let mut other = f.connect(None, Some("other"));
    f.call(
        &mut other,
        "configuration::register",
        register("old", 1, Some(json!(["self"]))),
    )
    .await
    .unwrap();
    owned_entry(&f, &mut billing).await;
    refused(
        f.call(
            &mut other,
            "configuration::migrate",
            migrate("old", "billing"),
        )
        .await,
        "NOT_A_WRITER",
        "billing",
    );
    f.call(
        &mut billing,
        "configuration::register",
        register("billing", 1, Some(json!(["billing", "other"]))),
    )
    .await
    .unwrap();
    f.call(
        &mut other,
        "configuration::migrate",
        migrate("old", "billing"),
    )
    .await
    .expect("a writer of both");
    assert_eq!(f.writers("billing").await, Some(vec!["other".into()]));
}

#[tokio::test]
async fn migrate_refuses_to_add_or_remove_writers() {
    let f = fixture().await;
    let mut billing = f.connect(None, Some("billing"));
    owned_entry(&f, &mut billing).await;
    for id in ["open-source", "open-destination"] {
        f.call(
            &mut billing,
            "configuration::register",
            register(id, 1, None),
        )
        .await
        .unwrap();
    }
    refused(
        f.call(
            &mut billing,
            "configuration::migrate",
            migrate("billing", "open-destination"),
        )
        .await,
        "WRITERS_MISMATCH",
        "open-destination",
    );
    refused(
        f.call(
            &mut billing,
            "configuration::migrate",
            migrate("open-source", "billing"),
        )
        .await,
        "WRITERS_MISMATCH",
        "billing",
    );
    assert_eq!(f.value("open-destination").await, json!({ "n": 1 }));
    assert_eq!(f.writers("billing").await, Some(vec!["billing".into()]));
    f.call(
        &mut billing,
        "configuration::migrate",
        migrate("open-source", "open-destination"),
    )
    .await
    .expect("neither has writers");
}

async fn refuses_new_open_file(from: &str, to: &str) {
    let f = fixture().await;
    let mut billing = f.connect(None, Some("billing"));
    owned_entry(&f, &mut billing).await;
    let restricted = f.file("billing");

    let open = queue_open_file(&f, "open.yaml").await;

    refused(
        f.call(&mut billing, "configuration::migrate", migrate(from, to))
            .await,
        "ADAPTER_ERROR",
        "open",
    );
    assert_eq!(f.file("open"), open);
    assert_eq!(f.file("billing"), restricted);
    assert!(!f.dir.path().join(format!("{from}.yaml.bak")).exists());
    assert!(f.worker.store.get("open").await.is_none());
    assert_eq!(f.writers("billing").await, Some(vec!["billing".into()]));
}

#[tokio::test]
async fn newly_discovered_destination_cannot_gain_writers() {
    refuses_new_open_file("billing", "open").await;
}

#[tokio::test]
async fn newly_discovered_source_cannot_remove_writers() {
    refuses_new_open_file("open", "billing").await;
}

#[tokio::test]
async fn pending_source_writers_cannot_restrict_an_open_destination() {
    let (f, mut caller) = open_entry().await;
    f.call(
        &mut caller,
        "configuration::register",
        register("old", 2, None),
    )
    .await
    .unwrap();
    files::edit_writers(&f, "old", Some(json!(["next"])));
    refused(
        f.call(
            &mut caller,
            "configuration::migrate",
            migrate("old", "open"),
        )
        .await,
        "ADAPTER_ERROR",
        "old",
    );
    assert_eq!(f.file("old")["writers"], json!(["next"]));
    assert!(f.file("open").get("writers").is_none());
    assert_eq!(f.value("open").await, json!({"n": 1}));
}

#[tokio::test]
async fn refused_migration_keeps_both_accepted_entries_after_rejection() {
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
    files::reject_edit(&f).await;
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
    assert_eq!(f.value("billing").await, json!({"n": 1}));
    assert_eq!(f.value("old").await, json!({"n": 2}));
    for id in ["billing", "old"] {
        assert_eq!(f.writers(id).await, Some(vec!["billing".into()]));
    }
}

async fn pending_destination_is_not_adopted(from: &str) {
    let (f, mut caller) = open_entry().await;
    files::edit_writers(&f, "open", Some(json!(["next"])));
    refused(
        f.call(&mut caller, "configuration::migrate", migrate(from, "open"))
            .await,
        "ADAPTER_ERROR",
        "open",
    );
    assert_eq!(f.writers("open").await, None);
    assert_eq!(f.file("open")["writers"], json!(["next"]));
}

#[tokio::test]
async fn same_id_migration_refuses_pending_destination() {
    pending_destination_is_not_adopted("open").await;
}

#[tokio::test]
async fn missing_source_migration_refuses_pending_destination() {
    pending_destination_is_not_adopted("missing").await;
}

#[tokio::test]
async fn migration_uses_disk_values_metadata_and_schema_when_writers_match() {
    for (from, to, action) in [
        ("other", "open", "preserved"),
        ("open", "open", "preserved"),
        ("open", "other", "migrated"),
    ] {
        let (f, mut caller) = open_entry().await;
        let mut doc = f.file("open");
        doc["value"] = json!({"n": 2});
        doc["metadata"] = json!({"note": "pending"});
        doc["schema"] = json!({"type": "object"});
        std::fs::write(
            f.dir.path().join("open.yaml"),
            serde_yaml::to_string(&doc).unwrap(),
        )
        .unwrap();
        let result = f
            .call(&mut caller, "configuration::migrate", migrate(from, to))
            .await
            .unwrap();
        assert_eq!(result["action"], action);
        doc["id"] = json!(to);
        assert_eq!(result["entry"], doc);
        assert_eq!(f.file(to), doc);
        assert_eq!(f.value(to).await, json!({"n": 2}));
    }
}

#[tokio::test]
async fn failed_migration_leaves_a_scanned_edit_for_the_watcher() {
    let (f, mut caller) = open_entry().await;
    let (tx, mut rx) = mpsc::unbounded_channel();
    f.worker.store.adapter().watch(tx).await.unwrap();
    let mut doc = f.file("open");
    doc["value"] = json!({"n": 2});
    doc["writers"] = json!(["next"]);
    std::fs::write(
        f.dir.path().join("open.yaml"),
        serde_yaml::to_string(&doc).unwrap(),
    )
    .unwrap();

    // Hold the event after the adapter has scanned the edit but before the store applies it.
    let queued = tokio::time::timeout(Duration::from_secs(5), rx.recv())
        .await
        .unwrap()
        .unwrap();
    let target = f.dir.path().join("new.yaml");
    std::fs::create_dir(&target).unwrap();
    let read_error = std::fs::read(&target).unwrap_err();
    refused(
        f.call(
            &mut caller,
            "configuration::migrate",
            migrate("open", "new"),
        )
        .await,
        "ADAPTER_ERROR",
        &read_error.to_string(),
    );
    assert_eq!(f.value("open").await, json!({"n": 1}));
    assert_eq!(f.writers("open").await, None);

    f.worker.handle_external_change(queued).await;
    assert_eq!(f.value("open").await, doc["value"]);
    assert_eq!(f.writers("open").await, Some(vec!["next".into()]));
    refused(
        f.call(&mut caller, "configuration::ensure", ensure("open", None))
            .await,
        "NOT_A_WRITER",
        "open",
    );

    let mut next = f.connect(None, Some("next"));
    f.call(&mut next, "configuration::ensure", ensure("open", None))
        .await
        .unwrap();
    assert_eq!(f.file("open")["value"], doc["value"]);
    assert_eq!(f.file("open")["writers"], doc["writers"]);
}

#[tokio::test]
async fn failed_migration_cannot_accept_a_rejected_edit() {
    let f = fixture().await;
    let mut billing = f.connect(None, Some("billing"));
    let mut next = f.connect(None, Some("next"));
    owned_entry(&f, &mut billing).await;
    files::reject_edit(&f).await;
    let target = f.dir.path().join("new.yaml");
    std::fs::create_dir(&target).unwrap();
    let read_error = std::fs::read(&target).unwrap_err();
    refused(
        f.call(
            &mut billing,
            "configuration::migrate",
            migrate("billing", "new"),
        )
        .await,
        "ADAPTER_ERROR",
        &read_error.to_string(),
    );
    assert_eq!(f.value("billing").await, json!({"n": 1}));
    assert_eq!(f.writers("billing").await, Some(vec!["billing".into()]));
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
async fn failed_migration_preserves_unscanned_source_edit_on_ensure() {
    let (f, mut caller) = open_entry().await;
    let mut doc = f.file("open");
    doc["value"] = json!({"n": 2});
    std::fs::write(
        f.dir.path().join("open.yaml"),
        serde_yaml::to_string(&doc).unwrap(),
    )
    .unwrap();
    std::fs::write(f.dir.path().join("open.yaml.bak"), "older backup").unwrap();

    refused(
        f.call(
            &mut caller,
            "configuration::migrate",
            migrate("open", "new"),
        )
        .await,
        "ADAPTER_ERROR",
        "existing backup differs",
    );
    assert_eq!(f.file("new")["value"], doc["value"]);
    assert_eq!(f.value("new").await, doc["value"]);
    assert_eq!(f.value("open").await, doc["value"]);

    f.call(&mut caller, "configuration::ensure", ensure("open", None))
        .await
        .unwrap();
    assert_eq!(f.file("open")["value"], doc["value"]);
}

#[tokio::test]
async fn legacy_source_wins_with_duplicate_ids_at_startup_without_writers() {
    // Exercise both filename orders without relying on directory traversal order.
    for (from, to) in [("first", "second"), ("second", "first")] {
        let dir = tempfile::tempdir().unwrap();
        for (file, n) in [(from, 1), (to, 2)] {
            std::fs::write(
                dir.path().join(format!("{file}.yaml")),
                format!("id: {to}\nname: demo\ndescription: test\nvalue: {n}\n"),
            )
            .unwrap();
        }
        let f = fixture_in(dir).await;
        f.worker.store.prime_from_adapter().await.unwrap();
        let mut caller = f.connect(None, None);
        let result = f
            .call(&mut caller, "configuration::migrate", migrate(from, to))
            .await
            .unwrap();
        assert_eq!(result["action"], "migrated");
        assert_eq!(f.value(to).await, json!(1));
        assert_eq!(f.file(to)["value"], json!(1));
        assert!(f.file(to).get("writers").is_none());
        assert!(!f.dir.path().join(format!("{from}.yaml")).exists());
        assert!(f.dir.path().join(format!("{from}.yaml.bak")).is_file());
    }
}

#[tokio::test]
async fn legacy_source_with_destination_id_cannot_change_writers() {
    let (f, mut caller) = open_entry().await;
    let mut legacy = f.file("open");
    legacy["writers"] = json!(["next"]);
    std::fs::write(
        f.dir.path().join("old.yaml"),
        serde_yaml::to_string(&legacy).unwrap(),
    )
    .unwrap();
    refused(
        f.call(
            &mut caller,
            "configuration::migrate",
            migrate("old", "open"),
        )
        .await,
        "ADAPTER_ERROR",
        "old",
    );
    assert_eq!(f.file("old"), legacy);
    assert!(f.file("open").get("writers").is_none());
    assert_eq!(f.writers("open").await, None);
}
