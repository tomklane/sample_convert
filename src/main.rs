// Hide the console window on Windows release builds.
#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod app;

use sample_convert::convert::{convert_file, Outcome, Reserved};
use sample_convert::reader::is_audio_file;
use sample_convert::settings::*;
use std::path::PathBuf;
use std::sync::atomic::AtomicBool;

const USAGE: &str = "\
sample_convert — batch sample-rate and format converter

Run with no arguments (or only file paths) to open the app.

Command line:
  sample_convert --cli [options] <files or folders>...

  sample_convert --version
  sample_convert --update     download and install the latest release

Options:
  --rate <Hz|keep>        target sample rate (default 48000)
  --type <wav|aiff|flac>  output file type (default wav)
  --bits <16|24|32|32f|64f|keep>   output bit depth (default keep)
  --out <folder>          write everything into one folder
  --subfolder <name>      subfolder next to each file (default {rate})
  --existing <overwrite|skip|rename>
  --no-dither             never dither
  --no-metadata           don't copy BWF/iXML metadata
  --no-skip               convert files that already match
  --no-recursive          don't descend into subfolders
";

fn main() {
    let args: Vec<String> = std::env::args()
        .skip(1)
        // macOS adds -psn_… when launched from Finder on old systems.
        .filter(|a| !a.starts_with("-psn_"))
        .collect();
    if args.iter().any(|a| a == "--version" || a == "-V") {
        println!("sample_convert {}", sample_convert::update::CURRENT_VERSION);
        return;
    }
    if args.iter().any(|a| a == "--update") {
        std::process::exit(run_update());
    }
    if args
        .iter()
        .any(|a| a == "--cli" || a == "-h" || a == "--help")
    {
        std::process::exit(run_cli(args));
    }
    let initial: Vec<PathBuf> = args.into_iter().map(PathBuf::from).collect();

    let options = eframe::NativeOptions {
        viewport: eframe::egui::ViewportBuilder::default()
            .with_title("Sample Convert")
            .with_inner_size([1180.0, 700.0])
            .with_min_inner_size([860.0, 480.0])
            .with_drag_and_drop(true),
        ..Default::default()
    };
    if let Err(e) = eframe::run_native(
        "Sample Convert",
        options,
        Box::new(move |cc| Ok(Box::new(app::App::new(cc, initial)))),
    ) {
        eprintln!("couldn't start the app: {e}");
        std::process::exit(1);
    }
}

fn run_cli(args: Vec<String>) -> i32 {
    let mut s = Settings::default();
    let mut recursive = true;
    let mut inputs = Vec::new();
    let mut it = args.into_iter();
    while let Some(a) = it.next() {
        let mut val = |name: &str| -> String {
            it.next().unwrap_or_else(|| {
                eprintln!("{name} needs a value");
                std::process::exit(2)
            })
        };
        match a.as_str() {
            "--cli" => {}
            "-h" | "--help" => {
                print!("{USAGE}");
                return 0;
            }
            "--rate" => {
                let v = val("--rate");
                s.target_rate = if v == "keep" {
                    None
                } else {
                    match v.trim_end_matches("Hz").parse() {
                        Ok(r) => Some(r),
                        Err(_) => return bad(&format!("bad rate {v}")),
                    }
                };
            }
            "--type" => match Container::parse(&val("--type")) {
                Some(c) => s.container = c,
                None => return bad("type must be wav, aiff or flac"),
            },
            "--bits" => {
                let v = val("--bits");
                s.format = if v == "keep" {
                    None
                } else {
                    match SampleFormat::parse(&v) {
                        Some(f) => Some(f),
                        None => return bad("bits must be 16, 24, 32, 32f, 64f or keep"),
                    }
                };
            }
            "--out" => s.location = OutputLocation::Folder(PathBuf::from(val("--out"))),
            "--subfolder" => s.location = OutputLocation::Subfolder(val("--subfolder")),
            "--existing" => {
                s.existing = match val("--existing").as_str() {
                    "overwrite" => Existing::Overwrite,
                    "skip" => Existing::Skip,
                    "rename" => Existing::Rename,
                    _ => return bad("existing must be overwrite, skip or rename"),
                }
            }
            "--no-dither" => s.dither = false,
            "--no-metadata" => s.keep_metadata = false,
            "--no-skip" => s.skip_matching = false,
            "--no-recursive" => recursive = false,
            _ if a.starts_with("--") => return bad(&format!("unknown option {a}")),
            _ => inputs.push(PathBuf::from(a)),
        }
    }
    if let Some(f) = s.format {
        if !s.container.supports(f) {
            return bad(&format!(
                "{} can't store {}",
                s.container.label(),
                f.label()
            ));
        }
    }

    let mut files: Vec<(PathBuf, Option<PathBuf>)> = Vec::new();
    for p in inputs {
        if p.is_dir() {
            let mut v: Vec<PathBuf> = walkdir::WalkDir::new(&p)
                .max_depth(if recursive { usize::MAX } else { 1 })
                .into_iter()
                .filter_map(|e| e.ok())
                .filter(|e| e.file_type().is_file() && is_audio_file(e.path()))
                .map(|e| e.into_path())
                .collect();
            v.sort();
            files.extend(v.into_iter().map(|f| (f, Some(p.clone()))));
        } else {
            files.push((p, None));
        }
    }
    if files.is_empty() {
        return bad("no input files");
    }

    let cancel = AtomicBool::new(false);
    let reserved = Reserved::default();
    let (mut ok, mut skipped, mut failed) = (0, 0, 0);
    for (f, base) in files {
        let name = f.display().to_string();
        match convert_file(&f, base.as_deref(), &s, &mut |_| {}, &cancel, &reserved) {
            Ok(Outcome::Converted { output, warnings }) => {
                println!("done   {name} -> {}", output.display());
                for w in warnings {
                    println!("       warning: {w}");
                }
                ok += 1;
            }
            Ok(Outcome::Skipped(why)) => {
                println!("skip   {name} ({why})");
                skipped += 1;
            }
            Err(e) => {
                println!("FAILED {name}: {e:#}");
                failed += 1;
            }
        }
    }
    println!("\nConverted: {ok}   Skipped: {skipped}   Failed: {failed}");
    if failed > 0 {
        1
    } else {
        0
    }
}

fn run_update() -> i32 {
    use sample_convert::update;
    update::cleanup_old();
    println!("Current version: {}", update::CURRENT_VERSION);
    let rel = match update::check() {
        Ok(Some(r)) => r,
        Ok(None) => {
            println!("You're up to date.");
            return 0;
        }
        Err(e) => {
            eprintln!("Update check failed: {e:#}");
            return 1;
        }
    };
    println!("Version {} is available.", rel.version);
    let Some(asset) = rel.asset else {
        eprintln!(
            "That release has no {} download. See {}",
            update::asset_name(),
            rel.page
        );
        return 1;
    };
    let cancel = AtomicBool::new(false);
    let mut last = -1i32;
    let zip = match update::download(
        &asset,
        &mut |p| {
            let pct = (p * 100.0) as i32;
            if pct / 10 != last / 10 {
                last = pct;
                println!("  downloading… {pct}%");
            }
        },
        &cancel,
    ) {
        Ok(z) => z,
        Err(e) => {
            eprintln!("Download failed: {e:#}");
            return 1;
        }
    };
    match update::install(&zip) {
        Ok(p) => {
            println!("Installed {} at {}", rel.version, p.display());
            0
        }
        Err(e) => {
            eprintln!("Install failed: {e:#}");
            1
        }
    }
}

fn bad(msg: &str) -> i32 {
    eprintln!("error: {msg}\n\n{USAGE}");
    2
}
