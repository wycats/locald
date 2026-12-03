//! Read-only, timed macOS HTTPS verification for startup investigations.
//!
//! Pass the existing rootCA.pem explicitly. This never runs setup or repairs
//! trust. The verifier creates and removes its own private temporary inputs.
//! Run it under an external deadline: its internal timeout begins only after OS
//! process creation returns.

#[cfg(target_os = "macos")]
fn main() -> anyhow::Result<()> {
    let mut arguments = std::env::args_os().skip(1);
    let certificate = arguments
        .next()
        .ok_or_else(|| anyhow::anyhow!("pass rootCA.pem"))?;
    anyhow::ensure!(
        arguments.next().is_none(),
        "expected exactly one certificate path"
    );
    tracing_subscriber::fmt().with_ansi(false).init();
    anyhow::ensure!(
        locald_utils::cert::is_ca_path_trusted(std::path::Path::new(&certificate)),
        "effective HTTPS verification failed; trust was not changed"
    );
    Ok(())
}

#[cfg(not(target_os = "macos"))]
fn main() -> anyhow::Result<()> {
    anyhow::bail!("this probe uses the macOS certificate verifier")
}
