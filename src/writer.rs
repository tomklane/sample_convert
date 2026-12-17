//! Writers for WAV/BWF/RF64, AIFF/AIFF-C and FLAC.

use crate::metadata::Metadata;
use crate::settings::{Container, SampleFormat};
use anyhow::{anyhow, bail, Result};
use std::fs::File;
use std::io::{BufWriter, Seek, SeekFrom, Write};
use std::path::Path;

/// Converts f64 samples to integer, with optional TPDF dither, counting clipped samples.
pub struct Quantizer {
    bits: u16,
    dither: bool,
    rng: u64,
    pub clipped: u64,
}

impl Quantizer {
    pub fn new(bits: u16, dither: bool) -> Self {
        Quantizer {
            bits,
            dither,
            rng: 0x9E37_79B9_7F4A_7C15,
            clipped: 0,
        }
    }

    #[inline]
    fn rand(&mut self) -> f64 {
        // xorshift64*
        self.rng ^= self.rng >> 12;
        self.rng ^= self.rng << 25;
        self.rng ^= self.rng >> 27;
        (self.rng.wrapping_mul(0x2545_F491_4F6C_DD1D) >> 11) as f64 / (1u64 << 53) as f64
    }

    #[inline]
    pub fn quantize(&mut self, x: f64) -> i32 {
        let scale = (1u64 << (self.bits - 1)) as f64;
        let mut v = x * scale;
        if self.dither {
            v += self.rand() - self.rand(); // triangular, ±1 LSB
        }
        let v = v.round();
        let (lo, hi) = (-scale, scale - 1.0);
        if v > hi {
            if x * scale > hi + 0.5 {
                self.clipped += 1;
            }
            hi as i32
        } else if v < lo {
            if x * scale < lo - 0.5 {
                self.clipped += 1;
            }
            lo as i32
        } else {
            v as i32
        }
    }
}

pub trait AudioWriter {
    fn write(&mut self, interleaved: &[f64]) -> Result<()>;
    /// Finalises headers. Returns the number of clipped samples.
    fn finish(self: Box<Self>) -> Result<u64>;
}

pub struct WriterSpec<'a> {
    pub container: Container,
    pub channels: u16,
    pub sample_rate: u32,
    pub format: SampleFormat,
    pub dither: bool,
    pub channel_mask: Option<u32>,
    pub meta: &'a Metadata,
}

pub fn create(path: &Path, spec: &WriterSpec) -> Result<Box<dyn AudioWriter>> {
    Ok(match spec.container {
        Container::Wav => Box::new(WavWriter::create(path, spec)?),
        Container::Aiff => Box::new(AiffWriter::create(path, spec)?),
        Container::Flac => Box::new(FlacWriter::create(path, spec)?),
    })
}

/// Encodes samples to bytes in the given endianness.
fn encode(q: &mut Quantizer, fmt: SampleFormat, big_endian: bool, src: &[f64], out: &mut Vec<u8>) {
    out.clear();
    out.reserve(src.len() * fmt.bytes());
    macro_rules! put {
        ($v:expr) => {
            if big_endian {
                out.extend_from_slice(&$v.to_be_bytes())
            } else {
                out.extend_from_slice(&$v.to_le_bytes())
            }
        };
    }
    match fmt {
        SampleFormat::I16 => src.iter().for_each(|&x| put!(q.quantize(x) as i16)),
        SampleFormat::I24 => src.iter().for_each(|&x| {
            let b = q.quantize(x).to_le_bytes();
            if big_endian {
                out.extend_from_slice(&[b[2], b[1], b[0]]);
            } else {
                out.extend_from_slice(&b[0..3]);
            }
        }),
        SampleFormat::I32 => src.iter().for_each(|&x| put!(q.quantize(x))),
        SampleFormat::F32 => src.iter().for_each(|&x| put!(x as f32)),
        SampleFormat::F64 => src.iter().for_each(|&x| put!(x)),
    }
}

// ---------------------------------------------------------------------------------------
// WAV
// ---------------------------------------------------------------------------------------

/// Files bigger than this become RF64. Tiny in unit tests so the RF64 path is exercised.
fn rf64_threshold() -> u64 {
    if cfg!(test) {
        1 << 20
    } else {
        u32::MAX as u64 - 1
    }
}

const GUID_TAIL: [u8; 14] = [
    0x00, 0x00, 0x00, 0x00, 0x10, 0x00, 0x80, 0x00, 0x00, 0xAA, 0x00, 0x38, 0x9B, 0x71,
];

pub struct WavWriter {
    f: BufWriter<File>,
    fmt: SampleFormat,
    channels: u16,
    q: Quantizer,
    buf: Vec<u8>,
    data_size_pos: u64,
    fact_pos: Option<u64>,
    data_bytes: u64,
}

fn chunk(f: &mut impl Write, id: &[u8; 4], body: &[u8]) -> std::io::Result<()> {
    f.write_all(id)?;
    f.write_all(&(body.len() as u32).to_le_bytes())?;
    f.write_all(body)?;
    if body.len() % 2 == 1 {
        f.write_all(&[0])?;
    }
    Ok(())
}

impl WavWriter {
    pub fn create(path: &Path, s: &WriterSpec) -> Result<WavWriter> {
        let mut f = BufWriter::with_capacity(1 << 20, File::create(path)?);
        let fmt = s.format;
        let block_align = s.channels as u32 * fmt.bytes() as u32;
        f.write_all(b"RIFF\0\0\0\0WAVE")?;
        // Reserved space so the file can become RF64 if it passes 4 GB.
        chunk(&mut f, b"JUNK", &[0u8; 28])?;

        let mut body = Vec::with_capacity(40);
        let extensible = s.channels > 2;
        let tag: u16 = if extensible {
            0xFFFE
        } else if fmt.is_float() {
            3
        } else {
            1
        };
        body.extend_from_slice(&tag.to_le_bytes());
        body.extend_from_slice(&s.channels.to_le_bytes());
        body.extend_from_slice(&s.sample_rate.to_le_bytes());
        body.extend_from_slice(&(s.sample_rate * block_align).to_le_bytes());
        body.extend_from_slice(&(block_align as u16).to_le_bytes());
        body.extend_from_slice(&fmt.bits().to_le_bytes());
        if extensible {
            body.extend_from_slice(&22u16.to_le_bytes());
            body.extend_from_slice(&fmt.bits().to_le_bytes());
            body.extend_from_slice(&s.channel_mask.unwrap_or(0).to_le_bytes());
            body.extend_from_slice(&(if fmt.is_float() { 3u16 } else { 1u16 }).to_le_bytes());
            body.extend_from_slice(&GUID_TAIL);
        } else if fmt.is_float() {
            body.extend_from_slice(&0u16.to_le_bytes());
        }
        chunk(&mut f, b"fmt ", &body)?;

        let mut pos = 12 + 36 + 8 + body.len() as u64;
        let mut fact_pos = None;
        if fmt.is_float() {
            fact_pos = Some(pos + 8);
            chunk(&mut f, b"fact", &[0u8; 4])?;
            pos += 12;
        }
        let m = s.meta;
        for (id, data) in [
            (b"bext", &m.bext),
            (b"iXML", &m.ixml),
            (b"LIST", &m.list),
            (b"axml", &m.axml),
            (b"_PMX", &m.xmp),
        ] {
            if let Some(d) = data {
                chunk(&mut f, id, d)?;
                pos += 8 + d.len() as u64 + (d.len() as u64 & 1);
            }
        }
        f.write_all(b"data\0\0\0\0")?;
        Ok(WavWriter {
            f,
            fmt,
            channels: s.channels,
            q: Quantizer::new(fmt.bits(), s.dither),
            buf: Vec::new(),
            data_size_pos: pos + 4,
            fact_pos,
            data_bytes: 0,
        })
    }
}

impl AudioWriter for WavWriter {
    fn write(&mut self, x: &[f64]) -> Result<()> {
        encode(&mut self.q, self.fmt, false, x, &mut self.buf);
        self.f.write_all(&self.buf)?;
        self.data_bytes += self.buf.len() as u64;
        Ok(())
    }

    fn finish(mut self: Box<Self>) -> Result<u64> {
        if self.data_bytes % 2 == 1 {
            self.f.write_all(&[0])?;
        }
        let total = self.data_size_pos + 4 + self.data_bytes + (self.data_bytes & 1);
        let frames = self.data_bytes / (self.channels as u64 * self.fmt.bytes() as u64);
        let riff = total - 8;
        let f = &mut self.f;
        if riff > rf64_threshold() || self.data_bytes > rf64_threshold() {
            // RF64 (EBU Tech 3306): turn the JUNK chunk into ds64.
            f.seek(SeekFrom::Start(0))?;
            f.write_all(b"RF64")?;
            f.write_all(&u32::MAX.to_le_bytes())?;
            f.seek(SeekFrom::Start(12))?;
            f.write_all(b"ds64")?;
            f.write_all(&28u32.to_le_bytes())?;
            f.write_all(&riff.to_le_bytes())?;
            f.write_all(&self.data_bytes.to_le_bytes())?;
            f.write_all(&frames.to_le_bytes())?;
            f.write_all(&0u32.to_le_bytes())?;
            f.seek(SeekFrom::Start(self.data_size_pos))?;
            f.write_all(&u32::MAX.to_le_bytes())?;
            if let Some(p) = self.fact_pos {
                f.seek(SeekFrom::Start(p))?;
                f.write_all(&u32::MAX.to_le_bytes())?;
            }
        } else {
            f.seek(SeekFrom::Start(4))?;
            f.write_all(&(riff as u32).to_le_bytes())?;
            f.seek(SeekFrom::Start(self.data_size_pos))?;
            f.write_all(&(self.data_bytes as u32).to_le_bytes())?;
            if let Some(p) = self.fact_pos {
                f.seek(SeekFrom::Start(p))?;
                f.write_all(&(frames as u32).to_le_bytes())?;
            }
        }
        f.flush()?;
        Ok(self.q.clipped)
    }
}

// ---------------------------------------------------------------------------------------
// AIFF / AIFF-C
// ---------------------------------------------------------------------------------------

/// IEEE 754 80-bit extended, as used for the AIFF sample rate.
fn ext80(rate: u32) -> [u8; 10] {
    let mut out = [0u8; 10];
    if rate == 0 {
        return out;
    }
    let n = rate as u64;
    let shift = n.leading_zeros();
    let mant = n << shift;
    let exp = (16383 + 63 - shift) as u16;
    out[0..2].copy_from_slice(&exp.to_be_bytes());
    out[2..10].copy_from_slice(&mant.to_be_bytes());
    out
}

pub struct AiffWriter {
    f: BufWriter<File>,
    fmt: SampleFormat,
    channels: u16,
    q: Quantizer,
    buf: Vec<u8>,
    frames_pos: u64,
    ssnd_size_pos: u64,
    data_bytes: u64,
}

impl AiffWriter {
    pub fn create(path: &Path, s: &WriterSpec) -> Result<AiffWriter> {
        let mut f = BufWriter::with_capacity(1 << 20, File::create(path)?);
        let fmt = s.format;
        let aifc = fmt.is_float();
        f.write_all(b"FORM\0\0\0\0")?;
        f.write_all(if aifc { b"AIFC" } else { b"AIFF" })?;
        let mut pos = 12u64;
        if aifc {
            f.write_all(b"FVER")?;
            f.write_all(&4u32.to_be_bytes())?;
            f.write_all(&0xA280_5140u32.to_be_bytes())?;
            pos += 12;
        }
        let mut comm = Vec::new();
        comm.extend_from_slice(&s.channels.to_be_bytes());
        let frames_pos = pos + 8 + 2;
        comm.extend_from_slice(&0u32.to_be_bytes());
        comm.extend_from_slice(&fmt.bits().to_be_bytes());
        comm.extend_from_slice(&ext80(s.sample_rate));
        if aifc {
            let (code, name): (&[u8; 4], &str) = if fmt == SampleFormat::F64 {
                (b"fl64", "64-bit floating point")
            } else {
                (b"fl32", "32-bit floating point")
            };
            comm.extend_from_slice(code);
            comm.push(name.len() as u8);
            comm.extend_from_slice(name.as_bytes());
            if (name.len() + 1) % 2 == 1 {
                comm.push(0);
            }
        }
        f.write_all(b"COMM")?;
        f.write_all(&(comm.len() as u32).to_be_bytes())?;
        f.write_all(&comm)?;
        pos += 8 + comm.len() as u64;
        f.write_all(b"SSND\0\0\0\0")?;
        f.write_all(&[0u8; 8])?; // offset, block size
        Ok(AiffWriter {
            f,
            fmt,
            channels: s.channels,
            q: Quantizer::new(fmt.bits(), s.dither),
            buf: Vec::new(),
            frames_pos,
            ssnd_size_pos: pos + 4,
            data_bytes: 0,
        })
    }
}

impl AudioWriter for AiffWriter {
    fn write(&mut self, x: &[f64]) -> Result<()> {
        encode(&mut self.q, self.fmt, true, x, &mut self.buf);
        self.f.write_all(&self.buf)?;
        self.data_bytes += self.buf.len() as u64;
        Ok(())
    }

    fn finish(mut self: Box<Self>) -> Result<u64> {
        if self.data_bytes % 2 == 1 {
            self.f.write_all(&[0])?;
        }
        let ssnd = self.data_bytes + 8;
        let total = self.ssnd_size_pos + 4 + ssnd + (self.data_bytes & 1);
        if total - 8 > u32::MAX as u64 {
            bail!("AIFF files can't be larger than 4 GB; use WAV (RF64) for this file");
        }
        let frames = self.data_bytes / (self.channels as u64 * self.fmt.bytes() as u64);
        let f = &mut self.f;
        f.seek(SeekFrom::Start(4))?;
        f.write_all(&((total - 8) as u32).to_be_bytes())?;
        f.seek(SeekFrom::Start(self.frames_pos))?;
        f.write_all(&(frames as u32).to_be_bytes())?;
        f.seek(SeekFrom::Start(self.ssnd_size_pos))?;
        f.write_all(&(ssnd as u32).to_be_bytes())?;
        f.flush()?;
        Ok(self.q.clipped)
    }
}

// ---------------------------------------------------------------------------------------
// FLAC (streamed frame by frame, STREAMINFO patched at the end)
// ---------------------------------------------------------------------------------------

use flacenc::bitsink::ByteSink;
use flacenc::component::{BitRepr, Stream};

fn flac_bytes<T: BitRepr>(x: &T) -> Result<Vec<u8>> {
    let mut sink = ByteSink::new();
    x.write(&mut sink)
        .map_err(|e| anyhow!("FLAC write: {e:?}"))?;
    Ok(sink.into_inner())
}
use flacenc::error::Verify;
use flacenc::source::{Context as FlacContext, Fill, FrameBuf};

const FLAC_BLOCK: usize = 4096;

pub struct FlacWriter {
    f: BufWriter<File>,
    channels: usize,
    q: Quantizer,
    config: flacenc::error::Verified<flacenc::config::Encoder>,
    stream: Stream,
    fb: FrameBuf,
    ctx: FlacContext,
    pending: Vec<i32>,
    header_len: usize,
}

impl FlacWriter {
    pub fn create(path: &Path, s: &WriterSpec) -> Result<FlacWriter> {
        let bits = s.format.bits() as usize;
        if !Container::Flac.supports(s.format) {
            bail!("FLAC supports 16 or 24-bit only");
        }
        if s.channels > 8 {
            bail!("FLAC supports at most 8 channels");
        }
        let channels = s.channels as usize;
        let config = flacenc::config::Encoder::default()
            .into_verified()
            .map_err(|(_, e)| anyhow!("FLAC config: {e:?}"))?;
        let mut stream = Stream::new(s.sample_rate as usize, channels, bits)
            .map_err(|e| anyhow!("FLAC: {e:?}"))?;
        stream
            .stream_info_mut()
            .set_block_sizes(FLAC_BLOCK, FLAC_BLOCK)
            .map_err(|e| anyhow!("FLAC: {e:?}"))?;
        let header = flac_bytes(&stream)?;
        let mut f = BufWriter::with_capacity(1 << 20, File::create(path)?);
        f.write_all(&header)?;
        Ok(FlacWriter {
            f,
            channels,
            q: Quantizer::new(bits as u16, s.dither),
            config,
            stream,
            fb: FrameBuf::with_size(channels, FLAC_BLOCK).map_err(|e| anyhow!("FLAC: {e:?}"))?,
            ctx: FlacContext::new(bits, channels),
            pending: Vec::with_capacity(FLAC_BLOCK * channels),
            header_len: header.len(),
        })
    }

    fn encode_block(&mut self) -> Result<()> {
        if self.pending.is_empty() {
            return Ok(());
        }
        if self.pending.len() < FLAC_BLOCK * self.channels {
            // Last, short block.
            self.fb = FrameBuf::with_size(self.channels, self.pending.len() / self.channels)
                .map_err(|e| anyhow!("FLAC: {e:?}"))?;
        }
        self.fb
            .fill_interleaved(&self.pending)
            .map_err(|e| anyhow!("FLAC: {e:?}"))?;
        self.ctx
            .fill_interleaved(&self.pending)
            .map_err(|e| anyhow!("FLAC: {e:?}"))?;
        let n = self.ctx.current_frame_number().unwrap_or(0);
        let frame =
            flacenc::encode_fixed_size_frame(&self.config, &self.fb, n, self.stream.stream_info())
                .map_err(|e| anyhow!("FLAC encode: {e:?}"))?;
        self.stream.stream_info_mut().update_frame_info(&frame);
        self.f.write_all(&flac_bytes(&frame)?)?;
        self.pending.clear();
        Ok(())
    }
}

impl AudioWriter for FlacWriter {
    fn write(&mut self, x: &[f64]) -> Result<()> {
        let full = FLAC_BLOCK * self.channels;
        for &s in x {
            let v = self.q.quantize(s);
            self.pending.push(v);
            if self.pending.len() == full {
                self.encode_block()?;
            }
        }
        Ok(())
    }

    fn finish(mut self: Box<Self>) -> Result<u64> {
        self.encode_block()?;
        let md5 = self.ctx.md5_digest();
        let total = self.ctx.total_samples();
        let info = self.stream.stream_info_mut();
        info.set_md5_digest(&md5);
        info.set_total_samples(total);
        // The minimum block size excludes the final short block (FLAC spec); a stream of a
        // single short block uses its own size for both, like the reference encoder.
        let bs = total.clamp(16, FLAC_BLOCK);
        info.set_block_sizes(bs, bs)
            .map_err(|e| anyhow!("FLAC: {e:?}"))?;
        let header = flac_bytes(&self.stream)?;
        if header.len() != self.header_len {
            bail!("FLAC header size changed");
        }
        self.f.seek(SeekFrom::Start(0))?;
        self.f.write_all(&header)?;
        self.f.flush()?;
        Ok(self.q.clipped)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ext80_rates() {
        // 44100 Hz is the classic example: 40 0E AC 44 00 00 00 00 00 00
        assert_eq!(ext80(44_100), [0x40, 0x0E, 0xAC, 0x44, 0, 0, 0, 0, 0, 0]);
        assert_eq!(ext80(48_000), [0x40, 0x0E, 0xBB, 0x80, 0, 0, 0, 0, 0, 0]);
    }

    #[test]
    fn big_files_become_rf64() {
        let dir = std::env::temp_dir().join("sc_rf64_test");
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("big.wav");
        let mut bext = vec![0u8; 602];
        bext[338..346].copy_from_slice(&123_456u64.to_le_bytes());
        let meta = Metadata {
            bext: Some(bext),
            ..Default::default()
        };
        let spec = WriterSpec {
            container: Container::Wav,
            channels: 2,
            sample_rate: 48_000,
            format: SampleFormat::I24,
            dither: false,
            channel_mask: None,
            meta: &meta,
        };
        let mut w = create(&path, &spec).unwrap();
        let frames = 300_000; // 1.8 MB > the 1 MB test threshold
        let x: Vec<f64> = (0..frames * 2)
            .map(|i| ((i / 2) as f64 * 0.01).sin() * 0.5)
            .collect();
        w.write(&x).unwrap();
        w.finish().unwrap();
        let head = std::fs::read(&path).unwrap();
        assert_eq!(&head[0..4], b"RF64");
        assert_eq!(&head[12..16], b"ds64");
        let mut r = crate::reader::open(&path).unwrap();
        assert_eq!(r.info().container, "RF64");
        assert_eq!(r.info().frames, Some(frames as u64));
        assert_eq!(r.info().meta.time_reference(), Some(123_456));
        let mut back = Vec::new();
        while r.read(&mut back, 65536).unwrap() > 0 {}
        assert_eq!(back.len(), x.len());
        let err = back
            .iter()
            .zip(&x)
            .map(|(a, b)| (a - b).abs())
            .fold(0.0, f64::max);
        assert!(err < 1.0 / 8_000_000.0, "24-bit round trip error {err}");
    }

    #[test]
    fn quantize_clips() {
        let mut q = Quantizer::new(16, false);
        assert_eq!(q.quantize(1.5), 32767);
        assert_eq!(q.quantize(-1.0), -32768);
        assert_eq!(q.quantize(0.5), 16384);
        assert_eq!(q.clipped, 1);
    }
}
