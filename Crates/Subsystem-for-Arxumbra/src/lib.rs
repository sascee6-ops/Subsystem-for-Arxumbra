#![allow(non_snake_case)]

#[global_allocator]
static GLOBAL_ALLOCATOR: mimalloc::MiMalloc = mimalloc::MiMalloc;

#[cfg(feature = "Compositor")]
#[path = "Compositor.rs"]
mod Compositor_module;

#[cfg(feature = "Compositor")]
pub use Compositor_module::Compositor;

pub trait Extension {
    fn Start(self);
}

pub fn Entry_point(body: impl FnOnce()) {
    body();
}

pub fn Add_extensions(extension: impl Extension) {
    extension.Start();
}
