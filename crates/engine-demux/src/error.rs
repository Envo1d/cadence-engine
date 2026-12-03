use std::io;

/// Errors produced while opening or reading a container.
#[derive(Debug, thiserror::Error)]
pub enum DemuxError {
    #[error("I/O error: {0}")]
    Io(#[from] io::Error),

    /// The file is structurally broken or truncated.
    #[error("invalid {format} data: {reason}")]
    InvalidData {
        format: &'static str,
        reason: String,
    },

    /// The file is valid but uses a feature this demuxer does not implement.
    #[error("unsupported {format} feature: {feature}")]
    Unsupported {
        format: &'static str,
        feature: String,
    },

    #[error("unrecognized container format")]
    UnknownFormat,
}

pub type Result<T, E = DemuxError> = std::result::Result<T, E>;

impl DemuxError {
    pub(crate) fn invalid(format: &'static str, reason: impl Into<String>) -> Self {
        Self::InvalidData {
            format,
            reason: reason.into(),
        }
    }

    pub(crate) fn unsupported(format: &'static str, feature: impl Into<String>) -> Self {
        Self::Unsupported {
            format,
            feature: feature.into(),
        }
    }
}
