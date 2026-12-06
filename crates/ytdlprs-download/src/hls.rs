use std::collections::{BTreeMap, HashMap};
use std::path::Path;
use std::sync::{Arc, Mutex as StdMutex};

use aes::Aes128;
use bytes::Bytes;
use cbc::Decryptor;
use cbc::cipher::{BlockDecryptMut, KeyIvInit, block_padding::Pkcs7};
use tokio::io::AsyncWriteExt;
use tokio::sync::OnceCell;
use tokio_util::sync::CancellationToken;
use ytdlprs_core::manifest::hls::{HlsKeyMethod, HlsPlaylist, HlsSegment, parse_hls_playlist};
use ytdlprs_http::{HeaderMap, HttpClient};

use crate::engine::DownloadConfig;
use crate::error::DownloadError;
use crate::http::finalize_part_file_async;
use crate::progress::{ProgressCallback, ProgressState};
use crate::segment_pipeline::{SegmentFetchFuture, run_ordered_segment_pipeline};

type Aes128CbcDec = Decryptor<Aes128>;
type AesKeyCache = Arc<StdMutex<HashMap<String, Arc<OnceCell<[u8; 16]>>>>>;

#[allow(clippy::too_many_arguments)]
pub async fn download_hls(
    playlist_url: &str,
    headers: &BTreeMap<String, String>,
    dest_path: &Path,
    part_path: &Path,
    http: &HttpClient,
    config: &DownloadConfig,
    progress_cb: Option<&ProgressCallback>,
    cancel: &CancellationToken,
) -> Result<u64, DownloadError> {
    if let Some(parent) = dest_path.parent()
        && !parent.as_os_str().is_empty()
    {
        tokio::fs::create_dir_all(parent).await?;
    }

    let media_playlist = resolve_media_playlist(playlist_url, headers, http, cancel).await?;
    if media_playlist.segments.is_empty() {
        return Err(DownloadError::Failed(
            "HLS media playlist has 0 segments".into(),
        ));
    }
    for seg in &media_playlist.segments {
        if let Some(key) = &seg.key
            && matches!(key.method, HlsKeyMethod::SampleAes | HlsKeyMethod::Other(_))
        {
            return Err(DownloadError::Unsupported(format!(
                "unsupported HLS encryption method: {:?}",
                key.method
            )));
        }
    }

    let total_segments = media_playlist.segments.len();
    let progress = Arc::new(ProgressState::new(
        dest_path
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("hls"),
        None,
        Some(total_segments),
    ));
    progress.emit_started(progress_cb);

    let compiled_headers = Arc::new(HttpClient::compile_headers(headers)?);

    let mut async_file = tokio::fs::OpenOptions::new()
        .create(true)
        .write(true)
        .truncate(true)
        .open(part_path)
        .await?;
    let mut total_written = 0_u64;

    // Fetch EXT-X-MAP init segment if present on the first segment
    if let Some(first) = media_playlist.segments.first()
        && let Some(map_uri) = &first.map_uri
    {
        let init_bytes = if let Some(br) = &first.map_byte_range {
            http.get_range_bytes_with_headers(
                map_uri,
                br.offset,
                br.offset + br.length - 1,
                &compiled_headers,
                cancel,
            )
            .await?
        } else {
            http.get_bytes_with_headers(map_uri, &compiled_headers, cancel)
                .await?
        };
        if let Some(limit) = config.max_filesize
            && init_bytes.len() as u64 > limit
        {
            drop(async_file);
            let _ = tokio::fs::remove_file(part_path).await;
            return Err(DownloadError::FileTooLarge {
                limit,
                actual: init_bytes.len() as u64,
            });
        }
        async_file.write_all(&init_bytes).await?;
        total_written += init_bytes.len() as u64;
        progress.add_bytes(init_bytes.len() as u64, progress_cb);
    }

    let std_file = async_file.into_std().await;
    let key_cache: AesKeyCache = Arc::new(StdMutex::new(HashMap::new()));
    let segments = Arc::new(media_playlist.segments);
    let frag_retries = config.fragment_retries;

    let written_segments = match run_ordered_segment_pipeline(
        total_segments,
        config.concurrent_fragments,
        total_written,
        config.max_filesize,
        std_file,
        &progress,
        progress_cb,
        cancel,
        |idx| -> SegmentFetchFuture {
            let segments = Arc::clone(&segments);
            let http = http.clone();
            let compiled_headers = Arc::clone(&compiled_headers);
            let key_cache = Arc::clone(&key_cache);
            let cancel = cancel.clone();
            Box::pin(async move {
                fetch_and_decrypt_hls_segment(
                    &segments[idx],
                    &http,
                    &compiled_headers,
                    &key_cache,
                    frag_retries,
                    &cancel,
                )
                .await
            })
        },
    )
    .await
    {
        Ok(n) => n,
        Err(e) => {
            if matches!(e, DownloadError::FileTooLarge { .. }) {
                let _ = tokio::fs::remove_file(part_path).await;
            }
            return Err(e);
        }
    };

    total_written += written_segments;

    finalize_part_file_async(part_path, dest_path, config.overwrite).await?;
    progress.emit_finished(progress_cb);
    Ok(total_written)
}

async fn resolve_media_playlist(
    url: &str,
    headers: &BTreeMap<String, String>,
    http: &HttpClient,
    cancel: &CancellationToken,
) -> Result<ytdlprs_core::manifest::hls::HlsMediaPlaylist, DownloadError> {
    let text = http.get_text(url, headers, cancel).await?;
    match parse_hls_playlist(&text, url)? {
        HlsPlaylist::Media(media) => Ok(media),
        HlsPlaylist::Master(mut master) => {
            master
                .variants
                .sort_by_key(|a| std::cmp::Reverse(a.bandwidth.unwrap_or(0)));
            let best = master.variants.first().ok_or_else(|| {
                DownloadError::Failed("HLS master playlist has no variants".into())
            })?;
            let sub_text = http.get_text(&best.uri, headers, cancel).await?;
            match parse_hls_playlist(&sub_text, &best.uri)? {
                HlsPlaylist::Media(media) => Ok(media),
                HlsPlaylist::Master(_) => Err(DownloadError::Failed(
                    "nested HLS master playlists are unsupported".into(),
                )),
            }
        }
    }
}

async fn fetch_and_decrypt_hls_segment(
    seg: &HlsSegment,
    http: &HttpClient,
    headers: &HeaderMap,
    key_cache: &AesKeyCache,
    max_retries: u32,
    cancel: &CancellationToken,
) -> Result<Bytes, DownloadError> {
    let raw = fetch_segment_bytes_with_retries(seg, http, headers, max_retries, cancel).await?;

    if let Some(key) = &seg.key {
        match key.method {
            HlsKeyMethod::None => Ok(raw),
            HlsKeyMethod::Aes128 => {
                let key_uri = key
                    .uri
                    .as_deref()
                    .ok_or_else(|| DownloadError::Crypto("HLS AES-128 key missing URI".into()))?;
                let key_bytes =
                    get_or_fetch_aes_key(key_uri, headers, http, key_cache, cancel).await?;
                let iv = key
                    .iv
                    .unwrap_or_else(|| u128::from(seg.sequence).to_be_bytes());
                if raw.len() >= 65_536 {
                    tokio::task::spawn_blocking(move || {
                        decrypt_aes128_cbc_owned(raw, &key_bytes, &iv)
                    })
                    .await
                    .map_err(|e| {
                        DownloadError::Crypto(format!("AES-128 decrypt task failed: {e}"))
                    })?
                } else {
                    decrypt_aes128_cbc_owned(raw, &key_bytes, &iv)
                }
            }
            HlsKeyMethod::SampleAes | HlsKeyMethod::Other(_) => Err(DownloadError::Unsupported(
                format!("unsupported HLS encryption method: {:?}", key.method),
            )),
        }
    } else {
        Ok(raw)
    }
}

async fn fetch_segment_bytes_with_retries(
    seg: &HlsSegment,
    http: &HttpClient,
    headers: &HeaderMap,
    max_retries: u32,
    cancel: &CancellationToken,
) -> Result<Bytes, DownloadError> {
    let mut attempts = 0_u32;
    loop {
        let res = if let Some(br) = &seg.byte_range {
            http.get_range_bytes_with_headers(
                &seg.uri,
                br.offset,
                br.offset + br.length - 1,
                headers,
                cancel,
            )
            .await
        } else {
            http.get_bytes_with_headers(&seg.uri, headers, cancel).await
        };

        match res {
            Ok(b) => return Ok(b),
            Err(e) if e.is_retryable() && attempts < max_retries => {
                attempts += 1;
                tokio::time::sleep(std::time::Duration::from_millis(150)).await;
            }
            Err(e) => return Err(e.into()),
        }
    }
}

async fn get_or_fetch_aes_key(
    key_uri: &str,
    headers: &HeaderMap,
    http: &HttpClient,
    cache: &AesKeyCache,
    cancel: &CancellationToken,
) -> Result<[u8; 16], DownloadError> {
    let cell = {
        let mut guard = cache
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        Arc::clone(
            guard
                .entry(key_uri.to_owned())
                .or_insert_with(|| Arc::new(OnceCell::new())),
        )
    };

    let key = cell
        .get_or_try_init(|| async {
            let data = http
                .get_bytes_with_headers(key_uri, headers, cancel)
                .await?;
            let key: [u8; 16] = data.as_ref().try_into().map_err(|_| {
                DownloadError::Crypto(format!(
                    "AES-128 key from '{key_uri}' has invalid length {}",
                    data.len()
                ))
            })?;
            Ok::<[u8; 16], DownloadError>(key)
        })
        .await?;

    Ok(*key)
}

fn decrypt_aes128_cbc_owned(
    raw: Bytes,
    key: &[u8; 16],
    iv: &[u8; 16],
) -> Result<Bytes, DownloadError> {
    let mut buf = Vec::from(raw);
    let decryptor = Aes128CbcDec::new(key.into(), iv.into());
    let plain_len = decryptor
        .decrypt_padded_mut::<Pkcs7>(&mut buf)
        .map_err(|e| DownloadError::Crypto(format!("AES-128 CBC PKCS7 decrypt failed: {e}")))?
        .len();
    buf.truncate(plain_len);
    Ok(Bytes::from(buf))
}

pub fn decrypt_aes128_cbc(
    ciphertext: &[u8],
    key: &[u8; 16],
    iv: &[u8; 16],
) -> Result<Bytes, DownloadError> {
    decrypt_aes128_cbc_owned(Bytes::copy_from_slice(ciphertext), key, iv)
}
