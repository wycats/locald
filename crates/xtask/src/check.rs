use anyhow::Result;
use std::path::PathBuf;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use xshell::{Shell, cmd};

use crate::{docs, util};

pub fn run(sh: &Shell, full: bool) -> Result<()> {
    println!("Running checks (full={})...", full);

    // Never reuse a developer's existing `check` sandbox or registrations.
    let nonce = SystemTime::now().duration_since(UNIX_EPOCH)?.as_nanos() as u64;
    let base =
        PathBuf::from(std::env::var_os("HOME").ok_or_else(|| anyhow::anyhow!("HOME not set"))?)
            .join(".local/share/locald/sandboxes");
    std::fs::create_dir_all(&base)?;
    let sandbox = (0..128_u64)
        .find_map(|offset| {
            // Keep the full control-socket path below Darwin's 104-byte limit.
            let name = format!("c{:016x}", nonce.wrapping_add(offset));
            let root = base.join(&name);
            if root
                .join("data/locald/daemon/control.sock")
                .as_os_str()
                .len()
                >= 104
            {
                return Some(Err(anyhow::anyhow!(
                    "HOME is too long for the disposable control socket"
                )));
            }
            match std::fs::create_dir(root) {
                Ok(()) => Some(Ok(name)),
                Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => None,
                Err(error) => Some(Err(error.into())),
            }
        })
        .ok_or_else(|| anyhow::anyhow!("Could not reserve a fresh check sandbox"))??;

    println!("Running rustfmt...");
    cmd!(sh, "cargo fmt --all -- --check").run()?;

    println!("Running cargo build...");
    cmd!(sh, "cargo build").run()?;

    println!("Checking CLI surface manifest is up to date...");
    let target = std::env::var_os("CARGO_TARGET_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("target"));
    let locald = sh.current_dir().join(target).join("debug/locald");
    let mut output = cmd!(sh, "{locald} __surface cli-manifest").read()?;
    if !output.ends_with('\n') {
        output.push('\n');
    }

    let expected = std::fs::read_to_string("docs/surface/cli-manifest.json")?;
    let expected_json: serde_json::Value = serde_json::from_str(&expected)?;
    let actual_json: serde_json::Value = serde_json::from_str(&output)?;
    if expected_json != actual_json {
        let tmp = sh.create_temp_dir()?;
        let tmp_path = tmp.path().join("locald-cli-manifest.json");
        util::fs::write_file(&tmp_path, &output)?;
        println!("error: docs/surface/cli-manifest.json is out of date");
        println!("note: wrote current manifest to {}", tmp_path.display());
        return Err(anyhow::anyhow!("CLI surface manifest mismatch"));
    }

    println!("Running clippy...");
    cmd!(sh, "cargo clippy -- -D warnings").run()?;

    println!("Building dashboard (CI-equivalent)...");
    cmd!(
        sh,
        "pnpm --filter locald-dashboard install --frozen-lockfile"
    )
    .env("CI", "1")
    .run()?;
    cmd!(sh, "pnpm --filter locald-dashboard build").run()?;

    println!("Running docs checks...");
    docs::verify_docs(sh)?;

    println!("Running docs build...");
    cmd!(sh, "pnpm --filter locald-docs install --frozen-lockfile")
        .env("CI", "1")
        .run()?;
    cmd!(sh, "pnpm --filter locald-docs build").run()?;

    println!("Running IPC verification...");
    let http = std::net::TcpListener::bind("127.0.0.1:0")?;
    let https = std::net::TcpListener::bind("127.0.0.1:0")?;
    let http_port = http.local_addr()?.port().to_string();
    let https_port = https.local_addr()?.port().to_string();
    drop((http, https));
    let _env_guard_http = sh.push_env("LOCALD_HTTP_PORT", &http_port);
    let _env_guard_https = sh.push_env("LOCALD_HTTPS_PORT", &https_port);

    // Start server in background
    let mut child = std::process::Command::new(&locald)
        .arg("server")
        .arg("start")
        .arg(format!("--sandbox={}", sandbox))
        .env("LOCALD_HTTP_PORT", &http_port)
        .env("LOCALD_HTTPS_PORT", &https_port)
        .spawn()?;

    // Readiness can lag process creation. Retry only against this fresh sandbox.
    let ready_deadline = Instant::now() + Duration::from_secs(30);
    let ping_result = loop {
        let ping = cmd!(sh, "{locald} ping --sandbox={sandbox}").read();
        if ping.as_ref().is_ok_and(|output| output.contains("Pong"))
            || child.try_wait()?.is_some()
            || Instant::now() >= ready_deadline
        {
            break ping;
        }
        std::thread::sleep(Duration::from_millis(100));
    };

    // Shutdown
    let _ = cmd!(sh, "{locald} server shutdown --sandbox={sandbox}").run();
    let stop_deadline = Instant::now() + Duration::from_secs(10);
    while child.try_wait()?.is_none() {
        if Instant::now() >= stop_deadline {
            // Only the directly owned disposable child may be terminated.
            child.kill()?;
            child.wait()?;
            anyhow::bail!("Disposable IPC check daemon did not stop within ten seconds");
        }
        std::thread::sleep(Duration::from_millis(25));
    }

    match ping_result {
        Ok(output) if output.contains("Pong") => println!("IPC Ping successful"),
        _ => {
            println!("IPC Ping failed");
            return Err(anyhow::anyhow!("IPC Ping failed"));
        }
    }

    println!("Running unit tests...");
    cmd!(sh, "cargo test --tests --all-features").run()?;

    if full {
        println!("Running full checks (sudo + e2e)...");
        // Ensure binaries exist
        cmd!(sh, "cargo build -p locald-cli --all-features").run()?;
        cmd!(sh, "cargo build -p locald-shim").run()?;

        // Install shim
        println!("Installing privileged shim (requires sudo)...");
        cmd!(sh, "sudo {locald} --sandbox=prepush admin setup").run()?;

        // Re-install shim (just in case)
        cmd!(sh, "sudo {locald} --sandbox=prepush admin setup").run()?;

        // Run e2e
        cmd!(sh, "cargo test -p locald-e2e --tests --all-features").run()?;
    }

    println!("All checks passed.");
    Ok(())
}
