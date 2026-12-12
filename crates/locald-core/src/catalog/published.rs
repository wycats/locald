use std::collections::{BTreeMap, BTreeSet};
use std::fmt;

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use crate::ServiceName;
use crate::agent::AgentConversationKey;
use crate::domain::{DomainClaim, DomainIndex, DomainName, DomainPattern};
use crate::identity::ProjectInstanceId;
use crate::service::ServiceKey;

use super::{CatalogError, ProjectCatalog};

/// A validated, absolute HTTPS semantic origin without path, query, or fragment.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, JsonSchema)]
#[serde(transparent)]
pub struct SemanticOrigin(String);

impl SemanticOrigin {
    /// Parse one canonical absolute HTTPS origin.
    ///
    /// # Errors
    ///
    /// Returns [`CatalogError::Invariant`] when `value` is not the canonical
    /// serialized origin accepted by the durable catalog.
    pub fn parse(value: &str) -> Result<Self, CatalogError> {
        let (domain, port) = parse_semantic_origin(value).map_err(CatalogError::Invariant)?;
        Ok(Self::https(&domain, port))
    }

    /// Construct the exact public HTTPS origin for one owned domain.
    #[must_use]
    pub fn https(domain: &DomainName, advertised_https_port: u16) -> Self {
        if advertised_https_port == 443 {
            Self(format!("https://{domain}"))
        } else {
            Self(format!("https://{domain}:{advertised_https_port}"))
        }
    }

    /// Return the canonical serialized origin.
    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }

    /// Return the exact hostname authorized by this origin.
    pub fn domain(&self) -> Result<DomainName, CatalogError> {
        self.parts().map(|(domain, _)| domain).map_err(|reason| {
            CatalogError::Invariant(format!("invalid durable semantic origin: {reason}"))
        })
    }

    /// Return the advertised HTTPS port, including the implicit standard port.
    pub fn port(&self) -> Result<u16, CatalogError> {
        self.parts().map(|(_, port)| port).map_err(|reason| {
            CatalogError::Invariant(format!("invalid durable semantic origin: {reason}"))
        })
    }

    fn parts(&self) -> Result<(DomainName, u16), String> {
        parse_semantic_origin(&self.0)
    }
}

impl fmt::Display for SemanticOrigin {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.0.fmt(formatter)
    }
}

impl<'de> Deserialize<'de> for SemanticOrigin {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        let value = String::deserialize(deserializer)?;
        parse_semantic_origin(&value).map_err(serde::de::Error::custom)?;
        Ok(Self(value))
    }
}

/// The normalized HTTP health policy persisted for a published service.
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct PublishedHttpHealthPolicy {
    pub path: String,
    pub interval_secs: u64,
    pub timeout_secs: u64,
}

impl PublishedHttpHealthPolicy {
    /// Construct and validate one normalized HTTP health policy.
    pub fn new(
        path: impl Into<String>,
        interval_secs: u64,
        timeout_secs: u64,
    ) -> Result<Self, CatalogError> {
        let policy = Self {
            path: path.into(),
            interval_secs,
            timeout_secs,
        };
        policy.validate()?;
        Ok(policy)
    }

    pub(super) fn validate(&self) -> Result<(), CatalogError> {
        crate::config::validate_published_http_health_policy(
            &self.path,
            self.interval_secs,
            self.timeout_secs,
        )
        .map_err(CatalogError::Invariant)
    }
}

/// One complete durable declaration admitted from `locald.toml`.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct PublishedServiceDeclaration {
    pub project_instance_id: ProjectInstanceId,
    pub service_name: ServiceName,
    pub configuration_revision: u64,
    pub origin: SemanticOrigin,
    pub domain_claims: BTreeSet<DomainPattern>,
    pub health_policy: PublishedHttpHealthPolicy,
}

/// A declaration candidate before the catalog assigns its admitted revision.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PublishedServiceAdmission {
    pub service_name: ServiceName,
    pub origin: SemanticOrigin,
    pub domain_claims: BTreeSet<DomainPattern>,
    pub health_policy: PublishedHttpHealthPolicy,
}

impl ProjectCatalog {
    pub const fn domain_index(&self) -> &DomainIndex {
        &self.domain_index
    }

    /// Return the last admitted configuration revision for one instance.
    #[must_use]
    pub fn configuration_revision(&self, instance_id: ProjectInstanceId) -> Option<u64> {
        self.instances
            .get(&instance_id)
            .map(|record| record.configuration_revision)
    }

    /// Compute the next checked configuration revision without mutating state.
    pub fn next_configuration_revision(
        &self,
        instance_id: ProjectInstanceId,
    ) -> Result<u64, CatalogError> {
        let current = self.instances.get(&instance_id).ok_or_else(|| {
            CatalogError::Invariant(format!(
                "configuration revision references missing project instance {instance_id}"
            ))
        })?;
        current
            .configuration_revision
            .checked_add(1)
            .ok_or_else(|| {
                CatalogError::Invariant(format!(
                    "project instance {instance_id} exhausted its configuration revisions"
                ))
            })
    }

    /// Return one durable published-service declaration.
    #[must_use]
    pub fn published_declaration(
        &self,
        instance_id: ProjectInstanceId,
        service_name: &str,
    ) -> Option<&PublishedServiceDeclaration> {
        self.published_services
            .get(&instance_id)
            .and_then(|services| {
                services.iter().find_map(|(name, declaration)| {
                    (name.as_str() == service_name).then_some(declaration)
                })
            })
    }

    /// Resolve one durable declaration by the normal instance-scoped service key.
    #[must_use]
    pub fn published_declaration_by_key(
        &self,
        key: &ServiceKey,
    ) -> Option<&PublishedServiceDeclaration> {
        self.published_services
            .get(&key.instance())
            .and_then(|services| services.get(key.name()))
    }

    /// Return every durable declaration for one project instance.
    #[must_use]
    pub fn published_declarations_for_instance(
        &self,
        instance_id: ProjectInstanceId,
    ) -> Option<&BTreeMap<ServiceName, PublishedServiceDeclaration>> {
        self.published_services.get(&instance_id)
    }

    /// Iterate every durable declaration grouped by its exact project instance.
    pub fn published_declarations(
        &self,
    ) -> impl Iterator<
        Item = (
            ProjectInstanceId,
            &BTreeMap<ServiceName, PublishedServiceDeclaration>,
        ),
    > {
        self.published_services
            .iter()
            .map(|(instance_id, declarations)| (*instance_id, declarations))
    }

    /// Iterate retired declaration revision high-water marks.
    pub fn retired_configuration_revisions(
        &self,
    ) -> impl Iterator<Item = (ProjectInstanceId, u64)> + '_ {
        self.retired_configuration_revisions
            .iter()
            .map(|(instance_id, revision)| (*instance_id, *revision))
    }

    /// Admit one complete project configuration generation atomically.
    ///
    /// Domain ownership and published declarations are one projection of the
    /// same `locald.toml`. Advancing them together prevents an origin change,
    /// managed/published type change, or remove/re-add transition from ever
    /// exposing a mixed declaration authority. The revision advances even when
    /// `published` is empty so a later publisher cannot survive an ABA change.
    pub fn replace_configuration_projection(
        &mut self,
        instance_id: ProjectInstanceId,
        claims: impl IntoIterator<Item = DomainClaim>,
        published: impl IntoIterator<Item = PublishedServiceAdmission>,
    ) -> Result<u64, CatalogError> {
        let revision = self.next_configuration_revision(instance_id)?;
        let candidate =
            self.configuration_projection_candidate(instance_id, revision, claims, published)?;
        *self = candidate;
        Ok(revision)
    }

    /// Determine whether an already-admitted configuration projection exactly
    /// matches the supplied domains and published declarations without
    /// advancing its generation.
    pub fn configuration_projection_matches(
        &self,
        instance_id: ProjectInstanceId,
        claims: impl IntoIterator<Item = DomainClaim>,
        published: impl IntoIterator<Item = PublishedServiceAdmission>,
    ) -> Result<bool, CatalogError> {
        let revision = self.configuration_revision(instance_id).ok_or_else(|| {
            CatalogError::Invariant(format!(
                "configuration projection references missing project instance {instance_id}"
            ))
        })?;
        Ok(
            self.configuration_projection_candidate(instance_id, revision, claims, published)?
                == *self,
        )
    }

    fn configuration_projection_candidate(
        &self,
        instance_id: ProjectInstanceId,
        revision: u64,
        claims: impl IntoIterator<Item = DomainClaim>,
        published: impl IntoIterator<Item = PublishedServiceAdmission>,
    ) -> Result<Self, CatalogError> {
        let replacement_domain_index = self.domain_index.replacing_instance(instance_id, claims)?;
        let domains = replacement_domain_index.domains_for_instance(instance_id);

        let mut replacement_declarations = BTreeMap::new();
        for admission in published {
            let declaration = PublishedServiceDeclaration {
                project_instance_id: instance_id,
                service_name: admission.service_name.clone(),
                configuration_revision: revision,
                origin: admission.origin,
                domain_claims: admission.domain_claims,
                health_policy: admission.health_policy,
            };
            if replacement_declarations
                .insert(admission.service_name.clone(), declaration)
                .is_some()
            {
                return Err(CatalogError::Invariant(format!(
                    "configuration declares published service `{}` more than once for instance {instance_id}",
                    admission.service_name
                )));
            }
        }

        let mut candidate = self.clone();
        let record = candidate.instances.get_mut(&instance_id).ok_or_else(|| {
            CatalogError::Invariant(format!(
                "configuration projection references missing project instance {instance_id}"
            ))
        })?;
        record.configuration_revision = revision;
        record.domain_claims = domains;
        candidate.domain_index = replacement_domain_index;
        if replacement_declarations.is_empty() {
            candidate.published_services.remove(&instance_id);
        } else {
            candidate
                .published_services
                .insert(instance_id, replacement_declarations);
        }
        candidate.validate()?;
        Ok(candidate)
    }

    /// Fail closed when durable sandbox origins do not match the listener this
    /// daemon currently advertises. A subsequent explicit configuration
    /// admission may intentionally publish a new origin generation.
    pub fn validate_published_origins_for_https_port(
        &self,
        advertised_https_port: u16,
    ) -> Result<(), CatalogError> {
        for declarations in self.published_services.values() {
            for declaration in declarations.values() {
                if declaration.origin.port()? != advertised_https_port {
                    return Err(CatalogError::Invariant(format!(
                        "published service `{}` in instance {} was admitted for {}, but this daemon advertises HTTPS port {advertised_https_port}; explicitly re-admit the project configuration before using this sandbox data directory",
                        declaration.service_name,
                        declaration.project_instance_id,
                        declaration.origin
                    )));
                }
            }
        }
        Ok(())
    }

    /// Return the durable project-instance binding for one opaque conversation.
    #[must_use]
    pub fn agent_binding(&self, conversation: &AgentConversationKey) -> Option<ProjectInstanceId> {
        self.agent_bindings.get(conversation).copied()
    }

    /// Bind one opaque conversation to its first resolved project instance.
    ///
    /// Repeating the same binding is idempotent. A different target fails
    /// closed so mutable workspace labels cannot silently retarget a chat.
    pub fn bind_agent_conversation(
        &mut self,
        conversation: AgentConversationKey,
        instance_id: ProjectInstanceId,
    ) -> Result<bool, CatalogError> {
        conversation.validate().map_err(|error| {
            CatalogError::Invariant(format!("invalid agent conversation key: {error}"))
        })?;
        if !self.instances.contains_key(&instance_id) {
            return Err(CatalogError::Invariant(
                "agent conversation binding references a missing project instance".to_owned(),
            ));
        }
        match self.agent_bindings.get(&conversation) {
            Some(bound) if *bound == instance_id => Ok(false),
            Some(_) => Err(CatalogError::AgentBindingConflict),
            None => {
                self.agent_bindings.insert(conversation, instance_id);
                self.validate()?;
                Ok(true)
            }
        }
    }

    /// Replace one instance's complete domain claim set in memory.
    ///
    /// Callers commit the resulting catalog candidate through [`Self::commit_candidate`]
    /// so identity reconciliation and domain ownership publish together.
    pub fn replace_domain_claims(
        &mut self,
        instance_id: ProjectInstanceId,
        claims: impl IntoIterator<Item = DomainClaim>,
    ) -> Result<(), CatalogError> {
        if !self.instances.contains_key(&instance_id) {
            return Err(CatalogError::Invariant(format!(
                "domain claims reference missing project instance {instance_id}"
            )));
        }
        let replacement = self.domain_index.replacing_instance(instance_id, claims)?;
        let domains = replacement.domains_for_instance(instance_id);
        let mut candidate = self.clone();
        let record = candidate.instances.get_mut(&instance_id).ok_or_else(|| {
            CatalogError::Invariant(format!(
                "domain claims reference missing project instance {instance_id}"
            ))
        })?;
        record.domain_claims = domains;
        candidate.domain_index = replacement;
        candidate.validate()?;
        *self = candidate;
        Ok(())
    }
}

fn parse_semantic_origin(value: &str) -> Result<(DomainName, u16), String> {
    let authority = value
        .strip_prefix("https://")
        .ok_or_else(|| "semantic origin must use the `https` scheme".to_owned())?;
    if authority.is_empty() || authority.contains(['/', '?', '#', '@', '\\', '\r', '\n']) {
        return Err(
            "semantic origin must contain only an HTTPS hostname and optional decimal port"
                .to_owned(),
        );
    }
    let (host, port) = authority.rsplit_once(':').map_or_else(
        || Ok::<_, String>((authority, 443_u16)),
        |(host, port)| {
            if host.is_empty() || port.is_empty() || !port.bytes().all(|byte| byte.is_ascii_digit())
            {
                return Err("semantic origin has an invalid authority".to_owned());
            }
            let port = port
                .parse::<u16>()
                .map_err(|_| "semantic origin port is outside 1..=65535".to_owned())?;
            if port == 0 {
                return Err("semantic origin port must be nonzero".to_owned());
            }
            Ok((host, port))
        },
    )?;
    let domain = host
        .parse::<DomainName>()
        .map_err(|error| format!("semantic origin has an invalid hostname: {error}"))?;
    let canonical = SemanticOrigin::https(&domain, port);
    if canonical.as_str() != value {
        return Err(format!(
            "semantic origin `{value}` is not canonical; expected `{canonical}`"
        ));
    }
    Ok((domain, port))
}
