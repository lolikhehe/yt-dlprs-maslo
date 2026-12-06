use std::ffi::OsString;
use std::path::{Path, PathBuf};
use tokio::process::Command;

use crate::error::PostError;

#[derive(Debug, Clone)]
pub struct Ffmpeg {
    binary: PathBuf,
}

impl Ffmpeg {
    #[must_use]
    pub fn discover(explicit_location: Option<&Path>) -> Option<Self> {
        let exe_name = if cfg!(windows) {
            "ffmpeg.exe"
        } else {
            "ffmpeg"
        };

        if let Some(loc) = explicit_location {
            if loc.is_file() {
                return Some(Self {
                    binary: loc.to_path_buf(),
                });
            }
            let candidate = loc.join(exe_name);
            if candidate.is_file() {
                return Some(Self { binary: candidate });
            }
            if cfg!(windows) {
                let plain = loc.join("ffmpeg");
                if plain.is_file() {
                    return Some(Self { binary: plain });
                }
            }
            return None;
        }

        let path_var = std::env::var_os("PATH")?;
        for dir in std::env::split_paths(&path_var) {
            let candidate = dir.join(exe_name);
            if candidate.is_file() {
                return Some(Self { binary: candidate });
            }
        }
        None
    }

    #[must_use]
    pub fn binary_path(&self) -> &Path {
        &self.binary
    }

    #[must_use]
    pub fn build_merge_args(
        video_path: &Path,
        audio_path: &Path,
        output_path: &Path,
    ) -> Vec<OsString> {
        vec![
            "-hide_banner".into(),
            "-loglevel".into(),
            "error".into(),
            "-y".into(),
            "-i".into(),
            video_path.as_os_str().to_owned(),
            "-i".into(),
            audio_path.as_os_str().to_owned(),
            "-c".into(),
            "copy".into(),
            "-map".into(),
            "0:v:0".into(),
            "-map".into(),
            "1:a:0".into(),
            output_path.as_os_str().to_owned(),
        ]
    }

    #[must_use]
    pub fn build_remux_args(input_path: &Path, output_path: &Path) -> Vec<OsString> {
        vec![
            "-hide_banner".into(),
            "-loglevel".into(),
            "error".into(),
            "-y".into(),
            "-i".into(),
            input_path.as_os_str().to_owned(),
            "-c".into(),
            "copy".into(),
            output_path.as_os_str().to_owned(),
        ]
    }

    #[must_use]
    pub fn build_extract_audio_args(
        input_path: &Path,
        output_path: &Path,
        codec: &str,
        quality: &str,
    ) -> Vec<OsString> {
        let mut args: Vec<OsString> = vec![
            "-hide_banner".into(),
            "-loglevel".into(),
            "error".into(),
            "-y".into(),
            "-i".into(),
            input_path.as_os_str().to_owned(),
            "-vn".into(),
        ];

        match codec.to_ascii_lowercase().as_str() {
            "best" | "copy" => {
                args.push("-acodec".into());
                args.push("copy".into());
            }
            "mp3" => {
                args.push("-acodec".into());
                args.push("libmp3lame".into());
                args.push("-q:a".into());
                args.push(quality.into());
            }
            "m4a" | "aac" => {
                args.push("-acodec".into());
                args.push("aac".into());
                args.push("-b:a".into());
                args.push(map_aac_bitrate(quality).into());
            }
            "opus" => {
                args.push("-acodec".into());
                args.push("libopus".into());
                args.push("-b:a".into());
                args.push(map_aac_bitrate(quality).into());
            }
            "flac" => {
                args.push("-acodec".into());
                args.push("flac".into());
            }
            "wav" => {
                args.push("-acodec".into());
                args.push("pcm_s16le".into());
            }
            other => {
                args.push("-acodec".into());
                args.push(other.into());
            }
        }

        args.push(output_path.as_os_str().to_owned());
        args
    }

    pub async fn merge_streams(
        &self,
        video_path: &Path,
        audio_path: &Path,
        output_path: &Path,
    ) -> Result<(), PostError> {
        self.merge_streams_with_args(video_path, audio_path, output_path, &[])
            .await
    }

    pub async fn merge_streams_with_args(
        &self,
        video_path: &Path,
        audio_path: &Path,
        output_path: &Path,
        extra_args: &[String],
    ) -> Result<(), PostError> {
        let mut args = Self::build_merge_args(video_path, audio_path, output_path);
        insert_extra_before_output(&mut args, extra_args);
        self.run(args).await
    }

    pub async fn remux(&self, input_path: &Path, output_path: &Path) -> Result<(), PostError> {
        self.remux_with_args(input_path, output_path, &[]).await
    }

    pub async fn remux_with_args(
        &self,
        input_path: &Path,
        output_path: &Path,
        extra_args: &[String],
    ) -> Result<(), PostError> {
        let mut args = Self::build_remux_args(input_path, output_path);
        insert_extra_before_output(&mut args, extra_args);
        self.run(args).await
    }

    pub async fn extract_audio(
        &self,
        input_path: &Path,
        output_path: &Path,
        codec: &str,
        quality: &str,
    ) -> Result<(), PostError> {
        self.extract_audio_with_args(input_path, output_path, codec, quality, &[])
            .await
    }

    pub async fn extract_audio_with_args(
        &self,
        input_path: &Path,
        output_path: &Path,
        codec: &str,
        quality: &str,
        extra_args: &[String],
    ) -> Result<(), PostError> {
        let mut args = Self::build_extract_audio_args(input_path, output_path, codec, quality);
        insert_extra_before_output(&mut args, extra_args);
        self.run(args).await
    }

    async fn run(&self, args: Vec<OsString>) -> Result<(), PostError> {
        tracing::debug!(binary = %self.binary.display(), ?args, "invoking ffmpeg");
        let output = Command::new(&self.binary).args(&args).output().await?;
        if !output.status.success() {
            let stderr = String::from_utf8_lossy(&output.stderr).trim().to_owned();
            return Err(PostError::FfmpegFailed {
                code: output.status.code(),
                stderr,
            });
        }
        Ok(())
    }
}

fn insert_extra_before_output(args: &mut Vec<OsString>, extra: &[String]) {
    if extra.is_empty() || args.is_empty() {
        return;
    }
    let out_pos = args.len() - 1;
    let extra_os: Vec<OsString> = extra.iter().map(OsString::from).collect();
    args.splice(out_pos..out_pos, extra_os);
}

fn map_aac_bitrate(quality: &str) -> &str {
    if quality.ends_with('k') || quality.ends_with('K') {
        return quality;
    }
    match quality {
        "0" | "1" => "256k",
        "4" | "5" => "128k",
        _ => "192k",
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn builds_merge_args() {
        let args =
            Ffmpeg::build_merge_args(Path::new("v.mp4"), Path::new("a.m4a"), Path::new("out.mp4"));
        let strs: Vec<_> = args
            .iter()
            .map(|s| s.to_string_lossy().into_owned())
            .collect();
        assert!(strs.contains(&"-c".to_owned()));
        assert!(strs.contains(&"copy".to_owned()));
        assert!(strs.contains(&"0:v:0".to_owned()));
        assert!(strs.contains(&"1:a:0".to_owned()));
    }

    #[test]
    fn builds_audio_args() {
        let args = Ffmpeg::build_extract_audio_args(
            Path::new("in.webm"),
            Path::new("out.mp3"),
            "mp3",
            "0",
        );
        let strs: Vec<_> = args
            .iter()
            .map(|s| s.to_string_lossy().into_owned())
            .collect();
        assert!(strs.contains(&"-vn".to_owned()));
        assert!(strs.contains(&"libmp3lame".to_owned()));
    }
}
