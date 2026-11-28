//! The shim for programs that open windows. It opens no console of its own.

#![windows_subsystem = "windows"]

fn main() {
    #[cfg(windows)]
    winshim::launcher::run(true);
    #[cfg(not(windows))]
    {
        eprintln!("{}this launcher runs on Windows only", winshim::MARKER);
        std::process::exit(1);
    }
}
