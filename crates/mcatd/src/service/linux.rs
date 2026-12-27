//! systemd user unit.
#![cfg_attr(not(target_os = "linux"), allow(dead_code))]

use std::path::{Path, PathBuf};

use anyhow::{Context, bail};

use super::{Status, capture, check, kv};
use std::process::Command;

const UNIT: &str = "mcatd.service";

/// Who provides the unit that systemd loads.
#[derive(Debug, PartialEq, Eq)]
enum Origin {
    Missing,
    /// The file `install` writes in the user's config folder.
    Ours,
    /// Shipped by a deb or rpm package, or put in place by an administrator.
    Packaged,
    /// Declared by NixOS, home-manager or a Nix profile: the configuration owns it.
    Nix,
}

/// What systemd reports about the unit file.
struct UnitFile {
    origin: Origin,
    state: String,
}

fn systemctl(args: &[&str]) -> anyhow::Result<String> {
    check(Command::new("systemctl").arg("--user").args(args))
}

fn user_unit_dir() -> anyhow::Result<PathBuf> {
    Ok(directories::BaseDirs::new()
        .as_ref()
        .map(directories::BaseDirs::config_dir)
        .context("cannot locate the config directory")?
        .join("systemd/user"))
}

fn user_unit_path() -> anyhow::Result<PathBuf> {
    Ok(user_unit_dir()?.join(UNIT))
}

fn is_nix(path: &Path) -> bool {
    path.canonicalize()
        .as_deref()
        .unwrap_or(path)
        .starts_with("/nix/store")
}

/// Reads `systemctl show -p LoadState -p FragmentPath` output.
fn origin(text: &str, user_unit: &Path) -> Origin {
    let fragment = match (kv(text, "LoadState"), kv(text, "FragmentPath")) {
        (Some("loaded"), Some(fragment)) if !fragment.is_empty() => Path::new(fragment),
        _ => return Origin::Missing,
    };
    if fragment == user_unit && !user_unit.is_symlink() {
        Origin::Ours
    } else if is_nix(fragment) {
        Origin::Nix
    } else {
        Origin::Packaged
    }
}

fn show_unit_file() -> anyhow::Result<String> {
    systemctl(&[
        "show",
        UNIT,
        "-p",
        "LoadState",
        "-p",
        "FragmentPath",
        "-p",
        "UnitFileState",
    ])
}

fn unit_file() -> anyhow::Result<UnitFile> {
    let user_unit = user_unit_path()?;
    let mut text = show_unit_file()?;
    if origin(&text, &user_unit) == Origin::Missing {
        // A package installed since login, such as a Nix profile, is seen only after a reload.
        systemctl(&["daemon-reload"])?;
        text = show_unit_file()?;
    }
    Ok(UnitFile {
        origin: origin(&text, &user_unit),
        state: kv(&text, "UnitFileState").unwrap_or_default().to_owned(),
    })
}

/// A Nix configuration enables its units with links into the store; `systemctl enable`
/// links to the unit's path in the profile instead.
fn enabled_by_hand() -> anyhow::Result<bool> {
    let link = user_unit_dir()?.join("default.target.wants").join(UNIT);
    Ok(std::fs::read_link(link).is_ok_and(|target| !target.starts_with("/nix/store")))
}

fn unit_text(exe: &Path) -> String {
    // systemd parses C-style escapes and expands % specifiers in ExecStart.
    let exe = exe
        .display()
        .to_string()
        .replace('\\', "\\\\")
        .replace('"', "\\\"")
        .replace('%', "%%")
        .replace('\n', "\\n")
        .replace('\r', "\\r")
        .replace('\t', "\\t");
    format!(
        "\
[Unit]
Description=music-cat daemon (MPD-compatible music player)
After=network-online.target sound.target

[Service]
ExecStart=\"{exe}\"
Restart=on-failure

[Install]
WantedBy=default.target
"
    )
}

pub fn install(exe: &Path) -> anyhow::Result<()> {
    let unit = user_unit_path()?;
    let file = unit_file()?;
    match file.origin {
        // A packaged unit already points at the packaged binary: enable it instead
        // of shadowing it with a second copy.
        Origin::Packaged => return systemctl(&["enable", "--now", UNIT]).map(drop),
        // The configuration decides whether it starts at login; only a Nix profile,
        // which installs units without enabling them, leaves that to the user.
        Origin::Nix if file.state == "disabled" => {
            return systemctl(&["enable", "--now", UNIT]).map(drop);
        }
        Origin::Nix => return start(),
        Origin::Missing if unit.is_symlink() => {
            bail!("{} is a link to a missing unit", unit.display())
        }
        Origin::Missing | Origin::Ours => {}
    }
    std::fs::create_dir_all(unit.parent().context("unit path has no parent")?)?;
    std::fs::write(&unit, unit_text(exe))
        .with_context(|| format!("cannot write {}", unit.display()))?;
    systemctl(&["daemon-reload"])?;
    systemctl(&["enable", UNIT])?;
    // restart, not start: a running instance may come from the previous binary.
    systemctl(&["restart", UNIT])?;
    Ok(())
}

pub fn uninstall() -> anyhow::Result<()> {
    match unit_file()?.origin {
        Origin::Missing => {}
        Origin::Ours => {
            systemctl(&["disable", "--now", UNIT])?;
            std::fs::remove_file(user_unit_path()?)?;
            systemctl(&["daemon-reload"])?;
        }
        Origin::Packaged => {
            systemctl(&["disable", "--now", UNIT])?;
        }
        Origin::Nix if enabled_by_hand()? => {
            systemctl(&["disable", "--now", UNIT])?;
        }
        Origin::Nix => {
            stop()?;
            eprintln!(
                "mcatd service: {UNIT} belongs to your Nix configuration: remove it there to stop it starting at login"
            );
        }
    }
    Ok(())
}

pub fn start() -> anyhow::Result<()> {
    systemctl(&["start", UNIT]).map(drop)
}

pub fn stop() -> anyhow::Result<()> {
    systemctl(&["stop", UNIT]).map(drop)
}

pub fn status() -> anyhow::Result<Status> {
    let out = capture(Command::new("systemctl").args([
        "--user",
        "show",
        UNIT,
        "-p",
        "LoadState",
        "-p",
        "ActiveState",
        "-p",
        "ExecStart",
        "-p",
        "UnitFileState",
    ]))?;
    if !out.status.success() {
        bail!(
            "systemctl show failed: {}",
            String::from_utf8_lossy(&out.stderr).trim()
        );
    }
    Ok(parse_show(&String::from_utf8_lossy(&out.stdout)))
}

/// `systemctl show` exits 0 for unknown units and reports `LoadState=not-found`.
fn parse_show(text: &str) -> Status {
    if kv(text, "LoadState") != Some("loaded") {
        return Status {
            exe: None,
            enabled: false,
            running: false,
        };
    }
    // ExecStart={ path=/usr/bin/x ; argv[]=/usr/bin/x ; ignore_errors=no ; ... }
    let exe = kv(text, "ExecStart")
        .and_then(|v| v.split_once("path=")?.1.split_once(" ; argv[]="))
        .map(|(p, _)| p.to_string());
    Status {
        exe,
        // `static` units cannot be enabled and `enabled-runtime` is gone after a reboot.
        enabled: kv(text, "UnitFileState") == Some("enabled"),
        running: kv(text, "ActiveState") == Some("active"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unit_runs_current_exe_and_restarts_on_failure() {
        let t = unit_text(Path::new(r#"/opt/my app % "$"\/mcatd"#));
        assert!(t.contains(r#"ExecStart="/opt/my app %% \"$\"\\/mcatd""#));
        assert!(t.contains("After=network-online.target sound.target\n"));
        assert!(t.contains("Restart=on-failure\n"));
        assert!(t.contains("WantedBy=default.target\n"));
    }

    #[cfg(unix)]
    #[test]
    fn unit_origin() {
        let dir = tempfile::tempdir().unwrap();
        let user_unit = dir.path().join(UNIT);
        let show = |path: &Path| format!("LoadState=loaded\nFragmentPath={}\n", path.display());
        assert_eq!(
            origin("LoadState=not-found\nFragmentPath=\n", &user_unit),
            Origin::Missing
        );
        std::fs::write(&user_unit, "").unwrap();
        assert_eq!(origin(&show(&user_unit), &user_unit), Origin::Ours);
        let packaged = Path::new("/usr/lib/systemd/user").join(UNIT);
        assert_eq!(origin(&show(&packaged), &user_unit), Origin::Packaged);
        let nix = Path::new("/nix/store/0000-music-cat/lib/systemd/user").join(UNIT);
        assert_eq!(origin(&show(&nix), &user_unit), Origin::Nix);
        // home-manager puts a link in the user's folder.
        std::fs::remove_file(&user_unit).unwrap();
        std::os::unix::fs::symlink(dir.path().join("elsewhere"), &user_unit).unwrap();
        assert_eq!(origin(&show(&user_unit), &user_unit), Origin::Packaged);
    }

    #[test]
    fn show_output_parsing() {
        let loaded = "LoadState=loaded\nActiveState=active\nUnitFileState=enabled\nExecStart={ path=/opt/music & cat/mcatd ; argv[]=/opt/music & cat/mcatd ; ignore_errors=no }\n";
        let s = parse_show(loaded);
        assert_eq!(s.exe.as_deref(), Some("/opt/music & cat/mcatd"));
        assert!(s.running && s.enabled);
        // deb/rpm ship the unit disabled.
        let packaged = loaded
            .replace("=enabled", "=disabled")
            .replace("=active", "=inactive");
        let s = parse_show(&packaged);
        assert!(s.exe.is_some() && !s.enabled && !s.running);
        assert!(!parse_show(&loaded.replace("=enabled", "=static")).enabled);
        assert!(!parse_show(&loaded.replace("=active", "=failed")).running);
        assert!(
            parse_show("LoadState=not-found\nActiveState=inactive\n")
                .exe
                .is_none()
        );
    }
}
