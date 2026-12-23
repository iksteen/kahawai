//! One music track as one Opus file, readable from its first byte (HUB-19).
//!
//! HLS suits a film and not a song: its seeks restart a pipeline, its segment
//! joins carry no trim, and nothing can keep a copy. A track is rendered here
//! as a single `moov`-first MP4 with a length known before a sample is
//! encoded, so a client can range, seek, cache and join it like any file.
//!
//! # Why the index can be written first
//!
//! `opusenc` in CBR emits packets of exactly `kbps * 2.5` bytes, 20 ms each.
//! The packet count follows from the source's sample count, which a FLAC states
//! in its STREAMINFO. No other format says it exactly ([`exact_samples`]
//! answers `None`), so those are decoded once just to count, which costs a
//! fraction of the encode, and then rendered like any other.
//!
//! # Trimming: `dOps.PreSkip` is zero, on purpose
//!
//! The encoder's 312 samples of lookahead and the last packet's padding are
//! both removed by the edit list, in a 48 kHz movie timescale so it is
//! sample-exact. RFC 7845's pre-skip would say the first half again, and
//! Media3 applies BOTH: Android's decoder skips what `dOps` states and the
//! audio sink trims what the edit list states. Measured on Android 16,
//! 2026-12-22, over three tracks cut from one signal: with 0 every join lands
//! on the right sample; with 312 the output lost 44 256 of 720 000 frames.
//! ffmpeg decodes either spelling to the same length.

use std::io::Write;
use std::path::Path;

use anyhow::{Context, Result, bail, ensure};
use gstreamer as gst;
use gstreamer::prelude::*;
use gstreamer_app::AppSink;

use crate::remux::{RemuxSource, seekable_appsrc};

/// Bitrates on offer, highest first. Stereo Opus: 96 is already good, and
/// past 320 the original FLAC is the better way to spend the bytes.
pub const BITRATES_KBPS: [u32; 5] = [320, 256, 192, 128, 96];

/// What the render directory holds. The layout is renamed into place once the
/// length is final, so its presence means [`AUDIO`] may be read as it grows.
pub const LAYOUT: &str = "layout.json";
pub const AUDIO: &str = "audio.mp4";

const RATE: u64 = 48_000;
/// Samples per 20 ms packet.
const FRAME: u64 = 960;
/// libopus's lookahead at 48 kHz. Checked against the encoder's own header.
const LOOKAHEAD: u64 = 312;
/// One second of audio per chunk.
const PER_CHUNK: u32 = 50;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Layout {
    /// Audible samples at 48 kHz.
    samples: u64,
    kbps: u32,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct LayoutFile {
    pub len: u64,
    /// Audible samples at 48 kHz.
    pub samples: u64,
}

impl LayoutFile {
    /// Whether the whole file, index and all, averages at most `kbps`.
    pub fn fits(&self, kbps: u32) -> bool {
        u128::from(self.len) * 8 * u128::from(RATE)
            <= u128::from(kbps) * 1000 * u128::from(self.samples)
    }
}

impl Layout {
    pub fn new(samples: u64, kbps: u32) -> Result<Self> {
        ensure!(samples > 0, "the track has no audio");
        ensure!(BITRATES_KBPS.contains(&kbps), "no {kbps} kbit/s target");
        let layout = Self { samples, kbps };
        // Every box here is the 32-bit spelling: a day of audio, or 4 GiB.
        ensure!(
            layout.packets() * FRAME < u64::from(u32::MAX) && layout.len() < u64::from(u32::MAX),
            "the track is too long to render"
        );
        Ok(layout)
    }

    pub fn packets(&self) -> u64 {
        (self.samples + LOOKAHEAD).div_ceil(FRAME)
    }

    pub fn packet_bytes(&self) -> u64 {
        u64::from(self.kbps) * 1000 / 400
    }

    /// The finished file's length.
    pub fn len(&self) -> u64 {
        self.header().len() as u64 + self.packets() * self.packet_bytes()
    }

    pub fn is_empty(&self) -> bool {
        false // `new` refuses an empty track
    }

    /// Everything ahead of the first packet, `mdat`'s own header included.
    pub fn header(&self) -> Vec<u8> {
        let ftyp = mp4_box(b"ftyp", &[b"isom", &be(&[0x200]), b"isomiso2mp41"]);
        let base = ftyp.len() + self.moov(0).len() + 8;
        let mut out = ftyp;
        out.extend(self.moov(base as u32));
        out.extend(be(&[8 + (self.packets() * self.packet_bytes()) as u32]));
        out.extend(b"mdat");
        out
    }

    fn moov(&self, base: u32) -> Vec<u8> {
        const MATRIX: [u32; 9] = [0x10000, 0, 0, 0, 0x10000, 0, 0, 0, 0x4000_0000];
        let (n, size) = (self.packets() as u32, self.packet_bytes() as u32);
        let samples = self.samples as u32;
        let dops = mp4_box(
            b"dOps",
            &[
                &[0, 2],       // version, channels
                &[0, 0],       // PreSkip: see the module doc
                &be(&[48000]), // input rate, informative
                &[0, 0, 0],    // output gain, mapping family
            ],
        );
        let entry = mp4_box(
            b"Opus",
            &[
                &[0; 6],
                &[0, 1],                     // data reference
                &[0; 8],                     // reserved
                &[0, 2, 0, 16, 0, 0, 0, 0],  // channels, bits
                &be(&[(RATE as u32) << 16]), // 16.16 rate
                &dops,
            ],
        );
        let (full, rest) = (n / PER_CHUNK, n % PER_CHUNK);
        let mut runs = Vec::new();
        if full > 0 {
            runs.push([1, PER_CHUNK, 1]);
        }
        if rest > 0 {
            runs.push([full + 1, rest, 1]);
        }
        let chunks = full + u32::from(rest > 0);
        let offsets: Vec<u32> = (0..chunks).map(|c| base + c * PER_CHUNK * size).collect();
        let stbl = mp4_box(
            b"stbl",
            &[
                &full_box(b"stsd", 0, &[&be(&[1]), &entry]),
                &full_box(b"stts", 0, &[&be(&[1, n, FRAME as u32])]),
                &full_box(
                    b"stsc",
                    0,
                    &[&be(&[runs.len() as u32]), &be(&runs.concat())],
                ),
                &full_box(b"stsz", 0, &[&be(&[size, n])]),
                &full_box(b"stco", 0, &[&be(&[chunks]), &be(&offsets)]),
            ],
        );
        let url = full_box(b"url ", 1, &[]);
        let minf = mp4_box(
            b"minf",
            &[
                &full_box(b"smhd", 0, &[&be(&[0])]),
                &mp4_box(b"dinf", &[&full_box(b"dref", 0, &[&be(&[1]), &url])]),
                &stbl,
            ],
        );
        let mdia = mp4_box(
            b"mdia",
            &[
                &full_box(
                    b"mdhd",
                    0,
                    &[
                        &be(&[0, 0, RATE as u32, n * FRAME as u32]),
                        &[0x55, 0xc4, 0, 0], // language "und"
                    ],
                ),
                &full_box(b"hdlr", 0, &[&be(&[0]), b"soun", &be(&[0, 0, 0]), &[0]]),
                &minf,
            ],
        );
        let edits = mp4_box(
            b"edts",
            &[&full_box(
                b"elst",
                0,
                &[&be(&[1, samples, LOOKAHEAD as u32, 0x10000])],
            )],
        );
        let trak = mp4_box(
            b"trak",
            &[
                &full_box(
                    b"tkhd",
                    7,
                    &[
                        &be(&[0, 0, 1, 0, samples, 0, 0, 0, 0x100_0000]),
                        &be(&MATRIX),
                        &be(&[0, 0]),
                    ],
                ),
                &edits,
                &mdia,
            ],
        );
        let mvhd = full_box(
            b"mvhd",
            0,
            &[
                &be(&[0, 0, RATE as u32, samples, 0x10000, 0x100_0000, 0, 0]),
                &be(&MATRIX),
                &be(&[0, 0, 0, 0, 0, 0, 2]),
            ],
        );
        mp4_box(b"moov", &[&mvhd, &trak])
    }
}

fn be(values: &[u32]) -> Vec<u8> {
    values.iter().flat_map(|v| v.to_be_bytes()).collect()
}

fn mp4_box(kind: &[u8; 4], parts: &[&[u8]]) -> Vec<u8> {
    let len = 8 + parts.iter().map(|p| p.len()).sum::<usize>();
    let mut out = Vec::with_capacity(len);
    out.extend((len as u32).to_be_bytes());
    out.extend(kind);
    parts.iter().for_each(|p| out.extend(*p));
    out
}

fn full_box(kind: &[u8; 4], flags: u32, parts: &[&[u8]]) -> Vec<u8> {
    let head = flags.to_be_bytes(); // version 0 in the top byte
    let mut all: Vec<&[u8]> = vec![&head];
    all.extend(parts);
    mp4_box(kind, &all)
}

/// How many 48 kHz samples a source will decode to, when its header says so
/// exactly. Only FLAC does; everything else is a container duration, which is
/// rounded, or an estimate.
pub fn exact_samples(head: &[u8]) -> Option<u64> {
    // "fLaC", then STREAMINFO, which is always the first metadata block.
    let info = head.strip_prefix(b"fLaC")?;
    if info.len() < 22 || info[0] & 0x7f != 0 {
        return None;
    }
    let packed = u64::from_be_bytes(info[14..22].try_into().unwrap());
    let rate = packed >> 44;
    let total = packed & 0xf_ffff_ffff;
    (rate > 0 && total > 0).then(|| resampled(total, rate))
}

/// How many samples the resampler makes of `samples` at `rate`.
fn resampled(samples: u64, rate: u64) -> u64 {
    (samples * RATE + rate / 2) / rate
}

/// One source read by the counting pass and then by the encode. It keeps the
/// first failed read: `seekable_appsrc` ends the stream there as if the file
/// did, and a source cut short in both passes would agree with itself.
#[derive(Clone)]
struct Shared(std::sync::Arc<std::sync::Mutex<Source>>);

struct Source {
    inner: Box<dyn RemuxSource>,
    failed: Option<String>,
}

impl RemuxSource for Shared {
    fn size(&self) -> u64 {
        self.0.lock().unwrap().inner.size()
    }
    fn read_at(&mut self, offset: u64, buf: &mut [u8]) -> std::io::Result<usize> {
        let mut source = self.0.lock().unwrap();
        let read = source.inner.read_at(offset, buf);
        if let Err(error) = &read {
            source.failed.get_or_insert(error.to_string());
        }
        read
    }
}

impl Shared {
    fn intact(&self) -> Result<()> {
        match &self.0.lock().unwrap().failed {
            Some(error) => bail!("reading the source: {error}"),
            None => Ok(()),
        }
    }
}

/// Render `source` into `dir`. Returns when the file is complete; a reader may
/// follow [`AUDIO`] from the moment [`LAYOUT`] exists.
pub fn render(source: Box<dyn RemuxSource>, dir: &Path, kbps: u32) -> Result<()> {
    crate::init()?;
    ensure!(BITRATES_KBPS.contains(&kbps), "no {kbps} kbit/s target");
    let source = Shared(std::sync::Arc::new(std::sync::Mutex::new(Source {
        inner: source,
        failed: None,
    })));
    render_shared(source.clone(), dir, kbps).map_err(|error| match source.intact() {
        // Whatever the pipeline made of a source that broke off, this is why.
        Err(cause) => cause,
        Ok(()) => error,
    })
}

fn render_shared(mut source: Shared, dir: &Path, kbps: u32) -> Result<()> {
    let mut head = [0u8; 42];
    let n = source.read_at(0, &mut head).context("reading the source")?;
    let samples = match exact_samples(&head[..n]) {
        Some(samples) => samples,
        None => count_samples(source.clone())?,
    };
    let layout = Layout::new(samples, kbps)?;

    let encode = Pipe::start(source.clone(), Some(kbps))?;
    let mut out = open(dir, &layout)?;
    let size = layout.packet_bytes() as usize;
    // Whole seconds per write: a reader polls the length, and a write per
    // packet is thirty thousand system calls an hour of music does not need.
    let mut pending = Vec::with_capacity(size * PER_CHUNK as usize);
    let mut packets = 0u64;
    let mut last = Vec::new();
    while let Some(sample) = encode.next()? {
        check_lookahead(&sample)?;
        let buffer = sample.buffer().context("a sample with no buffer")?;
        let packet = buffer.map_readable()?;
        ensure!(
            packet.len() == size,
            "a {}-byte packet in a {size}-byte stream",
            packet.len()
        );
        packets += 1;
        // The resampler rounds where `exact_samples` rounds, but one sample
        // either way can still cross a packet boundary at the very end.
        if packets > layout.packets() {
            continue;
        }
        pending.extend_from_slice(&packet);
        last.clear();
        last.extend_from_slice(&packet);
        if pending.len() >= size * PER_CHUNK as usize {
            out.write_all(&pending)?;
            pending.clear();
        }
    }
    source.intact()?;
    let want = layout.packets();
    ensure!(
        packets.abs_diff(want) <= 1,
        "the source ended early or ran long: {packets} packets of {want}"
    );
    if packets < want {
        pending.extend_from_slice(&last);
    }
    out.write_all(&pending)?;
    out.sync_data().ok();
    Ok(())
}

/// Decode a source to learn how many 48 kHz samples the encoder will be fed.
/// Counted at the source's own rate: resampling would double the time a
/// listener waits, to learn what arithmetic says.
fn count_samples(source: Shared) -> Result<u64> {
    let decode = Pipe::start(source.clone(), None)?;
    let mut by_rate = std::collections::BTreeMap::new();
    while let Some(sample) = decode.next()? {
        let rate = sample
            .caps()
            .and_then(|c| c.structure(0))
            .and_then(|s| s.get::<i32>("rate").ok())
            .filter(|r| *r > 0)
            .context("decoded audio with no sample rate")?;
        *by_rate.entry(rate as u64).or_insert(0) += sample.buffer().map_or(0, |b| b.size() as u64);
    }
    source.intact()?;
    // 16-bit stereo; none at all is `Layout::new`'s to refuse.
    Ok(by_rate
        .into_iter()
        .map(|(rate, bytes)| resampled(bytes / 4, rate))
        .sum())
}

fn open(dir: &Path, layout: &Layout) -> Result<std::fs::File> {
    let mut file = std::fs::File::create(dir.join(AUDIO))?;
    file.write_all(&layout.header())?;
    publish(dir, layout)?;
    Ok(file)
}

fn publish(dir: &Path, layout: &Layout) -> Result<()> {
    let part = dir.join("layout.part");
    std::fs::write(
        &part,
        serde_json::to_vec(&LayoutFile {
            len: layout.len(),
            samples: layout.samples,
        })?,
    )?;
    std::fs::rename(part, dir.join(LAYOUT)).context("publishing the layout")
}

/// Decoding to 16-bit stereo, and from there to Opus or as it is.
struct Pipe {
    pipe: gst::Pipeline,
    sink: AppSink,
}

impl Drop for Pipe {
    fn drop(&mut self) {
        let _ = self.pipe.set_state(gst::State::Null);
    }
}

impl Pipe {
    /// `kbps` to encode, `None` for the samples themselves at their own rate.
    fn start(mut source: Shared, kbps: Option<u32>) -> Result<Self> {
        let make = |name: &str| {
            gst::ElementFactory::make(name)
                .build()
                .with_context(|| format!("the {name} element is missing"))
        };
        let mut magic = [0; 4];
        let ogg = source.read_at(0, &mut magic)? == 4 && magic == *b"OggS";
        let src = seekable_appsrc(Box::new(source));
        if ogg {
            // Told it can seek, oggdemux goes looking for the duration and
            // drops what arrives meanwhile: 3.8 s went missing from a 7.1 s
            // file. Nothing here needs a seek; an MP4 with its index last does.
            src.set_stream_type(gstreamer_app::AppStreamType::Stream);
        }
        let (decode, to_float, resample) = (
            make("decodebin")?,
            make("audioconvert")?,
            make("audioresample")?,
        );
        // opusenc takes 16-bit only; audioconvert dithers on the way down.
        let (to_s16, caps) = (make("audioconvert")?, make("capsfilter")?);
        let mut raw = gst::Caps::builder("audio/x-raw")
            .field("format", "S16LE")
            .field("channels", 2i32);
        if kbps.is_some() {
            raw = raw.field("rate", RATE as i32);
        }
        caps.set_property("caps", raw.build());
        // Decode and encode on their own threads.
        let queue = make("queue")?;
        let sink = AppSink::builder().sync(false).max_buffers(200).build();

        let pipe = gst::Pipeline::new();
        let mut tail = vec![&to_float, &to_s16, &caps, &queue];
        let enc;
        if let Some(kbps) = kbps {
            tail.insert(1, &resample);
            enc = make(crate::remux::opus_encoder().context("no working Opus encoder")?)?;
            enc.set_property("bitrate", kbps as i32 * 1000);
            enc.set_property_from_str("bitrate-type", "cbr");
            enc.set_property_from_str("audio-type", "generic");
            enc.set_property_from_str("frame-size", "20");
            tail.push(&enc);
        }
        tail.push(sink.upcast_ref());
        pipe.add_many([src.upcast_ref(), &decode])?;
        pipe.add_many(&tail)?;
        gst::Element::link_many([src.upcast_ref(), &decode])?;
        gst::Element::link_many(&tail)?;

        let head = to_float
            .static_pad("sink")
            .context("audioconvert has no sink pad")?;
        decode.connect_pad_added(move |_, pad| {
            // First audio stream; embedded cover art can arrive as video.
            let audio = pad
                .current_caps()
                .unwrap_or_else(|| pad.query_caps(None))
                .structure(0)
                .is_some_and(|s| s.name().starts_with("audio/"));
            if audio
                && !head.is_linked()
                && let Err(e) = pad.link(&head)
            {
                tracing::warn!(error = %e, "audio render: decoder link failed");
            }
        });
        pipe.set_state(gst::State::Playing)
            .context("starting the audio render")?;
        Ok(Self { pipe, sink })
    }

    /// The next buffer out, `None` at a clean end of stream.
    fn next(&self) -> Result<Option<gst::Sample>> {
        let bus = self.pipe.bus().context("pipeline has no bus")?;
        let failure = || {
            bus.pop_filtered(&[gst::MessageType::Error])
                .and_then(|m| match m.view() {
                    gst::MessageView::Error(e) => Some(format!("{} ({:?})", e.error(), e.debug())),
                    _ => None,
                })
        };
        loop {
            // A timeout, not a blocking pull: an error upstream posts on the
            // bus and may never push an EOS this far down.
            match self
                .sink
                .try_pull_sample(gst::ClockTime::from_mseconds(200))
            {
                Some(sample) => return Ok(Some(sample)),
                None => {
                    if let Some(error) = failure() {
                        bail!("audio render failed: {error}");
                    }
                    if self.sink.is_eos() {
                        return Ok(None);
                    }
                }
            }
        }
    }
}

/// The edit list was computed from [`LOOKAHEAD`]; a libopus that disagrees
/// must fail loudly rather than shift every join.
fn check_lookahead(sample: &gst::Sample) -> Result<()> {
    let stated = sample
        .caps()
        .and_then(|c| c.structure(0))
        .and_then(|s| s.get::<gst::ArrayRef>("streamheader").ok())
        .and_then(|a| a.first().and_then(|v| v.get::<gst::Buffer>().ok()))
        .and_then(|b| {
            let map = b.map_readable().ok()?;
            let bytes: [u8; 2] = map.as_slice().get(10..12)?.try_into().ok()?;
            Some(u64::from(u16::from_le_bytes(bytes)))
        });
    ensure!(
        stated == Some(LOOKAHEAD),
        "the encoder states a lookahead of {stated:?}, not {LOOKAHEAD}"
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Bytes(Vec<u8>);
    impl RemuxSource for Bytes {
        fn size(&self) -> u64 {
            self.0.len() as u64
        }
        fn read_at(&mut self, offset: u64, buf: &mut [u8]) -> std::io::Result<usize> {
            let rest = &self.0[(offset as usize).min(self.0.len())..];
            let n = rest.len().min(buf.len());
            buf[..n].copy_from_slice(&rest[..n]);
            Ok(n)
        }
    }

    /// `frames` of 1024 samples of pink noise through `tail`.
    fn fixture(rate: u32, channels: u32, frames: u32, tail: &str) -> Vec<u8> {
        crate::init().unwrap();
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("in");
        let pipe = gst::parse::launch(&format!(
            "audiotestsrc wave=pink-noise num-buffers={frames} ! \
             audio/x-raw,rate={rate},channels={channels} ! {tail} ! filesink location={}",
            path.display()
        ))
        .unwrap();
        pipe.set_state(gst::State::Playing).unwrap();
        let end = pipe.bus().unwrap().timed_pop_filtered(
            gst::ClockTime::from_seconds(30),
            &[gst::MessageType::Eos, gst::MessageType::Error],
        );
        pipe.set_state(gst::State::Null).unwrap();
        assert!(matches!(end.unwrap().view(), gst::MessageView::Eos(_)));
        std::fs::read(path).unwrap()
    }

    /// Decode a file back to PCM, edit list honoured, and count its samples.
    fn info(dir: &Path) -> kahawai_core::media::MediaInfo {
        crate::discover(&dir.join(AUDIO), Duration::from_secs(10)).unwrap()
    }
    use std::time::Duration;

    fn rendered(source: Vec<u8>, kbps: u32) -> (tempfile::TempDir, Vec<u8>) {
        let dir = tempfile::tempdir().unwrap();
        render(Box::new(Bytes(source)), dir.path(), kbps).unwrap();
        let bytes = std::fs::read(dir.path().join(AUDIO)).unwrap();
        let layout: LayoutFile =
            serde_json::from_slice(&std::fs::read(dir.path().join(LAYOUT)).unwrap()).unwrap();
        assert_eq!(layout.len, bytes.len() as u64, "the promised length");
        (dir, bytes)
    }

    #[test]
    fn a_flac_renders_to_the_length_promised_before_encoding() {
        for (rate, channels, kbps) in [
            (44_100, 2, 192),
            (48_000, 2, 96),
            (96_000, 2, 320),
            (192_000, 2, 128),
            (44_100, 1, 256),
        ] {
            let flac = fixture(rate, channels, 300, "flacenc");
            let samples = exact_samples(&flac).unwrap();
            assert_eq!(
                samples,
                (300 * 1024 * RATE + u64::from(rate) / 2) / u64::from(rate)
            );
            let layout = Layout::new(samples, kbps).unwrap();
            let (dir, bytes) = rendered(flac, kbps);
            assert_eq!(bytes.len() as u64, layout.len());
            assert!(bytes.starts_with(&layout.header()));
            let info = info(dir.path());
            assert_eq!(info.audio[0].codec, "opus");
            assert_eq!(info.audio[0].channels, 2);
            let ms = samples * 1000 / RATE;
            assert!(
                info.duration_ms.unwrap().abs_diff(ms) <= 1,
                "{info:?} for {ms} ms"
            );
        }
    }

    /// Trickles the encode's reads past the middle of the file, a byte at a
    /// time, until released: far too slow to finish, and never blocked, since
    /// the reader must be free to start over when the pipeline seeks to 0 as
    /// it starts. Each pass begins by reading the four bytes that name the
    /// format, which is what tells the encode from the count before it.
    struct Gate {
        bytes: Bytes,
        passes: u32,
        release: std::sync::mpsc::Receiver<()>,
        released: bool,
    }
    impl RemuxSource for Gate {
        fn size(&self) -> u64 {
            self.bytes.size()
        }
        fn read_at(&mut self, offset: u64, buf: &mut [u8]) -> std::io::Result<usize> {
            self.passes += u32::from(offset == 0 && buf.len() == 4);
            if self.passes == 2 && offset >= self.size() / 2 && !self.released {
                let waited = self.release.recv_timeout(Duration::from_millis(20));
                if waited == Err(std::sync::mpsc::RecvTimeoutError::Timeout) {
                    return self.bytes.read_at(offset, &mut buf[..1]);
                }
                self.released = true;
            }
            self.bytes.read_at(offset, buf)
        }
    }

    /// No header states an exact length here. The promise is the same: the
    /// final length and the first seconds are there to read while the encoder
    /// has yet to be given the rest.
    #[test]
    fn a_source_without_a_stated_length_is_readable_while_it_is_encoded() {
        let wav = fixture(44_100, 2, 800, "wavenc");
        assert_eq!(exact_samples(&wav), None);
        let dir = tempfile::tempdir().unwrap();
        let (release, gate) = std::sync::mpsc::channel();
        let source = Box::new(Gate {
            bytes: Bytes(wav),
            passes: 0,
            release: gate,
            released: false,
        });
        let out = dir.path().to_path_buf();
        let rendering = std::thread::spawn(move || render(source, &out, 192));
        let second = 192_000 / 8;
        let started = std::time::Instant::now();
        let written = || std::fs::metadata(dir.path().join(AUDIO)).map_or(0, |m| m.len());
        while written() < 2 * second {
            assert!(!rendering.is_finished(), "{:?}", rendering.join());
            assert!(started.elapsed() < Duration::from_secs(15), "no first byte");
            std::thread::sleep(Duration::from_millis(5));
        }
        let promised: LayoutFile =
            serde_json::from_slice(&std::fs::read(dir.path().join(LAYOUT)).unwrap()).unwrap();
        assert!(!rendering.is_finished() && written() < promised.len);
        release.send(()).unwrap();
        rendering.join().unwrap().unwrap();
        assert_eq!(written(), promised.len);
        let ms = 800 * 1024 * 1000 / 44_100;
        assert!(info(dir.path()).duration_ms.unwrap().abs_diff(ms) <= 1);
    }

    /// The count is arithmetic and the encode is a resampler: they must agree
    /// for every rate and layout, or the render fails its own promise.
    #[test]
    fn a_counted_length_is_the_one_that_is_encoded() {
        for (rate, channels, tail) in [
            (44_100, 2, "lamemp3enc"),
            (22_050, 1, "wavenc"),
            (48_000, 2, "vorbisenc ! oggmux"),
            // Its index comes after the audio, so this one must seek.
            (44_100, 2, "audioconvert ! avenc_alac ! mp4mux"),
            (
                96_000,
                2,
                "audioconvert ! audio/x-raw,format=S24LE ! wavenc",
            ),
        ] {
            let source = fixture(rate, channels, 333, tail);
            assert_eq!(exact_samples(&source), None);
            let (dir, _) = rendered(source, 128);
            let ms = 333 * 1024 * 1000 / u64::from(rate);
            let got = info(dir.path()).duration_ms.unwrap();
            // An MP3 carries its encoder's padding.
            assert!((ms..ms + 80).contains(&(got + 1)), "{tail}: {got} for {ms}");
        }
    }

    #[test]
    fn every_length_around_a_packet_boundary_keeps_its_promise() {
        // One FLAC, then its STREAMINFO is the only thing that varies: the
        // layout arithmetic must agree with itself wherever the edge falls.
        for samples in [
            1,
            647,
            648,
            649,
            48_000 - 312,
            48_000 - 311,
            50 * 960 * 3 - 312,
        ] {
            let layout = Layout::new(samples, 128).unwrap();
            assert_eq!(layout.packets(), (samples + 312).div_ceil(960));
            let header = layout.header();
            let at = header.windows(4).position(|w| w == b"stco").unwrap() + 12;
            let first = u32::from_be_bytes(header[at..at + 4].try_into().unwrap());
            assert_eq!(
                first as usize,
                header.len(),
                "chunk one starts after the header"
            );
        }
    }

    /// A truncated file cannot keep the length it promised, and says so.
    #[test]
    fn a_truncated_source_fails_instead_of_playing_short() {
        let mut flac = fixture(44_100, 2, 600, "flacenc");
        flac.truncate(flac.len() / 2);
        let dir = tempfile::tempdir().unwrap();
        assert!(render(Box::new(Bytes(flac)), dir.path(), 128).is_err());
    }

    /// The same where no header says how long it should have been.
    #[test]
    fn a_source_that_stops_answering_fails_instead_of_playing_short() {
        struct Broken(Bytes);
        impl RemuxSource for Broken {
            fn size(&self) -> u64 {
                self.0.size()
            }
            fn read_at(&mut self, offset: u64, buf: &mut [u8]) -> std::io::Result<usize> {
                // One read block goes through; the disk is gone after it.
                if offset > 0 {
                    return Err(std::io::Error::other("the host went away"));
                }
                self.0.read_at(offset, buf)
            }
        }
        let wav = fixture(44_100, 2, 800, "wavenc");
        assert!(wav.len() > 2 * 1024 * 1024, "more than one read");
        let dir = tempfile::tempdir().unwrap();
        let error = render(Box::new(Broken(Bytes(wav))), dir.path(), 128).unwrap_err();
        assert!(
            format!("{error:#}").contains("the host went away"),
            "{error:#}"
        );
    }

    #[test]
    fn refuses_what_it_cannot_encode() {
        let dir = tempfile::tempdir().unwrap();
        assert!(render(Box::new(Bytes(b"not music".to_vec())), dir.path(), 128).is_err());
        assert!(Layout::new(48_000, 100).is_err());
        assert!(Layout::new(0, 128).is_err());
    }
}
