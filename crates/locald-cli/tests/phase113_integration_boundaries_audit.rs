//! Phase 113: Integration Boundaries Audit.

use std::process::Command;

#[test]
#[cfg(all(target_os = "linux", feature = "experimental-cnb"))]
fn phase113_doctor_mentions_buildpacks_cnb_optional_integration() {
    // Goal: on nightly builds with experimental-cnb, `locald doctor` should
    // surface Buildpacks/CNB support and its dependency on the privileged shim.
    let mut cmd = Command::new(assert_cmd::cargo::cargo_bin!("locald"));
    cmd.arg("doctor");

    let output = cmd.output().expect("failed to run locald doctor");
    let stdout = String::from_utf8_lossy(&output.stdout);

    assert!(
        stdout.contains("Buildpacks") || stdout.contains("CNB"),
        "Expected doctor output to mention Buildpacks/CNB, but got:\n{stdout}"
    );
    assert!(
        stdout.contains("locald-shim")
            || stdout.contains("admin setup")
            || stdout.contains("privileged"),
        "Expected doctor output to explain the privileged shim dependency for Buildpacks/CNB, but got:\n{stdout}"
    );
}

#[test]
#[cfg(all(target_os = "linux", not(feature = "experimental-cnb")))]
fn stable_doctor_omits_experimental_cnb_and_retired_kvm_probes() {
    let mut cmd = Command::new(assert_cmd::cargo::cargo_bin!("locald"));
    cmd.arg("doctor");

    let output = cmd.output().expect("failed to run locald doctor");
    let stdout = String::from_utf8_lossy(&output.stdout);

    assert!(
        !stdout.contains("Buildpacks (CNB)"),
        "Stable doctor must not advertise experimental CNB:\n{stdout}"
    );
    assert!(
        !stdout.contains("Virtualization (KVM)"),
        "Doctor must not probe retired KVM/VMM:\n{stdout}"
    );
}

#[test]
fn phase113_doctor_consolidates_privileged_repair_into_admin_setup() {
    let mut cmd = Command::new(assert_cmd::cargo::cargo_bin!("locald"));
    cmd.arg("doctor");

    let output = cmd.output().expect("failed to run locald doctor");
    let stdout = String::from_utf8_lossy(&output.stdout);

    if !stdout.contains("Suggested next steps:") {
        return;
    }

    let setup_command = if cfg!(target_os = "macos") {
        "sudo locald admin setup"
    } else {
        "locald admin setup"
    };
    assert!(
        stdout.contains(setup_command),
        "Expected doctor output to recommend {setup_command}, but got:\n{stdout}"
    );
    assert!(
        !output.status.success(),
        "Expected doctor to exit nonzero while privileged repair is required, but got:\n{stdout}"
    );

    assert!(
        !stdout.contains("\n  Fix:\n"),
        "Expected doctor output to avoid per-problem Fix blocks (fixes should be consolidated), but got:\n{stdout}"
    );
}
