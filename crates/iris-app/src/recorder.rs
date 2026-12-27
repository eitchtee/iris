//! Screenshots, and recordings of a session's video as it comes from the host, without encoding it
//! again.

use std::fs::{self, File};
use std::io::{self, ErrorKind, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Instant;

use image::codecs::png::PngEncoder;
use image::{ExtendedColorType, ImageEncoder, RgbaImage};
use iris_decode::h264::{self, PictureFormat};
use iris_decode::hevc::{self, SpsInfo};
use iris_proto::frame::BinaryFrame;
use iris_proto::protocol::VideoCodec;

/// Units per second of the times in a recording, as is usual for video.
const TIMESCALE: u32 = 90_000;
/// Of the first box in the file.
const FTYP_LEN: u64 = 28;
/// Of the box around the samples, which has a 64-bit size.
const MDAT_HEADER_LEN: u64 = 16;

/// Shows a file in the system's file manager, selected where that can be asked for.
pub fn reveal(path: &Path) {
    let mut command = reveal_command(path);
    // Waits for it, because on Unix it would stay a zombie otherwise. The path shows even if it fails.
    std::thread::spawn(move || command.status());
}

#[cfg(windows)]
fn reveal_command(path: &Path) -> Command {
    use std::os::windows::process::CommandExt;

    let mut command = Command::new("explorer");
    // Explorer wants quotes only around the path, not the whole argument.
    command.raw_arg(format!("/select,\"{}\"", path.display()));
    command
}

#[cfg(target_os = "macos")]
fn reveal_command(path: &Path) -> Command {
    let mut command = Command::new("open");
    command.arg("-R").arg(path);
    command
}

#[cfg(not(any(windows, target_os = "macos")))]
fn reveal_command(path: &Path) -> Command {
    let mut command = Command::new("xdg-open");
    command.arg(path.parent().unwrap_or(path));
    command
}

pub fn screenshot_folder() -> Result<PathBuf, String> {
    capture_folder(dirs::picture_dir())
}

pub fn recording_folder() -> Result<PathBuf, String> {
    capture_folder(dirs::video_dir())
}

fn capture_folder(media: Option<PathBuf>) -> Result<PathBuf, String> {
    media
        .or_else(dirs::desktop_dir)
        .or_else(dirs::home_dir)
        .map(|folder| folder.join("Iris"))
        .ok_or_else(|| "There is no folder to save to".into())
}

/// A new file in `folder`, named after the time.
fn create(folder: &Path, extension: &str) -> io::Result<(File, PathBuf)> {
    fs::create_dir_all(folder)?;
    let stem = jiff::Zoned::now()
        .strftime("Iris-%Y%m%d-%H%M%S")
        .to_string();
    let mut path = folder.join(format!("{stem}.{extension}"));
    let mut number = 1;
    loop {
        match File::create_new(&path) {
            Ok(file) => return Ok((file, path)),
            Err(error) if error.kind() == ErrorKind::AlreadyExists => {
                number += 1;
                path = folder.join(format!("{stem}-{number}.{extension}"));
            }
            Err(error) => return Err(error),
        }
    }
}

pub fn save_screenshot(picture: &RgbaImage, folder: &Path) -> Result<PathBuf, String> {
    let (file, path) = create(folder, "png").map_err(|error| error.to_string())?;
    PngEncoder::new(file)
        .write_image(
            picture,
            picture.width(),
            picture.height(),
            ExtendedColorType::Rgba8,
        )
        .map_err(|error| {
            let _ = fs::remove_file(&path);
            error.to_string()
        })?;
    Ok(path)
}

/// Set while recording. The decoding thread adds the video, and the UI starts and stops it.
pub type SharedRecording = Arc<Mutex<Option<Recording>>>;

pub fn lock(recording: &SharedRecording) -> MutexGuard<'_, Option<Recording>> {
    recording.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Begins at the first keyframe. An MP4 track has one format, so when the codec or the picture
/// changes, another file begins.
pub struct Recording {
    folder: PathBuf,
    segment: Option<Segment>,
}

impl Recording {
    pub fn new(folder: PathBuf) -> Self {
        let segment = None;
        Self { folder, segment }
    }

    /// Takes every [`BinaryFrame::Video`] in order. Returns the file that this frame ended, if any.
    pub fn push(&mut self, frame: &BinaryFrame) -> io::Result<Option<PathBuf>> {
        let BinaryFrame::Video {
            keyframe,
            codec,
            timestamp_us,
            display_gen,
            data,
        } = frame
        else {
            return Ok(None);
        };
        let mut ended = None;
        if *keyframe {
            let format = Format::of(*codec, data).ok_or_else(|| {
                io::Error::new(ErrorKind::InvalidData, "this video cannot be recorded")
            })?;
            if self.segment.as_ref().is_none_or(|s| s.format != format) {
                if let Some(segment) = self.segment.take() {
                    ended = Some(segment.finish()?);
                }
                self.segment = Some(Segment::create(&self.folder, format)?);
            }
        }
        if let Some(segment) = &mut self.segment {
            let sample = match codec {
                VideoCodec::Hevc => hevc::annex_b_to_hvcc(data),
                _ => h264::annex_b_to_avcc(data),
            };
            segment.write(&sample, *keyframe, *timestamp_us, *display_gen)?;
        }
        Ok(ended)
    }

    /// `None` if there was no keyframe to begin with.
    pub fn finish(self) -> Option<io::Result<PathBuf>> {
        self.segment.map(Segment::finish)
    }
}

/// What a player has to know before the first picture.
#[derive(PartialEq)]
struct Format {
    width: u16,
    height: u16,
    /// The `avc1` or `hvc1` box, with the parameter sets.
    sample_entry: Vec<u8>,
}

impl Format {
    /// `None` if the keyframe lacks parameter sets, or they are of a kind that hosts don't send.
    fn of(codec: VideoCodec, keyframe: &[u8]) -> Option<Self> {
        let (kind, picture, config) = match codec {
            VideoCodec::H264 => {
                let (sps, pps) = h264::extract_sps_pps(keyframe)?;
                let picture = h264::picture_format(sps)?;
                (b"avc1", picture, avcc(sps, pps, &picture)?)
            }
            VideoCodec::Hevc => {
                let sets = hevc::extract_vps_sps_pps(keyframe)?;
                let info = hevc::sps_info(sets[1])?;
                (b"hvc1", info.picture, hvcc(sets, &info)?)
            }
            VideoCodec::Av1 => return None,
        };
        let width = u16::try_from(picture.width).ok()?;
        let height = u16::try_from(picture.height).ok()?;
        let sample_entry = atom(
            kind,
            &[
                &[0, 0, 0, 0, 0, 0, 0, 1], // the first data reference
                &[0; 16],
                &width.to_be_bytes(),
                &height.to_be_bytes(),
                &[0, 0x48, 0, 0, 0, 0x48, 0, 0], // 72 dpi
                &[0; 4],
                &[0, 1],              // one picture per sample
                &[0; 32],             // name of the encoder
                &[0, 24, 0xff, 0xff], // colour without alpha
                &config,
            ],
        );
        Some(Self {
            width,
            height,
            sample_entry,
        })
    }
}

fn avcc(sps: &[u8], pps: &[u8], picture: &PictureFormat) -> Option<Vec<u8>> {
    let &[_, profile, compatibility, level, ..] = sps else {
        return None;
    };
    let sps_len = u16::try_from(sps.len()).ok()?.to_be_bytes();
    let pps_len = u16::try_from(pps.len()).ok()?.to_be_bytes();
    // Lengths of 4 bytes, then one SPS and one PPS.
    let head = [1, profile, compatibility, level, 0xff, 0xe1];
    let depth = [
        0xfc | picture.chroma_format,
        0xf8 | picture.extra_luma_bits,
        0xf8 | picture.extra_chroma_bits,
        0,
    ];
    // Only the high profiles have it.
    let depth = match profile {
        66 | 77 | 88 => &[][..],
        _ => &depth,
    };
    let parts = [&head[..], &sps_len, sps, &[1], &pps_len, pps, depth];
    Some(atom(b"avcC", &parts))
}

fn hvcc(sets: [&[u8]; 3], info: &SpsInfo) -> Option<Vec<u8>> {
    let mut arrays = Vec::new();
    for (unit_type, set) in (32..).zip(sets) {
        // All of them are here, and there is one of each.
        arrays.extend([0x80 | unit_type, 0, 1]);
        arrays.extend(u16::try_from(set.len()).ok()?.to_be_bytes());
        arrays.extend(set);
    }
    let tail = [
        0xf0, // no limits on slices are known
        0,
        0xfc, // nor on parallel decoding
        0xfc | info.picture.chroma_format,
        0xf8 | info.picture.extra_luma_bits,
        0xf8 | info.picture.extra_chroma_bits,
        0, // no constant frame rate
        0,
        // Lengths of 4 bytes.
        info.temporal_layers << 3 | u8::from(info.temporal_nesting) << 2 | 3,
        sets.len() as u8,
    ];
    let parts = [&[1][..], &info.profile_tier_level, &tail, &arrays];
    Some(atom(b"hvcC", &parts))
}

struct Sample {
    len: u32,
    keyframe: bool,
    /// In [`TIMESCALE`], from the start of the file.
    time: u64,
}

/// One file. It can only be played once it is finished.
struct Segment {
    file: File,
    path: PathBuf,
    format: Format,
    samples: Vec<Sample>,
    /// Where the next sample goes.
    end: u64,
    /// Since the first picture, at the last one.
    clock_us: u64,
    /// The host's time and generation of the last picture, and when it came.
    last: Option<(u64, u32, Instant)>,
}

impl Segment {
    fn create(folder: &Path, format: Format) -> io::Result<Self> {
        let (mut file, path) = create(folder, "mp4")?;
        let brands = [&b"isom"[..], &512u32.to_be_bytes(), b"isomiso2mp41"];
        file.write_all(&atom(b"ftyp", &brands))?;
        // 1 stands for the 64-bit size that follows, which `finish` fills in.
        file.write_all(&[0, 0, 0, 1])?;
        file.write_all(b"mdat")?;
        file.write_all(&[0; 8])?;
        Ok(Self {
            file,
            path,
            format,
            samples: Vec::new(),
            end: FTYP_LEN + MDAT_HEADER_LEN,
            clock_us: 0,
            last: None,
        })
    }

    fn write(
        &mut self,
        sample: &[u8],
        keyframe: bool,
        timestamp_us: u64,
        display_gen: u32,
    ) -> io::Result<()> {
        if sample.is_empty() {
            return Ok(());
        }
        let len = u32::try_from(sample.len()).map_err(io::Error::other)?;
        self.file.write_all(sample)?;
        self.end += u64::from(len);
        if let Some((last_us, last_gen, came)) = self.last {
            // Every generation has a clock of its own.
            let step = timestamp_us
                .checked_sub(last_us)
                .filter(|_| display_gen == last_gen)
                .unwrap_or_else(|| came.elapsed().as_micros() as u64);
            self.clock_us += step;
        }
        self.last = Some((timestamp_us, display_gen, Instant::now()));
        let time = self.time_after_last(self.clock_us);
        self.samples.push(Sample {
            len,
            keyframe,
            time,
        });
        Ok(())
    }

    /// `clock_us` in [`TIMESCALE`]. No picture lasts no time at all.
    fn time_after_last(&self, clock_us: u64) -> u64 {
        let earliest = self.samples.last().map_or(0, |last| last.time + 1);
        (clock_us * u64::from(TIMESCALE) / 1_000_000).max(earliest)
    }

    fn finish(mut self) -> io::Result<PathBuf> {
        // The last picture stays until now, because hosts send none while nothing changes.
        let shown = self.last.map_or(0, |(.., came)| came.elapsed().as_micros());
        let duration = self.time_after_last(self.clock_us + shown as u64);
        // Over a sample that was cut off by an error.
        self.file.seek(SeekFrom::Start(self.end))?;
        let moov = self.moov(duration);
        self.file.write_all(&moov)?;
        self.file.set_len(self.end + moov.len() as u64)?;
        self.file.seek(SeekFrom::Start(FTYP_LEN + 8))?;
        self.file.write_all(&(self.end - FTYP_LEN).to_be_bytes())?;
        self.file.sync_all()?;
        Ok(self.path)
    }

    /// Where everything is. Boxes and their fields are those of ISO/IEC 14496-12.
    fn moov(&self, duration: u64) -> Vec<u8> {
        const MATRIX: [u8; 36] = {
            let mut matrix = [0; 36];
            (matrix[1], matrix[17], matrix[32]) = (1, 1, 0x40);
            matrix
        };
        // Version 1 has 64-bit times. When it was created and changed is left out.
        let version_1 = [1, 0, 0, 0];
        let unknown = [0; 16];
        let duration = duration.to_be_bytes();
        let timescale = TIMESCALE.to_be_bytes();
        let Format { width, height, .. } = self.format;

        let mvhd = [
            &version_1[..],
            &unknown,
            &timescale,
            &duration,
            &[0, 1, 0, 0, 1, 0], // normal speed and volume
            &[0; 10],
            &MATRIX,
            &[0; 24],
            &2u32.to_be_bytes(), // the next free track
        ];
        let tkhd = [
            &[1, 0, 0, 3][..], // enabled, and part of the movie
            &unknown,
            &1u32.to_be_bytes(), // number of the track
            &[0; 4],
            &duration,
            &[0; 16],
            &MATRIX,
            &(u32::from(width) << 16).to_be_bytes(),
            &(u32::from(height) << 16).to_be_bytes(),
        ];
        let mdhd = [
            &version_1[..],
            &unknown,
            &timescale,
            &duration,
            &[0x55, 0xc4, 0, 0], // no language
        ];
        let hdlr = [&[0; 8][..], b"vide", &[0; 12], b"Iris\0"];
        let dref = [
            &[0, 0, 0, 0, 0, 0, 0, 1][..],
            &atom(b"url ", &[&[0, 0, 0, 1]]),
        ];
        let minf = [
            &atom(b"vmhd", &[&[0, 0, 0, 1], &[0; 8]])[..],
            &atom(b"dinf", &[&atom(b"dref", &dref)]),
            &self.stbl(u64::from_be_bytes(duration)),
        ];
        let mdia = [
            &atom(b"mdhd", &mdhd)[..],
            &atom(b"hdlr", &hdlr),
            &atom(b"minf", &minf),
        ];
        let trak = [&atom(b"tkhd", &tkhd)[..], &atom(b"mdia", &mdia)];
        atom(b"moov", &[&atom(b"mvhd", &mvhd), &atom(b"trak", &trak)])
    }

    fn stbl(&self, duration: u64) -> Vec<u8> {
        // Runs of samples that last equally long.
        let mut durations: Vec<(u64, u32)> = Vec::new();
        let ends = self.samples.iter().skip(1).map(|next| next.time);
        for (sample, end) in self.samples.iter().zip(ends.chain([duration])) {
            // shortcut: a picture that stays for more than 13 hours is cut to that.
            let lasts = u32::try_from(end - sample.time).unwrap_or(u32::MAX);
            match durations.last_mut() {
                Some((count, same)) if *same == lasts => *count += 1,
                _ => durations.push((1, lasts)),
            }
        }
        let keyframes = (1u32..).zip(&self.samples);
        let keyframes = keyframes.filter(|(_, sample)| sample.keyframe);
        let count = (self.samples.len() as u32).to_be_bytes();
        let sizes = self.samples.iter().flat_map(|s| s.len.to_be_bytes());
        // Each sample is a chunk of its own.
        let mut next = FTYP_LEN + MDAT_HEADER_LEN;
        let offsets = self.samples.iter().map(|sample| {
            let offset = next;
            next += u64::from(sample.len);
            offset.to_be_bytes()
        });
        let parts = [
            &atom(
                b"stsd",
                &[&[0, 0, 0, 0, 0, 0, 0, 1], &self.format.sample_entry],
            )[..],
            &table(
                b"stts",
                durations
                    .iter()
                    .map(|(count, lasts)| (count << 32 | u64::from(*lasts)).to_be_bytes()),
            ),
            &table(b"stss", keyframes.map(|(number, _)| number.to_be_bytes())),
            &table(b"stsc", [[0, 0, 0, 1, 0, 0, 0, 1, 0, 0, 0, 1]]),
            &atom(b"stsz", &[&[0; 8], &count, &sizes.collect::<Vec<_>>()]),
            &table(b"co64", offsets),
        ];
        atom(b"stbl", &parts)
    }
}

/// A box, as the standard calls it.
fn atom(kind: &[u8; 4], parts: &[&[u8]]) -> Vec<u8> {
    let len = 8 + parts.iter().map(|part| part.len()).sum::<usize>();
    [&(len as u32).to_be_bytes()[..], kind, &parts.concat()].concat()
}

/// A box with the number of `entries`, and then those.
fn table<const N: usize>(kind: &[u8; 4], entries: impl IntoIterator<Item = [u8; N]>) -> Vec<u8> {
    let mut count = 0u32;
    let mut bytes = Vec::new();
    for entry in entries {
        count += 1;
        bytes.extend(entry);
    }
    atom(kind, &[&[0; 4], &count.to_be_bytes(), &bytes])
}

#[cfg(test)]
mod tests {
    use super::*;

    const H264: &[u8] = include_bytes!("../../iris-decode/tests/fixtures/320x180.h264");
    const HEVC: &[u8] = include_bytes!("../../iris-decode/tests/fixtures/320x180.hevc");
    const LARGER: &[u8] = include_bytes!("../../iris-decode/tests/fixtures/640x360.h264");

    #[test]
    fn files_are_shown_in_the_file_manager() {
        let folder = std::env::temp_dir().join("My Videos");
        let path = folder.join("Iris 1.mp4");
        let command = reveal_command(&path);
        let args: Vec<_> = command.get_args().map(|a| a.to_string_lossy()).collect();
        let (program, expected) = if cfg!(windows) {
            let select = format!("/select,\"{}\"", path.display());
            ("explorer", vec![select])
        } else if cfg!(target_os = "macos") {
            ("open", vec!["-R".into(), path.display().to_string()])
        } else {
            ("xdg-open", vec![folder.display().to_string()])
        };
        assert_eq!(command.get_program(), program);
        assert_eq!(args, expected);
    }

    /// The frames of a clip, which start with a delimiter each. The first one is a keyframe.
    fn frames(codec: VideoCodec, clip: &'static [u8], display_gen: u32) -> Vec<BinaryFrame> {
        let mut starts: Vec<_> = (0..clip.len())
            .filter(|&i| clip[i..].starts_with(&clip[..5]))
            .collect();
        starts.push(clip.len());
        let frames = starts
            .windows(2)
            .enumerate()
            .map(|(index, range)| BinaryFrame::Video {
                keyframe: index == 0,
                codec,
                timestamp_us: 7_000_000 + index as u64 * 20_000,
                display_gen,
                data: clip[range[0]..range[1]].into(),
            });
        frames.collect()
    }

    /// The content of the box at `path`, one name of four letters after the other.
    fn find<'a>(mut data: &'a [u8], path: &str) -> Option<&'a [u8]> {
        for kind in path.split('/') {
            data = loop {
                let len = u32::from_be_bytes(data.get(..4)?.try_into().unwrap());
                let (header, len) = match len {
                    1 => (16, u64::from_be_bytes(data[8..16].try_into().unwrap())),
                    len => (8, u64::from(len)),
                };
                let (this, rest) = data.split_at(len as usize);
                if &this[4..8] == kind.as_bytes() {
                    break &this[header..];
                }
                data = rest;
            };
            // What comes before the boxes inside.
            data = match kind {
                "stsd" => &data[8..],
                "avc1" | "hvc1" => &data[78..],
                _ => data,
            };
        }
        Some(data)
    }

    fn numbers(data: &[u8]) -> Vec<u32> {
        let numbers = data.as_chunks::<4>().0.iter();
        numbers.map(|bytes| u32::from_be_bytes(*bytes)).collect()
    }

    fn record(frames: &[BinaryFrame], folder: &Path) -> (Vec<PathBuf>, PathBuf) {
        let mut recording = Recording::new(folder.into());
        let ended = frames.iter().filter_map(|f| recording.push(f).unwrap());
        let ended = ended.collect();
        (ended, recording.finish().unwrap().unwrap())
    }

    #[test]
    fn a_screenshot_is_a_png_of_the_picture() {
        let folder = tempfile::tempdir().unwrap();
        let folder = folder.path().join("Iris");
        let picture = RgbaImage::from_fn(5, 3, |x, y| image::Rgba([x as u8, y as u8, 9, 255]));
        let path = save_screenshot(&picture, &folder).unwrap();
        let png = fs::read(&path).unwrap();
        assert!(png.starts_with(b"\x89PNG\r\n\x1a\n"));
        assert_eq!(numbers(&png[16..24]), [5, 3]);
        assert_eq!(image::load_from_memory(&png).unwrap().to_rgba8(), picture);
        // Most likely in the same second.
        let second = save_screenshot(&picture, &folder).unwrap();
        assert_ne!(second, path);
        let name = path.file_name().unwrap().to_str().unwrap();
        assert_eq!(name.len(), "Iris-20261227-140800.png".len());
    }

    #[test]
    fn a_recording_has_every_frame_and_the_parameter_sets() {
        let folder = tempfile::tempdir().unwrap();
        let sps = h264::extract_sps_pps(H264).unwrap().0;
        let vps = hevc::extract_vps_sps_pps(HEVC).unwrap()[0];
        for (codec, clip, entry, set) in [
            (VideoCodec::H264, H264, "avc1/avcC", sps),
            (VideoCodec::Hevc, HEVC, "hvc1/hvcC", vps),
        ] {
            let mut frames = frames(codec, clip, 1);
            let count = frames.len();
            // A recording begins with a keyframe, whatever comes before.
            frames.insert(0, frames[1].clone());
            let (ended, path) = record(&frames, folder.path());
            assert_eq!(ended, [] as [PathBuf; 0]);
            let mp4 = fs::read(path).unwrap();
            assert_eq!(&mp4[4..12], b"ftypisom");
            let stbl = find(&mp4, "moov/trak/mdia/minf/stbl").unwrap();

            let config = find(stbl, &format!("stsd/{entry}")).unwrap();
            assert_eq!(config[0], 1);
            assert!(config.windows(set.len()).any(|part| part == set));
            let tkhd = find(&mp4, "moov/trak/tkhd").unwrap();
            assert_eq!(numbers(&tkhd[tkhd.len() - 8..]), [320 << 16, 180 << 16]);

            // 20 ms each, but for the last one.
            let stts = numbers(find(stbl, "stts").unwrap());
            assert_eq!(stts[2..4], [count as u32 - 1, 1800]);
            assert_eq!(numbers(find(stbl, "stss").unwrap()), [0, 1, 1]);
            let sizes = numbers(find(stbl, "stsz").unwrap());
            assert_eq!(sizes[..3], [0, 0, count as u32]);
            let offsets = numbers(find(stbl, "co64").unwrap());
            let mdat = find(&mp4, "mdat").unwrap();
            assert_eq!(mdat.len(), sizes[3..].iter().sum::<u32>() as usize);
            // Every sample is made of units with their lengths in front.
            for (index, size) in sizes[3..].iter().enumerate() {
                let start = offsets[3 + 2 * index] as usize;
                let mut sample = &mp4[start..start + *size as usize];
                while !sample.is_empty() {
                    sample = &sample[4 + numbers(&sample[..4])[0] as usize..];
                }
            }
        }
    }

    #[test]
    fn another_format_begins_another_file() {
        let folder = tempfile::tempdir().unwrap();
        let clips = [
            frames(VideoCodec::H264, H264, 1),
            // The same picture from a stream that has started over.
            frames(VideoCodec::H264, H264, 2),
            frames(VideoCodec::H264, LARGER, 3),
            frames(VideoCodec::Hevc, HEVC, 4),
        ];
        let (ended, last) = record(&clips.concat(), folder.path());
        let samples = |path: &PathBuf| {
            let mp4 = fs::read(path).unwrap();
            numbers(find(&mp4, "moov/trak/mdia/minf/stbl/stsz").unwrap())[2] as usize
        };
        let paths = [&ended[..], &[last]].concat();
        assert_eq!(
            paths.iter().map(samples).collect::<Vec<_>>(),
            [clips[0].len() * 2, clips[2].len(), clips[3].len()]
        );
    }

    #[test]
    fn nothing_is_saved_without_a_keyframe() {
        let folder = tempfile::tempdir().unwrap();
        let mut recording = Recording::new(folder.path().into());
        let delta = &frames(VideoCodec::H264, H264, 1)[1];
        assert_eq!(recording.push(delta).unwrap(), None);
        assert!(recording.finish().is_none());
        assert_eq!(fs::read_dir(folder.path()).unwrap().count(), 0);
    }
}
