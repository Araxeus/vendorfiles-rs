//! The launcher itself, which the `winshim-console` and `winshim-gui` binaries run.
//!
//! The launch follows uv's trampoline and distlib's launcher.

use std::ffi::OsString;
use std::os::windows::ffi::{OsStrExt, OsStringExt};
use std::path::{Path, PathBuf};

use windows_sys::Win32::Foundation::{
    CloseHandle, HANDLE, HANDLE_FLAG_INHERIT, SetHandleInformation, TRUE,
};
use windows_sys::Win32::System::Console::SetConsoleCtrlHandler;
use windows_sys::Win32::System::Environment::GetCommandLineW;
use windows_sys::Win32::System::JobObjects::{
    AssignProcessToJobObject, CreateJobObjectW, JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
    JOB_OBJECT_LIMIT_SILENT_BREAKAWAY_OK, JOBOBJECT_EXTENDED_LIMIT_INFORMATION,
    JobObjectExtendedLimitInformation, SetInformationJobObject,
};
use windows_sys::Win32::System::SystemInformation::GetSystemDirectoryW;
use windows_sys::Win32::System::Threading::{
    CREATE_SUSPENDED, CreateProcessW, GetExitCodeProcess, GetStartupInfoW, INFINITE,
    PROCESS_INFORMATION, ResumeThread, STARTF_USESTDHANDLES, STARTUPINFOW, WaitForInputIdle,
    WaitForSingleObject,
};
use windows_sys::Win32::UI::WindowsAndMessaging::{
    GetMessageW, MB_ICONERROR, MSG, MessageBoxW, PostMessageW,
};

/// Runs the program the `.shim` file names, and exits with its exit code.
///
/// `gui` is set for the shim built for the Windows subsystem, which opens no console.
pub fn run(gui: bool) -> ! {
    let code = launch(gui).unwrap_or_else(|message| {
        report(gui, &message);
        1
    });
    std::process::exit(i32::from_ne_bytes(code.to_ne_bytes()))
}

fn launch(gui: bool) -> Result<u32, String> {
    let exe = std::env::current_exe().map_err(|error| format!("can't find itself ({error})"))?;
    let shim = exe.with_extension(crate::TARGET_EXTENSION);
    let held = std::fs::read_to_string(&shim)
        .map_err(|error| format!("can't read {} ({error})", shim.display()))?;
    let target = held.trim();
    if target.is_empty() {
        return Err(format!("{} names no program", shim.display()));
    }
    let target = exe.parent().unwrap_or_else(|| Path::new(".")).join(target);

    let mut line = command_line(&target, &system_folder()?, arguments());
    let child =
        spawn(&mut line).map_err(|error| format!("can't start {} ({error})", target.display()))?;
    // SAFETY: `child` is a process handle `spawn` opened, and stays open until the end.
    unsafe {
        // The child shares this console, so Ctrl+C reaches it too. The shim only waits.
        SetConsoleCtrlHandler(Some(ignore), TRUE);
        if gui {
            settle_cursor(child);
        }
        WaitForSingleObject(child, INFINITE);
        let mut code = 0;
        let read = GetExitCodeProcess(child, &raw mut code);
        CloseHandle(child);
        if read == 0 {
            return Err(format!(
                "can't read the exit code ({})",
                std::io::Error::last_os_error()
            ));
        }
        Ok(code)
    }
}

/// The child's command line: the target, quoted, then the shim's own arguments as given.
///
/// The interpreters start from `system`, so no planted `cmd.exe` or `powershell.exe` runs instead.
fn command_line(target: &Path, system: &Path, raw: &[u16]) -> Vec<u16> {
    let extension = target.extension().map(std::ffi::OsStr::to_ascii_lowercase);
    let quoted = |path: &Path| {
        let mut out = vec![u16::from(b'"')];
        out.extend(path.as_os_str().encode_wide());
        out.push(u16::from(b'"'));
        out
    };
    let wide = |text: &str| text.encode_utf16().collect::<Vec<_>>();

    let mut line = Vec::new();
    match extension.as_ref().and_then(|extension| extension.to_str()) {
        Some("cmd" | "bat") => {
            // `/s` strips the outer quotes, leaving `"target" arguments` for cmd to run.
            line.extend(quoted(&system.join("cmd.exe")));
            line.extend(wide(" /d /s /c \""));
            line.extend(quoted(target));
            line.extend_from_slice(raw);
            line.push(u16::from(b'"'));
        }
        Some("ps1") => {
            line.extend(quoted(
                &system.join(r"WindowsPowerShell\v1.0\powershell.exe"),
            ));
            line.extend(wide(" -NoProfile -ExecutionPolicy Bypass -File "));
            line.extend(quoted(target));
            line.extend_from_slice(raw);
        }
        _ => {
            line.extend(quoted(target));
            line.extend_from_slice(raw);
        }
    }
    line.push(0);
    line
}

/// The Windows system folder, `System32`.
fn system_folder() -> Result<PathBuf, String> {
    let mut buffer = [0; 260];
    // SAFETY: The buffer's length is passed with it.
    let len = unsafe { GetSystemDirectoryW(buffer.as_mut_ptr(), 260) } as usize;
    match buffer.get(..len) {
        Some(folder) if len > 0 => Ok(OsString::from_wide(folder).into()),
        _ => Err("can't find the system folder".into()),
    }
}

/// The shim's command line after its own program name, leading space included.
fn arguments() -> &'static [u16] {
    // SAFETY: `GetCommandLineW` returns the process's NUL-terminated command line, which lives
    // as long as the process.
    let line = unsafe {
        let start = GetCommandLineW();
        let mut len = 0;
        while *start.add(len) != 0 {
            len += 1;
        }
        std::slice::from_raw_parts(start, len)
    };
    after_program(line)
}

/// `line` without the program name that starts it.
///
/// The program name follows simpler rules than the arguments after it. A quoted name runs to the
/// next quote, since backslashes escape nothing there, and an unquoted one runs to whitespace.
fn after_program(line: &[u16]) -> &[u16] {
    let quote = u16::from(b'"');
    let end = if line.first() == Some(&quote) {
        line[1..]
            .iter()
            .position(|&unit| unit == quote)
            .map_or(line.len(), |close| close + 2)
    } else {
        line.iter()
            .position(|&unit| unit == u16::from(b' ') || unit == u16::from(b'\t'))
            .unwrap_or(line.len())
    };
    &line[end..]
}

/// Starts the child with this process's standard handles, inside a job that ends it if the shim
/// is killed. Returns the child's process handle.
fn spawn(line: &mut [u16]) -> std::io::Result<HANDLE> {
    // SAFETY: Every pointer passed is valid for the call, and `line` is NUL-terminated and
    // writable, as `CreateProcessW` needs.
    unsafe {
        let mut startup: STARTUPINFOW = std::mem::zeroed();
        startup.cb = u32::try_from(size_of::<STARTUPINFOW>()).unwrap_or_default();
        GetStartupInfoW(&raw mut startup);
        if startup.dwFlags & STARTF_USESTDHANDLES != 0 {
            for handle in [startup.hStdInput, startup.hStdOutput, startup.hStdError] {
                SetHandleInformation(handle, HANDLE_FLAG_INHERIT, HANDLE_FLAG_INHERIT);
            }
        }
        let mut process: PROCESS_INFORMATION = std::mem::zeroed();
        let made = CreateProcessW(
            std::ptr::null(),
            line.as_mut_ptr(),
            std::ptr::null(),
            std::ptr::null(),
            TRUE,
            CREATE_SUSPENDED,
            std::ptr::null(),
            std::ptr::null(),
            &raw const startup,
            &raw mut process,
        );
        if made == 0 {
            return Err(std::io::Error::last_os_error());
        }
        // Joined before it runs, so nothing it starts slips out first. Its own children may
        // break away, so a server it leaves running outlives the shim.
        let job = CreateJobObjectW(std::ptr::null(), std::ptr::null());
        if !job.is_null() {
            let mut limits: JOBOBJECT_EXTENDED_LIMIT_INFORMATION = std::mem::zeroed();
            limits.BasicLimitInformation.LimitFlags =
                JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE | JOB_OBJECT_LIMIT_SILENT_BREAKAWAY_OK;
            SetInformationJobObject(
                job,
                JobObjectExtendedLimitInformation,
                (&raw const limits).cast(),
                u32::try_from(size_of_val(&limits)).unwrap_or_default(),
            );
            // A failure leaves the child running without the job, which only matters if the
            // shim is killed. The handle stays open, since closing it would end the child.
            AssignProcessToJobObject(job, process.hProcess);
        }
        ResumeThread(process.hThread);
        CloseHandle(process.hThread);
        Ok(process.hProcess)
    }
}

/// Ignores Ctrl+C and the other console events, which the child gets and decides on.
const unsafe extern "system" fn ignore(_event: u32) -> i32 {
    TRUE
}

/// Ends the busy cursor Explorer shows while a program it started opens no window.
///
/// The shim never opens one, so it hands the cue on once the child is ready for input.
unsafe fn settle_cursor(child: HANDLE) {
    // SAFETY: A message to this thread's own queue, and a wait on a valid process handle.
    unsafe {
        let mut message: MSG = std::mem::zeroed();
        PostMessageW(std::ptr::null_mut(), 0, 0, 0);
        GetMessageW(&raw mut message, std::ptr::null_mut(), 0, 0);
        WaitForInputIdle(child, INFINITE);
    }
}

/// Shows why the launch failed, on the console or, for the GUI shim, in a message box.
fn report(gui: bool, message: &str) {
    let text = format!("{}{message}", crate::MARKER);
    if gui {
        let wide: Vec<u16> = text.encode_utf16().chain([0]).collect();
        let title: Vec<u16> = "vendor".encode_utf16().chain([0]).collect();
        // SAFETY: Both strings are NUL-terminated and outlive the call.
        unsafe {
            MessageBoxW(
                std::ptr::null_mut(),
                wide.as_ptr(),
                title.as_ptr(),
                MB_ICONERROR,
            )
        };
    } else {
        eprintln!("{text}");
    }
}

#[cfg(test)]
mod tests {
    use super::{after_program, command_line};
    use std::path::Path;

    fn wide(text: &str) -> Vec<u16> {
        text.encode_utf16().collect()
    }

    fn text(line: &[u16]) -> String {
        String::from_utf16(line.strip_suffix(&[0]).unwrap_or(line)).unwrap()
    }

    #[test]
    fn the_program_name_is_dropped_and_the_arguments_kept_as_given() {
        for (line, rest) in [
            (r#""C:\a b\go.exe" run "x y""#, r#" run "x y""#),
            (r#""C:\dir\"go.exe -v"#, r"go.exe -v"),
            (r"go version", " version"),
            (r"go", ""),
            (r#""go""#, ""),
        ] {
            assert_eq!(text(after_program(&wide(line))), rest, "{line}");
        }
    }

    #[test]
    fn scripts_run_through_their_interpreter_from_the_system_folder() {
        let system = Path::new(r"C:\Windows\System32");
        let raw = wide(r#" install "a b""#);
        let line = |target: &str| text(&command_line(Path::new(target), system, &raw));
        assert_eq!(line(r"C:\n\node.exe"), r#""C:\n\node.exe" install "a b""#);
        assert_eq!(
            line(r"C:\n\npm.CMD"),
            r#""C:\Windows\System32\cmd.exe" /d /s /c ""C:\n\npm.CMD" install "a b"""#
        );
        assert_eq!(
            line(r"C:\s\tool.ps1"),
            r#""C:\Windows\System32\WindowsPowerShell\v1.0\powershell.exe" -NoProfile -ExecutionPolicy Bypass -File "C:\s\tool.ps1" install "a b""#
        );
    }
}
