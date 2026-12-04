//! The HDR-to-SDR pass of the D3D11 renderer.
//!
//! The video processor converts an HDR picture (PQ or HLG, BT.2020) to
//! linear scRGB (`R16G16B16A16_FLOAT`, BT.709 primaries, 1.0 = 80 cd/m²)
//! at its final size, which every driver that supports HDR output can do:
//! it is how Windows composes HDR video on an HDR desktop. This pass then
//! tone maps it into the SDR BGRA target with a pixel shader running the
//! same BT.2390 curve as the CPU path (`engine_video::tonemap`), so the
//! result is the same on every GPU instead of depending on what a driver's
//! video processor does with HDR input.

use engine_video::tonemap::{Eetf, HLSL_TONE_MAP};
use windows::Win32::Graphics::Direct3D::Fxc::{D3DCOMPILE_OPTIMIZATION_LEVEL3, D3DCompile};
use windows::Win32::Graphics::Direct3D::{D3D_PRIMITIVE_TOPOLOGY_TRIANGLELIST, ID3DBlob};
use windows::Win32::Graphics::Direct3D11::{
    D3D11_BIND_CONSTANT_BUFFER, D3D11_BIND_RENDER_TARGET, D3D11_BIND_SHADER_RESOURCE,
    D3D11_BUFFER_DESC, D3D11_TEXTURE2D_DESC, D3D11_USAGE_DEFAULT, D3D11_VIEWPORT, ID3D11Buffer,
    ID3D11Device, ID3D11DeviceContext, ID3D11PixelShader, ID3D11RenderTargetView,
    ID3D11ShaderResourceView, ID3D11Texture2D, ID3D11VertexShader,
};
use windows::Win32::Graphics::Dxgi::Common::{DXGI_FORMAT_R16G16B16A16_FLOAT, DXGI_SAMPLE_DESC};
use windows::core::{PCSTR, s};

use crate::RenderError;

type Result<T> = std::result::Result<T, RenderError>;

/// Format of the intermediate picture.
pub(crate) const INTERMEDIATE_FORMAT: windows::Win32::Graphics::Dxgi::Common::DXGI_FORMAT =
    DXGI_FORMAT_R16G16B16A16_FLOAT;

const VERTEX_SHADER: &str = r"
float4 main(uint id : SV_VertexID) : SV_Position {
    // One triangle covering the viewport.
    float2 uv = float2((id << 1) & 2, id & 2);
    return float4(uv * float2(2.0, -2.0) + float2(-1.0, 1.0), 0.0, 1.0);
}
";

const PIXEL_SHADER_MAIN: &str = r"
Texture2D<float4> scene : register(t0);

cbuffer Params : register(b0) {
    float4 eetf_params;
    // Where the picture is (left, top, right, bottom), in pixels.
    float4 picture;
    // Colour of the bars around it, as given (SDR).
    float4 background;
};

float4 main(float4 pos : SV_Position) : SV_Target {
    if (any(pos.xy < picture.xy) || any(pos.xy >= picture.zw)) {
        return float4(background.rgb, 1.0);
    }
    float3 nits = scene.Load(int3(pos.xy, 0)).rgb * 80.0;
    return float4(tone_map(nits, eetf_params), 1.0);
}
";

struct Intermediate {
    texture: ID3D11Texture2D,
    view: ID3D11ShaderResourceView,
    size: (u32, u32),
}

pub(crate) struct HdrPass {
    device: ID3D11Device,
    context: ID3D11DeviceContext,
    vertex: ID3D11VertexShader,
    pixel: ID3D11PixelShader,
    constants: ID3D11Buffer,
    uploaded: Option<[f32; 12]>,
    intermediate: Option<Intermediate>,
    target: Option<(ID3D11Texture2D, ID3D11RenderTargetView)>,
}

fn api(call: &'static str) -> impl Fn(windows::core::Error) -> RenderError {
    move |e| RenderError::Api(format!("{call}: {e}"))
}

/// The bytes of a blob.
fn blob_bytes(blob: &ID3DBlob) -> &[u8] {
    // SAFETY: the blob owns `GetBufferSize` bytes at `GetBufferPointer`
    // for as long as it lives; the slice borrows the blob.
    unsafe {
        std::slice::from_raw_parts(blob.GetBufferPointer().cast::<u8>(), blob.GetBufferSize())
    }
}

fn compile(source: &str, target: PCSTR) -> Result<ID3DBlob> {
    let mut code = None;
    let mut errors = None;
    // SAFETY: the source pointer and length describe `source`, which
    // outlives the call; the out-parameters are locals.
    let result = unsafe {
        D3DCompile(
            source.as_ptr().cast(),
            source.len(),
            s!("cadence-tonemap"),
            None,
            None,
            s!("main"),
            target,
            D3DCOMPILE_OPTIMIZATION_LEVEL3,
            0,
            &mut code,
            Some(&mut errors),
        )
    };
    match (result, code) {
        (Ok(()), Some(code)) => Ok(code),
        (result, _) => {
            let log = errors
                .as_ref()
                .map(|e| String::from_utf8_lossy(blob_bytes(e)).into_owned())
                .unwrap_or_default();
            let error = result.err().map(|e| e.to_string()).unwrap_or_default();
            Err(RenderError::Api(format!("D3DCompile: {error} {log}")))
        }
    }
}

impl HdrPass {
    pub(crate) fn new(device: &ID3D11Device, context: &ID3D11DeviceContext) -> Result<Self> {
        let vs = compile(VERTEX_SHADER, s!("vs_4_0"))?;
        let ps = compile(&format!("{HLSL_TONE_MAP}{PIXEL_SHADER_MAIN}"), s!("ps_4_0"))?;
        let (mut vertex, mut pixel, mut constants) = (None, None, None);
        let desc = D3D11_BUFFER_DESC {
            ByteWidth: 48,
            Usage: D3D11_USAGE_DEFAULT,
            BindFlags: D3D11_BIND_CONSTANT_BUFFER.0 as u32,
            ..Default::default()
        };
        // SAFETY: the bytecode slices borrow live blobs; descriptors and
        // out-parameters are locals.
        unsafe {
            device
                .CreateVertexShader(blob_bytes(&vs), None, Some(&mut vertex))
                .map_err(api("CreateVertexShader"))?;
            device
                .CreatePixelShader(blob_bytes(&ps), None, Some(&mut pixel))
                .map_err(api("CreatePixelShader"))?;
            device
                .CreateBuffer(&desc, None, Some(&mut constants))
                .map_err(api("CreateBuffer"))?;
        }
        let missing = || RenderError::Api("HDR pass: creation returned nothing".into());
        Ok(Self {
            device: device.clone(),
            context: context.clone(),
            vertex: vertex.ok_or_else(missing)?,
            pixel: pixel.ok_or_else(missing)?,
            constants: constants.ok_or_else(missing)?,
            uploaded: None,
            intermediate: None,
            target: None,
        })
    }

    /// The scRGB texture the video processor renders into, `size` large.
    pub(crate) fn intermediate(&mut self, size: (u32, u32)) -> Result<ID3D11Texture2D> {
        if let Some(i) = &self.intermediate
            && i.size == size
        {
            return Ok(i.texture.clone());
        }
        self.intermediate = None;
        let desc = D3D11_TEXTURE2D_DESC {
            Width: size.0,
            Height: size.1,
            MipLevels: 1,
            ArraySize: 1,
            Format: INTERMEDIATE_FORMAT,
            SampleDesc: DXGI_SAMPLE_DESC {
                Count: 1,
                Quality: 0,
            },
            Usage: D3D11_USAGE_DEFAULT,
            BindFlags: (D3D11_BIND_RENDER_TARGET.0 | D3D11_BIND_SHADER_RESOURCE.0) as u32,
            CPUAccessFlags: 0,
            MiscFlags: 0,
        };
        let (mut texture, mut view) = (None, None);
        // SAFETY: descriptor and out-parameters are locals; no initial data.
        unsafe {
            self.device
                .CreateTexture2D(&desc, None, Some(&mut texture))
                .map_err(api("CreateTexture2D"))?;
            let t = texture
                .as_ref()
                .ok_or_else(|| RenderError::Api("no intermediate texture".into()))?;
            self.device
                .CreateShaderResourceView(t, None, Some(&mut view))
                .map_err(api("CreateShaderResourceView"))?;
        }
        let (Some(texture), Some(view)) = (texture, view) else {
            return Err(RenderError::Api("no intermediate view".into()));
        };
        self.intermediate = Some(Intermediate {
            texture: texture.clone(),
            view,
            size,
        });
        Ok(texture)
    }

    /// Tone maps the intermediate picture into `target` (same size, an
    /// SDR render target), filling the area outside `picture` (left, top,
    /// right, bottom) with `background`. Leaves no views bound.
    pub(crate) fn run(
        &mut self,
        eetf: Eetf,
        picture: [f32; 4],
        background: [f32; 3],
        target: &ID3D11Texture2D,
    ) -> Result<()> {
        let Some(i) = &self.intermediate else {
            return Err(RenderError::Api("HDR pass: no intermediate picture".into()));
        };
        let (size, source) = (i.size, i.view.clone());
        let rtv = self.target_view(target)?;
        let [b0, b1, b2] = background;
        let mut constants = [0.0; 12];
        constants[..4].copy_from_slice(&eetf.to_array());
        constants[4..8].copy_from_slice(&picture);
        constants[8..11].copy_from_slice(&[b0, b1, b2]);
        let viewport = D3D11_VIEWPORT {
            TopLeftX: 0.0,
            TopLeftY: 0.0,
            Width: size.0 as f32,
            Height: size.1 as f32,
            MinDepth: 0.0,
            MaxDepth: 1.0,
        };
        let c = &self.context;
        // SAFETY: every object belongs to this device; `constants` is a
        // 48-byte local matching the buffer; the views are unbound again
        // before returning so the host's later use of them is not blocked.
        unsafe {
            if self.uploaded != Some(constants) {
                c.UpdateSubresource(&self.constants, 0, None, constants.as_ptr().cast(), 0, 0);
                self.uploaded = Some(constants);
            }
            c.OMSetRenderTargets(Some(&[Some(rtv)]), None);
            c.OMSetBlendState(None, None, u32::MAX);
            c.OMSetDepthStencilState(None, 0);
            c.RSSetState(None);
            c.RSSetViewports(Some(&[viewport]));
            c.IASetInputLayout(None);
            c.IASetPrimitiveTopology(D3D_PRIMITIVE_TOPOLOGY_TRIANGLELIST);
            c.VSSetShader(&self.vertex, None);
            c.PSSetShader(&self.pixel, None);
            c.PSSetShaderResources(0, Some(&[Some(source)]));
            c.PSSetConstantBuffers(0, Some(&[Some(self.constants.clone())]));
            c.Draw(3, 0);
            c.PSSetShaderResources(0, Some(&[None]));
            c.OMSetRenderTargets(None, None);
        }
        Ok(())
    }

    fn target_view(&mut self, target: &ID3D11Texture2D) -> Result<ID3D11RenderTargetView> {
        if let Some((t, v)) = &self.target
            && t == target
        {
            return Ok(v.clone());
        }
        let mut view = None;
        // SAFETY: the target is a render-target texture on this device.
        unsafe {
            self.device
                .CreateRenderTargetView(target, None, Some(&mut view))
                .map_err(api("CreateRenderTargetView"))?;
        }
        let view = view.ok_or_else(|| RenderError::Api("no render target view".into()))?;
        self.target = Some((target.clone(), view.clone()));
        Ok(view)
    }

    /// Drops references to the last target (before a swap chain resize).
    pub(crate) fn release_target(&mut self) {
        self.target = None;
    }
}
