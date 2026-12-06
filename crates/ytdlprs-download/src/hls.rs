use std::collections::{BTreeMap, HashMap};
use std::fs::OpenOptions;
use std::io::{BufWriter, Write};
use std::path::Path;
use std::sync::Arc;

use aes::Aes128;
use bytes::Bytes;
use cbc::Decryptor;
use cbc::cipher::{BlockDecryptMut, KeyIvInit, block_padding::Pkcs7};
use tokio::sync::Mutex;
use tokio_util::sync::CancellationToken;
use ytdlprs_core::manifest::hls::{HlsKeyMethod, HlsPlaylist, HlsSegment, parse_hls_playlist};
use ytdlprs_http::HttpClient;

use crate::engine::DownloadConfig;
use crate::error::DownloadError;
use crate::http::finalize_part_file;
use crate::progress::{ProgressCallback, ProgressState};
use crate::segment_pipeline::{SegmentFetchFuture, run_ordered_segment_pipeline};

type Aes128CbcDec = Decryptor<Aes128>;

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

    let file = OpenOptions::new()
        .create(true)
        .write(true)
        .truncate(true)
        .open(part_path)?;
    let mut writer = BufWriter::with_capacity(256 * 1024, file);
    let mut total_written = 0_u64;

    // Fetch EXT-X-MAP init segment if present on the first segment
    if let Some(first) = media_playlist.segments.first()
        && let Some(map_uri) = &first.map_uri
    {
        let init_bytes = if let Some(br) = &first.map_byte_range {
            http.get_range_bytes(
                map_uri,
                br.offset,
                br.offset + br.length - 1,
                headers,
                cancel,
            )
            .await?
        } else {
            http.get_bytes(map_uri, headers, cancel).await?
        };
        if let Some(limit) = config.max_filesize
            && init_bytes.len() as u64 > limit
        {
            drop(writer);
            let _ = std::fs::remove_file(part_path);
            return Err(DownloadError::FileTooLarge {
                limit,
                actual: init_bytes.len() as u64,
            });
        }
        writer.write_all(&init_bytes)?;
        total_written += init_bytes.len() as u64;
        progress.add_bytes(init_bytes.len() as u64, progress_cb);
    }

    let key_cache: Arc<Mutex<HashMap<String, [u8; 16]>>> = Arc::new(Mutex::new(HashMap::new()));
    let segments = Arc::new(media_playlist.segments);
    let frag_retries = config.fragment_retries;

    let written_segments = match run_ordered_segment_pipeline(
        total_segments,
        config.concurrent_fragments,
        total_written,
        config.max_filesize,
        &mut writer,
        &progress,
        progress_cb,
        cancel,
        |idx| -> SegmentFetchFuture {
            let seg = segments[idx].clone();
            let http = http.clone();
            let headers = headers.clone();
            let key_cache = Arc::clone(&key_cache);
            let cancel = cancel.clone();
            Box::pin(async move {
                fetch_and_decrypt_hls_segment(
                    &seg,
                    &http,
                    &headers,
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
            drop(writer);
            if matches!(e, DownloadError::FileTooLarge { .. }) {
                let _ = std::fs::remove_file(part_path);
            }
            return Err(e);
        }
    };

    total_written += written_segments;
    drop(writer);

    finalize_part_file(part_path, dest_path, config.overwrite)?;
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
    headers: &BTreeMap<String, String>,
    key_cache: &Arc<Mutex<HashMap<String, [u8; 16]>>>,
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
                decrypt_aes128_cbc(&raw, &key_bytes, &iv)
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
    headers: &BTreeMap<String, String>,
    max_retries: u32,
    cancel: &CancellationToken,
) -> Result<Bytes, DownloadError> {
    let mut attempts = 0_u32;
    loop {
        let res = if let Some(br) = &seg.byte_range {
            http.get_range_bytes(
                &seg.uri,
                br.offset,
                br.offset + br.length - 1,
                headers,
                cancel,
            )
            .await
        } else {
            http.get_bytes(&seg.uri, headers, cancel).await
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
    headers: &BTreeMap<String, String>,
    http: &HttpClient,
    cache: &Arc<Mutex<HashMap<String, [u8; 16]>>>,
    cancel: &CancellationToken,
) -> Result<[u8; 16], DownloadError> {
    {
        let guard = cache.lock().await;
        if let Some(k) = guard.get(key_uri) {
            return Ok(*k);
        }
    }

    let data = http.get_bytes(key_uri, headers, cancel).await?;
    let key: [u8; 16] = data.as_ref().try_into().map_err(|_| {
        DownloadError::Crypto(format!(
            "AES-128 key from '{key_uri}' has invalid length {}",
            data.len()
        ))
    })?;

    let mut guard = cache.lock().await;
    guard.insert(key_uri.to_owned(), key);
    Ok(key)
}

pub fn decrypt_aes128_cbc(
    ciphertext: &[u8],
    key: &[u8; 16],
    iv: &[u8; 16],
) -> Result<Bytes, DownloadError> {
    let mut buf = ciphertext.to_vec();
    let decryptor = Aes128CbcDec::new(key.into(), iv.into());
    let decrypted = decryptor
        .decrypt_padded_mut::<Pkcs7>(&mut buf)
        .map_err(|e| DownloadError::Crypto(format!("AES-128 CBC PKCS7 decrypt failed: {e}")))?;
    Ok(Bytes::copy_from_slice(decrypted))
}
