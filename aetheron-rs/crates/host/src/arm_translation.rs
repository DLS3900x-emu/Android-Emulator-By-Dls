//! Installs Google's ARM64 translator (libndk_translation) into a running
//! Android from an x86_64 emulator system image: root + remount, stream the
//! image's `system` partition into the guest, run the install script, reboot.
//!
//! The app supplies what is platform specific through [`ArmHooks`]: opening a
//! fresh adb session (adbd restarts on `root:` and on reboot), waiting for
//! Android to be ready, a status callback and sleeping.

use crate::adb_client::{AdbClient, ByteStream, InputFn};
use crate::android_image::{find_logical_partition, ByteRange};
use crate::bundle::{last_line, trim};
use crate::zip_reader::ZipReader;
use aetheron_core::trace;
use std::fs::File;
use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::time::Duration;

pub const NB_IMAGE_GUEST: &str = "/data/local/tmp/aetheron_nb.erofs";
pub const NB_SCRIPT_GUEST: &str = "/data/local/tmp/aetheron_nb.sh";
/// The guest-side install script (`config/aetheron_arm_translation.sh`).
pub const NB_SCRIPT: &str = include_str!("../assets/aetheron_arm_translation.sh");

/// A connected adb session: anything that can run adb services.
pub trait AdbSession {
    fn run(&mut self, service: &str, input: Option<InputFn<'_>>, output: &mut String) -> Result<(), String>;

    fn shell(&mut self, cmd: &str, output: &mut String) -> Result<(), String> {
        self.run(&format!("shell:{cmd}"), None, output)
    }
}

impl AdbSession for AdbClient<'_> {
    fn run(&mut self, service: &str, input: Option<InputFn<'_>>, output: &mut String) -> Result<(), String> {
        AdbClient::run(self, service, input, output)
    }
}

/// An adb session that owns its stream (for returning from the `open` hook).
pub struct OwnedSession {
    stream: Box<dyn ByteStream>,
    max_payload: u32,
    next_local_id: u32,
}

impl OwnedSession {
    /// Performs the adb handshake on `stream`.
    pub fn connect(mut stream: Box<dyn ByteStream>) -> Result<Self, String> {
        let mut c = AdbClient::new(&mut *stream);
        c.connect()?;
        let (max_payload, next_local_id) = (c.max_payload(), c.next_local_id());
        Ok(OwnedSession { stream, max_payload, next_local_id })
    }
}

impl AdbSession for OwnedSession {
    fn run(&mut self, service: &str, input: Option<InputFn<'_>>, output: &mut String) -> Result<(), String> {
        let mut c = AdbClient::resume(&mut *self.stream, self.max_payload, self.next_local_id);
        let r = c.run(service, input, output);
        self.next_local_id = c.next_local_id();
        r
    }
}

/// Platform services the installer needs from the app.
pub struct ArmHooks<'a> {
    /// Opens a fresh, connected adb session; the argument is a timeout in seconds.
    pub open: &'a mut dyn FnMut(u32) -> Result<Box<dyn AdbSession>, String>,
    /// Blocks until Android has finished booting (argument: timeout in seconds).
    pub wait_ready: &'a mut dyn FnMut(u32) -> bool,
    /// Progress text for the UI.
    pub status: &'a mut dyn FnMut(&str),
    /// Sleeps (replaceable in tests).
    pub sleep: &'a mut dyn FnMut(Duration),
}

/// True when the native bridge is libndk_translation and arm64-v8a is supported.
pub fn arm_translation_active(adb: &mut dyn AdbSession) -> bool {
    let mut out = String::new();
    let _ = adb.shell("getprop ro.dalvik.vm.native.bridge; getprop ro.product.cpu.abilist", &mut out);
    out.contains("libndk_translation.so") && out.contains("arm64-v8a")
}

/// Opens a session running as root with /system writable. Reboots once if the
/// first remount asks for it (it sets up the overlay on the first use).
pub fn open_root_writable(hooks: &mut ArmHooks<'_>) -> Result<Box<dyn AdbSession>, String> {
    for attempt in 0..2 {
        let mut s = (hooks.open)(30)?;
        let mut out = String::new();
        let _ = s.run("root:", None, &mut out);
        if out.contains("cannot run as root") {
            return Err("this Android build does not allow root (a userdebug image is needed)".into());
        }
        if out.contains("restarting") {
            (hooks.sleep)(Duration::from_secs(2));
            s = (hooks.open)(30)?;
        }
        out.clear();
        let _ = s.shell("id -u", &mut out);
        if trim(&out) != "0" {
            return Err("could not become root inside Android".into());
        }
        out.clear();
        let _ = s.run("remount:", None, &mut out);
        trace!("arm: remount: {}", last_line(&out));
        out.clear();
        let _ = s.shell("touch /system/.aetheron_rw && rm /system/.aetheron_rw && echo rw-ok", &mut out);
        if out.contains("rw-ok") {
            return Ok(s);
        }
        if attempt == 0 {
            (hooks.status)("ARM translation: restarting Android once to make the system writable ...");
            let _ = s.shell("reboot", &mut out);
            (hooks.sleep)(Duration::from_secs(5));
            if !(hooks.wait_ready)(600) {
                return Err("Android did not come back after the restart".into());
            }
        }
    }
    Err("the Android system could not be made writable (adb remount failed)".into())
}

struct TempFile(Option<PathBuf>);
impl Drop for TempFile {
    fn drop(&mut self) {
        if let Some(p) = &self.0 {
            let _ = std::fs::remove_file(p);
        }
    }
}

/// Resolves `image` (Google's system-image zip or its system.img) to a system.img
/// path; a zip is unpacked into `cache_dir` and the returned guard deletes it.
fn resolve_image(image: &Path, cache_dir: &Path, status: &mut dyn FnMut(&str)) -> Result<(PathBuf, TempFile), String> {
    let is_zip = image.extension().is_some_and(|e| e.eq_ignore_ascii_case("zip"));
    if !is_zip {
        return Ok((image.to_path_buf(), TempFile(None)));
    }
    let mut zip = ZipReader::open(image)?;
    let entry = zip
        .entries()
        .iter()
        .rev()
        .find(|e| e.name == "system.img" || e.name.ends_with("/system.img"))
        .cloned()
        .ok_or("this zip is not a Google emulator system image (no system.img inside)")?;
    let temp = cache_dir.join("google_system.img");
    let guard = TempFile(Some(temp.clone()));
    status("ARM translation: unpacking system.img from the zip (about 3 GB, takes a minute) ...");
    zip.extract_to_file(&entry, &temp)?;
    Ok((temp, guard))
}

/// Streams `ranges` of `f` as the input of an adb service; returns the feed closure state.
fn range_feed<'f>(f: &'f mut File, ranges: &'f [ByteRange]) -> impl FnMut(&mut [u8]) -> usize + 'f {
    let (mut idx, mut left, mut started) = (0usize, 0u64, false);
    move |buf: &mut [u8]| {
        loop {
            if idx >= ranges.len() {
                return 0;
            }
            if !started {
                started = true;
                left = ranges[idx].size;
                if f.seek(SeekFrom::Start(ranges[idx].offset)).is_err() {
                    idx = ranges.len();
                    return 0;
                }
            }
            if left == 0 {
                idx += 1;
                started = false;
                continue;
            }
            let want = buf.len().min(left.min(usize::MAX as u64) as usize);
            return match f.read(&mut buf[..want]) {
                Ok(n) if n > 0 => {
                    left -= n as u64;
                    n
                }
                _ => {
                    idx = ranges.len();
                    0
                }
            };
        }
    }
}

/// Installs the ARM translator. `image` is Google's system-image zip
/// (`system-images;android-NN;google_apis*;x86_64`) or the system.img inside it;
/// a zip is unpacked into `cache_dir` (and deleted afterwards).
pub fn install_arm_translation(hooks: &mut ArmHooks<'_>, image: &Path, cache_dir: &Path) -> Result<(), String> {
    let (sysimg, _guard) = resolve_image(image, cache_dir, &mut *hooks.status)?;
    let mut f = File::open(&sysimg).map_err(|_| "cannot open the image".to_string())?;
    let ranges = find_logical_partition(&mut f, "system")?;
    let total: u64 = ranges.iter().map(|r| r.size).sum();

    let mut s = open_root_writable(hooks)?;
    let mut out = String::new();
    let _ = s.shell(&format!("rm -f {NB_IMAGE_GUEST}"), &mut out);
    copy_script(&mut *s)
        .map_err(|e| format!("cannot copy config\\aetheron_arm_translation.sh: {e}"))?;

    (hooks.status)(&format!(
        "ARM translation: copying the translator source into Android ({} MB) ...",
        total >> 20
    ));
    out.clear();
    let sent = {
        let mut feed = range_feed(&mut f, &ranges);
        s.run(&format!("exec:head -c {total} > {NB_IMAGE_GUEST} && echo aetheron-copied"), Some(&mut feed), &mut out)
    };
    let copied = match &sent {
        Ok(()) if out.contains("aetheron-copied") => true,
        Ok(()) => {
            out = last_line(&out);
            false
        }
        Err(e) => {
            out = e.clone();
            false
        }
    };
    if !copied {
        let mut ignore = String::new();
        let _ = s.shell(&format!("rm -f {NB_IMAGE_GUEST}"), &mut ignore);
        return Err(format!("copy into Android failed: {out}"));
    }

    (hooks.status)("ARM translation: installing the translator ...");
    out.clear();
    let _ = s.shell(&format!("sh {NB_SCRIPT_GUEST} {NB_IMAGE_GUEST} 2>&1; rm -f {NB_SCRIPT_GUEST}"), &mut out);
    trace!("arm: install script output:\n{out}");
    if !out.contains("AETHERON_NB_OK") {
        return Err(match out.find("AETHERON_ERR: ") {
            Some(p) => trim(out[p + 14..].lines().next().unwrap_or("")).to_string(),
            None => last_line(&out),
        });
    }

    (hooks.status)("ARM translation: restarting Android to switch it on ...");
    let _ = s.shell("reboot", &mut out);
    drop(s);
    (hooks.sleep)(Duration::from_secs(5));
    if !(hooks.wait_ready)(600) {
        return Err("installed, but Android did not finish restarting".into());
    }
    let mut check = (hooks.open)(10)?;
    if !arm_translation_active(&mut *check) {
        return Err("files were installed but Android did not switch the translator on (see trace.log)".into());
    }
    Ok(())
}

fn copy_script(s: &mut dyn AdbSession) -> Result<(), String> {
    let mut data = NB_SCRIPT.as_bytes();
    let mut feed = |buf: &mut [u8]| {
        let n = buf.len().min(data.len());
        buf[..n].copy_from_slice(&data[..n]);
        data = &data[n..];
        n
    };
    let mut out = String::new();
    s.run(
        &format!("exec:head -c {} > '{NB_SCRIPT_GUEST}' && echo aetheron-copied", NB_SCRIPT.len()),
        Some(&mut feed),
        &mut out,
    )?;
    if out.contains("aetheron-copied") {
        Ok(())
    } else {
        Err(last_line(&out))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::RefCell;
    use std::rc::Rc;

    #[derive(Default)]
    struct World {
        root_msg: &'static str, // reply to root:
        rooted: bool,
        writable_after_reboots: u32,
        reboots: u32,
        script_output: &'static str,
        active: bool,
        image: Vec<u8>,
        script: Vec<u8>,
        services: Vec<String>,
        opens: u32,
    }

    struct Fake(Rc<RefCell<World>>);

    impl AdbSession for Fake {
        fn run(&mut self, service: &str, input: Option<InputFn<'_>>, output: &mut String) -> Result<(), String> {
            let mut w = self.0.borrow_mut();
            w.services.push(service.to_string());
            let drain = |w: &mut World, to_image: bool| {
                if let Some(input) = input {
                    let mut buf = [0u8; 1000];
                    loop {
                        let n = input(&mut buf);
                        if n == 0 {
                            break;
                        }
                        let dst = if to_image { &mut w.image } else { &mut w.script };
                        dst.extend_from_slice(&buf[..n]);
                    }
                }
            };
            if service == "root:" {
                w.rooted = w.root_msg.is_empty() || w.root_msg.contains("restarting");
                output.push_str(w.root_msg);
            } else if service == "remount:" {
                output.push_str("remount succeeded\n");
            } else if service.contains(NB_IMAGE_GUEST) && service.starts_with("exec:head") {
                drain(&mut w, true);
                output.push_str("aetheron-copied\n");
            } else if service.starts_with("exec:head") {
                drain(&mut w, false);
                output.push_str("aetheron-copied\n");
            } else if let Some(cmd) = service.strip_prefix("shell:") {
                if cmd == "id -u" {
                    output.push_str(if w.rooted { "0\n" } else { "2000\n" });
                } else if cmd.starts_with("touch /system") {
                    if w.reboots >= w.writable_after_reboots {
                        output.push_str("rw-ok\n");
                    }
                } else if cmd == "reboot" {
                    w.reboots += 1;
                    w.active = !w.script_output.is_empty() && w.script_output.contains("AETHERON_NB_OK");
                } else if cmd.starts_with("sh ") {
                    output.push_str(w.script_output);
                } else if cmd.starts_with("getprop") && w.active {
                    output.push_str("libndk_translation.so\nx86_64,arm64-v8a,x86\n");
                }
            }
            Ok(())
        }
    }

    fn run_install(w: Rc<RefCell<World>>, image: &Path) -> (Result<(), String>, Vec<String>) {
        let statuses = Rc::new(RefCell::new(Vec::new()));
        let st = statuses.clone();
        let w2 = w.clone();
        let mut open = move |_t: u32| -> Result<Box<dyn AdbSession>, String> {
            w2.borrow_mut().opens += 1;
            Ok(Box::new(Fake(w2.clone())))
        };
        let mut ready = |_t: u32| true;
        let mut status = move |s: &str| st.borrow_mut().push(s.to_string());
        let mut sleep = |_d: Duration| {};
        let mut hooks = ArmHooks { open: &mut open, wait_ready: &mut ready, status: &mut status, sleep: &mut sleep };
        let r = install_arm_translation(&mut hooks, image, &std::env::temp_dir());
        let s = statuses.borrow().clone();
        (r, s)
    }

    /// A raw super.img whose "system" partition is 2 sectors of known bytes at sector 100.
    fn write_image(name: &str) -> PathBuf {
        let mut img = vec![0u8; 4096 * 4 + 512 * 120];
        img[4096..4100].copy_from_slice(&0x616c_4467u32.to_le_bytes());
        let m = 4096 * 3;
        img[m..m + 4].copy_from_slice(&0x414C_5030u32.to_le_bytes());
        img[m + 8..m + 12].copy_from_slice(&128u32.to_le_bytes());
        let tables = 52 + 24;
        img[m + 44..m + 48].copy_from_slice(&(tables as u32).to_le_bytes());
        for (o, v) in [(80, 0u32), (84, 1), (88, 52), (92, 52), (96, 1), (100, 24)] {
            img[m + o..m + o + 4].copy_from_slice(&v.to_le_bytes());
        }
        let t = m + 128;
        img[t..t + 6].copy_from_slice(b"system");
        img[t + 44..t + 48].copy_from_slice(&1u32.to_le_bytes());
        img[t + 52..t + 60].copy_from_slice(&2u64.to_le_bytes());
        img[t + 52 + 12..t + 52 + 20].copy_from_slice(&100u64.to_le_bytes());
        for (i, b) in img[100 * 512..102 * 512].iter_mut().enumerate() {
            *b = (i % 251) as u8;
        }
        let p = std::env::temp_dir().join(name);
        std::fs::write(&p, img).unwrap();
        p
    }

    #[test]
    fn installs_and_streams_partition() {
        let img = write_image("aetheron_arm_test_ok.img");
        let w = Rc::new(RefCell::new(World { script_output: "x\nAETHERON_NB_OK\n", ..Default::default() }));
        let (r, status) = run_install(w.clone(), &img);
        std::fs::remove_file(&img).ok();
        assert_eq!(r, Ok(()));
        let w = w.borrow();
        assert_eq!(w.image.len(), 1024);
        assert_eq!(w.image[5], 5);
        assert_eq!(w.script, NB_SCRIPT.as_bytes());
        assert!(w.services.iter().any(|s| s == &format!("exec:head -c 1024 > {NB_IMAGE_GUEST} && echo aetheron-copied")));
        assert_eq!(w.reboots, 1);
        assert!(status.iter().any(|s| s.contains("installing")));
    }

    #[test]
    fn script_error_is_reported() {
        let img = write_image("aetheron_arm_test_err.img");
        let w = Rc::new(RefCell::new(World { script_output: "noise\nAETHERON_ERR: no libndk here\nmore\n", ..Default::default() }));
        let (r, _) = run_install(w.clone(), &img);
        std::fs::remove_file(&img).ok();
        assert_eq!(r, Err("no libndk here".to_string()));
        assert_eq!(w.borrow().reboots, 0);
    }

    #[test]
    fn root_refused() {
        let img = write_image("aetheron_arm_test_root.img");
        let w = Rc::new(RefCell::new(World { root_msg: "adbd cannot run as root in production builds\n", ..Default::default() }));
        let (r, _) = run_install(w, &img);
        std::fs::remove_file(&img).ok();
        assert!(r.unwrap_err().contains("userdebug"));
    }

    #[test]
    fn not_root_after_root_service() {
        let img = write_image("aetheron_arm_test_nr.img");
        let w = Rc::new(RefCell::new(World { root_msg: "some other message\n", ..Default::default() }));
        let (r, _) = run_install(w, &img);
        std::fs::remove_file(&img).ok();
        assert_eq!(r, Err("could not become root inside Android".to_string()));
    }

    #[test]
    fn reboots_once_for_writable_system() {
        let img = write_image("aetheron_arm_test_rw.img");
        let w = Rc::new(RefCell::new(World {
            root_msg: "restarting adbd as root\n",
            writable_after_reboots: 1,
            script_output: "AETHERON_NB_OK\n",
            ..Default::default()
        }));
        let (r, status) = run_install(w.clone(), &img);
        assert_eq!(r, Ok(()));
        assert_eq!(w.borrow().reboots, 2);
        assert!(status.iter().any(|s| s.contains("restarting Android once")));

        let w = Rc::new(RefCell::new(World { writable_after_reboots: 99, ..Default::default() }));
        let (r, _) = run_install(w, &img);
        std::fs::remove_file(&img).ok();
        assert!(r.unwrap_err().contains("could not be made writable"));
    }

    #[test]
    fn bad_images() {
        let p = std::env::temp_dir().join("aetheron_arm_test_junk.img");
        std::fs::write(&p, vec![0u8; 9000]).unwrap();
        let w = Rc::new(RefCell::new(World::default()));
        let (r, _) = run_install(w, &p);
        std::fs::remove_file(&p).ok();
        assert!(r.unwrap_err().contains("not an Android system image"));
        let w = Rc::new(RefCell::new(World::default()));
        let (r, _) = run_install(w, Path::new("/nonexistent/aetheron.img"));
        assert_eq!(r, Err("cannot open the image".to_string()));
    }

    #[test]
    fn active_check() {
        let w = Rc::new(RefCell::new(World { active: true, ..Default::default() }));
        assert!(arm_translation_active(&mut Fake(w)));
        let w = Rc::new(RefCell::new(World::default()));
        assert!(!arm_translation_active(&mut Fake(w)));
    }
}
