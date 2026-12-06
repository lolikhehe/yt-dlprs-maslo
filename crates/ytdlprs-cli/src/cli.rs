use std::path::PathBuf;

use clap::{ArgAction, Parser};

#[derive(Debug, Parser)]
#[command(
    name = "ytdlprs",
    version,
    about = "Ultra-fast Rust media extractor and parallel downloader (yt-dlp compatible)",
    after_help = "Examples:\n  ytdlprs https://www.youtube.com/watch?v=dQw4w9WgXcQ\n  ytdlprs -F <URL>\n  ytdlprs -f \"bv*[height<=1080]+ba/b\" -N 16 <URL>"
)]
pub struct Args {
    /// Video or media URLs to process
    #[arg(value_name = "URL")]
    pub urls: Vec<String>,

    /// File containing URLs to download ('-' for stdin)
    #[arg(short = 'a', long = "batch-file", value_name = "FILE")]
    pub batch_file: Option<PathBuf>,

    /// Video format code / selector DSL (e.g. "bv*+ba/b", "137+140", "best[height<=1080]")
    #[arg(short = 'f', long = "format")]
    pub format: Option<String>,

    /// List available formats of each video
    #[arg(short = 'F', long = "list-formats")]
    pub list_formats: bool,

    /// Sort formats by specified fields (e.g. "res:1080,ext:mp4:m4a")
    #[arg(short = 'S', long = "format-sort")]
    pub format_sort: Option<String>,

    /// Container to use when merging formats (mp4, mkv, webm)
    #[arg(long = "merge-output-format")]
    pub merge_output_format: Option<String>,

    /// Simulate and print JSON metadata
    #[arg(short = 'j', long = "dump-json")]
    pub dump_json: bool,

    /// Simulate and print single JSON object for video/playlist
    #[arg(short = 'J', long = "dump-single-json")]
    pub dump_single_json: bool,

    /// Do not download the video and do not write anything to disk
    #[arg(short = 's', long = "simulate")]
    pub simulate: bool,

    /// Do not download the video (but allow writing metadata/info files)
    #[arg(long = "skip-download")]
    pub skip_download: bool,

    /// Simulate, quiet but print URL
    #[arg(long = "get-url")]
    pub get_url: bool,

    /// Simulate, quiet but print title
    #[arg(long = "get-title")]
    pub get_title: bool,

    /// Simulate, quiet but print output filename
    #[arg(long = "get-filename")]
    pub get_filename: bool,

    /// Print given template or field (e.g. `"%(title)s"`, `"after_move:filepath"`)
    #[arg(long = "print", value_name = "TEMPLATE", action = ArgAction::Append)]
    pub print_templates: Vec<String>,

    /// Output filename template
    #[arg(
        short = 'o',
        long = "output",
        default_value = "%(title)s [%(id)s].%(ext)s"
    )]
    pub output: String,

    /// Base directory for downloaded files
    #[arg(short = 'P', long = "paths")]
    pub paths: Option<PathBuf>,

    /// Restrict filenames to ASCII characters
    #[arg(long = "restrict-filenames")]
    pub restrict_filenames: bool,

    /// Force Windows-safe filenames on all platforms
    #[arg(long = "windows-filenames")]
    pub windows_filenames: bool,

    /// Do not overwrite existing files
    #[arg(short = 'w', long = "no-overwrites")]
    pub no_overwrites: bool,

    /// Overwrite all video and metadata files
    #[arg(long = "force-overwrites")]
    pub force_overwrites: bool,

    /// Number of fragments of a dash/hls video to download concurrently
    #[arg(short = 'N', long = "concurrent-fragments", default_value_t = 8)]
    pub concurrent_fragments: usize,

    /// Number of parallel HTTP range connections per file
    #[arg(long = "connections", default_value_t = 8)]
    pub connections: usize,

    /// Maximum download rate in bytes per second (e.g. 50K, 4.2M)
    #[arg(short = 'r', long = "limit-rate")]
    pub limit_rate: Option<String>,

    /// Do not download any videos larger than SIZE (e.g. 50K, 44.6M)
    #[arg(long = "max-filesize", value_name = "SIZE")]
    pub max_filesize: Option<String>,

    /// Number of retries for HTTP downloads
    #[arg(short = 'R', long = "retries", default_value_t = 10)]
    pub retries: u32,

    /// Number of retries for a fragment
    #[arg(long = "fragment-retries", default_value_t = 10)]
    pub fragment_retries: u32,

    /// Resume partially downloaded files (default: true)
    #[arg(short = 'c', long = "continue", default_value_t = true, action = ArgAction::Set)]
    pub continue_dl: bool,

    /// Do not use .part files - write directly into output file
    #[arg(long = "no-part")]
    pub no_part: bool,

    /// Record downloaded video IDs in archive file and skip already downloaded ones
    #[arg(long = "download-archive", value_name = "FILE")]
    pub download_archive: Option<PathBuf>,

    /// HTTP/HTTPS/SOCKS proxy URL
    #[arg(long = "proxy")]
    pub proxy: Option<String>,

    /// Custom User-Agent header
    #[arg(long = "user-agent")]
    pub user_agent: Option<String>,

    /// Custom Referer header
    #[arg(long = "referer")]
    pub referer: Option<String>,

    /// Specify custom HTTP header ('Field:Value')
    #[arg(long = "add-header", value_name = "FIELD:VALUE")]
    pub add_headers: Vec<String>,

    /// Netscape formatted cookies file
    #[arg(long = "cookies", value_name = "FILE")]
    pub cookies: Option<PathBuf>,

    /// Load cookies from browser (`BROWSER[+KEYRING][:PROFILE][::CONTAINER]`)
    #[arg(long = "cookies-from-browser", value_name = "BROWSER")]
    pub cookies_from_browser: Option<String>,

    /// Use .netrc authentication data
    #[arg(short = 'n', long = "netrc")]
    pub netrc: bool,

    /// Login with this account ID
    #[arg(short = 'u', long = "username", value_name = "USERNAME")]
    pub username: Option<String>,

    /// Account password
    #[arg(short = 'p', long = "password", value_name = "PASSWORD")]
    pub password: Option<String>,

    /// Socket timeout in seconds
    #[arg(long = "socket-timeout", default_value_t = 20)]
    pub socket_timeout: u64,

    /// Force all connections via IPv4
    #[arg(short = '4', long = "force-ipv4")]
    pub force_ipv4: bool,

    /// Convert video files to audio-only files
    #[arg(short = 'x', long = "extract-audio")]
    pub extract_audio: bool,

    /// Target audio format for -x (best, mp3, m4a, opus, flac, wav)
    #[arg(long = "audio-format", default_value = "best")]
    pub audio_format: String,

    /// Audio quality for -x (0 best .. 10 worst, or bitrate like 192K)
    #[arg(long = "audio-quality", default_value = "5")]
    pub audio_quality: String,

    /// Remux video into another container (e.g. mp4, mkv, webm)
    #[arg(long = "remux-video")]
    pub remux_video: Option<String>,

    /// Location of the ffmpeg binary or directory containing it
    #[arg(long = "ffmpeg-location")]
    pub ffmpeg_location: Option<PathBuf>,

    /// Give extra arguments to postprocessor (e.g. `"ffmpeg:-threads 4"`)
    #[arg(long = "postprocessor-args", visible_alias = "ppa", value_name = "ARGS", action = ArgAction::Append)]
    pub postprocessor_arguments: Vec<String>,

    /// Write video metadata to a .info.json file
    #[arg(long = "write-info-json")]
    pub write_info_json: bool,

    /// Write thumbnail image to disk
    #[arg(long = "write-thumbnail")]
    pub write_thumbnail: bool,

    /// Write subtitle file
    #[arg(long = "write-subs")]
    pub write_subs: bool,

    /// Languages of the subtitles to download (comma-separated, e.g. "en,uk" or "all")
    #[arg(long = "sub-langs", default_value = "en")]
    pub sub_langs: String,

    /// List all built-in extractors and exit
    #[arg(long = "list-extractors")]
    pub list_extractors: bool,

    /// Comma-separated playlist item indices/slices (e.g. "1,3,5-10", "2:8:2", "-2:")
    #[arg(short = 'I', long = "playlist-items", value_name = "ITEM_SPEC")]
    pub playlist_items: Option<String>,

    /// Playlist video to end at (1-based index)
    #[arg(long = "playlist-end", value_name = "NUMBER")]
    pub playlist_end: Option<usize>,

    /// Download only the video if the URL refers to a video and a playlist
    #[arg(long = "no-playlist")]
    pub no_playlist: bool,

    /// Do not extract the videos of a playlist, only list them
    #[arg(long = "flat-playlist")]
    pub flat_playlist: bool,

    /// Abort after downloading NUMBER files
    #[arg(long = "max-downloads", value_name = "NUMBER")]
    pub max_downloads: Option<usize>,

    /// Continue on download/extraction errors in playlists or batches
    #[arg(short = 'i', long = "ignore-errors")]
    pub ignore_errors: bool,

    /// Do not read configuration files (compatibility no-op)
    #[arg(long = "ignore-config", visible_alias = "no-config")]
    pub ignore_config: bool,

    /// Suppress non-fatal warnings
    #[arg(long = "no-warnings")]
    pub no_warnings: bool,

    /// JavaScript challenge solver runtime (auto, embedded, node, deno, none)
    #[arg(long = "js-runtime", default_value = "auto", value_name = "RUNTIME")]
    pub js_runtime: String,

    /// Disable built-in pure-Rust MP4/WebM muxer and always require ffmpeg for merges
    #[arg(long = "no-pure-rust-mux")]
    pub no_pure_rust_mux: bool,

    /// Pass arguments to extractors (e.g. `"youtube:player_client=ios,android;po_token=..."`)
    #[arg(long = "extractor-args", value_name = "ARGS", action = ArgAction::Append)]
    pub extractor_overrides: Vec<String>,

    /// Activate quiet mode
    #[arg(short = 'q', long = "quiet")]
    pub quiet: bool,

    /// Print debugging information
    #[arg(short = 'v', long = "verbose")]
    pub verbose: bool,

    /// Do not print progress bar
    #[arg(long = "no-progress")]
    pub no_progress: bool,

    /// Emit machine-readable NDJSON progress lines on stdout
    #[arg(long = "progress-json")]
    pub progress_json: bool,
}
