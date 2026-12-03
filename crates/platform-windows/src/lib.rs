//! Windows platform integration.
//!
//! Today this crate provides H.264 and HEVC decoding through **Media
//! Foundation** (MF), registered as two [`engine_codec::DecoderBackend`]s:
//!
//! | Backend | Kind | How |
//! |---|---|---|
//! | `media-foundation-d3d11` | hardware | MF decoder with a D3D11 device manager: the GPU decodes via DXVA |
//! | `media-foundation` | software | the same MF decoder without a device: CPU decoding |
//!
//! Both use the decoder transforms (MFTs) that ship with Windows (H.264) or
//! with the "HEVC Video Extensions" package (HEVC). If HEVC support is not
//! installed, opening an HEVC decoder fails with a clear reason and the
//! registry moves on to the next backend.
//!
//! Until the renderer exists (step 4), decoded frames are read back into
//! system memory as NV12/P010 [`engine_video::VideoFrame`]s.
//!
//! On non-Windows targets the crate compiles to an empty [`register`].

#[cfg(windows)]
#[allow(unsafe_code)]
mod mf;

use engine_codec::Registry;

/// Adds this platform's decoder backends to `registry`, hardware first.
/// Does nothing on other operating systems.
pub fn register(registry: &mut Registry) {
    #[cfg(windows)]
    {
        registry.register(mf::MfBackend::HARDWARE);
        registry.register(mf::MfBackend::SOFTWARE);
    }
    #[cfg(not(windows))]
    let _ = registry;
}
