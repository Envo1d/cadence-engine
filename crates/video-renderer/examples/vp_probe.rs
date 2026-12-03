//! Diagnostic: tries the D3D11 video processor step by step and prints
//! which call fails. `cargo run -p video-renderer --example vp_probe`
#![allow(unsafe_code)]

#[cfg(not(windows))]
fn main() {
    eprintln!("Windows only");
}

#[cfg(windows)]
fn main() {
    if let Err(e) = probe::run() {
        eprintln!("probe stopped: {e}");
    }
}

#[cfg(windows)]
mod probe {
    use platform_windows::GpuContext;
    use windows::Win32::Foundation::RECT;
    use windows::Win32::Graphics::Direct3D11::*;
    use windows::Win32::Graphics::Dxgi::Common::*;
    use windows::core::{Interface, Result};

    const W: u32 = 64;
    const H: u32 = 48;

    fn texture(
        dev: &ID3D11Device,
        format: DXGI_FORMAT,
        bind: u32,
        init: Option<&[u8]>,
        pitch: u32,
    ) -> Result<ID3D11Texture2D> {
        let desc = D3D11_TEXTURE2D_DESC {
            Width: W,
            Height: H,
            MipLevels: 1,
            ArraySize: 1,
            Format: format,
            SampleDesc: DXGI_SAMPLE_DESC {
                Count: 1,
                Quality: 0,
            },
            Usage: D3D11_USAGE_DEFAULT,
            BindFlags: bind,
            CPUAccessFlags: 0,
            MiscFlags: 0,
        };
        let data = init.map(|d| D3D11_SUBRESOURCE_DATA {
            pSysMem: d.as_ptr().cast(),
            SysMemPitch: pitch,
            SysMemSlicePitch: 0,
        });
        let mut t = None;
        // SAFETY: locals outlive the call; `d` outlives `data`.
        unsafe { dev.CreateTexture2D(&desc, data.as_ref().map(|d| d as *const _), Some(&mut t))? };
        t.ok_or_else(|| windows::core::Error::from(windows::Win32::Foundation::E_POINTER))
    }

    pub(crate) fn run() -> Result<()> {
        let gpu = GpuContext::new()?;
        let dev = gpu.device().clone();
        // SAFETY: COM calls on owned objects with local arguments throughout.
        unsafe {
            let ctx = dev.GetImmediateContext()?;
            let vdev: ID3D11VideoDevice = dev.cast()?;
            let vctx: ID3D11VideoContext = ctx.cast()?;
            let fl = dev.GetFeatureLevel();
            println!("feature level {:#x}", fl.0);

            let desc = D3D11_VIDEO_PROCESSOR_CONTENT_DESC {
                InputFrameFormat: D3D11_VIDEO_FRAME_FORMAT_PROGRESSIVE,
                InputFrameRate: DXGI_RATIONAL {
                    Numerator: 60,
                    Denominator: 1,
                },
                InputWidth: W,
                InputHeight: H,
                OutputFrameRate: DXGI_RATIONAL {
                    Numerator: 60,
                    Denominator: 1,
                },
                OutputWidth: W,
                OutputHeight: H,
                Usage: D3D11_VIDEO_USAGE_PLAYBACK_NORMAL,
            };
            let en = vdev.CreateVideoProcessorEnumerator(&desc);
            println!(
                "CreateVideoProcessorEnumerator: {:?}",
                en.as_ref().map(|_| ())
            );
            let en = en?;
            for (name, f) in [
                ("NV12", DXGI_FORMAT_NV12),
                ("BGRA", DXGI_FORMAT_B8G8R8A8_UNORM),
            ] {
                println!(
                    "CheckVideoProcessorFormat {name}: {:?}",
                    en.CheckVideoProcessorFormat(f)
                );
            }

            let mut nv12 = vec![235u8; (W * H) as usize];
            nv12.extend(std::iter::repeat_n(128u8, (W * H / 2) as usize));
            let target = texture(
                &dev,
                DXGI_FORMAT_B8G8R8A8_UNORM,
                (D3D11_BIND_RENDER_TARGET.0 | D3D11_BIND_SHADER_RESOURCE.0) as u32,
                None,
                0,
            )?;
            let target_rt_only = texture(
                &dev,
                DXGI_FORMAT_B8G8R8A8_UNORM,
                D3D11_BIND_RENDER_TARGET.0 as u32,
                None,
                0,
            )?;

            let in_desc = D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC {
                FourCC: 0,
                ViewDimension: D3D11_VPIV_DIMENSION_TEXTURE2D,
                Anonymous: D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC_0 {
                    Texture2D: D3D11_TEX2D_VPIV {
                        MipSlice: 0,
                        ArraySlice: 0,
                    },
                },
            };
            let out_desc = D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC {
                ViewDimension: D3D11_VPOV_DIMENSION_TEXTURE2D,
                Anonymous: D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC_0 {
                    Texture2D: D3D11_TEX2D_VPOV { MipSlice: 0 },
                },
            };

            for (bind_name, bind) in [
                ("SHADER_RESOURCE", D3D11_BIND_SHADER_RESOURCE.0 as u32),
                ("DECODER", D3D11_BIND_DECODER.0 as u32),
                ("none", 0),
            ] {
                let input = match texture(&dev, DXGI_FORMAT_NV12, bind, Some(&nv12), W) {
                    Ok(t) => t,
                    Err(e) => {
                        println!("input texture bind={bind_name}: create failed {e}");
                        continue;
                    }
                };
                for (tname, tgt) in [("RT|SRV", &target), ("RT", &target_rt_only)] {
                    let mut iv = None;
                    let r =
                        vdev.CreateVideoProcessorInputView(&input, &en, &in_desc, Some(&mut iv));
                    println!("[in {bind_name}, out {tname}] CreateVideoProcessorInputView: {r:?}");
                    let mut ov = None;
                    let r2 =
                        vdev.CreateVideoProcessorOutputView(tgt, &en, &out_desc, Some(&mut ov));
                    println!(
                        "[in {bind_name}, out {tname}] CreateVideoProcessorOutputView: {r2:?}"
                    );
                    let (Some(iv), Some(ov)) = (iv, ov) else {
                        continue;
                    };
                    for variant in 0..7 {
                        let vp = vdev.CreateVideoProcessor(&en, 0)?;
                        let full = RECT {
                            left: 0,
                            top: 0,
                            right: W as i32,
                            bottom: H as i32,
                        };
                        if variant >= 1 {
                            vctx.VideoProcessorSetStreamFrameFormat(
                                &vp,
                                0,
                                D3D11_VIDEO_FRAME_FORMAT_PROGRESSIVE,
                            );
                        }
                        if variant >= 2 {
                            vctx.VideoProcessorSetStreamSourceRect(&vp, 0, true, Some(&full));
                            vctx.VideoProcessorSetStreamDestRect(&vp, 0, true, Some(&full));
                        }
                        if variant >= 3 {
                            vctx.VideoProcessorSetOutputTargetRect(&vp, true, Some(&full));
                        }
                        if variant >= 4 {
                            let cs = D3D11_VIDEO_PROCESSOR_COLOR_SPACE { _bitfield: 1 << 4 };
                            vctx.VideoProcessorSetStreamColorSpace(&vp, 0, &cs);
                            let ocs = D3D11_VIDEO_PROCESSOR_COLOR_SPACE { _bitfield: 0 };
                            vctx.VideoProcessorSetOutputColorSpace(&vp, &ocs);
                        }
                        if variant >= 5 {
                            let bg = D3D11_VIDEO_COLOR {
                                Anonymous: D3D11_VIDEO_COLOR_0 {
                                    RGBA: D3D11_VIDEO_COLOR_RGBA {
                                        R: 0.0,
                                        G: 0.0,
                                        B: 0.0,
                                        A: 1.0,
                                    },
                                },
                            };
                            vctx.VideoProcessorSetOutputBackgroundColor(&vp, false, &bg);
                        }
                        if variant >= 6 {
                            vctx.VideoProcessorSetStreamAutoProcessingMode(&vp, 0, false);
                        }
                        let stream = D3D11_VIDEO_PROCESSOR_STREAM {
                            Enable: true.into(),
                            pInputSurface: std::mem::ManuallyDrop::new(Some(iv.clone())),
                            ..Default::default()
                        };
                        let streams = [stream];
                        let r = vctx.VideoProcessorBlt(&vp, &ov, 0, &streams);
                        let [mut s] = streams;
                        std::mem::ManuallyDrop::drop(&mut s.pInputSurface);
                        println!("[in {bind_name}, out {tname}] Blt variant {variant}: {r:?}");
                    }
                }
            }
        }
        Ok(())
    }
}
