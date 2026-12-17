use crossterm::style::Stylize;
use miette::Report;
use std::fmt::Write;
use std::io::Write as _;
use std::path::PathBuf;

use crate::hints;

fn shim_setup_advice(err: &Report) -> Option<String> {
    // Heuristic matching: these errors commonly come from `locald_utils::shim`.
    // We want to print a clear stderr hint even when we also write a crash log.
    const NEEDS_SETUP_MARKERS: [&str; 3] = [
        "locald-shim is not installed or not setuid root",
        "Privileged locald-shim not found",
        "Privileged locald-shim is not configured",
    ];

    let rendered = format!("{:?}", err);
    let msg = err.to_string();
    let matches_marker = NEEDS_SETUP_MARKERS
        .iter()
        .any(|marker| msg.contains(marker) || rendered.contains(marker));

    if !matches_marker {
        return None;
    }

    let cmd = hints::admin_setup_command_for_current_exe();
    Some(format!(
        "locald-shim needs to be installed and setuid root. Run: `{}`",
        cmd
    ))
}

pub fn handle_crash(err: Report) {
    // 1. Capture context
    let timestamp = chrono::Local::now().format("%Y%m%d-%H%M%S");
    let crash_filename = format!("crash-{}.log", timestamp);

    // Determine crash dir
    let crash_dir = get_crash_dir();
    let crash_path = crash_dir.join(&crash_filename);

    // 2. Prepare crash report
    let mut report = String::new();
    let _ = writeln!(report, "Timestamp: {}", chrono::Local::now().to_rfc3339());
    let _ = writeln!(report, "Version: {}", env!("CARGO_PKG_VERSION"));
    let _ = writeln!(report, "Args: {:?}", std::env::args().collect::<Vec<_>>());
    let _ = writeln!(report, "Environment:");
    for (key, value) in std::env::vars() {
        if key.starts_with("LOCALD_") || key == "PATH" || key == "SHELL" || key == "TERM" {
            let _ = writeln!(report, "  {}={}", key, value);
        }
    }
    let _ = writeln!(report, "\nError:");
    let _ = writeln!(report, "{:?}", err); // Debug format includes stack trace if RUST_BACKTRACE is set

    // 3. Write to file (ignoring broken-pipe stderr errors so crash reporting never panics)
    let mut stderr = std::io::stderr().lock();
    if let Err(e) = write_crash_file(&crash_path, &report) {
        // Fallback: Nuclear Option
        let _ = writeln!(stderr, "{:?}", err);
        let _ = writeln!(stderr);
        let _ = writeln!(stderr, "{}", "✖ An unexpected error occurred.".red().bold());
        let _ = writeln!(stderr, "{}", "✖ Failed to write crash log.".red());
        let _ = writeln!(stderr, "Details:\n{}", report);
        let _ = writeln!(stderr, "Original Error writing log: {}", e);
    } else {
        prune_old_crash_files(&crash_dir, &crash_path, MAX_RETAINED_CRASH_LOGS);
        // Respectful Notification
        let _ = writeln!(stderr, "{:?}", err);
        let _ = writeln!(stderr);
        let _ = writeln!(stderr, "{}", "✖ An unexpected error occurred.".red().bold());
        if let Some(advice) = shim_setup_advice(&err) {
            let _ = writeln!(stderr, "  {}", advice.yellow());
        }
        let _ = writeln!(
            stderr,
            "  Details written to: {}",
            crash_path.display().to_string().bold()
        );
    }

    std::process::exit(1);
}

fn get_crash_dir() -> PathBuf {
    // Try project state dir if locald.toml exists
    if let Ok(cwd) = std::env::current_dir() {
        if cwd.join("locald.toml").exists() {
            return locald_utils::project::get_state_dir(&cwd).join("crashes");
        }
    }

    // Fallback to global
    if locald_core::storage::is_sandbox_active() {
        return locald_core::storage::data_dir().join("crashes");
    }
    if let Some(base) = directories::BaseDirs::new() {
        return base.data_local_dir().join("locald").join("crashes");
    }

    // Fallback to tmp
    PathBuf::from("/tmp/locald-crashes")
}

const MAX_RETAINED_CRASH_LOGS: usize = 50;

fn write_crash_file(path: &std::path::Path, content: &str) -> std::io::Result<()> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    std::fs::write(path, content)?;
    Ok(())
}

fn prune_old_crash_files(dir: &std::path::Path, keep_path: &std::path::Path, max_retained: usize) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    let mut others: Vec<(std::time::SystemTime, PathBuf)> = Vec::new();
    for entry in entries.flatten() {
        let path = entry.path();
        if path == keep_path {
            continue;
        }
        let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
            continue;
        };
        if !(name.starts_with("crash-")
            && path
                .extension()
                .is_some_and(|ext| ext.eq_ignore_ascii_case("log")))
        {
            continue;
        }
        let modified = entry
            .metadata()
            .and_then(|m| m.modified())
            .unwrap_or(std::time::UNIX_EPOCH);
        others.push((modified, path));
    }

    let keep_others = max_retained.saturating_sub(1);
    if others.len() <= keep_others {
        return;
    }

    others.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| b.1.cmp(&a.1)));
    for (_, stale) in others.into_iter().skip(keep_others) {
        drop(std::fs::remove_file(stale));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{Duration, SystemTime};

    #[test]
    fn prune_old_crash_files_keeps_newest_and_preserves_other_files() {
        let dir = tempfile::tempdir().unwrap();
        let keep = dir.path().join("crash-20261217-101010.log");
        std::fs::write(&keep, b"latest").unwrap();

        let note = dir.path().join("README.txt");
        std::fs::write(&note, b"keep").unwrap();

        let base = SystemTime::UNIX_EPOCH + Duration::from_secs(1_700_000_000);
        for i in 0..6u64 {
            let path = dir.path().join(format!("crash-20261217-00000{i}.log"));
            std::fs::write(&path, format!("crash-{i}")).unwrap();
            let file = std::fs::OpenOptions::new().write(true).open(&path).unwrap();
            file.set_modified(base + Duration::from_secs(i * 10))
                .unwrap();
        }

        prune_old_crash_files(dir.path(), &keep, 3);

        assert!(keep.exists());
        assert!(note.exists());
        let mut remaining: Vec<String> = std::fs::read_dir(dir.path())
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .filter(|name| name.starts_with("crash-"))
            .collect();
        remaining.sort();
        assert_eq!(
            remaining,
            vec![
                "crash-20261217-000004.log",
                "crash-20261217-000005.log",
                "crash-20261217-101010.log",
            ]
        );
    }
}
