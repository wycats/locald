//! Previous-process ownership is classified before activation, but recovered
//! independently for each connected set of projects and process evidence.
//! A PID or group shared by two records is one recovery operation; uncertainty
//! blocks every affected instance and never authorizes signalling by PID alone.

use super::{DeferredGeneratedFileCleanup, ProcessManager, RuntimeRestorePlan};
use crate::lifecycle_migration::{
    availability_demand_for_attachment_source, manual_cli_session_demand,
};
use crate::lifecycle_transaction::{
    AttachmentTransactionImages, CatalogTransactionImages, LifecycleTransaction,
    LifecycleTransactionKind,
};
use anyhow::Result;
use locald_core::attachments::AttachmentSource;
use locald_core::state::{PersistedProcessIdentity, PersistedServiceState};
use locald_core::{AvailabilityBatch, ProjectInstanceId, Registry, ServiceKey};
use nix::sys::signal::Signal;
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering as AtomicOrdering};
use std::sync::{Arc, Mutex as StdMutex};
use tokio::sync::Mutex;

#[derive(Debug, Default)]
pub(super) struct PreviousRuntimeRecovery {
    initialized: bool,
    groups: Vec<Arc<RecoveryGroup>>,
    generated: HashMap<ProjectInstanceId, Arc<GeneratedRecovery>>,
}

#[derive(Debug, Default)]
struct GeneratedRecovery {
    operation: Mutex<()>,
    complete: AtomicBool,
    error: StdMutex<Option<String>>,
}

#[derive(Debug)]
struct RecoveryGroup {
    instances: BTreeSet<ProjectInstanceId>,
    paths: BTreeSet<PathBuf>,
    operation: Mutex<()>,
    state: StdMutex<RecoveryGroupState>,
}

#[derive(Debug)]
struct RecoveryGroupState {
    records: Vec<PersistedServiceState>,
    complete: bool,
    attempted: bool,
    error: Option<String>,
}

#[derive(Debug, PartialEq, Eq, Hash)]
enum EvidenceKey {
    // A group leader PID and its recorded process-group ID share this space.
    Process(u32),
    Container(String),
}

fn root(parents: &mut [usize], mut item: usize) -> usize {
    while parents[item] != item {
        parents[item] = parents[parents[item]];
        item = parents[item];
    }
    item
}

fn classified_groups(
    records: Vec<PersistedServiceState>,
    catalog: &Registry,
) -> Vec<Arc<RecoveryGroup>> {
    let mut parents = (0..records.len()).collect::<Vec<_>>();
    let mut owners = HashMap::new();
    for (index, record) in records.iter().enumerate() {
        let mut keys = Vec::new();
        if let Some(pid) = record.pid {
            keys.push(EvidenceKey::Process(pid));
            if let Some(identity) = &record.process_identity
                && let Ok(group) = u32::try_from(identity.process_group_id)
                && group > 1
            {
                keys.push(EvidenceKey::Process(group));
            }
        }
        if let Some(container) = &record.container_id {
            keys.push(EvidenceKey::Container(container.clone()));
        }
        for key in keys {
            if let Some(other) = owners.insert(key, index) {
                let left = root(&mut parents, index);
                let right = root(&mut parents, other);
                parents[left] = right;
            }
        }
    }
    let mut components = BTreeMap::<usize, Vec<PersistedServiceState>>::new();
    for (index, record) in records.into_iter().enumerate() {
        components
            .entry(root(&mut parents, index))
            .or_default()
            .push(record);
    }
    components
        .into_values()
        .map(|records| {
            let paths = records
                .iter()
                .map(|record| record.path.clone())
                .collect::<BTreeSet<_>>();
            let mut instances = records
                .iter()
                .filter_map(|record| record.service_key.as_ref().map(ServiceKey::instance))
                .collect::<BTreeSet<_>>();
            // These are stored locator comparisons, not filesystem discovery.
            // Retain all possible instances if a historical path was reused.
            for (instance, record) in &catalog.instances {
                if paths.contains(&record.last_known_path)
                    || record
                        .current_path
                        .as_ref()
                        .is_some_and(|path| paths.contains(path))
                {
                    instances.insert(*instance);
                }
            }
            for (path, instance) in &catalog.legacy_paths {
                if paths.contains(path) {
                    instances.insert(*instance);
                }
            }
            let complete = !records
                .iter()
                .any(|record| record.pid.is_some() || record.container_id.is_some());
            Arc::new(RecoveryGroup {
                instances,
                paths,
                operation: Mutex::new(()),
                state: StdMutex::new(RecoveryGroupState {
                    records,
                    complete,
                    attempted: false,
                    error: None,
                }),
            })
        })
        .collect()
}

impl ProcessManager {
    /// Renew already-owned live process demands after this project's checkout
    /// and policy have been verified, before its first availability sweep.
    /// Revalidation retains Pause and never introduces a new availability owner.
    pub(super) async fn revalidate_previous_attachment_owners(
        &self,
        instance: ProjectInstanceId,
    ) -> Result<()> {
        self.ensure_accepting_lifecycle_requests()?;
        let _attachments = self.attachment_transition_lock.lock().await;
        let _publication = self.lifecycle_publication_lock.lock().await;
        self.ensure_accepting_lifecycle_requests()?;
        self.ensure_lifecycle_publication_available()?;
        let catalog = self.registry.lock().await.clone();
        anyhow::ensure!(
            catalog.instances.contains_key(&instance),
            "project was removed during attachment revalidation"
        );
        let effective_at = self.availability_now();
        let snapshot = self.attachments.lock().await.snapshot();
        let mut live_demands = BTreeSet::new();
        for evidence in
            snapshot.owned_compatibility_evidence_at(instance, effective_at, Self::legacy_pid_alive)
        {
            for item in evidence.attachments {
                if item.alive
                    && matches!(
                        item.attachment.source,
                        AttachmentSource::CLI { .. }
                            | AttachmentSource::ManualCLI(_)
                            | AttachmentSource::Editor { pid: Some(_), .. }
                    )
                    && let Some(demand) =
                        availability_demand_for_attachment_source(&item.attachment.source)?
                {
                    live_demands.insert(demand);
                    if let AttachmentSource::ManualCLI(session) = &item.attachment.source {
                        live_demands.insert(manual_cli_session_demand(session)?);
                    }
                }
            }
        }
        if live_demands.is_empty() {
            return Ok(());
        }
        let mut batch = AvailabilityBatch::new(effective_at);
        for operation in Self::live_owner_renewal_operations(&live_demands) {
            batch.push(operation);
        }
        let mut availability = self.load_availability(instance).await?;
        let prepared = availability.prepare_batch(&batch).await?;
        let transaction = LifecycleTransaction::new(
            LifecycleTransactionKind::LifecycleMutation,
            effective_at,
            Some(CatalogTransactionImages::new(catalog.clone(), catalog)?),
            vec![prepared],
            AttachmentTransactionImages::new(snapshot.clone(), snapshot),
        )?;
        self.create_and_apply_lifecycle_transaction_locked(&transaction)
            .await
    }

    /// Decode the previous ownership ledger before admitting any replacement.
    /// No process or checkout is inspected, signalled, or awaited here.
    pub(crate) async fn prepare_previous_runtime_recovery(&self) -> Result<RuntimeRestorePlan> {
        let _persistence_guard = self.state_persistence_lock.lock().await;
        if self
            .previous_runtime
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .initialized
        {
            return Ok(RuntimeRestorePlan);
        }
        let previous = self.state_manager.load().await?;
        let catalog = self.registry.lock().await.clone();
        let generated = catalog
            .instances
            .keys()
            .copied()
            .map(|instance| (instance, Arc::new(GeneratedRecovery::default())))
            .collect();
        let groups = classified_groups(previous.services, &catalog);
        *self
            .previous_runtime
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = PreviousRuntimeRecovery {
            initialized: true,
            groups,
            generated,
        };
        Ok(RuntimeRestorePlan)
    }

    fn previous_runtime_groups(&self) -> Vec<Arc<RecoveryGroup>> {
        self.previous_runtime
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .groups
            .clone()
    }

    async fn previous_runtime_groups_for(
        &self,
        instance: ProjectInstanceId,
    ) -> Vec<Arc<RecoveryGroup>> {
        // Include newly registered instances that reuse an unresolved locator.
        // Classification never canonicalizes a potentially unavailable checkout.
        let paths = {
            let registry = self.registry.lock().await;
            let mut paths = BTreeSet::new();
            if let Some(record) = registry.instances.get(&instance) {
                paths.insert(record.last_known_path.clone());
                paths.extend(record.current_path.clone());
            }
            paths.extend(
                registry
                    .legacy_paths
                    .iter()
                    .filter_map(|(path, id)| (*id == instance).then_some(path.clone())),
            );
            paths
        };
        self.previous_runtime_groups()
            .into_iter()
            .filter(|group| group.instances.contains(&instance) || !group.paths.is_disjoint(&paths))
            .collect()
    }

    #[cfg(test)]
    pub(crate) async fn previous_runtime_pending(&self, instance: ProjectInstanceId) -> bool {
        self.previous_generated_recovery(instance)
            .is_some_and(|generated| !generated.complete.load(AtomicOrdering::Acquire))
            || self
                .previous_runtime_groups_for(instance)
                .await
                .iter()
                .any(|group| {
                    !group
                        .state
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner)
                        .complete
                })
    }

    #[cfg(test)]
    pub(crate) async fn previous_runtime_error(
        &self,
        instance: ProjectInstanceId,
    ) -> Option<String> {
        let mut errors = self
            .previous_runtime_groups_for(instance)
            .await
            .into_iter()
            .filter_map(|group| {
                group
                    .state
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .error
                    .clone()
            })
            .collect::<Vec<_>>();
        if let Some(generated) = self.previous_generated_recovery(instance) {
            errors.extend(
                generated
                    .error
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .clone(),
            );
        }
        (!errors.is_empty()).then(|| errors.join("; "))
    }

    /// Fast admission gate; recovery happens in the owning preparation task.
    pub(crate) async fn ensure_previous_runtime_recovered(
        &self,
        instance: ProjectInstanceId,
    ) -> Result<()> {
        for group in self.previous_runtime_groups_for(instance).await {
            let state = group
                .state
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            anyhow::ensure!(
                state.complete,
                "previous processes for project {instance} are not confirmed stopped: {}",
                state
                    .error
                    .as_deref()
                    .unwrap_or("checking previous process ownership")
            );
        }
        if let Some(generated) = self.previous_generated_recovery(instance) {
            anyhow::ensure!(
                generated.complete.load(AtomicOrdering::Acquire),
                "previous generated files for project {instance} have not finished recovery"
            );
        }
        Ok(())
    }

    /// One automatic attempt per ownership component. Shared callers observe
    /// its retained result instead of retrying the same uncertain cleanup.
    pub(crate) async fn recover_previous_runtime_for_instance(
        &self,
        instance: ProjectInstanceId,
    ) -> Result<()> {
        self.recover_previous_processes_for_instance(instance, false)
            .await?;
        self.recover_previous_generated_files(instance).await
    }

    /// Stop only recorded processes. Pause can use birth/group authority while
    /// checkout inspection is held, without entering generated-file cleanup.
    pub(super) async fn recover_previous_processes_for_instance(
        &self,
        instance: ProjectInstanceId,
        explicit_retry: bool,
    ) -> Result<()> {
        let mut failures = Vec::new();
        for group in self.previous_runtime_groups_for(instance).await {
            if let Err(error) = self
                .recover_previous_runtime_group(&group, explicit_retry)
                .await
            {
                failures.push(format!("{error:#}"));
            }
        }
        anyhow::ensure!(failures.is_empty(), "{}", failures.join("; "));
        Ok(())
    }

    /// An explicit user retry can recheck retained evidence after its repair.
    pub(crate) async fn retry_previous_runtime_for_instance(
        &self,
        instance: ProjectInstanceId,
    ) -> Result<()> {
        self.recover_previous_processes_for_instance(instance, true)
            .await?;
        self.recover_previous_generated_files(instance).await
    }

    fn previous_generated_recovery(
        &self,
        instance: ProjectInstanceId,
    ) -> Option<Arc<GeneratedRecovery>> {
        self.previous_runtime
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .generated
            .get(&instance)
            .cloned()
    }

    async fn recover_previous_generated_files(&self, instance: ProjectInstanceId) -> Result<()> {
        let Some(recovery) = self.previous_generated_recovery(instance) else {
            return Ok(());
        };
        let _operation = recovery.operation.lock().await;
        if recovery.complete.load(AtomicOrdering::Acquire) {
            return Ok(());
        }
        let retained = match crate::generated_files::cleanup_previous_instance(
            &self.availability_data_dir,
            instance,
        )
        .await
        {
            Ok(retained) => retained,
            Err(error) => {
                *recovery
                    .error
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner) =
                    Some(format!("{error:#}"));
                return Err(error);
            }
        };
        self.retain_generated_recovery(retained).await;
        *recovery
            .error
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = None;
        recovery.complete.store(true, AtomicOrdering::Release);
        Ok(())
    }

    async fn retain_generated_recovery(
        &self,
        retained: Vec<crate::generated_files::StartupGeneratedFileCleanup>,
    ) {
        let records = self
            .previous_runtime_groups()
            .into_iter()
            .flat_map(|group| {
                group
                    .state
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .records
                    .clone()
            })
            .collect::<Vec<_>>();
        let mut deferred = self.deferred_generated_file_cleanups.lock().await;
        for retained in retained {
            let keys = records
                .iter()
                .filter_map(|service| service.service_key.clone())
                .filter(|key| {
                    retained
                        .service_resource_ids
                        .contains(std::ffi::OsStr::new(&key.resource_id()))
                })
                .collect();
            if !deferred
                .iter()
                .any(|pending| pending.generated_files == retained.generated_files)
            {
                deferred.push(DeferredGeneratedFileCleanup {
                    instance_id: retained.instance_id,
                    keys,
                    generated_files: retained.generated_files,
                });
            }
        }
    }

    pub(super) fn retained_previous_runtime_records(&self) -> Vec<PersistedServiceState> {
        self.previous_runtime_groups()
            .into_iter()
            .flat_map(|group| {
                let state = group
                    .state
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                if state.complete {
                    Vec::new()
                } else {
                    state.records.clone()
                }
            })
            .collect()
    }

    async fn recover_previous_runtime_group(
        &self,
        group: &RecoveryGroup,
        explicit_retry: bool,
    ) -> Result<()> {
        let _operation = group.operation.lock().await;
        let mut records = {
            let mut state = group
                .state
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if state.complete {
                return Ok(());
            }
            if state.attempted && !explicit_retry {
                anyhow::bail!(
                    "{}",
                    state.error.as_deref().unwrap_or(
                        "previous process cleanup did not finish; explicit retry required"
                    )
                );
            }
            state.attempted = true;
            state.records.clone()
        };
        let result = self.cleanup_previous_runtime_records(&mut records).await;
        {
            let mut state = group
                .state
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            state.records = records;
            state.error = result.as_ref().err().map(|error| format!("{error:#}"));
        }
        // Complete only after the cleared ownership ledger is durable. Other
        // projects may persist concurrently; every write merges pending groups.
        if let Err(error) = self.persist_state_checked().await {
            let diagnostic = format!("previous process cleanup could not be persisted: {error:#}");
            group
                .state
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .error = Some(diagnostic.clone());
            return Err(anyhow::anyhow!(diagnostic));
        }
        if result.is_ok() {
            group
                .state
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .complete = true;
        }
        result
    }
}

impl ProcessManager {
    async fn cleanup_previous_runtime_records(
        &self,
        records: &mut [PersistedServiceState],
    ) -> Result<()> {
        let mut recorded_processes = HashMap::<u32, Vec<Option<PersistedProcessIdentity>>>::new();
        for service in records.iter() {
            let Some(pid) = service.pid else {
                continue;
            };
            let identities = recorded_processes.entry(pid).or_default();
            if !identities.contains(&service.process_identity) {
                identities.push(service.process_identity.clone());
            }
        }
        let mut pending = HashMap::new();
        let mut verified = Vec::new();
        let mut confirmed_gone = HashSet::new();
        let mut failures = HashMap::<u32, String>::new();

        for (pid, identities) in recorded_processes {
            let [Some(identity)] = identities.as_slice() else {
                match self.runtime.process.unverified_stale_process_exists(pid) {
                    Ok(false) => {
                        // Conflicting records cannot grant signal authority,
                        // but their group claims still constrain cleanup. An
                        // absent leader does not prove its children are gone.
                        let mut unresolved = Vec::new();
                        for identity in identities.iter().flatten() {
                            match self.runtime.process.verify_stale_process(pid, identity) {
                                Ok(None) => {}
                                Ok(Some(_)) => unresolved.push(
                                    "PID became live while checking conflicting ownership records"
                                        .to_owned(),
                                ),
                                Err(error) => unresolved.push(format!("{error:#}")),
                            }
                        }
                        if unresolved.is_empty() {
                            confirmed_gone.insert(pid);
                        } else {
                            failures.insert(pid, unresolved.join("; "));
                        }
                    }
                    Ok(true) => {
                        failures.insert(
                            pid,
                            "live process or process group has no verified ownership identity; stop it manually"
                                .to_owned(),
                        );
                    }
                    Err(error) => {
                        failures
                            .insert(pid, format!("unverified liveness check failed: {error:#}"));
                    }
                }
                continue;
            };

            match self.runtime.process.verify_stale_process(pid, identity) {
                Ok(None) => {
                    confirmed_gone.insert(pid);
                }
                Ok(Some(process)) => verified.push((pid, process)),
                Err(error) => {
                    failures.insert(pid, format!("ownership verification failed: {error:#}"));
                }
            }
        }

        // Do not signal a group while another recorded member has unresolved
        // ownership. The same component can affect more than one project.
        let unconfirmed_container = records
            .iter()
            .any(|record| record.pid.is_none() && record.container_id.is_some());
        if failures.is_empty() && !unconfirmed_container {
            for (pid, process) in verified {
                match self
                    .runtime
                    .process
                    .signal_verified_stale_process(&process, Signal::SIGTERM)
                {
                    Ok(()) => {
                        pending.insert(pid, process);
                    }
                    Err(error) => {
                        failures.insert(pid, format!("verified SIGTERM failed: {error:#}"));
                    }
                }
            }
        }

        let term_deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(5);
        while !pending.is_empty() && tokio::time::Instant::now() < term_deadline {
            let candidates = pending
                .iter()
                .map(|(pid, process)| (*pid, process.clone()))
                .collect::<Vec<_>>();
            for (pid, process) in candidates {
                match self.runtime.process.verified_stale_process_exists(&process) {
                    Ok(false) => {
                        pending.remove(&pid);
                        confirmed_gone.insert(pid);
                    }
                    Ok(true) => {}
                    Err(error) => {
                        pending.remove(&pid);
                        failures.insert(pid, format!("liveness check failed: {error:#}"));
                    }
                }
            }
            if !pending.is_empty() {
                tokio::time::sleep(std::time::Duration::from_millis(50)).await;
            }
        }

        let mut kill_failures = Vec::new();
        for (pid, process) in &pending {
            if let Err(error) = self
                .runtime
                .process
                .signal_verified_stale_process(process, Signal::SIGKILL)
            {
                kill_failures.push((*pid, error));
            }
        }
        for (pid, error) in kill_failures {
            pending.remove(&pid);
            failures.insert(pid, format!("SIGKILL failed: {error:#}"));
        }

        let kill_deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(1);
        while !pending.is_empty() && tokio::time::Instant::now() < kill_deadline {
            let candidates = pending
                .iter()
                .map(|(pid, process)| (*pid, process.clone()))
                .collect::<Vec<_>>();
            for (pid, process) in candidates {
                match self.runtime.process.verified_stale_process_exists(&process) {
                    Ok(false) => {
                        pending.remove(&pid);
                        confirmed_gone.insert(pid);
                    }
                    Ok(true) => {}
                    Err(error) => {
                        pending.remove(&pid);
                        failures.insert(pid, format!("liveness check failed: {error:#}"));
                    }
                }
            }
            if !pending.is_empty() {
                tokio::time::sleep(std::time::Duration::from_millis(50)).await;
            }
        }

        for pid in pending.into_keys() {
            failures.insert(
                pid,
                "process or process group remained live after SIGKILL".to_owned(),
            );
        }
        let mut unresolved_containers = Vec::new();
        for service in records.iter_mut() {
            match service.pid {
                Some(pid) if confirmed_gone.contains(&pid) => {
                    service.pid = None;
                    service.process_identity = None;
                    // The shim owns its container as a foreground child, so a
                    // confirmed-dead shim/process group also confirms cleanup.
                    service.container_id = None;
                }
                Some(_) => {}
                None if service.container_id.is_some() => {
                    service.process_identity = None;
                    unresolved_containers.push(service.name.clone());
                }
                None => {
                    service.process_identity = None;
                }
            }
        }

        if !failures.is_empty() || !unresolved_containers.is_empty() {
            let mut details = failures
                .into_iter()
                .map(|(pid, failure)| format!("PID {pid}: {failure}"))
                .collect::<Vec<_>>();
            details.extend(unresolved_containers.into_iter().map(|service| {
                format!("service `{service}` has container evidence without a confirmable PID")
            }));
            details.sort();
            anyhow::bail!(
                "previous project processes could not be confirmed stopped; preserve and repair the reported ownership before explicitly retrying. Retained evidence: {}",
                details.join("; ")
            );
        }

        Ok(())
    }
}

impl ProcessManager {
    /// Eager compatibility path for callers that require all recorded cleanup
    /// to finish before returning. Normal daemon startup uses preparation plus
    /// per-instance recovery so an unrelated project is not held here.
    #[cfg(test)]
    pub(crate) async fn reconcile_stale_runtime_state(&self) -> Result<RuntimeRestorePlan> {
        self.prepare_previous_runtime_recovery().await?;
        let mut failures = Vec::new();
        for group in self.previous_runtime_groups() {
            if let Err(error) = self.recover_previous_runtime_group(&group, true).await {
                failures.push(format!("{error:#}"));
            }
        }
        anyhow::ensure!(failures.is_empty(), "{}", failures.join("; "));
        let previous_records = self
            .previous_runtime_groups()
            .into_iter()
            .flat_map(|group| {
                group
                    .state
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .records
                    .clone()
            })
            .collect::<Vec<_>>();
        let retained_generated_files =
            crate::generated_files::cleanup_all_instances(&self.availability_data_dir).await?;
        if !retained_generated_files.is_empty() {
            let mut deferred = self.deferred_generated_file_cleanups.lock().await;
            for retained in retained_generated_files {
                let keys = previous_records
                    .iter()
                    .filter_map(|service| service.service_key.clone())
                    .filter(|key| {
                        retained
                            .service_resource_ids
                            .contains(std::ffi::OsStr::new(&key.resource_id()))
                    })
                    .collect();
                if !deferred
                    .iter()
                    .any(|pending| pending.generated_files == retained.generated_files)
                {
                    deferred.push(DeferredGeneratedFileCleanup {
                        instance_id: retained.instance_id,
                        keys,
                        generated_files: retained.generated_files,
                    });
                }
            }
        }

        // Runtime snapshots authorize stale-process cleanup only. Availability
        // migration establishes every future restart decision before IPC is
        // admitted, so no Running bit is carried forward as lifecycle intent.
        for generated in self
            .previous_runtime
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .generated
            .values()
        {
            generated.complete.store(true, AtomicOrdering::Release);
        }
        Ok(RuntimeRestorePlan)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::state::StateManager;
    use locald_core::attachments::AttachmentStore;
    use locald_core::config::LocaldConfig;
    use locald_core::state::{HealthSource, HealthStatus, ServerState, ServiceState};
    use locald_core::{AvailabilityStore, ProjectDiscovery};
    use std::os::unix::process::CommandExt;
    use std::path::Path;
    use std::time::SystemTime;

    fn register(catalog: &mut Registry, path: &Path) -> ProjectInstanceId {
        catalog
            .register_project(
                ProjectDiscovery::NonGit {
                    project_root: path.to_path_buf(),
                },
                None,
            )
            .expect("register recovery fixture")
    }

    fn manager(root: &Path, projects: &[&str]) -> (ProcessManager, Vec<ProjectInstanceId>) {
        let mut catalog = Registry::with_path(root.join("catalog.json"));
        let instances = projects
            .iter()
            .map(|name| register(&mut catalog, &root.join(name)))
            .collect();
        let manager = ProcessManager::new_with_availability_data_dir(
            root.join("notify.sock"),
            Arc::new(StateManager::with_path(root.join("state.json"))),
            Arc::new(Mutex::new(catalog)),
            Arc::new(Mutex::new(AttachmentStore::new(
                root.join("attachments.json"),
            ))),
            None,
            root.join("availability"),
        )
        .expect("create recovery fixture manager");
        (manager, instances)
    }

    fn record(
        instance: ProjectInstanceId,
        path: PathBuf,
        pid: Option<u32>,
    ) -> PersistedServiceState {
        PersistedServiceState {
            service_key: Some(ServiceKey::new(instance, "web")),
            name: format!("{instance}:web"),
            config: LocaldConfig::default(),
            path,
            pid,
            process_identity: None,
            container_id: None,
            port: None,
            status: ServiceState::Running,
            health_status: HealthStatus::Unknown,
            health_source: HealthSource::None,
        }
    }

    fn identity(group: i32) -> PersistedProcessIdentity {
        PersistedProcessIdentity {
            birth: None,
            process_group_id: group,
            executable: None,
        }
    }

    struct DisposableProcess(std::process::Child);

    impl DisposableProcess {
        fn new() -> Self {
            Self(
                std::process::Command::new("sleep")
                    .arg("30")
                    .process_group(0)
                    .spawn()
                    .expect("spawn disposable ownership fixture"),
            )
        }

        fn stop(&mut self) {
            self.0.kill().expect("stop disposable fixture");
            self.0.wait().expect("reap disposable fixture");
        }
    }

    impl Drop for DisposableProcess {
        fn drop(&mut self) {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }

    #[test]
    fn ownership_components_join_pid_groups_and_containers_without_joining_unrelated_projects() {
        let mut catalog = Registry::with_path(PathBuf::from("/unused/catalog.json"));
        let ids = (0..5)
            .map(|index| register(&mut catalog, &PathBuf::from(format!("/absent/{index}"))))
            .collect::<Vec<_>>();
        let mut records = ids
            .iter()
            .enumerate()
            .map(|(index, id)| {
                record(
                    *id,
                    PathBuf::from(format!("/absent/{index}")),
                    Some(100 + u32::try_from(index).unwrap()),
                )
            })
            .collect::<Vec<_>>();
        records[0].process_identity = Some(identity(100));
        records[1].process_identity = Some(identity(100));
        records[2].pid = records[1].pid;
        records[2].container_id = Some("shared-container".to_owned());
        records[3].container_id = Some("shared-container".to_owned());
        let groups = classified_groups(records, &catalog);
        assert_eq!(groups.len(), 2);
        assert!(
            groups
                .iter()
                .any(|group| group.instances == BTreeSet::from([ids[0], ids[1], ids[2], ids[3]]))
        );
        assert!(
            groups
                .iter()
                .any(|group| group.instances == BTreeSet::from([ids[4]]))
        );
    }

    #[test]
    fn ownership_classification_uses_stored_legacy_and_last_known_locators() {
        let mut catalog = Registry::with_path(PathBuf::from("/unused/catalog.json"));
        let instance = register(&mut catalog, Path::new("/absent/current"));
        catalog
            .instances
            .get_mut(&instance)
            .unwrap()
            .last_known_path = PathBuf::from("/absent/old");
        catalog
            .legacy_paths
            .insert(PathBuf::from("/absent/legacy"), instance);
        let records = ["/absent/old", "/absent/legacy"]
            .into_iter()
            .map(|path| {
                let mut service = record(instance, PathBuf::from(path), Some(100));
                service.service_key = None;
                service
            })
            .collect();
        let groups = classified_groups(records, &catalog);
        assert_eq!(groups.len(), 1);
        assert_eq!(groups[0].instances, BTreeSet::from([instance]));
    }

    #[tokio::test]
    async fn unresolved_project_does_not_block_another_or_lose_its_runtime_evidence() {
        let directory = tempfile::tempdir().unwrap();
        let (manager, ids) = manager(directory.path(), &["blocked", "ready"]);
        let mut blocked = record(
            ids[0],
            directory.path().join("blocked"),
            Some(std::process::id()),
        );
        // The current process is deliberately never eligible for stale
        // cleanup, regardless of the retained fingerprint in its record.
        blocked.process_identity = Some(identity(100));
        blocked.container_id = Some("preserve-container".to_owned());
        manager
            .state_manager
            .save(&ServerState {
                services: vec![blocked.clone()],
            })
            .await
            .unwrap();
        let generated_root = |instance: ProjectInstanceId| {
            manager
                .availability_data_dir
                .join("instances")
                .join(instance.to_string())
                .join("generated")
        };
        for instance in &ids {
            std::fs::create_dir_all(generated_root(*instance)).unwrap();
            std::fs::write(
                generated_root(*instance).join("retained-file"),
                b"previous generation",
            )
            .unwrap();
        }
        manager.prepare_previous_runtime_recovery().await.unwrap();
        assert!(
            manager
                .recover_previous_runtime_for_instance(ids[0])
                .await
                .is_err()
        );
        manager
            .recover_previous_runtime_for_instance(ids[1])
            .await
            .unwrap();
        manager
            .ensure_previous_runtime_recovered(ids[1])
            .await
            .unwrap();
        assert!(
            manager
                .ensure_previous_runtime_recovered(ids[0])
                .await
                .is_err()
        );
        assert!(!manager.previous_runtime_pending(ids[1]).await);
        assert!(manager.previous_runtime_pending(ids[0]).await);
        assert!(manager.previous_runtime_error(ids[0]).await.is_some());
        assert!(generated_root(ids[0]).join("retained-file").exists());
        assert!(!generated_root(ids[1]).exists());

        // B's regular persistence must carry A even when B has no controllers.
        manager.persist_state_checked().await.unwrap();
        let saved = manager.state_manager.load().await.unwrap();
        assert_eq!(saved.services.len(), 1);
        assert_eq!(saved.services[0].pid, blocked.pid);
        assert_eq!(saved.services[0].process_identity, blocked.process_identity);
        assert_eq!(saved.services[0].container_id, blocked.container_id);
    }

    #[tokio::test]
    async fn new_instance_reusing_unresolved_locator_remains_gated() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("reused");
        let (manager, _) = manager(directory.path(), &[]);
        let unrelated: ProjectInstanceId = "00000000-0000-0000-0000-000000000001".parse().unwrap();
        let mut previous = record(unrelated, path.clone(), Some(std::process::id()));
        previous.service_key = None;
        manager
            .state_manager
            .save(&ServerState {
                services: vec![previous],
            })
            .await
            .unwrap();
        manager.prepare_previous_runtime_recovery().await.unwrap();
        let instance = register(&mut *manager.registry.lock().await, &path);
        assert!(manager.previous_runtime_pending(instance).await);
        assert!(
            manager
                .ensure_previous_runtime_recovered(instance)
                .await
                .is_err()
        );
        assert!(
            manager
                .recover_previous_runtime_for_instance(instance)
                .await
                .is_err()
        );
    }

    #[tokio::test]
    async fn maintenance_retains_pending_and_unowned_attachment_evidence() {
        let directory = tempfile::tempdir().unwrap();
        let (manager, ids) = manager(directory.path(), &["pending"]);
        manager.mark_catalog_projects_unverified().await;
        let pending_path = directory.path().join("pending");
        let unowned_path = directory.path().join("unowned");
        {
            let mut attachments = manager.attachments.lock().await;
            for path in [&pending_path, &unowned_path] {
                attachments.replace_project(
                    path,
                    vec![locald_core::attachments::Attachment {
                        project_path: path.clone(),
                        source: AttachmentSource::CLI {
                            pid: std::process::id(),
                        },
                        created_at: SystemTime::now(),
                    }],
                    true,
                );
            }
            attachments.set_instance_owner(&pending_path, ids[0]);
        }
        let before = manager.attachments.lock().await.snapshot();
        manager.reconcile_legacy_attachment_owners().await.unwrap();
        assert!(
            manager
                .reconcile_legacy_attachment_owners_for_instances(&HashSet::from([ids[0]]))
                .await
                .is_empty()
        );
        assert_eq!(manager.attachments.lock().await.snapshot(), before);
    }

    #[tokio::test]
    async fn scoped_generated_cleanup_does_not_follow_instance_symlinks() {
        let directory = tempfile::tempdir().unwrap();
        let (manager, ids) = manager(directory.path(), &["project"]);
        let outside = directory.path().join("outside");
        std::fs::create_dir_all(outside.join("generated")).unwrap();
        std::fs::write(outside.join("generated/keep"), b"user-owned").unwrap();
        let instances = manager.availability_data_dir.join("instances");
        std::fs::create_dir_all(&instances).unwrap();
        std::os::unix::fs::symlink(&outside, instances.join(ids[0].to_string())).unwrap();
        manager.prepare_previous_runtime_recovery().await.unwrap();
        let error = manager
            .recover_previous_runtime_for_instance(ids[0])
            .await
            .unwrap_err();
        assert!(format!("{error:#}").contains("not an owned directory"));
        assert_eq!(
            std::fs::read(outside.join("generated/keep")).unwrap(),
            b"user-owned"
        );
        assert!(
            manager
                .ensure_previous_runtime_recovered(ids[0])
                .await
                .is_err()
        );
    }

    #[tokio::test]
    async fn conflicting_identity_cannot_signal_a_shared_group_leader() {
        let directory = tempfile::tempdir().unwrap();
        let (manager, ids) = manager(directory.path(), &["one", "two"]);
        let mut child = DisposableProcess::new();
        let mut one = record(ids[0], directory.path().join("one"), Some(child.0.id()));
        one.process_identity = manager
            .runtime
            .process
            .capture_process_identity(child.0.id())
            .unwrap();
        let mut two = one.clone();
        two.service_key = Some(ServiceKey::new(ids[1], "web"));
        two.path = directory.path().join("two");
        two.process_identity.as_mut().unwrap().birth = None;
        manager
            .state_manager
            .save(&ServerState {
                services: vec![one, two],
            })
            .await
            .unwrap();
        manager.prepare_previous_runtime_recovery().await.unwrap();
        assert!(
            manager
                .recover_previous_runtime_for_instance(ids[0])
                .await
                .is_err()
        );
        assert!(
            manager
                .ensure_previous_runtime_recovered(ids[1])
                .await
                .is_err()
        );
        assert!(
            child.0.try_wait().unwrap().is_none(),
            "conflicting identity must prevent group signalling"
        );
        child.stop();
    }

    struct DisposableGroup(i32);

    impl Drop for DisposableGroup {
        fn drop(&mut self) {
            let _ = nix::sys::signal::kill(nix::unistd::Pid::from_raw(-self.0), Signal::SIGKILL);
        }
    }

    #[tokio::test]
    async fn conflicting_records_preserve_live_group_after_its_leader_exits() {
        use std::io::Write;
        use std::process::Stdio;

        let directory = tempfile::tempdir().unwrap();
        let (manager, ids) = manager(directory.path(), &["one", "two"]);
        let mut leader = std::process::Command::new("sh")
            .arg("-c")
            .arg("sleep 30 & read ready")
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .process_group(0)
            .spawn()
            .unwrap();
        let pid = leader.id();
        let _cleanup = DisposableGroup(i32::try_from(pid).unwrap());
        let birth = manager
            .runtime
            .process
            .capture_process_identity(pid)
            .unwrap()
            .unwrap();
        let mut one = record(ids[0], directory.path().join("one"), Some(pid));
        one.process_identity = Some(birth.clone());
        let mut two = record(ids[1], directory.path().join("two"), Some(pid));
        two.process_identity = Some(PersistedProcessIdentity {
            birth: None,
            ..birth
        });
        manager
            .state_manager
            .save(&ServerState {
                services: vec![one.clone(), two.clone()],
            })
            .await
            .unwrap();
        manager.prepare_previous_runtime_recovery().await.unwrap();

        // Release only the leader; its foreground-owned group still has a child.
        leader.stdin.take().unwrap().write_all(b"ready\n").unwrap();
        leader.wait().unwrap();
        let group = nix::unistd::Pid::from_raw(-i32::try_from(pid).unwrap());
        assert!(nix::sys::signal::kill(group, None).is_ok());
        let error = manager
            .recover_previous_runtime_for_instance(ids[0])
            .await
            .unwrap_err();
        assert!(format!("{error:#}").contains("group"));
        assert!(
            nix::sys::signal::kill(group, None).is_ok(),
            "uncertain group must not be signalled"
        );
        assert!(
            manager
                .ensure_previous_runtime_recovered(ids[1])
                .await
                .is_err()
        );
        manager.persist_state_checked().await.unwrap();
        let retained = manager.state_manager.load().await.unwrap();
        assert_eq!(retained.services.len(), 2);
        assert_eq!(retained.services[0].pid, Some(pid));
        assert_eq!(retained.services[0].process_identity, one.process_identity);
        assert_eq!(retained.services[1].process_identity, two.process_identity);
    }

    #[tokio::test]
    async fn pending_pause_stops_verified_previous_process_without_generated_cleanup() {
        let directory = tempfile::tempdir().unwrap();
        let (manager, ids) = manager(directory.path(), &["pending"]);
        let path = directory.path().join("pending");
        let mut child = DisposableProcess::new();
        let pid = child.0.id();
        let _cleanup = DisposableGroup(i32::try_from(pid).unwrap());
        let mut previous = record(ids[0], path.clone(), Some(pid));
        previous.process_identity = manager
            .runtime
            .process
            .capture_process_identity(pid)
            .unwrap();
        manager
            .state_manager
            .save(&ServerState {
                services: vec![previous],
            })
            .await
            .unwrap();
        let mut availability = AvailabilityStore::load(&manager.availability_data_dir, ids[0])
            .await
            .unwrap();
        availability.set_always_on(true).await.unwrap();
        let outside = directory.path().join("outside");
        std::fs::create_dir_all(outside.join("generated")).unwrap();
        std::fs::write(outside.join("generated/keep"), b"untouched").unwrap();
        let instances = manager.availability_data_dir.join("instances");
        // Keep the policy file in the ordinary instance directory, but use a
        // generated symlink whose removal would reveal unwanted file cleanup.
        std::os::unix::fs::symlink(
            outside.join("generated"),
            instances.join(ids[0].to_string()).join("generated"),
        )
        .unwrap();
        manager.prepare_previous_runtime_recovery().await.unwrap();
        manager.mark_catalog_projects_unverified().await;
        let waiter = std::thread::spawn(move || child.0.wait().unwrap());

        assert!(manager.project_pause_availability(&path).await.unwrap());
        waiter.join().unwrap();
        assert!(availability.snapshot().await.unwrap().is_paused());
        assert!(manager.project_verification_pending(ids[0]));
        assert!(
            std::fs::symlink_metadata(instances.join(ids[0].to_string()).join("generated"))
                .unwrap()
                .file_type()
                .is_symlink()
        );
        assert_eq!(
            std::fs::read(outside.join("generated/keep")).unwrap(),
            b"untouched"
        );
        let retained = manager.state_manager.load().await.unwrap();
        assert!(retained.services.iter().all(|record| record.pid.is_none()));
        assert!(
            manager
                .ensure_previous_runtime_recovered(ids[0])
                .await
                .is_err(),
            "generated recovery still gates activation"
        );
    }

    #[tokio::test]
    async fn shared_callers_retain_failed_attempt_until_explicit_retry() {
        let directory = tempfile::tempdir().unwrap();
        let (manager, ids) = manager(directory.path(), &["one", "two"]);
        let mut child = DisposableProcess::new();
        let records = ids
            .iter()
            .enumerate()
            .map(|(index, id)| {
                record(
                    *id,
                    directory
                        .path()
                        .join(if index == 0 { "one" } else { "two" }),
                    Some(child.0.id()),
                )
            })
            .collect();
        manager
            .state_manager
            .save(&ServerState { services: records })
            .await
            .unwrap();
        manager.prepare_previous_runtime_recovery().await.unwrap();
        let first = manager
            .recover_previous_runtime_for_instance(ids[0])
            .await
            .unwrap_err();
        child.stop();
        let second = manager
            .recover_previous_runtime_for_instance(ids[1])
            .await
            .unwrap_err();
        assert_eq!(format!("{first:#}"), format!("{second:#}"));
        manager
            .retry_previous_runtime_for_instance(ids[1])
            .await
            .unwrap();
        manager
            .ensure_previous_runtime_recovered(ids[1])
            .await
            .unwrap();
        manager
            .recover_previous_runtime_for_instance(ids[0])
            .await
            .unwrap();
        manager
            .ensure_previous_runtime_recovered(ids[0])
            .await
            .unwrap();
    }
}
