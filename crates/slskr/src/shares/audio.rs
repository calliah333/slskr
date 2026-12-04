//! Read only audio properties needed by Soulseek, without loading tags or pictures.

use std::{
    io::{BufReader, Read, Seek, SeekFrom},
    path::Path,
};

use cap_fs_ext::{FollowSymlinks, OpenOptionsFollowExt};
use cap_std::fs::{Dir, OpenOptions};
use lofty::{
    config::ParseOptions,
    file::{AudioFile, FileType},
    probe::Probe,
};

use super::{Attribute, AttributeType, NamedAttribute};

/// The audio format whose properties are read for files with this lowercase
/// extension; `None` for files that are not read.
pub(super) fn file_type(extension: &str) -> Option<FileType> {
    Some(match extension {
        "aac" => FileType::Aac,
        "aiff" => FileType::Aiff,
        "ape" => FileType::Ape,
        "flac" => FileType::Flac,
        "aax" | "m4a" | "m4b" | "m4p" | "m4v" | "mp4" => FileType::Mp4,
        "mp3" => FileType::Mpeg,
        "mpc" | "mpp" => FileType::Mpc,
        "ogg" | "oga" => FileType::Vorbis,
        "wav" => FileType::Wav,
        "wv" => FileType::WavPack,
        _ => return None,
    })
}

/// Reads the properties of `path` inside the share `root`, opened as
/// `directory`, without following symlinks. `None` when the file could not be
/// opened; empty when its header could not be parsed.
pub(super) fn read(
    directory: &Dir,
    root: &Path,
    path: &Path,
    kind: FileType,
) -> Option<Vec<Attribute>> {
    let relative = path.strip_prefix(root).ok()?;
    let mut options = OpenOptions::new();
    options.read(true).follow(FollowSymlinks::No);
    let file = directory.open_with(relative, &options).ok()?;
    if !file.metadata().ok()?.is_file() {
        return None;
    }
    Some(read_properties(BufReader::new(file), kind).unwrap_or_default())
}

fn read_properties(mut reader: impl Read + Seek, kind: FileType) -> Option<Vec<Attribute>> {
    if kind == FileType::Flac
        && let Some(attributes) = flac_stream_info(&mut reader)
    {
        return Some(attributes);
    }
    reader.seek(SeekFrom::Start(0)).ok()?;
    let options = ParseOptions::new().read_tags(false).read_cover_art(false);
    let probe = Probe::with_file_type(&mut reader, kind).options(options);
    // Ogg extensions can contain Vorbis, Opus or Speex.
    let tagged = if kind == FileType::Vorbis {
        probe.guess_file_type().ok()?
    } else {
        probe
    }
    .read()
    .ok()?;
    let properties = tagged.properties();
    let length = u32::try_from(properties.duration().as_secs()).ok();
    Some(
        if let Some(depth) = properties.bit_depth().filter(|depth| *depth > 0) {
            attributes([
                (NamedAttribute::Length, length),
                (
                    NamedAttribute::SampleRate,
                    properties.sample_rate().filter(|rate| *rate > 0),
                ),
                (NamedAttribute::BitDepth, Some(u32::from(depth))),
            ])
        } else {
            let bitrate = properties.audio_bitrate().filter(|rate| *rate > 0);
            let vbr = match kind {
                FileType::Mpeg => mpeg_vbr(&mut reader),
                FileType::Aac => adts_vbr(&mut reader),
                _ => None,
            };
            attributes([
                (NamedAttribute::BitRate, bitrate),
                (NamedAttribute::Length, length),
                (NamedAttribute::VariableBitRate, vbr.map(u32::from)),
            ])
        },
    )
}

/// The attributes with a value, in wire order.
fn attributes<const N: usize>(values: [(NamedAttribute, Option<u32>); N]) -> Vec<Attribute> {
    values
        .into_iter()
        .filter_map(|(kind, value)| {
            Some(Attribute {
                kind: AttributeType::Named(kind),
                value: i32::try_from(value?).ok()?,
            })
        })
        .collect()
}

/// Lossless properties from the STREAMINFO block that starts a FLAC file, as
/// lofty reports them. One read: lofty also walks the remaining metadata
/// blocks, seeking past embedded pictures, which costs disk seeks per file.
/// `None` when the file does not start with it, such as behind an ID3v2 tag.
fn flac_stream_info(reader: &mut impl Read) -> Option<Vec<Attribute>> {
    let mut header = [0; 42];
    reader.read_exact(&mut header).ok()?;
    // "fLaC", then a STREAMINFO block header: type 0, 34 bytes long.
    if &header[..4] != b"fLaC" || header[4] & 0x7f != 0 || header[5..8] != [0, 0, 34] {
        return None;
    }
    let info = &header[8..];
    let sample_rate =
        u32::from(info[10]) << 12 | u32::from(info[11]) << 4 | u32::from(info[12]) >> 4;
    let bit_depth = ((info[12] & 1) << 4 | info[13] >> 4) + 1;
    let samples = u64::from(info[13] & 0x0f) << 32
        | u64::from(u32::from_be_bytes(info[14..18].try_into().ok()?));
    let seconds = samples.checked_div(u64::from(sample_rate)).unwrap_or(0);
    Some(attributes([
        (NamedAttribute::Length, u32::try_from(seconds).ok()),
        (
            NamedAttribute::SampleRate,
            Some(sample_rate).filter(|rate| *rate > 0),
        ),
        (NamedAttribute::BitDepth, Some(u32::from(bit_depth))),
    ]))
}

fn audio_start(reader: &mut (impl Read + Seek)) -> Option<u64> {
    reader.seek(SeekFrom::Start(0)).ok()?;
    let mut id3 = [0; 10];
    reader.read_exact(&mut id3).ok()?;
    if &id3[..3] != b"ID3" {
        return Some(0);
    }
    if id3[6..].iter().any(|byte| byte & 0x80 != 0) {
        return None;
    }
    let body = id3[6..]
        .iter()
        .fold(0u64, |value, byte| (value << 7) | u64::from(*byte));
    let footer = if id3[3] == 4 && id3[5] & 0x10 != 0 {
        10
    } else {
        0
    };
    Some(10 + body + footer)
}

fn mpeg_vbr(reader: &mut (impl Read + Seek)) -> Option<bool> {
    let start = audio_start(reader)?;
    reader.seek(SeekFrom::Start(start)).ok()?;
    let mut header = [0; 4];
    reader.read_exact(&mut header).ok()?;
    // Only a Layer III frame has this side-information layout.
    let version = (header[1] >> 3) & 3;
    if header[0] != 0xff
        || header[1] & 0xe6 != 0xe2
        || version == 1
        || matches!(header[2] >> 4, 0 | 15)
        || header[2] & 0x0c == 0x0c
    {
        return None;
    }
    let mono = header[3] >> 6 == 3;
    let side_info = match (version == 3, mono) {
        (true, true) | (false, false) => 17,
        (true, false) => 32,
        (false, true) => 9,
    };
    let crc = if header[1] & 1 == 0 { 2 } else { 0 };
    let mut marker = [0; 16];
    reader
        .seek(SeekFrom::Start(start + 4 + crc + side_info))
        .ok()?;
    reader.read_exact(&mut marker).ok()?;
    if matches!(&marker[..4], b"Xing" | b"Info") {
        // The total byte count follows the optional frame count.
        let flags = u32::from_be_bytes(marker[4..8].try_into().ok()?);
        let size_offset = if flags & 1 == 1 { 12 } else { 8 };
        return (flags & 2 != 0 && marker[size_offset..size_offset + 4] != [0; 4])
            .then_some(&marker[..4] == b"Xing");
    }
    reader.seek(SeekFrom::Start(start + 36)).ok()?;
    reader.read_exact(&mut marker).ok()?;
    (&marker[..6] == b"VBRI\x00\x01" && marker[10..14] != [0; 4]).then_some(true)
}

fn adts_vbr(reader: &mut (impl Read + Seek)) -> Option<bool> {
    let start = audio_start(reader)?;
    reader.seek(SeekFrom::Start(start)).ok()?;
    let mut header = [0; 7];
    reader.read_exact(&mut header).ok()?;
    if header[0] != 0xff || header[1] & 0xf6 != 0xf0 {
        return None;
    }
    // ADTS uses the all-ones buffer fullness sentinel for variable bitrate.
    let fullness = (u16::from_be_bytes([header[5], header[6]]) >> 2) & 0x7ff;
    Some(fullness == 0x7ff)
}

/// One second of 8 kHz mono 16-bit silence.
#[cfg(test)]
pub(super) fn wav() -> Vec<u8> {
    let mut wav = Vec::from(*b"RIFF\0\0\0\0WAVEfmt \x10\0\0\0\x01\0\x01\0");
    wav.extend(8_000u32.to_le_bytes());
    wav.extend(16_000u32.to_le_bytes());
    wav.extend([2, 0, 16, 0]);
    wav.extend(b"data");
    wav.extend(16_000u32.to_le_bytes());
    wav.resize(wav.len() + 16_000, 0);
    let riff_size = (wav.len() as u32 - 8).to_le_bytes();
    wav[4..8].copy_from_slice(&riff_size);
    wav
}

#[cfg(test)]
mod tests {
    use super::*;
    use soulseek::FileAttributeType::{BitDepth, Duration, SampleRate};
    use std::io::Cursor;

    #[test]
    fn lossless_audio_attributes_follow_wire_order() {
        let attributes = read_properties(Cursor::new(wav()), FileType::Wav).unwrap();
        assert_eq!(
            attributes
                .iter()
                .map(|a| (a.wire().kind, a.value))
                .collect::<Vec<_>>(),
            [(Duration, 1), (SampleRate, 8_000), (BitDepth, 16)]
        );
        assert!(read_properties(Cursor::new(b"not a WAV file"), FileType::Wav).is_none());
    }

    #[test]
    fn flac_stream_info_matches_lofty() {
        let mut flac = Vec::from(*b"fLaC\x80\0\0\x22");
        // Block sizes, unknown frame sizes, then 44.1 kHz, stereo, 24 bits,
        // 2,000,000 samples and an empty MD5.
        flac.extend([0x10, 0, 0x10, 0, 0, 0, 0, 0, 0, 0]);
        flac.extend([0x0a, 0xc4, 0x43, 0x70, 0x00, 0x1e, 0x84, 0x80]);
        flac.extend([0; 16]);
        flac.extend([0; 64]);
        let lofty = Probe::with_file_type(Cursor::new(&flac), FileType::Flac)
            .read()
            .unwrap();
        let properties = lofty.properties();
        let expected = attributes([
            (
                NamedAttribute::Length,
                Some(properties.duration().as_secs() as u32),
            ),
            (NamedAttribute::SampleRate, properties.sample_rate()),
            (
                NamedAttribute::BitDepth,
                properties.bit_depth().map(u32::from),
            ),
        ]);
        assert_eq!(
            expected.iter().map(|a| a.value).collect::<Vec<_>>(),
            [45, 44_100, 24]
        );
        assert_eq!(flac_stream_info(&mut Cursor::new(&flac)), Some(expected));
        // Behind an ID3v2 tag, lofty finds the stream.
        let mut tagged = Vec::from(*b"ID3\x04\0\0\0\0\0\0");
        tagged.extend(&flac);
        assert_eq!(flac_stream_info(&mut Cursor::new(&tagged)), None);
        assert_eq!(
            read_properties(Cursor::new(tagged), FileType::Flac)
                .unwrap()
                .len(),
            3
        );
    }

    #[test]
    fn mpeg_vbr_is_only_reported_with_a_valid_marker() {
        let mut frame = [0; 64];
        frame[..4].copy_from_slice(&[0xff, 0xfb, 0x90, 0]);
        assert_eq!(mpeg_vbr(&mut Cursor::new(frame)), None);
        frame[36..52].copy_from_slice(b"Xing\0\0\0\x03\0\0\0\x02\0\0\x40\0");
        assert_eq!(mpeg_vbr(&mut Cursor::new(frame)), Some(true));
        frame[36..40].copy_from_slice(b"Info");
        assert_eq!(mpeg_vbr(&mut Cursor::new(frame)), Some(false));
    }
}
