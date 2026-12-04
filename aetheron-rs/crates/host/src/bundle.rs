//! Installing apps over adb: single .apk, split .apk sets and .xapk/.apks/.apkm
//! bundles (base + splits + `Android/obb/<package>/*` game data).

use crate::adb_client::AdbClient;
use crate::zip_reader::ZipReader;
use aetheron_core::trace;
use std::fs::File;
use std::io::Read;
use std::path::{Path, PathBuf};

/// (config token, Android ABI name)
const ABIS: [(&str, &str); 7] = [
    ("arm64_v8a", "arm64-v8a"),
    ("armeabi_v7a", "armeabi-v7a"),
    ("armeabi", "armeabi"),
    ("x86_64", "x86_64"),
    ("x86", "x86"),
    ("mips64", "mips64"),
    ("mips", "mips"),
];

#[derive(Debug, PartialEq, Eq)]
pub enum SelectError {
    NoApk,
    /// The bundle has ABI splits, but none for this device.
    ArmOnly,
}

impl SelectError {
    pub fn message(&self) -> String {
        match self {
            SelectError::NoApk => "no .apk found inside the file".into(),
            SelectError::ArmOnly => explain_install_error("NO_MATCHING_ABIS"),
        }
    }
}

#[derive(Debug, Default, PartialEq, Eq)]
pub struct Selection {
    /// Indices (into the entry list) of the .apk files to install.
    pub apks: Vec<usize>,
    /// Indices of `Android/obb/...` entries.
    pub obbs: Vec<usize>,
}

pub fn trim(s: &str) -> &str {
    s.trim_matches(|c: char| c.is_ascii_whitespace())
}

pub fn last_line(text: &str) -> String {
    text.lines().map(trim).filter(|l| !l.is_empty()).last().unwrap_or("").to_string()
}

/// Explains the installer's most common refusal in plain words.
pub fn explain_install_error(msg: &str) -> String {
    if msg.contains("NO_MATCHING_ABIS") {
        "this app is built only for ARM phones: turn on ARM translation in Settings first".into()
    } else {
        msg.to_string()
    }
}

/// Keeps only characters that are safe inside single quotes in Android's shell.
pub fn safe_name(name: &str) -> String {
    let mut s: String = name
        .bytes()
        .map(|c| if c.is_ascii_alphanumeric() || c == b'.' || c == b'-' || c == b'_' { c as char } else { '_' })
        .collect();
    if s.is_empty() || s.starts_with('.') {
        s.insert_str(0, "file");
    }
    s
}

/// Splits `Android/obb/<pkg>/<file>` into `(pkg, file)` when both are plain names.
pub fn obb_target(entry_name: &str) -> Option<(String, String)> {
    let rest = entry_name.get(12..)?; // after "Android/obb/"
    let (pkg, name) = rest.split_once('/')?;
    if pkg.is_empty() || name.is_empty() || safe_name(pkg) != pkg || safe_name(name) != name {
        return None;
    }
    Some((pkg.to_string(), name.to_string()))
}

/// Chooses what to install. `abilist` is the device's `ro.product.cpu.abilist`.
pub fn select_entries<'a>(names: impl IntoIterator<Item = &'a str>, abilist: &str) -> Result<Selection, SelectError> {
    let abis = format!(",{},", trim(abilist));
    let mut sel = Selection::default();
    let (mut abi_parts, mut abi_match) = (false, false);
    for (i, name) in names.into_iter().enumerate() {
        if name.is_empty() || name.ends_with('/') {
            continue;
        }
        let lower = name.to_ascii_lowercase();
        if lower.starts_with("android/obb/") {
            sel.obbs.push(i);
            continue;
        }
        if lower.len() < 5 || !lower.ends_with(".apk") {
            continue;
        }
        let base = &lower[lower.rfind('/').map_or(0, |p| p + 1)..];
        let mut skip = false;
        if let Some(cfg) = base.find("config.") {
            let token = base.get(cfg + 7..base.len() - 4).unwrap_or("");
            for (tok, abi) in ABIS {
                if token == tok {
                    abi_parts = true;
                    if abis.contains(&format!(",{abi},")) {
                        abi_match = true;
                    } else {
                        skip = true;
                    }
                }
            }
        }
        if !skip {
            sel.apks.push(i);
        }
    }
    if sel.apks.is_empty() {
        return Err(SelectError::NoApk);
    }
    if abi_parts && !abi_match {
        return Err(SelectError::ArmOnly);
    }
    Ok(sel)
}

fn file_size(p: &Path) -> Result<u64, String> {
    std::fs::metadata(p).map(|m| m.len()).map_err(|_| "cannot open the file".to_string())
}

/// Streams a host file to an adb service (e.g. `exec:cmd package install ...`).
pub fn send_file(adb: &mut AdbClient<'_>, service: &str, file: &Path, out: &mut String) -> Result<(), String> {
    let mut f = File::open(file).map_err(|_| "cannot open the file".to_string())?;
    let mut feed = |buf: &mut [u8]| f.read(buf).unwrap_or(0);
    adb.run(service, Some(&mut feed), out)
}

/// Installs one app from one or more .apk files (base + split parts) through a
/// package-installer session, like `adb install-multiple`. Returns a message.
pub fn install_apks(adb: &mut AdbClient<'_>, apks: &[PathBuf]) -> Result<String, String> {
    let mut sizes = Vec::new();
    for a in apks {
        sizes.push(file_size(a)?);
    }
    let total: u64 = sizes.iter().sum();
    let mut out = String::new();
    if apks.len() == 1 {
        // A single file needs no session: stream it straight to the installer.
        send_file(adb, &format!("exec:cmd package install -r -S {total}"), &apks[0], &mut out)?;
        let msg = explain_install_error(&last_line(&out));
        return if out.contains("Success") { Ok(msg) } else { Err(msg) };
    }
    if apks.is_empty() {
        return Err("no .apk found inside the file".into());
    }
    adb.shell(&format!("cmd package install-create -r -S {total}"), &mut out)?;
    let (open, close) = (out.find('['), out.find(']'));
    let session = match (open, close) {
        (Some(o), Some(c)) if out.contains("Success") && c > o + 1 => out[o + 1..c].to_string(),
        _ => return Err(last_line(&out)),
    };
    if !session.bytes().all(|c| c.is_ascii_digit()) {
        return Err("unexpected answer from Android's installer".into());
    }
    let mut failure: Option<String> = None;
    for (i, apk) in apks.iter().enumerate() {
        out.clear();
        let svc = format!("exec:cmd package install-write -S {} {session} {i}.apk -", sizes[i]);
        if let Err(e) = send_file(adb, &svc, apk, &mut out) {
            failure = Some(e);
            break;
        }
        if !out.contains("Success") {
            failure = Some(last_line(&out));
            break;
        }
    }
    out.clear();
    let mut scratch = String::new();
    match failure {
        None => match adb.shell(&format!("cmd package install-commit {session}"), &mut out) {
            Ok(()) if out.contains("Success") => Ok(last_line(&out)),
            Ok(()) => Err(explain_install_error(&last_line(&out))),
            Err(e) => Err(explain_install_error(&if out.is_empty() { e } else { last_line(&out) })),
        },
        Some(e) => {
            let _ = adb.shell(&format!("cmd package install-abandon {session}"), &mut scratch);
            Err(explain_install_error(&e))
        }
    }
}

/// Copies a host file to a path inside Android (which must be safe to put in single quotes).
pub fn copy_to(adb: &mut AdbClient<'_>, file: &Path, guest_path: &str) -> Result<(), String> {
    let size = file_size(file)?;
    let mut out = String::new();
    // head stops after exactly `size` bytes, so the stream needs no end marker.
    send_file(adb, &format!("exec:head -c {size} > '{guest_path}' && echo aetheron-copied"), file, &mut out)?;
    if out.contains("aetheron-copied") {
        Ok(())
    } else {
        Err(last_line(&out))
    }
}

/// Copies any other file into Android's Download folder; returns the name used.
pub fn copy_to_downloads(adb: &mut AdbClient<'_>, file: &Path) -> Result<String, String> {
    let raw = file.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
    let name = safe_name(&raw);
    copy_to(adb, file, &format!("/sdcard/Download/{name}"))?;
    Ok(name)
}

/// Unpacks `.xapk` / `.apks` / `.apkm`, installs its parts as one app and copies
/// its game data. `progress` receives status lines. Returns a summary message.
pub fn install_bundle(adb: &mut AdbClient<'_>, file: &Path, progress: &mut dyn FnMut(&str)) -> Result<String, String> {
    let mut zip = ZipReader::open(file)?;
    let mut abis = String::new();
    let _ = adb.shell("getprop ro.product.cpu.abilist", &mut abis);
    let sel = select_entries(zip.entries().iter().map(|e| e.name.as_str()), &abis).map_err(|e| e.message())?;

    let stamp = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis())
        .unwrap_or(0);
    let dir = std::env::temp_dir().join(format!("aetheron_bundle_{stamp}"));
    std::fs::create_dir_all(&dir).map_err(|_| "cannot write a temporary file".to_string())?;
    let mut temp_files: Vec<PathBuf> = Vec::new();
    let result = install_selected(adb, &mut zip, &sel, &dir, &mut temp_files, progress);
    for f in &temp_files {
        let _ = std::fs::remove_file(f);
    }
    let _ = std::fs::remove_dir(&dir);
    result
}

fn unpack(zip: &mut ZipReader, idx: usize, dir: &Path, temp_files: &mut Vec<PathBuf>) -> Result<PathBuf, String> {
    let path = dir.join(temp_files.len().to_string());
    temp_files.push(path.clone());
    let entry = zip.entries()[idx].clone();
    zip.extract_to_file(&entry, &path)?;
    Ok(path)
}

fn install_selected(
    adb: &mut AdbClient<'_>,
    zip: &mut ZipReader,
    sel: &Selection,
    dir: &Path,
    temp_files: &mut Vec<PathBuf>,
    progress: &mut dyn FnMut(&str),
) -> Result<String, String> {
    let mut apk_files = Vec::new();
    for (i, &idx) in sel.apks.iter().enumerate() {
        progress(&format!("unpacking part {} of {} ...", i + 1, sel.apks.len()));
        apk_files.push(unpack(zip, idx, dir, temp_files)?);
    }
    progress(&format!("installing ({} parts) ...", sel.apks.len()));
    install_apks(adb, &apk_files)?;

    // Game data. Path parts go through Android's shell, so only plain names are accepted.
    let (mut copied, mut skipped) = (0, 0);
    for &idx in &sel.obbs {
        let entry_name = zip.entries()[idx].name.clone();
        let Some((pkg, name)) = obb_target(&entry_name) else {
            trace!("adb: skipped game data with an unusual name: {entry_name}");
            skipped += 1;
            continue;
        };
        progress(&format!("copying game data {name} ..."));
        let res = (|| {
            let path = unpack(zip, idx, dir, temp_files)?;
            let mut out = String::new();
            let mk = adb.shell(&format!("mkdir -p '/sdcard/Android/obb/{pkg}'"), &mut out);
            let r = mk.and_then(|_| copy_to(adb, &path, &format!("/sdcard/Android/obb/{pkg}/{name}")));
            let _ = std::fs::remove_file(&path);
            r
        })();
        if let Err(e) = res {
            return Err(format!("the app is installed, but copying its game data failed: {e}"));
        }
        copied += 1;
    }
    let mut msg = format!("{} parts", sel.apks.len());
    if copied > 0 {
        msg += &format!(", {copied} game data files");
    }
    if skipped > 0 {
        msg += &format!(", {skipped} data files skipped");
    }
    Ok(msg)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::adb_client::fake::FakeAdbd;

    const NAMES: [&str; 9] = [
        "manifest.json",
        "base.apk",
        "config.arm64_v8a.apk",
        "config.x86_64.apk",
        "config.en.apk",
        "config.xxhdpi.apk",
        "Android/obb/com.example.game/main.1.obb",
        "Android/obb/",
        "icon.png",
    ];

    #[test]
    fn x86_64_device_skips_arm_splits() {
        let sel = select_entries(NAMES, "x86_64,arm64-v8a\n").unwrap();
        assert_eq!(sel.apks, vec![1, 2, 3, 4, 5]); // the device also runs arm64
        assert_eq!(sel.obbs, vec![6]);
        let sel = select_entries(NAMES, "x86,x86_64").unwrap();
        assert_eq!(sel.apks, vec![1, 3, 4, 5]);
    }

    #[test]
    fn arm_only_bundle_is_detected() {
        let arm = ["base.apk", "config.arm64_v8a.apk", "config.armeabi_v7a.apk"];
        assert_eq!(select_entries(arm, "x86_64"), Err(SelectError::ArmOnly));
        assert!(SelectError::ArmOnly.message().contains("ARM"));
        // no ABI splits at all: install as is
        assert_eq!(select_entries(["base.apk", "Config.en.APK"], "x86_64").unwrap().apks, vec![0, 1]);
        assert_eq!(select_entries(["readme.txt", "dir/"], "x86_64"), Err(SelectError::NoApk));
        // odd names do not panic
        assert!(select_entries(["config.apk", ".apk", "a/config..apk"], "x86_64").is_ok());
    }

    #[test]
    fn safe_names() {
        assert_eq!(safe_name("a b'c.obb"), "a_b_c.obb");
        assert_eq!(safe_name(".hidden"), "file.hidden");
        assert_eq!(safe_name(""), "file");
        assert_eq!(
            obb_target("Android/obb/com.example.game/main.1.obb"),
            Some(("com.example.game".into(), "main.1.obb".into()))
        );
        assert_eq!(obb_target("Android/obb/com.example.game/it's.obb"), None);
        assert_eq!(obb_target("Android/obb/../x/y.obb"), None);
        assert_eq!(obb_target("Android/obb/only"), None);
        assert_eq!(obb_target("Android/obb/pkg/a/b"), None);
        assert_eq!(last_line("Success\n\n  [123]  \n"), "[123]");
    }

    #[test]
    fn single_apk_install_streams_file() {
        let path = std::env::temp_dir().join(format!("aetheron_bundle_test_{}.apk", std::process::id()));
        let data: Vec<u8> = (0..9000usize).map(|i| (i * 13) as u8).collect();
        std::fs::write(&path, &data).unwrap();
        let mut dev = FakeAdbd::default();
        {
            let mut adb = AdbClient::new(&mut dev);
            adb.connect().unwrap();
            let msg = install_apks(&mut adb, &[path.clone()]).unwrap();
            assert_eq!(msg, "Success");
        }
        assert_eq!(dev.received, data);
        assert_eq!(dev.opened, vec!["exec:cmd package install -r -S 9000"]);
        let _ = std::fs::remove_file(&path);
        let mut dev = FakeAdbd::default();
        let mut adb = AdbClient::new(&mut dev);
        adb.connect().unwrap();
        assert_eq!(install_apks(&mut adb, &[PathBuf::from("/nonexistent/x.apk")]).unwrap_err(), "cannot open the file");
    }
}
