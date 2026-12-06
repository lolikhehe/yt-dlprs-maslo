# ytdlprs

High-performance Rust rewrite of `yt-dlp`, engineered for minimal startup overhead, low memory usage, and maximum download throughput with pure-Rust in-process JS challenge solving and native MP4/WebM muxing.

## Architecture

Modular 6-crate Cargo workspace (`edition = "2024"`, `rust-version = "1.91"`, `#![forbid(unsafe_code)]`):

- `ytdlprs-core` — Domain models (`MediaInfo`, `Format`, `Protocol`), yt-dlp `-f` format selector DSL parser/evaluator, `-S` format sorter, `-I`/`--playlist-items` slice parser (`1,3,5-10`, `2:8:2`, `-2:`, `4:1:-1`), output template renderer (`-o`) with cross-platform/Windows filename sanitization, download archive persistence, and zero-panic HLS (`M3U8`) + DASH (`MPD`) manifest parsers.
- `ytdlprs-http` — Connection-pooled HTTP/2 + `rustls` client (`reqwest`), Netscape `cookies.txt` loader, exponential backoff retry policy with `Retry-After` support, and async token-bucket rate limiter (`-r`).
- `ytdlprs-extract` — `O(1)` host-indexed `ExtractorRegistry` with 6 built-in extractors (`youtube`, `vimeo`, `twitch`, `soundcloud`, `reddit`, `generic`), YouTube InnerTube + HTML `ytInitialData` playlist extraction, and 3-tier JS challenge solver (`NativeSignatureSolver` + in-process `boa_engine` sandbox + optional Node/Deno fallback).
- `ytdlprs-download` — Multi-connection ranged HTTP downloader with per-chunk `.part.state` crash-safe resume, bounded sliding-window parallel HLS/DASH fragment pipeline with AES-128-CBC decryption (`EXT-X-KEY`), concurrent video+audio fetching, and lock-free atomic progress reporting.
- `ytdlprs-post` — Pure-Rust lossless ISO-BMFF MP4 (`mp4_mux`) and EBML WebM (`webm_mux`) muxers for zero-`ffmpeg` adaptive stream merging, plus `ffmpeg` auto-discovery (`PATH` and `--ffmpeg-location`) fallback for fragmented MP4, remuxing (`--remux-video`), and audio extraction (`-x`).
- `ytdlprs-cli` — `yt-dlp`-compatible CLI binary (`ytdlprs`) with `--list-extractors`, `-F` format tables, `-j` JSON dump, `-I`/`--playlist-items`, `--flat-playlist`, `--no-playlist`, `--max-downloads`, `--js-runtime`, `--no-pure-rust-mux`, `indicatif` progress bars, `--progress-json` NDJSON events, and graceful `Ctrl-C` cancellation.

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
```

## Development & Verification

```powershell
cargo fmt --all --check
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace
```

## Roadmap (Next)

- Additional site extractors & authenticated API adapters
- OS browser cookie decryption (DPAPI / Keychain / Secret Service)
- Fragmented ISO-BMFF (`moof`/`mvex`) pure-Rust muxing support
