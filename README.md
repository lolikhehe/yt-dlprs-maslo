# ytdlprs

High-performance Rust rewrite of `yt-dlp`, engineered for minimal startup overhead, low memory usage, and maximum download throughput.

## Architecture

Modular 6-crate Cargo workspace (`edition = "2024"`, `#![forbid(unsafe_code)]`):

- `ytdlprs-core` — Domain models (`MediaInfo`, `Format`, `Protocol`), yt-dlp `-f` format selector DSL parser/evaluator, `-S` format sorter, output template renderer (`-o`) with cross-platform/Windows filename sanitization, download archive persistence, and zero-panic HLS (`M3U8`) + DASH (`MPD`) manifest parsers.
- `ytdlprs-http` — Connection-pooled HTTP/2 + `rustls` client (`reqwest`), Netscape `cookies.txt` loader, exponential backoff retry policy with `Retry-After` support, and async token-bucket rate limiter (`-r`).
- `ytdlprs-extract` — `O(1)` host-indexed `ExtractorRegistry`, multi-client YouTube InnerTube extractor (`ANDROID_VR`, `IOS`, `ANDROID`, `TVHTML5`, `WEB` + `ytInitialPlayerResponse` HTML fallback), and Generic extractor (`.m3u8`, `.mpd`, direct media via `HEAD`, OpenGraph, JSON-LD `VideoObject`, HTML5 `<video>`).
- `ytdlprs-download` — Multi-connection ranged HTTP downloader with per-chunk `.part.state` crash-safe resume, bounded sliding-window parallel HLS/DASH fragment pipeline with AES-128-CBC decryption (`EXT-X-KEY`), concurrent video+audio fetching, and lock-free atomic progress reporting.
- `ytdlprs-post` — `ffmpeg` auto-discovery (`PATH` and `--ffmpeg-location`), zero-copy stream muxing (`-c copy`), container remuxing, and audio extraction (`-x`).
- `ytdlprs-cli` — `yt-dlp`-compatible CLI binary (`ytdlprs`) with `-F` format tables, `-j` JSON dump, `indicatif` progress bars, `--progress-json` NDJSON events, and graceful `Ctrl-C` cancellation.

## Build & Run

```powershell
cargo build --release
.\target\release\ytdlprs.exe --help
```

### Usage Examples

```powershell
# Download best quality (merges best video + best audio when ffmpeg is installed)
ytdlprs "https://www.youtube.com/watch?v=dQw4w9WgXcQ"

# List available formats
ytdlprs -F "https://www.youtube.com/watch?v=dQw4w9WgXcQ"

# Custom format selector, 16 concurrent fragments, 8 HTTP range connections
ytdlprs -f "bv*[height<=1080]+ba/b" -N 16 --connections 8 -o "%(uploader)s - %(title)s [%(id)s].%(ext)s" <URL>

# Extract audio as MP3 with rate limit and download archive
ytdlprs -x --audio-format mp3 -r 5M --download-archive archive.txt <URL>
```

## Development & Verification

```powershell
cargo fmt --all --check
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace
```

## Roadmap (Phase 2)

- Embedded JS runtime (`boa` / `rquickjs` or Deno/Node bridge) for YouTube signature & `n`-parameter deciphering
- Playlist & channel pagination extractors + additional site extractors
- OS browser cookie decryption (DPAPI / Keychain / Secret Service)
- Native pure-Rust MP4/WebM muxer fallback when `ffmpeg` is not installed
