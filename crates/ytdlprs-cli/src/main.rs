mod cli;
mod output;

use std::collections::BTreeMap;
use std::io::{self, BufRead};
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::sync::{Arc, OnceLock};
use std::time::Duration;

use clap::Parser;
use tokio::sync::Semaphore;
use tokio::task::JoinSet;
use tokio_util::sync::CancellationToken;
use tracing_subscriber::EnvFilter;
use ytdlprs_core::{
    DownloadArchive, DownloadSelection, FormatSortSpec, MediaInfo, OutputTemplate, PlaylistItems,
    select_formats, sort_formats,
};
use ytdlprs_download::{DownloadConfig, DownloadEngine, DownloadOutcome};
use ytdlprs_extract::{
    CompositeJsSolver, ExtractOptions, ExtractResult, ExtractorRegistry, JsRuntimeMode,
};
use ytdlprs_http::{DEFAULT_USER_AGENT, HttpClient, HttpClientConfig, RetryPolicy};
use ytdlprs_post::{Ffmpeg, native_mux_if_supported};

use crate::cli::Args;
use crate::output::{make_progress_callback, parse_rate, print_format_table};

struct LazyFfmpeg {
    explicit: Option<PathBuf>,
    cached: OnceLock<Option<Ffmpeg>>,
}

impl LazyFfmpeg {
    fn new(explicit: Option<PathBuf>) -> Self {
        Self {
            explicit,
            cached: OnceLock::new(),
        }
    }

    fn get(&self) -> Option<&Ffmpeg> {
        self.cached
            .get_or_init(|| Ffmpeg::discover(self.explicit.as_deref()))
            .as_ref()
    }
}

enum CompiledPrintExpr {
    Filepath,
    WithFilepathPlaceholder(String),
    Template(OutputTemplate),
}

fn compile_print_expressions(templates: &[String]) -> Result<Vec<CompiledPrintExpr>, String> {
    let mut compiled = Vec::with_capacity(templates.len());
    for raw in templates {
        let expr = strip_print_when_prefix(raw.trim());
        if expr.eq_ignore_ascii_case("filepath") || expr.eq_ignore_ascii_case("filename") {
            compiled.push(CompiledPrintExpr::Filepath);
        } else if expr.contains("%(filepath)s") || expr.contains("%(filename)s") {
            compiled.push(CompiledPrintExpr::WithFilepathPlaceholder(expr.to_owned()));
        } else {
            let tmpl = OutputTemplate::parse(expr).map_err(|e| e.to_string())?;
            compiled.push(CompiledPrintExpr::Template(tmpl));
        }
    }
    Ok(compiled)
}

fn main() -> ExitCode {
    let args = match Args::try_parse() {
        Ok(a) => a,
        Err(e) => {
            let code = if e.use_stderr() { 2 } else { 0 };
            let _ = e.print();
            return ExitCode::from(code);
        }
    };

    init_tracing(args.quiet, args.verbose);

    match run(args) {
        Ok(()) => ExitCode::SUCCESS,
        Err(err) => {
            eprintln!("ERROR: {err}");
            ExitCode::from(1)
        }
    }
}

fn init_tracing(quiet: bool, verbose: bool) {
    let default_level = if verbose {
        "debug"
    } else if quiet {
        "error"
    } else {
        "warn"
    };
    let filter =
        EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new(default_level));
    let _ = tracing_subscriber::fmt()
        .with_env_filter(filter)
        .with_writer(io::stderr)
        .try_init();
}

fn run(args: Args) -> Result<(), String> {
    let js_mode = JsRuntimeMode::parse(&args.js_runtime).ok_or_else(|| {
        format!(
            "invalid --js-runtime '{}'; expected one of: auto, embedded, node, deno, none",
            args.js_runtime
        )
    })?;
    let js_solver = Arc::new(CompositeJsSolver::new(js_mode));
    let registry = ExtractorRegistry::with_js_solver(js_solver);

    if args.list_extractors {
        for name in registry.list_extractor_names() {
            println!("{name}");
        }
        return Ok(());
    }

    let playlist_items = args
        .playlist_items
        .as_deref()
        .map(PlaylistItems::parse)
        .transpose()
        .map_err(|e| e.to_string())?;

    let urls = collect_urls(&args)?;
    if urls.is_empty() {
        return Err("you must provide at least one URL (or --batch-file)".to_owned());
    }

    let rate_limit_bytes_per_sec = args.limit_rate.as_deref().map(parse_rate).transpose()?;
    let max_filesize = args.max_filesize.as_deref().map(parse_rate).transpose()?;
    let ffmpeg_extra_args = parse_postprocessor_args(&args.postprocessor_arguments);

    let mut default_headers = BTreeMap::new();
    if let Some(referer) = &args.referer {
        default_headers.insert("Referer".to_owned(), referer.clone());
    }
    for raw in &args.add_headers {
        let (k, v) = raw
            .split_once(':')
            .ok_or_else(|| format!("invalid --add-header '{raw}'; expected 'Field:Value'"))?;
        default_headers.insert(k.trim().to_owned(), v.trim().to_owned());
    }

    let sort_spec = args
        .format_sort
        .as_deref()
        .map(FormatSortSpec::parse)
        .transpose()
        .map_err(|e| e.to_string())?;
    let template = OutputTemplate::parse(&args.output).map_err(|e| e.to_string())?;
    let compiled_prints = compile_print_expressions(&args.print_templates)?;

    let worker_threads = std::thread::available_parallelism().map_or(2, |n| n.get().min(4));
    let rt = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(worker_threads)
        .enable_all()
        .build()
        .map_err(|e| format!("failed to build async runtime: {e}"))?;

    rt.block_on(run_async(
        args,
        registry,
        playlist_items,
        urls,
        rate_limit_bytes_per_sec,
        max_filesize,
        ffmpeg_extra_args,
        default_headers,
        sort_spec,
        template,
        compiled_prints,
    ))
}

#[allow(clippy::too_many_arguments)]
async fn run_async(
    args: Args,
    registry: ExtractorRegistry,
    playlist_items: Option<PlaylistItems>,
    urls: Vec<String>,
    rate_limit_bytes_per_sec: Option<u64>,
    max_filesize: Option<u64>,
    ffmpeg_extra_args: Vec<String>,
    default_headers: BTreeMap<String, String>,
    sort_spec: Option<FormatSortSpec>,
    template: OutputTemplate,
    compiled_prints: Vec<CompiledPrintExpr>,
) -> Result<(), String> {
    let http_config = HttpClientConfig {
        user_agent: args
            .user_agent
            .clone()
            .unwrap_or_else(|| DEFAULT_USER_AGENT.to_owned()),
        proxy: args.proxy.clone(),
        force_ipv4: args.force_ipv4,
        socket_timeout: Duration::from_secs(args.socket_timeout.max(1)),
        connect_timeout: Duration::from_secs(10),
        default_headers,
        cookies_file: args.cookies.clone(),
        cookies_from_browser: args.cookies_from_browser.clone(),
        netrc: args.netrc,
        username: args.username.clone(),
        password: args.password.clone(),
        rate_limit_bytes_per_sec,
        retry_policy: RetryPolicy {
            max_retries: args.retries,
            ..Default::default()
        },
    };
    let http = HttpClient::new(&http_config).map_err(|e| e.to_string())?;
    let ffmpeg = LazyFfmpeg::new(args.ffmpeg_location.clone());

    let overwrite = if args.force_overwrites {
        true
    } else {
        !args.no_overwrites
    };

    let dl_config = DownloadConfig {
        connections: args.connections.max(1),
        concurrent_fragments: args.concurrent_fragments.max(1),
        min_chunk_size: 2 * 1024 * 1024,
        continue_dl: args.continue_dl,
        no_part: args.no_part,
        retries: args.retries,
        fragment_retries: args.fragment_retries,
        overwrite,
        max_filesize,
    };

    let engine = DownloadEngine::new(http.clone(), dl_config);
    let mut extract_opts = ExtractOptions {
        playlist_items: args.playlist_items.clone(),
        no_playlist: args.no_playlist,
        ..Default::default()
    };
    apply_extractor_args(&args.extractor_overrides, &mut extract_opts);
    let progress_cb = make_progress_callback(args.quiet, args.no_progress, args.progress_json);

    let mut archive = match args.download_archive.clone() {
        Some(path) => {
            let loaded = tokio::task::spawn_blocking(move || DownloadArchive::load(&path))
                .await
                .map_err(|e| format!("failed to join archive load task: {e}"))?
                .map_err(|e| e.to_string())?;
            Some(loaded)
        }
        None => None,
    };

    let cancel = CancellationToken::new();
    let cancel_signal = cancel.clone();
    tokio::spawn(async move {
        if tokio::signal::ctrl_c().await.is_ok() {
            cancel_signal.cancel();
        }
    });

    let mut completed_count = 0_usize;
    let mut last_ignored_error: Option<String> = None;

    for url in urls {
        if cancel.is_cancelled() {
            return Err("interrupted by user".to_owned());
        }
        if let Some(max_dl) = args.max_downloads
            && completed_count >= max_dl
        {
            break;
        }

        let extracted = match registry
            .extract_url(&url, &http, &extract_opts, &cancel)
            .await
        {
            Ok(res) => res,
            Err(err) if args.ignore_errors => {
                if !args.quiet {
                    eprintln!("ERROR: {err}");
                }
                last_ignored_error = Some(err.to_string());
                continue;
            }
            Err(err) => return Err(err.to_string()),
        };

        match extracted {
            ExtractResult::Video(info) => {
                let res = run_video_with_youtube_403_fallback(
                    *info,
                    &url,
                    &registry,
                    &extract_opts,
                    &args,
                    &ffmpeg,
                    &ffmpeg_extra_args,
                    sort_spec.as_ref(),
                    &template,
                    &compiled_prints,
                    &http,
                    &engine,
                    progress_cb.as_ref(),
                    &mut archive,
                    &cancel,
                )
                .await;
                match res {
                    Ok(()) => completed_count += 1,
                    Err(e) if args.ignore_errors => {
                        if !args.quiet {
                            eprintln!("ERROR: {e}");
                        }
                        last_ignored_error = Some(e);
                    }
                    Err(e) => return Err(e),
                }
            }
            ExtractResult::Playlist(mut pl) => {
                if let Some(end) = args.playlist_end {
                    pl.entries.truncate(end);
                }
                let selected_entries: Vec<_> = if let Some(ref pi) = playlist_items {
                    pi.select_indices(pl.entries.len())
                        .into_iter()
                        .filter_map(|idx| pl.entries.get(idx).cloned())
                        .collect()
                } else {
                    pl.entries
                };
                pl.entries = selected_entries;
                pl.playlist_count = Some(pl.entries.len());

                if args.dump_single_json {
                    let json = serde_json::to_string(&pl).map_err(|e| e.to_string())?;
                    println!("{json}");
                    continue;
                }

                if pl.entries.is_empty()
                    && args.write_info_json
                    && !args.flat_playlist
                    && !args.simulate
                    && !args.skip_download
                {
                    let stub_info = MediaInfo {
                        id: pl.id.clone(),
                        extractor: pl.extractor.clone(),
                        extractor_key: pl.extractor_key.clone(),
                        title: pl.title.clone(),
                        webpage_url: pl.webpage_url.clone(),
                        original_url: pl.webpage_url.clone(),
                        ext: "m4a".into(),
                        ..Default::default()
                    };
                    let rel = template.render(
                        &stub_info,
                        Some("m4a"),
                        args.restrict_filenames,
                        args.windows_filenames,
                    );
                    let dest = match &args.paths {
                        Some(base) => base.join(&rel),
                        None => rel,
                    };
                    let info_path = replace_or_append_ext(&dest, "info.json");
                    if let Some(parent) = info_path.parent()
                        && !parent.as_os_str().is_empty()
                    {
                        let _ = tokio::fs::create_dir_all(parent).await;
                    }
                    let json = serde_json::to_vec_pretty(&pl).map_err(|e| e.to_string())?;
                    tokio::fs::write(&info_path, json)
                        .await
                        .map_err(|e| e.to_string())?;
                    continue;
                }

                if !args.quiet && !args.flat_playlist {
                    eprintln!(
                        "[playlist] {}: {} entries (selected {})",
                        pl.title,
                        pl.entries.len(),
                        pl.entries.len()
                    );
                }

                for entry in pl.entries {
                    if cancel.is_cancelled() {
                        return Err("interrupted by user".to_owned());
                    }
                    if let Some(max_dl) = args.max_downloads
                        && completed_count >= max_dl
                    {
                        break;
                    }

                    if args.flat_playlist {
                        if args.dump_json {
                            let line = serde_json::to_string(&entry).map_err(|e| e.to_string())?;
                            println!("{line}");
                        } else if args.get_url {
                            println!("{}", entry.url);
                        } else if args.get_title {
                            println!("{}", entry.title.as_deref().unwrap_or(&entry.id));
                        } else {
                            println!(
                                "{} ({})",
                                entry.title.as_deref().unwrap_or(&entry.id),
                                entry.url
                            );
                        }
                        completed_count += 1;
                        continue;
                    }

                    let item = match registry
                        .extract_url(&entry.url, &http, &extract_opts, &cancel)
                        .await
                    {
                        Ok(res) => res,
                        Err(e) if args.ignore_errors => {
                            if !args.quiet {
                                eprintln!("ERROR: {e}");
                            }
                            last_ignored_error = Some(e.to_string());
                            continue;
                        }
                        Err(e) => return Err(e.to_string()),
                    };
                    if let ExtractResult::Video(info) = item {
                        let res = run_video_with_youtube_403_fallback(
                            *info,
                            &entry.url,
                            &registry,
                            &extract_opts,
                            &args,
                            &ffmpeg,
                            &ffmpeg_extra_args,
                            sort_spec.as_ref(),
                            &template,
                            &compiled_prints,
                            &http,
                            &engine,
                            progress_cb.as_ref(),
                            &mut archive,
                            &cancel,
                        )
                        .await;
                        match res {
                            Ok(()) => completed_count += 1,
                            Err(e) if args.ignore_errors => {
                                if !args.quiet {
                                    eprintln!("ERROR: {e}");
                                }
                                last_ignored_error = Some(e);
                            }
                            Err(e) => return Err(e),
                        }
                    }
                }
            }
        }
    }

    if completed_count == 0
        && let Some(err) = last_ignored_error
    {
        return Err(err);
    }

    Ok(())
}

#[allow(clippy::too_many_arguments)]
async fn run_video_with_youtube_403_fallback(
    info: MediaInfo,
    url: &str,
    registry: &ExtractorRegistry,
    extract_opts: &ExtractOptions,
    args: &Args,
    ffmpeg: &LazyFfmpeg,
    ffmpeg_extra_args: &[String],
    sort_spec: Option<&FormatSortSpec>,
    template: &OutputTemplate,
    compiled_prints: &[CompiledPrintExpr],
    http: &HttpClient,
    engine: &DownloadEngine,
    progress_cb: Option<&ytdlprs_download::ProgressCallback>,
    archive: &mut Option<DownloadArchive>,
    cancel: &CancellationToken,
) -> Result<(), String> {
    let is_youtube = info.extractor == "youtube";
    let initial_ua = info.http_headers.get("User-Agent").cloned();
    let first_res = process_video(
        info,
        args,
        ffmpeg,
        ffmpeg_extra_args,
        sort_spec,
        template,
        compiled_prints,
        http,
        engine,
        progress_cb,
        archive,
        cancel,
    )
    .await;

    match first_res {
        Ok(()) => Ok(()),
        Err(err)
            if is_youtube
                && extract_opts.youtube_clients.is_empty()
                && err.contains("HTTP status 403") =>
        {
            let mut last_err = err;
            for &client_key in ytdlprs_extract::extractors::youtube::DEFAULT_FALLBACK_CLIENT_KEYS {
                if ytdlprs_extract::extractors::youtube::client_user_agent_for_key(client_key)
                    .is_some_and(|ua| initial_ua.as_deref() == Some(ua))
                {
                    continue;
                }
                if !args.quiet && !args.no_warnings {
                    eprintln!(
                        "WARNING: YouTube CDN returned 403; retrying with fallback client '{client_key}'"
                    );
                }
                let mut fallback_opts = extract_opts.clone();
                fallback_opts.youtube_clients = vec![client_key.to_owned()];
                let Ok(ExtractResult::Video(fallback_info)) = registry
                    .extract_url(url, http, &fallback_opts, cancel)
                    .await
                else {
                    continue;
                };
                match process_video(
                    *fallback_info,
                    args,
                    ffmpeg,
                    ffmpeg_extra_args,
                    sort_spec,
                    template,
                    compiled_prints,
                    http,
                    engine,
                    progress_cb,
                    archive,
                    cancel,
                )
                .await
                {
                    Ok(()) => return Ok(()),
                    Err(next_err) if next_err.contains("HTTP status 403") => {
                        last_err = next_err;
                    }
                    Err(next_err) if next_err.contains("no matching format found") => {}
                    Err(next_err) => return Err(next_err),
                }
            }
            Err(last_err)
        }
        Err(err) => Err(err),
    }
}

#[allow(clippy::too_many_arguments)]
async fn process_video(
    mut info: MediaInfo,
    args: &Args,
    ffmpeg: &LazyFfmpeg,
    ffmpeg_extra_args: &[String],
    sort_spec: Option<&FormatSortSpec>,
    template: &OutputTemplate,
    compiled_prints: &[CompiledPrintExpr],
    http: &HttpClient,
    engine: &DownloadEngine,
    progress_cb: Option<&ytdlprs_download::ProgressCallback>,
    archive: &mut Option<DownloadArchive>,
    cancel: &CancellationToken,
) -> Result<(), String> {
    sort_formats(&mut info.formats, sort_spec);

    if let Some(arch) = archive.as_ref()
        && arch.contains(&info.extractor, &info.id)
    {
        if !args.quiet {
            eprintln!(
                "[download] {} has already been recorded in archive",
                info.id
            );
        }
        return Ok(());
    }

    if args.list_formats {
        print_format_table(&info);
        return Ok(());
    }

    if args.dump_json || args.dump_single_json {
        let json = serde_json::to_string_pretty(&info).map_err(|e| e.to_string())?;
        println!("{json}");
        return Ok(());
    }

    if args.get_title {
        println!("{}", info.title);
    }

    let skip_dl = args.simulate || args.skip_download;
    let use_native_mux = !args.no_pure_rust_mux;
    let selector_str = if let Some(explicit) = &args.format {
        explicit.as_str()
    } else if use_native_mux || ffmpeg.get().is_some() {
        "bv*[ext=mp4]+ba[ext=m4a]/bv*[ext=webm]+ba[ext=webm]/b/bv*+ba"
    } else {
        if !args.quiet
            && !args.no_warnings
            && !skip_dl
            && !args.get_url
            && !args.get_title
            && !args.get_filename
        {
            eprintln!(
                "WARNING: ffmpeg not found and pure-Rust mux disabled; falling back to single-file best format"
            );
        }
        "b/bv*+ba"
    };

    let selections = select_formats(&info.formats, selector_str, sort_spec).map_err(|e| {
        format!(
            "format selection '{selector_str}' failed for {}: {e}",
            info.id
        )
    })?;

    if args.get_url {
        for sel in &selections {
            match sel {
                DownloadSelection::Single(f) => println!("{}", f.url),
                DownloadSelection::Merge { video, audio } => {
                    println!("{}", video.url);
                    println!("{}", audio.url);
                }
            }
        }
    }

    for mut selection in selections {
        let mut target_ext = resolve_output_ext(&selection, args);
        let mut dest_path = render_dest_path(&info, &target_ext, args, template);

        if args.get_filename {
            println!("{}", dest_path.display());
        }

        if skip_dl || args.get_url || args.get_title || args.get_filename {
            print_expressions(compiled_prints, &info, &dest_path)?;
            continue;
        }

        let outcome = loop {
            if let Some(limit) = engine.config().max_filesize {
                let known_total = match &selection {
                    DownloadSelection::Single(f) => f.effective_filesize(),
                    DownloadSelection::Merge { video, audio } => video
                        .effective_filesize()
                        .and_then(|v| audio.effective_filesize().map(|a| v + a)),
                };
                if let Some(actual) = known_total
                    && actual > limit
                {
                    return Err(format!(
                        "file is larger than max-filesize ({actual} bytes > {limit} bytes)"
                    ));
                }
            }

            if !args.quiet && !args.progress_json {
                eprintln!("[download] Destination: {}", dest_path.display());
            }

            match engine
                .download_selection(&selection, &dest_path, progress_cb, cancel)
                .await
            {
                Ok(out) => break out,
                Err(ytdlprs_download::DownloadError::Unsupported(reason)) => {
                    let failed_ids: Vec<String> = match &selection {
                        DownloadSelection::Single(f) => vec![f.format_id.clone()],
                        DownloadSelection::Merge { video, audio } => {
                            vec![video.format_id.clone(), audio.format_id.clone()]
                        }
                    };
                    info.formats
                        .retain(|f| !failed_ids.iter().any(|id| id == &f.format_id));
                    if let Ok(mut alt) = select_formats(&info.formats, selector_str, sort_spec)
                        && let Some(next_sel) = alt.drain(..).next()
                    {
                        if !args.quiet && !args.no_warnings {
                            let next_id = match &next_sel {
                                DownloadSelection::Single(f) => f.format_id.as_str(),
                                DownloadSelection::Merge { audio, .. } => audio.format_id.as_str(),
                            };
                            eprintln!("WARNING: {reason}; falling back to format {next_id}");
                        }
                        selection = next_sel;
                        target_ext = resolve_output_ext(&selection, args);
                        dest_path = render_dest_path(&info, &target_ext, args, template);
                        continue;
                    }
                    return Err(ytdlprs_download::DownloadError::Unsupported(reason).to_string());
                }
                Err(e) => return Err(e.to_string()),
            }
        };

        let mut produced_path = match outcome {
            DownloadOutcome::Single { path, .. } => path,
            DownloadOutcome::NeedsMerge {
                video_path,
                audio_path,
                final_path,
                ..
            } => {
                let muxed_natively = if args.no_pure_rust_mux {
                    false
                } else {
                    native_mux_if_supported(&video_path, &audio_path, &final_path)
                        .await
                        .map_err(|e| e.to_string())?
                };
                if muxed_natively {
                    if !args.quiet && !args.progress_json {
                        eprintln!(
                            "[mux] Pure-Rust container merge -> {}",
                            final_path.display()
                        );
                    }
                } else {
                    let ff = ffmpeg.get().ok_or_else(|| {
                        "merging these separate video and audio formats requires ffmpeg (install ffmpeg or pass --ffmpeg-location)".to_owned()
                    })?;
                    ff.merge_streams_with_args(
                        &video_path,
                        &audio_path,
                        &final_path,
                        ffmpeg_extra_args,
                    )
                    .await
                    .map_err(|e| e.to_string())?;
                }
                let _ = tokio::fs::remove_file(&video_path).await;
                let _ = tokio::fs::remove_file(&audio_path).await;
                final_path
            }
        };

        if let Some(remux_ext) = &args.remux_video {
            let ff = ffmpeg
                .get()
                .ok_or_else(|| "--remux-video requires ffmpeg".to_owned())?;
            let remuxed = produced_path.with_extension(remux_ext);
            if remuxed != produced_path {
                ff.remux_with_args(&produced_path, &remuxed, ffmpeg_extra_args)
                    .await
                    .map_err(|e| e.to_string())?;
                let _ = tokio::fs::remove_file(&produced_path).await;
                produced_path = remuxed;
            }
        }

        if args.extract_audio {
            let ff = ffmpeg
                .get()
                .ok_or_else(|| "-x/--extract-audio requires ffmpeg".to_owned())?;
            let out_ext = if args.audio_format.eq_ignore_ascii_case("best") {
                "m4a"
            } else {
                args.audio_format.as_str()
            };
            let audio_out = produced_path.with_extension(out_ext);
            if audio_out == produced_path {
                let tmp_in = produced_path.with_extension(format!("pre_extract.{out_ext}"));
                tokio::fs::rename(&produced_path, &tmp_in)
                    .await
                    .map_err(|e| e.to_string())?;
                ff.extract_audio_with_args(
                    &tmp_in,
                    &audio_out,
                    &args.audio_format,
                    &args.audio_quality,
                    ffmpeg_extra_args,
                )
                .await
                .map_err(|e| e.to_string())?;
                let _ = tokio::fs::remove_file(&tmp_in).await;
            } else {
                ff.extract_audio_with_args(
                    &produced_path,
                    &audio_out,
                    &args.audio_format,
                    &args.audio_quality,
                    ffmpeg_extra_args,
                )
                .await
                .map_err(|e| e.to_string())?;
                let _ = tokio::fs::remove_file(&produced_path).await;
            }
            produced_path = audio_out;
        }

        write_sidecars(&info, &produced_path, args, http, cancel).await?;
        print_expressions(compiled_prints, &info, &produced_path)?;

        if let Some(mut arch) = archive.take() {
            let extractor = info.extractor.clone();
            let id = info.id.clone();
            let (arch, res) = tokio::task::spawn_blocking(move || {
                let res = arch.record(&extractor, &id);
                (arch, res)
            })
            .await
            .map_err(|e| format!("failed to join archive record task: {e}"))?;
            *archive = Some(arch);
            res.map_err(|e| e.to_string())?;
        }
    }

    Ok(())
}

fn print_expressions(
    templates: &[CompiledPrintExpr],
    info: &MediaInfo,
    filepath: &Path,
) -> Result<(), String> {
    for expr in templates {
        let out = match expr {
            CompiledPrintExpr::Filepath => filepath.display().to_string(),
            CompiledPrintExpr::WithFilepathPlaceholder(raw) => {
                let fp = filepath.display().to_string();
                let replaced = raw
                    .replace("%(filepath)s", &fp)
                    .replace("%(filename)s", &fp);
                let tmpl = OutputTemplate::parse(&replaced).map_err(|e| e.to_string())?;
                tmpl.render(info, None, false, false).display().to_string()
            }
            CompiledPrintExpr::Template(tmpl) => {
                tmpl.render(info, None, false, false).display().to_string()
            }
        };
        println!("{out}");
    }
    Ok(())
}

fn strip_print_when_prefix(raw: &str) -> &str {
    for prefix in [
        "after_move:",
        "post_process:",
        "before_dl:",
        "pre_process:",
        "after_filter:",
        "after_video:",
        "video:",
        "playlist:",
    ] {
        if let Some(rest) = raw.strip_prefix(prefix) {
            return rest.trim();
        }
    }
    raw
}

fn parse_postprocessor_args(raw_list: &[String]) -> Vec<String> {
    let mut out = Vec::new();
    for item in raw_list {
        let trimmed = item.trim();
        if trimmed.is_empty() {
            continue;
        }
        let body = if let Some((target, rest)) = trimmed.split_once(':') {
            let target_lower = target.trim().to_ascii_lowercase();
            if target_lower == "ffmpeg" || target_lower.starts_with("ffmpeg+") {
                rest
            } else {
                continue;
            }
        } else {
            trimmed
        };
        for tok in body.split_whitespace() {
            out.push(tok.to_owned());
        }
    }
    out
}

async fn write_sidecars(
    info: &MediaInfo,
    media_path: &Path,
    args: &Args,
    http: &HttpClient,
    cancel: &CancellationToken,
) -> Result<(), String> {
    if args.write_info_json {
        let info_path = replace_or_append_ext(media_path, "info.json");
        let data = serde_json::to_vec_pretty(info).map_err(|e| e.to_string())?;
        tokio::fs::write(&info_path, data)
            .await
            .map_err(|e| e.to_string())?;
    }

    let mut download_jobs: Vec<(String, PathBuf)> = Vec::new();

    if args.write_thumbnail
        && let Some(thumb) = info.thumbnails.last()
    {
        let ext = thumb
            .url
            .split('?')
            .next()
            .and_then(|p| p.rsplit('.').next())
            .filter(|e| matches!(*e, "jpg" | "jpeg" | "png" | "webp"))
            .unwrap_or("jpg");
        let thumb_path = replace_or_append_ext(media_path, ext);
        download_jobs.push((thumb.url.clone(), thumb_path));
    }

    if args.write_subs {
        let want_all = args.sub_langs.eq_ignore_ascii_case("all");
        let wanted: Vec<String> = args
            .sub_langs
            .split(',')
            .map(|s| s.trim().to_ascii_lowercase())
            .filter(|s| !s.is_empty())
            .collect();

        for (lang, tracks) in &info.subtitles {
            if !want_all && !wanted.iter().any(|w| w.eq_ignore_ascii_case(lang)) {
                continue;
            }
            if let Some(track) = tracks.first() {
                let sub_path = replace_or_append_ext(media_path, &format!("{lang}.{}", track.ext));
                download_jobs.push((track.url.clone(), sub_path));
            }
        }
    }

    if !download_jobs.is_empty() {
        let sem = Arc::new(Semaphore::new(8));
        let shared_headers = Arc::new(info.http_headers.clone());
        let mut join_set: JoinSet<Result<(), String>> = JoinSet::new();

        for (url, dest_path) in download_jobs {
            let sem_c = Arc::clone(&sem);
            let headers_c = Arc::clone(&shared_headers);
            let http_c = http.clone();
            let cancel_c = cancel.clone();
            join_set.spawn(async move {
                let _permit = sem_c
                    .acquire_owned()
                    .await
                    .map_err(|e| format!("sidecar semaphore closed: {e}"))?;
                if let Ok(bytes) = http_c.get_bytes(&url, &headers_c, &cancel_c).await {
                    tokio::fs::write(&dest_path, bytes)
                        .await
                        .map_err(|e| e.to_string())?;
                }
                Ok(())
            });
        }

        while let Some(res) = join_set.join_next().await {
            res.map_err(|e| format!("sidecar download task failed: {e}"))??;
        }
    }

    Ok(())
}

fn replace_or_append_ext(path: &Path, new_ext: &str) -> PathBuf {
    let parent = path.parent().unwrap_or_else(|| Path::new(""));
    let stem = path
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or("output");
    parent.join(format!("{stem}.{new_ext}"))
}

fn render_dest_path(
    info: &MediaInfo,
    target_ext: &str,
    args: &Args,
    template: &OutputTemplate,
) -> PathBuf {
    let rel_path = template.render(
        info,
        Some(target_ext),
        args.restrict_filenames,
        args.windows_filenames,
    );
    match &args.paths {
        Some(base) => base.join(&rel_path),
        None => rel_path,
    }
}

fn apply_extractor_args(raw_args: &[String], opts: &mut ExtractOptions) {
    for raw in raw_args {
        let Some((extractor, rest)) = raw.split_once(':') else {
            continue;
        };
        if !extractor.trim().eq_ignore_ascii_case("youtube") {
            continue;
        }
        for pair in rest.split(';') {
            let Some((key, val)) = pair.split_once('=') else {
                continue;
            };
            let val = val.trim();
            if val.is_empty() {
                continue;
            }
            match key.trim().to_ascii_lowercase().as_str() {
                "player_client" | "player-client" => {
                    opts.youtube_clients = val
                        .split(',')
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .map(str::to_owned)
                        .collect();
                }
                "po_token" | "po-token" => {
                    opts.youtube_po_token = Some(val.to_owned());
                }
                "visitor_data" | "visitor-data" => {
                    opts.youtube_visitor_data = Some(val.to_owned());
                }
                _ => {}
            }
        }
    }
}

fn resolve_output_ext(selection: &DownloadSelection, args: &Args) -> String {
    if let Some(merge_ext) = &args.merge_output_format
        && matches!(selection, DownloadSelection::Merge { .. })
    {
        return merge_ext.clone();
    }
    selection.primary_ext().to_owned()
}

fn collect_urls(args: &Args) -> Result<Vec<String>, String> {
    let mut urls = args.urls.clone();
    if let Some(batch) = &args.batch_file {
        let reader: Box<dyn BufRead> = if batch == Path::new("-") {
            Box::new(io::BufReader::new(io::stdin()))
        } else {
            let f = std::fs::File::open(batch)
                .map_err(|e| format!("failed to open batch file '{}': {e}", batch.display()))?;
            Box::new(io::BufReader::new(f))
        };
        for line in reader.lines() {
            let line = line.map_err(|e| e.to_string())?;
            let trimmed = line.trim();
            if !trimmed.is_empty() && !trimmed.starts_with('#') {
                urls.push(trimmed.to_owned());
            }
        }
    }
    Ok(urls)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_youtube_extractor_args() {
        let mut opts = ExtractOptions::default();
        apply_extractor_args(
            &[
                "youtube:player_client=ios,android_vr;po_token=ios+tok123;visitor_data=CgTest"
                    .to_owned(),
            ],
            &mut opts,
        );
        assert_eq!(opts.youtube_clients, vec!["ios", "android_vr"]);
        assert_eq!(opts.youtube_po_token.as_deref(), Some("ios+tok123"));
        assert_eq!(opts.youtube_visitor_data.as_deref(), Some("CgTest"));
    }
}
