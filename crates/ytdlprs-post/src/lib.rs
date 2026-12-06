pub mod error;
pub mod ffmpeg;
pub mod mp4_mux;
pub mod webm_mux;

use std::io::Read;
use std::path::Path;

pub use error::PostError;
pub use ffmpeg::Ffmpeg;
pub use mp4_mux::mux_mp4_tracks;
pub use webm_mux::mux_webm_tracks;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum NativeMuxKind {
    Mp4,
    Webm,
}

/// Attempt a pure-Rust lossless container mux when `video_path`, `audio_path`, and `output_path`
/// use compatible ISO-BMFF (MP4/M4A) or EBML (`WebM`) containers.
///
/// Returns `Ok(true)` if the output file was produced natively without spawning `ffmpeg`,
/// or `Ok(false)` if the formats/containers require an `ffmpeg` fallback (e.g. mixed
/// classic+fragmented MP4 or cross-container MKV merges).
pub async fn native_mux_if_supported(
    video_path: &Path,
    audio_path: &Path,
    output_path: &Path,
) -> Result<bool, PostError> {
    let Some(kind) = detect_native_mux_kind(video_path, audio_path, output_path) else {
        return Ok(false);
    };

    let v = video_path.to_path_buf();
    let a = audio_path.to_path_buf();
    let o = output_path.to_path_buf();
    let o_cleanup = o.clone();

    let res = tokio::task::spawn_blocking(move || match kind {
        NativeMuxKind::Mp4 => mux_mp4_tracks(&v, &a, &o),
        NativeMuxKind::Webm => {
            if !has_ebml_magic(&v) || !has_ebml_magic(&a) {
                return Err(PostError::UnsupportedNativeMux(
                    "WebM input lacks EBML magic header".into(),
                ));
            }
            mux_webm_tracks(&v, &a, &o)
        }
    })
    .await
    .map_err(|e| PostError::Io(std::io::Error::other(e)))?;

    match res {
        Ok(()) => Ok(true),
        Err(PostError::UnsupportedNativeMux(reason)) => {
            tracing::debug!(%reason, "native pure-Rust muxer declined; falling back to ffmpeg");
            let _ = tokio::fs::remove_file(&o_cleanup).await;
            Ok(false)
        }
        Err(e) => {
            let _ = tokio::fs::remove_file(&o_cleanup).await;
            Err(e)
        }
    }
}

fn detect_native_mux_kind(
    video_path: &Path,
    audio_path: &Path,
    output_path: &Path,
) -> Option<NativeMuxKind> {
    let ext_lower = |p: &Path| {
        p.extension()
            .and_then(|e| e.to_str())
            .map(str::to_ascii_lowercase)
    };
    let out_ext = ext_lower(output_path)?;
    let v_ext = ext_lower(video_path)?;
    let a_ext = ext_lower(audio_path)?;

    if out_ext == "mp4"
        && matches!(v_ext.as_str(), "mp4" | "m4v" | "mov")
        && matches!(a_ext.as_str(), "m4a" | "mp4")
    {
        return Some(NativeMuxKind::Mp4);
    }

    if out_ext == "webm" && v_ext == "webm" && matches!(a_ext.as_str(), "webm" | "opus") {
        return Some(NativeMuxKind::Webm);
    }

    None
}

fn has_ebml_magic(path: &Path) -> bool {
    let Ok(mut f) = std::fs::File::open(path) else {
        return false;
    };
    let mut magic = [0_u8; 4];
    f.read_exact(&mut magic).is_ok() && magic == [0x1A, 0x45, 0xDF, 0xA3]
}
