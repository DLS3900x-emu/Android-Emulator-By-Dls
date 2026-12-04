//! The contract between the two halves of the app:
//!
//! - `machine`: everything that runs Android (devices, VM, config, adb jobs),
//!   platform independent except for creating the hypervisor partition.
//! - `ui`: the Win32 window with Aetheron's own chrome and the DX presenter.
//!
//! The UI sends `UiEvent`s to the machine; the machine publishes `Status`
//! updates and shares the scanout buffer and the overlay markers with the UI.

use std::path::PathBuf;
use std::sync::{Arc, Mutex};

pub use aetheron_devices::virtio_gpu::{ScanoutBuffer, SharedScanout};

/// Settings read from `aetheron.ini` (and edited on the settings page).
#[derive(Clone, Debug, PartialEq)]
pub struct Settings {
    pub base_dir: PathBuf,
    pub images_dir: PathBuf,
    pub cache_dir: PathBuf,
    pub disk_config: PathBuf,
    pub bootconfig_file: PathBuf,
    pub setup_script: PathBuf,
    pub ram_mb: u64,
    pub cpus: u32,
    pub width: u32,
    pub height: u32,
    pub dpi: u32,
    pub network: bool,
    pub boot_splash: bool,
    pub first_boot_setup: bool,
    pub custom_launcher: bool,
    pub adb_bridge: bool,
    /// Graphics renderer (`gpu_renderer` in aetheron.ini).
    pub gpu_renderer: GpuRenderer,
    /// Android Emulator folder with lib64\\libgfxstream_backend.dll; empty = not found.
    pub gpu_dir: PathBuf,
    pub cmdline_extra: String,
}

/// Graphics renderer for Android's OpenGL ES / Vulkan.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum GpuRenderer {
    /// SwiftShader inside Android (CPU).
    #[default]
    Software,
    /// gfxstream's GLES translator on the PC's desktop OpenGL driver.
    OpenGl,
    /// gfxstream with ANGLE on Direct3D 11.
    DirectX,
    /// gfxstream with ANGLE on Vulkan.
    Vulkan,
}

impl GpuRenderer {
    pub const ALL: [GpuRenderer; 4] = [Self::Software, Self::OpenGl, Self::DirectX, Self::Vulkan];
    /// Value in aetheron.ini.
    pub fn ini_name(self) -> &'static str {
        match self {
            Self::Software => "software",
            Self::OpenGl => "opengl",
            Self::DirectX => "directx",
            Self::Vulkan => "vulkan",
        }
    }
    pub fn from_ini(v: &str) -> Self {
        Self::ALL.into_iter().find(|r| r.ini_name().eq_ignore_ascii_case(v.trim())).unwrap_or_default()
    }
    /// Label on the settings page.
    pub fn label(self) -> &'static str {
        match self {
            Self::Software => "Software (CPU)",
            Self::OpenGl => "OpenGL",
            Self::DirectX => "DirectX",
            Self::Vulkan => "Vulkan",
        }
    }
}

/// The subset of settings the settings page can change; saved to `aetheron.ini`
/// and applied on the next start.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct EditableSettings {
    pub ram_mb: u64,
    pub cpus: u32,
    pub width: u32,
    pub height: u32,
    pub dpi: u32,
    pub network: bool,
    pub boot_splash: bool,
    pub first_boot_setup: bool,
    pub custom_launcher: bool,
    pub adb_bridge: bool,
    pub gpu_renderer: GpuRenderer,
    pub gpu_dir: PathBuf,
}

impl From<&Settings> for EditableSettings {
    fn from(s: &Settings) -> Self {
        EditableSettings {
            ram_mb: s.ram_mb,
            cpus: s.cpus,
            width: s.width,
            height: s.height,
            dpi: s.dpi,
            network: s.network,
            boot_splash: s.boot_splash,
            first_boot_setup: s.first_boot_setup,
            custom_launcher: s.custom_launcher,
            adb_bridge: s.adb_bridge,
            gpu_renderer: s.gpu_renderer,
            gpu_dir: s.gpu_dir.clone(),
        }
    }
}

/// Boot progress derived from real guest log lines (never from timers).
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum BootStage {
    Starting = 0,
    KernelStarting = 1,
    UnpackingRamdisk = 2,
    FirstStageInit = 3,
    SecondStageInit = 4,
    Zygote = 5,
    SystemServer = 6,
    BootCompleted = 7,
    Stopped = 8,
}

impl BootStage {
    pub fn label(self) -> &'static str {
        match self {
            BootStage::Starting => "starting",
            BootStage::KernelStarting => "Linux kernel starting",
            BootStage::UnpackingRamdisk => "kernel: unpacking ramdisk",
            BootStage::FirstStageInit => "Android first-stage init",
            BootStage::SecondStageInit => "Android init (second stage)",
            BootStage::Zygote => "Android framework starting (zygote)",
            BootStage::SystemServer => "Android system server starting",
            BootStage::BootCompleted => "Android boot completed",
            BootStage::Stopped => "stopped",
        }
    }
    /// Progress for the boot screen, 0..=100.
    pub fn percent(self) -> i32 {
        (self as i32).clamp(0, 7) * 100 / 7
    }
}

/// What the top bar shows; the machine is the only writer.
#[derive(Clone, Debug, Default)]
pub struct Status {
    /// Free text, e.g. "guest running: Android boot completed" or an install result.
    pub text: String,
    pub stage: Option<BootStage>,
    /// True while the boot screen should cover the Android picture.
    pub splash: bool,
}

/// A labelled circle drawn over the Android picture (key-mapping hints and
/// the controls editor).
#[derive(Clone, Debug, PartialEq)]
pub struct OverlayMarker {
    /// Centre as fractions of the screen.
    pub x: f32,
    pub y: f32,
    /// Radius as a fraction of the screen height.
    pub radius: f32,
    pub label: String,
}

/// Everything the UI draws that comes from the machine side.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Overlay {
    pub markers: Vec<OverlayMarker>,
    /// 0..1, opacity of the markers.
    pub opacity: f32,
}

/// The controls shown in the game-controls card and the editor.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct ControlsView {
    pub enabled: bool,
    pub hints: bool,
    pub opacity: f32,
    pub dpad: bool,
}

/// Which control tile was dragged out of the editor.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum EditorControl {
    Tap,
    Repeat,
    Dpad,
    Swipe,
}

/// Events from the window to the machine. Coordinates on the Android screen
/// are fractions 0..1 of its width/height.
#[derive(Clone, Debug, PartialEq)]
pub enum UiEvent {
    /// Mouse on the Android screen: finger 0.
    Touch { down: bool, x: f32, y: f32 },
    /// Keyboard while the Android screen has focus (Windows virtual-key code,
    /// extended flag, repeat flag). The machine applies the key mapping first.
    Key { vk: u32, extended: bool, down: bool, repeat: bool },
    Back,
    Home,
    Recents,
    Screenshot,
    /// Files dropped on the window or chosen with the install dialog.
    Install(Vec<PathBuf>),
    SaveSettings(EditableSettings),
    FactoryResetRequested,
    SkipSplash,
    /// Game controls card.
    ControlsEnable(bool),
    ControlsHints(bool),
    ControlsOpacity(f32),
    /// Controls editor.
    EditorOpen(bool),
    /// A control was dropped on the Android screen at (x, y); `None` = centre.
    EditorDrop { control: EditorControl, at: Option<(f32, f32)> },
    /// Left click on the Android screen while the editor is open.
    EditorClick { x: f32, y: f32 },
    /// Drag on the Android screen while the editor is open (`done` on release).
    EditorDrag { x: f32, y: f32, done: bool },
    /// Right click on the Android screen while the editor is open.
    EditorRemoveAt { x: f32, y: f32 },
    EditorClearAll,
    /// Console input typed by the user (one line, newline included).
    ConsoleInput(String),
    /// The user wants to close: the machine shuts Android down, then replies
    /// with `MachineEvent::Exit`.
    CloseRequested,
    /// Sidebar volume buttons.
    VolumeUp,
    VolumeDown,
    /// Add Google's ARM64 translator from a Google x86_64 emulator image (.zip or system.img).
    InstallArmTranslation(PathBuf),
    /// Close immediately (second close while shutting down).
    CloseNow,
}

/// Events from the machine to the window.
#[derive(Clone, Debug, PartialEq)]
pub enum MachineEvent {
    Status(StatusSnapshot),
    Overlay(Overlay),
    Controls(ControlsView),
    /// Serial console output (for the console window), raw bytes as text.
    ConsoleOutput(String),
    /// The guest's scanout resolution changed.
    ScreenSize { width: u32, height: u32 },
    /// Show a modal message (title, text, is_error).
    Message { title: String, text: String, error: bool },
    /// Which renderer is actually running (shown on the Graphics settings page).
    GpuStatus(String),
    /// Ask the user to confirm a factory reset; the UI answers with
    /// `UiEvent::FactoryResetRequested` again only if confirmed... (see ui).
    ConfirmWipe,
    /// Android is down (or was never up): the window may close.
    Exit,
}

/// `Status` plus the editor state, sent as one snapshot.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct StatusSnapshot {
    pub text: String,
    pub stage_label: String,
    pub percent: i32,
    pub splash: bool,
    pub editor_open: bool,
    /// While waiting for the key of a freshly placed control.
    pub waiting_for_key: bool,
}

/// Shared handles the UI needs for drawing.
#[derive(Clone)]
pub struct Shared {
    pub scanout: SharedScanout,
    pub overlay: Arc<Mutex<Overlay>>,
}

/// Simple event channels in both directions.
pub type UiSender = std::sync::mpsc::Sender<UiEvent>;
pub type UiReceiver = std::sync::mpsc::Receiver<UiEvent>;
pub type MachineSender = std::sync::mpsc::Sender<MachineEvent>;
pub type MachineReceiver = std::sync::mpsc::Receiver<MachineEvent>;
