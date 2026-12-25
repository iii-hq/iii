//! Schema and dependency-graph validation.
//!
//! Every rejection asserts the stable error code, not the prose: the codes are
//! the contract `compose::*` callers match on.

use std::{path::PathBuf, time::Duration};

use iii_compose::{ComposeError, ComposeFile, RestartPolicy, config::SandboxSpec};

fn parse(text: &str) -> Result<ComposeFile, iii_compose::ComposeError> {
    ComposeFile::parse(text, PathBuf::from("/srv/app/worker-compose.yaml"))
}

fn code(text: &str) -> String {
    parse(text)
        .expect_err("compose file should be rejected")
        .code()
        .to_string()
}

#[test]
fn repository_managed_compose_files_follow_the_engine_schema() {
    let root = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .and_then(std::path::Path::parent)
        .expect("iii-compose is two directories below the repository root")
        .to_path_buf();
    for relative in [
        "engine/worker-compose.yaml",
        "engine/config.prod.worker-compose.yaml",
        "engine/worker-compose.remote-kv.yaml",
        "sdk/fixtures/config-test.yaml",
        "sdk/fixtures/config-bridge.yaml",
        "sdk/fixtures/config-bridge-backend.yaml",
        "sdk/packages/node/iii-example/worker-compose.yaml",
        "sdk/packages/python/iii-example/worker-compose.yaml",
    ] {
        let path = root.join(relative);
        let file = ComposeFile::load(&path)
            .unwrap_or_else(|error| panic!("{} must parse: {error}", path.display()));
        assert!(
            file.engine.is_some(),
            "{relative} must own its managed engine"
        );
    }
}

const CANONICAL: &str = r#"
namespace: orders
containers:
  database:
    worker: package://workers.iii.dev/database
    version: 1.4.2
    config_name: orders-db
  api:
    worker: path://./workers/api
    start_after:
      - database
    config_name: orders-api
    config_override:
      server:
        port: 3000
    scripts:
      pre_run: ./scripts/migrate.sh
      pre_run_timeout: 90s
      run: cargo run --release
      post_run: ./scripts/drain.sh
    working_dir: ./workers/api
"#;

#[test]
fn accepts_the_canonical_project() {
    let file = parse(CANONICAL).expect("canonical project should parse");

    assert_eq!(file.namespace.as_deref(), Some("orders"));
    assert_eq!(file.containers.len(), 2);
    assert_eq!(file.start_order().unwrap(), vec!["database", "api"]);

    let api = &file.containers["api"];
    assert_eq!(api.start_after, vec!["database".to_string()]);
    assert_eq!(api.config_name.as_deref(), Some("orders-api"));
    assert_eq!(
        api.scripts.pre_run_timeout,
        std::time::Duration::from_secs(90)
    );
    assert_eq!(api.scripts.run.as_deref(), Some("cargo run --release"));
    assert_eq!(api.working_dir, Some(PathBuf::from("/srv/app/workers/api")));

    assert_eq!(
        file.containers["database"].config_name.as_deref(),
        Some("orders-db")
    );
    assert_eq!(
        file.containers["api"].config_name.as_deref(),
        Some("orders-api")
    );
}

#[test]
fn accepts_managed_engine_configuration_as_a_direct_worker_map() {
    let file = parse(
        r#"
namespace: orders
engine:
  url: ws://127.0.0.1:50123
  registration_namespace_grace_ms: 2500
  workers:
    configuration:
      adapter:
        name: fs
        config:
          directory: ./config
    iii-worker-manager:
      host: 127.0.0.1
      port: 50123
    iii-worker-manager#rbac:
      host: 127.0.0.1
      port: 50124
    iii-http-functions: {}
    iii-stream: {}
containers:
  api:
    worker: path://./workers/api
"#,
    )
    .expect("managed engine section should parse");

    let engine = file.engine.expect("engine section should be retained");
    assert_eq!(engine.url, "ws://127.0.0.1:50123");
    assert_eq!(engine.registration_namespace_grace_ms, Some(2500));
    assert_eq!(
        engine
            .workers
            .keys()
            .map(String::as_str)
            .collect::<Vec<_>>(),
        vec![
            "configuration",
            "iii-http-functions",
            "iii-stream",
            "iii-worker-manager",
            "iii-worker-manager#rbac",
        ],
        "the public map is canonical regardless of YAML declaration order"
    );
}

#[test]
fn rejects_blank_managed_engine_url() {
    for url in ["", "   "] {
        let text = format!("engine:\n  url: {url:?}\n  workers: {{}}\ncontainers: {{}}\n");
        assert_eq!(code(&text), "INVALID_MANAGED_ENGINE_URL");
    }
}

#[test]
fn trims_managed_engine_url() {
    let file = parse("engine:\n  url: '  ws://127.0.0.1:50123  '\n  workers: {}\ncontainers: {}\n")
        .expect("surrounding URL whitespace should be normalized");

    assert_eq!(file.engine.unwrap().url, "ws://127.0.0.1:50123");
}

#[test]
fn rejects_malformed_engine_worker_instance_keys() {
    for name in ["iii-worker-manager#", "iii-worker-manager#one#two"] {
        assert_eq!(
            code(&format!(
                "engine:\n  workers:\n    {name}: {{}}\ncontainers: {{}}\n"
            )),
            "UNSUPPORTED_ENGINE_WORKER",
            "for {name}"
        );
    }
}

#[test]
fn engine_url_defaults_and_engine_only_files_are_valid() {
    let file = parse(
        r#"
namespace: shared
engine:
  workers: {}
containers: {}
"#,
    )
    .expect("an engine-only compose invocation should be valid");

    let engine = file.engine.expect("engine section should be retained");
    assert_eq!(engine.url, "ws://127.0.0.1:49134");
    assert!(engine.workers.is_empty());
    assert!(file.containers.is_empty());
}

#[test]
fn accepts_null_containers_for_a_managed_engine() {
    let file = parse(
        r#"
engine:
  workers: {}
containers:
"#,
    )
    .expect("a managed engine may start without containers");

    assert!(file.containers.is_empty());
}

#[test]
fn accepts_an_inline_empty_container_map_for_a_managed_engine() {
    let file = parse(
        r#"
engine:
  workers: {}
containers: {}
"#,
    )
    .expect("a managed engine may start with an inline empty container map");

    assert!(file.containers.is_empty());
}

#[test]
fn rejects_project_and_internal_workers_inside_engine_section() {
    assert_eq!(
        code(
            r#"
engine:
  workers:
    http: {}
containers: {}
"#
        ),
        "UNSUPPORTED_ENGINE_WORKER"
    );
    assert_eq!(
        code(
            r#"
engine:
  workers:
    iii-observability: {}
containers: {}
"#
        ),
        "ENGINE_WORKER_IS_INJECTED"
    );
}

#[test]
fn rejects_non_mapping_engine_worker_config() {
    assert_eq!(
        code(
            r#"
engine:
  workers:
    iii-stream: 3112
containers: {}
"#
        ),
        "INVALID_ENGINE_WORKER_CONFIG"
    );
}

#[test]
fn rejects_duplicate_engine_worker_keys() {
    assert_eq!(
        code(
            r#"
engine:
  workers:
    iii-stream: {}
    iii-stream:
      port: 3112
containers: {}
"#
        ),
        "INVALID_COMPOSE_FILE"
    );
}

#[test]
fn pre_run_timeout_defaults_to_sixty_seconds() {
    let file = parse(
        r#"
namespace: orders
containers:
  api:
    worker: path://./workers/api
"#,
    )
    .unwrap();

    assert_eq!(
        file.containers["api"].scripts.pre_run_timeout,
        std::time::Duration::from_secs(60)
    );
}

#[test]
fn rejects_an_empty_container_map() {
    assert_eq!(
        code(
            r#"
namespace: orders
containers: {}
"#
        ),
        "EMPTY_CONTAINERS"
    );
}

#[test]
fn rejects_null_containers_without_a_managed_engine() {
    assert_eq!(
        code(
            r#"
namespace: orders
containers:
"#
        ),
        "EMPTY_CONTAINERS"
    );
}

#[test]
fn rejects_a_non_mapping_containers_value() {
    for text in [
        r#"
engine:
  workers: {}
containers: []
"#,
        r#"
engine:
  workers: {}
containers: state
"#,
    ] {
        assert_eq!(code(text), "INVALID_COMPOSE_FILE", "input: {text}");
    }
}

#[test]
fn rejects_an_unknown_dependency() {
    assert_eq!(
        code(
            r#"
namespace: orders
containers:
  api:
    worker: path://./workers/api
    start_after:
      - databse
"#
        ),
        "UNKNOWN_DEPENDENCY"
    );
}

#[test]
fn rejects_a_self_dependency() {
    assert_eq!(
        code(
            r#"
namespace: orders
containers:
  api:
    worker: path://./workers/api
    start_after:
      - api
"#
        ),
        "SELF_DEPENDENCY"
    );
}

#[test]
fn rejects_depends_on_as_a_legacy_field() {
    let err = parse(
        r#"
namespace: orders
containers:
  database:
    worker: path://./workers/database
  api:
    worker: path://./workers/api
    depends_on: [database]
"#,
    )
    .expect_err("depends_on should not remain as an alias");

    assert_eq!(err.code(), "INVALID_COMPOSE_FILE");
    assert!(
        err.to_string().contains("start_after"),
        "the error should name the replacement field: {err}"
    );
}

#[test]
fn reports_the_cycle_path_in_declaration_order() {
    let err = parse(
        r#"
namespace: orders
containers:
  api:
    worker: path://./workers/api
    start_after:
      - queue
  queue:
    worker: path://./workers/queue
    start_after:
      - database
  database:
    worker: path://./workers/database
    start_after:
      - api
"#,
    )
    .expect_err("a cycle should be rejected");

    assert_eq!(err.code(), "DEPENDENCY_CYCLE");
    assert_eq!(
        err.to_string(),
        "dependency cycle: api -> queue -> database -> api"
    );
}

#[test]
fn rejects_unknown_fields_at_every_level() {
    let top_level = code(
        r#"
namespace: orders
hot_reload: true
containers:
  api:
    worker: path://./workers/api
"#,
    );
    let container = code(
        r#"
namespace: orders
containers:
  api:
    worker: path://./workers/api
    port: 8080
"#,
    );
    let scripts = code(
        r#"
namespace: orders
containers:
  api:
    worker: path://./workers/api
    scripts:
      start: cargo run
"#,
    );

    assert_eq!(
        [top_level.as_str(), container.as_str(), scripts.as_str()],
        ["INVALID_COMPOSE_FILE"; 3]
    );
}

/// `cloud:` is iii Cloud's block: compose accepts it at the top level and reads
/// nothing in it, so the same file runs here and deploys there. Its content is
/// not this parser's to judge, and a `${VAR}` in it is left for iii Cloud.
#[test]
fn accepts_the_cloud_block_without_reading_it() {
    let with_block = parse(
        r#"
namespace: orders
cloud:
  anything: [1, two, { three: 3 }]
  release:
    command: migrate --token ${NOT_SET_ON_THIS_MACHINE}
containers:
  api:
    worker: path://./workers/api
"#,
    )
    .expect("the cloud block is part of the compose schema");
    let empty = parse(
        r#"
namespace: orders
cloud:
containers:
  api:
    worker: path://./workers/api
"#,
    )
    .expect("an empty cloud block is accepted too");

    for file in [&with_block, &empty] {
        assert_eq!(file.namespace.as_deref(), Some("orders"));
        assert_eq!(
            file.containers.keys().collect::<Vec<_>>(),
            ["api"],
            "the block adds no container and changes none"
        );
    }
}

/// A file saved with a byte order mark (editors on Windows write one) reads like the same file
/// without it. The YAML reader took the mark plus a second top-level key for two documents, so a file
/// iii Cloud deploys was refused here with "more than one document".
#[test]
fn a_leading_byte_order_mark_is_not_content() {
    let plain = "namespace: orders\ncloud:\n  release:\n    command: migrate\ncontainers:\n  api:\n    worker: path://./workers/api\n";
    let marked = parse(&format!("\u{feff}{plain}")).expect("a byte order mark is not content");
    let unmarked = parse(plain).unwrap();

    assert_eq!(marked.namespace, unmarked.namespace);
    assert_eq!(
        marked.containers.keys().collect::<Vec<_>>(),
        unmarked.containers.keys().collect::<Vec<_>>()
    );
    // A mark anywhere else is content, and still an error where YAML makes it one.
    assert_eq!(
        code("namespace: orders\n\u{feff}containers:\n  api:\n    worker: path://./workers/api\n"),
        "INVALID_COMPOSE_FILE"
    );
}

/// The block is a map or absent, as the schema says: anything else under the
/// key is refused here, where iii Cloud would refuse it at the deployment.
#[test]
fn refuses_a_cloud_block_that_is_not_a_map() {
    for value in ["7", "true", "text", "[a, b]", "\n  - a\n  - b"] {
        let refused = code(&format!(
            "namespace: orders\ncloud: {value}\ncontainers:\n  api:\n    worker: path://./workers/api\n"
        ));
        assert_eq!(refused, "INVALID_COMPOSE_FILE", "cloud: {value}");
    }
}

/// The exception is the one key, at the top level: a near miss is still a typo,
/// and `cloud` under a container is still an unknown field.
#[test]
fn accepts_cloud_only_as_the_top_level_key() {
    let near_miss = code(
        r#"
namespace: orders
clouds:
  release: { command: migrate }
containers:
  api:
    worker: path://./workers/api
"#,
    );
    let in_a_container = code(
        r#"
namespace: orders
containers:
  api:
    worker: path://./workers/api
    cloud:
      release: { command: migrate }
"#,
    );

    assert_eq!(
        [near_miss.as_str(), in_a_container.as_str()],
        ["INVALID_COMPOSE_FILE"; 2]
    );
}

/// Fields still outside v1. `schema_version` needs a versioning story of its
/// own, `config` inline duplicates `config_override`, and `image://` waits for
/// the OCI runtime phase. This is the tripwire that fails the day one of them is
/// adopted without a decision.
#[test]
fn rejects_fields_still_outside_v1() {
    assert_eq!(
        code(
            r#"
namespace: orders
schema_version: 1
containers:
  api:
    worker: path://./workers/api
"#
        ),
        "INVALID_COMPOSE_FILE"
    );
    assert_eq!(
        code(
            r#"
namespace: orders
containers:
  api:
    worker: path://./workers/api
    config:
      a: 1
"#
        ),
        "INVALID_COMPOSE_FILE"
    );
}

#[test]
fn accepts_environment_env_file_and_timeouts() {
    let file = parse(
        r#"
namespace: orders
startup_timeout: 45s
stop_timeout: 5s
containers:
  api:
    worker: path://./workers/api
    environment:
      RUST_LOG: info
      PORT: "3000"
    env_file:
      - .env
      - ./config/.env.production
    startup_timeout: 90s
"#,
    )
    .expect("environment, env_file and timeouts are part of v1");

    assert_eq!(file.startup_timeout, std::time::Duration::from_secs(45));
    assert_eq!(file.stop_timeout, std::time::Duration::from_secs(5));

    let api = &file.containers["api"];
    assert_eq!(api.environment["RUST_LOG"], "info");
    assert_eq!(api.environment["PORT"], "3000");
    assert_eq!(
        api.env_file,
        vec![
            PathBuf::from("/srv/app/.env"),
            PathBuf::from("/srv/app/config/.env.production"),
        ],
        "env files resolve against the compose directory, in declared order"
    );
    assert_eq!(
        api.startup_timeout,
        std::time::Duration::from_secs(90),
        "a container override wins over the file default"
    );
}

#[test]
fn timeouts_fall_back_to_the_documented_defaults() {
    let file = parse(
        r#"
namespace: orders
containers:
  api:
    worker: path://./workers/api
"#,
    )
    .unwrap();

    assert_eq!(file.startup_timeout, std::time::Duration::from_secs(60));
    assert_eq!(file.stop_timeout, std::time::Duration::from_secs(10));
    assert_eq!(
        file.containers["api"].startup_timeout,
        std::time::Duration::from_secs(60),
        "a container inherits the file's readiness budget"
    );
}

#[test]
fn required_defaults_to_false() {
    let file = parse(
        r#"
namespace: orders
containers:
  api:
    worker: path://./workers/api
"#,
    )
    .expect("required is part of the container schema");

    assert_eq!(
        (file.required_default, file.containers["api"].required),
        (false, false)
    );
}

#[test]
fn containers_inherit_required_default_unless_they_override_it() {
    let file = parse(
        r#"
namespace: default
startup_timeout: 360s
stop_timeout: 10s
required_default: true

engine:
  url: ws://127.0.0.1:49134

containers:
  queue:
    worker: package://queue
    version: "0.21.9"
    required: false

  state:
    worker: package://state
    version: "0.22.5-rc.1"

  session-manager:
    worker: package://session-manager
    version: "1.0.14-rc.4"
"#,
    )
    .expect("required_default is part of the compose schema");

    assert_eq!(
        (
            file.required_default,
            file.containers["queue"].required,
            file.containers["state"].required,
            file.containers["session-manager"].required,
        ),
        (true, false, true, true)
    );
}

#[test]
fn explicit_required_true_overrides_the_false_default() {
    let file = parse(
        r#"
namespace: orders
containers:
  api:
    worker: path://./workers/api
    required: true
"#,
    )
    .expect("required is part of the container schema");

    assert!(file.containers["api"].required);
}

#[test]
fn rejects_a_non_boolean_required() {
    assert_eq!(
        code(
            r#"
namespace: orders
containers:
  mailer:
    worker: path://./workers/mailer
    required: "no"
"#
        ),
        "INVALID_COMPOSE_FILE"
    );
}

#[test]
fn rejects_a_null_required() {
    assert_eq!(
        code(
            r#"
namespace: orders
containers:
  mailer:
    worker: path://./workers/mailer
    required: null
"#
        ),
        "INVALID_COMPOSE_FILE"
    );
}

#[test]
fn rejects_a_non_boolean_required_default() {
    assert_eq!(
        code(
            r#"
namespace: orders
required_default: "yes"
containers:
  api:
    worker: path://./workers/api
"#
        ),
        "INVALID_COMPOSE_FILE"
    );
}

/// A file written before the field existed keeps the behaviour it was written
/// against, which is that a ready container that exits stays down.
///
/// `no` is spelled unquoted on purpose. YAML 1.1 reads it as `false`, and a
/// parser that agreed would turn the default spelling into a type error the
/// first time anyone wrote it out.
#[test]
fn restart_defaults_to_no_and_is_declared_per_container() {
    let file = parse(
        r#"
namespace: orders
containers:
  api:
    worker: path://./workers/api
  mailer:
    worker: path://./workers/mailer
    restart: on-failure
  clock:
    worker: path://./workers/clock
    restart: always
  batch:
    worker: path://./workers/batch
    restart: no
"#,
    )
    .expect("restart is part of the container schema");

    assert_eq!(
        file.containers["api"].restart.condition,
        RestartPolicy::No,
        "a container that says nothing keeps the old behaviour"
    );
    assert_eq!(
        file.containers["mailer"].restart.condition,
        RestartPolicy::OnFailure
    );
    assert_eq!(
        file.containers["clock"].restart.condition,
        RestartPolicy::Always
    );
    assert_eq!(
        file.containers["batch"].restart.condition,
        RestartPolicy::No,
        "an unquoted `no` is the policy, not the boolean false"
    );
}

#[test]
fn containers_inherit_restart_default_unless_they_override_it() {
    let file = parse(
        r#"
namespace: orders
restart_default:
  condition: on-failure
  max_attempts: 8
containers:
  api:
    worker: path://./workers/api
  clock:
    worker: path://./workers/clock
    restart: always
  batch:
    worker: path://./workers/batch
    restart: no
"#,
    )
    .expect("restart_default is part of the compose schema");

    let restart = |key: &str| {
        let restart = &file.containers[key].restart;
        (restart.condition, restart.max_attempts)
    };
    assert_eq!(restart("api"), (RestartPolicy::OnFailure, 8));
    assert_eq!(
        restart("clock"),
        (RestartPolicy::Always, 5),
        "a container's own policy replaces the fallback, limits included"
    );
    assert_eq!(restart("batch").0, RestartPolicy::No);
}

#[test]
fn restart_default_accepts_the_short_form() {
    let file = parse(
        r#"
namespace: orders
restart_default: on-failure
containers:
  api:
    worker: path://./workers/api
"#,
    )
    .expect("restart_default accepts a policy");

    assert_eq!(
        file.containers["api"].restart.condition,
        RestartPolicy::OnFailure
    );
}

#[test]
fn rejects_a_null_restart_and_an_invalid_restart_default() {
    assert_eq!(
        code(
            r#"
namespace: orders
containers:
  api:
    worker: path://./workers/api
    restart: null
"#
        ),
        "INVALID_COMPOSE_FILE"
    );
    assert_eq!(
        code(
            r#"
namespace: orders
restart_default:
  condition: on-failure
  delay: soon
containers:
  api:
    worker: path://./workers/api
"#
        ),
        "INVALID_DURATION"
    );
}

#[test]
fn restart_object_configures_backoff_attempts_and_window() {
    let file = parse(
        r#"
namespace: orders
containers:
  api:
    worker: path://./workers/api
    restart:
      condition: on-failure
      delay: 750ms
      max_delay: 20s
      max_attempts: 8
      window: 2m
"#,
    )
    .expect("restart accepts the configurable object form");

    let restart = &file.containers["api"].restart;
    assert_eq!(
        (
            restart.condition,
            restart.delay,
            restart.max_delay,
            restart.max_attempts,
            restart.window,
        ),
        (
            RestartPolicy::OnFailure,
            Duration::from_millis(750),
            Duration::from_secs(20),
            8,
            Duration::from_secs(120),
        )
    );
}

#[test]
fn restart_object_uses_existing_defaults_for_omitted_limits() {
    let file = parse(
        r#"
namespace: orders
containers:
  api:
    worker: path://./workers/api
    restart:
      condition: always
"#,
    )
    .expect("restart limits are optional");

    let restart = &file.containers["api"].restart;
    assert_eq!(
        (
            restart.delay,
            restart.max_delay,
            restart.max_attempts,
            restart.window,
        ),
        (
            Duration::from_millis(500),
            Duration::from_secs(30),
            5,
            Duration::from_secs(60),
        )
    );
}

#[test]
fn rejects_an_invalid_restart_duration() {
    assert_eq!(
        code(
            r#"
namespace: orders
containers:
  api:
    worker: path://./workers/api
    restart:
      condition: on-failure
      delay: soon
"#
        ),
        "INVALID_DURATION"
    );
}

#[test]
fn rejects_an_unknown_restart_policy() {
    assert_eq!(
        code(
            r#"
namespace: orders
containers:
  mailer:
    worker: path://./workers/mailer
    restart: unless-stopped
"#
        ),
        "INVALID_COMPOSE_FILE"
    );
}

/// The policies differ only on a clean exit. `on-failure` treats exit 0 as the
/// worker having finished; `always` treats it as an outage either way.
#[test]
fn restart_policies_differ_only_on_a_clean_exit() {
    assert!(!RestartPolicy::No.wants_restart(1));
    assert!(!RestartPolicy::No.wants_restart(0));

    assert!(RestartPolicy::OnFailure.wants_restart(1));
    assert!(RestartPolicy::OnFailure.wants_restart(-1));
    assert!(!RestartPolicy::OnFailure.wants_restart(0));

    assert!(RestartPolicy::Always.wants_restart(1));
    assert!(RestartPolicy::Always.wants_restart(0));
}

#[test]
fn rejects_a_user_environment_that_shadows_the_reserved_contract() {
    // Silently dropping it would look like it took effect.
    // Driven off the constant rather than a hand-written list: III_CONFIG_NAME
    // was added to the contract and missed here, so a sixth key would have been
    // untested the same way.
    for reserved in iii_compose::spawn::RESERVED_ENV {
        let text = format!(
            r#"
namespace: orders
containers:
  api:
    worker: path://./workers/api
    environment:
      {reserved}: mine
"#
        );
        assert_eq!(code(&text), "RESERVED_ENV_OVERRIDE", "key: {reserved}");
    }
}

#[test]
fn rejects_duplicate_environment_keys() {
    assert_eq!(
        code(
            r#"
namespace: orders
containers:
  api:
    worker: path://./workers/api
    environment:
      RUST_LOG: info
      RUST_LOG: debug
"#
        ),
        "INVALID_COMPOSE_FILE"
    );
}

#[test]
fn rejects_a_file_level_timeout_without_a_unit() {
    assert_eq!(
        code(
            r#"
namespace: orders
startup_timeout: 60
containers:
  api:
    worker: path://./workers/api
"#
        ),
        "INVALID_DURATION"
    );
}

#[test]
fn rejects_duplicate_yaml_keys() {
    assert_eq!(
        code(
            r#"
namespace: orders
containers:
  api:
    worker: path://./workers/api
  api:
    worker: path://./workers/other
"#
        ),
        "INVALID_COMPOSE_FILE"
    );
}

/// Which packages may set `scripts` depends on their kind, known once the lock is attached
/// (spec 4.2): a bundle may, a binary may not. The file alone parses.
#[test]
fn a_package_worker_may_declare_scripts() {
    let file = parse(
        r#"
namespace: orders
containers:
  api:
    worker: package://workers.iii.dev/api
    version: "1.0.0"
    scripts:
      build: npm ci
      run: node index.js
"#,
    )
    .unwrap();
    let scripts = &file.containers["api"].scripts;
    assert_eq!(scripts.build.as_deref(), Some("npm ci"));
    assert_eq!(scripts.run.as_deref(), Some("node index.js"));
}

/// Spec 4.1: `scripts.build`, `""` for nothing to build, a `build:` without a value read as
/// absent, and `scripts.build_timeout`, 20 minutes by default.
#[test]
fn scripts_build_and_its_timeout_parse() {
    let file = parse(
        r#"
containers:
  vm:
    worker: path://./vm
    scripts:
      build: iii call sandbox::build
      build_timeout: 90s
      run: iii call sandbox::start
  none:
    worker: path://./none
    scripts:
      build: ""
      run: node .
  bare:
    worker: path://./bare
    scripts:
      build:
      run: node .
"#,
    )
    .unwrap();
    let scripts = |key: &str| file.containers[key].scripts.clone();
    assert_eq!(
        scripts("vm").build.as_deref(),
        Some("iii call sandbox::build")
    );
    assert_eq!(scripts("vm").build_timeout, Duration::from_secs(90));
    assert_eq!(scripts("none").build.as_deref(), Some(""));
    assert_eq!(scripts("none").build_command(), None);
    assert_eq!(scripts("none").build_timeout, Duration::from_secs(20 * 60));
    assert_eq!(scripts("bare").build, None);

    assert_eq!(
        code(
            "containers:\n  vm:\n    worker: path://./vm\n    scripts: {build: make, build_timeout: soon}\n"
        ),
        "INVALID_DURATION"
    );
}

/// A container key names `.iii/build/<key>` and `.iii/workers/<key>`, so it is one plain directory
/// name.
#[test]
fn rejects_container_keys_that_are_not_plain_directory_names() {
    for key in [
        "''",
        "' '",
        "a/b",
        "'a\\b'",
        "..",
        ".",
        ".hidden",
        "../escape",
        // A drive-relative path, a drive, and a file stream on Windows, on every platform.
        "'C:api'",
        "'C:'",
        "'api:data'",
    ] {
        let text = format!("containers:\n  {key}: {{worker: path://./api, scripts: {{run: x}}}}\n");
        let error = parse(&text).unwrap_err();
        assert_eq!(error.code(), "INVALID_CONTAINER_KEY", "{key}: {error}");
    }
    for key in ["api", "api.v2", "sandbox-libkrun", "a_b", "API"] {
        let text = format!("containers:\n  {key}: {{worker: path://./api, scripts: {{run: x}}}}\n");
        assert!(parse(&text).is_ok(), "{key}");
    }
}

/// On a case-insensitive volume, `api` and `API` would share `.iii/build/api` and
/// `.iii/workers/api`: one file may not hold both.
#[test]
fn rejects_container_keys_that_differ_only_by_letter_case() {
    let error = parse(
        "containers:\n  api: {worker: path://./api, scripts: {run: x}}\n  \
         API: {worker: path://./other, scripts: {run: y}}\n",
    )
    .unwrap_err();
    assert_eq!(error.code(), "INVALID_CONTAINER_KEY", "{error}");
    let message = error.to_string();
    assert!(
        message.contains("'api' and 'API' differ only by letter case"),
        "{message}"
    );
    // Distinct names stay valid together.
    parse(
        "containers:\n  api: {worker: path://./api, scripts: {run: x}}\n  \
         api-2: {worker: path://./other, scripts: {run: y}}\n",
    )
    .unwrap();
}

#[test]
fn rejects_a_pre_run_timeout_without_a_pre_run() {
    assert_eq!(
        code(
            r#"
namespace: orders
containers:
  api:
    worker: path://./workers/api
    scripts:
      pre_run_timeout: 30s
"#
        ),
        "PRE_RUN_TIMEOUT_WITHOUT_PRE_RUN"
    );
}

#[test]
fn rejects_a_timeout_without_a_unit() {
    assert_eq!(
        code(
            r#"
namespace: orders
containers:
  api:
    worker: path://./workers/api
    scripts:
      pre_run: ./migrate.sh
      pre_run_timeout: 30
"#
        ),
        "INVALID_DURATION"
    );
}

#[test]
fn rejects_worker_sources_outside_v1() {
    assert_eq!(
        code(
            r#"
namespace: orders
containers:
  runtime:
    worker: image://docker.io/library/node@sha256:abc
"#
        ),
        "UNSUPPORTED_WORKER_SOURCE"
    );
}

#[test]
fn requires_a_version_for_package_workers() {
    assert_eq!(
        code(
            r#"
namespace: orders
containers:
  api:
    worker: package://workers.iii.dev/api
"#
        ),
        "MISSING_VERSION_FOR_PACKAGE"
    );
}

#[test]
fn an_empty_version_is_no_version_for_a_package_worker() {
    for version in ["''", "'  '", "${III_COMPOSE_EMPTY_VERSION_TEST_UNSET:-}"] {
        assert_eq!(
            code(&format!(
                "containers:\n  api:\n    worker: package://workers.iii.dev/api\n    version: {version}\n"
            )),
            "MISSING_VERSION_FOR_PACKAGE",
            "version: {version}"
        );
    }
}

#[test]
fn a_path_worker_still_ignores_an_empty_version() {
    let file = parse(
        "containers:\n  api:\n    worker: path://.\n    version: ''\n    scripts:\n      run: ./api\n",
    )
    .unwrap();
    assert_eq!(file.containers["api"].requested(), None);
}

#[test]
fn orders_a_diamond_graph_dependencies_first() {
    let file = parse(
        r#"
namespace: orders
containers:
  web:
    worker: path://./workers/web
    start_after:
      - api
      - queue
  api:
    worker: path://./workers/api
    start_after:
      - database
  queue:
    worker: path://./workers/queue
    start_after:
      - database
  database:
    worker: path://./workers/database
"#,
    )
    .unwrap();

    let order = file.start_order().unwrap();
    let position = |key: &str| order.iter().position(|entry| entry == key).unwrap();

    assert!(position("database") < position("api"));
    assert!(position("database") < position("queue"));
    assert!(position("api") < position("web"));
    assert!(position("queue") < position("web"));
    assert_eq!(order.len(), 4);
}

/// `name:` used to be rewritten to fit the namespace charset rather than
/// checked against it. The value is what an operator types into `iii call
/// --namespace` and into every `worker.call`, so a value they cannot
/// type back is worse than a refusal at load time.
#[test]
fn a_name_outside_the_namespace_charset_is_refused() {
    let with_name = |name: &str| {
        format!(
            "namespace: \"{name}\"\ncontainers:\n  api:\n    worker: path://./workers/api\n    scripts:\n      run: ./api\n"
        )
    };

    // All four of these sanitized to `my-shop`, so four different declarations
    // addressed one namespace and none of them said so.
    for collided in ["My Shop!", "my/shop", "my shop", "MY-SHOP"] {
        assert_eq!(
            code(&with_name(collided)),
            "INVALID_NAMESPACE",
            "for {collided:?}"
        );
    }

    // And a name made entirely of rejected characters became the literal
    // `project`, naming a namespace after nothing the file contained.
    assert_eq!(code(&with_name("!!!")), "INVALID_NAMESPACE");

    // What the set does hold still parses, unchanged.
    for accepted in ["my-shop", "shop_2", "a"] {
        let file = parse(&with_name(accepted)).expect("should parse");
        assert_eq!(file.namespace.as_deref(), Some(accepted));
    }
}

/// An absent name is not an invalid one: the project lands in `default`.
#[test]
fn no_name_at_all_is_still_allowed() {
    let file = parse(
        "containers:\n  api:\n    worker: path://./workers/api\n    scripts:\n      run: ./api\n",
    )
    .expect("a file without a name should parse");
    assert_eq!(file.namespace, None);
}

/// `name:` is not a second spelling of `namespace:`. Nothing has shipped, so
/// this guards a future rather than a past: adding it back as a convenience
/// alias would put two keys on one coordinate, and the shorter one is the one
/// people write. The error that refuses it also points at the right key, which
/// is what makes one spelling affordable.
#[test]
fn name_is_not_an_alias_for_namespace() {
    let text = "name: orders\ncontainers:\n  api:\n    worker: path://./workers/api\n    scripts:\n      run: ./api\n";
    let err = parse(text).expect_err("`name:` is not a field");
    assert_eq!(err.code(), "INVALID_COMPOSE_FILE");

    let message = err.to_string();
    assert!(
        message.contains("name"),
        "should name the bad key: {message}"
    );
    assert!(
        message.contains("namespace"),
        "and list `namespace` among the accepted keys: {message}"
    );
}

/// `config_uri` is gone rather than deprecated. How a configuration is read
/// and stored is the configuration worker's business — it has an adapter for
/// that — so the compose file says which configuration and nothing about where
/// it lives. A URI here would have been compose describing transport it does
/// not own, and a `file://` form would have contradicted the very adapter that
/// decides it.
#[test]
fn config_uri_is_not_a_second_spelling() {
    let text = r#"
namespace: orders
containers:
  api:
    worker: path://./workers/api
    config_uri: worker://configuration/get/orders-api
    scripts:
      run: ./api
"#;
    let err = parse(text).expect_err("`config_uri` is not a field");
    assert_eq!(err.code(), "INVALID_COMPOSE_FILE");
    assert!(
        err.to_string().contains("config_name"),
        "the error should point at the key that replaced it: {err}"
    );
}

#[test]
fn engine_sandbox_section_defaults_to_sandbox_libkrun() {
    let engine = parse("engine:\n  sandbox: {}\ncontainers: {}\n")
        .unwrap()
        .engine
        .unwrap();
    assert_eq!(
        engine.sandbox,
        Some(SandboxSpec {
            adapter: "sandbox-libkrun".into(),
            namespace: None
        })
    );
    let engine =
        parse("engine:\n  sandbox: {adapter: sandbox-docker, namespace: shared}\ncontainers: {}\n")
            .unwrap()
            .engine
            .unwrap();
    assert_eq!(engine.sandbox.unwrap().namespace.as_deref(), Some("shared"));
    assert_eq!(
        parse("engine: {workers: {}}\ncontainers: {}\n")
            .unwrap()
            .engine
            .unwrap()
            .sandbox,
        None
    );
}

#[test]
fn engine_sandbox_rejects_unknown_keys() {
    assert_eq!(
        code("engine:\n  sandbox: {adaptor: x}\ncontainers: {}\n"),
        "INVALID_COMPOSE_FILE"
    );
}

const MOVED: &str = "engine.workers.iii-sandbox was removed in iii 0.26: sandboxes now run in the sandbox-libkrun worker, which Compose installs for you. Replace the block with `engine.sandbox.adapter: sandbox-libkrun` (optional, the default) and move image_allowlist/custom_images/default_* to `containers.sandbox-libkrun.config_override`. Guide: https://iii.dev/docs/upgrading/sandbox-worker";

#[test]
fn the_pre_0_26_sandbox_block_fails_with_its_replacement() {
    let error = parse(
        "engine:\n  workers:\n    iii-sandbox:\n      image_allowlist: [python]\n      default_cpus: 2\ncontainers: {}\n",
    )
    .unwrap_err();
    assert_eq!(error.code(), "SANDBOX_CONFIG_MOVED");
    assert_eq!(
        error.to_string(),
        format!(
            "{MOVED}\n\ncontainers:\n  sandbox-libkrun:\n    worker: package://sandbox-libkrun\n    version: '^0.5'\n    config_override:\n      image_allowlist:\n      - python\n      default_cpus: 2\n"
        )
    );
}

#[test]
fn replacement_yaml_parses_and_keeps_the_old_block() {
    for block in [
        "iii-sandbox:\n      image_allowlist: [python, node]\n      custom_images: {r: {image: 'docker.io/r:1'}}",
        "iii-sandbox#second: {}",
    ] {
        let Err(ComposeError::SandboxConfigMoved { replacement }) = parse(&format!(
            "engine:\n  workers:\n    {block}\ncontainers: {{}}\n"
        )) else {
            panic!("{block}")
        };
        let file = ComposeFile::parse(&replacement, "/tmp/worker-compose.yaml").unwrap();
        let adapter = &file.containers["sandbox-libkrun"];
        assert_eq!(adapter.version.as_deref(), Some("^0.5"));
        let old: serde_yaml::Mapping = serde_yaml::from_str(block).unwrap();
        assert_eq!(adapter.config_override.as_ref(), old.values().next());
    }
}

#[test]
fn unsupported_engine_worker_points_to_engine_sandbox() {
    let message = parse("engine:\n  workers:\n    queue: {}\ncontainers: {}\n")
        .unwrap_err()
        .to_string();
    assert!(
        !message.contains("iii-sandbox") && message.contains("engine.sandbox"),
        "{message}"
    );
}

const ONE_WORKER: &str = "containers:\n  api:\n    worker: path://./workers/api\n";

/// iii fx: `fx.trust.authors` lists the registry authors compose trusts, by handle. A file
/// without the block trusts no author of its own.
#[test]
fn reads_the_trusted_authors_of_fx() {
    let file = parse(&format!(
        "fx:\n  trust:\n    authors: [acme, mozilla, acme, anthony-iii, {}]\n{ONE_WORKER}",
        "a".repeat(39)
    ))
    .expect("fx.trust.authors is part of the compose schema");
    assert_eq!(
        file.fx.trusted_authors,
        ["acme", "mozilla", "anthony-iii", &"a".repeat(39)]
            .into_iter()
            .map(String::from)
            .collect()
    );
    for block in [
        "",
        "fx:\n",
        "fx: {}\n",
        "fx: {trust: {}}\n",
        "fx: {trust: {authors: []}}\n",
    ] {
        let file = parse(&format!("{block}{ONE_WORKER}")).unwrap();
        assert!(file.fx.trusted_authors.is_empty(), "{block}");
    }
}

/// A handle is the registry's: `^[a-z0-9][a-z0-9-]{0,38}$`. Another value, or another key under
/// `fx`, is refused like any other key of the file, and the message names the value.
#[test]
fn refuses_a_bad_author_handle_or_an_unknown_key_under_fx() {
    let too_long = "a".repeat(40);
    for block in [
        "fx: {trust: {authors: [Acme]}}",
        "fx: {trust: {authors: [-acme]}}",
        "fx: {trust: {authors: [acme_corp]}}",
        "fx: {trust: {authors: ['acme corp']}}",
        "fx: {trust: {authors: ['@acme']}}",
        "fx: {trust: {authors: ['']}}",
        &format!("fx: {{trust: {{authors: [{too_long}]}}}}"),
        "fx: {trust: {authors: acme}}",
        "fx: {trust: {author: [acme]}}",
        "fx: {trust: {authors: [acme], keys: []}}",
        "fx: {trusted: {authors: [acme]}}",
        "fx: {ceiling: confirmed}",
        "fx: [acme]",
        "fx: acme",
    ] {
        assert_eq!(
            code(&format!("{block}\n{ONE_WORKER}")),
            "INVALID_COMPOSE_FILE",
            "{block}"
        );
    }
    let message = parse(&format!(
        "fx: {{trust: {{authors: [acme, Acme]}}}}\n{ONE_WORKER}"
    ))
    .unwrap_err()
    .to_string();
    assert!(
        message.contains("fx.trust.authors") && message.contains("'Acme'"),
        "{message}"
    );
}

/// Cargo sets `CARGO_PKG_NAME` for the test process, so no test here changes the environment.
const EXPANDED: &str = "iii-compose";

#[test]
fn a_refusal_names_the_field_and_never_an_expanded_value() {
    let api =
        |fields: &str| format!("containers:\n  api:\n    worker: path://./api\n    {fields}\n");
    let mut quoted = Vec::new();
    for (text, code, field) in [
        (
            "containers: ${CARGO_PKG_NAME}\n".to_string(),
            "INVALID_COMPOSE_FILE",
            "containers: invalid type: string, expected",
        ),
        (
            "containers: \"\\x24{CARGO_PKG_NAME}\"\n".to_string(),
            "INVALID_COMPOSE_FILE",
            "containers: invalid type: string, expected",
        ),
        (
            "engine: ${CARGO_PKG_NAME}\n".to_string(),
            "INVALID_COMPOSE_FILE",
            "engine: invalid type: string, expected",
        ),
        (
            api("required: ${CARGO_PKG_NAME}"),
            "INVALID_COMPOSE_FILE",
            "required: invalid type: string, expected",
        ),
        (
            format!("namespace: \"a ${{CARGO_PKG_NAME}}\"\n{}", api("")),
            "INVALID_NAMESPACE",
            "namespace",
        ),
        (
            format!("stop_timeout: ${{CARGO_PKG_NAME}}\n{}", api("")),
            "INVALID_DURATION",
            "stop_timeout",
        ),
        (
            api("startup_timeout: ${CARGO_PKG_NAME}"),
            "INVALID_DURATION",
            "startup_timeout",
        ),
        (
            api("scripts: {pre_run: ./prepare, pre_run_timeout: \"${CARGO_PKG_NAME}\"}"),
            "INVALID_DURATION",
            "scripts.pre_run_timeout",
        ),
        (
            api("scripts: {build_timeout: \"${CARGO_PKG_NAME}\"}"),
            "INVALID_DURATION",
            "scripts.build_timeout",
        ),
        (
            api("restart: {condition: always, delay: \"${CARGO_PKG_NAME}\"}"),
            "INVALID_DURATION",
            "restart.delay",
        ),
        (
            api("restart: {condition: always, max_delay: \"${CARGO_PKG_NAME}\"}"),
            "INVALID_DURATION",
            "restart.max_delay",
        ),
        (
            api("restart: {condition: always, window: \"${CARGO_PKG_NAME}\"}"),
            "INVALID_DURATION",
            "restart.window",
        ),
        (
            api("restart: ${CARGO_PKG_NAME}"),
            "INVALID_COMPOSE_FILE",
            "RawRestart",
        ),
        (
            "containers:\n  api:\n    worker: ${CARGO_PKG_NAME}\n".to_string(),
            "UNSUPPORTED_WORKER_SOURCE",
            "worker",
        ),
        (
            api("runtime: {base_image: \"a ${CARGO_PKG_NAME}\"}"),
            "INVALID_BASE_IMAGE",
            "runtime.base_image",
        ),
        (
            api(
                "runtime: {base_image: alpine}\n    scripts: {run: \"./tool --token ${CARGO_PKG_NAME}\"}",
            ),
            "BASE_IMAGE_WITHOUT_VM",
            "scripts.run",
        ),
    ] {
        let error = parse(&text).unwrap_err();
        assert_eq!(error.code(), code, "{text}");
        let message = error.to_string();
        if !message.contains(field) || message.contains(EXPANDED) {
            quoted.push(message);
        }
    }
    assert!(quoted.is_empty(), "{quoted:#?}");
}

/// The value may hold serde's own words, escaped or not: none of it survives.
#[test]
fn a_refused_string_is_cut_whole() {
    let message = parse("containers: \"secret \\\" one\\nsecret\\\", expected two\"\n")
        .unwrap_err()
        .to_string();
    assert!(
        message.contains("containers: invalid type: string, expected"),
        "{message}"
    );
    for part in ["secret", "one", "two"] {
        assert!(!message.contains(part), "{message}");
    }
}

#[test]
fn the_engine_section_alone_never_quotes_an_expanded_value() {
    for text in [
        "engine: ${CARGO_PKG_NAME}\n",
        "engine: {registration_namespace_grace_ms: \"${CARGO_PKG_NAME}\"}\n",
    ] {
        let message = iii_compose::config::parse_engine_section(
            text,
            std::path::Path::new("/srv/app/worker-compose.yaml"),
        )
        .unwrap_err()
        .to_string();
        assert!(
            message.contains("invalid type: string, expected"),
            "{message}"
        );
        assert!(!message.contains(EXPANDED), "{message}");
    }
}

/// Why the shape is read after expansion: these fields are valid only once expanded.
#[test]
fn a_variable_can_fill_restart_and_a_duration() {
    let file = parse(
        "containers:\n  api:\n    worker: path://./api\n    restart: ${III_COMPOSE_TEST_UNSET:-always}\n    startup_timeout: ${III_COMPOSE_TEST_UNSET:-5s}\n",
    )
    .unwrap();
    let api = &file.containers["api"];
    assert_eq!(api.restart.condition, RestartPolicy::Always);
    assert_eq!(api.startup_timeout, Duration::from_secs(5));
}
