use std::process::Command;

use tempfile::TempDir;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;

async fn spawn_test_http_server(video_bytes: Vec<u8>) -> String {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();

    tokio::spawn(async move {
        loop {
            let Ok((mut sock, _)) = listener.accept().await else {
                break;
            };
            let video = video_bytes.clone();
            tokio::spawn(async move {
                let mut buf = [0_u8; 4096];
                let Ok(n) = sock.read(&mut buf).await else {
                    return;
                };
                if n == 0 {
                    return;
                }
                let req = String::from_utf8_lossy(&buf[..n]);
                let first = req.lines().next().unwrap_or("GET / HTTP/1.1");
                let mut parts = first.split_whitespace();
                let method = parts.next().unwrap_or("GET");
                let path = parts.next().unwrap_or("/");

                let (status, ct, body) = match path {
                    "/watch" => {
                        let html = r#"<!doctype html><html><head>
                            <meta property="og:title" content="E2E Sample Video">
                            </head><body><video src="/media/sample.mp4"></video></body></html>"#
                            .to_string();
                        ("200 OK", "text/html; charset=utf-8", html.into_bytes())
                    }
                    "/media/sample.mp4" => ("200 OK", "video/mp4", video),
                    _ => ("404 Not Found", "text/plain", b"not found".to_vec()),
                };

                let head = format!(
                    "HTTP/1.1 {status}\r\nContent-Type: {ct}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    body.len()
                );
                let _ = sock.write_all(head.as_bytes()).await;
                if method != "HEAD" {
                    let _ = sock.write_all(&body).await;
                }
                let _ = sock.shutdown().await;
            });
        }
    });

    format!("http://{addr}")
}

#[test]
fn cli_version_succeeds() {
    let bin = env!("CARGO_BIN_EXE_ytdlprs");
    let out = Command::new(bin).arg("--version").output().unwrap();
    assert!(out.status.success());
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(stdout.contains("ytdlprs"));
}

#[test]
fn cli_list_extractors_prints_all_registered() {
    let bin = env!("CARGO_BIN_EXE_ytdlprs");
    let out = Command::new(bin).arg("--list-extractors").output().unwrap();
    assert!(
        out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let stdout = String::from_utf8_lossy(&out.stdout);
    let names: Vec<&str> = stdout
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .collect();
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
fn cli_help_exposes_phase3_auth_flags() {
    let bin = env!("CARGO_BIN_EXE_ytdlprs");
    let out = Command::new(bin).arg("--help").output().unwrap();
    assert!(out.status.success());
    let stdout = String::from_utf8_lossy(&out.stdout);
    for flag in [
        "--cookies-from-browser",
        "--netrc",
        "--username",
        "--password",
        "--dump-single-json",
        "--skip-download",
        "--playlist-end",
        "--ignore-errors",
        "--ignore-config",
        "--no-warnings",
        "--max-filesize",
        "--postprocessor-args",
    ] {
        assert!(stdout.contains(flag), "missing {flag} in --help output");
    }
}

#[tokio::test]
async fn cli_list_formats_dump_json_and_download() {
    let payload = b"FAKE_MP4_HEADER_AND_STREAM_PAYLOAD_1234567890".to_vec();
    let base = spawn_test_http_server(payload.clone()).await;
    let bin = env!("CARGO_BIN_EXE_ytdlprs");
    let page_url = format!("{base}/watch");

    // 1. -F list formats
    let out_f = tokio::task::spawn_blocking({
        let url = page_url.clone();
        move || Command::new(bin).args(["-F", &url]).output().unwrap()
    })
    .await
    .unwrap();
    assert!(
        out_f.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&out_f.stderr)
    );
    let stdout_f = String::from_utf8_lossy(&out_f.stdout);
    assert!(stdout_f.contains("E2E Sample Video"));
    assert!(stdout_f.contains("generic-0"));

    // 2. -j dump json
    let out_j = tokio::task::spawn_blocking({
        let url = page_url.clone();
        move || Command::new(bin).args(["-j", &url]).output().unwrap()
    })
    .await
    .unwrap();
    assert!(out_j.status.success());
    let json_val: serde_json::Value = serde_json::from_slice(&out_j.stdout).unwrap();
    assert_eq!(json_val["title"], "E2E Sample Video");

    // 3. Actual download into temp directory
    let tmp = TempDir::new().unwrap();
    let out_dl = tokio::task::spawn_blocking({
        let url = page_url.clone();
        let dir = tmp.path().to_path_buf();
        move || {
            Command::new(bin)
                .args([
                    "--no-progress",
                    "-P",
                    dir.to_str().unwrap(),
                    "-o",
                    "%(title)s.%(ext)s",
                    &url,
                ])
                .output()
                .unwrap()
        }
    })
    .await
    .unwrap();
    assert!(
        out_dl.status.success(),
        "download failed: {}",
        String::from_utf8_lossy(&out_dl.stderr)
    );
    let downloaded_path = tmp.path().join("E2E Sample Video.mp4");
    assert_eq!(std::fs::read(&downloaded_path).unwrap(), payload);

    // 4. Absolute -o path + --print after_move:filepath downloads & prints final path
    let tmp_abs = TempDir::new().unwrap();
    let abs_template = tmp_abs.path().join("audio.%(ext)s");
    let out_print = tokio::task::spawn_blocking({
        let url = page_url.clone();
        let tpl = abs_template.to_string_lossy().into_owned();
        move || {
            Command::new(bin)
                .args([
                    "--ignore-config",
                    "--no-warnings",
                    "--no-progress",
                    "--write-info-json",
                    "-o",
                    &tpl,
                    "--print",
                    "after_move:filepath",
                    "--",
                    &url,
                ])
                .output()
                .unwrap()
        }
    })
    .await
    .unwrap();
    assert!(
        out_print.status.success(),
        "print+download failed: {}",
        String::from_utf8_lossy(&out_print.stderr)
    );
    let printed = String::from_utf8_lossy(&out_print.stdout)
        .lines()
        .last()
        .unwrap_or("")
        .trim()
        .to_owned();
    let expected_audio = tmp_abs.path().join("audio.mp4");
    assert_eq!(std::path::Path::new(&printed), expected_audio);
    assert_eq!(std::fs::read(&expected_audio).unwrap(), payload);
    assert!(tmp_abs.path().join("audio.info.json").is_file());

    // 5. --max-filesize rejects oversized file cleanly
    let tmp_lim = TempDir::new().unwrap();
    let out_lim = tokio::task::spawn_blocking({
        let url = page_url.clone();
        let dir = tmp_lim.path().to_path_buf();
        move || {
            Command::new(bin)
                .args([
                    "--no-progress",
                    "--max-filesize",
                    "10",
                    "-P",
                    dir.to_str().unwrap(),
                    "-o",
                    "too_big.%(ext)s",
                    &url,
                ])
                .output()
                .unwrap()
        }
    })
    .await
    .unwrap();
    assert!(!out_lim.status.success());
    let stderr_lim = String::from_utf8_lossy(&out_lim.stderr).to_ascii_lowercase();
    assert!(
        stderr_lim.contains("max-filesize") || stderr_lim.contains("file is larger"),
        "unexpected stderr: {stderr_lim}"
    );
}
