//! Conversion settings shared by the GUI, the CLI and the engine.

use std::path::PathBuf;

/// Sample format of the output (and a description of the source).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum SampleFormat {
    I16,
    I24,
    I32,
    F32,
    F64,
}

impl SampleFormat {
    pub const ALL: [SampleFormat; 5] = [
        SampleFormat::I16,
        SampleFormat::I24,
        SampleFormat::I32,
        SampleFormat::F32,
        SampleFormat::F64,
    ];

    pub fn bits(self) -> u16 {
        match self {
            SampleFormat::I16 => 16,
            SampleFormat::I24 => 24,
            SampleFormat::I32 | SampleFormat::F32 => 32,
            SampleFormat::F64 => 64,
        }
    }

    pub fn bytes(self) -> usize {
        self.bits() as usize / 8
    }

    pub fn is_float(self) -> bool {
        matches!(self, SampleFormat::F32 | SampleFormat::F64)
    }

    pub fn label(self) -> &'static str {
        match self {
            SampleFormat::I16 => "16-bit integer",
            SampleFormat::I24 => "24-bit integer",
            SampleFormat::I32 => "32-bit integer",
            SampleFormat::F32 => "32-bit float",
            SampleFormat::F64 => "64-bit float",
        }
    }

    pub fn short_label(self) -> &'static str {
        match self {
            SampleFormat::I16 => "16-bit",
            SampleFormat::I24 => "24-bit",
            SampleFormat::I32 => "32-bit",
            SampleFormat::F32 => "32f",
            SampleFormat::F64 => "64f",
        }
    }

    /// The smallest output format that holds a source of `bits` (and float-ness) without loss.
    pub fn from_source(bits: u16, float: bool) -> SampleFormat {
        if float {
            if bits > 32 {
                SampleFormat::F64
            } else {
                SampleFormat::F32
            }
        } else if bits == 0 {
            // Lossy codecs (MP3, AAC, Vorbis) have no bit depth; they decode to float.
            SampleFormat::F32
        } else if bits <= 16 {
            SampleFormat::I16
        } else if bits <= 24 {
            SampleFormat::I24
        } else {
            SampleFormat::I32
        }
    }

    pub fn parse(s: &str) -> Option<SampleFormat> {
        match s.to_ascii_lowercase().as_str() {
            "16" | "i16" | "s16" => Some(SampleFormat::I16),
            "24" | "i24" | "s24" => Some(SampleFormat::I24),
            "32" | "i32" | "s32" => Some(SampleFormat::I32),
            "32f" | "f32" | "float" => Some(SampleFormat::F32),
            "64f" | "f64" | "double" => Some(SampleFormat::F64),
            _ => None,
        }
    }
}

/// Output file type.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Container {
    /// WAV / Broadcast WAV. Switches to RF64 automatically above 4 GB.
    Wav,
    /// AIFF (integer) or AIFF-C (float).
    Aiff,
    /// FLAC, 16 or 24-bit.
    Flac,
}

impl Container {
    pub const ALL: [Container; 3] = [Container::Wav, Container::Aiff, Container::Flac];

    pub fn ext(self) -> &'static str {
        match self {
            Container::Wav => "wav",
            Container::Aiff => "aif",
            Container::Flac => "flac",
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Container::Wav => "WAV (Broadcast WAV)",
            Container::Aiff => "AIFF",
            Container::Flac => "FLAC",
        }
    }

    pub fn supports(self, f: SampleFormat) -> bool {
        match self {
            Container::Wav | Container::Aiff => true,
            Container::Flac => matches!(f, SampleFormat::I16 | SampleFormat::I24),
        }
    }

    /// Nearest format this container can hold.
    pub fn coerce(self, f: SampleFormat) -> SampleFormat {
        if self.supports(f) {
            f
        } else if f == SampleFormat::I16 {
            SampleFormat::I16
        } else {
            SampleFormat::I24
        }
    }

    pub fn parse(s: &str) -> Option<Container> {
        match s.to_ascii_lowercase().as_str() {
            "wav" | "bwf" | "wave" => Some(Container::Wav),
            "aif" | "aiff" | "aifc" => Some(Container::Aiff),
            "flac" => Some(Container::Flac),
            _ => None,
        }
    }
}

/// What to do when the output file already exists.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Existing {
    Overwrite,
    Skip,
    Rename,
}

impl Existing {
    pub const ALL: [Existing; 3] = [Existing::Overwrite, Existing::Skip, Existing::Rename];

    pub fn label(self) -> &'static str {
        match self {
            Existing::Overwrite => "Overwrite",
            Existing::Skip => "Skip file",
            Existing::Rename => "Add a number",
        }
    }
}

/// Where converted files go.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum OutputLocation {
    /// A subfolder next to each source file. `{rate}` becomes e.g. `48k`, `{format}` e.g. `24-bit`.
    Subfolder(String),
    /// One folder; the structure below a dropped folder is mirrored.
    Folder(PathBuf),
}

#[derive(Clone, Debug)]
pub struct Settings {
    /// `None` keeps each file's own rate.
    pub target_rate: Option<u32>,
    pub container: Container,
    /// `None` keeps each file's own bit depth (as close as the container allows).
    pub format: Option<SampleFormat>,
    /// TPDF dither when the output is integer and precision is reduced.
    pub dither: bool,
    /// Copy BWF (bext), iXML and INFO chunks, rescaling the timecode.
    pub keep_metadata: bool,
    /// Skip files that are already in the target rate and format.
    pub skip_matching: bool,
    pub location: OutputLocation,
    pub existing: Existing,
}

impl Default for Settings {
    fn default() -> Self {
        Settings {
            target_rate: Some(48_000),
            container: Container::Wav,
            format: None,
            dither: true,
            keep_metadata: true,
            skip_matching: true,
            location: OutputLocation::Subfolder("{rate}".into()),
            existing: Existing::Overwrite,
        }
    }
}

/// Common sample rates offered in the UI.
pub const COMMON_RATES: [u32; 14] = [
    8_000, 11_025, 16_000, 22_050, 24_000, 32_000, 44_100, 48_000, 88_200, 96_000, 176_400,
    192_000, 352_800, 384_000,
];

/// `48000` → `48k`, `44100` → `44.1k`, `22050` → `22.05k`.
pub fn rate_label(rate: u32) -> String {
    if rate % 1000 == 0 {
        format!("{}k", rate / 1000)
    } else {
        let s = format!("{:.3}", rate as f64 / 1000.0);
        let s = s.trim_end_matches('0').trim_end_matches('.');
        format!("{s}k")
    }
}

/// `48000` → `48 kHz`, `44100` → `44.1 kHz`.
pub fn rate_display(rate: u32) -> String {
    let l = rate_label(rate);
    format!("{} kHz", &l[..l.len() - 1])
}
