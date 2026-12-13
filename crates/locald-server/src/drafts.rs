//! Local draft declarations. Repository configuration is written only by Save.
#![allow(clippy::redundant_pub_crate)] // Keep persisted draft types explicitly crate-private.
use anyhow::{Context, Result, ensure};
use locald_core::config::{
    ExecServiceConfig, LocaldConfig, ProjectConfig, ServiceConfig, TypedServiceConfig,
};
use locald_core::project::DraftTerminalOutcome;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{
    collections::HashMap,
    io::Write,
    os::unix::fs::MetadataExt,
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
};

#[derive(Clone, Debug)]
pub(crate) struct DraftStore {
    root: PathBuf,
    locks: Arc<Mutex<HashMap<PathBuf, Arc<Mutex<()>>>>>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub(crate) struct Draft {
    pub path: PathBuf,
    device: u64,
    inode: u64,
    pub config: LocaldConfig,
    #[serde(default)]
    pub saved: bool,
    /// Once ready, a web service uses ordinary managed recovery before or after Save.
    #[serde(default)]
    pub established: bool,
    #[serde(default)]
    save_pending: bool,
    /// Terminal attempts require explicit retry, including after daemon restart.
    #[serde(default)]
    pub terminal: Option<String>,
    /// Typed outcome of a terminal draft attempt.
    #[serde(default)]
    pub terminal_outcome: Option<DraftTerminalOutcome>,
}

#[allow(
    clippy::disallowed_methods,
    reason = "draft file transactions run together on the blocking pool; tests also exercise the synchronous transaction boundary"
)]
impl DraftStore {
    pub(crate) fn new(data_dir: &Path) -> Self {
        Self {
            root: data_dir.join("drafts"),
            locks: Arc::new(Mutex::new(HashMap::new())),
        }
    }

    pub(crate) async fn read(&self, path: &Path) -> Result<Option<Draft>> {
        let (store, path) = (self.clone(), path.to_owned());
        tokio::task::spawn_blocking(move || store.read_blocking(&path)).await?
    }

    fn operation_lock(&self, path: &Path) -> Result<Arc<Mutex<()>>> {
        Ok(self
            .locks
            .lock()
            .map_err(|_| anyhow::anyhow!("draft lock map poisoned"))?
            .entry(path.to_path_buf())
            .or_insert_with(|| Arc::new(Mutex::new(())))
            .clone())
    }

    /// Read the atomically published record for display. Status does not share
    /// a checkout operation's lock or reconcile an interrupted Save against the
    /// checkout; that work belongs to verification/runtime admission.
    pub(crate) async fn read_metadata(&self, path: &Path) -> Result<Option<Draft>> {
        let bytes = match tokio::fs::read(self.file(path)).await {
            Ok(bytes) => bytes,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(error) => return Err(error.into()),
        };
        let draft: Draft = serde_json::from_slice(&bytes).context("invalid local draft record")?;
        ensure!(
            draft.path == path,
            "draft checkout does not match its record"
        );
        Ok(Some(draft))
    }

    pub(crate) async fn unsaved_paths(&self) -> Result<Vec<PathBuf>> {
        let store = self.clone();
        tokio::task::spawn_blocking(move || {
            // Each record is atomically replaced. A display snapshot may span
            // revisions; waiting behind Save would couple it to checkout I/O.
            let files = match std::fs::read_dir(&store.root) {
                Ok(files) => files,
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
                Err(error) => return Err(error.into()),
            };
            let mut paths = Vec::new();
            for file in files {
                let file = file?.path();
                if file.extension().is_none_or(|extension| extension != "json") {
                    continue;
                }
                let record = std::fs::read(&file)
                    .map_err(anyhow::Error::from)
                    .and_then(|bytes| serde_json::from_slice::<Draft>(&bytes).map_err(Into::into));
                match record {
                    Ok(draft) if !draft.saved && store.file(&draft.path) == file => {
                        paths.push(draft.path);
                    }
                    Ok(_) => {}
                    Err(error) => {
                        tracing::warn!("Cannot inspect draft record {}: {error:#}", file.display());
                    }
                }
            }
            Ok(paths)
        })
        .await?
    }

    pub(crate) async fn create(&self, path: &Path, command: String, name: String) -> Result<Draft> {
        let (store, path) = (self.clone(), path.to_owned());
        tokio::task::spawn_blocking(move || store.create_blocking(&path, command, name)).await?
    }

    pub(crate) async fn set_terminal(
        &self,
        path: &Path,
        terminal: Option<(DraftTerminalOutcome, String)>,
    ) -> Result<()> {
        let (store, path) = (self.clone(), path.to_owned());
        tokio::task::spawn_blocking(move || store.set_terminal_blocking(&path, terminal)).await?
    }

    pub(crate) async fn record_attempt(
        &self,
        path: &Path,
        failure: Option<(DraftTerminalOutcome, String)>,
    ) -> Result<()> {
        let (store, path) = (self.clone(), path.to_owned());
        tokio::task::spawn_blocking(move || {
            let lock = store.operation_lock(&path)?;
            let _guard = lock
                .lock()
                .map_err(|_| anyhow::anyhow!("draft store lock poisoned"))?;
            if let Some(mut draft) = store.read_locked(&path)? {
                match failure {
                    None => {
                        draft.established = true;
                        draft.terminal = None;
                        draft.terminal_outcome = None;
                        store.write_locked(&draft)?;
                    }
                    Some((outcome, message)) if !draft.established => {
                        draft.terminal = Some(message);
                        draft.terminal_outcome = Some(outcome);
                        store.write_locked(&draft)?;
                    }
                    Some(_) => {}
                }
            }
            Ok(())
        })
        .await?
    }

    pub(crate) async fn save(&self, path: &Path) -> Result<()> {
        let (store, path) = (self.clone(), path.to_owned());
        tokio::task::spawn_blocking(move || store.save_blocking(&path)).await?
    }

    pub(crate) async fn remove(&self, path: &Path) -> Result<()> {
        let (store, path) = (self.clone(), path.to_owned());
        tokio::task::spawn_blocking(move || store.remove_blocking(&path)).await?
    }

    fn file(&self, path: &Path) -> PathBuf {
        use std::os::unix::ffi::OsStrExt;
        self.root.join(format!(
            "{:x}.json",
            Sha256::digest(path.as_os_str().as_bytes())
        ))
    }

    fn read_locked(&self, path: &Path) -> Result<Option<Draft>> {
        let bytes = match std::fs::read(self.file(path)) {
            Ok(bytes) => bytes,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(error) => return Err(error.into()),
        };
        let mut draft: Draft =
            serde_json::from_slice(&bytes).context("invalid local draft record")?;
        ensure!(
            draft.path == path,
            "draft checkout does not match its record"
        );
        if draft.save_pending && !draft.saved {
            match std::fs::read_to_string(path.join("locald.toml")) {
                Ok(contents) if contents == draft.contents()? => {
                    draft.validate_identity()?;
                    draft.saved = true;
                    draft.save_pending = false;
                    self.write_locked(&draft)?;
                }
                // A concurrent file is not ours to adopt. Keep the draft
                // inspectable/discardable; Save and runtime loading report the
                // conflict without replacing the repository's configuration.
                Ok(_) => {}
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                Err(error) => return Err(error.into()),
            }
        }
        Ok(Some(draft))
    }

    fn write_locked(&self, draft: &Draft) -> Result<()> {
        std::fs::create_dir_all(&self.root)?;
        let mut file = tempfile::NamedTempFile::new_in(&self.root)?;
        file.write_all(&serde_json::to_vec_pretty(draft)?)?;
        file.as_file().sync_all()?;
        file.persist(self.file(&draft.path))?;
        std::fs::File::open(&self.root)?.sync_all()?;
        Ok(())
    }

    fn read_blocking(&self, path: &Path) -> Result<Option<Draft>> {
        let lock = self.operation_lock(path)?;
        let _guard = lock
            .lock()
            .map_err(|_| anyhow::anyhow!("draft store lock poisoned"))?;
        self.read_locked(path)
    }

    fn create_blocking(&self, path: &Path, command: String, name: String) -> Result<Draft> {
        let lock = self.operation_lock(path)?;
        let _guard = lock
            .lock()
            .map_err(|_| anyhow::anyhow!("draft store lock poisoned"))?;
        ensure!(
            self.read_locked(path)?.is_none(),
            "a draft already exists for this checkout"
        );
        ensure!(
            path.join("locald.toml").symlink_metadata().is_err()
                && path.join("Procfile").symlink_metadata().is_err(),
            "this checkout already has configuration; use locald up"
        );
        let metadata = std::fs::metadata(path)?;
        ensure!(metadata.is_dir(), "try requires a checkout directory");
        let project_name = path
            .file_name()
            .context("checkout needs a directory name")?
            .to_string_lossy()
            .to_lowercase();
        let project_name = project_name
            .chars()
            .map(|c| {
                if c.is_ascii_alphanumeric() || c == '-' {
                    c
                } else {
                    '-'
                }
            })
            .collect::<String>();
        let project_name = project_name.trim_matches('-').to_owned();
        ensure!(
            !project_name.is_empty(),
            "checkout name cannot form a local domain"
        );
        let mut config = LocaldConfig {
            project: ProjectConfig {
                name: project_name.clone(),
                domain: Some(format!("{project_name}.localhost")),
                ..Default::default()
            },
            ..Default::default()
        };
        config.services.insert(
            name,
            ServiceConfig::Typed(TypedServiceConfig::Exec(ExecServiceConfig {
                command: Some(command),
                ..Default::default()
            })),
        );
        let draft = Draft {
            path: path.to_path_buf(),
            device: metadata.dev(),
            inode: metadata.ino(),
            config,
            saved: false,
            established: false,
            save_pending: false,
            terminal: None,
            terminal_outcome: None,
        };
        self.write_locked(&draft)?;
        Ok(draft)
    }

    fn set_terminal_blocking(
        &self,
        path: &Path,
        terminal: Option<(DraftTerminalOutcome, String)>,
    ) -> Result<()> {
        let lock = self.operation_lock(path)?;
        let _guard = lock
            .lock()
            .map_err(|_| anyhow::anyhow!("draft store lock poisoned"))?;
        if let Some(mut draft) = self.read_locked(path)? {
            match terminal {
                Some((outcome, message)) => {
                    draft.terminal = Some(message);
                    draft.terminal_outcome = Some(outcome);
                }
                None => {
                    draft.terminal = None;
                    draft.terminal_outcome = None;
                }
            }
            self.write_locked(&draft)?;
        }
        Ok(())
    }

    /// Publish a complete file without replacing an existing path. Persist the
    /// intent first so a crash after publication can be adopted on the next read.
    fn save_blocking(&self, path: &Path) -> Result<()> {
        let lock = self.operation_lock(path)?;
        let _guard = lock
            .lock()
            .map_err(|_| anyhow::anyhow!("draft store lock poisoned"))?;
        let mut draft = self
            .read_locked(path)?
            .context("no local draft in this checkout")?;
        draft.validate_identity()?;
        if draft.saved {
            return Ok(());
        }
        ensure!(
            path.join("locald.toml").symlink_metadata().is_err(),
            "locald.toml already exists; nothing was overwritten"
        );
        ensure!(
            path.join("Procfile").symlink_metadata().is_err(),
            "Procfile appeared; the draft is retained"
        );
        let contents = draft.contents()?;
        let mut file =
            tempfile::NamedTempFile::new_in(path).context("cannot write in the draft checkout")?;
        file.write_all(contents.as_bytes())?;
        file.as_file().sync_all()?;
        draft.save_pending = true;
        self.write_locked(&draft)?;
        file.persist_noclobber(path.join("locald.toml"))
            .context("configuration appeared during save; nothing was overwritten")?;
        std::fs::File::open(path)?.sync_all()?;
        draft.saved = true;
        draft.save_pending = false;
        self.write_locked(&draft)
    }

    fn remove_blocking(&self, path: &Path) -> Result<()> {
        let lock = self.operation_lock(path)?;
        let _guard = lock
            .lock()
            .map_err(|_| anyhow::anyhow!("draft store lock poisoned"))?;
        std::fs::remove_file(self.file(path))?;
        std::fs::File::open(&self.root)?.sync_all()?;
        Ok(())
    }
}

impl Draft {
    pub(crate) fn validate_identity(&self) -> Result<()> {
        let metadata = std::fs::metadata(&self.path).context("draft checkout is unavailable")?;
        ensure!(
            self.device == metadata.dev() && self.inode == metadata.ino(),
            "draft checkout was replaced; restore the original directory before using this draft"
        );
        Ok(())
    }
    pub(crate) fn contents(&self) -> Result<String> {
        Ok(toml::to_string_pretty(&self.config)?)
    }
    pub(crate) fn resolved_terminal_outcome(&self) -> Option<DraftTerminalOutcome> {
        self.terminal_outcome.or_else(|| {
            self.terminal.as_deref().map(|message| {
                if message.starts_with("Finished.") {
                    DraftTerminalOutcome::Succeeded
                } else {
                    DraftTerminalOutcome::Failed
                }
            })
        })
    }

    pub(crate) fn info(&self) -> Result<locald_core::project::DraftInfo> {
        Ok(locald_core::project::DraftInfo {
            configuration: self.contents()?,
            terminal: self.terminal.clone(),
            terminal_outcome: self.resolved_terminal_outcome(),
        })
    }
}

#[cfg(test)]
#[allow(
    clippy::disallowed_methods,
    reason = "Synchronous fixture setup and assertions on small temporary files"
)]
mod tests {
    use super::*;
    fn fixture() -> (tempfile::TempDir, DraftStore, PathBuf) {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("my-app");
        std::fs::create_dir(&path).unwrap();
        let path = path.canonicalize().unwrap();
        let store = DraftStore::new(&root.path().join("state"));
        (root, store, path)
    }
    #[tokio::test]
    async fn display_reads_do_not_wait_for_checkout_operations_or_repair_save() {
        let (_root, store, path) = fixture();
        let mut draft = store
            .create_blocking(&path, "echo test".into(), "web".into())
            .unwrap();
        draft.save_pending = true;
        store.write_locked(&draft).unwrap();
        std::fs::write(path.join("locald.toml"), draft.contents().unwrap()).unwrap();
        let original_record = std::fs::read(store.file(&path)).unwrap();
        let lock = store.operation_lock(&path).unwrap();
        let (entered_tx, entered_rx) = tokio::sync::oneshot::channel();
        let (release_tx, release_rx) = std::sync::mpsc::channel();
        let operation = tokio::task::spawn_blocking(move || {
            let _guard = lock.lock().unwrap();
            entered_tx.send(()).unwrap();
            release_rx.recv().unwrap();
        });
        entered_rx.await.unwrap();
        let reads = tokio::time::timeout(std::time::Duration::from_secs(1), async {
            (
                store.read_metadata(&path).await,
                store.unsaved_paths().await,
            )
        })
        .await;
        release_tx.send(()).unwrap();
        operation.await.unwrap();
        let (metadata, paths) = reads.expect("display cannot wait behind checkout I/O");
        let metadata = metadata.unwrap().unwrap();
        assert!(!metadata.saved);
        assert!(metadata.save_pending);
        assert_eq!(paths.unwrap(), vec![path.clone()]);
        assert_eq!(std::fs::read(store.file(&path)).unwrap(), original_record);
        assert!(
            store.read(&path).await.unwrap().unwrap().saved,
            "transactional read still recovers Save"
        );
    }

    #[tokio::test]
    async fn unrelated_draft_transaction_does_not_wait_for_a_held_checkout() {
        let (root, store, path) = fixture();
        store
            .create_blocking(&path, "echo first".into(), "web".into())
            .unwrap();
        let other = root.path().join("other");
        std::fs::create_dir(&other).unwrap();
        let other = other.canonicalize().unwrap();
        store
            .create_blocking(&other, "echo second".into(), "web".into())
            .unwrap();
        let lock = store.operation_lock(&path).unwrap();
        let (entered_tx, entered_rx) = tokio::sync::oneshot::channel();
        let (release_tx, release_rx) = std::sync::mpsc::channel();
        let operation = tokio::task::spawn_blocking(move || {
            let _guard = lock.lock().unwrap();
            entered_tx.send(()).unwrap();
            release_rx.recv().unwrap();
        });
        entered_rx.await.unwrap();
        let saved =
            tokio::time::timeout(std::time::Duration::from_secs(1), store.save(&other)).await;
        release_tx.send(()).unwrap();
        operation.await.unwrap();
        saved
            .expect("another checkout's Save remains available")
            .unwrap();
        assert!(store.read_metadata(&other).await.unwrap().unwrap().saved);
        assert!(!store.read_metadata(&path).await.unwrap().unwrap().saved);
    }

    #[test]
    fn draft_save_is_exact_and_does_not_capture_runtime_state() {
        let (_root, store, path) = fixture();
        let draft = store
            .create_blocking(&path, "pnpm dev --port \"$PORT\"".into(), "web".into())
            .unwrap();
        assert!(!path.join("locald.toml").exists());
        store.save_blocking(&path).unwrap();
        let text = std::fs::read_to_string(path.join("locald.toml")).unwrap();
        assert_eq!(text, draft.contents().unwrap());
        assert!(text.contains("$PORT"));
        assert!(!text.contains("always_on"));
        assert!(!text.contains("PATH"));
        assert!(store.read_blocking(&path).unwrap().unwrap().saved);
        store.save_blocking(&path).unwrap();
    }
    #[test]
    fn save_conflict_keeps_both_existing_file_and_draft() {
        let (_root, store, path) = fixture();
        store
            .create_blocking(&path, "echo test".into(), "web".into())
            .unwrap();
        std::fs::write(path.join("locald.toml"), "user-owned").unwrap();
        assert!(store.save_blocking(&path).is_err());
        assert_eq!(
            std::fs::read_to_string(path.join("locald.toml")).unwrap(),
            "user-owned"
        );
        assert!(!store.read_blocking(&path).unwrap().unwrap().saved);
    }
    #[test]
    fn published_save_recovers_without_changing_terminal_outcome() {
        let (_root, store, path) = fixture();
        let mut draft = store
            .create_blocking(&path, "exit 0".into(), "web".into())
            .unwrap();
        draft.save_pending = true;
        draft.terminal = Some("Finished".into());
        store.write_locked(&draft).unwrap();
        std::fs::write(path.join("locald.toml"), draft.contents().unwrap()).unwrap();
        let reopened = DraftStore::new(store.root.parent().unwrap());
        let recovered = reopened.read_blocking(&path).unwrap().unwrap();
        assert!(recovered.saved);
        assert_eq!(recovered.terminal.as_deref(), Some("Finished"));
        assert!(!recovered.save_pending);
    }
    #[test]
    fn interrupted_save_before_publication_can_be_retried() {
        let (_root, store, path) = fixture();
        let mut draft = store
            .create_blocking(&path, "echo test".into(), "web".into())
            .unwrap();
        draft.save_pending = true;
        store.write_locked(&draft).unwrap();
        store.save_blocking(&path).unwrap();
        assert!(store.read_blocking(&path).unwrap().unwrap().saved);
    }
    #[test]
    fn interrupted_save_conflict_keeps_the_draft_inspectable() {
        let (_root, store, path) = fixture();
        let mut draft = store
            .create_blocking(&path, "echo original".into(), "web".into())
            .unwrap();
        draft.save_pending = true;
        store.write_locked(&draft).unwrap();
        std::fs::write(path.join("locald.toml"), "user-owned concurrent config").unwrap();
        let recovered = store.read_blocking(&path).unwrap().unwrap();
        assert!(!recovered.saved);
        assert_eq!(recovered.contents().unwrap(), draft.contents().unwrap());
        assert!(store.save_blocking(&path).is_err());
        assert_eq!(
            std::fs::read_to_string(path.join("locald.toml")).unwrap(),
            "user-owned concurrent config"
        );
    }

    #[test]
    fn replaced_checkout_is_not_the_old_draft() {
        let (root, store, path) = fixture();
        store
            .create_blocking(&path, "echo test".into(), "web".into())
            .unwrap();
        std::fs::rename(&path, root.path().join("old-app")).unwrap();
        std::fs::create_dir(&path).unwrap();
        assert!(
            store
                .read_blocking(&path)
                .unwrap()
                .unwrap()
                .validate_identity()
                .is_err()
        );
        assert!(store.save_blocking(&path).is_err());
        assert!(!path.join("locald.toml").exists());
    }
    #[test]
    fn concurrent_save_publishes_one_complete_file() {
        let (_root, store, path) = fixture();
        let draft = store
            .create_blocking(&path, "echo 'a b'".into(), "web".into())
            .unwrap();
        std::thread::scope(|scope| {
            for _ in 0..4 {
                scope.spawn(|| store.save_blocking(&path).unwrap());
            }
        });
        assert_eq!(
            std::fs::read_to_string(path.join("locald.toml")).unwrap(),
            draft.contents().unwrap()
        );
    }

    #[test]
    fn typed_terminal_outcome_persists_and_projects_into_draft_info() {
        let (_root, store, path) = fixture();
        store
            .create_blocking(&path, "echo ok".into(), "web".into())
            .unwrap();
        store
            .set_terminal_blocking(
                &path,
                Some((
                    DraftTerminalOutcome::Succeeded,
                    "Completed without error.".into(),
                )),
            )
            .unwrap();
        let recovered = store.read_blocking(&path).unwrap().unwrap();
        assert_eq!(
            recovered.resolved_terminal_outcome(),
            Some(DraftTerminalOutcome::Succeeded)
        );
        assert_eq!(
            recovered.info().unwrap().terminal_outcome,
            Some(DraftTerminalOutcome::Succeeded)
        );
    }
}
