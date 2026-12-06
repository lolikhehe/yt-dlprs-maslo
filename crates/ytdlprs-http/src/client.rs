use std::collections::BTreeMap;
use std::net::{IpAddr, Ipv4Addr};
use std::path::PathBuf;
use std::time::Duration;

use bytes::Bytes;
use futures_util::Stream;
use reqwest::header::{HeaderMap, HeaderName, HeaderValue, RANGE, RETRY_AFTER, USER_AGENT};
use reqwest::{Client, Proxy, Response};
use serde::Serialize;
use serde::de::DeserializeOwned;
use tokio_util::sync::CancellationToken;

use crate::cookies::load_netscape_cookie_jar;
use crate::error::HttpError;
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

        if let Some(cookies_path) = &config.cookies_file {
            let jar = load_netscape_cookie_jar(cookies_path)?;
            builder = builder.cookie_provider(jar);
        }

        let client = builder.build()?;
        let rate_limiter = config.rate_limit_bytes_per_sec.map(RateLimiter::new);

        Ok(Self {
            client,
            rate_limiter,
            retry_policy: config.retry_policy.clone(),
        })
    }

    #[must_use]
    pub fn rate_limiter(&self) -> Option<&RateLimiter> {
        self.rate_limiter.as_ref()
    }

    #[must_use]
    pub fn retry_policy(&self) -> &RetryPolicy {
        &self.retry_policy
    }

    pub async fn get_text(
        &self,
        url: &str,
        extra_headers: &BTreeMap<String, String>,
        cancel: &CancellationToken,
    ) -> Result<String, HttpError> {
        let headers = build_header_map(extra_headers)?;
        retry_async(&self.retry_policy, cancel, |_| async {
            let resp = self.client.get(url).headers(headers.clone()).send().await?;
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
        let data = retry_async(&self.retry_policy, cancel, |_| async {
            let resp = self.client.get(url).headers(headers.clone()).send().await?;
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
        let mut headers = build_header_map(extra_headers)?;
        let range_val = HeaderValue::from_str(&format!("bytes={start}-{end}")).map_err(|e| {
            HttpError::InvalidHeader {
                name: "Range".into(),
                reason: e.to_string(),
            }
        })?;
        headers.insert(RANGE, range_val);
        let data = retry_async(&self.retry_policy, cancel, |_| async {
            let resp = self.client.get(url).headers(headers.clone()).send().await?;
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
            let resp = self.client.get(url).headers(headers.clone()).send().await?;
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
            let resp = self
                .client
                .post(url)
                .headers(headers.clone())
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
            let resp = self
                .client
                .head(url)
                .headers(headers.clone())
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

    pub async fn get_stream(
        &self,
        url: &str,
        extra_headers: &BTreeMap<String, String>,
        cancel: &CancellationToken,
    ) -> Result<
        (
            Option<u64>,
            impl Stream<Item = Result<Bytes, reqwest::Error>>,
        ),
        HttpError,
    > {
        let headers = build_header_map(extra_headers)?;
        let resp = retry_async(&self.retry_policy, cancel, |_| async {
            let resp = self.client.get(url).headers(headers.clone()).send().await?;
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
            impl Stream<Item = Result<Bytes, reqwest::Error>>,
        ),
        HttpError,
    > {
        let mut headers = build_header_map(extra_headers)?;
        let range_spec = match end {
            Some(e) => format!("bytes={start}-{e}"),
            None => format!("bytes={start}-"),
        };
        let range_val =
            HeaderValue::from_str(&range_spec).map_err(|e| HttpError::InvalidHeader {
                name: "Range".into(),
                reason: e.to_string(),
            })?;
        headers.insert(RANGE, range_val);

        let resp = retry_async(&self.retry_policy, cancel, |_| async {
            let resp = self.client.get(url).headers(headers.clone()).send().await?;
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

fn build_header_map(extra: &BTreeMap<String, String>) -> Result<HeaderMap, HttpError> {
    let mut map = HeaderMap::new();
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
