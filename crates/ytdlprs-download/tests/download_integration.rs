use std::collections::HashMap;
use std::fmt::Write as _;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use aes::Aes128;
use cbc::Encryptor;
use cbc::cipher::{BlockEncryptMut, KeyIvInit, block_padding::Pkcs7};
use tempfile::TempDir;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;
use tokio_util::sync::CancellationToken;
use ytdlprs_core::{Format, Protocol};
use ytdlprs_download::resume::{HttpResumeState, save_state_atomic, state_path_for};
use ytdlprs_download::{DownloadConfig, DownloadEngine};
use ytdlprs_http::{HttpClient, HttpClientConfig, RetryPolicy};

type Aes128CbcEnc = Encryptor<Aes128>;

#[derive(Clone)]
struct MockResponse {
    status: u16,
    content_type: String,
    body: Vec<u8>,
    accept_ranges: bool,
}

async fn spawn_mock_server<F>(handler: F) -> String
where
    F: Fn(&str, &str, &HashMap<String, String>) -> MockResponse + Send + Sync + 'static,
{
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let handler = Arc::new(handler);

    tokio::spawn(async move {
        loop {
            let Ok((mut socket, _)) = listener.accept().await else {
                break;
            };
            let handler = Arc::clone(&handler);
            tokio::spawn(async move {
                let mut buf = [0_u8; 8192];
                let Ok(n) = socket.read(&mut buf).await else {
                    return;
                };
                if n == 0 {
                    return;
                }
                let req = String::from_utf8_lossy(&buf[..n]);
                let mut lines = req.lines();
                let first = lines.next().unwrap_or("GET / HTTP/1.1");
                let mut parts = first.split_whitespace();
                let method = parts.next().unwrap_or("GET");
                let path = parts.next().unwrap_or("/");

                let mut headers = HashMap::new();
                for line in lines {
                    if let Some((k, v)) = line.split_once(':') {
                        headers.insert(k.trim().to_ascii_lowercase(), v.trim().to_owned());
                    }
                }

                let resp = handler(method, path, &headers);
                let mut status_code = resp.status;
                let mut body = resp.body;
                let mut extra_headers = String::new();

                if resp.accept_ranges {
                    extra_headers.push_str("Accept-Ranges: bytes\r\n");
                }

                if status_code == 200
                    && resp.accept_ranges
                    && let Some(range_hdr) = headers.get("range")
                    && let Some(spec) = range_hdr.strip_prefix("bytes=")
                    && let Some((start_s, end_s)) = spec.split_once('-')
                    && let Ok(start) = start_s.parse::<usize>()
                {
                    let total = body.len();
                    let end = if end_s.is_empty() {
                        total.saturating_sub(1)
                    } else {
                        end_s.parse::<usize>().unwrap_or(total - 1).min(total - 1)
                    };
                    if start <= end && end < total {
                        status_code = 206;
                        let _ = write!(
                            extra_headers,
                            "Content-Range: bytes {start}-{end}/{total}\r\n"
                        );
                        body = body[start..=end].to_vec();
                    }
                }

                let reason = match status_code {
                    200 => "OK",
                    206 => "Partial Content",
                    404 => "Not Found",
                    503 => "Service Unavailable",
                    _ => "Status",
                };

                let head = format!(
                    "HTTP/1.1 {status_code} {reason}\r\nContent-Type: {}\r\nContent-Length: {}\r\nConnection: close\r\n{}\r\n",
                    resp.content_type,
                    body.len(),
                    extra_headers
                );
                let _ = socket.write_all(head.as_bytes()).await;
                if method != "HEAD" {
                    let _ = socket.write_all(&body).await;
                }
                let _ = socket.shutdown().await;
            });
        }
    });

    format!("http://{addr}")
}

fn fast_http_client() -> HttpClient {
    HttpClient::new(&HttpClientConfig {
        retry_policy: RetryPolicy {
            max_retries: 4,
            base_delay: Duration::from_millis(10),
            max_delay: Duration::from_millis(50),
        },
        ..Default::default()
    })
    .unwrap()
}

#[tokio::test]
async fn multi_connection_ranged_http_download_matches_payload() {
    let payload: Vec<u8> = (0..128 * 1024).map(|i| (i % 251) as u8).collect();
    let payload_clone = payload.clone();
    let range_hits = Arc::new(AtomicUsize::new(0));
    let range_hits_clone = Arc::clone(&range_hits);

    let base = spawn_mock_server(move |method, path, headers| {
        if path != "/file.bin" {
            return MockResponse {
                status: 404,
                content_type: "text/plain".into(),
                body: vec![],
                accept_ranges: false,
            };
        }
        if method == "GET" && headers.contains_key("range") {
            range_hits_clone.fetch_add(1, Ordering::SeqCst);
        }
        MockResponse {
            status: 200,
            content_type: "application/octet-stream".into(),
            body: payload_clone.clone(),
            accept_ranges: true,
        }
    })
    .await;

    let tmp = TempDir::new().unwrap();
    let dest = tmp.path().join("out.bin");
    let engine = DownloadEngine::new(
        fast_http_client(),
        DownloadConfig {
            connections: 4,
            min_chunk_size: 32 * 1024,
            ..Default::default()
        },
    );

    let fmt = Format {
        format_id: "0".into(),
        ext: "bin".into(),
        url: format!("{base}/file.bin"),
        protocol: Protocol::Http,
        filesize: Some(payload.len() as u64),
        ..Default::default()
    };

    let bytes = engine
        .download_format(&fmt, &dest, None, &CancellationToken::new())
        .await
        .unwrap();
    assert_eq!(bytes as usize, payload.len());
    assert_eq!(range_hits.load(Ordering::SeqCst), 4);
    assert_eq!(std::fs::read(&dest).unwrap(), payload);
}

#[tokio::test]
async fn resumes_interrupted_ranged_http_download() {
    let payload: Vec<u8> = (0..96 * 1024).map(|i| ((i * 7) % 256) as u8).collect();
    let payload_clone = payload.clone();
    let range_headers_seen = Arc::new(tokio::sync::Mutex::new(Vec::<String>::new()));
    let range_seen_clone = Arc::clone(&range_headers_seen);

    let base = spawn_mock_server(move |method, _path, headers| {
        if method == "GET"
            && let Some(r) = headers.get("range")
            && let Ok(mut guard) = range_seen_clone.try_lock()
        {
            guard.push(r.clone());
        }
        MockResponse {
            status: 200,
            content_type: "application/octet-stream".into(),
            body: payload_clone.clone(),
            accept_ranges: true,
        }
    })
    .await;

    let tmp = TempDir::new().unwrap();
    let dest = tmp.path().join("resumed.bin");
    let part = tmp.path().join("resumed.bin.part");
    let state_path = state_path_for(&part);

    // Pre-seed half-completed .part and .part.state
    let mut state = HttpResumeState::split_range(payload.len() as u64, 2);
    let mut initial_part = vec![0_u8; payload.len()];
    let c0_half = (state.chunks[0].end - state.chunks[0].start).div_ceil(2);
    initial_part[..c0_half as usize].copy_from_slice(&payload[..c0_half as usize]);
    state.chunks[0].written = c0_half;
    std::fs::write(&part, &initial_part).unwrap();
    save_state_atomic(&state_path, &state).unwrap();

    let engine = DownloadEngine::new(
        fast_http_client(),
        DownloadConfig {
            connections: 2,
            min_chunk_size: 32 * 1024,
            continue_dl: true,
            ..Default::default()
        },
    );

    let fmt = Format {
        format_id: "0".into(),
        ext: "bin".into(),
        url: format!("{base}/resumed.bin"),
        protocol: Protocol::Http,
        ..Default::default()
    };

    engine
        .download_format(&fmt, &dest, None, &CancellationToken::new())
        .await
        .unwrap();

    assert_eq!(std::fs::read(&dest).unwrap(), payload);
    assert!(!part.exists());
    assert!(!state_path.exists());
}

#[tokio::test]
async fn parallel_hls_with_aes128_and_init_map() {
    let key: [u8; 16] = *b"0123456789abcdef";
    let iv: [u8; 16] = [0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 42];
    let init_bytes = b"INIT_MP4_HEADER_".to_vec();
    let seg0_plain = b"segment_zero_payload_data_000001".to_vec();
    let seg1_plain = b"segment_one_payload_data__000002".to_vec();

    let enc = |plain: &[u8]| -> Vec<u8> {
        let mut buf = vec![0_u8; plain.len() + 16];
        buf[..plain.len()].copy_from_slice(plain);
        let ct = Aes128CbcEnc::new((&key).into(), (&iv).into())
            .encrypt_padded_mut::<Pkcs7>(&mut buf, plain.len())
            .unwrap();
        ct.to_vec()
    };

    let seg0_enc = enc(&seg0_plain);
    let seg1_enc = enc(&seg1_plain);

    let m3u8 = "#EXTM3U\n#EXT-X-VERSION:7\n#EXT-X-TARGETDURATION:6\n#EXT-X-MAP:URI=\"init.mp4\"\n#EXT-X-KEY:METHOD=AES-128,URI=\"key.bin\",IV=0x0000000000000000000000000000002A\n#EXTINF:5.0,\nseg0.ts\n#EXTINF:5.0,\nseg1.ts\n#EXT-X-ENDLIST\n".to_string();

    let base = spawn_mock_server(move |_method, path, _headers| match path {
        "/media.m3u8" => MockResponse {
            status: 200,
            content_type: "application/vnd.apple.mpegurl".into(),
            body: m3u8.as_bytes().to_vec(),
            accept_ranges: false,
        },
        "/init.mp4" => MockResponse {
            status: 200,
            content_type: "video/mp4".into(),
            body: init_bytes.clone(),
            accept_ranges: false,
        },
        "/key.bin" => MockResponse {
            status: 200,
            content_type: "application/octet-stream".into(),
            body: key.to_vec(),
            accept_ranges: false,
        },
        "/seg0.ts" => MockResponse {
            status: 200,
            content_type: "video/mp2t".into(),
            body: seg0_enc.clone(),
            accept_ranges: false,
        },
        "/seg1.ts" => MockResponse {
            status: 200,
            content_type: "video/mp2t".into(),
            body: seg1_enc.clone(),
            accept_ranges: false,
        },
        _ => MockResponse {
            status: 404,
            content_type: "text/plain".into(),
            body: vec![],
            accept_ranges: false,
        },
    })
    .await;

    let tmp = TempDir::new().unwrap();
    let dest = tmp.path().join("hls.mp4");
    let engine = DownloadEngine::new(fast_http_client(), DownloadConfig::default());
    let fmt = Format {
        format_id: "hls-0".into(),
        ext: "mp4".into(),
        url: format!("{base}/media.m3u8"),
        protocol: Protocol::Hls,
        ..Default::default()
    };

    engine
        .download_format(&fmt, &dest, None, &CancellationToken::new())
        .await
        .unwrap();

    let mut expected = b"INIT_MP4_HEADER_".to_vec();
    expected.extend_from_slice(&seg0_plain);
    expected.extend_from_slice(&seg1_plain);
    assert_eq!(std::fs::read(&dest).unwrap(), expected);
}

#[tokio::test]
async fn parallel_dash_segment_template_download() {
    let init = b"DASH_INIT_".to_vec();
    let s1 = b"CHUNK_1_".to_vec();
    let s2 = b"CHUNK_2_".to_vec();

    let mpd = r#"<MPD type="static" mediaPresentationDuration="PT4S">
  <Period>
    <AdaptationSet mimeType="video/mp4">
      <SegmentTemplate initialization="init-$RepresentationID$.mp4" media="seg-$Number$.m4s" timescale="1000" duration="2000" startNumber="1"/>
      <Representation id="v1" bandwidth="1000000" width="1280" height="720"/>
    </AdaptationSet>
  </Period>
</MPD>"#;

    let base = spawn_mock_server(move |_method, path, _headers| match path {
        "/stream.mpd" => MockResponse {
            status: 200,
            content_type: "application/dash+xml".into(),
            body: mpd.as_bytes().to_vec(),
            accept_ranges: false,
        },
        "/init-v1.mp4" => MockResponse {
            status: 200,
            content_type: "video/mp4".into(),
            body: init.clone(),
            accept_ranges: false,
        },
        "/seg-1.m4s" => MockResponse {
            status: 200,
            content_type: "video/mp4".into(),
            body: s1.clone(),
            accept_ranges: false,
        },
        "/seg-2.m4s" => MockResponse {
            status: 200,
            content_type: "video/mp4".into(),
            body: s2.clone(),
            accept_ranges: false,
        },
        _ => MockResponse {
            status: 404,
            content_type: "text/plain".into(),
            body: vec![],
            accept_ranges: false,
        },
    })
    .await;

    let tmp = TempDir::new().unwrap();
    let dest = tmp.path().join("dash.mp4");
    let engine = DownloadEngine::new(fast_http_client(), DownloadConfig::default());
    let fmt = Format {
        format_id: "dash-v1".into(),
        ext: "mp4".into(),
        url: format!("{base}/stream.mpd"),
        manifest_url: Some(format!("{base}/stream.mpd")),
        protocol: Protocol::Dash,
        ..Default::default()
    };

    engine
        .download_format(&fmt, &dest, None, &CancellationToken::new())
        .await
        .unwrap();

    assert_eq!(std::fs::read(&dest).unwrap(), b"DASH_INIT_CHUNK_1_CHUNK_2_");
}

#[tokio::test]
async fn retries_on_transient_503() {
    let get_count = Arc::new(AtomicUsize::new(0));
    let get_count_clone = Arc::clone(&get_count);
    let body = b"RECOVERED_PAYLOAD".to_vec();
    let body_clone = body.clone();

    let base = spawn_mock_server(move |method, _path, _headers| {
        if method == "GET" && get_count_clone.fetch_add(1, Ordering::SeqCst) == 0 {
            return MockResponse {
                status: 503,
                content_type: "text/plain".into(),
                body: b"busy".to_vec(),
                accept_ranges: false,
            };
        }
        MockResponse {
            status: 200,
            content_type: "application/octet-stream".into(),
            body: body_clone.clone(),
            accept_ranges: false,
        }
    })
    .await;

    let tmp = TempDir::new().unwrap();
    let dest = tmp.path().join("retry.bin");
    let engine = DownloadEngine::new(fast_http_client(), DownloadConfig::default());
    let fmt = Format {
        format_id: "0".into(),
        ext: "bin".into(),
        url: format!("{base}/retry.bin"),
        protocol: Protocol::Http,
        ..Default::default()
    };

    engine
        .download_format(&fmt, &dest, None, &CancellationToken::new())
        .await
        .unwrap();
    assert_eq!(std::fs::read(&dest).unwrap(), body);
    assert!(get_count.load(Ordering::SeqCst) >= 2);
}
