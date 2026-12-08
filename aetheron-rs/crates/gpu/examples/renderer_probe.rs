//! Loads the user's real gfxstream DLL and prints its capability sets.
use aetheron_gpu::{GpuBackend, Renderer};
use std::sync::Arc;

fn main() {
    let mut args = std::env::args().skip(1);
    let dir = args.next().unwrap_or_else(|| {
        eprintln!("usage: renderer_probe <Android Emulator folder> [opengl|directx|vulkan]");
        std::process::exit(2);
    });
    let backend = match args.next().as_deref() {
        Some("directx") => GpuBackend::DirectX,
        Some("vulkan") => GpuBackend::Vulkan,
        _ => GpuBackend::OpenGl,
    };
    let mut renderer = Renderer::load(dir.as_ref(), backend).unwrap_or_else(|e| {
        eprintln!("load failed: {e}");
        std::process::exit(1);
    });
    renderer
        .init(1280, 720, Arc::new(|ctx, ring, per_ring, id| {
            println!("fence ctx={ctx} ring={ring} per_ring={per_ring} id={id}");
        }))
        .unwrap_or_else(|e| {
            eprintln!("init failed: {e}");
            std::process::exit(1);
        });
    for (id, version, size) in aetheron_devices::virtio_gpu::Renderer3d::capsets(&renderer) {
        println!("capset {id}: version {version}, {size} bytes");
    }
}
