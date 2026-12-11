use super::os_fs::*;
use super::projection::*;
use super::recovery::*;
use super::template::*;
use super::types::*;
use super::write_probe::*;
use super::*;
use cap_std::ambient_authority;
use cap_std::fs::{Dir, OpenOptions};
use locald_core::config::{
    CommonServiceConfig, ExecServiceConfig, GeneratedFileConfig, LocaldConfig, TypedServiceConfig,
};
use locald_core::service::{ListenerName, ServiceName, ServiceRuntimeBindings};
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, BTreeSet};
use std::ffi::OsString;
use tempfile::tempdir;

fn service_config(source: &str, replacements: BTreeMap<String, Value>) -> ServiceConfig {
    ServiceConfig::Typed(TypedServiceConfig::Exec(ExecServiceConfig {
        common: CommonServiceConfig {
            listeners: vec!["chat".to_owned()],
            generated: BTreeMap::from([(
                "microfrontends".to_owned(),
                GeneratedFileConfig {
                    source: source.to_owned(),
                    project_path: None,
                    replace: replacements,
                },
            )]),
            ..CommonServiceConfig::default()
        },
        command: Some("true".to_owned()),
        ..ExecServiceConfig::default()
    }))
}

fn projected_service_config(
    source: &str,
    project_path: &str,
    replacements: BTreeMap<String, Value>,
) -> ServiceConfig {
    ServiceConfig::Typed(TypedServiceConfig::Exec(ExecServiceConfig {
        common: CommonServiceConfig {
            listeners: vec!["chat".to_owned()],
            generated: BTreeMap::from([(
                "microfrontends".to_owned(),
                GeneratedFileConfig {
                    source: source.to_owned(),
                    project_path: Some(project_path.to_owned()),
                    replace: replacements,
                },
            )]),
            ..CommonServiceConfig::default()
        },
        command: Some("true".to_owned()),
        ..ExecServiceConfig::default()
    }))
}

fn key() -> ServiceKey {
    key_for("00000000-0000-4000-8000-000000000001")
}

fn key_for(instance: &str) -> ServiceKey {
    ServiceKey::new(
        instance.parse().expect("valid instance"),
        ServiceName::new("web"),
    )
}

fn bindings() -> ServiceRuntimeBindings {
    ServiceRuntimeBindings::new(
        Some(4100),
        BTreeMap::from([(ListenerName::new("chat"), 4200)]),
    )
}

#[tokio::test]
async fn materializes_jsonc_with_typed_existing_path_replacements() {
    let root = tempdir().expect("create project root");
    tokio::fs::write(
        root.path().join("microfrontends.jsonc"),
        r#"{
            // local proxy
            "options": { "localProxyPort": 3000, },
            "applications": { "chat": { "development": { "local": 3002 } } },
            "label": "",
            "combined": "",
            "metadata": null,
        }"#,
    )
    .await
    .expect("write source");
    let config = service_config(
        "microfrontends.jsonc",
        BTreeMap::from([
            (
                "/options/localProxyPort".to_owned(),
                Value::String("${services.web.port}".to_owned()),
            ),
            (
                "/applications/chat/development/local".to_owned(),
                Value::String("${services.web.listeners.chat.port}".to_owned()),
            ),
            (
                "/label".to_owned(),
                Value::String("chat-${services.web.listeners.chat.port}".to_owned()),
            ),
            (
                "/combined".to_owned(),
                Value::String(
                    "${services.web.port}:${services.web.listeners.chat.port}".to_owned(),
                ),
            ),
            (
                "/metadata".to_owned(),
                serde_json::json!({
                    "primary": "${services.web.port}",
                    "listener": "${services.web.listeners.chat.port}"
                }),
            ),
        ]),
    );

    let generated = materialize(
        &root.path().join("data"),
        root.path(),
        &key(),
        &config,
        &bindings(),
    )
    .await
    .expect("materialize")
    .expect("generated set");
    let output =
        tokio::fs::read_to_string(generated.path("microfrontends").expect("generated path"))
            .await
            .expect("read output");
    let value: Value = serde_json::from_str(&output).expect("valid output JSON");
    assert_eq!(
        value.pointer("/options/localProxyPort"),
        Some(&Value::from(4100))
    );
    assert_eq!(
        value.pointer("/applications/chat/development/local"),
        Some(&Value::from(4200))
    );
    assert_eq!(value.pointer("/label"), Some(&Value::from("chat-4200")));
    assert_eq!(value.pointer("/combined"), Some(&Value::from("4100:4200")));
    assert_eq!(value.pointer("/metadata/primary"), Some(&Value::from(4100)));
    assert_eq!(
        value.pointer("/metadata/listener"),
        Some(&Value::from(4200))
    );
    assert!(output.ends_with('\n'));
    generated.cleanup().await.expect("clean generation");
}

#[tokio::test]
async fn preparation_rejects_a_source_symlink_to_its_owned_projection() {
    let root = tempdir().expect("create source-alias root");
    tokio::fs::write(root.path().join("source.json"), r#"{"value":1}"#)
        .await
        .expect("write source");
    let config = projected_service_config("source.json", "runtime.locald.json", BTreeMap::new());
    let generated = materialize(
        &root.path().join("data"),
        root.path(),
        &key(),
        &config,
        &bindings(),
    )
    .await
    .expect("materialize projection")
    .expect("generated set");
    #[cfg(unix)]
    std::os::unix::fs::symlink("runtime.locald.json", root.path().join("alias.json"))
        .expect("alias owned projection");
    #[cfg(not(unix))]
    std::fs::hard_link(
        root.path().join("runtime.locald.json"),
        root.path().join("alias.json"),
    )
    .expect("alias owned projection");
    for target in ["runtime.locald.json", "replacement.locald.json"] {
        let aliased = projected_service_config("alias.json", target, BTreeMap::new());
        let error = prepare(root.path(), &key(), &aliased, Some(&generated))
            .await
            .expect_err("projection output cannot become its own or a successor's source");
        assert!(format!("{error:#}").contains("source resolves to a currently owned projection"));
    }
    assert!(
        generated.projections_match().await,
        "rejected preparation preserves active output"
    );
    generated.cleanup().await.expect("clean fixture projection");
}

#[tokio::test]
async fn projects_private_generation_with_typed_replacements_and_exact_cleanup() {
    let root = tempdir().expect("create project root");
    tokio::fs::create_dir(root.path().join("chat"))
        .await
        .expect("create package root");
    tokio::fs::write(
        root.path().join("chat/source.jsonc"),
        r#"{"proxy":3000,"chat":3001}"#,
    )
    .await
    .expect("write source");
    let config = projected_service_config(
        "chat/source.jsonc",
        "chat/.microfrontends.locald.json",
        BTreeMap::from([
            (
                "/proxy".to_owned(),
                Value::String("${services.web.port}".to_owned()),
            ),
            (
                "/chat".to_owned(),
                Value::String("${services.web.listeners.chat.port}".to_owned()),
            ),
        ]),
    );
    let data_dir = root.path().join("data");
    let generated = materialize(&data_dir, root.path(), &key(), &config, &bindings())
        .await
        .expect("materialize projection")
        .expect("generated set");
    let canonical = generated.path("microfrontends").expect("canonical path");
    let projected = root.path().join("chat/.microfrontends.locald.json");
    assert_ne!(canonical, projected);
    let canonical_bytes = tokio::fs::read(canonical).await.expect("read canonical");
    assert_eq!(
        tokio::fs::read(&projected).await.expect("read projection"),
        canonical_bytes
    );
    let value: Value = serde_json::from_slice(&canonical_bytes).expect("valid JSON");
    assert_eq!(value["proxy"], 4100);
    assert_eq!(value["chat"], 4200);
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt as _;
        use std::os::unix::fs::PermissionsExt;
        let canonical_metadata = tokio::fs::metadata(canonical)
            .await
            .expect("canonical metadata");
        let projected_metadata = tokio::fs::metadata(&projected)
            .await
            .expect("projection metadata");
        assert_ne!(
            (canonical_metadata.dev(), canonical_metadata.ino()),
            (projected_metadata.dev(), projected_metadata.ino()),
            "the package projection cannot mutate the private canonical file in place"
        );
        assert_eq!(projected_metadata.permissions().mode() & 0o777, 0o600);
    }
    tokio::fs::write(&projected, b"project-side mutation")
        .await
        .expect("mutate projection in place");
    assert_eq!(
        tokio::fs::read(canonical).await.expect("reread canonical"),
        canonical_bytes,
        "project-side mutation cannot alter private canonical authority"
    );
    tokio::fs::write(&projected, &canonical_bytes)
        .await
        .expect("restore projection fixture");
    generated.cleanup().await.expect("clean generation");
    assert!(!projected.exists());
}

async fn projection_intent_fixture(
    root: &Path,
) -> (
    PathBuf,
    PathBuf,
    String,
    Vec<ProjectionOwnership>,
    RenderedGeneration,
) {
    tokio::fs::create_dir(root.join("chat"))
        .await
        .expect("create package root");
    tokio::fs::write(root.join("source.json"), r#"{"port":1}"#)
        .await
        .expect("write source");
    let config = projected_service_config(
        "source.json",
        "chat/runtime.locald.json",
        BTreeMap::from([(
            "/port".to_owned(),
            Value::String("${services.web.port}".to_owned()),
        )]),
    );
    let prepared = prepare(root, &key(), &config, None)
        .await
        .expect("prepare")
        .expect("prepared generated set");
    let data_dir = root.join("data");
    let service_root = prepare_service_root(&data_dir, &key())
        .await
        .expect("prepare service root");
    let generation = uuid::Uuid::new_v4().to_string();
    let staging_dir = service_root.join(format!(".staging-{generation}"));
    create_private_directory(&staging_dir, false)
        .await
        .expect("create staging directory");
    let rendered = render_generation(&key(), &bindings(), &prepared, &staging_dir)
        .await
        .expect("render private generation");
    let quarantine_root = service_root.join(".projection-quarantine");
    create_private_directory(&quarantine_root, true)
        .await
        .expect("create private quarantine");
    let quarantine_identity = projection_file_identity_from_std(
        &tokio::fs::symlink_metadata(&quarantine_root)
            .await
            .expect("quarantine metadata"),
    );
    let projections = plan_projection_files(&staging_dir, &generation, &prepared, &rendered)
        .expect("plan projections")
        .into_iter()
        .map(|planned| planned.with_quarantine(&quarantine_root, &quarantine_identity))
        .collect::<Vec<_>>();
    write_projection_manifest(
        &staging_dir,
        &ProjectionManifest {
            version: PROJECTION_MANIFEST_VERSION,
            generation: generation.clone(),
            projections: projections.clone(),
        },
    )
    .await
    .expect("persist ownership intent");
    sync_directory(&staging_dir).await.expect("sync intent");
    sync_directory(&service_root)
        .await
        .expect("sync staging entry");
    (data_dir, staging_dir, generation, projections, rendered)
}

#[tokio::test]
async fn projection_manifest_publication_is_atomic() {
    let root = tempdir().expect("create manifest publication root");
    let staging_dir = root.path().join("staging");
    tokio::fs::create_dir(&staging_dir)
        .await
        .expect("create manifest staging directory");
    let manifest = ProjectionManifest {
        version: PROJECTION_MANIFEST_VERSION,
        generation: "generation".to_owned(),
        projections: Vec::new(),
    };

    let error = write_projection_manifest_with_hook(&staging_dir, &manifest, || {
        anyhow::bail!("injected crash before manifest publication")
    })
    .await
    .expect_err("injected prepublication failure");
    assert!(format!("{error:#}").contains("injected crash"));
    assert!(!staging_dir.join(PROJECTION_MANIFEST_NAME).exists());
    assert!(
        std::fs::read_dir(&staging_dir)
            .expect("read staging directory")
            .next()
            .is_none(),
        "failed publication removes its private temporary manifest"
    );

    write_projection_manifest(&staging_dir, &manifest)
        .await
        .expect("publish manifest atomically");
    let bytes = tokio::fs::read(staging_dir.join(PROJECTION_MANIFEST_NAME))
        .await
        .expect("read published manifest");
    assert_eq!(
        serde_json::from_slice::<ProjectionManifest>(&bytes).expect("parse complete manifest"),
        manifest
    );
}

#[test]
fn projection_digest_validation_is_bounded_by_recorded_size() {
    let root = tempdir().expect("create bounded digest root");
    std::fs::write(root.path().join("projection"), b"expected-and-growing")
        .expect("write oversized projection");
    let directory =
        Dir::open_ambient_dir(root.path(), ambient_authority()).expect("open digest root");
    let mut file = directory.open("projection").expect("open projection");
    let digest: [u8; 32] = Sha256::digest(b"expected").into();
    assert!(
        !projection_contents_match_bounded(&mut file, b"expected".len() as u64, &digest)
            .expect("validate bounded digest"),
        "content beyond the recorded size is rejected after one bounded extra-byte read"
    );
}

#[test]
fn only_missing_or_replaced_project_parents_are_classified_as_stale() {
    assert!(io_error_proves_stale_projection_parent(
        &std::io::Error::from(std::io::ErrorKind::NotFound)
    ));
    assert!(io_error_proves_stale_projection_parent(
        &std::io::Error::from(std::io::ErrorKind::NotADirectory)
    ));
    assert!(io_error_proves_stale_projection_parent(
        &std::io::Error::from_raw_os_error(libc::ELOOP)
    ));
    assert!(!io_error_proves_stale_projection_parent(
        &std::io::Error::from(std::io::ErrorKind::PermissionDenied)
    ));
    assert!(!io_error_proves_stale_projection_parent(
        &std::io::Error::from_raw_os_error(libc::EMFILE)
    ));
    assert!(error_proves_stale_projection_parent(
        &stale_projection_parent_error("stale fixture")
    ));
    assert!(!error_proves_stale_projection_parent(&anyhow::anyhow!(
        "transient fixture"
    )));
}

#[tokio::test]
async fn failed_rollback_returns_retryable_generated_file_ownership() {
    let root = tempdir().expect("create retained rollback root");
    tokio::fs::create_dir(root.path().join("chat"))
        .await
        .expect("create projection parent");
    tokio::fs::write(root.path().join("source.json"), r#"{"port":1}"#)
        .await
        .expect("write source");
    let config =
        projected_service_config("source.json", "chat/runtime.locald.json", BTreeMap::new());
    let data_dir = root.path().join("data");
    let generated = materialize(&data_dir, root.path(), &key(), &config, &bindings())
        .await
        .expect("materialize")
        .expect("generated set");
    let target = root.path().join("chat/runtime.locald.json");
    let owned = tokio::fs::read(&target).await.expect("read owned target");
    tokio::fs::write(&target, b"modified")
        .await
        .expect("modify target");
    let service_root = generated
        .generation_dir
        .parent()
        .expect("generation has service root")
        .to_path_buf();

    let error = rollback_or_retain::<()>(
        anyhow::anyhow!("publication failed"),
        "publication rollback",
        &generated.generation_dir,
        &service_root,
        &generated.projections,
    )
    .await
    .expect_err("modified target prevents rollback");
    let retained = retained_generated_file_set(&error)
        .expect("failed rollback returns independently retryable ownership");
    assert_eq!(retained.generation_dir, generated.generation_dir);
    assert_eq!(retained.projections, generated.projections);

    tokio::fs::write(&target, owned)
        .await
        .expect("restore owned target");
    retained.cleanup().await.expect("retry retained cleanup");
    assert!(!target.exists());
}

#[tokio::test]
async fn same_bytes_and_reused_identity_cannot_adopt_a_replacement() {
    let root = tempdir().expect("create provenance replacement root");
    let (data_dir, staging_dir, _generation, projections, rendered) =
        projection_intent_fixture(root.path()).await;
    let projection = &projections[0];
    publish_projection_direct(
        &staging_dir,
        &rendered.relative_paths["microfrontends"],
        projection,
        &rendered.projected_contents["microfrontends"],
    )
    .expect("publish owned projection");
    let target = root.path().join(&projection.relative_path);
    let original = tokio::fs::read(&target).await.expect("read owned bytes");
    tokio::fs::remove_file(&target)
        .await
        .expect("remove owned projection");
    tokio::fs::write(&target, &original)
        .await
        .expect("write same-byte replacement");

    let mut simulated_reused_identity = projection.clone();
    simulated_reused_identity.identity = projection_file_identity_from_std(
        &std::fs::symlink_metadata(&target).expect("replacement metadata"),
    );
    assert!(
        !projection_path_matches_ownership(&simulated_reused_identity)
            .expect("check replacement provenance"),
        "a same-byte replacement remains foreign even if an inode identity were reused"
    );

    tokio::fs::remove_file(&target)
        .await
        .expect("remove foreign fixture");
    cleanup_all_instances(&data_dir)
        .await
        .expect("recover fixture after foreign removal");
}

#[tokio::test]
async fn stale_project_identity_does_not_block_global_recovery() {
    let root = tempdir().expect("create stale-project recovery root");
    let project_root = root.path().join("project");
    let data_dir = root.path().join("data");
    tokio::fs::create_dir_all(project_root.join("chat"))
        .await
        .expect("create original project");
    tokio::fs::write(project_root.join("source.json"), r#"{"port":1}"#)
        .await
        .expect("write projection source");
    let config =
        projected_service_config("source.json", "chat/runtime.locald.json", BTreeMap::new());
    materialize(&data_dir, &project_root, &key(), &config, &bindings())
        .await
        .expect("materialize projection")
        .expect("generated set");

    // Keep the unlinked directories alive so Linux cannot immediately
    // reuse both recorded inodes for the replacement hierarchy.
    let _original_project =
        std::fs::File::open(&project_root).expect("hold original project directory identity");
    let _original_parent = std::fs::File::open(project_root.join("chat"))
        .expect("hold original projection parent identity");
    tokio::fs::remove_dir_all(&project_root)
        .await
        .expect("remove original project");
    tokio::fs::create_dir_all(project_root.join("chat"))
        .await
        .expect("recreate replacement project");
    let replacement = project_root.join("chat/runtime.locald.json");
    tokio::fs::write(&replacement, b"foreign replacement")
        .await
        .expect("write replacement project file");

    cleanup_all_instances(&data_dir)
        .await
        .expect("stale project ownership cannot block global recovery");
    assert_eq!(
        tokio::fs::read(&replacement)
            .await
            .expect("read untouched replacement"),
        b"foreign replacement"
    );
    assert!(
        !data_dir
            .join("instances")
            .join("00000000-0000-4000-8000-000000000001")
            .join("generated")
            .exists()
    );
}

#[tokio::test]
async fn durable_intent_recovers_every_prepublication_projection_phase() {
    for phase in 0..4 {
        let root = tempdir().expect("create crash-phase root");
        let (data_dir, staging_dir, _generation, projections, rendered) =
            projection_intent_fixture(root.path()).await;
        let projection = &projections[0];
        assert!(staging_dir.join(PROJECTION_MANIFEST_NAME).exists());
        assert!(
            !root.path().join(&projection.relative_path).exists(),
            "ownership intent is durable before direct target publication"
        );

        if phase == 1 || phase == 2 {
            let canonical_root = Dir::open_ambient_dir(&staging_dir, ambient_authority())
                .expect("open private generation capability");
            let project_parent = open_exact_project_parent(
                &projection.canonical_project_root,
                &projection.project_root_identity,
                &projection.parent_relative_path,
                &projection.parent_identity,
            )
            .expect("open exact project parent");
            let canonical_file = canonical_root
                .open(&rendered.relative_paths["microfrontends"])
                .expect("open selected canonical projection");
            set_projection_provenance(&canonical_file, &projection.projection_id)
                .expect("bind durable projection provenance");
            canonical_file
                .sync_all()
                .expect("sync durable projection provenance");
            canonical_root
                .hard_link(
                    &rendered.relative_paths["microfrontends"],
                    &project_parent,
                    &projection.file_name,
                )
                .expect("atomically publish known canonical inode");
            if phase == 2 {
                project_parent
                    .open(".")
                    .expect("open project package directory")
                    .sync_all()
                    .expect("sync project package directory");
            }
        } else if phase == 3 {
            publish_projection_direct(
                &staging_dir,
                &rendered.relative_paths["microfrontends"],
                projection,
                &rendered.projected_contents["microfrontends"],
            )
            .expect("complete direct publication");
        }

        cleanup_all_instances(&data_dir)
            .await
            .unwrap_or_else(|error| panic!("recover phase {phase}: {error:#}"));
        assert!(!staging_dir.exists(), "phase {phase} staging state removed");
        assert!(!root.path().join(&projections[0].relative_path).exists());
    }
}

#[tokio::test]
async fn planning_failure_leaves_no_quarantine_directory() {
    let root = tempdir().expect("create planning-failure root");
    tokio::fs::create_dir(root.path().join("chat"))
        .await
        .expect("create package root");
    tokio::fs::write(root.path().join("source.json"), r#"{"port":1}"#)
        .await
        .expect("write source");
    let config =
        projected_service_config("source.json", "chat/runtime.locald.json", BTreeMap::new());
    let prepared = prepare(root.path(), &key(), &config, None)
        .await
        .expect("prepare")
        .expect("prepared set");
    let data_dir = root.path().join("data");
    let service_root = prepare_service_root(&data_dir, &key())
        .await
        .expect("prepare service root");
    let error = publish_prepared_with_projection_validator(
        &service_root,
        &key(),
        &bindings(),
        &prepared,
        |_, _| anyhow::bail!("injected cross-filesystem planning failure"),
    )
    .await
    .expect_err("injected planning failure");
    assert!(format!("{error:#}").contains("injected cross-filesystem"));
    let entries = std::fs::read_dir(&service_root)
        .expect("read service root")
        .map(|entry| entry.expect("read entry").file_name())
        .collect::<Vec<_>>();
    assert!(
        entries
            .iter()
            .all(|entry| !entry.to_string_lossy().contains("projection-quarantine")),
        "planning rejection precedes private quarantine creation: {entries:?}"
    );
}

#[tokio::test]
async fn direct_publication_never_overwrites_a_boundary_replacement() {
    let root = tempdir().expect("create direct-publication race root");
    let (data_dir, staging_dir, _generation, projections, rendered) =
        projection_intent_fixture(root.path()).await;
    let projection = &projections[0];
    let error = publish_projection_direct_with_hook(
        &staging_dir,
        &rendered.relative_paths["microfrontends"],
        projection,
        &rendered.projected_contents["microfrontends"],
        |parent| {
            let mut options = OpenOptions::new();
            options.write(true).create_new(true);
            use std::io::Write as _;
            let mut foreign = parent.open_with(&projection.file_name, &options)?;
            foreign.write_all(b"foreign before direct link")?;
            Ok(())
        },
    )
    .expect_err("foreign final entry wins no-clobber race");
    assert!(format!("{error:#}").contains("refusing to overwrite"));
    let target = root.path().join(&projection.relative_path);
    assert_eq!(
        tokio::fs::read(&target).await.expect("read foreign target"),
        b"foreign before direct link"
    );
    let project_entries = std::fs::read_dir(target.parent().expect("target parent"))
        .expect("read project package")
        .map(|entry| entry.expect("read project entry").file_name())
        .collect::<Vec<_>>();
    assert!(
        project_entries
            .iter()
            .all(|entry| !entry.to_string_lossy().contains("locald-")
                || entry == target.file_name().unwrap()),
        "direct publication creates no project temporary entry: {project_entries:?}"
    );
    tokio::fs::remove_file(&target)
        .await
        .expect("remove injected foreign fixture");
    cleanup_all_instances(&data_dir)
        .await
        .expect("recover intent after fixture removal");
}

#[cfg(unix)]
#[tokio::test]
async fn post_detachment_ancestor_swap_rolls_back_the_pinned_projection() {
    use std::os::unix::fs::symlink;

    let root = tempdir().expect("create direct-publication ancestor race root");
    let (data_dir, staging_dir, _generation, projections, rendered) =
        projection_intent_fixture(root.path()).await;
    let projection = &projections[0];
    let saved_chat = root.path().join("saved-chat");
    let outside = root.path().join("outside");
    tokio::fs::create_dir(&outside)
        .await
        .expect("create outside directory");
    tokio::fs::write(outside.join(&projection.file_name), b"outside foreign")
        .await
        .expect("write outside foreign");

    let error = publish_projection_direct_with_hooks(
        &staging_dir,
        &rendered.relative_paths["microfrontends"],
        projection,
        &rendered.projected_contents["microfrontends"],
        |_| Ok(()),
        |_| {
            std::fs::rename(root.path().join("chat"), &saved_chat)?;
            symlink(&outside, root.path().join("chat"))?;
            Ok(())
        },
    )
    .expect_err("detached pinned parent rejects publication");
    assert!(
        format!("{error:#}").contains("final publication boundary"),
        "unexpected error: {error:#}"
    );
    assert_eq!(
        tokio::fs::read(outside.join(&projection.file_name))
            .await
            .expect("outside survives"),
        b"outside foreign"
    );
    assert!(
        !saved_chat.join(&projection.file_name).exists(),
        "the entry published through the detached capability is rolled back"
    );

    tokio::fs::remove_file(root.path().join("chat"))
        .await
        .expect("remove ancestor symlink");
    tokio::fs::rename(&saved_chat, root.path().join("chat"))
        .await
        .expect("restore admitted ancestor");
    cleanup_all_instances(&data_dir)
        .await
        .expect("recover retained private authority");
}

#[cfg(unix)]
#[tokio::test]
async fn post_detachment_same_inode_rewrite_is_retained_for_recovery() {
    let root = tempdir().expect("create direct-publication rewrite race root");
    let (data_dir, staging_dir, _generation, projections, rendered) =
        projection_intent_fixture(root.path()).await;
    let projection = &projections[0];
    let target = root.path().join(&projection.relative_path);
    let owned_contents = rendered.projected_contents["microfrontends"].clone();
    let modified_contents = b"same inode, modified at publication boundary";

    let error = publish_projection_direct_with_hooks(
        &staging_dir,
        &rendered.relative_paths["microfrontends"],
        projection,
        &owned_contents,
        |_| Ok(()),
        |_| {
            std::fs::write(&target, modified_contents)?;
            Ok(())
        },
    )
    .expect_err("same-inode rewrite rejects final publication");
    let message = format!("{error:#}");
    assert!(
        message.contains("content changed at the final publication boundary"),
        "unexpected error: {message}"
    );
    assert!(
        message.contains("rollback retained durable ownership state"),
        "modified content cannot be deleted as owned: {message}"
    );
    let target_parent = Dir::open_ambient_dir(
        target.parent().expect("projection has a parent"),
        ambient_authority(),
    )
    .expect("open retained projection parent");
    let metadata = target_parent
        .symlink_metadata(target.file_name().expect("projection has a file name"))
        .expect("stat retained modified target");
    assert_eq!(
        projection_file_identity(&metadata),
        projection.identity,
        "the mutation preserved the originally selected inode"
    );
    assert_eq!(
        tokio::fs::read(&target)
            .await
            .expect("read retained modified projection"),
        modified_contents,
        "cleanup restores modified content instead of deleting it"
    );
    cleanup_all_instances(&data_dir)
        .await
        .expect("modified projection is isolated without blocking global recovery");
    assert!(
        target.exists(),
        "startup recovery retains the modified projection"
    );
    assert!(
        staging_dir.exists(),
        "startup recovery retains its durable ownership manifest"
    );

    tokio::fs::write(&target, &owned_contents)
        .await
        .expect("restore exact owned content");
    cleanup_all_instances(&data_dir)
        .await
        .expect("recover retained authority after exact content restoration");
    assert!(!target.exists());
}

#[tokio::test]
async fn direct_publication_rejects_a_replaced_private_seed_at_selection() {
    let root = tempdir().expect("create private-seed race root");
    let (data_dir, staging_dir, _generation, projections, rendered) =
        projection_intent_fixture(root.path()).await;
    let projection = &projections[0];
    let canonical_relative = &rendered.relative_paths["microfrontends"];
    let saved = staging_dir.join("saved-private-seed");
    let error = publish_projection_direct_with_hook(
        &staging_dir,
        canonical_relative,
        projection,
        &rendered.projected_contents["microfrontends"],
        |_| {
            std::fs::rename(staging_dir.join(canonical_relative), &saved)?;
            std::fs::write(
                staging_dir.join(canonical_relative),
                b"foreign private seed",
            )?;
            Ok(())
        },
    )
    .expect_err("replaced private seed is rejected at link selection");
    assert!(format!("{error:#}").contains("identity changed at projection selection"));
    assert!(
        !root.path().join(&projection.relative_path).exists(),
        "replaced seed is never projected"
    );
    std::fs::remove_file(staging_dir.join(canonical_relative)).expect("remove replacement fixture");
    std::fs::rename(saved, staging_dir.join(canonical_relative))
        .expect("restore owned private seed");
    cleanup_all_instances(&data_dir)
        .await
        .expect("recover private-seed race fixture");
}

#[cfg(unix)]
#[tokio::test]
async fn nested_ancestor_swap_fails_publication_closed() {
    use std::os::unix::fs::symlink;

    let root = tempdir().expect("create nested publication root");
    let project = root.path().join("project");
    tokio::fs::create_dir_all(project.join("chat/nested"))
        .await
        .expect("create nested parent");
    tokio::fs::write(project.join("source.json"), r#"{"port":1}"#)
        .await
        .expect("write source");
    let config = projected_service_config(
        "source.json",
        "chat/nested/runtime.locald.json",
        BTreeMap::new(),
    );
    let prepared = prepare(&project, &key(), &config, None)
        .await
        .expect("prepare nested projection")
        .expect("prepared set");
    let saved_chat = root.path().join("saved-chat");
    let outside = root.path().join("outside");
    tokio::fs::create_dir_all(outside.join("nested"))
        .await
        .expect("create outside tree");
    tokio::fs::write(
        outside.join("nested/runtime.locald.json"),
        b"outside foreign",
    )
    .await
    .expect("write outside foreign");
    tokio::fs::rename(project.join("chat"), &saved_chat)
        .await
        .expect("move admitted ancestor");
    symlink(&outside, project.join("chat")).expect("replace ancestor with outside symlink");
    let data_dir = root.path().join("data");
    let error = materialize_prepared(&data_dir, &key(), &bindings(), &prepared)
        .await
        .expect_err("swapped ancestor rejects direct publication");
    assert!(format!("{error:#}").contains("no longer reachable"));
    assert_eq!(
        tokio::fs::read(outside.join("nested/runtime.locald.json"))
            .await
            .expect("outside survives"),
        b"outside foreign"
    );
    assert!(!saved_chat.join("nested/runtime.locald.json").exists());
    tokio::fs::remove_file(project.join("chat"))
        .await
        .expect("remove symlink fixture");
    tokio::fs::rename(&saved_chat, project.join("chat"))
        .await
        .expect("restore admitted ancestor");
    cleanup_all_instances(&data_dir)
        .await
        .expect("recover retained private authority");
}

#[cfg(unix)]
#[tokio::test]
async fn restoration_uses_the_pinned_parent_after_an_ancestor_swap() {
    use std::os::unix::fs::symlink;

    let root = tempdir().expect("create restore-swap root");
    tokio::fs::create_dir_all(root.path().join("chat/nested"))
        .await
        .expect("create nested parent");
    tokio::fs::write(root.path().join("source.json"), r#"{"port":1}"#)
        .await
        .expect("write source");
    let config = projected_service_config(
        "source.json",
        "chat/nested/runtime.locald.json",
        BTreeMap::new(),
    );
    let generated = materialize(
        &root.path().join("data"),
        root.path(),
        &key(),
        &config,
        &bindings(),
    )
    .await
    .expect("materialize")
    .expect("generated set");
    let projection = generated.projections[0].clone();
    let target = root.path().join(&projection.relative_path);
    let original = tokio::fs::read(&target).await.expect("read original");
    tokio::fs::write(&target, b"modified owned inode")
        .await
        .expect("modify target");
    let saved_chat = root.path().join("saved-chat");
    let outside = root.path().join("outside");
    tokio::fs::create_dir_all(outside.join("nested"))
        .await
        .expect("create outside tree");
    tokio::fs::write(
        outside.join("nested/runtime.locald.json"),
        b"outside foreign",
    )
    .await
    .expect("write outside foreign");
    let error = cleanup_owned_projection_path_with_hook(&projection, |_| {
        std::fs::rename(root.path().join("chat"), &saved_chat)?;
        symlink(&outside, root.path().join("chat"))?;
        Ok(())
    })
    .expect_err("modified target is restored through pinned parent");
    assert!(format!("{error:#}").contains("content changed"));
    assert_eq!(
        tokio::fs::read(outside.join("nested/runtime.locald.json"))
            .await
            .expect("outside survives"),
        b"outside foreign"
    );
    assert_eq!(
        tokio::fs::read(saved_chat.join("nested/runtime.locald.json"))
            .await
            .expect("restored into pinned original parent"),
        b"modified owned inode"
    );
    tokio::fs::remove_file(root.path().join("chat"))
        .await
        .expect("remove symlink fixture");
    tokio::fs::rename(&saved_chat, root.path().join("chat"))
        .await
        .expect("restore ancestor");
    tokio::fs::write(&target, original)
        .await
        .expect("restore target contents");
    generated.cleanup().await.expect("finish cleanup");
}

#[cfg(unix)]
#[test]
fn projection_requires_private_and_project_paths_on_the_same_filesystem() {
    let canonical = ProjectionFileIdentity {
        device: 1,
        inode: 10,
    };
    let same_project = ProjectionFileIdentity {
        device: 1,
        inode: 20,
    };
    let other_project = ProjectionFileIdentity {
        device: 2,
        inode: 20,
    };
    ensure_projection_same_filesystem(&canonical, &same_project)
        .expect("same-filesystem projection supported");
    let error = ensure_projection_same_filesystem(&canonical, &other_project)
        .expect_err("cross-filesystem projection rejected");
    assert!(error.to_string().contains("same filesystem"));
}

#[cfg(unix)]
#[tokio::test]
async fn preparation_uses_the_projection_parent_filesystem_boundary() {
    let root = tempdir().expect("create projection-filesystem root");
    tokio::fs::create_dir(root.path().join("nested"))
        .await
        .expect("create projection parent");
    tokio::fs::write(root.path().join("source.json"), r#"{"port":1}"#)
        .await
        .expect("write source");
    let config =
        projected_service_config("source.json", "nested/runtime.locald.json", BTreeMap::new());
    let mut prepared = prepare(root.path(), &key(), &config, None)
        .await
        .expect("prepare projection")
        .expect("prepared set");
    let projection = prepared
        .sources
        .values_mut()
        .next()
        .and_then(|source| source.projection.as_mut())
        .expect("prepared projection");
    let private_identity = projection.parent_filesystem_identity.clone();
    projection.parent_filesystem_identity.device = private_identity.device.wrapping_add(1);

    let error = validate_prepared_projection_filesystems(&private_identity, &prepared)
        .expect_err("nested cross-filesystem projection parent is rejected before materialization");
    assert!(error.to_string().contains("same filesystem"));
}

#[cfg(unix)]
#[tokio::test]
async fn preparation_rejects_a_non_writable_projection_parent() {
    use std::os::unix::fs::PermissionsExt;

    let root = tempdir().expect("create projection-write root");
    let parent = root.path().join("nested");
    tokio::fs::create_dir(&parent)
        .await
        .expect("create projection parent");
    tokio::fs::write(root.path().join("source.json"), r#"{"port":1}"#)
        .await
        .expect("write source");
    let config =
        projected_service_config("source.json", "nested/runtime.locald.json", BTreeMap::new());
    let original_permissions = std::fs::metadata(&parent)
        .expect("inspect projection parent")
        .permissions();
    std::fs::set_permissions(&parent, std::fs::Permissions::from_mode(0o555))
        .expect("make projection parent non-writable");

    let result = prepare_for_materialization(
        &root.path().join("data"),
        root.path(),
        &key(),
        &config,
        None,
    )
    .await;
    std::fs::set_permissions(&parent, original_permissions)
        .expect("restore projection parent permissions");

    let error = result.expect_err("non-writable parent is rejected before materialization");
    assert!(format!("{error:#}").contains("cannot create projection entries"));
    assert!(
        std::fs::read_dir(&parent)
            .expect("read restored projection parent")
            .next()
            .is_none(),
        "the write probe leaves no project entry behind"
    );
}

#[cfg(any(target_os = "macos", target_os = "linux"))]
#[test]
fn projection_preflight_exercises_provenance_and_atomic_quarantine() {
    let root = tempdir().expect("create projection capability root");
    let private = tempdir().expect("create private probe root");
    let parent = Dir::open_ambient_dir(root.path(), ambient_authority()).expect("open parent");
    verify_projection_parent_write(&parent, private.path(), root.path())
        .expect("supported filesystem passes preflight");
    assert_eq!(parent.entries().expect("inspect probe cleanup").count(), 0);
    assert_eq!(
        std::fs::read_dir(private.path())
            .expect("inspect private cleanup")
            .count(),
        0
    );
}

#[cfg(any(target_os = "macos", target_os = "linux"))]
#[test]
fn projection_preflight_rejects_unsupported_provenance_and_cleans_probe() {
    let root = tempdir().expect("create unsupported provenance root");
    let private = tempdir().expect("create private probe root");
    let parent = Dir::open_ambient_dir(root.path(), ambient_authority()).expect("open parent");
    let error = verify_projection_parent_write_with_operations(
        &parent,
        private.path(),
        root.path(),
        |_, _| Err(std::io::Error::from_raw_os_error(libc::EOPNOTSUPP).into()),
        |_, _, _, _| unreachable!("quarantine follows successful provenance verification"),
    )
    .expect_err("unsupported xattrs reject projection admission");
    assert_eq!(
        error
            .downcast_ref::<std::io::Error>()
            .and_then(std::io::Error::raw_os_error),
        Some(libc::EOPNOTSUPP)
    );
    assert_eq!(parent.entries().expect("inspect probe cleanup").count(), 0);
}

#[cfg(any(target_os = "macos", target_os = "linux"))]
#[test]
fn projection_preflight_verifies_provenance_round_trip() {
    let root = tempdir().expect("create mismatched provenance root");
    let private = tempdir().expect("create private probe root");
    let parent = Dir::open_ambient_dir(root.path(), ambient_authority()).expect("open parent");
    let error = verify_projection_parent_write_with_operations(
        &parent,
        private.path(),
        root.path(),
        |file, _| set_projection_provenance(file, "different-projection"),
        |_, _, _, _| unreachable!("quarantine follows successful provenance verification"),
    )
    .expect_err("mismatched provenance rejects projection admission");
    assert!(
        error
            .to_string()
            .contains("provenance probe did not round-trip")
    );
    assert_eq!(parent.entries().expect("inspect probe cleanup").count(), 0);
}

#[cfg(any(target_os = "macos", target_os = "linux"))]
#[test]
fn projection_preflight_rejects_unavailable_atomic_quarantine_and_cleans_probe() {
    for errno in [libc::ENOSYS, libc::EOPNOTSUPP, libc::EPERM, libc::EINVAL] {
        let root = tempdir().expect("create unsupported quarantine root");
        let private = tempdir().expect("create private probe root");
        let parent = Dir::open_ambient_dir(root.path(), ambient_authority()).expect("open parent");
        let error = verify_projection_parent_write_with_operations(
            &parent,
            private.path(),
            root.path(),
            set_projection_provenance,
            |_, _, _, _| Err(std::io::Error::from_raw_os_error(errno)),
        )
        .expect_err("unavailable atomic rename rejects projection admission");
        assert!(
            error
                .to_string()
                .contains("requires atomic no-replace quarantine support")
        );
        assert_eq!(
            error
                .downcast_ref::<std::io::Error>()
                .and_then(std::io::Error::raw_os_error),
            Some(errno)
        );
        assert_eq!(parent.entries().expect("inspect probe cleanup").count(), 0);
    }
}

#[cfg(any(target_os = "macos", target_os = "linux"))]
#[test]
fn projection_preflight_rejects_hard_link_denial_before_public_exposure() {
    let root = tempdir().expect("public root");
    let private = tempdir().expect("attempt root");
    let parent = Dir::open_ambient_dir(root.path(), ambient_authority()).expect("parent");
    let error = verify_projection_parent_write_with_checkpoints(
        &parent,
        private.path(),
        root.path(),
        set_projection_provenance,
        |_, _, _, _| Err(std::io::Error::from_raw_os_error(libc::EPERM)),
        rename_projection_noreplace,
        |_, _| Ok(()),
    )
    .expect_err("hard-link policy rejects admission");
    assert!(format!("{error:#}").contains("hard-link publication support"));
    assert_eq!(parent.entries().expect("public entries").count(), 0);
    assert_eq!(
        std::fs::read_dir(private.path())
            .expect("private entries")
            .count(),
        0
    );
}

#[cfg(any(target_os = "macos", target_os = "linux"))]
#[tokio::test]
async fn write_probe_startup_recovers_every_durable_checkpoint_without_instance_roots() {
    for stop in [
        WriteProbeCheckpoint::Journaled,
        WriteProbeCheckpoint::Exposed,
        WriteProbeCheckpoint::Quarantined,
        WriteProbeCheckpoint::Deleted,
        WriteProbeCheckpoint::Completed,
    ] {
        let root = tempdir().expect("recovery root");
        let project = root.path().join("project");
        std::fs::create_dir(&project).expect("project");
        let data = root.path().join("data");
        let attempt = data.join("projection-write-probes/.write-probe-test");
        create_private_directory(&attempt, true)
            .await
            .expect("attempt");
        let parent = Dir::open_ambient_dir(&project, ambient_authority()).expect("parent");
        let mut ownership = None;
        verify_projection_parent_write_with_checkpoints(
            &parent,
            &attempt,
            &project,
            set_projection_provenance,
            |from, source, to, target| from.hard_link(source, to, target),
            rename_projection_noreplace,
            |checkpoint, journal| {
                if checkpoint == stop {
                    ownership = Some(journal.ownership.clone());
                    anyhow::bail!("simulated daemon exit");
                }
                Ok(())
            },
        )
        .expect_err("stop at durable boundary");
        let ownership = ownership.expect("checkpoint observed");
        assert!(attempt.join(WRITE_PROBE_JOURNAL).exists());
        assert!(!data.join("instances").exists());
        if stop == WriteProbeCheckpoint::Completed {
            parent
                .write(&ownership.file_name, b"new public occupant")
                .expect("name reuse after completion");
        }
        cleanup_all_instances(&data)
            .await
            .expect("startup recovers probe without instances");
        cleanup_all_instances(&data)
            .await
            .expect("repeated recovery is idempotent");
        assert!(!attempt.exists());
        if stop == WriteProbeCheckpoint::Completed {
            assert_eq!(
                parent
                    .read(&ownership.file_name)
                    .expect("new occupant survives"),
                b"new public occupant"
            );
        } else {
            assert_eq!(parent.entries().expect("public entries").count(), 0);
        }
    }
}

#[cfg(any(target_os = "macos", target_os = "linux"))]
#[tokio::test]
async fn write_probe_recovery_preserves_changed_authority_and_contents() {
    for change in [
        "parent",
        "quarantine",
        "public-modified",
        "quarantine-modified",
        "journal",
        "version",
        "extra",
    ] {
        let root = tempdir().expect("recovery root");
        let project = root.path().join("project");
        std::fs::create_dir(&project).expect("project");
        let data = root.path().join("data");
        let attempt = data.join("projection-write-probes/.write-probe-test");
        create_private_directory(&attempt, true)
            .await
            .expect("attempt");
        let parent = Dir::open_ambient_dir(&project, ambient_authority()).expect("parent");
        let mut ownership = None;
        let stop = if change == "quarantine-modified" {
            WriteProbeCheckpoint::Quarantined
        } else {
            WriteProbeCheckpoint::Exposed
        };
        verify_projection_parent_write_with_checkpoints(
            &parent,
            &attempt,
            &project,
            set_projection_provenance,
            |from, source, to, target| from.hard_link(source, to, target),
            rename_projection_noreplace,
            |checkpoint, journal| {
                if checkpoint == stop {
                    ownership = Some(journal.ownership.clone());
                    anyhow::bail!("simulated daemon exit");
                }
                Ok(())
            },
        )
        .expect_err("stop with journal");
        let ownership = ownership.expect("ownership");
        match change {
            "parent" => {
                std::fs::rename(&project, root.path().join("original-project"))
                    .expect("move parent");
                std::fs::create_dir(&project).expect("replacement parent");
                std::fs::write(
                    project.join(&ownership.file_name),
                    b"foreign parent contents",
                )
                .expect("foreign file");
            }
            "quarantine" => {
                std::fs::rename(
                    attempt.join("quarantine"),
                    attempt.join("original-quarantine"),
                )
                .expect("move quarantine");
                std::fs::create_dir(attempt.join("quarantine")).expect("replacement quarantine");
                std::fs::write(
                    attempt.join("quarantine/quarantined-probe"),
                    b"foreign quarantine contents",
                )
                .expect("foreign file");
            }
            "public-modified" => parent
                .write(&ownership.file_name, b"edited user data")
                .expect("modify public inode"),
            "quarantine-modified" => std::fs::write(
                attempt.join("quarantine/quarantined-probe"),
                b"edited user data",
            )
            .expect("modify quarantined inode"),
            "journal" => std::fs::write(attempt.join(WRITE_PROBE_JOURNAL), b"broken json")
                .expect("malformed journal"),
            "version" => {
                let mut journal: WriteProbeJournal = serde_json::from_slice(
                    &std::fs::read(attempt.join(WRITE_PROBE_JOURNAL)).expect("journal"),
                )
                .expect("decode");
                journal.version = 99;
                std::fs::write(
                    attempt.join(WRITE_PROBE_JOURNAL),
                    serde_json::to_vec(&journal).expect("encode"),
                )
                .expect("write version");
            }
            "extra" => {
                std::fs::write(attempt.join("user-note"), b"preserve note").expect("extra file")
            }
            _ => unreachable!(),
        }
        let error =
            recover_write_probe(&attempt).expect_err("changed state retains an actionable journal");
        assert!(
            attempt.join(WRITE_PROBE_JOURNAL).exists(),
            "journal retained for {change}: {error:#}"
        );
        match change {
            "public-modified" | "quarantine-modified" => {
                assert_eq!(
                    parent
                        .read(&ownership.file_name)
                        .expect("edited contents remain public"),
                    b"edited user data"
                );
                cleanup_all_instances(&data)
                    .await
                    .expect("retained user edits are warnings, not fatal startup failures");
            }
            "parent" => assert_eq!(
                std::fs::read(project.join(&ownership.file_name)).expect("foreign parent file"),
                b"foreign parent contents"
            ),
            "quarantine" => assert_eq!(
                std::fs::read(attempt.join("quarantine/quarantined-probe"))
                    .expect("foreign quarantine file"),
                b"foreign quarantine contents"
            ),
            "extra" => assert_eq!(
                std::fs::read(attempt.join("user-note")).expect("retained note"),
                b"preserve note"
            ),
            _ => assert!(
                cleanup_all_instances(&data).await.is_err(),
                "invalid journal is reported"
            ),
        }
    }
}

#[cfg(any(target_os = "macos", target_os = "linux"))]
#[tokio::test]
async fn write_probe_recovery_promotes_only_exact_completion_records_and_removes_empty_attempts() {
    for record in ["exact", "partial", "mismatched"] {
        let root = tempdir().expect("recovery root");
        let project = root.path().join("project");
        std::fs::create_dir(&project).expect("project");
        let data = root.path().join("data");
        let attempt = data.join("projection-write-probes/.write-probe-test");
        create_private_directory(&attempt, true)
            .await
            .expect("attempt");
        let empty = data.join("projection-write-probes/.write-probe-empty");
        create_private_directory(&empty, false)
            .await
            .expect("empty early attempt");
        let parent = Dir::open_ambient_dir(&project, ambient_authority()).expect("parent");
        let mut ownership = None;
        verify_projection_parent_write_with_checkpoints(
            &parent,
            &attempt,
            &project,
            set_projection_provenance,
            |from, source, to, target| from.hard_link(source, to, target),
            rename_projection_noreplace,
            |checkpoint, journal| {
                if checkpoint == WriteProbeCheckpoint::Deleted {
                    ownership = Some(journal.ownership.clone());
                    let mut complete = journal.clone();
                    complete.complete = true;
                    if record == "mismatched" {
                        complete.ownership.projection_id = "foreign".to_owned();
                    }
                    let bytes = if record == "partial" {
                        b"{partial".to_vec()
                    } else {
                        serde_json::to_vec(&complete)?
                    };
                    std::fs::write(attempt.join("ownership.next.json"), bytes)?;
                    std::fs::File::open(attempt.join("ownership.next.json"))?.sync_all()?;
                    anyhow::bail!("crash before completion rename");
                }
                Ok(())
            },
        )
        .expect_err("completion interruption");
        let ownership = ownership.expect("deleted checkpoint");
        parent
            .write(&ownership.file_name, b"later user file")
            .expect("reuse public name");
        let result = cleanup_all_instances(&data).await;
        assert!(
            !empty.exists(),
            "empty attempt recovered regardless of another journal error"
        );
        assert_eq!(
            parent
                .read(&ownership.file_name)
                .expect("user file preserved"),
            b"later user file"
        );
        if record == "exact" {
            result.expect("exact completion record recovered");
            assert!(!attempt.exists());
            cleanup_all_instances(&data).await.expect("repeat recovery");
        } else {
            let error = result.expect_err("unverified completion is retained");
            assert!(format!("{error:#}").contains("ownership.next.json"));
            assert!(attempt.join(WRITE_PROBE_JOURNAL).exists());
            assert!(attempt.join("ownership.next.json").exists());
        }
    }
}

#[cfg(any(target_os = "macos", target_os = "linux"))]
#[test]
fn projection_preflight_preserves_replaced_and_modified_entries_at_every_return_boundary() {
    for scenario in [
        "replaced",
        "modified",
        "collision",
        "return-failure",
        "restore-failure",
        "recovery-failure",
    ] {
        let root = tempdir().expect("create public probe fixture");
        let private = tempdir().expect("create private probe fixture");
        let parent = Dir::open_ambient_dir(root.path(), ambient_authority()).expect("open parent");
        let mut calls = 0;
        let mut public_name = PathBuf::new();
        let error = verify_projection_parent_write_with_checkpoints(
            &parent,
            private.path(),
            root.path(),
            set_projection_provenance,
            |from_root, from, to_root, to| from_root.hard_link(from, to_root, to),
            |from_root, from, to_root, to| {
                let step = calls;
                calls += 1;
                if (step == 1 && scenario == "return-failure")
                    || (step == 2 && scenario == "restore-failure")
                    || (step == 3 && scenario == "recovery-failure")
                {
                    return Err(std::io::Error::from_raw_os_error(libc::EACCES));
                }
                rename_projection_noreplace(from_root, from, to_root, to)?;
                Ok(())
            },
            |step, journal| {
                if step == WriteProbeCheckpoint::Exposed {
                    public_name = journal.ownership.file_name.clone();
                    if scenario != "modified" {
                        parent.remove_file(&public_name)?;
                    }
                    parent.write(&public_name, b"user contents")?;
                }
                if step == WriteProbeCheckpoint::Quarantined
                    && matches!(scenario, "collision" | "recovery-failure")
                {
                    parent.write(&public_name, b"new occupant")?;
                }
                Ok(())
            },
        )
        .expect_err("changed probes remain user-owned entries");
        let public = root.path().join(&public_name);
        match scenario {
            "restore-failure" | "recovery-failure" => {
                assert_eq!(
                    std::fs::read(private.path().join("quarantine/quarantined-probe"))
                        .expect("retained private contents"),
                    b"user contents"
                );
                assert!(format!("{error:#}").contains(&private.path().display().to_string()));
                if scenario == "recovery-failure" {
                    assert_eq!(
                        std::fs::read(public).expect("public occupant preserved"),
                        b"new occupant"
                    );
                } else {
                    assert!(!public.exists());
                }
            }
            "collision" => {
                assert_eq!(
                    std::fs::read(public).expect("public occupant preserved"),
                    b"new occupant"
                );
                let recovered = std::fs::read_dir(root.path())
                    .expect("read recovered entries")
                    .map(|entry| entry.expect("entry").path())
                    .find(|path| {
                        path.file_name().is_some_and(|name| {
                            name.to_string_lossy().starts_with(".locald-recovered-")
                        })
                    })
                    .expect("foreign entry recovered beside occupied public path");
                assert_eq!(
                    std::fs::read(recovered).expect("read recovered content"),
                    b"user contents"
                );
            }
            _ => assert_eq!(
                std::fs::read(public).expect("user entry returned or retained"),
                b"user contents"
            ),
        }
        if !matches!(scenario, "restore-failure" | "recovery-failure") {
            assert_eq!(
                std::fs::read_dir(private.path().join("quarantine"))
                    .expect("read empty quarantine")
                    .count(),
                0
            );
        }
    }
}

#[cfg(any(target_os = "macos", target_os = "linux"))]
#[test]
fn projection_preflight_preserves_a_private_name_replaced_before_exposure() {
    let root = tempdir().expect("create public probe fixture");
    let private = tempdir().expect("create private probe fixture");
    let parent = Dir::open_ambient_dir(root.path(), ambient_authority()).expect("open parent");
    let error = verify_projection_parent_write_with_operations(
        &parent,
        private.path(),
        root.path(),
        |_, _| {
            let entry = std::fs::read_dir(private.path())?
                .next()
                .expect("private probe")?
                .path();
            std::fs::remove_file(&entry)?;
            std::fs::write(&entry, b"private replacement")?;
            anyhow::bail!("injected provenance failure")
        },
        |_, _, _, _| unreachable!("failed binding never exposes a public entry"),
    )
    .expect_err("private replacement retained");
    assert!(format!("{error:#}").contains("private projection write probe changed"));
    let entry = std::fs::read_dir(private.path())
        .expect("private entries")
        .next()
        .expect("retained entry")
        .expect("entry")
        .path();
    assert_eq!(
        std::fs::read(entry).expect("read retained entry"),
        b"private replacement"
    );
    assert_eq!(parent.entries().expect("public entries").count(), 0);
}

#[cfg(any(target_os = "macos", target_os = "linux"))]
#[tokio::test]
async fn projection_preflight_retained_foreign_quarantine_survives_startup_generation_cleanup() {
    let root = tempdir().expect("create recovery fixture");
    let data = root.path().join("data");
    let private = data.join("projection-write-probes/.write-probe-retained-attempt");
    create_private_directory(&private, true)
        .await
        .expect("private quarantine");
    let stale = service_root_path(&data, &key()).join("stale-generation");
    create_private_directory(&stale, true)
        .await
        .expect("stale generated directory");
    tokio::fs::write(stale.join("stale.json"), b"{}")
        .await
        .expect("stale generated output");
    let parent = Dir::open_ambient_dir(root.path(), ambient_authority()).expect("open parent");
    let mut calls = 0;
    verify_projection_parent_write_with_checkpoints(
        &parent,
        &private,
        root.path(),
        set_projection_provenance,
        |from_root, from, to_root, to| from_root.hard_link(from, to_root, to),
        |from_root, from, to_root, to| {
            let step = calls;
            calls += 1;
            if step == 2 {
                return Err(std::io::Error::from_raw_os_error(libc::EACCES));
            }
            rename_projection_noreplace(from_root, from, to_root, to)?;
            Ok(())
        },
        |step, journal| {
            if step == WriteProbeCheckpoint::Exposed {
                parent.remove_file(&journal.ownership.file_name)?;
                parent.write(&journal.ownership.file_name, b"retained user data")?;
            }
            Ok(())
        },
    )
    .expect_err("failed restoration keeps foreign entry quarantined");
    cleanup_all_instances(&data).await.expect("startup cleanup");
    assert!(
        !stale.exists(),
        "startup cleanup exercised stale generation removal"
    );
    let restored = std::fs::read_dir(root.path())
        .expect("public entries")
        .map(|entry| entry.expect("entry").path())
        .find(|path| {
            path.file_name().is_some_and(|name| {
                name.to_string_lossy()
                    .starts_with(".locald-projection-write-probe-")
            })
        })
        .expect("foreign quarantine restored with ownership checks");
    assert_eq!(
        tokio::fs::read(restored).await.expect("restored content"),
        b"retained user data"
    );
    assert!(
        private.join(WRITE_PROBE_JOURNAL).exists(),
        "retained disposition remains actionable"
    );
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn preparation_rejects_a_distinct_mount_with_the_same_device() {
    let root = tempdir().expect("create projection-mount root");
    tokio::fs::create_dir(root.path().join("nested"))
        .await
        .expect("create projection parent");
    tokio::fs::write(root.path().join("source.json"), r#"{"port":1}"#)
        .await
        .expect("write source");
    let config =
        projected_service_config("source.json", "nested/runtime.locald.json", BTreeMap::new());
    let mut prepared = prepare(root.path(), &key(), &config, None)
        .await
        .expect("prepare projection")
        .expect("prepared set");
    let projection = prepared
        .sources
        .values_mut()
        .next()
        .and_then(|source| source.projection.as_mut())
        .expect("prepared projection");
    let private_identity = projection.parent_filesystem_identity.clone();
    projection.parent_filesystem_identity.mount_id = private_identity.mount_id.wrapping_add(1);

    let error = validate_prepared_projection_filesystems(&private_identity, &prepared)
        .expect_err("a distinct bind mount is rejected before materialization");
    assert!(error.to_string().contains("same filesystem mount"));
}

#[tokio::test]
async fn cleanup_quarantine_preserves_a_foreign_replacement_at_the_original_path() {
    let root = tempdir().expect("create replacement-race root");
    tokio::fs::create_dir(root.path().join("chat"))
        .await
        .expect("create package root");
    tokio::fs::write(root.path().join("source.json"), r#"{"port":1}"#)
        .await
        .expect("write source");
    let config =
        projected_service_config("source.json", "chat/runtime.locald.json", BTreeMap::new());
    let generated = materialize(
        &root.path().join("data"),
        root.path(),
        &key(),
        &config,
        &bindings(),
    )
    .await
    .expect("materialize")
    .expect("generated set");
    let projection = generated.projections[0].clone();
    cleanup_owned_projection_path_with_hook(&projection, |capability_root| {
        let mut options = OpenOptions::new();
        options.write(true).create_new(true);
        let mut foreign = capability_root.open_with(&projection.file_name, &options)?;
        use std::io::Write as _;
        foreign.write_all(b"foreign replacement")?;
        Ok(())
    })
    .expect("delete only quarantined owned inode");
    assert_eq!(
        tokio::fs::read(root.path().join(&projection.relative_path))
            .await
            .expect("foreign replacement survives"),
        b"foreign replacement"
    );
    assert!(
        !projection
            .quarantine_root
            .join(&projection.target_quarantine_path)
            .exists()
    );
    cleanup_generation_dir(&generated.generation_dir)
        .await
        .expect("remove private generation fixture");
}

#[tokio::test]
async fn cleanup_rejects_a_known_foreign_identity_before_quarantine() {
    let root = tempdir().expect("create pre-quarantine identity root");
    tokio::fs::create_dir(root.path().join("chat"))
        .await
        .expect("create package root");
    tokio::fs::write(root.path().join("source.json"), r#"{"port":1}"#)
        .await
        .expect("write source");
    let config =
        projected_service_config("source.json", "chat/runtime.locald.json", BTreeMap::new());
    let generated = materialize(
        &root.path().join("data"),
        root.path(),
        &key(),
        &config,
        &bindings(),
    )
    .await
    .expect("materialize")
    .expect("generated set");
    let projection = generated.projections[0].clone();
    let target = root.path().join(&projection.relative_path);
    tokio::fs::remove_file(&target)
        .await
        .expect("remove owned projection");
    tokio::fs::write(&target, b"foreign before cleanup")
        .await
        .expect("write foreign replacement");

    let mut after_quarantine_ran = false;
    let error = cleanup_owned_projection_path_with_hook(&projection, |capability_root| {
        after_quarantine_ran = true;
        let mut options = OpenOptions::new();
        options.write(true).create_new(true);
        let mut replacement = capability_root.open_with(&projection.file_name, &options)?;
        use std::io::Write as _;
        replacement.write_all(b"concurrent recreation")?;
        Ok(())
    })
    .expect_err("known foreign identity is rejected before quarantine");
    assert!(
        format!("{error:#}").contains("changed before quarantine"),
        "unexpected error: {error:#}"
    );
    assert!(
        !after_quarantine_ran,
        "cleanup must not expose an absent project path for a known foreign identity"
    );
    assert_eq!(
        tokio::fs::read(&target)
            .await
            .expect("foreign replacement remains in place"),
        b"foreign before cleanup"
    );
    assert!(
        !projection
            .quarantine_root
            .join(&projection.target_quarantine_path)
            .exists(),
        "known foreign entry is never moved into locald's quarantine"
    );
    cleanup_generation_dir(&generated.generation_dir)
        .await
        .expect("remove private generation fixture");
}

#[tokio::test]
async fn cleanup_returns_a_raced_foreign_entry_to_the_project_namespace() {
    let root = tempdir().expect("create quarantine selection-race root");
    tokio::fs::create_dir(root.path().join("chat"))
        .await
        .expect("create package root");
    tokio::fs::write(root.path().join("source.json"), r#"{"port":1}"#)
        .await
        .expect("write source");
    let config =
        projected_service_config("source.json", "chat/runtime.locald.json", BTreeMap::new());
    let generated = materialize(
        &root.path().join("data"),
        root.path(),
        &key(),
        &config,
        &bindings(),
    )
    .await
    .expect("materialize")
    .expect("generated set");
    let projection = generated.projections[0].clone();
    let target = root.path().join(&projection.relative_path);

    let error = cleanup_owned_projection_path_with_hooks(
        &projection,
        |capability_root| {
            capability_root.remove_file(&projection.file_name)?;
            let mut options = OpenOptions::new();
            options.write(true).create_new(true);
            let mut foreign = capability_root.open_with(&projection.file_name, &options)?;
            use std::io::Write as _;
            foreign.write_all(b"foreign selected by raced rename")?;
            Ok(())
        },
        |capability_root| {
            let mut options = OpenOptions::new();
            options.write(true).create_new(true);
            let mut replacement = capability_root.open_with(&projection.file_name, &options)?;
            use std::io::Write as _;
            replacement.write_all(b"newest project entry")?;
            Ok(())
        },
    )
    .expect_err("raced foreign selection is retained outside private quarantine");
    assert!(
        format!("{error:#}").contains("returned to the project namespace"),
        "unexpected error: {error:#}"
    );
    assert_eq!(
        tokio::fs::read(&target).await.expect("read newest target"),
        b"newest project entry"
    );
    let recovered = std::fs::read_dir(root.path().join("chat"))
        .expect("read project package")
        .map(|entry| entry.expect("read project entry").path())
        .find(|path| {
            path.file_name()
                .is_some_and(|name| name.to_string_lossy().starts_with(".locald-recovered-"))
        })
        .expect("raced foreign entry is recovered beside the project target");
    assert_eq!(
        tokio::fs::read(&recovered)
            .await
            .expect("read recovered foreign entry"),
        b"foreign selected by raced rename"
    );
    assert!(
        !projection
            .quarantine_root
            .join(&projection.target_quarantine_path)
            .exists(),
        "raced foreign content is not stranded in locald's private quarantine"
    );
    cleanup_generation_dir(&generated.generation_dir)
        .await
        .expect("remove private generation fixture");
}

#[tokio::test]
async fn reuse_rechecks_the_visible_projection_after_digest_verification() {
    let root = tempdir().expect("create reuse recheck root");
    tokio::fs::create_dir(root.path().join("chat"))
        .await
        .expect("create package root");
    tokio::fs::write(root.path().join("source.json"), r#"{"port":1}"#)
        .await
        .expect("write source");
    let config =
        projected_service_config("source.json", "chat/runtime.locald.json", BTreeMap::new());
    let generated = materialize(
        &root.path().join("data"),
        root.path(),
        &key(),
        &config,
        &bindings(),
    )
    .await
    .expect("materialize")
    .expect("generated set");
    let projection = generated.projections[0].clone();
    let original = tokio::fs::read(root.path().join(&projection.relative_path))
        .await
        .expect("read projected contents");

    let matches = projection_path_matches_ownership_with_hook(&projection, |capability_root| {
        capability_root.remove_file(&projection.file_name)?;
        let mut options = OpenOptions::new();
        options.write(true).create_new(true);
        let mut replacement = capability_root.open_with(&projection.file_name, &options)?;
        use std::io::Write as _;
        replacement.write_all(&original)?;
        Ok(())
    })
    .expect("reuse validation completes");
    assert!(
        !matches,
        "an identical-byte replacement after digest verification cannot authorize reuse"
    );
    cleanup_generation_dir(&generated.generation_dir)
        .await
        .expect("remove private generation fixture");
}

#[tokio::test]
async fn cleanup_visits_later_projections_after_an_ownership_mismatch() {
    let root = tempdir().expect("create aggregate cleanup root");
    tokio::fs::create_dir(root.path().join("chat"))
        .await
        .expect("create package root");
    tokio::fs::write(root.path().join("one.json"), r#"{"port":1}"#)
        .await
        .expect("write first source");
    tokio::fs::write(root.path().join("two.json"), r#"{"port":2}"#)
        .await
        .expect("write second source");
    let config: ServiceConfig = toml::from_str(
        r#"
command = "true"
[generated.one]
source = "one.json"
project_path = "chat/one.locald.json"
[generated.two]
source = "two.json"
project_path = "chat/two.locald.json"
"#,
    )
    .expect("parse two-projection service");
    let generated = materialize(
        &root.path().join("data"),
        root.path(),
        &key(),
        &config,
        &bindings(),
    )
    .await
    .expect("materialize")
    .expect("generated set");
    let first = root.path().join("chat/one.locald.json");
    let second = root.path().join("chat/two.locald.json");
    let first_original = tokio::fs::read(&first).await.expect("read first");
    tokio::fs::write(&first, b"modified")
        .await
        .expect("modify first");
    let error = generated.cleanup().await.expect_err("aggregate mismatch");
    assert!(format!("{error:#}").contains("1 error(s)"));
    assert_eq!(
        tokio::fs::read(&first).await.expect("retained first"),
        b"modified"
    );
    assert!(!second.exists(), "later still-owned sibling is removed");
    tokio::fs::write(&first, first_original)
        .await
        .expect("restore first");
    generated.cleanup().await.expect("finish fixture cleanup");
}

#[tokio::test]
async fn same_basename_projections_have_independent_quarantine_identity() {
    let root = tempdir().expect("create same-basename cleanup root");
    tokio::fs::create_dir_all(root.path().join("one"))
        .await
        .expect("create first parent");
    tokio::fs::create_dir_all(root.path().join("two"))
        .await
        .expect("create second parent");
    tokio::fs::write(root.path().join("one.json"), r#"{"port":1}"#)
        .await
        .expect("write first source");
    tokio::fs::write(root.path().join("two.json"), r#"{"port":2}"#)
        .await
        .expect("write second source");
    let config: ServiceConfig = toml::from_str(
        r#"
command = "true"
[generated.one]
source = "one.json"
project_path = "one/runtime.locald.json"
[generated.two]
source = "two.json"
project_path = "two/runtime.locald.json"
"#,
    )
    .expect("parse same-basename service");
    let generated = materialize(
        &root.path().join("data"),
        root.path(),
        &key(),
        &config,
        &bindings(),
    )
    .await
    .expect("materialize")
    .expect("generated set");
    assert_ne!(
        generated.projections[0].projection_id,
        generated.projections[1].projection_id
    );
    assert_ne!(
        generated.projections[0].target_quarantine_path,
        generated.projections[1].target_quarantine_path
    );
    let first = root.path().join("one/runtime.locald.json");
    let second = root.path().join("two/runtime.locald.json");
    let first_original = tokio::fs::read(&first).await.expect("read first");
    tokio::fs::write(&first, b"modified")
        .await
        .expect("modify first");
    generated
        .cleanup()
        .await
        .expect_err("first mismatch retained");
    assert_eq!(
        tokio::fs::read(&first).await.expect("retained first"),
        b"modified"
    );
    assert!(
        !second.exists(),
        "same-basename sibling cleaned independently"
    );
    tokio::fs::write(&first, first_original)
        .await
        .expect("restore first");
    generated.cleanup().await.expect("retry first cleanup");
    assert!(!first.exists());
}

#[cfg(not(any(target_os = "macos", target_os = "linux")))]
#[test]
fn project_path_is_rejected_on_platforms_without_identity_safe_cleanup() {
    let mut config = LocaldConfig::default();
    config.services.insert(
        "web".to_owned(),
        projected_service_config("source.json", "chat/runtime.json", BTreeMap::new()),
    );
    let error = validate_declarations(&config).expect_err("reject unsupported projection");
    assert!(
        error
            .to_string()
            .contains("supported only on macOS and Linux")
    );
}

#[tokio::test]
async fn projection_publication_collision_rolls_back_prior_targets() {
    let root = tempdir().expect("create project root");
    tokio::fs::create_dir(root.path().join("chat"))
        .await
        .expect("create package root");
    tokio::fs::write(root.path().join("one.json"), r#"{"port":1}"#)
        .await
        .expect("write first source");
    tokio::fs::write(root.path().join("two.json"), r#"{"port":2}"#)
        .await
        .expect("write second source");
    let config: ServiceConfig = toml::from_str(
        r#"
command = "true"

[generated.one]
source = "one.json"
project_path = "chat/one.locald.json"

[generated.one.replace]
"/port" = "${services.web.port}"

[generated.two]
source = "two.json"
project_path = "chat/two.locald.json"

[generated.two.replace]
"/port" = "${services.web.port}"
"#,
    )
    .expect("parse projected service");
    let prepared = prepare(root.path(), &key(), &config, None)
        .await
        .expect("prepare")
        .expect("prepared set");
    let foreign = root.path().join("chat/two.locald.json");
    tokio::fs::write(&foreign, b"foreign")
        .await
        .expect("race in foreign target");
    let error = materialize_prepared(&root.path().join("data"), &key(), &bindings(), &prepared)
        .await
        .expect_err("foreign target rejects admission");
    assert!(
        format!("{error:#}").contains("refusing to overwrite"),
        "unexpected error: {error:#}"
    );
    assert!(!root.path().join("chat/one.locald.json").exists());
    assert_eq!(
        tokio::fs::read(&foreign).await.expect("read foreign"),
        b"foreign"
    );
    let leftovers = std::fs::read_dir(root.path().join("chat"))
        .expect("read projection directory")
        .map(|entry| entry.expect("read projection entry").file_name())
        .collect::<Vec<_>>();
    assert_eq!(leftovers.len(), 1);
    assert_eq!(
        leftovers[0],
        foreign.file_name().expect("foreign file name")
    );
}

#[tokio::test]
async fn cleanup_retains_modified_projection_and_manifest_for_recovery() {
    let root = tempdir().expect("create project root");
    tokio::fs::create_dir(root.path().join("chat"))
        .await
        .expect("create package root");
    tokio::fs::write(root.path().join("source.json"), r#"{"port":1}"#)
        .await
        .expect("write source");
    let config = projected_service_config(
        "source.json",
        "chat/runtime.locald.json",
        BTreeMap::from([(
            "/port".to_owned(),
            Value::String("${services.web.port}".to_owned()),
        )]),
    );
    let data_dir = root.path().join("data");
    let generated = materialize(&data_dir, root.path(), &key(), &config, &bindings())
        .await
        .expect("materialize")
        .expect("generated set");
    let projection = root.path().join("chat/runtime.locald.json");
    let original = tokio::fs::read(&projection)
        .await
        .expect("read original projection");
    tokio::fs::write(&projection, b"modified")
        .await
        .expect("modify owned target");
    let error = generated
        .cleanup()
        .await
        .expect_err("retain modified target");
    assert!(
        error
            .to_string()
            .contains("retaining generated-file projection")
    );
    assert_eq!(
        tokio::fs::read(&projection).await.expect("read retained"),
        b"modified"
    );
    assert!(generated.generation_dir.exists());
    let service_dir = generated
        .generation_dir
        .parent()
        .expect("service directory");
    let generated_root = service_dir.parent().expect("generated root");
    let stale_same_service = service_dir.join("interrupted-private-generation");
    let stale_other_service = generated_root.join("other-service/private-generation");
    for stale in [&stale_same_service, &stale_other_service] {
        tokio::fs::create_dir_all(stale)
            .await
            .expect("create stale generation");
        tokio::fs::write(stale.join("secret.json"), b"obsolete secret")
            .await
            .expect("write stale private data");
    }
    let outside = root.path().join("outside-generated-data");
    tokio::fs::create_dir(&outside)
        .await
        .expect("create unrelated directory");
    tokio::fs::write(outside.join("keep"), b"unrelated")
        .await
        .expect("write unrelated file");
    let stale_link = service_dir.join("stale-link");
    #[cfg(unix)]
    tokio::fs::symlink(&outside, &stale_link)
        .await
        .expect("create stale symlink");
    let retained = cleanup_all_instances(&data_dir)
        .await
        .expect("recovery isolates the modified target from unrelated startup cleanup");
    assert_eq!(retained.len(), 1);
    assert!(!stale_same_service.exists());
    assert!(
        !stale_other_service
            .parent()
            .expect("other service")
            .exists()
    );
    assert!(tokio::fs::symlink_metadata(&stale_link).await.is_err());
    assert_eq!(
        tokio::fs::read(outside.join("keep"))
            .await
            .expect("read unrelated file"),
        b"unrelated"
    );
    assert!(projection.exists());
    assert!(
        generated.generation_dir.exists(),
        "recovery retains the ownership manifest for a later exact retry"
    );
    for projection in &generated.projections {
        assert!(
            projection.quarantine_root.exists(),
            "retain exact retry quarantine authority"
        );
    }
    tokio::fs::write(&projection, original)
        .await
        .expect("restore owned projection");
    assert_eq!(
        retained[0].service_resource_ids,
        BTreeSet::from([OsString::from(key().resource_id())])
    );
    retained[0]
        .generated_files
        .cleanup()
        .await
        .expect("startup-retained ownership remains live-retryable");
    assert!(!projection.exists());
    assert!(!generated.generation_dir.exists());
    for projection in &generated.projections {
        assert!(!projection.quarantine_root.exists());
    }
}

#[tokio::test]
async fn startup_retry_is_scoped_to_each_retained_generation() {
    let root = tempdir().expect("create multi-generation recovery root");
    tokio::fs::create_dir(root.path().join("chat"))
        .await
        .expect("create package root");
    tokio::fs::write(root.path().join("one.json"), r#"{"value":1}"#)
        .await
        .expect("write first source");
    tokio::fs::write(root.path().join("two.json"), r#"{"value":2}"#)
        .await
        .expect("write second source");
    let data_dir = root.path().join("data");
    let first = materialize(
        &data_dir,
        root.path(),
        &key(),
        &projected_service_config("one.json", "chat/one.locald.json", BTreeMap::new()),
        &bindings(),
    )
    .await
    .expect("materialize first generation")
    .expect("first generated set");
    let second = materialize(
        &data_dir,
        root.path(),
        &key(),
        &projected_service_config("two.json", "chat/two.locald.json", BTreeMap::new()),
        &bindings(),
    )
    .await
    .expect("materialize second generation")
    .expect("second generated set");
    let first_path = root.path().join("chat/one.locald.json");
    let second_path = root.path().join("chat/two.locald.json");
    let first_original = tokio::fs::read(&first_path).await.expect("read first");
    let second_original = tokio::fs::read(&second_path).await.expect("read second");
    tokio::fs::write(&first_path, b"modified first")
        .await
        .expect("modify first");
    tokio::fs::write(&second_path, b"modified second")
        .await
        .expect("modify second");

    let retained = cleanup_all_instances(&data_dir)
        .await
        .expect("collect both retained generations");
    assert_eq!(retained.len(), 2, "each generation has its own retry");
    assert!(
        retained
            .iter()
            .all(|retry| retry.generated_files.projections.len() == 1)
    );
    assert!(
        retained
            .iter()
            .all(|retry| retry.service_resource_ids.len() == 1)
    );

    tokio::fs::write(root.path().join("three.json"), r#"{"value":3}"#)
        .await
        .expect("write fresh source");
    let fresh = materialize(
        &data_dir,
        root.path(),
        &key(),
        &projected_service_config("three.json", "chat/three.locald.json", BTreeMap::new()),
        &bindings(),
    )
    .await
    .expect("materialize fresh generation")
    .expect("fresh generated set");
    let fresh_path = root.path().join("chat/three.locald.json");

    let first_retry = retained
        .iter()
        .find(|retry| {
            retry.generated_files.projections[0].relative_path == Path::new("chat/one.locald.json")
        })
        .expect("first retained generation");
    let second_retry = retained
        .iter()
        .find(|retry| {
            retry.generated_files.projections[0].relative_path == Path::new("chat/two.locald.json")
        })
        .expect("second retained generation");

    tokio::fs::write(&first_path, first_original)
        .await
        .expect("restore first");
    first_retry
        .generated_files
        .cleanup()
        .await
        .expect("the first retry removes only its generation");
    assert!(!first_path.exists());
    assert!(second_path.exists());
    assert!(!first.generation_dir.exists());
    assert!(second.generation_dir.exists());
    assert!(fresh_path.exists());
    assert!(fresh.generation_dir.exists());

    tokio::fs::write(&second_path, second_original)
        .await
        .expect("restore second");
    second_retry
        .generated_files
        .cleanup()
        .await
        .expect("the second retry removes only its generation");
    assert!(!second_path.exists());
    assert!(!second.generation_dir.exists());
    assert!(fresh_path.exists());
    assert!(fresh.generation_dir.exists());

    fresh.cleanup().await.expect("clean fresh generation");
}

#[cfg(unix)]
#[tokio::test]
async fn startup_isolates_an_unreadable_owned_projection_for_retry() {
    use std::os::unix::fs::PermissionsExt as _;

    let root = tempdir().expect("create unreadable projection root");
    tokio::fs::create_dir(root.path().join("chat"))
        .await
        .expect("create package root");
    tokio::fs::write(root.path().join("source.json"), r#"{"port":1}"#)
        .await
        .expect("write source");
    let config =
        projected_service_config("source.json", "chat/runtime.locald.json", BTreeMap::new());
    let data_dir = root.path().join("data");
    let generated = materialize(&data_dir, root.path(), &key(), &config, &bindings())
        .await
        .expect("materialize")
        .expect("generated set");
    let projection = root.path().join("chat/runtime.locald.json");
    let original_permissions = std::fs::metadata(&projection)
        .expect("read original permissions")
        .permissions();
    let mut unreadable = original_permissions.clone();
    unreadable.set_mode(0);
    std::fs::set_permissions(&projection, unreadable).expect("remove projection read access");

    cleanup_all_instances(&data_dir)
        .await
        .expect("unreadable projection cannot block unrelated startup recovery");
    assert!(projection.exists());
    assert!(
        generated.generation_dir.exists(),
        "unreadable projection retains its durable retry authority"
    );

    std::fs::set_permissions(&projection, original_permissions)
        .expect("restore projection read access");
    cleanup_all_instances(&data_dir)
        .await
        .expect("retry removes the restored owned projection");
    assert!(!projection.exists());
}

#[cfg(unix)]
#[tokio::test]
async fn startup_retains_an_inaccessible_projection_parent_for_retry() {
    use std::os::unix::fs::PermissionsExt as _;

    let root = tempdir().expect("create inaccessible parent root");
    let project_parent = root.path().join("chat");
    tokio::fs::create_dir(&project_parent)
        .await
        .expect("create package root");
    tokio::fs::write(root.path().join("source.json"), r#"{"port":1}"#)
        .await
        .expect("write source");
    let config =
        projected_service_config("source.json", "chat/runtime.locald.json", BTreeMap::new());
    let data_dir = root.path().join("data");
    let generated = materialize(&data_dir, root.path(), &key(), &config, &bindings())
        .await
        .expect("materialize")
        .expect("generated set");
    let projection = project_parent.join("runtime.locald.json");
    let original_permissions = std::fs::metadata(&project_parent)
        .expect("read parent permissions")
        .permissions();
    let mut inaccessible = original_permissions.clone();
    inaccessible.set_mode(0);
    std::fs::set_permissions(&project_parent, inaccessible).expect("remove project-parent access");

    let retained = cleanup_all_instances(&data_dir)
        .await
        .expect("inaccessible project parent cannot block daemon startup");
    std::fs::set_permissions(&project_parent, original_permissions)
        .expect("restore project-parent access");
    assert_eq!(retained.len(), 1);
    assert!(projection.exists());
    assert!(generated.generation_dir.exists());

    retained[0]
        .generated_files
        .cleanup()
        .await
        .expect("live retry removes the projection after parent access returns");
    assert!(!projection.exists());
    assert!(!generated.generation_dir.exists());
}

#[cfg(any(target_os = "macos", target_os = "linux"))]
#[tokio::test]
async fn startup_retains_oversized_projection_provenance_for_retry() {
    let root = tempdir().expect("create oversized-provenance root");
    let project_parent = root.path().join("chat");
    tokio::fs::create_dir(&project_parent)
        .await
        .expect("create package root");
    tokio::fs::write(root.path().join("source.json"), r#"{"port":1}"#)
        .await
        .expect("write source");
    let config =
        projected_service_config("source.json", "chat/runtime.locald.json", BTreeMap::new());
    let data_dir = root.path().join("data");
    let generated = materialize(&data_dir, root.path(), &key(), &config, &bindings())
        .await
        .expect("materialize")
        .expect("generated set");
    let parent = Dir::open_ambient_dir(&project_parent, ambient_authority())
        .expect("open projection parent");
    let projection_file = parent.open("runtime.locald.json").expect("open projection");
    set_projection_provenance(&projection_file, &"x".repeat(128))
        .expect("replace provenance with an oversized value");
    projection_file
        .sync_all()
        .expect("sync oversized provenance");
    drop(projection_file);

    let retained = cleanup_all_instances(&data_dir)
        .await
        .expect("oversized provenance cannot block daemon startup");
    assert_eq!(retained.len(), 1);
    assert!(root.path().join("chat/runtime.locald.json").exists());
    assert!(generated.generation_dir.exists());

    let projection_file = parent
        .open("runtime.locald.json")
        .expect("reopen projection");
    set_projection_provenance(&projection_file, &generated.projections[0].projection_id)
        .expect("restore projection provenance");
    projection_file
        .sync_all()
        .expect("sync restored provenance");
    drop(projection_file);
    retained[0]
        .generated_files
        .cleanup()
        .await
        .expect("retry removes the projection after provenance is restored");
    assert!(!root.path().join("chat/runtime.locald.json").exists());
    assert!(!generated.generation_dir.exists());
}

#[tokio::test]
async fn recovery_manifest_removes_an_owned_projection_after_restart() {
    let root = tempdir().expect("create project root");
    tokio::fs::create_dir(root.path().join("chat"))
        .await
        .expect("create package root");
    tokio::fs::write(root.path().join("source.json"), r#"{"port":1}"#)
        .await
        .expect("write source");
    let config = projected_service_config(
        "source.json",
        "chat/runtime.locald.json",
        BTreeMap::from([(
            "/port".to_owned(),
            Value::String("${services.web.port}".to_owned()),
        )]),
    );
    let data_dir = root.path().join("data");
    let generated = materialize(&data_dir, root.path(), &key(), &config, &bindings())
        .await
        .expect("materialize")
        .expect("generated set");
    let generation_dir = generated.generation_dir.clone();
    let projection = root.path().join("chat/runtime.locald.json");
    drop(generated);

    cleanup_all_instances(&data_dir)
        .await
        .expect("recover owned projection");
    assert!(!projection.exists());
    assert!(!generation_dir.exists());
}

#[tokio::test]
async fn active_owned_projection_is_allowed_but_foreign_content_is_not() {
    let root = tempdir().expect("create project root");
    tokio::fs::create_dir(root.path().join("chat"))
        .await
        .expect("create package root");
    tokio::fs::write(root.path().join("source.json"), r#"{"port":1}"#)
        .await
        .expect("write source");
    let config = projected_service_config(
        "source.json",
        "chat/runtime.locald.json",
        BTreeMap::from([(
            "/port".to_owned(),
            Value::String("${services.web.port}".to_owned()),
        )]),
    );
    let generated = materialize(
        &root.path().join("data"),
        root.path(),
        &key(),
        &config,
        &bindings(),
    )
    .await
    .expect("materialize")
    .expect("generated set");
    prepare(root.path(), &key(), &config, Some(&generated))
        .await
        .expect("current owned target passes preflight");
    let projection = root.path().join("chat/runtime.locald.json");
    let owned = tokio::fs::read(&projection)
        .await
        .expect("read owned bytes");
    tokio::fs::write(&projection, b"foreign")
        .await
        .expect("modify projection");
    assert!(
        prepare(root.path(), &key(), &config, Some(&generated))
            .await
            .is_err(),
        "modified content must not inherit locald ownership"
    );
    tokio::fs::write(&projection, owned)
        .await
        .expect("restore owned bytes");
    generated.cleanup().await.expect("cleanup owned projection");
}

#[tokio::test]
async fn unicode_equivalent_owned_projection_names_remain_admissible() {
    for (actual, requested) in [
        ("café.json", "CAFÉ.json"),
        ("café.json", "cafe\u{301}.json"),
    ] {
        let root = tempdir().expect("create Unicode projection root");
        tokio::fs::write(root.path().join("source.json"), "{}")
            .await
            .expect("write source");
        let config = projected_service_config("source.json", actual, BTreeMap::new());
        let generated = materialize(
            &root.path().join("data"),
            root.path(),
            &key(),
            &config,
            &bindings(),
        )
        .await
        .expect("materialize")
        .expect("generated set");
        let parent = Dir::open_ambient_dir(root.path(), ambient_authority()).expect("open parent");
        let metadata = parent.symlink_metadata(actual).expect("owned metadata");
        assert_eq!(
            selected_projection_entry_name(&parent, Path::new(requested), &metadata)
                .expect("Unicode selector finds the exact owned entry"),
            Path::new(actual)
        );
        // Exercise the entire preflight on filesystems that resolve these
        // Unicode spellings to the same entry (including default macOS).
        if parent.symlink_metadata(requested).is_ok() {
            let renamed = projected_service_config("source.json", requested, BTreeMap::new());
            prepare(root.path(), &key(), &renamed, Some(&generated))
                .await
                .expect("Unicode-equivalent spelling preserves owned-entry authorization");
        }
        generated.cleanup().await.expect("cleanup projection");
    }
}

#[tokio::test]
async fn case_only_projection_path_change_keeps_owned_target_admissible() {
    let root = tempdir().expect("create case-only projection root");
    tokio::fs::create_dir(root.path().join("chat"))
        .await
        .expect("create package root");
    tokio::fs::write(root.path().join("source.json"), r#"{"port":1}"#)
        .await
        .expect("write source");
    let config =
        projected_service_config("source.json", "chat/runtime.locald.json", BTreeMap::new());
    let generated = materialize(
        &root.path().join("data"),
        root.path(),
        &key(),
        &config,
        &bindings(),
    )
    .await
    .expect("materialize")
    .expect("generated set");
    let alias = root.path().join("Chat/Runtime.locald.json");
    if tokio::fs::symlink_metadata(&alias).await.is_err() {
        generated
            .cleanup()
            .await
            .expect("cleanup case-sensitive fixture");
        return;
    }

    let renamed =
        projected_service_config("source.json", "Chat/Runtime.locald.json", BTreeMap::new());
    prepare(root.path(), &key(), &renamed, Some(&generated))
        .await
        .expect("case-only spelling of the same owned entry passes preflight");
    generated.cleanup().await.expect("cleanup owned projection");
}

#[cfg(unix)]
#[tokio::test]
async fn hard_link_alias_does_not_inherit_projection_ownership() {
    let root = tempdir().expect("create hard-link alias root");
    tokio::fs::create_dir(root.path().join("chat"))
        .await
        .expect("create package root");
    tokio::fs::write(root.path().join("source.json"), r#"{"port":1}"#)
        .await
        .expect("write source");
    let config =
        projected_service_config("source.json", "chat/runtime.locald.json", BTreeMap::new());
    let generated = materialize(
        &root.path().join("data"),
        root.path(),
        &key(),
        &config,
        &bindings(),
    )
    .await
    .expect("materialize")
    .expect("generated set");
    let target = root.path().join("chat/runtime.locald.json");
    let alias = root.path().join("chat/alias.locald.json");
    std::fs::hard_link(&target, &alias).expect("create unrecorded hard-link alias");
    let aliased =
        projected_service_config("source.json", "chat/alias.locald.json", BTreeMap::new());

    let error = prepare(root.path(), &key(), &aliased, Some(&generated))
        .await
        .expect_err("a distinct hard-link alias cannot inherit ownership");
    let message = format!("{error:#}");
    assert!(message.contains("never adopts or overwrites"), "{message}");

    tokio::fs::remove_file(alias)
        .await
        .expect("remove hard-link alias");
    generated.cleanup().await.expect("cleanup owned projection");
}

#[tokio::test]
async fn projections_are_isolated_by_project_root_and_instance_generation() {
    let root = tempdir().expect("create isolation root");
    let first_root = root.path().join("first");
    let second_root = root.path().join("second");
    for project_root in [&first_root, &second_root] {
        tokio::fs::create_dir_all(project_root.join("chat"))
            .await
            .expect("create package root");
        tokio::fs::write(project_root.join("source.json"), r#"{"port":1}"#)
            .await
            .expect("write source");
    }
    let config = projected_service_config(
        "source.json",
        "chat/runtime.locald.json",
        BTreeMap::from([(
            "/port".to_owned(),
            Value::String("${services.web.port}".to_owned()),
        )]),
    );
    let first = materialize(
        &root.path().join("data"),
        &first_root,
        &key_for("00000000-0000-4000-8000-000000000001"),
        &config,
        &ServiceRuntimeBindings::new(Some(4101), BTreeMap::new()),
    )
    .await
    .expect("materialize first")
    .expect("first generated set");
    let second = materialize(
        &root.path().join("data"),
        &second_root,
        &key_for("00000000-0000-4000-8000-000000000002"),
        &config,
        &ServiceRuntimeBindings::new(Some(4102), BTreeMap::new()),
    )
    .await
    .expect("materialize second")
    .expect("second generated set");
    let first_projection = first_root.join("chat/runtime.locald.json");
    let second_projection = second_root.join("chat/runtime.locald.json");
    assert_eq!(
        serde_json::from_slice::<Value>(&tokio::fs::read(&first_projection).await.unwrap())
            .unwrap()["port"],
        4101
    );
    assert_eq!(
        serde_json::from_slice::<Value>(&tokio::fs::read(&second_projection).await.unwrap())
            .unwrap()["port"],
        4102
    );
    first.cleanup().await.expect("cleanup first");
    assert!(!first_projection.exists());
    assert!(second_projection.exists());
    second.cleanup().await.expect("cleanup second");
}

#[tokio::test]
async fn project_path_declarations_reject_unsafe_and_duplicate_targets() {
    for invalid in [
        "",
        "/absolute.json",
        "../outside.json",
        "source.json",
        "runtime.toml",
    ] {
        let mut config = LocaldConfig::default();
        config.services.insert(
            "web".to_owned(),
            projected_service_config("source.json", invalid, BTreeMap::new()),
        );
        assert!(
            validate_declarations(&config).is_err(),
            "unsafe project_path unexpectedly admitted: {invalid}"
        );
    }

    let mut duplicate = LocaldConfig::default();
    duplicate.services.insert(
        "web".to_owned(),
        projected_service_config("source.json", "Chat/runtime.locald.json", BTreeMap::new()),
    );
    duplicate.services.insert(
        "worker".to_owned(),
        projected_service_config("other.json", "chat/runtime.locald.json", BTreeMap::new()),
    );
    let error = validate_declarations(&duplicate).expect_err("case-folded collision");
    assert!(error.to_string().contains("case-insensitive filesystem"));
}

#[test]
fn project_path_declarations_reject_unicode_equivalent_targets() {
    for (first, second) in [
        ("Étage/runtime.json", "étage/runtime.json"),
        ("chat/café.json", "chat/cafe\u{301}.json"),
        ("CAFÉ/runtime.json", "cafe\u{301}/runtime.json"),
        ("chat/Σ.json", "chat/ς.json"),
        ("chat/straße.json", "chat/STRASSE.json"),
    ] {
        let mut config = LocaldConfig::default();
        config.services.insert(
            "web".to_owned(),
            projected_service_config("source.json", first, BTreeMap::new()),
        );
        config.services.insert(
            "worker".to_owned(),
            projected_service_config("other.json", second, BTreeMap::new()),
        );
        let error =
            validate_declarations(&config).expect_err("Unicode-equivalent target collision");
        assert!(
            error.to_string().contains("case-insensitive filesystem"),
            "{first} / {second}: {error}"
        );
    }

    let mut distinct = LocaldConfig::default();
    distinct.services.insert(
        "web".to_owned(),
        projected_service_config("source.json", "chat/cafe.json", BTreeMap::new()),
    );
    distinct.services.insert(
        "worker".to_owned(),
        projected_service_config("other.json", "chat/café.json", BTreeMap::new()),
    );
    validate_declarations(&distinct).expect("distinct Unicode names remain available");
}

#[tokio::test]
async fn project_path_preparation_rejects_missing_symlinked_and_foreign_targets() {
    let root = tempdir().expect("create project root");
    tokio::fs::write(root.path().join("source.json"), r#"{"port":1}"#)
        .await
        .expect("write source");
    let config = projected_service_config(
        "source.json",
        "missing/runtime.locald.json",
        BTreeMap::new(),
    );
    assert!(prepare(root.path(), &key(), &config, None).await.is_err());

    tokio::fs::create_dir(root.path().join("chat"))
        .await
        .expect("create package root");
    let foreign = root.path().join("chat/runtime.locald.json");
    tokio::fs::write(&foreign, b"foreign")
        .await
        .expect("write foreign target");
    let config =
        projected_service_config("source.json", "chat/runtime.locald.json", BTreeMap::new());
    assert!(prepare(root.path(), &key(), &config, None).await.is_err());
    tokio::fs::remove_file(&foreign)
        .await
        .expect("remove foreign target");

    #[cfg(unix)]
    {
        std::os::unix::fs::symlink(root.path(), root.path().join("linked"))
            .expect("create ancestor symlink");
        let linked =
            projected_service_config("source.json", "linked/runtime.locald.json", BTreeMap::new());
        assert!(prepare(root.path(), &key(), &linked, None).await.is_err());

        std::os::unix::fs::symlink(root.path().join("source.json"), &foreign)
            .expect("create final symlink");
        assert!(prepare(root.path(), &key(), &config, None).await.is_err());
    }
}

#[tokio::test]
async fn projection_publication_rejects_a_replaced_project_root() {
    let root = tempdir().expect("create project parent");
    let project_root = root.path().join("project");
    tokio::fs::create_dir_all(project_root.join("chat"))
        .await
        .expect("create package root");
    tokio::fs::write(project_root.join("source.json"), r#"{"port":1}"#)
        .await
        .expect("write source");
    let config = projected_service_config(
        "source.json",
        "chat/runtime.locald.json",
        BTreeMap::from([(
            "/port".to_owned(),
            Value::String("${services.web.port}".to_owned()),
        )]),
    );
    let prepared = prepare(&project_root, &key(), &config, None)
        .await
        .expect("prepare projection")
        .expect("prepared set");
    let moved_root = root.path().join("moved-project");
    tokio::fs::rename(&project_root, &moved_root)
        .await
        .expect("move prepared project root");
    tokio::fs::create_dir_all(project_root.join("chat"))
        .await
        .expect("replace project path");

    let error = materialize_prepared(&root.path().join("data"), &key(), &bindings(), &prepared)
        .await
        .expect_err("replaced root rejects projection publication");
    assert!(
        format!("{error:#}").contains("project root identity changed"),
        "unexpected error: {error:#}"
    );
    assert!(
        std::fs::read_dir(project_root.join("chat"))
            .expect("read replacement package")
            .next()
            .is_none()
    );
    assert!(!moved_root.join("chat/runtime.locald.json").exists());
}

#[tokio::test]
async fn dotted_owner_materializes_primary_and_listener_bindings() {
    let root = tempdir().expect("create dotted-service project root");
    tokio::fs::write(
        root.path().join("runtime.json"),
        r#"{"primary":3000,"listener":3001}"#,
    )
    .await
    .expect("write dotted-service source");
    let config = service_config(
        "runtime.json",
        BTreeMap::from([
            (
                "/primary".to_owned(),
                Value::String("${services.api.worker.port}".to_owned()),
            ),
            (
                "/listener".to_owned(),
                Value::String("${services.api.worker.listeners.chat.port}".to_owned()),
            ),
        ]),
    );
    let locald = LocaldConfig {
        services: std::collections::HashMap::from([
            ("api.worker".to_owned(), config.clone()),
            (
                "api.worker.port".to_owned(),
                ServiceConfig::Typed(TypedServiceConfig::Exec(ExecServiceConfig::default())),
            ),
            (
                "api.worker.listeners.chat".to_owned(),
                ServiceConfig::Typed(TypedServiceConfig::Exec(ExecServiceConfig::default())),
            ),
        ]),
        ..LocaldConfig::default()
    };
    validate_declarations(&locald)
        .expect("exact sibling names cannot hide the dotted owner's runtime bindings");
    let key = ServiceKey::new(key().instance(), "api.worker");

    let generated = materialize(
        &root.path().join("data"),
        root.path(),
        &key,
        &config,
        &bindings(),
    )
    .await
    .expect("materialize dotted owner")
    .expect("generated dotted-owner set");
    let value: Value = serde_json::from_slice(
        &tokio::fs::read(generated.path("microfrontends").expect("generated path"))
            .await
            .expect("read dotted-owner output"),
    )
    .expect("parse dotted-owner output");
    assert_eq!(value.pointer("/primary"), Some(&Value::from(4100)));
    assert_eq!(value.pointer("/listener"), Some(&Value::from(4200)));
    generated.cleanup().await.expect("clean generation");
}

#[cfg(unix)]
#[tokio::test]
async fn generated_hierarchy_and_files_are_private() {
    use std::os::unix::fs::PermissionsExt;

    let root = tempdir().expect("create project root");
    tokio::fs::write(root.path().join("runtime.json"), r#"{"port":3000}"#)
        .await
        .expect("write source");
    let data_dir = root.path().join("data");
    let generated_root = data_dir
        .join("instances")
        .join(key().instance().to_string())
        .join("generated");
    let existing_service_root = generated_root.join(key().resource_id());
    tokio::fs::create_dir_all(&existing_service_root)
        .await
        .expect("seed permissive generated hierarchy");
    for directory in [&generated_root, &existing_service_root] {
        tokio::fs::set_permissions(directory, std::fs::Permissions::from_mode(0o755))
            .await
            .expect("seed permissive generated directory");
    }
    let config = service_config(
        "runtime.json",
        BTreeMap::from([(
            "/port".to_owned(),
            Value::String("${services.web.port}".to_owned()),
        )]),
    );

    let generated = materialize(&data_dir, root.path(), &key(), &config, &bindings())
        .await
        .expect("materialize")
        .expect("generated set");
    let service_root = generated
        .generation_dir
        .parent()
        .expect("generation has service root");
    let output = generated.path("microfrontends").expect("generated path");

    for directory in [
        generated_root.as_path(),
        service_root,
        generated.generation_dir.as_path(),
    ] {
        let mode = tokio::fs::metadata(directory)
            .await
            .expect("inspect generated directory")
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(mode, 0o700, "{}", directory.display());
    }
    let file_mode = tokio::fs::metadata(output)
        .await
        .expect("inspect generated file")
        .permissions()
        .mode()
        & 0o777;
    assert_eq!(file_mode, 0o600);
}

#[test]
fn rejects_invalid_source_paths_and_replacement_pointers() {
    for source in ["", "/tmp/source.json", "../source.json", "source.toml"] {
        let config = service_config(source, BTreeMap::new());
        let locald = LocaldConfig {
            services: std::collections::HashMap::from([("web".to_owned(), config)]),
            ..LocaldConfig::default()
        };
        assert!(validate_declarations(&locald).is_err(), "{source}");
    }

    let replacement = Value::from(1);
    for pointer in ["", "options/port", "/options/~2port"] {
        let config = service_config(
            "source.json",
            BTreeMap::from([(pointer.to_owned(), replacement.clone())]),
        );
        let locald = LocaldConfig {
            services: std::collections::HashMap::from([("web".to_owned(), config)]),
            ..LocaldConfig::default()
        };
        assert!(validate_declarations(&locald).is_err(), "{pointer}");
    }

    let config = service_config(
        "source.json",
        BTreeMap::from([
            ("/options".to_owned(), replacement.clone()),
            ("/options/port".to_owned(), replacement),
        ]),
    );
    let locald = LocaldConfig {
        services: std::collections::HashMap::from([("web".to_owned(), config)]),
        ..LocaldConfig::default()
    };
    assert!(validate_declarations(&locald).is_err());

    let case_collision: LocaldConfig = toml::from_str(
        r#"
[project]
name = "case-collision"

[services.web]
command = "serve"

[services.web.generated.Runtime]
source = "runtime.json"

[services.web.generated.runtime]
source = "runtime.json"
"#,
    )
    .expect("parse case-colliding generated files");
    let error = validate_declarations(&case_collision)
        .expect_err("case-insensitive output names must not collide");
    assert!(error.to_string().contains("case-insensitive filesystem"));
}

#[tokio::test]
async fn hyphen_pointer_replaces_object_members_but_never_appends_to_arrays() {
    let root = tempdir().expect("create project root");
    tokio::fs::write(
        root.path().join("runtime.json"),
        r#"{"options":{"-":1},"array":[1]}"#,
    )
    .await
    .expect("write source");

    let object_config = service_config(
        "runtime.json",
        BTreeMap::from([(
            "/options/-".to_owned(),
            Value::String("${services.web.port}".to_owned()),
        )]),
    );
    let object_locald = LocaldConfig {
        services: std::collections::HashMap::from([("web".to_owned(), object_config.clone())]),
        ..LocaldConfig::default()
    };
    validate_declarations(&object_locald).expect("hyphen object member is a valid pointer");
    let generated = materialize(
        &root.path().join("data"),
        root.path(),
        &key(),
        &object_config,
        &bindings(),
    )
    .await
    .expect("materialize object member")
    .expect("generated file declarations");
    let value: Value = serde_json::from_slice(
        &tokio::fs::read(generated.path("microfrontends").expect("generated path"))
            .await
            .expect("read generated file"),
    )
    .expect("parse generated file");
    assert_eq!(value.pointer("/options/-"), Some(&Value::from(4100)));

    let array_config = service_config(
        "runtime.json",
        BTreeMap::from([(
            "/array/-".to_owned(),
            Value::String("${services.web.port}".to_owned()),
        )]),
    );
    let array_locald = LocaldConfig {
        services: std::collections::HashMap::from([("web".to_owned(), array_config.clone())]),
        ..LocaldConfig::default()
    };
    validate_declarations(&array_locald)
        .expect("array append cannot be rejected before the source is known");
    let error = prepare(root.path(), &key(), &array_config, None)
        .await
        .expect_err("generated replacements never append to arrays");
    assert!(format!("{error:#}").contains("does not identify an existing value"));
}

#[test]
fn jsonc_rejects_extensions_beyond_comments_and_trailing_commas() {
    for source in [
        r"{ loose: 1 }",
        r#"{"first": 1 "second": 2}"#,
        r"{'single': 1}",
        r#"{"hex": 0x10}"#,
        r#"{"positive": +1}"#,
    ] {
        let loaded = LoadedSource {
            bytes: source.as_bytes().to_vec(),
            identity: ProjectionFileIdentity::default(),
            fingerprint: SourceFingerprint([0; 32]),
            format: GeneratedFileFormat::Jsonc,
        };
        assert!(parse_source(&loaded).is_err(), "{source}");
    }
}

#[test]
fn jsonc_preserves_null_and_rejects_empty_documents() {
    for source in ["null", "/* comment */ null // trailing comment"] {
        let loaded = LoadedSource {
            bytes: source.as_bytes().to_vec(),
            identity: ProjectionFileIdentity::default(),
            fingerprint: SourceFingerprint([0; 32]),
            format: GeneratedFileFormat::Jsonc,
        };
        assert_eq!(
            parse_source(&loaded).expect("parse JSONC null"),
            Value::Null
        );
    }

    for source in ["", " \n\t", "// comment only"] {
        let loaded = LoadedSource {
            bytes: source.as_bytes().to_vec(),
            identity: ProjectionFileIdentity::default(),
            fingerprint: SourceFingerprint([0; 32]),
            format: GeneratedFileFormat::Jsonc,
        };
        let error = parse_source(&loaded).expect_err("empty JSONC must be rejected");
        assert!(error.to_string().contains("JSONC source is empty"));
    }
}

#[tokio::test]
async fn strict_json_rejects_jsonc_and_cleans_the_staging_generation() {
    let root = tempdir().expect("create project root");
    tokio::fs::write(
        root.path().join("runtime.json"),
        r#"{
            // comments require a .jsonc source
            "port": 3000
        }"#,
    )
    .await
    .expect("write strict JSON source");
    let config = service_config(
        "runtime.json",
        BTreeMap::from([(
            "/port".to_owned(),
            Value::String("${services.web.port}".to_owned()),
        )]),
    );
    let data_dir = root.path().join("data");

    let error = materialize(&data_dir, root.path(), &key(), &config, &bindings())
        .await
        .expect_err("strict JSON source rejects comments");
    assert!(format!("{error:#}").contains("strict JSON"));

    let service_root = data_dir
        .join("instances")
        .join(key().instance().to_string())
        .join("generated")
        .join(key().resource_id());
    let mut entries = tokio::fs::read_dir(service_root)
        .await
        .expect("service root remains inspectable");
    assert!(
        entries
            .next_entry()
            .await
            .expect("read service root")
            .is_none(),
        "a failed render leaves no staging or published generation"
    );
}

#[tokio::test]
async fn missing_pointer_is_rejected_during_preparation_without_publishing_a_generation() {
    let root = tempdir().expect("create project root");
    tokio::fs::write(root.path().join("runtime.json"), r#"{"port":3000}"#)
        .await
        .expect("write source");
    let config = service_config(
        "runtime.json",
        BTreeMap::from([(
            "/missing".to_owned(),
            Value::String("${services.web.port}".to_owned()),
        )]),
    );
    let data_dir = root.path().join("data");

    let error = prepare(root.path(), &key(), &config, None)
        .await
        .expect_err("preparation must validate replacement targets");
    assert!(format!("{error:#}").contains("does not identify an existing value"));
    assert!(
        !data_dir.exists(),
        "preparation must not create runtime output directories"
    );

    let error = materialize(&data_dir, root.path(), &key(), &config, &bindings())
        .await
        .expect_err("replacement must target an existing value");
    assert!(format!("{error:#}").contains("does not identify an existing value"));

    let service_root = data_dir
        .join("instances")
        .join(key().instance().to_string())
        .join("generated")
        .join(key().resource_id());
    let mut entries = tokio::fs::read_dir(service_root)
        .await
        .expect("service root remains inspectable");
    assert!(
        entries
            .next_entry()
            .await
            .expect("read service root")
            .is_none()
    );
}

#[tokio::test]
async fn source_fingerprints_detect_changes_without_exposing_generated_paths() {
    let root = tempdir().expect("create project root");
    let source = root.path().join("runtime.json");
    tokio::fs::write(&source, r#"{"port":3000}"#)
        .await
        .expect("write source");
    let config = service_config(
        "runtime.json",
        BTreeMap::from([(
            "/port".to_owned(),
            Value::String("${services.web.port}".to_owned()),
        )]),
    );
    let generated = materialize(
        &root.path().join("data"),
        root.path(),
        &key(),
        &config,
        &bindings(),
    )
    .await
    .expect("materialize")
    .expect("generated set");

    assert!(generated.sources_match(root.path(), &config).await);
    tokio::fs::write(&source, r#"{"port":3001}"#)
        .await
        .expect("change source");
    assert!(!generated.sources_match(root.path(), &config).await);
}

#[tokio::test]
async fn prepared_snapshot_survives_live_invalid_mutation_and_detects_the_mismatch() {
    let root = tempdir().expect("create project root");
    let source = root.path().join("runtime.json");
    tokio::fs::write(&source, r#"{"port":3000}"#)
        .await
        .expect("write valid source");
    let config = service_config(
        "runtime.json",
        BTreeMap::from([(
            "/port".to_owned(),
            Value::String("${services.web.port}".to_owned()),
        )]),
    );
    let prepared = prepare(root.path(), &key(), &config, None)
        .await
        .expect("prepare valid source")
        .expect("prepared generated files");

    tokio::fs::write(&source, r#"{"port":"#)
        .await
        .expect("replace live source with invalid JSON");

    let generated = materialize_prepared(&root.path().join("data"), &key(), &bindings(), &prepared)
        .await
        .expect("materialize the validated snapshot");
    let output =
        tokio::fs::read_to_string(generated.path("microfrontends").expect("generated path"))
            .await
            .expect("read generated output");
    let value: Value = serde_json::from_str(&output).expect("valid generated JSON");

    assert_eq!(value.pointer("/port"), Some(&Value::from(4100)));
    assert!(generated.matches_prepared(&prepared).await);
    assert!(
        !generated.sources_match(root.path(), &config).await,
        "the invalid live source must queue a later retry without changing this generation"
    );
}

#[tokio::test]
async fn generations_are_instance_scoped_and_instance_cleanup_is_selective() {
    let root = tempdir().expect("create project root");
    tokio::fs::write(root.path().join("runtime.json"), r#"{"port":3000}"#)
        .await
        .expect("write source");
    let config = service_config(
        "runtime.json",
        BTreeMap::from([(
            "/port".to_owned(),
            Value::String("${services.web.port}".to_owned()),
        )]),
    );
    let first_key = key_for("00000000-0000-4000-8000-000000000001");
    let second_key = key_for("00000000-0000-4000-8000-000000000002");
    let data_dir = root.path().join("data");
    let first = materialize(&data_dir, root.path(), &first_key, &config, &bindings())
        .await
        .expect("materialize first instance")
        .expect("first generated set");
    let second = materialize(&data_dir, root.path(), &second_key, &config, &bindings())
        .await
        .expect("materialize second instance")
        .expect("second generated set");
    let first_path = first.path("microfrontends").expect("first path");
    let second_path = second.path("microfrontends").expect("second path");

    assert_ne!(first_path, second_path);
    assert!(
        first_path.starts_with(
            data_dir
                .join("instances")
                .join(first_key.instance().to_string())
        )
    );
    assert!(
        second_path.starts_with(
            data_dir
                .join("instances")
                .join(second_key.instance().to_string())
        )
    );

    cleanup_instance(&data_dir, first_key.instance())
        .await
        .expect("clean first instance");
    assert!(!first_path.exists());
    assert!(second_path.exists());
}

#[tokio::test]
async fn restart_cleanup_removes_catalogued_and_orphan_generated_roots_only() {
    let root = tempdir().expect("create generated restart-cleanup root");
    let data_dir = root.path().join("data");
    let valid_instance = data_dir
        .join("instances")
        .join(key().instance().to_string());
    let orphan_instance = data_dir.join("instances").join("orphaned-instance");
    for instance in [&valid_instance, &orphan_instance] {
        tokio::fs::create_dir_all(instance.join("generated/service/generation"))
            .await
            .expect("create generated restart fixture");
        tokio::fs::write(
            instance.join("generated/service/generation/runtime.json"),
            "{}",
        )
        .await
        .expect("write generated restart fixture");
        tokio::fs::write(instance.join("availability.json"), "{}")
            .await
            .expect("write persistent instance fixture");
    }

    cleanup_all_instances(&data_dir)
        .await
        .expect("clean all generated instance roots");

    for instance in [&valid_instance, &orphan_instance] {
        assert!(!instance.join("generated").exists());
        assert!(instance.join("availability.json").exists());
    }
}

#[tokio::test]
async fn failed_replacement_preserves_the_active_generation() {
    let root = tempdir().expect("create project root");
    tokio::fs::write(root.path().join("runtime.json"), r#"{"port":3000}"#)
        .await
        .expect("write source");
    let config = service_config(
        "runtime.json",
        BTreeMap::from([(
            "/port".to_owned(),
            Value::String("${services.web.port}".to_owned()),
        )]),
    );
    let data_dir = root.path().join("data");
    let active = materialize(&data_dir, root.path(), &key(), &config, &bindings())
        .await
        .expect("materialize active generation")
        .expect("active generated set");
    let active_path = active
        .path("microfrontends")
        .expect("active generated path")
        .to_path_buf();

    let invalid = service_config(
        "runtime.json",
        BTreeMap::from([(
            "/missing".to_owned(),
            Value::String("${services.web.port}".to_owned()),
        )]),
    );
    materialize(&data_dir, root.path(), &key(), &invalid, &bindings())
        .await
        .expect_err("replacement with a missing pointer must fail");

    assert!(
        active_path.exists(),
        "failed candidate rendering must preserve the active generation"
    );
    active.cleanup().await.expect("clean active generation");
}

#[cfg(unix)]
#[tokio::test]
async fn source_symlink_within_the_project_root_remains_supported() {
    let root = tempdir().expect("create project root");
    tokio::fs::create_dir(root.path().join("config"))
        .await
        .expect("create source directory");
    tokio::fs::write(root.path().join("config/runtime.json"), r#"{"port":3000}"#)
        .await
        .expect("write source");
    std::os::unix::fs::symlink("config/runtime.json", root.path().join("runtime.json"))
        .expect("create in-project source symlink");
    let config = service_config(
        "runtime.json",
        BTreeMap::from([(
            "/port".to_owned(),
            Value::String("${services.web.port}".to_owned()),
        )]),
    );

    let generated = materialize(
        &root.path().join("data"),
        root.path(),
        &key(),
        &config,
        &bindings(),
    )
    .await
    .expect("materialize in-project symlink")
    .expect("generated set");
    let output =
        tokio::fs::read_to_string(generated.path("microfrontends").expect("generated path"))
            .await
            .expect("read generated output");
    let value: Value = serde_json::from_str(&output).expect("valid generated JSON");
    assert_eq!(value.pointer("/port"), Some(&Value::from(4100)));
    generated.cleanup().await.expect("clean generation");
}

#[cfg(unix)]
#[tokio::test]
async fn source_symlink_cannot_escape_the_project_root() {
    let root = tempdir().expect("create project root");
    let outside = tempdir().expect("create outside directory");
    let outside_source = outside.path().join("outside.json");
    tokio::fs::write(&outside_source, r#"{"port":3000}"#)
        .await
        .expect("write outside source");
    std::os::unix::fs::symlink(&outside_source, root.path().join("runtime.json"))
        .expect("create escaping symlink");
    let config = service_config(
        "runtime.json",
        BTreeMap::from([(
            "/port".to_owned(),
            Value::String("${services.web.port}".to_owned()),
        )]),
    );

    let error = materialize(
        &root.path().join("data"),
        root.path(),
        &key(),
        &config,
        &bindings(),
    )
    .await
    .expect_err("escaping source must fail");
    assert!(format!("{error:#}").contains("resolves outside project root"));
}

#[cfg(unix)]
#[test]
fn capability_open_rejects_an_ancestor_replaced_with_an_outside_symlink() {
    let root = tempdir().expect("create project root");
    let outside = tempdir().expect("create outside directory");
    let config_dir = root.path().join("config");
    std::fs::create_dir(&config_dir).expect("create source directory");
    std::fs::write(config_dir.join("runtime.json"), r#"{"port":3000}"#)
        .expect("write in-project source");
    std::fs::write(outside.path().join("runtime.json"), r#"{"port":9999}"#)
        .expect("write outside source");

    let canonical_root = std::fs::canonicalize(root.path()).expect("canonicalize project root");
    let root_capability = Dir::open_ambient_dir(&canonical_root, ambient_authority())
        .expect("acquire root capability");

    std::fs::rename(&config_dir, root.path().join("config-original"))
        .expect("move original source directory");
    std::os::unix::fs::symlink(outside.path(), &config_dir)
        .expect("replace nested ancestor with outside symlink");

    open_source_from_root_capability(&root_capability, Path::new("config/runtime.json"))
        .expect_err("root capability must reject an escaping ancestor replacement");
}

#[cfg(unix)]
#[test]
fn capability_open_rejects_a_replaced_project_root() {
    let parent = tempdir().expect("create project parent");
    let project = parent.path().join("project");
    let outside = parent.path().join("outside");
    std::fs::create_dir(&project).expect("create project root");
    std::fs::create_dir(&outside).expect("create outside root");
    std::fs::write(project.join("runtime.json"), r#"{"port":3000}"#)
        .expect("write in-project source");
    std::fs::write(outside.join("runtime.json"), r#"{"port":9999}"#).expect("write outside source");

    let canonical_root = std::fs::canonicalize(&project).expect("canonicalize project root");
    let original_metadata =
        std::fs::symlink_metadata(&canonical_root).expect("inspect original project root");
    let original_identity = projection_file_identity_from_std(&original_metadata);

    std::fs::rename(&project, parent.path().join("project-original"))
        .expect("move original project root");
    std::os::unix::fs::symlink(&outside, &project)
        .expect("replace project root with outside symlink");

    open_source_under_project_capability(
        &canonical_root,
        Path::new("runtime.json"),
        &original_identity,
    )
    .expect_err("root identity check must reject a substituted capability root");
}

#[cfg(unix)]
#[tokio::test]
async fn special_source_is_rejected_without_waiting_for_a_writer() {
    let root = tempdir().expect("create project root");
    let source = root.path().join("runtime.json");
    let output = std::process::Command::new("mkfifo")
        .arg(&source)
        .output()
        .expect("create FIFO source");
    assert!(
        output.status.success(),
        "mkfifo failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let config = service_config(
        "runtime.json",
        BTreeMap::from([(
            "/port".to_owned(),
            Value::String("${services.web.port}".to_owned()),
        )]),
    );

    let (completed_tx, completed_rx) = std::sync::mpsc::channel();
    let watchdog_source = source.clone();
    let watchdog = std::thread::spawn(move || -> std::io::Result<()> {
        use std::os::unix::fs::OpenOptionsExt;

        if completed_rx
            .recv_timeout(std::time::Duration::from_secs(6))
            .is_ok()
        {
            return Ok(());
        }
        std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .custom_flags(libc::O_NONBLOCK)
            .open(watchdog_source)?;
        Ok(())
    });
    let result = tokio::time::timeout(
        std::time::Duration::from_secs(5),
        prepare(root.path(), &key(), &config, None),
    )
    .await;
    if result.is_ok() {
        let _ = completed_tx.send(());
    } else {
        drop(completed_tx);
    }
    watchdog
        .join()
        .expect("FIFO regression watchdog must not panic")
        .expect("FIFO regression watchdog must release a blocked reader");
    let error = result
        .expect("special-file rejection must not wait for a writer")
        .expect_err("FIFO generated source must fail closed");
    assert!(format!("{error:#}").contains("not a regular file"));
}

#[tokio::test]
async fn oversized_sources_fail_before_parsing_or_publication() {
    let root = tempdir().expect("create project root");
    tokio::fs::write(
        root.path().join("runtime.json"),
        vec![b' '; MAX_GENERATED_SOURCE_BYTES + 1],
    )
    .await
    .expect("write oversized source");
    let config = service_config(
        "runtime.json",
        BTreeMap::from([(
            "/port".to_owned(),
            Value::String("${services.web.port}".to_owned()),
        )]),
    );
    let data_dir = root.path().join("data");

    let error = materialize(&data_dir, root.path(), &key(), &config, &bindings())
        .await
        .expect_err("oversized source must fail");
    assert!(format!("{error:#}").contains("maximum supported size"));
    let service_root = data_dir
        .join("instances")
        .join(key().instance().to_string())
        .join("generated")
        .join(key().resource_id());
    let mut entries = tokio::fs::read_dir(service_root)
        .await
        .expect("service root remains inspectable");
    assert!(
        entries
            .next_entry()
            .await
            .expect("read service root")
            .is_none()
    );
}
