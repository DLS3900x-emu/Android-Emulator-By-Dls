//! Minimal declarations for gfxstream's public C stream-renderer ABI.
#![allow(dead_code)]

use std::ffi::{c_char, c_void};

#[repr(C)]
pub struct Iovec {
    pub base: *mut c_void,
    pub len: usize,
}

#[repr(C)]
pub struct Box3 {
    pub x: u32,
    pub y: u32,
    pub z: u32,
    pub w: u32,
    pub h: u32,
    pub d: u32,
}

#[repr(C)]
pub struct ResourceCreateArgs {
    pub handle: u32,
    pub target: u32,
    pub format: u32,
    pub bind: u32,
    pub width: u32,
    pub height: u32,
    pub depth: u32,
    pub array_size: u32,
    pub last_level: u32,
    pub nr_samples: u32,
    pub flags: u32,
}

#[repr(C)]
pub struct RendererFence {
    pub flags: u32,
    pub fence_id: u64,
    pub ctx_id: u32,
    pub ring_idx: u8,
}

#[repr(C)]
pub struct RendererHandle {
    pub os_handle: i64,
    pub handle_type: u32,
}

#[repr(C)]
pub struct RendererDebug {
    pub debug_type: u32,
    pub message: *const c_char,
}

#[repr(C)]
pub struct StreamRendererParam {
    pub key: u64,
    pub value: u64,
}

#[repr(C)]
pub struct RendererCommand {
    pub ctx_id: u32,
    pub cmd_size: u32,
    pub cmd: *mut u8,
    pub num_in_fences: u32,
    pub fences: *mut RendererHandle,
}

#[repr(C)]
pub struct CreateBlob {
    pub blob_mem: u32,
    pub blob_flags: u32,
    pub blob_id: u64,
    pub size: u64,
}

pub const PARAM_USER_DATA: u64 = 1;
pub const PARAM_RENDERER_FLAGS: u64 = 2;
pub const PARAM_FENCE_CALLBACK: u64 = 3;
pub const PARAM_WIN0_WIDTH: u64 = 4;
pub const PARAM_WIN0_HEIGHT: u64 = 5;
pub const PARAM_DEBUG_CALLBACK: u64 = 6;

pub const FLAG_EGL: u64 = 1 << 0;
pub const FLAG_GLES: u64 = 1 << 4;
pub const FLAG_VK: u64 = 1 << 5;
pub const FENCE: u32 = 1;
pub const FENCE_RING_IDX: u32 = 2;
