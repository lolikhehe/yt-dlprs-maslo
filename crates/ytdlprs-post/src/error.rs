use thiserror::Error;

#[derive(Debug, Error)]
pub enum PostError {
    #[error("ffmpeg executable not found; install ffmpeg or pass --ffmpeg-location")]
    FfmpegNotFound,

    #[error("ffmpeg failed (exit code {code:?}): {stderr}")]
    FfmpegFailed { code: Option<i32>, stderr: String },

    #[error("I/O error during post-processing: {0}")]
    Io(#[from] std::io::Error),
}
