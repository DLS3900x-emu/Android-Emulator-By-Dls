# Aetheron (Rust) — handoff guide for the next agent

You are taking over the Rust rewrite of **Aetheron**, a Windows x64 Android
emulator. It boots real Android in a virtual machine on the **Windows
Hypervisor Platform (WHPX)** and shows it in its own BlueStacks-style window.

**Rule number one: write everything in pure Rust (`.rs`).** Do not add any
C or C++ code, build scripts that compile C/C++, or C/C++ libraries vendored
as source. The only non-Rust code involved is what Windows and the graphics
driver ship (system DLLs) and Google's prebuilt renderer DLL that the user
installs separately; you call those through FFI from Rust. When the Rust
version boots Android on the user's PC, the old C++ tree (`../src`,
`../CMakeLists.txt`, `../tests/linux_harness`, `../build.bat`) gets deleted.
Until then it is the **reference specification**: read it, port it, never
build on it.

Read this whole file before writing code. Then read `DESIGN.md` (memory map,
PCI slots, threads, conventions) and `crates/app/src/contract.rs` (the only
interface between machine and UI).

---

## 1. The user and their requirements

- The user is building a BlueStacks-like Android emulator for PC, rebuilt
  ("99%") in Rust. Android 17 is the target version.
- **No placebo features.** Every button, toggle and setting must do something
  real. If a feature does not exist yet, leave it out of the UI (or show plain
  status text), never a fake control.
- **Layout like BlueStacks, look of its own.** Top bar, right sidebar,
  settings with BlueStacks' sections, controls editor. Use Aetheron's own
  neutral gray theme and original vector icons: no BlueStacks colours, logos,
  coin widget or version text.
- **Never download Android images unless asked.** The user explicitly said
  not to download Cuttlefish images. The BlueStacks Android image is
  proprietary and must not be extracted or reused.
- Google's ARM translator (`libndk_translation`) and gfxstream renderer are
  used **from files the user supplies**, never bundled in release zips (Android
  SDK licence).
- When the user asks for a ZIP, deliver one (built exe + config folder).
  Be honest about what was and was not tested.
- The user wants speed. Keep replies short; do the work.

---

## 2. Repository layout

```
/ (repo root, branch hoplite/histiaia-oreos-6146c198, PR #1)
├── src/                  C++ reference implementation (the spec). Do not extend.
├── config/               runtime config shipped with the exe (keep!)
│   ├── aetheron_bootconfig.txt   androidboot.* values (Cuttlefish guest-only)
│   ├── aetheron_disk.cfg         GPT partition layout of the virtual disk
│   ├── aetheron_setup.sh         first-boot clean-up script typed into Android
│   ├── aetheron_arm_translation.sh  guest script that installs the ARM translator
│   └── cf_kernel_dot_config      the Cuttlefish kernel config (reference)
├── apps/AetheronLauncher.apk     Aetheron's own home screen (keep!)
├── launcher/                     launcher source (Android app)
├── aetheron.ini                  settings file read at start (keep!)
├── third_party/gfxstream/        Apache-2.0 C headers of gfxstream's C API (reference for FFI layouts only)
└── aetheron-rs/                  THE RUST WORKSPACE (this guide)
    ├── Cargo.toml                workspace: core, boot, disk, net, devices, host, whpx, app
    ├── DESIGN.md
    ├── HANDOFF.md                this file
    └── crates/
        ├── core/     ~600 lines  memory, traits, PCI config helpers, trace log
        ├── boot/    ~1360 lines  boot.img/vendor_boot/init_boot v3/v4, initrd+bootconfig, ramdisk, Linux loader, MP table
        ├── disk/     ~950 lines  sparse images, aetheron_disk.cfg, composite GPT disk
        ├── net/     ~1200 lines  user-mode NAT (ARP, DHCP, DNS, ICMP, TCP, UDP)
        ├── devices/ ~5200 lines  IOAPIC, PIT, RTC, UART, PIC, PCI bus, virtio transport, blk, console, gpu(2D), input, net, vsock
        ├── host/    ~2650 lines  adb client, OEM lock, zip reader, bundles (.xapk/.apks/.apkm), key mapper, android_image, arm_translation
        ├── whpx/     ~860 lines  WHPX partition, vCPUs, exits, CPUID, INIT/SIPI, interrupts (Windows only)
        └── app/     ~1000 lines  contract.rs (done), machine/settings.rs (done), ui/gdi.rs (done); everything else TODO
```

Platform rule: everything except `whpx` and `app` is platform-independent and
unit-tested on Linux. `whpx` and the Win32 parts of `app` are `#[cfg(windows)]`;
the workspace must still `cargo check` on Linux.

---

## 3. Toolchain and commands

```sh
cd aetheron-rs
# Linux unit tests (must stay green; 112 tests at handoff):
cargo test --workspace --exclude aetheron-whpx --exclude aetheron-app
# Windows type-check / build (mingw cross toolchain is installed here):
cargo check --target x86_64-pc-windows-gnu --workspace
cargo build --release --target x86_64-pc-windows-gnu -p aetheron-app
#   -> target/x86_64-pc-windows-gnu/release/Aetheron.exe
```

- Rust 1.100, edition 2021. Targets `x86_64-unknown-linux-gnu` and
  `x86_64-pc-windows-gnu` installed.
- Windows APIs: `windows-sys 0.61` (plain Win32) and `windows 0.62` (COM:
  Direct3D 12, DXGI) are already in `crates/app/Cargo.toml` with the needed
  features. Add features there rather than new crates.
- Wine is installed for smoke-testing Windows binaries headlessly:
  ```sh
  Xvfb :9 -screen 0 1600x1000x24 &      # if not running
  WINEPREFIX=/tmp/wineprefix WINEDEBUG=-all DISPLAY=:9 /usr/lib/wine/wine64 some.exe
  ```
  Wine has no WHPX, so the VM cannot run under Wine. Use Wine only for UI
  rendering checks and DLL-loading checks.
- Python + Pillow are available for converting BMP screenshots to PNG.
- Some inline-interpreter and shell-script invocations are blocked by the
  workspace policy (heredoc piped into python, running `.sh` files). Write a
  file with the file tool and run it, or use plain commands.

### Release package layout (what a ZIP must contain)

```
Aetheron/
  Aetheron.exe              (Rust build)
  aetheron.ini
  run.bat                   (if still used)
  README.md, CHANGES.md
  config/  apps/  launcher/  docs/
  android16_ci/images/README.txt   (no images! the user places their own)
```

---

## 4. Architecture

### 4.1 Machine ↔ UI contract (`crates/app/src/contract.rs`, done)

- `Settings`: everything from `aetheron.ini`, including `gpu_renderer:
  GpuRenderer` and `gpu_dir: PathBuf`.
- `EditableSettings`: the subset the settings page edits (RAM, CPUs,
  resolution, DPI, network, boot splash, first-boot setup, home screen, adb
  bridge, GPU renderer, GPU folder). Saved to `aetheron.ini`, applied on the
  next start.
- `GpuRenderer { Software, OpenGl, DirectX, Vulkan }` with `ini_name()`
  (`software|opengl|directx|vulkan`), `from_ini()`, `label()`.
- `BootStage` (derived from real guest log lines, never timers), `Status`,
  `StatusSnapshot`, `Overlay`, `ControlsView`, `EditorControl`.
- `UiEvent`: touch, keys, Back/Home/Recents, screenshot, install files, save
  settings, factory reset, skip splash, controls/editor operations, console
  input, `VolumeUp`, `VolumeDown`, `InstallArmTranslation(PathBuf)`,
  `CloseRequested`, `CloseNow`.
- `MachineEvent`: `Status`, overlay, controls, console output, screen size,
  `Message {title,text,error}`, `GpuStatus(String)`, wipe confirmation, `Exit`.
- `Shared`: the scanout buffer and overlay, shared by machine and UI.
- Channels: `std::sync::mpsc`.

### 4.2 Threads

One thread per vCPU (WHPX run loop), a timer thread (PIT deadlines,
boot-stage polling), the display/present thread, the NAT thread, a machine
thread that owns devices and handles `UiEvent`s, short-lived worker threads
for adb jobs (installs, ARM translation, screenshots, setup script). The UI
runs the Win32 message loop on the main thread.

### 4.3 Guest memory map and PCI

- RAM 0 .. min(RAM, 3 GiB), the rest from 4 GiB.
- 32-bit BARs from 0xC000_0000 (16 KiB each). IOAPIC 0xFEC0_0000, LAPIC
  0xFEE0_0000 (in the hypervisor).
- **64-bit BAR2 (new):** assigned from `0x40_0000_0000` (256 GiB) upward.
  Used for the GPU's host-visible shared memory.
- Kernel 1 MiB, boot params 0x10000, cmdline 0x20000, GDT 0x1000, MP table
  0xF0000, initrd just below the top of low RAM.
- PCI slots: 1 disk, 2–5 hvc0–3, 6 gpu, 7 touchscreen, 8 keyboard, 9 net,
  10 vsock, 11–26 hvc4–19. INTA# of slot s → GSI 16 + (s−1) mod 8 for s < 11;
  service consoles share quiet lines. `androidboot.boot_devices =
  pci0000:00/0000:00:01.0`.
- adb: virtio-vsock, guest port 5555. Optional TCP bridge 127.0.0.1:6520.

### 4.4 Conventions (enforced)

- No panics on guest-controlled input. Malformed descriptors/sizes/commands
  are logged once with `trace_once!(key, fmt, ..)` and ignored.
- Unimplemented guest-visible behaviour is logged, never faked.
- `unsafe` only in `core::memory`, `whpx`, `app` (Win32/COM) and the future
  `gpu` crate (FFI). Each `unsafe` block gets a `// SAFETY:` comment.
- Device mutexes: lock with poison recovery (`lock_core`). The virtio
  transport's queue helpers are called with the device lock held.
- Error messages for the user are plain English and say what to do.

---

## 5. Status at handoff

### Done and tested (Rust)

| Area | Where | Notes |
|---|---|---|
| Guest RAM, traits, trace log | core | `GuestMemory::host_ptr` added (for GPU iovecs) |
| `GuestMapper` trait | core/src/lib.rs | `fn map(&self, host:*mut u8, gpa:u64, size:u64, writable:bool)->bool; fn unmap(&self, gpa:u64, size:u64)` |
| PCI BAR2 (64-bit prefetchable) | core/src/pci.rs, devices/src/pci_bus.rs | sizing, programming, dispatch, change notification; tested |
| Virtio shared-memory capability | devices/src/virtio_pci.rs | `VirtioPci::with_shared_memory(shm_id, size)`, `add_shared_memory_cap`; `VirtioDevice::{bar2_read,bar2_write,on_bar2_changed}` |
| Boot images, bootconfig, Linux loader, MP table | boot | |
| Sparse/composite disk, disk config | disk | |
| NAT | net | |
| All 2D devices | devices | virtio-gpu is **2D only** |
| adb client, bundles, zip, key mapper, OEM lock | host | |
| `android_image` | host/src/android_image.rs | `find_logical_partition<R: Read+Seek>(r, "system") -> Result<Vec<ByteRange>,String>`, `build_prop(text,key)` |
| `arm_translation` | host/src/arm_translation.rs | `install_arm_translation(&mut ArmHooks, image:&Path, cache_dir:&Path)`, `arm_translation_active`, `open_root_writable`, `OwnedSession::connect(Box<dyn ByteStream>)`; guest script embedded from `host/assets/aetheron_arm_translation.sh` |
| `explain_install_error` | host/src/bundle.rs | NO_MATCHING_ABIS → "turn on ARM translation in Settings first" |
| WHPX VM | whpx | `Vm::create(cpus,&HostRam)`, `set_bus(Arc<dyn VmBus>)`, `setup_boot_cpu`, `deliver_interrupt`, `start(on_stop)`, `stop`, `request_stop`, `running`; `VmBus` = port/mmio/eoi callbacks |
| Settings load/save | app/src/machine/settings.rs | `defaults(base)`, `resolve(base,p)`, load + save keeping comments |
| GDI helpers + vector icons | app/src/ui/gdi.rs | colours, fonts, text, rounded shapes, `draw_icon`, offscreen `Canvas` |

### Not done (your job), in priority order

1. **`app` machine** (`crates/app/src/machine/`), port of `src/main.cpp`
   minus window code. Biggest item. See §6.1.
2. **`app` UI** (`crates/app/src/ui/`), port of `src/ui/*` and the window
   parts of `src/main.cpp`. See §6.2.
3. **`app/src/main.rs`**: currently `fn main() {}`. See §6.3.
4. **WHPX implements `GuestMapper`** (`WHvMapGpaRange`/`WHvUnmapGpaRange`
   on the partition). Not done yet. See §6.4.
5. **`gpu` crate**: gfxstream FFI loader. See §6.5.
6. **virtio-gpu 3D**. See §6.6.
7. **adb TCP bridge** (127.0.0.1:6520 ↔ vsock 5555), port of
   `src/host/vsock_tcp_bridge.cpp`. Not in Rust yet.
8. Serial console window, controls popup, controls editor, logs zip,
   screenshot saving, factory reset, graceful shutdown. All in the UI/machine
   ports.
9. Delete the C++ tree once the Rust exe boots Android on the user's PC.

---

## 6. Detailed instructions per remaining item

Port **behaviour**, not line-by-line C++. Read the whole C++ function before
porting it. Keep messages and log lines the same wording where possible:
users send `trace.log`, and the wording is how problems get diagnosed.

### 6.1 Machine (`crates/app/src/machine/`)

Spec: `src/main.cpp` (~2200 lines). Suggested modules:

- `settings.rs` (exists): also `gpu_renderer`, `gpu_dir` keys. Default
  `gpu_dir` = `%LOCALAPPDATA%\Android\Sdk\emulator` if it contains
  `lib64\libgfxstream_backend.dll`, else empty. Clamp `cpus` to
  min(logical CPUs, 8). Save writes each key in place or appends it.
- `bootconfig.rs`: build the bootconfig exactly in this order (later wins):
  1. vendor_boot's bootconfig section;
  2. `androidboot.boot_devices = pci0000:00/0000:00:01.0`;
  3. `androidboot.ddr_size = <ram_mb>MB`;
  4. `config/aetheron_bootconfig.txt`;
  5. `androidboot.lcd_density = <dpi>`;
  6. fstab suffix (AddFstabSuffix: from vendor ramdisk fstabs and the
     userdata filesystem, unless set in the file);
  7. when a GPU renderer is running, `UseGpuDrivers`: remove
     `androidboot.hardware.hwcomposer.mode` and `androidboot.hardware.angle`,
     then set:
     ```
     androidboot.hardware.gralloc = minigbm
     androidboot.hardware.hwcomposer = ranchu
     androidboot.vendor.apex.com.android.hardware.graphics.composer = com.android.hardware.graphics.composer.ranchu
     androidboot.hardware.egl = emulation
     androidboot.hardware.vulkan = ranchu
     androidboot.hardware.gltransport = virtio-gpu-asg
     androidboot.opengles.version = 196609
     ```
  Parsing: `key = value`, `#` comments, duplicates replace in place.
  Unit-test this whole module.
- Kernel cmdline: boot.img cmdline + vendor cmdline + `cmdline_extra`; append
  ` bootconfig` if missing.
- Start sequence (`SetupAndStart`): wipe marker → load boot images →
  `PrepareDiskPartitions` + composite disk → bootconfig → initrd →
  `HostRam` → `Vm::create` → PIC/PIT/RTC/UART/IOAPIC/reset ports (0x64,
  0x92, 0xCF9) → PCI devices on their slots (see §4.3; hvc consoles log to
  `hvc<N>.log`; hvc logcat feeds the boot-stage tracker; hvc OEM-lock is
  answered by `host::oemlock`) → MP table → Linux loader → `setup_boot_cpu`
  → `start`.
- Boot stage tracking: feed serial and logcat bytes to the tracker; publish
  `MachineEvent::Status`.
- adb: a session = vsock stream to port 5555 + `AdbClient`; "ready" =
  `getprop sys.boot_completed` is `1` and `cmd package path android` prints
  `package:`. Wait up to 600 s after reboots.
- After boot: run `config/aetheron_setup.sh` once per script version
  (`first_boot_setup`); provision `apps/AetheronLauncher.apk` and make it the
  default home (`custom_launcher`), or remove it when off.
- `UiEvent::InstallFiles`: `.apk` → install; `.xapk/.apks/.apkm` →
  `install_bundle`; anything else → Download folder. One job at a time
  (busy flag), progress via status text.
- `UiEvent::InstallArmTranslation(path)`: background thread; if
  `arm_translation_active` already → status "ARM translation is already
  on"; else `install_arm_translation` with hooks: `open` = new vsock stream
  wrapped by `OwnedSession::connect`, `wait_ready` = wait-for-Android,
  `status` = status text, `sleep` = `std::thread::sleep`. Cache dir =
  `cache_dir`.
- Volume: `UiEvent::VolumeUp/Down` → keyboard virtio-input tap of key 115 /
  114 (KEY_VOLUMEUP / KEY_VOLUMEDOWN). Back 158, Home 172, Recents 580.
- Screenshot: copy the scanout to a PNG in the Aetheron folder. Write PNG
  in pure Rust (deflate stored blocks + CRC + zlib Adler is fine) or use a
  pure-Rust crate (`png`, `miniz_oxide`).
- Collect logs: zip `trace.log`, `hvc*.log`, `aetheron.ini`, bootconfig into
  `aetheron_logs_<date>.zip`. Pure-Rust zip writer (stored entries are fine).
- Factory reset: write a wipe marker; on next start delete userdata/metadata
  caches (see `WipeIfRequested`).
- Shutdown: `CloseRequested` → ask Android to power off (`reboot -p` over adb,
  or the power key), wait up to 20 s for halt, then `MachineEvent::Exit`;
  `CloseNow` exits immediately.
- adb bridge: when `adb_bridge` is on, listen on 127.0.0.1:6520 and pipe
  each TCP connection to a new vsock stream to 5555.
- GPU renderer startup (before the bootconfig): see §6.5. On failure fall
  back to software, send `MachineEvent::GpuStatus("software (CPU) - <reason>")`
  and a status line. On success send `GpuStatus("<backend> on the PC's GPU")`.

### 6.2 UI (`crates/app/src/ui/`)

Spec: `src/ui/shell_ui.cpp` (chrome, settings, editor), `controls_ui.cpp`
(game-controls popup), `dx12_display.cpp` (presenter), `serial_console.cpp`,
`keymapper.cpp` UI bits, and in `src/main.cpp` the `WndProc`, input mapping,
layout and F11 code. Expose:

```rust
pub fn run(settings: Settings, shared: Arc<Shared>, to_machine: UiSender, from_machine: MachineReceiver) -> i32
```
(match the alias names actually defined in contract.rs; non-Windows stub returns 1).

Must match the C++ visually (reference renders were made of every page):
- Top bar (40 px): title, Back/Home/(Recents), Menu, Minimize,
  Maximize/Restore, Close. Sidebar (48 px, right): Full screen (F11), Game
  controls, Install app, Volume up, Volume down, Screenshot, Console, Collect
  logs, Open folder; bottom group Settings/Back/Home/Recents when tall enough.
- Settings card (≤ 880×620), left page list, 8 sections:
  1. **Performance**: Memory (2/3/4/6/8 GB), CPU cores (1/2/4/6/8, "more than 1
     is experimental").
  2. **Display**: Resolution (1280×720, 1600×900, 1920×1080, 720×1280,
     1080×1920), Pixel density (160/240/320), Aetheron boot screen toggle,
     tip about lower resolution.
  3. **Graphics**: renderer choice Software (CPU) / OpenGL / DirectX / Vulkan;
     "Renderer files (Android Emulator folder)" → Choose folder…
     (`SHBrowseForFolderW`); "Renderer files found/not found" (checks
     `<dir>\lib64\libgfxstream_backend.dll` or `<dir>\libgfxstream_backend.dll`);
     "Running now" = last `MachineEvent::GpuStatus`.
  4. **Network**: Internet access toggle.
  5. **Shortcuts**: F11 full screen; game controls explanation; Esc cancels key assignment.
  6. **User data**: Open Aetheron folder; Install an app; Factory reset…
  7. **Advanced**: Android Debug Bridge toggle (adb connect 127.0.0.1:6520);
     Aetheron home screen; Run clean-up script after boot; ARM translation
     "Add from image…" (file dialog `*.zip;*.img` → `InstallArmTranslation`);
     Android console; Collect logs.
  8. **About**.
  Pages 1–4 and 7 are "saved pages" with the footer "Changes apply the next
  time Aetheron starts." + Save changes (enabled only when edited).
  Option lists clamp at the ends (no wrap). Toggles animate.
- Colours: neutral grays (see constants at the top of `shell_ui.cpp`, e.g.
  `kContent`, `kControl`, `kPrimary`, `kTrackOff`). Copy them exactly.
- Presenter: port `dx12_display.cpp` with the `windows` crate (D3D12 device,
  swap chain, upload the BGRA scanout as a texture, letterbox to keep aspect,
  present on its own thread, notify layout changes). If D3D12 init fails,
  fall back to GDI `StretchDIBits` and log it.
- Input: mouse/touch → `UiEvent` touch with 0..1 coordinates of the guest
  screen rect; keyboard → keys, unless the settings page is open (typing must
  not reach Android behind it); F11 handled locally; drag-and-drop files →
  `InstallFiles`.
- Verify by rendering offscreen and saving BMP/PNG under Wine (see §3) and
  comparing with the C++ pages.

### 6.3 `main.rs`

Init trace log (`trace.log` next to the exe), load settings, create channels
and `Shared`, spawn the machine thread, call `ui::run`, exit with its code.
On non-Windows print "Aetheron runs on Windows" and exit 1.

### 6.4 WHPX `GuestMapper`

In `crates/whpx/src/vm.rs` implement `aetheron_core::GuestMapper for Vm`:
- refuse unaligned `host|gpa|size` (4 KiB) with a log line;
- `WHvMapGpaRange(partition, host, gpa, size, Read | (Write if writable))`;
- `WHvUnmapGpaRange(partition, gpa, size)`; log failures with the HRESULT.
The C++ equivalent is `WhpxVm::MapHostMemory/UnmapHostMemory` in
`src/vmm/whpx_vm.cpp`.

### 6.5 `gpu` crate (new, `crates/gpu`, pure Rust FFI)

Goal: Android's OpenGL ES and Vulkan run on the PC's GPU through **gfxstream**,
Google's renderer, loaded at run time from the user's Android Emulator
install (`libgfxstream_backend.dll`). Spec: `src/gpu/gfxstream_renderer.h/.cpp`.
FFI layouts: `third_party/gfxstream/virtio-gpu-gfxstream-renderer.h` (write
the `#[repr(C)]` structs by hand; do **not** use bindgen/cc).

Verified facts (from Android Emulator 37.3.10, `emulator-windows_x64-16970787.zip`):
- The DLL exports the full C API: `stream_renderer_init, _teardown,
  _resource_create, _resource_unref, _context_create, _context_destroy,
  _submit_cmd, _transfer_read_iov, _transfer_write_iov, _get_cap_set,
  _fill_caps, _resource_attach_iov, _resource_detach_iov,
  _ctx_attach_resource, _ctx_detach_resource, _create_blob, _export_blob,
  _resource_map, _resource_unmap, _resource_map_info, _create_fence,
  _vulkan_info, _flush, _snapshot/_restore, gfxstream_backend_setup_window`.
- Under Wine, the C++ loader loaded it, `stream_renderer_init` succeeded with
  OpenGL, and the capsets were 3 (116 bytes), 8 (16), 9 (16), version 1.
  DirectX and Vulkan failed under Wine only because Wine lacks the needed
  D3D11/Vulkan features. **They are untested on a real PC.**
- Helper DLLs sit next to it in `lib64` (abseil, protobuf,
  libandroid-emu-*). It needs the MSVC 2015-2022 x64 runtime; on load
  error 126, tell the user to install it.

Struct sizes (x64): param 16, resource_create_args 44, create_blob 24,
fence 24 (`flags u32, fence_id u64, ctx_id u32, ring_idx u8`), box 24,
command 32 (`ctx_id, cmd_size, *cmd, num_in_fences, *fences`; in-fences 0/null),
handle 16, iovec 16 (`*void, usize`), debug 16 (`u32 type, *const c_char`).
Add `const _: () = assert!(size_of::<..>() == N)` for each.

Constants: params USER_DATA=1, RENDERER_FLAGS=2, FENCE_CALLBACK=3,
WIN0_WIDTH=4, WIN0_HEIGHT=5, DEBUG_CALLBACK=6. Flags EGL=0x1,
THREAD_SYNC=0x2, GLX=0x4, SURFACELESS=0x8, GLES=0x10, VK=0x20,
EXTERNAL_BLOB=0x40, SYSTEM_BLOB=0x80, VULKAN_NATIVE_SWAPCHAIN=0x100.
Fence flags FENCE=1, RING_IDX=2. Blob mem GUEST=1, HOST3D=2,
HOST3D_GUEST=3; blob flags MAPPABLE=1, SHAREABLE=2, CROSS_DEVICE=4.
Capsets: GFXSTREAM_VULKAN=3, GFXSTREAM_GLES=8, GFXSTREAM_COMPOSER=9
(MAGMA=7 not used). The guest's `context_init` low 8 bits = capset id.

Backend selection (set env vars **before** loading the DLL):
- **OpenGL**: `ANDROID_EGL_ON_EGL=0`, `ANDROID_GFXSTREAM_EGL=0`, unset
  `ANGLE_DEFAULT_PLATFORM`; no EGL flag. gfxstream's GLES translator uses
  `opengl32.dll` (WGL) on the desktop driver.
- **DirectX**: preload `lib64\gles_angle\d3dcompiler_47.dll`,
  `libGLESv2.dll`, `libEGL.dll` (gfxstream opens libEGL/libGLESv2 by name and
  does not search `gles_angle` itself); `ANGLE_DEFAULT_PLATFORM=d3d11`,
  `ANDROID_EGL_ON_EGL=1`, `ANDROID_GFXSTREAM_EGL=1`; flag EGL.
- **Vulkan**: same as DirectX with `ANGLE_DEFAULT_PLATFORM=vulkan`.
- Guest Vulkan always goes to the PC's Vulkan driver (`vulkan-1.dll`).
- Use `SetDefaultDllDirectories(LOAD_LIBRARY_SEARCH_DEFAULT_DIRS)` +
  `AddDllDirectory(lib64)` (+ `gles_angle`) and `LoadLibraryExW(path, 0,
  LOAD_LIBRARY_SEARCH_DLL_LOAD_DIR | LOAD_LIBRARY_SEARCH_DEFAULT_DIRS)`.
- Init flags: GLES | VK (| EGL for ANGLE). If init fails, retry once without
  VK (keep GLES). Params: USER_DATA, RENDERER_FLAGS, FENCE_CALLBACK,
  WIN0_WIDTH, WIN0_HEIGHT, DEBUG_CALLBACK (forward messages to `trace.log`).
- After init, `get_cap_set(id, &mut ver, &mut size)` for 3, 8, 9; keep the
  ones with size > 0; it may not write `ver`, so default it to 1.
- **Fence callback** runs on gfxstream threads, under gfxstream's lock: it
  must only queue `(ctx_id, ring_idx, per_ring, fence_id)` and wake a thread.
  Never call back into gfxstream from it.
- `transfer_read_iov` for scanout read-back: one tightly packed iovec of
  `w*h*4` bytes, box = whole resource, stride = `w*4`.
- `resource_map` returns a 4 KiB-aligned host pointer and size.

Design: `pub enum GpuBackend { OpenGl, DirectX, Vulkan }`,
`pub struct Renderer` with safe methods; on non-Windows `load` returns
`Err`. Implement the devices crate's renderer trait (§6.6) for `Renderer`.

Risk to note to the user: some GPUs give host-visible memory that WHPX
cannot map (write-combined BAR memory on discrete GPUs). If
`MapHostMemory` fails for Vulkan blobs, log it clearly; a later fix is the
`STREAM_RENDERER_PARAM_HOST_VISIBLE_MEMORY_MASK` (param 8) or system blobs.

### 6.6 virtio-gpu 3D (`crates/devices/src/virtio_gpu.rs`)

Spec: the current C++ `src/devices/virtio_gpu.h/.cpp`. The existing Rust
file is the 2D device with its tests (keep the tests passing).

- Define in devices a trait the GPU device uses, e.g.
  ```rust
  pub trait Renderer3d: Send + Sync {
      fn capsets(&self) -> Vec<(u32 /*id*/, u32 /*ver*/, u32 /*size*/)>;
      fn fill_caps(&self, id: u32, ver: u32, out: &mut [u8]);
      fn context_create(&self, ctx: u32, name: &str, context_init: u32) -> i32;
      fn context_destroy(&self, ctx: u32);
      fn ctx_attach(&self, ctx: u32, res: u32);
      fn ctx_detach(&self, ctx: u32, res: u32);
      fn resource_create(&self, args: &ResourceCreate3d) -> i32;
      fn resource_unref(&self, res: u32);
      fn attach_iov(&self, res: u32, iov: &[(*mut u8, usize)]) -> i32;
      fn detach_iov(&self, res: u32);
      fn transfer_write(&self, res: u32, ctx: u32, level: u32, stride: u32, layer_stride: u32, b: Box3d, offset: u64) -> i32;
      fn transfer_read(&self, res: u32, ctx: u32, level: u32, stride: u32, layer_stride: u32, b: Box3d, offset: u64, into: Option<&mut [u8]>) -> i32;
      fn submit(&self, ctx: u32, cmd: &mut [u8]) -> i32;
      fn create_blob(&self, ctx: u32, res: u32, mem: u32, flags: u32, blob_id: u64, size: u64, iov: &[(*mut u8, usize)]) -> i32;
      fn map(&self, res: u32) -> Option<(*mut u8, u64)>;
      fn unmap(&self, res: u32) -> i32;
      fn map_info(&self, res: u32) -> Option<u32>;
      fn create_fence(&self, ctx: u32, ring: u8, per_ring: bool, id: u64) -> i32;
  }
  ```
  so devices does not depend on the gpu crate and can be tested with a fake.
- With a renderer and a `GuestMapper`: device features += VIRGL (bit 0),
  RESOURCE_BLOB (bit 3), CONTEXT_INIT (bit 4); `num_capsets` at device config
  offset 12; `with_shared_memory(1, 4 GiB)` (shm id 1 = host-visible).
- Commands (all little-endian; header is 24 bytes: type, flags, fence_id u64,
  ctx_id, ring_idx u8 + padding):
  - 0x0108 GET_CAPSET_INFO (index@24) → 0x1102 with id, max_version, max_size @24.
  - 0x0109 GET_CAPSET (id@24, version@28) → 0x1103 + caps bytes.
  - 0x0200 CTX_CREATE (nlen@24 ≤ 64, context_init@28, name@32).
  - 0x0201 CTX_DESTROY. 0x0202/0x0203 CTX_ATTACH/DETACH_RESOURCE (res@24).
  - 0x0204 RESOURCE_CREATE_3D: handle@24 target format bind width height depth
    array_size last_level nr_samples flags (11 × u32).
  - 0x0205/0x0206 TRANSFER_TO/FROM_HOST_3D: box (x,y,z,w,h,d)@24..48,
    offset u64@48, res@56, level@60, stride@64, layer_stride@68.
  - 0x0207 SUBMIT_3D: size@24, data@32.
  - 0x010c RESOURCE_CREATE_BLOB: res@24, blob_mem@28, blob_flags@32,
    nr_entries@36, blob_id u64@40, size u64@48, entries (addr u64, len u32,
    pad u32)@56.
  - 0x010d SET_SCANOUT_BLOB: rect@24..40, scanout@40, res@44, width@48,
    height@52, format@56, padding@60, strides[4]@64, offsets[4]@80.
  - 0x0208 RESOURCE_MAP_BLOB: res@24, offset u64@32 → map, place at
    `bar2_base + offset` with `GuestMapper::map`, respond 0x1106 with
    map_info u32@24 (default CACHED=1).
  - 0x0209 RESOURCE_UNMAP_BLOB.
  - 2D commands on a 3D resource: TRANSFER_TO_HOST_2D → renderer transfer
    write; ATTACH_BACKING → build host iovecs from guest RAM
    (`GuestMemory::host_ptr`, split at the end of low RAM) and `attach_iov`.
- Scanout of a 3D/blob resource: on SET_SCANOUT/RESOURCE_FLUSH read back the
  resource (renderer `transfer_read` into a buffer; guest blob: copy from
  backing using stride/offset) and convert into the shared `ScanoutBuffer`
  like the 2D path.
- **Fences**: a command with flag FENCE (bit 0; RING_IDX = bit 1) gets its
  response written immediately but its descriptor is **not** returned. Call
  `create_fence(ctx, ring, per_ring, fence_id)` and keep
  `(head, written, ctx, ring, per_ring, fence_id)` pending. When the renderer
  signals a fence, a separate fence thread locks the device and returns every
  pending entry on the same timeline (global, or same ctx+ring when per-ring)
  with `fence_id <= signalled`, then notifies queue 0. If `create_fence`
  fails, return the descriptor at once.
- BAR2 moved or memory decoding toggled (`on_bar2_changed(base)`): unmap
  every mapped blob at the old base, map at the new one (base 0 = unmapped).
- Reset: unref all renderer resources (unmap blobs, detach iovs), destroy
  contexts, drop pending fences, disable the scanout.
- Unit tests with a fake renderer and fake mapper: capset info/caps, context
  create/destroy, blob map at BAR2 offset, BAR2 move remaps, fence ordering on
  global and per-ring timelines, 2D tests unchanged.

---

## 7. Guest-side facts you will need

- Aetheron boots **Cuttlefish-style x86_64 images** (`boot.img`,
  `init_boot.img`, `vendor_boot.img`, `super.img`, `vbmeta*.img`, userdata) as
  described by `config/aetheron_disk.cfg`. Boot header v3/v4 is parsed;
  Android 17 booting is **not verified**.
- Software graphics in Android: SwiftShader/ANGLE inside the guest over
  virtio-gpu 2D (`androidboot.hardware.egl = angle`,
  `hwcomposer.mode = client`, `vulkan = pastel`). GPU mode switches to
  gfxstream drivers (§6.1 step 7); the image must contain the ranchu
  composer APEX, `libEGL_emulation`, `vulkan.ranchu` and minigbm (Cuttlefish
  images do).
- ARM translation: Google's Android 17 x86_64 emulator image
  `x86_64-37.0_r08.zip` (Google Play, ~2.2 GB) contains in its `system`
  logical partition (erofs, inside `system.img` = GPT → `super` → LP
  metadata): `lib64/libndk_translation.so`, `libberberis_exec_region.so`,
  `lib64/arm64/` (56 libs), `bin/arm64/`,
  `bin/ndk_translation_program_runner_binfmt_misc_arm64`,
  `etc/binfmt_misc/`, `etc/berberis/`, `etc/ld.config.arm64.txt`,
  `etc/init/berberis_arm_or_arm64.rc`, 21 `libproxy_arm64_to_x86_64_*.so`.
  Properties: `ro.dalvik.vm.native.bridge=libndk_translation.so`,
  `ro.enable.native.bridge.exec=1`, `ro.dalvik.vm.isa.arm64=x86_64`, abilists
  `x86_64,arm64-v8a`. The guest kernel has BINFMT_MISC, loop, overlayfs and
  EROFS (lz4). The translator must come from the **same Android API level**
  as the running image (the script refuses otherwise). Install needs root and
  `adb remount` (image is unlocked, verification disabled).
- Free Fire MAX crashed because it ships only `arm64-v8a` native libs on an
  x86_64-only image. ARM translation is the fix; untested in a running guest.

---

## 8. Testing reality (be honest with the user)

Nothing in this list has been run on a real Windows PC with WHPX in the Rust
version. Mark them untested in every report until the user confirms:
- the Rust VM booting Android at all;
- GPU rendering in any mode (only the DLL load + OpenGL init + capsets were
  seen under Wine, via the C++ loader);
- the ARM translation install inside a running Android;
- volume buttons, adb bridge toggle.

Ask the user for `trace.log` (next to the exe) and `aetheron_logs_*.zip`
whenever something fails.

---

## 9. Order of work that gets to a bootable Rust exe fastest

1. `main.rs` + machine start sequence with software graphics (no GPU), using
   only existing crates → first Rust boot on the user's PC.
2. UI: window, presenter, top bar/sidebar, input → usable emulator.
3. Settings pages (all 8), installs, screenshots, logs, shutdown, reset,
   adb bridge, ARM translation wiring.
4. WHPX `GuestMapper`, `gpu` crate, virtio-gpu 3D, Graphics page wiring.
5. Release ZIP (Rust exe + config), user tests, then delete the C++ tree.

After each step: `cargo test` (Linux), `cargo build --release --target
x86_64-pc-windows-gnu -p aetheron-app`, commit, push to the PR branch.
