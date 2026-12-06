use std::collections::BTreeMap;
use std::fmt;

use serde::{Deserialize, Serialize};

use crate::manifest::dash::DashRepresentation;
use crate::manifest::hls::HlsVariant;

#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize, Default)]
#[serde(rename_all = "lowercase")]
pub enum Protocol {
    #[default]
    Http,
    Hls,
    Dash,
    Unknown(String),
}

impl Protocol {
    #[must_use]
    pub fn as_str(&self) -> &str {
        match self {
            Self::Http => "https",
            Self::Hls => "m3u8_native",
            Self::Dash => "http_dash_segments",
            Self::Unknown(s) => s.as_str(),
        }
    }

    #[must_use]
    pub fn parse(s: &str) -> Self {
        let trimmed = s.trim();
        if trimmed.eq_ignore_ascii_case("http") || trimmed.eq_ignore_ascii_case("https") {
            Self::Http
        } else if trimmed.eq_ignore_ascii_case("hls")
            || trimmed.eq_ignore_ascii_case("m3u8")
            || trimmed.eq_ignore_ascii_case("m3u8_native")
        {
            Self::Hls
        } else if trimmed.eq_ignore_ascii_case("dash")
            || trimmed.eq_ignore_ascii_case("http_dash_segments")
        {
            Self::Dash
        } else {
            Self::Unknown(trimmed.to_ascii_lowercase())
        }
    }
}

impl fmt::Display for Protocol {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct Format {
    pub format_id: String,
    #[serde(default)]
    pub format_note: Option<String>,
    pub ext: String,
    pub url: String,
    #[serde(default)]
    pub protocol: Protocol,
    #[serde(default)]
    pub width: Option<u32>,
    #[serde(default)]
    pub height: Option<u32>,
    #[serde(default)]
    pub fps: Option<f64>,
    #[serde(default)]
    pub vcodec: Option<String>,
    #[serde(default)]
    pub acodec: Option<String>,
    #[serde(default)]
    pub tbr: Option<f64>,
    #[serde(default)]
    pub vbr: Option<f64>,
    #[serde(default)]
    pub abr: Option<f64>,
    #[serde(default)]
    pub asr: Option<u32>,
    #[serde(default)]
    pub filesize: Option<u64>,
    #[serde(default)]
    pub filesize_approx: Option<u64>,
    #[serde(default)]
    pub language: Option<String>,
    #[serde(default)]
    pub quality: Option<f64>,
    #[serde(default)]
    pub preference: Option<i32>,
    #[serde(default)]
    pub http_headers: BTreeMap<String, String>,
    #[serde(default)]
    pub manifest_url: Option<String>,
    #[serde(default)]
    pub needs_decipher: bool,
    #[serde(default)]
    pub hls_variant: Option<Box<HlsVariant>>,
    #[serde(default)]
    pub dash_representation: Option<Box<DashRepresentation>>,
}

impl Format {
    #[must_use]
    pub fn has_video(&self) -> bool {
        match self.vcodec.as_deref() {
            Some(v) => !v.eq_ignore_ascii_case("none") && !v.is_empty(),
            None => self.width.is_some() || self.height.is_some(),
        }
    }

    #[must_use]
    pub fn has_audio(&self) -> bool {
        match self.acodec.as_deref() {
            Some(a) => !a.eq_ignore_ascii_case("none") && !a.is_empty(),
            None => self.abr.is_some() || self.asr.is_some(),
        }
    }

    #[must_use]
    pub fn is_video_only(&self) -> bool {
        self.has_video() && !self.has_audio()
    }

    #[must_use]
    pub fn is_audio_only(&self) -> bool {
        !self.has_video() && self.has_audio()
    }

    #[must_use]
    pub fn is_muxed(&self) -> bool {
        self.has_video() && self.has_audio()
    }

    #[must_use]
    pub fn resolution_str(&self) -> String {
        match (self.width, self.height) {
            (Some(w), Some(h)) => format!("{w}x{h}"),
            (None, Some(h)) => format!("{h}p"),
            (Some(w), None) => format!("{w}w"),
            (None, None) => {
                if self.is_audio_only() {
                    "audio only".to_owned()
                } else {
                    "unknown".to_owned()
                }
            }
        }
    }

    #[must_use]
    pub fn min_dimension(&self) -> Option<u32> {
        match (self.width, self.height) {
            (Some(w), Some(h)) => Some(w.min(h)),
            (Some(w), None) => Some(w),
            (None, Some(h)) => Some(h),
            (None, None) => None,
        }
    }

    #[must_use]
    pub fn effective_tbr(&self) -> Option<f64> {
        self.tbr.or(match (self.vbr, self.abr) {
            (Some(v), Some(a)) => Some(v + a),
            (Some(v), None) => Some(v),
            (None, Some(a)) => Some(a),
            (None, None) => None,
        })
    }

    #[must_use]
    pub fn effective_filesize(&self) -> Option<u64> {
        self.filesize.or(self.filesize_approx)
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct Thumbnail {
    #[serde(default)]
    pub id: Option<String>,
    pub url: String,
    #[serde(default)]
    pub width: Option<u32>,
    #[serde(default)]
    pub height: Option<u32>,
    #[serde(default)]
    pub preference: Option<i32>,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct Subtitle {
    pub lang: String,
    #[serde(default)]
    pub name: Option<String>,
    pub ext: String,
    pub url: String,
    #[serde(default)]
    pub is_auto: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct Chapter {
    pub title: String,
    pub start_time: f64,
    pub end_time: f64,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct MediaInfo {
    pub id: String,
    pub extractor: String,
    pub extractor_key: String,
    pub title: String,
    #[serde(default)]
    pub track: Option<String>,
    #[serde(default)]
    pub artist: Option<String>,
    #[serde(default)]
    pub creator: Option<String>,
    #[serde(default)]
    pub album: Option<String>,
    #[serde(default)]
    pub genres: Option<Vec<String>>,
    #[serde(default)]
    pub description: Option<String>,
    #[serde(default)]
    pub uploader: Option<String>,
    #[serde(default)]
    pub uploader_id: Option<String>,
    #[serde(default)]
    pub channel: Option<String>,
    #[serde(default)]
    pub channel_id: Option<String>,
    #[serde(default)]
    pub duration: Option<f64>,
    #[serde(default)]
    pub upload_date: Option<String>,
    #[serde(default)]
    pub view_count: Option<u64>,
    #[serde(default)]
    pub like_count: Option<u64>,
    #[serde(default)]
    pub thumbnail: Option<String>,
    pub webpage_url: String,
    pub original_url: String,
    #[serde(default)]
    pub is_live: bool,
    pub ext: String,
    #[serde(default)]
    pub formats: Vec<Format>,
    #[serde(default)]
    pub thumbnails: Vec<Thumbnail>,
    #[serde(default)]
    pub subtitles: BTreeMap<String, Vec<Subtitle>>,
    #[serde(default)]
    pub chapters: Vec<Chapter>,
    #[serde(default)]
    pub http_headers: BTreeMap<String, String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct PlaylistEntry {
    pub id: String,
    pub title: Option<String>,
    pub url: String,
    pub duration: Option<f64>,
    #[serde(default)]
    pub webpage_url: Option<String>,
    #[serde(default)]
    pub uploader: Option<String>,
    #[serde(default)]
    pub channel: Option<String>,
    #[serde(default)]
    pub artist: Option<String>,
    #[serde(default)]
    pub album: Option<String>,
    #[serde(default)]
    pub thumbnail: Option<String>,
    #[serde(default)]
    pub thumbnails: Vec<Thumbnail>,
    #[serde(default)]
    pub genres: Option<Vec<String>>,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct PlaylistInfo {
    pub id: String,
    pub extractor: String,
    pub extractor_key: String,
    pub title: String,
    #[serde(default)]
    pub uploader: Option<String>,
    pub webpage_url: String,
    #[serde(default)]
    pub playlist_count: Option<usize>,
    #[serde(default)]
    pub entries: Vec<PlaylistEntry>,
}

#[derive(Debug, Clone)]
#[allow(clippy::large_enum_variant)]
pub enum DownloadSelection {
    Single(Format),
    Merge { video: Format, audio: Format },
}

impl DownloadSelection {
    #[must_use]
    pub fn primary_ext(&self) -> &str {
        match self {
            Self::Single(f) => &f.ext,
            Self::Merge { video, audio } => {
                if video.ext == "webm" && (audio.ext == "webm" || audio.ext == "opus") {
                    "webm"
                } else if video.ext == "mp4" && (audio.ext == "m4a" || audio.ext == "mp4") {
                    "mp4"
                } else {
                    "mkv"
                }
            }
        }
    }
}
