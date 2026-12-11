//! Loading FFmpeg's shared libraries at run time.
//!
//! The application does not ship FFmpeg (ADR 0026): it uses the one the
//! user installed, if any. So nothing links against FFmpeg at build time
//! in a way the loader enforces; the functions are looked up here when
//! the first decoder opens. Without FFmpeg, or with a different major
//! version than the headers the bindings were generated from (the structs
//! this crate reads change layout between major versions), the backend
//! declines and the next decoder in the registry is used.
//!
//! Only the bindings' *types and constants* are used elsewhere in the
//! crate; calling a function of `ffmpeg_sys_next` directly would make the
//! executable depend on FFmpeg again.

use std::ffi::{CStr, c_char, c_int, c_uint, c_void};
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};

use ffmpeg_sys_next as ff;
use libloading::Library;

/// Why FFmpeg is not available.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum LoadError {
    /// The shared libraries were not found (or failed to load).
    #[error("FFmpeg not found ({0})")]
    NotFound(String),
    /// A library lacks a function this crate uses.
    #[error("FFmpeg {library} lacks {symbol}")]
    MissingSymbol {
        library: &'static str,
        symbol: &'static str,
    },
    /// The installed FFmpeg has a different major version than the one
    /// this build was made for.
    #[error("FFmpeg {library} {found} is installed, this build needs major version {needed}")]
    WrongVersion {
        library: &'static str,
        found: String,
        needed: u32,
    },
}

/// The FFmpeg functions this crate calls.
pub(crate) struct Api {
    pub(crate) avcodec_find_decoder: unsafe extern "C" fn(ff::AVCodecID) -> *const ff::AVCodec,
    pub(crate) avcodec_alloc_context3:
        unsafe extern "C" fn(*const ff::AVCodec) -> *mut ff::AVCodecContext,
    pub(crate) avcodec_open2: unsafe extern "C" fn(
        *mut ff::AVCodecContext,
        *const ff::AVCodec,
        *mut *mut ff::AVDictionary,
    ) -> c_int,
    pub(crate) avcodec_free_context: unsafe extern "C" fn(*mut *mut ff::AVCodecContext),
    pub(crate) avcodec_send_packet:
        unsafe extern "C" fn(*mut ff::AVCodecContext, *const ff::AVPacket) -> c_int,
    pub(crate) avcodec_receive_frame:
        unsafe extern "C" fn(*mut ff::AVCodecContext, *mut ff::AVFrame) -> c_int,
    pub(crate) avcodec_flush_buffers: unsafe extern "C" fn(*mut ff::AVCodecContext),
    pub(crate) av_packet_alloc: unsafe extern "C" fn() -> *mut ff::AVPacket,
    pub(crate) av_packet_free: unsafe extern "C" fn(*mut *mut ff::AVPacket),
    pub(crate) av_new_packet: unsafe extern "C" fn(*mut ff::AVPacket, c_int) -> c_int,
    pub(crate) av_packet_unref: unsafe extern "C" fn(*mut ff::AVPacket),
    pub(crate) av_frame_alloc: unsafe extern "C" fn() -> *mut ff::AVFrame,
    pub(crate) av_frame_free: unsafe extern "C" fn(*mut *mut ff::AVFrame),
    pub(crate) av_frame_unref: unsafe extern "C" fn(*mut ff::AVFrame),
    pub(crate) av_malloc: unsafe extern "C" fn(usize) -> *mut c_void,
    pub(crate) av_strerror: unsafe extern "C" fn(c_int, *mut c_char, usize) -> c_int,
    /// The libavcodec version string (e.g. `"7.1"`).
    pub version: String,
    /// The libavcodec licence (see [`crate::license`]).
    pub license: String,
    /// Where the libraries were loaded from (`None`: the system's search).
    pub dir: Option<PathBuf>,
    // Keeps the code the pointers above point into loaded.
    _libraries: [Library; 2],
}

impl std::fmt::Debug for Api {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Api")
            .field("version", &self.version)
            .field("license", &self.license)
            .field("dir", &self.dir)
            .finish_non_exhaustive()
    }
}

static LOADED: OnceLock<Api> = OnceLock::new();
/// Serialises loading, so two decoders opening at once load once.
static LOADING: Mutex<()> = Mutex::new(());

/// FFmpeg, loaded on first use from the system's library search path
/// (Windows: the application's folder, the system folders, `PATH`).
/// A failure is not remembered: a later call tries again.
pub(crate) fn api() -> Result<&'static Api, LoadError> {
    load(None)
}

/// Loads FFmpeg from `dir` (or the system's search path for `None`), once
/// per process: after a successful load every call returns that one.
pub(crate) fn load(dir: Option<&Path>) -> Result<&'static Api, LoadError> {
    if let Some(api) = LOADED.get() {
        return Ok(api);
    }
    let _guard = LOADING.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(api) = LOADED.get() {
        return Ok(api);
    }
    let api = open(dir)?;
    Ok(LOADED.get_or_init(|| api))
}

fn major(version: c_uint) -> u32 {
    version >> 16
}

fn version_string(version: c_uint) -> String {
    format!(
        "{}.{}.{}",
        version >> 16,
        (version >> 8) & 0xFF,
        version & 0xFF
    )
}

/// The file name of an FFmpeg library of the given major version.
fn file_name(name: &str, major: u32) -> String {
    if cfg!(windows) {
        format!("{name}-{major}.dll")
    } else if cfg!(target_os = "macos") {
        format!("lib{name}.{major}.dylib")
    } else {
        format!("lib{name}.so.{major}")
    }
}

fn open_one(dir: Option<&Path>, name: &str, major: u32) -> Result<Library, LoadError> {
    let file = file_name(name, major);
    let path = dir.map_or_else(|| PathBuf::from(&file), |d| d.join(&file));
    // SAFETY: loading FFmpeg runs its initialisers, which only set up
    // internal tables; we trust the library the user installed as FFmpeg.
    let lib = unsafe {
        #[cfg(windows)]
        {
            use libloading::os::windows::{
                LOAD_LIBRARY_SEARCH_DEFAULT_DIRS, LOAD_LIBRARY_SEARCH_DLL_LOAD_DIR,
                Library as WinLibrary,
            };
            if dir.is_some() {
                // Resolve avcodec's own dependencies (avutil, swresample)
                // next to it, not wherever the search path finds them.
                WinLibrary::load_with_flags(
                    &path,
                    LOAD_LIBRARY_SEARCH_DLL_LOAD_DIR | LOAD_LIBRARY_SEARCH_DEFAULT_DIRS,
                )
                .map(Library::from)
            } else {
                Library::new(&path)
            }
        }
        #[cfg(not(windows))]
        {
            Library::new(&path)
        }
    };
    lib.map_err(|e| LoadError::NotFound(format!("{}: {e}", path.display())))
}

/// Looks up `symbol` and copies the function pointer out.
///
/// # Safety
///
/// `T` must be the function's exact C signature.
unsafe fn sym<T: Copy>(
    lib: &Library,
    library: &'static str,
    symbol: &'static str,
) -> Result<T, LoadError> {
    // SAFETY: the caller guarantees the signature; the pointer stays
    // valid as long as `lib`, which `Api` keeps.
    unsafe { lib.get::<T>(symbol.as_bytes()) }
        .map(|s| *s)
        .map_err(|_| LoadError::MissingSymbol { library, symbol })
}

fn open(dir: Option<&Path>) -> Result<Api, LoadError> {
    let avutil_major = ff::LIBAVUTIL_VERSION_MAJOR as u32;
    let avcodec_major = ff::LIBAVCODEC_VERSION_MAJOR as u32;
    let avutil = open_one(dir, "avutil", avutil_major)?;
    let avcodec = open_one(dir, "avcodec", avcodec_major)?;

    // The file name carries the major version, but check what the library
    // says: a renamed or mislabelled copy would corrupt memory.
    // SAFETY: both functions take nothing and return the packed version.
    let (avutil_version, avcodec_version) = unsafe {
        let u: unsafe extern "C" fn() -> c_uint = sym(&avutil, "avutil", "avutil_version")?;
        let c: unsafe extern "C" fn() -> c_uint = sym(&avcodec, "avcodec", "avcodec_version")?;
        (u(), c())
    };
    for (library, found, needed) in [
        ("avutil", avutil_version, avutil_major),
        ("avcodec", avcodec_version, avcodec_major),
    ] {
        if major(found) != needed {
            return Err(LoadError::WrongVersion {
                library,
                found: version_string(found),
                needed,
            });
        }
    }

    // SAFETY: each signature is the one in the headers the bindings were
    // generated from, and the major versions match those headers.
    unsafe {
        let version_info: unsafe extern "C" fn() -> *const c_char =
            sym(&avutil, "avutil", "av_version_info")?;
        let license: unsafe extern "C" fn() -> *const c_char =
            sym(&avcodec, "avcodec", "avcodec_license")?;
        let text = |p: *const c_char| {
            if p.is_null() {
                String::new()
            } else {
                // SAFETY: static NUL-terminated strings.
                CStr::from_ptr(p).to_string_lossy().into_owned()
            }
        };
        let version = text(version_info());
        let license = text(license());
        Ok(Api {
            avcodec_find_decoder: sym(&avcodec, "avcodec", "avcodec_find_decoder")?,
            avcodec_alloc_context3: sym(&avcodec, "avcodec", "avcodec_alloc_context3")?,
            avcodec_open2: sym(&avcodec, "avcodec", "avcodec_open2")?,
            avcodec_free_context: sym(&avcodec, "avcodec", "avcodec_free_context")?,
            avcodec_send_packet: sym(&avcodec, "avcodec", "avcodec_send_packet")?,
            avcodec_receive_frame: sym(&avcodec, "avcodec", "avcodec_receive_frame")?,
            avcodec_flush_buffers: sym(&avcodec, "avcodec", "avcodec_flush_buffers")?,
            av_packet_alloc: sym(&avcodec, "avcodec", "av_packet_alloc")?,
            av_packet_free: sym(&avcodec, "avcodec", "av_packet_free")?,
            av_new_packet: sym(&avcodec, "avcodec", "av_new_packet")?,
            av_packet_unref: sym(&avcodec, "avcodec", "av_packet_unref")?,
            av_frame_alloc: sym(&avutil, "avutil", "av_frame_alloc")?,
            av_frame_free: sym(&avutil, "avutil", "av_frame_free")?,
            av_frame_unref: sym(&avutil, "avutil", "av_frame_unref")?,
            av_malloc: sym(&avutil, "avutil", "av_malloc")?,
            av_strerror: sym(&avutil, "avutil", "av_strerror")?,
            version,
            license,
            dir: dir.map(Path::to_path_buf),
            _libraries: [avcodec, avutil],
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn missing_directory_is_not_found() {
        let dir = Path::new("/nonexistent/ffmpeg");
        assert!(matches!(open(Some(dir)), Err(LoadError::NotFound(_))));
    }

    #[test]
    fn versions_unpack() {
        assert_eq!(major(0x003D_1300), 61);
        assert_eq!(version_string(0x003D_1300), "61.19.0");
        let name = file_name("avcodec", 61);
        assert!(name.contains("avcodec") && name.contains("61"), "{name}");
    }
}
