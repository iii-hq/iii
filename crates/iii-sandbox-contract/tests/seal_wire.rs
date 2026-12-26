// Copyright Motia LLC and/or licensed to Motia LLC under one or more
// contributor license agreements. Licensed under the Elastic License 2.0.

use iii_sandbox_contract::{
    AdapterInfo, FEATURE_WORKER_SEAL, OPERATIONS, WORKER_SEAL_EVENTS, WORKER_START,
    WORKER_START_SEALED, WorkerSealEventsRequest, WorkerSealEventsResponse, WorkerStartRequest,
    WorkerStartSealedRequest, WorkerStartSealedResponse,
};
use schemars::{JsonSchema, r#gen::SchemaSettings};
use serde::{Serialize, de::DeserializeOwned};
use serde_json::{Value, from_value, json, to_value};

fn fixture() -> Value {
    serde_json::from_str(include_str!("fixtures/worker_seal.json")).unwrap()
}

fn round_trip<T: DeserializeOwned + Serialize>(wire: &Value) -> T {
    let decoded: T = from_value(wire.clone()).unwrap();
    assert_eq!(to_value(&decoded).unwrap(), *wire);
    decoded
}

fn remove(object: &mut Value, field: &str) {
    object.as_object_mut().unwrap().remove(field).unwrap();
}

fn valid_start(wire: &Value) -> bool {
    from_value::<WorkerStartSealedRequest>(wire.clone()).is_ok_and(|start| start.validate().is_ok())
}

fn valid_page(request: &Value, page: &Value) -> bool {
    let request: WorkerSealEventsRequest = from_value(request.clone()).unwrap();
    from_value::<WorkerSealEventsResponse>(page.clone())
        .is_ok_and(|p| p.validate_for(&request).is_ok())
}

#[test]
fn samples_agree_on_which_start_reported_the_denial() {
    let f = fixture();
    let start = round_trip::<WorkerStartSealedRequest>(&f["start"]);
    start.validate().unwrap();
    let ready = round_trip::<WorkerStartSealedResponse>(&f["ready"]);
    ready.validate_for(&start).unwrap();
    let mut later_start = f["start"].clone();
    later_start["seal"]["seal_id"] = json!("00000000000040008000000000000002");
    assert!(ready.validate_for(&round_trip(&later_start)).is_err());
    let request = round_trip::<WorkerSealEventsRequest>(&f["events_request"]);
    let page = round_trip::<WorkerSealEventsResponse>(&f["events_response"]);
    page.validate_for(&request).unwrap();
    let run = &f["ready"]["run"];
    assert_eq!(run["seal_id"], f["start"]["seal"]["seal_id"]);
    for key in ["events_request", "events_response"] {
        assert_eq!(&f[key]["run"], run);
    }
    assert_eq!(f["events_response"]["dropped"], 1);
}

fn schema<T: JsonSchema>() -> Value {
    let mut settings = SchemaSettings::draft07();
    settings.inline_subschemas = true;
    to_value(settings.into_generator().into_root_schema_for::<T>()).unwrap()
}

fn requires(schema: &Value, fields: &[&str]) {
    let required = schema["required"].as_array().unwrap();
    for field in fields {
        assert!(required.contains(&json!(field)), "missing required {field}");
    }
}

#[test]
fn schemas_describe_explicit_grants_and_evidence_not_a_backend_choice() {
    let start = schema::<WorkerStartSealedRequest>();
    requires(&start, &["seal"]);
    let seal = &start["properties"]["seal"];
    requires(seal, &["seal_id", "network", "mounts"]);
    for field in ["mounts", "boundary", "backend"] {
        assert!(
            start["properties"].get(field).is_none(),
            "unexpected {field}"
        );
    }
    let ready = schema::<WorkerStartSealedResponse>();
    requires(&ready, &["run", "boundary"]);
    requires(
        &ready["properties"]["run"],
        &["vm_id", "instance", "seal_id"],
    );
    let request = schema::<WorkerSealEventsRequest>();
    let page = schema::<WorkerSealEventsResponse>();
    requires(&page, &["run", "events", "next", "dropped"]);
    for object in [&start, &ready, &request, &page] {
        assert_eq!(object["additionalProperties"], false);
    }
}

#[test]
fn empty_grants_are_explicit_and_preserved() {
    let mut start = fixture()["start"].clone();
    for key in ["network", "mounts"] {
        start["seal"][key] = json!([]);
    }
    round_trip::<WorkerStartSealedRequest>(&start)
        .validate()
        .unwrap();
    for key in ["network", "mounts"] {
        let mut bad = start.clone();
        remove(&mut bad["seal"], key);
        assert!(!valid_start(&bad), "omitted {key}");
        bad["seal"][key] = Value::Null;
        assert!(!valid_start(&bad), "null {key}");
    }
    remove(&mut start, "seal");
    assert!(!valid_start(&start));
}

#[test]
fn cannot_request_a_backend_or_smuggle_an_extra_grant() {
    let start = &fixture()["start"];
    for (parent, key, value) in [
        ("", "boundary", json!("jail")),
        ("", "backend", json!("vm")),
        ("", "mounts", start["seal"]["mounts"].clone()),
        ("/seal", "mode", json!("observe")),
    ] {
        let mut bad = start.clone();
        bad.pointer_mut(parent).unwrap()[key] = value;
        assert!(!valid_start(&bad), "accepted {parent}/{key}");
    }
    for id in ["", "0000000000004000800000000000000A", "not-a-seal-id"] {
        let mut bad = start.clone();
        bad["seal"]["seal_id"] = json!(id);
        assert!(!valid_start(&bad));
    }
}

#[test]
fn network_grants_name_one_host_and_one_positive_port() {
    let mut start = fixture()["start"].clone();
    for host in ["api.example.test", "192.0.2.1", "2001:db8::1"] {
        start["seal"]["network"][0] = json!({"host": host, "port": 443});
        assert!(valid_start(&start), "rejected {host}");
    }
    for host in [
        "",
        "*.example.test",
        "user@api.test",
        "https://api.test/path",
        "api.test:443",
        "-bad.test",
        "a..test",
        "10.0.0.0/8",
    ] {
        start["seal"]["network"][0]["host"] = json!(host);
        assert!(!valid_start(&start), "accepted {host}");
    }
    for endpoint in [
        json!({"port": 443}),
        json!({"host":"api.test"}),
        json!({"host":"api.test","port":0}),
        json!({"host":"api.test","port":65536}),
    ] {
        start["seal"]["network"][0] = endpoint;
        assert!(!valid_start(&start));
    }
}

#[test]
fn mounts_require_explicit_identity_kind_and_permissions() {
    let start = &fixture()["start"];
    for key in ["kind", "read_only", "guest_path", "host_path"] {
        let mut bad = start.clone();
        remove(&mut bad["seal"]["mounts"][1], key);
        assert!(!valid_start(&bad), "omitted {key}");
    }
    for (key, value) in [
        ("kind", "any"),
        ("host_path", "relative"),
        ("host_path", r"C:\root\..\private"),
        ("guest_path", "/etc/config"),
        ("guest_path", "/data/orders/nested"),
    ] {
        let mut bad = start.clone();
        bad["seal"]["mounts"][1][key] = json!(value);
        assert!(!valid_start(&bad), "accepted {key}={value}");
    }
}

#[test]
fn ready_requires_a_concrete_run_and_actual_boundary() {
    let ready = &fixture()["ready"];
    for (parent, key) in [
        ("", "boundary"),
        ("", "run"),
        ("/run", "vm_id"),
        ("/run", "instance"),
        ("/run", "seal_id"),
    ] {
        let mut bad = ready.clone();
        remove(bad.pointer_mut(parent).unwrap(), key);
        assert!(from_value::<WorkerStartSealedResponse>(bad.clone()).is_err());
        bad.pointer_mut(parent).unwrap()[key] = Value::Null;
        assert!(from_value::<WorkerStartSealedResponse>(bad).is_err());
    }
    let mut reply = ready.clone();
    reply["boundary"] = json!("jail");
    round_trip::<WorkerStartSealedResponse>(&reply);
    reply["boundary"] = json!("host");
    assert!(from_value::<WorkerStartSealedResponse>(reply).is_err());
}

#[test]
fn a_page_is_evidence_only_for_the_exact_run_requested() {
    let f = fixture();
    for (key, value) in [
        ("vm_id", json!("another-worker")),
        ("instance", json!(4)),
        ("seal_id", json!("00000000000040008000000000000002")),
    ] {
        let mut page = f["events_response"].clone();
        page["run"][key] = value;
        assert!(!valid_page(&f["events_request"], &page), "ignored {key}");
    }
}

#[test]
fn cursor_advances_only_over_returned_events_or_reported_loss() {
    let f = fixture();
    let mut request = f["events_request"].clone();
    let mut page = f["events_response"].clone();
    page["dropped"] = json!(0);
    assert!(
        !valid_page(&request, &page),
        "sequence 1 was lost but not reported"
    );
    request["after"] = json!(1);
    assert!(valid_page(&request, &page));
    page["next"] = json!(3);
    assert!(
        !valid_page(&request, &page),
        "cursor skipped an unseen event"
    );
    page["next"] = json!(2);
    request["after"] = json!(2);
    assert!(!valid_page(&request, &page), "page replayed the cursor");
    page["events"] = json!([]);
    assert!(valid_page(&request, &page), "empty page at current cursor");
    remove(&mut page, "events");
    assert!(!valid_page(&request, &page));
    page["events"] = Value::Null;
    assert!(!valid_page(&request, &page));
}

#[test]
fn capability_requires_compatible_version_and_explicit_advertisement() {
    let feature = &fixture()["feature"];
    assert_eq!(feature, FEATURE_WORKER_SEAL);
    for (major, minor, advertised, supported) in [
        (1, 7, true, false),
        (1, 8, false, false),
        (2, 8, true, false),
        (1, 8, true, true),
        (1, 9, true, true),
    ] {
        let mut wire = json!({"adapter":"example", "adapter_version":"0.1", "contract": {"major":major,"minor":minor}});
        if advertised {
            wire["features"] = json!([feature]);
        }
        let info: AdapterInfo = from_value(wire).unwrap();
        assert_eq!(
            info.supports_worker_seal(),
            supported,
            "{major}.{minor}, advertised={advertised}"
        );
    }
}

#[test]
fn sealed_calls_are_distinct_direct_adapter_routes() {
    for (route, expected) in [
        (WORKER_START_SEALED, "worker::start-sealed"),
        (WORKER_SEAL_EVENTS, "worker::seal-events"),
    ] {
        assert_eq!(route, expected);
        assert_ne!(route, WORKER_START);
        assert!(!OPERATIONS.iter().any(|op| op.suffix == route));
    }
}

#[test]
fn ordinary_start_keeps_its_unsealed_wire_shape() {
    let mut legacy = fixture()["start"].clone();
    remove(&mut legacy, "seal");
    round_trip::<WorkerStartRequest>(&legacy);
    legacy["mounts"] = json!([{"host_path":"/host/data", "guest_path":"/data", "read_only":true}]);
    round_trip::<WorkerStartRequest>(&legacy);
    let properties = &schema::<WorkerStartRequest>()["properties"];
    for field in ["seal", "backend", "boundary"] {
        assert!(properties.get(field).is_none());
    }
}

fn control_fixture() -> Value {
    serde_json::from_str(include_str!("fixtures/fx_seal_control.json")).unwrap()
}

#[test]
fn seal_control_fixture_round_trips_and_redacts_in_debug() {
    use iii_sandbox_contract::{
        ContentDigest, EngineBootstrap, FxBreachEvent, FxBreachTable, FxBreachesResponse,
        FxClearBreachRequest, FxClearBreachResponse, SealArmRequest, SealControlResponse,
        SealEventsRequest, SealReadyRequest, SealRevokeRequest, SealState, TokenHash,
    };

    let f = control_fixture();
    let secret = f["arm"]["control_token"].as_str().unwrap();
    let bootstrap = round_trip::<EngineBootstrap>(&f["bootstrap"]);
    bootstrap.fx.validate().unwrap();
    assert!(bootstrap.fx.control.matches(secret));
    assert!(!bootstrap.fx.control.matches(&secret.replace('5', "6")));
    let arm = round_trip::<SealArmRequest>(&f["arm"]);
    assert_eq!(
        arm.token_hash,
        TokenHash::of(f["run_token"].as_str().unwrap())
    );
    let ready = round_trip::<SealReadyRequest>(&f["ready"]);
    assert_eq!(ready.receipt.run.seal_id, arm.seal_id);
    assert_eq!(arm.config_name.as_deref(), Some("orders-orders"));
    for key in ["events_clean", "events_refused", "events_final"] {
        let events = round_trip::<SealEventsRequest>(&f[key]);
        events
            .page
            .validate_cursor(&ready.receipt.run, events.after)
            .unwrap();
    }
    let last = round_trip::<SealEventsRequest>(&f["events_final"]);
    assert!(last.last);
    assert!(!round_trip::<SealEventsRequest>(&f["events_clean"]).last);
    round_trip::<SealRevokeRequest>(&f["revoke"]);
    round_trip::<FxBreachEvent>(&f["breach_event"]);
    let lost = round_trip::<FxBreachEvent>(&f["lost_event"]);
    assert_eq!((lost.host, lost.port, lost.dropped), (None, None, Some(1)));
    let table = round_trip::<FxBreachTable>(&f["table"]);
    assert_eq!(table.version, 1);
    round_trip::<FxClearBreachRequest>(&f["clear_breach"]);
    assert!(round_trip::<FxBreachesResponse>(&f["breaches_response"]).not_persisted);
    let mut persisted = f["breaches_response"].clone();
    remove(&mut persisted, "not_persisted");
    assert!(!round_trip::<FxBreachesResponse>(&persisted).not_persisted);
    round_trip::<FxClearBreachResponse>(&f["clear_breach_response"]);
    assert_eq!(
        round_trip::<SealControlResponse>(&f["armed"]).state,
        SealState::Armed
    );
    assert_eq!(
        round_trip::<SealControlResponse>(&f["live"]).cursor,
        Some(0)
    );

    for debug in [
        format!("{bootstrap:?}"),
        format!("{arm:?}"),
        format!("{ready:?}"),
    ] {
        assert!(!debug.contains(secret), "secret in {debug}");
    }

    let mut wrong = f["arm"].clone();
    wrong["control_token"] = json!(secret.to_uppercase());
    assert!(from_value::<SealArmRequest>(wrong).is_err());
    let mut wrong = f["arm"].clone();
    wrong["package"] = json!("sha256:abc");
    assert!(from_value::<SealArmRequest>(wrong).is_err());
    let mut wrong = f["arm"].clone();
    wrong["sealed"] = json!(true);
    assert!(from_value::<SealArmRequest>(wrong).is_err());
    let mut public = f["bootstrap"].clone();
    public["fx"]["sealed_listener"] = json!("0.0.0.0:49200");
    let mut relative = f["bootstrap"].clone();
    relative["fx"]["breaches"] = json!("fx-breaches.v1.json");
    assert!(
        from_value::<EngineBootstrap>(relative)
            .unwrap()
            .fx
            .validate()
            .is_err()
    );
    assert!(
        from_value::<EngineBootstrap>(public)
            .unwrap()
            .fx
            .validate()
            .is_err()
    );
    assert!(ContentDigest::try_from(format!("sha256:{}", "A".repeat(64))).is_err());
}

/// The key is there only for an override: an engine without the field refuses the arm, as it
/// refuses any key that it does not know, and one that it can serve has none.
#[test]
fn an_arm_holds_the_override_only_when_there_is_one_and_never_shows_it() {
    use iii_sandbox_contract::{ConfigOverride, SealArmRequest};
    let mut arm = control_fixture()["arm"].clone();
    assert_eq!(round_trip::<SealArmRequest>(&arm).config_override, None);
    arm["config_override"] = json!({"password": "hidden", "socket": null});
    let read = round_trip::<SealArmRequest>(&arm);
    assert!(!format!("{read:?}").contains("hidden"), "{read:?}");
    let ConfigOverride(value) = read.config_override.unwrap();
    assert_eq!(value, arm["config_override"]);
}

/// R7 task 6: what a sealed guest keeps of the `III_*` names of its request env, and the address
/// at which it reaches the host's loopback. Both sides of the wire pin these literals.
#[test]
fn sealed_guest_env_and_gateway_constants_are_pinned() {
    use iii_sandbox_contract::{
        SEALED_ENGINE_GATEWAY, SEALED_GUEST_ENV, sealed_engine_destination, sealed_engine_url,
    };
    assert_eq!(
        SEALED_GUEST_ENV,
        [
            "III_COMPOSE_DIR",
            "III_CONFIG_NAME",
            "III_NAMESPACE",
            "III_TOKEN"
        ]
    );
    assert_eq!(SEALED_ENGINE_GATEWAY, "100.96.0.1");
    let port = std::num::NonZeroU16::new(49_200).unwrap();
    let grant = sealed_engine_destination(port);
    assert_eq!(
        to_value(&grant).unwrap(),
        json!({"host": "100.96.0.1", "port": 49200})
    );
    assert_eq!(sealed_engine_url(port), "ws://127.0.0.1:49200");
    for name in SEALED_GUEST_ENV {
        assert!(!["III_URL", "III_ENGINE_URL", "III_WORKER_NAME", "III_FX"].contains(&name));
    }
}
