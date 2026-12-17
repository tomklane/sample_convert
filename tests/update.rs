//! Installs fake update zips over fake installs.

use sample_convert::update::install_into;
use std::fs;
use std::io::Write;
use std::path::Path;

fn make_zip(path: &Path, files: &[(&str, &[u8], u32)]) {
    let mut z = zip::ZipWriter::new(fs::File::create(path).unwrap());
    for (name, data, mode) in files {
        let opts = zip::write::SimpleFileOptions::default().unix_permissions(*mode);
        z.start_file(*name, opts).unwrap();
        z.write_all(data).unwrap();
    }
    z.finish().unwrap();
}

fn dir(name: &str) -> std::path::PathBuf {
    let d = std::env::temp_dir()
        .join("sample_convert_update_tests")
        .join(name);
    let _ = fs::remove_dir_all(&d);
    fs::create_dir_all(&d).unwrap();
    d
}

#[test]
fn replaces_a_mac_app_bundle_whole() {
    let d = dir("bundle");
    let app = d.join("Sample Convert.app");
    fs::create_dir_all(app.join("Contents/MacOS")).unwrap();
    fs::write(app.join("Contents/MacOS/sample_convert"), b"old").unwrap();
    fs::write(app.join("Contents/stale-file"), b"from the old version").unwrap();

    let zip = d.join("update.zip");
    make_zip(
        &zip,
        &[
            ("Sample Convert.app/Contents/Info.plist", b"<plist/>", 0o644),
            (
                "Sample Convert.app/Contents/MacOS/sample_convert",
                b"new",
                0o755,
            ),
        ],
    );
    let launched = install_into(&zip, &app).unwrap();
    assert_eq!(launched, app);
    assert_eq!(
        fs::read(app.join("Contents/MacOS/sample_convert")).unwrap(),
        b"new"
    );
    assert!(app.join("Contents/Info.plist").exists());
    assert!(
        !app.join("Contents/stale-file").exists(),
        "whole bundle replaced"
    );
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let m = fs::metadata(app.join("Contents/MacOS/sample_convert"))
            .unwrap()
            .permissions()
            .mode();
        assert_eq!(m & 0o111, 0o111, "executable bit kept");
    }
    // Nothing left behind.
    let leftovers: Vec<_> = fs::read_dir(&d)
        .unwrap()
        .filter_map(|e| e.ok())
        .map(|e| e.file_name())
        .collect();
    assert_eq!(leftovers.len(), 1, "{leftovers:?}");
}

#[test]
fn replaces_a_plain_executable() {
    let d = dir("exe");
    let exe = d.join(if cfg!(windows) {
        "Sample Convert.exe"
    } else {
        "sample_convert"
    });
    fs::write(&exe, b"old").unwrap();
    let zip = d.join("update.zip");
    let name = if cfg!(windows) {
        "Sample Convert.exe"
    } else {
        "sample_convert"
    };
    make_zip(&zip, &[(name, b"new-binary", 0o755)]);
    install_into(&zip, &exe).unwrap();
    assert_eq!(fs::read(&exe).unwrap(), b"new-binary");
}

#[test]
fn bad_zip_leaves_the_app_alone() {
    let d = dir("bad");
    let exe = d.join("sample_convert");
    fs::write(&exe, b"old").unwrap();
    let zip = d.join("update.zip");
    fs::write(&zip, b"this is not a zip").unwrap();
    assert!(install_into(&zip, &exe).is_err());
    assert_eq!(fs::read(&exe).unwrap(), b"old");
    let zip2 = d.join("empty.zip");
    make_zip(&zip2, &[("README.txt", b"nothing useful", 0o644)]);
    assert!(install_into(&zip2, &exe).is_err());
    assert_eq!(fs::read(&exe).unwrap(), b"old");
}
