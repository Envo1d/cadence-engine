//! Renders into an offscreen texture on a real D3D11 device and checks
//! the pixels. Windows only; skips if the machine has no D3D11 video device.
#![cfg(windows)]

use std::path::PathBuf;

use engine_codec::{DecoderOptions, HardwarePolicy, Registry};
use engine_core::Rational;
use engine_media::MediaType;
use engine_video::{
    Camera, Eye, FrameData, PixelFormat, Plane, Projection, Rotation, StereoLayout, VideoFrame,
    ViewMode,
};
use platform_windows::GpuContext;
use video_renderer::d3d11::{OffscreenTarget, VideoRenderer};

fn gpu() -> Option<(GpuContext, VideoRenderer)> {
    let gpu = match GpuContext::new() {
        Ok(g) => g,
        Err(e) => {
            eprintln!("SKIPPED: no D3D11 device: {e}");
            return None;
        }
    };
    match VideoRenderer::new(&gpu) {
        Ok(r) => Some((gpu, r)),
        Err(e) => {
            eprintln!("SKIPPED: no video processor: {e}");
            None
        }
    }
}

/// A flat NV12 frame of one YCbCr colour.
fn flat(width: u32, height: u32, y: u8, cb: u8, cr: u8) -> VideoFrame {
    let (w, h) = (width as usize, height as usize);
    let uv: Vec<u8> = [cb, cr].repeat(w.div_ceil(2) * h.div_ceil(2));
    VideoFrame {
        pts: Some(0),
        time_base: Rational::NANOSECOND,
        width,
        height,
        format: PixelFormat::Nv12,
        color: Default::default(),
        data: FrameData::Cpu(vec![
            Plane {
                data: vec![y; w * h],
                stride: w,
            },
            Plane {
                data: uv,
                stride: w.div_ceil(2) * 2,
            },
        ]),
    }
}

/// (B, G, R) at pixel (x, y).
fn px(bgra: &[u8], width: u32, x: u32, y: u32) -> (u8, u8, u8) {
    let i = ((y * width + x) * 4) as usize;
    (bgra[i], bgra[i + 1], bgra[i + 2])
}

fn near(a: (u8, u8, u8), b: (u8, u8, u8), tol: u8) -> bool {
    a.0.abs_diff(b.0) <= tol && a.1.abs_diff(b.1) <= tol && a.2.abs_diff(b.2) <= tol
}

fn render(
    r: &mut VideoRenderer,
    gpu: &GpuContext,
    frame: Option<&VideoFrame>,
    size: (u32, u32),
) -> Vec<u8> {
    let target = OffscreenTarget::new(gpu, size.0, size.1).unwrap_or_else(|e| panic!("{e}"));
    r.draw(frame, target.texture())
        .unwrap_or_else(|e| panic!("draw: {e}"));
    target.read_bgra().unwrap_or_else(|e| panic!("read: {e}"))
}

#[test]
fn studio_range_white_black_and_red() {
    let Some((gpu, mut r)) = gpu() else { return };
    // Studio range: Y 235 is white, Y 16 black.
    let white = render(&mut r, &gpu, Some(&flat(64, 48, 235, 128, 128)), (64, 48));
    assert!(
        near(px(&white, 64, 32, 24), (255, 255, 255), 3),
        "{:?}",
        px(&white, 64, 32, 24)
    );
    let black = render(&mut r, &gpu, Some(&flat(64, 48, 16, 128, 128)), (64, 48));
    assert!(
        near(px(&black, 64, 32, 24), (0, 0, 0), 3),
        "{:?}",
        px(&black, 64, 32, 24)
    );
    // BT.601 red (small frame -> 601): Y 81, Cb 90, Cr 240.
    let red = render(&mut r, &gpu, Some(&flat(64, 48, 81, 90, 240)), (64, 48));
    let p = px(&red, 64, 32, 24);
    assert!(
        p.2 > 230 && p.1 < 30 && p.0 < 30,
        "red came out as BGR {p:?}"
    );
}

#[test]
fn pillarbox_and_scaling() {
    let Some((gpu, mut r)) = gpu() else { return };
    // 4:3 white picture in a 2:1 target: 128x64 -> picture 85 px wide, centred.
    let out = render(&mut r, &gpu, Some(&flat(64, 48, 235, 128, 128)), (128, 64));
    assert!(near(px(&out, 128, 5, 32), (0, 0, 0), 2), "left bar");
    assert!(near(px(&out, 128, 122, 32), (0, 0, 0), 2), "right bar");
    assert!(near(px(&out, 128, 64, 32), (255, 255, 255), 3), "picture");
    assert!(
        near(px(&out, 128, 64, 1), (255, 255, 255), 3),
        "full height"
    );
}

#[test]
fn no_frame_fills_background_and_odd_sizes_upload() {
    let Some((gpu, mut r)) = gpu() else { return };
    r.set_background([0.0, 0.0, 1.0]);
    let out = render(&mut r, &gpu, None, (32, 32));
    assert!(
        near(px(&out, 32, 16, 16), (255, 0, 0), 2),
        "{:?}",
        px(&out, 32, 16, 16)
    );
    r.set_background([0.0; 3]);
    // Odd size: padded to even internally, still renders.
    let out = render(&mut r, &gpu, Some(&flat(33, 25, 235, 128, 128)), (33, 25));
    assert!(near(px(&out, 33, 16, 12), (255, 255, 255), 3));
}

/// A hardware-decoded frame rendered straight from the decoder texture
/// looks the same as its CPU copy rendered through the upload path.
#[test]
fn gpu_frame_matches_its_cpu_copy() {
    let Some((gpu, mut r)) = gpu() else { return };
    let path = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../tests/fixtures/h264-aac.mp4");
    let mut demuxer = engine_demux::open_file(&path).unwrap_or_else(|e| panic!("{e}"));
    let Some(stream) = demuxer
        .streams()
        .iter()
        .find(|s| s.media_type == MediaType::Video)
        .cloned()
    else {
        panic!("no video stream");
    };
    let mut registry = Registry::new();
    platform_windows::register_with_gpu(&mut registry, &gpu);
    let options = DecoderOptions {
        hardware: HardwarePolicy::Require,
        ..DecoderOptions::default()
    };
    let mut dec = match registry.open_video(&stream, &options) {
        Ok(o) => o.decoder,
        Err(e) => {
            eprintln!("SKIPPED: no hardware H.264 decoder: {e}");
            return;
        }
    };
    let mut frame = None;
    while frame.is_none() {
        let Some(p) = demuxer.read_packet().unwrap_or_else(|e| panic!("{e}")) else {
            let _ = dec.send_eof();
            frame = dec.receive_frame().unwrap_or_else(|e| panic!("{e}"));
            break;
        };
        if p.stream_index == stream.index {
            dec.send_packet(&p).unwrap_or_else(|e| panic!("{e}"));
            frame = dec.receive_frame().unwrap_or_else(|e| panic!("{e}"));
        }
    }
    let Some(frame) = frame else {
        panic!("no frame decoded")
    };
    assert!(frame.is_gpu());
    let cpu = frame.to_cpu().unwrap_or_else(|e| panic!("{e}"));
    let a = render(&mut r, &gpu, Some(&frame), (128, 96));
    let b = render(&mut r, &gpu, Some(&cpu), (128, 96));
    let worst = a
        .iter()
        .zip(&b)
        .map(|(x, y)| x.abs_diff(*y))
        .max()
        .unwrap_or(0);
    assert!(worst <= 2, "GPU and CPU paths differ by up to {worst}");
    // And the picture is not blank.
    assert!(
        a.chunks(4)
            .any(|p| p[0] != a[0] || p[1] != a[1] || p[2] != a[2])
    );
}

/// `flat` as 10-bit P010 (HDR video is 10-bit).
fn flat10(width: u32, height: u32, y: u8, cb: u8, cr: u8) -> VideoFrame {
    let mut f = flat(width, height, y, cb, cr);
    if let FrameData::Cpu(planes) = &mut f.data {
        for p in planes.iter_mut() {
            p.data = p
                .data
                .iter()
                .flat_map(|&v| (u16::from(v) << 8).to_le_bytes())
                .collect();
            p.stride *= 2;
        }
    }
    f.format = PixelFormat::P010;
    f
}

/// HDR10 pictures are tone mapped like the CPU path does it: diffuse
/// levels kept, the peak on SDR white, saturated colours in gamut, and the
/// bars around the picture still the background colour.
#[test]
fn hdr10_is_tone_mapped_like_the_cpu_path() {
    use engine_video::{ColorInfo, TransferFunction, to_bgra};
    let Some((gpu, mut r)) = gpu() else { return };
    let pq = ColorInfo {
        transfer: TransferFunction::Pq,
        ..ColorInfo::default()
    };
    // Grey at 100 cd/m², peak white, BT.2020 red and green.
    for (y, cb, cr) in [
        (127, 128, 128),
        (235, 128, 128),
        (74, 97, 240),
        (152, 70, 38),
    ] {
        let mut frame = flat10(64, 48, y, cb, cr);
        frame.color = pq;
        let gpu_px = px(&render(&mut r, &gpu, Some(&frame), (64, 48)), 64, 32, 24);
        let cpu = to_bgra(&frame, 64, 48).unwrap_or_else(|e| panic!("{e}"));
        let cpu_px = px(&cpu, 64, 32, 24);
        assert!(
            near(gpu_px, cpu_px, 8),
            "YCbCr {y}/{cb}/{cr}: GPU {gpu_px:?}, CPU {cpu_px:?}"
        );
    }
    r.set_background([0.0, 0.0, 0.5]);
    let mut frame = flat10(64, 48, 235, 128, 128);
    frame.color = pq;
    let out = render(&mut r, &gpu, Some(&frame), (128, 64));
    let bar = px(&out, 128, 5, 32);
    assert!(near(bar, (128, 0, 0), 6), "bar {bar:?}");
}

/// On an scRGB target for an HDR display, SDR pictures get the display's
/// SDR white level, HDR pictures keep their light up to the display's
/// peak, and the bars are the background at SDR brightness.
#[test]
fn scrgb_output_for_an_hdr_display() {
    use engine_video::tonemap::pq_to_nits;
    use engine_video::{ColorInfo, TransferFunction};
    use video_renderer::d3d11::HdrOutput;
    let Some((gpu, mut r)) = gpu() else { return };
    let display = HdrOutput {
        peak_nits: 600.0,
        sdr_white_nits: 240.0,
    };
    r.set_hdr_output(Some(display));
    let draw = |r: &mut VideoRenderer, frame: &VideoFrame, size: (u32, u32)| {
        let target =
            OffscreenTarget::new_scrgb(&gpu, size.0, size.1).unwrap_or_else(|e| panic!("{e}"));
        r.draw(Some(frame), target.texture())
            .unwrap_or_else(|e| panic!("draw: {e}"));
        target.read_scrgb().unwrap_or_else(|e| panic!("read: {e}"))
    };
    let near = |got: [f32; 4], nits: [f32; 3]| {
        got.iter()
            .zip(nits)
            .all(|(g, n)| (g * 80.0 - n).abs() <= n.abs() * 0.04 + 1.0)
    };
    // SDR white and mid grey.
    let white = draw(&mut r, &flat(64, 48, 235, 128, 128), (64, 48))[24 * 64 + 32];
    assert!(near(white, [240.0; 3]), "SDR white {white:?}");
    // HDR10: grey near 100 cd/m² passes unchanged; the 10 000 cd/m² code
    // value lands on the display's peak.
    let pq = ColorInfo {
        transfer: TransferFunction::Pq,
        ..ColorInfo::default()
    };
    let mut grey = flat10(64, 48, 127, 128, 128);
    grey.color = pq;
    let nits = pq_to_nits((508.0 - 64.0) / 876.0);
    let got = draw(&mut r, &grey, (64, 48))[24 * 64 + 32];
    assert!(near(got, [nits; 3]), "HDR grey {got:?}, {nits} cd/m²");
    let mut peak = flat10(64, 48, 235, 128, 128);
    peak.color = pq;
    let got = draw(&mut r, &peak, (64, 48))[24 * 64 + 32];
    assert!(near(got, [600.0; 3]), "HDR peak {got:?}");
    // Bars beside the picture.
    r.set_background([0.0, 0.0, 0.5]);
    let out = draw(&mut r, &grey, (128, 64));
    let bar = out[32 * 128 + 5];
    assert!(
        near(bar, [0.0, 0.0, 0.5f32.powf(2.2) * 240.0]),
        "bar {bar:?}"
    );
    // Without the display description the same target stays SDR-encoded.
    r.set_hdr_output(None);
    let got = draw(&mut r, &flat(64, 48, 235, 128, 128), (64, 48))[24 * 64 + 32];
    assert!(near(got, [80.0; 3]), "{got:?}");
}

/// `draw_again` reuses the uploaded picture only for the frame drawn last;
/// `draw` always uploads, even a new frame allocated where the last was.
#[test]
fn draw_again_reuses_only_the_same_frame() {
    let Some((gpu, mut r)) = gpu() else { return };
    let target = OffscreenTarget::new(&gpu, 64, 48).unwrap_or_else(|e| panic!("{e}"));
    let centre = |r: &mut VideoRenderer, frame: &VideoFrame, again: bool| {
        if again {
            r.draw_again(Some(frame), target.texture())
        } else {
            r.draw(Some(frame), target.texture())
        }
        .unwrap_or_else(|e| panic!("draw: {e}"));
        let bgra = target.read_bgra().unwrap_or_else(|e| panic!("read: {e}"));
        px(&bgra, 64, 32, 24)
    };
    let white = flat(64, 48, 235, 128, 128);
    assert!(near(centre(&mut r, &white, false), (255, 255, 255), 3));
    assert!(near(centre(&mut r, &white, true), (255, 255, 255), 3));
    // A different frame passed to draw_again (wrong host) is uploaded.
    let black = flat(64, 48, 16, 128, 128);
    assert!(near(centre(&mut r, &black, true), (0, 0, 0), 3));
    drop(black);
    drop(white);
    // New frames, possibly at the dropped ones' addresses, same pts.
    for (y, rgb) in [
        (235, (255, 255, 255)),
        (16, (0, 0, 0)),
        (235, (255, 255, 255)),
    ] {
        let f = flat(64, 48, y, 128, 128);
        assert!(near(centre(&mut r, &f, false), rgb, 3), "Y {y}");
    }
}

/// An NV12 frame with the luma `y(x, y)`, grey.
fn grey(width: u32, height: u32, y: impl Fn(u32, u32) -> u8) -> VideoFrame {
    let mut frame = flat(width, height, 0, 128, 128);
    if let FrameData::Cpu(planes) = &mut frame.data {
        planes[0].data = (0..height)
            .flat_map(|row| (0..width).map(move |x| (x, row)))
            .map(|(x, row)| y(x, row))
            .collect();
    }
    frame
}

/// One eye of a side-by-side frame, with its own shape, in every rotation.
#[test]
fn side_by_side_shows_one_eye() {
    let Some((gpu, mut r)) = gpu() else { return };
    let mut view = ViewMode::new(Projection::Flat, StereoLayout::SideBySide);
    // Upright 128x32, left eye white, right eye black; stored turned.
    let stored = [
        (
            Rotation::None,
            grey(128, 32, |x, _| if x < 64 { 235 } else { 16 }),
        ),
        (
            Rotation::Cw90,
            grey(32, 128, |_, y| if y >= 64 { 235 } else { 16 }),
        ),
        (
            Rotation::Cw180,
            grey(128, 32, |x, _| if x >= 64 { 235 } else { 16 }),
        ),
        (
            Rotation::Cw270,
            grey(32, 128, |_, y| if y < 64 { 235 } else { 16 }),
        ),
    ];
    r.set_background([0.0, 0.0, 1.0]);
    for (rotation, frame) in &stored {
        r.set_rotation(*rotation);
        for (eye, level) in [(Eye::Left, 255), (Eye::Right, 0)] {
            view.eye = eye;
            r.set_view(view);
            let out = render(&mut r, &gpu, Some(frame), (64, 64));
            // 2:1 in a square: bars above and below, the eye edge to edge.
            for (x, y, want) in [
                (32, 4, (255, 0, 0)),
                (32, 60, (255, 0, 0)),
                (4, 32, (level, level, level)),
                (32, 32, (level, level, level)),
                (59, 32, (level, level, level)),
            ] {
                let got = px(&out, 64, x, y);
                assert!(near(got, want, 4), "{rotation:?} {eye:?} {x},{y}: {got:?}");
            }
        }
    }
}

/// The VR shader sees what `Rays::source` says, and moving the camera with
/// `draw_again` gives the same picture as drawing anew.
#[test]
fn vr_view_matches_the_mapping() {
    let Some((gpu, mut r)) = gpu() else { return };
    // Smooth, so that filtering does not matter: brighter to the right and
    // down within each eye. The right eye is the left one mirrored.
    let level = |x: u32, y: u32| 16.0 + x as f32 * 0.5 + y as f32 * 0.3;
    let frame = grey(512, 256, |x, y| {
        let x = if x < 256 { x } else { 511 - x };
        level(x, y) as u8
    });
    let size = (160u32, 90u32);
    for projection in [
        Projection::HalfEquirectangular,
        Projection::Equirectangular,
        Projection::Fisheye { fov: 190.0 },
    ] {
        for (yaw, pitch, roll, fov) in [
            (0.0, 0.0, 0.0, 90.0),
            (40.0, -30.0, 10.0, 60.0),
            (-60.0, 80.0, 0.0, 120.0),
        ] {
            for eye in [Eye::Left, Eye::Right] {
                let view = ViewMode {
                    projection,
                    layout: StereoLayout::SideBySide,
                    eye,
                    camera: Camera {
                        yaw,
                        pitch,
                        roll,
                        fov,
                    },
                };
                r.set_view(view);
                let out = render(&mut r, &gpu, Some(&frame), size);
                let Some(rays) = view.rays(size.0 as f32 / size.1 as f32) else {
                    panic!("no rays");
                };
                for (x, y) in [(80, 45), (5, 5), (150, 10), (20, 80), (140, 70), (100, 30)] {
                    let source = rays.source(
                        (x as f32 + 0.5) / 160.0 * 2.0 - 1.0,
                        (y as f32 + 0.5) / 90.0 * 2.0 - 1.0,
                    );
                    let got = px(&out, size.0, x, y);
                    let want = match source {
                        // The seam of a 360° picture is a hard edge here.
                        Some((u, v))
                            if !(0.03..0.97).contains(&u) || !(0.03..0.97).contains(&v) =>
                        {
                            continue;
                        }
                        Some((u, v)) => {
                            let u = if eye == Eye::Left { u } else { 1.0 - u };
                            let y = 16.0 + (u * 256.0 - 0.5) * 0.5 + (v * 256.0 - 0.5) * 0.3;
                            ((y - 16.0) * 255.0 / 219.0).clamp(0.0, 255.0) as u8
                        }
                        None => 0,
                    };
                    assert!(
                        near(got, (want, want, want), 5),
                        "{view:?} at {x},{y}: {got:?}, expected {want}"
                    );
                }

                // The same frame again, from another camera.
                let moved = ViewMode {
                    camera: view.camera.turned(15.0, 5.0),
                    ..view
                };
                r.set_view(moved);
                let fresh = render(&mut r, &gpu, Some(&frame), size);
                r.set_view(view);
                render(&mut r, &gpu, Some(&frame), size);
                r.set_view(moved);
                let target =
                    OffscreenTarget::new(&gpu, size.0, size.1).unwrap_or_else(|e| panic!("{e}"));
                r.draw_again(Some(&frame), target.texture())
                    .unwrap_or_else(|e| panic!("{e}"));
                assert_eq!(target.read_bgra().ok(), Some(fresh));
            }
        }
    }
    // Another frame in the same texture replaces the picture.
    r.draw_again(
        Some(&flat(512, 256, 235, 128, 128)),
        OffscreenTarget::new(&gpu, 8, 8)
            .unwrap_or_else(|e| panic!("{e}"))
            .texture(),
    )
    .unwrap_or_else(|e| panic!("{e}"));
    r.set_view(ViewMode::new(
        Projection::HalfEquirectangular,
        StereoLayout::SideBySide,
    ));
    let out = render(&mut r, &gpu, Some(&flat(512, 256, 235, 128, 128)), (64, 64));
    assert!(near(px(&out, 64, 32, 32), (255, 255, 255), 3));
}
