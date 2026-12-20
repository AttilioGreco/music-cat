use std::io::{self, Write};

use anyhow::{Result, ensure};

use super::{Ack, Connection, display_address, escape_controls, mpd_endpoint, number, value};

pub(super) fn run() -> Result<bool> {
    let (host, port) = mpd_endpoint()?;
    let address = display_address(&host, port);
    let mut out = io::stdout().lock();
    writeln!(out, "mcat      {}", mcat_version::LONG)?;
    let Ok(mut connection) = Connection::connect_to(&host, port) else {
        writeln!(out, "daemon    not running at {address}")?;
        return Ok(false);
    };
    let reply = connection.command("mcat_version");
    write_daemon(&mut out, &address, reply, || connection.command("stats"))?;
    Ok(true)
}

fn write_daemon(
    out: &mut impl Write,
    address: &str,
    reply: Result<Vec<String>>,
    stats: impl FnOnce() -> Result<Vec<String>>,
) -> Result<()> {
    let reply = match reply {
        Err(error) if error.downcast_ref::<Ack>().is_some_and(|ack| ack.code(5)) => {
            writeln!(out, "daemon    another MPD server, or an older music-cat")?;
            writeln!(out, "address   {address}")?;
            return Ok(());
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
    Ok(())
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
