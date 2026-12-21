//! Offline MusicBrainz release matching, ported from beets at commit b78dc2b.
//! beets copyright (c) 2010-2016 Adrian Sampson, MIT license.

/*
Permission is hereby granted, free of charge, to any person obtaining a copy
of this software and associated documentation files (the "Software"), to deal
in the Software without restriction, including without limitation the rights
to use, copy, modify, merge, publish, distribute, sublicense, and/or sell
copies of the Software, and to permit persons to whom the Software is
furnished to do so, subject to the following conditions:

The above copyright notice and this permission notice shall be included in
all copies or substantial portions of the Software.

THE SOFTWARE IS PROVIDED "AS IS", WITHOUT WARRANTY OF ANY KIND, EXPRESS OR
IMPLIED, INCLUDING BUT NOT LIMITED TO THE WARRANTIES OF MERCHANTABILITY,
FITNESS FOR A PARTICULAR PURPOSE AND NONINFRINGEMENT. IN NO EVENT SHALL THE
AUTHORS OR COPYRIGHT HOLDERS BE LIABLE FOR ANY CLAIM, DAMAGES OR OTHER
LIABILITY, WHETHER IN AN ACTION OF CONTRACT, TORT OR OTHERWISE, ARISING FROM,
OUT OF OR IN CONNECTION WITH THE SOFTWARE OR THE USE OR OTHER DEALINGS IN
THE SOFTWARE.
*/

use std::{
    cmp::Reverse,
    collections::{HashMap, HashSet},
    hash::Hash,
    path::Path,
    sync::LazyLock,
    time::{Duration, SystemTime},
};

use lofty::{
    file::AudioFile,
    tag::{Accessor, ItemKey},
};
use regex::Regex;

use crate::{
    Result,
    library::{audio_tag, read_audio, tag_date},
};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Song {
    pub title: String,
    pub artist: String,
    pub album: String,
    pub album_artist: String,
    pub year: Option<i32>,
    pub track: Option<u32>,
    pub disc: Option<u32>,
    pub duration: Duration,
    pub release_id: Option<String>,
    pub recording_id: Option<String>,
    pub release_track_id: Option<String>,
}

pub fn read_song(path: &Path) -> Result<Song> {
    let audio = read_audio(path)?;
    let tag = audio_tag(&audio);
    let text = |key| tag.and_then(|tag| tag.get_string(key));
    let id = |key| {
        text(key)
            .map(str::trim)
            .and_then(nonempty)
            .map(str::to_owned)
    };
    Ok(Song {
        title: tag
            .and_then(Accessor::title)
            .unwrap_or_default()
            .into_owned(),
        artist: tag
            .and_then(Accessor::artist)
            .unwrap_or_default()
            .into_owned(),
        album: tag
            .and_then(Accessor::album)
            .unwrap_or_default()
            .into_owned(),
        album_artist: text(ItemKey::AlbumArtist).unwrap_or_default().to_owned(),
        year: tag
            .and_then(tag_date)
            .and_then(|date| date.trim().split('-').next()?.parse().ok()),
        track: tag.and_then(Accessor::track),
        disc: tag.and_then(Accessor::disk),
        duration: audio.properties().duration(),
        release_id: id(ItemKey::MusicBrainzReleaseId),
        recording_id: id(ItemKey::MusicBrainzRecordingId),
        release_track_id: id(ItemKey::MusicBrainzTrackId),
    })
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Release {
    pub id: String,
    pub group_id: String,
    pub title: String,
    pub artist: String,
    pub year: Option<i32>,
    pub date: Option<String>,
    pub original_year: Option<i32>,
    pub country: Option<String>,
    pub format: Option<String>,
    pub various_artists: bool,
    pub tracks: Vec<Track>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Track {
    pub recording_id: String,
    pub release_track_id: String,
    pub title: String,
    pub artist: String,
    pub duration: Option<Duration>,
    pub index: u32,
    pub disc: u32,
    pub number: u32,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Match {
    pub distance: f64,
    pub pairs: Vec<(usize, usize)>,
    /// The distance for each entry in `pairs`, in the same order.
    pub pair_distances: Vec<f64>,
    pub extra_songs: Vec<usize>,
    pub missing_tracks: Vec<usize>,
}

impl Match {
    pub fn similarity(&self) -> f64 {
        100.0 * (1.0 - self.distance)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SearchTerms {
    pub release_id: Option<String>,
    pub artist: String,
    pub album: String,
    pub various_artists: bool,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Album {
    pub group_id: String,
    pub releases: Vec<(usize, Match)>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Confidence {
    Low,
    Medium,
    Strong,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Ranking {
    pub albums: Vec<Album>,
    pub confidence: Confidence,
    pub runner_up_gap: Option<f64>,
}

const VA_ARTISTS: [&str; 5] = ["", "various artists", "various", "va", "unknown"];

fn nonempty(text: &str) -> Option<&str> {
    Some(text).filter(|text| !text.is_empty())
}

fn most_common<T: Copy + Eq + Hash>(values: impl Iterator<Item = T>) -> Option<T> {
    let mut counts = HashMap::new();
    for (index, value) in values.enumerate() {
        counts.entry(value).or_insert((0, Reverse(index))).0 += 1;
    }
    counts
        .into_iter()
        .max_by_key(|&(_, count)| count)
        .map(|(value, _)| value)
}

pub fn search_terms(songs: &[Song]) -> SearchTerms {
    let album_artist = songs
        .first()
        .and_then(|song| nonempty(&song.album_artist))
        .filter(|&artist| songs.iter().all(|song| song.album_artist == artist));
    let artist = album_artist
        .or_else(|| most_common(songs.iter().filter_map(|song| nonempty(&song.artist))))
        .unwrap_or_default();
    let credited = songs.iter().filter(|song| !song.artist.is_empty()).count();
    let by_artist = songs.iter().filter(|song| song.artist == artist).count();
    let release_id = songs
        .first()
        .and_then(|song| song.release_id.as_deref().and_then(nonempty))
        .filter(|&id| {
            songs
                .iter()
                .all(|song| song.release_id.as_deref() == Some(id))
        });
    SearchTerms {
        release_id: release_id.map(str::to_owned),
        artist: artist.to_owned(),
        album: most_common(songs.iter().filter_map(|song| nonempty(&song.album)))
            .unwrap_or_default()
            .to_owned(),
        various_artists: VA_ARTISTS.contains(&artist.to_lowercase().as_str())
            // Unlike beets, a guest or an untagged song does not make a compilation.
            || (album_artist.is_none() && by_artist * 2 < credited),
    }
}

// Only scales the year penalty, so an approximate calendar is enough.
fn current_year() -> i32 {
    const SECONDS_PER_YEAR: u64 = 31_556_952;
    SystemTime::UNIX_EPOCH.elapsed().map_or(1970, |since| {
        1970 + (since.as_secs() / SECONDS_PER_YEAR) as i32
    })
}

pub fn match_release(songs: &[Song], release: &Release) -> Option<Match> {
    match_release_in_year(songs, release, current_year())
}

pub fn rank(songs: &[Song], releases: &[Release]) -> Ranking {
    let current_year = current_year();
    let mut seen = HashSet::new();
    let mut matches: Vec<_> = releases
        .iter()
        .enumerate()
        .filter(|(_, release)| !release.tracks.is_empty() && seen.insert(release.id.as_str()))
        .filter_map(|(index, release)| {
            match_release_in_year(songs, release, current_year).map(|matched| (index, matched))
        })
        .collect();
    matches.sort_by(|(_, a), (_, b)| a.distance.total_cmp(&b.distance));

    let mut groups = HashMap::new();
    let mut albums: Vec<Album> = Vec::new();
    for (index, matched) in matches {
        let group = releases[index].group_id.as_str();
        let album_index = if group.is_empty() {
            albums.len()
        } else {
            *groups.entry(group).or_insert(albums.len())
        };
        if album_index == albums.len() {
            albums.push(Album {
                group_id: group.to_owned(),
                releases: Vec::new(),
            });
        }
        albums[album_index].releases.push((index, matched));
    }

    let best = albums.first().map(|album| &album.releases[0].1);
    let confidence = match best {
        Some(best)
            if best.distance < 0.04
                && best.extra_songs.is_empty()
                && best.missing_tracks.is_empty() =>
        {
            Confidence::Strong
        }
        Some(best) if best.distance <= 0.25 => Confidence::Medium,
        _ => Confidence::Low,
    };
    let runner_up_gap = best.and_then(|best| {
        albums
            .get(1)
            .map(|album| album.releases[0].1.distance - best.distance)
    });
    Ranking {
        albums,
        confidence,
        runner_up_gap,
    }
}

static STRING_PATTERNS: LazyLock<[(Regex, &str, f64); 6]> = LazyLock::new(|| {
    [
        (r"^the ", "", 0.1),
        (r"[\[(]?(ep|single)[\])]?", "", 0.0),
        // Python's word boundary uses Unicode letters, numbers and underscore.
        (
            r"(?:[\[(]|(^|[^\p{L}\p{N}_]))(featuring|feat|ft)[. :].+",
            "$1",
            0.1,
        ),
        (r"\(.*?\)", "", 0.3),
        (r"\[.*?\]", "", 0.3),
        (r"(, )?(pt\.|part) .+", "", 0.2),
    ]
    .map(|(pattern, replacement, weight)| {
        (
            Regex::new(pattern).expect("valid beets string pattern"),
            replacement,
            weight,
        )
    })
});

pub(crate) fn normalize_text(text: &str) -> String {
    let mut text = text.to_lowercase();
    for article in [", the", ", a", ", an"] {
        if let Some(prefix) = text.strip_suffix(article) {
            text = format!("{} {prefix}", &article[2..]);
        }
    }
    text.replace('&', "and")
}

fn ascii_key(text: &str) -> String {
    deunicode::deunicode(text)
        .bytes()
        .filter(u8::is_ascii_alphanumeric)
        .map(|byte| char::from(byte.to_ascii_lowercase()))
        .collect()
}

pub fn text_key(text: &str) -> String {
    static LATIN: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"[\p{Latin}\p{M}]+").expect("valid Latin script pattern"));
    let folded = if text.is_ascii() {
        std::borrow::Cow::Borrowed(text)
    } else {
        LATIN.replace_all(text, |word: &regex::Captures<'_>| ascii_key(&word[0]))
    };
    folded.chars().filter(|ch| ch.is_alphanumeric()).collect()
}

pub(crate) struct PreparedText {
    normalized: String,
    pub(crate) key: String,
    len: usize,
    has_patterns: bool,
}

impl PreparedText {
    pub(crate) fn new(text: &str) -> Self {
        Self::with_key(text, text_key)
    }

    fn with_key(text: &str, fold: fn(&str) -> String) -> Self {
        let normalized = normalize_text(text);
        let key = fold(&normalized);
        Self {
            len: key.chars().count(),
            has_patterns: STRING_PATTERNS
                .iter()
                .any(|(pattern, _, _)| pattern.is_match(&normalized)),
            normalized,
            key,
        }
    }
}

fn string_dist(a: &str, b: &str) -> f64 {
    if a == b {
        return 0.0;
    }
    string_dist_with_key(
        &PreparedText::with_key(a, ascii_key),
        &PreparedText::with_key(b, ascii_key),
        ascii_key,
    )
}

pub(crate) fn prepared_string_dist(a: &PreparedText, b: &PreparedText) -> f64 {
    string_dist_with_key(a, b, text_key)
}

fn string_dist_with_key(a: &PreparedText, b: &PreparedText, fold: fn(&str) -> String) -> f64 {
    if a.key == b.key {
        return 0.0;
    }
    let mut base = strsim::levenshtein(&a.key, &b.key) as f64 / a.len.max(b.len).max(1) as f64;
    if !a.has_patterns && !b.has_patterns {
        return base;
    }
    let mut a = std::borrow::Cow::Borrowed(a.normalized.as_str());
    let mut b = std::borrow::Cow::Borrowed(b.normalized.as_str());
    let mut penalty = 0.0;
    for (pattern, replacement, weight) in STRING_PATTERNS.iter() {
        let stripped_a = pattern.replace_all(&a, *replacement);
        let stripped_b = pattern.replace_all(&b, *replacement);
        if stripped_a == a && stripped_b == b {
            continue;
        }
        let a_key = fold(&stripped_a);
        let b_key = fold(&stripped_b);
        let len = a_key.chars().count().max(b_key.chars().count()).max(1);
        let stripped = strsim::levenshtein(&a_key, &b_key) as f64 / len as f64;
        if stripped < base {
            penalty += weight * (base - stripped);
            base = stripped;
            if let std::borrow::Cow::Owned(text) = stripped_a {
                a = std::borrow::Cow::Owned(text);
            }
            if let std::borrow::Cow::Owned(text) = stripped_b {
                b = std::borrow::Cow::Owned(text);
            }
        }
    }
    base + penalty
}

#[derive(Default)]
struct Distance {
    weighted: f64,
    weight: f64,
}

impl Distance {
    fn add(&mut self, weight: f64, penalty: f64) {
        self.weighted += weight * penalty;
        self.weight += weight;
    }

    fn mismatch(&mut self, weight: f64, differs: bool) {
        self.add(weight, f64::from(u8::from(differs)));
    }

    fn value(&self) -> f64 {
        if self.weight == 0.0 {
            0.0
        } else {
            self.weighted / self.weight
        }
    }
}

fn duration_difference(song: &Song, track: &Track) -> Option<Duration> {
    track
        .duration
        .filter(|duration| !duration.is_zero())
        .map(|duration| song.duration.abs_diff(duration))
}

fn track_distance(song: &Song, track: &Track, various_artists: bool) -> f64 {
    let mut distance = Distance::default();
    if let Some(diff) = duration_difference(song, track) {
        distance.add(2.0, ((diff.as_secs_f64() - 10.0) / 30.0).clamp(0.0, 1.0));
    }
    distance.add(3.0, string_dist(&song.title, &track.title));
    if various_artists
        && !track.artist.is_empty()
        && !VA_ARTISTS.contains(&song.artist.to_lowercase().as_str())
    {
        distance.add(2.0, string_dist(&song.artist, &track.artist));
    }
    if let Some(number) = song.track.filter(|&number| number != 0 && track.index != 0) {
        distance.mismatch(1.0, number != track.index && number != track.number);
    }
    if let Some(id) = song.recording_id.as_deref().and_then(nonempty) {
        distance.mismatch(5.0, id != track.recording_id);
    }
    if let Some(id) = song.release_track_id.as_deref().and_then(nonempty)
        && !track.release_track_id.is_empty()
    {
        distance.mismatch(5.0, id != track.release_track_id);
    }
    if let Some(disc) = song.disc.filter(|&disc| disc != 0 && track.disc != 0) {
        distance.mismatch(1.0, disc != track.disc);
    }
    distance.value()
}

fn match_release_in_year(songs: &[Song], release: &Release, current_year: i32) -> Option<Match> {
    let tracks = &release.tracks;
    if songs.is_empty() || tracks.is_empty() {
        return None;
    }

    // The assignment uses the track score before compilation artist penalties.
    let transposed = songs.len() > tracks.len();
    let rows = songs.len().min(tracks.len());
    let columns = songs.len().max(tracks.len());
    let costs: Vec<Vec<_>> = (0..rows)
        .map(|row| {
            (0..columns)
                .map(|column| {
                    let (song, track) = if transposed {
                        (&songs[column], &tracks[row])
                    } else {
                        (&songs[row], &tracks[column])
                    };
                    // beets ties every duration within the grace period and then swaps
                    // untitled songs. The weight is too small to outweigh a real difference.
                    track_distance(song, track, false)
                        + 1e-9
                            * duration_difference(song, track)
                                .map_or(0.0, |diff| diff.as_secs_f64())
                })
                .collect()
        })
        .collect();
    let pairs = hungarian(&costs);

    let terms = search_terms(songs);
    let mut distance = Distance::default();
    if !release.various_artists {
        distance.add(3.0, string_dist(&terms.artist, &release.artist));
    }
    distance.add(3.0, string_dist(&terms.album, &release.title));
    if let (Some(year), Some(release_year)) = (
        most_common(songs.iter().filter_map(|song| song.year)).filter(|&year| year != 0),
        release.year.filter(|&year| year != 0),
    ) {
        let penalty = match release.original_year.filter(|&year| year != 0) {
            _ if year == release_year || Some(year) == release.original_year => 0.0,
            Some(original) => {
                let max = current_year.abs_diff(original);
                f64::from(year.abs_diff(release_year).min(max)) / f64::from(max.max(1))
            }
            None => 1.0,
        };
        distance.add(1.0, penalty);
    }
    // beets scores the most common tag even when the IDs lack search consensus.
    if let Some(Some(id)) = most_common(
        songs
            .iter()
            .map(|song| song.release_id.as_deref().and_then(nonempty)),
    ) {
        distance.mismatch(5.0, id != release.id);
    }

    let mut matched_songs = vec![false; songs.len()];
    let mut matched_tracks = vec![false; tracks.len()];
    let mut scored: Vec<_> = pairs
        .into_iter()
        .map(|(row, column)| {
            let (song, track) = if transposed {
                (column, row)
            } else {
                (row, column)
            };
            let score = track_distance(&songs[song], &tracks[track], release.various_artists);
            distance.add(2.0, score);
            matched_songs[song] = true;
            matched_tracks[track] = true;
            ((song, track), score)
        })
        .collect();
    scored.sort_unstable_by_key(|&(pair, _)| pair);
    let (pairs, pair_distances) = scored.into_iter().unzip();
    let extra_songs: Vec<_> = unmatched(matched_songs);
    let missing_tracks: Vec<_> = unmatched(matched_tracks);
    distance.add(0.9 * missing_tracks.len() as f64, 1.0);
    distance.add(0.6 * extra_songs.len() as f64, 1.0);
    Some(Match {
        distance: distance.value(),
        pairs,
        pair_distances,
        extra_songs,
        missing_tracks,
    })
}

fn unmatched(matched: Vec<bool>) -> Vec<usize> {
    matched
        .into_iter()
        .enumerate()
        .filter_map(|(index, matched)| (!matched).then_some(index))
        .collect()
}

pub(crate) fn hungarian(costs: &[Vec<f64>]) -> Vec<(usize, usize)> {
    let (rows, columns) = (costs.len(), costs[0].len());
    let mut row_potential = vec![0.0; rows + 1];
    let mut col_potential = vec![0.0; columns + 1];
    let mut assigned_row = vec![0; columns + 1];
    let mut previous = vec![0; columns + 1];

    // Columns and rows are one-based here so column zero can start each augmenting path.
    for row in 1..=rows {
        assigned_row[0] = row;
        let mut column = 0;
        let mut slack = vec![f64::INFINITY; columns + 1];
        let mut visited = vec![false; columns + 1];

        loop {
            visited[column] = true;
            let row = assigned_row[column];
            let mut delta = f64::INFINITY;
            let mut next = 0;
            for candidate in 1..=columns {
                if visited[candidate] {
                    continue;
                }
                let cost =
                    costs[row - 1][candidate - 1] - row_potential[row] - col_potential[candidate];
                if cost < slack[candidate] {
                    slack[candidate] = cost;
                    previous[candidate] = column;
                }
                if slack[candidate] < delta {
                    delta = slack[candidate];
                    next = candidate;
                }
            }
            for candidate in 0..=columns {
                if visited[candidate] {
                    row_potential[assigned_row[candidate]] += delta;
                    col_potential[candidate] -= delta;
                } else {
                    slack[candidate] -= delta;
                }
            }
            column = next;
            if assigned_row[column] == 0 {
                break;
            }
        }

        while column != 0 {
            let prior = previous[column];
            assigned_row[column] = assigned_row[prior];
            column = prior;
        }
    }
    assigned_row
        .into_iter()
        .enumerate()
        .skip(1)
        .filter(|&(_, row)| row != 0)
        .map(|(column, row)| (row - 1, column - 1))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn golden_strings() {
        for (a, b, expected) in [
            ("The Gang's All Here", "The Gang’s All Here", 0.0),
            ("Beatles, The", "The Beatles", 0.0),
            ("Simon & Garfunkel", "Simon and Garfunkel", 0.0),
            ("Obsesión", "obsesion", 0.0),
            ("Coda (Swan Song 20P2-2030, Japan)", "Coda", 0.252),
            ("Loco feat. Romeo Santos", "Loco", 0.078947368),
            ("Loco ft. Romeo Santos", "Loco", 0.076470588),
            ("Nevermind [Remastered]", "Nevermind", 0.157894737),
            ("smells like teen spirt", "Smells Like Teen Spirit", 0.05),
            ("The Wall", "Wall", 0.042857143),
            (
                "Another Brick in the Wall, Pt. 2",
                "Another Brick in the Wall",
                0.025,
            ),
            ("Alive EP", "Alive", 0.0),
            ("", "Breed", 1.0),
            ("", "", 0.0),
            ("Time", "Money", 0.8),
            ("Led Zeppelin III", "Led Zeppelin", 0.214285714),
        ] {
            for (a, b) in [(a, b), (b, a)] {
                let actual = string_dist(a, b);
                assert!(
                    (actual - expected).abs() <= 1e-6,
                    "{a:?} vs {b:?}: expected {expected}, got {actual}"
                );
            }
        }
    }

    #[test]
    fn pair_distance_examples() {
        let (songs, mut release) = fixture();
        release.tracks.truncate(1);
        release.tracks[0].title = "Home!".into();
        release.various_artists = true;
        for (case, title, artist, extra_seconds, expected) in [
            ("punctuation", "Home", "Nirvana", 0, 0.000),
            ("remaster", "Home (Remastered)", "Nirvana", 0, 0.071),
            (
                "featured artist in title",
                "Home feat. Guest",
                "Nirvana",
                0,
                0.023,
            ),
            (
                "featured artist in credit",
                "Home",
                "Nirvana feat. Guest",
                0,
                0.013,
            ),
            ("five seconds longer", "Home", "Nirvana", 5, 0.000),
            (
                "remaster with guest and duration",
                "Home (Remastered)",
                "Nirvana feat. Guest",
                5,
                0.084,
            ),
            ("unrelated title", "ZZZZZZZZ", "Nirvana", 0, 0.333),
        ] {
            let mut song = songs[0].clone();
            song.title = title.into();
            song.artist = artist.into();
            song.duration += Duration::from_secs(extra_seconds);
            let matched = match_release(&[song], &release).unwrap();
            let [actual] = matched.pair_distances[..] else {
                panic!("expected one pair")
            };
            assert!((actual - expected).abs() < 0.0006, "{case}: {actual:.6}");
            assert_eq!(actual < 0.20, case != "unrelated title", "{case}");
        }
    }

    fn fixture() -> (Vec<Song>, Release) {
        let tracks: Vec<_> = [
            ("Smells Like Teen Spirit", 301),
            ("In Bloom", 254),
            ("Come as You Are", 219),
            ("Breed", 183),
            ("Lithium", 257),
            ("Polly", 177),
        ]
        .into_iter()
        .zip(1..)
        .map(|((title, seconds), index)| Track {
            recording_id: format!("r{index}"),
            release_track_id: String::new(),
            title: title.into(),
            artist: "Nirvana".into(),
            duration: Some(Duration::from_secs(seconds)),
            index,
            disc: 1,
            number: index,
        })
        .collect();
        let songs = tracks
            .iter()
            .map(|track| Song {
                title: track.title.clone(),
                artist: track.artist.clone(),
                album: "Nevermind".into(),
                album_artist: track.artist.clone(),
                year: Some(1991),
                track: Some(track.number),
                disc: Some(track.disc),
                duration: track.duration.unwrap_or_default(),
                release_id: None,
                recording_id: None,
                release_track_id: None,
            })
            .collect();
        (
            songs,
            Release {
                id: "R".into(),
                group_id: "G".into(),
                title: "Nevermind".into(),
                artist: "Nirvana".into(),
                year: Some(1991),
                date: None,
                original_year: Some(1991),
                country: None,
                format: None,
                various_artists: false,
                tracks,
            },
        )
    }

    #[test]
    fn golden_albums() {
        let identity = [0, 1, 2, 3, 4, 5];
        for (name, expected, track_indices, extra, missing) in [
            ("perfect", 0.0, &identity[..], &[][..], &[][..]),
            ("typos", 0.018528464, &identity, &[], &[]),
            ("shuffled_no_numbers", 0.0, &[3, 0, 5, 1, 4, 2], &[], &[]),
            ("wrong_numbers", 0.090225564, &identity, &[], &[]),
            ("no_titles_durations_only", 0.315789474, &identity, &[], &[]),
            ("titles_shifted_by_one", 0.254135338, &identity, &[], &[]),
            ("missing_track", 0.05027933, &identity[..5], &[], &[5]),
            ("extra_songs", 0.074074074, &identity[..4], &[4, 5], &[]),
            ("durations_off_25s", 0.090225564, &identity, &[], &[]),
            ("wrong_album_artist", 0.037280702, &identity, &[], &[]),
            ("year_2011_vs_1991", 0.030075188, &identity, &[], &[]),
            ("year_original_ok", 0.0, &identity, &[], &[]),
            ("various_artists", 0.027777778, &identity, &[], &[]),
            ("ids_match", 0.0, &identity, &[], &[]),
            ("ids_differ", 0.416666667, &identity, &[], &[]),
            ("two_discs_per_disc_numbers", 0.0, &identity, &[], &[]),
            (
                "different_album",
                0.688310061,
                &[0, 5, 1, 3, 4, 2],
                &[],
                &[],
            ),
        ] {
            let (mut songs, mut release) = fixture();
            match name {
                "perfect" => {}
                "typos" => {
                    let titles = [
                        "smells like teen spirt",
                        "In Blom",
                        "Come As You Are (live)",
                        "BREED",
                        "Litium",
                        "Polly",
                    ];
                    for (song, title) in songs.iter_mut().zip(titles) {
                        song.title = title.into();
                    }
                }
                "shuffled_no_numbers" => {
                    songs = [3, 0, 5, 1, 4, 2].map(|index| songs[index].clone()).into();
                    for song in &mut songs {
                        song.track = None;
                        song.disc = None;
                    }
                }
                "wrong_numbers" => {
                    for (song, number) in songs.iter_mut().zip((1..=6).rev()) {
                        song.track = Some(number);
                    }
                }
                "no_titles_durations_only" => {
                    for song in &mut songs {
                        song.title.clear();
                        song.track = None;
                    }
                }
                "titles_shifted_by_one" => {
                    for (song, track) in songs.iter_mut().zip(release.tracks.iter().cycle().skip(1))
                    {
                        song.title.clone_from(&track.title);
                    }
                }
                "missing_track" => songs.truncate(5),
                "extra_songs" => release.tracks.truncate(4),
                "durations_off_25s" => {
                    for song in &mut songs {
                        song.duration += Duration::from_secs(25);
                    }
                }
                "wrong_album_artist" => {
                    for song in &mut songs {
                        song.album = "Nevermnd".into();
                        song.artist = "Nirvanna".into();
                        song.album_artist.clone_from(&song.artist);
                    }
                }
                "year_2011_vs_1991" => {
                    for song in &mut songs {
                        song.year = Some(2011);
                    }
                }
                "year_original_ok" => release.year = Some(2011),
                "various_artists" => {
                    release.various_artists = true;
                    release.artist = "Various Artists".into();
                    for (index, (song, track)) in
                        songs.iter_mut().zip(&mut release.tracks).enumerate()
                    {
                        song.album_artist.clone_from(&release.artist);
                        song.artist = format!("Artist {index}");
                        track.artist.clone_from(&song.artist);
                    }
                    release.tracks[2].artist = "Somebody".into();
                }
                "ids_match" | "ids_differ" => {
                    let (album_id, recording_prefix) = if name == "ids_match" {
                        ("R", "r")
                    } else {
                        ("X", "x")
                    };
                    for (index, song) in songs.iter_mut().enumerate() {
                        song.release_id = Some(album_id.into());
                        song.recording_id = Some(format!("{recording_prefix}{}", index + 1));
                    }
                }
                "two_discs_per_disc_numbers" => {
                    for (song, track) in songs[3..].iter_mut().zip(&mut release.tracks[3..]) {
                        track.disc = 2;
                        track.number = track.index - 3;
                        song.disc = Some(2);
                        song.track = Some(track.number);
                    }
                }
                "different_album" => {
                    let tracks = [
                        ("Time", 413),
                        ("Money", 382),
                        ("Us and Them", 462),
                        ("Breathe", 163),
                        ("Eclipse", 123),
                        ("On the Run", 216),
                    ];
                    for (song, (title, seconds)) in songs.iter_mut().zip(tracks) {
                        song.title = title.into();
                        song.duration = Duration::from_secs(seconds);
                        song.artist = "Pink Floyd".into();
                        song.album_artist.clone_from(&song.artist);
                        song.album = "The Dark Side of the Moon".into();
                        song.year = Some(1973);
                    }
                }
                _ => unreachable!("unknown golden case"),
            }

            let result = match_release_in_year(&songs, &release, 2026).expect(name);
            assert!(
                (result.distance - expected).abs() <= 1e-6,
                "{name}: expected {expected}, got {}",
                result.distance
            );
            assert_eq!(
                result.pairs,
                track_indices
                    .iter()
                    .copied()
                    .enumerate()
                    .collect::<Vec<_>>(),
                "{name}"
            );
            assert_eq!(result.extra_songs, extra, "{name}");
            assert_eq!(result.missing_tracks, missing, "{name}");
        }
    }

    #[test]
    fn search_terms_use_consensus_and_first_seen_plurality() {
        let (mut songs, _) = fixture();
        songs.truncate(5);
        for (song, (artist, album)) in songs.iter_mut().zip([
            ("Earlier", "Other"),
            ("Later", "Album"),
            ("Later", "Album"),
            ("Earlier", "Other"),
            ("", "Album"),
        ]) {
            song.artist = artist.into();
            song.album = album.into();
            song.album_artist.clear();
            song.release_id = Some("R".into());
        }
        assert_eq!(
            search_terms(&songs),
            SearchTerms {
                release_id: Some("R".into()),
                artist: "Earlier".into(),
                album: "Album".into(),
                various_artists: false,
            }
        );

        let mut compilation = songs.clone();
        for (index, song) in compilation.iter_mut().enumerate() {
            song.artist = format!("Artist {index}");
        }
        assert!(search_terms(&compilation).various_artists);

        songs[0].release_id = None;
        assert_eq!(search_terms(&songs).release_id, None);
        songs[0].release_id = Some("X".into());
        assert_eq!(search_terms(&songs).release_id, None);
        for song in &mut songs {
            song.album_artist = "Album Artist".into();
        }
        let terms = search_terms(&songs);
        assert_eq!(terms.artist, "Album Artist");
        assert!(!terms.various_artists);

        for song in &mut songs {
            song.artist = "Band".into();
            song.album_artist.clear();
        }
        songs[0].album_artist = "Bnad".into();
        songs[0].artist.clear();
        assert!(!search_terms(&songs).various_artists);

        for song in &mut songs {
            song.artist = "VA".into();
            song.album_artist.clear();
        }
        assert!(search_terms(&songs).various_artists);
    }

    #[test]
    fn ranking_groups_editions_and_compares_distinct_albums() {
        let (songs, release) = fixture();
        let mut edition = release.clone();
        edition.id = "edition".into();
        edition.title.push_str(" (Deluxe)");
        let mut other = release.clone();
        other.id = "other".into();
        other.group_id = "other group".into();
        other.title = "An entirely different album".into();
        let ranking = rank(&songs, &[edition, other, release.clone(), release]);
        assert_eq!(ranking.confidence, Confidence::Strong);
        assert_eq!(ranking.albums.len(), 2);
        let albums = &ranking.albums;
        assert_eq!(
            albums[0]
                .releases
                .iter()
                .map(|(index, _)| *index)
                .collect::<Vec<_>>(),
            [2, 0]
        );
        assert_eq!(albums[1].releases[0].0, 1);
        assert_eq!(
            ranking.runner_up_gap,
            Some(albums[1].releases[0].1.distance)
        );
    }

    #[test]
    fn ranking_preserves_ties_and_caps_incomplete_matches() {
        let (mut songs, mut release) = fixture();
        release.group_id.clear();
        let mut other = release.clone();
        other.id = "other".into();
        let ranking = rank(&songs, &[release.clone(), other]);
        assert_eq!(ranking.albums.len(), 2);
        assert_eq!(ranking.albums[0].releases[0].0, 0);
        assert_eq!(ranking.albums[1].releases[0].0, 1);
        assert_eq!(ranking.runner_up_gap, Some(0.0));

        let mut bonus = release.tracks[0].clone();
        bonus.index = 7;
        bonus.number = 7;
        bonus.title = "Bonus track".into();
        release.tracks.push(bonus);
        for song in &mut songs {
            song.release_id = Some(release.id.clone());
        }

        let ranking = rank(&songs, &[release]);
        let best = &ranking.albums[0].releases[0].1;
        assert!(best.distance < 0.04);
        assert_eq!(best.missing_tracks, [6]);
        assert_eq!(ranking.confidence, Confidence::Medium);
        assert_eq!(ranking.runner_up_gap, None);
    }

    #[test]
    fn empty_inputs() {
        let (songs, mut release) = fixture();
        assert_eq!(match_release(&[], &release), None);
        assert_eq!(rank(&[], &[release.clone()]), rank(&songs, &[]));
        release.tracks.clear();
        assert_eq!(match_release(&songs, &release), None);
        assert_eq!(
            rank(&songs, &[release]),
            Ranking {
                albums: vec![],
                confidence: Confidence::Low,
                runner_up_gap: None,
            }
        );
    }

    #[test]
    fn assigns_a_hundred_reversed_tracks() {
        let (mut songs, mut release) = fixture();
        let song = songs.remove(0);
        let track = release.tracks.remove(0);
        songs = (1..=100)
            .rev()
            .map(|number| Song {
                track: Some(number),
                ..song.clone()
            })
            .collect();
        release.tracks = (1..=100)
            .map(|number| Track {
                index: number,
                number,
                ..track.clone()
            })
            .collect();
        let result = match_release(&songs, &release).expect("nonempty fixture");
        assert_eq!(
            result.pairs,
            (0..100).zip((0..100).rev()).collect::<Vec<_>>()
        );
        assert_eq!(result.similarity(), 100.0);
    }
}
