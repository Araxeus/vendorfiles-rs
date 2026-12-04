//! Asking the user to trust a config that is not their own.

use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};

use dialoguer::Confirm;
use dialoguer::theme::ColorfulTheme;
use vendorfiles_core::trust::TrustRequest;

/// Whether this run may ask. Set once from the command line.
static ASK: AtomicBool = AtomicBool::new(false);

/// Lets this run ask, when a person is at the terminal and the output is not for a machine.
pub(super) fn allow_asking(plain: bool, machine: bool) {
    ASK.store(super::init::can_ask(plain) && !machine, Ordering::Relaxed);
}

/// Asks once whether to trust what `request` lists, and records a yes.
///
/// # Errors
///
/// Returns why the prompt or the record failed.
pub(super) async fn ask(request: &TrustRequest) -> anyhow::Result<bool> {
    if !ASK.load(Ordering::Relaxed) {
        return Ok(false);
    }
    show(request);
    let trusted = super::init::prompt(|| {
        Confirm::with_theme(&ColorfulTheme::default())
            .with_prompt("Remember these approvals for this config?")
            .default(false)
            .interact()
    })
    .await?;
    if trusted {
        request.record()?;
    }
    Ok(trusted)
}

pub(super) async fn remember(
    session: &vendorfiles_core::Session,
    dry_run: bool,
) -> anyhow::Result<()> {
    let request = session.trust_request().await?;
    if request.needs.is_empty() {
        println!("No new approvals needed for {}", request.config.display());
    } else {
        show(&request);
        if !dry_run {
            request.record()?;
            println!("Remembered approvals for {}", request.config.display());
        }
    }
    Ok(())
}

fn show(request: &TrustRequest) {
    let name = request.config.file_name().map_or_else(
        || request.config.display().to_string(),
        |name| name.to_string_lossy().into_owned(),
    );
    let outside: Vec<String> = request.outside().map(home_relative).collect();
    let installers: Vec<&str> = request.installers().collect();
    let mut lines = Vec::new();
    if !outside.is_empty() {
        lines.push(format!("writes outside its folder: {}", outside.join(", ")));
    }
    if !installers.is_empty() {
        let and = if lines.is_empty() { "" } else { "and " };
        lines.push(format!(
            "{and}runs installers for: {}",
            installers.join(", ")
        ));
    }
    eprintln!("{name} {}", lines.join("\n"));
}

/// `path` with the home folder shown as `~`.
fn home_relative(path: &Path) -> String {
    let home = vendorfiles_core::fsx::expand_home("~");
    path.strip_prefix(&home).map_or_else(
        |_| path.display().to_string(),
        |rest| Path::new("~").join(rest).display().to_string(),
    )
}

/// Runs a core operation, and when its config needs trust, asks once and runs it again.
///
/// Preflight fails before anything is written, so the second run starts from the same state.
macro_rules! trusting {
    ($op:expr) => {
        loop {
            match $op {
                Err(vendorfiles_core::VendorError::Untrusted(request))
                    if $crate::run::trust::ask(&request).await? => {}
                other => break other,
            }
        }
    };
}
pub(super) use trusting;
