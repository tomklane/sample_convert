//! Streaming resampling. Output length is exactly `round(input * out_rate / in_rate)` and the
//! filter delay is removed, so converted files stay in sync with the originals.

use crate::reader::AudioReader;
use anyhow::{anyhow, Result};
use rubato::{
    calculate_cutoff, FftFixedIn, SincFixedIn, SincInterpolationParameters, SincInterpolationType,
    VecResampler, WindowFunction,
};

const CHUNK: usize = 1024;

fn gcd(mut a: u64, mut b: u64) -> u64 {
    while b != 0 {
        (a, b) = (b, a % b);
    }
    a
}

/// FFT sizes above this use the sinc fallback (the FFT needs sizes of in/gcd and out/gcd).
const MAX_FFT_RATIO: u64 = 8192;

/// Builds the resampler. Common rate pairs use rubato's FFT resampler, which measures
/// within 120 dB of an ideal band-limited resample. Odd ratios like 47999 → 48000 would
/// need enormous FFTs, so they use a long windowed-sinc filter instead.
pub fn make_resampler(
    in_rate: u32,
    out_rate: u32,
    channels: usize,
) -> Result<(Box<dyn VecResampler<f64>>, Align)> {
    let g = gcd(in_rate as u64, out_rate as u64);
    let (fin, fout) = (in_rate as u64 / g, out_rate as u64 / g);
    if fin <= MAX_FFT_RATIO && fout <= MAX_FFT_RATIO {
        let r = FftFixedIn::<f64>::new(in_rate as usize, out_rate as usize, CHUNK, 2, channels)
            .map_err(|e| anyhow!("resampler: {e}"))?;
        let delay = r.output_delay();
        return Ok((
            Box::new(r),
            Align {
                pad_in: 0,
                skip_out: delay,
            },
        ));
    }
    let window = WindowFunction::BlackmanHarris2;
    let sinc_len = 512;
    let params = SincInterpolationParameters {
        sinc_len,
        f_cutoff: calculate_cutoff(sinc_len, window),
        interpolation: SincInterpolationType::Cubic,
        oversampling_factor: 512,
        window,
    };
    let r = SincFixedIn::<f64>::new(
        out_rate as f64 / in_rate as f64,
        1.0,
        params,
        CHUNK,
        channels,
    )
    .map_err(|e| anyhow!("resampler: {e}"))?;
    // Rubato's sinc resamplers place output k at input time (k+1)/ratio − 1, i.e. a fixed
    // fractional offset of 1/ratio − 1 input samples. Padding the input with in/gcd − 1 zeros
    // and dropping out/gcd − 1 outputs cancels it exactly (k ↦ k/ratio).
    Ok((
        Box::new(r),
        Align {
            pad_in: (fin - 1) as usize,
            skip_out: (fout - 1) as usize,
        },
    ))
}

/// How to line the resampler output up with the input.
#[derive(Clone, Copy, Debug)]
pub struct Align {
    pub pad_in: usize,
    pub skip_out: usize,
}

/// Pulls audio from a reader, resampling if needed.
pub struct Pipeline {
    reader: Box<dyn AudioReader>,
    channels: usize,
    in_rate: u32,
    out_rate: u32,
    rs: Option<Box<dyn VecResampler<f64>>>,
    /// Planar input waiting for the resampler.
    planar: Vec<Vec<f64>>,
    /// Interleaved output ready to hand out.
    out: Vec<f64>,
    out_pos: usize,
    skip: usize,
    tmp: Vec<f64>,
    frames_in: u64,
    frames_out: u64,
    eof: bool,
    done: bool,
    flushes: usize,
}

impl Pipeline {
    pub fn new(reader: Box<dyn AudioReader>, out_rate: u32) -> Result<Pipeline> {
        let info = reader.info();
        let channels = info.channels as usize;
        let in_rate = info.sample_rate;
        let (rs, align) = if in_rate != out_rate {
            let (r, a) = make_resampler(in_rate, out_rate, channels)?;
            (Some(r), a)
        } else {
            (
                None,
                Align {
                    pad_in: 0,
                    skip_out: 0,
                },
            )
        };
        let skip = align.skip_out;
        Ok(Pipeline {
            reader,
            channels,
            in_rate,
            out_rate,
            rs,
            planar: vec![vec![0.0; align.pad_in]; channels],
            out: Vec::new(),
            out_pos: 0,
            skip,
            tmp: Vec::new(),
            frames_in: 0,
            frames_out: 0,
            eof: false,
            done: false,
            flushes: 0,
        })
    }

    pub fn channels(&self) -> usize {
        self.channels
    }

    /// Fraction of the input consumed so far.
    pub fn progress(&self) -> f32 {
        match self.reader.info().frames {
            Some(n) if n > 0 => (self.frames_in as f64 / n as f64).min(1.0) as f32,
            _ => 0.0,
        }
    }

    /// Output length once the whole input has been read.
    fn expected_out(&self) -> u64 {
        crate::metadata::rescale(self.frames_in, self.in_rate, self.out_rate)
    }

    /// Appends up to `max_frames` interleaved output frames to `dst`. Returns 0 when finished.
    pub fn next_block(&mut self, dst: &mut Vec<f64>, max_frames: usize) -> Result<usize> {
        let ch = self.channels;
        if self.rs.is_none() {
            let n = self.reader.read(dst, max_frames)?;
            self.frames_in += n as u64;
            self.frames_out += n as u64;
            return Ok(n);
        }
        while (self.out.len() - self.out_pos) / ch < max_frames && !self.done {
            self.step()?;
        }
        let avail = (self.out.len() - self.out_pos) / ch;
        let n = avail.min(max_frames);
        dst.extend_from_slice(&self.out[self.out_pos..self.out_pos + n * ch]);
        self.out_pos += n * ch;
        if self.out_pos == self.out.len() {
            self.out.clear();
            self.out_pos = 0;
        } else if self.out_pos > (1 << 16) {
            self.out.drain(..self.out_pos);
            self.out_pos = 0;
        }
        Ok(n)
    }

    /// Runs the resampler once.
    fn step(&mut self) -> Result<()> {
        let ch = self.channels;
        let need = self.rs.as_ref().unwrap().input_frames_next();

        // Top up the planar input buffer.
        while !self.eof && self.planar[0].len() < need {
            self.tmp.clear();
            let want = need - self.planar[0].len();
            let n = self.reader.read(&mut self.tmp, want)?;
            if n == 0 {
                self.eof = true;
                break;
            }
            self.frames_in += n as u64;
            for (i, s) in self.tmp.iter().enumerate() {
                self.planar[i % ch].push(*s);
            }
        }

        let rs = self.rs.as_mut().unwrap();
        let produced = if self.planar[0].len() >= need {
            let r = rs
                .process(&self.planar, None)
                .map_err(|e| anyhow!("resample: {e}"))?;
            for c in &mut self.planar {
                c.drain(..need);
            }
            r
        } else if !self.planar[0].is_empty() {
            let r = rs
                .process_partial(Some(&self.planar), None)
                .map_err(|e| anyhow!("resample: {e}"))?;
            for c in &mut self.planar {
                c.clear();
            }
            r
        } else {
            // Input exhausted: flush the filter tail.
            self.flushes += 1;
            rs.process_partial(None, None)
                .map_err(|e| anyhow!("resample: {e}"))?
        };

        let frames = produced.first().map(|c| c.len()).unwrap_or(0);
        let mut start = 0;
        if self.skip > 0 {
            start = self.skip.min(frames);
            self.skip -= start;
        }
        let mut end = frames;
        if self.eof {
            let left = self.expected_out().saturating_sub(self.frames_out) as usize;
            end = end.min(start + left);
        }
        if end > start {
            self.out.reserve((end - start) * ch);
            for i in start..end {
                for c in &produced {
                    self.out.push(c[i]);
                }
            }
            self.frames_out += (end - start) as u64;
        }
        if self.eof
            && self.planar[0].is_empty()
            && (self.frames_out >= self.expected_out() || self.flushes > 64)
        {
            self.done = true;
        }
        Ok(())
    }
}
