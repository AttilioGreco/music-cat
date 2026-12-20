//! Prepare a verified copy before any library file is replaced.

use std::{
    collections::{BTreeMap, BTreeSet},
    fs::{self, File, OpenOptions},
    io::{self, BufReader, Read, Seek, SeekFrom, Write},
    path::Path,
};

use lofty::{
    config::{ParseOptions, ParsingMode, WriteOptions},
    file::{AudioFile, FileType, TaggedFileExt},
    mp4::{AtomIdent, Ilst, Mp4File},
    probe::Probe,
    tag::{ItemKey, ItemValue, Tag, TagExt, TagItem, TagType},
};
use sha2::{Digest, Sha256};
use symphonia::{
    core::{codecs::CodecParameters, formats::probe::Hint, io::MediaSourceStream},
    default::get_probe,
};

use crate::{
    dupes::{file_metadata, hash_file},
    tagger::{Release, Track},
};

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Field {
    Title,
    Artist,
    Album,
    AlbumArtist,
    Date,
    Year,
    Track,
    Disc,
    ReleaseId,
    ReleaseGroupId,
    RecordingId,
    ReleaseTrackId,
}

impl Field {
    const MAPPING: [(Self, ItemKey); 12] = [
        (Self::Title, ItemKey::TrackTitle),
        (Self::Artist, ItemKey::TrackArtist),
        (Self::Album, ItemKey::AlbumTitle),
        (Self::AlbumArtist, ItemKey::AlbumArtist),
        (Self::Date, ItemKey::RecordingDate),
        (Self::Year, ItemKey::Year),
        (Self::Track, ItemKey::TrackNumber),
        (Self::Disc, ItemKey::DiscNumber),
        (Self::ReleaseId, ItemKey::MusicBrainzReleaseId),
        (Self::ReleaseGroupId, ItemKey::MusicBrainzReleaseGroupId),
        (Self::RecordingId, ItemKey::MusicBrainzRecordingId),
        (Self::ReleaseTrackId, ItemKey::MusicBrainzTrackId),
    ];

    fn key(self) -> ItemKey {
        let (field, key) = Self::MAPPING[self as usize];
        debug_assert_eq!(field, self);
        key
    }

    fn total(self) -> Option<ItemKey> {
        match self {
            Self::Track => Some(ItemKey::TrackTotal),
            Self::Disc => Some(ItemKey::DiscTotal),
            _ => None,
        }
    }
}

pub type Values = BTreeMap<Field, Vec<String>>;

#[derive(Debug)]
pub struct Prepared {
    pub original: Values,
    pub hash_before: [u8; 32],
    pub hash_after: [u8; 32],
}

#[derive(Debug, thiserror::Error)]
pub enum Refusal {
    #[error("Unsupported audio format")]
    UnsupportedFormat,
    #[error("Unsupported primary tag")]
    UnsupportedTag,
    #[error("Unsupported MP4 metadata")]
    UnsupportedMp4Metadata,
    #[error("Source must be a regular file with one link")]
    UnsafeSource,
    #[error("Unreadable tags or audio")]
    Unreadable,
    #[error("Tag write failed")]
    Write,
    #[error("Verification failed")]
    Verification,
    #[error("I/O error: {0}")]
    Io(#[from] io::Error),
}

/// Reads all editable values, including repeated values in their stored order.
pub fn read_values(path: &Path) -> Result<Values, Refusal> {
    Ok(read(path)?.values())
}

enum Metadata {
    Raw(RawTag, u64),
    Mp4(Mp4File),
}

impl Metadata {
    fn values(&self) -> Values {
        match self {
            Self::Raw(tag, _) => tag.values(),
            Self::Mp4(file) => mp4_values(file),
        }
    }
}

fn strict() -> ParseOptions {
    ParseOptions::new().parsing_mode(ParsingMode::Strict)
}

fn read(path: &Path) -> Result<Metadata, Refusal> {
    let mut file = BufReader::new(File::open(path)?);
    let len = file.get_ref().metadata()?.len();
    let (version, flags, end) = id3_header(&mut file, len)?;
    file.seek(SeekFrom::Start(end))?;
    let magic = if len - end >= 4 {
        read_array(&mut file)?
    } else {
        [0; 4]
    };
    if &magic == b"fLaC" {
        let blocks = FlacTag::read(&mut file, len)?;
        let audio = file.stream_position()?;
        file.rewind()?;
        return Ok(Metadata::Raw(
            RawTag::Flac(read_bytes(&mut file, end as usize)?, blocks),
            audio,
        ));
    }
    let kind = if (&magic == b"RIFF" && riff_mp3(&mut file, len)?)
        || (end != 0 && !matches!(&magic, b"MAC " | b"MPCK" | b"OggS" | b"RIFF"))
    {
        FileType::Mpeg
    } else {
        file.rewind()?;
        Probe::new(&mut file)
            .options(strict())
            .guess_file_type()?
            .file_type()
            .ok_or(Refusal::Unreadable)?
    };
    match kind {
        FileType::Mpeg => {
            if end == 0 && has_legacy_tag(&mut file, len)? {
                return Err(Refusal::UnsupportedTag);
            }
            if flags != 0 || !matches!(version, [3, 0] | [4, 0]) {
                return Err(Refusal::UnsupportedTag);
            }
            file.seek(SeekFrom::Start(if end == 0 { 0 } else { 10 }))?;
            let frames = Id3Tag::read(&mut file, version[0], end)?;
            Ok(Metadata::Raw(RawTag::Id3(frames), end))
        }
        FileType::Mp4 => {
            check_mp4(path)?;
            Ok(Metadata::Mp4(read_mp4(path)?))
        }
        _ => Err(Refusal::UnsupportedFormat),
    }
}

/// Creates a new, synced copy and removes it if writing or verification fails.
pub fn prepare(source: &Path, temp: &Path, new: &Values) -> Result<Prepared, Refusal> {
    let source = if source.is_absolute() {
        source.to_path_buf()
    } else {
        std::env::current_dir()?.join(source)
    };
    let metadata = file_metadata(&source)?.ok_or(Refusal::UnsafeSource)?;
    let mut options = OpenOptions::new();
    options.read(true).write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let mut copy = options.open(temp)?;
    let result = (|| {
        let hash_before = hash_file(&source)?;
        let old = read(&source)?;
        let before = old.values();
        let original = new
            .keys()
            .map(|field| (*field, before[field].clone()))
            .collect();
        let is_mp4 = matches!(old, Metadata::Mp4(_));
        let actual = match old {
            Metadata::Raw(tag, audio) => {
                let mut input = File::open(&source)?;
                if !new.is_empty() {
                    tag.check_restore_size(&original)?;
                    tag.edited(new)?.write(&mut copy)?;
                    input.seek(SeekFrom::Start(audio))?;
                }
                io::copy(&mut input, &mut copy)?;
                let Metadata::Raw(after, new_audio) = read(temp)? else {
                    return Err(Refusal::Verification);
                };
                if !tag.preserves(&after, new)?
                    || !same_audio(&source, audio, temp, new_audio)?
                    || !independent_text(&source, temp, &tag, new)
                {
                    return Err(Refusal::Verification);
                }
                after.values()
            }
            Metadata::Mp4(old) => {
                io::copy(&mut File::open(&source)?, &mut copy)?;
                edit_mp4(temp, &mut copy, old, new)?
            }
        };
        if actual.iter().any(|(field, value)| {
            let expected = new.get(field).unwrap_or(&before[field]);
            value != expected && !(is_mp4 && *value == mp4_list(*field, expected))
        }) || hash_file(&source)? != hash_before
        {
            return Err(Refusal::Verification);
        }
        copy.set_permissions(metadata.permissions())?;
        copy.sync_all()?;
        Ok(Prepared {
            original,
            hash_before,
            hash_after: hash_file(temp)?,
        })
    })();
    drop(copy);
    if result.is_err() {
        fs::remove_file(temp)?;
    }
    result
}

fn blank_values() -> Values {
    Field::MAPPING
        .into_iter()
        .map(|(field, _)| (field, Vec::new()))
        .collect()
}

fn number_pair(value: &str) -> Option<(&str, &str)> {
    let (number, total) = value.split_once(['/', '\0'])?;
    number.trim().parse::<u32>().ok()?;
    total.trim().parse::<u32>().ok()?;
    Some((number, total))
}

fn field_for(key: Option<ItemKey>) -> Option<Field> {
    Field::MAPPING
        .into_iter()
        .find_map(|(field, item)| (key == Some(item)).then_some(field))
}

fn paired_field(item: Option<ItemKey>) -> Option<Field> {
    field_for(item).filter(|field| field.total().is_some())
}

fn changed(key: Option<ItemKey>, new: &Values) -> bool {
    field_for(key).is_some_and(|field| new.contains_key(&field))
}

/// Plans edits from MusicBrainz without clearing fields that have no new value.
pub fn changes(old: &Values, release: &Release, track: &Track) -> Values {
    let mut new = Values::new();
    for (field, value) in [
        (Field::Title, &track.title),
        (Field::Artist, &track.artist),
        (Field::Album, &release.title),
        (Field::AlbumArtist, &release.artist),
        (Field::ReleaseId, &release.id),
        (Field::ReleaseGroupId, &release.group_id),
        (Field::RecordingId, &track.recording_id),
        (Field::ReleaseTrackId, &track.release_track_id),
    ] {
        if !value.trim().is_empty()
            && old
                .get(&field)
                .is_none_or(|v| v.as_slice() != [value.as_str()])
        {
            new.insert(field, vec![value.clone()]);
        }
    }
    for (field, number) in [(Field::Track, track.number), (Field::Disc, track.disc)] {
        let same = matches!(old.get(&field).map(Vec::as_slice), Some([value])
            if value.split('/').next().and_then(|v| v.trim().parse().ok()) == Some(number));
        if number != 0 && !same {
            new.insert(field, vec![number.to_string()]);
        }
    }
    if let Some(year) = release.original_year.or(release.year) {
        let dates = old.get(&Field::Date).map_or(&[][..], Vec::as_slice);
        let years = old.get(&Field::Year).map_or(&[][..], Vec::as_slice);
        let existing = if dates.is_empty() { years } else { dates };
        let same = matches!(existing, [date]
            if date.trim().split('-').next().and_then(|v| v.parse().ok()) == Some(year));
        if !same {
            new.insert(Field::Date, vec![year.to_string()]);
            if !years.is_empty() && years != [year.to_string()] {
                new.insert(Field::Year, vec![year.to_string()]);
            }
        }
    }
    new
}

#[derive(PartialEq, Eq)]
enum RawTag {
    Id3(Id3Tag),
    Flac(Vec<u8>, FlacTag),
}

impl RawTag {
    fn values(&self) -> Values {
        match self {
            Self::Id3(tag) => tag.values(),
            Self::Flac(_, tag) => tag.values(),
        }
    }

    fn edited(&self, new: &Values) -> Result<Self, Refusal> {
        Ok(match self {
            Self::Id3(tag) => Self::Id3(tag.edited(new)?),
            Self::Flac(prefix, tag) => Self::Flac(prefix.clone(), tag.edited(new)),
        })
    }

    fn check_restore_size(&self, original: &Values) -> Result<(), Refusal> {
        // Only tags near a format limit need sizing. Text conversion and splitting totals
        // can grow metadata, even when the original values fit on disk.
        match self {
            Self::Id3(tag) if tag.frames.iter().map(Vec::len).sum::<usize>() >= 1 << 26 => {
                let restored = tag.edited(original)?;
                encode_syncsafe(restored.frames.iter().map(Vec::len).sum())?;
            }
            Self::Flac(_, tag)
                if tag.0.iter().any(
                    |block| matches!(block, FlacBlock::Comments(tag) if tag.size() >= 1 << 22),
                ) =>
            {
                for block in tag.edited(original).0 {
                    if matches!(block, FlacBlock::Comments(tag) if tag.size() >= 1 << 24) {
                        return Err(Refusal::Write);
                    }
                }
            }
            _ => {}
        }
        Ok(())
    }

    fn preserves(&self, after: &Self, new: &Values) -> Result<bool, Refusal> {
        // Clearing the edited fields leaves the original frames, blocks, comments and totals.
        let cleared = new.keys().map(|&field| (field, Vec::new())).collect();
        let projection = |tag: &Self| {
            let mut retained = tag.edited(&cleared)?;
            if let Self::Flac(_, tag) = &mut retained {
                tag.0.retain(
                    |block| !matches!(block, FlacBlock::Comments(tag) if *tag == Vorbis::default()),
                );
            }
            Ok::<_, Refusal>(retained)
        };
        Ok(projection(self)? == projection(after)?)
    }

    fn write(&self, file: &mut File) -> Result<(), Refusal> {
        match self {
            Self::Id3(tag) => tag.write(file),
            Self::Flac(prefix, tag) => {
                file.write_all(prefix)?;
                tag.write(file)
            }
        }
    }
}

fn same_audio(source: &Path, start: u64, temp: &Path, new_start: u64) -> Result<bool, Refusal> {
    let mut a = File::open(source)?;
    let mut b = File::open(temp)?;
    let Some(mut remaining) = a.metadata()?.len().checked_sub(start) else {
        return Ok(false);
    };
    if b.metadata()?.len().checked_sub(new_start) != Some(remaining) {
        return Ok(false);
    }
    a.seek(SeekFrom::Start(start))?;
    b.seek(SeekFrom::Start(new_start))?;
    let (mut left, mut right) = ([0; 32768], [0; 32768]);
    while remaining > 0 {
        let count = remaining.min(left.len() as u64) as usize;
        a.read_exact(&mut left[..count])?;
        b.read_exact(&mut right[..count])?;
        if left[..count] != right[..count] {
            return Ok(false);
        }
        remaining -= count as u64;
    }
    Ok(true)
}

fn independent_text(source: &Path, temp: &Path, tag: &RawTag, new: &Values) -> bool {
    let kind = match tag {
        RawTag::Id3(_) => FileType::Mpeg,
        RawTag::Flac(..) => FileType::Flac,
    };
    let parse = |path: &Path| {
        Probe::new(File::open(path).ok()?)
            .set_file_type(kind)
            .options(strict().read_properties(false))
            .read()
            .ok()
    };
    if parse(source).is_none() {
        return true;
    }
    let Some(after) = parse(temp) else {
        return false;
    };
    [Field::Title, Field::Artist, Field::Album]
        .into_iter()
        .all(|field| {
            new.get(&field).is_none_or(|expected| {
                let actual = after
                    .primary_tag()
                    .into_iter()
                    .flat_map(|tag| tag.get_strings(field.key()))
                    .filter(|text| !text.is_empty());
                actual.eq(expected
                    .iter()
                    .filter(|text| !text.is_empty())
                    .map(String::as_str))
            })
        })
}

fn read_bytes(reader: &mut impl Read, len: usize) -> Result<Vec<u8>, Refusal> {
    let mut bytes = Vec::new();
    if reader.take(len as u64).read_to_end(&mut bytes)? != len {
        return Err(Refusal::Unreadable);
    }
    Ok(bytes)
}

fn id3_header(file: &mut BufReader<File>, len: u64) -> Result<([u8; 2], u8, u64), Refusal> {
    if len < 3 || &read_array::<3>(file)? != b"ID3" {
        return Ok(([4, 0], 0, 0));
    }
    let [major, revision, flags] = read_array(file)?;
    let end = 10
        + syncsafe(read_array(file)?)?
        + if major == 4 && flags & 0x10 != 0 {
            10
        } else {
            0
        };
    if end > len {
        return Err(Refusal::Unreadable);
    }
    Ok(([major, revision], flags, end))
}

fn has_legacy_tag(file: &mut BufReader<File>, len: u64) -> Result<bool, Refusal> {
    file.rewind()?;
    if len >= 8 && &read_array::<8>(file)? == b"APETAGEX" {
        return Ok(true);
    }
    if len >= 128 {
        file.seek(SeekFrom::End(-128))?;
        if &read_array::<3>(file)? == b"TAG" {
            return Ok(true);
        }
    }
    if len >= 32 {
        file.seek(SeekFrom::End(-32))?;
        return Ok(&read_array::<8>(file)? == b"APETAGEX");
    }
    Ok(false)
}

fn riff_mp3(file: &mut BufReader<File>, len: u64) -> Result<bool, Refusal> {
    if file.stream_position()? + 8 > len {
        return Ok(false);
    }
    file.seek(SeekFrom::Current(4))?;
    if &read_array::<4>(file)? != b"WAVE" {
        return Ok(false);
    }
    while file.stream_position()? + 8 <= len {
        let id = read_array::<4>(file)?;
        let size = u64::from(u32::from_le_bytes(read_array(file)?));
        if &id == b"fmt " && size >= 2 && file.stream_position()? + 2 <= len {
            return Ok(u16::from_le_bytes(read_array(file)?) == 0x55);
        }
        file.seek(SeekFrom::Current((size + size % 2) as i64))?;
    }
    Ok(false)
}

#[derive(PartialEq, Eq)]
struct Id3Tag {
    version: u8,
    frames: Vec<Vec<u8>>,
}

const MB_OWNER: &[u8] = b"http://musicbrainz.org\0";

impl Id3Tag {
    fn read(file: &mut BufReader<File>, version: u8, end: u64) -> Result<Self, Refusal> {
        let size = end - file.stream_position()?;
        let bytes = read_bytes(file, size as usize)?;
        let mut rest = bytes.as_slice();
        let mut frames = Vec::new();
        while !rest.is_empty() && rest[0] != 0 {
            let (header, _) = rest.split_at_checked(10).ok_or(Refusal::Unreadable)?;
            if !header[..4]
                .iter()
                .all(|b| b.is_ascii_uppercase() || b.is_ascii_digit())
            {
                return Err(Refusal::Unreadable);
            }
            let size = header[4..8].try_into().unwrap();
            let size = if version == 4 {
                syncsafe(size)?
            } else {
                u64::from(u32::from_be_bytes(size))
            };
            let size = usize::try_from(size).map_err(|_| Refusal::Unreadable)?;
            let (frame, remaining) = rest
                .split_at_checked(size.checked_add(10).ok_or(Refusal::Unreadable)?)
                .ok_or(Refusal::Unreadable)?;
            frames.push(frame.to_vec());
            rest = remaining;
        }
        if rest.iter().any(|&byte| byte != 0) {
            return Err(Refusal::Unreadable);
        }
        Ok(Self { version, frames })
    }

    fn values(&self) -> Values {
        let mut values = blank_values();
        for (field, _, text) in self
            .frames
            .iter()
            .filter_map(|frame| id3_value(frame, self.version))
        {
            if field == Field::Date && self.version == 3 {
                continue;
            }
            let target = values.get_mut(&field).unwrap();
            if field == Field::RecordingId {
                target.push(text);
            } else if field.total().is_some()
                && let Some((number, _)) = number_pair(&text)
            {
                if number != "0" {
                    target.push(number.to_owned());
                }
            } else {
                target.extend(text.split('\0').map(str::to_owned));
            }
        }
        if self.version == 3
            && let Ok(Some(date)) = self.legacy_date()
        {
            values.insert(Field::Date, vec![date]);
        }
        values
    }

    fn legacy_date(&self) -> Result<Option<String>, Refusal> {
        let (mut year, mut date, mut time, mut modern) = (None, None, None, None);
        for (field, id, text) in self
            .frames
            .iter()
            .filter_map(|frame| id3_value(frame, self.version))
        {
            // iTunes leaves empty TDAT and TIME frames.
            if field != Field::Date || text.is_empty() {
                continue;
            }
            let target = match id {
                b"TYER" => &mut year,
                b"TDAT" => &mut date,
                b"TIME" => &mut time,
                b"TDRC" => &mut modern,
                _ => return Err(Refusal::UnsupportedTag),
            };
            if !digits(&text, 4) || target.replace(text).is_some() {
                return Err(Refusal::UnsupportedTag);
            }
        }
        // Some taggers repeat the year in a 2.4 frame. Only an exact repeat can be dropped.
        if modern.is_some() && modern != year {
            return Err(Refusal::UnsupportedTag);
        }
        let Some(mut value) = year else {
            return if date.is_none() && time.is_none() {
                Ok(None)
            } else {
                Err(Refusal::UnsupportedTag)
            };
        };
        if let Some(date) = date {
            value.push_str(&format!("-{}-{}", &date[2..], &date[..2]));
        }
        if let Some(time) = time {
            value.push_str(&format!("T{}:{}", &time[..2], &time[2..]));
        }
        Ok(Some(value))
    }

    fn edited(&self, new: &Values) -> Result<Self, Refusal> {
        if new.contains_key(&Field::Year) {
            return Err(Refusal::Write);
        }
        if new.contains_key(&Field::RecordingId)
            && self
                .frames
                .iter()
                .filter_map(|frame| id3_value(frame, self.version))
                .filter(|(field, _, _)| *field == Field::RecordingId)
                .take(2)
                .count()
                > 1
        {
            return Err(Refusal::UnsupportedTag);
        }
        if self.version == 3 && new.contains_key(&Field::Date) {
            self.legacy_date()?;
        }
        let mut result = Self {
            version: self.version,
            frames: Vec::new(),
        };
        let mut totals: BTreeMap<Field, Vec<String>> = BTreeMap::new();
        for frame in &self.frames {
            if let Some((field, _, text)) = id3_value(frame, self.version)
                && new.contains_key(&field)
            {
                if field.total().is_some()
                    && let Some((_, total)) = number_pair(&text)
                {
                    totals.entry(field).or_default().push(total.to_owned());
                }
            } else {
                result.frames.push(frame.clone());
            }
        }
        for (&field, strings) in new {
            if strings.iter().any(|text| text.contains('\0')) {
                return Err(Refusal::Write);
            }
            let name = field.key().map_key(TagType::Id3v2);
            match field {
                Field::RecordingId => {
                    if strings.len() > 1 {
                        return Err(Refusal::Verification);
                    }
                    if let Some(text) = strings.first() {
                        result.push(b"UFID", &[MB_OWNER, text.as_bytes()].concat())?;
                    }
                }
                Field::Track | Field::Disc => {
                    let id = name.ok_or(Refusal::Write)?.as_bytes();
                    if strings.iter().any(|text| number_pair(text).is_some()) {
                        return Err(Refusal::Write);
                    }
                    let mut totals = totals.remove(&field).unwrap_or_default().into_iter();
                    for text in strings {
                        if text != "0"
                            && text.trim().parse::<u32>().is_ok()
                            && let Some(total) = totals.next()
                        {
                            result.text(id, &format!("{text}/{total}"))?;
                        } else {
                            result.text(id, text)?;
                        }
                    }
                    for total in totals {
                        result.text(id, &format!("0/{total}"))?;
                    }
                }
                Field::Date if self.version == 3 => result.write_legacy_date(strings)?,
                _ => {
                    if strings.is_empty() {
                        continue;
                    }
                    let name = name.ok_or(Refusal::Write)?;
                    let value = strings.join("\0");
                    if name.len() == 4 && name.starts_with('T') {
                        result.text(name.as_bytes(), &value)?;
                    } else {
                        result.text(b"TXXX", &format!("{name}\0{value}"))?;
                    }
                }
            }
        }
        Ok(result)
    }

    fn write_legacy_date(&mut self, strings: &[String]) -> Result<(), Refusal> {
        let date = match strings {
            [] => return Ok(()),
            [date] => date,
            _ => return Err(Refusal::Write),
        };
        let (date, time) = date
            .split_once('T')
            .map_or((date.as_str(), None), |(date, time)| (date, Some(time)));
        match date.split('-').collect::<Vec<_>>().as_slice() {
            [year] if digits(year, 4) => self.text(b"TYER", year)?,
            [year, month, day] if digits(year, 4) && digits(month, 2) && digits(day, 2) => {
                self.text(b"TYER", year)?;
                self.text(b"TDAT", &format!("{day}{month}"))?;
            }
            _ => return Err(Refusal::Write),
        }
        if let Some((hour, minute)) = time.and_then(|time| time.split_once(':'))
            && digits(hour, 2)
            && digits(minute, 2)
        {
            self.text(b"TIME", &format!("{hour}{minute}"))?;
        } else if time.is_some() {
            return Err(Refusal::Write);
        }
        Ok(())
    }

    fn text(&mut self, id: &[u8], text: &str) -> Result<(), Refusal> {
        let mut body = Vec::new();
        if self.version == 4 {
            body.push(3);
            body.extend(text.bytes().chain([0]));
        } else if text.chars().all(|c| u32::from(c) <= 255) {
            body.push(0);
            body.extend(text.chars().map(|c| c as u8).chain([0]));
        } else {
            body.extend([1, 0xff, 0xfe]);
            for word in text.encode_utf16().chain([0]) {
                body.extend(word.to_le_bytes());
            }
        }
        self.push(id, &body)
    }

    fn push(&mut self, id: &[u8], body: &[u8]) -> Result<(), Refusal> {
        let size = if self.version == 4 {
            encode_syncsafe(body.len())?
        } else {
            u32::try_from(body.len())
                .map_err(|_| Refusal::Write)?
                .to_be_bytes()
        };
        self.frames.push([id, &size, &[0; 2], body].concat());
        Ok(())
    }

    fn write(&self, file: &mut File) -> Result<(), Refusal> {
        let size = self.frames.iter().map(Vec::len).sum::<usize>();
        let padding = &[0; 64][..64.min(((1 << 28) - 1_usize).saturating_sub(size))];
        file.write_all(b"ID3")?;
        file.write_all(&[self.version, 0, 0])?;
        file.write_all(&encode_syncsafe(size + padding.len())?)?;
        for frame in &self.frames {
            file.write_all(frame)?;
        }
        file.write_all(padding)?;
        Ok(())
    }
}

fn digits(text: &str, width: usize) -> bool {
    text.len() == width && text.bytes().all(|b| b.is_ascii_digit())
}

fn encode_syncsafe(size: usize) -> Result<[u8; 4], Refusal> {
    if size >= 1 << 28 {
        return Err(Refusal::Write);
    }
    Ok([21, 14, 7, 0].map(|shift| ((size >> shift) & 127) as u8))
}

fn id3_value(frame: &[u8], version: u8) -> Option<(Field, &[u8; 4], String)> {
    if frame[9] != 0 {
        return None;
    }
    let id: &[u8; 4] = frame[..4].try_into().ok()?;
    let body = &frame[10..];
    if id == b"UFID" {
        let text = std::str::from_utf8(body.strip_prefix(MB_OWNER)?).ok()?;
        return (!text.contains('\0')).then(|| (Field::RecordingId, id, text.to_owned()));
    }
    let key = match id {
        b"TXXX" => {
            let text = id3_text(body)?;
            let (name, value) = text.split_once('\0')?;
            let field = field_for(ItemKey::from_key(TagType::Id3v2, name))?;
            return Some((
                field,
                id,
                value.strip_suffix('\0').unwrap_or(value).to_owned(),
            ));
        }
        b"TYER" | b"TDAT" | b"TIME" if version == 3 => ItemKey::RecordingDate,
        b"TRCK" => ItemKey::TrackNumber,
        b"TPOS" => ItemKey::DiscNumber,
        [b'T', ..] => ItemKey::from_key(TagType::Id3v2, std::str::from_utf8(id).ok()?)?,
        _ => return None,
    };
    let mut text = id3_text(body)?;
    if text.ends_with('\0') {
        text.pop();
    }
    Some((field_for(Some(key))?, id, text))
}

fn id3_text(body: &[u8]) -> Option<String> {
    let (&encoding, data) = body.split_first()?;
    Some(match encoding {
        0 => data.iter().copied().map(char::from).collect(),
        3 => std::str::from_utf8(data).ok()?.to_owned(),
        1 | 2 => {
            let (data, little) = match (encoding, data) {
                (1, [0xff, 0xfe, rest @ ..]) => (rest, true),
                (1, [0xfe, 0xff, rest @ ..]) => (rest, false),
                (2, rest) => (rest, false),
                _ => return None,
            };
            let (words, []) = data.as_chunks::<2>() else {
                return None;
            };
            char::decode_utf16(words.iter().map(|&word| {
                if little {
                    u16::from_le_bytes(word)
                } else {
                    u16::from_be_bytes(word)
                }
            }))
            .collect::<Result<String, _>>()
            .ok()?
        }
        _ => return None,
    })
}

#[derive(Clone, PartialEq, Eq)]
struct FlacTag(Vec<FlacBlock>);

#[derive(Clone, PartialEq, Eq)]
enum FlacBlock {
    Comments(Vorbis),
    Other(u8, Vec<u8>),
}

#[derive(Clone, Default, PartialEq, Eq)]
struct Vorbis {
    vendor: Vec<u8>,
    items: Vec<Vec<u8>>,
}

impl FlacTag {
    fn read(file: &mut BufReader<File>, len: u64) -> Result<Self, Refusal> {
        let mut blocks = Vec::new();
        loop {
            let [flags, a, b, c] = read_array(file)?;
            let size = u32::from_be_bytes([0, a, b, c]);
            let kind = flags & 127;
            if file.stream_position()? + u64::from(size) > len
                || (blocks.is_empty() && (kind != 0 || size != 34))
            {
                return Err(Refusal::Unreadable);
            }
            let body = read_bytes(file, size as usize)?;
            blocks.push(if kind == 4 {
                if blocks.iter().any(|b| matches!(b, FlacBlock::Comments(_))) {
                    return Err(Refusal::UnsupportedTag);
                }
                FlacBlock::Comments(Vorbis::read(&body)?)
            } else {
                FlacBlock::Other(kind, body)
            });
            if flags & 128 != 0 {
                return Ok(Self(blocks));
            }
        }
    }

    fn values(&self) -> Values {
        let mut values = blank_values();
        for (field, text) in self
            .0
            .iter()
            .flat_map(|block| match block {
                FlacBlock::Comments(tag) => tag.items.as_slice(),
                FlacBlock::Other(..) => &[],
            })
            .filter_map(|item| vorbis_field(item))
        {
            let number = field.total().and_then(|_| number_pair(text));
            values
                .get_mut(&field)
                .unwrap()
                .push(number.map_or(text, |(number, _)| number).into());
        }
        values
    }

    fn edited(&self, new: &Values) -> Self {
        let mut result = self.clone();
        let comments = result.0.iter_mut().find_map(|block| match block {
            FlacBlock::Comments(tag) => Some(tag),
            _ => None,
        });
        let mut created = Vorbis::default();
        let tag = comments.unwrap_or(&mut created);
        tag.items.retain_mut(|item| {
            let Some((field, value)) =
                vorbis_field(item).filter(|(field, _)| new.contains_key(field))
            else {
                return true;
            };
            // Vorbis can retain the total in its own comment even when the number is cleared.
            if let Some((key, (_, total))) = field.total().zip(number_pair(value)) {
                *item = format!("{}={total}", key.map_key(TagType::VorbisComments).unwrap())
                    .into_bytes();
                return true;
            }
            false
        });
        for (&field, strings) in new {
            let key = field.key().map_key(TagType::VorbisComments).unwrap();
            tag.items.extend(
                strings
                    .iter()
                    .map(|text| format!("{key}={text}").into_bytes()),
            );
        }
        if created != Vorbis::default() {
            result
                .0
                .insert(1.max(result.0.len() - 1), FlacBlock::Comments(created));
        }
        result
    }

    fn write(&self, file: &mut File) -> Result<(), Refusal> {
        file.write_all(b"fLaC")?;
        for (index, block) in self.0.iter().enumerate() {
            let encoded;
            let (kind, body) = match block {
                FlacBlock::Comments(tag) => {
                    encoded = tag.encode()?;
                    (4, &encoded)
                }
                FlacBlock::Other(kind, body) => (*kind, body),
            };
            let [0, a, b, c] = (body.len() as u32).to_be_bytes() else {
                return Err(Refusal::Write);
            };
            let last = u8::from(index + 1 == self.0.len()) << 7;
            file.write_all(&[kind | last, a, b, c])?;
            file.write_all(body)?;
        }
        Ok(())
    }
}

impl Vorbis {
    fn read(mut body: &[u8]) -> Result<Self, Refusal> {
        fn string(body: &mut &[u8]) -> Result<Vec<u8>, Refusal> {
            let len = u32::from_le_bytes(read_array(body)?) as usize;
            if len > body.len() {
                return Err(Refusal::Unreadable);
            }
            read_bytes(body, len)
        }
        let vendor = string(&mut body)?;
        let count = u32::from_le_bytes(read_array(&mut body)?);
        let mut items = Vec::new();
        for _ in 0..count {
            items.push(string(&mut body)?);
        }
        if !body.is_empty() {
            return Err(Refusal::Unreadable);
        }
        Ok(Self { vendor, items })
    }

    fn size(&self) -> usize {
        8 + self.vendor.len() + self.items.iter().map(|item| 4 + item.len()).sum::<usize>()
    }

    fn encode(&self) -> Result<Vec<u8>, Refusal> {
        let size = self.size();
        if size >= 1 << 24 {
            return Err(Refusal::Write);
        }
        let mut body = Vec::with_capacity(size);
        body.extend((self.vendor.len() as u32).to_le_bytes());
        body.extend(&self.vendor);
        body.extend((self.items.len() as u32).to_le_bytes());
        for item in &self.items {
            body.extend((item.len() as u32).to_le_bytes());
            body.extend(item);
        }
        Ok(body)
    }
}

fn vorbis_field(item: &[u8]) -> Option<(Field, &str)> {
    let (key, value) = std::str::from_utf8(item).ok()?.split_once('=')?;
    let field = field_for(ItemKey::from_key(
        TagType::VorbisComments,
        &key.to_ascii_uppercase(),
    ))?;
    Some((field, value))
}

fn mp4_list(field: Field, texts: &[String]) -> Vec<String> {
    texts
        .iter()
        .filter(|text| !text.is_empty())
        .map(|text| {
            if field.total().is_some()
                && let Ok(n) = text.parse::<u16>()
            {
                n.to_string()
            } else {
                text.clone()
            }
        })
        .collect()
}

fn mp4_values(file: &Mp4File) -> Values {
    let tag = file.ilst().cloned().map(Tag::from);

    Field::MAPPING
        .into_iter()
        .map(|(field, key)| {
            let list = tag
                .iter()
                .flat_map(|tag| tag.get_strings(key))
                .map(str::to_owned)
                .collect::<Vec<_>>();
            (field, mp4_list(field, &list))
        })
        .collect()
}

fn read_mp4(path: &Path) -> Result<Mp4File, Refusal> {
    Mp4File::read_from(&mut BufReader::new(File::open(path)?), strict())
        .map_err(|_| Refusal::Unreadable)
}

fn edit_mp4(
    path: &Path,
    copy: &mut File,
    mut old: Mp4File,
    new: &Values,
) -> Result<Values, Refusal> {
    let audio = mp4_packets(path)?;
    let layout = mp4_snapshot(path, new)?;
    if !new.is_empty() {
        let mut patch = Tag::new(TagType::Mp4Ilst);
        let mut tag = old.remove_ilst().unwrap_or_default();
        let original = Tag::from(tag.clone());
        for (&field, strings) in new {
            for text in mp4_list(field, strings) {
                if !patch.push(TagItem::new(field.key(), ItemValue::Text(text))) {
                    return Err(Refusal::Write);
                }
            }
            if let Some(total) = field.total() {
                for text in original.get_strings(total) {
                    patch.push(TagItem::new(total, ItemValue::Text(text.to_owned())));
                }
            }
        }
        tag.retain(|atom| !changed(atom_key(atom.ident()), new));
        for atom in Ilst::from(patch) {
            tag.insert(atom);
        }
        copy.rewind()?;
        tag.save_to(copy, WriteOptions::new().preferred_padding(0))
            .map_err(|_| Refusal::Write)?;
    }
    let Metadata::Mp4(after) = read(path)? else {
        return Err(Refusal::Verification);
    };
    if mp4_snapshot(path, new)? != layout || mp4_packets(path)? != audio {
        return Err(Refusal::Verification);
    }
    Ok(mp4_values(&after))
}

fn mp4_snapshot(path: &Path, new: &Values) -> Result<Layout, Refusal> {
    let mut file = BufReader::new(File::open(path)?);
    let len = file.get_ref().metadata()?.len();
    let roots = boxes(&mut file, 0, len)?;
    let media: Vec<_> = roots.iter().filter(|atom| &atom.code == b"mdat").collect();
    let mut layout = Layout::new();
    mp4_layout(&mut file, &roots, &media, "", new, &mut layout)?;
    Ok(layout)
}

fn atom_key(ident: &AtomIdent<'_>) -> Option<ItemKey> {
    if let AtomIdent::Fourcc(code) = ident {
        match code {
            b"disk" => return Some(ItemKey::DiscNumber),
            b"trkn" => return Some(ItemKey::TrackNumber),
            _ => {}
        }
    }
    let name: String = match ident {
        AtomIdent::Fourcc(code) => code.iter().copied().map(char::from).collect(),
        AtomIdent::Freeform { mean, name } => format!("----:{mean}:{name}"),
    };
    ItemKey::from_key(TagType::Mp4Ilst, &name)
}

fn mp4_packets(path: &Path) -> Result<(String, u64, [u8; 32]), Refusal> {
    let source = MediaSourceStream::new(Box::new(File::open(path)?), Default::default());
    let mut reader = get_probe()
        .probe(&Hint::new(), source, Default::default(), Default::default())
        .map_err(|_| Refusal::Unreadable)?;
    if !reader
        .tracks()
        .iter()
        .any(|track| matches!(track.codec_params, Some(CodecParameters::Audio(_))))
    {
        return Err(Refusal::Unreadable);
    }
    // Symphonia's track and codec parameter structs do not implement PartialEq.
    let tracks = format!("{:?}", reader.tracks());
    let mut count = 0;
    let mut hash = Sha256::new();
    while let Some(packet) = reader.next_packet().map_err(|_| Refusal::Unreadable)? {
        count += 1;
        hash.update(packet.track_id.to_le_bytes());
        for bytes in [
            packet.pts.get().to_le_bytes(),
            packet.dts.get().to_le_bytes(),
            packet.dur.get().to_le_bytes(),
            packet.trim_start.get().to_le_bytes(),
            packet.trim_end.get().to_le_bytes(),
        ] {
            hash.update(bytes);
        }
        hash.update((packet.data.len() as u64).to_le_bytes());
        hash.update(&packet.data);
    }
    if count == 0 {
        return Err(Refusal::Unreadable);
    }
    Ok((tracks, count, hash.finalize().into()))
}

type Layout = BTreeMap<String, Vec<[u8; 32]>>;

fn record(layout: &mut Layout, key: String, hash: [u8; 32]) {
    layout.entry(key).or_default().push(hash);
}

fn record_structure(layout: &mut Layout, kind: &[u8], payload: &[u8]) {
    let mut hash = Sha256::new();
    hash.update((kind.len() as u64).to_le_bytes());
    hash.update(kind);
    hash.update(payload);
    record(layout, "structure".into(), hash.finalize().into());
}

fn range_hash(file: &mut BufReader<File>, start: u64, end: u64) -> Result<[u8; 32], Refusal> {
    file.seek(SeekFrom::Start(start))?;
    let mut hash = Sha256::new();
    let mut buffer = [0; 32 * 1024];
    let mut remaining = end - start;
    while remaining > 0 {
        let count = remaining.min(buffer.len() as u64) as usize;
        file.read_exact(&mut buffer[..count])?;
        hash.update(&buffer[..count]);
        remaining -= count as u64;
    }
    Ok(hash.finalize().into())
}

fn read_array<const N: usize>(file: &mut impl Read) -> Result<[u8; N], Refusal> {
    let mut bytes = [0; N];
    file.read_exact(&mut bytes).map_err(|error| {
        if error.kind() == io::ErrorKind::UnexpectedEof {
            Refusal::Unreadable
        } else {
            error.into()
        }
    })?;
    Ok(bytes)
}

fn syncsafe(bytes: [u8; 4]) -> Result<u64, Refusal> {
    if bytes.iter().any(|byte| byte & 128 != 0) {
        return Err(Refusal::Unreadable);
    }
    Ok(bytes
        .into_iter()
        .fold(0, |value, byte| (value << 7) | u64::from(byte)))
}

struct Mp4Box {
    code: [u8; 4],
    body: u64,
    end: u64,
}

fn boxes(file: &mut BufReader<File>, mut start: u64, end: u64) -> Result<Vec<Mp4Box>, Refusal> {
    let mut atoms = Vec::new();
    while start < end {
        if end - start < 8 {
            return Err(Refusal::Unreadable);
        }
        file.seek(SeekFrom::Start(start))?;
        let size = u32::from_be_bytes(read_array(file)?);
        let code = read_array(file)?;
        let (size, header) = match size {
            0 => (end - start, 8),
            1 => (u64::from_be_bytes(read_array(file)?), 16),
            _ => (u64::from(size), 8),
        };
        if size < header || size > end - start {
            return Err(Refusal::Unreadable);
        }
        atoms.push(Mp4Box {
            code,
            body: start + header,
            end: start + size,
        });
        start += size;
    }
    Ok(atoms)
}

fn meta_children(file: &mut BufReader<File>, atom: &Mp4Box) -> Result<Vec<Mp4Box>, Refusal> {
    file.seek(SeekFrom::Start(atom.body))?;
    if atom.end - atom.body < 4 || read_array::<4>(file)? != [0; 4] {
        return Err(Refusal::UnsupportedMp4Metadata);
    }
    boxes(file, atom.body + 4, atom.end)
}

fn check_mp4(path: &Path) -> Result<(), Refusal> {
    let mut file = BufReader::new(File::open(path)?);
    let len = file.get_ref().metadata()?.len();
    let roots = boxes(&mut file, 0, len)?;
    let mut movies = roots.iter().filter(|atom| &atom.code == b"moov");
    let moov = movies.next().ok_or(Refusal::Unreadable)?;
    if movies.next().is_some() {
        return Err(Refusal::UnsupportedMp4Metadata);
    }
    let mut metas = Vec::new();
    for atom in boxes(&mut file, moov.body, moov.end)? {
        match &atom.code {
            b"meta" => metas.push(atom),
            b"udta" => metas.extend(
                boxes(&mut file, atom.body, atom.end)?
                    .into_iter()
                    .filter(|atom| &atom.code == b"meta"),
            ),
            _ => {}
        }
    }
    match metas.as_slice() {
        [] => {}
        [meta] => {
            let children = meta_children(&mut file, meta)?;
            let mut handlers = children.iter().filter(|atom| &atom.code == b"hdlr");
            let handler = handlers.next().ok_or(Refusal::UnsupportedMp4Metadata)?;
            if handlers.next().is_some()
                || children.iter().filter(|atom| &atom.code == b"ilst").count() > 1
                || handler.end - handler.body < 12
            {
                return Err(Refusal::UnsupportedMp4Metadata);
            }
            file.seek(SeekFrom::Start(handler.body + 8))?;
            if &read_array::<4>(&mut file)? != b"mdir" {
                return Err(Refusal::UnsupportedMp4Metadata);
            }
        }
        _ => return Err(Refusal::UnsupportedMp4Metadata),
    }
    Ok(())
}

fn mp4_layout(
    file: &mut BufReader<File>,
    atoms: &[Mp4Box],
    media: &[&Mp4Box],
    path: &str,
    new: &Values,
    layout: &mut Layout,
) -> Result<(), Refusal> {
    for atom in atoms {
        let name: String = atom.code.iter().copied().map(char::from).collect();
        let key = format!("{path}/{name}");
        match key.as_str() {
            "/moov"
            | "/moov/udta"
            | "/moov/trak"
            | "/moov/trak/mdia"
            | "/moov/trak/mdia/minf"
            | "/moov/trak/mdia/minf/stbl" => {
                if key != "/moov/udta" {
                    record_structure(layout, key.as_bytes(), &[]);
                }
                let children = boxes(file, atom.body, atom.end)?;
                mp4_layout(file, &children, media, &key, new, layout)?;
            }
            "/moov/meta" | "/moov/udta/meta" => {
                let children = meta_children(file, atom)?;
                mp4_layout(file, &children, media, &key, new, layout)?;
            }
            "/moov/trak/mdia/minf/stbl/stco" | "/moov/trak/mdia/minf/stbl/co64" => {
                let offsets = chunk_offsets(file, atom, media)?;
                record_structure(layout, key.as_bytes(), &offsets);
            }
            "/moov/meta/ilst" | "/moov/udta/meta/ilst" => {
                let mut edited = BTreeSet::new();
                for child in boxes(file, atom.body, atom.end)? {
                    let ident = mp4_ident(file, &child)?;
                    let item = atom_key(&ident);
                    let identity = format!("{key}/{ident:?}");
                    if empty_mp4_item(file, &child)? {
                        continue;
                    }
                    if changed(item, new) {
                        if !edited.insert(identity.clone()) {
                            return Err(Refusal::Unreadable);
                        }
                        let total = check_mp4_item(file, &child, paired_field(item).is_some())?;
                        if total != [0; 2] {
                            record(layout, identity, Sha256::digest(total).into());
                        }
                    } else {
                        record(layout, identity, range_hash(file, child.body, child.end)?);
                    }
                }
            }
            "/moov/udta/meta/hdlr" if atom.end - atom.body == 25 => {
                file.seek(SeekFrom::Start(atom.body))?;
                let data = read_array::<25>(file)?;
                // Lofty creates this handler when adding the first tag.
                if &data != b"\0\0\0\0\0\0\0\0mdirappl\0\0\0\0\0\0\0\0\0" {
                    record_structure(layout, key.as_bytes(), &Sha256::digest(data));
                }
            }
            _ if matches!(&atom.code, b"free" | b"skip")
                && mp4_padding(
                    file,
                    atom,
                    key.starts_with("/moov/udta/meta/") && &atom.code == b"free",
                )? => {}
            _ => {
                let payload = range_hash(file, atom.body, atom.end)?;
                record_structure(layout, key.as_bytes(), &payload);
            }
        }
    }
    Ok(())
}

fn mp4_padding(
    file: &mut BufReader<File>,
    atom: &Mp4Box,
    allow_lofty_padding: bool,
) -> Result<bool, Refusal> {
    use io::BufRead;

    let size = atom.end - atom.body;
    if size == 0 {
        return Ok(true);
    }
    file.seek(SeekFrom::Start(atom.body))?;
    let [fill] = read_array(file)?;
    // Lofty fills the space left by a shrinking ilst with 0x01.
    if fill != 0 && !(allow_lofty_padding && fill == 1) {
        return Ok(false);
    }
    let mut reader = file.take(size - 1);
    loop {
        let bytes = reader.fill_buf()?;
        if bytes.is_empty() {
            return Ok(reader.limit() == 0);
        }
        if bytes.iter().any(|&byte| byte != fill) {
            return Ok(false);
        }
        let count = bytes.len();
        reader.consume(count);
    }
}

fn empty_mp4_item(file: &mut BufReader<File>, atom: &Mp4Box) -> Result<bool, Refusal> {
    let children = match boxes(file, atom.body, atom.end) {
        Ok(children) => children,
        Err(Refusal::Unreadable) => return Ok(false),
        Err(error) => return Err(error),
    };
    for child in children {
        match &child.code {
            b"mean" | b"name" if &atom.code == b"----" => {}
            b"data" if child.end - child.body == 8 => {
                file.seek(SeekFrom::Start(child.body))?;
                if !matches!(u32::from_be_bytes(read_array(file)?), 1 | 2)
                    || read_array::<4>(file)? != [0; 4]
                {
                    return Ok(false);
                }
            }
            _ => return Ok(false),
        }
    }
    Ok(true)
}

fn check_mp4_item(
    file: &mut BufReader<File>,
    atom: &Mp4Box,
    pair: bool,
) -> Result<[u8; 2], Refusal> {
    let mut data = 0;
    let mut total = [0; 2];
    let mut identifier = BTreeSet::new();
    for child in boxes(file, atom.body, atom.end)? {
        let size = child.end - child.body;
        file.seek(SeekFrom::Start(child.body))?;
        match &child.code {
            b"mean" | b"name" if &atom.code == b"----" && size >= 4 => {
                if !identifier.insert(child.code) || read_array::<4>(file)? != [0; 4] {
                    return Err(Refusal::UnsupportedTag);
                }
            }
            b"data" if size >= 8 => {
                data += 1;
                let kind = u32::from_be_bytes(read_array(file)?);
                if read_array::<4>(file)? != [0; 4] {
                    return Err(Refusal::UnsupportedTag);
                }
                if pair {
                    if kind != 0 || !matches!(size, 14 | 16) || read_array::<2>(file)? != [0; 2] {
                        return Err(Refusal::UnsupportedTag);
                    }
                    file.seek(SeekFrom::Current(2))?;
                    total = read_array(file)?;
                    if size == 16 {
                        file.seek(SeekFrom::Start(child.end - 2))?;
                        if read_array::<2>(file)? != [0; 2] {
                            return Err(Refusal::UnsupportedTag);
                        }
                    }
                } else if !matches!(kind, 1 | 2) {
                    return Err(Refusal::UnsupportedTag);
                }
            }
            _ => return Err(Refusal::UnsupportedTag),
        }
    }
    if data == 0 || (pair && data != 1) || (&atom.code == b"----" && identifier.len() != 2) {
        return Err(Refusal::UnsupportedTag);
    }
    Ok(total)
}

fn mp4_ident(file: &mut BufReader<File>, atom: &Mp4Box) -> Result<AtomIdent<'static>, Refusal> {
    if &atom.code != b"----" {
        return Ok(AtomIdent::Fourcc(atom.code));
    }
    let children = boxes(file, atom.body, atom.end)?;
    let text = |file: &mut BufReader<File>, code: &[u8; 4]| {
        let child = children
            .iter()
            .find(|a| &a.code == code)
            .ok_or(Refusal::Unreadable)?;
        let len = child.end - child.body;
        if !(4..=65536).contains(&len) {
            return Err(Refusal::Unreadable);
        }
        file.seek(SeekFrom::Start(child.body + 4))?;
        let mut bytes = vec![0; len as usize - 4];
        file.read_exact(&mut bytes)?;
        String::from_utf8(bytes).map_err(|_| Refusal::Unreadable)
    };
    Ok(AtomIdent::Freeform {
        mean: text(file, b"mean")?.into(),
        name: text(file, b"name")?.into(),
    })
}

fn chunk_offsets(
    file: &mut BufReader<File>,
    atom: &Mp4Box,
    media: &[&Mp4Box],
) -> Result<[u8; 32], Refusal> {
    let width = if &atom.code == b"stco" { 4 } else { 8 };
    if atom.end - atom.body < 8 {
        return Err(Refusal::Unreadable);
    }
    file.seek(SeekFrom::Start(atom.body))?;
    let flags = read_array::<4>(file)?;
    let count = u32::from_be_bytes(read_array(file)?);
    if atom.end - atom.body != 8 + u64::from(count) * width {
        return Err(Refusal::Unreadable);
    }
    let mut hash = Sha256::new();
    hash.update(flags);
    hash.update(count.to_le_bytes());
    for _ in 0..count {
        let offset = if width == 4 {
            u64::from(u32::from_be_bytes(read_array(file)?))
        } else {
            u64::from_be_bytes(read_array(file)?)
        };
        let (index, mdat) = media
            .iter()
            .enumerate()
            .find(|(_, mdat)| (mdat.body..mdat.end).contains(&offset))
            .ok_or(Refusal::Unreadable)?;
        hash.update((index as u64).to_le_bytes());
        hash.update((offset - mdat.body).to_le_bytes());
    }
    Ok(hash.finalize().into())
}

#[cfg(test)]
mod tests {
    use super::*;

    const FIXTURES: [(FileType, &[u8]); 5] = [
        (FileType::Flac, include_bytes!("../tests/data/fixture.flac")),
        (FileType::Mpeg, include_bytes!("../tests/data/id3v23.mp3")),
        (FileType::Mpeg, include_bytes!("../tests/data/id3v24.mp3")),
        (FileType::Mp4, include_bytes!("../tests/data/aac.m4a")),
        (FileType::Mp4, include_bytes!("../tests/data/alac.m4a")),
    ];

    fn list(values: &[&str]) -> Vec<String> {
        values.iter().map(|value| (*value).to_owned()).collect()
    }

    fn replacement() -> Values {
        use Field::*;
        [
            (Title, "New title"),
            (Artist, "New artist"),
            (Album, "New album"),
            (AlbumArtist, "New album artist"),
            (Date, "2001"),
            (Track, "4"),
            (Disc, "2"),
            (ReleaseId, "99a4e952-aeaf-4a05-a3cb-ba3a14f96c70"),
            (ReleaseGroupId, "2d912d07-897f-44de-9f4f-4e8d4ed27a8b"),
            (RecordingId, "fb22d440-7842-4d61-9a05-de806845810b"),
            (ReleaseTrackId, "212cbca1-9208-4205-a5cf-24b78e99cb84"),
        ]
        .map(|(field, text)| (field, list(&[text])))
        .into()
    }

    fn round_trip(dir: &tempfile::TempDir, new: &Values) -> Vec<u8> {
        let source = dir.path().join("source");
        let temp = dir.path().join("new.tmp");
        let undo = dir.path().join("undo.tmp");
        let bytes = fs::read(&source).unwrap();
        let before = read_values(&source).unwrap();
        let prepared = prepare(&source, &temp, new).unwrap();
        let edited = fs::read(&temp).unwrap();
        assert_eq!(prepared.hash_before, hash_file(&source).unwrap());
        assert_eq!(prepared.hash_after, hash_file(&temp).unwrap());
        for &field in new.keys() {
            assert_eq!(prepared.original[&field], before[&field]);
        }
        prepare(&temp, &undo, &prepared.original).unwrap();
        assert_eq!(read_values(&undo).unwrap(), before);
        assert_eq!(fs::read(&temp).unwrap(), edited);
        assert_eq!(fs::read(&source).unwrap(), bytes);
        edited
    }

    #[test]
    fn retag_round_trip() {
        for (kind, fixture) in FIXTURES {
            let dir = tempfile::tempdir().unwrap();
            let source = dir.path().join("source");
            fs::write(&source, fixture).unwrap();
            let mut new = replacement();
            new.insert(Field::Artist, list(&["New artist", "Bob"]));
            if kind == FileType::Flac {
                new.insert(Field::Year, list(&["2001"]));
            }
            let edited = round_trip(&dir, &new);
            if kind == FileType::Mpeg {
                assert_eq!(edited[3], fixture[3]);
            }
        }
    }

    #[cfg(unix)]
    #[test]
    fn retag_preserves_totals_and_other_tags() {
        use lofty::ape::{ApeItem, ApeTag};
        use std::os::unix::fs::PermissionsExt;

        for (kind, fixture) in FIXTURES {
            let dir = tempfile::tempdir().unwrap();
            let source = dir.path().join("source");
            fs::write(&source, fixture).unwrap();
            if kind == FileType::Mpeg {
                let mut ape = ApeTag::new();
                let item = ApeItem::new("Custom Note".into(), ItemValue::Text("keep APE".into()));
                ape.insert(item.unwrap());
                ape.save_to_path(&source, WriteOptions::default()).unwrap();
            }
            fs::set_permissions(&source, fs::Permissions::from_mode(0o440)).unwrap();
            let new = [(Field::Track, vec![]), (Field::Disc, vec![])].into();
            let edited = round_trip(&dir, &new);
            if kind == FileType::Mpeg {
                assert!(edited.windows(8).any(|bytes| bytes == b"keep APE"));
            }
            let mode = fs::metadata(dir.path().join("new.tmp"))
                .unwrap()
                .permissions()
                .mode();
            assert_eq!(mode & 0o777, 0o440);
        }
    }

    #[test]
    fn retag_raw_edge_cases() {
        for fixture in &FIXTURES[..3] {
            for number in ["03", "3/08"] {
                let dir = tempfile::tempdir().unwrap();
                let source = dir.path().join("source");
                fs::write(&source, fixture.1).unwrap();
                let Metadata::Raw(tag, start) = read(&source).unwrap() else {
                    unreachable!()
                };
                let audio = &fixture.1[start as usize..];
                let old_number = number.split('/').next().unwrap();
                let mut new = replacement();
                new.insert(Field::Track, list(&["7"]));
                new.insert(Field::Artist, list(&["Björk", "東京"]));
                let mut file = File::create(&source).unwrap();
                match tag {
                    RawTag::Id3(mut tag) => {
                        tag.frames
                            .retain(|frame| !matches!(&frame[..4], b"TRCK" | b"APIC"));
                        tag.text(b"TRCK", number).unwrap();
                        let first_odd = tag.frames.len();
                        tag.push(b"COMM", b"\0engdescription\0comment").unwrap();
                        tag.push(b"USLT", b"\0engdescription\0lyrics").unwrap();
                        tag.push(b"TENC", b"\0encoder").unwrap();
                        tag.frames.last_mut().unwrap()[8] = 0x40;
                        tag.push(b"APIC", b"\0\0\x03\0picture").unwrap();
                        tag.push(b"COMM", b"\xff").unwrap();
                        if tag.version == 3 {
                            tag.text(b"TIME", "1706").unwrap();
                        }
                        tag.write(&mut file).unwrap();
                        let mut damaged = audio[..audio.len() - 150].to_vec();
                        damaged.splice(208..208, *b"stray");
                        damaged.extend(b"trailing junk");
                        file.write_all(&damaged).unwrap();
                        let before = read_values(&source).unwrap();
                        assert_eq!(before[&Field::Track], list(&[old_number]));
                        if tag.version == 3 {
                            assert_eq!(before[&Field::Date], list(&["1991-09-24T17:06"]));
                        }
                        let edited = round_trip(&dir, &new);
                        assert_eq!(edited[3], tag.version);
                        assert!(edited.ends_with(&damaged));
                        if tag.version == 3 {
                            let restored = fs::read(dir.path().join("undo.tmp")).unwrap();
                            for frame in tag
                                .frames
                                .iter()
                                .filter(|frame| matches!(&frame[..4], b"TYER" | b"TDAT" | b"TIME"))
                            {
                                assert!(restored.windows(frame.len()).any(|bytes| bytes == frame));
                            }
                        }
                        for frame in &tag.frames[first_odd..first_odd + 5] {
                            assert!(edited.windows(frame.len()).any(|bytes| bytes == frame));
                        }
                        if number == "3/08" {
                            assert!(edited.windows(4).any(|bytes| bytes == b"7/08"));
                        }
                    }
                    RawTag::Flac(_, mut tag) => {
                        let FlacBlock::Comments(comments) = &mut tag.0[1] else {
                            unreachable!()
                        };
                        comments
                            .items
                            .retain(|item| !item.starts_with(b"TRACKNUMBER="));
                        let untouched = ["bAnD=", "ALBUMARTIST=", "lower=first", "LOWER=second"];
                        comments
                            .items
                            .extend(untouched.map(|text| text.as_bytes().to_vec()));
                        comments
                            .items
                            .push(format!("trackNUMBER={number}").into_bytes());
                        let prefix = &FIXTURES[1].1[..269];
                        file.write_all(prefix).unwrap();
                        tag.write(&mut file).unwrap();
                        file.write_all(&audio[..27]).unwrap();
                        assert_eq!(
                            read_values(&source).unwrap()[&Field::Track],
                            list(&[old_number])
                        );
                        new.remove(&Field::AlbumArtist);
                        let edited = round_trip(&dir, &new);
                        assert!(edited.starts_with(prefix));
                        assert!(edited.ends_with(&audio[..27]));
                        let Metadata::Raw(RawTag::Flac(_, actual), _) =
                            read(&dir.path().join("new.tmp")).unwrap()
                        else {
                            unreachable!()
                        };
                        let FlacBlock::Comments(actual) = &actual.0[1] else {
                            unreachable!()
                        };
                        assert!(actual.items.windows(4).any(|items| {
                            items
                                .iter()
                                .map(Vec::as_slice)
                                .eq(untouched.map(str::as_bytes))
                        }));
                        let FlacBlock::Comments(original) = &tag.0[1] else {
                            unreachable!()
                        };
                        assert_eq!(actual.vendor, original.vendor);
                        if number == "3/08" {
                            assert!(actual.items.iter().any(|item| item == b"TRACKTOTAL=08"));
                        }
                    }
                }
            }
        }
    }

    #[test]
    fn retag_odd_legacy_dates() {
        let mut tag = Id3Tag {
            version: 3,
            frames: Vec::new(),
        };
        for (id, text) in [(b"TYER", "1992"), (b"TDRC", "1992"), (b"TIME", "")] {
            tag.text(id, text).unwrap();
        }
        assert_eq!(tag.values()[&Field::Date], ["1992"]);
        let new = Values::from([(Field::Date, list(&["1971"]))]);
        let edited = tag.edited(&new).unwrap();
        assert_eq!(edited.values()[&Field::Date], ["1971"]);
        let old = Values::from([(Field::Date, list(&["1992"]))]);
        assert_eq!(edited.edited(&old).unwrap().values(), tag.values());

        tag.text(b"TDRC", "1999").unwrap();
        assert!(tag.edited(&new).is_err());
    }

    #[test]
    fn retag_riff_mp3() {
        let dir = tempfile::tempdir().unwrap();
        let audio = &FIXTURES[1].1[269..FIXTURES[1].1.len() - 128];
        let mut wave = b"RIFF".to_vec();
        wave.extend((36 + audio.len() as u32).to_le_bytes());
        wave.extend(b"WAVEfmt \x10\0\0\0\x55\0\x01\0\x44\xac\0\0\x40\x1f\0\0\x01\0\0\0data");
        wave.extend((audio.len() as u32).to_le_bytes());
        wave.extend(audio);
        fs::write(dir.path().join("source"), &wave).unwrap();
        assert!(round_trip(&dir, &replacement()).ends_with(&wave));
    }

    #[test]
    fn retag_mp4_empty_atoms() {
        use lofty::mp4::{Atom, AtomData};

        let dir = tempfile::tempdir().unwrap();
        let source = dir.path().join("source");
        fs::write(&source, FIXTURES[3].1).unwrap();
        let mut tag = read_mp4(&source).unwrap().remove_ilst().unwrap();
        for code in [*b"sonm", *b"\xa9nam"] {
            tag.insert(Atom::new(
                AtomIdent::Fourcc(code),
                AtomData::UTF8(String::new()),
            ));
        }
        for (name, value) in [("custom_empty", ""), ("custom_note", "keep this")] {
            tag.insert(Atom::new(
                AtomIdent::Freeform {
                    mean: "com.apple.iTunes".into(),
                    name: name.into(),
                },
                AtomData::UTF8(value.into()),
            ));
        }
        tag.save_to_path(&source, WriteOptions::default()).unwrap();
        let bytes = fs::read(&source).unwrap();
        assert!(bytes.windows(12).any(|bytes| bytes == b"custom_empty"));
        assert!(bytes.windows(4).any(|bytes| bytes == b"sonm"));
        let mut new = replacement();
        new.insert(Field::Track, list(&["03"]));
        new.insert(Field::AlbumArtist, list(&[""]));
        let edited = round_trip(&dir, &new);
        assert!(edited.windows(9).any(|bytes| bytes == b"keep this"));
        assert!(!edited.windows(12).any(|bytes| bytes == b"custom_empty"));
    }

    #[test]
    fn retag_untagged_audio() {
        for (kind, fixture) in FIXTURES {
            let dir = tempfile::tempdir().unwrap();
            let source = dir.path().join(match kind {
                FileType::Flac => "source.flac",
                FileType::Mpeg => "source.mp3",
                _ => "source.m4a",
            });
            fs::write(&source, fixture).unwrap();
            kind.primary_tag_type()
                .remove_from_path(&source, WriteOptions::default())
                .unwrap();
            if kind == FileType::Mpeg {
                TagType::Id3v1
                    .remove_from_path(&source, WriteOptions::default())
                    .unwrap();
            }
            assert!(read_values(&source).unwrap().values().all(Vec::is_empty));
            fs::rename(source, dir.path().join("source")).unwrap();
            round_trip(&dir, &replacement());
        }
    }

    #[test]
    fn retag_refusals() {
        let dir = tempfile::tempdir().unwrap();
        let source = dir.path().join("source.mp3");
        let temp = dir.path().join("new.tmp");
        let new = replacement();
        let mdta = &include_bytes!("../tests/data/mdta.m4a")[..];
        let mut direct_meta = mdta.to_vec();
        fs::write(&source, mdta).unwrap();
        let mut reader = BufReader::new(File::open(&source).unwrap());
        let roots = boxes(&mut reader, 0, mdta.len() as u64).unwrap();
        let movie = roots.iter().find(|atom| &atom.code == b"moov").unwrap();
        let children = boxes(&mut reader, movie.body, movie.end).unwrap();
        let udta = children.iter().find(|atom| &atom.code == b"udta").unwrap();
        let movie_size = (movie.end - movie.body) as u32;
        // Remove the udta header so the same mdta handler is now at moov/meta.
        direct_meta[movie.body as usize - 8..movie.body as usize - 4]
            .copy_from_slice(&movie_size.to_be_bytes());
        direct_meta.drain(udta.body as usize - 8..udta.body as usize);
        drop(reader);
        let refuse = |fixture: &[u8], new: &Values, expected: Refusal| {
            fs::write(&source, fixture).unwrap();
            let error = prepare(&source, &temp, new).unwrap_err();
            assert_eq!(
                std::mem::discriminant(&error),
                std::mem::discriminant(&expected),
                "{error:?}"
            );
            assert_eq!(fs::read(&source).unwrap(), fixture);
            assert!(!temp.exists());
        };
        for (fixture, expected) in [
            (mdta, Refusal::UnsupportedMp4Metadata),
            (&direct_meta, Refusal::UnsupportedMp4Metadata),
            (
                &include_bytes!("../tests/data/unsupported.wav")[..],
                Refusal::UnsupportedFormat,
            ),
            (
                &FIXTURES[3].1[..FIXTURES[3].1.len() / 2],
                Refusal::Unreadable,
            ),
            (&FIXTURES[2].1[..30], Refusal::Unreadable),
            (&FIXTURES[0].1[..30], Refusal::Unreadable),
            (&b"garbage"[..], Refusal::Unreadable),
        ] {
            refuse(fixture, &new, expected);
        }
        let fixture = FIXTURES[1].1;
        for (index, byte) in [(3, 2), (5, 0x40), (5, 0x80)] {
            let mut flagged = fixture.to_vec();
            flagged[index] = byte;
            refuse(&flagged, &new, Refusal::UnsupportedTag);
        }
        refuse(
            fixture,
            &[(Field::Year, list(&["2000"]))].into(),
            Refusal::Write,
        );
        refuse(
            fixture,
            &[(Field::RecordingId, list(&["first", "second"]))].into(),
            Refusal::Verification,
        );

        fs::write(&temp, b"existing").unwrap();
        assert!(
            matches!(prepare(&source, &temp, &new), Err(Refusal::Io(error)) if error.kind() == io::ErrorKind::AlreadyExists)
        );
        assert_eq!(fs::read(&temp).unwrap(), b"existing");
        assert_eq!(fs::read(&source).unwrap(), fixture);

        TagType::Id3v2
            .remove_from_path(&source, WriteOptions::default())
            .unwrap();
        let bytes = fs::read(&source).unwrap();
        let another = dir.path().join("other.tmp");
        assert!(matches!(
            prepare(&source, &another, &new),
            Err(Refusal::UnsupportedTag)
        ));
        assert!(!another.exists());
        assert_eq!(fs::read(&source).unwrap(), bytes);
    }

    #[test]
    fn retag_changes() {
        let release = Release {
            id: "release-id".into(),
            group_id: "group-id".into(),
            title: "Album".into(),
            artist: "Album artist".into(),
            year: Some(2001),
            date: Some("2001-08-03".into()),
            original_year: Some(1991),
            country: None,
            format: None,
            various_artists: false,
            tracks: Vec::new(),
        };
        let track = Track {
            recording_id: "recording-id".into(),
            release_track_id: "release-track-id".into(),
            title: "Title".into(),
            artist: "Artist".into(),
            duration: None,
            index: 0,
            disc: 1,
            number: 3,
        };
        let mut old = changes(&Values::new(), &release, &track);
        assert_eq!(old.len(), Field::MAPPING.len() - 1);
        assert_eq!(old[&Field::Date], list(&["1991"]));
        old.insert(Field::Date, list(&["1991-09-24"]));
        old.insert(Field::Track, list(&["03/12"]));
        old.insert(Field::Disc, list(&["01/2"]));
        assert!(changes(&old, &release, &track).is_empty());
        old.insert(Field::Artist, list(&["Artist", "Other"]));
        old.insert(Field::Date, list(&["1991-09-24", "1991"]));
        old.insert(Field::Track, list(&["3", "3"]));
        assert_eq!(
            changes(&old, &release, &track),
            [
                (Field::Artist, list(&["Artist"])),
                (Field::Date, list(&["1991"])),
                (Field::Track, list(&["3"])),
            ]
            .into()
        );

        let mut newer = release.clone();
        newer.original_year = None;
        old.insert(Field::Year, list(&["1991"]));
        let changed = changes(&old, &newer, &track);
        assert_eq!(changed[&Field::Date], list(&["2001"]));
        assert_eq!(changed[&Field::Year], list(&["2001"]));
        old.remove(&Field::Year);
        assert!(!changes(&old, &newer, &track).contains_key(&Field::Year));

        let mut empty = track.clone();
        empty.artist = " ".into();
        empty.recording_id.clear();
        empty.number = 0;
        newer.year = None;
        assert!(changes(&old, &newer, &empty).is_empty());
    }
}
