use std::env;
use std::fmt;
use std::io::{self, BufRead, BufReader, IsTerminal, Write};
use std::net::TcpStream;
use std::path::Path;
use std::process::ExitCode;
use std::time::Duration;

use anyhow::{Context, Result, bail, ensure};
use clap::{Parser, Subcommand};

#[derive(Parser)]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// Find and manage duplicate music folders
    Dupes {
        /// Start a new duplicate search
        #[arg(long, conflicts_with = "trash")]
        rescan: bool,
        /// Move copies from this group to the trash
        #[arg(long, value_name = "N")]
        trash: Option<usize>,
        /// Keep this numbered root (default 1)
        #[arg(long, requires = "trash", value_name = "K")]
        keep: Option<usize>,
    },
}

fn main() -> ExitCode {
    match run(Cli::parse()) {
        Ok(true) => ExitCode::SUCCESS,
        Ok(false) => ExitCode::FAILURE,
        Err(error) => {
            eprintln!("{error:#}");
            ExitCode::FAILURE
        }
    }
}

fn run(cli: Cli) -> Result<bool> {
    let Command::Dupes {
        rescan,
        trash,
        keep,
    } = cli.command;
    let mut connection = Connection::connect()?;
    let mut status = connection.status()?;
    if let Some(index) = trash {
        return trash_group(&mut connection, &status, index, keep.unwrap_or(1));
    }

    if !rescan && status.state == State::Done {
        eprintln!("Using the daemon's finished search. Run mcat dupes --rescan for a new search.");
    } else {
        if rescan {
            loop {
                wait(&mut connection, status)?;
                if connection.start_scan()? {
                    break;
                }
                status = connection.status()?;
            }
            status = connection.status()?;
        } else if !status.state.busy() {
            connection.start_scan()?;
            status = connection.status()?;
        }
        status = wait(&mut connection, status)?;
    }
    ensure_done(status.state, "Duplicate search")?;
    list_groups(&status.groups);
    Ok(true)
}

fn list_groups(groups: &[Group]) {
    let (mut songs, mut bytes) = (0, 0);
    for group in groups {
        let root = group.roots.first().map_or("", String::as_str);
        let name = Path::new(root)
            .file_name()
            .and_then(|name| name.to_str())
            .unwrap_or(root);
        println!(
            "[{}] {}   {} songs, {}",
            group.index,
            display_path(name),
            group.songs,
            format_size(group.bytes)
        );
        for (index, root) in group.roots.iter().enumerate() {
            let default = if index == 0 { " (default to keep)" } else { "" };
            println!("  {}  {}{default}", index + 1, display_path(root));
        }
        songs += group.songs;
        bytes += group.bytes;
    }
    println!(
        "Total: {} groups, {songs} songs, {}",
        groups.len(),
        format_size(bytes)
    );
}

fn trash_group(
    connection: &mut Connection,
    status: &Status,
    index: usize,
    keep: usize,
) -> Result<bool> {
    ensure!(
        status.state == State::Done,
        "No finished duplicate search. Run mcat dupes first."
    );
    let scan = status.scan.context("Missing duplicate search ID")?;
    let group = status
        .groups
        .iter()
        .find(|group| group.index == index)
        .with_context(|| format!("No duplicate group [{index}]. Run mcat dupes to list groups."))?;
    ensure!(
        (1..=group.roots.len()).contains(&keep),
        "Choose a root from 1 to {} with --keep.",
        group.roots.len()
    );
    let keep = keep - 1;

    ensure!(
        connection
            .command("commands")?
            .iter()
            .any(|line| line == "command: mcat_dupes_trash"),
        "This server does not offer mcat_dupes_trash on this connection. Run mcat on the daemon host."
    );

    let (mut songs, mut copies) = (0, 0usize);
    for line in connection.command(&format!("mcat_dupes_songs {scan} {index}"))? {
        if line.starts_with("size: ") {
            songs += 1;
        } else if line.starts_with("copy: ") {
            copies += 1;
        }
    }
    println!("Folder kept: {}", display_path(&group.roots[keep]));
    println!("Folders to empty:");
    for (index, root) in group.roots.iter().enumerate() {
        if index != keep {
            println!("  {}", display_path(root));
        }
    }
    println!(
        "Move up to {} songs, {}",
        copies.saturating_sub(songs),
        format_size(group.bytes)
    );
    println!("You can restore them from the trash. Disk space is freed when you empty it.");
    print!("Move to trash? [y/N] ");
    io::stdout().flush()?;
    let mut answer = String::new();
    io::stdin().read_line(&mut answer)?;
    if !io::stdin().is_terminal() || answer.is_empty() {
        println!();
    }
    if !confirmed(&answer) {
        return Ok(true);
    }

    connection.command(&format!("mcat_dupes_trash {scan} {index} {keep}"))?;
    let status = connection.status()?;
    let status = wait(connection, status)?;
    ensure!(
        status.scan == Some(scan),
        "The daemon replaced the duplicate search before the trash report could be read."
    );
    let moved = status.moved.context("Missing duplicate trash report")?;
    println!("Moved {moved} songs to the trash.");
    for (path, reason) in &status.skipped {
        println!(
            "Skipped {}: {}",
            display_path(path),
            escape_controls(reason)
        );
    }
    ensure_done(status.state, "Moving to trash")?;
    Ok(status.skipped.is_empty())
}

fn confirmed(answer: &str) -> bool {
    matches!(answer.trim().to_ascii_lowercase().as_str(), "y" | "yes")
}

fn display_path(path: &str) -> String {
    if path.is_empty() {
        "Music library".into()
    } else {
        escape_controls(path)
    }
}

fn escape_controls(text: &str) -> String {
    let mut escaped = String::new();
    for ch in text.chars() {
        if ch.is_control() {
            escaped.extend(ch.escape_default());
        } else {
            escaped.push(ch);
        }
    }
    escaped
}

fn format_size(bytes: u64) -> String {
    match bytes {
        0..1_000 => format!("{bytes} B"),
        1_000..1_000_000 => format!("{:.1} KB", bytes as f64 / 1_000.0),
        1_000_000..1_000_000_000 => format!("{:.1} MB", bytes as f64 / 1_000_000.0),
        _ => format!("{:.1} GB", bytes as f64 / 1_000_000_000.0),
    }
}

fn ensure_done(state: State, operation: &str) -> Result<()> {
    match state {
        State::Done => Ok(()),
        State::Cancelled => bail!("{operation} was cancelled."),
        State::Failed => bail!("{operation} failed."),
        _ => bail!("{operation} did not finish."),
    }
}

fn wait(connection: &mut Connection, mut status: Status) -> Result<Status> {
    let terminal = io::stderr().is_terminal();
    while status.state.busy() {
        if terminal {
            match status.state {
                State::Scanning => eprint!(
                    "\rComparing files… {} of {}\x1b[K",
                    format_size(status.done),
                    format_size(status.total)
                ),
                _ => eprint!(
                    "\rMoving to trash… {} of {}\x1b[K",
                    status.done, status.total
                ),
            }
        }
        let next = connection.idle(terminal).and_then(|()| connection.status());
        if terminal && !next.as_ref().is_ok_and(|status| status.state.busy()) {
            eprint!("\r\x1b[K");
        }
        status = next?;
    }
    Ok(status)
}

struct Connection(BufReader<TcpStream>);

impl Connection {
    fn connect() -> Result<Self> {
        let host = env::var("MPD_HOST").unwrap_or_else(|_| "127.0.0.1".into());
        let port = env::var("MPD_PORT")
            .map_or(Ok(6600), |port| port.parse())
            .context("Invalid MPD_PORT")?;
        let stream = TcpStream::connect((host.as_str(), port))
            .with_context(|| format!("Could not connect to MPD at {host}:{port}"))?;
        let mut connection = Self(BufReader::new(stream));
        ensure!(
            connection.read_line()?.starts_with("OK MPD "),
            "Invalid MPD greeting"
        );
        Ok(connection)
    }

    fn send(&mut self, command: &str) -> io::Result<()> {
        self.0
            .get_mut()
            .write_all(format!("{command}\n").as_bytes())
    }

    fn read_line(&mut self) -> Result<String> {
        let mut line = String::new();
        self.0.read_line(&mut line)?;
        ensure!(line.pop() == Some('\n'), "MPD closed the connection");
        Ok(line)
    }

    fn reply(&mut self, command: &str) -> Result<Vec<String>> {
        let mut lines = Vec::new();
        loop {
            let line = self.read_line()?;
            if line == "OK" {
                return Ok(lines);
            }
            if line.starts_with("ACK ") {
                return Err(Ack {
                    command: command.split(' ').next().unwrap_or_default().into(),
                    line,
                }
                .into());
            }
            lines.push(line);
        }
    }

    fn command(&mut self, command: &str) -> Result<Vec<String>> {
        self.send(command)?;
        self.reply(command)
    }

    fn status(&mut self) -> Result<Status> {
        let lines = self.command("mcat_dupes")?;
        Status::parse(lines.iter().map(String::as_str))
    }

    fn start_scan(&mut self) -> Result<bool> {
        match self.command("mcat_dupes_scan") {
            Ok(_) => Ok(true),
            Err(error) if error.downcast_ref::<Ack>().is_some_and(|ack| ack.code(56)) => Ok(false),
            Err(error) => Err(error),
        }
    }

    fn idle(&mut self, terminal: bool) -> Result<()> {
        self.send("idle mcat_dupes")?;
        if terminal {
            // Wait for readability so a timeout cannot consume part of a reply.
            self.0
                .get_ref()
                .set_read_timeout(Some(Duration::from_secs(1)))?;
            let ready = self.0.fill_buf().map(|_| ());
            self.0.get_ref().set_read_timeout(None)?;
            match ready {
                Err(error)
                    if matches!(
                        error.kind(),
                        io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut
                    ) =>
                {
                    self.send("noidle")?;
                }
                ready => ready?,
            }
        }
        self.reply("idle")?;
        Ok(())
    }
}

#[derive(Debug)]
struct Ack {
    command: String,
    line: String,
}

impl Ack {
    fn code(&self, code: u16) -> bool {
        self.line
            .strip_prefix("ACK [")
            .and_then(|line| line.split_once('@'))
            .and_then(|(code, _)| code.parse().ok())
            == Some(code)
    }
}

impl fmt::Display for Ack {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if self.code(5) && self.command == "mcat_dupes" {
            writeln!(
                f,
                "This server does not support duplicate searches (mcat_dupes requires mcatd)."
            )?;
        } else if (self.code(4) || self.code(5)) && self.command == "mcat_dupes_trash" {
            writeln!(
                f,
                "Moving duplicates to the trash requires a local mcatd connection."
            )?;
        }
        f.write_str(&escape_controls(&self.line))
    }
}

impl std::error::Error for Ack {}

#[derive(Clone, Copy, Default, PartialEq, Eq)]
enum State {
    #[default]
    Idle,
    Scanning,
    Trashing,
    Done,
    Cancelled,
    Failed,
}

impl State {
    fn busy(self) -> bool {
        matches!(self, Self::Scanning | Self::Trashing)
    }
}

#[derive(Default)]
struct Status {
    state: State,
    scan: Option<u64>,
    done: u64,
    total: u64,
    moved: Option<u64>,
    skipped: Vec<(String, String)>,
    groups: Vec<Group>,
}

#[derive(Default)]
struct Group {
    index: usize,
    songs: u64,
    bytes: u64,
    roots: Vec<String>,
}

impl Status {
    fn parse<'a>(lines: impl IntoIterator<Item = &'a str>) -> Result<Self> {
        let mut status = Self::default();
        let mut state = None;
        let mut skipped = None;
        for line in lines {
            let Some((key, value)) = line.split_once(": ") else {
                continue;
            };
            match key {
                "state" => {
                    state = Some(match value {
                        "idle" => State::Idle,
                        "scanning" => State::Scanning,
                        "trashing" => State::Trashing,
                        "done" => State::Done,
                        "cancelled" => State::Cancelled,
                        "failed" => State::Failed,
                        _ => bail!("Unknown duplicate search state"),
                    })
                }
                "scan" => status.scan = Some(value.parse()?),
                "done" => status.done = value.parse()?,
                "total" => status.total = value.parse()?,
                "moved" => status.moved = Some(value.parse()?),
                "skipped" => skipped = Some(value),
                "reason" => {
                    if let Some(path) = skipped.take() {
                        status.skipped.push((path.into(), value.into()));
                    }
                }
                "group" => status.groups.push(Group {
                    index: value.parse()?,
                    ..Group::default()
                }),
                _ => {
                    if let Some(group) = status.groups.last_mut() {
                        match key {
                            "songs" => group.songs = value.parse()?,
                            "bytes" => group.bytes = value.parse()?,
                            "root" => group.roots.push(value.into()),
                            _ => {}
                        }
                    }
                }
            }
        }
        status.state = state.context("Missing duplicate search state")?;
        Ok(status)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_groups_and_skipped_paths() {
        let reply = concat!(
            "scan: 42\nstate: done\nmoved: 3\n",
            "skipped: a: b\nreason: copy changed\nskipped: c\nreason: in use\n",
            "group: 0\nsongs: 2\nbytes: 32\nroot: NAS/a: b\nroot: backup/a: b\n",
            "group: 3\nsongs: 1\nbytes: 4\nroot: c\nroot: backup/c",
        );
        let status = Status::parse(reply.split('\n')).unwrap();
        assert!(status.state == State::Done);
        assert_eq!(status.scan, Some(42));
        assert_eq!(status.moved, Some(3));
        assert_eq!(
            status.skipped,
            [
                ("a: b".into(), "copy changed".into()),
                ("c".into(), "in use".into())
            ]
        );
        assert_eq!(status.groups.len(), 2);
        assert_eq!(status.groups[0].index, 0);
        assert_eq!(status.groups[1].index, 3);
        assert_eq!(status.groups[0].roots, ["NAS/a: b", "backup/a: b"]);
        assert_eq!(status.groups[0].songs, 2);
        assert_eq!(status.groups[0].bytes, 32);
        assert_eq!(display_path("NAS/Ça\tb\x1b"), "NAS/Ça\\tb\\u{1b}");
    }

    #[test]
    fn requires_explicit_confirmation() {
        for answer in ["y", "yes", "yes\n", " y ", "Y", "YES"] {
            assert!(confirmed(answer));
        }
        for answer in ["", "\n", "n", "yes please"] {
            assert!(!confirmed(answer));
        }
    }
}
