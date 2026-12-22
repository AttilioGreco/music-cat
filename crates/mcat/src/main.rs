use std::env;
use std::fmt;
use std::io::{self, BufRead, BufReader, IsTerminal, Write};
use std::net::TcpStream;
use std::path::Path;
use std::process::ExitCode;
use std::time::Duration;

use anyhow::{Context, Result, bail, ensure};
use clap::{Parser, Subcommand};

mod jobs;
mod status;
mod tag;

#[derive(Parser)]
#[command(version = mcat_version::LONG)]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// Show which daemon is running and its build information
    Status,
    /// Preview MusicBrainz tag proposals for a folder or song
    Tag(tag::Args),
    /// Follow and manage the queue of tag fixes
    Jobs(jobs::Args),
    /// Find and manage duplicate music folders
    Dupes {
        /// Find alternate pressings of the same album
        #[arg(long)]
        editions: bool,
        /// Start a new duplicate search
        #[arg(long, conflicts_with = "trash_action")]
        rescan: bool,
        /// Move copies from this group to the trash
        #[arg(long, value_name = "N", group = "trash_action")]
        trash: Option<usize>,
        /// Move other copies from every duplicate group to the trash without prompting
        #[arg(long, group = "trash_action", conflicts_with = "editions")]
        trash_all: bool,
        /// Keep this numbered root or edition (default 1)
        #[arg(long, requires = "trash_action", value_name = "K")]
        keep: Option<usize>,
    },
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Mode {
    Dupes,
    Editions,
}

impl Mode {
    fn prefix(self) -> &'static str {
        match self {
            Self::Dupes => "mcat_dupes",
            Self::Editions => "mcat_editions",
        }
    }

    fn label(self) -> &'static str {
        match self {
            Self::Dupes => "duplicate",
            Self::Editions => "edition",
        }
    }

    fn invocation(self) -> &'static str {
        match self {
            Self::Dupes => "mcat dupes",
            Self::Editions => "mcat dupes --editions",
        }
    }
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
    let (editions, rescan, trash, trash_all, keep) = match cli.command {
        Command::Status => return status::run(),
        Command::Tag(args) => return args.run(),
        Command::Jobs(args) => return args.run(),
        Command::Dupes {
            editions,
            rescan,
            trash,
            trash_all,
            keep,
        } => (editions, rescan, trash, trash_all, keep.unwrap_or(1)),
    };
    let mode = if editions {
        Mode::Editions
    } else {
        Mode::Dupes
    };
    let mut connection = Connection::connect()?;
    let mut status = connection.status(mode)?;
    if let Some(index) = trash {
        return trash_group(&mut connection, mode, &status, index, keep);
    }
    if trash_all {
        let scan = finished_scan(mode, &status)?;
        let command = trash_all_command(&status, scan, keep)?;
        ensure_trash_command(&mut connection, "mcat_dupes_trash_all")?;
        return run_trash(&mut connection, mode, scan, &command);
    }

    if !rescan && status.state == State::Done {
        eprintln!(
            "Using the daemon's finished search. Run {} --rescan for a new search.",
            mode.invocation()
        );
    } else {
        if rescan {
            loop {
                wait(&mut connection, mode, status)?;
                if connection.start_scan(mode)? {
                    break;
                }
                status = connection.status(mode)?;
            }
            status = connection.status(mode)?;
        } else if !status.state.busy() {
            connection.start_scan(mode)?;
            status = connection.status(mode)?;
        }
        status = wait(&mut connection, mode, status)?;
    }
    match mode {
        Mode::Dupes => {
            ensure_done(status.state, "Duplicate search")?;
            list_groups(&status.groups);
        }
        Mode::Editions => {
            ensure_done(status.state, "Edition search")?;
            list_editions(&status.groups);
        }
    }
    Ok(true)
}

fn list_editions(groups: &[Group]) {
    let (mut extra, mut bytes) = (0, 0);
    for group in groups {
        let Some(first) = group.editions.first() else {
            continue;
        };
        println!(
            "[{}] {} – {}   {} editions, {} to free",
            group.index,
            escape_controls(&group.artist),
            escape_controls(&group.title),
            group.editions.len(),
            format_size(first.frees)
        );
        for (index, edition) in group.editions.iter().enumerate() {
            let folder = edition.folders.first().map_or("", String::as_str);
            let folders = if edition.folders.len() > 1 {
                format!(" (+{} folders)", edition.folders.len() - 1)
            } else {
                String::new()
            };
            let quality = if edition.lossless {
                "lossless".into()
            } else {
                format!("{} kbps", edition.bitrate)
            };
            let default = if index == 0 { " (default to keep)" } else { "" };
            println!(
                "  {}  {}{folders}   {} songs, {quality}{default}{}",
                index + 1,
                display_path(folder),
                edition.songs,
                edition.stays_note()
            );
        }
        extra += group.editions.len() - 1;
        bytes += first.frees;
    }
    println!(
        "Total: {} groups, {extra} extra editions, {} to free",
        groups.len(),
        format_size(bytes)
    );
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
    mode: Mode,
    status: &Status,
    index: usize,
    keep: usize,
) -> Result<bool> {
    let label = mode.label();
    let invocation = mode.invocation();
    let scan = finished_scan(mode, status)?;
    let group = status
        .groups
        .iter()
        .find(|group| group.index == index)
        .with_context(|| format!("No {label} group [{index}]. Run {invocation} to list groups."))?;
    let edition = match mode {
        Mode::Dupes => {
            ensure!(
                (1..=group.roots.len()).contains(&keep),
                "Choose a root from 1 to {} with --keep.",
                group.roots.len()
            );
            None
        }
        Mode::Editions => Some(group.edition_to_keep(keep)?),
    };

    let command = format!("{}_trash", mode.prefix());
    ensure_trash_command(connection, &command)?;

    let request = if let Some(edition) = edition {
        print_edition_trash(group, edition);
        edition_trash_command(scan, group, edition)
    } else {
        let keep = keep - 1;
        print_dupe_trash(connection, scan, group, keep)?;
        format!("{command} {scan} {index} {keep}")
    };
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

    run_trash(connection, mode, scan, &request)
}

fn edition_trash_command(scan: u64, group: &Group, kept: &Edition) -> String {
    use std::fmt::Write as _;

    let mut command = format!("mcat_editions_trash {scan} {} {}", group.index, kept.index);
    for edition in &group.editions {
        write!(command, " {}", edition.index).unwrap();
    }
    command
}

fn finished_scan(mode: Mode, status: &Status) -> Result<u64> {
    let label = mode.label();
    let invocation = mode.invocation();
    ensure!(
        status.state == State::Done,
        "No finished {label} search. Run {invocation} first."
    );
    status
        .scan
        .with_context(|| format!("Missing {label} search ID"))
}

fn trash_all_command(status: &Status, scan: u64, keep: usize) -> Result<String> {
    use std::fmt::Write as _;

    ensure!(!status.groups.is_empty(), "No duplicate groups to trash.");
    let mut command = format!("mcat_dupes_trash_all {scan}");
    for group in &status.groups {
        ensure!(
            (1..=group.roots.len()).contains(&keep),
            "--keep {keep} is out of range for duplicate group [{}]. Choose a root from 1 to {}.",
            group.index,
            group.roots.len()
        );
        write!(command, " {}:{}", group.index, keep - 1)?;
    }
    Ok(command)
}

fn ensure_trash_command(connection: &mut Connection, command: &str) -> Result<()> {
    let advertised = format!("command: {command}");
    ensure!(
        connection
            .command("commands")?
            .iter()
            .any(|line| line == &advertised),
        "This server does not offer {command} on this connection. Run mcat on the daemon host."
    );
    Ok(())
}

fn run_trash(connection: &mut Connection, mode: Mode, scan: u64, command: &str) -> Result<bool> {
    let label = mode.label();
    connection.command(command)?;
    let status = connection.status(mode)?;
    let status = wait(connection, mode, status)?;
    ensure!(
        status.scan == Some(scan),
        "The daemon replaced the {label} search before the trash report could be read."
    );
    let moved = status
        .moved
        .with_context(|| format!("Missing {label} trash report"))?;
    println!("Moved {moved} songs to the trash.");
    for (path, reason) in &status.skipped {
        println!(
            "Skipped {}: {}",
            display_path(path),
            escape_controls(reason)
        );
    }
    if mode == Mode::Editions
        && moved == 0
        && status
            .skipped
            .iter()
            .any(|(_, reason)| reason == "kept file does not play to the end")
    {
        println!(
            "Nothing was moved: the edition to keep has damaged songs. Choose another one with --keep."
        );
    }
    if status.stopped {
        println!("Stopped before the end: some copies were not moved.");
    }
    ensure_done(status.state, "Moving to trash")?;
    Ok(status.skipped.is_empty() && !status.stopped)
}

fn print_dupe_trash(
    connection: &mut Connection,
    scan: u64,
    group: &Group,
    keep: usize,
) -> Result<()> {
    let (mut songs, mut copies) = (0, 0usize);
    for line in connection.command(&format!("mcat_dupes_songs {scan} {}", group.index))? {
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
    Ok(())
}

fn print_edition_trash(group: &Group, kept: &Edition) {
    println!("Edition kept: {}", escape_controls(&kept.album));
    for folder in &kept.folders {
        println!("  {}", display_path(folder));
    }
    println!("Folders to empty:");
    for edition in &group.editions {
        if edition.index != kept.index {
            for folder in &edition.folders {
                println!("  {}", display_path(folder));
            }
        }
    }
    println!(
        "Move up to {}{}",
        format_size(kept.frees),
        kept.stays_note()
    );
    println!("The tracks match by title and length. Pressings can sound different.");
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

fn wait(connection: &mut Connection, mode: Mode, mut status: Status) -> Result<Status> {
    let terminal = io::stderr().is_terminal();
    while status.state.busy() {
        if terminal {
            match (mode, status.state) {
                (Mode::Editions, State::Scanning) => eprint!("\rComparing albums…\x1b[K"),
                (Mode::Editions, State::Trashing) if status.done == 0 => {
                    eprint!("\rChecking the songs to keep…\x1b[K");
                }
                (_, State::Scanning) => eprint!(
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
        let next = connection
            .idle("mcat_dupes", terminal)
            .and_then(|()| connection.status(mode));
        if terminal && !next.as_ref().is_ok_and(|status| status.state.busy()) {
            eprint!("\r\x1b[K");
        }
        status = next?;
    }
    Ok(status)
}

fn mpd_endpoint() -> Result<(String, u16)> {
    let host = env::var("MPD_HOST").unwrap_or_else(|_| "127.0.0.1".into());
    let port = env::var("MPD_PORT")
        .map_or(Ok(6600), |port| port.parse())
        .context("Invalid MPD_PORT")?;
    Ok((host, port))
}

fn display_address(host: &str, port: u16) -> String {
    let host = escape_controls(host);
    if host.contains(':') {
        format!("[{host}]:{port}")
    } else {
        format!("{host}:{port}")
    }
}

struct Connection {
    reader: BufReader<TcpStream>,
}

impl Connection {
    fn connect() -> Result<Self> {
        let (host, port) = mpd_endpoint()?;
        Self::connect_to(&host, port)
    }

    fn connect_to(host: &str, port: u16) -> Result<Self> {
        let stream = TcpStream::connect((host, port)).with_context(|| {
            format!(
                "Could not connect to MPD at {}",
                display_address(host, port)
            )
        })?;
        let mut connection = Self {
            reader: BufReader::new(stream),
        };
        ensure!(
            connection.read_line()?.starts_with("OK MPD "),
            "Invalid MPD greeting"
        );
        Ok(connection)
    }

    fn send(&mut self, command: &str) -> io::Result<()> {
        self.reader
            .get_mut()
            .write_all(format!("{command}\n").as_bytes())
    }

    fn read_line(&mut self) -> Result<String> {
        let mut line = String::new();
        self.reader.read_line(&mut line)?;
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

    fn status(&mut self, mode: Mode) -> Result<Status> {
        let lines = self.command(mode.prefix())?;
        Status::parse(mode, lines.iter().map(String::as_str))
    }

    fn start_scan(&mut self, mode: Mode) -> Result<bool> {
        match self.command(&format!("{}_scan", mode.prefix())) {
            Ok(_) => Ok(true),
            Err(error) if error.downcast_ref::<Ack>().is_some_and(|ack| ack.code(56)) => Ok(false),
            Err(error) => Err(error),
        }
    }

    fn idle(&mut self, subsystem: &str, terminal: bool) -> Result<()> {
        self.send(&format!("idle {subsystem}"))?;
        if terminal {
            // Wait for readability so a timeout cannot consume part of a reply.
            self.reader
                .get_ref()
                .set_read_timeout(Some(Duration::from_secs(1)))?;
            let ready = self.reader.fill_buf().map(|_| ());
            self.reader.get_ref().set_read_timeout(None)?;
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

    fn message(&self) -> Option<&str> {
        self.line.split_once("} ").map(|(_, message)| message)
    }
}

impl fmt::Display for Ack {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if self.command.starts_with("mcat_tag") && self.code(4) {
            writeln!(f, "mcat tag works only on the daemon's machine.")?;
        } else if self.code(5)
            && let Some(label) = match self.command.as_str() {
                "mcat_dupes" => Some("duplicate"),
                "mcat_editions" => Some("edition"),
                "mcat_tag" | "mcat_tag_search" | "mcat_tag_tracks" => Some("tag"),
                _ => None,
            }
        {
            writeln!(
                f,
                "This server does not support {label} searches ({} requires mcatd).",
                self.command
            )?;
        } else if (self.code(4) || self.code(5))
            && matches!(
                self.command.as_str(),
                "mcat_dupes_trash" | "mcat_dupes_trash_all" | "mcat_editions_trash"
            )
        {
            let items = if self.command == "mcat_editions_trash" {
                "editions"
            } else {
                "duplicates"
            };
            writeln!(
                f,
                "Moving {items} to the trash requires a local mcatd connection."
            )?;
        }
        f.write_str(&escape_controls(&self.line))
    }
}

impl std::error::Error for Ack {}

fn value<'a>(lines: &'a [String], key: &str) -> &'a str {
    lines
        .iter()
        .filter_map(|line| line.split_once(": "))
        .find_map(|(name, value)| (name == key).then_some(value))
        .unwrap_or_default()
}

fn number<T: std::str::FromStr>(lines: &[String], key: &str) -> Result<T> {
    value(lines, key)
        .parse()
        .ok()
        .with_context(|| format!("Invalid or missing {key} in MPD reply"))
}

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
    stopped: bool,
    skipped: Vec<(String, String)>,
    groups: Vec<Group>,
}

#[derive(Default)]
struct Group {
    index: usize,
    songs: u64,
    bytes: u64,
    roots: Vec<String>,
    artist: String,
    title: String,
    editions: Vec<Edition>,
}

impl Group {
    fn edition_to_keep(&self, position: usize) -> Result<&Edition> {
        position
            .checked_sub(1)
            .and_then(|index| self.editions.get(index))
            .with_context(|| {
                format!(
                    "Choose an edition from 1 to {} with --keep.",
                    self.editions.len()
                )
            })
    }

    fn parse_edition_field(&mut self, key: &str, value: &str) -> Result<()> {
        match key {
            "artist" => self.artist = value.into(),
            "title" => self.title = value.into(),
            "edition" => self.editions.push(Edition {
                index: value.parse()?,
                ..Edition::default()
            }),
            _ => {
                if let Some(edition) = self.editions.last_mut() {
                    match key {
                        "album" => edition.album = value.into(),
                        "songs" => edition.songs = value.parse()?,
                        "lossless" => edition.lossless = value == "1",
                        "bitrate" => edition.bitrate = value.parse()?,
                        "folder" => edition.folders.push(value.into()),
                        "frees" => edition.frees = value.parse()?,
                        "stays" => edition.stays = value.parse()?,
                        _ => {}
                    }
                }
            }
        }
        Ok(())
    }
}

#[derive(Default)]
struct Edition {
    index: usize,
    album: String,
    songs: u64,
    lossless: bool,
    bitrate: u64,
    folders: Vec<String>,
    frees: u64,
    stays: u64,
}

impl Edition {
    fn stays_note(&self) -> String {
        if self.stays == 0 {
            String::new()
        } else {
            format!(", {} songs of other editions would stay", self.stays)
        }
    }
}

impl Status {
    fn parse<'a>(mode: Mode, lines: impl IntoIterator<Item = &'a str>) -> Result<Self> {
        let label = mode.label();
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
                        _ => bail!("Unknown {label} search state"),
                    })
                }
                "scan" => status.scan = Some(value.parse()?),
                "done" => status.done = value.parse()?,
                "total" => status.total = value.parse()?,
                "moved" => status.moved = Some(value.parse()?),
                "stopped" => status.stopped = value == "1",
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
                        if mode == Mode::Editions {
                            group.parse_edition_field(key, value)?;
                            continue;
                        }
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
        status.state = state.with_context(|| format!("Missing {label} search state"))?;
        Ok(status)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_trash_all_flags() {
        for (flags, keep) in [
            (&["--trash-all"][..], None),
            (&["--trash-all", "--keep", "2"], Some(2)),
        ] {
            let cli =
                Cli::try_parse_from(["mcat", "dupes"].into_iter().chain(flags.iter().copied()))
                    .unwrap();
            assert!(
                matches!(cli.command, Command::Dupes { trash_all: true, keep: parsed, .. } if parsed == keep)
            );
        }
        for flags in [
            &["--trash-all", "--trash", "0"][..],
            &["--trash-all", "--editions"],
            &["--trash-all", "--rescan"],
            &["--keep", "2"],
        ] {
            assert!(
                Cli::try_parse_from(["mcat", "dupes"].into_iter().chain(flags.iter().copied()))
                    .is_err(),
                "{flags:?}"
            );
        }
        assert!(
            Cli::try_parse_from(["mcat", "dupes", "--editions", "--trash", "0", "--keep", "2"])
                .is_ok()
        );
    }

    #[test]
    fn trash_all_command_checks_keep_for_every_group() {
        let status = Status::parse(
            Mode::Dupes,
            [
                "scan: 42",
                "state: done",
                "group: 0",
                "root: a",
                "root: b",
                "root: c",
                "group: 3",
                "root: d",
                "root: e",
            ],
        )
        .unwrap();
        assert_eq!(
            trash_all_command(&status, 42, 1).unwrap(),
            "mcat_dupes_trash_all 42 0:0 3:0"
        );
        assert_eq!(
            trash_all_command(&status, 42, 2).unwrap(),
            "mcat_dupes_trash_all 42 0:1 3:1"
        );
        assert_eq!(
            trash_all_command(&status, 42, 3).unwrap_err().to_string(),
            "--keep 3 is out of range for duplicate group [3]. Choose a root from 1 to 2."
        );
    }

    #[test]
    fn edition_trash_command_includes_displayed_indices() {
        let status = Status::parse(
            Mode::Editions,
            [
                "scan: 42",
                "state: done",
                "group: 3",
                "edition: 2",
                "folder: USA",
                "edition: 5",
                "folder: Japan",
                "group: 4",
                "edition: 0",
                "folder: Other",
            ],
        )
        .unwrap();
        let group = &status.groups[0];
        let kept = group.edition_to_keep(2).unwrap();
        assert_eq!(
            edition_trash_command(42, group, kept),
            "mcat_editions_trash 42 3 5 2 5"
        );
    }

    #[test]
    fn parses_groups_and_skipped_paths() {
        let reply = concat!(
            "scan: 42\nstate: done\nmoved: 3\n",
            "skipped: a: b\nreason: copy changed\nskipped: c\nreason: in use\n",
            "group: 0\nsongs: 2\nbytes: 32\nroot: NAS/a: b\nroot: backup/a: b\n",
            "group: 3\nsongs: 1\nbytes: 4\nroot: c\nroot: backup/c",
        );
        let status = Status::parse(Mode::Dupes, reply.split('\n')).unwrap();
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
    fn parses_editions_and_maps_keep_positions() {
        let reply = concat!(
            "scan: 42\nstate: done\ngroup: 3\nartist: Led Zeppelin\ntitle: Coda\n",
            "edition: 2\nalbum: Coda (USA)\nsongs: 12\nbytes: 600\nlossless: 0\n",
            "bitrate: 320\nfolder: NAS/USA: Disc 1\nfolder: NAS/USA: Disc 2\nfrees: 480\nstays: 0\n",
            "edition: 5\nalbum: Coda (Japan)\nsongs: 8\nbytes: 480\nlossless: 1\n",
            "bitrate: 1200\nfolder: NAS/Japan\nfrees: 400\nstays: 4",
        );
        let status = Status::parse(Mode::Editions, reply.lines()).unwrap();
        let group = &status.groups[0];
        assert_eq!(group.index, 3);
        assert_eq!(group.artist, "Led Zeppelin");
        assert_eq!(group.title, "Coda");
        let first = group.edition_to_keep(1).unwrap();
        assert_eq!(first.index, 2);
        assert_eq!(first.album, "Coda (USA)");
        assert_eq!(first.songs, 12);
        assert_eq!(first.bitrate, 320);
        assert_eq!(first.folders, ["NAS/USA: Disc 1", "NAS/USA: Disc 2"]);
        assert_eq!(first.frees, 480);
        assert!(!first.lossless);
        let second = group.edition_to_keep(2).unwrap();
        assert_eq!(second.index, 5);
        assert!(second.lossless);
        assert_eq!(second.frees, 400);
        assert_eq!(second.stays, 4);
        assert!(group.edition_to_keep(0).is_err());
        assert!(group.edition_to_keep(3).is_err());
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
