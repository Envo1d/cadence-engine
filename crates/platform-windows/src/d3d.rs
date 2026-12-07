//! The shared D3D11 device and GPU-resident decoded frames.
//!
//! Zero-copy playback needs the decoder and the renderer to use **the same**
//! D3D11 device: a texture belongs to the device that created it. A
//! [`GpuContext`] is that device plus the Media Foundation device manager
//! the decoder needs to use it. The application creates one context, hands
//! it to [`crate::register_with_gpu`] for decoding and to its renderer for
//! presentation. [`GpuContext::shared`] is that one context for the whole
//! process, reused by every open.

use std::any::Any;
use std::sync::{Arc, Mutex, PoisonError};

use engine_video::{GpuSurface, Plane};
use windows::Win32::Foundation::{E_POINTER, HMODULE};
use windows::Win32::Graphics::Direct3D::{
    D3D_DRIVER_TYPE_HARDWARE, D3D_FEATURE_LEVEL_10_0, D3D_FEATURE_LEVEL_10_1,
    D3D_FEATURE_LEVEL_11_0, D3D_FEATURE_LEVEL_11_1,
};
use windows::Win32::Graphics::Direct3D11::{
    D3D11_BIND_DECODER, D3D11_BIND_FLAG, D3D11_CPU_ACCESS_READ, D3D11_CREATE_DEVICE_BGRA_SUPPORT,
    D3D11_CREATE_DEVICE_VIDEO_SUPPORT, D3D11_MAP_READ, D3D11_MAPPED_SUBRESOURCE, D3D11_SDK_VERSION,
    D3D11_TEXTURE2D_DESC, D3D11_USAGE_DEFAULT, D3D11_USAGE_STAGING, D3D11CreateDevice,
    ID3D11Device, ID3D11DeviceContext, ID3D11Multithread, ID3D11Texture2D,
};
use windows::Win32::Graphics::Dxgi::Common::{DXGI_FORMAT, DXGI_SAMPLE_DESC};
use windows::Win32::Graphics::Dxgi::IDXGIAdapter;
use windows::Win32::Media::MediaFoundation::{IMFDXGIDeviceManager, MFCreateDXGIDeviceManager};
use windows::core::Interface;

use crate::mf::{OutputLayout, copy_planes};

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

    /// The process-wide device: created on the first call and handed out
    /// (cloned) to every later caller, so opening a file does not pay for a
    /// new device each time (tens of milliseconds). If the device was lost
    /// (removed or reset: driver update or crash, GPU unplugged), a new one
    /// replaces it; holders of the old one keep it until they drop it,
    /// their decoders fail and fall back as they would anyway.
    ///
    /// The device lives until the process exits.
    pub fn shared() -> windows::core::Result<Self> {
        static SHARED: Mutex<Option<GpuContext>> = Mutex::new(None);
        // Creating under the lock: two first opens at once make one device.
        let mut slot = SHARED.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(ctx) = slot.as_ref()
            && !ctx.is_lost()
        {
            return Ok(ctx.clone());
        }
        let ctx = Self::new()?;
        *slot = Some(ctx.clone());
        Ok(ctx)
    }

    /// `true` once the device is removed or reset
    /// (`DXGI_ERROR_DEVICE_REMOVED`, `DXGI_ERROR_DEVICE_RESET`, ...): every
    /// call on it fails from then on and it must be replaced.
    pub fn is_lost(&self) -> bool {
        // SAFETY: plain query on a valid device.
        unsafe { self.device.GetDeviceRemovedReason() }.is_err()
    }

    pub fn device(&self) -> &ID3D11Device {
        &self.device
    }

    pub(crate) fn manager(&self) -> &IMFDXGIDeviceManager {
        &self.manager
    }
}

/// Free textures a [`TexturePool`] keeps for reuse; more are released.
const MAX_IDLE_TEXTURES: usize = 8;

/// Textures that decoded frames are copied into, recycled as frames drop.
///
/// A hardware decoder decodes into a small pool of its own (the Microsoft
/// H.264 decoder keeps about eight pictures beyond its references and
/// ignores requests for more). If downstream holds that many frames (the
/// player's queue, the picture on screen, a host keeping the last frame),
/// the decoder blocks inside `ProcessOutput` for good. So each frame is
/// copied, on the GPU, into a texture of this pool and the decoder's slice
/// is returned at once. The copy is a few hundredths of a millisecond even
/// at 4K; holding frames now costs video memory instead of a stall.
#[derive(Clone)]
pub(crate) struct TexturePool {
    inner: Arc<PoolInner>,
}

struct PoolInner {
    device: ID3D11Device,
    context: ID3D11DeviceContext,
    /// Idle textures with the (width, height, format) they were made for.
    free: Mutex<Vec<(TextureKey, ID3D11Texture2D)>>,
}

type TextureKey = (u32, u32, DXGI_FORMAT);

// SAFETY: the device is free-threaded and its immediate context is
// multithread-protected (`GpuContext::new`); the free list is behind a mutex.
unsafe impl Send for PoolInner {}
// SAFETY: as above.
unsafe impl Sync for PoolInner {}

impl TexturePool {
    pub(crate) fn new(device: &ID3D11Device) -> windows::core::Result<Self> {
        // SAFETY: plain call on a valid device.
        let context = unsafe { device.GetImmediateContext()? };
        Ok(Self {
            inner: Arc::new(PoolInner {
                device: device.clone(),
                context,
                free: Mutex::new(Vec::new()),
            }),
        })
    }

    /// Copies array slice `slice` of `source` into a pooled texture. The
    /// copy is queued on the device; later GPU work (the renderer, the
    /// decoder reusing the slice) is ordered after it.
    pub(crate) fn copy(
        &self,
        source: &ID3D11Texture2D,
        slice: u32,
    ) -> windows::core::Result<PooledTexture> {
        let mut desc = D3D11_TEXTURE2D_DESC::default();
        // SAFETY: GetDesc writes into the local `desc`.
        unsafe { source.GetDesc(&mut desc) };
        let key = (desc.Width, desc.Height, desc.Format);
        let reused = self.inner.free.lock().ok().and_then(|mut free| {
            let at = free.iter().position(|(k, _)| *k == key)?;
            Some(free.swap_remove(at).1)
        });
        let texture = match reused {
            Some(t) => t,
            None => create_texture(&self.inner.device, key)?,
        };
        // SAFETY: both textures are on this device with the same size and
        // format; `slice` is a subresource of the source (mip 0).
        unsafe {
            self.inner
                .context
                .CopySubresourceRegion(&texture, 0, 0, 0, 0, source, slice, None);
        }
        Ok(PooledTexture {
            texture: Some(texture),
            key,
            pool: self.inner.clone(),
        })
    }
}

/// A single texture of the size and format of a decoder slice, with no bind
/// flags: some drivers (seen on AMD) refuse a video processor input view on
/// a texture bound as a shader resource. DECODER is the fallback for
/// drivers that insist on a binding.
fn create_texture(
    device: &ID3D11Device,
    (width, height, format): TextureKey,
) -> windows::core::Result<ID3D11Texture2D> {
    let mut last = None;
    for bind in [D3D11_BIND_FLAG(0), D3D11_BIND_DECODER] {
        let desc = D3D11_TEXTURE2D_DESC {
            Width: width,
            Height: height,
            MipLevels: 1,
            ArraySize: 1,
            Format: format,
            SampleDesc: DXGI_SAMPLE_DESC {
                Count: 1,
                Quality: 0,
            },
            Usage: D3D11_USAGE_DEFAULT,
            BindFlags: bind.0 as u32,
            CPUAccessFlags: 0,
            MiscFlags: 0,
        };
        let mut texture = None;
        // SAFETY: `desc` and `texture` are locals; no initial data.
        match unsafe { device.CreateTexture2D(&desc, None, Some(&mut texture)) } {
            Ok(()) => {
                if let Some(t) = texture {
                    return Ok(t);
                }
            }
            Err(e) => last = Some(e),
        }
    }
    Err(last.unwrap_or_else(|| windows::core::Error::from(E_POINTER)))
}

/// A texture borrowed from a [`TexturePool`]; goes back to it on drop.
pub(crate) struct PooledTexture {
    /// `None` only while dropping.
    texture: Option<ID3D11Texture2D>,
    key: TextureKey,
    pool: Arc<PoolInner>,
}

impl Drop for PooledTexture {
    fn drop(&mut self) {
        if let (Some(t), Ok(mut free)) = (self.texture.take(), self.pool.free.lock())
            && free.len() < MAX_IDLE_TEXTURES
        {
            free.push((self.key, t));
        }
    }
}

/// A decoded picture on the GPU, in a texture of its own (see
/// [`TexturePool`] for why it is not the decoder's texture).
///
/// The texture may be larger than the picture (decoders align their
/// surfaces); the visible part is the top-left `width` x `height` of the
/// frame. While this value lives, its texture is not reused.
pub struct D3D11Surface {
    pub(crate) texture: PooledTexture,
    pub(crate) layout: OutputLayout,
}

// SAFETY: the surface is immutable after creation and only ever read. The
// texture belongs to a multithread-protected device (`GpuContext::new`).
unsafe impl Send for D3D11Surface {}
// SAFETY: as above; every method takes `&self` and performs reads only.
unsafe impl Sync for D3D11Surface {}

impl std::fmt::Debug for D3D11Surface {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("D3D11Surface")
            .field("size", &(self.texture.key.0, self.texture.key.1))
            .field("layout", &self.layout)
            .finish_non_exhaustive()
    }
}

impl D3D11Surface {
    /// The texture holding the picture, NV12 or P010.
    pub fn texture(&self) -> &ID3D11Texture2D {
        // Present until drop (see `PooledTexture::texture`).
        match &self.texture.texture {
            Some(t) => t,
            None => unreachable!("pooled texture taken before drop"),
        }
    }

    /// The array slice of [`texture`](Self::texture) that holds this
    /// picture: always 0, the texture is not an array.
    pub fn subresource(&self) -> u32 {
        0
    }
}

impl GpuSurface for D3D11Surface {
    fn api(&self) -> &'static str {
        "d3d11"
    }

    fn download(&self) -> Result<Vec<Plane>, String> {
        read_texture(&self.texture.pool, self.texture(), &self.layout).map_err(|e| e.to_string())
    }

    fn as_any(&self) -> &dyn Any {
        self
    }
}

/// Copies an NV12/P010 texture back to system memory through a staging
/// texture, as tightly packed planes of the visible picture.
fn read_texture(
    pool: &PoolInner,
    texture: &ID3D11Texture2D,
    layout: &OutputLayout,
) -> engine_codec::Result<Vec<Plane>> {
    let fail = |m: String| engine_codec::DecodeError::Backend {
        backend: "media-foundation-d3d11",
        message: m,
    };
    let mut desc = D3D11_TEXTURE2D_DESC::default();
    // SAFETY: GetDesc writes into the local `desc`.
    unsafe { texture.GetDesc(&mut desc) };
    desc.Usage = D3D11_USAGE_STAGING;
    desc.BindFlags = 0;
    desc.CPUAccessFlags = D3D11_CPU_ACCESS_READ.0 as u32;
    desc.MiscFlags = 0;
    let mut staging = None;
    // SAFETY: descriptor and out-pointer are locals; no initial data.
    unsafe { pool.device.CreateTexture2D(&desc, None, Some(&mut staging)) }
        .map_err(|e| fail(format!("staging texture: {e}")))?;
    let staging = staging.ok_or_else(|| fail("no staging texture".into()))?;
    let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
    // SAFETY: the staging texture matches the source; it stays mapped while
    // `copy_planes` reads, within the `RowPitch * Height * 3 / 2` bytes a
    // mapped planar 4:2:0 subresource holds (Height is even for these
    // formats).
    unsafe {
        pool.context.CopyResource(&staging, texture);
        pool.context
            .Map(&staging, 0, D3D11_MAP_READ, 0, Some(&mut mapped))
            .map_err(|e| fail(format!("Map: {e}")))?;
        let pitch = mapped.RowPitch as usize;
        let len = pitch * desc.Height as usize * 3 / 2;
        let r = copy_planes(
            mapped.pData.cast::<u8>().cast_const(),
            mapped.RowPitch as i32,
            Some(len),
            layout,
        );
        pool.context.Unmap(&staging, 0);
        r
    }
}
