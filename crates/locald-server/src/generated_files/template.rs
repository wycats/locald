use std::collections::BTreeMap;
use std::path::{Component, Path, PathBuf};

use anyhow::{Context, Result};
use jsonc_parser::{ParseOptions, parse_to_serde_value, parse_to_value};
use locald_core::config::{GeneratedFileConfig, LocaldConfig, ServiceConfig};
use locald_core::service::{ListenerName, ServiceKey, ServiceRuntimeBindings};
use regex::Regex;
use serde_json::Value;
use sha2::{Digest, Sha256};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use unicode_casefold::UnicodeCaseFold;
use unicode_normalization::UnicodeNormalization;

use crate::config_loader::{
    SERVICE_REFERENCE_PATTERN, ServiceReference, resolve_owned_service_reference,
};
use crate::health::ReadinessRequirement;

use super::os_fs::{
    open_source_under_project_capability, project_path_supported, projection_file_identity_from_std,
};
use super::types::{
    GeneratedFileFormat, LoadedSource, MAX_GENERATED_SOURCE_BYTES, MAX_GENERATED_SOURCE_BYTES_U64,
    PreparedGeneratedFileSet, RenderedGeneration, SourceFingerprint,
};

/// Return a generated-file name from a service interpolation field.
pub(crate) fn generated_name_from_path_field(field: &str) -> Option<&str> {
    field
        .strip_prefix("generated.")
        .and_then(|field| field.strip_suffix(".path"))
        .filter(|name| !name.is_empty())
}

/// Validate generated declarations and their private runtime references.
pub(crate) fn validate_declarations(config: &LocaldConfig) -> Result<()> {
    let valid_name = Regex::new(r"^[A-Za-z][A-Za-z0-9_-]{0,62}$")?;
    let mut project_targets = BTreeMap::new();

    for (service_name, service) in &config.services {
        if service.generated().is_empty() {
            continue;
        }
        anyhow::ensure!(
            service.supports_generated_files(),
            "service `{service_name}` declares generated files, but only host exec and worker services support them; build-enabled exec services require an explicit container mount contract"
        );

        let mut output_names = BTreeMap::new();
        for (name, generated) in service.generated() {
            anyhow::ensure!(
                valid_name.is_match(name),
                "service `{service_name}` generated file `{name}` is invalid; generated file names must start with a letter and contain only letters, digits, `_`, or `-` (maximum 63 characters)"
            );
            if let Some(existing) = output_names.insert(name.to_ascii_lowercase(), name.as_str()) {
                anyhow::bail!(
                    "service `{service_name}` generated files `{existing}` and `{name}` collide on a case-insensitive filesystem"
                );
            }
            validate_source_path(service_name, name, &generated.source)?;
            if let Some(project_path) = &generated.project_path {
                anyhow::ensure!(
                    project_path_supported(),
                    "service `{service_name}` generated file `{name}` uses project_path, which is supported only on macOS and Linux"
                );
                validate_project_path(service_name, name, &generated.source, project_path)?;
                // Conservatively reserve canonical caseless identities, including
                // Unicode-equivalent directory components on macOS filesystems.
                let normalized =
                    canonical_caseless(&normalized_relative_path(project_path).to_string_lossy());
                if let Some((existing_service, existing_name, existing_path)) = project_targets
                    .insert(
                        normalized,
                        (service_name.as_str(), name.as_str(), project_path.as_str()),
                    )
                {
                    anyhow::bail!(
                        "services `{existing_service}` and `{service_name}` generated files `{existing_name}` and `{name}` project paths `{existing_path}` and `{project_path}` collide on a case-insensitive filesystem"
                    );
                }
            }
            validate_replacement_pointers(service_name, name, generated)?;
            validate_replacement_references(service_name, name, service, generated)?;
        }
    }

    Ok(())
}

pub(super) async fn render_generation(
    key: &ServiceKey,
    bindings: &ServiceRuntimeBindings,
    prepared: &PreparedGeneratedFileSet,
    staging_dir: &Path,
) -> Result<RenderedGeneration> {
    let mut relative_paths = BTreeMap::new();
    let mut source_fingerprints = BTreeMap::new();
    let mut projected_contents = BTreeMap::new();

    for (name, source) in &prepared.sources {
        let mut value = source.value.clone();
        apply_replacements(
            &mut value,
            &source.replacements,
            key.name().as_str(),
            bindings,
        )
        .with_context(|| {
            format!(
                "failed to apply replacements for generated file `{name}` on service `{}`",
                key.name()
            )
        })?;

        let mut rendered =
            serde_json::to_vec_pretty(&value).context("failed to serialize generated JSON")?;
        rendered.push(b'\n');
        let relative = PathBuf::from(format!("{name}.json"));
        let output = staging_dir.join(&relative);
        let mut options = tokio::fs::OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        options.mode(0o600);
        let mut file = options
            .open(&output)
            .await
            .with_context(|| format!("failed to create generated file `{}`", output.display()))?;
        file.write_all(&rendered)
            .await
            .with_context(|| format!("failed to write generated file `{}`", output.display()))?;
        file.sync_all()
            .await
            .with_context(|| format!("failed to sync generated file `{}`", output.display()))?;
        relative_paths.insert(name.clone(), relative);
        source_fingerprints.insert(name.clone(), source.fingerprint.clone());
        if source.projection.is_some() {
            projected_contents.insert(name.clone(), rendered);
        }
    }

    Ok(RenderedGeneration {
        relative_paths,
        source_fingerprints,
        projected_contents,
    })
}

pub(super) async fn load_source(
    project_root: &Path,
    config: &GeneratedFileConfig,
) -> Result<LoadedSource> {
    let format = source_format(&config.source)?;
    let configured = Path::new(&config.source);
    let canonical_root = tokio::fs::canonicalize(project_root)
        .await
        .with_context(|| {
            format!(
                "failed to resolve generated-file project root `{}`",
                project_root.display()
            )
        })?;
    let root_metadata = tokio::fs::symlink_metadata(&canonical_root)
        .await
        .with_context(|| {
            format!(
                "failed to inspect generated-file project root `{}`",
                canonical_root.display()
            )
        })?;
    anyhow::ensure!(
        root_metadata.is_dir(),
        "generated-file project root `{}` is not a directory",
        canonical_root.display()
    );
    let root_identity = projection_file_identity_from_std(&root_metadata);
    let canonical_source = tokio::fs::canonicalize(canonical_root.join(configured))
        .await
        .with_context(|| format!("generated-file source `{}` does not exist", config.source))?;
    anyhow::ensure!(
        canonical_source.starts_with(&canonical_root),
        "generated-file source `{}` resolves outside project root `{}`",
        config.source,
        canonical_root.display()
    );
    let path_metadata = tokio::fs::symlink_metadata(&canonical_source)
        .await
        .with_context(|| {
            format!(
                "failed to inspect generated-file source `{}`",
                canonical_source.display()
            )
        })?;
    anyhow::ensure!(
        path_metadata.is_file(),
        "generated-file source `{}` is not a regular file",
        config.source
    );
    // Open the configured relative path through a directory capability rooted at the
    // canonical project directory. `cap_std` resolves every component beneath that
    // capability, so a replacement of an ancestor after the diagnostic
    // canonicalization above cannot redirect this descriptor outside the project.
    // It still follows supported in-project symlinks while rejecting escapes.
    let capability_root = canonical_root.clone();
    let configured = configured.to_path_buf();
    let source_for_diagnostics = canonical_source.clone();
    let file = tokio::task::spawn_blocking(move || {
        open_source_under_project_capability(&capability_root, &configured, &root_identity)
    })
    .await
    .context("generated-file source capability-open task failed")?
    .with_context(|| {
        format!(
            "failed to open generated-file source safely `{}`",
            source_for_diagnostics.display()
        )
    })?;
    let file = tokio::fs::File::from_std(file);
    let metadata = file.metadata().await.with_context(|| {
        format!(
            "failed to inspect generated-file source `{}`",
            canonical_source.display()
        )
    })?;
    anyhow::ensure!(
        metadata.is_file(),
        "generated-file source `{}` is not a regular file",
        config.source
    );
    anyhow::ensure!(
        metadata.len() <= MAX_GENERATED_SOURCE_BYTES_U64,
        "generated-file source `{}` is {} bytes; maximum supported size is {MAX_GENERATED_SOURCE_BYTES} bytes",
        config.source,
        metadata.len()
    );
    let source_length = usize::try_from(metadata.len()).with_context(|| {
        format!(
            "generated-file source `{}` does not fit in this platform's address space",
            config.source
        )
    })?;
    let mut bytes = Vec::with_capacity(source_length);
    file.take(MAX_GENERATED_SOURCE_BYTES_U64 + 1)
        .read_to_end(&mut bytes)
        .await
        .with_context(|| {
            format!(
                "failed to read generated-file source `{}`",
                canonical_source.display()
            )
        })?;
    anyhow::ensure!(
        bytes.len() <= MAX_GENERATED_SOURCE_BYTES,
        "generated-file source `{}` grew beyond the {MAX_GENERATED_SOURCE_BYTES}-byte limit while being read",
        config.source
    );
    let fingerprint = SourceFingerprint(Sha256::digest(&bytes).into());
    Ok(LoadedSource {
        bytes,
        identity: projection_file_identity_from_std(&metadata),
        fingerprint,
        format,
    })
}

pub(super) fn parse_source(source: &LoadedSource) -> Result<Value> {
    match source.format {
        GeneratedFileFormat::Json => {
            serde_json::from_slice(&source.bytes).context("source is not strict JSON")
        }
        GeneratedFileFormat::Jsonc => {
            let text = std::str::from_utf8(&source.bytes).context("JSONC source is not UTF-8")?;
            let options = ParseOptions {
                allow_comments: true,
                allow_loose_object_property_names: false,
                allow_trailing_commas: true,
                allow_missing_commas: false,
                allow_single_quoted_strings: false,
                allow_hexadecimal_numbers: false,
                allow_unary_plus_numbers: false,
            };
            parse_to_value(text, &options)
                .context("source is not supported JSONC")?
                .context("JSONC source is empty")?;
            parse_to_serde_value::<Value>(text, &options).context("source is not supported JSONC")
        }
    }
}

pub(super) fn validate_replacement_targets(
    root: &Value,
    replacements: &BTreeMap<String, Value>,
) -> Result<()> {
    let mut candidate = root.clone();
    for (pointer, replacement) in replacements {
        let target = candidate.pointer_mut(pointer).with_context(|| {
            format!("JSON Pointer `{pointer}` does not identify an existing value")
        })?;
        // Preserve the configured replacement's container shape while
        // validating targets in the same deterministic order used during
        // rendering. Runtime binding resolution changes scalar values, not
        // whether a replacement is an object, array, or scalar.
        *target = replacement.clone();
    }
    Ok(())
}

pub(super) fn canonical_caseless(value: &str) -> String {
    value.nfd().case_fold().nfd().collect()
}

pub(super) fn normalized_relative_path(path: &str) -> PathBuf {
    Path::new(path)
        .components()
        .filter_map(|component| match component {
            Component::Normal(value) => Some(value),
            Component::CurDir
            | Component::ParentDir
            | Component::RootDir
            | Component::Prefix(_) => None,
        })
        .collect()
}

pub(super) fn source_format(source: &str) -> Result<GeneratedFileFormat> {
    match Path::new(source)
        .extension()
        .and_then(|value| value.to_str())
    {
        Some("json") => Ok(GeneratedFileFormat::Json),
        Some("jsonc") => Ok(GeneratedFileFormat::Jsonc),
        _ => anyhow::bail!(
            "generated-file source `{source}` must use a `.json` or `.jsonc` extension"
        ),
    }
}

fn apply_replacements(
    root: &mut Value,
    replacements: &BTreeMap<String, Value>,
    service_name: &str,
    bindings: &ServiceRuntimeBindings,
) -> Result<()> {
    for (pointer, replacement) in replacements {
        let resolved = resolve_value(replacement, service_name, bindings)?;
        let target = root.pointer_mut(pointer).with_context(|| {
            format!("JSON Pointer `{pointer}` does not identify an existing value")
        })?;
        *target = resolved;
    }
    Ok(())
}

fn resolve_value(
    value: &Value,
    service_name: &str,
    bindings: &ServiceRuntimeBindings,
) -> Result<Value> {
    match value {
        Value::String(value) => resolve_string(value, service_name, bindings),
        Value::Array(values) => values
            .iter()
            .map(|value| resolve_value(value, service_name, bindings))
            .collect::<Result<Vec<_>>>()
            .map(Value::Array),
        Value::Object(values) => values
            .iter()
            .map(|(name, value)| {
                resolve_value(value, service_name, bindings)
                    .map(|resolved| (name.clone(), resolved))
            })
            .collect::<Result<serde_json::Map<_, _>>>()
            .map(Value::Object),
        Value::Null | Value::Bool(_) | Value::Number(_) => Ok(value.clone()),
    }
}

fn resolve_string(
    value: &str,
    service_name: &str,
    bindings: &ServiceRuntimeBindings,
) -> Result<Value> {
    let pattern = Regex::new(SERVICE_REFERENCE_PATTERN)?;
    let references = pattern
        .captures_iter(value)
        .map(|captures| {
            let full = captures
                .get(0)
                .context("generated replacement reference has no complete match")?;
            let body = captures
                .get(1)
                .context("generated replacement reference is missing its body")?
                .as_str();
            let reference = resolve_owned_service_reference(body, service_name)?;
            Ok((full.range(), reference))
        })
        .collect::<Result<Vec<_>>>()?;
    if references.is_empty() {
        return Ok(Value::String(value.to_owned()));
    }

    if references.len() == 1 && references[0].0 == (0..value.len()) {
        let port = resolve_binding_reference(&references[0].1, service_name, bindings)?;
        return Ok(Value::Number(port.into()));
    }

    let mut resolved = value.to_owned();
    let mut replacements = Vec::new();
    for (range, reference) in references {
        let port = resolve_binding_reference(&reference, service_name, bindings)?;
        replacements.push((range, port.to_string()));
    }
    replacements.sort_by_key(|(range, _)| std::cmp::Reverse(range.start));
    for (range, port) in replacements {
        resolved.replace_range(range, &port);
    }
    Ok(Value::String(resolved))
}

fn resolve_binding_reference(
    reference: &ServiceReference,
    service_name: &str,
    bindings: &ServiceRuntimeBindings,
) -> Result<u16> {
    let referenced_service = reference.service_name.as_str();
    let field = reference.field.as_str();
    anyhow::ensure!(
        referenced_service == service_name,
        "generated replacement references service `{referenced_service}`; generated files may use only their owning service `{service_name}`"
    );
    if field == "port" {
        return bindings
            .primary_port()
            .context("owning service has no primary port");
    }
    let listener = ListenerName::from_port_field(field)
        .with_context(|| format!("generated replacement references unsupported field `{field}`"))?;
    bindings
        .listener_port(listener)
        .with_context(|| format!("owning service has no listener `{listener}`"))
}

fn validate_source_path(service_name: &str, name: &str, source: &str) -> Result<()> {
    let path = Path::new(source);
    anyhow::ensure!(
        !path.is_absolute(),
        "service `{service_name}` generated file `{name}` source must be project-relative"
    );
    anyhow::ensure!(
        !source.trim().is_empty(),
        "service `{service_name}` generated file `{name}` source is empty"
    );
    anyhow::ensure!(
        !path.components().any(|component| matches!(
            component,
            Component::ParentDir | Component::RootDir | Component::Prefix(_)
        )),
        "service `{service_name}` generated file `{name}` source may not traverse outside the project"
    );
    source_format(source).with_context(|| {
        format!("service `{service_name}` generated file `{name}` has an unsupported source")
    })?;
    Ok(())
}

fn validate_project_path(
    service_name: &str,
    name: &str,
    source: &str,
    project_path: &str,
) -> Result<()> {
    let path = Path::new(project_path);
    anyhow::ensure!(
        !project_path.trim().is_empty(),
        "service `{service_name}` generated file `{name}` project_path is empty"
    );
    anyhow::ensure!(
        !path.is_absolute(),
        "service `{service_name}` generated file `{name}` project_path must be project-relative"
    );
    anyhow::ensure!(
        !path.components().any(|component| matches!(
            component,
            Component::ParentDir | Component::RootDir | Component::Prefix(_)
        )),
        "service `{service_name}` generated file `{name}` project_path may not traverse outside the project"
    );
    source_format(project_path).with_context(|| {
        format!("service `{service_name}` generated file `{name}` has an unsupported project_path")
    })?;
    anyhow::ensure!(
        normalized_relative_path(source) != normalized_relative_path(project_path),
        "service `{service_name}` generated file `{name}` project_path must differ from its source"
    );
    Ok(())
}

fn validate_replacement_pointers(
    service_name: &str,
    name: &str,
    config: &GeneratedFileConfig,
) -> Result<()> {
    let mut parsed = Vec::new();
    for pointer in config.replace.keys() {
        let tokens = parse_pointer(pointer).with_context(|| {
            format!(
                "service `{service_name}` generated file `{name}` has invalid JSON Pointer `{pointer}`"
            )
        })?;
        parsed.push((pointer, tokens));
    }

    for (index, (left_pointer, left)) in parsed.iter().enumerate() {
        for (right_pointer, right) in parsed.iter().skip(index + 1) {
            anyhow::ensure!(
                !is_prefix(left, right) && !is_prefix(right, left),
                "service `{service_name}` generated file `{name}` replacements `{left_pointer}` and `{right_pointer}` overlap"
            );
        }
    }
    Ok(())
}

fn parse_pointer(pointer: &str) -> Result<Vec<String>> {
    anyhow::ensure!(!pointer.is_empty(), "root replacement is not supported");
    anyhow::ensure!(pointer.starts_with('/'), "pointer must start with `/`");
    pointer[1..]
        .split('/')
        .map(|token| {
            let mut decoded = String::new();
            let mut characters = token.chars();
            while let Some(character) = characters.next() {
                if character != '~' {
                    decoded.push(character);
                    continue;
                }
                match characters.next() {
                    Some('0') => decoded.push('~'),
                    Some('1') => decoded.push('/'),
                    Some(other) => anyhow::bail!("invalid `~{other}` escape"),
                    None => anyhow::bail!("trailing `~` escape"),
                }
            }
            Ok(decoded)
        })
        .collect()
}

fn is_prefix(left: &[String], right: &[String]) -> bool {
    left.len() < right.len() && right.starts_with(left)
}

fn validate_replacement_references(
    service_name: &str,
    name: &str,
    service: &ServiceConfig,
    config: &GeneratedFileConfig,
) -> Result<()> {
    let pattern = Regex::new(SERVICE_REFERENCE_PATTERN)?;
    for replacement in config.replace.values() {
        visit_strings(replacement, &mut |value| {
            for captures in pattern.captures_iter(value) {
                let body = captures
                    .get(1)
                    .context("generated replacement reference is missing its body")?
                    .as_str();
                let reference = resolve_owned_service_reference(body, service_name)?;
                let referenced_service = reference.service_name.as_str();
                let field = reference.field.as_str();
                anyhow::ensure!(
                    referenced_service == service_name,
                    "service `{service_name}` generated file `{name}` references service `{referenced_service}`; generated files may use only their owning service"
                );
                if field == "port" {
                    anyhow::ensure!(
                        ReadinessRequirement::service_requires_port(service),
                        "service `{service_name}` generated file `{name}` references its primary port, but this worker has no configured or probe-assigned primary port"
                    );
                    continue;
                }
                let listener = ListenerName::from_port_field(field).with_context(|| {
                    format!(
                        "service `{service_name}` generated file `{name}` references unsupported field `{field}`"
                    )
                })?;
                anyhow::ensure!(
                    service
                        .listeners()
                        .iter()
                        .any(|configured| configured == listener),
                    "service `{service_name}` generated file `{name}` references unknown listener `{listener}`"
                );
            }
            Ok(())
        })?;
    }
    Ok(())
}

fn visit_strings<F>(value: &Value, visitor: &mut F) -> Result<()>
where
    F: FnMut(&str) -> Result<()>,
{
    match value {
        Value::String(value) => visitor(value),
        Value::Array(values) => {
            for value in values {
                visit_strings(value, visitor)?;
            }
            Ok(())
        }
        Value::Object(values) => {
            for value in values.values() {
                visit_strings(value, visitor)?;
            }
            Ok(())
        }
        Value::Null | Value::Bool(_) | Value::Number(_) => Ok(()),
    }
}
