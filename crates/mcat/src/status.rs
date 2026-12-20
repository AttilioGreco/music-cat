use std::{
    env, fs,
    io::{self, Write},
    path::{Path, PathBuf},
    process::Command,
};

use anyhow::{Result, ensure};

use super::{Ack, Connection, display_address, escape_controls, mpd_endpoint, number, value};

pub(super) fn run() -> Result<bool> {
    let (host, port) = mpd_endpoint()?;
    let address = display_address(&host, port);
    let mut out = io::stdout().lock();
    writeln!(out, "mcat      {}", mcat_version::LONG)?;
    let daemon = match Connection::connect_to(&host, port) {
        Ok(mut connection) => {
            let reply = connection.command("mcat_version");
            write_daemon(&mut out, &address, reply, || connection.command("stats"))
                .map(|exe| (true, exe))
        }
        Err(_) => {
            writeln!(out, "daemon    not running at {address}")?;
            Ok((false, None))
        }
    };
    let running_exe = daemon.as_ref().ok().and_then(|(_, exe)| exe.as_deref());
    let service = installed_service();
    let different_exe = service
        .as_ref()
        .ok()
        .and_then(Option::as_ref)
        .is_some_and(|service| {
            running_exe.is_some_and(|running| different_executables(running, &service.exe))
        });
    write_service(&mut out, service, different_exe)?;
    daemon.map(|(connected, _)| connected)
}

struct RegisteredService {
    exe: PathBuf,
    enabled: bool,
    running: bool,
}

fn installed_service() -> Result<Option<RegisteredService>> {
    let daemon = env::current_exe()?.with_file_name(format!("mcatd{}", env::consts::EXE_SUFFIX));
    let mut command = Command::new(daemon);
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        command.creation_flags(0x0800_0000); // CREATE_NO_WINDOW
    }
    let output = command.args(["service", "status"]).output()?;
    parse_service_status(output.status.code(), std::str::from_utf8(&output.stdout)?)
}

fn parse_service_status(code: Option<i32>, text: &str) -> Result<Option<RegisteredService>> {
    let value = |key| {
        text.lines()
            .filter_map(|line| line.split_once('='))
            .find_map(|(name, value)| (name == key).then_some(value))
    };
    match (
        code,
        value("registered"),
        value("enabled"),
        value("running"),
        value("exe"),
    ) {
        (Some(2), Some("no"), Some("no"), Some("no"), None) => Ok(None),
        (Some(0), Some("yes"), Some("yes"), Some("yes"), Some(exe))
        | (Some(1), Some("yes"), Some("yes"), Some("no"), Some(exe))
        | (Some(2), Some("yes"), Some("no"), Some("yes" | "no"), Some(exe))
            if !exe.is_empty() =>
        {
            Ok(Some(RegisteredService {
                exe: exe.into(),
                enabled: code != Some(2),
                running: value("running") == Some("yes"),
            }))
        }
        _ => anyhow::bail!("Invalid daemon service status"),
    }
}

fn write_service(
    out: &mut impl Write,
    service: Result<Option<RegisteredService>>,
    different_exe: bool,
) -> io::Result<()> {
    let service = match service {
        Ok(service) => service,
        Err(_) => return writeln!(out, "service   unknown"),
    };
    let description = match &service {
        Some(service) if service.enabled && service.running => "starts at login, running",
        Some(service) if service.enabled => "starts at login, stopped",
        _ => "not installed",
    };
    writeln!(out, "service   {description}")?;
    if let Some(service) = service {
        writeln!(
            out,
            "installed {}",
            escape_controls(&service.exe.to_string_lossy())
        )?;
        if different_exe {
            writeln!(out, "The running daemon is not the installed one.")?;
        }
    }
    Ok(())
}

fn different_executables(running: &Path, installed: &Path) -> bool {
    match (fs::canonicalize(running), fs::canonicalize(installed)) {
        (Ok(running), Ok(installed)) => running != installed,
        _ => running != installed,
    }
}

fn write_daemon(
    out: &mut impl Write,
    address: &str,
    reply: Result<Vec<String>>,
    stats: impl FnOnce() -> Result<Vec<String>>,
) -> Result<Option<PathBuf>> {
    let reply = match reply {
        Err(error) if error.downcast_ref::<Ack>().is_some_and(|ack| ack.code(5)) => {
            writeln!(out, "daemon    another MPD server, or an older music-cat")?;
            writeln!(out, "address   {address}")?;
            return Ok(None);
        }
        reply => reply?,
    };
    let version = value(&reply, "version");
    let commit = value(&reply, "commit");
    let built = value(&reply, "built");
    ensure!(
        !version.is_empty() && !built.is_empty(),
        "Missing daemon build information in MPD reply"
    );
    let pid: u32 = number(&reply, "pid")?;
    let uptime = format_uptime(number(&reply, "uptime")?);
    let songs: u64 = number(&stats()?, "songs")?;

    let version_text = if commit.is_empty() {
        format!("{version} (built {built})")
    } else {
        format!("{version} ({commit}, built {built})")
    };
    writeln!(out, "daemon    {}", escape_controls(&version_text))?;
    writeln!(out, "address   {address}")?;
    let exe = value(&reply, "exe");
    if !exe.is_empty() {
        writeln!(out, "file      {}", escape_controls(exe))?;
    }
    writeln!(out, "running   process {pid}, {uptime}")?;
    let config = value(&reply, "config");
    if !config.is_empty() {
        writeln!(out, "config    {}", escape_controls(config))?;
    }
    let unit = if songs == 1 { "song" } else { "songs" };
    writeln!(out, "library   {songs} {unit}")?;
    if (version, commit) != (mcat_version::VERSION, mcat_version::COMMIT) {
        writeln!(
            out,
            "The daemon is a different build from this program: restart it after an update."
        )?;
    }
    Ok((!exe.is_empty()).then(|| PathBuf::from(exe)))
}

fn format_uptime(seconds: u64) -> String {
    let minutes = seconds / 60;
    if minutes >= 60 {
        format!("{}h {}m", minutes / 60, minutes % 60)
    } else if minutes > 0 {
        format!("{minutes}m {}s", seconds % 60)
    } else {
        format!("{seconds}s")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn service_status_parsing_and_output() -> Result<()> {
        let running =
            "registered=yes\r\nenabled=yes\r\nrunning=yes\r\nexe=/opt/music & cat/mcatd\r\n";
        let stopped = running.replace("running=yes", "running=no");
        let disabled = stopped.replace("enabled=yes", "enabled=no");
        let absent = "registered=no\nenabled=no\nrunning=no\n";
        for (code, text, different_exe, expected) in [
            (
                0,
                running,
                true,
                "service   starts at login, running\ninstalled /opt/music & cat/mcatd\nThe running daemon is not the installed one.\n",
            ),
            (
                1,
                stopped.as_str(),
                false,
                "service   starts at login, stopped\ninstalled /opt/music & cat/mcatd\n",
            ),
            (
                2,
                disabled.as_str(),
                false,
                "service   not installed\ninstalled /opt/music & cat/mcatd\n",
            ),
            (2, absent, false, "service   not installed\n"),
            (3, running, false, "service   unknown\n"),
            (0, "", false, "service   unknown\n"),
        ] {
            let mut out = Vec::new();
            write_service(
                &mut out,
                parse_service_status(Some(code), text),
                different_exe,
            )?;
            assert_eq!(String::from_utf8(out)?, expected);
        }
        Ok(())
    }

    #[test]
    fn status_output_reports_different_build() -> Result<()> {
        let reply = [
            "version: 0.0.0",
            "commit: ee51bc8",
            "built: 2026-12-20 12:34 UTC",
            "exe: /home/me/.local/bin/mcatd",
            "pid: 1234",
            "uptime: 11520",
            "config: /home/me/.config/music-cat/config.toml",
        ];
        let mut out = Vec::new();
        write_daemon(
            &mut out,
            "127.0.0.1:6600",
            Ok(reply.map(String::from).to_vec()),
            || Ok(vec!["songs: 4419".into()]),
        )?;
        assert_eq!(
            String::from_utf8(out)?,
            concat!(
                "daemon    0.0.0 (ee51bc8, built 2026-12-20 12:34 UTC)\n",
                "address   127.0.0.1:6600\n",
                "file      /home/me/.local/bin/mcatd\n",
                "running   process 1234, 3h 12m\n",
                "config    /home/me/.config/music-cat/config.toml\n",
                "library   4419 songs\n",
                "The daemon is a different build from this program: restart it after an update.\n",
            )
        );
        Ok(())
    }

    #[test]
    fn status_output_handles_unknown_command() -> Result<()> {
        let mut out = Vec::new();
        let ack = Ack {
            command: "mcat_version".into(),
            line: "ACK [5@0] {} unknown command \"mcat_version\"".into(),
        };
        write_daemon(&mut out, "127.0.0.1:6600", Err(ack.into()), || {
            panic!("the older server should not be queried for stats")
        })?;
        assert_eq!(
            String::from_utf8(out)?,
            "daemon    another MPD server, or an older music-cat\naddress   127.0.0.1:6600\n"
        );
        Ok(())
    }
}
