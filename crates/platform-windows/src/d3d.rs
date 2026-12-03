//! The shared D3D11 device and GPU-resident decoded frames.
//!
//! Zero-copy playback needs the decoder and the renderer to use **the same**
//! D3D11 device: a texture belongs to the device that created it. A
//! [`GpuContext`] is that device plus the Media Foundation device manager
//! the decoder needs to use it. The application creates one context, hands
//! it to [`crate::register_with_gpu`] for decoding and to its renderer for
//! presentation.

use std::any::Any;

use engine_video::{GpuSurface, Plane};
use windows::Win32::Foundation::HMODULE;
use windows::Win32::Graphics::Direct3D::{
    D3D_DRIVER_TYPE_HARDWARE, D3D_FEATURE_LEVEL_10_0, D3D_FEATURE_LEVEL_10_1,
    D3D_FEATURE_LEVEL_11_0, D3D_FEATURE_LEVEL_11_1,
};
use windows::Win32::Graphics::Direct3D11::{
    D3D11_CREATE_DEVICE_BGRA_SUPPORT, D3D11_CREATE_DEVICE_VIDEO_SUPPORT, D3D11_SDK_VERSION,
    D3D11CreateDevice, ID3D11Device, ID3D11Multithread, ID3D11Texture2D,
};
use windows::Win32::Graphics::Dxgi::IDXGIAdapter;
use windows::Win32::Media::MediaFoundation::{
    IMFDXGIDeviceManager, IMFSample, MFCreateDXGIDeviceManager,
};
use windows::core::Interface;

use crate::mf::{OutputLayout, read_sample_planes};

/// A D3D11 device with video support, shared by decoders and renderers.
///
/// Cloning is cheap (two COM reference counts).
#[derive(Clone)]
pub struct GpuContext {
    device: ID3D11Device,
    manager: IMFDXGIDeviceManager,
}

// SAFETY: D3D11 devices are free-threaded, and the context enables
// multithread protection on the immediate context at creation (see `new`),
// which serialises the decoder's and the renderer's use of it. The MF device
// manager is designed to be shared between threads (it hands out device
// locks). Neither object has thread affinity.
unsafe impl Send for GpuContext {}
// SAFETY: as above; all methods take `&self` and only clone or read COM pointers.
unsafe impl Sync for GpuContext {}

impl std::fmt::Debug for GpuContext {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("GpuContext").finish_non_exhaustive()
    }
}

impl GpuContext {
    /// Creates a hardware D3D11 device on the default adapter.
    pub fn new() -> windows::core::Result<Self> {
        let levels = [
            D3D_FEATURE_LEVEL_11_1,
            D3D_FEATURE_LEVEL_11_0,
            D3D_FEATURE_LEVEL_10_1,
            D3D_FEATURE_LEVEL_10_0,
        ];
        let create = |levels: &[_]| {
            let mut device = None;
            // SAFETY: out-pointer to a local Option; no adapter, default module.
            unsafe {
                D3D11CreateDevice(
                    None::<&IDXGIAdapter>,
                    D3D_DRIVER_TYPE_HARDWARE,
                    HMODULE::default(),
                    D3D11_CREATE_DEVICE_VIDEO_SUPPORT | D3D11_CREATE_DEVICE_BGRA_SUPPORT,
                    Some(levels),
                    D3D11_SDK_VERSION,
                    Some(&mut device),
                    None,
                    None,
                )
            }
            .map(|()| device)
        };
        // Older runtimes reject 11_1 in the list outright; retry without it.
        let device = create(&levels)
            .or_else(|_| create(&levels[1..]))?
            .ok_or_else(|| windows::core::Error::from(windows::Win32::Foundation::E_POINTER))?;
        // SAFETY: COM calls on owned pointers; `token` and `manager` are local
        // out-parameters.
        let manager = unsafe {
            // Decoder worker threads and the render thread share the device.
            let mt: ID3D11Multithread = device.cast()?;
            let _ = mt.SetMultithreadProtected(true);
            let mut token = 0u32;
            let mut manager = None;
            MFCreateDXGIDeviceManager(&mut token, &mut manager)?;
            let manager = manager
                .ok_or_else(|| windows::core::Error::from(windows::Win32::Foundation::E_POINTER))?;
            manager.ResetDevice(&device, token)?;
            manager
        };
        Ok(Self { device, manager })
    }

    pub fn device(&self) -> &ID3D11Device {
        &self.device
    }

    pub(crate) fn manager(&self) -> &IMFDXGIDeviceManager {
        &self.manager
    }
}

/// A decoded picture that stays in the hardware decoder's D3D11 texture.
///
/// Decoders allocate one texture *array* and decode into its slices, so a
/// frame is a texture plus a slice index ([`subresource`](Self::subresource)).
/// While this value lives, the decoder will not reuse the slice.
pub struct D3D11Surface {
    // Holding the sample keeps the slice out of the decoder's free pool.
    pub(crate) sample: IMFSample,
    pub(crate) texture: ID3D11Texture2D,
    pub(crate) subresource: u32,
    pub(crate) layout: OutputLayout,
}

// SAFETY: the surface is immutable after creation and only ever read. The
// texture belongs to a multithread-protected device (`GpuContext::new`), and
// IMFSample/IMF2DBuffer used by `download` are free-threaded MF objects.
unsafe impl Send for D3D11Surface {}
// SAFETY: as above; every method takes `&self` and performs reads only.
unsafe impl Sync for D3D11Surface {}

impl std::fmt::Debug for D3D11Surface {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("D3D11Surface")
            .field("subresource", &self.subresource)
            .field("layout", &self.layout)
            .finish_non_exhaustive()
    }
}

impl D3D11Surface {
    /// The texture (usually an array) holding the picture, NV12 or P010.
    pub fn texture(&self) -> &ID3D11Texture2D {
        &self.texture
    }

    /// The array slice of [`texture`](Self::texture) that holds this picture.
    pub fn subresource(&self) -> u32 {
        self.subresource
    }
}

impl GpuSurface for D3D11Surface {
    fn api(&self) -> &'static str {
        "d3d11"
    }

    fn download(&self) -> Result<Vec<Plane>, String> {
        // Locking the sample's buffer makes MF copy the slice into a staging
        // texture and map it; that is exactly a readback.
        read_sample_planes(&self.sample, &self.layout, "media-foundation-d3d11")
            .map_err(|e| e.to_string())
    }

    fn as_any(&self) -> &dyn Any {
        self
    }
}
