// Aetheron: boots an Android (Cuttlefish x86_64) guest on the Windows
// Hypervisor Platform.
//
// Files written next to the executable's working folder:
//   serial.log   - guest kernel console (ttyS0)
//   hvc0..19.log - guest virtio consoles (/dev/hvc0..19; hvc2 is logcat)
//   trace.log    - host-side VMM diagnostics
#include <windows.h>
#include <shellapi.h>
#include <shlobj.h>
#include <commdlg.h>
#include <windowsx.h>

#include <atomic>
#include <fstream>
#include <map>
#include <memory>
#include <sstream>
#include <string>
#include <thread>
#include <vector>

#include "boot/android_boot.h"
#include "boot/linux_loader.h"
#include "boot/mptable.h"
#include "boot/ramdisk_inspect.h"
#include "common/file_util.h"
#include "common/host_clock.h"
#include "common/log.h"
#include "devices/cmos_rtc.h"
#include "devices/ioapic.h"
#include "devices/pci.h"
#include "devices/pic8259.h"
#include "devices/pit.h"
#include "devices/uart16550.h"
#include "devices/virtio_blk.h"
#include "devices/virtio_console.h"
#include "devices/virtio_gpu.h"
#include "devices/virtio_input.h"
#include "devices/virtio_net.h"
#include "devices/virtio_vsock.h"
#include "disk/composite_disk.h"
#include "disk/disk_config.h"
#include "gpu/gfxstream_renderer.h"
#include "host/adb_client.h"
#include "host/android_image.h"
#include "host/oemlock.h"
#include "host/vsock_stream.h"
#include "host/zip_reader.h"
#include "host/vsock_tcp_bridge.h"
#include "ui/dx12_display.h"
#include "ui/boot_stage.h"
#include "ui/controls_ui.h"
#include "ui/gdiplus_util.h"
#include "ui/keymap.h"
#include "ui/keymapper.h"
#include "ui/serial_console.h"
#include "ui/shell_ui.h"
#include "vmm/guest_memory.h"
#include "vmm/whpx_vm.h"

using namespace Aetheron;

namespace {

constexpr UINT WM_APP_STATUS = WM_APP + 1;

// PCI slot assignment. The block device slot is also what Android's
// first-stage init needs in androidboot.boot_devices.
constexpr uint8_t kSlotDisk = 1;
constexpr uint8_t kSlotHvc0 = 2;  // hvc0..hvc3 in slots 2..5
// Cuttlefish's guest HALs expect the launcher's console layout: hvc0 kernel
// log, hvc1 console, hvc2 logcat, then one port per host-side service up to
// hvc19 (see crosvm_manager.cpp). A HAL whose port is missing crash-loops.
constexpr int kNumHvc = 20;
constexpr int kHvcLogcat = 2, kHvcOemLock = 10;
constexpr uint8_t kSlotGpu = 6;
constexpr uint8_t kSlotTouch = 7;
constexpr uint8_t kSlotKeyboard = 8;
constexpr uint8_t kSlotNet = 9;   // shares an interrupt line with slot 1 (PCI INTx is wired-OR)
constexpr uint8_t kSlotVsock = 10;
constexpr uint8_t kSlotHvc4 = 11;  // hvc4..hvc19 in slots 11..26 (the guest numbers consoles in slot order)
constexpr UINT WM_APP_CLOSE_NOW = WM_APP + 2;
constexpr UINT WM_APP_LAYOUT = WM_APP + 3;
constexpr wchar_t kWipeMarker[] = L"\\wipe_data_on_next_start";
constexpr UINT kCmdCollectLogs = 101, kCmdShowConsole = 102, kCmdOpenFolder = 103, kCmdExit = 104, kCmdWipe = 105,
               kCmdSkipSplash = 106;
uint8_t SlotForHvc(int i) { return uint8_t(i < 4 ? kSlotHvc0 + i : kSlotHvc4 + (i - 4)); }
uint32_t GsiForSlot(uint8_t slot) {
    if (slot < kSlotHvc4) return 16 + (slot - 1) % 8;
    // The extra service consoles are nearly idle; keep them off the lines of
    // the disk, GPU, network and logcat so those interrupts stay cheap.
    static const uint32_t kQuietLines[] = {17, 18, 20};
    return kQuietLines[(slot - kSlotHvc4) % 3];
}

struct Settings {
    std::wstring base_dir;
    std::wstring images_dir = L"android16_ci\\images";
    std::wstring cache_dir;  // default: <images>\aetheron_cache
    std::wstring disk_config = L"config\\aetheron_disk.cfg";
    std::wstring bootconfig_file = L"config\\aetheron_bootconfig.txt";
    uint64_t ram_mb = 4096;
    uint32_t cpus = 1;
    uint32_t width = 1280, height = 720;
    uint32_t dpi = 160;
    bool network = true;
    bool boot_splash = true;
    bool first_boot_setup = true;
    bool custom_launcher = true;
    bool adb_bridge = false;
    // Graphics: 0 = software (CPU), 1 = OpenGL, 2 = DirectX, 3 = Vulkan.
    uint32_t gpu_renderer = 0;
    // Android Emulator folder holding the renderer (lib64\\libgfxstream_backend.dll).
    std::wstring gpu_dir;
    std::wstring setup_script = L"config\\aetheron_setup.sh";
    std::string cmdline_extra = "console=ttyS0,115200 earlycon=uart8250,io,0x3f8,115200 8250.nr_uarts=1";
};

struct App {
    Settings s;
    HWND hwnd = nullptr;
    GuestMemory mem;
    std::unique_ptr<IoApic> ioapic;
    std::unique_ptr<Pic8259> pic;
    std::unique_ptr<Pit> pit;
    std::unique_ptr<CmosRtc> rtc;
    std::unique_ptr<Uart16550> uart;
    std::unique_ptr<PciBus> pci;
    std::vector<std::unique_ptr<VirtioPciDevice>> virtio;
    VirtioInput* touch = nullptr;
    VirtioInput* keyboard = nullptr;
    VirtioNet* net = nullptr;
    VirtioVsock* vsock = nullptr;
    std::unique_ptr<VsockTcpBridge> adb_bridge;
    std::atomic<bool> adb_busy{false};
    std::unique_ptr<OemLockResponder> oemlock;
    std::unique_ptr<GfxstreamRenderer> gpu_renderer;  // null: software rendering
    std::atomic<VirtioGpu*> gpu{nullptr};
    std::string gpu_status = "software (CPU)";
    std::mutex gpu_status_mutex;
    std::unique_ptr<PortDevice> reset_ports;
    std::thread shutdown_thread;
    std::atomic<bool> shutting_down{false};
    std::atomic<bool> closing{false};
    HWND view = nullptr;  // child window showing the guest screen at its aspect ratio
    uint32_t view_w = 0, view_h = 0;
    std::atomic<bool> reveal{false};
    ShellUi ui;
    KeyMapper keymap;
    bool touch_active[KeyMapper::kSlots] = {};  // fingers currently down on the guest touch screen
    int touch_next_id = 1;
    ControlsPopup controls_popup;               // the "Game controls" card
    bool popup_was_open = false;                // at the last mouse press on the main window
    bool editor = false;                        // controls editor: clicks on the screen edit, they do not touch
    int capture = 0;                            // Capture: what the next key press is for
    int cap_item = -1;
    bool cap_new = false;                       // the item waiting for its key was just dropped
    bool ed_dragging = false, ed_moved = false;
    int ed_target = -1;
    POINT ed_down = {0, 0};
    UiSettings pending;  // what the settings page shows (saved values)
    HMENU popup = nullptr;
    bool fullscreen = false;
    bool tracking_mouse = false;
    WINDOWPLACEMENT saved_placement = {};
    SerialConsole console;
    std::unique_ptr<BootStageTracker> stage;
    ScanoutBuffer scanout;
    Dx12Display display;
    WhpxVm vm;
    std::thread setup_thread, timer_thread;
    std::atomic<bool> quit{false};
    bool touching = false;
} g;

std::wstring Widen(const std::string& s) {
    int n = MultiByteToWideChar(CP_UTF8, 0, s.c_str(), int(s.size()), nullptr, 0);
    std::wstring w(n, 0);
    MultiByteToWideChar(CP_UTF8, 0, s.c_str(), int(s.size()), &w[0], n);
    return w;
}

std::string Trim(const std::string& s) {
    size_t a = s.find_first_not_of(" \t\r\n"), b = s.find_last_not_of(" \t\r\n");
    return a == std::string::npos ? "" : s.substr(a, b - a + 1);
}

std::wstring Resolve(const std::wstring& base, const std::wstring& p) {
    if (p.size() > 1 && (p[1] == L':' || p[0] == L'\\')) return p;
    return base + L"\\" + p;
}

void UpdateSplash(const std::string& status) {
    const int rank = g.stage ? g.stage->rank() : 0;
    const bool show = g.s.boot_splash && !g.reveal && rank < BootStageTracker::kRankBootCompleted;
    const std::string prefix = "guest running: ";
    const std::string text = status.rfind(prefix, 0) == 0 ? status.substr(prefix.size()) : status;
    g.display.SetSplash(show, rank * 100 / BootStageTracker::kRankBootCompleted, Widen(text));
}

void SetStatus(const std::string& text) {
    Log("status: %s", text.c_str());
    UpdateSplash(text);
    if (g.hwnd) PostMessageW(g.hwnd, WM_APP_STATUS, 0, LPARAM(new std::wstring(Widen(text))));
}

bool FileExists(const std::wstring& p) {
    DWORD a = GetFileAttributesW(p.c_str());
    return a != INVALID_FILE_ATTRIBUTES && !(a & FILE_ATTRIBUTE_DIRECTORY);
}

// Finds the folder containing aetheron.ini: the exe folder or up to 3 parents.
std::wstring FindBaseDir() {
    wchar_t buf[MAX_PATH];
    GetModuleFileNameW(nullptr, buf, MAX_PATH);
    std::wstring dir = buf;
    dir = dir.substr(0, dir.find_last_of(L"\\/"));
    std::wstring d = dir;
    for (int i = 0; i < 4; ++i) {
        if (FileExists(d + L"\\aetheron.ini")) return d;
        size_t p = d.find_last_of(L"\\/");
        if (p == std::wstring::npos) break;
        d = d.substr(0, p);
    }
    return dir;
}

const char* const kGpuRendererNames[] = {"software", "opengl", "directx", "vulkan"};

uint32_t GpuRendererFromName(const std::string& v) {
    for (uint32_t i = 0; i < 4; ++i)
        if (_stricmp(v.c_str(), kGpuRendererNames[i]) == 0) return i;
    return 0;
}

// The Android SDK's emulator folder, if installed in the usual place.
std::wstring DefaultGpuDir() {
    wchar_t buf[MAX_PATH];
    const DWORD n = GetEnvironmentVariableW(L"LOCALAPPDATA", buf, MAX_PATH);
    if (!n || n >= MAX_PATH) return L"";
    const std::wstring dir = std::wstring(buf) + L"\\Android\\Sdk\\emulator";
    return GetFileAttributesW((dir + L"\\lib64\\libgfxstream_backend.dll").c_str()) != INVALID_FILE_ATTRIBUTES ? dir
                                                                                                             : L"";
}

void LoadSettings() {
    g.s.base_dir = FindBaseDir();
    std::string ini;
    ReadTextFile(g.s.base_dir + L"\\aetheron.ini", &ini);
    std::istringstream f(ini);
    std::string line;
    while (std::getline(f, line)) {
        line = Trim(line);
        if (line.empty() || line[0] == '#' || line[0] == ';' || line[0] == '[') continue;
        size_t eq = line.find('=');
        if (eq == std::string::npos) continue;
        std::string k = Trim(line.substr(0, eq)), v = Trim(line.substr(eq + 1));
        if (k == "images_dir") g.s.images_dir = Widen(v);
        else if (k == "cache_dir") g.s.cache_dir = Widen(v);
        else if (k == "disk_config") g.s.disk_config = Widen(v);
        else if (k == "bootconfig_file") g.s.bootconfig_file = Widen(v);
        else if (k == "ram_mb") g.s.ram_mb = std::stoull(v);
        else if (k == "cpus") g.s.cpus = std::stoul(v);
        else if (k == "display_width") g.s.width = std::stoul(v);
        else if (k == "display_height") g.s.height = std::stoul(v);
        else if (k == "display_dpi") g.s.dpi = std::stoul(v);
        else if (k == "cmdline_extra") g.s.cmdline_extra = v;
        else if (k == "network") g.s.network = (v == "on" || v == "1" || v == "true");
        else if (k == "boot_splash") g.s.boot_splash = (v == "on" || v == "1" || v == "true");
        else if (k == "first_boot_setup") g.s.first_boot_setup = (v == "on" || v == "1" || v == "true");
        else if (k == "custom_launcher") g.s.custom_launcher = (v == "on" || v == "1" || v == "true");
        else if (k == "setup_script") g.s.setup_script = Widen(v);
        else if (k == "adb_bridge") g.s.adb_bridge = (v == "on" || v == "1" || v == "true");
        else if (k == "gpu_renderer") g.s.gpu_renderer = GpuRendererFromName(v);
        else if (k == "gpu_dir") g.s.gpu_dir = Widen(v);
    }
    g.s.images_dir = Resolve(g.s.base_dir, g.s.images_dir);
    g.s.disk_config = Resolve(g.s.base_dir, g.s.disk_config);
    g.s.bootconfig_file = Resolve(g.s.base_dir, g.s.bootconfig_file);
    g.s.setup_script = Resolve(g.s.base_dir, g.s.setup_script);
    g.s.gpu_dir = g.s.gpu_dir.empty() ? DefaultGpuDir() : Resolve(g.s.base_dir, g.s.gpu_dir);
    if (g.s.gpu_renderer > 3) g.s.gpu_renderer = 0;
    g.s.cache_dir = g.s.cache_dir.empty() ? g.s.images_dir + L"\\aetheron_cache" : Resolve(g.s.base_dir, g.s.cache_dir);
    SYSTEM_INFO si;
    GetSystemInfo(&si);
    const uint32_t max_cpus = si.dwNumberOfProcessors < 8 ? si.dwNumberOfProcessors : 8;
    if (g.s.cpus < 1) g.s.cpus = 1;
    if (g.s.cpus > max_cpus) {
        Log("settings: cpus=%u requested; this PC allows %u", g.s.cpus, max_cpus);
        g.s.cpus = max_cpus;
    }
}

// Parses "key = value" bootconfig lines into an ordered map.
void ParseBootconfig(const std::string& text, std::vector<std::pair<std::string, std::string>>* kv) {
    std::istringstream ss(text);
    std::string line;
    while (std::getline(ss, line)) {
        size_t hash = line.find('#');
        if (hash != std::string::npos) line.resize(hash);
        size_t eq = line.find('=');
        if (eq == std::string::npos) continue;
        std::string k = Trim(line.substr(0, eq)), v = Trim(line.substr(eq + 1));
        if (k.empty()) continue;
        bool replaced = false;
        for (auto& e : *kv)
            if (e.first == k) {
                e.second = v;
                replaced = true;
            }
        if (!replaced) kv->emplace_back(k, v);
    }
}

// Types config\aetheron_setup.sh into Android's console shell once Android
// has booted. A marker file in the guest (named after the script's contents)
// makes it run only once per script version.
void RunGuestSetup() {
    std::string text;
    if (!ReadTextFile(g.s.setup_script, &text)) {
        Log("setup: %ls not found, skipping", g.s.setup_script.c_str());
        return;
    }
    std::vector<std::string> lines;
    uint32_t hash = 2166136261u ^ 2;  // bump to make every installation run the script once more
    std::istringstream ss(text);
    std::string line;
    while (std::getline(ss, line)) {
        line = Trim(line);
        if (line.empty() || line[0] == '#') continue;
        for (char c : line) hash = (hash ^ uint8_t(c)) * 16777619u;
        lines.push_back(line);
    }
    if (lines.empty()) return;
    for (int i = 0; i < 80 && !g.quit; ++i) Sleep(100);  // let the launcher settle first
    char marker[64];
    snprintf(marker, sizeof(marker), "/data/local/tmp/.aetheron_setup_%08x", hash);
    lines.insert(lines.begin(), std::string("if [ ! -e ") + marker + " ]; then");
    lines.push_back(std::string("touch ") + marker + "; echo aetheron-setup-done");
    lines.push_back("fi");
    Log("setup: sending %zu lines to the Android console (runs once; marker %s)", lines.size(), marker);
    for (const std::string& l : lines) {
        if (g.quit || g.shutting_down) return;
        const std::string out = l + "\n";
        g.uart->InjectInput(out.data(), out.size());
        Sleep(40);
    }
}

void ProvisionLauncher();
bool WaitAndroidReady(int seconds);

void TimerThread() {
    HANDLE t = CreateWaitableTimerExW(nullptr, nullptr, CREATE_WAITABLE_TIMER_HIGH_RESOLUTION, TIMER_ALL_ACCESS);
    if (!t) t = CreateWaitableTimerW(nullptr, TRUE, nullptr);
    bool halt_seen = false, setup_sent = false;
    while (!g.quit) {
        if (!setup_sent && g.stage->rank() >= BootStageTracker::kRankZygote) {
            setup_sent = true;
            std::thread([] {
                // Ask Android itself when it is ready rather than trusting a log line.
                if (!WaitAndroidReady(600)) return;
                if (g.stage->rank() < BootStageTracker::kRankBootCompleted) {
                    g.reveal = true;  // the log marker was missed; do not leave the boot screen up
                    SetStatus("guest running: Android boot completed");
                }
                // Home screen first, then the clean-up script (which ends on the home screen).
                ProvisionLauncher();
                if (g.s.first_boot_setup) RunGuestSetup();
            }).detach();
        }
        if (!halt_seen && g.stage->halted()) {
            halt_seen = true;
            g.vm.RequestStop("Android powered off");
        }
        uint64_t now = HostNowNs();
        g.pit->Poll(now);
        uint64_t next = g.pit->NextDeadlineNs();
        uint64_t wait_ns = 10000000;  // re-check at least every 10 ms
        now = HostNowNs();
        if (next != UINT64_MAX) wait_ns = next > now ? next - now : 0;
        if (wait_ns > 10000000) wait_ns = 10000000;
        if (wait_ns < 50000) continue;
        LARGE_INTEGER due;
        due.QuadPart = -int64_t(wait_ns / 100);
        SetWaitableTimer(t, &due, 0, nullptr, nullptr, FALSE);
        WaitForSingleObject(t, 20);
    }
    CloseHandle(t);
}

std::string Narrow(const std::wstring& w) {
    char b[MAX_PATH * 3];
    WideCharToMultiByte(CP_ACP, 0, w.c_str(), -1, b, sizeof(b), nullptr, nullptr);
    return b;
}

// The ways a PC guest resets itself. There is no firmware to restart into,
// so a reset stops the VM with the cause instead of ending in a triple fault.
class ResetPorts : public PortDevice {
public:
    uint32_t PortRead(uint16_t port, uint8_t) override { return port == 0xCF9 ? 0 : 0xFF; }
    void PortWrite(uint16_t port, uint8_t size, uint32_t value) override {
        const char* via = nullptr;
        if (port == 0x64 && (value & 0xFF) == 0xFE) via = "keyboard-controller reset";
        else if (port == 0xCF9 && size == 1 && (value & 0x04)) via = "reset control register (0xCF9)";
        else if (port == 0x92 && (value & 0x01)) via = "fast reset (port 0x92)";
        if (!via) return;
        Log("guest requested a reset via %s", via);
        g.vm.RequestStop(std::string("Android restarted or powered off (") + via +
                         ") - close and start Aetheron again");
    }
};

// Factory reset requested from the menu: drop the writable partitions so they
// are rebuilt from the images on this start.
void WipeIfRequested() {
    const std::wstring marker = g.s.base_dir + kWipeMarker;
    if (!FileExists(marker)) return;
    for (const wchar_t* name : {L"userdata", L"metadata", L"misc", L"frp"}) {
        const std::wstring f = g.s.cache_dir + L"\\" + name + L".raw";
        if (!FileExists(f)) continue;
        Log("wipe: deleting %ls (%s)", f.c_str(), DeleteFileW(f.c_str()) ? "ok" : "FAILED");
    }
    DeleteFileW(marker.c_str());
}

void SetGpuStatus(const std::string& s) {
    std::lock_guard<std::mutex> lock(g.gpu_status_mutex);
    g.gpu_status = s;
}

// Starts the GPU renderer picked on the Graphics settings page. On failure
// Android still starts, with software rendering, and the reason is shown.
void StartGpuRenderer() {
    g.gpu_renderer.reset();
    SetGpuStatus("software (CPU)");
    if (g.s.gpu_renderer == 0) return;
    const GpuBackend backend = g.s.gpu_renderer == 1   ? GpuBackend::kOpenGL
                               : g.s.gpu_renderer == 2 ? GpuBackend::kDirectX
                                                       : GpuBackend::kVulkan;
    std::string err;
    auto r = std::make_unique<GfxstreamRenderer>();
    if (g.s.gpu_dir.empty()) {
        err = "renderer files not found: choose the Android Emulator folder in Settings > Graphics";
    } else if (r->Load(g.s.gpu_dir, backend, &err) &&
               r->Init(g.s.width, g.s.height,
                       [](uint32_t ctx, uint8_t ring, bool per_ring, uint64_t id) {
                           if (VirtioGpu* gpu = g.gpu.load()) gpu->SignalFence(ctx, ring, per_ring, id);
                       },
                       &err)) {
        g.gpu_renderer = std::move(r);
        SetGpuStatus(std::string(GpuBackendName(backend)) + " on the PC's GPU");
        Log("gpu: hardware rendering with %s", GpuBackendName(backend));
        return;
    }
    Log("gpu: %s - using software rendering", err.c_str());
    SetGpuStatus("software (CPU) - " + err);
    SetStatus("GPU renderer unavailable, using software rendering: " + err);
}

// Android's graphics drivers for gfxstream (as Cuttlefish's --gpu_mode=gfxstream):
// GLES and Vulkan go to the host instead of SwiftShader/ANGLE inside Android.
void UseGpuDrivers(std::vector<std::pair<std::string, std::string>>* bc) {
    for (auto it = bc->begin(); it != bc->end();)
        it = it->first == "androidboot.hardware.hwcomposer.mode" || it->first == "androidboot.hardware.angle"
                 ? bc->erase(it)
                 : it + 1;
    ParseBootconfig(
        "androidboot.hardware.gralloc = minigbm\n"
        "androidboot.hardware.hwcomposer = ranchu\n"
        "androidboot.vendor.apex.com.android.hardware.graphics.composer = com.android.hardware.graphics.composer.ranchu\n"
        "androidboot.hardware.egl = emulation\n"
        "androidboot.hardware.vulkan = ranchu\n"
        "androidboot.hardware.gltransport = virtio-gpu-asg\n"
        "androidboot.opengles.version = 196609\n",
        bc);
}

// Sets androidboot.fstab_suffix like Cuttlefish's launcher, unless configured.
void AddFstabSuffix(const AndroidBootFiles& boot, const std::vector<PartitionSpec>& parts,
                    std::vector<std::pair<std::string, std::string>>* bc) {
    for (auto& e : *bc)
        if (e.first == "androidboot.fstab_suffix") {
            Log("fstab: using configured androidboot.fstab_suffix = %s", e.second.c_str());
            return;
        }
    std::vector<std::string> files;
    for (const auto* rd : {&boot.vendor_ramdisk, &boot.generic_ramdisk}) {
        std::string format;
        std::vector<std::string> f = ListRamdiskFiles(*rd, &format);
        Log("fstab: ramdisk format %s, %s, %zu files", format.c_str(),
            f.empty() ? "NOT readable" : "readable", f.size());
        files.insert(files.end(), f.begin(), f.end());
    }
    for (auto& f : files)
        if (f.find("fstab.") != std::string::npos) Log("fstab: ramdisk contains %s", f.c_str());
    std::string fs;
    for (auto& p : parts)
        if (p.name == "userdata") fs = DetectFilesystem(p.file);
    Log("fstab: userdata filesystem: %s", fs.empty() ? "not formatted yet (assuming f2fs)" : fs.c_str());
    std::string suffix = ChooseFstabSuffix(files, fs);
    if (suffix.empty()) {
        Log("fstab: no fstab.* file found in the ramdisks; first-stage mount will fail. Set "
            "androidboot.fstab_suffix in aetheron_bootconfig.txt");
        return;
    }
    Log("fstab: setting androidboot.fstab_suffix = %s", suffix.c_str());
    bc->emplace_back("androidboot.fstab_suffix", suffix);
}

bool SetupAndStart() {
    std::string err;
    std::string why;
    if (!WhpxVm::IsAvailable(&why)) {
        SetStatus("cannot start: " + why);
        MessageBoxW(g.hwnd,
                    L"Windows Hypervisor Platform is not available.\n\n"
                    L"Enable it in \"Turn Windows features on or off\" (tick \"Windows Hypervisor Platform\" and "
                    L"\"Virtual Machine Platform\"), make sure virtualization (VT-x / AMD-V) is enabled in your "
                    L"BIOS/UEFI, then restart Windows yourself.",
                    L"Aetheron", MB_OK | MB_ICONWARNING);
        return false;
    }

    // 1. Android boot images
    SetStatus("loading Android boot images");
    AndroidBootFiles boot;
    if (!LoadAndroidBootImages(g.s.images_dir + L"\\boot.img", g.s.images_dir + L"\\init_boot.img",
                               g.s.images_dir + L"\\vendor_boot.img", &boot, &err)) {
        SetStatus("cannot start: " + err);
        return false;
    }

    // 2. Disk
    SetStatus("preparing disk (the first run expands sparse images and can take a few minutes)");
    CreateDirectoryW(g.s.cache_dir.c_str(), nullptr);
    WipeIfRequested();
    std::vector<PartitionSpec> parts;
    if (!PrepareDiskPartitions(g.s.disk_config, g.s.images_dir, g.s.cache_dir, &parts, &err)) {
        SetStatus("cannot start: disk: " + err);
        return false;
    }
    auto disk = std::make_unique<CompositeDisk>();
    if (!disk->Build(parts)) {
        SetStatus("cannot start: failed to build the composite disk (see trace.log)");
        return false;
    }

    // 3. Bootconfig: vendor_boot's section, plus values the launcher provides.
    StartGpuRenderer();
    std::vector<std::pair<std::string, std::string>> bc;
    ParseBootconfig(boot.vendor_bootconfig, &bc);
    char bootdev[64];
    snprintf(bootdev, sizeof(bootdev), "pci0000:00/0000:00:%02x.0", kSlotDisk);
    ParseBootconfig(std::string("androidboot.boot_devices = ") + bootdev + "\n", &bc);
    ParseBootconfig("androidboot.ddr_size = " + std::to_string(g.s.ram_mb) + "MB\n", &bc);
    {
        std::string text;
        if (!ReadTextFile(g.s.bootconfig_file, &text))
            Log("bootconfig: %ls not found, using only vendor_boot values", g.s.bootconfig_file.c_str());
        ParseBootconfig(text, &bc);
    }
    // The density from aetheron.ini (settings page) wins over the bootconfig file.
    ParseBootconfig("androidboot.lcd_density = " + std::to_string(g.s.dpi) + "\n", &bc);
    AddFstabSuffix(boot, parts, &bc);
    if (g.gpu_renderer) UseGpuDrivers(&bc);
    std::string bootconfig;
    for (auto& e : bc) bootconfig += e.first + " = " + e.second + "\n";
    Log("bootconfig (%zu entries):\n%s", bc.size(), bootconfig.c_str());
    std::vector<uint8_t> initrd = BuildInitrdWithBootconfig(boot, bootconfig);

    std::string cmdline = Trim(boot.boot_cmdline + " " + boot.vendor_cmdline + " " + g.s.cmdline_extra);
    if (cmdline.find("bootconfig") == std::string::npos) cmdline += " bootconfig";
    Log("kernel cmdline: %s", cmdline.c_str());

    // 4. Memory and platform devices
    SetStatus("creating virtual machine");
    if (!g.mem.Allocate(g.s.ram_mb << 20)) {
        SetStatus("cannot start: not enough host memory for " + std::to_string(g.s.ram_mb) + " MiB");
        return false;
    }
    if (!g.vm.Create(g.s.cpus, &g.mem)) {
        SetStatus("cannot start: hypervisor partition setup failed (see trace.log)");
        return false;
    }
    const uint8_t ioapic_id = uint8_t(g.s.cpus);
    g.ioapic = std::make_unique<IoApic>(ioapic_id, [](const ApicMessage& m) { g.vm.DeliverInterrupt(m); });
    g.pic = std::make_unique<Pic8259>();
    g.pit = std::make_unique<Pit>(g.ioapic.get());
    g.rtc = std::make_unique<CmosRtc>(g.ioapic.get());
    g.rtc->SetMemorySize(g.mem.low_size(), g.mem.high_size());
    std::wstring serial_log = g.s.base_dir + L"\\serial.log";
    char serial_path[MAX_PATH * 3];
    WideCharToMultiByte(CP_ACP, 0, serial_log.c_str(), -1, serial_path, sizeof(serial_path), nullptr, nullptr);
    g.uart = std::make_unique<Uart16550>(0x3F8, 4, g.ioapic.get(), serial_path);
    g.stage = std::make_unique<BootStageTracker>([](const std::string& st) { SetStatus("guest running: " + st); });
    g.uart->SetTxObserver([](char c) {
        g.console.Append(c);
        g.stage->Feed(c);
    });
    g.pci = std::make_unique<PciBus>(g.ioapic.get());

    g.vm.SetIoApic(g.ioapic.get());
    g.vm.SetPciBus(g.pci.get());
    g.vm.RegisterPorts(0x20, 0x21, g.pic.get());
    g.vm.RegisterPorts(0xA0, 0xA1, g.pic.get());
    g.vm.RegisterPorts(0x4D0, 0x4D1, g.pic.get());
    g.vm.RegisterPorts(0x40, 0x43, g.pit.get());
    g.vm.RegisterPorts(0x61, 0x61, g.pit.get());
    g.vm.RegisterPorts(0x70, 0x71, g.rtc.get());
    g.vm.RegisterPorts(0x3F8, 0x3FF, g.uart.get());
    g.vm.RegisterPorts(0xCF8, 0xCFF, g.pci.get());
    g.reset_ports = std::make_unique<ResetPorts>();
    g.vm.RegisterPorts(0x64, 0x64, g.reset_ports.get());
    g.vm.RegisterPorts(0x92, 0x92, g.reset_ports.get());
    g.vm.RegisterPorts(0xCF9, 0xCF9, g.reset_ports.get());

    // 5. PCI devices
    std::vector<MpPciIrq> pci_irqs;
    auto add = [&](uint8_t slot, VirtioPciDevice* d) {
        g.pci->AddDevice(slot, d, GsiForSlot(slot));
        pci_irqs.push_back({slot, uint8_t(GsiForSlot(slot))});
        g.virtio.emplace_back(d);
    };
    add(kSlotDisk, new VirtioBlk(&g.mem, std::move(disk), "AETHERON-OS"));
    g.oemlock = std::make_unique<OemLockResponder>(Narrow(g.s.cache_dir + L"\\oemlock_state.bin"));
    for (int i = 0; i < kNumHvc; ++i) {
        auto* con = new VirtioConsole(&g.mem, Narrow(g.s.base_dir + L"\\hvc" + std::to_wstring(i) + L".log"));
        if (i == kHvcLogcat) {
            con->SetOutputHandler([](const uint8_t* d, size_t n) {
                for (size_t k = 0; k < n; ++k) g.stage->Feed(char(d[k]), BootStageTracker::kLogcat);
            });
        } else if (i == kHvcOemLock) {
            con->SetOutputHandler([con](const uint8_t* d, size_t n) {
                std::vector<uint8_t> reply = g.oemlock->Feed(d, n);
                if (!reply.empty()) con->SendToGuest(std::string(reply.begin(), reply.end()));
            });
        }
        add(SlotForHvc(i), con);
    }
    {
        auto* gpu = new VirtioGpu(&g.mem, &g.scanout, g.s.width, g.s.height, g.gpu_renderer.get(), &g.vm);
        g.gpu = gpu;
        add(kSlotGpu, gpu);
    }
    g.touch = new VirtioInput(&g.mem, VirtioInput::Kind::Touchscreen, g.s.width, g.s.height);
    add(kSlotTouch, g.touch);
    g.keyboard = new VirtioInput(&g.mem, VirtioInput::Kind::Keyboard, 0, 0);
    add(kSlotKeyboard, g.keyboard);
    if (g.s.network) {
        const uint8_t mac[6] = {0x52, 0x54, 0x00, 0x12, 0x34, 0x56};
        g.net = new VirtioNet(&g.mem, mac);
        add(kSlotNet, g.net);
    }
    g.vsock = new VirtioVsock(&g.mem);
    add(kSlotVsock, g.vsock);

    // 6. Firmware tables + kernel
    WriteMpTable(g.mem.low_host(), LinuxBootLayout::kMpTableGpa, g.s.cpus, ioapic_id, IoApic::kBase, pci_irqs);
    LinuxBootResult lb;
    if (!LoadLinux(g.mem, boot.kernel, initrd, cmdline, &lb, &err)) {
        SetStatus("cannot start: " + err);
        return false;
    }
    if (!g.vm.SetupBootCpu(lb.entry_gpa, lb.boot_params_gpa, LinuxBootLayout::kGdtGpa)) {
        SetStatus("cannot start: vCPU setup failed (see trace.log)");
        return false;
    }

    g.timer_thread = std::thread(TimerThread);
    g.vm.Start([](const std::string& reason) { SetStatus("guest stopped: " + reason); });
    if (g.net) g.net->StartNetwork();
    // adbd in Cuttlefish listens on vsock port 5555; 6520 is Cuttlefish's usual host port for it.
    if (g.s.adb_bridge) {
        g.adb_bridge = std::make_unique<VsockTcpBridge>(g.vsock, 6520, 5555);
        g.adb_bridge->Start();
    }
    SetStatus("guest running: waiting for kernel output");
    return true;
}

// Copies all logs and settings into a zip next to the executable and shows it.
void CollectLogs(HWND hwnd) {
    SYSTEMTIME t;
    GetLocalTime(&t);
    wchar_t stamp[64];
    swprintf(stamp, 64, L"%04u%02u%02u_%02u%02u%02u", t.wYear, t.wMonth, t.wDay, t.wHour, t.wMinute, t.wSecond);
    std::wstring dir = g.s.base_dir + L"\\aetheron_logs_" + stamp;
    std::wstring zip = dir + L".zip";
    CreateDirectoryW(dir.c_str(), nullptr);
    std::vector<std::wstring> files = {L"serial.log", L"trace.log", L"aetheron.ini", L"config\\aetheron_disk.cfg",
                                       L"config\\aetheron_bootconfig.txt"};
    for (int i = 0; i < kNumHvc; ++i) files.push_back(L"hvc" + std::to_wstring(i) + L".log");
    for (const std::wstring& f : files) {
        std::wstring src = g.s.base_dir + L"\\" + f;
        std::wstring name = f;
        name = name.substr(name.find_last_of(L'\\') + 1);
        CopyFileW(src.c_str(), (dir + L"\\" + name).c_str(), FALSE);
    }
    std::wstring cmd = L"powershell.exe -NoProfile -NonInteractive -Command \"Compress-Archive -Force -Path '" + dir +
                       L"\\*' -DestinationPath '" + zip + L"'\"";
    STARTUPINFOW si = {sizeof(si)};
    PROCESS_INFORMATION pi = {};
    bool ok = false;
    if (CreateProcessW(nullptr, &cmd[0], nullptr, nullptr, FALSE, CREATE_NO_WINDOW, nullptr, nullptr, &si, &pi)) {
        WaitForSingleObject(pi.hProcess, 60000);
        DWORD code = 1;
        GetExitCodeProcess(pi.hProcess, &code);
        ok = code == 0;
        CloseHandle(pi.hProcess);
        CloseHandle(pi.hThread);
    }
    std::wstring target = ok ? zip : dir;
    std::wstring sel = L"/select,\"" + target + L"\"";
    ShellExecuteW(hwnd, L"open", L"explorer.exe", sel.c_str(), nullptr, SW_SHOWNORMAL);
    Log("logs collected into %ls", target.c_str());
}

// Asks Android to save its data and power off before the VM is torn down, so
// the data partition is unmounted cleanly. Closing again skips the wait.
void GracefulShutdown(HWND hwnd) {
    SetStatus("shutting Android down, saving data (close again to skip)...");
    const std::string cmd = "\nsync; reboot -p\n";
    g.uart->InjectInput(cmd.data(), cmd.size());
    Log("shutdown: sent 'sync; reboot -p' to the Android console");
    for (int i = 0; i < 200 && !g.closing && g.vm.running() && !g.stage->halted(); ++i) Sleep(100);
    Log("shutdown: %s", g.stage->halted() || !g.vm.running() ? "Android powered off cleanly"
                                                              : "no power-off seen, closing anyway");
    if (!g.closing) PostMessageW(hwnd, WM_APP_CLOSE_NOW, 0, 0);
}

void RequestWipe(HWND hwnd) {
    if (MessageBoxW(hwnd,
                    L"Erase all Android data (apps, accounts, settings) the next time Aetheron starts?\n\n"
                    L"The system images are not touched.",
                    L"Aetheron - factory reset", MB_OKCANCEL | MB_ICONWARNING | MB_DEFBUTTON2) != IDOK)
        return;
    HANDLE h = CreateFileW((g.s.base_dir + kWipeMarker).c_str(), GENERIC_WRITE, 0, nullptr, CREATE_ALWAYS, 0, nullptr);
    if (h == INVALID_HANDLE_VALUE) {
        MessageBoxW(hwnd, L"Could not write the reset marker in the Aetheron folder.", L"Aetheron", MB_OK | MB_ICONERROR);
        return;
    }
    CloseHandle(h);
    Log("wipe: requested; data will be erased on the next start");
    MessageBoxW(hwnd, L"Android data will be erased on the next start. Close Aetheron and start it again.",
                L"Aetheron", MB_OK | MB_ICONINFORMATION);
}

// ---- Windows -> Android channel: built-in adb client over virtio-vsock ----
constexpr uint32_t kAdbdVsockPort = 5555;
const char kLauncherPackage[] = "com.aetheron.launcher";
// Android's stock home app. On tablet-sized screens it also draws the taskbar
// with the navigation buttons; Aetheron's top bar and sidebar replace those.
const char kStockLauncher[] = "com.android.launcher3";

std::string LastLine(const std::string& text) {
    std::istringstream ss(text);
    std::string line, last;
    while (std::getline(ss, line)) {
        line = Trim(line);
        if (!line.empty()) last = line;
    }
    return last;
}

// One adb conversation with Android's debug service (adbd).
struct AdbSession {
    VsockStream stream;
    AdbClient adb;
    AdbSession() : stream(g.vsock), adb(&stream) {}

    // Retries for `wait_seconds` while adbd is still starting.
    bool Open(int wait_seconds, std::string* error) {
        if (!g.vsock || !g.vm.running()) {
            *error = "Android is not running";
            return false;
        }
        for (int i = 0; i <= wait_seconds * 2 && !g.quit && g.vm.running(); ++i) {
            if (stream.Connect(kAdbdVsockPort, 3000)) return adb.Connect(error);
            Sleep(500);
        }
        *error = "Android's debug service (adbd) is not reachable";
        return false;
    }
};

// True once Android has finished booting and its package service answers.
bool AndroidReady(AdbClient& adb) {
    std::string out, err;
    if (!adb.Shell("getprop sys.boot_completed; cmd package path android 2>&1", &out, &err)) return false;
    return out.rfind("1", 0) == 0 && out.find("package:") != std::string::npos;
}

bool WaitAndroidReady(int seconds) {
    for (int i = 0; i < seconds && !g.quit && g.vm.running(); ++i) {
        // A fresh connection per try: adbd may not be up yet, or may restart during boot.
        AdbSession s;
        std::string err;
        if (s.Open(0, &err) && AndroidReady(s.adb)) return true;
        Sleep(1000);
    }
    Log("adb: Android did not finish booting within %d s", seconds);
    return false;
}

// Streams a host file into an adbd service's standard input.
bool AdbSendFile(AdbClient& adb, const std::string& service, const std::wstring& file, std::string* out,
                 std::string* message) {
    FILE* f = _wfopen(file.c_str(), L"rb");
    if (!f) {
        *message = "cannot open the file";
        return false;
    }
    std::string err;
    const bool ran = adb.Run(service, [f](uint8_t* buf, size_t max) { return fread(buf, 1, max, f); }, out, &err);
    fclose(f);
    if (!ran) *message = err;
    return ran;
}

int64_t HostFileSize(const std::wstring& file) {
    WIN32_FILE_ATTRIBUTE_DATA d;
    if (!GetFileAttributesExW(file.c_str(), GetFileExInfoStandard, &d)) return -1;
    return (int64_t(d.nFileSizeHigh) << 32) | d.nFileSizeLow;
}

// Explains the installer's most common refusal in plain words.
std::string ExplainInstallError(const std::string& msg) {
    if (msg.find("NO_MATCHING_ABIS") != std::string::npos)
        return "this app is built only for ARM phones: turn on ARM translation in Settings first";
    return msg;
}

// Installs one app from one or more .apk files (base + split parts) through
// a package-installer session, like `adb install-multiple`.
bool AdbInstallApks(AdbClient& adb, const std::vector<std::wstring>& apks, std::string* message) {
    int64_t total = 0;
    for (const std::wstring& a : apks) {
        const int64_t n = HostFileSize(a);
        if (n < 0) {
            *message = "cannot open the file";
            return false;
        }
        total += n;
    }
    std::string out, err;
    if (apks.size() == 1) {
        // A single file needs no session: stream it straight to the installer.
        if (!AdbSendFile(adb, "exec:cmd package install -r -S " + std::to_string(total), apks[0], &out, message))
            return false;
        *message = ExplainInstallError(LastLine(out));
        return out.find("Success") != std::string::npos;
    }
    if (!adb.Shell("cmd package install-create -r -S " + std::to_string(total), &out, &err)) {
        *message = err;
        return false;
    }
    const size_t open = out.find('['), close = out.find(']');
    if (out.find("Success") == std::string::npos || open == std::string::npos || close == std::string::npos ||
        close <= open + 1) {
        *message = LastLine(out);
        return false;
    }
    const std::string session = out.substr(open + 1, close - open - 1);
    for (char c : session)
        if (c < '0' || c > '9') {
            *message = "unexpected answer from Android's installer";
            return false;
        }
    bool ok = true;
    for (size_t i = 0; i < apks.size() && ok; ++i) {
        out.clear();
        ok = AdbSendFile(adb,
                         "exec:cmd package install-write -S " + std::to_string(HostFileSize(apks[i])) + " " + session +
                             " " + std::to_string(i) + ".apk -",
                         apks[i], &out, message);
        if (ok && out.find("Success") == std::string::npos) {
            *message = LastLine(out);
            ok = false;
        }
    }
    out.clear();
    if (ok) {
        ok = adb.Shell("cmd package install-commit " + session, &out, &err) && out.find("Success") != std::string::npos;
        if (!ok) *message = out.empty() ? err : LastLine(out);
    } else {
        adb.Shell("cmd package install-abandon " + session, &out, &err);
    }
    if (!ok) *message = ExplainInstallError(*message);
    return ok;
}

// Copies a host file to a path inside Android (which must be safe to put in single quotes).
bool AdbCopyTo(AdbClient& adb, const std::wstring& file, const std::string& guest_path, std::string* message) {
    const int64_t size = HostFileSize(file);
    if (size < 0) {
        *message = "cannot open the file";
        return false;
    }
    std::string out;
    // head stops after exactly `size` bytes, so the stream needs no end marker.
    if (!AdbSendFile(adb, "exec:head -c " + std::to_string(size) + " > '" + guest_path + "' && echo aetheron-copied",
                     file, &out, message))
        return false;
    if (out.find("aetheron-copied") == std::string::npos) {
        *message = LastLine(out);
        return false;
    }
    return true;
}

// Keeps only characters that are safe inside single quotes in Android's shell.
std::string SafeName(const std::string& name) {
    std::string s;
    for (unsigned char c : name)
        s.push_back((c >= 'a' && c <= 'z') || (c >= 'A' && c <= 'Z') || (c >= '0' && c <= '9') || c == '.' || c == '-' ||
                            c == '_'
                        ? char(c)
                        : '_');
    if (s.empty() || s[0] == '.') s = "file" + s;
    return s;
}

// Copies any other file into Android's Download folder.
bool AdbCopyToDownloads(AdbClient& adb, const std::wstring& file, std::string* message) {
    const std::string name = SafeName(Narrow(file.substr(file.find_last_of(L"\\/") + 1)));
    if (!AdbCopyTo(adb, file, "/sdcard/Download/" + name, message)) return false;
    *message = name;
    return true;
}

// An .xapk (also .apks / .apkm) is a zip with the app's base .apk, its split
// parts and sometimes game data (Android/obb/<package>/*.obb). The parts are
// unpacked into a temporary folder, installed as one app, and the game data
// is copied to where the app looks for it.
bool AdbInstallBundle(AdbClient& adb, const std::wstring& file, std::string* message) {
    ZipReader zip;
    if (!zip.Open(file, message)) return false;

    std::string abis, err;
    adb.Shell("getprop ro.product.cpu.abilist", &abis, &err);
    abis = "," + Trim(abis) + ",";
    // Split parts carrying native code are named config.<abi>.apk; parts for other CPUs are left out.
    static const char* const kAbis[][2] = {{"arm64_v8a", "arm64-v8a"}, {"armeabi_v7a", "armeabi-v7a"},
                                           {"armeabi", "armeabi"},     {"x86_64", "x86_64"},
                                           {"x86", "x86"},             {"mips64", "mips64"},
                                           {"mips", "mips"}};
    std::vector<const ZipEntry*> apks, obbs;
    bool abi_parts = false, abi_match = false;
    for (const ZipEntry& e : zip.entries()) {
        if (e.name.empty() || e.name.back() == '/') continue;
        std::string lower;
        for (char c : e.name) lower.push_back(c >= 'A' && c <= 'Z' ? char(c + 32) : c);
        if (lower.rfind("android/obb/", 0) == 0) {
            obbs.push_back(&e);
            continue;
        }
        if (lower.size() < 5 || lower.compare(lower.size() - 4, 4, ".apk") != 0) continue;
        const std::string base = lower.substr(lower.find_last_of('/') + 1);
        const size_t cfg = base.find("config.");
        bool skip = false;
        if (cfg != std::string::npos) {
            const std::string token = base.substr(cfg + 7, base.size() - cfg - 7 - 4);
            for (const auto& abi : kAbis)
                if (token == abi[0]) {
                    abi_parts = true;
                    if (abis.find(std::string(",") + abi[1] + ",") != std::string::npos) abi_match = true;
                    else skip = true;
                }
        }
        if (!skip) apks.push_back(&e);
    }
    if (apks.empty()) {
        *message = "no .apk found inside the file";
        return false;
    }
    if (abi_parts && !abi_match) {
        *message = ExplainInstallError("NO_MATCHING_ABIS");
        return false;
    }

    wchar_t tmp[MAX_PATH];
    GetTempPathW(MAX_PATH, tmp);
    const std::wstring dir = std::wstring(tmp) + L"aetheron_bundle_" + std::to_wstring(GetTickCount64());
    CreateDirectoryW(dir.c_str(), nullptr);
    std::vector<std::wstring> temp_files;
    auto cleanup = [&] {
        for (const std::wstring& f : temp_files) DeleteFileW(f.c_str());
        RemoveDirectoryW(dir.c_str());
    };
    auto unpack = [&](const ZipEntry& e, std::wstring* out_path) {
        *out_path = dir + L"\\" + std::to_wstring(temp_files.size());
        temp_files.push_back(*out_path);
        return zip.ExtractToFile(e, *out_path, message);
    };

    std::vector<std::wstring> apk_files;
    for (size_t i = 0; i < apks.size(); ++i) {
        SetStatus("unpacking part " + std::to_string(i + 1) + " of " + std::to_string(apks.size()) + " ...");
        std::wstring path;
        if (!unpack(*apks[i], &path)) {
            cleanup();
            return false;
        }
        apk_files.push_back(path);
    }
    SetStatus("installing (" + std::to_string(apks.size()) + " parts) ...");
    if (!AdbInstallApks(adb, apk_files, message)) {
        cleanup();
        return false;
    }

    // Game data. Path parts go through Android's shell, so only plain names are accepted.
    int copied = 0, skipped = 0;
    for (const ZipEntry* e : obbs) {
        const std::string rest = e->name.substr(12);  // after "Android/obb/"
        const size_t slash = rest.find('/');
        const std::string pkg = slash == std::string::npos ? "" : rest.substr(0, slash);
        const std::string name = slash == std::string::npos ? "" : rest.substr(slash + 1);
        if (pkg.empty() || name.empty() || SafeName(pkg) != pkg || SafeName(name) != name) {
            Log("adb: skipped game data with an unusual name: %s", e->name.c_str());
            ++skipped;
            continue;
        }
        SetStatus("copying game data " + name + " ...");
        std::wstring path;
        std::string out;
        const bool ok = unpack(*e, &path) && adb.Shell("mkdir -p '/sdcard/Android/obb/" + pkg + "'", &out, &err) &&
                        AdbCopyTo(adb, path, "/sdcard/Android/obb/" + pkg + "/" + name, message);
        DeleteFileW(path.c_str());
        if (!ok) {
            cleanup();
            *message = "the app is installed, but copying its game data failed: " + *message;
            return false;
        }
        ++copied;
    }
    cleanup();
    *message = std::to_string(apks.size()) + " parts" + (copied ? ", " + std::to_string(copied) + " game data files" : "") +
               (skipped ? ", " + std::to_string(skipped) + " data files skipped" : "");
    return true;
}

bool HasExtension(const std::wstring& file, const wchar_t* ext) {
    const size_t n = wcslen(ext);
    return file.size() > n && _wcsicmp(file.c_str() + file.size() - n, ext) == 0;
}

// ---- ARM translation: Google's libndk_translation from an x86_64 emulator image ----
const char kNbImageGuest[] = "/data/local/tmp/aetheron_nb.erofs";
const char kNbScriptGuest[] = "/data/local/tmp/aetheron_nb.sh";

bool ArmTranslationActive(AdbClient& adb) {
    std::string out, err;
    adb.Shell("getprop ro.dalvik.vm.native.bridge; getprop ro.product.cpu.abilist", &out, &err);
    return out.find("libndk_translation.so") != std::string::npos && out.find("arm64-v8a") != std::string::npos;
}

// Opens a session running as root with /system writable. Reboots once if the
// first remount asks for it (it sets up the overlay on the first use).
bool OpenRootWritable(std::unique_ptr<AdbSession>* s, std::string* message) {
    for (int attempt = 0; attempt < 2; ++attempt) {
        std::string out, err;
        *s = std::make_unique<AdbSession>();
        if (!(*s)->Open(30, message)) return false;
        (*s)->adb.Run("root:", nullptr, &out, &err);
        if (out.find("cannot run as root") != std::string::npos) {
            *message = "this Android build does not allow root (a userdebug image is needed)";
            return false;
        }
        if (out.find("restarting") != std::string::npos) {
            Sleep(2000);  // adbd restarts as root
            *s = std::make_unique<AdbSession>();
            if (!(*s)->Open(30, message)) return false;
        }
        out.clear();
        (*s)->adb.Shell("id -u", &out, &err);
        if (Trim(out) != "0") {
            *message = "could not become root inside Android";
            return false;
        }
        out.clear();
        (*s)->adb.Run("remount:", nullptr, &out, &err);
        Log("arm: remount: %s", LastLine(out).c_str());
        out.clear();
        (*s)->adb.Shell("touch /system/.aetheron_rw && rm /system/.aetheron_rw && echo rw-ok", &out, &err);
        if (out.find("rw-ok") != std::string::npos) return true;
        if (attempt == 0) {
            SetStatus("ARM translation: restarting Android once to make the system writable ...");
            (*s)->adb.Shell("reboot", &out, &err);
            Sleep(5000);
            if (!WaitAndroidReady(600)) {
                *message = "Android did not come back after the restart";
                return false;
            }
        }
    }
    *message = "the Android system could not be made writable (adb remount failed)";
    return false;
}

// `image` is Google's system-image zip (system-images;android-NN;google_apis*;x86_64)
// or the system.img from inside it.
bool InstallArmTranslation(const std::wstring& image, std::string* message) {
    std::wstring sysimg = image, temp;
    if (HasExtension(image, L".zip")) {
        ZipReader zip;
        if (!zip.Open(image, message)) return false;
        const ZipEntry* entry = nullptr;
        for (const ZipEntry& e : zip.entries()) {
            const std::string& n = e.name;
            if (n == "system.img" || (n.size() > 11 && n.compare(n.size() - 11, 11, "/system.img") == 0)) entry = &e;
        }
        if (!entry) {
            *message = "this zip is not a Google emulator system image (no system.img inside)";
            return false;
        }
        temp = g.s.cache_dir + L"\\google_system.img";
        SetStatus("ARM translation: unpacking system.img from the zip (about 3 GB, takes a minute) ...");
        if (!zip.ExtractToFile(*entry, temp, message)) return false;
        sysimg = temp;
    }
    struct Cleanup {
        std::wstring f;
        ~Cleanup() { if (!f.empty()) DeleteFileW(f.c_str()); }
    } cleanup{temp};

    FILE* f = _wfopen(sysimg.c_str(), L"rb");
    if (!f) {
        *message = "cannot open the image";
        return false;
    }
    std::vector<ByteRange> ranges;
    if (!FindLogicalPartition(f, "system", &ranges, message)) {
        fclose(f);
        return false;
    }
    uint64_t total = 0;
    for (const ByteRange& r : ranges) total += r.size;

    std::unique_ptr<AdbSession> s;
    if (!OpenRootWritable(&s, message)) {
        fclose(f);
        return false;
    }
    std::string out, err;
    s->adb.Shell(std::string("rm -f ") + kNbImageGuest, &out, &err);
    if (!AdbCopyTo(s->adb, g.s.base_dir + L"\\config\\aetheron_arm_translation.sh", kNbScriptGuest, message)) {
        fclose(f);
        *message = "cannot copy config\\aetheron_arm_translation.sh: " + *message;
        return false;
    }

    SetStatus("ARM translation: copying the translator source into Android (" + std::to_string(total >> 20) +
              " MB) ...");
    size_t idx = 0;
    uint64_t left = ranges.empty() ? 0 : ranges[0].size;
    if (!ranges.empty()) _fseeki64(f, int64_t(ranges[0].offset), SEEK_SET);
    auto input = [&](uint8_t* buf, size_t max) -> size_t {
        while (idx < ranges.size() && left == 0) {
            if (++idx < ranges.size()) {
                left = ranges[idx].size;
                _fseeki64(f, int64_t(ranges[idx].offset), SEEK_SET);
            }
        }
        if (idx >= ranges.size()) return 0;
        const size_t n = fread(buf, 1, size_t(std::min<uint64_t>(max, left)), f);
        left -= n;
        if (n == 0) left = 0, idx = ranges.size();
        return n;
    };
    out.clear();
    const bool sent = s->adb.Run(std::string("exec:head -c ") + std::to_string(total) + " > " + kNbImageGuest +
                                     " && echo aetheron-copied",
                                 input, &out, &err);
    fclose(f);
    if (!sent || out.find("aetheron-copied") == std::string::npos) {
        *message = "copy into Android failed: " + (sent ? LastLine(out) : err);
        s->adb.Shell(std::string("rm -f ") + kNbImageGuest, &out, &err);
        return false;
    }

    SetStatus("ARM translation: installing the translator ...");
    out.clear();
    s->adb.Shell(std::string("sh ") + kNbScriptGuest + " " + kNbImageGuest + " 2>&1; rm -f " + kNbScriptGuest, &out,
                 &err);
    Log("arm: install script output:\n%s", out.c_str());
    if (out.find("AETHERON_NB_OK") == std::string::npos) {
        const size_t p = out.find("AETHERON_ERR: ");
        *message = p != std::string::npos ? Trim(out.substr(p + 14, out.find('\n', p) - p - 14)) : LastLine(out);
        return false;
    }

    SetStatus("ARM translation: restarting Android to switch it on ...");
    s->adb.Shell("reboot", &out, &err);
    s.reset();
    Sleep(5000);
    if (!WaitAndroidReady(600)) {
        *message = "installed, but Android did not finish restarting";
        return false;
    }
    AdbSession check;
    if (!check.Open(10, message)) return false;
    if (!ArmTranslationActive(check.adb)) {
        *message = "files were installed but Android did not switch the translator on (see trace.log)";
        return false;
    }
    return true;
}

void StartArmTranslationInstall(const std::wstring& image) {
    if (g.adb_busy.exchange(true)) {
        SetStatus("still busy with the previous install or copy");
        return;
    }
    std::thread([image] {
        struct Done {
            ~Done() { g.adb_busy = false; }
        } done;
        {
            AdbSession s;
            std::string err;
            if (!s.Open(5, &err) || !AndroidReady(s.adb)) {
                SetStatus("ARM translation: wait until Android has started, then try again");
                return;
            }
            if (ArmTranslationActive(s.adb)) {
                SetStatus("ARM translation is already on: ARM64 apps and games can be installed");
                return;
            }
        }
        std::string msg;
        const bool ok = InstallArmTranslation(image, &msg);
        Log("arm: install %s (%s)", ok ? "ok" : "FAILED", msg.c_str());
        SetStatus(ok ? "ARM translation is on: ARM64 apps and games can now be installed"
                     : "ARM translation failed: " + msg);
    }).detach();
}

void PickArmTranslationImage(HWND hwnd) {
    wchar_t buf[2048] = L"";
    OPENFILENAMEW o = {};
    o.lStructSize = sizeof(o);
    o.hwndOwner = hwnd;
    o.lpstrFilter = L"Google x86_64 emulator image (*.zip, system.img)\0*.zip;*.img\0All files\0*.*\0";
    o.lpstrFile = buf;
    o.nMaxFile = 2048;
    o.lpstrTitle = L"Choose Google's x86_64 emulator image for the same Android version";
    o.Flags = OFN_FILEMUSTEXIST | OFN_EXPLORER | OFN_HIDEREADONLY;
    if (GetOpenFileNameW(&o)) StartArmTranslationInstall(buf);
}

// Installs .apk / .xapk files and copies any other file into Android's
// Download folder. Runs in the background; progress is shown in the top bar.
void AdbTransfer(std::vector<std::wstring> files) {
    if (files.empty()) return;
    if (g.adb_busy.exchange(true)) {
        SetStatus("still busy with the previous install or copy");
        return;
    }
    std::thread([files] {
        struct Done {
            ~Done() { g.adb_busy = false; }
        } done;
        AdbSession s;
        std::string err;
        if (!s.Open(5, &err)) {
            SetStatus("cannot install yet: " + err);
            return;
        }
        if (!AndroidReady(s.adb)) {
            SetStatus("Android is still starting - try again in a moment");
            return;
        }
        for (const std::wstring& file : files) {
            const std::string name = Narrow(file.substr(file.find_last_of(L"\\/") + 1));
            const bool apk = HasExtension(file, L".apk");
            const bool bundle = HasExtension(file, L".xapk") || HasExtension(file, L".apks") || HasExtension(file, L".apkm");
            SetStatus((apk || bundle ? "installing " : "copying ") + name + " ...");
            std::string msg;
            const bool ok = apk      ? AdbInstallApks(s.adb, {file}, &msg)
                            : bundle ? AdbInstallBundle(s.adb, file, &msg)
                                     : AdbCopyToDownloads(s.adb, file, &msg);
            Log("adb: %s %s: %s (%s)", apk || bundle ? "install" : "copy", name.c_str(), ok ? "ok" : "FAILED",
                msg.c_str());
            if (!ok) {
                SetStatus((apk || bundle ? "install failed: " : "copy failed: ") + name + " - " + msg);
                return;
            }
            SetStatus(apk      ? "installed " + name
                      : bundle ? "installed " + name + " (" + msg + ")"
                               : "copied to Android's Download folder as " + msg);
        }
    }).detach();
}

void PickAndInstall(HWND hwnd) {
    wchar_t buf[2048] = L"";
    OPENFILENAMEW o = {};
    o.lStructSize = sizeof(o);
    o.hwndOwner = hwnd;
    o.lpstrFilter = L"Android apps (*.apk, *.xapk)\0*.apk;*.xapk;*.apks;*.apkm\0All files\0*.*\0";
    o.lpstrFile = buf;
    o.nMaxFile = 2048;
    o.lpstrTitle = L"Install an app or copy a file into Android";
    o.Flags = OFN_FILEMUSTEXIST | OFN_EXPLORER | OFN_HIDEREADONLY;
    if (GetOpenFileNameW(&o)) AdbTransfer({buf});
}

// Puts Aetheron's own home screen (apps\AetheronLauncher.apk) into Android
// and makes it the default; with custom_launcher = off, takes it out again.
// A marker file named after the apk's contents makes each build install once.
void ProvisionLauncher() {
    AdbSession s;
    std::string err, out;
    if (!g.s.custom_launcher) {
        if (!s.Open(30, &err)) return;
        // Give Android its own home (and taskbar) back before taking ours away.
        s.adb.Shell(std::string("pm enable ") + kStockLauncher + "; pm path " + kLauncherPackage +
                        " > /dev/null 2>&1 && pm uninstall " + kLauncherPackage,
                    &out, &err);
        if (out.find("Success") != std::string::npos) Log("launcher: removed (custom_launcher = off)");
        return;
    }
    const std::wstring apk = g.s.base_dir + L"\\apps\\AetheronLauncher.apk";
    FILE* f = _wfopen(apk.c_str(), L"rb");
    if (!f) {
        Log("launcher: %ls not found, keeping Android's own home screen", apk.c_str());
        return;
    }
    uint32_t hash = 2166136261u;
    for (int c; (c = fgetc(f)) != EOF;) hash = (hash ^ uint8_t(c)) * 16777619u;
    fclose(f);
    char marker[80];
    snprintf(marker, sizeof(marker), "/data/local/tmp/.aetheron_launcher_%08x", hash);

    if (!s.Open(60, &err)) {
        Log("launcher: %s", err.c_str());
        SetStatus("home screen not installed: " + err);
        return;
    }
    // The boot stage comes from log lines; ask Android itself before using its package service.
    bool ready = false;
    for (int i = 0; i < 300 && !g.quit && g.vm.running() && !(ready = AndroidReady(s.adb)); ++i) Sleep(1000);
    if (!ready) {
        Log("launcher: Android's package service did not become ready");
        SetStatus("home screen not installed: Android's package service is not ready");
        return;
    }
    // Switches the stock home off, but only while ours is installed, so there is always a home screen.
    auto hide_stock = [&] {
        std::string o, e;
        s.adb.Shell(std::string("pm path ") + kLauncherPackage + " > /dev/null 2>&1 && pm disable-user --user 0 " +
                        kStockLauncher,
                    &o, &e);
        Log("launcher: stock home and taskbar: %s", LastLine(o).c_str());
    };
    s.adb.Shell(std::string("[ -e ") + marker + " ] && pm path " + kLauncherPackage, &out, &err);
    if (out.find("package:") != std::string::npos) {  // this build is already in place
        hide_stock();
        return;
    }

    SetStatus("installing the Aetheron home screen...");
    std::string msg;
    bool ok = AdbInstallApks(s.adb, {apk}, &msg);
    if (!ok && msg.find("INSTALL_FAILED_UPDATE_INCOMPATIBLE") != std::string::npos) {
        // An older build signed with another key: replace it.
        out.clear();
        s.adb.Shell(std::string("pm uninstall ") + kLauncherPackage, &out, &err);
        ok = AdbInstallApks(s.adb, {apk}, &msg);
    }
    if (!ok) {
        Log("launcher: install failed: %s", msg.c_str());
        SetStatus("home screen install failed: " + msg);
        return;
    }
    out.clear();
    s.adb.Shell(std::string("cmd package set-home-activity ") + kLauncherPackage + "/.HomeActivity; touch " + marker +
                    "; am start -a android.intent.action.MAIN -c android.intent.category.HOME",
                &out, &err);
    Log("launcher: installed and set as home (%s)", LastLine(out).c_str());
    hide_stock();
    SetStatus("Aetheron home screen installed");
}

// ---- touch and key mapping ----
enum Capture { kCapNone = 0, kCapKey };
// What a click in the controls editor hit: an item index, a swipe's end dot, or the joystick.
constexpr int kNoTarget = -1, kDpadTarget = -2, kEndTargetBase = 1000;
constexpr UINT_PTR kKeymapTimer = 78;

// One finger on the guest touch screen (Linux multi-touch protocol B).
// x and y are fractions of the screen; down on a held slot moves the finger.
void TouchSlot(int slot, bool down, float nx, float ny) {
    if (!g.touch || slot < 0 || slot >= KeyMapper::kSlots) return;
    int active = 0;
    for (bool a : g.touch_active) active += a ? 1 : 0;
    std::vector<InputEvent> ev;
    ev.push_back({3, 0x2F, slot});  // ABS_MT_SLOT
    if (down) {
        const bool first = !g.touch_active[slot];
        if (first) {
            g.touch_active[slot] = true;
            ev.push_back({3, 0x39, g.touch_next_id});  // ABS_MT_TRACKING_ID: a new contact
            g.touch_next_id = g.touch_next_id % 60000 + 1;
        }
        nx = nx < 0 ? 0 : nx > 1 ? 1 : nx;
        ny = ny < 0 ? 0 : ny > 1 ? 1 : ny;
        ev.push_back({3, 0x35, int(nx * (g.s.width - 1) + 0.5f)});   // ABS_MT_POSITION_X
        ev.push_back({3, 0x36, int(ny * (g.s.height - 1) + 0.5f)});  // ABS_MT_POSITION_Y
        if (first && active == 0) ev.push_back({1, 0x14A, 1});       // BTN_TOUCH
    } else {
        if (!g.touch_active[slot]) return;
        g.touch_active[slot] = false;
        ev.push_back({3, 0x39, -1});  // contact lifted
        if (active == 1) ev.push_back({1, 0x14A, 0});
    }
    ev.push_back({0, 0, 0});  // SYN_REPORT
    g.touch->Send(ev.data(), ev.size());
}

// The mouse is finger 0.
void SendTouch(HWND hwnd, int x, int y, bool, bool down) {
    RECT rc;
    GetClientRect(hwnd, &rc);
    if (rc.right <= 0 || rc.bottom <= 0) return;
    TouchSlot(KeyMapper::kMouseSlot, down, float(x) / rc.right, float(y) / rc.bottom);
}

// Shows the key mapping as hints on the Android screen and in the game-controls
// card; with `save`, also writes config\\aetheron_keymap.txt.
void PublishKeymap(bool save) {
    if (save) {
        const std::string text = g.keymap.Serialize();
        FILE* f = _wfopen((g.s.base_dir + L"\\config\\aetheron_keymap.txt").c_str(), L"wb");
        if (f) {
            fwrite(text.data(), 1, text.size(), f);
            fclose(f);
        }
    }
    std::vector<OverlayMarker> markers;
    if (g.editor || (g.keymap.enabled && g.keymap.hints)) {
        for (const KeyMapper::Item& it : g.keymap.items) {
            std::wstring name = it.vk ? Widen(KeyMapper::KeyName(it.vk)) : L"?";
            if (it.type == KeyMapper::kRepeat) name += L" \u00D7";
            markers.push_back({it.x, it.y, 0.036f, name});
            if (it.type == KeyMapper::kSwipe) markers.push_back({it.x2, it.y2, 0.016f, L""});
        }
        if (g.keymap.dpad.enabled) {
            const KeyMapper::Dpad& d = g.keymap.dpad;
            markers.push_back({d.x, d.y, d.radius,
                               Widen(KeyMapper::KeyName(d.up) + " " + KeyMapper::KeyName(d.left) + " " +
                                     KeyMapper::KeyName(d.down) + " " + KeyMapper::KeyName(d.right))});
        }
    }
    g.controls_popup.SetState(g.keymap.enabled, g.keymap.hints, g.keymap.opacity);
    g.display.SetOverlay(std::move(markers), g.editor ? 1.0f : g.keymap.opacity);
}

void LoadKeymap() {
    std::string text;
    if (ReadTextFile(g.s.base_dir + L"\\config\\aetheron_keymap.txt", &text)) g.keymap.Parse(text);
    g.keymap.aspect = float(g.s.width) / float(g.s.height ? g.s.height : 1);
    PublishKeymap(false);
}

// Writes the settings page's values into aetheron.ini, keeping comments and
// every other line as they are.
bool SaveSettingsToIni(const UiSettings& u) {
    const std::vector<std::pair<std::string, std::string>> values = {
        {"ram_mb", std::to_string(u.ram_mb)},
        {"cpus", std::to_string(u.cpus)},
        {"display_width", std::to_string(u.width)},
        {"display_height", std::to_string(u.height)},
        {"display_dpi", std::to_string(u.dpi)},
        {"network", u.network ? "on" : "off"},
        {"boot_splash", u.boot_splash ? "on" : "off"},
        {"first_boot_setup", u.first_boot_setup ? "on" : "off"},
        {"custom_launcher", u.custom_launcher ? "on" : "off"},
        {"adb_bridge", u.adb_bridge ? "on" : "off"},
        {"gpu_renderer", kGpuRendererNames[u.gpu_renderer < 4 ? u.gpu_renderer : 0]},
        {"gpu_dir", Narrow(u.gpu_dir)},
    };
    const std::wstring path = g.s.base_dir + L"\\aetheron.ini";
    std::string text;
    ReadTextFile(path, &text);
    std::vector<std::string> lines;
    {
        std::istringstream ss(text);
        std::string line;
        while (std::getline(ss, line)) {
            if (!line.empty() && line.back() == '\r') line.pop_back();
            lines.push_back(line);
        }
    }
    for (const auto& kv : values) {
        bool found = false;
        for (std::string& line : lines) {
            const size_t eq = line.find('=');
            if (eq == std::string::npos || Trim(line.substr(0, eq)) != kv.first) continue;
            line = kv.first + " = " + kv.second;
            found = true;
        }
        if (!found) lines.push_back(kv.first + " = " + kv.second);
    }
    FILE* f = _wfopen(path.c_str(), L"wb");
    if (!f) return false;
    bool ok = true;
    for (const std::string& line : lines) ok = ok && fprintf(f, "%s\r\n", line.c_str()) >= 0;
    fclose(f);
    return ok;
}

// Saves the current Android picture as a .bmp in <Aetheron>\screenshots.
void SaveScreenshot() {
    std::vector<uint32_t> px;
    uint32_t w = 0, h = 0;
    {
        std::lock_guard<std::mutex> lock(g.scanout.mutex);
        if (g.scanout.enabled) {
            w = g.scanout.width;
            h = g.scanout.height;
            px = g.scanout.bgra;
        }
    }
    if (!w || !h || px.size() < size_t(w) * h) {
        SetStatus("screenshot: Android has not drawn anything yet");
        return;
    }
    SYSTEMTIME t;
    GetLocalTime(&t);
    wchar_t name[80];
    swprintf(name, 80, L"aetheron_%04u%02u%02u_%02u%02u%02u.bmp", t.wYear, t.wMonth, t.wDay, t.wHour, t.wMinute, t.wSecond);
    const std::wstring dir = g.s.base_dir + L"\\screenshots";
    CreateDirectoryW(dir.c_str(), nullptr);
    BITMAPFILEHEADER fh = {};
    BITMAPINFOHEADER ih = {};
    ih.biSize = sizeof(ih);
    ih.biWidth = LONG(w);
    ih.biHeight = -LONG(h);  // top-down
    ih.biPlanes = 1;
    ih.biBitCount = 32;
    ih.biCompression = BI_RGB;
    ih.biSizeImage = w * h * 4;
    fh.bfType = 0x4D42;
    fh.bfOffBits = sizeof(fh) + sizeof(ih);
    fh.bfSize = fh.bfOffBits + ih.biSizeImage;
    FILE* f = _wfopen((dir + L"\\" + name).c_str(), L"wb");
    const bool ok = f && fwrite(&fh, sizeof(fh), 1, f) == 1 && fwrite(&ih, sizeof(ih), 1, f) == 1 &&
                    fwrite(px.data(), 4, size_t(w) * h, f) == size_t(w) * h;
    if (f) fclose(f);
    SetStatus(ok ? "screenshot saved in the screenshots folder: " + Narrow(name) : "screenshot: could not write the file");
}

// Presses and releases one key on the guest keyboard (Linux key code).
void TapKey(uint16_t code) {
    if (!g.keyboard) return;
    InputEvent ev[4] = {{1, code, 1}, {0, 0, 0}, {1, code, 0}, {0, 0, 0}};
    g.keyboard->Send(ev, 4);
}

void LayoutView();
void SetEditor(bool on);

void ToggleFullscreen() {
    if (!g.fullscreen) SetEditor(false);  // the editor panel is part of the bars that full screen hides
    const LONG_PTR style = GetWindowLongPtrW(g.hwnd, GWL_STYLE);
    if (!g.fullscreen) {
        g.saved_placement.length = sizeof(g.saved_placement);
        GetWindowPlacement(g.hwnd, &g.saved_placement);
        MONITORINFO mi = {};
        mi.cbSize = sizeof(mi);
        GetMonitorInfoW(MonitorFromWindow(g.hwnd, MONITOR_DEFAULTTONEAREST), &mi);
        g.fullscreen = true;
        g.ui.SetBarsVisible(false);
        SetWindowLongPtrW(g.hwnd, GWL_STYLE, (style & ~LONG_PTR(WS_OVERLAPPEDWINDOW)) | WS_POPUP);
        SetWindowPos(g.hwnd, HWND_TOP, mi.rcMonitor.left, mi.rcMonitor.top, mi.rcMonitor.right - mi.rcMonitor.left,
                     mi.rcMonitor.bottom - mi.rcMonitor.top, SWP_FRAMECHANGED | SWP_NOOWNERZORDER);
    } else {
        g.fullscreen = false;
        g.ui.SetBarsVisible(true);
        SetWindowLongPtrW(g.hwnd, GWL_STYLE, (style & ~LONG_PTR(WS_POPUP)) | WS_OVERLAPPEDWINDOW);
        SetWindowPlacement(g.hwnd, &g.saved_placement);
        SetWindowPos(g.hwnd, nullptr, 0, 0, 0, 0, SWP_NOMOVE | SWP_NOSIZE | SWP_NOZORDER | SWP_FRAMECHANGED);
    }
    LayoutView();
}

// ---- controls editor ----
// Which control is under a point of the Android screen (fractions of it).
int HitMarker(float nx, float ny) {
    const float a = g.keymap.aspect;
    auto near_pt = [&](float x, float y, float r) {
        const float dx = (nx - x) * a, dy = ny - y;
        return dx * dx + dy * dy <= r * r;
    };
    for (int i = int(g.keymap.items.size()) - 1; i >= 0; --i) {
        const KeyMapper::Item& it = g.keymap.items[size_t(i)];
        if (near_pt(it.x, it.y, 0.05f)) return i;
        if (it.type == KeyMapper::kSwipe && near_pt(it.x2, it.y2, 0.035f)) return kEndTargetBase + i;
    }
    const KeyMapper::Dpad& d = g.keymap.dpad;
    if (d.enabled && near_pt(d.x, d.y, d.radius)) return kDpadTarget;
    return kNoTarget;
}

void MoveTarget(int target, float nx, float ny) {
    nx = nx < 0 ? 0 : nx > 1 ? 1 : nx;
    ny = ny < 0 ? 0 : ny > 1 ? 1 : ny;
    if (target == kDpadTarget) {
        g.keymap.dpad.x = nx;
        g.keymap.dpad.y = ny;
    } else if (target >= kEndTargetBase && size_t(target - kEndTargetBase) < g.keymap.items.size()) {
        g.keymap.items[size_t(target - kEndTargetBase)].x2 = nx;
        g.keymap.items[size_t(target - kEndTargetBase)].y2 = ny;
    } else if (target >= 0 && size_t(target) < g.keymap.items.size()) {
        KeyMapper::Item& it = g.keymap.items[size_t(target)];
        // A swipe keeps its direction when its start is moved.
        it.x2 += nx - it.x;
        it.y2 += ny - it.y;
        it.x2 = it.x2 < 0 ? 0 : it.x2 > 1 ? 1 : it.x2;
        it.y2 = it.y2 < 0 ? 0 : it.y2 > 1 ? 1 : it.y2;
        it.x = nx;
        it.y = ny;
    }
}

// Controls that never got a key do nothing; drop them.
void DropUnassigned() {
    auto& items = g.keymap.items;
    for (int i = int(items.size()) - 1; i >= 0; --i)
        if (!items[size_t(i)].vk) items.erase(items.begin() + i);
    g.capture = kCapNone;
    g.cap_item = -1;
}

void SetEditor(bool on) {
    if (on == g.editor) return;
    g.controls_popup.Hide();
    g.keymap.ReleaseAll(TouchSlot);
    if (on && g.ui.settings_open()) {
        g.ui.CloseSettings();
        ShowWindow(g.view, SW_SHOW);
    }
    if (g.ed_dragging) {
        g.ed_dragging = false;
        ReleaseCapture();
    }
    DropUnassigned();
    g.editor = on;
    g.ui.SetEditor(on);
    LayoutView();
    PublishKeymap(!on);
    SetStatus(on ? "controls editor: drag a control from the panel onto the screen" : "controls saved");
}

// A control was dragged out of the editor panel and released at `lp` (client
// point of the main window), or clicked (`lp` = -1: put it in the middle).
void EditorDrop(int control, LPARAM lp) {
    if (!g.editor) return;
    float nx = 0.5f, ny = 0.5f;
    if (lp != LPARAM(-1)) {
        POINT p = {GET_X_LPARAM(lp), GET_Y_LPARAM(lp)};
        ClientToScreen(g.hwnd, &p);
        ScreenToClient(g.view, &p);
        RECT rc;
        GetClientRect(g.view, &rc);
        if (rc.right <= 0 || rc.bottom <= 0 || p.x < 0 || p.y < 0 || p.x >= rc.right || p.y >= rc.bottom) {
            SetStatus("drop the control on the Android screen");
            return;
        }
        nx = float(p.x) / rc.right;
        ny = float(p.y) / rc.bottom;
    }
    DropUnassigned();
    if (control == kEdDpad) {
        g.keymap.dpad.x = nx;
        g.keymap.dpad.y = ny;
        g.keymap.dpad.enabled = true;
        // Its four keys now belong to the joystick.
        auto& items = g.keymap.items;
        const KeyMapper::Dpad& d = g.keymap.dpad;
        for (int i = int(items.size()) - 1; i >= 0; --i) {
            const uint32_t vk = items[size_t(i)].vk;
            if (vk == d.up || vk == d.left || vk == d.down || vk == d.right) items.erase(items.begin() + i);
        }
        PublishKeymap(true);
        SetStatus("joystick placed: W A S D drag a finger around that spot");
        return;
    }
    const KeyMapper::Type type = control == kEdRepeat ? KeyMapper::kRepeat
                                 : control == kEdSwipe ? KeyMapper::kSwipe
                                                       : KeyMapper::kTap;
    g.cap_item = g.keymap.AddItem(type, nx, ny);
    g.cap_new = true;
    g.capture = kCapKey;
    SetFocus(g.hwnd);
    PublishKeymap(false);
    SetStatus("now press the key for this control (Esc cancels)");
}

void EditorRemove(int target) {
    if (target == kDpadTarget) {
        g.keymap.dpad.enabled = false;
    } else {
        const int i = target >= kEndTargetBase ? target - kEndTargetBase : target;
        if (i < 0 || size_t(i) >= g.keymap.items.size()) return;
        g.keymap.items.erase(g.keymap.items.begin() + i);
    }
    g.capture = kCapNone;
    g.cap_item = -1;
    PublishKeymap(true);
    SetStatus("control removed");
}

// A key press while the editor waits for a control's key.
void EditorKey(uint32_t vk) {
    if (vk == VK_ESCAPE) {
        if (g.cap_new && g.cap_item >= 0 && size_t(g.cap_item) < g.keymap.items.size())
            g.keymap.items.erase(g.keymap.items.begin() + g.cap_item);
        g.capture = kCapNone;
        g.cap_item = -1;
        PublishKeymap(true);
        SetStatus("cancelled");
        return;
    }
    if (vk == VK_F11) return;
    const int index = g.keymap.AssignKey(g.cap_item, vk);
    if (index < 0) {
        SetStatus(KeyMapper::KeyName(vk) + " belongs to the joystick - press another key");
        return;
    }
    const bool swipe = g.keymap.items[size_t(index)].type == KeyMapper::kSwipe;
    g.capture = kCapNone;
    g.cap_item = -1;
    PublishKeymap(true);
    SetStatus(KeyMapper::KeyName(vk) + (swipe && g.cap_new ? " set - drag the small dot to where the swipe should end"
                                                           : " set for this control"));
}

void ToggleControlsPopup() {
    if (g.popup_was_open) {  // the click that reached us already closed it
        g.popup_was_open = false;
        return;
    }
    const RECT b = g.ui.controls_button();
    POINT p = {b.left - 8, b.top};
    ClientToScreen(g.hwnd, &p);
    g.controls_popup.Show(p.x, p.y);
}

// Lets the user point at the Android Emulator folder that holds the GPU renderer.
void PickGpuDir(HWND hwnd) {
    BROWSEINFOW bi = {};
    bi.hwndOwner = hwnd;
    bi.lpszTitle = L"Choose the Android Emulator folder (it contains lib64\\libgfxstream_backend.dll)";
    bi.ulFlags = BIF_RETURNONLYFSDIRS | BIF_NEWDIALOGSTYLE;
    PIDLIST_ABSOLUTE pidl = SHBrowseForFolderW(&bi);
    if (!pidl) return;
    wchar_t path[MAX_PATH] = L"";
    const bool ok = SHGetPathFromIDListW(pidl, path);
    CoTaskMemFree(pidl);
    if (ok) g.ui.SetGpuDir(path);
}

// Opens or closes the settings page; the Android screen is hidden meanwhile.
void ToggleSettings() {
    if (g.editor) SetEditor(false);
    if (g.ui.settings_open()) g.ui.CloseSettings();
    else {
        UiSettings shown = g.pending;
        std::lock_guard<std::mutex> lock(g.gpu_status_mutex);
        shown.gpu_status = Widen(g.gpu_status);
        g.ui.OpenSettings(shown);
    }
    ShowWindow(g.view, g.ui.settings_open() ? SW_HIDE : SW_SHOW);
}

// Keeps the guest screen centred at the guest's aspect ratio (black bars
// around it) instead of stretching it over the whole window.
void LayoutView() {
    if (!g.view || !g.hwnd) return;
    const RECT rc = g.ui.ContentRect();
    const int64_t gw = g.view_w ? g.view_w : g.s.width, gh = g.view_h ? g.view_h : g.s.height;
    const int cw = rc.right - rc.left, ch = rc.bottom - rc.top;
    if (cw <= 0 || ch <= 0 || gw <= 0 || gh <= 0) return;
    int w = cw, h = int(cw * gh / gw);
    if (h > ch) {
        h = ch;
        w = int(ch * gw / gh);
    }
    MoveWindow(g.view, rc.left + (cw - w) / 2, rc.top + (ch - h) / 2, w, h, TRUE);
}

LRESULT CALLBACK WndProc(HWND hwnd, UINT msg, WPARAM wp, LPARAM lp) {
    if (hwnd != g.view) {
        // The main window: its whole client area is Aetheron's own chrome.
        const POINT pt = {GET_X_LPARAM(lp), GET_Y_LPARAM(lp)};
        switch (msg) {
            case WM_NCCALCSIZE:
                if (!wp) break;
                if (IsZoomed(hwnd) && !g.fullscreen) {
                    // A maximised window hangs over the screen edge by its frame; pull the client back in.
                    auto* p = reinterpret_cast<NCCALCSIZE_PARAMS*>(lp);
                    const int fx = GetSystemMetrics(SM_CXFRAME) + GetSystemMetrics(SM_CXPADDEDBORDER);
                    const int fy = GetSystemMetrics(SM_CYFRAME) + GetSystemMetrics(SM_CXPADDEDBORDER);
                    p->rgrc[0].left += fx;
                    p->rgrc[0].right -= fx;
                    p->rgrc[0].top += fy;
                    p->rgrc[0].bottom -= fy;
                }
                return 0;  // no system title bar or borders: the client area is the whole window
            case WM_NCHITTEST: {
                POINT c = pt;
                ScreenToClient(hwnd, &c);
                return g.ui.HitTest(hwnd, c, !IsZoomed(hwnd) && !g.fullscreen);
            }
            case WM_NCACTIVATE:
                return DefWindowProcW(hwnd, msg, wp, -1);  // keep Windows from painting a frame
            case WM_GETMINMAXINFO: {
                auto* mm = reinterpret_cast<MINMAXINFO*>(lp);
                mm->ptMinTrackSize.x = 520;
                mm->ptMinTrackSize.y = 360;
                return 0;
            }
            case WM_ERASEBKGND:
                return 1;
            case WM_TIMER:
                if (wp == ShellUi::kAnimTimer) {
                    g.ui.Tick();
                    return 0;
                }
                if (wp == kKeymapTimer) {
                    g.keymap.Tick(GetTickCount64(), TouchSlot);
                    if (!g.keymap.needs_tick()) KillTimer(hwnd, kKeymapTimer);
                    return 0;
                }
                break;
            case WM_KILLFOCUS:
                g.keymap.ReleaseAll(TouchSlot);  // no stuck fingers when the window loses the keyboard
                g.controls_popup.Hide();
                break;
            case WM_PAINT: {
                PAINTSTRUCT ps;
                HDC dc = BeginPaint(hwnd, &ps);
                g.ui.Paint(dc);
                EndPaint(hwnd, &ps);
                return 0;
            }
            case WM_MOUSEMOVE:
                if (!g.tracking_mouse) {
                    TRACKMOUSEEVENT tme = {sizeof(tme), TME_LEAVE, hwnd, 0};
                    g.tracking_mouse = TrackMouseEvent(&tme) != 0;
                }
                g.ui.MouseMove(pt);
                return 0;
            case WM_MOUSELEAVE:
                g.tracking_mouse = false;
                g.ui.MouseLeave();
                return 0;
            case WM_LBUTTONDOWN:
                g.popup_was_open = g.controls_popup.visible();
                g.controls_popup.Hide();
                SetCapture(hwnd);
                g.ui.MouseDown(pt);
                return 0;
            case WM_MOVE:
                g.controls_popup.Hide();  // it is positioned in screen coordinates
                break;
            case WM_LBUTTONUP:
                ReleaseCapture();
                g.ui.MouseUp(pt);
                return 0;
        }
    }
    switch (msg) {
        case WM_APP_STATUS: {
            auto* s = reinterpret_cast<std::wstring*>(lp);
            SetWindowTextW(hwnd, (L"Aetheron - " + *s).c_str());
            g.ui.SetStatus(*s);
            delete s;
            return 0;
        }
        case WM_SIZE:
            if (hwnd == g.hwnd) {
                g.controls_popup.Hide();
                LayoutView();
                InvalidateRect(hwnd, nullptr, FALSE);
            }
            break;
        case WM_DROPFILES: {
            HDROP drop = HDROP(wp);
            std::vector<std::wstring> files;
            const UINT n = DragQueryFileW(drop, 0xFFFFFFFF, nullptr, 0);
            for (UINT i = 0; i < n; ++i) {
                wchar_t path[1024];
                if (DragQueryFileW(drop, i, path, 1024)) files.push_back(path);
            }
            DragFinish(drop);
            AdbTransfer(files);
            return 0;
        }
        case WM_APP_LAYOUT:
            g.view_w = uint32_t(wp);
            g.view_h = uint32_t(lp);
            LayoutView();
            return 0;
        case WM_LBUTTONDOWN:
            if (hwnd != g.view) return 0;  // the bars around the screen are not part of it
            g.controls_popup.Hide();
            if (g.editor) {
                RECT rc;
                GetClientRect(hwnd, &rc);
                if (rc.right <= 0 || rc.bottom <= 0) return 0;
                SetFocus(g.hwnd);
                g.ed_down = POINT{GET_X_LPARAM(lp), GET_Y_LPARAM(lp)};
                g.ed_target = HitMarker(float(g.ed_down.x) / rc.right, float(g.ed_down.y) / rc.bottom);
                g.ed_moved = false;
                if (g.ed_target != kNoTarget) {
                    g.ed_dragging = true;
                    SetCapture(hwnd);
                }
                return 0;
            }
            SetCapture(hwnd);
            g.touching = true;
            SendTouch(hwnd, GET_X_LPARAM(lp), GET_Y_LPARAM(lp), true, true);
            return 0;
        case WM_MOUSEMOVE:
            if (g.ed_dragging) {
                const int x = GET_X_LPARAM(lp), y = GET_Y_LPARAM(lp);
                if (!g.ed_moved && abs(x - g.ed_down.x) + abs(y - g.ed_down.y) < 5) return 0;  // still a click
                g.ed_moved = true;
                RECT rc;
                GetClientRect(hwnd, &rc);
                if (rc.right <= 0 || rc.bottom <= 0) return 0;
                MoveTarget(g.ed_target, float(x) / rc.right, float(y) / rc.bottom);
                PublishKeymap(false);
                return 0;
            }
            if (g.touching) SendTouch(hwnd, GET_X_LPARAM(lp), GET_Y_LPARAM(lp), false, true);
            return 0;
        case WM_RBUTTONDOWN:
            if (hwnd == g.view && g.editor && !g.ed_dragging) {
                RECT rc;
                GetClientRect(hwnd, &rc);
                if (rc.right > 0 && rc.bottom > 0) {
                    const int target = HitMarker(float(GET_X_LPARAM(lp)) / rc.right, float(GET_Y_LPARAM(lp)) / rc.bottom);
                    if (target != kNoTarget) EditorRemove(target);
                }
                return 0;
            }
            break;
        case WM_LBUTTONUP:
            if (g.ed_dragging) {
                g.ed_dragging = false;
                ReleaseCapture();
                if (g.ed_moved) {
                    PublishKeymap(true);
                } else if (g.ed_target == kDpadTarget) {
                    SetStatus("the joystick uses W A S D - drag it to move it, right-click to remove it");
                } else if (g.ed_target >= 0 && g.ed_target < kEndTargetBase) {
                    g.cap_item = g.ed_target;
                    g.cap_new = false;
                    g.capture = kCapKey;
                    SetStatus("press the new key for this control (Esc cancels)");
                }
                return 0;
            }
            if (g.touching) {
                g.touching = false;
                ReleaseCapture();
                SendTouch(hwnd, GET_X_LPARAM(lp), GET_Y_LPARAM(lp), true, false);
            }
            return 0;
        case WM_KEYDOWN:
        case WM_KEYUP:
        case WM_SYSKEYDOWN:
        case WM_SYSKEYUP: {
            if (wp == VK_F11) {
                if (msg == WM_KEYDOWN && !(lp & (1 << 30))) ToggleFullscreen();
                return 0;
            }
            if (g.ui.settings_open()) break;  // typing must not reach Android behind the settings page
            {
                const bool key_down = msg == WM_KEYDOWN || msg == WM_SYSKEYDOWN;
                if (g.editor) {  // while editing, keys configure controls and never reach Android
                    if (key_down && !(lp & (1 << 30)) && g.capture == kCapKey) EditorKey(uint32_t(wp));
                    return 0;
                }
                if (g.keymap.OnKey(uint32_t(wp), key_down, GetTickCount64(), TouchSlot)) {
                    // Mapped keys act as fingers; repeated taps and swipes are advanced by a timer.
                    if (g.keymap.needs_tick()) SetTimer(g.hwnd, kKeymapTimer, 15, nullptr);
                    return 0;
                }
            }
            if (!g.keyboard) break;
            bool down = msg == WM_KEYDOWN || msg == WM_SYSKEYDOWN;
            bool repeat = down && (lp & (1 << 30));
            uint16_t code = VkToLinuxKey(uint32_t(wp), (lp >> 24) & 1);
            if (!code) break;
            InputEvent ev[2] = {{1, code, down ? (repeat ? 2 : 1) : 0}, {0, 0, 0}};
            g.keyboard->Send(ev, 2);
            return 0;
        }
        case WM_COMMAND:
            switch (LOWORD(wp)) {
                case kUiControls: ToggleControlsPopup(); return 0;
                case kUiKmEnable:
                    g.keymap.ReleaseAll(TouchSlot);
                    g.keymap.enabled = !g.keymap.enabled;
                    PublishKeymap(true);
                    return 0;
                case kUiKmHints:
                    g.keymap.hints = !g.keymap.hints;
                    PublishKeymap(true);
                    return 0;
                case kUiKmOpacity: {
                    const float v = float(lp) / 100.0f;
                    g.keymap.opacity = v < 0.2f ? 0.2f : v > 1 ? 1 : v;
                    PublishKeymap(true);
                    return 0;
                }
                case kUiKmEditor: SetEditor(true); return 0;
                case kUiEdDone: SetEditor(false); return 0;
                case kUiEdClear:
                    g.keymap.ReleaseAll(TouchSlot);
                    g.keymap.items.clear();
                    g.keymap.dpad.enabled = false;
                    g.capture = kCapNone;
                    g.cap_item = -1;
                    PublishKeymap(true);
                    SetStatus("all controls removed");
                    return 0;
                case kUiEdDrop: EditorDrop(HIWORD(wp), lp); return 0;
                case kCmdCollectLogs: CollectLogs(hwnd); return 0;
                case kCmdShowConsole: g.console.Show(); return 0;
                case kCmdOpenFolder:
                    ShellExecuteW(hwnd, L"open", g.s.base_dir.c_str(), nullptr, nullptr, SW_SHOWNORMAL);
                    return 0;
                case kCmdWipe: RequestWipe(hwnd); return 0;
                case kUiBack: TapKey(158); return 0;     // KEY_BACK
                case kUiHome: TapKey(172); return 0;     // KEY_HOMEPAGE
                case kUiRecents: TapKey(580); return 0;  // KEY_APPSELECT
                case kUiFullscreen: ToggleFullscreen(); return 0;
                case kUiInstallApk: PickAndInstall(hwnd); return 0;
                case kUiArmTranslation: PickArmTranslationImage(hwnd); return 0;
                case kUiVolumeUp: TapKey(115); return 0;    // KEY_VOLUMEUP
                case kUiVolumeDown: TapKey(114); return 0;  // KEY_VOLUMEDOWN
                case kUiPickGpuDir: PickGpuDir(hwnd); return 0;
                case kUiScreenshot: SaveScreenshot(); return 0;
                case kUiSettings: ToggleSettings(); return 0;
                case kUiSaveSettings:
                    if (SaveSettingsToIni(g.ui.settings())) {
                        g.pending = g.ui.settings();
                        g.ui.MarkSaved();
                        SetStatus("settings saved - they apply the next time Aetheron starts");
                    } else {
                        SetStatus("settings: could not write aetheron.ini");
                    }
                    return 0;
                case kUiMenu: {
                    POINT p;
                    GetCursorPos(&p);
                    TrackPopupMenu(g.popup, TPM_RIGHTALIGN | TPM_TOPALIGN, p.x, p.y, 0, hwnd, nullptr);
                    return 0;
                }
                case kUiMinimize: ShowWindow(hwnd, SW_MINIMIZE); return 0;
                case kUiMaximize: ShowWindow(hwnd, IsZoomed(hwnd) ? SW_RESTORE : SW_MAXIMIZE); return 0;
                case kCmdSkipSplash:
                    g.reveal = true;
                    UpdateSplash("");
                    return 0;
                case kCmdExit: SendMessageW(hwnd, WM_CLOSE, 0, 0); return 0;
            }
            break;
        case WM_CLOSE:
            if (g.uart && g.stage && g.vm.running() && g.stage->rank() >= BootStageTracker::kRankSecondStage &&
                !g.shutting_down.exchange(true)) {
                g.shutdown_thread = std::thread(GracefulShutdown, hwnd);
                return 0;
            }
            DestroyWindow(hwnd);
            return 0;
        case WM_APP_CLOSE_NOW:
            DestroyWindow(hwnd);
            return 0;
        case WM_DESTROY:
            g.closing = true;
            PostQuitMessage(0);
            return 0;
    }
    return DefWindowProcW(hwnd, msg, wp, lp);
}

// The guest screen: touches go to the shared handler, the keyboard stays with the main window.
LRESULT CALLBACK ViewProc(HWND hwnd, UINT msg, WPARAM wp, LPARAM lp) {
    switch (msg) {
        case WM_LBUTTONDOWN:
            SetFocus(GetParent(hwnd));
            return WndProc(hwnd, msg, wp, lp);
        case WM_MOUSEMOVE:
        case WM_LBUTTONUP:
        case WM_RBUTTONDOWN:
        case WM_DROPFILES:
            return WndProc(hwnd, msg, wp, lp);
    }
    return DefWindowProcW(hwnd, msg, wp, lp);
}

}  // namespace

int WINAPI wWinMain(HINSTANCE inst, HINSTANCE, PWSTR, int) {
    EnsureGdiplus();
    LoadSettings();
    SetCurrentDirectoryW(g.s.base_dir.c_str());
    {
        std::wstring t = g.s.base_dir + L"\\trace.log";
        char b[MAX_PATH * 3];
        WideCharToMultiByte(CP_ACP, 0, t.c_str(), -1, b, sizeof(b), nullptr, nullptr);
        LogInit(b);
    }
    Log("Aetheron starting; base folder %ls, images %ls, RAM %llu MiB, display %ux%u", g.s.base_dir.c_str(),
        g.s.images_dir.c_str(), (unsigned long long)g.s.ram_mb, g.s.width, g.s.height);

    WNDCLASSW wc = {};
    wc.lpfnWndProc = WndProc;
    wc.hInstance = inst;
    wc.hCursor = LoadCursor(nullptr, IDC_ARROW);
    wc.hbrBackground = HBRUSH(GetStockObject(BLACK_BRUSH));
    wc.lpszClassName = L"AetheronWindow";
    RegisterClassW(&wc);

    // Window: guest aspect ratio, ~85% of the work-area height.
    RECT work;
    SystemParametersInfoW(SPI_GETWORKAREA, 0, &work, 0);
    double scale = 0.85 * (work.bottom - work.top) / g.s.height;
    const double fit_w = 0.92 * (work.right - work.left) / g.s.width;
    if (fit_w < scale) scale = fit_w;
    if (scale > 1.0) scale = 1.0;
    RECT r = {0, 0, LONG(g.s.width * scale), LONG(g.s.height * scale)};
    HMENU logs = CreatePopupMenu();
    g.popup = logs;
    AppendMenuW(logs, MF_STRING, kUiSettings, L"&Settings");
    AppendMenuW(logs, MF_STRING, kUiFullscreen, L"&Full screen\tF11");
    AppendMenuW(logs, MF_SEPARATOR, 0, nullptr);
    AppendMenuW(logs, MF_STRING, kCmdShowConsole, L"Show serial &console");
    AppendMenuW(logs, MF_STRING, kCmdCollectLogs, L"&Collect logs (zip)");
    AppendMenuW(logs, MF_STRING, kCmdOpenFolder, L"&Open Aetheron folder");
    AppendMenuW(logs, MF_STRING, kCmdSkipSplash, L"Show &Android screen now (skip boot screen)");
    AppendMenuW(logs, MF_SEPARATOR, 0, nullptr);
    AppendMenuW(logs, MF_STRING, kCmdWipe, L"&Factory reset (erase Android data)...");
    AppendMenuW(logs, MF_SEPARATOR, 0, nullptr);
    AppendMenuW(logs, MF_STRING, kCmdExit, L"E&xit");
    // The window has no system frame (see WM_NCCALCSIZE): its size is the
    // Android screen plus Aetheron's top bar and sidebar.
    g.hwnd = CreateWindowExW(0, wc.lpszClassName, L"Aetheron - starting", WS_OVERLAPPEDWINDOW | WS_CLIPCHILDREN,
                             CW_USEDEFAULT, CW_USEDEFAULT, r.right + ShellUi::kSideW, r.bottom + ShellUi::kTopH, nullptr,
                             nullptr, inst, nullptr);
    if (!g.hwnd) return 1;
    g.ui.Attach(g.hwnd);
    g.ui.SetRecentsVisible(!g.s.custom_launcher);
    g.controls_popup.Create(inst, g.hwnd);
    LoadKeymap();
    g.pending.ram_mb = g.s.ram_mb;
    g.pending.cpus = g.s.cpus;
    g.pending.width = g.s.width;
    g.pending.height = g.s.height;
    g.pending.dpi = g.s.dpi;
    g.pending.network = g.s.network;
    g.pending.boot_splash = g.s.boot_splash;
    g.pending.first_boot_setup = g.s.first_boot_setup;
    g.pending.custom_launcher = g.s.custom_launcher;
    g.pending.adb_bridge = g.s.adb_bridge;
    g.pending.gpu_renderer = g.s.gpu_renderer;
    g.pending.gpu_dir = g.s.gpu_dir;
    SetWindowPos(g.hwnd, nullptr, 0, 0, 0, 0, SWP_NOMOVE | SWP_NOSIZE | SWP_NOZORDER | SWP_FRAMECHANGED);
    ShowWindow(g.hwnd, SW_SHOW);
    g.console.Create(inst, [](const std::string& line) {
        if (g.uart) g.uart->InjectInput(line.data(), line.size());
    });

    std::string err;
    WNDCLASSW vc = {};
    vc.lpfnWndProc = ViewProc;
    vc.hInstance = inst;
    vc.hCursor = LoadCursor(nullptr, IDC_ARROW);
    vc.lpszClassName = L"AetheronView";
    RegisterClassW(&vc);
    g.view = CreateWindowExW(0, vc.lpszClassName, L"", WS_CHILD | WS_VISIBLE, 0, 0, 16, 16, g.hwnd, nullptr, inst, nullptr);
    if (!g.view) return 1;
    LayoutView();
    DragAcceptFiles(g.hwnd, TRUE);
    DragAcceptFiles(g.view, TRUE);
    g.display.SetLayoutNotify(g.hwnd, WM_APP_LAYOUT);
    UpdateSplash("starting");
    if (!g.display.Initialize(g.view, g.s.width, g.s.height, &err)) {
        Log("display: %s", err.c_str());
        MessageBoxA(g.hwnd, ("Direct3D 12 initialisation failed: " + err).c_str(), "Aetheron", MB_OK | MB_ICONERROR);
        return 1;
    }
    g.display.Start(&g.scanout);
    g.setup_thread = std::thread([] { SetupAndStart(); });

    MSG msg;
    while (GetMessageW(&msg, nullptr, 0, 0)) {
        TranslateMessage(&msg);
        DispatchMessageW(&msg);
    }

    g.hwnd = nullptr;
    if (g.shutdown_thread.joinable()) g.shutdown_thread.join();
    if (g.setup_thread.joinable()) g.setup_thread.join();
    g.vm.Stop();
    g.quit = true;
    if (g.timer_thread.joinable()) g.timer_thread.join();
    g.display.Stop();
    Log("Aetheron exited");
    LogClose();
    _exit(0);  // device objects reference each other; skip ordered destruction
}
