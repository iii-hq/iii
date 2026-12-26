use iii_sandbox_contract::{
    AdapterInfo, AdapterInfoRequest, BOUNDARY_JAIL, BOUNDARY_VM, BaseImageRef, CONTRACT_MAJOR,
    CONTRACT_MINOR, CatalogListRequest, ChannelDirection, ContractVersion, CreateRequest,
    CreateResponse, DOCS_BASE, EnvShape, ExecRequest, ExecResponse, FEATURE_BINARY, FEATURE_BUILD,
    FEATURE_LOGS_FROM_END, FEATURE_MOUNTS, FEATURE_NETWORK_POLICY, FEATURE_PRUNE,
    FEATURE_SCOPED_AUTH, FX_SEAL_MEMORY_LIMIT, FlowAction, FlowPeer, GrepRequest, ListRequest,
    ListResponse, LogRecord, LogStream, MkdirRequest, NetworkEvent, NetworkEventsRequest,
    NetworkEventsResponse, NetworkMode, NetworkPolicy, NetworkSetRequest, NetworkSetResponse,
    OPERATIONS, ReadResponse, RouterInfo, RunResponse, SandboxErrorCode, SandboxSummary,
    SealLimits, SedRequest, State, StopRequest, StreamChannelRef, WorkerBuildRef,
    WorkerBuildRequest, WorkerBuildResponse, WorkerDestroyRequest, WorkerDestroyResponse,
    WorkerEndReason, WorkerLogsRequest, WorkerLogsResponse, WorkerMount, WorkerPrepareRequest,
    WorkerPrepareResponse, WorkerSource, WorkerStartRequest, WorkerStartResponse, WorkerStatus,
    WorkerStatusRequest, WorkerStopRequest, WriteContent, WriteRequest, code_of, error_payload,
    validate_mounts,
};
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use serde_json::{Value, from_value, json, to_value};
use std::collections::{BTreeMap, BTreeSet};

use SandboxErrorCode::*;

const FIXTURE: &str = include_str!("fixtures/sandbox_error_codes.json");

#[derive(Deserialize)]
struct Fixture {
    docs_base: String,
    codes: Vec<Row>,
}

#[derive(Deserialize)]
struct Row {
    code: String,
    #[serde(rename = "type")]
    error_type: String,
    retryable: bool,
}

fn fixture() -> Fixture {
    serde_json::from_str(FIXTURE).expect("fixture parses")
}

/// Compile-time exhaustiveness guard: adding a `SandboxErrorCode` variant breaks this
/// match, forcing `ALL` and the fixture to be extended in lockstep.
fn enforce_exhaustive(c: SandboxErrorCode) -> SandboxErrorCode {
    match c {
        S001 | S002 | S003 | S004 | S100 | S101 | S102 | S200 | S210 | S211 | S212 | S213
        | S214 | S215 | S216 | S217 | S218 | S219 | S300 | S301 | S302 | S303 | S304 | S305
        | S400 | S501 | S502 | S503 | S504 | S505 | S506 | S507 | S508 | S509 => c,
    }
}

const ALL: [SandboxErrorCode; 34] = [
    S001, S002, S003, S004, S100, S101, S102, S200, S210, S211, S212, S213, S214, S215, S216, S217,
    S218, S219, S300, S301, S302, S303, S304, S305, S400, S501, S502, S503, S504, S505, S506, S507,
    S508, S509,
];

#[test]
fn fixture_rows_match_error_payload() {
    let f = fixture();
    assert_eq!(f.docs_base, DOCS_BASE);
    assert_eq!(f.codes.len(), ALL.len());
    for row in &f.codes {
        let code: SandboxErrorCode =
            serde_json::from_value(Value::String(row.code.clone())).expect("row code is a variant");
        let p = error_payload(code, "x", None, None);
        assert_eq!(p["type"], row.error_type, "{}", row.code);
        assert_eq!(p["retryable"], row.retryable, "{}", row.code);
        assert_eq!(
            p["docs_url"],
            format!("{DOCS_BASE}{}", row.code),
            "{}",
            row.code
        );
    }
}

#[test]
fn every_code_has_a_fixture_row() {
    let rows: BTreeSet<String> = fixture().codes.into_iter().map(|r| r.code).collect();
    for c in ALL {
        let c = enforce_exhaustive(c);
        assert!(
            rows.contains(c.as_str()),
            "no fixture row for {}",
            c.as_str()
        );
    }
}

/// The build codes keep the categories section 6.5 of the explicit VM mode spec gives them.
#[test]
fn build_codes_have_their_categories() {
    for (code, error_type) in [
        (S507, "execution"),
        (S508, "validation"),
        (S509, "validation"),
    ] {
        let p = error_payload(code, "x", None, None);
        assert_eq!(p["type"], error_type, "{}", code.as_str());
        assert_eq!(p["retryable"], false, "{}", code.as_str());
        assert_eq!(code_of(&p.to_string()), Some(code));
    }
}

/// S305 is the adapter's answer to a `boundary` it does not offer on its host. Since contract 1.7.
#[test]
fn the_boundary_code_is_a_platform_error() {
    let p = error_payload(S305, "no jail on this host; it offers: vm", None, None);
    assert_eq!(p["type"], "platform");
    assert_eq!(p["retryable"], false);
    assert_eq!(code_of(&p.to_string()), Some(S305));
}

#[test]
fn payload_keeps_todays_shape() {
    assert_eq!(
        error_payload(
            S211,
            "parent directory not found: /w",
            Some(json!({"parents": true})),
            Some("merge")
        ),
        json!({"type": "filesystem", "code": "S211", "message": "parent directory not found: /w",
               "docs_url": format!("{DOCS_BASE}S211"), "retryable": false,
               "fix": {"parents": true}, "fix_note": "merge"})
    );
    let p = error_payload(S301, "m", None, None);
    assert_eq!(
        (&p["type"], &p["retryable"], &p["fix"], &p["fix_note"]),
        (
            &json!("transient"),
            &json!(true),
            &Value::Null,
            &Value::Null
        )
    );
}

#[test]
fn code_of_reads_wire_messages() {
    assert_eq!(
        code_of(&error_payload(S504, "x", None, None).to_string()),
        Some(S504)
    );
    // The adapter's errors reach callers through the SDK in this exact form.
    let real = r#"handler error: {"code":"S504","docs_url":"https://iii.dev/docs/creating-workers/sandboxes#S504","fix":null,"fix_note":"the adapter restarted; start the VM again","message":"no VM 4e0be037530c82614343dd49cbd58e61 on this adapter","retryable":false,"type":"validation"}"#;
    assert_eq!(code_of(real), Some(S504));
    for m in [
        "not json",
        "handler error: boom",
        r#"{"code":"S999"}"#,
        r#"{"message":"x"}"#,
    ] {
        assert_eq!(code_of(m), None);
    }
}

#[test]
fn every_code_has_a_docs_anchor() {
    let path = concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../../docs/next/creating-workers/sandboxes.mdx"
    );
    let page = std::fs::read_to_string(path).expect("sandboxes.mdx readable");
    for c in ALL {
        let anchor = format!("<a id=\"{}\"></a>", c.as_str());
        assert!(page.contains(&anchor), "sandboxes.mdx lacks {anchor}");
    }
}

fn stream_ref() -> StreamChannelRef {
    StreamChannelRef {
        channel_id: "c".into(),
        access_key: "k".into(),
        direction: ChannelDirection::Read,
    }
}

#[test]
fn exec_accepts_todays_three_shapes() {
    let exec = |v: Value| from_value::<ExecRequest>(v).expect("exec request parses");

    let line = exec(json!({"sandbox_id": "s", "cmd": "node -v"}));
    assert_eq!(line.cmd, "node -v");
    assert!(line.args.is_empty());

    let classic = exec(json!({"sandbox_id": "s", "cmd": "node", "args": ["-v"]}));
    assert_eq!(classic.cmd, "node");
    assert_eq!(classic.args, ["-v"]);

    let argv = exec(json!({"sandbox_id": "s", "argv": ["node", "-v"], "stdin": "aGk="}));
    assert_eq!(argv.argv, ["node", "-v"]);
    assert_eq!(argv.cmd, "");
    assert_eq!(argv.stdin.as_deref(), Some("aGk="));
}

#[test]
fn env_accepts_list_and_map() {
    let env = |v: Value| from_value::<EnvShape>(v).expect("env parses").into_kv_vec();
    assert_eq!(env(json!(["A=1"])), Ok(vec!["A=1".to_string()]));
    assert_eq!(
        env(json!({"B": "2", "A": "1"})),
        Ok(vec!["A=1".to_string(), "B=2".to_string()])
    );
}

#[test]
fn env_map_rejects_bad_names_with_todays_text() {
    assert_eq!(
        EnvShape::Map(BTreeMap::from([("9bad".into(), "x".into())]))
            .into_kv_vec()
            .unwrap_err(),
        "env contains invalid variable name(s): [\"9bad\"]. Names must match `[A-Za-z_][A-Za-z0-9_]*`."
    );
}

#[test]
fn requests_ignore_unknown_fields() {
    from_value::<ListRequest>(json!({"show_all": true})).expect("ListRequest");
    from_value::<CatalogListRequest>(json!({"x": 1})).expect("CatalogListRequest");
    from_value::<StopRequest>(json!({"sandbox_id": "s", "extra": 1})).expect("StopRequest");
}

/// A field a later minor adds to a `worker::*` request is ignored, as a 1.2 adapter ignores
/// `build`.
#[test]
fn worker_requests_ignore_unknown_fields() {
    let with_extra = |name: &str| {
        let mut example = wire_examples().remove(name).unwrap();
        example
            .as_object_mut()
            .unwrap()
            .insert("added_in_a_later_minor".into(), json!({"x": 1}));
        example
    };
    from_value::<WorkerStartRequest>(with_extra("WorkerStartRequest")).expect("WorkerStartRequest");
    from_value::<WorkerBuildRequest>(with_extra("WorkerBuildRequest")).expect("WorkerBuildRequest");
}

#[test]
fn request_defaults_match_daemon() {
    let grep: GrepRequest =
        from_value(json!({"sandbox_id": "s", "path": "/", "pattern": "p"})).unwrap();
    assert_eq!(
        (grep.recursive, grep.max_matches, grep.max_line_bytes),
        (true, 10_000, 4096)
    );

    let sed: SedRequest =
        from_value(json!({"sandbox_id": "s", "pattern": "a", "replacement": "b"})).unwrap();
    assert!(sed.recursive && sed.regex && sed.files.is_empty());

    let mkdir: MkdirRequest = from_value(json!({"sandbox_id": "s", "path": "/d"})).unwrap();
    assert_eq!(mkdir.mode, "0755");

    let write: WriteRequest = from_value(json!({"sandbox_id": "s", "path": "/f"})).unwrap();
    assert_eq!(write.mode, "0644");
    assert!(write.content.is_none());

    let stop: StopRequest = from_value(json!({"sandbox_id": "s"})).unwrap();
    assert!(!stop.wait);
}

#[test]
fn write_content_is_untagged() {
    assert!(matches!(from_value(json!("hi")), Ok(WriteContent::Utf8(s)) if s == "hi"));
    assert!(matches!(
        from_value(json!({"channel_id": "c", "access_key": "k", "direction": "read"})),
        Ok(WriteContent::Stream(_))
    ));
}

#[test]
fn exec_response_keeps_null_exit_code() {
    let v = to_value(ExecResponse {
        stdout: String::new(),
        stderr: String::new(),
        exit_code: None,
        timed_out: true,
        duration_ms: 1,
        success: false,
        stdout_truncated: false,
        stderr_truncated: false,
    })
    .unwrap();
    assert_eq!(v.get("exit_code"), Some(&Value::Null));
}

#[test]
fn exec_reply_truncation_flags_default_false() {
    // A contract 1.0 adapter's reply has no truncation flags.
    let old = json!({"stdout": "", "stderr": "", "exit_code": 0, "timed_out": false, "duration_ms": 1, "success": true});
    let exec: ExecResponse = from_value(old.clone()).unwrap();
    assert!(!exec.stdout_truncated && !exec.stderr_truncated);
    let run: RunResponse = from_value(old).unwrap();
    assert!(!run.stdout_truncated && !run.stderr_truncated);

    let v = to_value(ExecResponse {
        stdout_truncated: true,
        ..exec
    })
    .unwrap();
    assert_eq!(v["stdout_truncated"], json!(true));
    assert_eq!(v["stderr_truncated"], json!(false));
}

#[test]
fn optional_reply_fields_stay_omitted() {
    let read = to_value(ReadResponse {
        content: stream_ref(),
        body: None,
        size: 0,
        mode: "0644".into(),
        mtime: 0,
    })
    .unwrap();
    assert!(read.get("body").is_none());

    let run = to_value(RunResponse {
        stdout: String::new(),
        stderr: String::new(),
        exit_code: Some(0),
        timed_out: false,
        duration_ms: 1,
        success: true,
        stdout_truncated: false,
        stderr_truncated: false,
        sandbox_id: None,
    })
    .unwrap();
    assert!(run.get("sandbox_id").is_none());
}

/// Serialise `t`, parse it back as `T`, and require the second serialisation to match the first.
fn assert_parses_back<T: Serialize + DeserializeOwned>(t: &T) -> Value {
    let first = to_value(t).unwrap();
    let again: T = from_value(first.clone()).expect("serialised request parses back");
    assert_eq!(to_value(&again).unwrap(), first);
    first
}

#[test]
fn serialized_requests_parse_back() {
    let exec = assert_parses_back(&ExecRequest {
        sandbox_id: "s".into(),
        cmd: String::new(),
        args: vec![],
        argv: vec!["node".into(), "-v".into()],
        stdin: None,
        env: EnvShape::Map(BTreeMap::from([("A".into(), "1".into())])),
        timeout_ms: None,
        workdir: None,
    });
    assert_eq!(exec["env"], json!({"A": "1"}));

    assert_parses_back(&WriteRequest {
        sandbox_id: "s".into(),
        path: "/f".into(),
        mode: "0644".into(),
        parents: false,
        content: Some(WriteContent::Stream(stream_ref())),
        content_b64: None,
    });

    assert_parses_back(&SedRequest {
        sandbox_id: "s".into(),
        files: vec![],
        path: Some("/w".into()),
        recursive: true,
        include_glob: vec![],
        exclude_glob: vec![],
        pattern: "a".into(),
        replacement: "b".into(),
        regex: true,
        first_only: false,
        ignore_case: false,
    });
}

// ---------------------------------------------------------------------------
// adapter info and worker-VM family
// ---------------------------------------------------------------------------

#[test]
fn router_info_unbound_json() {
    let unbound = RouterInfo {
        adapter: None,
        namespace: None,
        contract: ContractVersion::CURRENT,
        info: None,
    };
    assert_eq!(
        to_value(unbound).unwrap(),
        json!({"adapter": null, "namespace": null, "contract": {"major": 1, "minor": 8}, "info": null})
    );
}

fn wire_examples() -> BTreeMap<String, Value> {
    serde_json::from_str(include_str!("fixtures/wire_examples.json")).expect("fixture parses")
}

#[test]
fn contract_1_8_announces_its_features() {
    assert_eq!((CONTRACT_MAJOR, CONTRACT_MINOR), (1, 8));
    assert_eq!(FEATURE_BUILD, "worker.build");
    assert_eq!(FEATURE_BINARY, "worker.binary");
    assert_eq!(FEATURE_PRUNE, "worker.prune");
    assert_eq!(FEATURE_NETWORK_POLICY, "network.policy");
    assert_eq!(FEATURE_MOUNTS, "worker.mounts");

    let examples = wire_examples();
    let version: ContractVersion = from_value(examples["ContractVersion"].clone()).unwrap();
    assert_eq!(
        (version.major, version.minor),
        (CONTRACT_MAJOR, CONTRACT_MINOR)
    );
    let info: AdapterInfo = from_value(examples["AdapterInfo"].clone()).unwrap();
    assert_eq!(
        (info.contract.major, info.contract.minor),
        (CONTRACT_MAJOR, CONTRACT_MINOR)
    );
    assert!(info.supports(FEATURE_BUILD));
    assert!(info.supports(FEATURE_BINARY));
    assert!(info.supports(FEATURE_PRUNE));
    assert!(info.supports(FEATURE_NETWORK_POLICY));
    assert!(info.supports(FEATURE_MOUNTS));
    assert!(info.supports_worker_seal());
    let old: AdapterInfo = from_value(examples["AdapterInfo@1.7"].clone()).unwrap();
    assert!(!old.supports_worker_seal());
    assert_eq!(
        info.boundaries.as_deref(),
        Some(&["vm".into(), "jail".into()][..])
    );
}

/// A sealing adapter states which grants one sealed run takes. One that states none takes one
/// read-only folder alone, or up to 64 exact files.
#[test]
fn seal_limits_are_advertised_or_the_first_release_ones() {
    let examples = wire_examples();
    let info: AdapterInfo = from_value(examples["AdapterInfo"].clone()).unwrap();
    let limits = info.seal_limits.expect("advertised");
    assert_eq!(
        (
            limits.files,
            limits.folders,
            limits.mixed,
            limits.writable_folders
        ),
        (None, None, true, true)
    );
    let alone: SealLimits = from_value(examples["SealLimits"].clone()).unwrap();
    assert_eq!(alone, limits);
    assert_eq!(&to_value(alone).unwrap(), &examples["SealLimits"]);
    // Absent counts: no fixed cap; an absent writable_folders: read-only folders only.
    let capped: SealLimits =
        from_value(json!({"files": 1024, "folders": 32, "mixed": true})).unwrap();
    assert_eq!(
        (capped.files, capped.folders, capped.writable_folders),
        (Some(1024), Some(32), false)
    );
    let open: SealLimits = from_value(json!({"mixed": false})).unwrap();
    assert_eq!((open.files, open.folders), (None, None));
    assert_eq!(info.seal_mount_limits(), limits);
    assert_eq!(&to_value(&info).unwrap(), &examples["AdapterInfo"]);

    let old: AdapterInfo = from_value(examples["AdapterInfo@1.7"].clone()).unwrap();
    assert!(old.seal_limits.is_none());
    assert_eq!(old.seal_mount_limits(), SealLimits::FIRST_RELEASE);
    assert_eq!(
        SealLimits::FIRST_RELEASE,
        SealLimits {
            files: Some(64),
            folders: Some(1),
            mixed: false,
            writable_folders: false,
        }
    );
    assert!(to_value(&old).unwrap().get("seal_limits").is_none());
}

/// An absent `mixed` reads as `false`: folder and file grants not together. It never breaks the
/// read of the whole `adapter::info`, which an unsealed start also reads.
#[test]
fn seal_limits_without_mixed_read_as_not_mixed() {
    let limits: SealLimits = from_value(json!({"files": 64})).unwrap();
    assert!(!limits.mixed);
    let mut info = wire_examples()["AdapterInfo"].clone();
    info["seal_limits"] = json!({"writable_folders": true});
    let info: AdapterInfo = from_value(info).unwrap();
    let limits = info.seal_mount_limits();
    assert_eq!(
        (
            limits.files,
            limits.folders,
            limits.mixed,
            limits.writable_folders
        ),
        (None, None, false, true)
    );
}

/// An adapter that cannot seal on its host says why in `seal_unavailable`, as plain text. The
/// reasons are a diagnostic only: they never change whether the adapter seals.
#[test]
fn seal_unavailable_says_why_a_host_cannot_seal() {
    let examples = wire_examples();
    let unsealed: AdapterInfo = from_value(examples["RouterInfo"]["info"].clone()).unwrap();
    assert!(!unsealed.supports_worker_seal());
    assert_eq!(
        unsealed.seal_unavailable.as_deref(),
        Some(&["cgroup: no delegated cgroup v2 parent with cpu memory pids".to_string()][..])
    );
    assert_eq!(
        &to_value(&unsealed).unwrap(),
        &examples["RouterInfo"]["info"]
    );

    // Absent from a sealing adapter and from an older peer, and not sent back.
    for key in ["AdapterInfo", "AdapterInfo@1.7", "AdapterInfo@1.6"] {
        let info: AdapterInfo = from_value(examples[key].clone()).unwrap();
        assert!(info.seal_unavailable.is_none(), "{key}");
        assert!(
            to_value(&info).unwrap().get("seal_unavailable").is_none(),
            "{key}"
        );
    }

    let mut sealing = examples["AdapterInfo"].clone();
    sealing["seal_unavailable"] = json!(["jail: no root step"]);
    let sealing: AdapterInfo = from_value(sealing).unwrap();
    assert!(sealing.supports_worker_seal());
}

/// A sealing adapter whose sealed start runs in a jail, not in a VM, says why in
/// `seal_vm_unavailable`, as plain text. Absent from an older peer and not sent back; a
/// diagnostic only: it never changes whether the adapter seals.
#[test]
fn seal_vm_unavailable_says_why_a_sealed_start_is_not_a_vm() {
    let examples = wire_examples();
    let info: AdapterInfo = from_value(examples["AdapterInfo"].clone()).unwrap();
    assert!(info.supports_worker_seal());
    assert_eq!(
        info.seal_vm_unavailable.as_deref(),
        Some("no sealed VMM syscall profile for this Linux ABI")
    );
    assert_eq!(&to_value(&info).unwrap(), &examples["AdapterInfo"]);
    for key in ["AdapterInfo@1.7", "AdapterInfo@1.6"] {
        let old: AdapterInfo = from_value(examples[key].clone()).unwrap();
        assert!(old.seal_vm_unavailable.is_none(), "{key}");
        assert!(
            to_value(&old).unwrap().get("seal_vm_unavailable").is_none(),
            "{key}"
        );
    }
    let unsealed: AdapterInfo = from_value(examples["RouterInfo"]["info"].clone()).unwrap();
    assert!(unsealed.seal_vm_unavailable.is_none());
}

/// A 1.7 adapter lists the boundaries it can make on its host, its default first.
#[test]
fn an_adapter_lists_its_boundaries() {
    assert_eq!((BOUNDARY_VM, BOUNDARY_JAIL), ("vm", "jail"));
    let info = |boundaries: Value| -> AdapterInfo {
        from_value(json!({
            "adapter": "sandbox-libkrun",
            "adapter_version": "0.5.4",
            "contract": {"major": 1, "minor": 7},
            "boundaries": boundaries
        }))
        .unwrap()
    };

    let both = info(json!(["vm", "jail"]));
    assert!(both.offers(BOUNDARY_VM) && both.offers(BOUNDARY_JAIL));
    assert_eq!(both.default_boundary(), Some(BOUNDARY_VM));

    // A Linux host without KVM, after the root step of the jail.
    let jail = info(json!(["jail"]));
    assert!(!jail.offers(BOUNDARY_VM) && jail.offers(BOUNDARY_JAIL));
    assert_eq!(jail.default_boundary(), Some(BOUNDARY_JAIL));

    // Nothing usable here: an empty list is not the 1.6 "absent".
    let none = info(json!([]));
    assert!(!none.offers(BOUNDARY_VM) && !none.offers(BOUNDARY_JAIL));
    assert_eq!(none.default_boundary(), None);
    assert_eq!(to_value(&none).unwrap()["boundaries"], json!([]));

    assert!(!both.offers("container"));
}

/// A 1.6 adapter sends no `boundaries`: it makes VMs only, and its info serializes again unchanged.
#[test]
fn boundaries_read_as_a_vm_from_a_1_6_peer() {
    let examples = wire_examples();
    let info_1_6 = &examples["AdapterInfo@1.6"];
    let info: AdapterInfo = from_value(info_1_6.clone()).unwrap();
    assert!(info.boundaries.is_none());
    assert!(info.offers(BOUNDARY_VM));
    assert!(!info.offers(BOUNDARY_JAIL));
    assert_eq!(info.default_boundary(), Some(BOUNDARY_VM));
    assert_eq!(&to_value(&info).unwrap(), info_1_6);
}

/// `sandbox::create` takes an optional `boundary`; the reply and `sandbox::list` name it. A 1.6
/// peer sends none of them, and its shapes serialize again unchanged.
#[test]
fn create_and_list_name_the_boundary() {
    let request: CreateRequest = from_value(json!({"image": "node"})).unwrap();
    assert!(request.boundary.is_none());
    assert!(to_value(&request).unwrap().get("boundary").is_none());
    let request: CreateRequest =
        from_value(json!({"image": "node", "network": true, "boundary": "jail"})).unwrap();
    assert_eq!(request.boundary.as_deref(), Some(BOUNDARY_JAIL));
    assert_eq!(to_value(&request).unwrap()["boundary"], "jail");

    let old = json!({"sandbox_id": "sb-1", "image": "node"});
    let reply: CreateResponse = from_value(old.clone()).unwrap();
    assert!(reply.boundary.is_none());
    assert_eq!(to_value(&reply).unwrap(), old);
    let new = json!({"sandbox_id": "sb-1", "image": "node", "boundary": "jail"});
    let reply: CreateResponse = from_value(new.clone()).unwrap();
    assert_eq!(reply.boundary.as_deref(), Some(BOUNDARY_JAIL));
    assert_eq!(to_value(&reply).unwrap(), new);

    let row = |boundary: Option<&str>| {
        let mut row = json!({
            "sandbox_id": "sb-1", "name": null, "image": "node", "age_secs": 3,
            "exec_in_progress": false, "exec_in_flight": 0, "exec_slots_free": 4, "stopped": false
        });
        if let Some(boundary) = boundary {
            row["boundary"] = json!(boundary);
        }
        row
    };
    for (sent, read) in [(row(None), None), (row(Some("vm")), Some(BOUNDARY_VM))] {
        let list = json!({"sandboxes": [sent]});
        let parsed: ListResponse = from_value(list.clone()).unwrap();
        let summary: &SandboxSummary = &parsed.sandboxes[0];
        assert_eq!(summary.boundary.as_deref(), read);
        assert_eq!(to_value(&parsed).unwrap(), list);
    }
}

/// A 1.5 peer sends no `mounts`: a 1.5 request reads as no mounts and serializes again unchanged,
/// and a 1.5 adapter announces no `worker.mounts`, so a caller with mounts must not use it.
#[test]
fn mounts_read_as_absent_from_a_1_5_peer() {
    let info: AdapterInfo = from_value(json!({
        "adapter": "sandbox-libkrun",
        "adapter_version": "0.5.2",
        "contract": {"major": 1, "minor": 5},
        "features": [FEATURE_SCOPED_AUTH, FEATURE_BUILD, FEATURE_BINARY, FEATURE_PRUNE,
                     FEATURE_NETWORK_POLICY]
    }))
    .unwrap();
    assert!(!info.supports(FEATURE_MOUNTS));

    let examples = wire_examples();
    let build_1_5 = &examples["WorkerBuildRequest@1.5"];
    let build: WorkerBuildRequest = from_value(build_1_5.clone()).unwrap();
    assert!(build.mounts.is_empty());
    assert_eq!(&to_value(&build).unwrap(), build_1_5);

    let start_1_5 = &examples["WorkerStartRequest@1.5"];
    let start: WorkerStartRequest = from_value(start_1_5.clone()).unwrap();
    assert!(start.mounts.is_empty());
    assert_eq!(&to_value(&start).unwrap(), start_1_5);
}

/// The 1.6 examples carry the one mount Compose sends, and it meets the rules.
#[test]
fn the_requests_carry_the_worker_clients_mount() {
    let clients = WorkerMount {
        host_path: "/work/proj/worker-clients".into(),
        guest_path: "/worker-clients".into(),
        read_only: true,
    };
    let examples = wire_examples();
    let build: WorkerBuildRequest = from_value(examples["WorkerBuildRequest"].clone()).unwrap();
    let start: WorkerStartRequest = from_value(examples["WorkerStartRequest"].clone()).unwrap();
    assert_eq!(build.mounts, std::slice::from_ref(&clients));
    assert_eq!(start.mounts, [clients]);
    assert_eq!(validate_mounts(&build.mounts), Ok(()));
}

/// A mount names its three keys; `read_only` has no default to fall back on.
#[test]
fn a_mount_names_every_key() {
    let mount = json!({"host_path": "/p/w", "guest_path": "/w", "read_only": false});
    let parsed: WorkerMount = from_value(mount.clone()).unwrap();
    assert!(!parsed.read_only);
    assert_eq!(to_value(&parsed).unwrap(), mount);
    for key in ["host_path", "guest_path", "read_only"] {
        let mut without = mount.clone();
        without.as_object_mut().unwrap().remove(key);
        let error = from_value::<WorkerMount>(without).unwrap_err();
        assert!(
            error
                .to_string()
                .contains(&format!("missing field `{key}`")),
            "{error}"
        );
    }
    assert!(
        from_value::<WorkerMount>(
            json!({"host_path": "/p/w", "guest_path": "/w", "read_only": "yes"})
        )
        .is_err()
    );
}

/// A 1.4 adapter announces no network policy: a caller checks the feature before
/// `sandbox::network::set`, and the router answers S304 for an adapter without the functions.
#[test]
fn a_1_4_adapter_has_no_network_policy() {
    let info: AdapterInfo = from_value(json!({
        "adapter": "sandbox-libkrun",
        "adapter_version": "0.5.0",
        "contract": {"major": 1, "minor": 4},
        "features": [FEATURE_SCOPED_AUTH, FEATURE_BUILD, FEATURE_BINARY, FEATURE_PRUNE]
    }))
    .unwrap();
    assert!(!info.supports(FEATURE_NETWORK_POLICY));
}

/// The policy has one required key, `mode`; the lists are absent when empty, both ways.
#[test]
fn a_network_policy_needs_only_its_mode() {
    let policy: NetworkPolicy = from_value(json!({"mode": "observe"})).unwrap();
    assert_eq!(policy.mode, NetworkMode::Observe);
    assert!(policy.open_ports.is_empty() && policy.forwards.is_empty());
    assert_eq!(to_value(&policy).unwrap(), json!({"mode": "observe"}));

    assert_eq!(NetworkPolicy::default().mode, NetworkMode::Allow);
    for bad in [
        json!({}),
        json!({"mode": "deny"}),
        json!({"mode": "Observe"}),
    ] {
        assert!(from_value::<NetworkPolicy>(bad.clone()).is_err(), "{bad}");
    }
}

#[test]
fn network_set_round_trips() {
    let request = json!({
        "sandbox_id": "sb-1",
        "policy": {
            "mode": "observe",
            "open_ports": [49134],
            "forwards": [{"name": "feed.mock", "port": 8080, "to_port": 49340}]
        }
    });
    let parsed: NetworkSetRequest = from_value(request.clone()).unwrap();
    assert_eq!(parsed.policy.open_ports, [49134]);
    assert_eq!(parsed.policy.forwards[0].name, "feed.mock");
    assert_eq!(parsed.policy.forwards[0].to_port, 49340);
    assert_eq!(to_value(&parsed).unwrap(), request);

    let reply = json!({"sandbox_id": "sb-1", "policy": {"mode": "allow"}});
    let parsed: NetworkSetResponse = from_value(reply.clone()).unwrap();
    assert_eq!(to_value(&parsed).unwrap(), reply);
}

/// Each event names its `kind`; a flow without a looked-up name has no `name` key.
#[test]
fn network_events_round_trip() {
    let request: NetworkEventsRequest = from_value(json!({"sandbox_id": "sb-1"})).unwrap();
    assert_eq!(request.after, 0);

    let reply = json!({
        "events": [
            {"kind": "dns", "at_ms": 1, "name": "pg.orders.internal", "record_type": "A",
             "answers": ["198.18.0.7"], "mode": "observe"},
            {"kind": "tcp", "at_ms": 2, "address": "198.18.0.7", "port": 5432,
             "name": "pg.orders.internal", "to": "outside", "action": "refused", "mode": "observe"},
            {"kind": "tcp", "at_ms": 3, "address": "100.96.0.1", "port": 49134,
             "to": "host", "action": "allowed", "mode": "observe"},
            {"kind": "tcp", "at_ms": 4, "address": "198.18.0.8", "port": 8080,
             "name": "feed.mock", "to": "outside", "action": "forwarded", "mode": "observe"},
            {"kind": "udp", "at_ms": 5, "address": "1.1.1.1", "port": 53,
             "to": "outside", "action": "refused", "mode": "observe"}
        ],
        "next": 5
    });
    let parsed: NetworkEventsResponse = from_value(reply.clone()).unwrap();
    assert_eq!(parsed.next, 5);
    let NetworkEvent::Tcp(engine) = &parsed.events[2] else {
        panic!("a tcp event: {:?}", parsed.events[2]);
    };
    assert_eq!(
        (engine.to, engine.action, engine.name.as_deref()),
        (FlowPeer::Host, FlowAction::Allowed, None)
    );
    assert!(matches!(&parsed.events[4], NetworkEvent::Udp(flow) if flow.port == 53));
    assert_eq!(to_value(&parsed).unwrap(), reply);

    let empty: NetworkEventsResponse = from_value(json!({"events": [], "next": 5})).unwrap();
    assert!(empty.events.is_empty());
    assert_eq!(empty.dropped, 0);

    let lost = json!({"events": [], "next": 20000, "dropped": 3});
    let parsed: NetworkEventsResponse = from_value(lost.clone()).unwrap();
    assert_eq!(parsed.dropped, 3);
    assert_eq!(to_value(&parsed).unwrap(), lost);
}

/// A 1.3 peer sends none of the 1.4 fields: a 1.3 request reads as no `base_image` and no
/// `prune`, and serializes again unchanged. The fixture pins those shapes under `<Type>@1.3`.
#[test]
fn fields_added_in_1_4_read_as_absent_from_an_older_peer() {
    let info: AdapterInfo = from_value(json!({
        "adapter": "sandbox-libkrun",
        "adapter_version": "0.4.0",
        "contract": {"major": 1, "minor": 3},
        "features": [FEATURE_SCOPED_AUTH, FEATURE_LOGS_FROM_END, FEATURE_BUILD]
    }))
    .unwrap();
    assert!(!info.supports(FEATURE_BINARY));
    assert!(!info.supports(FEATURE_PRUNE));

    let examples = wire_examples();
    let build_1_3 = &examples["WorkerBuildRequest@1.3"];
    let build: WorkerBuildRequest = from_value(build_1_3.clone()).unwrap();
    assert!(build.base_image.is_none());
    assert_eq!(&to_value(&build).unwrap(), build_1_3);

    let destroy_1_3 = &examples["WorkerDestroyRequest@1.3"];
    let destroy: WorkerDestroyRequest = from_value(destroy_1_3.clone()).unwrap();
    assert!(!destroy.prune);
    assert_eq!(&to_value(&destroy).unwrap(), destroy_1_3);

    let destroyed_1_3 = &examples["WorkerDestroyResponse@1.3"];
    let destroyed: WorkerDestroyResponse = from_value(destroyed_1_3.clone()).unwrap();
    assert!(destroyed.kept.is_empty());
    assert_eq!(&to_value(&destroyed).unwrap(), destroyed_1_3);
}

/// A destroy that kept data says where; a VM that held only data answers `destroyed: false`.
#[test]
fn worker_destroy_response_lists_what_stayed() {
    let data_only = json!({
        "destroyed": false,
        "kept": ["/home/me/.iii/sandbox/workers/vm-1/upper.ext4"]
    });
    let reply: WorkerDestroyResponse = from_value(data_only.clone()).unwrap();
    assert!(!reply.destroyed);
    assert_eq!(
        reply.kept,
        ["/home/me/.iii/sandbox/workers/vm-1/upper.ext4"]
    );
    assert_eq!(to_value(&reply).unwrap(), data_only);

    let pruned = WorkerDestroyResponse {
        destroyed: true,
        kept: vec![],
    };
    assert_eq!(to_value(pruned).unwrap(), json!({"destroyed": true}));
}

/// `prune` is sent only when set, like `from_end`, so a destroy that keeps the data has the 1.3
/// shape.
#[test]
fn worker_destroy_request_sends_prune_only_when_set() {
    let destroy = |prune| WorkerDestroyRequest {
        auth: "tok".into(),
        state_key: "k".into(),
        prune,
    };
    assert_eq!(
        to_value(destroy(false)).unwrap(),
        json!({"auth": "tok", "state_key": "k"})
    );
    assert_eq!(
        to_value(destroy(true)).unwrap(),
        json!({"auth": "tok", "state_key": "k", "prune": true})
    );
}

/// A binary source names its executable; there is no default to fall back on.
#[test]
fn binary_source_requires_executable() {
    let error = from_value::<WorkerSource>(json!({
        "kind": "binary",
        "package": "my-binary",
        "host_path": "/b"
    }))
    .unwrap_err();
    assert!(
        error.to_string().contains("missing field `executable`"),
        "{error}"
    );
}

/// A 1.2 peer sends none of the 1.3 fields; each reads as "not there".
#[test]
fn fields_added_in_1_3_read_as_absent_from_an_older_peer() {
    let info: AdapterInfo = from_value(json!({
        "adapter": "sandbox-libkrun",
        "adapter_version": "0.3.0",
        "contract": {"major": 1, "minor": 2},
        "features": [FEATURE_SCOPED_AUTH, FEATURE_LOGS_FROM_END]
    }))
    .unwrap();
    assert!(!info.supports(FEATURE_BUILD));

    let start: WorkerStartRequest = from_value(json!({
        "auth": "tok",
        "state_key": "k",
        "worker_name": "w",
        "source": {"kind": "bundle", "package": "b", "host_path": "/c"},
        "env": {},
        "engine_url": "ws://127.0.0.1:49134"
    }))
    .unwrap();
    assert!(start.build.is_none());
    assert!(to_value(&start).unwrap().get("build").is_none());
}

/// `logs` is required: a build without a reader would have nothing bounding it.
#[test]
fn worker_build_request_requires_logs() {
    let mut example = wire_examples().remove("WorkerBuildRequest").unwrap();
    let request: WorkerBuildRequest = from_value(example.clone()).unwrap();
    assert!(matches!(request.logs.direction, ChannelDirection::Write));

    example.as_object_mut().unwrap().remove("logs");
    let error = from_value::<WorkerBuildRequest>(example).unwrap_err();
    assert!(
        error.to_string().contains("missing field `logs`"),
        "{error}"
    );
}

#[test]
fn base_image_digest_is_omitted_when_unknown() {
    let base = BaseImageRef {
        reference: "docker.io/iiidev/node:latest".into(),
        digest: None,
    };
    assert_eq!(
        to_value(base).unwrap(),
        json!({"reference": "docker.io/iiidev/node:latest"})
    );
}

/// A 1.1 peer sends none of the 1.2 fields; each reads as "not there".
#[test]
fn fields_added_in_1_2_read_as_absent_from_an_older_peer() {
    let info: AdapterInfo = from_value(json!({
        "adapter": "sandbox-libkrun",
        "adapter_version": "0.2.3",
        "contract": {"major": 1, "minor": 1}
    }))
    .unwrap();
    assert!(info.features.is_empty());
    assert!(!info.supports(FEATURE_SCOPED_AUTH));

    let prepare: WorkerPrepareRequest = from_value(json!({
        "auth": "tok",
        "source": {"kind": "bundle", "package": "b", "host_path": "/c"}
    }))
    .unwrap();
    assert!(prepare.state_key.is_none());

    let logs: WorkerLogsRequest = from_value(json!({
        "auth": "tok",
        "vm_id": "vm-1",
        "cursor": null,
        "follow": true,
        "channel": {"channel_id": "ch", "access_key": "k", "direction": "write"}
    }))
    .unwrap();
    assert!(!logs.from_end);

    let started: WorkerLogsResponse = from_value(json!({})).unwrap();
    assert!(started.cursor.is_none());
}

#[test]
fn an_adapter_announces_what_it_supports() {
    let info: AdapterInfo = from_value(json!({
        "adapter": "sandbox-libkrun",
        "adapter_version": "0.3.0",
        "contract": {"major": 1, "minor": 2},
        "features": [FEATURE_SCOPED_AUTH, FEATURE_LOGS_FROM_END]
    }))
    .unwrap();
    assert!(info.supports(FEATURE_SCOPED_AUTH));
    assert!(info.supports(FEATURE_LOGS_FROM_END));
    assert!(!info.supports("worker.lease"));
}

#[test]
fn adapter_info_json() {
    let v = json!({
        "adapter": "sandbox-libkrun",
        "adapter_version": "1.0.0",
        "contract": {"major": 1, "minor": 0}
    });
    let info: AdapterInfo = from_value(v.clone()).unwrap();
    assert_eq!(info.contract.major, 1);
    assert_eq!(to_value(&info).unwrap(), v);
    from_value::<AdapterInfoRequest>(json!({})).expect("empty request parses");
}

#[test]
fn worker_source_is_kind_tagged() {
    let bundle = WorkerSource::Bundle {
        package: "my-bundle".into(),
        host_path: "/c".into(),
    };
    assert_eq!(
        to_value(bundle).unwrap(),
        json!({"kind": "bundle", "package": "my-bundle", "host_path": "/c"})
    );
    let local = WorkerSource::Local {
        host_path: "/p".into(),
        run_override: None,
    };
    assert_eq!(
        to_value(local).unwrap(),
        json!({"kind": "local", "host_path": "/p", "run_override": null})
    );
    let binary = WorkerSource::Binary {
        package: "my-binary".into(),
        host_path: "/b".into(),
        executable: "bin/my-binary".into(),
    };
    assert_eq!(
        to_value(binary).unwrap(),
        json!({"kind": "binary", "package": "my-binary", "host_path": "/b", "executable": "bin/my-binary"})
    );
}

#[test]
fn worker_status_and_log_record_json() {
    let status = WorkerStatus {
        vm_id: "vm".into(),
        instance: 2,
        state: State::Exited,
        exit_code: None,
        signal: Some(9),
        started_at_ms: 10,
        ended_at_ms: Some(20),
        end_reason: None,
    };
    let v = to_value(&status).unwrap();
    assert_eq!(v["state"], "exited");
    assert_eq!(v["exit_code"], Value::Null);
    assert_eq!(v["signal"], 9);
    // No end reason: the key is left out, as an older adapter sends it.
    assert!(v.get("end_reason").is_none());
    let older: WorkerStatus = from_value(v).unwrap();
    assert_eq!(older.end_reason, None);

    let watched = WorkerStatus {
        end_reason: Some(WorkerEndReason {
            code: FX_SEAL_MEMORY_LIMIT.into(),
            message: "over its limit".into(),
        }),
        ..status
    };
    assert_eq!(
        to_value(watched).unwrap()["end_reason"],
        json!({"code": "FX_SEAL_MEMORY_LIMIT", "message": "over its limit"})
    );

    let record = LogRecord {
        stream: LogStream::Stderr,
        line: "x".into(),
        ts_ms: 1,
        cursor: 7,
    };
    assert_eq!(
        to_value(record).unwrap(),
        json!({"stream": "stderr", "line": "x", "ts_ms": 1, "cursor": 7})
    );
}

#[test]
fn worker_start_request_round_trips() {
    let v = json!({
        "auth": "tok",
        "state_key": "k",
        "worker_name": "my-bundle",
        "source": {"kind": "bundle", "package": "my-bundle", "host_path": "/c"},
        "env": {"A": "1"},
        "engine_url": "ws://127.0.0.1:49134"
    });
    let req: WorkerStartRequest = from_value(v.clone()).unwrap();
    assert_eq!(to_value(req).unwrap(), v);
}

fn round_trips<T: Serialize + DeserializeOwned>(name: &str, example: &Value) {
    let t: T = from_value(example.clone()).unwrap_or_else(|e| panic!("{name}: {e}"));
    assert_eq!(&to_value(t).unwrap(), example, "{name}");
}

/// The type a fixture key names: `<Type>`, or `<Type>@<version>` for the shape an older peer sends.
fn fixture_type(key: &str) -> &str {
    key.split_once('@').map_or(key, |(ty, _)| ty)
}

/// Maps a fixture key to its type by name; a key with no arm fails the test.
macro_rules! round_trip_by_name {
    ($name:expr, $example:expr, $($ty:ident),+ $(,)?) => {
        match fixture_type($name) {
            $(stringify!($ty) => round_trips::<$ty>($name, $example),)+
            other => panic!("no round-trip arm for fixture key {other}"),
        }
    };
}

#[test]
fn wire_examples_round_trip() {
    let examples = wire_examples();

    // Types declared in info.rs and worker.rs; the fixture needs an example for each.
    let declared: BTreeSet<String> = [
        include_str!("../src/info.rs"),
        include_str!("../src/worker.rs"),
    ]
    .into_iter()
    .flat_map(str::lines)
    .filter_map(|l| {
        l.strip_prefix("pub struct ")
            .or_else(|| l.strip_prefix("pub enum "))
    })
    .map(|rest| rest.chars().take_while(|c| c.is_alphanumeric()).collect())
    .collect();
    let named: BTreeSet<String> = examples
        .keys()
        .map(|k| fixture_type(k).to_string())
        .collect();
    assert_eq!(named, declared);
    // Each type has its current example under its own name: an `@<version>` key only adds the
    // shape an older peer sends, and cannot stand in for it.
    let current: BTreeSet<String> = examples
        .keys()
        .filter(|k| !k.contains('@'))
        .cloned()
        .collect();
    assert_eq!(current, declared, "every type needs an unversioned example");

    for (name, example) in &examples {
        round_trip_by_name!(
            name.as_str(),
            example,
            ContractVersion,
            AdapterInfoRequest,
            AdapterInfo,
            SealLimits,
            RouterInfo,
            WorkerPrepareRequest,
            WorkerPrepareResponse,
            WorkerBuildRequest,
            WorkerBuildResponse,
            BaseImageRef,
            WorkerStartRequest,
            WorkerMount,
            WorkerBuildRef,
            WorkerSource,
            WorkerStartResponse,
            WorkerStatusRequest,
            WorkerStatus,
            WorkerEndReason,
            State,
            WorkerLogsRequest,
            WorkerLogsResponse,
            LogRecord,
            LogStream,
            WorkerStopRequest,
            WorkerDestroyRequest,
            WorkerDestroyResponse,
        );
    }
}

// ---------------------------------------------------------------------------
// ephemeral operations
// ---------------------------------------------------------------------------

/// Drops what may differ between the contract's types and an adapter's copies without changing
/// how either side reads a payload: prose, the `[]`/`null` defaults schemars only emits for
/// `Serialize` field types, and a response's `default` (only the adapter writes responses). A
/// response keeps `required`: it lists the fields this crate cannot read a reply without, and the
/// adapter's `tests/wire_examples.rs` checks its serialized replies against it instead of against
/// its own schemas, which `skip_serializing_if` does not change.
fn wire_shape(v: &mut Value, response: bool) {
    match v {
        Value::Array(a) => a.iter_mut().for_each(|v| wire_shape(v, response)),
        Value::Object(m) => {
            m.remove("description");
            if response
                || m.get("default")
                    .is_some_and(|d| d.is_null() || d == &json!([]))
            {
                m.remove("default");
            }
            for (k, v) in m.iter_mut() {
                // These two maps are keyed by field and type names, not schema keywords.
                if k == "properties" || k == "definitions" {
                    v.as_object_mut()
                        .into_iter()
                        .flat_map(|m| m.values_mut())
                        .for_each(|v| wire_shape(v, response));
                } else {
                    wire_shape(v, response);
                }
            }
        }
        _ => {}
    }
}

/// Pins the wire shape of every `sandbox::*` request and response, as the router publishes it,
/// to `fixtures/operation_schemas.json`; the adapter compares its own copies to the same file.
#[test]
fn operation_schemas_match_fixture() {
    let path = concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/tests/fixtures/operation_schemas.json"
    );
    let shapes = Value::Object(
        OPERATIONS
            .iter()
            .map(|op| {
                let (mut req, mut res) = ((op.request_schema)(), (op.response_schema)());
                wire_shape(&mut req, false);
                wire_shape(&mut res, true);
                (
                    op.suffix.to_string(),
                    json!({"request": req, "response": res}),
                )
            })
            .collect(),
    );
    if std::env::var_os("UPDATE_GOLDENS").is_some() {
        std::fs::write(path, serde_json::to_string_pretty(&shapes).unwrap() + "\n").unwrap();
    }
    let fixture: Value =
        serde_json::from_str(&std::fs::read_to_string(path).expect("fixture readable")).unwrap();
    assert_eq!(
        fixture, shapes,
        "run UPDATE_GOLDENS=1 cargo test -p iii-sandbox-contract, review the diff and copy the \
         file to the adapter's tests/fixtures"
    );
}
