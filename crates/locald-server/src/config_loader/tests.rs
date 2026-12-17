use super::interpolation::resolve_service_reference;
use super::*;

#[test]
fn service_reference_resolution_preserves_legacy_and_exact_dotted_names() {
    let config: LocaldConfig = toml::from_str(
        r#"
[project]
name = "reference-resolution"

[services.api]
command = "serve-api"
listeners = ["worker"]

[services."api.listeners.worker"]
command = "serve-dotted"

[services."api.port"]
command = "serve-port"

[services."api.worker"]
command = "serve-worker"
listeners = ["events"]

[services."api.worker".generated.runtime]
source = "runtime.json"
"#,
    )
    .expect("parse service-reference resolution config");
    let services = config
        .services
        .iter()
        .map(|(name, service)| (name.as_str(), service))
        .collect::<Vec<_>>();
    let legacy = resolve_service_reference("api.listeners.worker.port", services.iter().copied())
        .expect("declared first-dot listener reference remains stable");
    assert_eq!(
        legacy,
        ServiceReference {
            service_name: "api".to_owned(),
            field: "listeners.worker.port".to_owned(),
        }
    );
    let legacy_primary = resolve_service_reference("api.port", services.iter().copied())
        .expect("a configured exact name cannot hide a valid legacy field");
    assert_eq!(
        legacy_primary,
        ServiceReference {
            service_name: "api".to_owned(),
            field: "port".to_owned(),
        }
    );

    for (body, expected_field) in [
        ("api.worker.port", "port"),
        ("api.worker.listeners.events.port", "listeners.events.port"),
        (
            "api.worker.generated.runtime.path",
            "generated.runtime.path",
        ),
        ("api.worker.password", "password"),
    ] {
        let reference = resolve_service_reference(
            body,
            std::iter::once((
                "api.worker",
                config
                    .services
                    .get("api.worker")
                    .expect("dotted service config"),
            )),
        )
        .expect("unique dotted service reference");
        assert_eq!(reference.service_name, "api.worker");
        assert_eq!(reference.field, expected_field);
    }

    let unknown = resolve_service_reference("missing.url", services.iter().copied())
        .expect("unknown service remains available for declarative diagnostics");
    assert_eq!(unknown.service_name, "missing");
    assert_eq!(unknown.field, "url");
    let missing_field = resolve_service_reference("api.worker", services.iter().copied())
        .expect_err("an exact dotted service still requires a field");
    assert!(missing_field.to_string().contains("is missing its field"));
}

#[test]
fn service_reference_resolution_uses_declared_fields_and_rejects_genuine_ambiguity() {
    let exact_config: LocaldConfig = toml::from_str(
        r#"
[project]
name = "exact-reference"

[services.api]
command = "serve-api"

[services."api.listeners.chat"]
command = "serve-chat"
"#,
    )
    .expect("parse exact dotted reference config");
    let exact = resolve_service_reference(
        "api.listeners.chat.port",
        exact_config
            .services
            .iter()
            .map(|(name, service)| (name.as_str(), service)),
    )
    .expect("undeclared legacy listener cannot hide an exact dotted service");
    assert_eq!(exact.service_name, "api.listeners.chat");
    assert_eq!(exact.field, "port");

    let portless_config: LocaldConfig = toml::from_str(
        r#"
[project]
name = "portless-reference"

[services."api.worker"]
type = "worker"
command = "serve-worker"
listeners = ["chat"]

[services."api.worker.listeners.chat"]
type = "worker"
command = "serve-chat-worker"
"#,
    )
    .expect("parse portless dotted reference config");
    let listener = resolve_service_reference(
        "api.worker.listeners.chat.port",
        portless_config
            .services
            .iter()
            .map(|(name, service)| (name.as_str(), service)),
    )
    .expect("a portless exact service cannot make the declared listener ambiguous");
    assert_eq!(listener.service_name, "api.worker");
    assert_eq!(listener.field, "listeners.chat.port");

    let ambiguous_config: LocaldConfig = toml::from_str(
        r#"
[project]
name = "ambiguous-reference"

[services."api.worker"]
command = "serve-worker"
listeners = ["chat"]

[services."api.worker.listeners.chat"]
command = "serve-chat"
"#,
    )
    .expect("parse ambiguous dotted reference config");
    let error = resolve_service_reference(
        "api.worker.listeners.chat.port",
        ambiguous_config
            .services
            .iter()
            .map(|(name, service)| (name.as_str(), service)),
    )
    .expect_err("two recognized exact service boundaries are ambiguous");
    let message = error.to_string();
    assert!(message.contains("is ambiguous"));
    assert!(message.contains("`api.worker`"));
    assert!(message.contains("`api.worker.listeners.chat`"));
}

#[test]
fn service_reference_validation_rejects_missing_services_and_fields() {
    let config: LocaldConfig = toml::from_str(
        r#"
[project]
name = "app"

[services.db]
type = "postgres"

[services.web]
type = "worker"
command = "run-web"
depends_on = ["db"]
"#,
    )
    .expect("parse test config");

    let missing = HashMap::from([(
        "DATABASE_URL".to_owned(),
        "${services.missing.url}".to_owned(),
    )]);
    let error = ConfigLoader::validate_env_references(&missing, &config, "web")
        .expect_err("missing service reference must fail");
    assert!(error.to_string().contains("unknown service `missing`"));

    let unknown_field = HashMap::from([(
        "DATABASE_URL".to_owned(),
        "${services.db.password}".to_owned(),
    )]);
    let error = ConfigLoader::validate_env_references(&unknown_field, &config, "web")
        .expect_err("unknown service field must fail");
    assert!(error.to_string().contains("unknown field `password`"));
}

#[test]
fn published_services_expose_only_semantic_origin_interpolation() {
    let config: LocaldConfig = toml::from_str(
        r#"
[project]
name = "app"

[services.workbench]
type = "published"
domains = ["workbench"]

[services.web]
command = "serve"
"#,
    )
    .expect("parse published interpolation config");

    let origin = HashMap::from([(
        "WORKBENCH_ORIGIN".to_owned(),
        "${services.workbench.origin}".to_owned(),
    )]);
    ConfigLoader::validate_env_references(&origin, &config, "web")
        .expect("published semantic origin does not create a runtime dependency");

    for field in ["port", "host", "url", "listeners.hmr.port"] {
        let env = HashMap::from([(
            "PRIVATE_ENDPOINT".to_owned(),
            format!("${{services.workbench.{field}}}"),
        )]);
        let error = ConfigLoader::validate_env_references(&env, &config, "web")
            .expect_err("published private runtime interpolation must fail");
        assert!(
            error
                .to_string()
                .contains("published services expose only their stable semantic `origin`"),
            "unexpected error for {field}: {error}"
        );
    }
}

#[test]
fn startup_order_rejects_dependency_edges_to_published_services() {
    let config: LocaldConfig = toml::from_str(
        r#"
[project]
name = "app"

[services.workbench]
type = "published"

[services.web]
command = "serve"
depends_on = ["workbench"]
"#,
    )
    .expect("parse dependency candidate");

    let error = ConfigLoader::resolve_startup_order(&config)
        .expect_err("managed service must not depend on published service");
    assert!(
        error
            .to_string()
            .contains("dependency edges involving published")
    );
}

#[test]
fn service_name_validation_reserves_only_the_reference_closing_delimiter() {
    let invalid: LocaldConfig = toml::from_str(
        r#"
[project]
name = "invalid-service-name"

[services."api}worker"]
command = "serve"
"#,
    )
    .expect("quoted service name remains valid TOML");
    let error = ConfigLoader::validate_service_names(&invalid)
        .expect_err("reference closing delimiter must be reserved");
    let message = error.to_string();
    assert!(message.contains("service `api}worker` has an invalid name"));
    assert!(message.contains("reserved as the closing delimiter"));
    assert!(message.contains("rename the service to omit `}`"));

    let valid: LocaldConfig = toml::from_str(
        r#"
[project]
name = "valid-service-names"

[services."api.worker"]
command = "serve-dotted"

[services."worker:blue"]
command = "serve-colon"
"#,
    )
    .expect("parse accepted service names");
    ConfigLoader::validate_service_names(&valid)
        .expect("dots, colons, and other existing service-name characters remain valid");
}

#[tokio::test]
async fn dotted_service_references_validate_and_resolve_exact_names() {
    let config: LocaldConfig = toml::from_str(
        r#"
[project]
name = "app"

[services."api.worker"]
command = "serve"
listeners = ["events"]

[services."api.worker".generated.runtime]
source = "config/runtime.json"

[services."api.worker".env]
PRIMARY = "${services.api.worker.port}"
EVENTS = "${services.api.worker.listeners.events.port}"
RUNTIME = "${services.api.worker.generated.runtime.path}"
"#,
    )
    .expect("parse dotted service config");
    crate::generated_files::validate_declarations(&config)
        .expect("dotted owner has valid generated declarations");
    ConfigLoader::validate_env_references(
        config.services["api.worker"].env(),
        &config,
        "api.worker",
    )
    .expect("dotted owner references resolve declaratively");

    let calls = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
    let resolved = ConfigLoader::resolve_env(config.services["api.worker"].env(), &config, {
        let calls = std::sync::Arc::clone(&calls);
        move |service, field| {
            let calls = std::sync::Arc::clone(&calls);
            async move {
                calls
                    .lock()
                    .expect("record dotted service lookup")
                    .push((service, field.clone()));
                let value = match field.as_str() {
                    "port" => "4100",
                    "listeners.events.port" => "4200",
                    "generated.runtime.path" => "/tmp/runtime.json",
                    other => anyhow::bail!("unexpected dotted service field {other}"),
                };
                Ok(value.to_owned())
            }
        }
    })
    .await
    .expect("resolve dotted service environment");
    assert_eq!(resolved["PRIMARY"], "4100");
    assert_eq!(resolved["EVENTS"], "4200");
    assert_eq!(resolved["RUNTIME"], "/tmp/runtime.json");
    assert!(
        calls
            .lock()
            .expect("read dotted service lookups")
            .iter()
            .all(|(service, _)| service == "app:api.worker")
    );
}

#[test]
fn service_reference_validation_accepts_runtime_fields_and_rejects_worker_urls() {
    let config: LocaldConfig = toml::from_str(
        r#"
[project]
name = "app"

[services.db]
type = "postgres"

[services.jobs]
type = "worker"
command = "run-jobs"

[services.web]
type = "worker"
command = "run-web"
depends_on = ["db", "jobs"]
"#,
    )
    .expect("parse test config");

    let valid = HashMap::from([(
        "DATABASE_URL".to_owned(),
        "${services.db.url}@${services.db.host}:${services.db.port}".to_owned(),
    )]);
    ConfigLoader::validate_env_references(&valid, &config, "web")
        .expect("supported runtime fields are valid");

    let worker_url = HashMap::from([("JOBS_URL".to_owned(), "${services.jobs.url}".to_owned())]);
    let error = ConfigLoader::validate_env_references(&worker_url, &config, "web")
        .expect_err("worker URL must fail before ownership publication");
    assert!(error.to_string().contains("worker services have no url"));

    let self_reference =
        HashMap::from([("SELF_URL".to_owned(), "${services.web.host}".to_owned())]);
    let error = ConfigLoader::validate_env_references(&self_reference, &config, "web")
        .expect_err("self-reference must fail before ownership publication");
    assert!(
        error
            .to_string()
            .contains("self-service interpolation supports")
    );
}

#[test]
fn named_listener_validation_accepts_owner_references_and_rejects_leaks() {
    let config: LocaldConfig = toml::from_str(
        r#"
[project]
name = "app"

[services.web]
command = "serve"
listeners = ["chat", "hmr-control"]

[services.worker]
type = "worker"
command = "work"
depends_on = ["web"]
"#,
    )
    .expect("parse named listener config");
    ConfigLoader::validate_listener_declarations(&config).expect("valid listener declarations");

    let owner_env = HashMap::from([
        ("PRIMARY_PORT".to_owned(), "${services.web.port}".to_owned()),
        (
            "CHAT_PORT".to_owned(),
            "${services.web.listeners.chat.port}".to_owned(),
        ),
        (
            "HMR_PORT".to_owned(),
            "${services.web.listeners.hmr-control.port}".to_owned(),
        ),
    ]);
    ConfigLoader::validate_env_references(&owner_env, &config, "web")
        .expect("own primary and listener ports are valid");

    let leaked = HashMap::from([(
        "CHAT_PORT".to_owned(),
        "${services.web.listeners.chat.port}".to_owned(),
    )]);
    let error = ConfigLoader::validate_env_references(&leaked, &config, "worker")
        .expect_err("another service cannot inspect a private listener");
    assert!(
        error
            .to_string()
            .contains("visible only to their owning service")
    );

    let unknown = HashMap::from([(
        "UNKNOWN_PORT".to_owned(),
        "${services.web.listeners.missing.port}".to_owned(),
    )]);
    let error = ConfigLoader::validate_env_references(&unknown, &config, "web")
        .expect_err("undeclared listener must fail");
    assert!(error.to_string().contains("unknown listener `missing`"));
}

#[test]
fn named_listener_declarations_reject_invalid_duplicate_and_unsupported_entries() {
    let invalid: LocaldConfig = toml::from_str(
        r#"
[project]
name = "app"

[services.web]
command = "serve"
listeners = [".chat"]
"#,
    )
    .expect("parse invalid listener config structurally");
    let error = ConfigLoader::validate_listener_declarations(&invalid)
        .expect_err("invalid listener name must fail");
    assert!(error.to_string().contains("listener `.chat` is invalid"));

    let duplicate: LocaldConfig = toml::from_str(
        r#"
[project]
name = "app"

[services.web]
command = "serve"
listeners = ["chat", "chat"]
"#,
    )
    .expect("parse duplicate listener config structurally");
    let error = ConfigLoader::validate_listener_declarations(&duplicate)
        .expect_err("duplicate listener must fail");
    assert!(error.to_string().contains("duplicate listener `chat`"));

    let unsupported: LocaldConfig = toml::from_str(
        r#"
[project]
name = "app"

[services.db]
type = "postgres"
listeners = ["wire"]
"#,
    )
    .expect("parse unsupported listener config structurally");
    let error = ConfigLoader::validate_listener_declarations(&unsupported)
        .expect_err("managed database listener declaration must fail");
    assert!(error.to_string().contains("only exec and worker"));
}

#[test]
fn generated_file_validation_accepts_owner_paths_and_rejects_private_leaks() {
    let config: LocaldConfig = toml::from_str(
        r#"
[project]
name = "app"

[services.web]
command = "serve"
listeners = ["chat"]

[services.web.generated.microfrontends]
source = "chat/microfrontends.jsonc"

[services.web.generated.microfrontends.replace]
"/applications/chat/development/local" = "${services.web.listeners.chat.port}"
"/options/localProxyPort" = "${services.web.port}"

[services.web.env]
MICROFRONTENDS_CONFIG = "${services.web.generated.microfrontends.path}"

[services.worker]
type = "worker"
command = "work"
"#,
    )
    .expect("parse generated file config");
    crate::generated_files::validate_declarations(&config).expect("valid generated declarations");
    ConfigLoader::validate_env_references(config.services["web"].env(), &config, "web")
        .expect("own generated path is private and valid");

    let leaked = HashMap::from([(
        "CONFIG".to_owned(),
        "${services.web.generated.microfrontends.path}".to_owned(),
    )]);
    let error = ConfigLoader::validate_env_references(&leaked, &config, "worker")
        .expect_err("another service cannot inspect a generated path");
    assert!(
        error
            .to_string()
            .contains("visible only to their owning service")
    );
}

#[test]
fn generated_file_validation_rejects_cross_service_and_unsupported_owners() {
    let cross_service: LocaldConfig = toml::from_str(
        r#"
[project]
name = "app"

[services.web]
command = "serve"

[services.worker]
type = "worker"
command = "work"

[services.worker.generated.runtime]
source = "runtime.json"

[services.worker.generated.runtime.replace]
"/port" = "${services.web.port}"
"#,
    )
    .expect("parse cross-service generated config");
    let error = crate::generated_files::validate_declarations(&cross_service)
        .expect_err("cross-service generated replacement must fail");
    assert!(error.to_string().contains("owning service"));

    let worker_primary: LocaldConfig = toml::from_str(
        r#"
[project]
name = "app"

[services.worker]
type = "worker"
command = "work"

[services.worker.generated.runtime]
source = "runtime.json"

[services.worker.generated.runtime.replace]
"/port" = "${services.worker.port}"
"#,
    )
    .expect("parse worker primary-port generated config");
    let error = crate::generated_files::validate_declarations(&worker_primary)
        .expect_err("worker primary port must fail declaratively");
    assert!(
        error
            .to_string()
            .contains("worker has no configured or probe-assigned primary port")
    );

    let portful_worker: LocaldConfig = toml::from_str(
        r#"
[project]
name = "app"

[services.worker]
type = "worker"
command = "work"
port = 3000

[services.worker.generated.runtime]
source = "runtime.json"

[services.worker.generated.runtime.replace]
"/port" = "${services.worker.port}"
"#,
    )
    .expect("parse portful worker generated config");
    crate::generated_files::validate_declarations(&portful_worker)
        .expect("configured worker primary port is available to its generated file");

    for probe in ["http", "tcp"] {
        let probe_worker: LocaldConfig = toml::from_str(&format!(
            r#"
[project]
name = "app"

[services.worker]
type = "worker"
command = "work"
health_check = {{ type = "{probe}" }}

[services.worker.generated.runtime]
source = "runtime.json"

[services.worker.generated.runtime.replace]
"/port" = "${{services.worker.port}}"
"#
        ))
        .expect("parse probe-backed worker generated config");
        crate::generated_files::validate_declarations(&probe_worker)
            .expect("probe-assigned worker primary port is available to its generated file");
    }

    let unsupported: LocaldConfig = toml::from_str(
        r#"
[project]
name = "app"

[services.database]
type = "postgres"

[services.database.generated.runtime]
source = "runtime.json"
"#,
    )
    .expect("parse unsupported generated owner");
    let error = crate::generated_files::validate_declarations(&unsupported)
        .expect_err("postgres cannot own generated files");
    assert!(error.to_string().contains("only host exec and worker"));

    for service in [
        r#"
[services.web]
command = "serve"

[services.web.build]
builder = "builder"

[services.web.generated.runtime]
source = "runtime.json"
"#,
        r#"
[services.web]
type = "exec"
command = "serve"

[services.web.build]
builder = "builder"

[services.web.generated.runtime]
source = "runtime.json"
"#,
    ] {
        let built: LocaldConfig = toml::from_str(&format!(
            r#"
[project]
name = "app"
{service}
"#
        ))
        .expect("parse build-enabled generated owner");
        let error = crate::generated_files::validate_declarations(&built)
            .expect_err("build-enabled exec cannot consume a host generated path");
        assert!(
            error
                .to_string()
                .contains("explicit container mount contract")
        );
    }
}

#[test]
fn semantic_origins_allow_self_and_cross_service_references_without_dependencies() {
    let config: LocaldConfig = toml::from_str(
        r#"
[project]
name = "v0"

[services.web]
command = "web"
domains = ["@"]

[services.frame]
command = "frame"
domains = ["frame", "*.frame"]
"#,
    )
    .expect("parse service domains");
    let web_env = HashMap::from([
        (
            "MAIN_ORIGIN".to_owned(),
            "${services.web.origin}".to_owned(),
        ),
        (
            "FRAME_ORIGIN".to_owned(),
            "${services.frame.origin}".to_owned(),
        ),
    ]);

    ConfigLoader::validate_env_references(&web_env, &config, "web")
        .expect("semantic origins do not create runtime dependency edges");
}

#[test]
fn semantic_origin_requires_an_exact_routable_domain() {
    let config: LocaldConfig = toml::from_str(
        r#"
[project]
name = "app"

[services.web]
command = "web"
domains = ["*.preview"]

[services.worker]
type = "worker"
command = "worker"

[services.database]
type = "postgres"
"#,
    )
    .expect("parse services");

    let wildcard_only = HashMap::from([("ORIGIN".to_owned(), "${services.web.origin}".to_owned())]);
    let error = ConfigLoader::validate_env_references(&wildcard_only, &config, "worker")
        .expect_err("wildcard-only services have no canonical origin");
    assert!(error.to_string().contains("declares no exact domain"));

    let bare_wildcard_config: LocaldConfig = toml::from_str(
        r#"
[project]
name = "app"

[services.hub]
command = "hub"
domains = ["*"]

[services.worker]
type = "worker"
command = "worker"
"#,
    )
    .expect("parse bare wildcard service");
    let bare_wildcard_origin =
        HashMap::from([("ORIGIN".to_owned(), "${services.hub.origin}".to_owned())]);
    let error = ConfigLoader::validate_env_references(
        &bare_wildcard_origin,
        &bare_wildcard_config,
        "worker",
    )
    .expect_err("bare wildcard-only services have no canonical origin");
    assert!(error.to_string().contains("declares no exact domain"));

    let worker_origin =
        HashMap::from([("ORIGIN".to_owned(), "${services.worker.origin}".to_owned())]);
    let error = ConfigLoader::validate_env_references(&worker_origin, &config, "web")
        .expect_err("workers have no routable origin");
    assert!(error.to_string().contains("no routable HTTP origin"));

    let postgres_origin = HashMap::from([(
        "ORIGIN".to_owned(),
        "${services.database.origin}".to_owned(),
    )]);
    let error = ConfigLoader::validate_env_references(&postgres_origin, &config, "web")
        .expect_err("databases have no HTTP origin");
    assert!(error.to_string().contains("no routable HTTP origin"));
}

#[test]
fn layered_exec_config_can_preserve_or_clear_domain_claims() {
    let mut base: LocaldConfig = toml::from_str(
        r#"
[project]
name = "app"

[services.web]
command = "base"
domains = ["@", "*.preview"]
"#,
    )
    .expect("parse base config");
    let preserve: LocaldConfig = toml::from_str(
        r#"
[project]
name = "app"

[services.web]
command = "preserve"
"#,
    )
    .expect("parse preserving override");
    ConfigLoader::merge_service_configs(&mut base.services, &preserve.services);
    assert_eq!(
        base.services["web"].domains(),
        Some(&["@".to_owned(), "*.preview".to_owned()] as &[String])
    );

    let clear: LocaldConfig = toml::from_str(
        r#"
[project]
name = "app"

[services.web]
domains = []
"#,
    )
    .expect("parse clearing override");
    ConfigLoader::merge_service_configs(&mut base.services, &clear.services);
    assert_eq!(base.services["web"].domains(), Some(&[] as &[String]));
}

#[test]
fn layered_exec_config_preserves_or_replaces_named_listeners() {
    let mut base: LocaldConfig = toml::from_str(
        r#"
[project]
name = "app"

[services.web]
command = "base"
listeners = ["upstream"]
"#,
    )
    .expect("parse base config");
    let preserve: LocaldConfig = toml::from_str(
        r#"
[project]
name = "app"

[services.web]
command = "preserve"
"#,
    )
    .expect("parse preserving override");
    ConfigLoader::merge_service_configs(&mut base.services, &preserve.services);
    assert_eq!(base.services["web"].listeners(), &["upstream"]);

    let replace: LocaldConfig = toml::from_str(
        r#"
[project]
name = "app"

[services.web]
listeners = ["chat", "events"]
"#,
    )
    .expect("parse replacing override");
    ConfigLoader::merge_service_configs(&mut base.services, &replace.services);
    assert_eq!(base.services["web"].listeners(), &["chat", "events"]);
}

#[test]
fn layered_exec_config_unions_generated_files_and_replaces_named_declarations() {
    let mut base: LocaldConfig = toml::from_str(
        r#"
[project]
name = "app"

[services.web]
command = "base"

[services.web.generated.shared]
source = "base.json"

[services.web.generated.base_only]
source = "base-only.json"
"#,
    )
    .expect("parse base generated config");
    let override_config: LocaldConfig = toml::from_str(
        r#"
[project]
name = "app"

[services.web]
command = "override"

[services.web.generated.shared]
source = "override.jsonc"

[services.web.generated.override_only]
source = "override-only.json"
"#,
    )
    .expect("parse generated override");

    ConfigLoader::merge_service_configs(&mut base.services, &override_config.services);
    let generated = base.services["web"].generated();
    assert_eq!(generated["shared"].source, "override.jsonc");
    assert_eq!(generated["base_only"].source, "base-only.json");
    assert_eq!(generated["override_only"].source, "override-only.json");
}

#[tokio::test]
async fn service_provenance_comes_from_project_config_path() {
    let dir = tempfile::tempdir().expect("tempdir");
    let config_path = dir.path().join("locald.toml");

    let toml = r#"
[project]
name = "app"

[services.web]
command = "npm start"
workdir = "frontend"
port = 3000
depends_on = ["db"]

[services.db]
type = "postgres"
version = "15"
"#;

    tokio::fs::write(&config_path, toml)
        .await
        .expect("write locald.toml");

    let loader = ConfigLoader {
        global: GlobalConfig::default(),
        global_path: PathBuf::new(),
    };

    let report = loader
        .load_service_provenance_report(&dir.path().to_path_buf())
        .await
        .expect("service provenance report");

    let web = report.services.get("web").expect("web service present");
    assert_eq!(
        web.command.as_ref().map(|f| f.value.as_str()),
        Some("npm start")
    );
    assert_eq!(
        web.workdir.as_ref().map(|f| f.value.as_str()),
        Some("frontend")
    );
    assert_eq!(web.port.as_ref().map(|f| f.value), Some(3000));
    let depends_on: Option<Vec<&str>> = web
        .depends_on
        .as_ref()
        .map(|f| f.value.iter().map(String::as_str).collect());
    assert_eq!(depends_on, Some(vec!["db"]));
    assert_eq!(web.command.as_ref().map(|f| &f.source), Some(&config_path));
    assert_eq!(web.workdir.as_ref().map(|f| &f.source), Some(&config_path));
    assert_eq!(web.port.as_ref().map(|f| &f.source), Some(&config_path));
    assert_eq!(
        web.depends_on.as_ref().map(|f| &f.source),
        Some(&config_path)
    );

    let db = report.services.get("db").expect("db service present");
    assert!(db.command.is_none());
    assert!(db.workdir.is_none());
    assert!(db.port.is_none());
    assert!(db.depends_on.is_none());
}

#[tokio::test]
async fn service_provenance_cascades_correctly() {
    let dir = tempfile::tempdir().expect("tempdir");
    let root = dir.path();

    // Create .git directory to mark workspace root
    tokio::fs::create_dir(root.join(".git"))
        .await
        .expect("create .git");

    // Workspace config
    let workspace_path = root.join("locald.workspace.toml");
    let workspace_toml = r#"
[services.web]
command = "npm run dev"
port = 3000
"#;
    tokio::fs::write(&workspace_path, workspace_toml)
        .await
        .expect("write workspace");

    // Project config (subdirectory)
    let project_dir = root.join("app");
    tokio::fs::create_dir(&project_dir)
        .await
        .expect("create project dir");
    let project_path = project_dir.join("locald.toml");
    let project_toml = r#"
[project]
name = "app"

[services.web]
port = 4000
"#;
    tokio::fs::write(&project_path, project_toml)
        .await
        .expect("write project");

    let loader = ConfigLoader {
        global: GlobalConfig::default(),
        global_path: PathBuf::new(),
    };

    // Load config
    let (config, _) = ConfigLoader::load_project_config(&project_dir)
        .await
        .expect("load config");
    let web = config.services.get("web").expect("web service");

    // Check merged values
    // Command from workspace
    assert_eq!(
        ConfigLoader::service_command(web),
        Some("npm run dev".to_string())
    );
    // Port from project (override)
    assert_eq!(web.port(), Some(4000));

    // Check provenance
    let report = loader
        .load_service_provenance_report(&project_dir)
        .await
        .expect("provenance");
    let web_prov = report.services.get("web").expect("web provenance");

    assert_eq!(
        web_prov.command.as_ref().map(|f| f.value.as_str()),
        Some("npm run dev")
    );
    assert_eq!(
        web_prov.command.as_ref().map(|f| &f.source),
        Some(&workspace_path)
    );

    assert_eq!(web_prov.port.as_ref().map(|f| f.value), Some(4000));
    assert_eq!(
        web_prov.port.as_ref().map(|f| &f.source),
        Some(&project_path)
    );
}
