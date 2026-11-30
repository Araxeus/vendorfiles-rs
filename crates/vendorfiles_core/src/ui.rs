//! Terminal output.
//!
//! The reference implementation writes raw SGR escapes unconditionally - no tty probing, no
//! `NO_COLOR` handling - so this module does the same. Anything smarter would silently break
//! parity the moment output is piped, which is exactly how the tool is used in CI.

use std::fmt::Display;
use std::sync::atomic::{AtomicBool, Ordering};

/// `--pr` mode: suppresses INFO/SUCCESS so only the pull-request body reaches stdout.
static PR_MODE: AtomicBool = AtomicBool::new(false);

/// Enables or disables `--pr` mode for the remainder of the process.
pub fn set_pr_mode(enabled: bool) {
    PR_MODE.store(enabled, Ordering::Relaxed);
}

/// Whether `--pr` mode is active.
#[must_use]
pub fn pr_mode() -> bool {
    PR_MODE.load(Ordering::Relaxed)
}

/// `--json` mode: suppresses INFO/SUCCESS and result lines so only the JSON reaches stdout.
static JSON_MODE: AtomicBool = AtomicBool::new(false);

/// Enables or disables `--json` mode for the remainder of the process.
pub fn set_json_mode(enabled: bool) {
    JSON_MODE.store(enabled, Ordering::Relaxed);
}

/// Whether `--json` mode is active.
#[must_use]
pub fn json_mode() -> bool {
    JSON_MODE.load(Ordering::Relaxed)
}

/// Whether stdout belongs to `--pr` or `--json` output.
#[must_use]
pub fn quiet() -> bool {
    pr_mode() || json_mode()
}

macro_rules! color_fn {
    ($(#[$meta:meta])* $name:ident, $code:literal) => {
        $(#[$meta])*
        #[must_use]
        pub fn $name(message: &str) -> String {
            format!(concat!("\x1b[", $code, "m{}\x1b[0m"), message)
        }
    };
}

color_fn!(
    /// Wraps `message` in green.
    green,
    "32"
);
color_fn!(
    /// Wraps `message` in red.
    red,
    "31"
);
color_fn!(
    /// Wraps `message` in yellow.
    yellow,
    "33"
);
color_fn!(
    /// Wraps `message` in cyan.
    cyan,
    "36"
);
color_fn!(
    /// Dims `message`.
    dim,
    "2"
);

/// Makes `text` a clickable link to `url` in terminals that support OSC 8.
///
/// Other terminals ignore the sequence and show `text` alone.
#[must_use]
pub fn link(text: &str, url: &str) -> String {
    format!("\x1b]8;;{url}\x1b\\{text}\x1b]8;;\x1b\\")
}

/// How long ago the Unix time `then` was, in the largest unit that fits: `today`,
/// `3 days ago`, `2 weeks ago`, `5 months ago` or `2 years ago`.
#[must_use]
pub fn ago(then: i64) -> String {
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |since| {
            i64::try_from(since.as_secs()).unwrap_or(i64::MAX)
        });
    ago_from(now, then)
}

fn ago_from(now: i64, then: i64) -> String {
    const DAY: i64 = 24 * 60 * 60;
    let days = (now - then).max(0) / DAY;
    let (count, unit) = match days {
        0 => return "today".to_owned(),
        1..14 => (days, "day"),
        14..61 => (days / 7, "week"),
        61..730 => (days / 30, "month"),
        _ => (days / 365, "year"),
    };
    let plural = if count == 1 { "" } else { "s" };
    format!("{count} {unit}{plural} ago")
}

/// A dim horizontal line as wide as the terminal, or 80 columns when there is none.
#[must_use]
pub fn rule() -> String {
    let width = ratatui::crossterm::terminal::size().map_or(80, |(columns, _)| columns);
    dim(&"─".repeat(usize::from(width)))
}

/// Prints `WARNING: {message}` in yellow to stderr. Never suppressed: stderr cannot pollute the
/// `--pr` or `--json` output on stdout.
pub fn warning(message: impl Display) {
    crate::progress::print_err(&yellow(&format!("WARNING: {message}")));
}

/// Prints `SUCCESS: {message}` in green to stdout, unless [`quiet`].
pub fn success(message: impl Display) {
    if quiet() {
        return;
    }
    crate::progress::print_out(&green(&format!("SUCCESS: {message}")));
}

/// Prints `INFO: {message}` in cyan to stdout, unless [`quiet`].
pub fn info(message: impl Display) {
    if quiet() {
        return;
    }
    crate::progress::print_out(&cyan(&format!("INFO: {message}")));
}

/// Prints `ERROR: {message}` in red to stderr. Never suppressed.
pub fn error(message: impl Display) {
    crate::progress::print_err(&red(&format!("ERROR: {message}")));
}

#[cfg(test)]
mod tests {
    use super::{ago_from, cyan, green, red, yellow};

    #[test]
    fn ages_use_the_largest_unit_that_fits() {
        const DAY: i64 = 24 * 60 * 60;
        let now = 1_000 * DAY;
        assert_eq!(ago_from(now, now - 3600), "today");
        assert_eq!(ago_from(now, now - DAY), "1 day ago");
        assert_eq!(ago_from(now, now - 13 * DAY), "13 days ago");
        assert_eq!(ago_from(now, now - 14 * DAY), "2 weeks ago");
        assert_eq!(ago_from(now, now - 61 * DAY), "2 months ago");
        assert_eq!(ago_from(now, now - 800 * DAY), "2 years ago");
        // A clock behind the release date is not a negative age.
        assert_eq!(ago_from(now, now + DAY), "today");
    }

    #[test]
    fn colors_match_the_reference_escapes() {
        assert_eq!(green("x"), "\u{1b}[32mx\u{1b}[0m");
        assert_eq!(red("x"), "\u{1b}[31mx\u{1b}[0m");
        assert_eq!(yellow("x"), "\u{1b}[33mx\u{1b}[0m");
        assert_eq!(cyan("x"), "\u{1b}[36mx\u{1b}[0m");
    }
}
