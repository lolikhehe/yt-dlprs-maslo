use thiserror::Error;

#[derive(Debug, Error)]
pub enum CoreError {
    #[error("invalid format selector: {0}")]
    InvalidFormatSelector(String),

    #[error("invalid format sort specification: {0}")]
    InvalidFormatSort(String),

    #[error("invalid playlist-items specification: {0}")]
    InvalidPlaylistItems(String),

    #[error("no matching format found: {0}")]
    NoMatchingFormat(String),

    #[error("invalid output template: {0}")]
    InvalidTemplate(String),

    #[error("manifest parse error: {0}")]
    ManifestParse(String),

    #[error("download archive I/O error: {0}")]
    ArchiveIo(#[from] std::io::Error),
}
