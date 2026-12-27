use std::{
    cmp::Reverse,
    collections::{BTreeMap, BTreeSet},
    path::Path,
    sync::LazyLock,
    time::Duration,
};

use regex::{Regex, RegexSet};

use crate::{
    library::Track,
    tagger::{PreparedText, hungarian, normalize_text, prepared_string_dist, text_key},
};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Song {
    pub path: String,
    pub title: String,
    pub duration: Duration,
    pub size: u64,
    pub disc: u32,
    pub track: u32,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Edition {
    pub folders: Vec<String>,
    pub title: String,
    pub songs: Vec<Song>,
    pub lossless: bool,
}

impl Edition {
    pub fn size(&self) -> u64 {
        self.songs
            .iter()
            .map(|song| song.size)
            .fold(0, u64::saturating_add)
    }

    pub fn bitrate(&self) -> u64 {
        let duration = self
            .songs
            .iter()
            .map(|song| song.duration.as_nanos())
            .fold(0, u128::saturating_add);
        let size: u128 = self.songs.iter().map(|song| u128::from(song.size)).sum();
        let bitrate = (size.saturating_mul(8_000_000))
            .checked_div(duration)
            .unwrap_or(0);
        bitrate.min(u128::from(u64::MAX)) as u64
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Group {
    pub artist: String,
    pub title: String,
    pub editions: Vec<Edition>,
}

static DISC: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)\b(?:disc|disk|cd)[\s-]*([0-9]{1,2})").expect("valid disc marker pattern")
});
static NOTES: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"\([^()\[\]]*\)|\[[^()\[\]]*\]").expect("valid album note pattern")
});
static ARTICLE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"^the(?:[^\p{L}\p{M}\p{N}]|$)").expect("valid artist article pattern")
});
static VERSIONS: LazyLock<RegexSet> = LazyLock::new(|| {
    RegexSet::new(
        [
            "live",
            "demo",
            "remix",
            "acoustic",
            "instrumental",
            "mono",
            "unplugged",
            "karaoke",
        ]
        .map(|word| {
            format!(r"(?i)(?:^|[^\p{{L}}\p{{M}}\p{{N}}]){word}(?:$|[^\p{{L}}\p{{M}}\p{{N}}])")
        }),
    )
    .expect("valid version word patterns")
});

fn version_words(title: &str) -> u8 {
    VERSIONS
        .matches(title)
        .into_iter()
        .fold(0, |mask, index| mask | (1 << index))
}

fn disc_marker(text: &str, allow_subtitle: bool) -> Option<(usize, u32)> {
    DISC.captures_iter(text).find_map(|captures| {
        let marker = captures.get(0)?;
        let tail = &text[marker.end()..];
        if tail.starts_with(char::is_numeric)
            || !(tail.trim().is_empty() || allow_subtitle && marker.start() == 0)
        {
            return None;
        }
        let number = captures.get(1)?.as_str().parse().ok()?;
        Some((marker.start(), number))
    })
}

fn directory(path: &str) -> (&str, &str) {
    path.rsplit_once('/').unwrap_or(("", path))
}

fn album_folder(folder: &str) -> (String, Option<u32>) {
    let (parent, name) = directory(folder);
    let Some((start, disc)) = disc_marker(name, true) else {
        return (folder.to_owned(), None);
    };
    let stem = name[..start].trim_end();
    let folder = match (parent, stem) {
        (parent, "") => parent.to_owned(),
        ("", stem) => stem.to_owned(),
        (parent, stem) => format!("{parent}/{stem}"),
    };
    (folder, Some(disc))
}

fn normalized_artist(artist: &str) -> String {
    let text = normalize_text(artist.trim());
    let name = text.trim_start_matches(|ch: char| !ch.is_alphanumeric());
    key_or_original(&ARTICLE.replace(name, ""), &text)
}

fn normalized_album(album: &str) -> String {
    let mut text = normalize_text(album.trim());
    let original = text.clone();
    while let std::borrow::Cow::Owned(without_notes) = NOTES.replace_all(&text, " ") {
        text = without_notes;
    }
    let stem = disc_marker(&text, false).map_or(text.as_str(), |(start, _)| &text[..start]);
    key_or_original(stem, &original)
}

fn key_or_original(text: &str, original: &str) -> String {
    let mut key = text_key(text);
    if key.is_empty() {
        key = text_key(original);
        if key.is_empty() {
            key = original.to_owned();
        }
    }
    key
}

#[derive(Default)]
struct EditionTracks<'a> {
    folders: BTreeSet<&'a str>,
    artists: BTreeMap<&'a str, usize>,
    titles: BTreeMap<&'a str, usize>,
    songs: Vec<Song>,
}

fn most_common(tags: BTreeMap<&str, usize>) -> String {
    tags.into_iter()
        .min_by_key(|&(tag, count)| (Reverse(count), tag))
        .map_or_else(String::new, |(tag, _)| tag.to_owned())
}

struct Candidate {
    artist: String,
    album: String,
    versions: u8,
    songs: Vec<MatchSong>,
    edition: Edition,
    bitrate_step: u32,
}

impl Candidate {
    fn new(album: String, mut tracks: EditionTracks<'_>) -> Self {
        tracks.songs.sort_unstable_by(|a, b| {
            (a.disc, a.track, &a.path, &a.title, a.duration, a.size)
                .cmp(&(b.disc, b.track, &b.path, &b.title, b.duration, b.size))
        });
        let lossless = tracks.songs.iter().all(|song| {
            Path::new(&song.path).extension().is_some_and(|ext| {
                ext.eq_ignore_ascii_case("flac") || ext.eq_ignore_ascii_case("wav")
            })
        });
        let edition = Edition {
            folders: tracks.folders.into_iter().map(str::to_owned).collect(),
            title: most_common(tracks.titles),
            songs: tracks.songs,
            lossless,
        };
        // Fixed 5% steps keep the preference order transitive.
        let bitrate_step = ((edition.bitrate() as f64).ln() / 1.05_f64.ln()).floor() as u32;
        Self {
            artist: most_common(tracks.artists),
            album,
            versions: version_words(&edition.title),
            songs: edition.songs.iter().map(MatchSong::new).collect(),
            edition,
            bitrate_step,
        }
    }

    fn preference(
        &self,
    ) -> (
        Reverse<usize>,
        Reverse<bool>,
        Reverse<u32>,
        usize,
        &[String],
    ) {
        let first = self.edition.folders.first().map_or("", String::as_str);
        (
            Reverse(self.songs.len()),
            Reverse(self.edition.lossless),
            Reverse(self.bitrate_step),
            first.len(),
            &self.edition.folders,
        )
    }

    fn contains(&self, other: &Self) -> bool {
        self.versions == other.versions
            && (self.album == other.album
                || self.songs.len() == other.songs.len() && other.songs.len() >= 5)
            && pairs(&other.songs, &self.songs, self.album == other.album).len()
                == other.songs.len()
    }
}

fn nonempty(tag: Option<&str>) -> Option<&str> {
    tag.filter(|text| !text.trim().is_empty())
}

pub fn find(tracks: &[(Track, u64)]) -> Vec<Group> {
    let mut editions = BTreeMap::<_, EditionTracks<'_>>::new();
    for (track, size) in tracks {
        let Some(album) = nonempty(track.album.as_deref()) else {
            continue;
        };
        let Some(artist) =
            nonempty(track.album_artist.as_deref()).or(nonempty(track.artist.as_deref()))
        else {
            continue;
        };
        let (folder, _) = directory(&track.path);
        let (album_folder, disc) = album_folder(folder);
        let edition = editions
            .entry((
                normalized_artist(artist),
                normalized_album(album),
                album_folder,
            ))
            .or_default();
        edition.folders.insert(folder);
        *edition.artists.entry(artist).or_default() += 1;
        *edition.titles.entry(album).or_default() += 1;
        edition.songs.push(Song {
            path: track.path.clone(),
            title: track.title.clone().unwrap_or_default(),
            duration: track.duration,
            size: *size,
            disc: disc.or(track.disc_no).unwrap_or(1),
            track: track.track_no.unwrap_or(0),
        });
    }

    let mut artists = BTreeMap::<_, Vec<_>>::new();
    for ((artist, album, _), tracks) in editions {
        if tracks.songs.len() >= 3 {
            artists
                .entry(artist)
                .or_default()
                .push(Candidate::new(album, tracks));
        }
    }

    let mut groups = Vec::new();
    for mut candidates in artists.into_values() {
        candidates.sort_by(|a, b| a.preference().cmp(&b.preference()));
        let mut artist_groups: Vec<Vec<Candidate>> = Vec::new();
        for candidate in candidates {
            if let Some(group) = artist_groups.iter_mut().find(|group| {
                group
                    .iter()
                    .all(|member| member.edition.folders != candidate.edition.folders)
                    && group[0].contains(&candidate)
            }) {
                group.push(candidate);
            } else {
                artist_groups.push(vec![candidate]);
            }
        }
        for group in artist_groups.into_iter().filter(|group| group.len() >= 2) {
            groups.push(Group {
                artist: group[0].artist.clone(),
                title: group[0].edition.title.clone(),
                editions: group
                    .into_iter()
                    .map(|candidate| candidate.edition)
                    .collect(),
            });
        }
    }

    groups.sort_by(|a, b| {
        (&a.artist, &a.title, &a.editions[0].folders).cmp(&(
            &b.artist,
            &b.title,
            &b.editions[0].folders,
        ))
    });
    groups
}

struct MatchSong {
    title: PreparedText,
    duration: Duration,
    versions: u8,
    position: (u32, u32),
}

impl MatchSong {
    fn new(song: &Song) -> Self {
        Self {
            title: PreparedText::new(&song.title),
            duration: song.duration,
            versions: version_words(&song.title),
            position: (song.disc, song.track),
        }
    }

    fn cost(&self, other: &Self) -> Option<f64> {
        self.titled_cost(other, 10)
    }

    /// For editions already known to be the same album: fade-outs differ between
    /// pressings, and a shortened title still has the same track number. Different
    /// titles at the same position are not enough: they may be unique bonus tracks.
    fn loose_cost(&self, other: &Self) -> Option<f64> {
        let duration = self.duration.abs_diff(other.duration);
        self.titled_cost(other, 20).or_else(|| {
            let (a, b) = (&self.title.key, &other.title.key);
            let shortened = a.len().min(b.len()) >= 4 && (a.contains(b) || b.contains(a));
            (shortened
                && self.position == other.position
                && self.position.1 != 0
                && self.versions == other.versions
                && duration <= Duration::from_secs(10))
            .then_some(1.0 + duration.as_secs_f64() / 10.0)
        })
    }

    fn titled_cost(&self, other: &Self, max_seconds: u64) -> Option<f64> {
        let duration = self.duration.abs_diff(other.duration);
        if duration > Duration::from_secs(max_seconds)
            || self.versions != other.versions
            || self.title.key.is_empty()
            || other.title.key.is_empty()
        {
            return None;
        }
        let title = prepared_string_dist(&self.title, &other.title);
        (title <= 0.25).then_some(title + duration.as_secs_f64() / 10.0)
    }
}

/// One-to-one pairs of the same song; `rows` must not be longer than `columns`.
fn pairs(rows: &[MatchSong], columns: &[MatchSong], same_album: bool) -> Vec<(usize, usize)> {
    let mut pairs = assignment(
        &rows.iter().collect::<Vec<_>>(),
        &columns.iter().collect::<Vec<_>>(),
        MatchSong::cost,
    );
    if !same_album || pairs.len() == rows.len() || pairs.len() * 5 < rows.len() * 3 {
        return pairs;
    }
    let left = |len: usize, used: Vec<usize>| -> Vec<usize> {
        (0..len).filter(|index| !used.contains(index)).collect()
    };
    let left_rows = left(rows.len(), pairs.iter().map(|pair| pair.0).collect());
    let left_columns = left(columns.len(), pairs.iter().map(|pair| pair.1).collect());
    let rest = assignment(
        &left_rows.iter().map(|&row| &rows[row]).collect::<Vec<_>>(),
        &left_columns
            .iter()
            .map(|&column| &columns[column])
            .collect::<Vec<_>>(),
        MatchSong::loose_cost,
    );
    pairs.extend(
        rest.into_iter()
            .map(|(row, column)| (left_rows[row], left_columns[column])),
    );
    pairs
}

fn assignment(
    rows: &[&MatchSong],
    columns: &[&MatchSong],
    cost: fn(&MatchSong, &MatchSong) -> Option<f64>,
) -> Vec<(usize, usize)> {
    if rows.is_empty() || columns.is_empty() {
        return Vec::new();
    }
    // One forbidden edge outweighs every valid edge combined: a valid one costs under 3.
    let forbidden = 3.0 * rows.len() as f64 + 1.0;
    let costs: Vec<Vec<_>> = rows
        .iter()
        .map(|row| {
            columns
                .iter()
                .map(|column| cost(row, column).unwrap_or(forbidden))
                .collect()
        })
        .collect();
    hungarian(&costs)
        .into_iter()
        .filter(|&(row, column)| costs[row][column] < forbidden)
        .collect()
}

pub fn counterparts(kept: &Edition, other: &Edition) -> Vec<Option<usize>> {
    let same_album = normalized_album(&kept.title) == normalized_album(&other.title);
    let kept: Vec<_> = kept.songs.iter().map(MatchSong::new).collect();
    let other: Vec<_> = other.songs.iter().map(MatchSong::new).collect();
    let mut result = vec![None; other.len()];
    if other.len() <= kept.len() {
        for (song, counterpart) in pairs(&other, &kept, same_album) {
            result[song] = Some(counterpart);
        }
    } else {
        for (counterpart, song) in pairs(&kept, &other, same_album) {
            result[song] = Some(counterpart);
        }
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    const SONGS: &[&str] = &[
        "Overture",
        "Nightfall",
        "Sunrise",
        "Rain Dance",
        "Last Waltz",
        "Fanfare",
    ];

    fn tracks(folder: &str, album: &str, ext: &str, songs: &[&str]) -> Vec<(Track, u64)> {
        let prefix = if folder.is_empty() {
            String::new()
        } else {
            format!("{folder}/")
        };
        songs
            .iter()
            .enumerate()
            .map(|(i, &title)| {
                (
                    Track {
                        id: 0,
                        path: format!("{prefix}{i}.{ext}"),
                        mtime: 0,
                        title: Some(title.into()),
                        artist: Some("Other Artist".into()),
                        album: Some(album.into()),
                        album_artist: Some("The Échoes".into()),
                        genre: None,
                        date: None,
                        track_no: Some(i as u32 + 1),
                        disc_no: None,
                        duration: Duration::from_secs(180),
                    },
                    7_200_000,
                )
            })
            .collect()
    }

    fn edition(songs: &[(&str, u64)]) -> Edition {
        Edition {
            folders: Vec::new(),
            title: String::new(),
            lossless: false,
            songs: songs
                .iter()
                .map(|&(title, duration)| Song {
                    path: String::new(),
                    title: title.into(),
                    duration: Duration::from_secs(duration),
                    size: 0,
                    disc: 1,
                    track: 0,
                })
                .collect(),
        }
    }

    #[test]
    fn pressings_and_disc_folders() {
        let album = "Physical Graffiti";
        let sacd = "Making Movies (1980) [SACD] (2012 SHM-SACD)";
        for (folder, expected) in [
            ("edition/disc1", ("edition", Some(1))),
            ("edition/disk2", ("edition", Some(2))),
            ("edition/CD 1", ("edition", Some(1))),
            ("edition/CD - 1", ("edition", Some(1))),
            ("edition/Disc 1 - Live", ("edition", Some(1))),
            ("artist/X Disc 1", ("artist/X", Some(1))),
            ("artist/X Cd 2", ("artist/X", Some(2))),
            ("CD2", ("", Some(2))),
            ("artist/X Disc 123", ("artist/X Disc 123", None)),
            ("artist/X abcdisc1", ("artist/X abcdisc1", None)),
            (sacd, (sacd, None)),
        ] {
            let (base, number) = album_folder(folder);
            assert_eq!((base.as_str(), number), expected, "{folder}");
        }

        let mut input = [
            tracks("US/disc1", album, "flac", &SONGS[..3]),
            tracks(
                "US/disk2",
                "Physical Graffiti CD 2 (Swan Song, USA)",
                "FLAC",
                &SONGS[3..],
            ),
            tracks(
                "DE Disc 1",
                "Physical Graffiti [Germany]",
                "wav",
                &SONGS[..3],
            ),
            tracks("DE Cd 2", "Physical Graffiti [Germany]", "wav", &SONGS[3..]),
            tracks(sacd, "Physical Graffiti (Japan)", "mp3", SONGS),
        ]
        .concat();
        for (track, _) in &mut input[3..6] {
            track.disc_no = Some(8);
        }
        let groups = find(&input);
        assert_eq!(groups.len(), 1);
        let editions = &groups[0].editions;
        assert_eq!(editions.len(), 3);
        assert_eq!(editions[0].folders, ["DE Cd 2", "DE Disc 1"]);
        assert_eq!(editions[1].folders, ["US/disc1", "US/disk2"]);
        assert_eq!(editions[2].folders, [sacd]);
        assert_eq!(editions[1].title, album);
        assert_eq!(
            editions[1]
                .songs
                .iter()
                .map(|song| song.disc)
                .collect::<Vec<_>>(),
            [1, 1, 1, 2, 2, 2]
        );
    }

    #[test]
    fn contained_editions_and_unique_bonus_tracks() {
        let full = tracks("full", "Album", "mp3", SONGS);
        let partial = tracks("partial/CD 2", "Album", "flac", &SONGS[3..]);
        let base = tracks("base", "Album", "flac", &SONGS[..5]);
        let unique = tracks(
            "unique",
            "Album",
            "flac",
            &[&SONGS[..5], &["Cymbals"]].concat(),
        );

        let groups = find(&[partial.clone(), full.clone(), base.clone()].concat());
        assert_eq!(groups.len(), 1);
        assert_eq!(
            groups[0]
                .editions
                .iter()
                .map(|edition| edition.folders[0].as_str())
                .collect::<Vec<_>>(),
            ["full", "base", "partial/CD 2"]
        );
        assert!(find(&[full.clone(), unique.clone()].concat()).is_empty());
        let groups = find(&[full, base, unique].concat());
        assert_eq!(groups[0].editions.len(), 2);
    }

    #[test]
    fn album_match_rules() {
        for (title, songs, offset, expected) in [
            ("I (Live)", SONGS, 0, false),
            ("I [Demo]", SONGS, 0, false),
            ("I", SONGS, 11, false),
            ("I", SONGS, 10, true),
            ("Led Zeppelin I", SONGS, 0, true),
            (
                "Led Zeppelin II",
                &["Bells", "Whistle", "Clouds", "Steeple", "Bass", "March"][..],
                0,
                false,
            ),
            (
                "Compilation",
                &[
                    "Overture",
                    "Nightfall",
                    "Sunrise",
                    "Steeple",
                    "Bass",
                    "March",
                ][..],
                0,
                false,
            ),
            ("Compilation", &SONGS[..5], 0, false),
        ] {
            let mut other = tracks("b", title, "mp3", songs);
            for (track, _) in &mut other {
                track.duration += Duration::from_secs(offset);
            }
            assert_eq!(
                !find(&[tracks("a", "I", "mp3", SONGS), other].concat()).is_empty(),
                expected,
                "{title} ({offset}s)"
            );
        }
    }

    #[test]
    fn same_album_tolerates_fades_and_shortened_titles() {
        let edit = |title: &str, offset, album| {
            let mut other = tracks("b", album, "mp3", SONGS);
            other[3].0.title = Some(title.into());
            other[3].0.duration += Duration::from_secs(offset);
            let groups = find(&[tracks("a", "I", "mp3", SONGS), other].concat());
            groups.first().map(|group| {
                let [kept, other] = &group.editions[..] else {
                    panic!("expected two editions");
                };
                counterparts(kept, other)
            })
        };
        let all = Some((0..6).map(Some).collect::<Vec<_>>());
        assert_eq!(edit("Rain Dance", 14, "I"), all);
        assert_eq!(edit("Thunder/Rain Dance", 10, "I"), all);
        for (title, offset, album) in [
            ("Rain Dance", 21, "I"),
            ("Thunder/Rain Dance", 11, "I"),
            ("Thunder", 0, "I"),
            ("Rain Dance (Live)", 0, "I"),
            ("Rain Dance", 14, "Led Zeppelin I"),
        ] {
            assert_eq!(edit(title, offset, album), None, "{title} {offset} {album}");
        }
    }

    #[test]
    fn group_checks_preferred_edition_and_distinct_folders() {
        let at = |folder, title, offset| {
            let mut input = tracks(folder, title, "mp3", SONGS);
            for (track, _) in &mut input {
                track.duration += Duration::from_secs(offset);
            }
            input
        };
        let groups = find(&[at("a", "I", 0), at("bb", "I", 10), at("ccc", "I", 20)].concat());
        assert_eq!(groups.len(), 1);
        assert_eq!(groups[0].editions.len(), 2);

        let mut same_folder = at("a", "Led Zeppelin I", 0);
        for (track, _) in &mut same_folder {
            track.path = track.path.replace(".mp3", ".flac");
        }
        assert!(find(&[at("a", "I", 0), same_folder].concat()).is_empty());
    }

    #[test]
    fn preference_and_determinism() {
        let mut input = [
            tracks("", "Pressing", "mp3", SONGS),
            tracks("lossless", "Pressing", "FLAC", SONGS),
            tracks("a", "Pressing", "mp3", SONGS),
            tracks("longer", "Pressing", "mp3", SONGS),
        ]
        .concat();
        for (track, size) in &mut input[12..18] {
            track.album_artist = Some("ECHOES".into());
            *size *= 2;
        }
        let groups = find(&input);
        assert_eq!(groups.len(), 1);
        let editions = &groups[0].editions;
        assert_eq!(
            editions
                .iter()
                .map(|edition| edition.folders[0].as_str())
                .collect::<Vec<_>>(),
            ["lossless", "a", "", "longer"]
        );
        assert!(editions[0].lossless);
        assert_eq!(editions[0].size(), 43_200_000);
        assert_eq!(editions[0].bitrate(), 320);
        assert_eq!(edition(&[("Silence", 0)]).bitrate(), 0);
        input.reverse();
        assert_eq!(find(&input), groups);
    }

    #[test]
    fn song_counterparts() {
        for (kept, other, expected) in [
            (
                vec![("Rain", 100), ("Rain", 130)],
                vec![("Rain", 130), ("Bonus", 130), ("Rain", 100)],
                vec![Some(1), None, Some(0)],
            ),
            (
                vec![("Rain", 100), ("Rain", 110)],
                vec![("Rain", 100), ("Rain", 90)],
                vec![Some(1), Some(0)],
            ),
            (
                vec![("Rain", 100), ("Rain (Live)", 100)],
                vec![("Rain (Live)", 100), ("Rain (Demo)", 100)],
                vec![Some(1), None],
            ),
            (
                vec![("Rain (Lively)", 100)],
                vec![("Rain (Live)", 100)],
                vec![None],
            ),
            (
                vec![("", 100)],
                vec![("", 100), (" ", 100)],
                vec![None, None],
            ),
            (
                vec![("Москва", 100), ("東京", 100)],
                vec![("МОСКВА", 100), ("東京", 100), ("大阪", 100)],
                vec![Some(0), Some(1), None],
            ),
            (vec![], vec![("Rain", 100)], vec![None]),
        ] {
            assert_eq!(
                counterparts(&edition(&kept), &edition(&other)),
                expected,
                "{kept:?} vs {other:?}"
            );
        }
    }

    #[test]
    fn empty_missing_and_non_latin_tags() {
        assert!(find(&[]).is_empty());
        assert!(
            find(
                &[
                    tracks("a", "東京", "mp3", &SONGS[..3]),
                    tracks("b", "大阪", "mp3", &SONGS[..3]),
                    tracks("c", "東京", "mp3", &SONGS[..2]),
                ]
                .concat()
            )
            .is_empty()
        );

        let mut no_album = tracks("b", "Москва", "mp3", SONGS);
        let mut no_artist = tracks("c", "Москва", "mp3", SONGS);
        let mut fallback_artist = tracks("d", "МОСКВА", "mp3", SONGS);
        for (track, _) in &mut no_album {
            track.album = None;
        }
        for (track, _) in &mut no_artist {
            track.artist = None;
            track.album_artist = Some(" ".into());
        }
        for (track, _) in &mut fallback_artist {
            track.artist = track.album_artist.take();
        }
        let groups = find(
            &[
                tracks("a", "Москва", "mp3", SONGS),
                no_album,
                no_artist,
                fallback_artist,
            ]
            .concat(),
        );
        assert_eq!(groups.len(), 1);
        assert_eq!(groups[0].editions.len(), 2);
    }

    #[test]
    #[ignore = "read-only scan of MCAT_LIBRARY_DIR"]
    fn scan_real_editions() -> Result<(), Box<dyn std::error::Error>> {
        use std::{fs, io, path::PathBuf, time::Instant};

        let root =
            PathBuf::from(std::env::var_os("MCAT_LIBRARY_DIR").ok_or_else(|| {
                io::Error::new(io::ErrorKind::InvalidInput, "set MCAT_LIBRARY_DIR")
            })?);
        let temp = tempfile::tempdir()?;
        let mut library = crate::Library::open(&temp.path().join("library.db"), &root)?;
        library.update()?;
        let tracks = library
            .tracks_under("")?
            .into_iter()
            .map(|track| {
                let size = fs::metadata(root.join(&track.path))?.len();
                Ok((track, size))
            })
            .collect::<io::Result<Vec<_>>>()?;

        let start = Instant::now();
        let groups = find(&tracks);
        println!("find elapsed: {:?}", start.elapsed());
        let mut extra_editions = 0;
        let mut extra_songs = 0;
        let mut bytes = 0_u128;
        for group in &groups {
            let reclaimable: u128 = group.editions[1..]
                .iter()
                .map(|edition| u128::from(edition.size()))
                .sum();
            println!(
                "{} - {} | {} editions | {:.2} MB freed by keeping the first",
                group.artist,
                group.title,
                group.editions.len(),
                reclaimable as f64 / 1e6,
            );
            for edition in &group.editions {
                let quality = if edition.lossless { " | lossless" } else { "" };
                println!(
                    "  {} songs{quality} | {} kbit/s | {:?}",
                    edition.songs.len(),
                    edition.bitrate(),
                    edition.folders
                );
            }
            extra_editions += group.editions.len() - 1;
            extra_songs += group.editions[1..]
                .iter()
                .map(|edition| edition.songs.len())
                .sum::<usize>();
            bytes += reclaimable;
        }
        println!(
            "{} groups | {extra_editions} extra editions | {extra_songs} extra songs | {:.2} MB total",
            groups.len(),
            bytes as f64 / 1e6,
        );
        Ok(())
    }
}
