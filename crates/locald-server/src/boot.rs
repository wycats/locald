mod catalog_lock;
mod lifecycle;
mod listeners;
mod policy;
mod recovery;
#[cfg(test)]
mod tests;

use std::sync::Arc;

use anyhow::{Context, Result};
use tracing_subscriber::prelude::*;

use self::catalog_lock::{CatalogWriterLock, take_inherited_catalog_writer_lock_fd};
use crate::logging;

#[derive(Debug, Clone, Copy)]
pub enum ShutdownReason {
    Stop,
    Restart,
}

/// Establish ownership and Stop before performing the caller's installation checks.
#[allow(clippy::disallowed_methods)]
pub fn run_with_preflight(
    version: String,
    preflight: impl FnOnce() -> Result<()> + Send + 'static,
) -> Result<()> {
    run_with_runtime(version, preflight, || {
        let crypto = locald_utils::startup::Timing::begin("startup.crypto_provider");
        let _ = rustls::crypto::ring::default_provider().install_default();
        crypto.complete();
        locald_utils::startup::measure("startup.runtime", || {
            tokio::runtime::Builder::new_multi_thread()
                .enable_all()
                .build()
                .map_err(Into::into)
        })
    })
}

/// Keep the launch supervisor in charge until synchronous runtime construction
/// is done. Binding daemon control transfers Stop responsibility to the runtime.
#[allow(clippy::disallowed_methods)]
fn run_with_runtime(
    version: String,
    preflight: impl FnOnce() -> Result<()> + Send + 'static,
    make_runtime: impl FnOnce() -> Result<tokio::runtime::Runtime>,
) -> Result<()> {
    let inherited_catalog_writer_lock_fd = take_inherited_catalog_writer_lock_fd()?;
    // The old image made this descriptor inheritable for exec. Secure it before
    // runtime threads or installation checks can spawn any helper child.
    let inherited_catalog_writer_lock = inherited_catalog_writer_lock_fd
        .map(|descriptor| CatalogWriterLock::acquire(Some(descriptor)))
        .transpose()?;
    let inherited_lease = std::env::var_os(locald_utils::daemon::LEASE_FD_ENV).is_some();

    // A reserved launch validates its inherited lease below. An application
    // socket probe must not delay entry into its independent control boundary.
    if !inherited_lease && is_already_running() {
        println!("locald is already running.");
        return Ok(());
    }

    // Initialize logging
    let (log_tx, _) = tokio::sync::broadcast::channel(100);

    let broadcast_layer = logging::BroadcastLayer {
        sender: log_tx.clone(),
    };
    let fmt_layer = tracing_subscriber::fmt::layer();
    let env_filter = default_env_filter();

    let _ = tracing_subscriber::registry()
        .with(env_filter)
        .with(fmt_layer)
        .with(broadcast_layer)
        .try_init();

    // Log ownership and control attachment before installation checks can block.
    let lease = locald_utils::startup::measure("startup.adopt_lease", || {
        locald_utils::daemon::Lease::enter(&locald_core::storage::data_dir())
    })?;
    // Before control handoff, the supervisor can terminate and reap a candidate
    // stuck here. No services or startup workers exist yet.
    let runtime = make_runtime()?;
    let control = Arc::new(locald_utils::startup::measure(
        "startup.bind_control",
        || locald_utils::daemon::Control::bind(lease),
    )?);

    let handle = control.handle();
    #[allow(clippy::redundant_clone)] // Keep control alive until runtime shutdown.
    let startup_control = control.clone();
    let mut startup = runtime.spawn(async move {
        let progress = startup_control.handle();
        progress.stage("checking installation");
        tokio::task::spawn_blocking(move || {
            locald_utils::startup::measure("startup.installation_preflight", preflight)
        })
        .await
        .context("installation preflight task failed")??;
        progress.stage("acquiring project catalog");
        let catalog_writer_lock = locald_utils::startup::measure("startup.catalog_lock", || {
            inherited_catalog_writer_lock.map_or_else(|| CatalogWriterLock::acquire(None), Ok)
        })?;
        Box::pin(lifecycle::async_main(
            version,
            log_tx,
            catalog_writer_lock,
            startup_control,
        ))
        .await
    });
    let result = runtime.block_on(async {
        let mut terminate =
            tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())?;
        tokio::select! {
            result = &mut startup => return result.context("daemon runtime task failed")?,
            () = handle.stopped() => {},
            _ = terminate.recv() => handle.request_stop(),
            _ = tokio::signal::ctrl_c() => handle.request_stop(),
        }
        if handle.activated() {
            // Services can now exist: use the same managed shutdown as IPC.
            startup.await.context("daemon shutdown task failed")?
        } else {
            // Stop is latched against begin_activation. No project child can
            // start after this point, even if a blocked native call returns.
            startup.abort();
            Ok(())
        }
    });
    // A stuck native helper's spawn_blocking cleanup must not prevent an
    // explicit pre-readiness Stop from releasing this process. No service
    // activation is allowed on that path; serving shutdown is awaited above.
    runtime.shutdown_timeout(std::time::Duration::from_millis(250));
    result
}

fn is_already_running() -> bool {
    // Try to connect to the socket to see if a server is listening.
    locald_utils::ipc::socket_path().is_ok_and(|path| {
        locald_utils::ipc::connect_before(
            &path,
            std::time::Instant::now() + std::time::Duration::from_millis(500),
        )
        .is_ok()
    })
}

/// Default daemon tracing filter: keep `locald` and `locald_startup` at `info`
/// while suppressing noisy third-party `TRACE`/`DEBUG` events (`mio`, `hyper`,
/// `tower_http`, `rustls`) unless `RUST_LOG` explicitly overrides it.
fn default_env_filter() -> tracing_subscriber::EnvFilter {
    tracing_subscriber::EnvFilter::try_from_default_env()
        .unwrap_or_else(|_| build_default_env_filter())
}

fn build_default_env_filter() -> tracing_subscriber::EnvFilter {
    tracing_subscriber::EnvFilter::new("info,mio=warn,hyper=warn,hyper_util=warn,rustls=warn")
}
