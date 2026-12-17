# Sample Convert

A fast desktop app for batch-converting audio between sample rates and formats. It keeps
every channel and the Broadcast WAV timecode intact, so converted files still sync in
DaVinci Resolve, Premiere, Pro Tools and the like.

It's built in Rust and needs nothing else installed (no ffmpeg).

![Sample Convert](docs/screenshot.png)

## What it does

- **Any sample rate to any sample rate:** 8 kHz to 384 kHz presets, or type any rate.
- **Output types:** WAV / Broadcast WAV (switches to RF64 automatically above 4 GB), AIFF
  (AIFF-C for float) and FLAC.
- **Bit depths:** 16, 24 and 32-bit integer, 32 and 64-bit float, or keep each file's own.
- **Reads:** WAV, BWF, RF64/BW64, AIFF/AIFC, FLAC, MP3, AAC/M4A, ALAC, Ogg Vorbis, CAF.
- **Every channel is kept.** Ambeo A-format (4 channels) and polyphonic recorder files go in
  and come out with all their tracks.
- **Timecode stays correct.** BWF timecode is stored as a sample count, so it has to be
  rescaled when the rate changes. The app rescales it in the `bext` chunk and in iXML
  (`TIMESTAMP_SAMPLES_SINCE_MIDNIGHT`, `BWF_TIME_REFERENCE`), and updates iXML's file rate and
  bit depth. iXML track names, INFO tags and the description are copied across, and a
  CodingHistory line is added.
- **Sample-accurate length and alignment.** The output has exactly
  `round(input × new rate ÷ old rate)` samples, and the resampler delay is removed, so the
  converted files line up with the originals.
- **Transparent resampling.** Standard rate pairs (44.1↔48, 96→48, 48→192…) use an FFT
  resampler that measures within 120–135 dB of an ideal band-limited resample. Unusual
  ratios such as 47999 → 48000 use a long windowed-sinc filter.
- **TPDF dither** when reducing precision (for example 24 → 16-bit, or float → integer), and
  clipping warnings when a float source goes over 0 dBFS.
- **Batch friendly:** drag in files or whole folders, convert several files at once, and
  skip files already in the target format. Originals are never touched. Output goes into a
  subfolder next to each file (default `48k`), or into one folder that mirrors the source
  structure.

## Updates

The app updates itself. When it opens it checks GitHub Releases, and if there's a newer
version a green **Update to x.y.z** button appears at the top right. Clicking it shows
what's new. **Install and restart** downloads the new version, checks its SHA-256 against
GitHub, swaps it in and reopens the app. On macOS the whole `.app` is replaced, so the code
signature stays intact. You can also **Skip this version**, check by hand with **Check for
updates**, or turn off the automatic check in the same window. From the command line,
`sample_convert --update` does the same thing.

On macOS, keep the app in **Applications** (or any folder you can write to). If it's run
straight from Downloads, macOS runs it from a temporary read-only copy and the app will ask
you to move it first.

### Publishing a new version

1. Bump `version` in `Cargo.toml` (for example `0.2.0`) and commit.
2. Tag and push: `git tag v0.2.0 && git push origin main --tags`.

GitHub Actions builds macOS, Windows and Linux, creates the release with notes made from
the commits, and attaches the zips. Every installed copy then offers the update. The build
fails if the tag and `Cargo.toml` disagree, because the updater compares them.

## Download

Builds for macOS (universal, Apple Silicon and Intel), Windows and Linux are made by
GitHub Actions:

- **Releases:** the [latest release](https://github.com/tomklane/sample_convert/releases/latest)
  has the macOS, Windows and Linux zips.
- **Every push:** open the **Actions** tab, pick the latest run and download the zip under
  *Artifacts*.

**macOS:** the app isn't notarised, so the first time, right-click **Sample Convert.app** →
**Open** → **Open**. If macOS says it's damaged, run this once in Terminal:

```
xattr -dr com.apple.quarantine "/Applications/Sample Convert.app"
```

## Build it yourself

Install Rust from [rustup.rs](https://rustup.rs), then:

```
git clone https://github.com/tomklane/sample_convert
cd sample_convert
cargo run --release
```

## Command line

The same engine runs without the window:

```
sample_convert --cli --rate 48000 --bits 24 "/Volumes/CARD/Sound"
sample_convert --cli --rate 44100 --type flac --bits 16 --out ~/Desktop/flac *.wav
sample_convert --update      # install the latest release
sample_convert --version
```

| Option | Values | Default |
|---|---|---|
| `--rate` | Hz, or `keep` | `48000` |
| `--type` | `wav`, `aiff`, `flac` | `wav` |
| `--bits` | `16`, `24`, `32`, `32f`, `64f`, `keep` | `keep` |
| `--out` | a folder (mirrors the source structure) | |
| `--subfolder` | name next to each file; `{rate}`, `{format}`, `{type}` | `{rate}` |
| `--existing` | `overwrite`, `skip`, `rename` | `overwrite` |
| `--no-dither`, `--no-metadata`, `--no-skip`, `--no-recursive` | | |

On Windows the release build has no console window, so use a debug build
(`cargo run -- --cli …`) for the command line there.

## Notes

- Timecode and iXML are kept in WAV output only. AIFF and FLAC have no standard place for
  them, and the app tells you when it drops them.
- FLAC is limited to 16/24-bit and 8 channels by the format.
- When "Keep original" bit depth meets a container that can't hold it (for example 32-bit
  float into FLAC), the nearest supported depth is used and a warning is logged.

## Tests

```
cargo test
```

The tests convert synthesised multichannel BWF files and check rate, channel count, exact
length, rescaled timecode and accuracy against ideal sine waves. They also check that FLAC
and AIFF round trips are bit-exact and that RF64 is written and read correctly.

## License

MIT
