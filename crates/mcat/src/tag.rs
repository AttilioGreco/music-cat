use std::collections::{BTreeMap, BTreeSet};
use std::io::{self, BufRead, IsTerminal, Write};
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail, ensure};
use chrono::{DateTime, Local};

use super::{Ack, Connection, State, confirmed, ensure_done, escape_controls, number, value};

#[derive(clap::Args)]
pub(super) struct Args {
    #[arg(value_name = "PATH", required_unless_present_any = ["undo", "undo_batch", "changes", "all", "queue"])]
    path: Option<String>,
    /// Select songs with this album tag (empty for songs without an album)
    #[arg(long, value_name = "ALBUM", requires = "path")]
    only: Option<String>,
    #[arg(long, value_name = "NAME", requires = "path")]
    artist: Option<String>,
    #[arg(long, value_name = "TITLE", requires = "path")]
    album: Option<String>,
    #[arg(long, value_name = "ID", requires = "path", conflicts_with_all = ["artist", "album"])]
    release: Option<String>,
    /// Show the song changes for proposal N
    #[arg(long, value_name = "N", requires = "path")]
    songs: Option<usize>,
    /// Preview proposal N and ask before writing its tags
    #[arg(long, value_name = "N", requires = "path", conflicts_with = "songs")]
    apply: Option<usize>,
    /// Preview change ID in reverse and ask before restoring its tags
    #[arg(
        long,
        value_name = "ID",
        conflicts_with_all = ["path", "changes", "undo_batch", "only", "artist", "album", "release", "songs", "apply"]
    )]
    undo: Option<u64>,
    /// Preview the changes of queue batch ID in reverse and ask before restoring them
    #[arg(
        long,
        value_name = "ID",
        conflicts_with_all = ["path", "changes", "only", "artist", "album", "release", "songs", "apply", "all", "queue"]
    )]
    undo_batch: Option<u64>,
    /// List recent tag changes
    #[arg(long, conflicts_with_all = ["path", "only", "artist", "album", "release", "songs", "apply"])]
    changes: bool,
    /// Queue every album for unattended fixing (follow it with mcat jobs)
    #[arg(long, conflicts_with_all = ["path", "only", "artist", "album", "release", "songs", "apply", "undo", "undo_batch", "changes"])]
    all: bool,
    /// Queue the albums in these folders for unattended fixing
    #[arg(long, value_name = "DIR", num_args = 1.., conflicts_with_all = ["path", "only", "artist", "album", "release", "songs", "apply", "undo", "undo_batch", "changes", "all"])]
    queue: Vec<String>,
    /// Queue albums that were already fixed too
    #[arg(long, conflicts_with_all = ["path", "only", "artist", "album", "release", "songs", "apply", "undo", "undo_batch", "changes"])]
    force: bool,
}

impl Args {
    pub(super) fn run(self) -> Result<bool> {
        let stdin = io::stdin();
        let stdout = io::stdout();
        let terminals = (stdin.is_terminal(), stdout.is_terminal());
        self.run_on(
            &mut Connection::connect()?,
            &mut stdout.lock(),
            stdin.lock(),
            terminals,
        )
    }

    fn run_on(
        self,
        connection: &mut Connection,
        out: &mut impl Write,
        input: impl BufRead,
        (stdin_terminal, stdout_terminal): (bool, bool),
    ) -> Result<bool> {
        if self.all || !self.queue.is_empty() {
            let force = if self.force { " --force" } else { "" };
            let mut command = format!("mcat_tag_queue_all{force}");
            if !self.all {
                command = format!("mcat_tag_queue_folders{force}");
                for folder in &self.queue {
                    let uri = library_uri(connection, folder)?;
                    command.push_str(&format!(" {}", mpd_quote(&uri)?));
                }
            }
            let queued = connection.command(&command)?;
            writeln!(
                out,
                "Queued {} albums in batch {}. Follow it with mcat jobs.",
                number::<u64>(&queued, "queued")?,
                number::<u64>(&queued, "batch")?
            )?;
            let done = number::<u64>(&queued, "done")?;
            if done > 0 {
                writeln!(
                    out,
                    "{done} albums were already fixed and were skipped (use --force to queue them again)."
                )?;
            }
            return Ok(true);
        }
        if let Some(batch) = self.undo_batch {
            return undo_batch(
                connection,
                out,
                (input, stdin_terminal && stdout_terminal),
                batch,
            );
        }
        if self.apply.is_some() || self.undo.is_some() || self.changes {
            ensure!(
                connection
                    .command("commands")?
                    .iter()
                    .any(|line| line == "command: mcat_tag_apply"),
                "This daemon cannot write tags from here: it must be up to date and run on this computer."
            );
        }
        if self.changes {
            print_history(out, &connection.command("mcat_tag_changes")?)?;
            return Ok(true);
        }
        if let Some(id) = self.undo {
            let change = connection.command(&format!("mcat_tag_changes {id}"))?;
            if value(&change, "state") == "running" {
                writeln!(out, "Change {id} is still running.")?;
                return Ok(false);
            }
            if number::<u8>(&change, "can_undo")? == 0 {
                writeln!(out, "There is nothing left to undo.")?;
                return Ok(true);
            }
            let mut files = print_undo(out, &change)?;
            files.sort_unstable();
            let count = files.len();
            return write_tags(
                connection,
                out,
                (input, stdin_terminal && stdout_terminal),
                &format!("mcat_tag_undo {id}"),
                &format!("Put these tags back on {count} songs?"),
                count > 0,
                |connection| {
                    let after = connection.command(&format!("mcat_tag_changes {id}"))?;
                    if value(&after, "state") == "running" || number::<u8>(&after, "can_undo")? == 0
                    {
                        return Ok(true);
                    }
                    let mut after_files = undoable_files(&after)
                        .map(|file| value(file, "file"))
                        .collect::<Vec<_>>();
                    after_files.sort_unstable();
                    if after_files != files {
                        return Ok(true);
                    }
                    let history = connection.command("mcat_tag_changes")?;
                    Ok(history.iter().any(|line| line == "state: running"))
                },
            );
        }
        let path = self.path.as_deref().context("Missing tag path")?;
        let proposal = self.songs.or(self.apply);
        let options = [
            ("only", self.only.as_deref()),
            ("artist", self.artist.as_deref()),
            ("album", self.album.as_deref()),
            ("release", self.release.as_deref()),
        ];
        // Check support before config, which older daemons deny even on a local connection.
        let latest = match connection.command("mcat_tag") {
            Ok(lines) => lines,
            Err(error) if error.downcast_ref::<Ack>().is_some_and(|ack| ack.code(50)) => Vec::new(),
            Err(error) => return Err(error),
        };
        let uri = library_uri(connection, path)?;
        let quoted_uri = mpd_quote(&uri)?;
        let result = if proposal.is_some()
            && options.iter().all(|(_, option)| option.is_none())
            && value(&latest, "state") == "done"
            && value(&latest, "uri") == uri
            && !changed_since(connection, number(&latest, "search")?)?
        {
            latest
        } else {
            let mut command = format!("mcat_tag_search {quoted_uri}");
            for (key, option) in options {
                if let Some(option) = option {
                    command.push_str(&format!(" {key} {}", mpd_quote(option)?));
                }
            }
            let started = match connection.command(&command) {
                Ok(lines) => lines,
                Err(error) => {
                    if error.downcast_ref::<Ack>().and_then(Ack::message)
                        == Some("several albums here: choose one with only")
                    {
                        print_album_choices(connection, &quoted_uri, path)?;
                        return Ok(false);
                    }
                    return Err(error);
                }
            };
            wait(connection, number(&started, "search")?)?
        };
        if let Some(proposal) = proposal {
            let id: u64 = number(&result, "search")?;
            let history = self
                .apply
                .map(|_| connection.command("mcat_tag_changes"))
                .transpose()?;
            let tracks = connection.command(&format!("mcat_tag_tracks {id} {proposal}"))?;
            print_proposal(out, &result, &tracks, proposal)?;
            let preview = print_changes(out, &tracks)?;
            if let Some(history) = history {
                let unreadable = value(&result, "skipped");
                let unreadable = if unreadable.is_empty() {
                    0
                } else {
                    number::<usize>(&result, "skipped")?
                };
                if unreadable > 0 {
                    writeln!(
                        out,
                        "{unreadable} songs could not be read and are left out."
                    )?;
                }
                let skipped = preview.refused || unreadable > 0;
                if preview.writable == 0 && skipped {
                    return Ok(false);
                }
                if preview.writable == 0 && preview.complete {
                    writeln!(out, "Nothing to change.")?;
                    return Ok(true);
                }
                let success = write_tags(
                    connection,
                    out,
                    (input, stdin_terminal && stdout_terminal),
                    &format!("mcat_tag_apply {id} {proposal}"),
                    &format!("Write these changes to {} songs?", preview.writable),
                    preview.complete,
                    |connection| {
                        let after = connection.command("mcat_tag_changes")?;
                        Ok(value(&history, "change") != value(&after, "change")
                            || history
                                .iter()
                                .chain(&after)
                                .any(|line| line == "state: running"))
                    },
                )?;
                return Ok(success && !skipped);
            }
        } else {
            print_albums(out, &result, self.release.as_deref())?;
            writeln!(
                out,
                "{} shows what would change. {} previews and asks before writing.",
                invocation(path, "--songs N"),
                invocation(path, "--apply N")
            )?;
        }
        writeln!(out, "Nothing has been changed.")?;
        Ok(true)
    }
}

fn library_uri(connection: &mut Connection, path: &str) -> Result<String> {
    path_to_uri(path, || {
        let config = connection.command("config")?;
        let directory = value(&config, "music_directory");
        ensure!(
            !directory.is_empty(),
            "The daemon did not report its music directory."
        );
        Ok(PathBuf::from(directory))
    })
}

fn path_to_uri(path: &str, music_directory: impl FnOnce() -> Result<PathBuf>) -> Result<String> {
    let path_on_disk = Path::new(path);
    // Windows reports an error, not a missing file, for library names it does not allow.
    if !path_on_disk.exists() {
        return Ok(path.to_owned());
    }
    let path_on_disk = path_on_disk
        .canonicalize()
        .with_context(|| format!("Cannot resolve {}", escape_controls(path)))?;
    let root = music_directory()?
        .canonicalize()
        .context("Cannot resolve the daemon's music directory")?;
    let relative = path_on_disk.strip_prefix(&root).ok().with_context(|| {
        format!(
            "{} is outside the daemon's music directory.",
            escape_controls(path)
        )
    })?;
    Ok(relative
        .to_str()
        .context("The library path is not valid UTF-8")?
        .replace(std::path::MAIN_SEPARATOR, "/"))
}

fn mpd_quote(value: &str) -> Result<String> {
    ensure!(
        !value.contains(['\n', '\r', '\0']),
        "MPD arguments cannot contain line breaks or NUL characters."
    );
    Ok(format!(
        "\"{}\"",
        value.replace('\\', "\\\\").replace('"', "\\\"")
    ))
}

fn shell_quote(value: &str) -> String {
    if !value.chars().any(char::is_control) {
        return format!("'{}'", value.replace('\'', "'\\''"));
    }
    let mut quoted = String::from("$'");
    for ch in value.chars() {
        use std::fmt::Write as _;
        match ch {
            '\'' | '\\' => {
                quoted.push('\\');
                quoted.push(ch);
            }
            ch if ch.is_control() => write!(quoted, "\\U{:08x}", u32::from(ch)).unwrap(),
            _ => quoted.push(ch),
        }
    }
    quoted.push('\'');
    quoted
}

fn invocation(path: &str, options: &str) -> String {
    let quoted = shell_quote(path);
    if path.starts_with('-') {
        format!("mcat tag {options} -- {quoted}")
    } else {
        format!("mcat tag {quoted} {options}")
    }
}

fn print_album_choices(connection: &mut Connection, uri: &str, path: &str) -> Result<()> {
    let lines = connection.command(&format!("listallinfo {uri}"))?;
    let mut albums = BTreeMap::new();
    for song in sections(&lines, "file: ") {
        *albums.entry(value(song, "Album")).or_insert(0) += 1;
    }
    eprintln!("There are several albums in this folder. Choose one:");
    for (album, count) in albums {
        let name = if album.is_empty() {
            "(no album)".into()
        } else {
            escape_controls(album)
        };
        let command = invocation(path, &format!("--only {}", shell_quote(album)));
        eprintln!("  {name} ({count} songs)  {command}");
    }
    Ok(())
}

fn wait(connection: &mut Connection, id: u64) -> Result<Vec<String>> {
    let command = format!("mcat_tag {id}");
    let terminal = io::stderr().is_terminal();
    let mut result = connection.command(&command)?;
    while value(&result, "state") == "searching" {
        if terminal {
            let done: usize = number(&result, "done")?;
            let total: usize = number(&result, "total")?;
            if total == 0 {
                eprint!("\rSearching MusicBrainz…\x1b[K");
            } else {
                eprint!("\rChecking MusicBrainz editions… {done} of {total}\x1b[K");
            }
        }
        let next = connection
            .idle("mcat_tag", terminal)
            .and_then(|()| connection.command(&command));
        if terminal
            && !next
                .as_ref()
                .is_ok_and(|lines| value(lines, "state") == "searching")
        {
            eprint!("\r\x1b[K");
        }
        result = next?;
    }
    let state = match value(&result, "state") {
        "done" => State::Done,
        "failed" => {
            let error = value(&result, "error");
            if !error.is_empty() {
                bail!("{}", escape_controls(error));
            }
            State::Failed
        }
        "cancelled" => State::Cancelled,
        _ => State::Idle,
    };
    ensure_done(state, "Tag search")?;
    Ok(result)
}

/// A finished search no longer matches the files once tags have been written.
fn changed_since(connection: &mut Connection, search: u64) -> Result<bool> {
    match connection.command("mcat_tag_changes") {
        Ok(lines) => written_since(&lines, search),
        // Older daemons cannot write tags.
        Err(error) if error.downcast_ref::<Ack>().is_some() => Ok(false),
        Err(error) => Err(error),
    }
}

fn written_since(lines: &[String], search: u64) -> Result<bool> {
    if lines.is_empty() {
        return Ok(false);
    }
    // Search IDs are start times in nanoseconds; changes are dated to the second.
    Ok(number::<u64>(lines, "created")? >= search / 1_000_000_000)
}

fn write_tags(
    connection: &mut Connection,
    out: &mut impl Write,
    (input, terminal): (impl BufRead, bool),
    command: &str,
    question: &str,
    complete: bool,
    stale: impl FnOnce(&mut Connection) -> Result<bool>,
) -> Result<bool> {
    if !confirm_write(out, input, terminal, question, complete)? {
        return Ok(true);
    }
    if stale(connection)? {
        writeln!(
            out,
            "Tags have changed since this preview. Run the command again."
        )?;
        return Ok(false);
    }
    let id: u64 = number(&connection.command(command)?, "change")?;
    print_write_report(out, &wait_for_write(connection, id)?)
}

/// The albums that can still be undone in a batch, the songs in them and the covers
/// the batch downloaded.
fn batch_undo_preview(
    connection: &mut Connection,
    batch: u64,
) -> Result<(usize, usize, Vec<String>)> {
    let changes = connection.command(&format!("mcat_tag_jobs {batch}"))?;
    let mut preview = (0, 0, prefixed(&changes, "cover: "));
    for change in sections(&changes, "change: ").filter(|change| value(change, "can_undo") == "1") {
        preview.0 += 1;
        preview.1 += number::<usize>(change, "undoable")?;
    }
    Ok(preview)
}

fn prefixed(lines: &[String], prefix: &str) -> Vec<String> {
    lines
        .iter()
        .filter_map(|line| line.strip_prefix(prefix))
        .map(escape_controls)
        .collect()
}

fn undo_batch(
    connection: &mut Connection,
    out: &mut impl Write,
    (input, terminal): (impl BufRead, bool),
    batch: u64,
) -> Result<bool> {
    ensure!(
        connection
            .command("commands")?
            .iter()
            .any(|line| line == "command: mcat_tag_undo_batch"),
        "This daemon cannot undo a batch: it must be up to date and run on this computer."
    );
    let batches = connection.command("mcat_tag_jobs")?;
    if sections(&batches, "batch: ").any(|found| {
        value(found, "batch") == batch.to_string() && value(found, "status") == "active"
    }) {
        writeln!(
            out,
            "Batch {batch} is still active. Stop it first with mcat jobs --stop {batch}."
        )?;
        return Ok(false);
    }
    let preview = batch_undo_preview(connection, batch)?;
    let (albums, songs, covers) = &preview;
    if *albums == 0 && covers.is_empty() {
        writeln!(out, "There is nothing left to undo.")?;
        return Ok(true);
    }
    if *albums > 0 {
        writeln!(
            out,
            "Batch {batch}: {albums} albums, {songs} songs will get their earlier tags back.\n\
             Songs changed since the batch wrote them stay as they are."
        )?;
    }
    if !covers.is_empty() {
        writeln!(
            out,
            "These covers go to the trash, unless they changed since the batch saved them:"
        )?;
        for cover in covers {
            writeln!(out, "  cover: {cover}")?;
        }
    }
    let question = match (*albums, covers.len()) {
        (0, covers) => format!("Move {covers} covers to the trash?"),
        (albums, 0) => format!("Put the earlier tags back on {songs} songs in {albums} albums?"),
        (albums, covers) => format!(
            "Put the earlier tags back on {songs} songs in {albums} albums and trash {covers} covers?"
        ),
    };
    if !confirm_write(out, input, terminal, &question, true)? {
        return Ok(true);
    }
    if batch_undo_preview(connection, batch)? != preview {
        writeln!(
            out,
            "Tags have changed since this preview. Run the command again."
        )?;
        return Ok(false);
    }
    let started = connection.command(&format!("mcat_tag_undo_batch {batch}"))?;
    let undo: u64 = number(&started, "batch")?;
    let total: usize = number(&started, "operations")?;
    wait_for_batch_undo(connection, undo, total)?;
    print_batch_undo_report(connection, out, (batch, undo), total)
}

fn wait_for_batch_undo(connection: &mut Connection, undo: u64, total: usize) -> Result<()> {
    let terminal = io::stderr().is_terminal();
    loop {
        let batches = connection.command("mcat_tag_jobs")?;
        let remaining = sections(&batches, "batch: ")
            .find(|found| value(found, "batch") == undo.to_string())
            .map(|found| value(found, "undo_remaining"))
            .filter(|remaining| !remaining.is_empty());
        let Some(remaining) = remaining else {
            break;
        };
        if terminal {
            let remaining: usize = remaining.parse()?;
            eprint!(
                "\rRestoring tags… {} of {total} albums\x1b[K",
                total.saturating_sub(remaining)
            );
        }
        connection.idle("mcat_tag", terminal)?;
    }
    if terminal {
        eprint!("\r\x1b[K");
    }
    Ok(())
}

fn print_batch_undo_report(
    connection: &mut Connection,
    out: &mut impl Write,
    (source, undo): (u64, u64),
    total: usize,
) -> Result<bool> {
    let changes = connection.command(&format!("mcat_tag_jobs {undo}"))?;
    let (mut albums, mut restored, mut kept) = (0, 0, Vec::new());
    for change in sections(&changes, "change: ") {
        albums += 1;
        restored += number::<usize>(change, "written")?;
        if number::<usize>(change, "skipped")? + number::<usize>(change, "conflict")? == 0 {
            continue;
        }
        let detail =
            connection.command(&format!("mcat_tag_changes {}", value(change, "change")))?;
        for file in sections(&detail, "file: ") {
            let reason = match value(file, "status") {
                "skipped" | "conflict" => escape_controls(value(file, "reason")),
                _ => continue,
            };
            let path = escape_controls(value(file, "file"));
            kept.push(if reason.is_empty() {
                path
            } else {
                format!("{path}: {reason}")
            });
        }
    }
    if albums > 0 {
        writeln!(out, "Restored {restored} songs in {albums} albums.")?;
    }
    if !kept.is_empty() {
        writeln!(out, "Kept {} songs that changed since:", kept.len())?;
        for file in &kept {
            writeln!(out, "  {file}")?;
        }
    }
    let covers = connection.command(&format!("mcat_tag_jobs {source}"))?;
    let covers = prefixed(&covers, "cover_kept: ");
    if !covers.is_empty() {
        writeln!(
            out,
            "Kept {} covers that changed or could not be trashed:",
            covers.len()
        )?;
        for cover in &covers {
            writeln!(out, "  {cover}")?;
        }
    }
    let unprocessed = total.saturating_sub(albums);
    if unprocessed > 0 {
        writeln!(
            out,
            "{unprocessed} albums were not processed. Run the command again to finish them."
        )?;
    }
    if restored > 0 {
        writeln!(out, "To undo: mcat tag --undo-batch {undo}")?;
    }
    Ok(kept.is_empty() && unprocessed == 0)
}

fn confirm_write(
    out: &mut impl Write,
    mut input: impl BufRead,
    terminal: bool,
    question: &str,
    complete: bool,
) -> Result<bool> {
    out.flush()?;
    ensure!(
        terminal,
        "Run this from a terminal: it asks before it writes."
    );
    ensure!(
        complete,
        "The daemon did not provide a complete tag preview."
    );
    write!(out, "{question} [y/N] ")?;
    out.flush()?;
    let mut answer = String::new();
    if input.read_line(&mut answer)? == 0 {
        writeln!(out)?;
    }
    if !confirmed(&answer) {
        writeln!(out, "Nothing has been changed.")?;
        return Ok(false);
    }
    Ok(true)
}

fn wait_for_write(connection: &mut Connection, id: u64) -> Result<Vec<String>> {
    let command = format!("mcat_tag_changes {id}");
    let terminal = io::stderr().is_terminal();
    let mut change = connection.command(&command)?;
    while value(&change, "state") == "running" {
        if terminal {
            let done: usize = number(&change, "done")?;
            let total: usize = number(&change, "total")?;
            eprint!("\rWriting tags… {done} of {total}\x1b[K");
        }
        let next = connection
            .idle("mcat_tag", terminal)
            .and_then(|()| connection.command(&command));
        if terminal
            && !next
                .as_ref()
                .is_ok_and(|lines| value(lines, "state") == "running")
        {
            eprint!("\r\x1b[K");
        }
        change = next?;
    }
    ensure!(
        value(&change, "state") == "done",
        "Unexpected tag change state in MPD reply"
    );
    Ok(change)
}

pub(super) fn sections<'a>(
    mut lines: &'a [String],
    marker: &'a str,
) -> impl Iterator<Item = &'a [String]> {
    if let Some(start) = lines.iter().position(|line| line.starts_with(marker)) {
        lines = &lines[start..];
    } else {
        lines = &[];
    }
    std::iter::from_fn(move || {
        let (_, rest) = lines.split_first()?;
        let end = rest
            .iter()
            .position(|line| line.starts_with(marker))
            .map_or(lines.len(), |index| index + 1);
        let (section, rest) = lines.split_at(end);
        lines = rest;
        Some(section)
    })
}

fn print_albums(out: &mut impl Write, lines: &[String], release: Option<&str>) -> Result<()> {
    // The header's album field is the search term. Album records follow ambiguous.
    let start = lines
        .iter()
        .position(|line| line.starts_with("ambiguous: "))
        .unwrap_or(lines.len());
    let (header, results) = lines.split_at(start);
    let status_songs: usize = number(header, "songs")?;
    let skipped: usize = number(header, "skipped")?;
    let searched = status_songs.saturating_sub(skipped);
    let words = [value(header, "artist"), value(header, "album")]
        .into_iter()
        .filter(|word| !word.is_empty())
        .map(escape_controls)
        .collect::<Vec<_>>()
        .join(" - ");
    write!(out, "Searched {searched} songs")?;
    if !words.is_empty() {
        write!(out, " for {words}")?;
    } else if let Some(release) = release {
        write!(out, " for release {}", escape_controls(release))?;
    } else {
        write!(out, " by release ID")?;
    }
    if skipped > 0 {
        write!(out, " ({skipped} skipped)")?;
    }
    writeln!(out)?;

    let mut best = None;
    for album in sections(results, "album: ") {
        let mut proposals = sections(album, "proposal: ");
        let first = proposals
            .next()
            .context("Missing album proposal in MPD reply")?;
        let score = similarity(first)?;
        best.get_or_insert(score);
        let artist = escape_controls(value(album, "artist"));
        let title = escape_controls(value(album, "title"));
        let year = escape_controls(value(album, "year"));
        let pairs: usize = number(first, "pairs")?;
        write!(out, "\n{:.0}%  {artist} - {title}", score.floor())?;
        if !year.is_empty() {
            write!(out, " ({year})")?;
        }
        write!(out, "  {pairs} of {searched} songs")?;
        for key in ["missing", "extra"] {
            let count: usize = number(first, key)?;
            if count > 0 {
                write!(out, ", {count} {key}")?;
            }
        }
        writeln!(out)?;
        for proposal in std::iter::once(first).chain(proposals) {
            let id: usize = number(proposal, "proposal")?;
            let tracks: usize = number(proposal, "tracks")?;
            let score = similarity(proposal)?;
            write!(out, "  {id}.")?;
            print_edition(out, proposal)?;
            writeln!(out, "  {tracks} tracks  {:.0}%", score.floor())?;
        }
    }
    if let Some(best) = best {
        if best < 75.0 {
            writeln!(out, "Not sure: check it before trusting it")?;
        }
        if value(results, "ambiguous") == "1" {
            writeln!(out, "Another album is almost as close")?;
        }
    } else {
        writeln!(
            out,
            "No album found. Try --artist and --album, or --release."
        )?;
    }
    Ok(())
}

fn print_edition(out: &mut impl Write, proposal: &[String]) -> io::Result<()> {
    for key in ["date", "country", "format"] {
        let detail = value(proposal, key);
        if !detail.is_empty() {
            write!(out, " {}", escape_controls(detail))?;
        }
    }
    Ok(())
}

fn print_proposal(
    out: &mut impl Write,
    search: &[String],
    tracks: &[String],
    index: usize,
) -> Result<()> {
    let marker = format!("proposal: {index}");
    for album in sections(search, "album: ").skip(1) {
        let Some(proposal) = sections(album, "proposal: ").find(|lines| lines[0] == marker) else {
            continue;
        };
        // The album heading describes the best edition, which may be a different proposal.
        let (artist, title, year) = match sections(tracks, "file: ").next() {
            Some(song) => (
                value(song, "new_albumartist"),
                value(song, "new_album"),
                value(song, "new_year"),
            ),
            None => (
                value(album, "artist"),
                value(album, "title"),
                value(album, "year"),
            ),
        };
        let [artist, title, year] = [artist, title, year].map(escape_controls);
        write!(out, "Proposal {index}: {artist} - {title}")?;
        if !year.is_empty() {
            write!(out, " ({year})")?;
        }
        print_edition(out, proposal)?;
        writeln!(out, "  {:.0}% similarity", similarity(proposal)?.floor())?;
        return Ok(());
    }
    bail!("Missing selected proposal in MPD reply")
}

fn similarity(lines: &[String]) -> Result<f64> {
    let score = number(lines, "similarity")?;
    ensure!(
        (0.0..=100.0).contains(&score),
        "Invalid similarity in MPD reply"
    );
    Ok(score)
}

const TAGS: [(&str, &str, &str); 11] = [
    ("title", "old_title", "new_title"),
    ("artist", "old_artist", "new_artist"),
    ("album", "old_album", "new_album"),
    ("album artist", "old_albumartist", "new_albumartist"),
    ("year", "old_year", "new_year"),
    ("track", "old_track", "new_track"),
    ("disc", "old_disc", "new_disc"),
    ("MusicBrainz release ID", "old_release", "new_release"),
    (
        "MusicBrainz release group ID",
        "old_releasegroup",
        "new_releasegroup",
    ),
    ("MusicBrainz recording ID", "old_recording", "new_recording"),
    (
        "MusicBrainz release track ID",
        "old_releasetrack",
        "new_releasetrack",
    ),
];

#[derive(Debug, PartialEq, Eq)]
struct Preview {
    writable: usize,
    complete: bool,
    refused: bool,
}

fn print_changes(out: &mut impl Write, lines: &[String]) -> Result<Preview> {
    let mut preview = Preview {
        writable: 0,
        complete: true,
        refused: false,
    };
    let mut songs = Vec::new();
    let mut unchanged = 0;
    for song in sections(lines, "file: ") {
        let reported = value(song, "changes");
        if !value(song, "refused").is_empty() {
            preview.refused = true;
            continue;
        }
        let changes = TAGS.map(|(label, old, new)| {
            if reported.is_empty() && label.starts_with("MusicBrainz ") {
                return None;
            }
            let (old, new) = (value(song, old), value(song, new));
            let same = match label {
                "year" => same_number(old, new, '-'),
                "track" | "disc" => new == "0" || same_number(old, new, '/'),
                _ => old == new,
            };
            (!new.trim().is_empty() && !same).then_some((old, new))
        });
        let shown = changes.iter().flatten().count();
        let count = if reported.is_empty() {
            // Older daemons support previews without reporting a count.
            preview.complete = false;
            shown
        } else {
            number(song, "changes")?
        };
        let fields = song.iter().find_map(|line| line.strip_prefix("fields: "));
        preview.complete &= fields.is_some();
        let fields_match = fields.is_none_or(|fields| {
            let expected = fields.split_whitespace().collect::<BTreeSet<_>>();
            let displayed = TAGS
                .iter()
                .zip(&changes)
                .filter_map(|((_, old, _), change)| {
                    change.is_some().then_some(old.trim_start_matches("old_"))
                })
                .collect::<BTreeSet<_>>();
            expected == displayed && count == shown
        });
        if count == 0 && fields_match {
            unchanged += 1;
            continue;
        }
        preview.writable += usize::from(count > 0);
        if count == shown && fields_match {
            songs.push((song, Some(changes)));
        } else {
            preview.complete = false;
            songs.push((song, None));
        }
    }

    let mut shared = [false; TAGS.len()];
    if let Some((_, Some(first))) = songs.first() {
        for index in [2, 3, 4, 6, 7, 8, 9, 10] {
            if let Some((old, new)) = first[index]
                && !(index >= 7 && old.is_empty())
                && songs.iter().all(|(_, changes)| {
                    changes.is_some_and(|changes| changes[index] == first[index])
                })
            {
                print_change(out, "", TAGS[index].0, old, new)?;
                shared[index] = true;
            }
        }
    }

    let mut identified = 0;
    for (song, changes) in songs {
        let name = file_name(value(song, "file"));
        let Some(changes) = changes else {
            writeln!(
                out,
                "{name}\n  The daemon did not provide all tag differences."
            )?;
            continue;
        };
        // New IDs say nothing to a reader, while a replaced one can reveal a wrong match.
        let new_id =
            |index: usize, old: &str| TAGS[index].0.starts_with("MusicBrainz ") && old.is_empty();
        let mut shown = changes
            .into_iter()
            .enumerate()
            .filter_map(|(index, change)| change.map(|(old, new)| (index, old, new)))
            .filter(|&(index, old, _)| !shared[index] && !new_id(index, old))
            .peekable();
        identified += usize::from(
            changes
                .iter()
                .enumerate()
                .any(|(index, change)| change.is_some_and(|(old, _)| new_id(index, old))),
        );
        if shown.peek().is_some() {
            writeln!(out, "{name}")?;
        }
        for (index, old, new) in shown {
            print_change(out, "  ", TAGS[index].0, old, new)?;
        }
    }
    if identified > 0 {
        writeln!(out, "MusicBrainz IDs added to {identified} songs")?;
    }
    writeln!(out, "{unchanged} unchanged songs")?;
    let mut refused = sections(lines, "file: ")
        .filter(|song| !value(song, "refused").is_empty())
        .peekable();
    if refused.peek().is_some() {
        writeln!(out, "Will be skipped:")?;
        for song in refused {
            writeln!(
                out,
                "  {}: {}",
                escape_controls(value(song, "file")),
                escape_controls(value(song, "refused"))
            )?;
        }
    }
    for (prefix, label, display) in [
        ("extra: ", "Extra songs", file_name as fn(&str) -> String),
        ("missing: ", "Missing tracks", escape_controls),
    ] {
        let mut entries = lines
            .iter()
            .filter_map(|line| line.strip_prefix(prefix))
            .peekable();
        if entries.peek().is_some() {
            writeln!(out, "{label}:")?;
            for entry in entries {
                writeln!(out, "  {}", display(entry))?;
            }
        }
    }
    Ok(preview)
}

fn same_number(old: &str, new: &str, separator: char) -> bool {
    if old.contains("; ") {
        return false;
    }
    let old = old.trim().split(separator).next().unwrap_or_default();
    let old = if separator == '/' { old.trim() } else { old };
    old.parse::<u32>()
        .is_ok_and(|old| new.parse::<u32>() == Ok(old))
}

fn undoable_files(change: &[String]) -> impl Iterator<Item = &[String]> {
    sections(change, "file: ").filter(|file| match value(file, "can_undo") {
        "" => value(file, "status") == "written",
        flag => flag == "1",
    })
}

fn print_undo<'a>(out: &mut impl Write, change: &'a [String]) -> Result<Vec<&'a str>> {
    let mut files = Vec::new();
    for file in undoable_files(change) {
        let path = value(file, "file");
        files.push(path);
        writeln!(out, "{}", escape_controls(path))?;
        for (label, old, new) in TAGS {
            let (old, new) = (value(file, old), value(file, new));
            if !old.is_empty() || !new.is_empty() {
                print_change(out, "  ", label, new, old)?;
            }
        }
    }
    Ok(files)
}

fn print_history(out: &mut impl Write, lines: &[String]) -> Result<()> {
    let mut changes = sections(lines, "change: ").peekable();
    if changes.peek().is_none() {
        writeln!(out, "No tag changes yet.")?;
    }
    for change in changes {
        let id: u64 = number(change, "change")?;
        let date = local_date(number(change, "created")?);
        let label = escape_controls(value(change, "label"));
        let written: usize = number(change, "written")?;
        let skipped: usize = number(change, "skipped")?;
        let conflict: usize = number(change, "conflict")?;
        write!(
            out,
            "{id}  {date}  {label} ({written} written, {skipped} skipped, {conflict} in conflict)"
        )?;
        if !value(change, "undo_of").is_empty() {
            let original: u64 = number(change, "undo_of")?;
            write!(out, ", undo of {original}")?;
        }
        if value(change, "state") == "running" {
            write!(out, ", running")?;
        }
        if value(change, "can_undo") == "1" {
            writeln!(out, "\n  To undo: mcat tag --undo {id}")?;
        } else {
            writeln!(out, ", cannot undo")?;
        }
    }
    Ok(())
}

fn local_date(timestamp: i64) -> String {
    DateTime::from_timestamp(timestamp, 0).map_or_else(
        || format!("Unix time {timestamp}"),
        |time| {
            time.with_timezone(&Local)
                .format("%Y-%m-%d %H:%M")
                .to_string()
        },
    )
}

fn print_write_report(out: &mut impl Write, change: &[String]) -> Result<bool> {
    let id: u64 = number(change, "change")?;
    let written: usize = number(change, "written")?;
    let skipped: usize = number(change, "skipped")?;
    let conflict: usize = number(change, "conflict")?;
    writeln!(out, "Wrote {written} songs.")?;
    for file in sections(change, "file: ") {
        let label = match value(file, "status") {
            "skipped" => "Skipped",
            "conflict" => "Conflict",
            _ => continue,
        };
        let path = escape_controls(value(file, "file"));
        let reason = escape_controls(value(file, "reason"));
        if reason.is_empty() {
            writeln!(out, "{label}: {path}")?;
        } else {
            writeln!(out, "{label}: {path}: {reason}")?;
        }
    }
    if value(change, "can_undo") == "1" {
        writeln!(out, "To undo: mcat tag --undo {id}")?;
    }
    Ok(skipped == 0 && conflict == 0)
}

fn file_name(path: &str) -> String {
    escape_controls(path.rsplit('/').next().unwrap_or(path))
}

fn print_change(
    out: &mut impl Write,
    indent: &str,
    label: &str,
    old: &str,
    new: &str,
) -> io::Result<()> {
    let display = |value: &str| {
        if value.is_empty() {
            "(none)".into()
        } else {
            escape_controls(value)
        }
    };
    writeln!(out, "{indent}{label}: {} -> {}", display(old), display(new))
}

#[cfg(test)]
mod tests {
    use std::{io::BufReader, net::TcpListener, thread, time::Duration};

    use clap::Parser;

    use super::*;
    use crate::{Cli, Command};

    fn reply(text: &str) -> Vec<String> {
        text.lines().map(str::to_owned).collect()
    }

    fn run_tag(
        args: &[&str],
        terminals: (bool, bool),
        mut response: impl FnMut(&str) -> String + Send,
    ) -> (Result<bool>, String, Vec<String>) {
        let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let port = listener.local_addr().unwrap().port();
        assert_ne!(port, 6600);
        thread::scope(|scope| {
            let server = scope.spawn(move || {
                let (stream, _) = listener.accept().unwrap();
                stream
                    .set_read_timeout(Some(Duration::from_secs(5)))
                    .unwrap();
                let mut stream = BufReader::new(stream);
                writeln!(stream.get_mut(), "OK MPD 0.24.0").unwrap();
                let mut seen = Vec::new();
                let mut line = String::new();
                while stream.read_line(&mut line).unwrap() != 0 {
                    let command = line.strip_suffix('\n').unwrap();
                    let reply = response(command);
                    writeln!(stream.get_mut(), "{reply}OK").unwrap();
                    seen.push(command.to_owned());
                    line.clear();
                }
                seen
            });
            let cli = Cli::try_parse_from(["mcat", "tag"].into_iter().chain(args.iter().copied()))
                .unwrap();
            let Command::Tag(args) = cli.command else {
                panic!("expected tag command");
            };
            let mut connection = Connection::connect_to("127.0.0.1", port).unwrap();
            let mut out = Vec::new();
            let result = args.run_on(&mut connection, &mut out, &b"y\n"[..], terminals);
            drop(connection);
            (
                result,
                String::from_utf8(out).unwrap(),
                server.join().unwrap(),
            )
        })
    }

    fn apply_reply(command: &str, skipped: usize, tracks: &str) -> String {
        match command {
            "commands" => "command: mcat_tag_apply\n".into(),
            "mcat_tag" => String::new(),
            "mcat_tag_search \"__mcat_tag_test_records__\"" => "search: 20\n".into(),
            "mcat_tag 20" => format!(
                "search: 20\nstate: done\nskipped: {skipped}\nalbum: search\nalbum: 0\nproposal: 0\nsimilarity: 100.0\n"
            ),
            "mcat_tag_tracks 20 0" => tracks.into(),
            "mcat_tag_changes" => String::new(),
            "mcat_tag_apply 20 0" => "change: 30\n".into(),
            "mcat_tag_changes 30" => {
                "change: 30\nstate: done\nwritten: 1\nskipped: 0\nconflict: 0\n".into()
            }
            _ => panic!("unexpected command {command}"),
        }
    }

    const SOURCE_CHANGES: &str = concat!(
        "change: 11\nstate: done\nwritten: 2\nskipped: 0\nconflict: 0\ncan_undo: 1\nundoable: 2\n",
        "change: 10\nstate: done\nwritten: 1\nskipped: 0\nconflict: 0\ncan_undo: 1\nundoable: 1\n",
        "change: 9\nstate: done\nwritten: 1\nskipped: 0\nconflict: 0\ncan_undo: 0\nundoable: 0\n",
    );

    fn batch_undo_reply(undone: &'static str) -> impl FnMut(&str) -> String + Send {
        let mut polls = 0;
        move |command| match command {
            "commands" => "command: mcat_tag_undo_batch\n".into(),
            "mcat_tag_jobs" => {
                polls += 1;
                match polls {
                    1 => "waiting: 0\nbatch: 5\nstatus: done\nbatch: 3\nstatus: done\n".into(),
                    2 => "waiting: 0\nbatch: 6\nstatus: done\nundo_remaining: 1\n".into(),
                    _ => "waiting: 0\nbatch: 6\nstatus: done\n".into(),
                }
            }
            "mcat_tag_jobs 3" => SOURCE_CHANGES.into(),
            "mcat_tag_undo_batch 3" => "batch: 6\noperations: 2\n".into(),
            "idle mcat_tag" => "changed: mcat_tag\n".into(),
            "mcat_tag_jobs 6" => undone.into(),
            "mcat_tag_changes 20" => concat!(
                "change: 20\nstate: done\n",
                "file: records/one.flac\nstatus: written\n",
                "file: records/two.flac\nstatus: conflict\nreason: changed since the write\n",
            )
            .into(),
            _ => panic!("unexpected command {command}"),
        }
    }

    #[test]
    fn tag_undo_batch_previews_confirms_waits_and_reports_kept_files() {
        let undone = concat!(
            "change: 21\nstate: done\nundo_of: 11\nwritten: 2\nskipped: 0\nconflict: 0\n",
            "change: 20\nstate: done\nundo_of: 10\nwritten: 1\nskipped: 0\nconflict: 1\n",
        );
        let (result, out, seen) = run_tag(
            &["--undo-batch", "3"],
            (true, true),
            batch_undo_reply(undone),
        );
        assert!(!result.unwrap(), "kept files make the exit status fail");
        assert_eq!(
            out,
            concat!(
                "Batch 3: 2 albums, 3 songs will get their earlier tags back.\n",
                "Songs changed since the batch wrote them stay as they are.\n",
                "Put the earlier tags back on 3 songs in 2 albums? [y/N] ",
                "Restored 3 songs in 2 albums.\n",
                "Kept 1 songs that changed since:\n",
                "  records/two.flac: changed since the write\n",
                "To undo: mcat tag --undo-batch 6\n",
            )
        );
        assert_eq!(
            seen.iter()
                .filter(|command| *command == "mcat_tag_undo_batch 3")
                .count(),
            1
        );
    }

    #[test]
    fn tag_undo_batch_reports_albums_the_daemon_did_not_reach() {
        let undone = "change: 21\nstate: done\nundo_of: 11\nwritten: 2\nskipped: 0\nconflict: 0\n";
        let (result, out, _) = run_tag(
            &["--undo-batch", "3"],
            (true, true),
            batch_undo_reply(undone),
        );
        assert!(!result.unwrap());
        assert!(
            out.ends_with(
                "1 albums were not processed. Run the command again to finish them.\nTo undo: mcat tag --undo-batch 6\n"
            ),
            "{out}"
        );
    }

    #[test]
    fn tag_undo_batch_asks_before_writing_and_needs_a_terminal() {
        for terminals in [(true, false), (false, true), (false, false)] {
            let (result, out, seen) =
                run_tag(&["--undo-batch", "3"], terminals, batch_undo_reply(""));
            assert_eq!(
                result.unwrap_err().to_string(),
                "Run this from a terminal: it asks before it writes."
            );
            assert!(!out.contains("[y/N] Restored"), "{out}");
            assert!(
                !seen
                    .iter()
                    .any(|command| command == "mcat_tag_undo_batch 3")
            );
        }
    }

    #[test]
    fn tag_undo_batch_refuses_an_active_batch_and_an_empty_one() {
        let (result, out, seen) =
            run_tag(
                &["--undo-batch", "3"],
                (true, true),
                |command| match command {
                    "commands" => "command: mcat_tag_undo_batch\n".into(),
                    "mcat_tag_jobs" => "waiting: 0\nbatch: 3\nstatus: active\n".into(),
                    _ => panic!("unexpected command {command}"),
                },
            );
        assert!(!result.unwrap());
        assert_eq!(
            out,
            "Batch 3 is still active. Stop it first with mcat jobs --stop 3.\n"
        );
        assert!(
            !seen
                .iter()
                .any(|command| command.starts_with("mcat_tag_undo_batch "))
        );

        let (result, out, _) = run_tag(
            &["--undo-batch", "3"],
            (true, true),
            |command| match command {
                "commands" => "command: mcat_tag_undo_batch\n".into(),
                "mcat_tag_jobs" => "waiting: 0\nbatch: 3\nstatus: done\n".into(),
                "mcat_tag_jobs 3" => "change: 9\nstate: done\ncan_undo: 0\nundoable: 0\n".into(),
                _ => panic!("unexpected command {command}"),
            },
        );
        assert!(result.unwrap());
        assert_eq!(out, "There is nothing left to undo.\n");
    }

    #[test]
    fn tag_undo_batch_stops_if_the_batch_changed_after_the_preview() {
        let mut previews = 0;
        let (result, out, seen) =
            run_tag(
                &["--undo-batch", "3"],
                (true, true),
                |command| match command {
                    "commands" => "command: mcat_tag_undo_batch\n".into(),
                    "mcat_tag_jobs" => "waiting: 0\nbatch: 3\nstatus: done\n".into(),
                    "mcat_tag_jobs 3" => {
                        previews += 1;
                        let undoable = if previews == 1 { 2 } else { 1 };
                        format!("change: 11\nstate: done\ncan_undo: 1\nundoable: {undoable}\n")
                    }
                    _ => panic!("unexpected command {command}"),
                },
            );
        assert!(!result.unwrap());
        assert!(
            out.ends_with("Tags have changed since this preview. Run the command again.\n"),
            "{out}"
        );
        assert!(
            !seen
                .iter()
                .any(|command| command.starts_with("mcat_tag_undo_batch "))
        );
    }

    #[test]
    fn tag_undo_batch_conflicts_with_other_actions() {
        for args in [
            &["--undo-batch", "3", "--undo", "4"][..],
            &["--undo-batch", "3", "--all"],
            &["--undo-batch", "3", "--changes"],
            &["--undo-batch", "3", "records"],
        ] {
            assert!(
                Cli::try_parse_from(["mcat", "tag"].into_iter().chain(args.iter().copied()))
                    .is_err(),
                "{args:?}"
            );
        }
    }

    #[test]
    fn tag_all_queues_the_whole_library() {
        let (result, out, seen) = run_tag(&["--all"], (false, false), |command| {
            assert_eq!(command, "mcat_tag_queue_all");
            "batch: 3\nqueued: 600\ndone: 0\n".into()
        });
        assert!(result.unwrap());
        assert_eq!(seen, ["mcat_tag_queue_all"]);
        assert_eq!(
            out,
            "Queued 600 albums in batch 3. Follow it with mcat jobs.\n"
        );
    }

    #[test]
    fn tag_force_goes_first_and_only_with_queueing() {
        let (result, _, seen) = run_tag(&["--all", "--force"], (false, false), |_| {
            "batch: 3\nqueued: 600\ndone: 0\n".into()
        });
        assert!(result.unwrap());
        assert_eq!(seen, ["mcat_tag_queue_all --force"]);
        for args in [&["--force"][..], &["song.flac", "--force"]] {
            assert!(
                Cli::try_parse_from(["mcat", "tag"].into_iter().chain(args.iter().copied()))
                    .is_err()
            );
        }
    }

    #[test]
    fn tag_queue_sends_every_folder_quoted() {
        let expected = r#"mcat_tag_queue_folders "rock/The \"Best\"" "no such/AC\\DC""#;
        let (result, out, seen) = run_tag(
            &["--queue", r#"rock/The "Best""#, r"no such/AC\DC"],
            (false, false),
            |_| "batch: 4\nqueued: 2\ndone: 5\n".into(),
        );
        assert!(result.unwrap());
        assert_eq!(seen, [expected]);
        assert_eq!(
            out,
            "Queued 2 albums in batch 4. Follow it with mcat jobs.\n5 albums were already fixed and were skipped (use --force to queue them again).\n"
        );
    }

    #[test]
    fn tag_previews_full_changed_numbers_and_keeps_unchanged_dates_short() {
        let lines = reply(concat!(
            "file: first.flac\nold_year: 1999-12-31\nnew_year: 2000\n",
            "old_track: 3/12; 3/12\nnew_track: 3\nchanges: 2\nfields: year track\n",
            "file: second.flac\nold_year: 1999-12-31\nnew_year: 1999\n",
            "old_title: Second\nnew_title: Corrected\nchanges: 1\nfields: title\n",
            "file: unchanged.flac\nold_year: 1999-12-31\nnew_year: 1999\nchanges: 0\nfields: \n",
        ));
        let mut out = Vec::new();
        let preview = print_changes(&mut out, &lines).unwrap();
        assert_eq!(preview.writable, 2);
        assert!(preview.complete);
        let out = String::from_utf8(out).unwrap();
        assert!(out.contains("year: 1999-12-31 -> 2000\n"), "{out}");
        assert!(out.contains("track: 3/12; 3/12 -> 3\n"), "{out}");
        assert!(out.contains("1 unchanged songs\n"), "{out}");
    }

    #[test]
    fn tag_undo_respects_per_file_flags() {
        let lines = reply(concat!(
            "change: 20\nstate: done\ncan_undo: 1\nundoable: 3\n",
            "file: restored.flac\nstatus: written\ncan_undo: 0\n",
            "file: remaining.flac\nstatus: written\ncan_undo: 1\n",
            "file: interrupted.flac\nstatus: conflict\ncan_undo: 1\n",
            "file: legacy.flac\nstatus: written\n",
        ));
        let mut out = Vec::new();
        assert_eq!(print_undo(&mut out, &lines).unwrap().len(), 3);
        assert_eq!(out, b"remaining.flac\ninterrupted.flac\nlegacy.flac\n");
    }

    #[test]
    fn tag_undo_counts_duplicate_display_names_and_rechecks_multiplicity() {
        let file = "file: same.flac\nstatus: written\ncan_undo: 1\n";
        let before = reply(&file.repeat(2));
        let after = reply(file);
        let mut out = Vec::new();
        let before = print_undo(&mut out, &before).unwrap();
        assert_eq!(before.len(), 2);
        assert_eq!(out, b"same.flac\nsame.flac\n");
        assert_ne!(before, print_undo(&mut Vec::new(), &after).unwrap());
    }

    #[test]
    fn tag_undo_reports_running_changes() {
        let (result, out, seen) =
            run_tag(&["--undo", "20"], (true, true), |command| match command {
                "commands" => "command: mcat_tag_apply\n".into(),
                "mcat_tag_changes 20" => "change: 20\nstate: running\ncan_undo: 0\n".into(),
                _ => panic!("unexpected command {command}"),
            });
        assert!(!result.unwrap());
        assert_eq!(out, "Change 20 is still running.\n");
        assert_eq!(seen, ["commands", "mcat_tag_changes 20"]);
    }

    #[test]
    fn tag_undo_rechecks_file_rows_and_running_changes_after_confirmation() {
        let first = "file: first.flac\nstatus: written\ncan_undo: 1\n";
        let second = "file: second.flac\nstatus: written\ncan_undo: 1\n";
        let before = format!("change: 20\nstate: done\ncan_undo: 1\n{first}{second}{first}");
        for (detail, history, should_undo) in [
            (before.replace("second.flac", "third.flac"), "", false),
            (before.replacen(first, "", 1), "", false),
            (before.replace("state: done", "state: running"), "", false),
            (before.clone(), "change: 21\nstate: running\n", false),
            (
                format!("change: 20\nstate: done\ncan_undo: 1\n{second}{first}{first}"),
                "",
                true,
            ),
        ] {
            let mut details = 0;
            let (result, out, seen) =
                run_tag(&["--undo", "20"], (true, true), |command| match command {
                    "commands" => "command: mcat_tag_apply\n".into(),
                    "mcat_tag_changes 20" => {
                        details += 1;
                        if details == 1 {
                            before.clone()
                        } else {
                            detail.clone()
                        }
                    }
                    "mcat_tag_changes" => history.into(),
                    "mcat_tag_undo 20" => "change: 30\n".into(),
                    "mcat_tag_changes 30" => {
                        "change: 30\nstate: done\nwritten: 3\nskipped: 0\nconflict: 0\n".into()
                    }
                    _ => panic!("unexpected command {command}"),
                });
            assert_eq!(result.unwrap(), should_undo, "{out}");
            assert_eq!(details, 2, "{seen:?}");
            assert_eq!(
                seen.iter().any(|command| command == "mcat_tag_undo 20"),
                should_undo,
                "{seen:?}"
            );
            if !should_undo {
                assert!(
                    out.contains("Tags have changed since this preview. Run the command again."),
                    "{out}"
                );
            }
        }
    }

    #[test]
    fn tag_apply_and_undo_require_both_terminals() {
        let tracks = "file: song.flac\nold_title: Old\nnew_title: New\nchanges: 1\nfields: title\n";
        for args in [
            &["__mcat_tag_test_records__", "--apply", "0"][..],
            &["--undo", "20"],
        ] {
            for terminals in [(true, false), (false, true)] {
                let (result, out, seen) = run_tag(args, terminals, |command| match command {
                    "mcat_tag_changes 20" => {
                        "change: 20\nstate: done\ncan_undo: 1\nfile: song.flac\nstatus: written\n"
                            .into()
                    }
                    "mcat_tag_undo 20" => "change: 30\n".into(),
                    _ => apply_reply(command, 0, tracks),
                });
                assert_eq!(
                    result.unwrap_err().to_string(),
                    "Run this from a terminal: it asks before it writes."
                );
                assert!(!out.contains("[y/N]"), "{out}");
                assert!(
                    !seen
                        .iter()
                        .any(|command| command.starts_with("mcat_tag_apply ")
                            || command.starts_with("mcat_tag_undo ")),
                    "{seen:?}"
                );
            }
        }
    }

    #[test]
    fn tag_apply_rechecks_history_after_confirmation() {
        let tracks = "file: song.flac\nold_title: Old\nnew_title: New\nchanges: 1\nfields: title\n";
        for (before, after) in [
            ("", "change: 25\nstate: done\n"),
            ("change: 24\nstate: done\n", "change: 25\nstate: done\n"),
            ("change: 24\nstate: done\n", "change: 24\nstate: running\n"),
            ("change: 24\nstate: running\n", "change: 24\nstate: done\n"),
        ] {
            let mut history = [before, after].into_iter();
            let (result, out, seen) = run_tag(
                &["__mcat_tag_test_records__", "--apply", "0"],
                (true, true),
                |command| {
                    if command == "mcat_tag_changes" {
                        history.next().unwrap().into()
                    } else {
                        apply_reply(command, 0, tracks)
                    }
                },
            );
            assert!(!result.unwrap(), "{out}");
            assert!(
                out.contains("Tags have changed since this preview. Run the command again."),
                "{out}"
            );
            assert_eq!(seen.last().unwrap(), "mcat_tag_changes");
            assert_eq!(
                seen.iter()
                    .filter(|command| *command == "mcat_tag_changes")
                    .count(),
                2
            );
            assert!(
                !seen
                    .iter()
                    .any(|command| command.starts_with("mcat_tag_apply ")),
                "{seen:?}"
            );
        }
    }

    #[test]
    fn tag_apply_reports_omitted_songs_and_fails_even_after_successful_writes() {
        let refused = "file: refused.flac\nrefused: unsupported\nchanges: 0\n";
        let writable = "file: ready.flac\nnew_title: New\nchanges: 1\nfields: title\n";
        for (skipped, refusal, edit) in [
            (2, "", ""),
            (0, refused, ""),
            (2, refused, ""),
            (2, "", writable),
            (0, refused, writable),
        ] {
            let tracks = format!("{refusal}{edit}");
            let (result, out, seen) = run_tag(
                &["__mcat_tag_test_records__", "--apply", "0"],
                (true, true),
                |command| apply_reply(command, skipped, &tracks),
            );
            assert!(!result.unwrap(), "{out}");
            assert!(out.contains("0 unchanged songs\n"), "{out}");
            if skipped > 0 {
                assert!(
                    out.contains("2 songs could not be read and are left out."),
                    "{out}"
                );
            }
            if !refusal.is_empty() {
                assert!(
                    out.contains("Will be skipped:\n  refused.flac: unsupported\n"),
                    "{out}"
                );
            }
            assert_eq!(
                seen.iter().any(|command| command == "mcat_tag_apply 20 0"),
                !edit.is_empty()
            );
        }
    }

    #[test]
    fn tag_explains_when_tag_writes_are_unavailable() {
        let (result, _, seen) = run_tag(&["--undo", "20"], (true, true), |command| {
            assert_eq!(command, "commands");
            String::new()
        });
        assert_eq!(
            result.unwrap_err().to_string(),
            "This daemon cannot write tags from here: it must be up to date and run on this computer."
        );
        assert_eq!(seen, ["commands"]);
    }

    #[test]
    fn tag_parses_empty_album_selection_and_conflicting_options() {
        let cli =
            Cli::try_parse_from(["mcat", "tag", "records", "--only", "", "--songs", "0"]).unwrap();
        let Command::Tag(args) = cli.command else {
            panic!("expected tag command");
        };
        assert_eq!(args.only.as_deref(), Some(""));
        assert_eq!(args.songs, Some(0));
        for option in ["--artist", "--album"] {
            assert!(
                Cli::try_parse_from(["mcat", "tag", "records", "--release", "id", option, "name"])
                    .is_err()
            );
        }
        for args in [
            &[][..],
            &["--apply", "0"],
            &["records", "--apply", "0", "--songs", "0"],
            &["records", "--undo", "1"],
            &["records", "--changes"],
            &["--undo", "1", "--changes"],
            &["--changes", "--album", "Album"],
            &["--undo", "1", "--songs", "0"],
        ] {
            assert!(
                Cli::try_parse_from(["mcat", "tag"].into_iter().chain(args.iter().copied()))
                    .is_err(),
                "{args:?}"
            );
        }
        for args in [
            &["records", "--apply", "0"][..],
            &["--undo", "1"],
            &["--changes"],
        ] {
            assert!(
                Cli::try_parse_from(["mcat", "tag"].into_iter().chain(args.iter().copied()))
                    .is_ok()
            );
        }
    }

    #[test]
    fn tag_prints_album_groups_and_rounds_down() {
        let mut lines = reply(concat!(
            "search: 42\nstate: done\nuri: records\nartist: The Band\nalbum: An Album\n",
            "songs: 4\nskipped: 1\nconfidence: low\nambiguous: 1\n",
            "album: 0\ntitle: First: Album\nartist: The Band\nyear: 1969\n",
            "proposal: 0\nsimilarity: 74.9\npairs: 3\nextra: 0\nmissing: 0\n",
            "date: 1987-10-19\ncountry: CA\nformat: CD\ntracks: 3\n",
            "proposal: 1\nsimilarity: 70.0\npairs: 3\nextra: 0\nmissing: 1\ntracks: 4\n",
            "album: 1\ntitle: Second Album\nartist: Another Band\n",
            "proposal: 2\nsimilarity: 74.1\npairs: 2\nextra: 1\nmissing: 2\ntracks: 4\n",
        ));
        let mut out = Vec::new();
        print_albums(&mut out, &lines, None).unwrap();
        assert_eq!(
            String::from_utf8(out).unwrap(),
            concat!(
                "Searched 3 songs for The Band - An Album (1 skipped)\n",
                "\n74%  The Band - First: Album (1969)  3 of 3 songs\n",
                "  0. 1987-10-19 CA CD  3 tracks  74%\n",
                "  1.  4 tracks  70%\n",
                "\n74%  Another Band - Second Album  2 of 3 songs, 2 missing, 1 extra\n",
                "  2.  4 tracks  74%\n",
                "Not sure: check it before trusting it\nAnother album is almost as close\n",
            )
        );
        let score = lines
            .iter_mut()
            .find(|line| *line == "similarity: 74.9")
            .unwrap();
        *score = "similarity: 99.9".into();
        let mut out = Vec::new();
        print_albums(&mut out, &lines, None).unwrap();
        assert!(String::from_utf8(out).unwrap().contains("\n99%  The Band"));
        *lines
            .iter_mut()
            .find(|line| *line == "similarity: 99.9")
            .unwrap() = "similarity: 100.0".into();
        let mut out = Vec::new();
        print_albums(&mut out, &lines, None).unwrap();
        assert!(String::from_utf8(out).unwrap().contains("\n100%  The Band"));
    }

    #[test]
    fn tag_prints_shared_and_per_song_changes_and_counts_unchanged() {
        let lines = reply(concat!(
            "file: records/a.flac\nold_title: \nnew_title: First\n",
            "old_album: Album\nnew_album: The Album\nnew_albumartist: The Band\n",
            "old_year: 1969-10-19\nnew_year: 1969\nold_track: 01\nnew_track: 1\nnew_disc: 1\n",
            "old_release: prior\nnew_release: release\nnew_releasegroup: group\n",
            "new_recording: rec-a\nnew_releasetrack: track-a\nchanges: 8\nfields: title album albumartist disc release releasegroup recording releasetrack\n",
            "file: records/b.flac\nold_artist: Band\nnew_artist: The Band\n",
            "old_album: Album\nnew_album: The Album\nnew_albumartist: The Band\n",
            "old_release: prior\nnew_release: release\nnew_releasegroup: group\n",
            "new_recording: rec-b\nnew_releasetrack: track-b\nchanges: 7\nfields: artist album albumartist release releasegroup recording releasetrack\n",
            "file: records/unchanged.flac\nold_disc: 01 / 3\nnew_disc: 1\nchanges: 0\nfields: \n",
            "file: records/refused\x1b.flac\nnew_title: Unwritable\nrefused: unsupported\tformat\nchanges: 0\n",
            "extra: records/c\x1b.flac\nmissing: 1-3 Third/Fourth\n",
        ));
        let mut out = Vec::new();
        let preview = print_changes(&mut out, &lines).unwrap();
        assert_eq!(
            preview,
            Preview {
                writable: 2,
                complete: true,
                refused: true,
            }
        );
        assert_eq!(
            String::from_utf8(out).unwrap(),
            concat!(
                "album: Album -> The Album\nalbum artist: (none) -> The Band\n",
                "MusicBrainz release ID: prior -> release\n",
                "a.flac\n  title: (none) -> First\n  disc: (none) -> 1\n",
                "b.flac\n  artist: Band -> The Band\n",
                "MusicBrainz IDs added to 2 songs\n",
                "1 unchanged songs\nWill be skipped:\n  records/refused\\u{1b}.flac: unsupported\\tformat\n",
                "Extra songs:\n  c\\u{1b}.flac\nMissing tracks:\n  1-3 Third/Fourth\n",
            )
        );

        let lines = reply("file: a.flac\nold_title: First\nnew_title: First\n");
        let mut out = Vec::new();
        print_changes(&mut out, &lines).unwrap();
        assert_eq!(out, b"1 unchanged songs\n");
    }

    #[test]
    fn tag_prints_the_selected_edition() {
        let search = reply(concat!(
            "album: search term\nambiguous: 0\nalbum: 0\nartist: Group\ntitle: Best\n",
            "proposal: 0\nsimilarity: 100.0\ncountry: IT\n",
            "proposal: 1\nsimilarity: 95.1\ndate: 2000-01-02\ncountry: US\nformat: CD\n",
        ));
        let tracks =
            reply("file: song\nnew_album: Selected\nnew_albumartist: Band\x1b\nnew_year: 1985\n");
        let mut out = Vec::new();
        print_proposal(&mut out, &search, &tracks, 1).unwrap();
        assert_eq!(
            out,
            b"Proposal 1: Band\\u{1b} - Selected (1985) 2000-01-02 US CD  95% similarity\n"
        );
    }

    #[test]
    fn tag_detects_changes_the_preview_cannot_show() {
        let tracks = reply("file: song\nold_track: 01\nnew_track: 1\nchanges: 1\n");
        let mut out = Vec::new();
        let preview = print_changes(&mut out, &tracks).unwrap();
        assert_eq!(
            preview,
            Preview {
                writable: 1,
                complete: false,
                refused: false,
            }
        );
        assert_eq!(
            out,
            b"song\n  The daemon did not provide all tag differences.\n0 unchanged songs\n"
        );
    }

    #[test]
    fn tag_preview_requires_exact_changed_fields() {
        let tracks = concat!(
            "file: song.flac\nold_title: Same title\nnew_title: Same title\n",
            "old_year: 1999\nnew_year: 2000\nchanges: 1\n",
        );
        for (fields, complete) in [
            ("fields: title\n", false),
            ("fields: year\n", true),
            ("", false),
        ] {
            let lines = reply(&format!("{tracks}{fields}"));
            let mut out = Vec::new();
            let preview = print_changes(&mut out, &lines).unwrap();
            assert_eq!(preview.complete, complete, "{fields:?}");
            if fields.is_empty() {
                assert!(String::from_utf8_lossy(&out).contains("year: 1999 -> 2000"));
                assert!(
                    confirm_write(&mut out, &b"y\n"[..], true, "Write?", preview.complete).is_err()
                );
            }
        }
        let unchanged = reply("file: song.flac\nchanges: 0\nfields: \n");
        assert!(print_changes(&mut Vec::new(), &unchanged).unwrap().complete);
    }

    #[test]
    fn tag_confirms_writes_only_on_a_terminal() {
        let lines = reply(concat!(
            "file: first.flac\nnew_title: First\nchanges: 1\nfields: title\n",
            "file: second.flac\nnew_title: Second\nchanges: 1\nfields: title\n",
            "file: third.flac\nold_title: Third\nnew_title: Third\nchanges: 0\nfields: \n",
            "file: fourth.flac\nnew_title: Fourth\nrefused: unsupported\nchanges: 0\n",
        ));
        let mut out = Vec::new();
        let preview = print_changes(&mut out, &lines).unwrap();
        let question = format!("Write these changes to {} songs?", preview.writable);
        let before = out.clone();
        let error =
            confirm_write(&mut out, &b"yes\n"[..], false, &question, preview.complete).unwrap_err();
        assert_eq!(
            error.to_string(),
            "Run this from a terminal: it asks before it writes."
        );
        assert_eq!(out, before);
        out.clear();
        assert!(!confirm_write(&mut out, &b"\n"[..], true, &question, preview.complete).unwrap());
        assert_eq!(
            out,
            b"Write these changes to 2 songs? [y/N] Nothing has been changed.\n"
        );
        assert!(confirm_write(&mut out, &b"yes\n"[..], true, &question, true).unwrap());
        assert!(confirm_write(&mut out, &b"yes\n"[..], true, &question, false).is_err());
    }

    #[test]
    fn tag_prints_undo_preview_with_absent_originals() {
        let lines = reply(concat!(
            "change: 20\ncan_undo: 1\n",
            "file: album/song.flac\nstatus: written\nold_title: Original\nnew_title: Fixed\n",
            "new_recording: abc\tdef\nfile: skipped.flac\nstatus: skipped\nnew_title: Skip\n",
        ));
        let mut out = Vec::new();
        assert_eq!(print_undo(&mut out, &lines).unwrap().len(), 1);
        assert_eq!(
            out,
            b"album/song.flac\n  title: Fixed -> Original\n  MusicBrainz recording ID: abc\\tdef -> (none)\n"
        );
    }

    #[test]
    fn tag_lists_changes() {
        let mut out = Vec::new();
        print_history(&mut out, &[]).unwrap();
        assert_eq!(out, b"No tag changes yet.\n");

        let created = 1_767_225_600;
        let date = local_date(created);
        let lines = reply(&format!(
            "change: 2\ncreated: {created}\nstate: running\nlabel: Album\x1b\nundo_of: 1\n\
             written: 0\nskipped: 0\nconflict: 0\ncan_undo: 0\n\
             change: 1\ncreated: {created}\nstate: done\nlabel: Album\n\
             written: 2\nskipped: 1\nconflict: 1\ncan_undo: 1\n"
        ));
        out.clear();
        print_history(&mut out, &lines).unwrap();
        assert_eq!(
            String::from_utf8(out).unwrap(),
            format!(
                "2  {date}  Album\\u{{1b}} (0 written, 0 skipped, 0 in conflict), undo of 1, running, cannot undo\n\
                 1  {date}  Album (2 written, 1 skipped, 1 in conflict)\n  To undo: mcat tag --undo 1\n"
            )
        );
    }

    #[test]
    fn tag_reports_written_skipped_and_conflict_files() {
        let mut out = Vec::new();
        let all = reply("change: 1\nwritten: 1\nskipped: 0\nconflict: 0\ncan_undo: 1\n");
        assert!(print_write_report(&mut out, &all).unwrap());
        assert_eq!(out, b"Wrote 1 songs.\nTo undo: mcat tag --undo 1\n");

        let partial = reply(concat!(
            "change: 2\nwritten: 1\nskipped: 1\nconflict: 1\ncan_undo: 1\n",
            "file: ok.flac\nstatus: written\n",
            "file: skipped\x1b.flac\nstatus: skipped\nreason: in use\n",
            "file: conflict.flac\nstatus: conflict\nreason: file\tchanged\n",
        ));
        out.clear();
        assert!(!print_write_report(&mut out, &partial).unwrap());
        assert_eq!(
            out,
            b"Wrote 1 songs.\nSkipped: skipped\\u{1b}.flac: in use\nConflict: conflict.flac: file\\tchanged\nTo undo: mcat tag --undo 2\n"
        );
    }

    #[test]
    fn tag_repeats_a_search_older_than_the_last_change() {
        let changes = reply("change: 2\ncreated: 100\nchange: 1\ncreated: 50\n");
        assert!(written_since(&changes, 99_999_999_999).unwrap());
        assert!(written_since(&changes, 100_500_000_000).unwrap());
        assert!(!written_since(&changes, 101_000_000_000).unwrap());
        assert!(!written_since(&[], 1).unwrap());
    }

    #[test]
    fn tag_quotes_command_arguments() {
        assert_eq!(
            invocation(
                "my records",
                &format!("--only {}", shell_quote("It's live"))
            ),
            "mcat tag 'my records' --only 'It'\\''s live'"
        );
        assert_eq!(shell_quote(""), "''");
        assert_eq!(shell_quote("A\tB"), "$'A\\U00000009B'");
        assert_eq!(mpd_quote("a\\\"b").unwrap(), "\"a\\\\\\\"b\"");
        assert!(mpd_quote("a\nb").is_err());
    }

    #[test]
    fn tag_converts_existing_paths_relative_to_music_directory() {
        let package = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
        let root = || Ok(package.join("src/.."));
        assert_eq!(
            path_to_uri("src/../Cargo.toml", root).unwrap(),
            "Cargo.toml"
        );
        let absolute = package.join("src/main.rs");
        assert_eq!(
            path_to_uri(absolute.to_str().unwrap(), root).unwrap(),
            "src/main.rs"
        );
        let error = path_to_uri(absolute.to_str().unwrap(), || {
            Ok(package.join("src/../..").join("mcatd"))
        })
        .unwrap_err();
        assert!(
            error
                .to_string()
                .contains("outside the daemon's music directory")
        );
        let missing = "nonexistent: library/track.flac";
        assert_eq!(
            path_to_uri(missing, || panic!("no disk path")).unwrap(),
            missing
        );
    }
}
