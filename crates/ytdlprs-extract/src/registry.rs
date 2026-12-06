use std::collections::HashMap;
use std::sync::Arc;

use tokio_util::sync::CancellationToken;
use url::Url;
use ytdlprs_http::HttpClient;

use crate::error::ExtractError;
use crate::extractors::{
    BandcampExtractor, DailymotionExtractor, GenericExtractor, InstagramExtractor, RedditExtractor,
    SoundCloudExtractor, TikTokExtractor, TwitchExtractor, TwitterExtractor, VimeoExtractor,
    YouTubeExtractor, soundcloud::search_soundcloud, youtube::search_youtube,
};
use crate::traits::{ExtractOptions, ExtractResult, Extractor, JsChallengeSolver, NoopJsSolver};

pub struct ExtractorRegistry {
    extractors: Vec<Arc<dyn Extractor>>,
    host_index: HashMap<&'static str, Vec<usize>>,
    generic_indices: Vec<usize>,
    js_solver: Arc<dyn JsChallengeSolver>,
}

impl Default for ExtractorRegistry {
    fn default() -> Self {
        Self::with_default_extractors()
    }
}

impl ExtractorRegistry {
    #[must_use]
    pub fn new(js_solver: Arc<dyn JsChallengeSolver>) -> Self {
        Self {
            extractors: Vec::new(),
            host_index: HashMap::new(),
            generic_indices: Vec::new(),
            js_solver,
        }
    }

    #[must_use]
    pub fn with_default_extractors() -> Self {
        Self::with_js_solver(Arc::new(NoopJsSolver))
    }

    #[must_use]
    pub fn with_js_solver(js_solver: Arc<dyn JsChallengeSolver>) -> Self {
        let mut reg = Self::new(js_solver);
        reg.register(Arc::new(YouTubeExtractor::new()));
        reg.register(Arc::new(VimeoExtractor::new()));
        reg.register(Arc::new(TwitchExtractor::new()));
        reg.register(Arc::new(SoundCloudExtractor::new()));
        reg.register(Arc::new(RedditExtractor::new()));
        reg.register(Arc::new(TikTokExtractor::new()));
        reg.register(Arc::new(InstagramExtractor::new()));
        reg.register(Arc::new(TwitterExtractor::new()));
        reg.register(Arc::new(DailymotionExtractor::new()));
        reg.register(Arc::new(BandcampExtractor::new()));
        reg.register(Arc::new(GenericExtractor::new()));
        reg
    }

    #[must_use]
    pub fn list_extractor_names(&self) -> Vec<&'static str> {
        self.extractors.iter().map(|e| e.name()).collect()
    }

    pub fn register(&mut self, extractor: Arc<dyn Extractor>) {
        let idx = self.extractors.len();
        let hosts = extractor.hosts();
        if hosts.is_empty() {
            self.generic_indices.push(idx);
        } else {
            for &host in hosts {
                self.host_index.entry(host).or_default().push(idx);
            }
        }
        self.extractors.push(extractor);
    }

    #[must_use]
    pub fn resolve(&self, url: &Url) -> Option<Arc<dyn Extractor>> {
        if let Some(host) = url.host_str() {
            let lower = host.to_ascii_lowercase();
            let stripped = lower
                .strip_prefix("www.")
                .or_else(|| lower.strip_prefix("m."))
                .unwrap_or(&lower);

            // Exact normalized host lookup (O(1))
            if let Some(indices) = self.host_index.get(stripped) {
                for &idx in indices {
                    let ext = &self.extractors[idx];
                    if ext.matches(url) {
                        return Some(Arc::clone(ext));
                    }
                }
            }

            // Walk parent domains (e.g. music.youtube.com -> youtube.com)
            let mut rest = stripped;
            while let Some((_, parent)) = rest.split_once('.') {
                if let Some(indices) = self.host_index.get(parent) {
                    for &idx in indices {
                        let ext = &self.extractors[idx];
                        if ext.matches(url) {
                            return Some(Arc::clone(ext));
                        }
                    }
                }
                rest = parent;
            }
        }

        // Fallback generic extractors
        for &idx in &self.generic_indices {
            let ext = &self.extractors[idx];
            if ext.matches(url) {
                return Some(Arc::clone(ext));
            }
        }

        None
    }

    pub async fn extract_url(
        &self,
        raw_url: &str,
        http: &HttpClient,
        options: &ExtractOptions,
        cancel: &CancellationToken,
    ) -> Result<ExtractResult, ExtractError> {
        if let Some(search) = parse_search_query(raw_url) {
            tracing::debug!(provider = ?search.kind, limit = search.limit, query = %search.query, "executing search query");
            return match search.kind {
                SearchKind::YouTube => {
                    search_youtube(&search.query, search.limit, raw_url, http, options, cancel)
                        .await
                }
                SearchKind::SoundCloud => {
                    search_soundcloud(&search.query, search.limit, raw_url, http, options, cancel)
                        .await
                }
            };
        }

        let url =
            Url::parse(raw_url).map_err(|e| ExtractError::InvalidUrl(raw_url.to_owned(), e))?;
        let extractor = self
            .resolve(&url)
            .ok_or_else(|| ExtractError::UnsupportedUrl(raw_url.to_owned()))?;
        tracing::debug!(extractor = extractor.name(), url = %url, "selected extractor");
        extractor
            .extract(&url, http, options, &self.js_solver, cancel)
            .await
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SearchKind {
    YouTube,
    SoundCloud,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct SearchSpec {
    kind: SearchKind,
    limit: usize,
    query: String,
}

fn parse_search_query(raw: &str) -> Option<SearchSpec> {
    let trimmed = raw.trim();
    let (kind, rest) = if let Some(r) = trimmed.strip_prefix("ytsearch") {
        (SearchKind::YouTube, r)
    } else if let Some(r) = trimmed.strip_prefix("scsearch") {
        (SearchKind::SoundCloud, r)
    } else {
        let lower = trimmed.get(..8)?.to_ascii_lowercase();
        if lower == "ytsearch" {
            (SearchKind::YouTube, &trimmed[8..])
        } else if lower == "scsearch" {
            (SearchKind::SoundCloud, &trimmed[8..])
        } else {
            return None;
        }
    };

    let (count_str, query) = rest.split_once(':')?;
    let limit = if count_str.is_empty() {
        1
    } else {
        count_str.parse::<usize>().ok()?
    };
    Some(SearchSpec {
        kind,
        limit: limit.clamp(1, 50),
        query: query.trim().to_owned(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resolves_youtube_in_o1_and_falls_back_to_generic() {
        let reg = ExtractorRegistry::with_default_extractors();

        let yt = reg
            .resolve(&Url::parse("https://www.youtube.com/watch?v=dQw4w9WgXcQ").unwrap())
            .unwrap();
        assert_eq!(yt.name(), "youtube");

        let ytu = reg
            .resolve(&Url::parse("https://youtu.be/dQw4w9WgXcQ").unwrap())
            .unwrap();
        assert_eq!(ytu.name(), "youtube");

        let music = reg
            .resolve(&Url::parse("https://music.youtube.com/watch?v=dQw4w9WgXcQ").unwrap())
            .unwrap();
        assert_eq!(music.name(), "youtube");

        let gen_ext = reg
            .resolve(&Url::parse("https://example.org/video.mp4").unwrap())
            .unwrap();
        assert_eq!(gen_ext.name(), "generic");
    }

    #[test]
    fn resolves_vimeo_twitch_soundcloud_reddit_and_lists_names() {
        let reg = ExtractorRegistry::with_default_extractors();
        let cases = [
            ("https://vimeo.com/76979871", "vimeo"),
            ("https://player.vimeo.com/video/76979871", "vimeo"),
            ("https://clips.twitch.tv/EpicClip", "twitch"),
            ("https://www.twitch.tv/videos/123456", "twitch"),
            ("https://soundcloud.com/artist/track", "soundcloud"),
            ("https://on.soundcloud.com/abc12", "soundcloud"),
            (
                "https://www.reddit.com/r/rust/comments/abc/title/",
                "reddit",
            ),
            ("https://v.redd.it/vid123", "reddit"),
            ("https://redd.it/abc123", "reddit"),
            ("https://www.tiktok.com/@user/video/1234567890", "tiktok"),
            ("https://vm.tiktok.com/ZMeAbCdEf/", "tiktok"),
            ("https://www.instagram.com/reel/C5xyz123AbC/", "instagram"),
            (
                "https://x.com/rustlang/status/1800000000000000000",
                "twitter",
            ),
            (
                "https://twitter.com/rustlang/status/1800000000000000000",
                "twitter",
            ),
            ("https://www.dailymotion.com/video/x8abc12", "dailymotion"),
            ("https://dai.ly/x8abc12", "dailymotion"),
            (
                "https://c418.bandcamp.com/track/subwoofer-lullaby",
                "bandcamp",
            ),
            (
                "https://c418.bandcamp.com/album/minecraft-volume-alpha",
                "bandcamp",
            ),
        ];
        for (raw, expected) in cases {
            let ext = reg.resolve(&Url::parse(raw).unwrap()).unwrap();
            assert_eq!(ext.name(), expected, "url: {raw}");
        }

        let names = reg.list_extractor_names();
        assert_eq!(
            names,
            vec![
                "youtube",
                "vimeo",
                "twitch",
                "soundcloud",
                "reddit",
                "tiktok",
                "instagram",
                "twitter",
                "dailymotion",
                "bandcamp",
                "generic"
            ]
        );
    }

    #[test]
    fn parses_ytsearch_and_scsearch_prefixes() {
        let yt = parse_search_query("ytsearch5:never gonna give you up").unwrap();
        assert_eq!(yt.kind, SearchKind::YouTube);
        assert_eq!(yt.limit, 5);
        assert_eq!(yt.query, "never gonna give you up");

        let sc = parse_search_query("scsearch:flickermood").unwrap();
        assert_eq!(sc.kind, SearchKind::SoundCloud);
        assert_eq!(sc.limit, 1);
        assert_eq!(sc.query, "flickermood");

        assert!(parse_search_query("https://www.youtube.com/watch?v=dQw4w9WgXcQ").is_none());
    }
}
