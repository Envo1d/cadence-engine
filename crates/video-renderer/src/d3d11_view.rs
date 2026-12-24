//! The VR pass of the D3D11 renderer: what a virtual camera sees of an
//! equirectangular or fisheye picture (`engine_video::view`).
//!
//! The renderer first draws the shown eye's picture, upright and in the
//! target's colours, into [`ViewPass::picture`]. This pass then looks into
//! it with a pixel shader. The picture has mipmaps and is sampled
//! anisotropically: a small view of an 8K picture, or the stretched area
//! near the poles, would alias otherwise.

use engine_video::view::{HLSL_VIEW, Rays};
use windows::Win32::Graphics::Direct3D::D3D_PRIMITIVE_TOPOLOGY_TRIANGLELIST;
use windows::Win32::Graphics::Direct3D11::{
    D3D11_BIND_CONSTANT_BUFFER, D3D11_BIND_RENDER_TARGET, D3D11_BIND_SHADER_RESOURCE,
    D3D11_BUFFER_DESC, D3D11_COMPARISON_NEVER, D3D11_FILTER_ANISOTROPIC, D3D11_FLOAT32_MAX,
    D3D11_RESOURCE_MISC_GENERATE_MIPS, D3D11_SAMPLER_DESC, D3D11_TEXTURE_ADDRESS_CLAMP,
    D3D11_TEXTURE_ADDRESS_WRAP, D3D11_TEXTURE2D_DESC, D3D11_USAGE_DEFAULT, D3D11_VIEWPORT,
    ID3D11Buffer, ID3D11Device, ID3D11DeviceContext, ID3D11PixelShader, ID3D11RenderTargetView,
    ID3D11SamplerState, ID3D11ShaderResourceView, ID3D11Texture2D, ID3D11VertexShader,
};
use windows::Win32::Graphics::Dxgi::Common::{DXGI_FORMAT, DXGI_SAMPLE_DESC};
use windows::core::s;

use crate::RenderError;
use crate::d3d11_hdr::{VERTEX_SHADER, api, blob_bytes, compile};

type Result<T> = std::result::Result<T, RenderError>;

const PIXEL_SHADER_MAIN: &str = r"
Texture2D<float4> picture : register(t0);
SamplerState filtered : register(s0);

cbuffer Params : register(b0) {
    // Rays::to_array.
    float4 p0;
    float4 p1;
    float4 p2;
    float4 p3;
    // xy: size of the view in pixels.
    float4 view;
};

float4 main(float4 pos : SV_Position) : SV_Target {
    bool visible;
    float2 uv = view_source(pos.xy / view.xy * 2.0 - 1.0, p0, p1, p2, p3, visible);
    float2 dx = ddx(uv);
    float2 dy = ddy(uv);
    // Across the seam of a 360 degree picture u jumps by 1; the way there
    // is short.
    dx.x -= round(dx.x);
    dy.x -= round(dy.x);
    float3 colour = picture.SampleGrad(filtered, uv, dx, dy).rgb;
    return float4(visible ? colour : 0.0, 1.0);
}
";

/// The eye's picture the pass looks into.
struct Picture {
    texture: ID3D11Texture2D,
    view: ID3D11ShaderResourceView,
    size: (u32, u32),
    format: DXGI_FORMAT,
}

pub(crate) struct ViewPass {
    device: ID3D11Device,
    context: ID3D11DeviceContext,
    vertex: ID3D11VertexShader,
    pixel: ID3D11PixelShader,
    constants: ID3D11Buffer,
    /// For pictures whose left and right edges meet, and for others.
    wrap: ID3D11SamplerState,
    clamp: ID3D11SamplerState,
    picture: Option<Picture>,
    target: Option<(ID3D11Texture2D, ID3D11RenderTargetView)>,
}

impl ViewPass {
    pub(crate) fn new(device: &ID3D11Device, context: &ID3D11DeviceContext) -> Result<Self> {
        let vs = compile(VERTEX_SHADER, s!("vs_4_0"))?;
        let ps = compile(&format!("{HLSL_VIEW}{PIXEL_SHADER_MAIN}"), s!("ps_4_0"))?;
        let (mut vertex, mut pixel, mut constants) = (None, None, None);
        let (mut wrap, mut clamp) = (None, None);
        let desc = D3D11_BUFFER_DESC {
            ByteWidth: 80,
            Usage: D3D11_USAGE_DEFAULT,
            BindFlags: D3D11_BIND_CONSTANT_BUFFER.0 as u32,
            ..Default::default()
        };
        let sampler = |address_u| D3D11_SAMPLER_DESC {
            Filter: D3D11_FILTER_ANISOTROPIC,
            AddressU: address_u,
            AddressV: D3D11_TEXTURE_ADDRESS_CLAMP,
            AddressW: D3D11_TEXTURE_ADDRESS_CLAMP,
            MaxAnisotropy: 8,
            ComparisonFunc: D3D11_COMPARISON_NEVER,
            MaxLOD: D3D11_FLOAT32_MAX,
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
            device
                .CreateSamplerState(&sampler(D3D11_TEXTURE_ADDRESS_WRAP), Some(&mut wrap))
                .map_err(api("CreateSamplerState"))?;
            device
                .CreateSamplerState(&sampler(D3D11_TEXTURE_ADDRESS_CLAMP), Some(&mut clamp))
                .map_err(api("CreateSamplerState"))?;
        }
        let missing = || RenderError::Api("VR pass: creation returned nothing".into());
        Ok(Self {
            device: device.clone(),
            context: context.clone(),
            vertex: vertex.ok_or_else(missing)?,
            pixel: pixel.ok_or_else(missing)?,
            constants: constants.ok_or_else(missing)?,
            wrap: wrap.ok_or_else(missing)?,
            clamp: clamp.ok_or_else(missing)?,
            picture: None,
            target: None,
        })
    }

    /// The texture to draw the eye's picture into before [`run`](Self::run);
    /// the flag says that it is new and holds nothing yet.
    pub(crate) fn picture(
        &mut self,
        size: (u32, u32),
        format: DXGI_FORMAT,
    ) -> Result<(ID3D11Texture2D, bool)> {
        if let Some(p) = &self.picture
            && p.size == size
            && p.format == format
        {
            return Ok((p.texture.clone(), false));
        }
        self.picture = None;
        let desc = D3D11_TEXTURE2D_DESC {
            Width: size.0,
            Height: size.1,
            // The whole chain.
            MipLevels: 0,
            ArraySize: 1,
            Format: format,
            SampleDesc: DXGI_SAMPLE_DESC {
                Count: 1,
                Quality: 0,
            },
            Usage: D3D11_USAGE_DEFAULT,
            BindFlags: (D3D11_BIND_RENDER_TARGET.0 | D3D11_BIND_SHADER_RESOURCE.0) as u32,
            CPUAccessFlags: 0,
            MiscFlags: D3D11_RESOURCE_MISC_GENERATE_MIPS.0 as u32,
        };
        let (mut texture, mut view) = (None, None);
        // SAFETY: descriptor and out-parameters are locals; no initial data.
        unsafe {
            self.device
                .CreateTexture2D(&desc, None, Some(&mut texture))
                .map_err(api("CreateTexture2D"))?;
            let t = texture
                .as_ref()
                .ok_or_else(|| RenderError::Api("no VR picture texture".into()))?;
            self.device
                .CreateShaderResourceView(t, None, Some(&mut view))
                .map_err(api("CreateShaderResourceView"))?;
        }
        let (Some(texture), Some(view)) = (texture, view) else {
            return Err(RenderError::Api("no VR picture view".into()));
        };
        self.picture = Some(Picture {
            texture: texture.clone(),
            view,
            size,
            format,
        });
        Ok((texture, true))
    }

    /// Updates the mipmaps after the picture was drawn.
    pub(crate) fn picture_drawn(&self) {
        if let Some(p) = &self.picture {
            // SAFETY: a live view of a texture made for mipmap generation.
            unsafe { self.context.GenerateMips(&p.view) };
        }
    }

    /// Fills `target` (`size` pixels) with what `rays` see of the picture.
    /// Leaves no views bound.
    pub(crate) fn run(
        &mut self,
        rays: &Rays,
        target: &ID3D11Texture2D,
        size: (u32, u32),
    ) -> Result<()> {
        let Some(source) = self.picture.as_ref().map(|p| p.view.clone()) else {
            return Err(RenderError::Api("VR pass: no picture".into()));
        };
        let rtv = self.target_view(target)?;
        let (width, height) = (size.0 as f32, size.1 as f32);
        let mut constants = [0.0f32; 20];
        constants[..16].copy_from_slice(&rays.to_array());
        constants[16..18].copy_from_slice(&[width, height]);
        let viewport = D3D11_VIEWPORT {
            TopLeftX: 0.0,
            TopLeftY: 0.0,
            Width: width,
            Height: height,
            MinDepth: 0.0,
            MaxDepth: 1.0,
        };
        let sampler = if rays.wraps() {
            &self.wrap
        } else {
            &self.clamp
        };
        let c = &self.context;
        // SAFETY: every object belongs to this device; `constants` is an
        // 80-byte local matching the buffer; the views are unbound again
        // before returning so the host's later use of them is not blocked.
        unsafe {
            c.UpdateSubresource(&self.constants, 0, None, constants.as_ptr().cast(), 0, 0);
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
            c.PSSetSamplers(0, Some(&[Some(sampler.clone())]));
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
