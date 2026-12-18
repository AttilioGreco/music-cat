use std::collections::{HashMap, HashSet};

use serde::{Deserialize, Serialize};

use super::{CoverKey, protocol::Fields};

#[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct AlbumKey {
    pub artist: String,
    pub title: String,
    // Copies of one album in different folders must stay separate cards.
    pub directory: String,
}

pub struct Album {
    pub key: AlbumKey,
    /// Folder shown only when another album has the same artist and title.
    pub hint: String,
    pub year: String,
    pub tracks: Vec<Track>,
    pub duration: f64,
}

impl Album {
    pub fn cover_uri(&self) -> &str {
        &self.tracks[0].file
    }
}

#[derive(Clone, Copy, Default, PartialEq, Eq, Debug)]
pub(super) enum ArtistTag {
    #[default]
    AlbumArtist,
    Artist,
}

impl ArtistTag {
    pub fn name(self) -> &'static str {
        match self {
            Self::AlbumArtist => "albumartist",
            Self::Artist => "artist",
        }
    }

    fn values(self, tags: &[(String, String)]) -> impl Iterator<Item = &str> {
        tags.iter()
            .filter(move |(key, value)| {
                key.eq_ignore_ascii_case(self.name()) && !value.trim().is_empty()
            })
            .map(|(_, value)| value.as_str())
    }
}

pub struct Artist {
    pub name: String,
    pub cover: Option<CoverKey>,
}

pub struct ArtistDetails {
    pub albums: Vec<AlbumKey>,
    pub singles: Vec<PlaylistTrack>,
    pub songs: usize,
    pub cover: Option<CoverKey>,
}

pub(super) fn artist_index(
    names: impl Iterator<Item = String>,
    artist_tag: ArtistTag,
    fields: &Fields,
    albums: &[Album],
) -> Vec<Artist> {
    let tags_by_file: HashMap<_, _> = files(fields).collect();
    let mut covers = HashMap::new();
    for album in albums {
        for track in &album.tracks {
            if let Some(tags) = tags_by_file.get(&track.file) {
                for name in artist_tag.values(tags) {
                    covers
                        .entry(name)
                        .or_insert_with(|| CoverKey::Album(album.key.clone()));
                }
            }
        }
    }
    for (path, tags) in files(fields).filter(|(_, tags)| tag(tags, "Album").is_none()) {
        for name in artist_tag.values(tags) {
            covers
                .entry(name)
                .or_insert_with(|| CoverKey::Song(path.clone()));
        }
    }
    let mut artists: Vec<_> = names
        .map(|name| Artist {
            cover: covers.get(name.as_str()).cloned(),
            name,
        })
        .collect();
    artists.sort_by_cached_key(|artist| artist.name.to_lowercase());
    artists
}

pub(super) fn artist_details(fields: &Fields, albums: &[Album]) -> ArtistDetails {
    let paths: HashSet<_> = song_files(fields).collect();
    let singles: Vec<_> = files(fields)
        .filter(|(_, tags)| tag(tags, "Album").is_none())
        .map(|(path, tags)| playlist_track(path, tags, None))
        .collect();
    let albums: Vec<_> = albums
        .iter()
        .filter(|album| {
            album
                .tracks
                .iter()
                .any(|track| paths.contains(track.file.as_str()))
        })
        .map(|album| album.key.clone())
        .collect();
    let cover = albums
        .first()
        .cloned()
        .map(CoverKey::Album)
        .or_else(|| singles.first().map(|track| track.cover.clone()));
    ArtistDetails {
        albums,
        singles,
        songs: paths.len(),
        cover,
    }
}

pub(super) fn song_files(fields: &Fields) -> impl Iterator<Item = &str> {
    files(fields).map(|(path, _)| path.as_str())
}

pub struct Track {
    pub file: String,
    pub title: String,
    pub artist: String,
    pub duration: f64,
    disc: u32,
    number: u32,
}

/// `file` records of an MPD song listing with their tag lines.
fn files(fields: &Fields) -> impl Iterator<Item = (&String, &[(String, String)])> {
    let mut records = fields.0.as_slice();
    std::iter::from_fn(move || {
        loop {
            let ((kind, path), tail) = records.split_first()?;
            let next = tail
                .iter()
                .position(|(key, _)| matches!(key.as_str(), "file" | "directory" | "playlist"))
                .unwrap_or(tail.len());
            let (tags, rest) = tail.split_at(next);
            records = rest;
            if kind == "file" {
                return Some((path, tags));
            }
        }
    })
}

fn tag<'a>(tags: &'a [(String, String)], name: &str) -> Option<&'a str> {
    tags.iter()
        .find(|(key, value)| key.eq_ignore_ascii_case(name) && !value.trim().is_empty())
        .map(|(_, value)| value.trim())
}

fn artists(tags: &[(String, String)]) -> String {
    artist_tags(tags).collect::<Vec<_>>().join(", ")
}

fn artist_tags(tags: &[(String, String)]) -> impl Iterator<Item = &str> {
    ArtistTag::Artist.values(tags).map(str::trim)
}

fn duration(tags: &[(String, String)]) -> f64 {
    tag(tags, "duration")
        .or_else(|| tag(tags, "Time"))
        .and_then(|value| value.parse::<f64>().ok())
        .filter(|value| value.is_finite() && *value >= 0.0)
        .unwrap_or_default()
}

pub struct PlaylistTrack {
    pub file: String,
    pub title: String,
    pub artist: String,
    pub album: String,
    pub duration: f64,
    pub cover: CoverKey,
}

pub(super) fn playlist_tracks(fields: &Fields, albums: &[Album]) -> Vec<PlaylistTrack> {
    let keys = albums
        .iter()
        .flat_map(|album| album.tracks.iter().map(|track| (&track.file, &album.key)))
        .collect::<HashMap<_, _>>();
    files(fields)
        .map(|(path, tags)| playlist_track(path, tags, keys.get(path).copied()))
        .collect()
}

fn playlist_track(
    path: &str,
    tags: &[(String, String)],
    album: Option<&AlbumKey>,
) -> PlaylistTrack {
    PlaylistTrack {
        file: path.into(),
        title: tag(tags, "Title")
            .unwrap_or_else(|| path.rsplit('/').next().unwrap_or(path))
            .into(),
        artist: artists(tags),
        album: tag(tags, "Album").unwrap_or_default().into(),
        duration: duration(tags),
        cover: track_cover(path, album),
    }
}

fn track_cover(path: &str, album: Option<&AlbumKey>) -> CoverKey {
    album
        .cloned()
        .map_or_else(|| CoverKey::Song(path.into()), CoverKey::Album)
}

#[derive(Default)]
pub struct SearchResults {
    pub artists: Vec<String>,
    pub albums: Vec<AlbumKey>,
    pub songs: Vec<PlaylistTrack>,
    pub total: usize,
}

pub(super) fn search_results(fields: &Fields, artist_tag: ArtistTag, query: &str) -> SearchResults {
    const GROUP_LIMIT: usize = 8;
    const SONG_LIMIT: usize = 200;
    let mut results = SearchResults::default();
    let mut seen = HashSet::new();
    for (path, tags) in files(fields) {
        for artist in artist_tag.values(tags) {
            if seen.insert(artist) {
                results.artists.push(artist.into());
            }
        }
        if results.albums.len() < GROUP_LIMIT
            && let Some(title) = tag(tags, "Album")
        {
            let artist = tag(tags, "AlbumArtist").map_or_else(|| artists(tags), str::to_owned);
            if !results
                .albums
                .iter()
                .any(|key| key.artist == artist && key.title == title)
            {
                results.albums.push(AlbumKey {
                    artist,
                    title: title.into(),
                    directory: album_directory(path).into(),
                });
            }
        }
        if results.songs.len() < SONG_LIMIT {
            results.songs.push(playlist_track(path, tags, None));
        }
        results.total += 1;
    }
    // Hits also come from titles and albums, so artists named like the query go first.
    let query = query.trim().to_lowercase();
    results.artists.sort_by_cached_key(|artist| {
        let artist = artist.to_lowercase();
        (!artist.starts_with(&query), !artist.contains(&query))
    });
    results.artists.truncate(GROUP_LIMIT);
    results
}

pub struct QueueSong {
    pub id: u32,
    pub file: String,
    pub title: String,
    pub artist: String,
    pub duration: f64,
    pub cover: CoverKey,
}

pub(super) fn queue_songs(fields: &Fields, albums: &[Album]) -> Vec<QueueSong> {
    let keys = albums
        .iter()
        .flat_map(|album| album.tracks.iter().map(|track| (&track.file, &album.key)))
        .collect::<HashMap<_, _>>();
    files(fields)
        .filter_map(|(path, tags)| {
            Some(QueueSong {
                id: tag(tags, "Id")?.parse().ok()?,
                file: path.clone(),
                title: tag(tags, "Title")
                    .unwrap_or_else(|| path.rsplit('/').next().unwrap_or(path))
                    .into(),
                artist: artists(tags),
                duration: duration(tags),
                cover: track_cover(path, keys.get(path).copied()),
            })
        })
        .collect()
}

pub(super) fn albums(fields: &Fields) -> Vec<Album> {
    let mut groups = HashMap::<_, Vec<_>>::new();
    for (path, tags) in files(fields) {
        let Some(title) = tag(tags, "Album") else {
            continue;
        };
        let artist = artists(tags);
        let album_artist = tag(tags, "AlbumArtist").unwrap_or(&artist);
        let number = |name| {
            tag(tags, name)
                .and_then(|value| value.split('/').next()?.trim().parse().ok())
                .unwrap_or(1)
        };
        let duration = duration(tags);
        let year = tag(tags, "Date")
            .and_then(|value| value.get(..4))
            .filter(|value| value.bytes().all(|byte| byte.is_ascii_digit()))
            .unwrap_or_default();
        groups
            .entry(AlbumKey {
                artist: album_artist.into(),
                title: title.into(),
                directory: album_directory(path).into(),
            })
            .or_default()
            .push((
                Track {
                    file: path.clone(),
                    title: tag(tags, "Title")
                        .unwrap_or_else(|| path.rsplit('/').next().unwrap_or(path))
                        .into(),
                    artist,
                    duration,
                    disc: number("Disc"),
                    number: number("Track"),
                },
                year,
            ));
    }

    let mut albums = groups
        .into_iter()
        .map(|(key, mut tracks)| {
            tracks.sort_unstable_by(|(a, _), (b, _)| {
                (a.disc, a.number, &a.file).cmp(&(b.disc, b.number, &b.file))
            });
            let year = tracks
                .iter()
                .find_map(|(_, year)| (!year.is_empty()).then_some(*year));
            Album {
                key,
                hint: String::new(),
                year: year.unwrap_or_default().into(),
                duration: tracks.iter().map(|(track, _)| track.duration).sum(),
                tracks: tracks.into_iter().map(|(track, _)| track).collect(),
            }
        })
        .collect::<Vec<_>>();
    albums.sort_by_cached_key(|album| {
        (
            album.key.artist.to_lowercase(),
            album.key.title.to_lowercase(),
            album.key.artist.clone(),
            album.key.title.clone(),
            album.key.directory.clone(),
        )
    });
    let mut copies = HashMap::<_, Vec<usize>>::new();
    for (index, album) in albums.iter().enumerate() {
        copies
            .entry((&album.key.artist, &album.key.title))
            .or_default()
            .push(index);
    }
    let hints = copies
        .into_values()
        .filter(|group| group.len() > 1)
        .flat_map(|group| {
            let directories = group
                .iter()
                .map(|&index| albums[index].key.directory.as_str())
                .collect::<Vec<_>>();
            group.into_iter().zip(distinguishing_suffixes(&directories))
        })
        .collect::<Vec<_>>();
    for (index, hint) in hints {
        albums[index].hint = hint;
    }
    albums
}

/// Directory of the album; per-disc subfolders belong to the album's folder.
fn album_directory(path: &str) -> &str {
    let directory = path.rsplit_once('/').map_or("", |(directory, _)| directory);
    let Some((parent, last)) = directory.rsplit_once('/') else {
        return directory;
    };
    let lower = last.to_ascii_lowercase();
    let is_disc = ["cd", "disc", "disk"].iter().any(|prefix| {
        lower.strip_prefix(prefix).is_some_and(|rest| {
            let rest = rest.trim();
            !rest.is_empty() && rest.bytes().all(|byte| byte.is_ascii_digit())
        })
    });
    if is_disc { parent } else { directory }
}

/// The fewest trailing path components that tell every copy apart, kept short for a chip.
fn distinguishing_suffixes(directories: &[&str]) -> Vec<String> {
    let deepest = directories
        .iter()
        .map(|directory| directory.split('/').count())
        .max()
        .unwrap_or(1);
    let suffix = |directory: &str, depth: usize| {
        let mut parts = directory.rsplit('/').take(depth).collect::<Vec<_>>();
        parts.reverse();
        parts.join("/")
    };
    let depth = (1..=deepest)
        .find(|&depth| {
            let unique = directories
                .iter()
                .map(|directory| suffix(directory, depth))
                .collect::<std::collections::HashSet<_>>();
            unique.len() == directories.len()
        })
        .unwrap_or(deepest);
    directories
        .iter()
        .map(|directory| ellipsize(&suffix(directory, depth), HINT_CHARS))
        .collect()
}

const HINT_CHARS: usize = 28;

fn ellipsize(text: &str, max: usize) -> String {
    if text.chars().count() <= max {
        return text.into();
    }
    let kept = text.chars().take(max - 1).collect::<String>();
    format!("{}…", kept.trim_end())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::mpd::protocol::read_response;

    #[test]
    fn cover_keys_prefer_albums_and_use_first_single_for_artists_without_albums() {
        let parse = |mut response: &[u8]| read_response(&mut response, None).unwrap();
        let mixed = parse(
            b"file: loose/mixed.flac\nArtist: Mixed\nId: 1\n\
              file: album/track.flac\nArtist: Mixed\nAlbum: Album\nId: 2\nOK\n",
        );
        let singles = parse(
            b"file: loose/first.flac\nArtist: Singles\nId: 3\n\
              file: loose/second.flac\nArtist: Singles\nId: 4\nOK\n",
        );
        let fields = Fields(mixed.0.iter().chain(&singles.0).cloned().collect());
        let albums = albums(&fields);
        let album = CoverKey::Album(albums[0].key.clone());
        let first = CoverKey::Song("loose/first.flac".into());
        let expected = [
            CoverKey::Song("loose/mixed.flac".into()),
            album.clone(),
            first.clone(),
            CoverKey::Song("loose/second.flac".into()),
        ];
        let queue = queue_songs(&fields, &albums);
        let playlist = playlist_tracks(&fields, &albums);
        assert!(queue.iter().map(|song| &song.cover).eq(&expected));
        assert!(playlist.iter().map(|track| &track.cover).eq(&expected));

        let artists = artist_index(
            ["Singles", "Mixed"].into_iter().map(str::to_owned),
            ArtistTag::Artist,
            &fields,
            &albums,
        );
        assert_eq!(artists[0].cover.as_ref(), Some(&album));
        assert_eq!(artists[1].cover.as_ref(), Some(&first));

        assert_eq!(artist_details(&singles, &albums).cover, Some(first));
        assert_eq!(artist_details(&mixed, &albums).cover, Some(album));
    }

    #[test]
    fn artist_details_split_album_tracks_and_singles() {
        let response = b"file: loose/z.flac\nArtist: Artist\nTitle: Z\nduration: 12.5\n\
                         file: album/track.flac\nArtist: Artist\nAlbum: Album\n\
                         file: loose/a.flac\nArtist: Artist\nOK\n";
        let fields = read_response(&mut response.as_slice(), None).unwrap();
        let albums = albums(&fields);
        let details = artist_details(&fields, &albums);
        assert_eq!(details.albums, [albums[0].key.clone()]);
        assert_eq!(details.songs, 3);
        let singles: Vec<_> = details
            .singles
            .iter()
            .map(|track| track.file.as_str())
            .collect();
        assert_eq!(singles, ["loose/z.flac", "loose/a.flac"]);
        assert_eq!(details.singles[0].title, "Z");
        assert_eq!(details.singles[0].duration, 12.5);
        assert_eq!(details.singles[1].title, "a.flac");
    }

    #[test]
    fn search_derives_distinct_artists_and_albums_and_caps_hits() {
        let mut fields = Fields::default();
        for index in 0..210 {
            let artist = match index {
                0..=199 => "Singer".to_owned(),
                _ => format!("Guest {index}"),
            };
            let album_artist = match index {
                0..=199 => "Band".to_owned(),
                _ => artist.clone(),
            };
            fields.0.extend([
                ("file".into(), format!("copy {index}/song.flac")),
                ("Artist".into(), artist),
                ("Artist".into(), "Singer".into()),
                ("Album".into(), "Live".into()),
                ("AlbumArtist".into(), album_artist),
            ]);
        }
        let results = search_results(&fields, ArtistTag::Artist, "guest 209");
        assert_eq!(results.total, 210);
        assert_eq!(results.songs.len(), 200);
        assert_eq!(results.artists.len(), 8);
        assert_eq!(&results.artists[..2], ["Guest 209", "Singer"]);
        assert_eq!(results.albums.len(), 8);
        assert_eq!(results.albums[0].artist, "Band");
        assert_eq!(results.albums[0].directory, "copy 0");
        assert_eq!(results.albums[1].artist, "Guest 200");
        assert!(results.albums.iter().all(|album| album.title == "Live"));
    }

    #[test]
    fn separates_copies_by_folder_and_trims_names() {
        let response = b"file: a/Big Ones/1.mp3\nAlbum: Big Ones\nArtist:  Aero\nTrack: 1\nfile: a/Big Ones/2.mp3\nAlbum: Big Ones\nArtist: Aero\nTrack: 2\nfile: b/FLAC/Big Ones/1.flac\nAlbum: Big Ones\nArtist: Aero\nfile: b/FLAC/Big Ones/CD2/1.flac\nAlbum: Big Ones\nArtist: Aero\nfile: s/Solo/1.flac\nAlbum: Solo\nArtist: Aero\nOK\n";
        let fields = read_response(&mut &response[..], None).unwrap();
        let albums = albums(&fields);
        assert_eq!(albums.len(), 3);
        assert_eq!(albums[0].key.artist, "Aero");
        assert_eq!(albums[0].tracks.len(), 2);
        assert_eq!(albums[0].hint, "a/Big Ones");
        assert_eq!(albums[1].tracks.len(), 2);
        assert_eq!(albums[1].hint, "FLAC/Big Ones");
        assert_eq!(albums[2].hint, "");
    }

    #[test]
    fn hints_use_the_shortest_distinguishing_suffix() {
        assert_eq!(
            distinguishing_suffixes(&["a/Disc/Album", "b/Disc/Album"]),
            ["a/Disc/Album", "b/Disc/Album"].map(String::from)
        );
        assert_eq!(
            distinguishing_suffixes(&["Aero/2006 - Album", "Aero/2011 - Album"]),
            ["2006 - Album", "2011 - Album"].map(String::from)
        );
        assert_eq!(
            distinguishing_suffixes(&["X/2006 - Devil's Got A New Disguise"]),
            ["2006 - Devil's Got A New Di…"]
        );
        assert_eq!(ellipsize("short", 28), "short");
        assert_eq!(ellipsize(&"x".repeat(40), 28).chars().count(), 28);
    }

    #[test]
    fn groups_listallinfo_into_sorted_albums() {
        let response = b"directory: Music\nfile: z.m4a\nAlbum: Gold\nArtist: Solo\nAlbumArtist: Band\nDisc: 2/2\nTrack: 1\nduration: 12.5\nfile: b.m4a\nAlbum: Gold\nArtist: Guest\nAlbumArtist: Band\nDisc: 1\nTrack: 2/10\nTime: 9\nfile: c.m4a\nAlbum: Gold\nArtist: Solo\nAlbumArtist: Band\nDisc: 1\nTrack: 1\nDate: 2011-07-12\nfile: a.m4a\nAlbum: Gold\nArtist: Solo\nAlbumArtist: Band\nDisc: 1\nTrack: 1\nfile: solo.m4a\nAlbum: Gold\nArtist: Abe\nfile: loose.m4a\nArtist: Band\nplaylist: Mix\nOK\n";
        let fields = read_response(&mut &response[..], None).unwrap();
        let albums = albums(&fields);
        assert_eq!(albums.len(), 2);
        assert_eq!(albums[0].key.artist, "Abe");
        assert_eq!(albums[0].cover_uri(), "solo.m4a");
        let compilation = &albums[1];
        assert_eq!(compilation.key.artist, "Band");
        assert_eq!(compilation.year, "2011");
        assert_eq!(compilation.cover_uri(), "a.m4a");
        assert_eq!(compilation.duration, 21.5);
        assert_eq!(
            compilation
                .tracks
                .iter()
                .map(|t| t.file.as_str())
                .collect::<Vec<_>>(),
            ["a.m4a", "c.m4a", "b.m4a", "z.m4a"]
        );
        assert_eq!(compilation.tracks[2].artist, "Guest");
    }
}
