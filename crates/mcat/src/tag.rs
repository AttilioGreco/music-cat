use std::collections::BTreeMap;
use std::io::{self, IsTerminal, Write};
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail, ensure};

use super::{Ack, Connection, State, ensure_done, escape_controls};

#[derive(clap::Args)]
pub(super) struct Args {
    #[arg(value_name = "PATH")]
    path: String,
    /// Select songs with this album tag (empty for songs without an album)
    #[arg(long, value_name = "ALBUM")]
    only: Option<String>,
    #[arg(long, value_name = "NAME")]
    artist: Option<String>,
    #[arg(long, value_name = "TITLE")]
    album: Option<String>,
    #[arg(long, value_name = "ID", conflicts_with_all = ["artist", "album"])]
    release: Option<String>,
    /// Show the song changes for proposal N
    #[arg(long, value_name = "N")]
    songs: Option<usize>,
}

impl Args {
    pub(super) fn run(self) -> Result<bool> {
        let options = [
            ("only", self.only.as_deref()),
            ("artist", self.artist.as_deref()),
            ("album", self.album.as_deref()),
            ("release", self.release.as_deref()),
        ];
        let mut connection = Connection::connect()?;
        // Check support before config, which older daemons deny even on a local connection.
        let latest = match connection.command("mcat_tag") {
            Ok(lines) => lines,
            Err(error) if error.downcast_ref::<Ack>().is_some_and(|ack| ack.code(50)) => Vec::new(),
            Err(error) => return Err(error),
        };
        let uri = path_to_uri(&self.path, || {
            let config = connection.command("config")?;
            let directory = value(&config, "music_directory");
            ensure!(
                !directory.is_empty(),
                "The daemon did not report its music directory."
            );
            Ok(PathBuf::from(directory))
        })?;
        let quoted_uri = mpd_quote(&uri)?;
        let result = if self.songs.is_some()
            && options.iter().all(|(_, option)| option.is_none())
            && value(&latest, "state") == "done"
            && value(&latest, "uri") == uri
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
                        print_album_choices(&mut connection, &quoted_uri, &self.path)?;
                        return Ok(false);
                    }
                    return Err(error);
                }
            };
            wait(&mut connection, number(&started, "search")?)?
        };
        let mut out = io::stdout().lock();
        if let Some(proposal) = self.songs {
            let id: u64 = number(&result, "search")?;
            let tracks = connection.command(&format!("mcat_tag_tracks {id} {proposal}"))?;
            print_changes(&mut out, &tracks)?;
        } else {
            print_albums(&mut out, &result, self.release.as_deref())?;
            writeln!(
                out,
                "{} shows what would change.",
                invocation(&self.path, "--songs N")
            )?;
        }
        writeln!(out, "Nothing has been changed.")?;
        Ok(true)
    }
}

fn path_to_uri(path: &str, music_directory: impl FnOnce() -> Result<PathBuf>) -> Result<String> {
    let path_on_disk = Path::new(path);
    if !path_on_disk.try_exists()? {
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
        .to_owned())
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

fn sections<'a>(mut lines: &'a [String], marker: &'a str) -> impl Iterator<Item = &'a [String]> {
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
            for key in ["date", "country", "format"] {
                let detail = value(proposal, key);
                if !detail.is_empty() {
                    write!(out, " {}", escape_controls(detail))?;
                }
            }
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

fn similarity(lines: &[String]) -> Result<f64> {
    let score = number(lines, "similarity")?;
    ensure!(
        (0.0..=100.0).contains(&score),
        "Invalid similarity in MPD reply"
    );
    Ok(score)
}

const TAGS: [(&str, &str, &str); 7] = [
    ("title", "old_title", "new_title"),
    ("artist", "old_artist", "new_artist"),
    ("album", "old_album", "new_album"),
    ("album artist", "old_albumartist", "new_albumartist"),
    ("year", "old_year", "new_year"),
    ("track", "old_track", "new_track"),
    ("disc", "old_disc", "new_disc"),
];

fn print_changes(out: &mut impl Write, lines: &[String]) -> Result<()> {
    let songs: Vec<_> = sections(lines, "file: ")
        .map(|song| TAGS.map(|(_, old, new)| (value(song, old), value(song, new))))
        .collect();
    let mut shared = [false; TAGS.len()];
    if let Some(first) = songs.first() {
        for index in [2, 3, 4, 6] {
            let (old, new) = first[index];
            if old != new && songs.iter().all(|song| song[index] == first[index]) {
                print_change(out, "", TAGS[index].0, old, new)?;
                shared[index] = true;
            }
        }
    }

    let mut unchanged = 0;
    for (song, changes) in sections(lines, "file: ").zip(songs) {
        if changes.iter().all(|(old, new)| old == new) {
            unchanged += 1;
            continue;
        }
        writeln!(out, "{}", file_name(value(song, "file")))?;
        for (index, (old, new)) in changes.into_iter().enumerate() {
            if old != new && !shared[index] {
                print_change(out, "  ", TAGS[index].0, old, new)?;
            }
        }
    }
    writeln!(out, "{unchanged} unchanged songs")?;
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
    Ok(())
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
    use clap::Parser;

    use super::*;
    use crate::{Cli, Command};

    fn reply(text: &str) -> Vec<String> {
        text.lines().map(str::to_owned).collect()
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
            "old_album: Album\nnew_album: The Album\nnew_albumartist: The Band\nnew_year: 1969\n",
            "old_track: 01\nnew_track: 1\nnew_disc: 1\n",
            "file: records/b.flac\nold_artist: Band\nnew_artist: The Band\n",
            "old_album: Album\nnew_album: The Album\nnew_albumartist: The Band\nnew_year: 1969\n",
            "extra: records/c\x1b.flac\nmissing: 1-3 Third/Fourth\n",
        ));
        let mut out = Vec::new();
        print_changes(&mut out, &lines).unwrap();
        assert_eq!(
            String::from_utf8(out).unwrap(),
            concat!(
                "album: Album -> The Album\nalbum artist: (none) -> The Band\nyear: (none) -> 1969\n",
                "a.flac\n  title: (none) -> First\n  track: 01 -> 1\n  disc: (none) -> 1\n",
                "b.flac\n  artist: Band -> The Band\n0 unchanged songs\n",
                "Extra songs:\n  c\\u{1b}.flac\nMissing tracks:\n  1-3 Third/Fourth\n",
            )
        );

        let lines = reply("file: a.flac\nold_title: First\nnew_title: First\n");
        let mut out = Vec::new();
        print_changes(&mut out, &lines).unwrap();
        assert_eq!(out, b"1 unchanged songs\n");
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
