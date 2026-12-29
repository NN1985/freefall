//! Internal session, media, and desktop support for the `freefall` binaries.
//!
//! This crate is distributed primarily for its executables (`freefall`,
//! `freefall-rtc`, and `freefall-wayland`). Its library modules are internal
//! and do not carry SemVer stability guarantees.

#[macro_use]
pub mod output;

mod actions;
pub mod audio_devices;
pub mod audio_recovery;
pub mod auth;
pub mod backend;
pub mod bar;
mod brand;
pub mod browser;
pub mod config;
mod cursor;
pub mod demo;
mod fonts;
pub mod frame;
pub mod gnome_overlay;
pub mod ice;
mod ink;
pub use ink::Tone;
#[cfg(all(test, target_os = "linux"))]
#[path = "backend/input_fixture.rs"]
mod input_fixture;
pub mod mirror;
pub mod native;
pub mod options;
mod overlay;
#[cfg(target_os = "linux")]
pub use overlay::WaylandOutputs;
mod platform;
mod process;
pub mod protocol;
mod readback;
mod renderer;
mod sandbox;
pub mod session;
pub mod single_instance;
mod task_memory;
pub mod tray;
pub mod update;
mod usage;
pub mod wake;
#[cfg(target_os = "linux")]
mod x11_overlay;

#[cfg(unix)]
async fn interrupt() -> anyhow::Result<()> {
    use tokio::signal::unix::{SignalKind, signal};
    let mut interrupt = signal(SignalKind::interrupt())?;
    let mut terminate = signal(SignalKind::terminate())?;
    tokio::select! {
        _ = interrupt.recv() => {}
        _ = terminate.recv() => {}
    }
    Ok(())
}

#[cfg(not(unix))]
async fn interrupt() -> anyhow::Result<()> {
    tokio::signal::ctrl_c().await?;
    Ok(())
}
