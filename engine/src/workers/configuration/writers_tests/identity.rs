// Copyright Motia LLC and/or licensed to Motia LLC under one or more
// contributor license agreements. Licensed under the Elastic License 2.0;
// you may not use this file except in compliance with the Elastic License 2.0.
// This software is patent protected. We welcome discussions - reach out at team@iii.dev
// See LICENSE and PATENTS files for details.

use super::super::writers::WriteCaller;
use super::*;
use crate::{observer::InvocationCtx, protocol::Activation};

#[tokio::test]
async fn the_same_name_in_another_namespace_is_another_worker() {
    let f = fixture().await;
    let mut billing = f.connect(None, Some("billing"));
    let mut laptop = f.connect(Some("laptop"), Some("billing"));
    owned_entry(&f, &mut billing).await;
    refused(
        f.call(&mut laptop, "configuration::set", set("billing", 2, true))
            .await,
        "NOT_A_WRITER",
        "billing",
    );
    f.call(
        &mut billing,
        "configuration::register",
        register("billing", 1, Some(json!(["billing", "laptop/billing"]))),
    )
    .await
    .expect("a writer changes the list");
    f.call(&mut laptop, "configuration::set", set("billing", 2, true))
        .await
        .expect("named as namespace/name");
}

#[tokio::test]
async fn a_connection_with_no_name_is_never_a_writer() {
    let f = fixture().await;
    let mut billing = f.connect(None, Some("billing"));
    let mut unnamed = f.connect(None, None);
    owned_entry(&f, &mut billing).await;
    refused(
        f.call(&mut unnamed, "configuration::set", set("billing", 2, false))
            .await,
        "NOT_A_WRITER",
        "billing",
    );
    let err = f
        .call(
            &mut unnamed,
            "configuration::register",
            register("fresh", 1, Some(json!(["self"]))),
        )
        .await
        .expect_err("self needs a name");
    assert_eq!(err.code, "INVALID_WRITERS");
    assert!(f.worker.store.get("fresh").await.is_none());
}

#[tokio::test]
async fn a_call_through_an_observer_is_no_workers_write() {
    let f = fixture().await;
    let mut billing = f.connect(None, Some("billing"));
    owned_entry(&f, &mut billing).await;
    let entry = f.worker.store.get("billing").await.unwrap();
    let workers = &f.engine.worker_registry;
    let direct = InvocationCtx::from_connection(billing.worker.id, workers.clone(), None, None);
    let observed = InvocationCtx::observer_call(
        billing.worker.id,
        workers.clone(),
        None,
        1,
        Activation {
            observer_id: "observer".into(),
            activation_id: Some("activation".into()),
        },
    );
    for (ctx, allowed) in [(direct, true), (observed, false)] {
        let caller =
            InvocationCtx::scope(Arc::new(ctx), async { WriteCaller::current(&f.engine) }).await;
        assert_eq!(caller.check(&entry).is_ok(), allowed, "{caller:?}");
        assert_eq!(caller.writer_name().is_some(), allowed, "{caller:?}");
    }
}

#[tokio::test]
async fn a_worker_that_is_still_registering_is_told_to_retry() {
    let f = fixture().await;
    let mut billing = f.connect(None, Some("billing"));
    let mut early = f.connect(None, None);
    f.engine.begin_namespace_resolution(&early.worker);
    f.engine.cancel_namespace_grace_timer(&early.worker.id);
    owned_entry(&f, &mut billing).await;
    for (function, input) in [
        ("configuration::set", set("billing", 2, true)),
        ("configuration::set", set("billing", 2, false)),
        ("configuration::register", register("billing", 2, None)),
        ("configuration::ensure", ensure("billing", None)),
        ("configuration::migrate", migrate("billing", "moved")),
        (
            "configuration::register",
            register("fresh", 1, Some(json!(["self"]))),
        ),
    ] {
        refused(
            f.call(&mut early, function, input).await,
            "REGISTRATION_PENDING",
            "retry",
        );
    }
    assert!(f.worker.store.get("fresh").await.is_none());
    f.call(
        &mut early,
        "configuration::register",
        register("open", 1, None),
    )
    .await
    .expect("an entry without a list needs no name");

    // As when the grace period ends without a registration.
    f.engine
        .resolve_connection_namespace(&early.worker, "default")
        .await;
    refused(
        f.call(&mut early, "configuration::set", set("billing", 2, true))
            .await,
        "NOT_A_WRITER",
        "billing",
    );
}

#[tokio::test]
async fn self_is_stored_as_the_callers_name() {
    let f = fixture().await;
    let mut billing = f.connect(None, Some("billing"));
    let mut sync = f.connect(Some("laptop"), Some("sync"));
    f.call(
        &mut billing,
        "configuration::register",
        register("billing", 1, Some(json!(["self", "ops"]))),
    )
    .await
    .expect("register");
    f.call(
        &mut sync,
        "configuration::ensure",
        ensure("sync", Some(json!(["self"]))),
    )
    .await
    .expect("ensure");
    assert_eq!(
        f.writers("billing").await,
        Some(vec!["billing".into(), "ops".into()])
    );
    assert_eq!(f.file("billing")["writers"], json!(["billing", "ops"]));
    assert_eq!(f.writers("sync").await, Some(vec!["laptop/sync".into()]));
    let listed = f
        .call(&mut billing, "configuration::list", json!({}))
        .await
        .expect("list");
    assert_eq!(
        listed["configurations"][0]["writers"],
        json!(["billing", "ops"])
    );
}

#[tokio::test]
async fn an_unleased_name_cannot_write_even_when_listed() {
    let f = fixture().await;
    let name = "iii-cli:call";
    let mut cli = f.connect(None, Some(name));
    f.engine
        .call(
            "configuration::register",
            register("billing", 1, Some(json!([name]))),
        )
        .await
        .unwrap();
    refused(
        f.call(&mut cli, "configuration::set", set("billing", 2, true))
            .await,
        "NOT_A_WRITER",
        "billing",
    );
}

#[tokio::test]
async fn an_unleased_name_cannot_resolve_self() {
    let f = fixture().await;
    let mut cli = f.connect(None, Some("iii-cli:call"));
    let error = f
        .call(
            &mut cli,
            "configuration::ensure",
            ensure("fresh", Some(json!(["self"]))),
        )
        .await
        .unwrap_err();
    assert_eq!(error.code, "INVALID_WRITERS");
    assert!(f.worker.store.get("fresh").await.is_none());
}

#[tokio::test]
async fn a_qualified_writer_only_matches_the_named_namespace() {
    let f = fixture().await;
    let mut literal = f.connect(None, Some("laptop/billing"));
    let mut qualified = f.connect(Some("laptop"), Some("billing"));
    owned_entry(&f, &mut qualified).await;
    assert_eq!(f.file("billing")["writers"], json!(["laptop/billing"]));
    refused(
        f.call(&mut literal, "configuration::set", set("billing", 2, true))
            .await,
        "NOT_A_WRITER",
        "billing",
    );
    f.call(
        &mut qualified,
        "configuration::set",
        set("billing", 3, true),
    )
    .await
    .unwrap();
}

#[tokio::test]
async fn self_qualifies_literal_names_in_default() {
    let f = fixture().await;
    let mut qualified = f.connect(Some("laptop"), Some("billing"));
    for (id, name) in [("slash", "laptop/billing"), ("literal", "self")] {
        let mut literal = f.connect(None, Some(name));
        f.call(
            &mut literal,
            "configuration::register",
            register(id, 1, Some(json!(["self"]))),
        )
        .await
        .unwrap();
        assert_eq!(f.file(id)["writers"], json!([format!("default/{name}")]));
        f.call(&mut literal, "configuration::set", set(id, 2, true))
            .await
            .unwrap();
        refused(
            f.call(&mut qualified, "configuration::set", set(id, 3, true))
                .await,
            "NOT_A_WRITER",
            id,
        );
    }
}

#[tokio::test]
async fn compose_restart_needs_the_daemon_on_the_writer_list() {
    let f = fixture().await;
    let id = "default-billing";
    let mut billing = f.connect(None, Some("billing"));
    let mut daemon = f.connect(Some("laptop"), Some("compose"));
    f.call(
        &mut billing,
        "configuration::register",
        register(id, 1, Some(json!(["self"]))),
    )
    .await
    .unwrap();

    // Compose checks legacy names on restart, then injects the current
    // non-null value even when the project supplies no override.
    for (function, input) in [
        ("configuration::migrate", migrate("billing", id)),
        ("configuration::set", set(id, 1, false)),
    ] {
        refused(
            f.call(&mut daemon, function, input).await,
            "NOT_A_WRITER",
            id,
        );
    }
    assert!(!f.worker.store.is_injected(id).await);

    f.call(
        &mut billing,
        "configuration::ensure",
        ensure(id, Some(json!(["self", "laptop/compose"]))),
    )
    .await
    .unwrap();
    let result = f
        .call(
            &mut daemon,
            "configuration::migrate",
            migrate("billing", id),
        )
        .await
        .expect("destination listed the daemon");
    assert_eq!(result["action"], "preserved");
    let current = f
        .call(
            &mut daemon,
            "configuration::get",
            json!({"id": id, "raw": true}),
        )
        .await
        .unwrap();
    assert_eq!(current["value"], json!({"n": 1}));
    let before = f.file(id);
    f.call(
        &mut daemon,
        "configuration::set",
        json!({"id": id, "value": current["value"], "flush": false}),
    )
    .await
    .expect("inject the current value");
    assert!(f.worker.store.is_injected(id).await);
    assert_eq!(f.file(id), before);
}
