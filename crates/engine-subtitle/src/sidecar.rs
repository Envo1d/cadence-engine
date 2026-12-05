//! Subtitle files next to a video: `movie.srt`, `movie.en.srt`,
//! `movie.rus.forced.ass` for `movie.mkv`.

use std::path::{Path, PathBuf};

use crate::FileFormat;

/// What a sidecar file's name says about it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SidecarFile {
    pub path: PathBuf,
    pub format: FileFormat,
    /// A language code between the video's name and the extension
    /// (`movie.en.srt`), if there is one.
    pub language: Option<String>,
    /// The name contains `forced`.
    pub is_forced: bool,
}

/// What the name of `path` says, if it is a subtitle file belonging to a
/// video called `stem` (the video's file name without its extension).
pub fn describe(path: &Path, stem: &str) -> Option<SidecarFile> {
    let name = path.file_name()?.to_str()?;
    let (base, ext) = name.rsplit_once('.')?;
    let format = FileFormat::from_extension(ext)?;
    let tags = if base == stem {
        ""
    } else {
        base.strip_prefix(stem)?.strip_prefix('.')?
    };
    let mut language = None;
    let mut is_forced = false;
    for tag in tags.split('.').filter(|t| !t.is_empty()) {
        let lower = tag.to_ascii_lowercase();
        if lower == "forced" {
            is_forced = true;
        } else if language.is_none()
            && (2..=3).contains(&tag.len())
            && tag.bytes().all(|b| b.is_ascii_alphabetic())
            && !matches!(lower.as_str(), "sdh" | "cc" | "hi")
        {
            language = Some(lower);
        } else if language.is_none() && is_bcp47(tag) {
            language = Some(tag.to_owned());
        }
    }
    Some(SidecarFile {
        path: path.to_path_buf(),
        format,
        language,
        is_forced,
    })
}

/// `pt-BR`, `zh-Hans`: a short language subtag and a region or script.
fn is_bcp47(tag: &str) -> bool {
    let mut parts = tag.split('-');
    let lang = parts.next().unwrap_or_default();
    (2..=3).contains(&lang.len())
        && lang.bytes().all(|b| b.is_ascii_alphabetic())
        && parts.all(|p| (2..=8).contains(&p.len()) && p.bytes().all(|b| b.is_ascii_alphanumeric()))
        && tag.contains('-')
}

/// The subtitle files in the video's folder whose names start with the
/// video's name, sorted by file name. Unreadable folders give none.
pub fn find_sidecar_files(video: &Path) -> Vec<SidecarFile> {
    let (Some(dir), Some(stem)) = (video.parent(), video.file_stem().and_then(|s| s.to_str()))
    else {
        return Vec::new();
    };
    let dir = if dir.as_os_str().is_empty() {
        Path::new(".")
    } else {
        dir
    };
    let Ok(entries) = std::fs::read_dir(dir) else {
        return Vec::new();
    };
    let mut found: Vec<SidecarFile> = entries
        .filter_map(|e| e.ok())
        .filter(|e| e.file_type().is_ok_and(|t| t.is_file()))
        .filter_map(|e| describe(&e.path(), stem))
        .collect();
    found.sort_by(|a, b| a.path.cmp(&b.path));
    found
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names() {
        let d = |n: &str| describe(Path::new(n), "Movie (2024)");
        let s = d("Movie (2024).srt");
        assert!(
            s.as_ref()
                .is_some_and(|s| s.language.is_none() && !s.is_forced)
        );
        let s = d("Movie (2024).rus.forced.ASS");
        assert!(s.as_ref().is_some_and(|s| {
            s.language.as_deref() == Some("rus") && s.is_forced && s.format == FileFormat::Ass
        }));
        let s = d("Movie (2024).pt-BR.sdh.vtt");
        assert!(s.is_some_and(|s| s.language.as_deref() == Some("pt-BR")));
        assert_eq!(d("Movie (2024).mkv"), None);
        assert_eq!(d("Movie (2024) extras.srt"), None);
        assert_eq!(d("Other.srt"), None);
    }
}
