// Copyright Motia LLC and/or licensed to Motia LLC under one or more
// contributor license agreements. Licensed under the Elastic License 2.0;
// you may not use this file except in compliance with the Elastic License 2.0.
// This software is patent protected. We welcome discussions - reach out at team@iii.dev
// See LICENSE and PATENTS files for details.

//! `configuration::set` with `expected`: two savers that read the same value
//! do not undo each other.
use std::sync::{
    Arc,
    atomic::{AtomicBool, AtomicUsize, Ordering},
};

use async_trait::async_trait;
use serde_json::{Value, json};
use tokio::sync::Mutex;

use super::{
    adapters::{
        ConfigurationAdapter, EnsureSupport, ExpectedError, RegisterKind, RegisterOutcome,
        SavedUnread, SetOutcome, fs::FsAdapter,
    },
    store::{ConfigurationStore, StoreError},
    structs::{ConfigurationEntry, ConfigurationSetInput},
};

async fn store_with(value: Value) -> (tempfile::TempDir, Arc<ConfigurationStore>) {
    let dir = tempfile::tempdir().unwrap();
    let adapter = FsAdapter::new(Some(json!({ "directory": dir.path() })))
        .await
        .unwrap();
    let store = Arc::new(ConfigurationStore::new(Arc::new(adapter)));
    register(&store, Some(value)).await;
    (dir, store)
}

async fn register(store: &ConfigurationStore, value: Option<Value>) {
    store
        .register(
            "test".into(),
            "Test".into(),
            "a test".into(),
            json!({}),
            value,
            None,
        )
        .await
        .unwrap();
}

async fn active(store: &ConfigurationStore) -> Value {
    store.get_active("test").await.unwrap().value
}

fn refused<T>(result: Result<T, StoreError>) -> bool {
    matches!(result, Err(StoreError::ValueChanged { id, .. }) if id == "test")
}

#[tokio::test]
async fn the_second_of_two_savers_is_refused_and_changes_nothing() {
    let read = json!({ "a": 1, "b": 1 });
    let (dir, store) = store_with(read.clone()).await;
    let first = json!({ "a": 2, "b": 1 });
    store
        .set_expecting("test", first.clone(), Some(read.clone()))
        .await
        .unwrap();
    let file = std::fs::read(dir.path().join("test.yaml")).unwrap();

    let second = json!({ "a": 1, "b": 2 });
    assert!(refused(
        store.set_expecting("test", second, Some(read)).await
    ));
    assert_eq!(active(&store).await, first);
    assert_eq!(std::fs::read(dir.path().join("test.yaml")).unwrap(), file);

    // On top of what is stored by now it goes through.
    let both = json!({ "a": 2, "b": 2 });
    let saved = store
        .set_expecting("test", both.clone(), Some(first.clone()))
        .await
        .unwrap();
    assert_eq!(saved.old_value, Some(first));
    assert_eq!(active(&store).await, both);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn of_many_savers_at_once_one_wins() {
    let read = json!({ "a": 0 });
    let (_dir, store) = store_with(read.clone()).await;
    let savers: Vec<_> = (1..=16)
        .map(|n| {
            let (store, read) = (store.clone(), read.clone());
            tokio::spawn(async move {
                store
                    .set_expecting("test", json!({ "a": n }), Some(read))
                    .await
                    .map(|saved| saved.entry.value)
            })
        })
        .collect();
    let mut won = Vec::new();
    for saver in savers {
        match saver.await.unwrap() {
            Ok(value) => won.push(value),
            Err(error) => assert!(refused::<()>(Err(error))),
        }
    }
    assert_eq!(won.len(), 1, "{won:?}");
    assert_eq!(active(&store).await, won[0]);
}

#[tokio::test]
async fn without_expected_the_value_is_replaced_as_before() {
    let (_dir, store) = store_with(json!({ "a": 1 })).await;
    store.set("test", json!({ "a": 2 })).await.unwrap();
    store.set("test", json!({ "a": 3 })).await.unwrap();
    assert_eq!(active(&store).await, json!({ "a": 3 }));
}

#[tokio::test]
async fn null_expects_that_there_is_no_value_yet() {
    let (_dir, store) = store_with(json!(null)).await;
    let null = || Some(Value::Null);
    store
        .set_expecting("test", json!({ "a": 1 }), null())
        .await
        .unwrap();
    assert!(refused(
        store.set_expecting("test", json!({ "a": 2 }), null()).await
    ));
    // Memory-only delivery may come before the entry exists.
    store
        .set_memory_expecting("early", json!({ "a": 1 }), null())
        .await
        .unwrap();
}

#[tokio::test]
async fn a_value_read_by_javascript_equals_the_stored_one() {
    let stored = json!({ "rate": 1.0, "list": [2.0, { "x": 3 }], "port": "${PORT:1}" });
    let (_dir, store) = store_with(stored).await;
    // `1.0` is `1` there, and keys may come in another order. The template is
    // compared as it is written.
    let read = json!({ "port": "${PORT:1}", "list": [2, { "x": 3 }], "rate": 1 });
    store
        .set_expecting("test", json!({ "rate": 0.5 }), Some(read))
        .await
        .unwrap();
    for other in [
        json!({ "rate": "0.5" }),
        json!({ "rate": 0.5, "more": null }),
        json!({}),
    ] {
        assert!(refused(
            store.set_expecting("test", json!({}), Some(other)).await
        ));
    }
}

#[tokio::test]
async fn numbers_no_javascript_caller_can_send_back_exactly_still_match() {
    let stored = json!({ "big": 9_007_199_254_740_993_i64, "float": 0.9452706955539223 });
    let (_dir, store) = store_with(stored).await;
    let next = f64::from_bits(0.9452706955539223_f64.to_bits() + 1);
    let read = json!({ "big": 9_007_199_254_740_992_i64, "float": next });
    store
        .set_expecting("test", json!({ "big": 41, "float": 0.7 }), Some(read))
        .await
        .unwrap();
    // The two smallest floats there are lie next to each other as well.
    let small = json!({ "big": 41, "float": f64::from_bits(1) });
    let read = json!({ "big": 41, "float": 0.7 });
    store
        .set_expecting("test", small, Some(read))
        .await
        .unwrap();
    let read = json!({ "big": 41, "float": f64::from_bits(2) });
    store
        .set_expecting("test", json!({ "big": 41, "float": 0.7 }), Some(read))
        .await
        .unwrap();
    for other in [
        json!({ "big": 42, "float": 0.7 }),
        json!({ "big": 41, "float": 0.7000001 }),
    ] {
        assert!(refused(
            store.set_expecting("test", json!({}), Some(other)).await
        ));
    }
}

#[tokio::test]
async fn a_memory_only_value_is_the_one_compared() {
    let (_dir, store) = store_with(json!({ "a": 1 })).await;
    store
        .set_memory_expecting("test", json!({ "a": 2 }), Some(json!({ "a": 1 })))
        .await
        .unwrap();
    // `configuration::get` answers 2 now, so 1 is an old reading for both.
    let old = || Some(json!({ "a": 1 }));
    assert!(refused(
        store
            .set_memory_expecting("test", json!({ "a": 3 }), old())
            .await
    ));
    assert!(refused(
        store.set_expecting("test", json!({ "a": 3 }), old()).await
    ));
    store
        .set_expecting("test", json!({ "a": 3 }), Some(json!({ "a": 2 })))
        .await
        .unwrap();
    assert_eq!(active(&store).await, json!({ "a": 3 }));
}

#[test]
fn a_null_expected_is_not_a_missing_one() {
    let read = |input: Value| serde_json::from_value::<ConfigurationSetInput>(input).unwrap();
    let plain = read(json!({ "id": "test", "value": 1 }));
    assert_eq!(plain.expected, None);
    assert!(
        serde_json::to_value(&plain)
            .unwrap()
            .get("expected")
            .is_none()
    );
    let null = read(json!({ "id": "test", "value": 1, "expected": null }));
    assert_eq!(null.expected, Some(Value::Null));
    // The bridge sends it on.
    assert_eq!(
        serde_json::to_value(&null).unwrap().get("expected"),
        Some(&Value::Null)
    );
}

/// A store elsewhere, as the bridge's: `here` never hears of its changes.
struct Elsewhere {
    value: Mutex<Value>,
    compares: bool,
    plain_sets: AtomicUsize,
    /// Reads fail, also the one after a write.
    unread: AtomicBool,
}

impl Elsewhere {
    fn entry(value: Value) -> ConfigurationEntry {
        ConfigurationEntry {
            id: "test".into(),
            name: "Test".into(),
            description: String::new(),
            schema: json!({}),
            value,
            metadata: None,
        }
    }
}

#[async_trait]
impl ConfigurationAdapter for Elsewhere {
    async fn register(&self, entry: ConfigurationEntry) -> anyhow::Result<RegisterOutcome> {
        Ok(RegisterOutcome {
            kind: RegisterKind::Replaced,
            entry,
        })
    }

    fn ensure_support(&self) -> EnsureSupport {
        EnsureSupport::Delegated
    }

    async fn set(&self, _id: &str, value: Value) -> anyhow::Result<SetOutcome> {
        self.plain_sets.fetch_add(1, Ordering::SeqCst);
        let old = std::mem::replace(&mut *self.value.lock().await, value.clone());
        Ok(SetOutcome {
            entry: Self::entry(value),
            old_value: Some(old),
        })
    }

    async fn set_expected(
        &self,
        _id: &str,
        value: Value,
        expected: Value,
    ) -> anyhow::Result<SetOutcome> {
        if !self.compares {
            return Err(ExpectedError::Unsupported.into());
        }
        let mut stored = self.value.lock().await;
        if *stored != expected {
            return Err(ExpectedError::ValueChanged.into());
        }
        let old = std::mem::replace(&mut *stored, value.clone());
        if self.unread.load(Ordering::SeqCst) {
            return Err(SavedUnread {
                new_value: value,
                old_value: Some(old),
            }
            .into());
        }
        Ok(SetOutcome {
            entry: Self::entry(value),
            old_value: Some(old),
        })
    }

    async fn get(&self, _id: &str) -> anyhow::Result<Option<ConfigurationEntry>> {
        if self.unread.load(Ordering::SeqCst) {
            return Ok(None);
        }
        Ok(Some(Self::entry(self.value.lock().await.clone())))
    }

    async fn delete(&self, _id: &str) -> anyhow::Result<Option<ConfigurationEntry>> {
        Ok(None)
    }

    async fn list(&self) -> anyhow::Result<Vec<ConfigurationEntry>> {
        Ok(vec![Self::entry(self.value.lock().await.clone())])
    }

    async fn destroy(&self) -> anyhow::Result<()> {
        Ok(())
    }
}

async fn elsewhere(compares: bool) -> (Arc<Elsewhere>, ConfigurationStore) {
    let adapter = Arc::new(Elsewhere {
        value: Mutex::new(json!({ "a": 1 })),
        compares,
        plain_sets: AtomicUsize::new(0),
        unread: AtomicBool::new(false),
    });
    let store = ConfigurationStore::new(adapter.clone());
    store.prime_from_adapter().await.unwrap();
    (adapter, store)
}

#[tokio::test]
async fn a_delegated_store_compares_where_the_value_lives() {
    let (adapter, store) = elsewhere(true).await;
    // Changed there; the mirror here still says 1.
    *adapter.value.lock().await = json!({ "a": 5 });
    assert!(refused(
        store
            .set_expecting("test", json!({ "a": 2 }), Some(json!({ "a": 1 })))
            .await
    ));
    // Reading again, as the refusal says, answers what is stored there.
    assert_eq!(active(&store).await, json!({ "a": 5 }));
    store
        .set_expecting("test", json!({ "a": 6 }), Some(json!({ "a": 5 })))
        .await
        .unwrap();
    assert_eq!(*adapter.value.lock().await, json!({ "a": 6 }));
    assert_eq!(adapter.plain_sets.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn a_delegated_store_that_cannot_compare_saves_nothing() {
    let (adapter, store) = elsewhere(false).await;
    let result = store
        .set_expecting("test", json!({ "a": 2 }), Some(json!({ "a": 1 })))
        .await;
    assert!(matches!(result, Err(StoreError::ExpectedUnsupported)));
    assert_eq!(*adapter.value.lock().await, json!({ "a": 1 }));
    assert_eq!(adapter.plain_sets.load(Ordering::SeqCst), 0);
    // Without `expected` it is saved as before.
    store.set("test", json!({ "a": 2 })).await.unwrap();
    assert_eq!(adapter.plain_sets.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn a_change_only_a_refusal_brought_here_is_passed_on() {
    let (adapter, store) = elsewhere(true).await;
    *adapter.value.lock().await = json!({ "a": 5 });
    let save = || store.set_expecting("test", json!({ "a": 2 }), Some(json!({ "a": 1 })));
    match save().await {
        Err(StoreError::ValueChanged {
            adopted: Some(entry),
            ..
        }) => assert_eq!(entry.value, json!({ "a": 5 })),
        other => panic!("{other:?}"),
    }
    // Known by now: nothing to pass on a second time.
    assert!(matches!(
        save().await,
        Err(StoreError::ValueChanged { adopted: None, .. })
    ));
}

#[tokio::test]
async fn a_memory_only_value_does_not_hide_a_change_at_the_delegated_store() {
    let (adapter, store) = elsewhere(true).await;
    store.set_memory("test", json!({ "a": 2 })).await.unwrap();
    *adapter.value.lock().await = json!({ "a": 5 });
    let save = || store.set_expecting("test", json!({ "a": 3 }), Some(json!({ "a": 2 })));
    // The caller read the active value, 2, and nobody here knew of the 5.
    assert!(refused(save().await));
    assert_eq!(*adapter.value.lock().await, json!({ "a": 5 }));
    // Reading again shows it, as if the change had arrived by itself, and the
    // same save is still refused.
    assert_eq!(active(&store).await, json!({ "a": 5 }));
    assert!(refused(save().await));
    store
        .set_expecting("test", json!({ "a": 3 }), Some(json!({ "a": 5 })))
        .await
        .unwrap();
    assert_eq!(*adapter.value.lock().await, json!({ "a": 3 }));
    assert_eq!(adapter.plain_sets.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn a_memory_only_value_is_not_saved_where_nobody_can_compare() {
    let (adapter, store) = elsewhere(false).await;
    store.set_memory("test", json!({ "a": 2 })).await.unwrap();
    let result = store
        .set_expecting("test", json!({ "a": 3 }), Some(json!({ "a": 2 })))
        .await;
    assert!(matches!(result, Err(StoreError::ExpectedUnsupported)));
    assert_eq!(*adapter.value.lock().await, json!({ "a": 1 }));
    assert_eq!(active(&store).await, json!({ "a": 2 }));
}

#[tokio::test]
async fn a_save_that_could_not_be_read_back_is_a_save() {
    let (adapter, store) = elsewhere(true).await;
    adapter.unread.store(true, Ordering::SeqCst);
    let saved = store
        .set_expecting("test", json!({ "a": 2 }), Some(json!({ "a": 1 })))
        .await
        .unwrap();
    assert_eq!(saved.entry.name, "Test");
    assert_eq!(active(&store).await, json!({ "a": 2 }));
    // The next one builds on it.
    store
        .set_expecting("test", json!({ "a": 3 }), Some(json!({ "a": 2 })))
        .await
        .unwrap();
}

#[tokio::test]
async fn a_refusal_that_could_not_be_read_does_not_send_the_caller_to_the_old_value() {
    let (adapter, store) = elsewhere(true).await;
    *adapter.value.lock().await = json!({ "a": 5 });
    adapter.unread.store(true, Ordering::SeqCst);
    let save = || store.set_expecting("test", json!({ "a": 2 }), Some(json!({ "a": 1 })));
    assert!(matches!(save().await, Err(StoreError::Adapter(_))));
    adapter.unread.store(false, Ordering::SeqCst);
    assert!(refused(save().await));
    assert_eq!(active(&store).await, json!({ "a": 5 }));
}
