// Copyright Motia LLC and/or licensed to Motia LLC under one or more
// contributor license agreements. Licensed under the Elastic License 2.0;
// you may not use this file except in compliance with the Elastic License 2.0.
// This software is patent protected. We welcome discussions - reach out at team@iii.dev
// See LICENSE and PATENTS files for details.

use super::*;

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
