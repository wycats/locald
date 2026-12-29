use anyhow::Result;

pub fn run() -> Result<()> {
    #[cfg(target_os = "macos")]
    {
        crate::macos::run_setup()
    }

    #[cfg(target_os = "linux")]
    {
        crate::handlers::run_admin_setup().map_err(|error| anyhow::anyhow!("{error}"))
    }

    #[cfg(not(any(target_os = "macos", target_os = "linux")))]
    {
        anyhow::bail!("HTTPS trust setup is not yet supported on this platform.")
    }
}
