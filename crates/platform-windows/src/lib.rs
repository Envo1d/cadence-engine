//! Windows platform integration.
//!
//! Today this crate provides H.264, HEVC, VP9, VP8 and AV1 decoding through
//! **Media Foundation** (MF), registered as two [`engine_codec::DecoderBackend`]s:
//!
//! | Backend | Kind | How |
//! |---|---|---|
//! | `media-foundation-d3d11` | hardware | MF decoder with a D3D11 device manager: the GPU decodes via DXVA |
//! | `media-foundation` | software | the same MF decoder without a device: CPU decoding |
//!
//! Both use the decoder transforms (MFTs) that ship with Windows (H.264) or
//! with the Microsoft Store codec packages: "HEVC Video Extensions", "VP9
//! Video Extensions" (VP9 and VP8) and "AV1 Video Extension". If a package is
//! not installed, opening that decoder fails with a clear reason and the
//! registry moves on to the next backend. Few GPUs have a DXVA VP8 decoder
//! (AMD RDNA3 has none), so VP8 usually decodes in software. VP8/VP9 frames and AV1 temporal units go
//! to the decoder as the container stores them.
//!
//! Two ways to register them:
//!
//! * [`register`]: hardware decoders decode on the process-wide device
//!   ([`GpuContext::shared`]) and frames are read back into system memory
//!   (`FrameData::Cpu`). Simple; used by tools that inspect pixels.
//! * [`register_with_gpu`]: hardware decoders decode into the application's
//!   [`GpuContext`] and frames stay on the GPU as [`D3D11Surface`]s
//!   (`FrameData::Gpu`), which a renderer on the same device presents
//!   without a copy. This is the playback path.
//!
//! On non-Windows targets the crate compiles to an empty [`register`].

#[cfg(windows)]
#[allow(unsafe_code)]
mod d3d;
#[cfg(windows)]
#[allow(unsafe_code)]
mod mf;

#[cfg(windows)]
pub use d3d::{D3D11Surface, GpuContext};
/// Re-exported so dependants name the same `windows` types as this crate.
#[cfg(windows)]
pub use windows;

use engine_codec::Registry;

/// Starts Media Foundation for the process, so the first open does not pay
/// for it. Safe to call more than once.
///
/// Leaves the calling thread's COM apartment alone, so any thread may call
/// it, a UI thread before `OleInitialize` included: the engine keeps the
/// process's multithreaded apartment alive (`CoIncrementMTAUsage`) instead
/// of initialising COM on threads.
#[cfg(windows)]
pub fn prewarm() -> windows::core::Result<()> {
    mf::prewarm()
}

/// Adds this platform's decoder backends to `registry`, hardware first,
/// with frames delivered in system memory. Does nothing on other
/// operating systems.
pub fn register(registry: &mut Registry) {
    #[cfg(windows)]
    {
        registry.register(mf::MfBackend::HARDWARE);
        registry.register(mf::MfBackend::SOFTWARE);
    }
    #[cfg(not(windows))]
    let _ = registry;
}

/// Adds this platform's decoder backends to `registry`, hardware first.
/// Hardware decoders use `gpu` and deliver frames as [`D3D11Surface`]s;
/// the software fallback delivers frames in system memory.
#[cfg(windows)]
pub fn register_with_gpu(registry: &mut Registry, gpu: &GpuContext) {
    registry.register(mf::MfBackend::with_gpu(gpu.clone()));
    registry.register(mf::MfBackend::SOFTWARE);
}
