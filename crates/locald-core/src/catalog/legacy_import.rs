use std::collections::{BTreeMap, BTreeSet};
use std::io;
use std::path::{Path, PathBuf};

use serde_json::Value;

use super::records::{LegacyLocatorSource, UnresolvedLegacyProject};
use super::{CatalogError, CatalogPaths};

pub(super) async fn collect_legacy_evidence(
    paths: &CatalogPaths,
) -> Result<BTreeMap<PathBuf, UnresolvedLegacyProject>, CatalogError> {
    let mut evidence = BTreeMap::new();
    if let Some(value) = read_optional_json(&paths.legacy_registry).await? {
        collect_registry_evidence(&paths.legacy_registry, &value, &mut evidence)?;
    }
    collect_best_effort_compatibility_evidence(
        &paths.legacy_attachments,
        &mut evidence,
        collect_attachment_evidence,
    )
    .await;
    collect_best_effort_compatibility_evidence(
        &paths.legacy_runtime_state,
        &mut evidence,
        collect_runtime_evidence,
    )
    .await;
    Ok(evidence)
}

pub(super) fn normalize_legacy_evidence(
    evidence: BTreeMap<PathBuf, UnresolvedLegacyProject>,
) -> Result<BTreeMap<PathBuf, UnresolvedLegacyProject>, CatalogError> {
    let mut normalized = BTreeMap::<PathBuf, UnresolvedLegacyProject>::new();
    for (source_path, mut record) in evidence {
        let path = crate::normalize_project_locator(&source_path)
            .or_else(|_| crate::locator::absolute_project_locator(&source_path))
            .map_err(|source| CatalogError::Io {
                operation: "normalize legacy project locator",
                path: source_path,
                source,
            })?;
        record.path.clone_from(&path);
        match normalized.entry(path) {
            std::collections::btree_map::Entry::Vacant(entry) => {
                entry.insert(record);
            }
            std::collections::btree_map::Entry::Occupied(mut entry) => {
                let existing = entry.get_mut();
                if record.display_name.is_some()
                    && (existing.display_name.is_none() || record.last_seen > existing.last_seen)
                {
                    existing.display_name = record.display_name;
                }
                existing.pinned |= record.pinned;
                existing.last_seen = existing.last_seen.max(record.last_seen);
                existing.sources.extend(record.sources);
            }
        }
    }
    Ok(normalized)
}

type CompatibilityEvidenceCollector =
    fn(&Path, &Value, &mut BTreeMap<PathBuf, UnresolvedLegacyProject>) -> Result<(), CatalogError>;

async fn collect_best_effort_compatibility_evidence(
    path: &Path,
    evidence: &mut BTreeMap<PathBuf, UnresolvedLegacyProject>,
    collector: CompatibilityEvidenceCollector,
) {
    let Ok(Some(value)) = read_optional_json(path).await else {
        return;
    };
    let mut candidate = evidence.clone();
    if collector(path, &value, &mut candidate).is_ok() {
        *evidence = candidate;
    }
}

async fn read_optional_json(path: &Path) -> Result<Option<Value>, CatalogError> {
    match tokio::fs::read_to_string(path).await {
        Ok(content) if content.trim().is_empty() => Ok(None),
        Ok(content) => {
            serde_json::from_str(&content)
                .map(Some)
                .map_err(|source| CatalogError::InvalidData {
                    path: path.to_path_buf(),
                    reason: source.to_string(),
                })
        }
        Err(source) if source.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(source) => Err(CatalogError::Io {
            operation: "read legacy state",
            path: path.to_path_buf(),
            source,
        }),
    }
}

fn collect_registry_evidence(
    source_path: &Path,
    value: &Value,
    evidence: &mut BTreeMap<PathBuf, UnresolvedLegacyProject>,
) -> Result<(), CatalogError> {
    let Some(projects) = optional_object_field(source_path, value, "projects")? else {
        return Ok(());
    };
    for (key, entry_value) in projects {
        let entry = entry_value
            .as_object()
            .ok_or_else(|| CatalogError::InvalidData {
                path: source_path.to_path_buf(),
                reason: format!("registry entry `{key}` must be an object"),
            })?;
        let path = PathBuf::from(key);
        if let Some(recorded_path) = entry.get("path") {
            let recorded_path =
                recorded_path
                    .as_str()
                    .ok_or_else(|| CatalogError::InvalidData {
                        path: source_path.to_path_buf(),
                        reason: format!("registry path for `{key}` must be a string"),
                    })?;
            if Path::new(recorded_path) != path {
                return Err(CatalogError::InvalidData {
                    path: source_path.to_path_buf(),
                    reason: format!(
                        "registry key `{key}` disagrees with entry path `{recorded_path}`"
                    ),
                });
            }
        }
        let record = evidence_record(evidence, path, LegacyLocatorSource::Registry);
        record.display_name = match entry.get("name") {
            None | Some(Value::Null) => None,
            Some(Value::String(name)) => Some(name.clone()),
            Some(_) => {
                return Err(CatalogError::InvalidData {
                    path: source_path.to_path_buf(),
                    reason: format!("registry name for `{key}` must be a string or null"),
                });
            }
        };
        record.pinned |= match entry.get("pinned") {
            None => false,
            Some(Value::Bool(pinned)) => *pinned,
            Some(_) => {
                return Err(CatalogError::InvalidData {
                    path: source_path.to_path_buf(),
                    reason: format!("registry pinned flag for `{key}` must be a boolean"),
                });
            }
        };
        if let Some(last_seen) = entry.get("last_seen") {
            record.last_seen =
                Some(serde_json::from_value(last_seen.clone()).map_err(|source| {
                    CatalogError::InvalidData {
                        path: source_path.to_path_buf(),
                        reason: format!("invalid registry last_seen for `{key}`: {source}"),
                    }
                })?);
        }
    }
    Ok(())
}

fn collect_attachment_evidence(
    source_path: &Path,
    value: &Value,
    evidence: &mut BTreeMap<PathBuf, UnresolvedLegacyProject>,
) -> Result<(), CatalogError> {
    if let Some(attachments) = optional_object_field(source_path, value, "attachments")? {
        for key in attachments.keys() {
            evidence_record(
                evidence,
                PathBuf::from(key),
                LegacyLocatorSource::Attachment,
            );
        }
    }
    if let Some(stopped) = value.get("manually_stopped") {
        let stopped = stopped
            .as_array()
            .ok_or_else(|| CatalogError::InvalidData {
                path: source_path.to_path_buf(),
                reason: "`manually_stopped` must be an array".to_owned(),
            })?;
        for path in stopped {
            let path = path.as_str().ok_or_else(|| CatalogError::InvalidData {
                path: source_path.to_path_buf(),
                reason: "manual-stop project path must be a string".to_owned(),
            })?;
            evidence_record(
                evidence,
                PathBuf::from(path),
                LegacyLocatorSource::ManualStop,
            );
        }
    }
    Ok(())
}

fn collect_runtime_evidence(
    source_path: &Path,
    value: &Value,
    evidence: &mut BTreeMap<PathBuf, UnresolvedLegacyProject>,
) -> Result<(), CatalogError> {
    let Some(services_value) = value.get("services") else {
        ensure_object(source_path, value)?;
        return Ok(());
    };
    let services = services_value
        .as_array()
        .ok_or_else(|| CatalogError::InvalidData {
            path: source_path.to_path_buf(),
            reason: "`services` must be an array".to_owned(),
        })?;
    for service in services {
        let path = service.get("path").and_then(Value::as_str).ok_or_else(|| {
            CatalogError::InvalidData {
                path: source_path.to_path_buf(),
                reason: "runtime service path must be a string".to_owned(),
            }
        })?;
        evidence_record(
            evidence,
            PathBuf::from(path),
            LegacyLocatorSource::RuntimeState,
        );
    }
    Ok(())
}

fn optional_object_field<'a>(
    source_path: &Path,
    value: &'a Value,
    field: &str,
) -> Result<Option<&'a serde_json::Map<String, Value>>, CatalogError> {
    ensure_object(source_path, value)?;
    value.get(field).map_or(Ok(None), |field_value| {
        field_value
            .as_object()
            .map(Some)
            .ok_or_else(|| CatalogError::InvalidData {
                path: source_path.to_path_buf(),
                reason: format!("`{field}` must be an object"),
            })
    })
}

fn ensure_object(source_path: &Path, value: &Value) -> Result<(), CatalogError> {
    if value.is_object() {
        Ok(())
    } else {
        Err(CatalogError::InvalidData {
            path: source_path.to_path_buf(),
            reason: "top-level legacy state must be an object".to_owned(),
        })
    }
}

fn evidence_record(
    evidence: &mut BTreeMap<PathBuf, UnresolvedLegacyProject>,
    path: PathBuf,
    source: LegacyLocatorSource,
) -> &mut UnresolvedLegacyProject {
    let record = evidence
        .entry(path.clone())
        .or_insert_with(|| UnresolvedLegacyProject {
            path,
            display_name: None,
            pinned: false,
            last_seen: None,
            sources: BTreeSet::new(),
        });
    record.sources.insert(source);
    record
}
