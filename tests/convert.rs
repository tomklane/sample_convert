//! End-to-end tests: synthesise files, convert them, read them back.

use sample_convert::convert::{convert_file, Outcome, Reserved};
use sample_convert::metadata::Metadata;
use sample_convert::reader;
use sample_convert::settings::*;
use sample_convert::writer::{self, WriterSpec};
use std::path::{Path, PathBuf};
use std::sync::atomic::AtomicBool;

fn tmpdir(name: &str) -> PathBuf {
    let d = std::env::temp_dir().join("sample_convert_tests").join(name);
    let _ = std::fs::remove_dir_all(&d);
    std::fs::create_dir_all(&d).unwrap();
    d
}

/// Channel c is a sine at 440·(c+1) Hz.
fn make_source(
    path: &Path,
    rate: u32,
    channels: u16,
    secs: f64,
    fmt: SampleFormat,
    meta: &Metadata,
) {
    let spec = WriterSpec {
        container: Container::Wav,
        channels,
        sample_rate: rate,
        format: fmt,
        dither: false,
        channel_mask: None,
        meta,
    };
    let mut w = writer::create(path, &spec).unwrap();
    let n = (rate as f64 * secs) as usize;
    let mut x = Vec::with_capacity(n * channels as usize);
    for i in 0..n {
        for c in 0..channels {
            let f = 440.0 * (c + 1) as f64;
            x.push(0.5 * (2.0 * std::f64::consts::PI * f * i as f64 / rate as f64).sin());
        }
    }
    w.write(&x).unwrap();
    w.finish().unwrap();
}

fn read_all(path: &Path) -> (reader::SourceInfo, Vec<f64>) {
    let mut r = reader::open(path).unwrap();
    let info = r.info().clone();
    let mut v = Vec::new();
    while r.read(&mut v, 65536).unwrap() > 0 {}
    (info, v)
}

/// Worst error against the ideal sines, ignoring the edges.
fn sine_error(x: &[f64], rate: u32, channels: usize) -> f64 {
    let n = x.len() / channels;
    let mut worst = 0.0f64;
    for i in n / 10..n * 9 / 10 {
        for c in 0..channels {
            let f = 440.0 * (c + 1) as f64;
            let ideal = 0.5 * (2.0 * std::f64::consts::PI * f * i as f64 / rate as f64).sin();
            worst = worst.max((x[i * channels + c] - ideal).abs());
        }
    }
    worst
}

fn bwf(timeref: u64) -> Metadata {
    let mut bext = vec![0u8; 602];
    bext[338..346].copy_from_slice(&timeref.to_le_bytes());
    Metadata {
        bext: Some(bext),
        ..Default::default()
    }
}

fn run(input: &Path, s: &Settings) -> Outcome {
    convert_file(
        input,
        None,
        s,
        &mut |_| {},
        &AtomicBool::new(false),
        &Reserved::default(),
    )
    .unwrap()
}

#[test]
fn ambeo_96k_float_to_48k_keeps_channels_and_timecode() {
    let d = tmpdir("ambeo");
    let src = d.join("ambeo.wav");
    make_source(
        &src,
        96_000,
        4,
        1.0,
        SampleFormat::F32,
        &bwf(36_000 * 96_000),
    );
    let s = Settings {
        location: OutputLocation::Folder(d.join("out")),
        ..Default::default()
    };
    let Outcome::Converted { output, .. } = run(&src, &s) else {
        panic!("skipped")
    };
    let (info, x) = read_all(&output);
    assert_eq!(info.sample_rate, 48_000);
    assert_eq!(info.channels, 4);
    assert!(info.float && info.bits == 32, "format kept");
    assert_eq!(info.frames, Some(48_000), "exact length");
    assert_eq!(
        info.meta.time_reference(),
        Some(36_000 * 48_000),
        "10:00:00 stays 10:00:00"
    );
    let err = sine_error(&x, 48_000, 4);
    assert!(err < 1e-5, "error {err}");
}

#[test]
fn cd_rate_to_48k_24bit_is_accurate() {
    let d = tmpdir("cd");
    let src = d.join("lav.wav");
    make_source(
        &src,
        44_100,
        1,
        1.0,
        SampleFormat::I24,
        &bwf(36_000 * 44_100),
    );
    let s = Settings {
        location: OutputLocation::Folder(d.join("out")),
        ..Default::default()
    };
    let Outcome::Converted { output, .. } = run(&src, &s) else {
        panic!()
    };
    let (info, x) = read_all(&output);
    assert_eq!(
        (info.sample_rate, info.bits, info.frames),
        (48_000, 24, Some(48_000))
    );
    assert_eq!(info.meta.time_reference(), Some(36_000 * 48_000));
    let err = sine_error(&x, 48_000, 1);
    assert!(err < 1e-5, "error {err}");
}

#[test]
fn already_48k_is_skipped() {
    let d = tmpdir("skip");
    let src = d.join("ok.wav");
    make_source(
        &src,
        48_000,
        2,
        0.2,
        SampleFormat::I24,
        &Metadata::default(),
    );
    let s = Settings {
        location: OutputLocation::Folder(d.join("out")),
        ..Default::default()
    };
    assert!(matches!(run(&src, &s), Outcome::Skipped(_)));
}

#[test]
fn flac_is_lossless_and_aiff_reads_back() {
    let d = tmpdir("flac");
    let src = d.join("st.wav");
    make_source(
        &src,
        48_000,
        2,
        0.5,
        SampleFormat::I24,
        &Metadata::default(),
    );
    let (_, orig) = read_all(&src);
    for c in [Container::Flac, Container::Aiff] {
        let s = Settings {
            target_rate: None,
            container: c,
            location: OutputLocation::Folder(d.join(c.ext())),
            ..Default::default()
        };
        let Outcome::Converted { output, .. } = run(&src, &s) else {
            panic!()
        };
        let (info, x) = read_all(&output);
        assert_eq!(info.bits, 24, "{c:?}");
        assert_eq!(x.len(), orig.len(), "{c:?}");
        assert!(
            x.iter().zip(&orig).all(|(a, b)| a == b),
            "{c:?} must be bit-exact"
        );
    }
}

#[test]
fn to_16bit_with_dither_stays_close() {
    let d = tmpdir("dither");
    let src = d.join("in.wav");
    make_source(
        &src,
        96_000,
        2,
        0.5,
        SampleFormat::I24,
        &Metadata::default(),
    );
    let s = Settings {
        target_rate: Some(44_100),
        format: Some(SampleFormat::I16),
        location: OutputLocation::Folder(d.join("out")),
        ..Default::default()
    };
    let Outcome::Converted { output, .. } = run(&src, &s) else {
        panic!()
    };
    let (info, x) = read_all(&output);
    assert_eq!((info.sample_rate, info.bits), (44_100, 16));
    assert!(sine_error(&x, 44_100, 2) < 4.0 / 32768.0);
}

#[test]
fn same_names_dont_overwrite_each_other() {
    let d = tmpdir("names");
    make_source(
        &d.join("take.wav"),
        96_000,
        1,
        0.1,
        SampleFormat::I24,
        &Metadata::default(),
    );
    std::fs::create_dir_all(d.join("b")).unwrap();
    make_source(
        &d.join("b/take.wav"),
        96_000,
        1,
        0.1,
        SampleFormat::I24,
        &Metadata::default(),
    );
    let s = Settings {
        location: OutputLocation::Folder(d.join("out")),
        ..Default::default()
    };
    let r = Reserved::default();
    let c = AtomicBool::new(false);
    let a = convert_file(&d.join("take.wav"), None, &s, &mut |_| {}, &c, &r).unwrap();
    let b = convert_file(&d.join("b/take.wav"), None, &s, &mut |_| {}, &c, &r).unwrap();
    let (Outcome::Converted { output: a, .. }, Outcome::Converted { output: b, .. }) = (a, b)
    else {
        panic!()
    };
    assert_ne!(a, b);
    assert!(a.exists() && b.exists());
}

#[test]
fn subfolder_output_next_to_source() {
    let d = tmpdir("sub");
    let src = d.join("x.wav");
    make_source(
        &src,
        44_100,
        1,
        0.1,
        SampleFormat::I16,
        &Metadata::default(),
    );
    let s = Settings::default(); // 48k, subfolder "{rate}"
    let Outcome::Converted { output, .. } = run(&src, &s) else {
        panic!()
    };
    assert_eq!(output, d.join("48k").join("x.wav"));
    // Re-adding the folder must not convert our own output again.
    assert!(matches!(run(&output, &s), Outcome::Skipped(_)));
}
