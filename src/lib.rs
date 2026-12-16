//! Shared session and desktop support for freefall.
#[cfg(target_os = "linux")]
pub mod accounts;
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
mod ink;
#[cfg(all(test, target_os = "linux"))]
#[path = "backend/input_fixture.rs"]
mod input_fixture;
pub mod native;
pub mod options;
mod overlay;
#[cfg(target_os = "linux")]
pub use overlay::WaylandOutputs;
mod process;
pub mod protocol;
mod readback;
mod renderer;
mod sandbox;
pub mod session;
pub mod single_instance;
pub mod tray;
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
