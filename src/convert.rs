//! Converting one file, start to finish.

use crate::metadata::Metadata;
use crate::reader::{self, SourceInfo};
use crate::resample::Pipeline;
use crate::settings::{rate_label, Container, Existing, OutputLocation, SampleFormat, Settings};
use crate::writer::{self, WriterSpec};
use anyhow::{bail, Context, Result};
use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Mutex;

/// Output paths already used in this batch, so two sources with the same name
/// (e.g. take1.wav and take1.flac) don't overwrite each other.
#[derive(Default)]
pub struct Reserved(Mutex<HashSet<PathBuf>>);

#[derive(Debug, Clone)]
pub enum Outcome {
    Converted {
        output: PathBuf,
        warnings: Vec<String>,
    },
    Skipped(String),
}

/// What the output of a source will be.
pub fn output_format(info: &SourceInfo, s: &Settings) -> (u32, SampleFormat) {
    let rate = s.target_rate.unwrap_or(info.sample_rate);
    let fmt = s
        .format
        .unwrap_or_else(|| SampleFormat::from_source(info.bits, info.float));
    (rate, s.container.coerce(fmt))
}

/// True if the source already matches the output container, rate and format.
pub fn already_matches(info: &SourceInfo, s: &Settings) -> bool {
    let (rate, fmt) = output_format(info, s);
    let container_ok = match s.container {
        Container::Wav => info.container == "WAV" || info.container == "RF64",
        Container::Aiff => info.container == "AIFF",
        Container::Flac => info.container == "FLAC",
    };
    container_ok
        && rate == info.sample_rate
        && SampleFormat::from_source(info.bits, info.float) == fmt
        && info.bits != 0
}

fn expand_template(t: &str, rate: u32, fmt: SampleFormat, s: &Settings) -> String {
    let rate_s = if s.target_rate.is_some() {
        rate_label(rate)
    } else {
        "converted".into()
    };
    let name = t
        .replace("{rate}", &rate_s)
        .replace("{format}", fmt.short_label())
        .replace("{type}", s.container.ext());
    // No path tricks in a subfolder name.
    let name: String = name
        .chars()
        .filter(|c| !matches!(c, '/' | '\\' | ':'))
        .collect();
    let name = name.trim().trim_matches('.').to_string();
    if name.is_empty() {
        "converted".into()
    } else {
        name
    }
}

/// The output subfolder name for the current settings, if writing next to the sources.
pub fn subfolder_name(s: &Settings, rate: u32, fmt: SampleFormat) -> Option<String> {
    match &s.location {
        OutputLocation::Subfolder(t) => Some(expand_template(t, rate, fmt, s)),
        OutputLocation::Folder(_) => None,
    }
}

/// Where `input` will be written. `base` is the folder it was found under, if it came
/// from a dropped folder (used to mirror the structure).
pub fn output_path(input: &Path, base: Option<&Path>, info: &SourceInfo, s: &Settings) -> PathBuf {
    let (rate, fmt) = output_format(info, s);
    let stem = input.file_stem().unwrap_or_default().to_string_lossy();
    let file = format!("{stem}.{}", s.container.ext());
    match &s.location {
        OutputLocation::Subfolder(t) => {
            let dir = input.parent().unwrap_or(Path::new("."));
            dir.join(expand_template(t, rate, fmt, s)).join(file)
        }
        OutputLocation::Folder(root) => {
            let rel = base
                .and_then(|b| input.parent()?.strip_prefix(b).ok())
                .map(Path::to_path_buf)
                .unwrap_or_default();
            root.join(rel).join(file)
        }
    }
}

/// `name (1).ext`, `name (2).ext`… — the first that doesn't exist and isn't taken.
fn numbered(path: &Path, used: &HashSet<PathBuf>) -> PathBuf {
    let stem = path
        .file_stem()
        .unwrap_or_default()
        .to_string_lossy()
        .to_string();
    let ext = path
        .extension()
        .unwrap_or_default()
        .to_string_lossy()
        .to_string();
    (1..)
        .map(|i| path.with_file_name(format!("{stem} ({i}).{ext}")))
        .find(|p| !p.exists() && !used.contains(p))
        .unwrap()
}

/// Converts one file. `progress` gets 0..1; set `cancel` to stop.
pub fn convert_file(
    input: &Path,
    base: Option<&Path>,
    s: &Settings,
    progress: &mut dyn FnMut(f32),
    cancel: &AtomicBool,
    reserved: &Reserved,
) -> Result<Outcome> {
    let reader = reader::open(input)?;
    let info = reader.info().clone();
    let (rate, fmt) = output_format(&info, s);

    if s.skip_matching && already_matches(&info, s) {
        return Ok(Outcome::Skipped(format!(
            "already {} {}",
            crate::settings::rate_display(rate),
            fmt.short_label()
        )));
    }
    if let Some(sub) = subfolder_name(s, rate, fmt) {
        // Don't reconvert our own output when a folder is re-added.
        if input
            .parent()
            .and_then(|p| p.file_name())
            .map(|n| n == sub.as_str())
            == Some(true)
        {
            return Ok(Outcome::Skipped("inside an output folder".into()));
        }
    }
    if s.container == Container::Flac && info.channels > 8 {
        bail!(
            "FLAC supports at most 8 channels; this file has {}",
            info.channels
        );
    }

    let mut out = output_path(input, base, &info, s);
    {
        let mut used = reserved.0.lock().unwrap();
        let clash = |p: &Path, used: &HashSet<PathBuf>| {
            used.contains(p)
                || used.contains(&p.with_extension(format!("{}.partial", s.container.ext())))
        };
        if clash(&out, &used) {
            // Another file in this batch has the same name: number this one.
            let base_out = out.clone();
            let stem = base_out
                .file_stem()
                .unwrap_or_default()
                .to_string_lossy()
                .to_string();
            let ext = s.container.ext();
            out = (1..)
                .map(|i| base_out.with_file_name(format!("{stem} ({i}).{ext}")))
                .find(|p| !clash(p, &used) && (s.existing == Existing::Overwrite || !p.exists()))
                .unwrap();
        } else if out.exists() {
            match s.existing {
                Existing::Skip => return Ok(Outcome::Skipped("output already exists".into())),
                Existing::Rename => out = numbered(&out, &used),
                Existing::Overwrite => {}
            }
        }
        used.insert(out.clone());
    }
    if let (Ok(a), Ok(b)) = (input.canonicalize(), out.canonicalize()) {
        if a == b {
            bail!("output would overwrite the original file");
        }
    }
    if let Some(dir) = out.parent() {
        std::fs::create_dir_all(dir).with_context(|| format!("can't create {}", dir.display()))?;
    }

    let mut warnings = Vec::new();
    let meta = if s.keep_metadata && s.container == Container::Wav {
        info.meta
            .for_output(info.sample_rate, rate, fmt.bits(), info.channels)
    } else {
        if !info.meta.is_empty() && s.keep_metadata {
            warnings.push(format!(
                "BWF/iXML metadata (timecode) isn't kept in {} files",
                s.container.label()
            ));
        }
        Metadata::default()
    };
    let src_fmt = SampleFormat::from_source(info.bits, info.float);
    let resampled = rate != info.sample_rate;
    // Dither only when precision is actually reduced.
    let reduces = !fmt.is_float()
        && (resampled
            || info.float
            || info.bits == 0
            || fmt.bits() < info.bits
            || src_fmt.bits() > fmt.bits());
    if s.format.is_none() && fmt != src_fmt {
        warnings.push(format!(
            "{} can't hold {}; wrote {}",
            s.container.label(),
            src_fmt.label(),
            fmt.label()
        ));
    }

    let tmp = out.with_extension(format!("{}.partial", s.container.ext()));
    let spec = WriterSpec {
        container: s.container,
        channels: info.channels,
        sample_rate: rate,
        format: fmt,
        dither: s.dither && reduces,
        channel_mask: info.channel_mask,
        meta: &meta,
    };
    let result = (|| -> Result<u64> {
        let mut pipe = Pipeline::new(reader, rate)?;
        let mut w = writer::create(&tmp, &spec)?;
        let mut buf = Vec::with_capacity(16384 * info.channels as usize);
        loop {
            if cancel.load(Ordering::Relaxed) {
                bail!("cancelled");
            }
            buf.clear();
            if pipe.next_block(&mut buf, 16384)? == 0 {
                break;
            }
            w.write(&buf)?;
            progress(pipe.progress());
        }
        w.finish()
    })();
    match result {
        Ok(clipped) => {
            std::fs::rename(&tmp, &out)?;
            if clipped > 0 {
                warnings.push(format!("{clipped} samples clipped (source was over 0 dBFS); use a float format to keep them"));
            }
            progress(1.0);
            Ok(Outcome::Converted {
                output: out,
                warnings,
            })
        }
        Err(e) => {
            let _ = std::fs::remove_file(&tmp);
            Err(e)
        }
    }
}
