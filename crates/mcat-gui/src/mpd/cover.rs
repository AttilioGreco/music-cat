use std::{
    fs,
    hash::{DefaultHasher, Hash, Hasher},
    path::PathBuf,
};

use image::{ImageFormat, RgbaImage, imageops::FilterType};

use super::{
    CoverKey,
    protocol::{Connection, Error, Result, quote},
};

pub const SIZE: usize = 512;

pub struct Cover {
    pub rgba: Vec<u8>,
    pub average: [u8; 3],
}

impl Cover {
    fn new(image: RgbaImage) -> Self {
        Self {
            average: average_color(&image),
            rgba: image.into_raw(),
        }
    }
}

pub(super) fn fetch(conn: &mut Connection, key: &CoverKey, uri: &str) -> Result<Option<Cover>> {
    let path = cache_path(key);
    if let Some(path) = &path
        && let Ok(image) = image::open(path)
        && image.width() == SIZE as u32
        && image.height() == SIZE as u32
    {
        return Ok(Some(Cover::new(image.into_rgba8())));
    }

    let uri = quote(uri).ok_or(Error::Argument("Invalid cover URI"))?;
    let (first, fallback) = match key {
        CoverKey::Album(_) => ("albumart", "readpicture"),
        // Loose singles can share a folder even when each has different art.
        CoverKey::Song(_) => ("readpicture", "albumart"),
    };
    let result = match conn.picture(first, &uri) {
        Err(Error::Ack(ack)) if ack.no_exist() => conn.picture(fallback, &uri),
        Ok(bytes) if bytes.is_empty() => conn.picture(fallback, &uri),
        result => result,
    };
    let bytes = match result {
        Err(Error::Ack(ack)) if ack.no_exist() => return Ok(None),
        result => result?,
    };
    let Ok(image) = image::load_from_memory(&bytes) else {
        return Ok(None);
    };
    let image = image
        .resize_to_fill(SIZE as u32, SIZE as u32, FilterType::Triangle)
        .into_rgba8();
    if let Some(path) = &path
        && let Some(parent) = path.parent()
        && fs::create_dir_all(parent).is_ok()
    {
        let temporary = path.with_extension(format!("{}.tmp", std::process::id()));
        if image
            .save_with_format(&temporary, ImageFormat::Png)
            .is_err()
            || fs::rename(&temporary, path).is_err()
        {
            let _ = fs::remove_file(temporary);
        }
    }
    Ok(Some(Cover::new(image)))
}

fn cache_path(key: &CoverKey) -> Option<PathBuf> {
    let base = directories::BaseDirs::new()?;
    let mut hasher = DefaultHasher::new();
    let prefix = match key {
        // Keep existing album cache entries readable.
        CoverKey::Album(album) => {
            album.hash(&mut hasher);
            ""
        }
        CoverKey::Song(file) => {
            file.hash(&mut hasher);
            "song-"
        }
    };
    Some(
        base.cache_dir()
            .join("music-cat/covers")
            .join(format!("{prefix}{:016x}.png", hasher.finish())),
    )
}

fn average_color(image: &RgbaImage) -> [u8; 3] {
    let mut totals = [0_u64; 3];
    for pixel in image.pixels() {
        for (total, channel) in totals.iter_mut().zip(pixel.0) {
            *total += u64::from(channel);
        }
    }
    let pixels = (u64::from(image.width()) * u64::from(image.height())).max(1);
    totals.map(|total| (total / pixels) as u8)
}

#[cfg(test)]
#[test]
fn computes_cover_average() {
    let image = RgbaImage::from_raw(2, 1, vec![255, 0, 100, 255, 1, 200, 200, 255]).unwrap();
    assert_eq!(average_color(&image), [128, 100, 150]);
}

#[cfg(test)]
#[test]
fn cover_keys_keep_album_cache_paths_and_separate_song_paths() {
    let album = super::AlbumKey {
        artist: "Artist".into(),
        title: "Album".into(),
        directory: "Artist/Album".into(),
    };
    let mut hasher = DefaultHasher::new();
    album.hash(&mut hasher);
    let old_path = directories::BaseDirs::new()
        .unwrap()
        .cache_dir()
        .join("music-cat/covers")
        .join(format!("{:016x}.png", hasher.finish()));
    assert_eq!(cache_path(&CoverKey::Album(album)), Some(old_path.clone()));

    let first = cache_path(&CoverKey::Song("loose/first.flac".into())).unwrap();
    let second = cache_path(&CoverKey::Song("loose/second.flac".into())).unwrap();
    assert_ne!(first, old_path);
    assert_ne!(second, old_path);
    assert_ne!(first, second);
}
