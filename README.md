# ytdlprs

High-performance Rust rewrite of `yt-dlp`, engineered for minimal startup overhead, low memory usage, and maximum download throughput with pure-Rust in-process JS challenge solving and native MP4/WebM muxing.

## Architecture

Modular 6-crate Cargo workspace (`edition = "2024"`, `rust-version = "1.91"`, `#![forbid(unsafe_code)]`):

- `ytdlprs-core` — Domain models (`MediaInfo`, `Format`, `Protocol`), yt-dlp `-f` format selector DSL parser/evaluator, `-S` format sorter, `-I`/`--playlist-items` slice parser (`1,3,5-10`, `2:8:2`, `-2:`, `4:1:-1`), output template renderer (`-o`) with cross-platform/Windows filename sanitization, download archive persistence, and zero-panic HLS (`M3U8`) + DASH (`MPD`) manifest parsers.
- `ytdlprs-http` — Connection-pooled HTTP/2 + `rustls` client (`reqwest`), Netscape `cookies.txt` loader, OS browser cookie decryption (`--cookies-from-browser` via Windows DPAPI + `ring` AES-256-GCM / macOS Keychain / Linux Secret Service with a pure-Rust SQLite3 format-3 + WAL reader), `.netrc` / `_netrc` + `-u`/`-p` credential resolution, exponential backoff retry policy with `Retry-After` support, and async token-bucket rate limiter (`-r`).
- `ytdlprs-extract` — `O(1)` host-indexed `ExtractorRegistry` with 11 built-in extractors (`youtube`, `vimeo`, `twitch`, `soundcloud`, `reddit`, `tiktok`, `instagram`, `twitter`, `dailymotion`, `bandcamp`, `generic`), `ytsearchN:`/`scsearchN:` search queries, authenticated API adapters (`SAPISIDHASH` for YouTube InnerTube, `X-CSRFToken` for Instagram, `ct0`/guest-token for Twitter/X), YouTube InnerTube + `lockupViewModel` playlist extraction, and 3-tier JS challenge solver (`NativeSignatureSolver` + in-process `boa_engine` sandbox + optional Node/Deno fallback).
- `ytdlprs-download` — Multi-connection ranged HTTP downloader with bounded `Range` probing (`HEAD` 403 fallback), `--max-filesize` enforcement, per-chunk `.part.state` crash-safe resume, bounded sliding-window parallel HLS/DASH fragment pipeline with AES-128-CBC decryption (`EXT-X-KEY`), concurrent video+audio fetching, and lock-free atomic progress reporting.
- `ytdlprs-post` — Pure-Rust lossless ISO-BMFF MP4 (`mp4_mux`, supporting both classic `moov`/`mdat` and fragmented `moof`/`mvex` DASH/fMP4 streams) and EBML WebM (`webm_mux`) muxers for zero-`ffmpeg` adaptive stream merging, plus `ffmpeg` auto-discovery (`PATH`, `--ffmpeg-location`, `--postprocessor-args`) fallback for remuxing (`--remux-video`) and audio extraction (`-x`).
- `ytdlprs-cli` — `yt-dlp`-compatible CLI binary (`ytdlprs`) with `--list-extractors`, `-F` format tables, `-j`/`-J` (`--dump-single-json`), `-I`/`--playlist-items`, `--playlist-end`, `--flat-playlist`, `--no-playlist`, `--skip-download`, `--ignore-errors`, `--max-downloads`, `--max-filesize`, `--print after_move:filepath`, `--js-runtime`, `--no-pure-rust-mux`, `--cookies`, `--cookies-from-browser`, `-n`/`--netrc`, `-u`/`--username`, `-p`/`--password`, `indicatif` progress bars, `--progress-json` NDJSON events, and graceful `Ctrl-C` cancellation.

## Build & Run

```powershell
cargo build --release
.\target\release\ytdlprs.exe --help
```

### Usage Examples

```powershell
# List built-in extractors
ytdlprs --list-extractors

# Download best quality (merges MP4+M4A or WebM+WebM natively in pure Rust without ffmpeg)
ytdlprs "https://www.youtube.com/watch?v=dQw4w9WgXcQ"

# List available formats
ytdlprs -F "https://www.youtube.com/watch?v=dQw4w9WgXcQ"

# Playlist slice with flat listing or capped downloads
ytdlprs -I "1:10:2" --max-downloads 5 "https://www.youtube.com/playlist?list=..."
ytdlprs --flat-playlist -j "https://www.youtube.com/playlist?list=..."

# Custom format selector, 16 concurrent fragments, 8 HTTP range connections
ytdlprs -f "bv*[height<=1080]+ba/b" -N 16 --connections 8 -o "%(uploader)s - %(title)s [%(id)s].%(ext)s" <URL>

# Extract audio as MP3 with rate limit and download archive (uses ffmpeg)
ytdlprs -x --audio-format mp3 -r 5M --download-archive archive.txt <URL>

# Authenticated extraction using browser cookies or .netrc
ytdlprs --cookies-from-browser chrome "https://www.youtube.com/watch?v=..."
ytdlprs -n "https://www.instagram.com/reel/..."
```

## Development & Verification

```powershell
cargo fmt --all --check
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace
```
