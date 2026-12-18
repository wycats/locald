#![allow(clippy::redundant_pub_crate)] // Re-exported at `pub(crate)` through `config_loader`.

use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::LazyLock;

use anyhow::{Context, Result};
use locald_core::ListenerName;
use locald_core::config::{LocaldConfig, ServiceConfig, TypedServiceConfig};
use regex::Regex;

use crate::health::ReadinessRequirement;

use super::ConfigLoader;

pub(crate) const SERVICE_REFERENCE_PATTERN: &str = r"\$\{services\.([^}]+)\}";

static SERVICE_REFERENCE_REGEX: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(SERVICE_REFERENCE_PATTERN).expect("SERVICE_REFERENCE_PATTERN is a valid regex")
});

static LISTENER_NAME_REGEX: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"^[A-Za-z][A-Za-z0-9_-]{0,62}$").expect("listener name pattern is a valid regex")
});

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct ServiceReference {
    pub(crate) service_name: String,
    pub(crate) field: String,
}

fn service_exposes_origin(service: &ServiceConfig) -> bool {
    !matches!(
        service,
        ServiceConfig::Typed(TypedServiceConfig::Worker(_) | TypedServiceConfig::Postgres(_))
    ) && service.domains().is_none_or(|domains| {
        domains
            .iter()
            .any(|domain| domain != "*" && !domain.starts_with("*."))
    })
}

fn service_reference_field_exists(service: &ServiceConfig, field: &str) -> bool {
    if service.is_published() {
        return field == "origin";
    }
    match field {
        "host" => return true,
        "port" => return ReadinessRequirement::service_requires_port(service),
        "url" => {
            return !matches!(service, ServiceConfig::Typed(TypedServiceConfig::Worker(_)));
        }
        "origin" => return service_exposes_origin(service),
        _ => {}
    }
    if let Some(listener) = ListenerName::from_port_field(field) {
        return service
            .listeners()
            .iter()
            .any(|configured| configured == listener);
    }
    crate::generated_files::generated_name_from_path_field(field)
        .is_some_and(|name| service.generated().contains_key(name))
}

pub(super) fn resolve_service_reference<'a>(
    body: &str,
    services: impl IntoIterator<Item = (&'a str, &'a ServiceConfig)>,
) -> Result<ServiceReference> {
    let mut services = services.into_iter().collect::<Vec<_>>();
    services.sort_by_key(|(service_name, _)| *service_name);
    services.dedup_by_key(|(service_name, _)| *service_name);

    let (first_service, first_field) = body.split_once('.').with_context(|| {
        format!("service reference `${{services.{body}}}` is missing its field")
    })?;
    if services.iter().any(|(service_name, service)| {
        *service_name == first_service && service_reference_field_exists(service, first_field)
    }) {
        return Ok(ServiceReference {
            service_name: first_service.to_owned(),
            field: first_field.to_owned(),
        });
    }
    let mut shaped_candidates = services
        .iter()
        .filter_map(|(service_name, service)| {
            body.strip_prefix(*service_name)
                .and_then(|field| field.strip_prefix('.'))
                .filter(|field| service_reference_field_exists(service, field))
                .map(|field| ServiceReference {
                    service_name: (*service_name).to_owned(),
                    field: field.to_owned(),
                })
        })
        .collect::<Vec<_>>();
    shaped_candidates.sort_by(|left, right| left.service_name.cmp(&right.service_name));

    match shaped_candidates.as_slice() {
        [reference] => return Ok(reference.clone()),
        [_, _, ..] => {
            let candidates = shaped_candidates
                .iter()
                .map(|reference| format!("`{}`", reference.service_name))
                .collect::<Vec<_>>()
                .join(", ");
            anyhow::bail!(
                "service reference `${{services.{body}}}` is ambiguous between configured services {candidates}"
            );
        }
        [] => {}
    }

    if services
        .iter()
        .any(|(service_name, _)| *service_name == body)
    {
        anyhow::bail!("service reference `${{services.{body}}}` is missing its field");
    }

    if services
        .iter()
        .any(|(service_name, _)| *service_name == first_service)
    {
        return Ok(ServiceReference {
            service_name: first_service.to_owned(),
            field: first_field.to_owned(),
        });
    }

    let mut prefix_candidates = services
        .iter()
        .filter_map(|(service_name, _)| {
            body.strip_prefix(*service_name)
                .and_then(|field| field.strip_prefix('.'))
                .filter(|field| !field.is_empty())
                .map(|field| ServiceReference {
                    service_name: (*service_name).to_owned(),
                    field: field.to_owned(),
                })
        })
        .collect::<Vec<_>>();
    prefix_candidates.sort_by(|left, right| left.service_name.cmp(&right.service_name));
    match prefix_candidates.as_slice() {
        [reference] => return Ok(reference.clone()),
        [_, _, ..] => {
            let candidates = prefix_candidates
                .iter()
                .map(|reference| format!("`{}`", reference.service_name))
                .collect::<Vec<_>>()
                .join(", ");
            anyhow::bail!(
                "service reference `${{services.{body}}}` is ambiguous between configured services {candidates}"
            );
        }
        [] => {}
    }

    Ok(ServiceReference {
        service_name: first_service.to_owned(),
        field: first_field.to_owned(),
    })
}

pub(crate) fn resolve_owned_service_reference(
    body: &str,
    service_name: &str,
) -> Result<ServiceReference> {
    anyhow::ensure!(
        body != service_name,
        "service reference `${{services.{body}}}` is missing its field"
    );
    if let Some(field) = body
        .strip_prefix(service_name)
        .and_then(|field| field.strip_prefix('.'))
    {
        return Ok(ServiceReference {
            service_name: service_name.to_owned(),
            field: field.to_owned(),
        });
    }
    let (referenced_service, field) = body.split_once('.').with_context(|| {
        format!("service reference `${{services.{body}}}` is missing its field")
    })?;
    Ok(ServiceReference {
        service_name: referenced_service.to_owned(),
        field: field.to_owned(),
    })
}

impl ConfigLoader {
    /// Resolves environment variables with variable substitution.
    ///
    /// Supports `${services.service_name.field}` syntax to inject values
    /// from other services (e.g., ports, URLs).
    ///
    /// # Errors
    ///
    /// Returns an error if a referenced service or field cannot be resolved by `lookup_fn`.
    pub async fn resolve_env<F, Fut>(
        env: &HashMap<String, String>,
        config: &LocaldConfig,
        lookup_fn: F,
    ) -> Result<HashMap<String, String>>
    where
        F: Fn(String, String) -> Fut,
        Fut: std::future::Future<Output = Result<String>>,
    {
        let mut resolved = HashMap::new();

        for (k, v) in env {
            let mut new_val = v.clone();
            let mut replacements = Vec::new();
            // Collect captures before awaiting `lookup_fn`.
            let mut captures = Vec::new();
            for cap in SERVICE_REFERENCE_REGEX.captures_iter(v) {
                let body = cap
                    .get(1)
                    .context("service reference is missing its body")?
                    .as_str();
                let reference = resolve_service_reference(
                    body,
                    config
                        .services
                        .iter()
                        .map(|(name, service)| (name.as_str(), service)),
                )?;
                let range = cap
                    .get(0)
                    .context("service reference has no complete match")?
                    .range();
                captures.push((range, reference.service_name, reference.field));
            }

            for (range, service_name, field) in captures {
                let full_service_name = format!("{}:{}", config.project.name, service_name);
                let val = lookup_fn(full_service_name, field).await?;
                replacements.push((range, val));
            }

            replacements.sort_by_key(|(r, _)| std::cmp::Reverse(r.start));
            for (range, val) in replacements {
                new_val.replace_range(range, &val);
            }

            resolved.insert(k.clone(), new_val);
        }

        Ok(resolved)
    }

    /// Validate service references without consulting mutable runtime state.
    ///
    /// This is the declarative validation phase for `${services.name.field}`
    /// interpolation. Runtime host/port/URL values require a dependency and
    /// are resolved after that dependency becomes ready. Semantic `origin`
    /// values come from declarative domain ownership, so they may reference
    /// the current service or another service without creating a dependency.
    pub(crate) fn validate_env_references(
        env: &HashMap<String, String>,
        config: &LocaldConfig,
        consumer_name: &str,
    ) -> Result<()> {
        let consumer = config.services.get(consumer_name).ok_or_else(|| {
            anyhow::anyhow!("cannot validate environment for unknown service `{consumer_name}`")
        })?;
        let mut dependencies = HashSet::new();
        let mut pending = consumer.depends_on().clone();
        while let Some(dependency) = pending.pop() {
            if dependencies.insert(dependency.clone()) {
                let dependency_config = config.services.get(&dependency).ok_or_else(|| {
                    anyhow::anyhow!(
                        "service `{consumer_name}` depends on unknown service `{dependency}`"
                    )
                })?;
                pending.extend(dependency_config.depends_on().iter().cloned());
            }
        }

        for (env_name, value) in env {
            for captures in SERVICE_REFERENCE_REGEX.captures_iter(value) {
                let body = captures
                    .get(1)
                    .ok_or_else(|| anyhow::anyhow!("service reference is missing its body"))?
                    .as_str();
                let reference = resolve_service_reference(
                    body,
                    config
                        .services
                        .iter()
                        .map(|(name, service)| (name.as_str(), service)),
                )?;
                let service_name = reference.service_name.as_str();
                let field = reference.field.as_str();
                let service = config.services.get(service_name).ok_or_else(|| {
                    anyhow::anyhow!(
                        "environment variable `{env_name}` references unknown service `{service_name}`"
                    )
                })?;

                if service.is_published() {
                    anyhow::ensure!(
                        field == "origin",
                        "environment variable `{env_name}` references `{service_name}.{field}`, but published services expose only their stable semantic `origin`"
                    );
                    continue;
                }

                let self_reference = service_name == consumer_name;
                let listener_reference = ListenerName::from_port_field(field);
                if let Some(generated_name) =
                    crate::generated_files::generated_name_from_path_field(field)
                {
                    anyhow::ensure!(
                        self_reference,
                        "environment variable `{env_name}` references private generated file `{service_name}.{field}`; generated paths are visible only to their owning service"
                    );
                    anyhow::ensure!(
                        service.supports_generated_files(),
                        "environment variable `{env_name}` references generated file `{generated_name}` on unsupported service `{service_name}`"
                    );
                    anyhow::ensure!(
                        service.generated().contains_key(generated_name),
                        "environment variable `{env_name}` references unknown generated file `{generated_name}` on service `{service_name}`"
                    );
                    continue;
                }

                match (field, listener_reference) {
                    ("host", None) => {
                        anyhow::ensure!(
                            !self_reference,
                            "environment variable `{env_name}` references `{service_name}.host`; self-service interpolation supports `port`, `origin`, and declared named listener ports"
                        );
                    }
                    ("port" | "url", None) => {
                        anyhow::ensure!(
                            !matches!(service, ServiceConfig::Typed(TypedServiceConfig::Worker(_))),
                            "environment variable `{env_name}` references `{service_name}.{field}`, but worker services have no {field}"
                        );
                        anyhow::ensure!(
                            !self_reference || field == "port",
                            "environment variable `{env_name}` references `{service_name}.{field}`; self-service interpolation supports `port`, `origin`, and declared named listener ports"
                        );
                    }
                    ("origin", None) => {
                        anyhow::ensure!(
                            !matches!(
                                service,
                                ServiceConfig::Typed(
                                    TypedServiceConfig::Worker(_) | TypedServiceConfig::Postgres(_)
                                )
                            ),
                            "environment variable `{env_name}` references `{service_name}.origin`, but that service type has no routable HTTP origin"
                        );
                        anyhow::ensure!(
                            service_exposes_origin(service),
                            "environment variable `{env_name}` references `{service_name}.origin`, but that service declares no exact domain"
                        );
                    }
                    (_, Some(listener_name)) => {
                        anyhow::ensure!(
                            self_reference,
                            "environment variable `{env_name}` references private listener `{service_name}.{field}`; named listeners are visible only to their owning service"
                        );
                        anyhow::ensure!(
                            service
                                .listeners()
                                .iter()
                                .any(|configured| configured == listener_name),
                            "environment variable `{env_name}` references unknown listener `{listener_name}` on service `{service_name}`"
                        );
                    }
                    _ => anyhow::bail!(
                        "environment variable `{env_name}` references unknown field `{field}` on service `{service_name}`"
                    ),
                }

                if field != "origin" && !self_reference {
                    anyhow::ensure!(
                        dependencies.contains(service_name),
                        "environment variable `{env_name}` references service `{service_name}`, but service `{consumer_name}` does not depend on it; add `{service_name}` to `{consumer_name}.depends_on`"
                    );
                }
            }
        }

        Ok(())
    }

    /// Validate service names against the interpolation grammar.
    pub(crate) fn validate_service_names(config: &LocaldConfig) -> Result<()> {
        for service_name in config.services.keys() {
            anyhow::ensure!(
                !service_name.contains('}'),
                "service `{service_name}` has an invalid name: `}}` is reserved as the closing delimiter in `${{services.<service>.<field>}}` references; rename the service to omit `}}`"
            );
        }
        Ok(())
    }

    /// Validate private named-listener declarations independently of runtime
    /// allocation.
    pub(crate) fn validate_listener_declarations(config: &LocaldConfig) -> Result<()> {
        for (service_name, service) in &config.services {
            let listeners = service.listeners();
            if listeners.is_empty() {
                continue;
            }

            anyhow::ensure!(
                service.supports_named_listeners(),
                "service `{service_name}` declares named listeners, but only exec and worker services support them"
            );

            let mut seen = HashSet::new();
            for listener in listeners {
                anyhow::ensure!(
                    LISTENER_NAME_REGEX.is_match(listener),
                    "service `{service_name}` listener `{listener}` is invalid; listener names must start with a letter and contain only letters, digits, `_`, or `-` (maximum 63 characters)"
                );
                anyhow::ensure!(
                    seen.insert(listener),
                    "service `{service_name}` declares duplicate listener `{listener}`"
                );
            }
        }

        Ok(())
    }

    pub fn resolve_startup_order(config: &LocaldConfig) -> Result<Vec<String>> {
        let mut in_degree: HashMap<String, usize> = HashMap::new();
        let mut dependents: HashMap<String, Vec<String>> = HashMap::new();
        let mut queue: VecDeque<String> = VecDeque::new();

        for name in config.services.keys() {
            in_degree.insert(name.clone(), 0);
            dependents.insert(name.clone(), Vec::new());
        }

        for (name, service) in &config.services {
            for dep in service.depends_on() {
                let dependency = config.services.get(dep).ok_or_else(|| {
                    anyhow::anyhow!("Service '{name}' depends on unknown service '{dep}'")
                })?;
                anyhow::ensure!(
                    !service.is_published() && !dependency.is_published(),
                    "service dependency `{name}` -> `{dep}` is invalid because dependency edges involving published services are not supported"
                );

                dependents
                    .get_mut(dep)
                    .ok_or_else(|| anyhow::anyhow!("Service {dep} not found in dependents map"))?
                    .push(name.clone());

                *in_degree.get_mut(name).ok_or_else(|| {
                    anyhow::anyhow!("Service {name} not found in in_degree map")
                })? += 1;
            }
        }

        for (name, &degree) in &in_degree {
            if degree == 0 {
                queue.push_back(name.clone());
            }
        }

        let mut sorted = Vec::new();
        while let Some(node) = queue.pop_front() {
            sorted.push(node.clone());

            if let Some(neighbors) = dependents.get(&node) {
                for neighbor in neighbors {
                    let degree = in_degree.get_mut(neighbor).ok_or_else(|| {
                        anyhow::anyhow!("Service {neighbor} not found in in_degree map")
                    })?;
                    *degree -= 1;
                    if *degree == 0 {
                        queue.push_back(neighbor.clone());
                    }
                }
            }
        }

        if sorted.len() != config.services.len() {
            anyhow::bail!("Circular dependency detected in services");
        }

        Ok(sorted)
    }
}
