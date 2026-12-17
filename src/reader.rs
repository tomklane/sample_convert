//! Audio readers. WAV / BWF / RF64 are read directly (so metadata and huge files are
//! handled exactly); everything else goes through Symphonia.

use crate::metadata::Metadata;
use anyhow::{anyhow, bail, Context, Result};
use std::fs::File;
use std::io::{BufReader, Read, Seek, SeekFrom};
use std::path::Path;

#[derive(Clone, Debug)]
pub struct SourceInfo {
    pub channels: u16,
    pub sample_rate: u32,
    /// Total length in sample frames, if known.
    pub frames: Option<u64>,
    /// Bit depth (valid bits). 0 for lossy codecs.
    pub bits: u16,
    pub float: bool,
    /// e.g. "WAV", "RF64", "FLAC", "AIFF", "MP3".
    pub container: String,
    pub channel_mask: Option<u32>,
    pub meta: Metadata,
}

impl SourceInfo {
    pub fn duration_secs(&self) -> Option<f64> {
        self.frames
            .map(|f| f as f64 / self.sample_rate.max(1) as f64)
    }

    pub fn format_label(&self) -> String {
        if self.bits == 0 {
            self.container.clone()
        } else if self.float {
            format!("{} {}f", self.container, self.bits)
        } else {
            format!("{} {}-bit", self.container, self.bits)
        }
    }
}

pub trait AudioReader: Send {
    fn info(&self) -> &SourceInfo;
    /// Appends up to `max_frames` interleaved frames (as f64 in -1..1) to `out`.
    /// Returns the number of frames appended; 0 means end of file.
    fn read(&mut self, out: &mut Vec<f64>, max_frames: usize) -> Result<usize>;
}

/// Opens any supported audio file.
pub fn open(path: &Path) -> Result<Box<dyn AudioReader>> {
    let mut head = [0u8; 12];
    let n = File::open(path)
        .with_context(|| format!("can't open {}", path.display()))?
        .read(&mut head)?;
    let riff =
        n == 12 && matches!(&head[0..4], b"RIFF" | b"RF64" | b"BW64") && &head[8..12] == b"WAVE";
    if riff {
        match WavReader::open(path) {
            Ok(r) => return Ok(Box::new(r)),
            // Unusual codecs (ADPCM, µ-law…) fall through to Symphonia.
            Err(e) if e.downcast_ref::<Unsupported>().is_some() => {}
            Err(e) => return Err(e),
        }
    }
    Ok(Box::new(SymphoniaReader::open(path)?))
}

#[derive(Debug)]
struct Unsupported(String);
impl std::fmt::Display for Unsupported {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "unsupported WAV encoding: {}", self.0)
    }
}
impl std::error::Error for Unsupported {}

// ---------------------------------------------------------------------------------------
// WAV / BWF / RF64
// ---------------------------------------------------------------------------------------

#[derive(Clone, Copy, Debug)]
enum WavKind {
    U8,
    I16,
    I24,
    I32,
    F32,
    F64,
}

pub struct WavReader {
    info: SourceInfo,
    file: BufReader<File>,
    kind: WavKind,
    block_align: usize,
    container_bytes: usize,
    frames_left: u64,
    buf: Vec<u8>,
}

fn u16le(b: &[u8]) -> u16 {
    u16::from_le_bytes([b[0], b[1]])
}
fn u32le(b: &[u8]) -> u32 {
    u32::from_le_bytes(b[0..4].try_into().unwrap())
}
fn u64le(b: &[u8]) -> u64 {
    u64::from_le_bytes(b[0..8].try_into().unwrap())
}

impl WavReader {
    pub fn open(path: &Path) -> Result<WavReader> {
        let mut f = File::open(path)?;
        let file_len = f.metadata()?.len();
        let mut hdr = [0u8; 12];
        f.read_exact(&mut hdr)?;
        let rf64 = &hdr[0..4] != b"RIFF";

        let mut ds64_data: Option<u64> = None;
        let mut fmt: Option<Vec<u8>> = None;
        let mut data: Option<(u64, u64)> = None; // (offset, len)
        let mut meta = Metadata::default();

        let mut pos = 12u64;
        while pos + 8 <= file_len {
            f.seek(SeekFrom::Start(pos))?;
            let mut ch = [0u8; 8];
            if f.read_exact(&mut ch).is_err() {
                break;
            }
            let id = [ch[0], ch[1], ch[2], ch[3]];
            let mut size = u32le(&ch[4..8]) as u64;
            let body = pos + 8;

            if &id == b"data" {
                if size == 0xFFFF_FFFF || (rf64 && ds64_data.is_some()) {
                    size = ds64_data.unwrap_or(file_len - body);
                }
                // Recorders that crashed or ran out of space leave a wrong size.
                let size = size.min(file_len - body);
                data = Some((body, size));
            } else {
                // Metadata chunks are small; don't read anything silly.
                let read_body = |f: &mut File, size: u64| -> Result<Vec<u8>> {
                    if size > 64 * 1024 * 1024 || body + size > file_len {
                        bail!("bad chunk size");
                    }
                    let mut v = vec![0u8; size as usize];
                    f.read_exact(&mut v)?;
                    Ok(v)
                };
                match &id {
                    b"ds64" => {
                        let v = read_body(&mut f, size)?;
                        if v.len() >= 24 {
                            ds64_data = Some(u64le(&v[8..16]));
                        }
                    }
                    b"fmt " => fmt = Some(read_body(&mut f, size)?),
                    b"bext" => meta.bext = read_body(&mut f, size).ok(),
                    b"iXML" => meta.ixml = read_body(&mut f, size).ok(),
                    b"LIST" => meta.list = read_body(&mut f, size).ok(),
                    b"axml" => meta.axml = read_body(&mut f, size).ok(),
                    b"_PMX" => meta.xmp = read_body(&mut f, size).ok(),
                    _ => {}
                }
            }
            pos = body + size + (size & 1);
        }

        let fmt = fmt.ok_or_else(|| anyhow!("WAV file has no fmt chunk"))?;
        let (data_off, data_len) = data.ok_or_else(|| anyhow!("WAV file has no audio data"))?;
        if fmt.len() < 16 {
            bail!("WAV fmt chunk is too short");
        }
        let mut tag = u16le(&fmt[0..2]);
        let channels = u16le(&fmt[2..4]);
        let sample_rate = u32le(&fmt[4..8]);
        let block_align = u16le(&fmt[12..14]) as usize;
        let container_bits = u16le(&fmt[14..16]);
        let mut valid_bits = container_bits;
        let mut channel_mask = None;
        if tag == 0xFFFE && fmt.len() >= 40 {
            let vb = u16le(&fmt[18..20]);
            if vb > 0 && vb <= container_bits {
                valid_bits = vb;
            }
            channel_mask = Some(u32le(&fmt[20..24]));
            tag = u16le(&fmt[24..26]);
        }
        if channels == 0 || sample_rate == 0 {
            bail!("WAV header has 0 channels or 0 Hz");
        }
        let container_bytes = if block_align >= channels as usize {
            block_align / channels as usize
        } else {
            (container_bits as usize).div_ceil(8)
        };
        let kind = match (tag, container_bytes) {
            (1, 1) => WavKind::U8,
            (1, 2) => WavKind::I16,
            (1, 3) => WavKind::I24,
            (1, 4) => WavKind::I32,
            (3, 4) => WavKind::F32,
            (3, 8) => WavKind::F64,
            _ => {
                return Err(Unsupported(format!("format {tag:#06x}, {container_bits} bits")).into())
            }
        };
        let block_align = container_bytes * channels as usize;
        let frames = data_len / block_align as u64;

        let mut file = BufReader::with_capacity(1 << 20, f);
        file.seek(SeekFrom::Start(data_off))?;

        let float = matches!(kind, WavKind::F32 | WavKind::F64);
        Ok(WavReader {
            info: SourceInfo {
                channels,
                sample_rate,
                frames: Some(frames),
                bits: if float { container_bits } else { valid_bits },
                float,
                container: if rf64 { "RF64".into() } else { "WAV".into() },
                channel_mask,
                meta,
            },
            file,
            kind,
            block_align,
            container_bytes,
            frames_left: frames,
            buf: Vec::new(),
        })
    }
}

impl AudioReader for WavReader {
    fn info(&self) -> &SourceInfo {
        &self.info
    }

    fn read(&mut self, out: &mut Vec<f64>, max_frames: usize) -> Result<usize> {
        let frames = (max_frames as u64).min(self.frames_left) as usize;
        if frames == 0 {
            return Ok(0);
        }
        let want = frames * self.block_align;
        self.buf.resize(want, 0);
        // Tolerate a truncated file: use whatever whole frames we get.
        let mut got = 0;
        while got < want {
            let n = self.file.read(&mut self.buf[got..])?;
            if n == 0 {
                break;
            }
            got += n;
        }
        let frames = got / self.block_align;
        if frames == 0 {
            self.frames_left = 0;
            return Ok(0);
        }
        self.frames_left -= frames as u64;
        let b = &self.buf[..frames * self.block_align];
        out.reserve(frames * self.info.channels as usize);
        let cb = self.container_bytes;
        match self.kind {
            WavKind::U8 => out.extend(b.iter().map(|&v| (v as f64 - 128.0) / 128.0)),
            WavKind::I16 => out.extend(
                b.chunks_exact(cb)
                    .map(|c| i16::from_le_bytes([c[0], c[1]]) as f64 / 32_768.0),
            ),
            WavKind::I24 => out
                .extend(b.chunks_exact(cb).map(|c| {
                    (i32::from_le_bytes([0, c[0], c[1], c[2]]) >> 8) as f64 / 8_388_608.0
                })),
            WavKind::I32 => out
                .extend(b.chunks_exact(cb).map(|c| {
                    i32::from_le_bytes([c[0], c[1], c[2], c[3]]) as f64 / 2_147_483_648.0
                })),
            WavKind::F32 => out.extend(
                b.chunks_exact(cb)
                    .map(|c| f32::from_le_bytes([c[0], c[1], c[2], c[3]]) as f64),
            ),
            WavKind::F64 => out.extend(
                b.chunks_exact(cb)
                    .map(|c| f64::from_le_bytes(c.try_into().unwrap())),
            ),
        }
        Ok(frames)
    }
}

// ---------------------------------------------------------------------------------------
// Everything else: FLAC, AIFF, MP3, AAC/M4A, ALAC, Ogg Vorbis, CAF, MKV
// ---------------------------------------------------------------------------------------

use symphonia::core::audio::SampleBuffer;
use symphonia::core::codecs::{Decoder, DecoderOptions, CODEC_TYPE_NULL};
use symphonia::core::errors::Error as SymError;
use symphonia::core::formats::{FormatOptions, FormatReader};
use symphonia::core::io::MediaSourceStream;
use symphonia::core::meta::MetadataOptions;
use symphonia::core::probe::Hint;

pub struct SymphoniaReader {
    info: SourceInfo,
    format: Box<dyn FormatReader>,
    decoder: Box<dyn Decoder>,
    track_id: u32,
    pending: Vec<f64>,
    pending_pos: usize,
    sbuf: Option<SampleBuffer<f64>>,
    eof: bool,
}

impl SymphoniaReader {
    pub fn open(path: &Path) -> Result<SymphoniaReader> {
        let file = File::open(path)?;
        let mss = MediaSourceStream::new(Box::new(file), Default::default());
        let mut hint = Hint::new();
        if let Some(ext) = path.extension().and_then(|e| e.to_str()) {
            hint.with_extension(ext);
        }
        let probed = symphonia::default::get_probe()
            .format(
                &hint,
                mss,
                &FormatOptions {
                    enable_gapless: true,
                    ..Default::default()
                },
                &MetadataOptions::default(),
            )
            .map_err(|e| anyhow!("not a supported audio file ({e})"))?;
        let format = probed.format;
        let track = format
            .tracks()
            .iter()
            .find(|t| {
                t.codec_params.codec != CODEC_TYPE_NULL && t.codec_params.sample_rate.is_some()
            })
            .ok_or_else(|| anyhow!("no audio track found"))?;
        let p = &track.codec_params;
        let decoder = symphonia::default::get_codecs()
            .make(p, &DecoderOptions::default())
            .map_err(|e| anyhow!("can't decode this codec ({e})"))?;
        let codec_name = symphonia::default::get_codecs()
            .get_codec(p.codec)
            .map(|d| d.short_name.to_ascii_uppercase())
            .unwrap_or_else(|| "?".into());
        let ext = path
            .extension()
            .and_then(|e| e.to_str())
            .unwrap_or("")
            .to_ascii_lowercase();
        let container = match (ext.as_str(), codec_name.as_str()) {
            ("aif" | "aiff" | "aifc", _) => "AIFF".to_string(),
            (_, c) if c.starts_with("PCM") => ext.to_ascii_uppercase(),
            (_, c) => c.to_string(),
        };
        use symphonia::core::sample::SampleFormat as SF;
        let float = matches!(p.sample_format, Some(SF::F32) | Some(SF::F64));
        let lossy = matches!(
            codec_name.as_str(),
            "MP3" | "MP2" | "MP1" | "AAC" | "VORBIS"
        );
        let bits = if lossy {
            0
        } else {
            p.bits_per_sample.unwrap_or(0) as u16
        };
        let bits = if bits == 0 && float { 32 } else { bits };
        let channels = p.channels.map(|c| c.count() as u16).unwrap_or(0);
        let info = SourceInfo {
            channels,
            sample_rate: p.sample_rate.unwrap_or(0),
            frames: p.n_frames,
            bits,
            float: float || lossy,
            container,
            channel_mask: None,
            meta: Metadata::default(),
        };
        let track_id = track.id;
        let mut r = SymphoniaReader {
            info,
            format,
            decoder,
            track_id,
            pending: Vec::new(),
            pending_pos: 0,
            sbuf: None,
            eof: false,
        };
        if r.info.channels == 0 {
            // Some formats only reveal the channel count after the first packet.
            r.decode_next()?;
            if r.info.channels == 0 {
                bail!("couldn't determine channel count");
            }
        }
        Ok(r)
    }

    /// Decodes one packet into `pending`. Returns false at end of stream.
    fn decode_next(&mut self) -> Result<bool> {
        loop {
            let packet = match self.format.next_packet() {
                Ok(p) => p,
                Err(SymError::IoError(e)) if e.kind() == std::io::ErrorKind::UnexpectedEof => {
                    return Ok(false)
                }
                Err(SymError::ResetRequired) => return Ok(false),
                Err(e) => return Err(anyhow!("read error: {e}")),
            };
            if packet.track_id() != self.track_id {
                continue;
            }
            match self.decoder.decode(&packet) {
                Ok(decoded) => {
                    let spec = *decoded.spec();
                    if self.info.channels == 0 {
                        self.info.channels = spec.channels.count() as u16;
                    }
                    let cap = decoded.capacity() as u64;
                    let need_new = self
                        .sbuf
                        .as_ref()
                        .map(|b| b.capacity() < cap as usize)
                        .unwrap_or(true);
                    if need_new {
                        self.sbuf = Some(SampleBuffer::<f64>::new(cap, spec));
                    }
                    let sb = self.sbuf.as_mut().unwrap();
                    sb.copy_interleaved_ref(decoded);
                    if self.pending_pos > 0 {
                        self.pending.drain(..self.pending_pos);
                        self.pending_pos = 0;
                    }
                    self.pending.extend_from_slice(sb.samples());
                    return Ok(true);
                }
                // A corrupt packet: skip it, like most players do.
                Err(SymError::DecodeError(_)) => continue,
                Err(SymError::IoError(e)) if e.kind() == std::io::ErrorKind::UnexpectedEof => {
                    return Ok(false)
                }
                Err(e) => return Err(anyhow!("decode error: {e}")),
            }
        }
    }
}

impl AudioReader for SymphoniaReader {
    fn info(&self) -> &SourceInfo {
        &self.info
    }

    fn read(&mut self, out: &mut Vec<f64>, max_frames: usize) -> Result<usize> {
        let ch = self.info.channels as usize;
        while self.pending.len() - self.pending_pos < max_frames * ch && !self.eof {
            if !self.decode_next()? {
                self.eof = true;
            }
        }
        let avail = (self.pending.len() - self.pending_pos) / ch;
        let n = avail.min(max_frames);
        out.extend_from_slice(&self.pending[self.pending_pos..self.pending_pos + n * ch]);
        self.pending_pos += n * ch;
        if self.pending_pos == self.pending.len() {
            self.pending.clear();
            self.pending_pos = 0;
        }
        Ok(n)
    }
}

/// Reads just the header information.
pub fn probe(path: &Path) -> Result<SourceInfo> {
    Ok(open(path)?.info().clone())
}

/// File extensions picked up when a folder is added.
pub const AUDIO_EXTENSIONS: &[&str] = &[
    "wav", "wave", "bwf", "rf64", "aif", "aiff", "aifc", "flac", "mp3", "m4a", "aac", "ogg", "oga",
    "caf", "mka",
];

pub fn is_audio_file(path: &Path) -> bool {
    let name = path.file_name().and_then(|n| n.to_str()).unwrap_or("");
    // Skip macOS "._" resource-fork files and other hidden files.
    if name.starts_with('.') {
        return false;
    }
    path.extension()
        .and_then(|e| e.to_str())
        .map(|e| AUDIO_EXTENSIONS.contains(&e.to_ascii_lowercase().as_str()))
        .unwrap_or(false)
}
