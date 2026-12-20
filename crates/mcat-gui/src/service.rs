use std::{
    env,
    io::{self, Read},
    net::TcpStream,
    path::{Path, PathBuf},
    process::{Command, Output},
    sync::mpsc::{self, Receiver},
    thread,
    time::{Duration, Instant},
};

use eframe::egui;

use crate::mpd::DEFAULT_ADDRESS;

#[derive(Debug, PartialEq, Eq)]
enum Action {
    Nothing,
    Install,
    Start,
}

/// A missing status means an MPD server already answered the probe.
fn decision(status: Option<(i32, bool)>) -> Action {
    match status {
        Some((1, true)) => Action::Start,
        Some((1 | 2, _)) => Action::Install,
        _ => Action::Nothing,
    }
}

#[derive(Debug, PartialEq, Eq)]
pub struct Installed {
    pub enabled: bool,
    pub running: bool,
    pub exe: Option<PathBuf>,
}

fn parse_status(text: &str) -> Option<Installed> {
    let field = |key| {
        text.lines()
            .filter_map(|line| line.split_once('='))
            .find_map(|(name, value)| (name == key).then_some(value))
    };
    match (field("registered"), field("enabled"), field("running")) {
        (Some("no"), Some("no"), Some("no")) => Some(Installed {
            enabled: false,
            running: false,
            exe: None,
        }),
        (Some("yes"), Some(enabled @ ("yes" | "no")), Some(running @ ("yes" | "no"))) => {
            Some(Installed {
                enabled: enabled == "yes",
                running: running == "yes",
                exe: Some(field("exe").filter(|exe| !exe.is_empty())?.into()),
            })
        }
        _ => None,
    }
}

pub fn management_enabled() -> bool {
    let manage = env::var_os("MCAT_GUI_MANAGE_SERVICE");
    let manage = manage.as_deref();
    (!cfg!(debug_assertions) || manage == Some("1".as_ref()))
        && manage != Some("0".as_ref())
        && env::var_os("MPD_HOST").is_none()
        && env::var_os("MPD_PORT").is_none()
        && env::var_os("MCAT_GUI_SCREENSHOT").is_none()
}

pub fn spawn<T: Send + 'static>(
    ctx: &egui::Context,
    task: impl FnOnce() -> T + Send + 'static,
) -> io::Result<Receiver<T>> {
    let ctx = ctx.clone();
    let (send, receive) = mpsc::channel();
    thread::Builder::new()
        .name("music-service".into())
        .spawn(move || {
            let _ = send.send(task());
            ctx.request_repaint();
        })?;
    Ok(receive)
}

fn bundled_daemon() -> Option<PathBuf> {
    let path = env::current_exe()
        .ok()?
        .with_file_name(format!("mcatd{}", env::consts::EXE_SUFFIX));
    path.is_file().then_some(path)
}

fn answers_mpd() -> bool {
    let timeout = Duration::from_secs(1);
    let deadline = Instant::now() + timeout;
    let Ok(mut stream) = TcpStream::connect_timeout(&DEFAULT_ADDRESS.into(), timeout) else {
        return false;
    };
    for &expected in b"OK MPD" {
        let remaining = deadline.saturating_duration_since(Instant::now());
        let mut byte = [0];
        if remaining.is_zero()
            || stream.set_read_timeout(Some(remaining)).is_err()
            || stream.read_exact(&mut byte).is_err()
            || byte[0] != expected
        {
            return false;
        }
    }
    true
}

pub fn same_executable(a: &Path, b: &Path) -> bool {
    #[cfg(windows)]
    {
        let key = |path: &Path| {
            let path = path.to_string_lossy();
            path.strip_prefix(r"\\?\")
                .unwrap_or(&path)
                .replace('/', "\\")
                .to_lowercase()
        };
        key(a) == key(b)
    }
    #[cfg(not(windows))]
    {
        a == b
    }
}

fn run(daemon: &Path, subcommand: &str) -> Result<Output, String> {
    let mut command = Command::new(daemon);
    command.args(["service", subcommand]);
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        command.creation_flags(0x0800_0000); // CREATE_NO_WINDOW
    }
    command
        .output()
        .map_err(|error| format!("mcatd service {subcommand}: {error}"))
}

fn command_error(subcommand: &str, output: &Output) -> String {
    let stderr = String::from_utf8_lossy(&output.stderr);
    let stdout = String::from_utf8_lossy(&output.stdout);
    let message = if stderr.trim().is_empty() {
        stdout.trim()
    } else {
        stderr.trim()
    };
    if message.is_empty() {
        format!("mcatd service {subcommand} failed ({})", output.status)
    } else {
        format!("mcatd service {subcommand}: {message}")
    }
}

fn read_status(daemon: &Path) -> Result<(i32, Option<Installed>), String> {
    let output = run(daemon, "status")?;
    match output.status.code() {
        Some(code @ 0..=2) => Ok((code, parse_status(&String::from_utf8_lossy(&output.stdout)))),
        _ => Err(command_error("status", &output)),
    }
}

pub fn installed() -> Option<Installed> {
    read_status(&bundled_daemon()?).ok()?.1
}

pub fn ensure() -> Result<(), String> {
    let Some(daemon) = bundled_daemon() else {
        return Ok(());
    };
    let status = if answers_mpd() {
        None
    } else {
        let (code, installed) = read_status(&daemon)?;
        let registered_here = installed
            .and_then(|status| status.exe)
            .is_some_and(|path| same_executable(&path, &daemon));
        Some((code, registered_here))
    };
    let subcommand = match decision(status) {
        Action::Nothing => return Ok(()),
        Action::Install => "install",
        Action::Start => "start",
    };
    let output = run(&daemon, subcommand)?;
    if !output.status.success() {
        return Err(command_error(subcommand, &output));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn service_decision_table() {
        for (status, expected) in [
            (None, Action::Nothing),
            (Some((0, false)), Action::Nothing),
            (Some((0, true)), Action::Nothing),
            (Some((1, false)), Action::Install),
            (Some((1, true)), Action::Start),
            (Some((2, false)), Action::Install),
            (Some((2, true)), Action::Install),
        ] {
            assert_eq!(decision(status), expected, "{status:?}");
        }
    }

    #[test]
    fn parses_service_status_text() {
        let exe = r"C:\Program Files\music-cat\mcatd.exe";
        assert_eq!(
            parse_status(&format!(
                "registered=yes\r\nenabled=yes\r\nrunning=no\r\nexe={exe}\r\n"
            )),
            Some(Installed {
                enabled: true,
                running: false,
                exe: Some(exe.into()),
            })
        );
        assert_eq!(
            parse_status("registered=no\nenabled=no\nrunning=no\n"),
            Some(Installed {
                enabled: false,
                running: false,
                exe: None,
            })
        );
        assert!(parse_status("registered=yes\nenabled=yes\nrunning=yes\n").is_none());
    }
}
