//! The shim for console programs.

fn main() {
    #[cfg(windows)]
    winshim::launcher::run(false);
    #[cfg(not(windows))]
    {
        eprintln!("{}this launcher runs on Windows only", winshim::MARKER);
        std::process::exit(1);
    }
}
