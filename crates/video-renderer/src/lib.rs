//! Video presentation for `cadence-engine`.
//!
//! The renderer turns a decoded `VideoFrame` (YUV, on the GPU or in system
//! memory) into RGB pixels on a render target: a window's swap chain or a
//! texture the application composites itself (e.g. a UI framework).
//!
//! Today there is one backend, **Direct3D 11** on Windows
//! ([`d3d11`]). It uses the GPU's fixed-function *video processor*
//! (`ID3D11VideoProcessor`), the same hardware block media players use for
//! colour conversion and scaling, so a hardware-decoded frame goes from the
//! decoder's texture to the screen without leaving the GPU.
//!
//! The platform-independent part, letterboxing ([`fit_rect`]) and output
//! sizing ([`output_size`]), lives here and is tested on every OS. Colours
//! follow each frame's `ColorInfo`; HDR10 and HLG pictures are tone mapped
//! to SDR with the curve of `engine_video::tonemap`, in a shader pass after
//! the video processor (ADR 0016), or shown as HDR in an scRGB swap chain
//! on an HDR display (ADR 0019). A `ViewMode` shows one eye of a stereo
//! picture, and VR pictures through a virtual camera (ADR 0032).

pub use engine_video::{Camera, ColorMatrix, Eye, Projection, StereoLayout, ViewMode};

#[cfg(windows)]
#[allow(unsafe_code)]
pub mod d3d11;
#[cfg(windows)]
#[allow(unsafe_code)]
mod d3d11_hdr;
#[cfg(windows)]
#[allow(unsafe_code)]
mod d3d11_view;

/// A pixel rectangle, `left`/`top` inclusive, `right`/`bottom` exclusive.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Rect {
    pub left: u32,
    pub top: u32,
    pub right: u32,
    pub bottom: u32,
}

impl Rect {
    pub fn width(&self) -> u32 {
        self.right - self.left
    }
    pub fn height(&self) -> u32 {
        self.bottom - self.top
    }
}

/// The largest rectangle with the picture's aspect ratio that fits centred
/// in a `target` of the given size (letterbox or pillarbox bars around it).
///
/// `aspect` is width / height of the *displayed* picture. It differs from
/// the frame's pixel size for anamorphic video (non-square pixels).
/// Returns `None` if either size is zero or the aspect is not positive.
pub fn fit_rect(aspect: f64, target: (u32, u32)) -> Option<Rect> {
    let (tw, th) = target;
    if tw == 0 || th == 0 || !(aspect.is_finite() && aspect > 0.0) {
        return None;
    }
    let (w, h) = if f64::from(tw) / f64::from(th) > aspect {
        // Target is wider: full height, bars left and right.
        (((f64::from(th) * aspect).round() as u32).clamp(1, tw), th)
    } else {
        (tw, ((f64::from(tw) / aspect).round() as u32).clamp(1, th))
    };
    let left = (tw - w) / 2;
    let top = (th - h) / 2;
    Some(Rect {
        left,
        top,
        right: left + w,
        bottom: top + h,
    })
}

/// Pixel size to convert a picture to for display in a `max` box: the
/// largest size with the display `aspect` that fits in `max`, but never
/// larger than the picture's native display size (`native` pixels, widened
/// or narrowed to `aspect` for anamorphic video). Upscaling is left to
/// whoever draws the result. `None` if any input is degenerate.
pub fn output_size(aspect: f64, native: (u32, u32), max: (u32, u32)) -> Option<(u32, u32)> {
    if native.0 == 0 || native.1 == 0 {
        return None;
    }
    let fitted = fit_rect(aspect, max)?;
    let native_w = ((f64::from(native.1) * aspect).round() as u32).max(1);
    if fitted.width() > native_w || fitted.height() > native.1 {
        // Native display size: keep the height, stretch the width.
        return Some((native_w, native.1));
    }
    Some((fitted.width(), fitted.height()))
}

/// Errors from a renderer.
#[derive(Debug, thiserror::Error)]
pub enum RenderError {
    /// A call into the graphics API failed.
    #[error("graphics API error: {0}")]
    Api(String),
    /// The window handle is not one this backend can draw into.
    #[error("unsupported window handle: {0}")]
    Window(String),
    /// The frame could not be read (e.g. a GPU readback failed) or has a
    /// layout the renderer does not accept.
    #[error("bad frame: {0}")]
    Frame(String),
}

#[cfg(windows)]
impl From<windows::core::Error> for RenderError {
    fn from(e: windows::core::Error) -> Self {
        Self::Api(e.to_string())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn r(left: u32, top: u32, right: u32, bottom: u32) -> Rect {
        Rect {
            left,
            top,
            right,
            bottom,
        }
    }

    #[test]
    fn same_aspect_fills_the_target() {
        assert_eq!(
            fit_rect(16.0 / 9.0, (1920, 1080)),
            Some(r(0, 0, 1920, 1080))
        );
    }

    #[test]
    fn wide_target_gets_pillarbox() {
        // 4:3 picture in a 16:9 window: 1440 wide, 240 px bars each side.
        assert_eq!(
            fit_rect(4.0 / 3.0, (1920, 1080)),
            Some(r(240, 0, 1680, 1080))
        );
    }

    #[test]
    fn tall_target_gets_letterbox() {
        // 16:9 in a square: 1000 x 563, bars top and bottom.
        let rect = fit_rect(16.0 / 9.0, (1000, 1000));
        assert_eq!(rect, Some(r(0, 218, 1000, 781)));
        assert!(rect.is_some_and(|x| x.width() == 1000 && x.height() == 563));
    }

    #[test]
    fn degenerate_inputs() {
        assert_eq!(fit_rect(1.0, (0, 10)), None);
        assert_eq!(fit_rect(0.0, (10, 10)), None);
        assert_eq!(fit_rect(f64::NAN, (10, 10)), None);
        // Extreme aspect still yields at least one pixel.
        assert_eq!(fit_rect(1e9, (100, 100)), Some(r(0, 49, 100, 50)));
    }

    #[test]
    fn output_size_downscales_but_never_upscales() {
        // 1080p into a 960x540 box: fits exactly.
        assert_eq!(
            output_size(16.0 / 9.0, (1920, 1080), (960, 540)),
            Some((960, 540))
        );
        // Into a 4K box: stays at native size.
        assert_eq!(
            output_size(16.0 / 9.0, (1920, 1080), (3840, 2160)),
            Some((1920, 1080))
        );
        // Tall box: width-limited.
        assert_eq!(
            output_size(16.0 / 9.0, (1920, 1080), (800, 2000)),
            Some((800, 450))
        );
        // Anamorphic 720x576 shown at 16:9: native display width 1024.
        assert_eq!(
            output_size(16.0 / 9.0, (720, 576), (4000, 4000)),
            Some((1024, 576))
        );
        assert_eq!(output_size(1.0, (0, 10), (10, 10)), None);
        assert_eq!(output_size(1.0, (10, 10), (0, 10)), None);
    }
}
