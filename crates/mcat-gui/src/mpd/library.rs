use std::collections::HashMap;

use super::protocol::Fields;

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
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

pub struct Track {
    pub file: String,
    pub title: String,
    pub artist: String,
    pub duration: f64,
    disc: u32,
    number: u32,
}

pub(super) fn albums(fields: &Fields) -> Vec<Album> {
    let mut groups = HashMap::<_, Vec<_>>::new();
    let mut records = fields.0.as_slice();
    while let Some(((kind, path), tail)) = records.split_first() {
        let next = tail
            .iter()
            .position(|(key, _)| matches!(key.as_str(), "file" | "directory" | "playlist"))
            .unwrap_or(tail.len());
        let (tags, rest) = tail.split_at(next);
        records = rest;
        if kind != "file" {
            continue;
        }
        let tag = |name| {
            tags.iter()
                .find(|(key, value)| key.eq_ignore_ascii_case(name) && !value.trim().is_empty())
                .map(|(_, value)| value.trim())
        };
        let Some(title) = tag("Album") else {
            continue;
        };
        let artist = tags
            .iter()
            .filter(|(key, value)| key.eq_ignore_ascii_case("Artist") && !value.trim().is_empty())
            .map(|(_, value)| value.trim())
            .collect::<Vec<_>>()
            .join(", ");
        let album_artist = tag("AlbumArtist").unwrap_or(&artist);
        let number = |name| {
            tag(name)
                .and_then(|value| value.split('/').next()?.trim().parse().ok())
                .unwrap_or(1)
        };
        let duration = tag("duration")
            .or_else(|| tag("Time"))
            .and_then(|value| value.parse::<f64>().ok())
            .filter(|value| value.is_finite() && *value >= 0.0)
            .unwrap_or_default();
        let year = tag("Date")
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
                    title: tag("Title")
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
    let mut copies = HashMap::<_, usize>::new();
    for album in &albums {
        *copies
            .entry((album.key.artist.clone(), album.key.title.clone()))
            .or_default() += 1;
    }
    for album in &mut albums {
        if copies[&(album.key.artist.clone(), album.key.title.clone())] > 1 {
            album.hint = folder_hint(&album.key.directory);
        }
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

fn folder_hint(directory: &str) -> String {
    let mut parts = directory.rsplit('/').take(2).collect::<Vec<_>>();
    parts.reverse();
    parts.join("/")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::mpd::protocol::read_response;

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
