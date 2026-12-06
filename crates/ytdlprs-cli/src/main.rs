mod cli;
mod output;

use std::collections::BTreeMap;
use std::io::{self, BufRead};
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::sync::Arc;
use std::time::Duration;

use clap::Parser;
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

#[tokio::main]
async fn main() -> ExitCode {
    let args = match Args::try_parse() {
        Ok(a) => a,
        Err(e) => {
            let code = if e.use_stderr() { 2 } else { 0 };
            let _ = e.print();
            return ExitCode::from(code);
        }
    };

    init_tracing(args.quiet, args.verbose);

    match run(args).await {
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

async fn run(args: Args) -> Result<(), String> {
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

    let ffmpeg = Ffmpeg::discover(args.ffmpeg_location.as_deref());
    let sort_spec = args
        .format_sort
        .as_deref()
        .map(FormatSortSpec::parse)
        .transpose()
        .map_err(|e| e.to_string())?;
    let template = OutputTemplate::parse(&args.output).map_err(|e| e.to_string())?;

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
    };

    let engine = DownloadEngine::new(http.clone(), dl_config);
    let extract_opts = ExtractOptions {
        playlist_items: args.playlist_items.clone(),
        no_playlist: args.no_playlist,
        ..Default::default()
    };
    let progress_cb = make_progress_callback(args.quiet, args.no_progress, args.progress_json);

    let mut archive = args
        .download_archive
        .as_deref()
        .map(DownloadArchive::load)
        .transpose()
        .map_err(|e| e.to_string())?;

    let cancel = CancellationToken::new();
    let cancel_signal = cancel.clone();
    tokio::spawn(async move {
        if tokio::signal::ctrl_c().await.is_ok() {
            cancel_signal.cancel();
        }
    });

    let mut completed_count = 0_usize;

    for url in urls {
        if cancel.is_cancelled() {
            return Err("interrupted by user".to_owned());
        }
        if let Some(max_dl) = args.max_downloads
            && completed_count >= max_dl
        {
            break;
        }

        let extracted = registry
            .extract_url(&url, &http, &extract_opts, &cancel)
            .await
            .map_err(|e| e.to_string())?;

        match extracted {
            ExtractResult::Video(info) => {
                process_video(
                    *info,
                    &args,
                    ffmpeg.as_ref(),
                    sort_spec.as_ref(),
                    &template,
                    &http,
                    &engine,
                    progress_cb.as_ref(),
                    archive.as_mut(),
                    &cancel,
                )
                .await?;
                completed_count += 1;
            }
            ExtractResult::Playlist(pl) => {
                let selected_entries: Vec<_> = if let Some(ref pi) = playlist_items {
                    pi.select_indices(pl.entries.len())
                        .into_iter()
                        .filter_map(|idx| pl.entries.get(idx).cloned())
                        .collect()
                } else {
                    pl.entries
                };

                if !args.quiet {
                    eprintln!(
                        "[playlist] {}: {} entries (selected {})",
                        pl.title,
                        selected_entries.len(),
                        selected_entries.len()
                    );
                }

                for entry in selected_entries {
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

                    let item = registry
                        .extract_url(&entry.url, &http, &extract_opts, &cancel)
                        .await
                        .map_err(|e| e.to_string())?;
                    if let ExtractResult::Video(info) = item {
                        process_video(
                            *info,
                            &args,
                            ffmpeg.as_ref(),
                            sort_spec.as_ref(),
                            &template,
                            &http,
                            &engine,
                            progress_cb.as_ref(),
                            archive.as_mut(),
                            &cancel,
                        )
                        .await?;
                        completed_count += 1;
                    }
                }
            }
        }
    }

    Ok(())
}

#[allow(clippy::too_many_arguments)]
async fn process_video(
    mut info: MediaInfo,
    args: &Args,
    ffmpeg: Option<&Ffmpeg>,
    sort_spec: Option<&FormatSortSpec>,
    template: &OutputTemplate,
    http: &HttpClient,
    engine: &DownloadEngine,
    progress_cb: Option<&ytdlprs_download::ProgressCallback>,
    mut archive: Option<&mut DownloadArchive>,
    cancel: &CancellationToken,
) -> Result<(), String> {
    sort_formats(&mut info.formats, sort_spec);

    if let Some(arch) = archive.as_deref()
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

    if args.dump_json {
        let json = serde_json::to_string_pretty(&info).map_err(|e| e.to_string())?;
        println!("{json}");
        return Ok(());
    }

    if args.get_title {
        println!("{}", info.title);
    }

    let use_native_mux = !args.no_pure_rust_mux;
    let selector_str = if let Some(explicit) = &args.format {
        explicit.as_str()
    } else if ffmpeg.is_some() || use_native_mux {
        "bv*[ext=mp4]+ba[ext=m4a]/bv*[ext=webm]+ba[ext=webm]/b/bv*+ba"
    } else {
        if !args.quiet && !args.simulate && !args.get_url && !args.get_title && !args.get_filename {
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

    if let Some(print_tmpl) = &args.print_template {
        let tmpl = OutputTemplate::parse(print_tmpl).map_err(|e| e.to_string())?;
        let rendered = tmpl.render(&info, None, args.restrict_filenames, args.windows_filenames);
        println!("{}", rendered.display());
    }

    for selection in selections {
        let target_ext = resolve_output_ext(&selection, args);
        let rel_path = template.render(
            &info,
            Some(&target_ext),
            args.restrict_filenames,
            args.windows_filenames,
        );
        let dest_path = match &args.paths {
            Some(base) => base.join(&rel_path),
            None => rel_path,
        };

        if args.get_filename {
            println!("{}", dest_path.display());
        }

        if args.simulate
            || args.get_url
            || args.get_title
            || args.get_filename
            || args.print_template.is_some()
        {
            continue;
        }

        if !args.quiet && !args.progress_json {
            eprintln!("[download] Destination: {}", dest_path.display());
        }

        let outcome = engine
            .download_selection(&selection, &dest_path, progress_cb, cancel)
            .await
            .map_err(|e| e.to_string())?;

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
                    let ff = ffmpeg.ok_or_else(|| {
                        "merging these separate video and audio formats requires ffmpeg (install ffmpeg or pass --ffmpeg-location)".to_owned()
                    })?;
                    ff.merge_streams(&video_path, &audio_path, &final_path)
                        .await
                        .map_err(|e| e.to_string())?;
                }
                let _ = tokio::fs::remove_file(&video_path).await;
                let _ = tokio::fs::remove_file(&audio_path).await;
                final_path
            }
        };

        if let Some(remux_ext) = &args.remux_video {
            let ff = ffmpeg.ok_or_else(|| "--remux-video requires ffmpeg".to_owned())?;
            let remuxed = produced_path.with_extension(remux_ext);
            if remuxed != produced_path {
                ff.remux(&produced_path, &remuxed)
                    .await
                    .map_err(|e| e.to_string())?;
                let _ = tokio::fs::remove_file(&produced_path).await;
                produced_path = remuxed;
            }
        }

        if args.extract_audio {
            let ff = ffmpeg.ok_or_else(|| "-x/--extract-audio requires ffmpeg".to_owned())?;
            let out_ext = if args.audio_format.eq_ignore_ascii_case("best") {
                "m4a"
            } else {
                args.audio_format.as_str()
            };
            let audio_out = produced_path.with_extension(out_ext);
            ff.extract_audio(
                &produced_path,
                &audio_out,
                &args.audio_format,
                &args.audio_quality,
            )
            .await
            .map_err(|e| e.to_string())?;
            if audio_out != produced_path {
                let _ = tokio::fs::remove_file(&produced_path).await;
                produced_path = audio_out;
            }
        }

        write_sidecars(&info, &produced_path, args, http, cancel).await?;

        if let Some(arch) = archive.as_deref_mut() {
            arch.record(&info.extractor, &info.id)
                .map_err(|e| e.to_string())?;
        }
    }

    Ok(())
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
        if let Ok(bytes) = http.get_bytes(&thumb.url, &info.http_headers, cancel).await {
            tokio::fs::write(&thumb_path, bytes)
                .await
                .map_err(|e| e.to_string())?;
        }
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
            if !want_all && !wanted.iter().any(|w| w == &lang.to_ascii_lowercase()) {
                continue;
            }
            if let Some(track) = tracks.first()
                && let Ok(bytes) = http.get_bytes(&track.url, &info.http_headers, cancel).await
            {
                let sub_path = replace_or_append_ext(media_path, &format!("{lang}.{}", track.ext));
                tokio::fs::write(&sub_path, bytes)
                    .await
                    .map_err(|e| e.to_string())?;
            }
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
