//! Pure-Rust Wayland compositor (`appine-wayland`) with no new external dependencies.
//!
//! Implements [`appine_kernel::display::DisplayBackend`] directly so both `hosts/android` and
//! `hosts/cli` tests can attach it to `/run/appine/wayland-0` without extra transport glue.

pub mod compositor;
pub mod keymap;
pub mod protocol;
pub mod scene;
pub mod shm;
mod state;
mod transport;
pub mod wire;

pub use compositor::Compositor;
pub use scene::{
    DisplaySink, DrawPlan, FRect, LayerKind, OutputConfig, Rect, RenderedFrame, SceneLayer,
    SceneSnapshot, WindowSummary,
};
pub use shm::{BufferReleaseToken, ShmBuffer, ShmError, ShmFormat, SurfaceBuffer};
pub use wire::Fixed;
