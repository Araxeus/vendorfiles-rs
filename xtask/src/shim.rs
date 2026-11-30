//! `cargo xtask shim` - rebuilds the Windows launchers the `winshim` crate ships prebuilt.
//!
//! Nightly rebuilds the standard library with panics that abort on the spot, and the profile is
//! tuned for size, which takes each shim from about 130 KB to about 40 KB. The build is
//! reproducible: the same nightly and MSVC linker give the same bytes. The committed shims come
//! from the `winshim` workflow's runner, whose linker may differ from a local one.

use anyhow::{Context, Result, bail};

use crate::sh;

const TARGET: &str = "x86_64-pc-windows-msvc";

/// The nightly the prebuilt shims come from. Changing it changes their bytes.
pub const NIGHTLY: &str = "nightly-2026-11-20";

/// Builds both shims and copies them into `crates/winshim/prebuilt/`.
pub fn run() -> Result<()> {
    if !cfg!(windows) {
        bail!("the shims link against the Windows SDK, so build them on Windows");
    }
    let root = sh::workspace_root()?;
    let target_dir = root.join("target/shim");
    let target_dir_arg = target_dir.to_string_lossy().into_owned();
    let toolchain = format!("+{NIGHTLY}");
    let status = std::process::Command::new("rustup")
        .args(["component", "add", "rust-src", "--toolchain", NIGHTLY])
        .status()
        .context("running rustup")?;
    if !status.success() {
        bail!("installing {NIGHTLY} with rust-src failed");
    }
    let status = std::process::Command::new("cargo")
        .args([
            &toolchain,
            "build",
            "--locked",
            "--release",
            "--package",
            "winshim",
            "--features",
            "launcher",
            "--bins",
            "--config",
            "profile.release.opt-level='z'",
            "--config",
            "profile.release.lto=true",
            // No build paths in the binaries, so they don't depend on where the repo sits.
            "--config",
            "profile.release.trim-paths='all'",
            "-Z",
            "trim-paths",
            "--target",
            TARGET,
            "-Z",
            "build-std=std,panic_abort",
            "--target-dir",
            &target_dir_arg,
        ])
        // `/Brepro` keeps the linker from stamping the build time.
        .env(
            "RUSTFLAGS",
            "-Zunstable-options -Cpanic=immediate-abort -Clink-arg=/Brepro",
        )
        .current_dir(&root)
        .status()
        .context("running cargo")?;
    if !status.success() {
        bail!("building the shims failed");
    }

    let out = root.join("crates/winshim/prebuilt");
    std::fs::create_dir_all(&out)?;
    for name in ["winshim-console.exe", "winshim-gui.exe"] {
        let built = target_dir.join(TARGET).join("release").join(name);
        let size = std::fs::copy(&built, out.join(name))
            .with_context(|| format!("copying {}", built.display()))?;
        println!("{name}: {} KB", size / 1024);
    }
    Ok(())
}
