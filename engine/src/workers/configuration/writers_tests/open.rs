// Copyright Motia LLC and/or licensed to Motia LLC under one or more
// contributor license agreements. Licensed under the Elastic License 2.0;
// you may not use this file except in compliance with the Elastic License 2.0.
// This software is patent protected. We welcome discussions - reach out at team@iii.dev
// See LICENSE and PATENTS files for details.

use super::*;

async fn check_queued_open_file(filename: &str, name: Option<&str>, function: &str, input: Value) {
    let f = fixture().await;
    let mut caller = f.connect(None, name);
    queue_open_file(&f, filename).await;

    let result = f.call(&mut caller, function, input).await.unwrap();
    let entry = result.get("entry").unwrap_or(&result);
    assert_eq!(entry["id"], "open");
    assert!(entry.get("writers").is_none(), "{entry}");
    assert_eq!(f.writers("open").await, None);
    assert!(f.file("open").get("writers").is_none());
}

#[tokio::test]
async fn register_ignores_writers_on_a_queued_open_file() {
    for list in [json!(["self"]), json!([""])] {
        let input = register("open", 3, Some(list));
        check_queued_open_file(
            "open.yaml",
            Some("billing"),
            "configuration::register",
            input,
        )
        .await;
    }
}

#[tokio::test]
async fn ensure_ignores_writers_on_a_queued_open_file() {
    for list in [json!(["self"]), json!([""])] {
        let input = ensure("open", Some(list));
        check_queued_open_file("open.yaml", Some("billing"), "configuration::ensure", input).await;
    }
}

#[tokio::test]
async fn register_ignores_writers_on_a_queued_legacy_file() {
    for list in [json!(["self"]), json!([""])] {
        let input = register("open", 3, Some(list));
        check_queued_open_file("old.yaml", None, "configuration::register", input).await;
    }
}

#[tokio::test]
async fn ensure_ignores_writers_on_a_queued_legacy_file() {
    for list in [json!(["self"]), json!([""])] {
        let input = ensure("open", Some(list));
        check_queued_open_file("old.yaml", None, "configuration::ensure", input).await;
    }
}

#[tokio::test]
async fn an_entry_without_writers_takes_every_caller() {
    let f = fixture().await;
    let mut billing = f.connect(None, Some("billing"));
    let mut unnamed = f.connect(None, None);
    f.call(
        &mut billing,
        "configuration::register",
        register("open", 1, None),
    )
    .await
    .unwrap();
    for (function, input) in [
        ("configuration::set", set("open", 2, true)),
        ("configuration::set", set("open", 3, false)),
        ("configuration::register", register("open", 4, None)),
        ("configuration::ensure", ensure("open", None)),
        ("configuration::migrate", migrate("open", "open-v2")),
    ] {
        f.call(&mut unnamed, function, input)
            .await
            .unwrap_or_else(|err| panic!("{function}: {}", err.message));
    }
    assert!(f.file("open-v2").get("writers").is_none());
    let view = f
        .call(
            &mut unnamed,
            "configuration::schema",
            json!({ "id": "open-v2" }),
        )
        .await
        .unwrap();
    assert!(view.get("writers").is_none(), "{view}");
}

#[tokio::test]
async fn open_register_refreshes_schema_without_revalidating_the_base() {
    let (f, mut caller) = open_entry().await;
    let mut refresh = register("open", 2, None);
    refresh.as_object_mut().unwrap().remove("initial_value");
    refresh["schema"] = json!({"type":"string"});
    let updated = f
        .call(&mut caller, "configuration::register", refresh)
        .await
        .unwrap();
    assert_eq!(updated["value"], json!({"n": 1}));
    assert_eq!(updated["schema"]["type"], "string");
    assert!(updated.get("writers").is_none());
}

#[tokio::test]
async fn open_ensure_preserves_a_non_null_value_and_ignores_an_invalid_seed() {
    let (f, mut caller) = open_entry().await;
    let mut input = ensure("open", None);
    input["initial_value"] = json!(false);
    let result = f
        .call(&mut caller, "configuration::ensure", input)
        .await
        .unwrap();
    assert_eq!(result["action"], "preserved");
    assert_eq!(result["entry"]["value"], json!({"n": 1}));
    assert_eq!(f.file("open")["description"], "ensured");
}

#[tokio::test]
async fn open_memory_set_before_registration_never_seeds_the_file() {
    let f = fixture().await;
    let mut caller = f.connect(None, None);
    f.call(&mut caller, "configuration::set", set("open", 9, false))
        .await
        .unwrap();
    assert!(!f.dir.path().join("open.yaml").exists());
    f.call(&mut caller, "configuration::ensure", ensure("open", None))
        .await
        .unwrap();
    assert_eq!(f.file("open")["value"], json!({"n":0}));
    assert_eq!(
        f.worker.store.get_active("open").await.unwrap().value,
        json!({"n":9})
    );
}

#[tokio::test]
async fn creating_a_writer_list_preserves_the_active_override_and_checks_later_writes() {
    for (function, input) in [
        (
            "configuration::register",
            register("billing", 1, Some(json!(["self"]))),
        ),
        (
            "configuration::ensure",
            ensure("billing", Some(json!(["self"]))),
        ),
    ] {
        let f = fixture().await;
        let mut billing = f.connect(None, Some("billing"));
        let mut compose = f.connect(None, Some("compose"));
        f.call(&mut compose, "configuration::set", set("billing", 9, false))
            .await
            .expect("startup override");
        let seed = input["initial_value"].clone();
        f.call(&mut billing, function, input).await.unwrap();
        assert_eq!(f.file("billing")["value"], seed);
        assert_eq!(f.file("billing")["writers"], json!(["billing"]));
        refused(
            f.call(&mut compose, "configuration::set", set("billing", 8, false))
                .await,
            "NOT_A_WRITER",
            "billing",
        );
        let active = f.worker.store.get_active("billing").await.unwrap();
        assert_eq!(active.value, json!({"n": 9}));
        assert_eq!(active.writers, Some(vec!["billing".into()]));
    }
}

#[tokio::test]
async fn open_persistent_set_clears_an_override_only_on_success() {
    let (f, mut caller) = open_entry().await;
    f.call(&mut caller, "configuration::set", set("open", 9, false))
        .await
        .unwrap();
    let error = f
        .call(
            &mut caller,
            "configuration::set",
            json!({"id":"open","value":false}),
        )
        .await
        .unwrap_err();
    assert_eq!(error.code, "SCHEMA_INVALID");
    let saved = f
        .call(&mut caller, "configuration::set", set("open", 2, true))
        .await
        .unwrap();
    assert_eq!(saved["old_value"], json!({"n":9}));
    assert_eq!(f.file("open")["value"], json!({"n":2}));
    assert!(!f.worker.store.is_injected("open").await);
}

#[tokio::test]
async fn open_migration_moves_the_override_and_persists_only_the_base() {
    let (f, mut caller) = open_entry().await;
    f.call(&mut caller, "configuration::set", set("open", 9, false))
        .await
        .unwrap();
    let moved = f
        .call(
            &mut caller,
            "configuration::migrate",
            migrate("open", "new"),
        )
        .await
        .unwrap();
    assert_eq!(moved["entry"]["value"], json!({"n":1}));
    assert_eq!(f.file("new")["value"], json!({"n":1}));
    assert_eq!(
        f.worker.store.get_active("new").await.unwrap().value,
        json!({"n":9})
    );
    assert!(f.worker.store.get_active("open").await.is_none());
}

#[tokio::test]
async fn open_file_edit_replaces_the_base_and_clears_an_override() {
    let (f, mut caller) = open_entry().await;
    f.call(&mut caller, "configuration::set", set("open", 9, false))
        .await
        .unwrap();
    let (tx, mut rx) = mpsc::unbounded_channel();
    f.worker.store.adapter().watch(tx).await.unwrap();
    let mut file = f.file("open");
    file["value"] = json!({"n":2});
    std::fs::write(
        f.dir.path().join("open.yaml"),
        serde_yaml::to_string(&file).unwrap(),
    )
    .unwrap();
    let change = tokio::time::timeout(Duration::from_secs(5), rx.recv())
        .await
        .unwrap()
        .unwrap();
    f.worker.handle_external_change(change).await;
    assert_eq!(f.value("open").await, json!({"n":2}));
    assert!(!f.worker.store.is_injected("open").await);
    assert_eq!(f.writers("open").await, None);
}

#[tokio::test]
async fn startup_loads_the_raw_base_and_any_writer_list_before_applied_reads() {
    let dir = tempfile::tempdir().unwrap();
    for id in ["open", "closed"] {
        let mut file =
            json!({"id":id,"name":id,"description":"test","schema":schema(),"value":false});
        if id == "closed" {
            file["writers"] = json!(["billing"]);
        }
        std::fs::write(
            dir.path().join(format!("{id}.yaml")),
            serde_yaml::to_string(&file).unwrap(),
        )
        .unwrap();
    }
    let f = fixture_in(dir).await;
    f.worker.initialize().await.unwrap();
    let mut caller = f.connect(None, None);
    for id in ["open", "closed"] {
        let raw = f
            .call(
                &mut caller,
                "configuration::get",
                json!({"id":id,"raw":true}),
            )
            .await
            .unwrap();
        assert_eq!(raw, json!({"id":id,"value":false}));
        let error = f
            .call(&mut caller, "configuration::get", json!({"id":id}))
            .await
            .unwrap_err();
        assert_eq!(error.code, "SCHEMA_INVALID");
    }
    refused(
        f.call(&mut caller, "configuration::set", set("closed", 2, true))
            .await,
        "NOT_A_WRITER",
        "closed",
    );
    let result = f
        .call(&mut caller, "configuration::ensure", ensure("open", None))
        .await
        .unwrap();
    assert_eq!(result["action"], "preserved");
    assert_eq!(result["entry"]["value"], false);
    f.worker.destroy().await.unwrap();
}
