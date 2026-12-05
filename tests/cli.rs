//! Integration tests for the `elgato4k-linux` CLI binary.
//!
//! These tests exercise the compiled binary via `std::process::Command`.
//! They do **not** require an Elgato device to be connected — only the
//! help/usage paths can be tested without hardware.

use std::process::Command;

/// Helper: run the binary with the given args.
fn run(args: &[&str]) -> std::process::Output {
    Command::new(env!("CARGO_BIN_EXE_elgato4k-linux"))
        .args(args)
        .output()
        .expect("failed to execute binary")
}

// ── Help / usage ──────────────────────────────────────────────────────

#[test]
fn no_args_shows_usage() {
    let out = run(&[]);
    assert!(out.status.success());
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(stdout.contains("USAGE:"), "expected usage text");
    assert!(stdout.contains("--status"), "expected --status in help");
}

#[test]
fn help_flag_shows_usage() {
    let out = run(&["--help"]);
    assert!(out.status.success());
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(stdout.contains("USAGE:"));
    assert!(stdout.contains("EXAMPLES:"));
}

#[test]
fn short_help_flag_shows_usage() {
    let out = run(&["-h"]);
    assert!(out.status.success());
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(stdout.contains("USAGE:"));
}

#[test]
fn help_lists_supported_devices() {
    let out = run(&["--help"]);
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(stdout.contains("SUPPORTED DEVICES:"));
    assert!(stdout.contains("Elgato 4K X:"));
    assert!(stdout.contains("Elgato 4K S:"));
}

// ── Error paths (no hardware needed — just verify non-zero exit) ─────

#[test]
fn unknown_flag_exits_nonzero() {
    // NOTE: The CLI opens the USB device before validating most args,
    // so this will fail with "device not found" rather than "unknown option".
    // Either way it must exit non-zero.
    let out = run(&["--bogus-flag", "value"]);
    assert!(!out.status.success());
}

#[test]
fn missing_value_exits_nonzero() {
    // A known flag with no value should error out (device-not-found or
    // missing-argument, depending on arg order vs device open).
    let out = run(&["--hdr-map"]);
    assert!(!out.status.success());
}

#[test]
fn speed_switch_rejects_combined_settings_before_usb_access() {
    for args in [
        vec!["--usb-speed", "10g", "--hdr-map", "on"],
        vec!["--status", "--usb-speed", "10g"],
        vec!["--hdr-map", "on", "--usb-speed", "5g"],
    ] {
        let out = run(&args);
        assert!(!out.status.success());
        assert!(String::from_utf8_lossy(&out.stderr).contains("--usb-speed must be used alone"));
    }
}

#[test]
fn diagnostics_rejects_writes_before_usb_access() {
    let out = run(&["--diagnose", "--hdr-map", "on"]);
    assert!(!out.status.success());
    assert!(String::from_utf8_lossy(&out.stderr).contains("--diagnose must be used alone"));
}

#[test]
fn capture_rejects_incompatible_flags_before_usb_access() {
    let out = run(&["--capture", "--hdr-map", "on"]);
    assert!(!out.status.success());
    assert!(String::from_utf8_lossy(&out.stderr).contains("--capture cannot be combined"));

    let out = run(&["--capture", "--v4l2-out", "/dev/video10", "--raw-out", "-"]);
    assert!(!out.status.success());
    assert!(String::from_utf8_lossy(&out.stderr).contains("mutually exclusive"));

    let out = run(&["--capture", "--size", "not-a-size"]);
    assert!(!out.status.success());
}

#[test]
fn install_uninstall_and_daemon_validate_args_before_usb_access() {
    let out = run(&["--help"]);
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(stdout.contains("--install"));
    assert!(stdout.contains("--daemon"));

    let out = run(&["--install", "--hdr-map", "on"]);
    assert!(!out.status.success());
    assert!(String::from_utf8_lossy(&out.stderr).contains("--install must be used alone"));

    let out = run(&["--uninstall", "--hdr-map", "on"]);
    assert!(!out.status.success());
    assert!(String::from_utf8_lossy(&out.stderr).contains("--uninstall must be used alone"));

    let out = run(&["--daemon", "--hdr-map", "on"]);
    assert!(!out.status.success());
    assert!(String::from_utf8_lossy(&out.stderr).contains("--daemon cannot be combined"));

    let out = run(&["--daemon", "--config"]);
    assert!(!out.status.success());
    assert!(String::from_utf8_lossy(&out.stderr).contains("--config"));
}
