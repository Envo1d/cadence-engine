/// Errors from opening or running a decoder.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum DecodeError {
    /// The packet or the stream configuration is malformed.
    #[error("invalid data: {0}")]
    InvalidData(String),

    /// The backend cannot handle this codec, profile or configuration.
    #[error("unsupported: {0}")]
    Unsupported(String),

    /// A failure inside a backend (system API error, device lost, ...).
    #[error("{backend}: {message}")]
    Backend {
        backend: &'static str,
        message: String,
    },

    /// No registered backend could open a decoder for the stream.
    #[error("no decoder for {codec}{}", fmt_attempts(.attempts))]
    NoDecoder {
        codec: String,
        /// `(backend name, reason)` for every backend that was tried.
        attempts: Vec<(&'static str, String)>,
    },
}

fn fmt_attempts(attempts: &[(&'static str, String)]) -> String {
    if attempts.is_empty() {
        return " (no backend claims this codec)".to_owned();
    }
    let parts: Vec<String> = attempts.iter().map(|(b, r)| format!("{b}: {r}")).collect();
    format!(" (tried {})", parts.join("; "))
}

pub type Result<T, E = DecodeError> = std::result::Result<T, E>;
