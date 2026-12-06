use thiserror::Error;

#[derive(Debug, Error)]
pub enum ExtractError {
    #[error("invalid URL '{0}': {1}")]
    InvalidUrl(String, #[source] url::ParseError),

    #[error("no suitable extractor found for URL: {0}")]
    UnsupportedUrl(String),

    #[error("HTTP error during extraction: {0}")]
    Http(#[from] ytdlprs_http::HttpError),

    #[error("manifest error: {0}")]
    Manifest(#[from] ytdlprs_core::CoreError),

    #[error("JSON parse error: {0}")]
    Json(#[from] serde_json::Error),

    #[error("extraction failed ({extractor}): {message}")]
    ExtractionFailed {
        extractor: &'static str,
        message: String,
    },

    #[error("unavailable ({extractor}): {reason}")]
    Unavailable {
        extractor: &'static str,
        reason: String,
    },

    #[error("extraction cancelled")]
    Cancelled,
}
