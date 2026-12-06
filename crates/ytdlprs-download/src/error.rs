use thiserror::Error;

#[derive(Debug, Error)]
pub enum DownloadError {
    #[error("HTTP error during download: {0}")]
    Http(#[from] ytdlprs_http::HttpError),

    #[error("manifest error during download: {0}")]
    Manifest(#[from] ytdlprs_core::CoreError),

    #[error("I/O error: {0}")]
    Io(#[from] std::io::Error),

    #[error("AES decryption error: {0}")]
    Crypto(String),

    #[error("unsupported format or protocol: {0}")]
    Unsupported(String),

    #[error("download destination already exists: {0}")]
    AlreadyExists(String),

    #[error("file is larger than max-filesize ({actual} bytes > {limit} bytes)")]
    FileTooLarge { limit: u64, actual: u64 },

    #[error("download failed after retries: {0}")]
    Failed(String),

    #[error("download cancelled")]
    Cancelled,
}
