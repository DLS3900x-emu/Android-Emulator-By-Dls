//! `aetheron.ini`: loading, defaults and saving (comments and unknown lines are kept).

use crate::contract::{EditableSettings, GpuRenderer, Settings};
use std::path::{Path, PathBuf};

pub const DEFAULT_CMDLINE_EXTRA: &str = "console=ttyS0,115200 earlycon=uart8250,io,0x3f8,115200 8250.nr_uarts=1";
pub const GFXSTREAM_DLL: &str = "lib64/libgfxstream_backend.dll";

/// Settings as they are before `aetheron.ini` is read; paths are still relative.
pub fn defaults(base_dir: &Path) -> Settings {
    Settings {
        base_dir: base_dir.to_path_buf(),
        images_dir: PathBuf::from("android16_ci/images"),
        cache_dir: PathBuf::new(),
        disk_config: PathBuf::from("config/aetheron_disk.cfg"),
        bootconfig_file: PathBuf::from("config/aetheron_bootconfig.txt"),
        setup_script: PathBuf::from("config/aetheron_setup.sh"),
        ram_mb: 4096,
        cpus: 1,
        width: 1280,
        height: 720,
        dpi: 160,
        network: true,
        boot_splash: true,
        first_boot_setup: true,
        custom_launcher: true,
        adb_bridge: false,
        gpu_renderer: GpuRenderer::Software,
        gpu_dir: PathBuf::new(),
        cmdline_extra: DEFAULT_CMDLINE_EXTRA.to_string(),
    }
}

fn is_on(v: &str) -> bool {
    matches!(v, "on" | "1" | "true")
}

/// Relative paths are taken from `base`; drive-letter and rooted paths stay.
pub fn resolve(base: &Path, p: &Path) -> PathBuf {
    let s = p.to_string_lossy();
    let b = s.as_bytes();
    if p.is_absolute() || (b.len() > 1 && (b[1] == b':' || b[0] == b'\\' || b[0] == b'/')) {
        return p.to_path_buf();
    }
    base.join(p)
}

/// Applies the `key = value` lines of an ini file to `s`. Unparsable numbers keep the previous value.
pub fn apply_ini(text: &str, s: &mut Settings) {
    for raw in text.lines() {
        let line = raw.trim();
        if line.is_empty() || line.starts_with(['#', ';', '[']) {
            continue;
        }
        let Some((k, v)) = line.split_once('=') else { continue };
        let (k, v) = (k.trim(), v.trim());
        match k {
            "images_dir" => s.images_dir = v.into(),
            "cache_dir" => s.cache_dir = v.into(),
            "disk_config" => s.disk_config = v.into(),
            "bootconfig_file" => s.bootconfig_file = v.into(),
            "setup_script" => s.setup_script = v.into(),
            "ram_mb" => s.ram_mb = v.parse().unwrap_or(s.ram_mb),
            "cpus" => s.cpus = v.parse().unwrap_or(s.cpus),
            "display_width" => s.width = v.parse().unwrap_or(s.width),
            "display_height" => s.height = v.parse().unwrap_or(s.height),
            "display_dpi" => s.dpi = v.parse().unwrap_or(s.dpi),
            "cmdline_extra" => s.cmdline_extra = v.to_string(),
            "network" => s.network = is_on(v),
            "boot_splash" => s.boot_splash = is_on(v),
            "first_boot_setup" => s.first_boot_setup = is_on(v),
            "custom_launcher" => s.custom_launcher = is_on(v),
            "adb_bridge" => s.adb_bridge = is_on(v),
            "gpu_renderer" => s.gpu_renderer = GpuRenderer::from_ini(v),
            "gpu_dir" => s.gpu_dir = v.into(),
            _ => {}
        }
    }
}

/// The Android SDK's emulator folder when it holds the gfxstream renderer.
pub fn default_gpu_dir(local_app_data: Option<&Path>, exists: &dyn Fn(&Path) -> bool) -> PathBuf {
    let Some(l) = local_app_data else { return PathBuf::new() };
    let dir = l.join("Android").join("Sdk").join("emulator");
    if exists(&dir.join(GFXSTREAM_DLL)) {
        dir
    } else {
        PathBuf::new()
    }
}

/// Reads the ini text on top of the defaults and resolves every path.
pub fn load(
    base_dir: &Path,
    ini_text: &str,
    local_app_data: Option<&Path>,
    max_cpus: u32,
    exists: &dyn Fn(&Path) -> bool,
) -> Settings {
    let mut s = defaults(base_dir);
    apply_ini(ini_text, &mut s);
    s.images_dir = resolve(base_dir, &s.images_dir);
    s.disk_config = resolve(base_dir, &s.disk_config);
    s.bootconfig_file = resolve(base_dir, &s.bootconfig_file);
    s.setup_script = resolve(base_dir, &s.setup_script);
    s.gpu_dir = if s.gpu_dir.as_os_str().is_empty() {
        default_gpu_dir(local_app_data, exists)
    } else {
        resolve(base_dir, &s.gpu_dir)
    };
    s.cache_dir = if s.cache_dir.as_os_str().is_empty() {
        s.images_dir.join("aetheron_cache")
    } else {
        resolve(base_dir, &s.cache_dir)
    };
    s.cpus = s.cpus.clamp(1, max_cpus.max(1));
    s
}

/// The folder holding `aetheron.ini`: `start` or up to three parents; `start` itself otherwise.
pub fn find_base_dir(start: &Path, exists: &dyn Fn(&Path) -> bool) -> PathBuf {
    let mut d = start.to_path_buf();
    for _ in 0..4 {
        if exists(&d.join("aetheron.ini")) {
            return d;
        }
        match d.parent() {
            Some(p) if !p.as_os_str().is_empty() => d = p.to_path_buf(),
            _ => break,
        }
    }
    start.to_path_buf()
}

/// Loads the settings from disk, for the real process.
pub fn load_from_disk() -> Settings {
    let exe_dir = std::env::current_exe().ok().and_then(|p| p.parent().map(Path::to_path_buf)).unwrap_or_default();
    let is_file = |p: &Path| p.is_file();
    let base = find_base_dir(&exe_dir, &is_file);
    let text = std::fs::read_to_string(base.join("aetheron.ini")).unwrap_or_default();
    let max_cpus = std::thread::available_parallelism().map(|n| n.get() as u32).unwrap_or(1).min(8);
    let lad = std::env::var_os("LOCALAPPDATA").map(PathBuf::from);
    let s = load(&base, &text, lad.as_deref(), max_cpus, &is_file);
    if let Some(requested) = requested_cpus(&text) {
        if requested > s.cpus {
            aetheron_core::trace!("settings: cpus={} requested; this PC allows {}", requested, s.cpus);
        }
    }
    s
}

fn requested_cpus(text: &str) -> Option<u32> {
    text.lines().find_map(|l| {
        let (k, v) = l.split_once('=')?;
        (k.trim() == "cpus").then(|| v.trim().parse().ok()).flatten()
    })
}

fn onoff(b: bool) -> &'static str {
    if b {
        "on"
    } else {
        "off"
    }
}

/// Rewrites the settings-page keys in `existing`, keeping comments and every other line;
/// missing keys are appended. Lines are written with CRLF.
pub fn save_ini_text(existing: &str, u: &EditableSettings) -> String {
    let values: Vec<(&str, String)> = vec![
        ("ram_mb", u.ram_mb.to_string()),
        ("cpus", u.cpus.to_string()),
        ("display_width", u.width.to_string()),
        ("display_height", u.height.to_string()),
        ("display_dpi", u.dpi.to_string()),
        ("network", onoff(u.network).into()),
        ("boot_splash", onoff(u.boot_splash).into()),
        ("first_boot_setup", onoff(u.first_boot_setup).into()),
        ("custom_launcher", onoff(u.custom_launcher).into()),
        ("adb_bridge", onoff(u.adb_bridge).into()),
        ("gpu_renderer", u.gpu_renderer.ini_name().into()),
        ("gpu_dir", u.gpu_dir.to_string_lossy().into_owned()),
    ];
    let mut lines: Vec<String> = existing.lines().map(|l| l.trim_end_matches('\r').to_string()).collect();
    for (k, v) in &values {
        let mut found = false;
        for line in lines.iter_mut() {
            if let Some((lk, _)) = line.split_once('=') {
                if lk.trim() == *k {
                    *line = format!("{k} = {v}");
                    found = true;
                }
            }
        }
        if !found {
            lines.push(format!("{k} = {v}"));
        }
    }
    let mut out = String::new();
    for l in lines {
        out.push_str(&l);
        out.push_str("\r\n");
    }
    out
}

pub fn save_to_disk(base_dir: &Path, u: &EditableSettings) -> std::io::Result<()> {
    let path = base_dir.join("aetheron.ini");
    let existing = std::fs::read_to_string(&path).unwrap_or_default();
    std::fs::write(path, save_ini_text(&existing, u))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn none(_: &Path) -> bool {
        false
    }

    #[test]
    fn defaults_without_ini() {
        let s = load(Path::new("/base"), "", None, 8, &none);
        assert_eq!(s.ram_mb, 4096);
        assert_eq!((s.width, s.height, s.dpi), (1280, 720, 160));
        assert!(s.network && s.boot_splash && s.first_boot_setup && s.custom_launcher && !s.adb_bridge);
        assert_eq!(s.gpu_renderer, GpuRenderer::Software);
        assert_eq!(s.images_dir, Path::new("/base").join("android16_ci/images"));
        assert_eq!(s.cache_dir, s.images_dir.join("aetheron_cache"));
        assert_eq!(s.cmdline_extra, DEFAULT_CMDLINE_EXTRA);
    }

    #[test]
    fn parses_keys_and_ignores_comments() {
        let ini = "[section]\n# ram_mb = 1\n; cpus = 7\nram_mb = 2048\ncpus = 4\ndisplay_width=800\nnetwork = off\n\
                   adb_bridge = true\ngpu_renderer = Vulkan\ncmdline_extra = quiet\nbogus line\nram_mb_x = 3\n";
        let s = load(Path::new("/b"), ini, None, 8, &none);
        assert_eq!((s.ram_mb, s.cpus, s.width), (2048, 4, 800));
        assert!(!s.network && s.adb_bridge);
        assert_eq!(s.gpu_renderer, GpuRenderer::Vulkan);
        assert_eq!(s.cmdline_extra, "quiet");
    }

    #[test]
    fn bad_number_keeps_default_and_unknown_renderer_is_software() {
        let s = load(Path::new("/b"), "ram_mb = lots\ngpu_renderer = metal\n", None, 8, &none);
        assert_eq!(s.ram_mb, 4096);
        assert_eq!(s.gpu_renderer, GpuRenderer::Software);
    }

    #[test]
    fn cpus_are_clamped() {
        assert_eq!(load(Path::new("/b"), "cpus = 64", None, 6, &none).cpus, 6);
        assert_eq!(load(Path::new("/b"), "cpus = 0", None, 6, &none).cpus, 1);
    }

    #[test]
    fn absolute_and_drive_paths_are_kept() {
        let s = load(Path::new("/b"), "images_dir = D:\\imgs\ncache_dir = /abs/cache\n", None, 8, &none);
        assert_eq!(s.images_dir, Path::new("D:\\imgs"));
        assert_eq!(s.cache_dir, Path::new("/abs/cache"));
    }

    #[test]
    fn gpu_dir_default_needs_the_dll() {
        let lad = Path::new("/lad");
        let dll = lad.join("Android").join("Sdk").join("emulator").join(GFXSTREAM_DLL);
        let has = |p: &Path| p == dll;
        assert_eq!(load(Path::new("/b"), "", Some(lad), 8, &has).gpu_dir, lad.join("Android/Sdk/emulator"));
        assert!(load(Path::new("/b"), "", Some(lad), 8, &none).gpu_dir.as_os_str().is_empty());
        assert_eq!(load(Path::new("/b"), "gpu_dir = /x", Some(lad), 8, &has).gpu_dir, Path::new("/x"));
    }

    #[test]
    fn base_dir_search_walks_up_three_parents() {
        let has = |p: &Path| p == Path::new("/a/aetheron.ini");
        assert_eq!(find_base_dir(Path::new("/a/b/c/d"), &has), Path::new("/a"));
        assert_eq!(find_base_dir(Path::new("/a/b/c/d/e"), &has), Path::new("/a/b/c/d/e"));
    }

    #[test]
    fn save_keeps_comments_and_appends_missing_keys() {
        let u = EditableSettings {
            ram_mb: 8192,
            cpus: 2,
            width: 1920,
            height: 1080,
            dpi: 240,
            network: false,
            boot_splash: true,
            first_boot_setup: false,
            custom_launcher: true,
            adb_bridge: true,
            gpu_renderer: GpuRenderer::DirectX,
            gpu_dir: PathBuf::from("C:\\emu"),
        };
        let old = "# my settings\r\nram_mb = 4096\r\nimages_dir = x\r\nnetwork=on\r\n";
        let out = save_ini_text(old, &u);
        assert!(out.starts_with("# my settings\r\nram_mb = 8192\r\nimages_dir = x\r\nnetwork = off\r\n"));
        assert!(out.contains("gpu_renderer = directx\r\n"));
        assert!(out.contains("gpu_dir = C:\\emu\r\n"));
        assert!(out.contains("adb_bridge = on\r\n"));
        assert_eq!(out.matches("ram_mb").count(), 1);
        // Saved values read back the same.
        let s = load(Path::new("/b"), &out, None, 8, &none);
        assert_eq!(EditableSettings::from(&s).ram_mb, 8192);
        assert_eq!(s.gpu_renderer, GpuRenderer::DirectX);
        assert!(!s.first_boot_setup);
    }
}
