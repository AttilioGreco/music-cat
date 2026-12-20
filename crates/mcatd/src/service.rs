//! Per-user daemon startup at login and restart on failure.
//!
//! * Linux: systemd user unit (`mcatd.service`)
//! * macOS: LaunchAgent (`it.crazylinux.music-cat.daemon`)
//! * Windows: Scheduled Task (`music-cat daemon`)

use std::process::{Command, Output};

use anyhow::{Context, bail};

#[cfg(any(target_os = "linux", test))]
mod linux;
// Its tests use Unix paths.
#[cfg(any(target_os = "macos", all(test, unix)))]
mod macos;
#[cfg(any(windows, test))]
mod windows;

#[cfg(target_os = "linux")]
use linux as os;
#[cfg(target_os = "macos")]
use macos as os;
#[cfg(windows)]
use windows as os;

#[derive(clap::Subcommand)]
pub enum Action {
    /// Register the daemon to start at login and start it now
    Install,
    /// Stop the daemon and remove its autostart registration
    Uninstall,
    /// Start the registered daemon
    Start,
    /// Stop the registered daemon
    Stop,
    /// Print registered, enabled, running, and exe as key=value lines
    #[command(
        after_help = "Exit codes: 0 if enabled and running, 1 if enabled and stopped, 2 if unregistered or disabled, 3 on error."
    )]
    Status,
}

/// What the OS service manager knows about the server.
pub struct Status {
    /// Executable the autostart points to; `None` when not registered.
    pub exe: Option<String>,
    /// Will start at login.
    pub enabled: bool,
    pub running: bool,
}

impl Status {
    fn report(&self) -> (String, u8) {
        let Some(exe) = &self.exe else {
            return ("registered=no\nenabled=no\nrunning=no\n".into(), 2);
        };
        let yn = |b| if b { "yes" } else { "no" };
        let code = match (self.enabled, self.running) {
            (false, _) => 2,
            (true, true) => 0,
            (true, false) => 1,
        };
        (
            format!(
                "registered=yes\nenabled={}\nrunning={}\nexe={exe}\n",
                yn(self.enabled),
                yn(self.running)
            ),
            code,
        )
    }
}

/// Runs a `service` subcommand and returns the process exit code.
pub fn run(action: Action) -> u8 {
    match dispatch(action) {
        Ok(code) => code,
        Err(e) => {
            eprintln!("mcatd service: {e:#}");
            3
        }
    }
}

fn dispatch(action: Action) -> anyhow::Result<u8> {
    match action {
        Action::Install => {
            os::install(&std::env::current_exe().context("cannot locate own executable")?)?
        }
        Action::Uninstall => os::uninstall()?,
        Action::Start => os::start()?,
        Action::Stop => os::stop()?,
        Action::Status => {
            let (text, code) = os::status()?.report();
            print!("{text}");
            return Ok(code);
        }
    }
    Ok(0)
}

/// Runs a tool and returns its output; a non-zero exit becomes an error carrying
/// the tool's own message.
fn check(cmd: &mut Command) -> anyhow::Result<String> {
    let out = capture(cmd)?;
    if !out.status.success() {
        bail!(
            "{:?} failed ({}): {}",
            cmd.get_program(),
            out.status,
            String::from_utf8_lossy(&out.stderr).trim()
        );
    }
    Ok(String::from_utf8_lossy(&out.stdout).into_owned())
}

/// Like [`check`] but hands back the raw output so callers can inspect failures.
fn capture(cmd: &mut Command) -> anyhow::Result<Output> {
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        // The server is a GUI-subsystem binary: without this every child would
        // flash its own console window.
        cmd.creation_flags(0x0800_0000); // CREATE_NO_WINDOW
    }
    cmd.output()
        .with_context(|| format!("cannot run {:?}", cmd.get_program()))
}

#[cfg(any(target_os = "linux", windows, test))]
/// Value of `key` in `key=value` lines.
fn kv<'a>(text: &'a str, key: &str) -> Option<&'a str> {
    text.lines()
        .find_map(|l| l.strip_prefix(key)?.strip_prefix('='))
        .map(str::trim)
}

#[cfg(windows)]
mod console {
    use std::{ffi::c_void, os::windows::io::IntoRawHandle};

    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn GetStdHandle(id: u32) -> *mut c_void;
        fn SetStdHandle(id: u32, handle: *mut c_void) -> i32;
        fn AttachConsole(pid: u32) -> i32;
        fn GetFileType(handle: *mut c_void) -> u32;
    }
    const STD_OUTPUT: u32 = -11i32 as u32;
    const STD_ERROR: u32 = -12i32 as u32;
    const ATTACH_PARENT_PROCESS: u32 = u32::MAX;

    fn usable(handle: *mut c_void) -> bool {
        // SAFETY: GetFileType returns FILE_TYPE_UNKNOWN (0) for invalid handles.
        !handle.is_null() && unsafe { GetFileType(handle) } != 0
    }

    pub fn has_stderr() -> bool {
        // SAFETY: STD_ERROR identifies the process stderr handle.
        usable(unsafe { GetStdHandle(STD_ERROR) })
    }

    /// Attach for terminal commands while preserving redirected stdout and stderr.
    pub fn attach_parent_console() {
        // SAFETY: the constants identify the std handles and the parent process.
        let (stdout, stderr) = unsafe { (GetStdHandle(STD_OUTPUT), GetStdHandle(STD_ERROR)) };
        let (has_stdout, has_stderr) = (usable(stdout), usable(stderr));
        if (has_stdout && has_stderr) || unsafe { AttachConsole(ATTACH_PARENT_PROCESS) } == 0 {
            return;
        }
        let con = std::fs::OpenOptions::new().write(true).open("CONOUT$");
        let console = con.map(IntoRawHandle::into_raw_handle).ok();
        for (id, original, valid) in [
            (STD_OUTPUT, stdout, has_stdout),
            (STD_ERROR, stderr, has_stderr),
        ] {
            if let Some(handle) = if valid { Some(original) } else { console } {
                // SAFETY: the handle is valid, and the opened console handle
                // stays open for the life of the process.
                unsafe { SetStdHandle(id, handle) };
            }
        }
    }
}

#[cfg(windows)]
pub use console::{attach_parent_console, has_stderr};

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn status_report_and_exit_codes() {
        let s = |exe: Option<&str>, enabled, running| Status {
            exe: exe.map(Into::into),
            enabled,
            running,
        };
        assert_eq!(
            s(Some("/a/b"), true, true).report(),
            (
                "registered=yes\nenabled=yes\nrunning=yes\nexe=/a/b\n".into(),
                0
            )
        );
        assert_eq!(s(Some("/a/b"), true, false).report().1, 1);
        let disabled = s(Some("/a/b"), false, false).report();
        assert_eq!(disabled.1, 2);
        assert!(disabled.0.contains("enabled=no"));
        assert_eq!(
            s(None, false, false).report(),
            ("registered=no\nenabled=no\nrunning=no\n".into(), 2)
        );
    }

    #[test]
    fn kv_finds_keys() {
        assert_eq!(kv("a=1\nstate= Running \n", "state"), Some("Running"));
        assert_eq!(kv("a=1\n", "b"), None);
    }
}
