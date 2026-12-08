use super::ProcessManager;
use super::lifecycle_transactions::LifecycleTargetResolution;
use crate::generated_files::{GeneratedFileSet, StartupGeneratedFileCleanup};
use anyhow::Result;
use locald_core::ProjectInstanceId;
use locald_core::config::{LocaldConfig, ServiceConfig};
use locald_core::service::ServiceKey;
use locald_core::state::PersistedServiceState;
use notify::{RecommendedWatcher, RecursiveMode, Watcher};
use std::collections::{HashMap, HashSet};
use std::fmt;
use std::future::Future;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering as AtomicOrdering};
use std::sync::{Arc, Mutex as StdMutex};
use tokio::sync::Mutex;
use tracing::{error, info, warn};

pub(super) const GENERATED_FILE_CLEANUP_WARNING: &str =
    "Generated-file cleanup is pending; locald retained ownership and will retry.";

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct DeferredGeneratedFileCleanup {
    pub(super) instance_id: Option<ProjectInstanceId>,
    pub(super) keys: HashSet<ServiceKey>,
    pub(super) generated_files: GeneratedFileSet,
}

pub(super) struct ConfigWatcher {
    pub(super) watcher: RecommendedWatcher,
    pub(super) reload_tx: tokio::sync::mpsc::Sender<()>,
    pub(super) generated_sources: Arc<StdMutex<HashSet<PathBuf>>>,
    pub(super) generated_projections: Arc<StdMutex<HashSet<PathBuf>>>,
    pub(super) pending_generated_projections: HashSet<PathBuf>,
    pub(super) generated_directories: HashSet<PathBuf>,
    pub(super) invalidated_generated_watch_paths: Arc<StdMutex<HashSet<PathBuf>>>,
}

impl fmt::Debug for ConfigWatcher {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("ConfigWatcher")
            .field("generated_directories", &self.generated_directories)
            .finish_non_exhaustive()
    }
}

pub(super) struct CleanupRetryOutcome {
    pub(super) completed: bool,
    pub(super) cleared_sets: Vec<GeneratedFileSet>,
    pub(super) affected_keys: HashSet<ServiceKey>,
}

#[derive(Clone, Debug)]
pub(super) struct WatchAndCleanup {
    watchers: Arc<Mutex<HashMap<PathBuf, ConfigWatcher>>>,
    pending_config_reloads: Arc<Mutex<HashSet<ProjectInstanceId>>>,
    forgotten_reload_paths: Arc<Mutex<HashSet<PathBuf>>>,
    deferred_generated_file_cleanups: Arc<Mutex<Vec<DeferredGeneratedFileCleanup>>>,
    generated_file_cleanup_retry_lock: Arc<Mutex<()>>,
}

impl WatchAndCleanup {
    pub(super) fn new() -> Self {
        Self {
            watchers: Arc::new(Mutex::new(HashMap::new())),
            pending_config_reloads: Arc::new(Mutex::new(HashSet::new())),
            forgotten_reload_paths: Arc::new(Mutex::new(HashSet::new())),
            deferred_generated_file_cleanups: Arc::new(Mutex::new(Vec::new())),
            generated_file_cleanup_retry_lock: Arc::new(Mutex::new(())),
        }
    }

    pub(super) async fn unforget_path(&self, canonical_path: &Path) {
        self.forgotten_reload_paths
            .lock()
            .await
            .remove(canonical_path);
    }

    pub(super) async fn is_path_forgotten(&self, canonical_path: &Path) -> bool {
        self.forgotten_reload_paths
            .lock()
            .await
            .contains(canonical_path)
    }

    pub(super) async fn has_pending_reload(&self, instance_id: ProjectInstanceId) -> bool {
        self.pending_config_reloads
            .lock()
            .await
            .contains(&instance_id)
    }

    pub(super) async fn mark_pending_reload(&self, instance_id: ProjectInstanceId) {
        self.pending_config_reloads.lock().await.insert(instance_id);
    }

    pub(super) async fn clear_pending_reload(&self, instance_id: ProjectInstanceId) {
        self.pending_config_reloads
            .lock()
            .await
            .remove(&instance_id);
    }

    pub(super) async fn clear_watchers(&self) {
        self.watchers.lock().await.clear();
    }

    pub(super) async fn retire_paths(
        &self,
        canonical_paths: HashSet<PathBuf>,
        instance_ids: HashSet<ProjectInstanceId>,
    ) {
        self.forgotten_reload_paths
            .lock()
            .await
            .extend(canonical_paths.iter().cloned());
        self.pending_config_reloads
            .lock()
            .await
            .retain(|instance_id| !instance_ids.contains(instance_id));
        self.watchers
            .lock()
            .await
            .retain(|path, _| !canonical_paths.contains(path));
    }

    pub(super) async fn watch_project<FReload, ReloadFut, FProj, ProjFut>(
        &self,
        canonical_path: PathBuf,
        shutting_down: Arc<AtomicBool>,
        on_reload: FReload,
        on_projection_change: FProj,
    ) where
        FReload: Fn(PathBuf) -> ReloadFut + Send + Sync + 'static,
        ReloadFut: Future<Output = ()> + Send + 'static,
        FProj: Fn(PathBuf, Vec<PathBuf>) -> ProjFut + Send + Sync + 'static,
        ProjFut: Future<Output = ()> + Send + 'static,
    {
        if shutting_down.load(AtomicOrdering::Acquire) {
            return;
        }
        if self.is_path_forgotten(&canonical_path).await {
            return;
        }
        {
            let watchers = self.watchers.lock().await;
            if watchers.contains_key(&canonical_path) {
                return;
            }
        }

        let (tx, mut rx) = tokio::sync::mpsc::channel::<()>(100);
        let reload_path = canonical_path.clone();

        // Spawn reload debouncer task
        tokio::spawn(async move {
            loop {
                if rx.recv().await.is_none() {
                    break;
                }

                loop {
                    let timeout = tokio::time::sleep(std::time::Duration::from_millis(500));
                    tokio::select! {
                        res = rx.recv() => {
                            if res.is_none() {
                                return;
                            }
                        }
                        () = timeout => {
                            info!("Reloading config for {:?}", reload_path);
                            on_reload(reload_path.clone()).await;
                            break;
                        }
                    }
                }
            }
        });

        let (projection_tx, mut projection_rx) = tokio::sync::mpsc::channel::<Vec<PathBuf>>(100);
        let projection_project_path = canonical_path.clone();
        tokio::spawn(async move {
            loop {
                let Some(paths) = projection_rx.recv().await else {
                    break;
                };
                let mut changed_paths = paths.into_iter().collect::<HashSet<_>>();
                loop {
                    let timeout = tokio::time::sleep(std::time::Duration::from_millis(500));
                    tokio::select! {
                        event = projection_rx.recv() => {
                            let Some(paths) = event else { return; };
                            changed_paths.extend(paths);
                        }
                        () = timeout => {
                            on_projection_change(
                                projection_project_path.clone(),
                                changed_paths.into_iter().collect::<Vec<_>>(),
                            )
                            .await;
                            break;
                        }
                    }
                }
            }
        });

        let handle = tokio::runtime::Handle::current();
        let generated_sources = Arc::new(StdMutex::new(HashSet::<PathBuf>::new()));
        let callback_generated_sources = Arc::clone(&generated_sources);
        let generated_projections = Arc::new(StdMutex::new(HashSet::<PathBuf>::new()));
        let callback_generated_projections = Arc::clone(&generated_projections);
        let invalidated_generated_watch_paths = Arc::new(StdMutex::new(HashSet::<PathBuf>::new()));
        let callback_invalidated_generated_watch_paths =
            Arc::clone(&invalidated_generated_watch_paths);
        let callback_tx = tx.clone();
        let callback_projection_tx = projection_tx.clone();

        let watcher_res = notify::recommended_watcher(
            move |res: Result<notify::Event, notify::Error>| match res {
                Ok(event) => {
                    if event.kind.is_modify() || event.kind.is_create() || event.kind.is_remove() {
                        let (config_relevant, projection_relevant, invalidated) = {
                            let generated_sources = callback_generated_sources
                                .lock()
                                .unwrap_or_else(std::sync::PoisonError::into_inner);
                            let generated_projections = callback_generated_projections
                                .lock()
                                .unwrap_or_else(std::sync::PoisonError::into_inner);
                            let watched_generated_paths = generated_sources
                                .iter()
                                .chain(generated_projections.iter())
                                .cloned()
                                .collect::<HashSet<_>>();
                            let invalidating_watch = event.kind.is_remove()
                                || matches!(
                                    event.kind,
                                    notify::EventKind::Modify(notify::event::ModifyKind::Name(_))
                                );
                            let invalidated = invalidating_watch.then(|| {
                                collect_invalidated_generated_watch_paths(
                                    &event.paths,
                                    &watched_generated_paths,
                                )
                            });
                            (
                                config_reload_event_is_relevant(&event.paths, &generated_sources),
                                projection_reconciliation_event_is_relevant(
                                    &event.paths,
                                    &generated_projections,
                                ),
                                invalidated,
                            )
                        };

                        if let Some(invalidated) = invalidated {
                            callback_invalidated_generated_watch_paths
                                .lock()
                                .unwrap_or_else(std::sync::PoisonError::into_inner)
                                .extend(invalidated);
                        }

                        if config_relevant {
                            info!("Config changed: {:?}", event.paths);
                            let tx = callback_tx.clone();
                            handle.spawn(async move {
                                let _ = tx.send(()).await;
                            });
                        }
                        if projection_relevant {
                            info!("Generated-file projection changed: {:?}", event.paths);
                            let tx = callback_projection_tx.clone();
                            let paths = event.paths;
                            handle.spawn(async move {
                                let _ = tx.send(paths).await;
                            });
                        }
                    }
                }
                Err(error) => error!("Watch error: {error}"),
            },
        );

        match watcher_res {
            Ok(mut watcher) => {
                if let Err(error) = watcher.watch(&canonical_path, RecursiveMode::NonRecursive) {
                    error!("Failed to watch config: {error}");
                } else {
                    if self.is_path_forgotten(&canonical_path).await {
                        return;
                    }
                    let mut watchers = self.watchers.lock().await;
                    if shutting_down.load(AtomicOrdering::Acquire) {
                        return;
                    }
                    watchers.insert(
                        canonical_path,
                        ConfigWatcher {
                            watcher,
                            reload_tx: tx,
                            generated_sources,
                            generated_projections,
                            pending_generated_projections: HashSet::new(),
                            generated_directories: HashSet::new(),
                            invalidated_generated_watch_paths,
                        },
                    );
                }
            }
            Err(error) => error!("Failed to create watcher: {error}"),
        }
    }

    pub(super) async fn refresh_generated_source_watches(
        &self,
        instance_id: ProjectInstanceId,
        canonical_project_path: &Path,
        config: &LocaldConfig,
        active_service_configs: &[ServiceConfig],
        pending_candidate: bool,
    ) {
        let mut desired_sources = HashSet::new();
        let mut desired_projections = HashSet::new();
        let pending_projections = if pending_candidate {
            config
                .services
                .values()
                .flat_map(|service| service.generated().values())
                .filter_map(|generated| generated.project_path.as_ref())
                .flat_map(|path| generated_projection_watch_paths(canonical_project_path, path))
                .collect()
        } else {
            HashSet::new()
        };
        // Candidate preparation may fail while the previous runtime remains
        // live. Keep its source/projection watches until runtime publication
        // succeeds and this union is refreshed from the new active services.
        for service in config
            .services
            .values()
            .chain(active_service_configs.iter())
        {
            for generated in service.generated().values() {
                let configured = canonical_project_path.join(&generated.source);
                desired_sources.insert(configured.clone());
                if let Ok(canonical) = std::fs::canonicalize(&configured) {
                    if canonical.starts_with(canonical_project_path) {
                        desired_sources.insert(canonical);
                    }
                }
                if let Some(projection) = &generated.project_path {
                    desired_projections.extend(generated_projection_watch_paths(
                        canonical_project_path,
                        projection,
                    ));
                }
            }
        }
        // A replaced configuration can leave an older projection generation
        // awaiting safe cleanup. Its recorded paths remain repair inputs until
        // cleanup succeeds, even when neither current declaration names them.
        let deferred_paths = self
            .deferred_generated_file_cleanups
            .lock()
            .await
            .iter()
            .filter(|cleanup| cleanup.instance_id == Some(instance_id))
            .flat_map(|cleanup| cleanup.generated_files.projection_paths())
            .collect::<Vec<_>>();
        for (recorded_root, relative_path) in deferred_paths {
            if recorded_root == canonical_project_path {
                let configured = recorded_root.join(relative_path);
                desired_projections.insert(configured.clone());
                if let Ok(canonical) = locald_core::normalize_project_locator(&configured) {
                    if canonical.starts_with(canonical_project_path) {
                        desired_projections.insert(canonical);
                    }
                }
            }
        }
        let mut watchers = self.watchers.lock().await;
        let Some(config_watcher) = watchers.get_mut(canonical_project_path) else {
            return;
        };
        config_watcher.pending_generated_projections = pending_projections;
        let watcher_sources = desired_sources.clone();
        *config_watcher
            .generated_sources
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = desired_sources;
        config_watcher
            .generated_projections
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone_from(&desired_projections);
        let watcher_paths = desired_projections
            .into_iter()
            .chain(watcher_sources)
            .collect::<HashSet<_>>();

        let invalidated = std::mem::take(
            &mut *config_watcher
                .invalidated_generated_watch_paths
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner),
        );
        let stale_directories = config_watcher
            .generated_directories
            .iter()
            .filter(|directory| {
                invalidated
                    .iter()
                    .any(|path| *directory == path || directory.starts_with(path))
            })
            .cloned()
            .collect::<Vec<_>>();
        for directory in stale_directories {
            config_watcher.generated_directories.remove(&directory);
            match config_watcher.watcher.unwatch(&directory) {
                Ok(()) => {}
                Err(error)
                    if matches!(
                        &error.kind,
                        notify::ErrorKind::WatchNotFound | notify::ErrorKind::PathNotFound
                    ) => {}
                Err(error) => warn!(
                    "Failed to discard invalidated generated-file watch {}: {error}",
                    directory.display()
                ),
            }
        }

        let mut retained_directories = HashSet::new();
        for source in &watcher_paths {
            // Try the deepest existing directory first. If it disappears
            // between discovery and `watch`, fall back through its existing
            // ancestors. The previous ancestor watch remains active until a
            // deeper replacement has been installed successfully.
            for directory in generated_source_watch_candidates(canonical_project_path, source) {
                if config_watcher.generated_directories.contains(&directory) {
                    retained_directories.insert(directory);
                    break;
                }
                match config_watcher
                    .watcher
                    .watch(&directory, RecursiveMode::NonRecursive)
                {
                    Ok(()) => {
                        config_watcher
                            .generated_directories
                            .insert(directory.clone());
                        retained_directories.insert(directory);
                        break;
                    }
                    Err(error) => {
                        warn!(
                            "Failed to watch generated-file directory {}: {error}",
                            directory.display()
                        );
                    }
                }
            }
        }

        let removed = config_watcher
            .generated_directories
            .difference(&retained_directories)
            .cloned()
            .collect::<Vec<_>>();
        for directory in removed {
            match config_watcher.watcher.unwatch(&directory) {
                Ok(()) => {
                    config_watcher.generated_directories.remove(&directory);
                }
                Err(error) => {
                    warn!(
                        "Failed to stop watching generated-file directory {}: {error}",
                        directory.display()
                    );
                    if !directory.is_dir() {
                        // A backend commonly drops a watch when its directory
                        // disappears, then reports that no watch remains to
                        // remove. Keep bookkeeping aligned so recreation can
                        // install a fresh watch.
                        config_watcher.generated_directories.remove(&directory);
                    }
                }
            }
        }
    }

    pub(super) async fn pending_projection_event_is_relevant(
        &self,
        canonical_project_path: &Path,
        paths: &[PathBuf],
    ) -> bool {
        let watchers = self.watchers.lock().await;
        watchers.get(canonical_project_path).is_some_and(|watcher| {
            projection_reconciliation_event_is_relevant(
                paths,
                &watcher.pending_generated_projections,
            )
        })
    }

    pub(super) async fn queue_config_reload(&self, canonical_project_path: &Path) {
        let reload_tx = self
            .watchers
            .lock()
            .await
            .get(canonical_project_path)
            .map(|watcher| watcher.reload_tx.clone());
        if let Some(reload_tx) = reload_tx {
            match enqueue_config_reload(&reload_tx) {
                Ok(true) => {}
                Ok(false) => info!(
                    "Generated-file source recheck for {} is already queued",
                    canonical_project_path.display()
                ),
                Err(error) => {
                    warn!(
                        "Failed to queue generated-file source recheck for {}: {error}",
                        canonical_project_path.display()
                    );
                }
            }
        }
    }

    pub(super) async fn has_pending_cleanup_for_key(&self, key: &ServiceKey) -> bool {
        self.deferred_generated_file_cleanups
            .lock()
            .await
            .iter()
            .any(|pending| pending.keys.contains(key))
    }

    pub(super) async fn remove_deferred_cleanup(&self, generated_files: &GeneratedFileSet) {
        self.deferred_generated_file_cleanups
            .lock()
            .await
            .retain(|pending| pending.generated_files != *generated_files);
    }

    pub(super) async fn defer_cleanup(&self, key: &ServiceKey, generated_files: &GeneratedFileSet) {
        let mut deferred = self.deferred_generated_file_cleanups.lock().await;
        if !deferred
            .iter()
            .any(|pending| pending.generated_files == *generated_files)
        {
            deferred.push(DeferredGeneratedFileCleanup {
                instance_id: Some(key.instance()),
                keys: HashSet::from([key.clone()]),
                generated_files: generated_files.clone(),
            });
        }
    }

    pub(super) async fn retain_startup_cleanups(
        &self,
        retained: Vec<StartupGeneratedFileCleanup>,
        records: &[PersistedServiceState],
    ) {
        if retained.is_empty() {
            return;
        }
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

    pub(super) async fn retry_deferred_cleanups_matching_with<F, Fut>(
        &self,
        mut should_retry: impl FnMut(&DeferredGeneratedFileCleanup) -> bool,
        mut cleanup_files: F,
    ) -> CleanupRetryOutcome
    where
        F: FnMut(GeneratedFileSet) -> Fut,
        Fut: Future<Output = anyhow::Result<()>>,
    {
        let _retry_guard = self.generated_file_cleanup_retry_lock.lock().await;
        // Retain ownership in the shared queue while filesystem work awaits.
        // Watch refreshes and cancellation must both keep seeing its paths.
        let pending = self
            .deferred_generated_file_cleanups
            .lock()
            .await
            .iter()
            .filter(|cleanup| should_retry(cleanup))
            .cloned()
            .collect::<Vec<_>>();
        let mut affected_keys = HashSet::new();
        let mut cleared_sets = Vec::new();
        let mut completed = false;
        for cleanup in pending {
            affected_keys.extend(cleanup.keys.iter().cloned());
            match cleanup_files(cleanup.generated_files.clone()).await {
                Ok(()) => {
                    completed = true;
                    self.deferred_generated_file_cleanups
                        .lock()
                        .await
                        .retain(|pending| pending.generated_files != cleanup.generated_files);
                    cleared_sets.push(cleanup.generated_files);
                }
                Err(error) => {
                    if cleanup.keys.is_empty() {
                        warn!(
                            "Failed to retry generated-file cleanup retained during startup: {error:#}"
                        );
                    } else {
                        let mut service_names = cleanup
                            .keys
                            .iter()
                            .map(|key| key.name().to_string())
                            .collect::<Vec<_>>();
                        service_names.sort();
                        warn!(
                            "Failed to retry deferred generated-file cleanup for services {}: {error:#}",
                            service_names.join(", ")
                        );
                    }
                }
            }
        }
        CleanupRetryOutcome {
            completed,
            cleared_sets,
            affected_keys,
        }
    }

    #[cfg(test)]
    pub(super) async fn has_watcher(&self, canonical_path: &Path) -> bool {
        self.watchers.lock().await.contains_key(canonical_path)
    }

    #[cfg(test)]
    pub(super) async fn watchers_is_empty(&self) -> bool {
        self.watchers.lock().await.is_empty()
    }

    #[cfg(test)]
    pub(super) async fn remove_watcher_for_test(
        &self,
        canonical_path: &Path,
    ) -> Option<ConfigWatcher> {
        self.watchers.lock().await.remove(canonical_path)
    }

    #[cfg(test)]
    pub(super) async fn with_watcher_for_test<R>(
        &self,
        canonical_path: &Path,
        f: impl FnOnce(&ConfigWatcher) -> R,
    ) -> Option<R> {
        let watchers = self.watchers.lock().await;
        watchers.get(canonical_path).map(f)
    }

    #[cfg(test)]
    pub(super) async fn with_watcher_mut_for_test<R>(
        &self,
        canonical_path: &Path,
        f: impl FnOnce(&mut ConfigWatcher) -> R,
    ) -> Option<R> {
        let mut watchers = self.watchers.lock().await;
        watchers.get_mut(canonical_path).map(f)
    }

    #[cfg(test)]
    pub(super) async fn replace_reload_tx_for_test(
        &self,
        canonical_path: &Path,
        reload_tx: tokio::sync::mpsc::Sender<()>,
    ) {
        self.with_watcher_mut_for_test(canonical_path, |watcher| {
            watcher.reload_tx = reload_tx;
        })
        .await
        .expect("project watcher exists");
    }

    #[cfg(test)]
    pub(super) async fn deferred_cleanups_len(&self) -> usize {
        self.deferred_generated_file_cleanups.lock().await.len()
    }

    #[cfg(test)]
    pub(super) async fn deferred_cleanups_is_empty(&self) -> bool {
        self.deferred_generated_file_cleanups
            .lock()
            .await
            .is_empty()
    }

    #[cfg(test)]
    pub(super) async fn deferred_cleanups_snapshot(&self) -> Vec<DeferredGeneratedFileCleanup> {
        self.deferred_generated_file_cleanups.lock().await.clone()
    }
}

pub(super) fn config_reload_event_is_relevant(
    paths: &[PathBuf],
    generated_sources: &HashSet<PathBuf>,
) -> bool {
    paths.iter().any(|path| {
        path.ends_with("locald.toml")
            || path.ends_with("Procfile")
            || path.ends_with(".env")
            || generated_source_event_path_is_relevant(path, generated_sources)
    })
}

pub(super) fn projection_reconciliation_event_is_relevant(
    paths: &[PathBuf],
    generated_projections: &HashSet<PathBuf>,
) -> bool {
    paths
        .iter()
        .any(|path| generated_source_event_path_is_relevant(path, generated_projections))
}

pub(super) fn generated_source_event_path_is_relevant(
    path: &Path,
    generated_sources: &HashSet<PathBuf>,
) -> bool {
    generated_sources
        .iter()
        .any(|source| source == path || source.starts_with(path))
        || locald_core::normalize_project_locator(path).is_ok_and(|canonical| {
            generated_sources
                .iter()
                .any(|source| source == &canonical || source.starts_with(&canonical))
        })
}

pub(super) fn collect_invalidated_generated_watch_paths(
    paths: &[PathBuf],
    generated_sources: &HashSet<PathBuf>,
) -> HashSet<PathBuf> {
    let mut invalidated = HashSet::new();
    for path in paths {
        if !generated_source_event_path_is_relevant(path, generated_sources) {
            continue;
        }
        invalidated.insert(path.clone());
        if let Ok(canonical) = locald_core::normalize_project_locator(path) {
            invalidated.insert(canonical);
        }
    }
    invalidated
}

pub(super) fn generated_projection_watch_paths(
    project_path: &Path,
    projection: &str,
) -> HashSet<PathBuf> {
    let configured = project_path.join(projection);
    let mut paths = HashSet::from([configured.clone()]);
    // Resolve the existing parent even before the projection is materialized.
    // Native events use that parent's canonical spelling; retain the lexical
    // path as well so ancestor replacement remains observable.
    if let Ok(canonical) = locald_core::normalize_project_locator(&configured) {
        if canonical.starts_with(project_path) {
            paths.insert(canonical);
        }
    }
    paths
}

pub(super) fn generated_source_watch_candidates(
    project_path: &Path,
    source_path: &Path,
) -> Vec<PathBuf> {
    let mut candidates = Vec::new();
    let Some(mut directory) = source_path.parent() else {
        return candidates;
    };
    while directory.starts_with(project_path) && directory != project_path {
        // A lexical path beneath a symlink would attach the backend watch to
        // the symlink's current target. Keep walking to the first real lexical
        // ancestor so replacing the link itself remains observable; the
        // canonical source path independently watches the current target.
        if std::fs::symlink_metadata(directory).is_ok_and(|metadata| metadata.is_dir())
            && std::fs::canonicalize(directory).is_ok_and(|canonical| {
                canonical == directory && canonical.starts_with(project_path)
            })
        {
            candidates.push(directory.to_path_buf());
        }
        let Some(parent) = directory.parent() else {
            break;
        };
        directory = parent;
    }
    candidates
}

pub(super) fn enqueue_config_reload(
    reload_tx: &tokio::sync::mpsc::Sender<()>,
) -> Result<bool, tokio::sync::mpsc::error::TrySendError<()>> {
    match reload_tx.try_send(()) {
        Ok(()) => Ok(true),
        Err(tokio::sync::mpsc::error::TrySendError::Full(())) => Ok(false),
        Err(error @ tokio::sync::mpsc::error::TrySendError::Closed(())) => Err(error),
    }
}

impl ProcessManager {
    pub(super) async fn reload_config(&self, path: PathBuf) -> Result<()> {
        if self.is_shutting_down() {
            return Ok(());
        }
        let path = Self::canonicalize_path(&path);
        if self.watch_cleanup.is_path_forgotten(&path).await {
            return Ok(());
        }
        match self.resolve_lifecycle_target(&path).await? {
            LifecycleTargetResolution::Catalogued(target) => {
                self.reload_catalogued_instance(target.instance_id, path)
                    .await
            }
            LifecycleTargetResolution::UnregisteredPhysical { .. }
            | LifecycleTargetResolution::UnresolvedLegacy
            | LifecycleTargetResolution::Ambiguous => Ok(()),
        }
    }

    pub(super) async fn watch_config(&self, path: PathBuf) {
        let canonical_path = Self::canonicalize_path(&path);
        let reload_manager = self.clone();
        let projection_manager = self.clone();
        self.watch_cleanup
            .watch_project(
                canonical_path,
                Arc::clone(&self.shutting_down),
                move |reload_path| {
                    let manager = reload_manager.clone();
                    async move {
                        if let Err(error) = manager.reload_config(reload_path).await {
                            error!("Failed to reload config: {error}");
                        }
                    }
                },
                move |projection_path, changed_paths| {
                    let manager = projection_manager.clone();
                    async move {
                        manager
                            .reconcile_generated_projection_event(&projection_path, &changed_paths)
                            .await;
                    }
                },
            )
            .await;
    }

    pub(super) async fn update_generated_source_watches(
        &self,
        instance_id: ProjectInstanceId,
        project_path: &Path,
        config: &LocaldConfig,
    ) {
        self.refresh_generated_source_watches(instance_id, project_path, config, true)
            .await;
    }

    pub(super) async fn refresh_generated_source_watches(
        &self,
        instance_id: ProjectInstanceId,
        project_path: &Path,
        config: &LocaldConfig,
        pending_candidate: bool,
    ) {
        let project_path = Self::canonicalize_path(project_path);
        let active_service_configs = self
            .services
            .lock()
            .await
            .values()
            .filter(|service| {
                service.instance_id == instance_id
                    && Self::canonicalize_path(&service.path) == project_path
                    && service.generated_files.is_some()
            })
            .map(|service| service.service_config.clone())
            .collect::<Vec<_>>();
        self.watch_cleanup
            .refresh_generated_source_watches(
                instance_id,
                &project_path,
                config,
                &active_service_configs,
                pending_candidate,
            )
            .await;
    }

    pub(super) async fn loaded_generated_sources_match(
        &self,
        instance_id: ProjectInstanceId,
    ) -> bool {
        let generated_files = {
            let services = self.services.lock().await;
            services
                .values()
                .filter(|service| service.instance_id == instance_id)
                .filter_map(|service| {
                    service.generated_files.clone().map(|generated| {
                        (
                            generated,
                            service.path.clone(),
                            service.service_config.clone(),
                        )
                    })
                })
                .collect::<Vec<_>>()
        };

        for (generated, project_root, service_config) in generated_files {
            if !generated
                .sources_match(&project_root, &service_config)
                .await
            {
                return false;
            }
        }
        true
    }

    pub(super) async fn pending_projection_event_is_relevant(
        &self,
        project_path: &Path,
        paths: &[PathBuf],
    ) -> bool {
        self.watch_cleanup
            .pending_projection_event_is_relevant(&Self::canonicalize_path(project_path), paths)
            .await
    }

    pub(super) async fn reconcile_generated_projection_event(
        &self,
        project_path: &Path,
        paths: &[PathBuf],
    ) {
        if self.is_shutting_down() {
            return;
        }
        let pending_candidate_changed = self
            .pending_projection_event_is_relevant(project_path, paths)
            .await;
        let instance_id = match self.resolve_lifecycle_target(project_path).await {
            Ok(LifecycleTargetResolution::Catalogued(target)) => Some(target.instance_id),
            Ok(_) => None,
            Err(error) => {
                warn!(
                    "Failed to resolve generated-file projection event for {}: {error}",
                    project_path.display()
                );
                None
            }
        };
        let active_projection_changed = if let Some(instance_id) = instance_id {
            self.generated_projection_change_requires_reconciliation(instance_id)
                .await
        } else {
            false
        };
        if pending_candidate_changed || active_projection_changed {
            info!(
                "Generated-file projection changed for {}; queuing reconciliation",
                project_path.display()
            );
            self.queue_config_reload(project_path).await;
        }
    }

    pub(super) async fn generated_projection_change_requires_reconciliation(
        &self,
        instance_id: ProjectInstanceId,
    ) -> bool {
        let recovered_retained_projection = self
            .retry_deferred_generated_file_cleanups_for_instance(instance_id)
            .await;
        recovered_retained_projection || !self.loaded_generated_sources_match(instance_id).await
    }

    pub(super) async fn queue_config_reload(&self, project_path: &Path) {
        self.watch_cleanup
            .queue_config_reload(&Self::canonicalize_path(project_path))
            .await;
    }

    pub(super) async fn retire_config_reload_paths(
        &self,
        paths: HashSet<PathBuf>,
        instance_ids: HashSet<ProjectInstanceId>,
    ) {
        let paths = paths
            .into_iter()
            .map(|path| Self::canonicalize_path(&path))
            .collect::<HashSet<_>>();
        self.watch_cleanup.retire_paths(paths, instance_ids).await;
    }

    pub(super) async fn clear_generated_file_owner(&self, generated_files: &GeneratedFileSet) {
        let mut services = self.services.lock().await;
        for service in services.values_mut() {
            if service.generated_files.as_ref() == Some(generated_files) {
                service.generated_files = None;
            }
        }
    }

    pub(super) async fn refresh_generated_file_cleanup_warning(&self, key: &ServiceKey) -> bool {
        let cleanup_pending = self.watch_cleanup.has_pending_cleanup_for_key(key).await;
        let mut services = self.services.lock().await;
        let Some(service) = services.get_mut(key) else {
            return false;
        };
        let had_warning = service
            .warnings
            .iter()
            .any(|warning| warning == GENERATED_FILE_CLEANUP_WARNING);
        service
            .warnings
            .retain(|warning| warning != GENERATED_FILE_CLEANUP_WARNING);
        if cleanup_pending {
            service
                .warnings
                .push(GENERATED_FILE_CLEANUP_WARNING.to_owned());
        }
        let changed = had_warning != cleanup_pending;
        if changed {
            Self::advance_service_projection(service);
        }
        changed
    }

    pub(super) async fn cleanup_generated_files_or_defer(
        &self,
        key: &ServiceKey,
        generated_files: &GeneratedFileSet,
    ) -> Result<()> {
        match generated_files.cleanup().await {
            Ok(()) => {
                self.watch_cleanup
                    .remove_deferred_cleanup(generated_files)
                    .await;
                self.clear_generated_file_owner(generated_files).await;
                self.refresh_generated_file_cleanup_warning(key).await;
                Ok(())
            }
            Err(error) => {
                self.defer_generated_file_cleanup(key, generated_files)
                    .await;
                Err(error)
            }
        }
    }

    pub(super) async fn defer_generated_file_cleanup(
        &self,
        key: &ServiceKey,
        generated_files: &GeneratedFileSet,
    ) {
        self.watch_cleanup.defer_cleanup(key, generated_files).await;
        self.clear_generated_file_owner(generated_files).await;
        self.refresh_generated_file_cleanup_warning(key).await;
    }

    pub(super) async fn retry_deferred_generated_file_cleanups_matching(
        &self,
        should_retry: impl FnMut(&DeferredGeneratedFileCleanup) -> bool,
    ) -> bool {
        self.retry_deferred_generated_file_cleanups_matching_with(
            should_retry,
            |generated_files| async move { generated_files.cleanup().await },
        )
        .await
    }

    pub(super) async fn retry_deferred_generated_file_cleanups_matching_with<F, Fut>(
        &self,
        should_retry: impl FnMut(&DeferredGeneratedFileCleanup) -> bool,
        cleanup_files: F,
    ) -> bool
    where
        F: FnMut(GeneratedFileSet) -> Fut,
        Fut: std::future::Future<Output = Result<()>>,
    {
        let outcome = self
            .watch_cleanup
            .retry_deferred_cleanups_matching_with(should_retry, cleanup_files)
            .await;
        for cleared in outcome.cleared_sets {
            self.clear_generated_file_owner(&cleared).await;
        }
        for key in outcome.affected_keys {
            if self.refresh_generated_file_cleanup_warning(&key).await {
                self.broadcast_service_update(&key).await;
            }
        }
        outcome.completed
    }

    pub(super) async fn retry_deferred_generated_file_cleanups_for_instance(
        &self,
        instance_id: ProjectInstanceId,
    ) -> bool {
        self.retry_deferred_generated_file_cleanups_matching(|cleanup| {
            cleanup.instance_id == Some(instance_id)
        })
        .await
    }

    pub(super) async fn retry_deferred_generated_file_cleanups(&self) {
        self.retry_deferred_generated_file_cleanups_matching(|_| true)
            .await;
    }
}

#[cfg(test)]
#[allow(clippy::expect_used, clippy::unwrap_used)]
mod tests {
    use super::*;
    use locald_core::service::{ServiceName, ServiceRuntimeBindings};
    use proptest::prelude::*;
    use std::collections::BTreeSet;
    use tempfile::tempdir;

    fn fixed_instance(seed: u8) -> ProjectInstanceId {
        format!("00000000-0000-4000-8000-0000000000{seed:02x}")
            .parse()
            .expect("valid test project instance ID")
    }

    async fn sample_generated_set(
        data_dir: &Path,
        root: &Path,
        key: &ServiceKey,
        name: &str,
    ) -> GeneratedFileSet {
        let source_rel = format!("{name}.source.json");
        let source_abs = root.join(&source_rel);
        std::fs::write(&source_abs, format!(r#"{{"name":"{name}"}}"#)).expect("write source");
        let toml_text = format!(
            r#"
[project]
name = "prop-cleanup"

[services.{name}]
type = "worker"
command = "unused"

[services.{name}.generated.cfg]
source = "{source_rel}"
"#
        );
        let config: LocaldConfig = toml::from_str(&toml_text).expect("parse prop locald config");
        let service_config = config.services.get(name).expect("service config");
        crate::generated_files::materialize(
            data_dir,
            root,
            key,
            service_config,
            &ServiceRuntimeBindings::default(),
        )
        .await
        .expect("materialize generated file set")
        .expect("non-empty generated files")
    }

    #[derive(Clone, Debug)]
    enum ReloadOp {
        Retire { path_idx: usize, inst_idx: usize },
        Unforget { path_idx: usize },
        MarkPending { inst_idx: usize },
        ClearPending { inst_idx: usize },
    }

    fn reload_op_strategy() -> impl Strategy<Value = ReloadOp> {
        prop_oneof![
            (0usize..4, 0usize..4)
                .prop_map(|(path_idx, inst_idx)| ReloadOp::Retire { path_idx, inst_idx }),
            (0usize..4).prop_map(|path_idx| ReloadOp::Unforget { path_idx }),
            (0usize..4).prop_map(|inst_idx| ReloadOp::MarkPending { inst_idx }),
            (0usize..4).prop_map(|inst_idx| ReloadOp::ClearPending { inst_idx }),
        ]
    }

    #[derive(Clone, Debug)]
    enum CleanupOp {
        Defer { set_idx: usize },
        RetainStartup { set_idx: usize },
        Retry { fail_mask: u8 },
    }

    fn cleanup_op_strategy() -> impl Strategy<Value = CleanupOp> {
        prop_oneof![
            (0usize..4).prop_map(|set_idx| CleanupOp::Defer { set_idx }),
            (0usize..4).prop_map(|set_idx| CleanupOp::RetainStartup { set_idx }),
            any::<u8>().prop_map(|fail_mask| CleanupOp::Retry { fail_mask }),
        ]
    }

    proptest! {
        #[test]
        fn prop_generated_watch_predicates_respect_paths_and_prefixes(
            subdir in "[a-z]{1,6}",
            leaf in "[a-z]{1,6}\\.json",
        ) {
            let dir = tempdir().expect("create watch predicate prop dir");
            let root = std::fs::canonicalize(dir.path()).expect("canonical prop dir");
            let tracked = root.join(&subdir).join(&leaf);
            let tracked_set = HashSet::from([tracked.clone()]);

            // Ancestor directory and exact file match.
            prop_assert!(generated_source_event_path_is_relevant(&root.join(&subdir), &tracked_set));
            prop_assert!(generated_source_event_path_is_relevant(&tracked, &tracked_set));
            prop_assert!(projection_reconciliation_event_is_relevant(
                std::slice::from_ref(&root.join(&subdir)),
                &tracked_set
            ));

            // Shared string prefix that is NOT a path ancestor must not match.
            let sibling_prefix = root.join(format!("{subdir}-other"));
            let sibling_file = root.join(&subdir).join(format!("{leaf}.bak"));
            prop_assert!(!generated_source_event_path_is_relevant(&sibling_prefix, &tracked_set));
            prop_assert!(!generated_source_event_path_is_relevant(&sibling_file, &tracked_set));
            prop_assert!(!config_reload_event_is_relevant(&[sibling_prefix.clone()], &tracked_set));

            // Standard config filenames always trigger config reload.
            for config_name in ["locald.toml", "Procfile", ".env"] {
                let config_path = root.join(config_name);
                prop_assert!(config_reload_event_is_relevant(&[config_path], &tracked_set));
            }

            // Invalidated collection filters strictly to relevant paths.
            let invalidated = collect_invalidated_generated_watch_paths(
                &[sibling_prefix.clone(), tracked.clone()],
                &tracked_set,
            );
            prop_assert!(invalidated.contains(&tracked));
            prop_assert!(!invalidated.contains(&sibling_prefix));
            prop_assert_eq!(invalidated.len(), 1);
        }

        #[test]
        fn prop_reload_lifecycle_state_machine(
            ops in prop::collection::vec(reload_op_strategy(), 1..60),
        ) {
            let rt = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap();
            rt.block_on(async {
                let state = WatchAndCleanup::new();
                let paths: Vec<PathBuf> = (0..4)
                    .map(|i| PathBuf::from(format!("/tmp/locald-prop-proj-{i}")))
                    .collect();
                let instances: Vec<ProjectInstanceId> =
                    (1u8..=4).map(fixed_instance).collect();

                let mut expected_forgotten = HashSet::new();
                let mut expected_pending = HashSet::new();

                for op in ops {
                    match op {
                        ReloadOp::Retire { path_idx, inst_idx } => {
                            let path = paths[path_idx].clone();
                            let inst = instances[inst_idx];
                            state
                                .retire_paths(HashSet::from([path.clone()]), HashSet::from([inst]))
                                .await;
                            expected_forgotten.insert(path);
                            expected_pending.remove(&inst);
                        }
                        ReloadOp::Unforget { path_idx } => {
                            let path = &paths[path_idx];
                            state.unforget_path(path).await;
                            expected_forgotten.remove(path);
                        }
                        ReloadOp::MarkPending { inst_idx } => {
                            let inst = instances[inst_idx];
                            state.mark_pending_reload(inst).await;
                            expected_pending.insert(inst);
                        }
                        ReloadOp::ClearPending { inst_idx } => {
                            let inst = instances[inst_idx];
                            state.clear_pending_reload(inst).await;
                            expected_pending.remove(&inst);
                        }
                    }

                    for path in &paths {
                        prop_assert_eq!(
                            state.is_path_forgotten(path).await,
                            expected_forgotten.contains(path)
                        );
                    }
                    for inst in &instances {
                        prop_assert_eq!(
                            state.has_pending_reload(*inst).await,
                            expected_pending.contains(inst)
                        );
                    }
                }
                Ok(())
            })?;
        }
    }

    #[test]
    fn prop_deferred_cleanup_queue_preserves_failures_and_deduplicates() {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let dir = tempdir().expect("create cleanup prop dir");
        let root = std::fs::canonicalize(dir.path()).expect("canonical prop dir");
        let project_root = root.join("project");
        let data_dir = root.join("data");
        std::fs::create_dir_all(&project_root).expect("create project root");
        std::fs::create_dir_all(&data_dir).expect("create data dir");

        let (sets, keys) = rt.block_on(async {
            let mut sets = Vec::new();
            let mut keys = Vec::new();
            for i in 0usize..4 {
                let key = ServiceKey::new(
                    fixed_instance(u8::try_from(i + 1).unwrap()),
                    ServiceName::new(&format!("svc{i}")),
                );
                sets.push(
                    sample_generated_set(&data_dir, &project_root, &key, &format!("svc{i}")).await,
                );
                keys.push(key);
            }
            (sets, keys)
        });

        proptest!(ProptestConfig::with_cases(40), |(ops in prop::collection::vec(cleanup_op_strategy(), 1..30))| {
            rt.block_on(async {
                let state = WatchAndCleanup::new();
                let mut expected_queued: BTreeSet<usize> = BTreeSet::new();

                for op in ops {
                    match op {
                        CleanupOp::Defer { set_idx } => {
                            state.defer_cleanup(&keys[set_idx], &sets[set_idx]).await;
                            expected_queued.insert(set_idx);
                        }
                        CleanupOp::RetainStartup { set_idx } => {
                            let retained = vec![StartupGeneratedFileCleanup {
                                instance_id: Some(keys[set_idx].instance()),
                                service_resource_ids: BTreeSet::new(),
                                generated_files: sets[set_idx].clone(),
                            }];
                            state.retain_startup_cleanups(retained, &[]).await;
                            expected_queued.insert(set_idx);
                        }
                        CleanupOp::Retry { fail_mask } => {
                            let mut expected_cleared = Vec::new();
                            for &idx in &expected_queued {
                                if (fail_mask >> idx) & 1 == 0 {
                                    expected_cleared.push(idx);
                                }
                            }
                            let sets_ref = &sets;
                            let outcome = state
                                .retry_deferred_cleanups_matching_with(
                                    |_| true,
                                    |generated_set| {
                                        let idx = sets_ref
                                            .iter()
                                            .position(|s| s == &generated_set)
                                            .expect("known generated set");
                                        let should_fail = (fail_mask >> idx) & 1 == 1;
                                        async move {
                                            if should_fail {
                                                anyhow::bail!("injected cleanup failure {idx}");
                                            }
                                            Ok(())
                                        }
                                    },
                                )
                                .await;
                            prop_assert_eq!(outcome.completed, !expected_cleared.is_empty());
                            let actual_cleared_idxs: BTreeSet<usize> = outcome
                                .cleared_sets
                                .iter()
                                .map(|s| sets.iter().position(|candidate| candidate == s).unwrap())
                                .collect();
                            let expected_cleared_set: BTreeSet<usize> =
                                expected_cleared.iter().copied().collect();
                            prop_assert_eq!(actual_cleared_idxs, expected_cleared_set);
                            for idx in expected_cleared {
                                expected_queued.remove(&idx);
                            }
                        }
                    }

                    let snapshot = state.deferred_cleanups_snapshot().await;
                    prop_assert_eq!(snapshot.len(), expected_queued.len());
                    let actual_idxs: BTreeSet<usize> = snapshot
                        .iter()
                        .map(|d| {
                            sets.iter()
                                .position(|candidate| candidate == &d.generated_files)
                                .unwrap()
                        })
                        .collect();
                    prop_assert_eq!(actual_idxs, expected_queued.clone());
                }
                Ok(())
            })?;
        });
    }
}
