use super::published::*;
use super::reconcile::*;
use super::records::*;
use super::*;
use crate::DomainPattern;
use crate::domain::{DomainClaim, DomainName, DomainTarget};
use crate::identity::{IdentityError, ProjectInstanceId, resolve_git_project_identity};
use crate::service::ServiceKey;
use std::collections::{BTreeMap, BTreeSet};
use std::io;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::UNIX_EPOCH;
use tempfile::TempDir;

struct Fixture {
    _temp: TempDir,
    data: PathBuf,
}

impl Fixture {
    fn new() -> Self {
        let temp = tempfile::tempdir().expect("create fixture directory");
        let data = temp.path().join("data");
        std::fs::create_dir(&data).expect("create data directory");
        Self { _temp: temp, data }
    }

    fn paths(&self) -> CatalogPaths {
        CatalogPaths::for_data_dir(&self.data)
    }

    fn project(&self, name: &str) -> PathBuf {
        let path = self._temp.path().join(name);
        std::fs::create_dir(&path).expect("create project directory");
        path
    }

    fn git_project(&self, name: &str) -> PathBuf {
        let path = self.project(name);
        git(&path, &["init", "-b", "main"]);
        git(&path, &["config", "user.name", "locald tests"]);
        git(&path, &["config", "user.email", "locald@example.test"]);
        std::fs::write(path.join("locald.toml"), "[project]\nname = \"test\"\n")
            .expect("write project config");
        git(&path, &["add", "locald.toml"]);
        git(&path, &["commit", "-m", "initial"]);
        path
    }

    fn linked_worktree(&self, repository: &Path, name: &str, branch: &str) -> PathBuf {
        let path = self._temp.path().join(name);
        git(
            repository,
            &[
                "worktree",
                "add",
                "-b",
                branch,
                path.to_str().expect("UTF-8 worktree path"),
            ],
        );
        path
    }
}

fn remove_published_projection_fields(value: &mut Value) {
    let object = value.as_object_mut().expect("catalog fixture object");
    object.remove("published_services");
    object.remove("retired_configuration_revisions");
    for record in object["instances"]
        .as_object_mut()
        .expect("catalog fixture instances")
        .values_mut()
    {
        record
            .as_object_mut()
            .expect("catalog fixture instance")
            .remove("configuration_revision");
    }
}

fn catalog_fixture_bytes(
    catalog: &ProjectCatalog,
    version: u32,
    include_domain_index: bool,
) -> Vec<u8> {
    let mut value = serde_json::to_value(catalog).expect("serialize catalog fixture");
    value["version"] = Value::from(version);
    if version < CATALOG_VERSION {
        remove_published_projection_fields(&mut value);
    }
    if !include_domain_index {
        value
            .as_object_mut()
            .expect("catalog fixture object")
            .remove("domain_index");
    }
    let mut bytes = serde_json::to_vec_pretty(&value).expect("encode catalog fixture");
    bytes.push(b'\n');
    bytes
}

fn catalog_fixture_version(bytes: &[u8]) -> u64 {
    serde_json::from_slice::<Value>(bytes)
        .expect("parse catalog fixture")
        .get("version")
        .and_then(Value::as_u64)
        .expect("unsigned catalog fixture version")
}

#[tokio::test]
async fn empty_initialization_writes_a_deterministic_versioned_catalog() {
    let fixture = Fixture::new();
    let paths = fixture.paths();

    let first = ProjectCatalog::load_from_paths(paths.clone())
        .await
        .expect("initialize catalog");
    let first_bytes = tokio::fs::read(&paths.catalog)
        .await
        .expect("read first catalog");
    let second = ProjectCatalog::load_from_paths(paths.clone())
        .await
        .expect("reopen catalog");
    let second_bytes = tokio::fs::read(&paths.catalog)
        .await
        .expect("read second catalog");

    assert_eq!(first, second);
    assert_eq!(first_bytes, second_bytes);
    assert_eq!(
        catalog_fixture_version(&first_bytes),
        u64::from(CATALOG_VERSION)
    );
}

fn published_admission(
    instance_id: ProjectInstanceId,
    domain: &str,
) -> (Vec<DomainClaim>, PublishedServiceAdmission) {
    let domain = domain.parse::<DomainName>().expect("published test domain");
    let pattern = DomainPattern::exact(domain.clone());
    (
        vec![DomainClaim::service(
            domain.clone(),
            instance_id,
            "app:workbench".to_owned(),
        )],
        PublishedServiceAdmission {
            service_name: ServiceName::new("workbench"),
            origin: SemanticOrigin::https(&domain, 443),
            domain_claims: BTreeSet::from([pattern]),
            health_policy: PublishedHttpHealthPolicy::new("/health", 1, 5)
                .expect("published health policy"),
        },
    )
}

#[tokio::test]
async fn published_configuration_advances_one_revision_and_round_trips() {
    let fixture = Fixture::new();
    let paths = fixture.paths();
    let project = fixture.project("published-round-trip");
    let mut catalog = ProjectCatalog::load_from_paths(paths.clone())
        .await
        .expect("initialize catalog");
    let instance_id = catalog
        .register_project(
            ProjectCatalog::discover(project)
                .await
                .expect("discover project"),
            Some("app".to_owned()),
        )
        .expect("register project");
    let (claims, admission) = published_admission(instance_id, "workbench.app.localhost");

    let revision = catalog
        .replace_configuration_projection(instance_id, claims, [admission])
        .expect("admit published configuration");
    assert_eq!(revision, 1);
    let declaration = catalog
        .published_declaration(instance_id, "workbench")
        .expect("published declaration");
    assert_eq!(declaration.configuration_revision, revision);
    assert_eq!(
        declaration.origin.as_str(),
        "https://workbench.app.localhost"
    );
    assert_eq!(
        catalog.published_declaration_by_key(&ServiceKey::new(instance_id, "workbench")),
        Some(declaration)
    );
    let (same_claims, same_admission) = published_admission(instance_id, "workbench.app.localhost");
    assert!(
        catalog
            .configuration_projection_matches(instance_id, same_claims, [same_admission])
            .expect("compare unchanged published projection")
    );
    let (changed_claims, changed_admission) =
        published_admission(instance_id, "other.app.localhost");
    assert!(
        !catalog
            .configuration_projection_matches(instance_id, changed_claims, [changed_admission],)
            .expect("compare changed published projection")
    );
    assert_eq!(catalog.configuration_revision(instance_id), Some(revision));

    catalog.save().await.expect("persist published catalog");
    let reopened = ProjectCatalog::load_from_paths(paths)
        .await
        .expect("reload published catalog");
    assert_eq!(reopened, catalog);
}

#[tokio::test]
async fn every_configuration_admission_advances_revision_and_can_remove_publication() {
    let fixture = Fixture::new();
    let project = fixture.project("published-revision");
    let mut catalog = ProjectCatalog::with_path(fixture.paths().catalog);
    let instance_id = catalog
        .register_project(
            ProjectCatalog::discover(project)
                .await
                .expect("discover project"),
            Some("app".to_owned()),
        )
        .expect("register project");
    let (claims, admission) = published_admission(instance_id, "workbench.app.localhost");
    assert_eq!(
        catalog
            .replace_configuration_projection(instance_id, claims.clone(), [admission])
            .expect("admit first generation"),
        1
    );
    assert_eq!(
        catalog
            .replace_configuration_projection(instance_id, claims, std::iter::empty(),)
            .expect("admit managed-only generation"),
        2
    );
    assert!(
        catalog
            .published_declarations_for_instance(instance_id)
            .is_none()
    );
    assert_eq!(catalog.configuration_revision(instance_id), Some(2));
}

#[tokio::test]
async fn published_projection_rejects_mismatched_identity_revision_and_claims() {
    let fixture = Fixture::new();
    let project = fixture.project("published-invalid");
    let mut catalog = ProjectCatalog::with_path(fixture.paths().catalog);
    let instance_id = catalog
        .register_project(
            ProjectCatalog::discover(project)
                .await
                .expect("discover project"),
            Some("app".to_owned()),
        )
        .expect("register project");
    let (claims, admission) = published_admission(instance_id, "workbench.app.localhost");
    catalog
        .replace_configuration_projection(instance_id, claims, [admission])
        .expect("admit published configuration");

    let before_legacy_replacement = catalog.clone();
    let error = catalog
        .replace_domain_claims(
            instance_id,
            [DomainClaim::service(
                "other.app.localhost"
                    .parse()
                    .expect("replacement test domain"),
                instance_id,
                "app:workbench".to_owned(),
            )],
        )
        .expect_err("legacy claim replacement must not split the published projection");
    assert!(error.to_string().contains("published service"));
    assert_eq!(catalog, before_legacy_replacement);

    let declarations = catalog
        .published_services
        .get_mut(&instance_id)
        .expect("published instance declarations");
    declarations
        .get_mut(&ServiceName::new("workbench"))
        .expect("published declaration")
        .configuration_revision = 2;
    let error = catalog
        .validate()
        .expect_err("revision mismatch must fail closed");
    assert!(error.to_string().contains("configuration revision"));
}

#[tokio::test]
async fn forgetting_an_instance_removes_its_published_projection() {
    let fixture = Fixture::new();
    let project = fixture.project("published-forget");
    let mut catalog = ProjectCatalog::with_path(fixture.paths().catalog);
    let instance_id = catalog
        .register_project(
            ProjectCatalog::discover(project.clone())
                .await
                .expect("discover project"),
            Some("app".to_owned()),
        )
        .expect("register project");
    let (claims, admission) = published_admission(instance_id, "workbench.app.localhost");
    catalog
        .replace_configuration_projection(instance_id, claims, [admission])
        .expect("admit published configuration");

    assert!(
        catalog
            .unregister_project(&project)
            .expect("forget project")
    );
    assert!(catalog.published_declarations().next().is_none());
    assert!(
        catalog
            .domain_index()
            .domain_for_service(instance_id, "app:workbench")
            .is_none()
    );
    catalog.validate().expect("validate forgotten catalog");
}

#[tokio::test]
async fn forgetting_and_readmitting_same_git_instance_advances_past_retired_revision() {
    let fixture = Fixture::new();
    let project = fixture.git_project("published-git-readmit");
    let mut catalog = ProjectCatalog::with_path(fixture.paths().catalog);
    let instance_id = catalog
        .register_project(
            ProjectCatalog::discover(project.clone())
                .await
                .expect("discover Git project"),
            Some("app".to_owned()),
        )
        .expect("register Git project");
    let (claims, admission) = published_admission(instance_id, "workbench.app.localhost");
    assert_eq!(
        catalog
            .replace_configuration_projection(instance_id, claims, [admission])
            .expect("admit first Git declaration"),
        1
    );

    assert!(
        catalog
            .unregister_project(&project)
            .expect("forget Git project")
    );
    assert_eq!(
        catalog
            .retired_configuration_revisions()
            .collect::<BTreeMap<_, _>>()
            .get(&instance_id),
        Some(&1)
    );

    catalog.save().await.expect("persist retired Git revision");
    let mut catalog = ProjectCatalog::load_from_paths(fixture.paths())
        .await
        .expect("reopen catalog with retired Git revision");
    assert_eq!(
        catalog
            .retired_configuration_revisions()
            .collect::<BTreeMap<_, _>>()
            .get(&instance_id),
        Some(&1)
    );

    let rediscovered = catalog
        .register_project(
            ProjectCatalog::discover(project)
                .await
                .expect("rediscover same Git project"),
            Some("app".to_owned()),
        )
        .expect("re-register same Git project");
    assert_eq!(rediscovered, instance_id);
    assert_eq!(catalog.configuration_revision(instance_id), Some(1));
    assert!(catalog.retired_configuration_revisions().next().is_none());
    let (claims, admission) = published_admission(instance_id, "workbench.app.localhost");
    assert_eq!(
        catalog
            .replace_configuration_projection(instance_id, claims, [admission])
            .expect("admit post-forget Git declaration"),
        2
    );
    catalog
        .validate()
        .expect("validate re-admitted Git catalog");
}

#[tokio::test]
async fn sandbox_origin_drift_requires_explicit_readmission() {
    let fixture = Fixture::new();
    let project = fixture.project("published-sandbox");
    let mut catalog = ProjectCatalog::with_path(fixture.paths().catalog);
    let instance_id = catalog
        .register_project(
            ProjectCatalog::discover(project)
                .await
                .expect("discover project"),
            Some("app".to_owned()),
        )
        .expect("register project");
    let (claims, mut admission) = published_admission(instance_id, "workbench.app.localhost");
    admission.origin = SemanticOrigin::https(
        &"workbench.app.localhost".parse().expect("sandbox domain"),
        8443,
    );
    catalog
        .replace_configuration_projection(instance_id, claims, [admission])
        .expect("admit sandbox configuration");

    catalog
        .validate_published_origins_for_https_port(8443)
        .expect("matching sandbox listener");
    let error = catalog
        .validate_published_origins_for_https_port(9443)
        .expect_err("drifted sandbox listener must fail closed");
    assert!(error.to_string().contains("explicitly re-admit"));
}

#[tokio::test]
async fn malformed_current_v6_health_policy_fails_without_rewrite() {
    let fixture = Fixture::new();
    let paths = fixture.paths();
    let project = fixture.project("published-invalid-health");
    let mut catalog = ProjectCatalog::with_path(paths.catalog.clone());
    let instance_id = catalog
        .register_project(
            ProjectCatalog::discover(project)
                .await
                .expect("discover project"),
            Some("app".to_owned()),
        )
        .expect("register project");
    let (claims, admission) = published_admission(instance_id, "workbench.app.localhost");
    catalog
        .replace_configuration_projection(instance_id, claims, [admission])
        .expect("admit published configuration");

    for (path, interval, timeout) in [
        ("/a/../ready", 1, 5),
        ("/a/%2E%2e/ready", 1, 5),
        ("/ready", 61, 5),
        ("/ready", 1, 11),
    ] {
        let declaration = catalog
            .published_services
            .get_mut(&instance_id)
            .expect("published declarations")
            .get_mut(&ServiceName::new("workbench"))
            .expect("published workbench declaration");
        declaration.health_policy.path = path.to_owned();
        declaration.health_policy.interval_secs = interval;
        declaration.health_policy.timeout_secs = timeout;
        let mut bytes = serde_json::to_vec_pretty(&catalog).expect("encode malformed catalog");
        bytes.push(b'\n');
        tokio::fs::write(&paths.catalog, &bytes)
            .await
            .expect("write malformed catalog");
        ProjectCatalog::load_from_paths(paths.clone())
            .await
            .expect_err("malformed current-v6 health policy must fail closed");
        assert_eq!(
            tokio::fs::read(&paths.catalog)
                .await
                .expect("read preserved malformed catalog"),
            bytes
        );
    }
}

#[tokio::test]
async fn unsupported_predecessor_catalog_versions_fail_closed_without_rewrite() {
    let fixture = Fixture::new();
    let paths = fixture.paths();
    let catalog = ProjectCatalog::with_path(paths.catalog.clone());

    for version in 2..CATALOG_VERSION {
        let mut value = serde_json::to_value(&catalog).expect("serialize current catalog");
        value["version"] = Value::from(version);
        let mut bytes =
            serde_json::to_vec_pretty(&value).expect("encode unsupported predecessor catalog");
        bytes.push(b'\n');
        tokio::fs::write(&paths.catalog, &bytes)
            .await
            .expect("write predecessor catalog");

        let error = ProjectCatalog::load_from_paths(paths.clone())
            .await
            .expect_err("predecessor catalog must fail closed");
        assert!(matches!(
            error,
            CatalogError::UnsupportedVersion {
                found,
                expected: CATALOG_VERSION,
                ..
            } if found == u64::from(version)
        ));
        let recovery_error =
            ProjectCatalog::load_from_paths_for_lifecycle_recovery(paths.clone(), false)
                .await
                .expect_err("recovery loader must reject predecessor catalog");
        assert!(matches!(
            recovery_error,
            CatalogError::UnsupportedVersion {
                found,
                expected: CATALOG_VERSION,
                ..
            } if found == u64::from(version)
        ));
        assert_eq!(
            tokio::fs::read(&paths.catalog)
                .await
                .expect("read preserved predecessor catalog"),
            bytes
        );
    }
}

#[tokio::test]
async fn lifecycle_recovery_builds_legacy_catalog_without_publishing_it() {
    let fixture = Fixture::new();
    let paths = fixture.paths();
    let missing = fixture._temp.path().join("legacy-only-project");
    let registry = serde_json::json!({
        "projects": {
            missing.to_string_lossy().as_ref(): {
                "path": missing,
                "name": "legacy-only",
                "pinned": true,
                "last_seen": UNIX_EPOCH
            }
        }
    });
    tokio::fs::write(
        &paths.legacy_registry,
        serde_json::to_vec_pretty(&registry).expect("serialize legacy registry"),
    )
    .await
    .expect("write legacy registry");

    let candidate = ProjectCatalog::load_from_paths_for_lifecycle_recovery(paths.clone(), true)
        .await
        .expect("build read-only legacy candidate");

    assert_eq!(candidate.storage_path(), paths.catalog);
    assert_eq!(candidate.unresolved_legacy.len(), 1);
    assert!(!paths.catalog.exists());
}

#[tokio::test]
async fn lifecycle_recovery_does_not_reimport_legacy_state_when_catalog_is_missing() {
    let fixture = Fixture::new();
    let paths = fixture.paths();
    tokio::fs::write(&paths.legacy_registry, br#"{"projects":{}}"#)
        .await
        .expect("write stale legacy registry");

    let error = ProjectCatalog::load_from_paths_for_lifecycle_recovery(paths.clone(), false)
        .await
        .expect_err("v2 recovery must require its authoritative catalog");

    assert!(matches!(error, CatalogError::InvalidData { .. }));
    assert!(error.to_string().contains("lifecycle-v2"));
    assert!(!paths.catalog.exists());
}

#[tokio::test]
async fn legacy_locator_sources_are_unioned_without_parsing_attachment_variants() {
    let fixture = Fixture::new();
    let paths = fixture.paths();
    let missing = fixture._temp.path().join("missing");
    let missing_text = missing.to_string_lossy();
    let registry = serde_json::json!({
        "projects": {
            missing_text.as_ref(): {
                "path": missing,
                "name": "legacy",
                "pinned": true,
                "last_seen": UNIX_EPOCH
            }
        }
    });
    let attachments = serde_json::json!({
        "attachments": {
            missing_text.as_ref(): [{
                "project_path": missing,
                "source": { "Runtime": { "token": "opaque" } },
                "created_at": UNIX_EPOCH
            }]
        },
        "manually_stopped": [missing]
    });
    let runtime = serde_json::json!({
        "services": [{ "path": missing }]
    });
    tokio::fs::write(
        &paths.legacy_registry,
        serde_json::to_vec_pretty(&registry).expect("serialize registry"),
    )
    .await
    .expect("write registry");
    tokio::fs::write(
        &paths.legacy_attachments,
        serde_json::to_vec_pretty(&attachments).expect("serialize attachments"),
    )
    .await
    .expect("write attachments");
    tokio::fs::write(
        &paths.legacy_runtime_state,
        serde_json::to_vec_pretty(&runtime).expect("serialize runtime"),
    )
    .await
    .expect("write runtime");

    let catalog = ProjectCatalog::load_from_paths(paths)
        .await
        .expect("import locator evidence");
    let record = catalog
        .unresolved_legacy
        .get(&crate::normalize_project_locator(&missing).expect("normalize missing locator"))
        .expect("missing path is unresolved");

    assert_eq!(record.display_name.as_deref(), Some("legacy"));
    assert!(record.pinned);
    assert_eq!(
        record.sources,
        BTreeSet::from([
            LegacyLocatorSource::Registry,
            LegacyLocatorSource::Attachment,
            LegacyLocatorSource::ManualStop,
            LegacyLocatorSource::RuntimeState,
        ])
    );
    assert!(catalog.instances.is_empty());
}

#[cfg(unix)]
#[tokio::test]
async fn dangling_legacy_symlink_remains_unresolved_evidence() {
    let fixture = Fixture::new();
    let paths = fixture.paths();
    let missing_target = fixture._temp.path().join("missing-target");
    let dangling = fixture._temp.path().join("dangling-project");
    std::os::unix::fs::symlink(&missing_target, &dangling).expect("create dangling symlink");
    let dangling_text = dangling.to_string_lossy();
    let registry = serde_json::json!({
        "projects": {
            dangling_text.as_ref(): {
                "path": dangling,
                "name": "dangling",
                "pinned": false,
                "last_seen": UNIX_EPOCH
            }
        }
    });
    tokio::fs::write(
        &paths.legacy_registry,
        serde_json::to_vec_pretty(&registry).expect("serialize registry"),
    )
    .await
    .expect("write registry");

    let catalog = ProjectCatalog::load_from_paths(paths)
        .await
        .expect("preserve dangling legacy evidence");

    assert!(catalog.unresolved_legacy.contains_key(
        &crate::normalize_project_locator(&dangling).expect("normalize dangling locator")
    ));
    assert!(catalog.instances.is_empty());
}

#[cfg(unix)]
#[tokio::test]
async fn current_v5_unresolved_alias_mutations_match_the_normalized_locator() {
    let fixture = Fixture::new();
    let paths = fixture.paths();
    let real_parent = fixture._temp.path().join("real-parent");
    let alias_parent = fixture._temp.path().join("alias-parent");
    std::fs::create_dir(&real_parent).expect("create real locator parent");
    std::os::unix::fs::symlink(&real_parent, &alias_parent).expect("create locator alias");
    let raw_alias = alias_parent.join("missing-project");
    let normalized = crate::normalize_project_locator(&raw_alias)
        .expect("normalize missing locator through alias");
    assert_ne!(raw_alias, normalized);

    let mut catalog = ProjectCatalog::with_path(paths.catalog.clone());
    catalog.unresolved_legacy.insert(
        raw_alias.clone(),
        UnresolvedLegacyProject {
            path: raw_alias.clone(),
            display_name: Some("aliased legacy project".to_owned()),
            pinned: false,
            last_seen: Some(UNIX_EPOCH),
            sources: BTreeSet::from([LegacyLocatorSource::Registry]),
        },
    );
    catalog.save().await.expect("persist current v5 catalog");
    let before_reload = tokio::fs::read(&paths.catalog)
        .await
        .expect("read current v5 catalog before reload");

    let mut reopened = ProjectCatalog::load_from_paths(paths.clone())
        .await
        .expect("reload current v5 catalog");

    assert_eq!(
        tokio::fs::read(&paths.catalog)
            .await
            .expect("read current v5 catalog after reload"),
        before_reload
    );
    assert!(reopened.unresolved_legacy.contains_key(&raw_alias));
    assert!(!reopened.unresolved_legacy.contains_key(&normalized));

    assert!(reopened.pin_project(&normalized));
    assert!(reopened.unresolved_legacy[&raw_alias].pinned);
    assert!(reopened.unpin_project(&normalized));
    assert!(!reopened.unresolved_legacy[&raw_alias].pinned);
    assert!(
        reopened
            .unregister_project(&normalized)
            .expect("unregister normalized unresolved alias")
    );
    assert!(!reopened.unresolved_legacy.contains_key(&raw_alias));
}

#[cfg(unix)]
#[tokio::test]
async fn legacy_locator_resolution_errors_remain_unresolved_evidence() {
    let fixture = Fixture::new();
    let paths = fixture.paths();
    let looped = fixture._temp.path().join("looped-project");
    std::os::unix::fs::symlink(&looped, &looped).expect("create symlink loop");
    let resolution_error = tokio::fs::canonicalize(&looped)
        .await
        .expect_err("symlink loop must not resolve");
    assert_ne!(resolution_error.kind(), io::ErrorKind::NotFound);

    let looped_text = looped.to_string_lossy();
    let registry = serde_json::json!({
        "projects": {
            looped_text.as_ref(): {
                "path": looped,
                "name": "looped",
                "pinned": false,
                "last_seen": UNIX_EPOCH
            }
        }
    });
    tokio::fs::write(
        &paths.legacy_registry,
        serde_json::to_vec_pretty(&registry).expect("serialize registry"),
    )
    .await
    .expect("write registry");

    let catalog = ProjectCatalog::load_from_paths(paths)
        .await
        .expect("preserve unresolvable legacy evidence");

    assert!(catalog.unresolved_legacy.contains_key(&looped));
    assert!(catalog.instances.is_empty());
}

#[tokio::test]
async fn unavailable_git_identity_during_legacy_import_remains_unresolved_evidence() {
    let fixture = Fixture::new();
    let paths = fixture.paths();
    let root = fixture.git_project("legacy-linked-root");
    let linked = fixture._temp.path().join("legacy-linked-broken");
    let linked_text = linked.to_str().expect("UTF-8 linked worktree path");
    git(
        &root,
        &["worktree", "add", "-b", "legacy-linked", linked_text],
    );
    let discovery = ProjectCatalog::discover(linked.clone())
        .await
        .expect("discover linked worktree before breaking it");
    let resolved = match discovery {
        ProjectDiscovery::Git { resolved, .. } => resolved,
        ProjectDiscovery::NonGit { .. } => panic!("expected Git discovery"),
    };
    let linked_text = linked.to_string_lossy();
    let registry = serde_json::json!({
        "projects": {
            linked_text.as_ref(): {
                "path": linked,
                "name": "legacy-linked",
                "pinned": true,
                "last_seen": UNIX_EPOCH
            }
        }
    });
    tokio::fs::write(
        &paths.legacy_registry,
        serde_json::to_vec_pretty(&registry).expect("serialize registry"),
    )
    .await
    .expect("write registry");
    let unavailable_admin = fixture._temp.path().join("unavailable-legacy-admin");
    std::fs::rename(&resolved.worktree_git_dir, &unavailable_admin)
        .expect("make linked Git metadata unavailable");

    let catalog = ProjectCatalog::load_from_paths(paths)
        .await
        .expect("preserve unavailable Git identity as legacy evidence");
    let record = catalog
        .unresolved_legacy
        .get(&crate::normalize_project_locator(&linked).expect("normalize linked locator"))
        .expect("unavailable linked worktree remains unresolved");

    assert_eq!(record.display_name.as_deref(), Some("legacy-linked"));
    assert!(record.pinned);
    assert_eq!(
        record.sources,
        BTreeSet::from([LegacyLocatorSource::Registry])
    );
    assert!(catalog.instances.is_empty());
    let error = ProjectCatalog::discover(linked)
        .await
        .expect_err("direct discovery still reports the broken worktree");
    assert!(matches!(
        error,
        CatalogError::Identity(IdentityError::BrokenWorktree { .. })
    ));
    assert!(error.to_string().contains("git worktree repair"));
}

#[tokio::test]
async fn invalid_marker_still_blocks_initial_legacy_import() {
    let fixture = Fixture::new();
    let paths = fixture.paths();
    let project = fixture.git_project("invalid-legacy-marker");
    let resolved = resolve_git_project_identity(&project).expect("create identity markers");
    let marker = resolved.worktree_git_dir.join("locald/worktree-id");
    std::fs::write(&marker, "v1 definitely-not-a-uuid\n").expect("corrupt worktree marker");
    let project_text = project.to_string_lossy();
    let registry = serde_json::json!({
        "projects": {
            project_text.as_ref(): {
                "path": project,
                "name": "invalid-marker",
                "pinned": false,
                "last_seen": UNIX_EPOCH
            }
        }
    });
    tokio::fs::write(
        &paths.legacy_registry,
        serde_json::to_vec_pretty(&registry).expect("serialize registry"),
    )
    .await
    .expect("write registry");

    let error = ProjectCatalog::load_from_paths(paths.clone())
        .await
        .expect_err("invalid marker must block initial import");

    assert!(matches!(
        error,
        CatalogError::Identity(IdentityError::InvalidMarker { .. })
    ));
    assert!(!paths.catalog.exists());
}

#[cfg(unix)]
#[tokio::test]
async fn clean_preserves_uninspectable_legacy_evidence_and_forgets_missing_peer() {
    let fixture = Fixture::new();
    let paths = fixture.paths();
    let looped = fixture._temp.path().join("looped-during-clean");
    let missing = fixture._temp.path().join("missing-during-clean");
    std::os::unix::fs::symlink(&looped, &looped).expect("create symlink loop");
    let looped_text = looped.to_string_lossy();
    let missing_text = missing.to_string_lossy();
    let registry = serde_json::json!({
        "projects": {
            looped_text.as_ref(): {
                "path": looped,
                "name": "looped",
                "pinned": false,
                "last_seen": UNIX_EPOCH
            },
            missing_text.as_ref(): {
                "path": missing,
                "name": "missing",
                "pinned": false,
                "last_seen": UNIX_EPOCH
            }
        }
    });
    tokio::fs::write(
        &paths.legacy_registry,
        serde_json::to_vec_pretty(&registry).expect("serialize registry"),
    )
    .await
    .expect("write registry");
    let mut catalog = ProjectCatalog::load_from_paths(paths)
        .await
        .expect("import unresolved legacy evidence");

    assert_eq!(
        catalog
            .prune_missing_projects()
            .expect("clean other records while preserving uninspectable evidence"),
        1
    );
    assert!(catalog.unresolved_legacy.contains_key(&looped));
    assert!(!catalog.unresolved_legacy.contains_key(&missing));
}

#[tokio::test]
async fn present_git_legacy_path_receives_its_git_backed_identity() {
    let fixture = Fixture::new();
    let paths = fixture.paths();
    let project = fixture.git_project("git-project");
    let project_text = project.to_string_lossy();
    let registry = serde_json::json!({
        "projects": {
            project_text.as_ref(): {
                "path": project,
                "name": "git-project",
                "pinned": false,
                "last_seen": UNIX_EPOCH
            }
        }
    });
    tokio::fs::write(
        &paths.legacy_registry,
        serde_json::to_vec_pretty(&registry).expect("serialize registry"),
    )
    .await
    .expect("write registry");

    let expected = resolve_git_project_identity(&project).expect("resolve expected identity");
    let catalog = ProjectCatalog::load_from_paths(paths)
        .await
        .expect("import Git project");

    assert!(
        catalog
            .instances
            .contains_key(&expected.identity.project_instance_id)
    );
    assert_eq!(
        catalog
            .legacy_paths
            .get(&crate::normalize_project_locator(&project).expect("normalize Git locator")),
        Some(&expected.identity.project_instance_id)
    );
}

#[tokio::test]
async fn present_non_git_project_keeps_its_random_identity_after_reopen() {
    let fixture = Fixture::new();
    let paths = fixture.paths();
    let project = fixture.project("plain-project");
    let project_text = project.to_string_lossy();
    let registry = serde_json::json!({
        "projects": {
            project_text.as_ref(): {
                "path": project,
                "name": "plain",
                "pinned": false,
                "last_seen": UNIX_EPOCH
            }
        }
    });
    tokio::fs::write(
        &paths.legacy_registry,
        serde_json::to_vec_pretty(&registry).expect("serialize registry"),
    )
    .await
    .expect("write registry");

    let first = ProjectCatalog::load_from_paths(paths.clone())
        .await
        .expect("import non-Git project");
    let first_id = first.instances.keys().next().copied().expect("instance ID");
    let second = ProjectCatalog::load_from_paths(paths)
        .await
        .expect("reopen non-Git project");

    assert!(second.instances.contains_key(&first_id));
    assert!(matches!(
        &second.instances[&first_id].origin,
        ProjectInstanceOrigin::NonGit
    ));
}

#[tokio::test]
async fn reappearing_non_git_project_reuses_its_identity_and_metadata() {
    let fixture = Fixture::new();
    let paths = fixture.paths();
    let project = fixture.project("returning-plain-project");
    let mut catalog = ProjectCatalog::load_from_paths(paths.clone())
        .await
        .expect("initialize catalog");
    let discovery = ProjectCatalog::discover(project.clone())
        .await
        .expect("discover non-Git project");
    let instance_id = catalog
        .register_project_and_save(discovery, Some("plain".to_owned()))
        .await
        .expect("register non-Git project");
    let project_id = catalog.instances[&instance_id].project_id;
    let record = catalog
        .instances
        .get_mut(&instance_id)
        .expect("non-Git instance");
    record.pinned = true;
    record.domain_slug = Some("plain".to_owned());
    catalog
        .replace_domain_claims(
            instance_id,
            [DomainClaim::legacy(
                "plain.localhost".parse().expect("valid domain"),
                instance_id,
            )],
        )
        .expect("record domain claims");
    catalog.save().await.expect("save non-Git metadata");

    std::fs::remove_dir_all(&project).expect("remove non-Git project");
    let mut catalog = ProjectCatalog::load_from_paths(paths.clone())
        .await
        .expect("persist missing non-Git project");
    assert_eq!(
        catalog.instances[&instance_id].presence,
        CatalogPresence::Missing
    );
    std::fs::create_dir(&project).expect("restore non-Git project");
    let discovery = ProjectCatalog::discover(project.clone())
        .await
        .expect("rediscover non-Git project");
    let rediscovered_id = catalog
        .register_project_and_save(discovery, Some("plain again".to_owned()))
        .await
        .expect("reconcile restored non-Git project");
    let catalog = ProjectCatalog::load_from_paths(paths)
        .await
        .expect("reopen restored non-Git project");

    assert_eq!(rediscovered_id, instance_id);
    assert_eq!(catalog.instances.len(), 1);
    assert_eq!(catalog.projects.len(), 1);
    let record = &catalog.instances[&instance_id];
    assert_eq!(record.project_id, project_id);
    assert_eq!(record.presence, CatalogPresence::Active);
    assert_eq!(
        record.current_path,
        Some(std::fs::canonicalize(&project).expect("canonical restored project"))
    );
    assert!(record.pinned);
    assert_eq!(record.domain_slug.as_deref(), Some("plain"));
    assert!(record.domain_claims.contains("plain.localhost"));
}

#[tokio::test]
async fn malformed_existing_catalog_blocks_without_reimport_or_rewrite() {
    let fixture = Fixture::new();
    let paths = fixture.paths();
    let malformed = b"{\"version\":3,\"instances\":";
    tokio::fs::write(&paths.catalog, malformed)
        .await
        .expect("write malformed catalog");
    tokio::fs::write(&paths.legacy_registry, b"{\"projects\":{}}")
        .await
        .expect("write legacy registry");

    let error = ProjectCatalog::load_from_paths(paths.clone())
        .await
        .expect_err("malformed catalog must fail");

    assert!(matches!(error, CatalogError::InvalidData { .. }));
    assert_eq!(
        tokio::fs::read(paths.catalog)
            .await
            .expect("read malformed catalog"),
        malformed
    );
}

#[tokio::test]
async fn load_backfills_new_platform_domains_and_strips_retired_docs_local_aliases() {
    let fixture = Fixture::new();
    let paths = fixture.paths();
    let project = fixture.project("user-docs-site");
    let mut catalog = ProjectCatalog::load_from_paths(paths.clone())
        .await
        .expect("initialize catalog");
    let discovery = ProjectCatalog::discover(project.clone())
        .await
        .expect("discover project");
    let instance_id = catalog
        .register_project_and_save(discovery, Some("docs".to_owned()))
        .await
        .expect("register project");
    catalog
        .replace_domain_claims(
            instance_id,
            [DomainClaim::service(
                "docs.localhost".parse().expect("valid domain"),
                instance_id,
                "docs:web".to_owned(),
            )],
        )
        .expect("claim docs.localhost");
    catalog.save().await.expect("save catalog");

    // Simulate a pre-upgrade v0.1.1 catalog.json that predates
    // `docs.locald.localhost` / `dev.docs.locald.localhost` and still
    // contains retired `.local` platform claims.
    let mut raw: serde_json::Value = serde_json::from_slice(
        &tokio::fs::read(&paths.catalog)
            .await
            .expect("read saved catalog"),
    )
    .expect("parse catalog json");
    let claims = raw["domain_index"]["claims"]
        .as_object_mut()
        .expect("claims object");
    claims.remove("docs.locald.localhost");
    claims.remove("dev.docs.locald.localhost");
    claims.insert(
        "docs.local".to_owned(),
        serde_json::json!({ "kind": "platform", "surface": "docs" }),
    );
    claims.insert(
        "dev.docs.local".to_owned(),
        serde_json::json!({ "kind": "platform", "surface": "docs_dev" }),
    );
    tokio::fs::write(
        &paths.catalog,
        serde_json::to_vec_pretty(&raw).expect("serialize pre-upgrade catalog"),
    )
    .await
    .expect("write pre-upgrade catalog");

    let reloaded = ProjectCatalog::load_from_paths(paths)
        .await
        .expect("pre-upgrade catalog must backfill new platform domains cleanly");
    assert_eq!(
        reloaded.domain_index.resolve("docs.locald.localhost"),
        Some(&DomainTarget::Platform {
            surface: crate::PlatformDomain::Docs
        })
    );
    assert_eq!(
        reloaded.domain_index.resolve("dev.docs.locald.localhost"),
        Some(&DomainTarget::Platform {
            surface: crate::PlatformDomain::DocsDev
        })
    );
    assert!(reloaded.domain_index.resolve("docs.local").is_none());
    assert!(reloaded.domain_index.resolve("dev.docs.local").is_none());
    assert!(matches!(
        reloaded.domain_index.resolve("docs.localhost"),
        Some(DomainTarget::Service {
            project_instance_id,
            ..
        }) if *project_instance_id == instance_id
    ));
}

#[tokio::test]
async fn unsupported_catalog_version_is_not_replaced() {
    let fixture = Fixture::new();
    let paths = fixture.paths();
    let unsupported = b"{\"version\":99}";
    tokio::fs::write(&paths.catalog, unsupported)
        .await
        .expect("write unsupported catalog");

    let error = ProjectCatalog::load_from_paths(paths.clone())
        .await
        .expect_err("unsupported catalog must fail");

    assert!(matches!(error, CatalogError::UnsupportedVersion { .. }));
    assert_eq!(
        tokio::fs::read(paths.catalog)
            .await
            .expect("read unsupported catalog"),
        unsupported
    );
}

#[tokio::test]
async fn registration_reconciles_a_moved_git_project_across_reopen() {
    let fixture = Fixture::new();
    let paths = fixture.paths();
    let original = fixture.git_project("original");
    let mut catalog = ProjectCatalog::load_from_paths(paths.clone())
        .await
        .expect("initialize catalog");
    let first = ProjectCatalog::discover(original.clone())
        .await
        .expect("discover original");
    let instance_id = catalog
        .register_project_and_save(first, Some("project".to_owned()))
        .await
        .expect("register original");
    let canonical_original = std::fs::canonicalize(&original).expect("canonical original path");
    let moved = fixture._temp.path().join("moved");
    std::fs::rename(&original, &moved).expect("move repository");
    let mut catalog = ProjectCatalog::load_from_paths(paths)
        .await
        .expect("reopen catalog after move");
    let second = ProjectCatalog::discover(moved.clone())
        .await
        .expect("discover moved");

    let moved_id = catalog
        .register_project(second, Some("project".to_owned()))
        .expect("reconcile moved project");

    assert_eq!(instance_id, moved_id);
    let canonical_moved = std::fs::canonicalize(&moved).expect("canonical moved path");
    assert_eq!(
        catalog.instances[&instance_id].current_path,
        Some(canonical_moved)
    );
    assert_eq!(
        catalog.instances[&instance_id].last_known_path,
        canonical_original
    );
}

#[tokio::test]
async fn clean_reactivates_a_restored_git_project_before_pruning() {
    let fixture = Fixture::new();
    let paths = fixture.paths();
    let project = fixture.git_project("restored-before-clean");
    let mut catalog = ProjectCatalog::load_from_paths(paths.clone())
        .await
        .expect("initialize catalog");
    let discovery = ProjectCatalog::discover(project.clone())
        .await
        .expect("discover Git project");
    let identity = match &discovery {
        ProjectDiscovery::Git { resolved, .. } => resolved.identity,
        ProjectDiscovery::NonGit { .. } => panic!("expected Git discovery"),
    };
    catalog
        .register_project_and_save(discovery, Some("restored".to_owned()))
        .await
        .expect("register Git project");
    let record = catalog
        .instances
        .get_mut(&identity.project_instance_id)
        .expect("Git instance");
    record.domain_slug = Some("restored".to_owned());
    catalog
        .replace_domain_claims(
            identity.project_instance_id,
            [DomainClaim::legacy(
                "restored.localhost".parse().expect("valid domain"),
                identity.project_instance_id,
            )],
        )
        .expect("record domain claims");
    catalog.save().await.expect("save Git project metadata");

    let parked = fixture._temp.path().join("temporarily-parked");
    std::fs::rename(&project, &parked).expect("temporarily move Git project");
    let mut catalog = ProjectCatalog::load_from_paths(paths.clone())
        .await
        .expect("persist missing Git project");
    assert_eq!(
        catalog.repositories[&identity.repository_id].presence,
        CatalogPresence::Missing
    );
    assert_eq!(
        catalog.worktrees[&identity.worktree_id].presence,
        CatalogPresence::Missing
    );
    assert_eq!(
        catalog.instances[&identity.project_instance_id].presence,
        CatalogPresence::Missing
    );
    std::fs::rename(&parked, &project).expect("restore Git project");

    assert_eq!(
        catalog
            .prune_missing_projects()
            .expect("clean restored Git project"),
        0
    );
    catalog.save().await.expect("save restored Git project");
    let catalog = ProjectCatalog::load_from_paths(paths)
        .await
        .expect("reopen restored Git project");
    assert_eq!(
        catalog.repositories[&identity.repository_id].presence,
        CatalogPresence::Active
    );
    assert_eq!(
        catalog.worktrees[&identity.worktree_id].presence,
        CatalogPresence::Active
    );
    let record = &catalog.instances[&identity.project_instance_id];
    assert_eq!(record.presence, CatalogPresence::Active);
    assert_eq!(
        record.current_path,
        Some(std::fs::canonicalize(&project).expect("canonical restored project"))
    );
    assert_eq!(record.domain_slug.as_deref(), Some("restored"));
    assert!(record.domain_claims.contains("restored.localhost"));
    assert_eq!(
        catalog.instance_for_path(&project),
        Some(identity.project_instance_id)
    );
}

#[tokio::test]
async fn restored_historical_git_identity_reclaims_its_compatibility_alias() {
    let fixture = Fixture::new();
    let paths = fixture.paths();
    let project = fixture.git_project("historical-return");
    let mut catalog = ProjectCatalog::load_from_paths(paths.clone())
        .await
        .expect("initialize catalog");
    let original_discovery = ProjectCatalog::discover(project.clone())
        .await
        .expect("discover original checkout");
    let original_identity = match &original_discovery {
        ProjectDiscovery::Git { resolved, .. } => resolved.identity,
        ProjectDiscovery::NonGit { .. } => panic!("expected Git discovery"),
    };
    catalog
        .register_project_and_save(original_discovery, Some("original".to_owned()))
        .await
        .expect("register original checkout");
    let original_record = catalog
        .instances
        .get_mut(&original_identity.project_instance_id)
        .expect("original instance");
    original_record.domain_slug = Some("historical".to_owned());
    catalog
        .replace_domain_claims(
            original_identity.project_instance_id,
            [DomainClaim::legacy(
                "historical.localhost".parse().expect("valid domain"),
                original_identity.project_instance_id,
            )],
        )
        .expect("record domain claims");
    catalog.save().await.expect("save original metadata");

    let parked = fixture._temp.path().join("parked-original");
    std::fs::rename(&project, &parked).expect("park original checkout");
    let replacement = fixture.git_project("historical-return");
    let replacement_discovery = ProjectCatalog::discover(replacement.clone())
        .await
        .expect("discover replacement checkout");
    let replacement_identity = match &replacement_discovery {
        ProjectDiscovery::Git { resolved, .. } => resolved.identity,
        ProjectDiscovery::NonGit { .. } => panic!("expected Git discovery"),
    };
    catalog
        .register_project_and_save(replacement_discovery, Some("replacement".to_owned()))
        .await
        .expect("register replacement checkout");
    let canonical = std::fs::canonicalize(&replacement).expect("canonical replacement path");
    assert_ne!(
        original_identity.project_instance_id,
        replacement_identity.project_instance_id
    );
    assert_eq!(
        catalog.legacy_paths.get(&canonical),
        Some(&replacement_identity.project_instance_id)
    );

    std::fs::remove_dir_all(&replacement).expect("remove replacement checkout");
    std::fs::rename(&parked, &project).expect("restore original checkout");
    catalog
        .reconcile_missing()
        .expect("reconcile restored original checkout");
    catalog.save().await.expect("save restored catalog");
    let catalog = ProjectCatalog::load_from_paths(paths)
        .await
        .expect("reopen restored catalog");

    assert_eq!(
        catalog.legacy_paths.get(&canonical),
        Some(&original_identity.project_instance_id)
    );
    assert_eq!(
        catalog.instance_for_path(&project),
        Some(original_identity.project_instance_id)
    );
    let original_record = &catalog.instances[&original_identity.project_instance_id];
    assert_eq!(original_record.presence, CatalogPresence::Active);
    assert_eq!(original_record.domain_slug.as_deref(), Some("historical"));
    assert!(
        original_record
            .domain_claims
            .contains("historical.localhost")
    );
    assert_eq!(
        catalog.instances[&replacement_identity.project_instance_id].presence,
        CatalogPresence::Missing
    );
}

#[tokio::test]
async fn unreadable_existing_git_locator_is_reconciled_as_missing() {
    let fixture = Fixture::new();
    let root = fixture.git_project("linked-root");
    let linked = fixture._temp.path().join("linked-broken");
    let linked_text = linked.to_str().expect("UTF-8 linked worktree path");
    git(
        &root,
        &["worktree", "add", "-b", "linked-broken", linked_text],
    );
    let mut catalog = ProjectCatalog::load_from_paths(fixture.paths().clone())
        .await
        .expect("initialize catalog");
    let discovery = ProjectCatalog::discover(linked.clone())
        .await
        .expect("discover linked worktree");
    let resolved = match &discovery {
        ProjectDiscovery::Git { resolved, .. } => resolved.clone(),
        ProjectDiscovery::NonGit { .. } => panic!("expected Git discovery"),
    };
    catalog
        .register_project_and_save(discovery, Some("linked".to_owned()))
        .await
        .expect("register linked worktree");
    let unavailable_admin = fixture._temp.path().join("unavailable-worktree-admin");
    std::fs::rename(&resolved.worktree_git_dir, &unavailable_admin)
        .expect("make linked Git locator unreadable");

    let mut reopened = ProjectCatalog::load_from_paths(fixture.paths())
        .await
        .expect("reconcile unreadable Git locator");

    assert_eq!(
        reopened.repositories[&resolved.identity.repository_id].presence,
        CatalogPresence::Active
    );
    assert_eq!(
        reopened.worktrees[&resolved.identity.worktree_id].presence,
        CatalogPresence::Missing
    );
    assert!(
        reopened.worktrees[&resolved.identity.worktree_id]
            .current_path
            .is_none()
    );
    assert_eq!(
        reopened.worktrees[&resolved.identity.worktree_id].last_known_path,
        resolved.worktree_root
    );
    assert_eq!(
        reopened.instances[&resolved.identity.project_instance_id].presence,
        CatalogPresence::Missing
    );
    assert!(
        reopened.instances[&resolved.identity.project_instance_id]
            .current_path
            .is_none()
    );
    assert_eq!(
        reopened.instances[&resolved.identity.project_instance_id].last_known_path,
        resolved.project_root
    );
    let clean_error = reopened
        .prune_missing_projects()
        .expect_err("cleanup must retain an unreadable Git locator");
    assert!(matches!(
        clean_error,
        CatalogError::Identity(IdentityError::BrokenWorktree { .. })
    ));
    assert!(clean_error.to_string().contains("git worktree repair"));
    assert!(
        reopened
            .instances
            .contains_key(&resolved.identity.project_instance_id)
    );
    let error = ProjectCatalog::discover(linked)
        .await
        .expect_err("active discovery still reports the broken worktree");
    assert!(matches!(
        error,
        CatalogError::Identity(IdentityError::BrokenWorktree { .. })
    ));
    assert!(error.to_string().contains("git worktree repair"));
}

#[tokio::test]
async fn malformed_git_marker_still_blocks_catalog_reconciliation() {
    let fixture = Fixture::new();
    let project = fixture.git_project("malformed-reconciliation-marker");
    let mut catalog = ProjectCatalog::load_from_paths(fixture.paths().clone())
        .await
        .expect("initialize catalog");
    let discovery = ProjectCatalog::discover(project)
        .await
        .expect("discover Git project");
    let resolved = match &discovery {
        ProjectDiscovery::Git { resolved, .. } => resolved.clone(),
        ProjectDiscovery::NonGit { .. } => panic!("expected Git discovery"),
    };
    catalog
        .register_project_and_save(discovery, Some("malformed".to_owned()))
        .await
        .expect("register Git project");
    let marker = resolved.worktree_git_dir.join("locald/worktree-id");
    let malformed = "v1 definitely-not-a-uuid\n";
    std::fs::write(&marker, malformed).expect("corrupt worktree marker");

    let error = ProjectCatalog::load_from_paths(fixture.paths())
        .await
        .expect_err("malformed marker must block reconciliation");

    assert!(matches!(
        error,
        CatalogError::Identity(IdentityError::InvalidMarker { .. })
    ));
    assert_eq!(
        std::fs::read_to_string(marker).expect("read malformed marker"),
        malformed
    );
}

#[cfg(unix)]
#[test]
fn reconciliation_treats_locator_io_as_missing() {
    use std::os::unix::fs::symlink;

    let fixture = Fixture::new();
    let looped = fixture._temp.path().join("unavailable-repository-locator");
    symlink(&looped, &looped).expect("create self-referential locator");
    let expected = "4b032f75-5c3f-486a-9dc8-ae4501e12843"
        .parse()
        .expect("parse repository ID");

    assert!(
        !reconciliation_repository_locator_matches(&looped, expected)
            .expect("reconciliation should classify locator I/O as missing")
    );
    assert!(repository_locator_matches(&looped, expected).is_err());
}

#[tokio::test]
async fn moved_git_project_accepts_a_different_checkout_at_its_former_path() {
    let fixture = Fixture::new();
    let paths = fixture.paths();
    let original = fixture.git_project("original");
    let mut catalog = ProjectCatalog::load_from_paths(paths.clone())
        .await
        .expect("initialize catalog");
    let first = ProjectCatalog::discover(original.clone())
        .await
        .expect("discover original");
    let original_id = catalog
        .register_project_and_save(first, Some("original".to_owned()))
        .await
        .expect("register original");
    let moved = fixture._temp.path().join("moved");
    std::fs::rename(&original, &moved).expect("move original checkout");
    let replacement = fixture.git_project("original");
    let mut catalog = ProjectCatalog::load_from_paths(paths)
        .await
        .expect("reopen catalog with reused locator");

    let moved_discovery = ProjectCatalog::discover(moved.clone())
        .await
        .expect("discover moved checkout");
    let moved_id = catalog
        .register_project(moved_discovery, Some("original".to_owned()))
        .expect("reconcile moved checkout");
    let replacement_discovery = ProjectCatalog::discover(replacement.clone())
        .await
        .expect("discover replacement checkout");
    let replacement_id = catalog
        .register_project(replacement_discovery, Some("replacement".to_owned()))
        .expect("register replacement checkout");

    assert_eq!(moved_id, original_id);
    assert_ne!(replacement_id, original_id);
    assert_eq!(
        catalog.instances[&original_id].current_path,
        Some(std::fs::canonicalize(moved).expect("canonical moved path"))
    );
    assert_eq!(
        catalog.instances[&replacement_id].current_path,
        Some(std::fs::canonicalize(replacement).expect("canonical replacement path"))
    );
}

#[tokio::test]
async fn reused_primary_path_is_marked_missing_before_rediscovery() {
    let fixture = Fixture::new();
    let paths = fixture.paths();
    let original = fixture.git_project("primary");
    let mut catalog = ProjectCatalog::load_from_paths(paths.clone())
        .await
        .expect("initialize catalog");
    let discovery = ProjectCatalog::discover(original.clone())
        .await
        .expect("discover original primary checkout");
    let original_identity = match &discovery {
        ProjectDiscovery::Git { resolved, .. } => resolved.identity,
        ProjectDiscovery::NonGit { .. } => panic!("expected Git discovery"),
    };
    catalog
        .register_project_and_save(discovery, Some("primary".to_owned()))
        .await
        .expect("register primary checkout");

    let moved = fixture._temp.path().join("moved-primary");
    std::fs::rename(&original, &moved).expect("move primary checkout");
    let original_text = original.to_str().expect("UTF-8 worktree path");
    git(
        &moved,
        &["worktree", "add", "-b", "replacement", original_text],
    );

    let mut reopened = ProjectCatalog::load_from_paths(paths)
        .await
        .expect("reconcile reused primary locator");

    assert_eq!(
        reopened.instances[&original_identity.project_instance_id].presence,
        CatalogPresence::Missing
    );
    assert_eq!(
        reopened.repositories[&original_identity.repository_id].presence,
        CatalogPresence::Missing
    );

    let moved_discovery = ProjectCatalog::discover(moved.clone())
        .await
        .expect("discover moved primary checkout");
    let moved_id = reopened
        .register_project(moved_discovery, Some("primary".to_owned()))
        .expect("reconcile moved primary checkout");

    assert_eq!(moved_id, original_identity.project_instance_id);
    assert_eq!(
        reopened.repositories[&original_identity.repository_id].display_name,
        Some("moved-primary".to_owned())
    );
}

#[tokio::test]
async fn remove_and_recreate_at_one_path_allocates_a_new_instance() {
    let fixture = Fixture::new();
    let paths = fixture.paths();
    let project = fixture.git_project("recreated");
    let mut catalog = ProjectCatalog::load_from_paths(paths)
        .await
        .expect("initialize catalog");
    let first = ProjectCatalog::discover(project.clone())
        .await
        .expect("discover first checkout");
    let first_id = catalog
        .register_project(first, Some("first".to_owned()))
        .expect("register first checkout");

    std::fs::remove_dir_all(&project).expect("remove first checkout");
    let recreated = fixture.git_project("recreated");
    let second = ProjectCatalog::discover(recreated.clone())
        .await
        .expect("discover recreated checkout");
    let second_id = catalog
        .register_project(second, Some("second".to_owned()))
        .expect("register recreated checkout");

    assert_ne!(first_id, second_id);
    assert_eq!(
        catalog.instances[&first_id].presence,
        CatalogPresence::Missing
    );
    assert!(catalog.instances[&first_id].current_path.is_none());
    assert_eq!(
        catalog.instances[&second_id].presence,
        CatalogPresence::Active
    );
    assert_eq!(
        catalog.instances[&second_id].current_path,
        Some(std::fs::canonicalize(&recreated).expect("canonical recreated path"))
    );
    assert_eq!(
        catalog
            .project_entries_by_path()
            .get(&std::fs::canonicalize(recreated).expect("canonical projection path"))
            .and_then(|entry| entry.name.as_deref()),
        Some("second")
    );
}

#[tokio::test]
async fn latest_missing_instance_owns_the_legacy_path_projection() {
    let fixture = Fixture::new();
    let project = fixture.git_project("missing-history");
    let mut catalog = ProjectCatalog::with_path(fixture.paths().catalog);
    let first_discovery = ProjectCatalog::discover(project.clone())
        .await
        .expect("discover first checkout");
    let first_id = catalog
        .register_project(first_discovery, Some("first".to_owned()))
        .expect("register first checkout");

    std::fs::remove_dir_all(&project).expect("remove first checkout");
    let recreated = fixture.git_project("missing-history");
    let second_discovery = ProjectCatalog::discover(recreated.clone())
        .await
        .expect("discover recreated checkout");
    let second_id = catalog
        .register_project(second_discovery, Some("second".to_owned()))
        .expect("register recreated checkout");
    catalog
        .instances
        .get_mut(&first_id)
        .expect("first record")
        .last_seen = UNIX_EPOCH + std::time::Duration::from_secs(1);
    catalog
        .instances
        .get_mut(&second_id)
        .expect("second record")
        .last_seen = UNIX_EPOCH + std::time::Duration::from_secs(2);
    let canonical = std::fs::canonicalize(&recreated).expect("canonical recreated path");
    std::fs::remove_dir_all(&recreated).expect("remove recreated checkout");
    catalog
        .reconcile_missing()
        .expect("mark both instances missing");
    catalog.legacy_paths.remove(&canonical);

    let projected = catalog
        .get_project(&canonical)
        .expect("latest historical projection");
    assert_eq!(projected.name.as_deref(), Some("second"));
    assert_eq!(
        catalog
            .project_entries_by_path()
            .get(&canonical)
            .and_then(|entry| entry.name.as_deref()),
        Some("second")
    );
    assert!(catalog.pin_project(&canonical));
    assert!(!catalog.instances[&first_id].pinned);
    assert!(catalog.instances[&second_id].pinned);
}

#[cfg(unix)]
#[tokio::test]
async fn known_locator_refresh_leaves_legacy_aliases_for_explicit_reconciliation() {
    let fixture = Fixture::new();
    let project = fixture.project("known");
    let discovery = ProjectCatalog::discover(project.clone()).await.unwrap();
    let mut catalog = ProjectCatalog::with_path(fixture.paths().catalog);
    let instance = catalog
        .register_project(discovery.clone(), Some("known".into()))
        .unwrap();
    let alias = fixture._temp.path().join("unresolved-alias");
    std::os::unix::fs::symlink(&project, &alias).unwrap();
    let legacy = UnresolvedLegacyProject {
        path: alias.clone(),
        display_name: Some("old alias".into()),
        pinned: true,
        last_seen: Some(UNIX_EPOCH),
        sources: BTreeSet::from([LegacyLocatorSource::Registry]),
    };
    catalog
        .unresolved_legacy
        .insert(alias.clone(), legacy.clone());
    let original_instance = catalog.instances[&instance].clone();
    catalog
        .refresh_project_at_known_locator(instance, discovery.clone(), Some("refreshed".into()))
        .unwrap();
    assert_eq!(catalog.unresolved_legacy[&alias], legacy);
    assert_eq!(
        catalog.instances[&instance].pinned,
        original_instance.pinned
    );
    assert_eq!(
        catalog.instances[&instance].configuration_revision,
        original_instance.configuration_revision
    );
    assert_eq!(
        catalog.instances[&instance].display_name.as_deref(),
        Some("refreshed")
    );

    // Ordinary explicit registration still reconciles the alias and its
    // legacy policy; recovery's scoped operation does not replace it.
    catalog.register_project(discovery, None).unwrap();
    assert!(!catalog.unresolved_legacy.contains_key(&alias));
    assert!(catalog.instances[&instance].pinned);
}

#[tokio::test]
async fn known_locator_refresh_rejects_changed_shared_git_locator_without_mutation() {
    let fixture = Fixture::new();
    let project = fixture.git_project("known-git");
    let discovery = ProjectCatalog::discover(project.clone()).await.unwrap();
    let mut catalog = ProjectCatalog::with_path(fixture.paths().catalog);
    let instance = catalog
        .register_project(discovery.clone(), Some("known-git".into()))
        .unwrap();
    let ProjectDiscovery::Git { resolved, .. } = &discovery else {
        panic!("Git fixture");
    };
    let repository = catalog
        .repositories
        .get_mut(&resolved.identity.repository_id)
        .unwrap();
    repository.current_git_dir = Some(fixture._temp.path().join("different-git"));
    let before = catalog.clone();
    let error = catalog
        .refresh_project_at_known_locator(instance, discovery, Some("wrong".into()))
        .unwrap_err();
    assert!(
        error
            .to_string()
            .contains("known locator or identity relationships")
    );
    assert_eq!(catalog, before);
}

#[tokio::test]
async fn verified_missing_project_restoration_preserves_policy_and_other_projects() {
    let fixture = Fixture::new();
    let project = fixture.git_project("returned-project");
    let discovery = ProjectCatalog::discover(project.clone()).await.unwrap();
    let mut catalog = ProjectCatalog::with_path(fixture.paths().catalog);
    let instance = catalog
        .register_project(discovery, Some("returned".into()))
        .unwrap();
    catalog.instances.get_mut(&instance).unwrap().pinned = true;
    catalog
        .replace_configuration_projection(instance, [], [])
        .unwrap();
    let other_path = fixture.project("independent");
    let other = catalog
        .register_project(
            ProjectCatalog::discover(other_path).await.unwrap(),
            Some("independent".into()),
        )
        .unwrap();
    let other_before = catalog.instances[&other].clone();
    let relocated = fixture._temp.path().join("temporarily-away");
    std::fs::rename(&project, &relocated).unwrap();
    catalog.reconcile_missing().unwrap();
    assert_eq!(
        catalog.instances[&instance].presence,
        CatalogPresence::Missing
    );
    std::fs::rename(&relocated, &project).unwrap();
    let returned = ProjectCatalog::discover(project).await.unwrap();
    let ProjectDiscovery::Git { resolved, .. } = &returned else {
        panic!("Git fixture");
    };
    let repository = resolved.identity.repository_id;
    let worktree = resolved.identity.worktree_id;
    catalog
        .restore_project_at_verified_locator(instance, returned)
        .unwrap();
    assert_eq!(
        catalog.instances[&instance].presence,
        CatalogPresence::Active
    );
    assert!(catalog.instances[&instance].pinned);
    assert_eq!(catalog.instances[&instance].configuration_revision, 1);
    assert_eq!(
        catalog.repositories[&repository].presence,
        CatalogPresence::Active
    );
    assert_eq!(
        catalog.worktrees[&worktree].presence,
        CatalogPresence::Active
    );
    assert_eq!(catalog.instances[&other], other_before);
}

#[tokio::test]
async fn verified_missing_project_restoration_rejects_replacement_identity() {
    let fixture = Fixture::new();
    let project = fixture.git_project("replaced-project");
    let discovery = ProjectCatalog::discover(project.clone()).await.unwrap();
    let mut catalog = ProjectCatalog::with_path(fixture.paths().catalog);
    let instance = catalog
        .register_project(discovery, Some("original".into()))
        .unwrap();
    std::fs::rename(&project, fixture._temp.path().join("original-preserved")).unwrap();
    catalog.reconcile_missing().unwrap();
    let before = catalog.clone();
    let replacement = fixture.git_project("replaced-project");
    let discovery = ProjectCatalog::discover(replacement).await.unwrap();
    let error = catalog
        .restore_project_at_verified_locator(instance, discovery)
        .unwrap_err();
    assert!(error.to_string().contains("project identity changed"));
    assert_eq!(catalog, before);
}

#[tokio::test]
async fn git_display_metadata_refreshes_without_changing_identity() {
    let fixture = Fixture::new();
    let paths = fixture.paths();
    let project = fixture.git_project("metadata");
    let mut catalog = ProjectCatalog::load_from_paths(paths)
        .await
        .expect("initialize catalog");
    let worktree_id = resolve_git_project_identity(&project)
        .expect("resolve expected Git identity")
        .identity
        .worktree_id;
    let first = ProjectCatalog::discover(project.clone())
        .await
        .expect("discover main branch");
    let instance_id = catalog
        .register_project(first, Some("metadata".to_owned()))
        .expect("register main branch");

    git(&project, &["checkout", "-b", "feature/catalog"]);
    let branch = ProjectCatalog::discover(project.clone())
        .await
        .expect("discover feature branch");
    let branch_id = catalog
        .register_project(branch, Some("metadata".to_owned()))
        .expect("refresh branch metadata");
    assert_eq!(branch_id, instance_id);
    assert_eq!(
        catalog.worktrees[&worktree_id].branch.as_deref(),
        Some("feature/catalog")
    );

    git(&project, &["checkout", "--detach"]);
    let detached = ProjectCatalog::discover(project)
        .await
        .expect("discover detached head");
    let detached_id = catalog
        .register_project(detached, Some("metadata".to_owned()))
        .expect("refresh detached metadata");
    assert_eq!(detached_id, instance_id);
    assert_eq!(catalog.worktrees[&worktree_id].branch, None);
    assert!(catalog.worktrees[&worktree_id].head.is_some());
}

#[tokio::test]
async fn linked_worktree_slug_is_allocated_once_from_mutable_hints() {
    let fixture = Fixture::new();
    let repository = fixture.git_project("repository");
    let linked = fixture.linked_worktree(&repository, "feature-worktree", "feature/checkout-flow");
    let mut catalog = ProjectCatalog::with_path(fixture.paths().catalog);

    let primary_discovery = ProjectCatalog::discover(repository.clone())
        .await
        .expect("discover primary checkout");
    assert!(!primary_discovery.is_linked_worktree());
    let primary_id = catalog
        .register_project(primary_discovery, Some("primary".to_owned()))
        .expect("register primary checkout");
    assert_eq!(
        catalog
            .ensure_worktree_domain_slug(primary_id, false, None)
            .expect("preserve primary base domain"),
        None
    );

    let linked_discovery = ProjectCatalog::discover(linked.clone())
        .await
        .expect("discover linked worktree");
    assert!(linked_discovery.is_linked_worktree());
    let linked_id = catalog
        .register_project(linked_discovery, Some("linked".to_owned()))
        .expect("register linked worktree");
    assert_eq!(
        catalog
            .ensure_worktree_domain_slug(linked_id, true, None)
            .expect("allocate linked slug")
            .as_deref(),
        Some("checkout-flow")
    );

    git(&linked, &["checkout", "-b", "feature/renamed"]);
    let renamed = ProjectCatalog::discover(linked.clone())
        .await
        .expect("rediscover renamed branch");
    assert_eq!(
        catalog
            .register_project(renamed, Some("linked".to_owned()))
            .expect("refresh renamed branch"),
        linked_id
    );
    assert_eq!(
        catalog
            .ensure_worktree_domain_slug(linked_id, true, None)
            .expect("preserve slug after branch change")
            .as_deref(),
        Some("checkout-flow")
    );

    git(&linked, &["checkout", "--detach"]);
    let detached = ProjectCatalog::discover(linked.clone())
        .await
        .expect("rediscover detached worktree");
    catalog
        .register_project(detached, Some("linked".to_owned()))
        .expect("refresh detached worktree");

    let moved = fixture._temp.path().join("moved-worktree");
    git(
        &repository,
        &[
            "worktree",
            "move",
            linked.to_str().expect("UTF-8 source worktree"),
            moved.to_str().expect("UTF-8 moved worktree"),
        ],
    );
    let moved_discovery = ProjectCatalog::discover(moved)
        .await
        .expect("rediscover moved worktree");
    assert_eq!(
        catalog
            .register_project(moved_discovery, Some("linked".to_owned()))
            .expect("refresh moved worktree"),
        linked_id
    );
    assert_eq!(
        catalog
            .ensure_worktree_domain_slug(linked_id, true, Some("later-task-label"))
            .expect("preserve slug after detach and move")
            .as_deref(),
        Some("checkout-flow")
    );

    catalog.save().await.expect("persist stable slug");
    let reopened = ProjectCatalog::load_from_paths(fixture.paths())
        .await
        .expect("reopen stable slug");
    assert_eq!(
        reopened.instances[&linked_id].domain_slug.as_deref(),
        Some("checkout-flow")
    );
}

#[tokio::test]
async fn slug_collisions_reserve_missing_instances_until_forget() {
    let fixture = Fixture::new();
    let repository = fixture.git_project("repository");
    let first_path = fixture.linked_worktree(&repository, "first-worktree", "feature/turn-trace");
    let second_path = fixture.linked_worktree(&repository, "second-worktree", "bugfix/turn-trace");
    let mut catalog = ProjectCatalog::with_path(fixture.paths().catalog);

    let first = catalog
        .register_project(
            ProjectCatalog::discover(first_path.clone())
                .await
                .expect("discover first worktree"),
            Some("first".to_owned()),
        )
        .expect("register first worktree");
    let second = catalog
        .register_project(
            ProjectCatalog::discover(second_path)
                .await
                .expect("discover second worktree"),
            Some("second".to_owned()),
        )
        .expect("register second worktree");
    assert_eq!(
        catalog
            .ensure_worktree_domain_slug(first, true, None)
            .expect("allocate first slug")
            .as_deref(),
        Some("turn-trace")
    );
    assert_eq!(
        catalog
            .ensure_worktree_domain_slug(second, true, None)
            .expect("allocate collision suffix")
            .as_deref(),
        Some("turn-trace-2")
    );

    git(
        &repository,
        &[
            "worktree",
            "remove",
            first_path.to_str().expect("UTF-8 first worktree"),
        ],
    );
    catalog
        .reconcile_missing()
        .expect("mark removed worktree missing");
    assert_eq!(catalog.instances[&first].presence, CatalogPresence::Missing);

    let third_path = fixture.linked_worktree(&repository, "third-worktree", "docs/turn-trace");
    let third = catalog
        .register_project(
            ProjectCatalog::discover(third_path)
                .await
                .expect("discover third worktree"),
            Some("third".to_owned()),
        )
        .expect("register third worktree");
    assert_eq!(
        catalog
            .ensure_worktree_domain_slug(third, true, None)
            .expect("reserve missing slug")
            .as_deref(),
        Some("turn-trace-3")
    );

    catalog
        .remove_instance(first)
        .expect("forget missing project instance");
    let fourth_path = fixture.linked_worktree(&repository, "fourth-worktree", "test/turn-trace");
    let fourth = catalog
        .register_project(
            ProjectCatalog::discover(fourth_path)
                .await
                .expect("discover fourth worktree"),
            Some("fourth".to_owned()),
        )
        .expect("register fourth worktree");
    assert_eq!(
        catalog
            .ensure_worktree_domain_slug(fourth, true, None)
            .expect("reuse explicitly released slug")
            .as_deref(),
        Some("turn-trace")
    );
}

#[tokio::test]
async fn detached_worktrees_use_trusted_then_path_allocation_hints() {
    let fixture = Fixture::new();
    let repository = fixture.git_project("repository");
    let path_hint = fixture.linked_worktree(&repository, "detached-path-hint", "scratch/first");
    let trusted_hint =
        fixture.linked_worktree(&repository, "detached-trusted-hint", "scratch/second");
    git(&path_hint, &["checkout", "--detach"]);
    git(&trusted_hint, &["checkout", "--detach"]);
    let mut catalog = ProjectCatalog::with_path(fixture.paths().catalog);

    let path_instance = catalog
        .register_project(
            ProjectCatalog::discover(path_hint)
                .await
                .expect("discover path-hinted detached worktree"),
            Some("path hinted".to_owned()),
        )
        .expect("register path-hinted detached worktree");
    assert_eq!(
        catalog
            .ensure_worktree_domain_slug(path_instance, true, None)
            .expect("allocate from path hint")
            .as_deref(),
        Some("detached-path-hint")
    );

    let trusted_instance = catalog
        .register_project(
            ProjectCatalog::discover(trusted_hint)
                .await
                .expect("discover trusted detached worktree"),
            Some("trusted".to_owned()),
        )
        .expect("register trusted detached worktree");
    assert_eq!(
        catalog
            .ensure_worktree_domain_slug(trusted_instance, true, Some("Chat: Turn Trace"))
            .expect("allocate from trusted hint")
            .as_deref(),
        Some("chat-turn-trace")
    );
}

#[test]
fn collision_suffixes_keep_the_slug_within_one_dns_label() {
    let base = "a".repeat(63);
    let reserved = BTreeSet::from([base.as_str()]);

    let allocated = allocate_unique_domain_slug(&base, &reserved);

    assert_eq!(allocated.len(), 63);
    assert!(allocated.ends_with("-2"));
}

#[tokio::test]
async fn existing_catalog_does_not_reimport_later_legacy_changes() {
    let fixture = Fixture::new();
    let paths = fixture.paths();
    ProjectCatalog::load_from_paths(paths.clone())
        .await
        .expect("initialize catalog");
    let missing = fixture._temp.path().join("later-legacy");
    let missing_text = missing.to_string_lossy();
    let registry = serde_json::json!({
        "projects": {
            missing_text.as_ref(): {
                "path": missing,
                "name": "later",
                "pinned": false,
                "last_seen": UNIX_EPOCH
            }
        }
    });
    tokio::fs::write(
        &paths.legacy_registry,
        serde_json::to_vec_pretty(&registry).expect("serialize registry"),
    )
    .await
    .expect("write later legacy state");

    let reopened = ProjectCatalog::load_from_paths(paths)
        .await
        .expect("reopen authoritative catalog");

    assert!(reopened.unresolved_legacy.is_empty());
    assert!(reopened.instances.is_empty());
}

#[tokio::test]
async fn mismatched_legacy_registry_path_blocks_catalog_creation() {
    let fixture = Fixture::new();
    let paths = fixture.paths();
    let key = fixture._temp.path().join("key");
    let recorded = fixture._temp.path().join("recorded");
    let key_text = key.to_string_lossy();
    let registry = serde_json::json!({
        "projects": {
            key_text.as_ref(): {
                "path": recorded,
                "name": "mismatch",
                "pinned": false,
                "last_seen": UNIX_EPOCH
            }
        }
    });
    tokio::fs::write(
        &paths.legacy_registry,
        serde_json::to_vec_pretty(&registry).expect("serialize registry"),
    )
    .await
    .expect("write mismatched registry");

    let error = ProjectCatalog::load_from_paths(paths.clone())
        .await
        .expect_err("mismatched registry must fail");

    assert!(matches!(error, CatalogError::InvalidData { .. }));
    assert!(!paths.catalog.exists());
}

#[tokio::test]
async fn malformed_legacy_registry_fields_block_catalog_creation() {
    let fixture = Fixture::new();
    let paths = fixture.paths();
    let missing = fixture._temp.path().join("malformed");
    let missing_text = missing.to_string_lossy();
    let registry = serde_json::json!({
        "projects": {
            missing_text.as_ref(): {
                "path": missing,
                "name": "malformed",
                "pinned": "yes",
                "last_seen": UNIX_EPOCH
            }
        }
    });
    tokio::fs::write(
        &paths.legacy_registry,
        serde_json::to_vec_pretty(&registry).expect("serialize malformed registry"),
    )
    .await
    .expect("write malformed registry");

    let error = ProjectCatalog::load_from_paths(paths.clone())
        .await
        .expect_err("malformed typed registry field must fail");

    assert!(matches!(error, CatalogError::InvalidData { .. }));
    assert!(!paths.catalog.exists());
}

#[tokio::test]
async fn malformed_legacy_compatibility_json_does_not_block_catalog_creation() {
    let fixture = Fixture::new();
    let paths = fixture.paths();
    let registry_path = fixture._temp.path().join("registry-project");
    let registry_path_text = registry_path.to_string_lossy();
    let registry = serde_json::json!({
        "projects": {
            registry_path_text.as_ref(): {
                "path": registry_path,
                "name": "registry project",
                "pinned": false,
                "last_seen": UNIX_EPOCH
            }
        }
    });
    let malformed_attachments = b"{\"attachments\":";
    let malformed_runtime = b"{\"services\":[";
    tokio::fs::write(
        &paths.legacy_registry,
        serde_json::to_vec_pretty(&registry).expect("serialize registry"),
    )
    .await
    .expect("write registry");
    tokio::fs::write(&paths.legacy_attachments, malformed_attachments)
        .await
        .expect("write malformed attachments");
    tokio::fs::write(&paths.legacy_runtime_state, malformed_runtime)
        .await
        .expect("write malformed runtime state");

    let catalog = ProjectCatalog::load_from_paths(paths.clone())
        .await
        .expect("create catalog from valid registry evidence");

    let record = catalog
        .unresolved_legacy
        .get(&crate::normalize_project_locator(&registry_path).expect("normalize registry locator"))
        .expect("preserve registry evidence");
    assert_eq!(
        record.sources,
        BTreeSet::from([LegacyLocatorSource::Registry])
    );
    assert_eq!(
        tokio::fs::read(&paths.legacy_attachments)
            .await
            .expect("read malformed attachments"),
        malformed_attachments
    );
    assert_eq!(
        tokio::fs::read(&paths.legacy_runtime_state)
            .await
            .expect("read malformed runtime state"),
        malformed_runtime
    );
}

#[tokio::test]
async fn invalid_legacy_compatibility_schema_is_discarded_atomically() {
    let fixture = Fixture::new();
    let paths = fixture.paths();
    let attachment_path = fixture._temp.path().join("partial-attachment");
    let runtime_path = fixture._temp.path().join("partial-runtime");
    let attachment_path_text = attachment_path.to_string_lossy();
    let runtime_path_text = runtime_path.to_string_lossy();
    let attachments = serde_json::json!({
        "attachments": {
            attachment_path_text.as_ref(): []
        },
        "manually_stopped": "invalid"
    });
    let runtime = serde_json::json!({
        "services": [
            { "path": runtime_path_text.as_ref() },
            { "path": false }
        ]
    });
    tokio::fs::write(
        &paths.legacy_attachments,
        serde_json::to_vec_pretty(&attachments).expect("serialize attachments"),
    )
    .await
    .expect("write attachments");
    tokio::fs::write(
        &paths.legacy_runtime_state,
        serde_json::to_vec_pretty(&runtime).expect("serialize runtime state"),
    )
    .await
    .expect("write runtime state");

    let catalog = ProjectCatalog::load_from_paths(paths)
        .await
        .expect("discard malformed compatibility evidence");

    assert!(!catalog.unresolved_legacy.contains_key(&attachment_path));
    assert!(!catalog.unresolved_legacy.contains_key(&runtime_path));
}

#[tokio::test]
async fn clean_forgets_unpinned_missing_instances_and_preserves_project_data() {
    let fixture = Fixture::new();
    let paths = fixture.paths();
    let unpinned = fixture.project("unpinned");
    let pinned = fixture.project("pinned");
    let reappeared = fixture._temp.path().join("reappeared");
    let unpinned_text = unpinned.to_string_lossy();
    let pinned_text = pinned.to_string_lossy();
    let reappeared_text = reappeared.to_string_lossy();
    let registry = serde_json::json!({
        "projects": {
            unpinned_text.as_ref(): {
                "path": unpinned,
                "name": "unpinned",
                "pinned": false,
                "last_seen": UNIX_EPOCH
            },
            pinned_text.as_ref(): {
                "path": pinned,
                "name": "pinned",
                "pinned": true,
                "last_seen": UNIX_EPOCH
            },
            reappeared_text.as_ref(): {
                "path": reappeared,
                "name": "reappeared",
                "pinned": false,
                "last_seen": UNIX_EPOCH
            }
        }
    });
    tokio::fs::write(
        &paths.legacy_registry,
        serde_json::to_vec_pretty(&registry).expect("serialize registry"),
    )
    .await
    .expect("write registry");
    ProjectCatalog::load_from_paths(paths.clone())
        .await
        .expect("import projects");
    let mut catalog = ProjectCatalog::load_from_paths(paths)
        .await
        .expect("open catalog for cleanup");
    let pinned_id = catalog
        .instance_for_path(&pinned)
        .expect("pinned instance identity");
    let project_data = fixture._temp.path().join("project-data");
    std::fs::create_dir(&project_data).expect("create project data");
    let sentinel = project_data.join("sentinel");
    std::fs::write(&sentinel, "preserved").expect("write resource sentinel");

    std::fs::remove_dir_all(&unpinned).expect("remove unpinned project");
    std::fs::remove_dir_all(&pinned).expect("remove pinned project");
    std::fs::create_dir(&reappeared).expect("restore unresolved project path");

    assert_eq!(
        catalog
            .prune_missing_projects()
            .expect("refresh and forget missing projects"),
        1
    );
    assert!(catalog.get_project(&unpinned).is_none());
    assert!(
        catalog
            .get_project(&pinned)
            .is_some_and(|entry| entry.pinned)
    );
    assert_eq!(
        catalog.instances[&pinned_id].presence,
        CatalogPresence::Missing
    );
    assert!(catalog.get_project(&reappeared).is_some());
    assert_eq!(
        std::fs::read_to_string(sentinel).expect("read resource sentinel"),
        "preserved"
    );
}

#[tokio::test]
async fn failed_registration_save_keeps_in_memory_catalog_unchanged() {
    let fixture = Fixture::new();
    let project = fixture.project("transactional");
    let storage_path = fixture._temp.path().join("catalog-is-a-directory");
    std::fs::create_dir(&storage_path).expect("create blocking directory");
    let mut catalog = ProjectCatalog::with_path(storage_path);
    let before = catalog.clone();
    let discovery = ProjectCatalog::discover(project)
        .await
        .expect("discover project");

    catalog
        .register_project_and_save(discovery, Some("transactional".to_owned()))
        .await
        .expect_err("catalog replacement must fail");

    assert_eq!(catalog, before);
}

#[tokio::test]
async fn first_publish_sync_failure_reports_published_state_and_cleans_temporary() {
    let fixture = Fixture::new();
    let paths = fixture.paths();
    let catalog = ProjectCatalog::with_path(paths.catalog.clone());

    let error = publish_new_catalog_with_parent_sync(&catalog, &paths.catalog, |path| async move {
        Err(CatalogError::Io {
            operation: "perform injected parent sync",
            path,
            source: io::Error::other("injected parent sync failure"),
        })
    })
    .await
    .expect_err("injected parent sync failure must be reported");

    let CatalogError::PublishedNotDurable { reason, .. } = error else {
        panic!("expected published-not-durable error");
    };
    assert!(reason.contains("injected parent sync failure"));
    let published = ProjectCatalog::load_existing(&paths.catalog)
        .await
        .expect("load newly published catalog");
    assert_eq!(published, catalog);

    let parent = paths.catalog.parent().expect("catalog parent");
    let temporary_files = std::fs::read_dir(parent)
        .expect("read catalog directory")
        .filter_map(Result::ok)
        .filter(|entry| {
            entry
                .file_name()
                .to_str()
                .is_some_and(|name| name.starts_with(".catalog.json.") && name.ends_with(".tmp"))
        })
        .count();
    assert_eq!(temporary_files, 0);
}

#[tokio::test]
async fn post_rename_sync_failure_keeps_memory_aligned_with_published_catalog() {
    let fixture = Fixture::new();
    let paths = fixture.paths();
    let first_project = fixture.project("published-first");
    let second_project = fixture.project("published-second");
    let mut catalog = ProjectCatalog::load_from_paths(paths.clone())
        .await
        .expect("initialize catalog");
    let first_discovery = ProjectCatalog::discover(first_project)
        .await
        .expect("discover first project");
    let mut candidate = catalog.clone();
    let first_id = candidate
        .register_project(first_discovery, Some("first".to_owned()))
        .expect("register first candidate");

    let error = catalog
        .commit_candidate_with_parent_sync(candidate.clone(), |path| async move {
            Err(CatalogError::Io {
                operation: "perform injected parent sync",
                path,
                source: io::Error::other("injected parent sync failure"),
            })
        })
        .await
        .expect_err("injected parent sync failure must be reported");

    assert!(matches!(error, CatalogError::PublishedNotDurable { .. }));
    assert_eq!(catalog, candidate);
    let published = ProjectCatalog::load_existing(&paths.catalog)
        .await
        .expect("load atomically published catalog");
    assert_eq!(published, candidate);

    let second_discovery = ProjectCatalog::discover(second_project)
        .await
        .expect("discover second project");
    catalog
        .register_project_and_save(second_discovery, Some("second".to_owned()))
        .await
        .expect("commit a later catalog mutation");
    let final_catalog = ProjectCatalog::load_existing(&paths.catalog)
        .await
        .expect("load final catalog");
    assert!(final_catalog.instances.contains_key(&first_id));
    assert_eq!(final_catalog.instances.len(), 2);
}

#[tokio::test]
async fn validation_rejects_git_project_ids_that_do_not_match_their_origin() {
    let fixture = Fixture::new();
    let project = fixture.git_project("derived-id");
    let mut catalog = ProjectCatalog::with_path(fixture.paths().catalog);
    let discovery = ProjectCatalog::discover(project)
        .await
        .expect("discover Git project");
    let instance_id = catalog
        .register_project(discovery, Some("derived".to_owned()))
        .expect("register Git project");
    let project_id = catalog.instances[&instance_id].project_id;
    let ProjectOrigin::Git {
        repository_relative_root,
        ..
    } = &mut catalog
        .projects
        .get_mut(&project_id)
        .expect("registered project record")
        .origin
    else {
        panic!("expected Git project origin");
    };
    *repository_relative_root = PathBuf::from("different-root");

    assert!(matches!(
        catalog.validate(),
        Err(CatalogError::Invariant(_))
    ));
}

#[tokio::test]
async fn validation_rejects_a_legacy_alias_for_another_active_instance() {
    let fixture = Fixture::new();
    let first_path = fixture.project("first-alias");
    let second_path = fixture.project("second-alias");
    let mut catalog = ProjectCatalog::with_path(fixture.paths().catalog);
    let first = ProjectCatalog::discover(first_path.clone())
        .await
        .expect("discover first project");
    catalog
        .register_project(first, Some("first".to_owned()))
        .expect("register first project");
    let second = ProjectCatalog::discover(second_path)
        .await
        .expect("discover second project");
    let second_id = catalog
        .register_project(second, Some("second".to_owned()))
        .expect("register second project");
    catalog.legacy_paths.insert(
        std::fs::canonicalize(first_path).expect("canonical first path"),
        second_id,
    );

    assert!(matches!(
        catalog.validate(),
        Err(CatalogError::Invariant(_))
    ));
}

#[tokio::test]
async fn copied_live_identity_is_rejected_without_catalog_mutation() {
    let fixture = Fixture::new();
    let paths = fixture.paths();
    let original = fixture.git_project("original");
    let mut catalog = ProjectCatalog::load_from_paths(paths)
        .await
        .expect("initialize catalog");
    let first = ProjectCatalog::discover(original.clone())
        .await
        .expect("discover original");
    catalog
        .register_project(first, Some("project".to_owned()))
        .expect("register original");
    let before = catalog.clone();
    let copied = fixture._temp.path().join("copied");
    copy_directory(&original, &copied);
    let duplicate = ProjectCatalog::discover(copied)
        .await
        .expect("discover copied project");

    let error = catalog
        .register_project(duplicate, Some("copy".to_owned()))
        .expect_err("copied marker must fail");

    assert!(matches!(error, CatalogError::LiveIdentityConflict { .. }));
    assert_eq!(catalog, before);
}

#[tokio::test]
async fn reappeared_last_known_copy_blocks_a_second_live_locator() {
    let fixture = Fixture::new();
    let paths = fixture.paths();
    let original = fixture.git_project("last-known");
    let mut catalog = ProjectCatalog::load_from_paths(paths.clone())
        .await
        .expect("initialize catalog");
    let discovery = ProjectCatalog::discover(original.clone())
        .await
        .expect("discover original");
    catalog
        .register_project_and_save(discovery, Some("project".to_owned()))
        .await
        .expect("register original");
    let copied = fixture._temp.path().join("copied-last-known");
    copy_directory(&original, &copied);
    std::fs::remove_dir_all(&original).expect("remove current locator");
    let mut catalog = ProjectCatalog::load_from_paths(paths)
        .await
        .expect("reopen missing catalog record");
    copy_directory(&copied, &original);
    let duplicate = ProjectCatalog::discover(copied)
        .await
        .expect("discover copied locator");
    let before = catalog.clone();

    let error = catalog
        .register_project(duplicate, Some("copy".to_owned()))
        .expect_err("reappeared last-known identity must block a second live copy");

    assert!(matches!(error, CatalogError::LiveIdentityConflict { .. }));
    assert_eq!(catalog, before);
}

#[tokio::test]
async fn initial_catalog_publication_converges() {
    let fixture = Fixture::new();
    let paths = fixture.paths();
    let project = fixture.project("concurrent-non-git");
    let project_text = project.to_string_lossy();
    let registry = serde_json::json!({
        "projects": {
            project_text.as_ref(): {
                "path": project,
                "name": "concurrent",
                "pinned": false,
                "last_seen": UNIX_EPOCH
            }
        }
    });
    tokio::fs::write(
        &paths.legacy_registry,
        serde_json::to_vec_pretty(&registry).expect("serialize registry"),
    )
    .await
    .expect("write registry");

    let (left, right) = tokio::join!(
        ProjectCatalog::load_from_paths(paths.clone()),
        ProjectCatalog::load_from_paths(paths.clone())
    );

    let left = left.expect("left catalog");
    let right = right.expect("right catalog");
    assert_eq!(left, right);
    assert_eq!(left.instances.len(), 1);
}

#[tokio::test]
async fn legacy_inputs_remain_byte_identical_after_catalog_creation() {
    let fixture = Fixture::new();
    let paths = fixture.paths();
    let registry = b"{\n  \"projects\": {}\n}\n";
    let attachments = b"{\n  \"attachments\": {}, \"manually_stopped\": []\n}\n";
    let runtime = b"{\n  \"services\": []\n}\n";
    tokio::fs::write(&paths.legacy_registry, registry)
        .await
        .expect("write registry");
    tokio::fs::write(&paths.legacy_attachments, attachments)
        .await
        .expect("write attachments");
    tokio::fs::write(&paths.legacy_runtime_state, runtime)
        .await
        .expect("write runtime");

    ProjectCatalog::load_from_paths(paths.clone())
        .await
        .expect("create catalog");

    assert_eq!(
        tokio::fs::read(&paths.legacy_registry)
            .await
            .expect("read registry"),
        registry
    );
    assert_eq!(
        tokio::fs::read(&paths.legacy_attachments)
            .await
            .expect("read attachments"),
        attachments
    );
    assert_eq!(
        tokio::fs::read(&paths.legacy_runtime_state)
            .await
            .expect("read runtime"),
        runtime
    );
}

#[tokio::test]
async fn agent_binding_is_durable_idempotent_and_released_by_forget() {
    let fixture = Fixture::new();
    let paths = fixture.paths();
    let first_path = fixture.git_project("bound-project");
    let second_path = fixture.git_project("other-project");
    let mut catalog = ProjectCatalog::load_from_paths(paths.clone())
        .await
        .expect("initialize catalog");
    let first = catalog
        .register_project(
            ProjectCatalog::discover(first_path.clone())
                .await
                .expect("discover first project"),
            Some("bound".to_owned()),
        )
        .expect("register first project");
    let second = catalog
        .register_project(
            ProjectCatalog::discover(second_path)
                .await
                .expect("discover second project"),
            Some("other".to_owned()),
        )
        .expect("register second project");
    let key = AgentConversationKey::digest("private conversation").expect("digest conversation");

    assert!(
        catalog
            .bind_agent_conversation(key.clone(), first)
            .expect("bind first instance")
    );
    assert!(
        !catalog
            .bind_agent_conversation(key.clone(), first)
            .expect("repeat binding")
    );
    assert!(matches!(
        catalog.bind_agent_conversation(key.clone(), second),
        Err(CatalogError::AgentBindingConflict)
    ));
    catalog.save().await.expect("persist binding");

    let mut reopened = ProjectCatalog::load_from_paths(paths)
        .await
        .expect("reopen binding");
    assert_eq!(reopened.agent_binding(&key), Some(first));
    assert!(
        reopened
            .unregister_project(&first_path)
            .expect("forget bound project")
    );
    assert_eq!(reopened.agent_binding(&key), None);
}

#[tokio::test]
async fn missing_agent_bound_project_survives_pruning_until_explicit_forget() {
    let fixture = Fixture::new();
    let project = fixture.project("bound-missing-project");
    let mut catalog = ProjectCatalog::with_path(fixture.paths().catalog);
    let instance_id = catalog
        .register_project(
            ProjectCatalog::discover(project.clone())
                .await
                .expect("discover bound project"),
            Some("bound-missing-project".to_owned()),
        )
        .expect("register bound project");
    let conversation =
        AgentConversationKey::digest("active conversation").expect("digest conversation");
    catalog
        .bind_agent_conversation(conversation.clone(), instance_id)
        .expect("bind conversation");
    std::fs::remove_dir_all(&project).expect("remove bound project");

    assert_eq!(
        catalog
            .prune_missing_projects()
            .expect("prune missing projects"),
        0
    );
    assert_eq!(
        catalog.instances[&instance_id].presence,
        CatalogPresence::Missing
    );
    assert_eq!(
        catalog.agent_binding(&conversation),
        Some(instance_id),
        "automatic pruning must preserve first-project binding authority"
    );

    assert!(
        catalog
            .unregister_project(&project)
            .expect("explicitly forget bound project")
    );
    assert_eq!(catalog.agent_binding(&conversation), None);
    assert!(!catalog.instances.contains_key(&instance_id));
}

#[tokio::test]
async fn native_v5_requires_domain_index_without_rewriting() {
    let fixture = Fixture::new();
    let paths = fixture.paths();
    let catalog = ProjectCatalog::with_path(paths.catalog.clone());
    let original = catalog_fixture_bytes(&catalog, CATALOG_VERSION, false);
    tokio::fs::write(&paths.catalog, &original)
        .await
        .expect("write incomplete v5 catalog");

    let error = ProjectCatalog::load_from_paths(paths.clone())
        .await
        .expect_err("v5 domain index is required");

    assert!(matches!(error, CatalogError::InvalidData { .. }));
    assert_eq!(
        tokio::fs::read(&paths.catalog)
            .await
            .expect("read rejected v5 catalog"),
        original
    );
}

#[tokio::test]
async fn native_v5_requires_agent_bindings_without_rewriting() {
    let fixture = Fixture::new();
    let paths = fixture.paths();
    let catalog = ProjectCatalog::with_path(paths.catalog.clone());
    let mut value = serde_json::to_value(catalog).expect("serialize current catalog");
    value
        .as_object_mut()
        .expect("catalog object")
        .remove("agent_bindings");
    let mut original = serde_json::to_vec_pretty(&value).expect("encode incomplete catalog");
    original.push(b'\n');
    tokio::fs::write(&paths.catalog, &original)
        .await
        .expect("write incomplete v5 catalog");

    let error = ProjectCatalog::load_from_paths(paths.clone())
        .await
        .expect_err("v5 agent binding index is required");

    assert!(matches!(error, CatalogError::InvalidData { .. }));
    assert_eq!(
        tokio::fs::read(&paths.catalog)
            .await
            .expect("read rejected v5 catalog"),
        original
    );
}

#[tokio::test]
async fn exact_and_wildcard_domain_targets_survive_catalog_reopen() {
    let fixture = Fixture::new();
    let paths = fixture.paths();
    let project = fixture.project("domain-project");
    let mut catalog = ProjectCatalog::load_from_paths(paths.clone())
        .await
        .expect("initialize catalog");
    let discovery = ProjectCatalog::discover(project)
        .await
        .expect("discover project");
    let instance_id = catalog
        .register_project(discovery, Some("domain-project".to_owned()))
        .expect("register project");
    catalog
        .replace_domain_claims(
            instance_id,
            [
                DomainClaim::service(
                    "domain-project.localhost"
                        .parse()
                        .expect("valid exact domain"),
                    instance_id,
                    "domain-project:web".to_owned(),
                ),
                DomainClaim::service_pattern(
                    DomainPattern::wildcard(
                        "frame.domain-project.localhost"
                            .parse()
                            .expect("valid wildcard suffix"),
                    ),
                    instance_id,
                    "domain-project:frame".to_owned(),
                    false,
                ),
                DomainClaim::service(
                    "frame.domain-project.localhost"
                        .parse()
                        .expect("valid frame origin"),
                    instance_id,
                    "domain-project:frame".to_owned(),
                ),
            ],
        )
        .expect("replace domain claims");
    catalog.save().await.expect("save domain claims");

    let reopened = ProjectCatalog::load_from_paths(paths)
        .await
        .expect("reopen catalog");

    assert_eq!(
        reopened.domain_index().resolve("DOMAIN-PROJECT.LOCALHOST."),
        Some(&DomainTarget::Service {
            project_instance_id: instance_id,
            service_name: Some("domain-project:web".to_owned()),
            primary: true,
        })
    );
    assert!(
        reopened.instances[&instance_id]
            .domain_claims
            .contains("domain-project.localhost")
    );
    assert!(matches!(
        reopened
            .domain_index()
            .resolve("preview.frame.domain-project.localhost"),
        Some(DomainTarget::Service {
            project_instance_id,
            service_name: Some(service_name),
            primary: false,
        }) if *project_instance_id == instance_id
            && service_name == "domain-project:frame"
    ));
    assert!(
        reopened.instances[&instance_id]
            .domain_claims
            .contains("*.frame.domain-project.localhost")
    );
}

#[tokio::test]
async fn conflicting_catalog_replacement_preserves_the_previous_claim_set() {
    let fixture = Fixture::new();
    let mut catalog = ProjectCatalog::with_path(fixture.paths().catalog);
    let first_path = fixture.project("first-domain-project");
    let second_path = fixture.project("second-domain-project");
    let first = catalog
        .register_project(
            ProjectCatalog::discover(first_path)
                .await
                .expect("discover first project"),
            Some("first".to_owned()),
        )
        .expect("register first project");
    let second = catalog
        .register_project(
            ProjectCatalog::discover(second_path)
                .await
                .expect("discover second project"),
            Some("second".to_owned()),
        )
        .expect("register second project");
    catalog
        .replace_domain_claims(
            first,
            [DomainClaim::service(
                "shared.localhost".parse().expect("valid domain"),
                first,
                "first:web".to_owned(),
            )],
        )
        .expect("record first claim");
    let before = catalog.clone();

    let error = catalog
        .replace_domain_claims(
            second,
            [DomainClaim::service(
                "shared.localhost".parse().expect("valid domain"),
                second,
                "second:web".to_owned(),
            )],
        )
        .expect_err("conflict must fail");

    assert!(error.to_string().contains("first:web"));
    assert!(error.to_string().contains("second:web"));
    assert_eq!(catalog, before);
}

#[tokio::test]
async fn forgetting_an_instance_releases_its_exact_domains() {
    let fixture = Fixture::new();
    let project = fixture.project("forgotten-domain-project");
    let mut catalog = ProjectCatalog::with_path(fixture.paths().catalog);
    let instance_id = catalog
        .register_project(
            ProjectCatalog::discover(project.clone())
                .await
                .expect("discover project"),
            Some("forgotten".to_owned()),
        )
        .expect("register project");
    catalog
        .replace_domain_claims(
            instance_id,
            [DomainClaim::service(
                "forgotten.localhost".parse().expect("valid domain"),
                instance_id,
                "forgotten:web".to_owned(),
            )],
        )
        .expect("record claim");

    assert!(
        catalog
            .unregister_project(&project)
            .expect("forget project")
    );

    assert!(
        catalog
            .domain_index()
            .resolve("forgotten.localhost")
            .is_none()
    );
    assert!(!catalog.instances.contains_key(&instance_id));
}

#[tokio::test]
async fn reconcile_missing_treats_non_git_project_converted_to_git_as_missing_and_prunable() {
    let fixture = Fixture::new();
    let project = fixture.project("converted-to-git");
    let mut catalog = ProjectCatalog::with_path(fixture.paths().catalog);
    let instance_id = catalog
        .register_project(
            ProjectCatalog::discover(project.clone())
                .await
                .expect("discover non-git project"),
            Some("converted".to_owned()),
        )
        .expect("register non-git project");
    assert_eq!(
        catalog.instances[&instance_id].presence,
        CatalogPresence::Active
    );

    // Converting the directory into a Git repository changes its identity class
    // away from NonGit without creating `.git/locald` markers.
    git(&project, &["init", "-b", "main"]);
    assert!(!project.join(".git/locald").exists());

    let changed = catalog.reconcile_missing().expect("reconcile presence");
    assert_eq!(changed, 1);
    assert_eq!(
        catalog.instances[&instance_id].presence,
        CatalogPresence::Missing
    );
    assert!(catalog.instances[&instance_id].current_path.is_none());

    // A second reconciliation must NOT re-activate the mismatched NonGit record.
    assert_eq!(catalog.reconcile_missing().expect("reconcile again"), 0);
    assert_eq!(
        catalog.instances[&instance_id].presence,
        CatalogPresence::Missing
    );

    // Once unpinned, pruning removes the stale NonGit record cleanly.
    let removed = catalog
        .prune_missing_projects_retaining(&BTreeSet::new())
        .expect("prune mismatched non-git record");
    assert_eq!(removed, 1);
    assert!(!catalog.instances.contains_key(&instance_id));
    assert!(!project.join(".git/locald").exists());
}

#[allow(clippy::disallowed_methods)]
fn git(current_dir: &Path, arguments: &[&str]) {
    let output = Command::new("git")
        .args(arguments)
        .current_dir(current_dir)
        .env_remove("GIT_DIR")
        .env_remove("GIT_WORK_TREE")
        .env_remove("GIT_COMMON_DIR")
        .output()
        .expect("run git");
    assert!(
        output.status.success(),
        "git {} failed: {}",
        arguments.join(" "),
        String::from_utf8_lossy(&output.stderr)
    );
}

fn copy_directory(source: &Path, destination: &Path) {
    std::fs::create_dir(destination).expect("create destination");
    for entry in std::fs::read_dir(source).expect("read source") {
        let entry = entry.expect("source entry");
        let target = destination.join(entry.file_name());
        if entry.file_type().expect("entry type").is_dir() {
            copy_directory(&entry.path(), &target);
        } else {
            std::fs::copy(entry.path(), target).expect("copy file");
        }
    }
}
