//! Privileged capability acquisition and host readiness reporting.
//!
//! This module provides a shared, structured report used by `locald doctor` and by
//! privileged call sites to prevent readiness drift.
//!
//! ## Doctor reports
//!
//! A [`DoctorReport`] contains a list of [`Problem`] entries describing checks that
//! passed, failed, or were skipped. Problems are identified by stable IDs that use
//! dot-separated namespaces (for example: `doctor.collect`, `host.shim.present`,
//! `privileged.cgroup.root`).
//!
//! ## Privilege Acquisition Strategy
//!
//! When acquiring privileged capabilities, locald only supports the host setuid shim.
//! If a container environment is detected, locald returns a structured "unsupported"
//! report with guidance to run on the host instead.

#![allow(missing_docs)]

use crate::cert;
#[cfg(target_os = "linux")]
use crate::cgroup::CgroupRootStrategy;
#[cfg(all(target_os = "linux", feature = "experimental-containers"))]
use crate::cgroup::{cgroup_fs_root, is_root_ready};
#[cfg(target_os = "linux")]
use crate::container;
#[cfg(target_os = "linux")]
use crate::linux_trust::{self, LinuxTrustReadiness, NssTrustStatus};
use crate::shim;
#[cfg(target_os = "linux")]
use anyhow::Context;
use anyhow::Result;
use serde::{Deserialize, Serialize};
#[cfg(target_os = "linux")]
use std::io::Read;
#[cfg(target_os = "linux")]
use std::path::Path;
use std::path::PathBuf;

/// Severity level for a doctor problem.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Severity {
    Critical,
    Warning,
    Info,
}

/// Result status for a doctor problem.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Status {
    Pass,
    Fail,
    Skip,
}

/// Key-value evidence describing a diagnostic observation.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct EvidenceItem {
    pub key: String,
    pub value: String,
}

/// Strategy used to discover the cgroup root on Linux.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CgroupStrategyKind {
    Systemd,
    Direct,
}

/// Report describing how host strategy decisions were made.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StrategyReport {
    pub cgroup_root: CgroupStrategyKind,
    pub why: String,
}

/// Cleanup mode chosen after evaluating host readiness.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CleanupMode {
    Enabled,
    Degraded,
}

/// Canonical remediation keys surfaced in doctor output.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FixKey {
    /// Canonical remediation when the shim/cgroup root needs installation or repair.
    RunAdminSetup,

    /// Host policy blocks setuid helper execution (nosuid, SELinux/AppArmor, container constraints).
    HostPolicyBlocksPrivilegedHelper,

    /// Environment cannot support required privileged operations (e.g. unprivileged container).
    UnsupportedEnvironment,
}

/// Guidance for remediating a failed check.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FixAdvice {
    pub key: FixKey,
    pub summary: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub commands: Vec<String>,
}

/// A single diagnostic result reported by `locald doctor`.
///
/// Problem IDs are stable, dot-separated identifiers such as `doctor.collect`
/// or `privileged.cgroup.root`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Problem {
    pub id: String,
    pub severity: Severity,
    pub status: Status,
    pub summary: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub details: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub remediation: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub evidence: Vec<EvidenceItem>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fix: Option<FixKey>,
}

/// Aggregated doctor report for host readiness checks.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DoctorReport {
    pub strategy: StrategyReport,
    pub mode: CleanupMode,
    pub problems: Vec<Problem>,
    pub fixes: Vec<FixAdvice>,
}

impl DoctorReport {
    #[must_use]
    pub fn has_critical_failures(&self) -> bool {
        self.problems
            .iter()
            .any(|p| p.status == Status::Fail && p.severity == Severity::Critical)
    }
}

#[derive(Debug, Clone, Copy, Default)]
pub struct AcquireConfig<'a> {
    pub verbose: bool,
    pub expected_shim_version: Option<&'a str>,
    pub expected_shim_bytes: Option<&'a [u8]>,
}

impl AcquireConfig<'_> {
    #[must_use]
    pub const fn daemon_default() -> Self {
        Self {
            verbose: false,
            expected_shim_version: None,
            expected_shim_bytes: None,
        }
    }
}

#[derive(Debug, thiserror::Error)]
#[error("host is not ready for privileged operations")]
pub struct NotReady {
    pub report: DoctorReport,
}

#[derive(Debug)]
pub struct Privileged {
    shim_path: PathBuf,
    report: DoctorReport,
}

impl Privileged {
    /// Acquire a capability for privileged effects.
    ///
    /// If a container environment is detected, this returns a structured
    /// "unsupported" report with host-only guidance.
    ///
    /// # Errors
    ///
    /// Returns `NotReady` when the host is not ready for privileged operations.
    #[cfg(target_os = "linux")]
    pub fn acquire(config: AcquireConfig<'_>) -> std::result::Result<Self, NotReady> {
        if container::blocking::is_probably_container() {
            return Err(NotReady {
                report: create_container_unsupported_report(),
            });
        }

        // Strategy 2: Collect setuid report and use setuid shim
        let report = collect_report(config).unwrap_or_else(|e| DoctorReport {
            strategy: StrategyReport {
                cgroup_root: CgroupStrategyKind::Direct,
                why: format!("failed to collect report: {e}"),
            },
            mode: CleanupMode::Degraded,
            problems: vec![Problem {
                id: "doctor.collect".to_string(),
                severity: Severity::Critical,
                status: Status::Fail,
                summary: "failed to collect host readiness report".to_string(),
                details: Some(e.to_string()),
                remediation: vec![],
                evidence: vec![],
                fix: None,
            }],
            fixes: vec![],
        });

        if report.has_critical_failures() {
            return Err(NotReady { report });
        }

        // If we got here, we must have a privileged shim candidate.
        // Pick the same shim path used during report collection.
        let shim_path = report
            .problems
            .iter()
            .find_map(|p| {
                p.evidence
                    .iter()
                    .find(|e| e.key == "shim.path")
                    .map(|e| PathBuf::from(&e.value))
            })
            .or_else(|| shim::find().ok().flatten())
            .unwrap_or_else(|| PathBuf::from("locald-shim"));

        Ok(Self { shim_path, report })
    }

    /// Acquire a capability for privileged effects (non-Linux fallback).
    ///
    /// # Errors
    ///
    /// Returns `NotReady` when the host is not ready for privileged operations.
    #[cfg(not(target_os = "linux"))]
    pub fn acquire(config: AcquireConfig<'_>) -> std::result::Result<Self, NotReady> {
        let report = collect_report(config).unwrap_or_else(|e| DoctorReport {
            strategy: StrategyReport {
                cgroup_root: CgroupStrategyKind::Direct,
                why: format!("failed to collect report: {e}"),
            },
            mode: CleanupMode::Degraded,
            problems: vec![Problem {
                id: "doctor.collect".to_string(),
                severity: Severity::Critical,
                status: Status::Fail,
                summary: "failed to collect host readiness report".to_string(),
                details: Some(e.to_string()),
                remediation: vec![],
                evidence: vec![],
                fix: None,
            }],
            fixes: vec![],
        });

        if report.has_critical_failures() {
            return Err(NotReady { report });
        }

        let shim_path = shim::find()
            .ok()
            .flatten()
            .unwrap_or_else(|| PathBuf::from("locald-shim"));

        Ok(Self { shim_path, report })
    }

    #[must_use]
    pub const fn report(&self) -> &DoctorReport {
        &self.report
    }

    /// Create a tokio Command for the shim.
    pub fn tokio_command(&self) -> tokio::process::Command {
        shim::tokio_command(&self.shim_path)
    }

    /// Create a std Command for the shim.
    pub fn command(&self) -> std::process::Command {
        #[allow(clippy::disallowed_methods)]
        let mut cmd = std::process::Command::new(&self.shim_path);
        cmd.env_remove("LD_LIBRARY_PATH");
        cmd
    }
}

/// Create a report indicating locald is running inside an unsupported container environment.
#[cfg(target_os = "linux")]
fn create_container_unsupported_report() -> DoctorReport {
    DoctorReport {
        strategy: StrategyReport {
            cgroup_root: CgroupStrategyKind::Direct,
            why: "container environment detected (host-only workflow)".to_string(),
        },
        mode: CleanupMode::Degraded,
        problems: vec![Problem {
            id: "environment.container".to_string(),
            severity: Severity::Critical,
            status: Status::Fail,
            summary: "locald does not support running inside containers".to_string(),
            details: Some(
                "Run locald on the host OS. If you need the CLI inside a container, expose the host binary into the container using your container tooling.".to_string(),
            ),
            remediation: vec![
                "Run locald on the host OS".to_string(),
                "If needed, expose the host binary into your container using your container tooling".to_string(),
            ],
            evidence: vec![EvidenceItem {
                key: "container.detected".to_string(),
                value: "true".to_string(),
            }],
            fix: Some(FixKey::UnsupportedEnvironment),
        }],
        fixes: vec![FixAdvice {
            key: FixKey::UnsupportedEnvironment,
            summary: "Run locald on the host OS".to_string(),
            commands: vec![
                "locald up".to_string(),
                "# If you need CLI access inside a container:".to_string(),
                "Expose the host locald binary into the container".to_string(),
            ],
        }],
    }
}

/// Return a clean skipped readiness report for explicit Linux sandbox mode.
#[cfg(target_os = "linux")]
#[must_use]
pub fn linux_sandbox_report() -> DoctorReport {
    let entries: &[(&str, &str)] = &[
        ("shim.present", "Privileged helper presence"),
        ("shim.permissions", "Privileged helper permissions"),
        ("shim.integrity", "Privileged helper integrity"),
        ("shim.usability", "Privileged helper usability"),
        ("linux.ca.material", "Root CA material"),
        ("linux.ca.permissions", "Root CA permissions"),
        ("linux.ca.trust", "System Root CA trust"),
        ("linux.ca.nss", "Browser NSS trust"),
        #[cfg(feature = "experimental-containers")]
        ("cgroup.v2", "cgroup v2 availability"),
        #[cfg(feature = "experimental-containers")]
        ("cgroup.root_ready", "locald cgroup root"),
    ];

    let problems = entries
        .iter()
        .map(|&(id, label)| Problem {
            id: id.to_string(),
            severity: Severity::Info,
            status: Status::Skip,
            summary: format!("{label} is not required in explicit sandbox mode"),
            details: None,
            remediation: vec![],
            evidence: vec![],
            fix: None,
        })
        .collect();

    DoctorReport {
        strategy: StrategyReport {
            cgroup_root: CgroupStrategyKind::Direct,
            why: "explicit sandbox mode (host privileged setup not required)".to_string(),
        },
        mode: CleanupMode::Enabled,
        problems,
        fixes: vec![],
    }
}

/// Collect a host readiness report.
///
/// # Errors
///
/// Returns an error if required host probes fail unexpectedly.
#[cfg(target_os = "linux")]
pub fn collect_report(config: AcquireConfig<'_>) -> Result<DoctorReport> {
    if container::blocking::is_probably_container() {
        return Ok(create_container_unsupported_report());
    }

    let mut problems: Vec<Problem> = Vec::new();

    let (strategy, strategy_why) = detect_strategy();
    let strategy_report = StrategyReport {
        cgroup_root: match strategy {
            CgroupRootStrategy::Systemd => CgroupStrategyKind::Systemd,
            CgroupRootStrategy::Direct => CgroupStrategyKind::Direct,
        },
        why: strategy_why,
    };

    // Cgroup readiness is only required when experimental container/CNB
    // execution is compiled in; stable host services use process groups.
    #[cfg(feature = "experimental-containers")]
    let cgroup_ready = {
        let cgroup_root = cgroup_fs_root();
        let cgroup_v2_available = cgroup_root.join("cgroup.controllers").exists();

        if !cgroup_v2_available {
            problems.push(Problem {
                id: "cgroup.v2".to_string(),
                severity: Severity::Critical,
                status: Status::Fail,
                summary: "cgroup v2 does not appear to be available".to_string(),
                details: Some("missing /sys/fs/cgroup/cgroup.controllers".to_string()),
                remediation: vec!["locald admin setup".to_string()],
                evidence: if config.verbose {
                    vec![EvidenceItem {
                        key: "cgroup.root".to_string(),
                        value: cgroup_root.display().to_string(),
                    }]
                } else {
                    vec![]
                },
                fix: Some(FixKey::RunAdminSetup),
            });
        }

        let root_ready = is_root_ready(strategy);
        if cgroup_v2_available && !root_ready {
            let expected = match strategy {
                CgroupRootStrategy::Systemd => "/sys/fs/cgroup/locald.slice",
                CgroupRootStrategy::Direct => "/sys/fs/cgroup/locald",
            };

            problems.push(Problem {
                id: "cgroup.root_ready".to_string(),
                severity: Severity::Critical,
                status: Status::Fail,
                summary: "locald cgroup root is not established".to_string(),
                details: Some(format!("missing expected root: {expected}")),
                remediation: vec!["locald admin setup".to_string()],
                evidence: if config.verbose {
                    vec![EvidenceItem {
                        key: "cgroup.expected_root".to_string(),
                        value: expected.to_string(),
                    }]
                } else {
                    vec![]
                },
                fix: Some(FixKey::RunAdminSetup),
            });
        }

        cgroup_v2_available && root_ready
    };

    // Shim readiness
    let shim_path = shim::find()?;
    match shim_path {
        None => {
            problems.push(Problem {
                id: "shim.present".to_string(),
                severity: Severity::Critical,
                status: Status::Fail,
                summary: "privileged locald-shim not found".to_string(),
                details: Some("expected locald-shim next to the locald executable".to_string()),
                remediation: vec!["locald admin setup".to_string()],
                evidence: vec![],
                fix: Some(FixKey::RunAdminSetup),
            });
        }
        Some(path) => {
            let privileged = shim::is_privileged(&path).unwrap_or(false);
            let mut evidence = vec![EvidenceItem {
                key: "shim.path".to_string(),
                value: path.display().to_string(),
            }];

            if config.verbose
                && let Ok(meta) = std::fs::metadata(&path)
            {
                #[cfg(unix)]
                {
                    use std::os::unix::fs::MetadataExt;
                    evidence.push(EvidenceItem {
                        key: "shim.uid".to_string(),
                        value: meta.uid().to_string(),
                    });
                    evidence.push(EvidenceItem {
                        key: "shim.mode".to_string(),
                        value: format!("{:o}", meta.mode()),
                    });
                }

                #[cfg(not(unix))]
                {
                    let _ = meta;
                }
            }

            if privileged {
                // Integrity/version checks are optional based on config.
                if let Some(expected_bytes) = config.expected_shim_bytes {
                    match shim::verify_integrity(&path, expected_bytes) {
                        Ok(true) => {
                            // pass
                        }
                        Ok(false) => {
                            problems.push(Problem {
                                id: "shim.integrity".to_string(),
                                severity: Severity::Critical,
                                status: Status::Fail,
                                summary: "locald-shim does not match this locald build".to_string(),
                                details: Some(
                                    "installed shim differs from embedded shim".to_string(),
                                ),
                                remediation: vec!["locald admin setup".to_string()],
                                evidence: evidence.clone(),
                                fix: Some(FixKey::RunAdminSetup),
                            });
                        }
                        Err(e) => {
                            problems.push(Problem {
                                id: "shim.integrity".to_string(),
                                severity: Severity::Critical,
                                status: Status::Fail,
                                summary: "failed to verify locald-shim".to_string(),
                                details: Some(e.to_string()),
                                remediation: vec!["locald admin setup".to_string()],
                                evidence: evidence.clone(),
                                fix: Some(FixKey::RunAdminSetup),
                            });
                        }
                    }
                } else if let Some(expected_version) = config.expected_shim_version {
                    let detected = shim_version(&path).ok();
                    if config.verbose {
                        if let Some(v) = &detected {
                            evidence.push(EvidenceItem {
                                key: "shim.version".to_string(),
                                value: v.clone(),
                            });
                        }
                        evidence.push(EvidenceItem {
                            key: "shim.expected_version".to_string(),
                            value: expected_version.to_string(),
                        });
                    }

                    if detected.as_deref() != Some(expected_version) {
                        problems.push(Problem {
                            id: "shim.version".to_string(),
                            severity: Severity::Critical,
                            status: Status::Fail,
                            summary: "locald-shim version does not match this locald build"
                                .to_string(),
                            details: Some(format!(
                                "expected {expected_version}, got {}",
                                detected.as_deref().unwrap_or("<unknown>")
                            )),
                            remediation: vec!["locald admin setup".to_string()],
                            evidence: evidence.clone(),
                            fix: Some(FixKey::RunAdminSetup),
                        });
                    }
                }

                // Usability smoke test (non-destructive).
                match shim_self_check(&path) {
                    Ok(()) => {
                        // pass
                    }
                    Err(e) => {
                        let mut ev = evidence;
                        if config.verbose
                            && let Ok(uid) = std::env::var("SUDO_UID")
                        {
                            ev.push(EvidenceItem {
                                key: "sudo.uid".to_string(),
                                value: uid,
                            });
                        }

                        problems.push(Problem {
                            id: "shim.usability".to_string(),
                            severity: Severity::Critical,
                            status: Status::Fail,
                            summary: "locald-shim failed its usability self-check".to_string(),
                            details: Some(e.to_string()),
                            remediation: vec![],
                            evidence: ev,
                            fix: Some(FixKey::HostPolicyBlocksPrivilegedHelper),
                        });
                    }
                }
            } else {
                problems.push(Problem {
                    id: "shim.permissions".to_string(),
                    severity: Severity::Critical,
                    status: Status::Fail,
                    summary: "locald-shim is present but not configured for privileged use"
                        .to_string(),
                    details: Some("expected root ownership + setuid bit".to_string()),
                    remediation: vec!["locald admin setup".to_string()],
                    evidence: evidence.clone(),
                    fix: Some(FixKey::RunAdminSetup),
                });
            }
        }
    }

    // HTTPS Root CA readiness (material, ownership/permissions, OS trust, and browser NSS).
    // Explicit sandbox mode does not require host-global Root CA setup.
    if locald_core::storage::is_sandbox_active() {
        for (id, label) in [
            ("linux.ca.material", "Root CA material"),
            ("linux.ca.permissions", "Root CA permissions"),
            ("linux.ca.trust", "System Root CA trust"),
            ("linux.ca.nss", "Browser NSS trust"),
        ] {
            problems.push(Problem {
                id: id.to_string(),
                severity: Severity::Info,
                status: Status::Skip,
                summary: format!("{label} is not required in explicit sandbox mode"),
                details: None,
                remediation: vec![],
                evidence: vec![],
                fix: None,
            });
        }
    } else {
        check_linux_ca_readiness(&config, &mut problems);
    }

    // Optional integrations
    //
    // These checks must never block privileged acquisition. They exist to surface
    // integration availability (warn vs critical) in a way that's consistent with
    // the documented integration matrix.
    check_kvm_integration(&config, &mut problems);

    let fixes = consolidate_fixes(&problems);

    #[cfg(feature = "experimental-containers")]
    let mode = compute_linux_cleanup_mode(&problems, Some(cgroup_ready));

    #[cfg(not(feature = "experimental-containers"))]
    let mode = compute_linux_cleanup_mode(&problems, None);

    Ok(DoctorReport {
        strategy: strategy_report,
        mode,
        problems,
        fixes,
    })
}

/// Collect a host readiness report (non-Linux).
///
/// On non-Linux platforms, checks shim presence and certificate readiness.
/// Cgroups are reported as an expected skip.
///
/// # Errors
///
/// Returns an error if required host probes fail unexpectedly.
#[cfg(not(target_os = "linux"))]
pub fn collect_report(_config: AcquireConfig<'_>) -> Result<DoctorReport> {
    let mut problems: Vec<Problem> = Vec::new();

    // Cgroups are not available on non-Linux platforms — that's expected.
    problems.push(Problem {
        id: "platform.cgroups".to_string(),
        severity: Severity::Info,
        status: Status::Skip,
        summary: "cgroups not available (not Linux)".to_string(),
        details: Some(
            "Resource isolation via cgroups is Linux-only. This platform uses host-first exec services."
                .to_string(),
        ),
        remediation: vec![],
        evidence: vec![],
        fix: None,
    });

    // Check shim presence (it may still be useful for hosts-file updates on macOS).
    match shim::find() {
        Ok(Some(path)) => {
            problems.push(Problem {
                id: "host.shim.present".to_string(),
                severity: Severity::Info,
                status: Status::Pass,
                summary: "locald-shim found".to_string(),
                details: None,
                remediation: vec![],
                evidence: vec![EvidenceItem {
                    key: "shim.path".to_string(),
                    value: path.display().to_string(),
                }],
                fix: None,
            });
        }
        Ok(None) => {
            problems.push(Problem {
                id: "host.shim.present".to_string(),
                severity: Severity::Info,
                status: Status::Skip,
                summary: "locald-shim not found (optional on non-Linux)".to_string(),
                details: None,
                remediation: vec![],
                evidence: vec![],
                fix: None,
            });
        }
        Err(e) => {
            problems.push(Problem {
                id: "host.shim.present".to_string(),
                severity: Severity::Warning,
                status: Status::Fail,
                summary: format!("Error searching for shim: {e}"),
                details: None,
                remediation: vec![],
                evidence: vec![],
                fix: None,
            });
        }
    }

    // Check certificate readiness.
    match cert::get_certs_dir() {
        Ok(certs_dir) => {
            let cert_exists = certs_dir.join("rootCA.pem").exists();
            let key_exists = certs_dir.join("rootCA-key.pem").exists();
            if cert_exists && key_exists {
                problems.push(Problem {
                    id: "host.cert.root_ca".to_string(),
                    severity: Severity::Info,
                    status: Status::Pass,
                    summary: "Root CA certificate exists".to_string(),
                    details: None,
                    remediation: vec![],
                    evidence: vec![EvidenceItem {
                        key: "cert.dir".to_string(),
                        value: certs_dir.display().to_string(),
                    }],
                    fix: None,
                });
            } else {
                problems.push(Problem {
                    id: "host.cert.root_ca".to_string(),
                    severity: Severity::Warning,
                    status: Status::Fail,
                    summary: "Root CA not generated yet".to_string(),
                    details: Some(
                        "Run `locald admin setup` to generate and trust the Root CA.".to_string(),
                    ),
                    remediation: vec!["locald admin setup".to_string()],
                    evidence: vec![],
                    fix: Some(FixKey::RunAdminSetup),
                });
            }
        }
        Err(e) => {
            problems.push(Problem {
                id: "host.cert.root_ca".to_string(),
                severity: Severity::Warning,
                status: Status::Fail,
                summary: format!("Could not determine cert directory: {e}"),
                details: None,
                remediation: vec![],
                evidence: vec![],
                fix: None,
            });
        }
    }

    Ok(DoctorReport {
        strategy: StrategyReport {
            cgroup_root: CgroupStrategyKind::Direct,
            why: "non-Linux platform (host-first mode)".to_string(),
        },
        mode: CleanupMode::Enabled,
        problems,
        fixes: vec![],
    })
}

#[cfg(target_os = "linux")]
fn check_linux_ca_readiness(config: &AcquireConfig<'_>, problems: &mut Vec<Problem>) {
    let owner = match linux_trust::resolve_current_or_sudo_owner() {
        Ok(owner) => owner,
        Err(error) => {
            let detail = error.to_string();
            for (id, summary) in [
                (
                    "linux.ca.material",
                    "Root CA certificate and key are valid and matched",
                ),
                (
                    "linux.ca.permissions",
                    "Root CA ownership and permissions are exact",
                ),
                (
                    "linux.ca.trust",
                    "Root CA is trusted by the Linux system trust store",
                ),
            ] {
                problems.push(Problem {
                    id: id.to_string(),
                    severity: Severity::Critical,
                    status: Status::Fail,
                    summary: summary.to_string(),
                    details: Some(detail.clone()),
                    remediation: vec!["locald admin setup".to_string()],
                    evidence: vec![],
                    fix: Some(FixKey::RunAdminSetup),
                });
            }
            return;
        }
    };

    let certs_dir = owner.certs_dir();
    let ca_cert_path = certs_dir.join("rootCA.pem");
    let base_evidence = if config.verbose {
        vec![EvidenceItem {
            key: "certs.dir".to_string(),
            value: certs_dir.display().to_string(),
        }]
    } else {
        vec![]
    };

    let material_ok =
        check_linux_ca_material_and_permissions(&certs_dir, &owner, &base_evidence, problems);
    check_linux_ca_system_trust(&ca_cert_path, material_ok, base_evidence, problems);
    if material_ok {
        check_linux_ca_nss(&ca_cert_path, &owner, config.verbose, problems);
    }
}

#[cfg(target_os = "linux")]
fn check_linux_ca_material_and_permissions(
    certs_dir: &Path,
    owner: &linux_trust::LinuxOwner,
    base_evidence: &[EvidenceItem],
    problems: &mut Vec<Problem>,
) -> bool {
    let material_ok = match cert::validate_root_ca_material_in_dir(certs_dir) {
        Ok(_) => {
            problems.push(Problem {
                id: "linux.ca.material".to_string(),
                severity: Severity::Info,
                status: Status::Pass,
                summary: "Root CA certificate and key are valid and matched".to_string(),
                details: None,
                remediation: vec![],
                evidence: base_evidence.to_vec(),
                fix: None,
            });
            true
        }
        Err(error) => {
            problems.push(Problem {
                id: "linux.ca.material".to_string(),
                severity: Severity::Critical,
                status: Status::Fail,
                summary: "Root CA certificate and key are missing or invalid".to_string(),
                details: Some(error.to_string()),
                remediation: vec!["locald admin setup".to_string()],
                evidence: base_evidence.to_vec(),
                fix: Some(FixKey::RunAdminSetup),
            });
            false
        }
    };

    match cert::validate_root_ca_permissions_in_dir(certs_dir, owner.uid, owner.gid) {
        Ok(()) => {
            problems.push(Problem {
                id: "linux.ca.permissions".to_string(),
                severity: Severity::Info,
                status: Status::Pass,
                summary: "Root CA ownership and permissions are exact".to_string(),
                details: None,
                remediation: vec![],
                evidence: base_evidence.to_vec(),
                fix: None,
            });
        }
        Err(error) => {
            problems.push(Problem {
                id: "linux.ca.permissions".to_string(),
                severity: Severity::Critical,
                status: Status::Fail,
                summary: "Root CA ownership or permissions do not match expected user/mode"
                    .to_string(),
                details: Some(error.to_string()),
                remediation: vec!["locald admin setup".to_string()],
                evidence: base_evidence.to_vec(),
                fix: Some(FixKey::RunAdminSetup),
            });
        }
    }

    material_ok
}

#[cfg(target_os = "linux")]
fn check_linux_ca_system_trust(
    ca_cert_path: &Path,
    material_ok: bool,
    base_evidence: Vec<EvidenceItem>,
    problems: &mut Vec<Problem>,
) {
    let trust_result = if material_ok {
        linux_trust::probe_system_trust(ca_cert_path)
    } else {
        Err(anyhow::anyhow!(
            "Root CA certificate is not available to verify system trust"
        ))
    };

    match trust_result {
        Ok(LinuxTrustReadiness::Ready) => {
            problems.push(Problem {
                id: "linux.ca.trust".to_string(),
                severity: Severity::Info,
                status: Status::Pass,
                summary: "Root CA is trusted by the Linux system trust store".to_string(),
                details: None,
                remediation: vec![],
                evidence: base_evidence,
                fix: None,
            });
        }
        Ok(LinuxTrustReadiness::UnsupportedStore) => {
            problems.push(Problem {
                id: "linux.ca.trust".to_string(),
                severity: Severity::Critical,
                status: Status::Fail,
                summary: "Root CA is not trusted by the Linux system trust store".to_string(),
                details: Some(format!(
                    "No mutable distro trust store was detected and {} is not present in the system CA bundle. Add {} to your distribution's system trust configuration (for example, `security.pki.certificateFiles` on NixOS) and re-run `sudo locald admin setup`.",
                    ca_cert_path.display(),
                    ca_cert_path.display()
                )),
                remediation: vec!["locald admin setup".to_string()],
                evidence: base_evidence,
                fix: Some(FixKey::RunAdminSetup),
            });
        }
        Ok(state) => {
            problems.push(Problem {
                id: "linux.ca.trust".to_string(),
                severity: Severity::Critical,
                status: Status::Fail,
                summary: "Root CA is not trusted by the Linux system trust store".to_string(),
                details: Some(format!("Linux system trust state: {state:?}")),
                remediation: vec!["locald admin setup".to_string()],
                evidence: base_evidence,
                fix: Some(FixKey::RunAdminSetup),
            });
        }
        Err(error) => {
            problems.push(Problem {
                id: "linux.ca.trust".to_string(),
                severity: Severity::Critical,
                status: Status::Fail,
                summary: "Root CA is not trusted by the Linux system trust store".to_string(),
                details: Some(error.to_string()),
                remediation: vec!["locald admin setup".to_string()],
                evidence: base_evidence,
                fix: Some(FixKey::RunAdminSetup),
            });
        }
    }
}

#[cfg(target_os = "linux")]
fn check_linux_ca_nss(
    ca_cert_path: &Path,
    owner: &linux_trust::LinuxOwner,
    verbose: bool,
    problems: &mut Vec<Problem>,
) {
    match linux_trust::probe_user_nss(ca_cert_path, owner) {
        Ok(NssTrustStatus::NoDatabases) => {
            problems.push(Problem {
                id: "linux.ca.nss".to_string(),
                severity: Severity::Info,
                status: Status::Skip,
                summary: "No user browser NSS databases detected".to_string(),
                details: None,
                remediation: vec![],
                evidence: vec![],
                fix: None,
            });
        }
        Ok(NssTrustStatus::Ready { database_count }) => {
            problems.push(Problem {
                id: "linux.ca.nss".to_string(),
                severity: Severity::Info,
                status: Status::Pass,
                summary: format!("Root CA is trusted in {database_count} browser NSS database(s)"),
                details: None,
                remediation: vec![],
                evidence: vec![],
                fix: None,
            });
        }
        Ok(NssTrustStatus::CertutilMissing { database_count }) => {
            problems.push(Problem {
                id: "linux.ca.nss".to_string(),
                severity: Severity::Warning,
                status: Status::Fail,
                summary: format!(
                    "Found {database_count} browser NSS database(s), but certutil is not installed"
                ),
                details: Some(format!(
                    "Install certutil ({}) and re-run `sudo locald admin setup` if Chromium or Firefox warns about HTTPS.",
                    linux_trust::nss_install_hint()
                )),
                remediation: vec![],
                evidence: vec![],
                fix: None,
            });
        }
        Ok(NssTrustStatus::MissingOrMismatched {
            total_databases,
            untrusted_databases,
        }) => {
            let mut evidence = Vec::new();
            if verbose {
                for (idx, db) in untrusted_databases.iter().enumerate() {
                    evidence.push(EvidenceItem {
                        key: format!("nss.untrusted.{idx}"),
                        value: db.display().to_string(),
                    });
                }
            }
            problems.push(Problem {
                id: "linux.ca.nss".to_string(),
                severity: Severity::Warning,
                status: Status::Fail,
                summary: format!(
                    "Root CA is not trusted in {} of {total_databases} browser NSS database(s)",
                    untrusted_databases.len()
                ),
                details: Some(
                    "Re-run `sudo locald admin setup` to sync browser NSS trust.".to_string(),
                ),
                remediation: vec![],
                evidence,
                fix: None,
            });
        }
        Err(error) => {
            problems.push(Problem {
                id: "linux.ca.nss".to_string(),
                severity: Severity::Warning,
                status: Status::Fail,
                summary: "Failed to inspect browser NSS databases".to_string(),
                details: Some(error.to_string()),
                remediation: vec![],
                evidence: vec![],
                fix: None,
            });
        }
    }
}

#[cfg(target_os = "linux")]
fn check_kvm_integration(config: &AcquireConfig<'_>, problems: &mut Vec<Problem>) {
    // Keep this behind verbose to avoid adding noisy, optional platform details to the
    // default doctor output.
    if !config.verbose {
        return;
    }

    #[cfg(unix)]
    {
        let kvm = Path::new("/dev/kvm");
        match std::fs::OpenOptions::new().read(true).write(true).open(kvm) {
            Ok(_f) => {
                // available
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                problems.push(Problem {
                    id: "integration.kvm".to_string(),
                    severity: Severity::Info,
                    status: Status::Skip,
                    summary: "KVM is not available (/dev/kvm missing); VMM features disabled"
                        .to_string(),
                    details: Some(
                        "This is expected on many machines and CI runners. locald does not require KVM unless you opt into VMM-based workflows."
                            .to_string(),
                    ),
                    remediation: vec![
                        "Enable hardware virtualization in BIOS/UEFI".to_string(),
                        "Install/load KVM modules and ensure /dev/kvm exists".to_string(),
                    ],
                    evidence: vec![],
                    fix: None,
                });
            }
            Err(e) => {
                problems.push(Problem {
                    id: "integration.kvm".to_string(),
                    severity: Severity::Warning,
                    status: Status::Fail,
                    summary: "KVM is present but not usable; VMM features may fail".to_string(),
                    details: Some(e.to_string()),
                    remediation: vec![
                        "Ensure your user can access /dev/kvm (often: add to the kvm group, then log out/in)"
                            .to_string(),
                    ],
                    evidence: vec![],
                    fix: None,
                });
            }
        }
    }
}

#[cfg(target_os = "linux")]
fn consolidate_fixes(problems: &[Problem]) -> Vec<FixAdvice> {
    use std::collections::BTreeSet;

    let mut keys = BTreeSet::new();
    for p in problems {
        if p.status == Status::Fail
            && let Some(k) = p.fix
        {
            keys.insert(k);
        }
    }

    // Priority ordering: canonical fix first.
    let ordered = [
        FixKey::RunAdminSetup,
        FixKey::HostPolicyBlocksPrivilegedHelper,
        FixKey::UnsupportedEnvironment,
    ];

    let mut out = Vec::new();
    for key in ordered {
        if !keys.contains(&key) {
            continue;
        }

        match key {
            FixKey::RunAdminSetup => out.push(FixAdvice {
                key,
                summary: "Install/repair the privileged helper and host setup".to_string(),
                commands: vec!["locald admin setup".to_string()],
            }),
            FixKey::HostPolicyBlocksPrivilegedHelper => out.push(FixAdvice {
                key,
                summary: "Host policy prevents the setuid helper from working".to_string(),
                commands: vec![],
            }),
            FixKey::UnsupportedEnvironment => out.push(FixAdvice {
                key,
                summary: "This environment cannot support required privileged operations"
                    .to_string(),
                commands: vec![],
            }),
        }
    }

    out
}

#[cfg(target_os = "linux")]
fn detect_strategy() -> (CgroupRootStrategy, String) {
    let mut comm = String::new();
    if let Ok(mut file) = std::fs::File::open("/proc/1/comm") {
        let _read_result = file.read_to_string(&mut comm);
    }
    let comm = comm.trim().to_string();

    if comm == "systemd" {
        (CgroupRootStrategy::Systemd, "PID 1 is systemd".to_string())
    } else {
        (
            CgroupRootStrategy::Direct,
            format!("PID 1 is not systemd (comm={comm})"),
        )
    }
}

#[cfg(target_os = "linux")]
fn shim_version(shim_path: &Path) -> Result<String> {
    #[allow(clippy::disallowed_methods)]
    let output = std::process::Command::new(shim_path)
        .arg("--shim-version")
        .env_remove("LD_LIBRARY_PATH")
        .output()
        .with_context(|| format!("failed to execute {} --shim-version", shim_path.display()))?;

    if !output.status.success() {
        anyhow::bail!("shim --shim-version failed: {}", output.status);
    }

    let version = String::from_utf8_lossy(&output.stdout).trim().to_string();
    Ok(version)
}

#[cfg(target_os = "linux")]
fn shim_self_check(shim_path: &Path) -> Result<()> {
    #[allow(clippy::disallowed_methods)]
    let status = std::process::Command::new(shim_path)
        .arg("admin")
        .arg("self-check")
        .env_remove("LD_LIBRARY_PATH")
        .status()
        .with_context(|| format!("failed to execute {} admin self-check", shim_path.display()))?;

    if !status.success() {
        anyhow::bail!("shim self-check failed with status: {status}");
    }

    Ok(())
}

#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
fn compute_linux_cleanup_mode(problems: &[Problem], cgroup_ready: Option<bool>) -> CleanupMode {
    if let Some(cgroup_ready) = cgroup_ready {
        return if cgroup_ready {
            CleanupMode::Enabled
        } else {
            CleanupMode::Degraded
        };
    }

    if problems
        .iter()
        .any(|p| p.severity == Severity::Critical && p.status == Status::Fail)
    {
        CleanupMode::Degraded
    } else {
        CleanupMode::Enabled
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use proptest::prelude::*;

    #[test]
    fn compute_linux_cleanup_mode_handles_stable_and_container_builds() {
        let warning = failing_problem("linux.ca.nss", Severity::Warning, None);
        let critical = failing_problem(
            "linux.ca.trust",
            Severity::Critical,
            Some(FixKey::RunAdminSetup),
        );

        assert_eq!(compute_linux_cleanup_mode(&[], None), CleanupMode::Enabled);
        assert_eq!(
            compute_linux_cleanup_mode(std::slice::from_ref(&warning), None),
            CleanupMode::Enabled
        );
        assert_eq!(
            compute_linux_cleanup_mode(&[warning, critical], None),
            CleanupMode::Degraded
        );
        assert_eq!(
            compute_linux_cleanup_mode(&[], Some(false)),
            CleanupMode::Degraded
        );
        assert_eq!(
            compute_linux_cleanup_mode(&[], Some(true)),
            CleanupMode::Enabled
        );
    }

    fn failing_problem(id: &str, severity: Severity, fix: Option<FixKey>) -> Problem {
        Problem {
            id: id.to_string(),
            severity,
            status: Status::Fail,
            summary: "x".to_string(),
            details: None,
            remediation: vec![],
            evidence: vec![],
            fix,
        }
    }

    #[test]
    fn report_detects_critical_failures() {
        let report = DoctorReport {
            strategy: StrategyReport {
                cgroup_root: CgroupStrategyKind::Direct,
                why: "x".to_string(),
            },
            mode: CleanupMode::Degraded,
            problems: vec![failing_problem(
                "shim.present",
                Severity::Critical,
                Some(FixKey::RunAdminSetup),
            )],
            fixes: vec![],
        };

        assert!(report.has_critical_failures());
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn consolidate_fixes_dedupes_and_orders() {
        let problems = vec![
            failing_problem(
                "shim.permissions",
                Severity::Critical,
                Some(FixKey::RunAdminSetup),
            ),
            failing_problem(
                "cgroup.root_ready",
                Severity::Critical,
                Some(FixKey::RunAdminSetup),
            ),
            failing_problem(
                "shim.usability",
                Severity::Critical,
                Some(FixKey::HostPolicyBlocksPrivilegedHelper),
            ),
        ];

        let fixes = consolidate_fixes(&problems);
        assert_eq!(fixes.len(), 2);
        assert_eq!(fixes[0].key, FixKey::RunAdminSetup);
        assert_eq!(fixes[1].key, FixKey::HostPolicyBlocksPrivilegedHelper);
    }

    #[test]
    fn json_roundtrip_preserves_fields() {
        let report = DoctorReport {
            strategy: StrategyReport {
                cgroup_root: CgroupStrategyKind::Direct,
                why: "PID 1 is not systemd".to_string(),
            },
            mode: CleanupMode::Degraded,
            problems: vec![Problem {
                id: "shim.present".to_string(),
                severity: Severity::Critical,
                status: Status::Fail,
                summary: "privileged locald-shim not found".to_string(),
                details: None,
                remediation: vec!["locald admin setup".to_string()],
                evidence: vec![],
                fix: Some(FixKey::RunAdminSetup),
            }],
            fixes: vec![FixAdvice {
                key: FixKey::RunAdminSetup,
                summary: "Install/repair the privileged helper and host setup".to_string(),
                commands: vec!["locald admin setup".to_string()],
            }],
        };

        let json = serde_json::to_value(&report);
        assert!(json.is_ok());
        let Ok(json) = json else { return };
        // Minimal schema assertions (avoid brittle snapshots).
        assert!(json.get("strategy").is_some());
        assert!(json.get("mode").is_some());
        assert!(json.get("problems").is_some());
        assert!(json.get("fixes").is_some());

        let roundtrip = serde_json::from_value::<DoctorReport>(json);
        assert!(roundtrip.is_ok());
        let Ok(roundtrip) = roundtrip else { return };
        assert_eq!(roundtrip.strategy.cgroup_root, report.strategy.cgroup_root);
        assert_eq!(roundtrip.mode, report.mode);
        assert_eq!(roundtrip.problems.len(), 1);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn kvm_integration_is_quiet_when_not_verbose() {
        let mut problems = Vec::new();
        check_kvm_integration(&AcquireConfig::daemon_default(), &mut problems);
        assert!(problems.is_empty());
    }

    fn arb_fix_key() -> impl Strategy<Value = FixKey> {
        prop_oneof![
            Just(FixKey::RunAdminSetup),
            Just(FixKey::HostPolicyBlocksPrivilegedHelper),
            Just(FixKey::UnsupportedEnvironment),
        ]
    }

    fn arb_severity() -> impl Strategy<Value = Severity> {
        prop_oneof![
            Just(Severity::Critical),
            Just(Severity::Warning),
            Just(Severity::Info)
        ]
    }

    fn arb_status() -> impl Strategy<Value = Status> {
        prop_oneof![Just(Status::Pass), Just(Status::Fail), Just(Status::Skip)]
    }

    fn arb_small_string() -> impl Strategy<Value = String> {
        // Keep inputs small and printable to reduce shrink noise.
        proptest::collection::vec(proptest::char::range(' ', '~'), 0..40)
            .prop_map(|chars| chars.into_iter().collect())
    }

    fn arb_evidence_item() -> impl Strategy<Value = EvidenceItem> {
        (arb_small_string(), arb_small_string())
            .prop_map(|(key, value)| EvidenceItem { key, value })
    }

    fn arb_problem() -> impl Strategy<Value = Problem> {
        (
            arb_small_string(),
            arb_severity(),
            arb_status(),
            arb_small_string(),
            proptest::option::of(arb_small_string()),
            proptest::collection::vec(arb_small_string(), 0..5),
            proptest::collection::vec(arb_evidence_item(), 0..5),
            proptest::option::of(arb_fix_key()),
        )
            .prop_map(
                |(id, severity, status, summary, details, remediation, evidence, fix)| Problem {
                    id,
                    severity,
                    status,
                    summary,
                    details,
                    remediation,
                    evidence,
                    fix,
                },
            )
    }

    fn arb_strategy_report() -> impl Strategy<Value = StrategyReport> {
        (
            prop_oneof![
                Just(CgroupStrategyKind::Systemd),
                Just(CgroupStrategyKind::Direct)
            ],
            arb_small_string(),
        )
            .prop_map(|(cgroup_root, why)| StrategyReport { cgroup_root, why })
    }

    fn arb_cleanup_mode() -> impl Strategy<Value = CleanupMode> {
        prop_oneof![Just(CleanupMode::Enabled), Just(CleanupMode::Degraded)]
    }

    fn arb_fix_advice() -> impl Strategy<Value = FixAdvice> {
        (
            arb_fix_key(),
            arb_small_string(),
            proptest::collection::vec(arb_small_string(), 0..4),
        )
            .prop_map(|(key, summary, commands)| FixAdvice {
                key,
                summary,
                commands,
            })
    }

    fn arb_report() -> impl Strategy<Value = DoctorReport> {
        (
            arb_strategy_report(),
            arb_cleanup_mode(),
            proptest::collection::vec(arb_problem(), 0..80),
            proptest::collection::vec(arb_fix_advice(), 0..10),
        )
            .prop_map(|(strategy, mode, problems, fixes)| DoctorReport {
                strategy,
                mode,
                problems,
                fixes,
            })
    }

    #[cfg(target_os = "linux")]
    proptest! {
        #[test]
        fn consolidate_fixes_is_deduped_and_prioritized(keys in proptest::collection::vec(arb_fix_key(), 0..30)) {
            let problems: Vec<Problem> = keys.into_iter().enumerate().map(|(i, k)| Problem {
                id: format!("p{i}"),
                severity: Severity::Critical,
                status: Status::Fail,
                summary: "x".to_string(),
                details: None,
                remediation: vec![],
                evidence: vec![],
                fix: Some(k),
            }).collect();

            let fixes = consolidate_fixes(&problems);

            // No duplicates.
            let mut seen = std::collections::BTreeSet::new();
            for f in &fixes {
                prop_assert!(seen.insert(f.key));
            }

            // Sorted by our explicit priority ordering.
            let priority = |k: FixKey| match k {
                FixKey::RunAdminSetup => 0u8,
                FixKey::HostPolicyBlocksPrivilegedHelper => 1u8,
                FixKey::UnsupportedEnvironment => 2u8,
            };
            for w in fixes.windows(2) {
                prop_assert!(priority(w[0].key) <= priority(w[1].key));
            }
        }

        #[test]
        fn has_critical_failures_matches_predicate(
            triples in proptest::collection::vec((arb_severity(), arb_status(), proptest::option::of(arb_fix_key())), 0..200)
        ) {
            let problems: Vec<Problem> = triples
                .into_iter()
                .enumerate()
                .map(|(i, (severity, status, fix))| Problem {
                    id: format!("p{i}"),
                    severity,
                    status,
                    summary: "x".to_string(),
                    details: None,
                    remediation: vec![],
                    evidence: vec![],
                    fix,
                })
                .collect();

            let expected = problems
                .iter()
                .any(|p| p.severity == Severity::Critical && p.status == Status::Fail);

            let report = DoctorReport {
                strategy: StrategyReport {
                    cgroup_root: CgroupStrategyKind::Direct,
                    why: "x".to_string(),
                },
                mode: CleanupMode::Degraded,
                problems,
                fixes: vec![],
            };

            prop_assert_eq!(report.has_critical_failures(), expected);
        }

        #[test]
        fn consolidate_fixes_never_invents_advice(
            triples in proptest::collection::vec((arb_status(), proptest::option::of(arb_fix_key())), 0..200)
        ) {
            let problems: Vec<Problem> = triples
                .into_iter()
                .enumerate()
                .map(|(i, (status, fix))| Problem {
                    id: format!("p{i}"),
                    severity: Severity::Critical,
                    status,
                    summary: "x".to_string(),
                    details: None,
                    remediation: vec![],
                    evidence: vec![],
                    fix,
                })
                .collect();

            let failing_fix_keys: std::collections::BTreeSet<FixKey> = problems
                .iter()
                .filter(|p| p.status == Status::Fail)
                .filter_map(|p| p.fix)
                .collect();

            let fixes = consolidate_fixes(&problems);
            for fix in fixes {
                prop_assert!(failing_fix_keys.contains(&fix.key));
            }
        }

        #[test]
        fn consolidate_fixes_is_complete_over_failing_fix_keys(
            triples in proptest::collection::vec((arb_status(), proptest::option::of(arb_fix_key())), 0..200)
        ) {
            let problems: Vec<Problem> = triples
                .into_iter()
                .enumerate()
                .map(|(i, (status, fix))| Problem {
                    id: format!("p{i}"),
                    severity: Severity::Critical,
                    status,
                    summary: "x".to_string(),
                    details: None,
                    remediation: vec![],
                    evidence: vec![],
                    fix,
                })
                .collect();

            let failing_fix_keys: std::collections::BTreeSet<FixKey> = problems
                .iter()
                .filter(|p| p.status == Status::Fail)
                .filter_map(|p| p.fix)
                .collect();

            let fixes = consolidate_fixes(&problems);
            let fix_keys: std::collections::BTreeSet<FixKey> = fixes.iter().map(|f| f.key).collect();

            // Precedence-not-subsumption semantics: consolidation is lossless over failing fix keys.
            prop_assert_eq!(fix_keys, failing_fix_keys);
        }

        #[test]
        fn consolidate_fixes_is_monotone_under_added_failures(
            base in proptest::collection::vec((arb_status(), proptest::option::of(arb_fix_key())), 0..200),
            extra in proptest::collection::vec((arb_status(), proptest::option::of(arb_fix_key())), 0..200)
        ) {
            let base_problems: Vec<Problem> = base
                .into_iter()
                .enumerate()
                .map(|(i, (status, fix))| Problem {
                    id: format!("base{i}"),
                    severity: Severity::Critical,
                    status,
                    summary: "x".to_string(),
                    details: None,
                    remediation: vec![],
                    evidence: vec![],
                    fix,
                })
                .collect();

            let mut combined = base_problems.clone();
            combined.extend(
                extra
                    .into_iter()
                    .enumerate()
                    .map(|(i, (status, fix))| Problem {
                        id: format!("extra{i}"),
                        severity: Severity::Critical,
                        status,
                        summary: "x".to_string(),
                        details: None,
                        remediation: vec![],
                        evidence: vec![],
                        fix,
                    }),
            );

            let base_fix_keys: std::collections::BTreeSet<FixKey> =
                consolidate_fixes(&base_problems).iter().map(|f| f.key).collect();
            let combined_fix_keys: std::collections::BTreeSet<FixKey> =
                consolidate_fixes(&combined).iter().map(|f| f.key).collect();

            // Adding more failing problems must not cause previously-required fix keys to disappear.
            prop_assert!(base_fix_keys.is_subset(&combined_fix_keys));
        }

        #[test]
        fn json_roundtrip_preserves_report_meaning(report in arb_report()) {
            let before_has_critical_failures = report.has_critical_failures();
            let before_failing_problem_fix_keys: std::collections::BTreeSet<FixKey> = report
                .problems
                .iter()
                .filter(|p| p.status == Status::Fail)
                .filter_map(|p| p.fix)
                .collect();
            let before_fix_advice_keys: std::collections::BTreeSet<FixKey> =
                report.fixes.iter().map(|f| f.key).collect();

            let json = serde_json::to_value(&report)
                .map_err(|e| proptest::test_runner::TestCaseError::fail(format!("serialize: {e}")))?;
            let roundtrip: DoctorReport = serde_json::from_value(json)
                .map_err(|e| proptest::test_runner::TestCaseError::fail(format!("deserialize: {e}")))?;

            prop_assert_eq!(roundtrip.has_critical_failures(), before_has_critical_failures);

            let after_failing_problem_fix_keys: std::collections::BTreeSet<FixKey> = roundtrip
                .problems
                .iter()
                .filter(|p| p.status == Status::Fail)
                .filter_map(|p| p.fix)
                .collect();
            let after_fix_advice_keys: std::collections::BTreeSet<FixKey> =
                roundtrip.fixes.iter().map(|f| f.key).collect();

            prop_assert_eq!(after_failing_problem_fix_keys, before_failing_problem_fix_keys);
            prop_assert_eq!(after_fix_advice_keys, before_fix_advice_keys);
        }

        #[test]
        fn run_admin_setup_fix_commands_are_canonical_and_dominant(
            triples in proptest::collection::vec((arb_status(), proptest::option::of(arb_fix_key())), 0..200)
        ) {
            let problems: Vec<Problem> = triples
                .into_iter()
                .enumerate()
                .map(|(i, (status, fix))| Problem {
                    id: format!("p{i}"),
                    severity: Severity::Critical,
                    status,
                    summary: "x".to_string(),
                    details: None,
                    remediation: vec![],
                    evidence: vec![],
                    fix,
                })
                .collect();

            let has_failing_admin_setup = problems
                .iter()
                .any(|p| p.status == Status::Fail && p.fix == Some(FixKey::RunAdminSetup));

            let fixes = consolidate_fixes(&problems);

            if has_failing_admin_setup {
                prop_assert!(!fixes.is_empty());
                prop_assert_eq!(fixes[0].key, FixKey::RunAdminSetup);

                let Some(admin) = fixes.iter().find(|f| f.key == FixKey::RunAdminSetup) else {
                    return Err(proptest::test_runner::TestCaseError::fail(
                        "RunAdminSetup fix must be present when key is present",
                    ));
                };

                prop_assert_eq!(admin.commands.len(), 1);
                prop_assert_eq!(admin.commands[0].as_str(), "locald admin setup");
            } else {
                prop_assert!(fixes.iter().all(|f| f.key != FixKey::RunAdminSetup));
            }
        }
    }
}
