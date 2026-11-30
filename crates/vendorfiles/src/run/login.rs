//! The terminal side of `vendor login`'s device flow.
//!
//! The prompts follow `gh auth login`. The code goes to the clipboard when one is reachable,
//! and the verification URL is always printed so a headless session can finish elsewhere.

use std::io::{BufRead, Write};

use anyhow::Result;
use vendorfiles_core::github::auth::DeviceLogin;
use vendorfiles_core::ui;

/// Shows the one-time code, opens the browser, and waits for GitHub to authorise it.
pub async fn device_flow() -> Result<()> {
    let login = DeviceLogin::start().await?;

    // On X11 the clipboard empties when its owner drops, so the handle lives until login ends.
    let clipboard = copy_to_clipboard(login.user_code());
    let code = ui::cyan(login.user_code());
    if clipboard.is_some() {
        println!("One-time code ({code}) copied to clipboard");
    } else {
        println!("First copy your one-time code: {code}");
    }

    // The URL is printed because over SSH or on a headless box the opener can exit cleanly
    // without showing anything.
    print!(
        "Press Enter to open {} in your browser...",
        login.verification_uri()
    );
    let _ = tokio::task::spawn_blocking(wait_for_enter).await;
    if open::that_detached(login.verification_uri()).is_err() {
        ui::warning("Could not open a browser. Visit the URL above on any device.");
    }

    let outcome = login.finish().await;
    drop(clipboard);
    Ok(outcome?)
}

/// Puts `text` on the system clipboard, returning the handle that keeps it there.
///
/// Returns `None` when no clipboard is reachable, as over SSH.
fn copy_to_clipboard(text: &str) -> Option<arboard::Clipboard> {
    let mut clipboard = arboard::Clipboard::new().ok()?;
    clipboard.set_text(text).ok()?;
    Some(clipboard)
}

fn wait_for_enter() {
    let _ = std::io::stdout().flush();
    let mut line = String::new();
    let _ = std::io::stdin().lock().read_line(&mut line);
}
