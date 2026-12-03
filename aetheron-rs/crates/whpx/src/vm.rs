//! The WHPX virtual machine: partition, vCPU threads and exit handling.
#![allow(non_upper_case_globals)] // windows-sys exit-reason constants are CamelCase


use std::ffi::c_void;
use std::mem::{size_of, zeroed};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::thread::JoinHandle;

use aetheron_core::{trace, trace_once, ApicMessage, HostRam};
use windows_sys::Win32::System::Hypervisor::*;
use windows_sys::Win32::System::Threading::SwitchToThread;

use crate::pure::{self, CpuidRegs};
use crate::VmBus;

const HIGH_RAM_BASE: u64 = 4 << 30;
const S_OK: i32 = 0;

fn failed(hr: i32) -> bool {
    hr < 0
}

fn hex(hr: i32) -> String {
    format!("0x{:08x}", hr as u32)
}

type StopCallback = Box<dyn Fn(&str) + Send + Sync>;

/// Raw view of the guest RAM; the owner of the `HostRam` must outlive the `Vm`.
struct RamView {
    low: usize,
    low_size: u64,
    high: usize,
    high_size: u64,
}

impl RamView {
    fn locate(&self, gpa: u64, len: u64) -> Option<*mut u8> {
        let end = gpa.checked_add(len)?;
        if end <= self.low_size {
            return Some((self.low + gpa as usize) as *mut u8);
        }
        if gpa >= HIGH_RAM_BASE && end - HIGH_RAM_BASE <= self.high_size {
            return Some((self.high + (gpa - HIGH_RAM_BASE) as usize) as *mut u8);
        }
        None
    }
}

struct Inner {
    partition: WHV_PARTITION_HANDLE,
    emulators: Vec<*mut c_void>,
    cpu_count: u32,
    ram: RamView,
    bus: OnceLock<Arc<dyn VmBus>>,
    stopping: AtomicBool,
    stop_requested: AtomicBool,
    running: AtomicBool,
    stop_reason: Mutex<String>,
    on_stop: OnceLock<StopCallback>,
}

// SAFETY: the partition and emulator handles are used concurrently by design
// (one thread per vCPU, each with its own emulator); WHP APIs are thread safe
// for distinct processors, and the RAM pointers are plain addresses.
unsafe impl Send for Inner {}
unsafe impl Sync for Inner {}

impl Drop for Inner {
    fn drop(&mut self) {
        for &e in &self.emulators {
            if !e.is_null() {
                // SAFETY: created by WHvEmulatorCreateEmulator and destroyed once.
                unsafe { WHvEmulatorDestroyEmulator(e) };
            }
        }
        if self.partition != 0 {
            // SAFETY: valid partition handle owned by this struct.
            unsafe { WHvDeletePartition(self.partition) };
        }
    }
}

/// Per-call context handed to the emulator callbacks.
struct VpCtx<'a> {
    inner: &'a Inner,
    index: u32,
}

pub struct Vm {
    inner: Arc<Inner>,
    threads: Mutex<Vec<JoinHandle<()>>>,
}

impl Vm {
    /// Checks that WHP is enabled and supports CPUID exits.
    pub fn is_available() -> Result<(), String> {
        // SAFETY: WHV_CAPABILITY is plain data; zero is a valid bit pattern.
        let mut cap: WHV_CAPABILITY = unsafe { zeroed() };
        let mut written = 0u32;
        // SAFETY: buffer and size describe `cap`.
        let hr = unsafe {
            WHvGetCapability(
                WHvCapabilityCodeHypervisorPresent,
                &mut cap as *mut _ as *mut c_void,
                size_of::<WHV_CAPABILITY>() as u32,
                &mut written,
            )
        };
        // SAFETY: HypervisorPresent is the active member for this capability code.
        if failed(hr) || unsafe { cap.HypervisorPresent } == 0 {
            return Err(format!("Windows Hypervisor Platform is not enabled (hr={})", hex(hr)));
        }
        // SAFETY: plain data.
        cap = unsafe { zeroed() };
        // SAFETY: buffer and size describe `cap`.
        let hr = unsafe {
            WHvGetCapability(
                WHvCapabilityCodeExtendedVmExits,
                &mut cap as *mut _ as *mut c_void,
                size_of::<WHV_CAPABILITY>() as u32,
                &mut written,
            )
        };
        // SAFETY: ExtendedVmExits is the active member; bit 0 is X64CpuidExit.
        if failed(hr) || unsafe { cap.ExtendedVmExits.AsUINT64 } & 1 == 0 {
            return Err("this Windows build's hypervisor lacks CPUID exits".into());
        }
        Ok(())
    }

    /// Creates the partition and vCPUs and maps `ram`. `ram` must outlive the returned `Vm`.
    pub fn create(cpu_count: u32, ram: &HostRam) -> Result<Vm, String> {
        let mut partition: WHV_PARTITION_HANDLE = 0;
        // SAFETY: out-pointer to a handle.
        let hr = unsafe { WHvCreatePartition(&mut partition) };
        if failed(hr) {
            return Err(format!("WHvCreatePartition failed {}", hex(hr)));
        }
        // From here on `inner` owns the partition and cleans up on any error.
        let mut inner = Inner {
            partition,
            emulators: Vec::new(),
            cpu_count,
            ram: RamView {
                low: ram.low_ptr() as usize,
                low_size: ram.low_size(),
                high: ram.high_ptr() as usize,
                high_size: ram.high_size(),
            },
            bus: OnceLock::new(),
            stopping: AtomicBool::new(false),
            stop_requested: AtomicBool::new(false),
            running: AtomicBool::new(false),
            stop_reason: Mutex::new(String::new()),
            on_stop: OnceLock::new(),
        };

        let set_prop = |code: WHV_PARTITION_PROPERTY_CODE, p: &WHV_PARTITION_PROPERTY| -> i32 {
            // SAFETY: valid partition and a property buffer of the stated size.
            unsafe {
                WHvSetPartitionProperty(
                    partition,
                    code,
                    p as *const _ as *const c_void,
                    size_of::<WHV_PARTITION_PROPERTY>() as u32,
                )
            }
        };
        // SAFETY (the `zeroed` and union writes below): WHV_PARTITION_PROPERTY is plain data.
        let mut p: WHV_PARTITION_PROPERTY = unsafe { zeroed() };
        p.ProcessorCount = cpu_count;
        let hr = set_prop(WHvPartitionPropertyCodeProcessorCount, &p);
        if failed(hr) {
            return Err(format!("set ProcessorCount failed {}", hex(hr)));
        }
        p = unsafe { zeroed() };
        p.LocalApicEmulationMode = WHvX64LocalApicEmulationModeXApic;
        let hr = set_prop(WHvPartitionPropertyCodeLocalApicEmulationMode, &p);
        if failed(hr) {
            return Err(format!("in-hypervisor xAPIC emulation unavailable {}", hex(hr)));
        }
        // Bit 0 X64CpuidExit, bit 6 X64ApicInitSipiExitTrap.
        let sipi_bit: u64 = if cpu_count > 1 { 1 << 6 } else { 0 };
        p = unsafe { zeroed() };
        p.ExtendedVmExits.AsUINT64 = 1 | sipi_bit;
        let mut hr = set_prop(WHvPartitionPropertyCodeExtendedVmExits, &p);
        if failed(hr) && cpu_count > 1 {
            trace!("whpx: INIT/SIPI exits unavailable {}; secondary CPUs may not start", hex(hr));
            p = unsafe { zeroed() };
            p.ExtendedVmExits.AsUINT64 = 1;
            hr = set_prop(WHvPartitionPropertyCodeExtendedVmExits, &p);
        }
        if failed(hr) {
            return Err(format!("set ExtendedVmExits failed {}", hex(hr)));
        }
        let mut leaves: Vec<u32> = vec![0x1, 0xB, 0x1F];
        leaves.extend(0x4000_0000..=0x4000_0010u32);
        // SAFETY: the list buffer and byte length match.
        let hr = unsafe {
            WHvSetPartitionProperty(
                partition,
                WHvPartitionPropertyCodeCpuidExitList,
                leaves.as_ptr() as *const c_void,
                (leaves.len() * size_of::<u32>()) as u32,
            )
        };
        if failed(hr) {
            return Err(format!("set CpuidExitList failed {}", hex(hr)));
        }
        // SAFETY: valid partition.
        let hr = unsafe { WHvSetupPartition(partition) };
        if failed(hr) {
            return Err(format!("WHvSetupPartition failed {}", hex(hr)));
        }

        let flags = WHvMapGpaRangeFlagRead | WHvMapGpaRangeFlagWrite | WHvMapGpaRangeFlagExecute;
        let map = |host: *mut u8, gpa: u64, size: u64| -> Result<(), String> {
            // SAFETY: `host` points at `size` bytes of HostRam which outlives the Vm.
            let hr = unsafe { WHvMapGpaRange(partition, host as *const c_void, gpa, size, flags) };
            if failed(hr) {
                Err(format!("WHvMapGpaRange(0x{:x}, {} MiB) failed {}", gpa, size >> 20, hex(hr)))
            } else {
                Ok(())
            }
        };
        map(ram.low_ptr(), 0, ram.low_size())?;
        if ram.high_size() > 0 {
            map(ram.high_ptr(), HIGH_RAM_BASE, ram.high_size())?;
        }
        trace!("whpx: RAM mapped: 0x0-0x{:x} and {} MiB at 4 GiB", ram.low_size(), ram.high_size() >> 20);

        for i in 0..cpu_count {
            // SAFETY: valid partition, new index.
            let hr = unsafe { WHvCreateVirtualProcessor(partition, i, 0) };
            if failed(hr) {
                return Err(format!("create vCPU {i} failed {}", hex(hr)));
            }
            if i > 0 {
                // Only CPU 0 runs after power-on; the rest wait for a start-up IPI.
                let name = WHvRegisterInternalActivityState;
                // SAFETY: plain data; bit 0 of the activity register is StartupSuspend.
                let mut v: WHV_REGISTER_VALUE = unsafe { zeroed() };
                v.Reg64 = 1;
                // SAFETY: one name and one value.
                let hr = unsafe { WHvSetVirtualProcessorRegisters(partition, i, &name, 1, &v) };
                if failed(hr) {
                    trace!("whpx: vCPU {i}: cannot set wait-for-SIPI state {}", hex(hr));
                }
            }
        }

        let cb = WHV_EMULATOR_CALLBACKS {
            Size: size_of::<WHV_EMULATOR_CALLBACKS>() as u32,
            Reserved: 0,
            WHvEmulatorIoPortCallback: Some(emu_io_port),
            WHvEmulatorMemoryCallback: Some(emu_memory),
            WHvEmulatorGetVirtualProcessorRegisters: Some(emu_get_regs),
            WHvEmulatorSetVirtualProcessorRegisters: Some(emu_set_regs),
            WHvEmulatorTranslateGvaPage: Some(emu_translate_gva),
        };
        for _ in 0..cpu_count {
            let mut h: *mut c_void = std::ptr::null_mut();
            // SAFETY: callbacks are valid for the process lifetime.
            let hr = unsafe { WHvEmulatorCreateEmulator(&cb, &mut h) };
            if failed(hr) {
                return Err(format!("WHvEmulatorCreateEmulator failed {}", hex(hr)));
            }
            inner.emulators.push(h);
        }
        trace!("whpx: {} vCPU{}", cpu_count, if cpu_count == 1 { "" } else { "s" });
        Ok(Vm { inner: Arc::new(inner), threads: Mutex::new(Vec::new()) })
    }

    /// Installs the device bus; must be called before `start`.
    pub fn set_bus(&self, bus: Arc<dyn VmBus>) {
        let _ = self.inner.bus.set(bus);
    }

    /// Puts vCPU 0 into 32-bit protected mode with flat segments, ready to run the kernel entry.
    pub fn setup_boot_cpu(&self, entry_gpa: u64, boot_params_gpa: u64, gdt_gpa: u64) -> Result<(), String> {
        // SAFETY: plain-data structs; zero is valid.
        let mut cs: WHV_X64_SEGMENT_REGISTER = unsafe { zeroed() };
        let mut ds: WHV_X64_SEGMENT_REGISTER = unsafe { zeroed() };
        cs.Base = 0;
        cs.Limit = 0xFFFF_FFFF;
        cs.Selector = 0x10;
        cs.Anonymous.Attributes = 0xC09B;
        ds.Base = 0;
        ds.Limit = 0xFFFF_FFFF;
        ds.Selector = 0x18;
        ds.Anonymous.Attributes = 0xC093;
        let mut gdtr: WHV_X64_TABLE_REGISTER = unsafe { zeroed() };
        gdtr.Base = gdt_gpa;
        gdtr.Limit = 4 * 8 - 1;
        let idtr: WHV_X64_TABLE_REGISTER = unsafe { zeroed() };

        let names: [WHV_REGISTER_NAME; 17] = [
            WHvX64RegisterRip,
            WHvX64RegisterRsi,
            WHvX64RegisterRflags,
            WHvX64RegisterCr0,
            WHvX64RegisterCr4,
            WHvX64RegisterEfer,
            WHvX64RegisterCs,
            WHvX64RegisterDs,
            WHvX64RegisterEs,
            WHvX64RegisterFs,
            WHvX64RegisterGs,
            WHvX64RegisterSs,
            WHvX64RegisterGdtr,
            WHvX64RegisterIdtr,
            WHvX64RegisterRbp,
            WHvX64RegisterRdi,
            WHvX64RegisterRbx,
        ];
        // SAFETY: WHV_REGISTER_VALUE is plain data.
        let mut v: [WHV_REGISTER_VALUE; 17] = unsafe { zeroed() };
        v[0].Reg64 = entry_gpa;
        v[1].Reg64 = boot_params_gpa;
        v[2].Reg64 = 0x2;
        v[3].Reg64 = 0x31; // PE | ET | NE, paging off
        v[6].Segment = cs;
        for r in v.iter_mut().take(12).skip(7) {
            r.Segment = ds;
        }
        v[12].Table = gdtr;
        v[13].Table = idtr;
        // SAFETY: 17 names and 17 values.
        let hr = unsafe { WHvSetVirtualProcessorRegisters(self.inner.partition, 0, names.as_ptr(), 17, v.as_ptr()) };
        if failed(hr) {
            return Err(format!("setting boot registers failed {}", hex(hr)));
        }
        Ok(())
    }

    /// Delivers an IOAPIC interrupt message to the in-hypervisor local APIC(s).
    pub fn deliver_interrupt(&self, m: ApicMessage) {
        let Some(ty) = pure::interrupt_type(m.delivery_mode) else {
            trace_once!(
                format!("ioapic-dm-{}", m.delivery_mode),
                "IOAPIC: delivery mode {} (vector 0x{:02x}) not supported, dropped",
                m.delivery_mode,
                m.vector
            );
            return;
        };
        let hr = request_interrupt(
            self.inner.partition,
            ty,
            m.logical_dest,
            m.level_triggered,
            u32::from(m.destination),
            u32::from(m.vector),
        );
        if failed(hr) {
            trace_once!("reqint-fail", "whpx: WHvRequestInterrupt failed {}", hex(hr));
        }
    }

    /// Spawns one thread per vCPU. `on_stop` is called when vCPU 0 exits, with the reason.
    pub fn start(&self, on_stop: Box<dyn Fn(&str) + Send + Sync>) {
        let _ = self.inner.on_stop.set(on_stop);
        self.inner.running.store(true, Ordering::SeqCst);
        self.inner.stopping.store(false, Ordering::SeqCst);
        let mut threads = self.threads.lock().unwrap();
        for i in 0..self.inner.cpu_count {
            let inner = Arc::clone(&self.inner);
            threads.push(std::thread::spawn(move || vcpu_thread(&inner, i)));
        }
    }

    /// Cancels all vCPUs and joins their threads.
    pub fn stop(&self) {
        self.inner.stopping.store(true, Ordering::SeqCst);
        self.inner.cancel_all(0);
        let handles: Vec<_> = self.threads.lock().unwrap().drain(..).collect();
        for h in handles {
            let _ = h.join();
        }
        self.inner.running.store(false, Ordering::SeqCst);
    }

    /// Records the first stop reason and cancels every vCPU run.
    pub fn request_stop(&self, reason: &str) {
        {
            let mut r = self.inner.stop_reason.lock().unwrap();
            if r.is_empty() {
                *r = reason.to_string();
            }
        }
        self.inner.stop_requested.store(true, Ordering::SeqCst);
        self.inner.cancel_all(0);
    }

    pub fn running(&self) -> bool {
        self.inner.running.load(Ordering::SeqCst)
    }
}

impl Drop for Vm {
    fn drop(&mut self) {
        self.stop();
    }
}

fn request_interrupt(
    partition: WHV_PARTITION_HANDLE,
    ty: u8,
    logical: bool,
    level: bool,
    dest: u32,
    vector: u32,
) -> i32 {
    // Layout: Type[7:0], DestinationMode[11:8], TriggerMode[15:12].
    let bits = u64::from(ty) | (u64::from(logical) << 8) | (u64::from(level) << 12);
    let ic = WHV_INTERRUPT_CONTROL { _bitfield: bits, Destination: dest, Vector: vector };
    // SAFETY: valid partition and a correctly sized control structure.
    unsafe { WHvRequestInterrupt(partition, &ic, size_of::<WHV_INTERRUPT_CONTROL>() as u32) }
}

impl Inner {
    fn cancel_all(&self, first: u32) {
        for i in first..self.cpu_count {
            // SAFETY: valid partition and vCPU index.
            unsafe { WHvCancelRunVirtualProcessor(self.partition, i, 0) };
        }
    }

    fn bus(&self) -> Option<&Arc<dyn VmBus>> {
        self.bus.get()
    }

    fn halted(&self) -> bool {
        self.stopping.load(Ordering::SeqCst) || self.stop_requested.load(Ordering::SeqCst)
    }
}

fn vcpu_thread(inner: &Inner, index: u32) {
    // SAFETY: plain-data exit context, written by WHvRunVirtualProcessor.
    let mut ctx: WHV_RUN_VP_EXIT_CONTEXT = unsafe { zeroed() };
    let mut reason = String::new();
    while !inner.halted() {
        // SAFETY: valid partition/index; buffer is `ctx` with its size.
        let hr = unsafe {
            WHvRunVirtualProcessor(
                inner.partition,
                index,
                &mut ctx as *mut _ as *mut c_void,
                size_of::<WHV_RUN_VP_EXIT_CONTEXT>() as u32,
            )
        };
        if failed(hr) {
            reason = format!("WHvRunVirtualProcessor failed {}", hex(hr));
            break;
        }
        if let Err(r) = handle_exit(inner, index, &ctx) {
            reason = r;
            break;
        }
    }
    if inner.stop_requested.load(Ordering::SeqCst) {
        reason = inner.stop_reason.lock().unwrap().clone();
    } else if inner.stopping.load(Ordering::SeqCst) && reason.is_empty() {
        reason = "stopped by user".into();
    }
    trace!("vcpu{index}: stopped: {reason}");
    if index != 0 {
        return;
    }
    if !inner.stop_requested.swap(true, Ordering::SeqCst) {
        inner.cancel_all(1);
    }
    inner.running.store(false, Ordering::SeqCst);
    if let Some(cb) = inner.on_stop.get() {
        cb(&reason);
    }
}

fn handle_init_sipi(inner: &Inner, index: u32, icr: u64) {
    let Some(ipi) = pure::parse_icr(icr) else { return };
    for dest in pure::ipi_targets(&ipi, index, inner.cpu_count) {
        let hr = request_interrupt(
            inner.partition,
            ipi.kind,
            ipi.logical_dest,
            ipi.level_triggered,
            dest,
            u32::from(ipi.vector),
        );
        if failed(hr) {
            let name = if ipi.kind == pure::INT_INIT { "INIT" } else { "SIPI" };
            trace_once!(format!("sipi-fail-{dest}"), "whpx: {name} to CPU {dest} failed {}", hex(hr));
        }
    }
}

fn handle_cpuid(inner: &Inner, index: u32, ctx: &WHV_RUN_VP_EXIT_CONTEXT) {
    // SAFETY: the exit reason is X64Cpuid, so CpuidAccess is the active member.
    let c = unsafe { ctx.Anonymous.CpuidAccess };
    let r = pure::fixup_cpuid(
        c.Rax as u32,
        CpuidRegs {
            rax: c.DefaultResultRax,
            rbx: c.DefaultResultRbx,
            rcx: c.DefaultResultRcx,
            rdx: c.DefaultResultRdx,
        },
        index,
        inner.cpu_count,
    );
    let names: [WHV_REGISTER_NAME; 5] =
        [WHvX64RegisterRax, WHvX64RegisterRbx, WHvX64RegisterRcx, WHvX64RegisterRdx, WHvX64RegisterRip];
    // SAFETY: plain data.
    let mut v: [WHV_REGISTER_VALUE; 5] = unsafe { zeroed() };
    v[0].Reg64 = r.rax;
    v[1].Reg64 = r.rbx;
    v[2].Reg64 = r.rcx;
    v[3].Reg64 = r.rdx;
    // InstructionLength is the low nibble of the VP context bitfield byte.
    v[4].Reg64 = ctx.VpContext.Rip + u64::from(ctx.VpContext._bitfield & 0xF);
    // SAFETY: 5 names and 5 values.
    unsafe { WHvSetVirtualProcessorRegisters(inner.partition, index, names.as_ptr(), 5, v.as_ptr()) };
}

fn handle_exit(inner: &Inner, index: u32, ctx: &WHV_RUN_VP_EXIT_CONTEXT) -> Result<(), String> {
    let vp = VpCtx { inner, index };
    let vp_ptr = &vp as *const VpCtx as *const c_void;
    let emulator = inner.emulators[index as usize];
    // SAFETY (all union reads below): the exit reason selects the active member.
    match ctx.ExitReason {
        WHvRunVpExitReasonX64IoPortAccess => {
            let mut st: WHV_EMULATOR_STATUS = unsafe { zeroed() };
            let io = unsafe { &ctx.Anonymous.IoPortAccess };
            // SAFETY: emulator and context pointers are valid for the call.
            let hr = unsafe { WHvEmulatorTryIoEmulation(emulator, vp_ptr, &ctx.VpContext, io, &mut st) };
            let status = unsafe { st.AsUINT32 };
            if failed(hr) || status & 1 == 0 {
                return Err(format!("I/O emulation failed at port 0x{:x} status={}", io.PortNumber, hex(status as i32)));
            }
            Ok(())
        }
        WHvRunVpExitReasonMemoryAccess => {
            let mut st: WHV_EMULATOR_STATUS = unsafe { zeroed() };
            let m = unsafe { &ctx.Anonymous.MemoryAccess };
            // SAFETY: as above.
            let hr = unsafe { WHvEmulatorTryMmioEmulation(emulator, vp_ptr, &ctx.VpContext, m, &mut st) };
            let status = unsafe { st.AsUINT32 };
            if failed(hr) || status & 1 == 0 {
                return Err(format!(
                    "MMIO emulation failed at GPA 0x{:x} RIP 0x{:x} status=0x{:x}",
                    m.Gpa, ctx.VpContext.Rip, status
                ));
            }
            Ok(())
        }
        WHvRunVpExitReasonX64ApicInitSipiTrap => {
            handle_init_sipi(inner, index, unsafe { ctx.Anonymous.ApicInitSipi.ApicIcr });
            Ok(())
        }
        WHvRunVpExitReasonX64Cpuid => {
            handle_cpuid(inner, index, ctx);
            Ok(())
        }
        WHvRunVpExitReasonX64ApicEoi => {
            if let Some(b) = inner.bus() {
                b.apic_eoi(unsafe { ctx.Anonymous.ApicEoi.InterruptVector } as u8);
            }
            Ok(())
        }
        WHvRunVpExitReasonX64Halt => {
            // SAFETY: no preconditions.
            unsafe { SwitchToThread() };
            Ok(())
        }
        WHvRunVpExitReasonCanceled => {
            if inner.halted() {
                Err(String::new())
            } else {
                Ok(())
            }
        }
        WHvRunVpExitReasonUnrecoverableException => {
            Err(format!("guest triple fault (unrecoverable exception) at RIP 0x{:x}", ctx.VpContext.Rip))
        }
        WHvRunVpExitReasonInvalidVpRegisterValue => Err("invalid vCPU register state".into()),
        WHvRunVpExitReasonUnsupportedFeature => Err(format!(
            "guest used a feature the hypervisor does not support (code {})",
            unsafe { ctx.Anonymous.UnsupportedFeature.FeatureCode }
        )),
        other => Err(format!("unhandled exit reason {other}")),
    }
}

// ---- emulator callbacks -------------------------------------------------

/// # Safety
/// `ctx` must be the `VpCtx` pointer passed to the emulator for this call.
unsafe fn vp<'a>(ctx: *const c_void) -> &'a VpCtx<'a> {
    &*(ctx as *const VpCtx)
}

unsafe extern "system" fn emu_io_port(ctx: *const c_void, io: *mut WHV_EMULATOR_IO_ACCESS_INFO) -> i32 {
    // SAFETY: the emulator passes our context and a valid info pointer.
    let (c, io) = unsafe { (vp(ctx), &mut *io) };
    let size = io.AccessSize as u8;
    if let Some(bus) = c.inner.bus() {
        if io.Direction == 0 {
            let v = bus.port_read(io.Port, size);
            io.Data = if size >= 4 { v } else { v & ((1u32 << (u32::from(size) * 8)) - 1) };
        } else {
            bus.port_write(io.Port, size, io.Data);
        }
    } else if io.Direction == 0 {
        io.Data = u32::MAX;
    }
    S_OK
}

unsafe extern "system" fn emu_memory(ctx: *const c_void, m: *mut WHV_EMULATOR_MEMORY_ACCESS_INFO) -> i32 {
    // SAFETY: as above.
    let (c, m) = unsafe { (vp(ctx), &mut *m) };
    let len = usize::from(m.AccessSize).min(m.Data.len());
    // String instructions straddling MMIO can reach RAM here.
    if let Some(host) = c.inner.ram.locate(m.GpaAddress, len as u64) {
        // SAFETY: `locate` verified `len` bytes of mapped RAM; `Data` holds 8 bytes.
        unsafe {
            if m.Direction == 0 {
                std::ptr::copy_nonoverlapping(host, m.Data.as_mut_ptr(), len);
            } else {
                std::ptr::copy_nonoverlapping(m.Data.as_ptr(), host, len);
            }
        }
        return S_OK;
    }
    let Some(bus) = c.inner.bus() else {
        if m.Direction == 0 {
            m.Data = [0xFF; 8];
        }
        return S_OK;
    };
    if m.Direction == 0 {
        m.Data = bus.mmio_read(m.GpaAddress, len as u8).to_le_bytes();
    } else {
        let mut b = [0u8; 8];
        b[..len].copy_from_slice(&m.Data[..len]);
        bus.mmio_write(m.GpaAddress, len as u8, u64::from_le_bytes(b));
    }
    S_OK
}

unsafe extern "system" fn emu_get_regs(
    ctx: *const c_void,
    names: *const WHV_REGISTER_NAME,
    count: u32,
    values: *mut WHV_REGISTER_VALUE,
) -> i32 {
    // SAFETY: the emulator passes our context and matching arrays.
    unsafe {
        let c = vp(ctx);
        WHvGetVirtualProcessorRegisters(c.inner.partition, c.index, names, count, values)
    }
}

unsafe extern "system" fn emu_set_regs(
    ctx: *const c_void,
    names: *const WHV_REGISTER_NAME,
    count: u32,
    values: *const WHV_REGISTER_VALUE,
) -> i32 {
    // SAFETY: as above.
    unsafe {
        let c = vp(ctx);
        WHvSetVirtualProcessorRegisters(c.inner.partition, c.index, names, count, values)
    }
}

unsafe extern "system" fn emu_translate_gva(
    ctx: *const c_void,
    gva: u64,
    flags: WHV_TRANSLATE_GVA_FLAGS,
    result: *mut WHV_TRANSLATE_GVA_RESULT_CODE,
    gpa: *mut u64,
) -> i32 {
    // SAFETY: as above; `result` and `gpa` are valid out-pointers from the emulator.
    unsafe {
        let c = vp(ctx);
        let mut r: WHV_TRANSLATE_GVA_RESULT = zeroed();
        let hr = WHvTranslateGva(c.inner.partition, c.index, gva, flags, &mut r, gpa);
        if !failed(hr) {
            *result = r.ResultCode;
        }
        hr
    }
}
