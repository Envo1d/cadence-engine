//! A safe wrapper over the small part of rav1d's dav1d-compatible C API that
//! the decoder needs. rav1d exposes only that API (`dav1d_*` functions on
//! raw pointers); everything unsafe in this crate is here.
#![allow(unsafe_code)]

use std::mem::MaybeUninit;
use std::ptr::NonNull;

use engine_core::{
    ColorInfo, ColorPrimaries, ColorRange, ContentLightLevel, MasteringDisplay, MatrixCoefficients,
    TransferFunction,
};
use rav1d::Dav1dResult;
use rav1d::include::dav1d::data::Dav1dData;
use rav1d::include::dav1d::dav1d::{Dav1dContext, Dav1dLogger, Dav1dSettings};
use rav1d::include::dav1d::headers::{
    DAV1D_PIXEL_LAYOUT_I400, DAV1D_PIXEL_LAYOUT_I420, DAV1D_PIXEL_LAYOUT_I422,
    DAV1D_PIXEL_LAYOUT_I444,
};
use rav1d::include::dav1d::picture::Dav1dPicture;
use rav1d::src::lib::{
    dav1d_close, dav1d_data_create, dav1d_data_unref, dav1d_default_settings, dav1d_flush,
    dav1d_get_picture, dav1d_open, dav1d_picture_unref, dav1d_send_data,
};

/// dav1d's "no timestamp" value.
const NO_TIMESTAMP: i64 = i64::MIN;

/// A negative errno from dav1d.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Errno(pub(crate) i32);

impl Errno {
    pub(crate) const AGAIN: Self = Self(libc::EAGAIN);
    pub(crate) const INVALID: Self = Self(libc::EINVAL);
    pub(crate) const NO_MEMORY: Self = Self(libc::ENOMEM);
    pub(crate) const UNSUPPORTED: Self = Self(libc::ENOPROTOOPT);
}

impl std::fmt::Display for Errno {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match *self {
            Self::AGAIN => f.write_str("try again"),
            Self::INVALID => f.write_str("invalid data"),
            Self::NO_MEMORY => f.write_str("out of memory"),
            Self::UNSUPPORTED => f.write_str("unsupported feature"),
            Self(1) => f.write_str("decoding error"),
            Self(e) => write!(f, "error {e}"),
        }
    }
}

fn check(r: Dav1dResult) -> Result<(), Errno> {
    match r.0 {
        0 => Ok(()),
        e => Err(Errno(-e)),
    }
}

/// One rav1d decoder instance.
pub(crate) struct Context {
    raw: Option<Dav1dContext>,
}

// SAFETY: the context is an `Arc` of rav1d's internally synchronised decoder
// state (shared with its own worker threads). `Context` owns its reference
// and calls into it only through `&mut self`, so moving it to another
// thread cannot create concurrent calls.
unsafe impl Send for Context {}

impl Context {
    /// `threads`: 0 lets rav1d choose (one per core, frame and tile threads).
    pub(crate) fn open(threads: usize) -> Result<Self, Errno> {
        let mut settings = MaybeUninit::<Dav1dSettings>::uninit();
        // SAFETY: `dav1d_default_settings` writes a complete value to the
        // pointer and reads nothing from it.
        let mut settings = unsafe {
            dav1d_default_settings(NonNull::new_unchecked(settings.as_mut_ptr()));
            settings.assume_init()
        };
        settings.n_threads = i32::try_from(threads).unwrap_or(i32::MAX);
        // No logging: rav1d prints bitstream errors to stderr by default;
        // they reach the caller as errors instead.
        // SAFETY: a null callback is never called.
        settings.logger = unsafe { Dav1dLogger::new(None, None) };
        let mut raw = None;
        // SAFETY: both pointers are to live locals; `dav1d_open` reads the
        // settings and writes the context (or `None` on failure).
        check(unsafe {
            dav1d_open(
                Some(NonNull::from(&mut raw)),
                Some(NonNull::from(&mut settings)),
            )
        })?;
        if raw.is_none() {
            return Err(Errno(1));
        }
        Ok(Self { raw })
    }

    /// Feeds `data`. On success it is consumed (empty afterwards).
    /// [`Errno::AGAIN`] means the decoder must output pictures first; the
    /// data is untouched and must be sent again.
    pub(crate) fn send(&mut self, data: &mut Data) -> Result<(), Errno> {
        // SAFETY: `self.raw` is from `dav1d_open` and not closed (that only
        // happens in `drop`); `data.raw` is a live, owned `Dav1dData`.
        check(unsafe { dav1d_send_data(self.raw, Some(NonNull::from(&mut data.raw))) })
    }

    /// The next picture, `None` if the decoder needs more data (or is
    /// drained after the last data was sent).
    pub(crate) fn picture(&mut self) -> Result<Option<Picture>, Errno> {
        let mut raw = Dav1dPicture::default();
        // SAFETY: as in `send`; `raw` is a live local `dav1d_get_picture`
        // overwrites with a picture holding its own references.
        match check(unsafe { dav1d_get_picture(self.raw, Some(NonNull::from(&mut raw))) }) {
            Ok(()) => Picture::new(raw).map(Some),
            Err(Errno::AGAIN) => Ok(None),
            Err(e) => Err(e),
        }
    }

    /// Drops all decoder state and pending data (seek).
    pub(crate) fn flush(&mut self) {
        if let Some(raw) = self.raw {
            // SAFETY: from `dav1d_open`, not closed.
            unsafe { dav1d_flush(raw) };
        }
    }
}

impl Drop for Context {
    fn drop(&mut self) {
        // SAFETY: from `dav1d_open`; `dav1d_close` releases it and sets the
        // option to `None`, so it cannot be used again.
        unsafe { dav1d_close(Some(NonNull::from(&mut self.raw))) };
    }
}

/// A compressed packet in a buffer allocated by rav1d.
pub(crate) struct Data {
    raw: Dav1dData,
}

// SAFETY: the buffer is a reference-counted allocation that this value owns
// exclusively until it is sent; rav1d's own references to it are atomic.
unsafe impl Send for Data {}

impl Data {
    pub(crate) fn new(bytes: &[u8], pts: Option<i64>) -> Option<Self> {
        if bytes.is_empty() {
            return None;
        }
        let mut raw = Dav1dData::default();
        // SAFETY: `raw` is a live local; on success the returned pointer is
        // the start of a fresh, writable allocation of `bytes.len()` bytes.
        let ptr = unsafe { dav1d_data_create(Some(NonNull::from(&mut raw)), bytes.len()) };
        if ptr.is_null() {
            return None;
        }
        // SAFETY: `ptr` is valid for `bytes.len()` writes (above) and cannot
        // overlap `bytes`, which we borrow.
        unsafe { std::ptr::copy_nonoverlapping(bytes.as_ptr(), ptr, bytes.len()) };
        raw.m.timestamp = pts.unwrap_or(NO_TIMESTAMP);
        Some(Self { raw })
    }

    pub(crate) fn is_consumed(&self) -> bool {
        self.raw.sz == 0
    }
}

impl Drop for Data {
    fn drop(&mut self) {
        // SAFETY: `raw` is either empty or holds the reference from
        // `dav1d_data_create`; unref releases it and leaves it empty.
        unsafe { dav1d_data_unref(Some(NonNull::from(&mut self.raw))) };
    }
}

/// Chroma layout of a picture.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Layout {
    Monochrome,
    I420,
    I422,
    I444,
}

/// A decoded picture, borrowed from rav1d until dropped.
pub(crate) struct Picture {
    raw: Dav1dPicture,
    layout: Layout,
}

impl Picture {
    fn new(raw: Dav1dPicture) -> Result<Self, Errno> {
        let layout = match raw.p.layout {
            DAV1D_PIXEL_LAYOUT_I400 => Layout::Monochrome,
            DAV1D_PIXEL_LAYOUT_I420 => Layout::I420,
            DAV1D_PIXEL_LAYOUT_I422 => Layout::I422,
            DAV1D_PIXEL_LAYOUT_I444 => Layout::I444,
            _ => Layout::I420,
        };
        let picture = Self { raw, layout };
        let ok = picture.raw.p.w > 0
            && picture.raw.p.h > 0
            && picture.raw.stride.iter().all(|&s| s > 0)
            && picture.raw.data[0].is_some();
        if ok { Ok(picture) } else { Err(Errno(1)) }
    }

    pub(crate) fn size(&self) -> (usize, usize) {
        // Checked positive in `new`.
        (self.raw.p.w as usize, self.raw.p.h as usize)
    }

    pub(crate) fn bit_depth(&self) -> u32 {
        self.raw.p.bpc as u32
    }

    pub(crate) fn layout(&self) -> Layout {
        self.layout
    }

    pub(crate) fn pts(&self) -> Option<i64> {
        Some(self.raw.m.timestamp).filter(|&t| t != NO_TIMESTAMP)
    }

    /// The colour description of the sequence header, with the HDR
    /// metadata OBUs that came with this picture. AV1 stores mastering
    /// chromaticities as 0.16 fixed point and luminance as 24.8 (peak) and
    /// 18.14 (black); they are converted to the ST 2086 integer units.
    pub(crate) fn color(&self) -> ColorInfo {
        let mut c = ColorInfo::default();
        // SAFETY: rav1d keeps the headers and metadata a picture points to
        // alive (reference-counted) for as long as the picture is held,
        // which `self` does; they are only read.
        unsafe {
            if let Some(seq) = self.raw.seq_hdr {
                let seq = seq.as_ref();
                c.primaries = ColorPrimaries::from_h273(u64::from(seq.pri));
                c.transfer = TransferFunction::from_h273(u64::from(seq.trc));
                c.matrix = MatrixCoefficients::from_h273(u64::from(seq.mtrx));
                c.range = if seq.color_range != 0 {
                    ColorRange::Full
                } else {
                    ColorRange::Limited
                };
            }
            if let Some(light) = self.raw.content_light {
                let light = light.as_ref();
                c.light_level = Some(ContentLightLevel {
                    max_cll: light.max_content_light_level,
                    max_fall: light.max_frame_average_light_level,
                });
            }
            if let Some(m) = self.raw.mastering_display {
                let m = m.as_ref();
                let xy = |v: [u16; 2]| {
                    let s = |x: u16| MasteringDisplay::chromaticity(f64::from(x) / 65536.0);
                    (s(v[0]), s(v[1]))
                };
                c.mastering = Some(MasteringDisplay {
                    primaries: [xy(m.primaries[0]), xy(m.primaries[1]), xy(m.primaries[2])],
                    white_point: xy(m.white_point),
                    max_luminance: MasteringDisplay::luminance(f64::from(m.max_luminance) / 256.0),
                    min_luminance: MasteringDisplay::luminance(
                        f64::from(m.min_luminance) / 16384.0,
                    ),
                });
            }
        }
        c
    }

    /// Plane `i` (0 Y, 1 U, 2 V) as `(rows of bytes, row length in bytes)`;
    /// `None` for chroma of a monochrome picture.
    pub(crate) fn plane(&self, i: usize) -> Option<(Vec<&[u8]>, usize)> {
        let (w, h) = self.size();
        let (sx, sy) = match (i, self.layout) {
            (0, _) => (0, 0),
            (_, Layout::Monochrome) => return None,
            (_, Layout::I420) => (1, 1),
            (_, Layout::I422) => (1, 0),
            (_, Layout::I444) => (0, 0),
        };
        let bytes = if self.bit_depth() > 8 { 2 } else { 1 };
        let (pw, ph) = ((w + sx) >> sx, (h + sy) >> sy);
        let row_len = pw * bytes;
        let stride = self.raw.stride[usize::from(i > 0)] as usize;
        let base = self.raw.data.get(i).copied().flatten()?;
        let rows = (0..ph)
            .map(|r| {
                // SAFETY: rav1d guarantees each plane holds `ph` rows of at
                // least `pw` samples, `stride` bytes apart (stride >= row
                // length, checked positive in `new`); the memory stays alive
                // and unchanged while `self` holds its reference.
                unsafe {
                    std::slice::from_raw_parts(base.as_ptr().cast::<u8>().add(r * stride), row_len)
                }
            })
            .collect();
        Some((rows, row_len))
    }
}

impl Drop for Picture {
    fn drop(&mut self) {
        // SAFETY: `raw` came from `dav1d_get_picture` and is released once.
        unsafe { dav1d_picture_unref(Some(NonNull::from(&mut self.raw))) };
    }
}
