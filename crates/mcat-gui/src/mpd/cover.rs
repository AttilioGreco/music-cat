use std::{
    fs,
    hash::{DefaultHasher, Hash, Hasher},
    path::PathBuf,
};

use image::{ImageFormat, RgbaImage, imageops::FilterType};

use super::{
    library::Album,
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

pub(super) fn fetch(conn: &mut Connection, album: &Album) -> Result<Option<Cover>> {
    let path = cache_path(album);
    if let Some(path) = &path
        && let Ok(image) = image::open(path)
        && image.width() == SIZE as u32
        && image.height() == SIZE as u32
    {
        return Ok(Some(Cover::new(image.into_rgba8())));
    }

    let uri = quote(album.cover_uri()).ok_or(Error::Argument("Invalid cover URI"))?;
    let result = match conn.picture("albumart", &uri) {
        Err(Error::Ack(ack)) if ack.no_exist() => conn.picture("readpicture", &uri),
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

fn cache_path(album: &Album) -> Option<PathBuf> {
    let base = directories::BaseDirs::new()?;
    let mut hasher = DefaultHasher::new();
    album.key.hash(&mut hasher);
    Some(
        base.cache_dir()
            .join("music-cat/covers")
            .join(format!("{:016x}.png", hasher.finish())),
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
