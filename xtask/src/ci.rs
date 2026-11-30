//! `cargo xtask ci` - the gates `.github/workflows/check.yml` applies on this platform, in one
//! command. The static musl build and the MSRV check stay CI-only.

use anyhow::Result;

use crate::sh;

/// The workflow's clippy invocation. The lint groups live in `[workspace.lints]`.
const CLIPPY: &[&str] = &[
    "clippy",
    "--locked",
    "--workspace",
    "--all-targets",
    "--all-features",
    "--",
    "-D",
    "warnings",
];

/// Runs the README check, cargo check, format, clippy and the tests, stopping at the first
/// failure.
///
/// Ordered cheapest first, so a stale README, a compile error or a stray space is reported in
/// seconds rather than after the whole suite has run.
pub fn run() -> Result<()> {
    crate::readme::run(true)?;
    let root = sh::workspace_root()?;
    sh::run(
        &root,
        "Checking",
        "cargo",
        &["check", "--locked", "--workspace", "--all-targets"],
    )?;
    // Without the default `rar` feature, which is the build that needs no C++ compiler.
    sh::run(
        &root,
        "Checking without rar",
        "cargo",
        &[
            "check",
            "--locked",
            "--package",
            "vendorfiles",
            "--no-default-features",
        ],
    )?;
    sh::run(&root, "Formatting", "cargo", &["fmt", "--all", "--check"])?;
    sh::run(&root, "Linting", "cargo", CLIPPY)?;
    sh::run(
        &root,
        "Testing",
        "cargo",
        &["test", "--locked", "--workspace"],
    )?;
    // The launcher builds only with its feature, and only on Windows.
    if cfg!(windows) {
        let launcher = [
            "test",
            "--locked",
            "--package",
            "winshim",
            "--features",
            "launcher",
        ];
        sh::run(&root, "Testing the launcher", "cargo", &launcher)?;
    }
    println!("\nAll checks passed.");
    Ok(())
}
