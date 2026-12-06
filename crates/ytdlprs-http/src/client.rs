use std::collections::BTreeMap;
use std::io::Write as _;
use std::net::{IpAddr, Ipv4Addr};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use bytes::Bytes;
use futures_util::Stream;
use reqwest::cookie::{CookieStore, Jar};
use reqwest::header::{HeaderMap, HeaderName, HeaderValue, RANGE, RETRY_AFTER, USER_AGENT};
use reqwest::{Client, Proxy, Response};
use serde::Serialize;
use serde::de::DeserializeOwned;
use tokio_util::sync::CancellationToken;
use url::Url;

use crate::browser_cookies::load_browser_cookies_into_jar;
use crate::cookies::load_netscape_cookies_into_jar;
use crate::error::HttpError;
use crate::netrc::NetrcStore;
use crate::rate_limit::RateLimiter;
use crate::retry::{RetryPolicy, retry_async};

pub const DEFAULT_USER_AGENT: &str = "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/131.0.0.0 Safari/537.36";

#[derive(Debug, Clone)]
pub struct HttpClientConfig {
    pub user_agent: String,
    pub proxy: Option<String>,
    pub force_ipv4: bool,
    pub socket_timeout: Duration,
    pub connect_timeout: Duration,
    pub default_headers: BTreeMap<String, String>,
    pub cookies_file: Option<PathBuf>,
    pub cookies_from_browser: Option<String>,
    pub netrc: bool,
    pub username: Option<String>,
    pub password: Option<String>,
    pub rate_limit_bytes_per_sec: Option<u64>,
    pub retry_policy: RetryPolicy,
}

impl Default for HttpClientConfig {
    fn default() -> Self {
        Self {
            user_agent: DEFAULT_USER_AGENT.to_owned(),
            proxy: None,
            force_ipv4: false,
            socket_timeout: Duration::from_secs(20),
            connect_timeout: Duration::from_secs(10),
            default_headers: BTreeMap::new(),
            cookies_file: None,
            cookies_from_browser: None,
            netrc: false,
            username: None,
            password: None,
            rate_limit_bytes_per_sec: None,
            retry_policy: RetryPolicy::default(),
        }
    }
}

#[derive(Debug, Clone)]
pub struct HeadInfo {
    pub content_length: Option<u64>,
    pub accept_ranges: bool,
    pub content_type: Option<String>,
    pub final_url: String,
}

#[derive(Debug, Clone)]
pub struct HttpClient {
    client: Client,
    cookie_jar: Option<Arc<Jar>>,
    netrc: Option<NetrcStore>,
    explicit_auth: Option<(String, String)>,
    rate_limiter: Option<RateLimiter>,
    retry_policy: RetryPolicy,
}

impl HttpClient {
    pub fn new(config: &HttpClientConfig) -> Result<Self, HttpError> {
        let mut headers = HeaderMap::new();
        let ua_val =
            HeaderValue::from_str(&config.user_agent).map_err(|e| HttpError::InvalidHeader {
                name: "User-Agent".into(),
                reason: e.to_string(),
            })?;
        headers.insert(USER_AGENT, ua_val);

        for (k, v) in &config.default_headers {
            let name =
                HeaderName::from_bytes(k.as_bytes()).map_err(|e| HttpError::InvalidHeader {
                    name: k.clone(),
                    reason: e.to_string(),
                })?;
            let val = HeaderValue::from_str(v).map_err(|e| HttpError::InvalidHeader {
                name: k.clone(),
                reason: e.to_string(),
            })?;
            headers.insert(name, val);
        }

        let mut builder = Client::builder()
            .default_headers(headers)
            .pool_max_idle_per_host(32)
            .pool_idle_timeout(Duration::from_secs(90))
            .tcp_nodelay(true)
            .http2_adaptive_window(true)
            .connect_timeout(config.connect_timeout)
            .timeout(config.socket_timeout);

        if config.force_ipv4 {
            builder = builder.local_address(IpAddr::V4(Ipv4Addr::UNSPECIFIED));
        }

        if let Some(proxy_url) = &config.proxy {
            builder = builder.proxy(Proxy::all(proxy_url)?);
        }

        let mut cookie_jar: Option<Arc<Jar>> = None;
        if config.cookies_file.is_some() || config.cookies_from_browser.is_some() {
            let jar = Arc::new(Jar::default());
            if let Some(cookies_path) = &config.cookies_file {
                load_netscape_cookies_into_jar(cookies_path, &jar)?;
            }
            if let Some(browser_spec) = &config.cookies_from_browser {
                load_browser_cookies_into_jar(browser_spec, &jar)?;
            }
            builder = builder.cookie_provider(Arc::clone(&jar));
            cookie_jar = Some(jar);
        }

        let netrc = if config.netrc {
            NetrcStore::load_default()?
        } else {
            None
        };
        let explicit_auth = config
            .username
            .as_ref()
            .map(|u| (u.clone(), config.password.clone().unwrap_or_default()));

        let client = builder.build()?;
        let rate_limiter = config.rate_limit_bytes_per_sec.map(RateLimiter::new);

        Ok(Self {
            client,
            cookie_jar,
            netrc,
            explicit_auth,
            rate_limiter,
            retry_policy: config.retry_policy.clone(),
        })
    }

    /// Look up a cookie value for `target_url` from the active cookie jar (`--cookies` / `--cookies-from-browser`).
    #[must_use]
    pub fn cookie_value(&self, target_url: &str, name: &str) -> Option<String> {
        let jar = self.cookie_jar.as_ref()?;
        let url = Url::parse(target_url).ok()?;
        let hdr = jar.cookies(&url)?;
        let raw = hdr.to_str().ok()?;
        for part in raw.split(';') {
            let trimmed = part.trim();
            if let Some((k, v)) = trimmed.split_once('=')
                && k.trim() == name
            {
                return Some(v.trim().to_owned());
            }
        }
        None
    }

    /// Resolve authentication credentials `(username, password)` from explicit flags or `.netrc`.
    #[must_use]
    pub fn credentials_for_host(&self, host: &str) -> Option<(&str, &str)> {
        if let Some((u, p)) = &self.explicit_auth {
            return Some((u.as_str(), p.as_str()));
        }
        self.netrc.as_ref()?.credentials_for(host)
    }

    #[must_use]
    pub fn rate_limiter(&self) -> Option<&RateLimiter> {
        self.rate_limiter.as_ref()
    }

    #[must_use]
    pub fn retry_policy(&self) -> &RetryPolicy {
        &self.retry_policy
    }

    pub fn compile_headers(extra: &BTreeMap<String, String>) -> Result<HeaderMap, HttpError> {
        build_header_map(extra)
    }

    pub async fn get_text(
        &self,
        url: &str,
        extra_headers: &BTreeMap<String, String>,
        cancel: &CancellationToken,
    ) -> Result<String, HttpError> {
        let headers = build_header_map(extra_headers)?;
        retry_async(&self.retry_policy, cancel, |_| async {
            let resp = apply_headers(self.client.get(url), &headers).send().await?;
            let resp = ensure_success(resp, url)?;
            Ok(resp.text().await?)
        })
        .await
    }

    pub async fn get_bytes(
        &self,
        url: &str,
        extra_headers: &BTreeMap<String, String>,
        cancel: &CancellationToken,
    ) -> Result<Bytes, HttpError> {
        let headers = build_header_map(extra_headers)?;
        self.get_bytes_with_headers(url, &headers, cancel).await
    }

    pub async fn get_bytes_with_headers(
        &self,
        url: &str,
        headers: &HeaderMap,
        cancel: &CancellationToken,
    ) -> Result<Bytes, HttpError> {
        let data = retry_async(&self.retry_policy, cancel, |_| async {
            let resp = apply_headers(self.client.get(url), headers).send().await?;
            let resp = ensure_success(resp, url)?;
            Ok(resp.bytes().await?)
        })
        .await?;
        if let Some(rl) = &self.rate_limiter {
            rl.acquire(data.len()).await;
        }
        Ok(data)
    }

    pub async fn get_range_bytes(
        &self,
        url: &str,
        start: u64,
        end: u64,
        extra_headers: &BTreeMap<String, String>,
        cancel: &CancellationToken,
    ) -> Result<Bytes, HttpError> {
        let headers = build_header_map(extra_headers)?;
        self.get_range_bytes_with_headers(url, start, end, &headers, cancel)
            .await
    }

    pub async fn get_range_bytes_with_headers(
        &self,
        url: &str,
        start: u64,
        end: u64,
        headers: &HeaderMap,
        cancel: &CancellationToken,
    ) -> Result<Bytes, HttpError> {
        let range_val = format_range_header(start, Some(end))?;
        let data = retry_async(&self.retry_policy, cancel, |_| async {
            let resp = apply_headers(self.client.get(url), headers)
                .header(RANGE, range_val.clone())
                .send()
                .await?;
            let resp = ensure_success(resp, url)?;
            Ok(resp.bytes().await?)
        })
        .await?;
        if let Some(rl) = &self.rate_limiter {
            rl.acquire(data.len()).await;
        }
        Ok(data)
    }

    pub async fn get_json<T: DeserializeOwned>(
        &self,
        url: &str,
        extra_headers: &BTreeMap<String, String>,
        cancel: &CancellationToken,
    ) -> Result<T, HttpError> {
        let headers = build_header_map(extra_headers)?;
        retry_async(&self.retry_policy, cancel, |_| async {
            let resp = apply_headers(self.client.get(url), &headers).send().await?;
            let resp = ensure_success(resp, url)?;
            Ok(resp.json::<T>().await?)
        })
        .await
    }

    pub async fn post_json<B: Serialize + Sync, T: DeserializeOwned>(
        &self,
        url: &str,
        body: &B,
        extra_headers: &BTreeMap<String, String>,
        cancel: &CancellationToken,
    ) -> Result<T, HttpError> {
        let headers = build_header_map(extra_headers)?;
        retry_async(&self.retry_policy, cancel, |_| async {
            let resp = apply_headers(self.client.post(url), &headers)
                .json(body)
                .send()
                .await?;
            let resp = ensure_success(resp, url)?;
            Ok(resp.json::<T>().await?)
        })
        .await
    }

    pub async fn head(
        &self,
        url: &str,
        extra_headers: &BTreeMap<String, String>,
        cancel: &CancellationToken,
    ) -> Result<HeadInfo, HttpError> {
        let headers = build_header_map(extra_headers)?;
        retry_async(&self.retry_policy, cancel, |_| async {
            let resp = apply_headers(self.client.head(url), &headers)
                .send()
                .await?;
            let resp = ensure_success(resp, url)?;
            let content_length = resp
                .headers()
                .get(reqwest::header::CONTENT_LENGTH)
                .and_then(|v| v.to_str().ok())
                .and_then(|s| s.parse::<u64>().ok())
                .or_else(|| resp.content_length());
            let accept_ranges = resp
                .headers()
                .get(reqwest::header::ACCEPT_RANGES)
                .and_then(|v| v.to_str().ok())
                .is_some_and(|v| v.eq_ignore_ascii_case("bytes"));
            let content_type = resp
                .headers()
                .get(reqwest::header::CONTENT_TYPE)
                .and_then(|v| v.to_str().ok())
                .map(str::to_owned);
            let final_url = resp.url().to_string();
            Ok(HeadInfo {
                content_length,
                accept_ranges,
                content_type,
                final_url,
            })
        })
        .await
    }

    /// Probe resource length and byte-range support via a minimal `GET Range: bytes=0-0`.
    /// Useful when CDNs (such as `YouTube` `googlevideo.com`) reject `HEAD` or unbounded `GET` with 403.
    pub async fn probe_range(
        &self,
        url: &str,
        extra_headers: &BTreeMap<String, String>,
        cancel: &CancellationToken,
    ) -> Result<HeadInfo, HttpError> {
        let headers = build_header_map(extra_headers)?;
        let resp = retry_async(&self.retry_policy, cancel, |_| async {
            let resp = apply_headers(self.client.get(url), &headers)
                .header(RANGE, HeaderValue::from_static("bytes=0-0"))
                .send()
                .await?;
            ensure_success(resp, url)
        })
        .await?;
        let status = resp.status().as_u16();
        let content_type = resp
            .headers()
            .get(reqwest::header::CONTENT_TYPE)
            .and_then(|v| v.to_str().ok())
            .map(str::to_owned);
        let final_url = resp.url().to_string();

        if status == 206 {
            let content_length = resp
                .headers()
                .get(reqwest::header::CONTENT_RANGE)
                .and_then(|v| v.to_str().ok())
                .and_then(parse_content_range_total);
            if resp.content_length().is_some_and(|n| n <= 64) {
                let _ = resp.bytes().await;
            }
            return Ok(HeadInfo {
                content_length,
                accept_ranges: true,
                content_type,
                final_url,
            });
        }

        let content_length = resp
            .headers()
            .get(reqwest::header::CONTENT_LENGTH)
            .and_then(|v| v.to_str().ok())
            .and_then(|s| s.parse::<u64>().ok())
            .or_else(|| resp.content_length());
        Ok(HeadInfo {
            content_length,
            accept_ranges: false,
            content_type,
            final_url,
        })
    }

    pub async fn get_stream(
        &self,
        url: &str,
        extra_headers: &BTreeMap<String, String>,
        cancel: &CancellationToken,
    ) -> Result<
        (
            Option<u64>,
            impl Stream<Item = Result<Bytes, reqwest::Error>> + use<>,
        ),
        HttpError,
    > {
        let headers = build_header_map(extra_headers)?;
        let resp = retry_async(&self.retry_policy, cancel, |_| async {
            let resp = apply_headers(self.client.get(url), &headers).send().await?;
            ensure_success(resp, url)
        })
        .await?;
        let len = resp.content_length();
        Ok((len, resp.bytes_stream()))
    }

    pub async fn get_range_stream(
        &self,
        url: &str,
        start: u64,
        end: Option<u64>,
        extra_headers: &BTreeMap<String, String>,
        cancel: &CancellationToken,
    ) -> Result<
        (
            u16,
            Option<u64>,
            impl Stream<Item = Result<Bytes, reqwest::Error>> + use<>,
        ),
        HttpError,
    > {
        let headers = build_header_map(extra_headers)?;
        self.get_range_stream_with_headers(url, start, end, &headers, cancel)
            .await
    }

    pub async fn get_range_stream_with_headers(
        &self,
        url: &str,
        start: u64,
        end: Option<u64>,
        headers: &HeaderMap,
        cancel: &CancellationToken,
    ) -> Result<
        (
            u16,
            Option<u64>,
            impl Stream<Item = Result<Bytes, reqwest::Error>> + use<>,
        ),
        HttpError,
    > {
        let range_val = format_range_header(start, end)?;

        let resp = retry_async(&self.retry_policy, cancel, |_| async {
            let resp = apply_headers(self.client.get(url), headers)
                .header(RANGE, range_val.clone())
                .send()
                .await?;
            ensure_success(resp, url)
        })
        .await?;
        let status = resp.status().as_u16();
        let len = resp.content_length();
        Ok((status, len, resp.bytes_stream()))
    }
}

fn ensure_success(resp: Response, url: &str) -> Result<Response, HttpError> {
    let status = resp.status();
    if status.is_success() {
        Ok(resp)
    } else {
        let retry_after = resp
            .headers()
            .get(RETRY_AFTER)
            .and_then(|v| v.to_str().ok())
            .and_then(|s| s.trim().parse::<u64>().ok())
            .map(Duration::from_secs);
        Err(HttpError::Status {
            status: status.as_u16(),
            url: url.to_owned(),
            retry_after,
        })
    }
}

fn parse_content_range_total(header_val: &str) -> Option<u64> {
    let (_, total_str) = header_val.trim().rsplit_once('/')?;
    if total_str == "*" {
        None
    } else {
        total_str.trim().parse::<u64>().ok()
    }
}

#[inline]
fn apply_headers(req: reqwest::RequestBuilder, headers: &HeaderMap) -> reqwest::RequestBuilder {
    if headers.is_empty() {
        req
    } else {
        req.headers(headers.clone())
    }
}

fn format_range_header(start: u64, end: Option<u64>) -> Result<HeaderValue, HttpError> {
    let mut buf = [0_u8; 64];
    let mut cursor = std::io::Cursor::new(&mut buf[..]);
    let write_res = match end {
        Some(e) => write!(cursor, "bytes={start}-{e}"),
        None => write!(cursor, "bytes={start}-"),
    };
    write_res.map_err(|e| HttpError::InvalidHeader {
        name: "Range".into(),
        reason: e.to_string(),
    })?;
    let len = cursor.position() as usize;
    HeaderValue::from_bytes(&buf[..len]).map_err(|e| HttpError::InvalidHeader {
        name: "Range".into(),
        reason: e.to_string(),
    })
}

fn build_header_map(extra: &BTreeMap<String, String>) -> Result<HeaderMap, HttpError> {
    if extra.is_empty() {
        return Ok(HeaderMap::new());
    }
    let mut map = HeaderMap::with_capacity(extra.len());
    for (k, v) in extra {
        let name = HeaderName::from_bytes(k.as_bytes()).map_err(|e| HttpError::InvalidHeader {
            name: k.clone(),
            reason: e.to_string(),
        })?;
        let val = HeaderValue::from_str(v).map_err(|e| HttpError::InvalidHeader {
            name: k.clone(),
            reason: e.to_string(),
        })?;
        map.insert(name, val);
    }
    Ok(map)
}
