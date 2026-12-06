use std::collections::BTreeMap;
use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;

use tokio_util::sync::CancellationToken;
use url::Url;
use ytdlprs_core::{MediaInfo, PlaylistInfo};
use ytdlprs_http::HttpClient;

use crate::error::ExtractError;

#[derive(Debug, Clone, Default)]
pub struct ExtractOptions {
    pub playlist_items: Option<String>,
    pub no_playlist: bool,
    pub skip_dash_manifest: bool,
    pub skip_hls_manifest: bool,
    pub youtube_clients: Vec<String>,
    pub youtube_po_token: Option<String>,
    pub youtube_visitor_data: Option<String>,
    pub extra_headers: BTreeMap<String, String>,
}

#[derive(Debug, Clone)]
pub enum ExtractResult {
    Video(Box<MediaInfo>),
    Playlist(Box<PlaylistInfo>),
}

pub type BoxFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

pub trait JsChallengeSolver: Send + Sync {
    fn decipher_signature<'a>(
        &'a self,
        player_url: &'a str,
        sig: &'a str,
        http: &'a HttpClient,
        cancel: &'a CancellationToken,
    ) -> BoxFuture<'a, Option<String>>;

    fn decipher_n_param<'a>(
        &'a self,
        player_url: &'a str,
        n: &'a str,
        http: &'a HttpClient,
        cancel: &'a CancellationToken,
    ) -> BoxFuture<'a, Option<String>>;
}

#[derive(Debug, Default)]
pub struct NoopJsSolver;

impl JsChallengeSolver for NoopJsSolver {
    fn decipher_signature<'a>(
        &'a self,
        _player_url: &'a str,
        _sig: &'a str,
        _http: &'a HttpClient,
        _cancel: &'a CancellationToken,
    ) -> BoxFuture<'a, Option<String>> {
        Box::pin(async { None })
    }

    fn decipher_n_param<'a>(
        &'a self,
        _player_url: &'a str,
        n: &'a str,
        _http: &'a HttpClient,
        _cancel: &'a CancellationToken,
    ) -> BoxFuture<'a, Option<String>> {
        let out = n.to_owned();
        Box::pin(async move { Some(out) })
    }
}

pub trait Extractor: Send + Sync {
    fn name(&self) -> &'static str;

    /// Lowercase normalized hostnames (e.g. `"youtube.com"`, `"youtu.be"`).
    /// An empty slice registers this extractor as a fallback/generic extractor.
    fn hosts(&self) -> &'static [&'static str];

    fn matches(&self, url: &Url) -> bool;

    fn extract<'a>(
        &'a self,
        url: &'a Url,
        http: &'a HttpClient,
        options: &'a ExtractOptions,
        js_solver: &'a Arc<dyn JsChallengeSolver>,
        cancel: &'a CancellationToken,
    ) -> BoxFuture<'a, Result<ExtractResult, ExtractError>>;
}
