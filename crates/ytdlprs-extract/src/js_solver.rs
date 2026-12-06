use std::collections::{BTreeMap, HashMap};
use std::path::PathBuf;
use std::process::Stdio;
use std::sync::{Arc, OnceLock};
use std::time::Duration;

use boa_engine::{Context, Source};
use regex::Regex;
use tokio::io::AsyncWriteExt;
use tokio::process::Command;
use tokio::sync::Mutex;
use tokio_util::sync::CancellationToken;
use ytdlprs_http::HttpClient;

use crate::traits::{BoxFuture, JsChallengeSolver};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum JsRuntimeMode {
    /// Tier 1 Native Rust sig solver -> Tier 2 In-process Boa JS engine -> Tier 3 Node/Deno
    #[default]
    Auto,
    /// Pure-Rust in-process execution only (Native + Boa)
    Embedded,
    Node,
    Deno,
    None,
}

impl JsRuntimeMode {
    #[must_use]
    pub fn parse(s: &str) -> Option<Self> {
        match s.trim().to_ascii_lowercase().as_str() {
            "auto" => Some(Self::Auto),
            "embedded" | "boa" => Some(Self::Embedded),
            "node" | "nodejs" => Some(Self::Node),
            "deno" => Some(Self::Deno),
            "none" | "off" => Some(Self::None),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SigOp {
    Reverse,
    Splice(usize),
    Swap(usize),
}

#[derive(Debug, Default)]
pub struct NativeSignatureSolver;

impl NativeSignatureSolver {
    #[must_use]
    pub fn solve_signature(player_js: &str, sig: &str) -> Option<String> {
        let ops = extract_sig_ops(player_js)?;
        Some(apply_sig_ops(&ops, sig))
    }
}

fn apply_sig_ops(ops: &[SigOp], sig: &str) -> String {
    let mut chars: Vec<char> = sig.chars().collect();
    for &op in ops {
        match op {
            SigOp::Reverse => chars.reverse(),
            SigOp::Splice(n) => {
                if n < chars.len() {
                    chars.drain(0..n);
                } else {
                    chars.clear();
                }
            }
            SigOp::Swap(idx) => {
                if !chars.is_empty() {
                    let target = idx % chars.len();
                    chars.swap(0, target);
                }
            }
        }
    }
    chars.into_iter().collect()
}

fn extract_sig_ops(js: &str) -> Option<Vec<SigOp>> {
    static SIG_FN_RE: OnceLock<Regex> = OnceLock::new();
    static HELPER_OBJ_RE: OnceLock<Regex> = OnceLock::new();
    static CALL_RE: OnceLock<Regex> = OnceLock::new();

    let sig_fn_re = SIG_FN_RE.get_or_init(|| {
        Regex::new(r#"(?s)(?:function\s+[A-Za-z0-9_$]+|[A-Za-z0-9_$]+\s*=\s*function)\s*\(([A-Za-z0-9_$]+)\)\s*\{\s*([A-Za-z0-9_$]+)\s*=\s*([A-Za-z0-9_$]+)\.split\(""\);([^}]+?);\s*return\s+([A-Za-z0-9_$]+)\.join\(""\)\s*;?\s*\}"#)
            .expect("valid sig_fn_re")
    });

    let body = sig_fn_re.captures_iter(js).find_map(|caps| {
        let param = caps.get(1)?.as_str();
        let lhs = caps.get(2)?.as_str();
        let rhs = caps.get(3)?.as_str();
        let ret = caps.get(5)?.as_str();
        if param == lhs && param == rhs && param == ret {
            Some(caps.get(4)?.as_str())
        } else {
            None
        }
    })?;

    let call_re = CALL_RE.get_or_init(|| {
        Regex::new(r"([A-Za-z0-9_$]+)\.([A-Za-z0-9_$]+)\([^,]+,\s*(\d+)\)").expect("valid call_re")
    });

    let mut calls: Vec<(&str, &str, usize)> = Vec::new();
    for c in call_re.captures_iter(body) {
        let obj = c.get(1)?.as_str();
        let method = c.get(2)?.as_str();
        let arg: usize = c.get(3)?.as_str().parse().ok()?;
        calls.push((obj, method, arg));
    }
    if calls.is_empty() {
        return None;
    }

    let helper_name = calls[0].0;
    let obj_body = find_helper_object_body(js, helper_name)?;

    let method_re = HELPER_OBJ_RE.get_or_init(|| {
        Regex::new(r"(?s)([A-Za-z0-9_$]+)\s*:\s*function\([^)]*\)\s*\{([^}]*)\}").expect("regex")
    });

    let mut method_kinds: HashMap<&str, SigOpKind> = HashMap::new();
    for m in method_re.captures_iter(obj_body) {
        let mname = m.get(1)?.as_str();
        let mbody = m.get(2)?.as_str();
        let kind = if mbody.contains("reverse()") {
            SigOpKind::Reverse
        } else if mbody.contains("splice(") {
            SigOpKind::Splice
        } else {
            SigOpKind::Swap
        };
        method_kinds.insert(mname, kind);
    }

    let mut ops = Vec::with_capacity(calls.len());
    for (_, mname, arg) in calls {
        match method_kinds.get(mname)? {
            SigOpKind::Reverse => ops.push(SigOp::Reverse),
            SigOpKind::Splice => ops.push(SigOp::Splice(arg)),
            SigOpKind::Swap => ops.push(SigOp::Swap(arg)),
        }
    }
    Some(ops)
}

#[derive(Debug, Clone, Copy)]
enum SigOpKind {
    Reverse,
    Splice,
    Swap,
}

fn find_helper_object_body<'a>(js: &'a str, helper_name: &str) -> Option<&'a str> {
    let mut search_from = 0_usize;
    while let Some(rel) = js[search_from..].find("var") {
        let var_pos = search_from + rel;
        search_from = var_pos + 3;
        // Must have whitespace right after `var`
        let rest = &js[var_pos + 3..];
        let after_ws = rest.trim_start();
        if after_ws.len() == rest.len() {
            continue;
        }
        let Some(after_name) = after_ws.strip_prefix(helper_name) else {
            continue;
        };
        let after_eq = after_name.trim_start();
        let Some(after_eq) = after_eq.strip_prefix('=') else {
            continue;
        };
        let after_brace = after_eq.trim_start();
        let Some(body_start) = after_brace.strip_prefix('{') else {
            continue;
        };
        if let Some(end_idx) = body_start.find("};") {
            return Some(&body_start[..end_idx]);
        }
    }
    None
}

struct CompiledPlayer {
    sig_ops: Option<Vec<SigOp>>,
    sig_fn_code: Option<String>,
    n_fn_code: Option<String>,
}

impl CompiledPlayer {
    fn from_js(js: &str) -> Self {
        let sig_ops = extract_sig_ops(js);
        let sig_fn_code = if sig_ops.is_some() {
            None
        } else {
            extract_sig_function_code(js)
        };
        let n_fn_code = extract_n_function_code(js);
        Self {
            sig_ops,
            sig_fn_code,
            n_fn_code,
        }
    }
}

struct BoaJob {
    script: String,
    reply: tokio::sync::oneshot::Sender<Option<String>>,
}

fn boa_worker_tx() -> &'static tokio::sync::mpsc::Sender<BoaJob> {
    static WORKER: OnceLock<tokio::sync::mpsc::Sender<BoaJob>> = OnceLock::new();
    WORKER.get_or_init(|| {
        let (tx, mut rx) = tokio::sync::mpsc::channel::<BoaJob>(32);
        let _ = std::thread::Builder::new()
            .name("ytdlprs-boa".into())
            .spawn(move || {
                let mut ctx = Context::default();
                ctx.runtime_limits_mut().set_loop_iteration_limit(200_000);
                ctx.runtime_limits_mut().set_recursion_limit(256);
                while let Some(job) = rx.blocking_recv() {
                    let result = match ctx.eval(Source::from_bytes(&job.script)) {
                        Ok(val) if val.is_string() => val
                            .to_string(&mut ctx)
                            .ok()
                            .map(|s| s.to_std_string_escaped()),
                        _ => None,
                    };
                    let _ = job.reply.send(result);
                }
            });
        tx
    })
}

#[derive(Debug, Clone)]
enum DiscoveredRuntime {
    Node(PathBuf),
    Deno(PathBuf),
}

#[must_use]
pub fn eval_in_boa(script: &str) -> Option<String> {
    let mut ctx = Context::default();
    ctx.runtime_limits_mut().set_loop_iteration_limit(200_000);
    ctx.runtime_limits_mut().set_recursion_limit(256);

    let val = ctx.eval(Source::from_bytes(script)).ok()?;
    if val.is_string() {
        val.to_string(&mut ctx)
            .ok()
            .map(|s| s.to_std_string_escaped())
    } else {
        None
    }
}

pub struct CompositeJsSolver {
    mode: JsRuntimeMode,
    runtime: OnceLock<Option<DiscoveredRuntime>>,
    player_cache: Arc<Mutex<HashMap<String, Arc<CompiledPlayer>>>>,
    n_cache: Arc<Mutex<HashMap<(String, String), String>>>,
}

impl CompositeJsSolver {
    #[must_use]
    pub fn new(mode: JsRuntimeMode) -> Self {
        Self {
            mode,
            runtime: OnceLock::new(),
            player_cache: Arc::new(Mutex::new(HashMap::new())),
            n_cache: Arc::new(Mutex::new(HashMap::new())),
        }
    }

    fn resolved_runtime(&self) -> Option<&DiscoveredRuntime> {
        self.runtime
            .get_or_init(|| discover_runtime(self.mode))
            .as_ref()
    }

    #[must_use]
    pub fn runtime_name(&self) -> &'static str {
        match self.mode {
            JsRuntimeMode::None => "none",
            JsRuntimeMode::Embedded => "boa",
            JsRuntimeMode::Node => {
                if matches!(self.resolved_runtime(), Some(DiscoveredRuntime::Node(_))) {
                    "node"
                } else {
                    "none"
                }
            }
            JsRuntimeMode::Deno => {
                if matches!(self.resolved_runtime(), Some(DiscoveredRuntime::Deno(_))) {
                    "deno"
                } else {
                    "none"
                }
            }
            JsRuntimeMode::Auto => match self.resolved_runtime() {
                Some(DiscoveredRuntime::Deno(_)) => "boa+deno",
                Some(DiscoveredRuntime::Node(_)) => "boa+node",
                None => "boa",
            },
        }
    }

    async fn get_compiled_player(
        &self,
        player_url: &str,
        http: &HttpClient,
        cancel: &CancellationToken,
    ) -> Option<Arc<CompiledPlayer>> {
        if player_url.is_empty() {
            return None;
        }
        {
            let guard = self.player_cache.lock().await;
            if let Some(player) = guard.get(player_url) {
                return Some(Arc::clone(player));
            }
        }

        let full_url = if player_url.starts_with("http://") || player_url.starts_with("https://") {
            player_url.to_owned()
        } else if player_url.starts_with('/') {
            format!("https://www.youtube.com{player_url}")
        } else {
            return None;
        };

        let js = http
            .get_text(&full_url, &BTreeMap::new(), cancel)
            .await
            .ok()?;
        let compiled = Arc::new(CompiledPlayer::from_js(&js));
        drop(js);
        let mut guard = self.player_cache.lock().await;
        guard.insert(player_url.to_owned(), Arc::clone(&compiled));
        Some(compiled)
    }

    async fn eval_boa_async(&self, expr_script: String) -> Option<String> {
        let (reply_tx, reply_rx) = tokio::sync::oneshot::channel();
        let job = BoaJob {
            script: expr_script,
            reply: reply_tx,
        };
        boa_worker_tx().send(job).await.ok()?;
        reply_rx.await.ok().flatten()
    }

    async fn run_external_js_snippet(&self, script: &str) -> Option<String> {
        let rt = self.resolved_runtime()?;
        let mut cmd = match rt {
            DiscoveredRuntime::Node(bin) => {
                let mut c = Command::new(bin);
                c.arg("-");
                c
            }
            DiscoveredRuntime::Deno(bin) => {
                let mut c = Command::new(bin);
                c.args(["eval", "--no-lock", "-"]);
                c
            }
        };

        cmd.stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null());

        let mut child = cmd.spawn().ok()?;
        if let Some(mut stdin) = child.stdin.take() {
            let _ = stdin.write_all(script.as_bytes()).await;
        }

        let out = tokio::time::timeout(Duration::from_secs(5), child.wait_with_output())
            .await
            .ok()?
            .ok()?;
        if !out.status.success() {
            return None;
        }
        let s = String::from_utf8_lossy(&out.stdout).trim().to_owned();
        if s.is_empty() { None } else { Some(s) }
    }
}

impl JsChallengeSolver for CompositeJsSolver {
    fn decipher_signature<'a>(
        &'a self,
        player_url: &'a str,
        sig: &'a str,
        http: &'a HttpClient,
        cancel: &'a CancellationToken,
    ) -> BoxFuture<'a, Option<String>> {
        Box::pin(async move {
            if self.mode == JsRuntimeMode::None {
                return None;
            }
            let player = self.get_compiled_player(player_url, http, cancel).await?;
            // Tier 1: Zero-overhead pure-Rust signature interpreter
            if let Some(ops) = &player.sig_ops {
                return Some(apply_sig_ops(ops, sig));
            }
            // Tier 2: In-process Boa JS execution if signature function pattern matched
            if let Some(fn_code) = &player.sig_fn_code
                && let Ok(escaped_sig) = serde_json::to_string(sig)
            {
                let expr = format!("({fn_code})({escaped_sig})");
                if let Some(solved) = self.eval_boa_async(expr).await {
                    return Some(solved);
                }
            }
            None
        })
    }

    fn decipher_n_param<'a>(
        &'a self,
        player_url: &'a str,
        n: &'a str,
        http: &'a HttpClient,
        cancel: &'a CancellationToken,
    ) -> BoxFuture<'a, Option<String>> {
        Box::pin(async move {
            if self.mode == JsRuntimeMode::None {
                return Some(n.to_owned());
            }

            let cache_key = (player_url.to_owned(), n.to_owned());
            {
                let guard = self.n_cache.lock().await;
                if let Some(cached) = guard.get(&cache_key) {
                    return Some(cached.clone());
                }
            }

            if let Some(player) = self.get_compiled_player(player_url, http, cancel).await
                && let Some(fn_code) = &player.n_fn_code
                && let Ok(escaped_n) = serde_json::to_string(n)
            {
                // Prefer pure-Rust in-process Boa engine when Auto or Embedded
                if matches!(self.mode, JsRuntimeMode::Auto | JsRuntimeMode::Embedded) {
                    let expr = format!("({fn_code})({escaped_n})");
                    if let Some(solved) = self.eval_boa_async(expr).await {
                        let mut guard = self.n_cache.lock().await;
                        guard.insert(cache_key, solved.clone());
                        return Some(solved);
                    }
                }

                // External Node/Deno fallback when explicitly requested or Boa failed
                if matches!(
                    self.mode,
                    JsRuntimeMode::Auto | JsRuntimeMode::Node | JsRuntimeMode::Deno
                ) && self.resolved_runtime().is_some()
                {
                    let snippet = format!(
                        "const fn = {fn_code};\nconst res = fn({escaped_n});\nif (typeof res === 'string') console.log(res);"
                    );
                    if let Some(solved) = self.run_external_js_snippet(&snippet).await {
                        let mut guard = self.n_cache.lock().await;
                        guard.insert(cache_key, solved.clone());
                        return Some(solved);
                    }
                }
            }

            let passthrough = n.to_owned();
            let mut guard = self.n_cache.lock().await;
            guard.insert(cache_key, passthrough.clone());
            Some(passthrough)
        })
    }
}

fn extract_sig_function_code(js: &str) -> Option<String> {
    static SIG_CALLER_RE: OnceLock<Regex> = OnceLock::new();
    let re = SIG_CALLER_RE.get_or_init(|| {
        Regex::new(r"\b[cs]\s*&&\s*[adf]\.set\([^,]+\s*,\s*encodeURIComponent\(([A-Za-z0-9_$]+)\(")
            .expect("valid sig_caller_re")
    });
    let fn_name = re.captures(js)?.get(1)?.as_str();
    let needle = format!("{fn_name}=function(");
    let idx = js.find(&needle)?;
    slice_balanced_braces(&js[idx + fn_name.len() + 1..])
}

fn extract_n_function_code(js: &str) -> Option<String> {
    static N_NAME_RE: OnceLock<Regex> = OnceLock::new();
    let re = N_NAME_RE.get_or_init(|| {
        Regex::new(
            r#"\.get\("n"\)\)&&\([a-zA-Z0-9_$]+=([A-Za-z0-9_$]+)(?:\[(\d+)\])?\([a-zA-Z0-9_$]+\)"#,
        )
        .expect("valid n_name_re")
    });
    let caps = re.captures(js)?;
    let fn_name = caps.get(1)?.as_str();
    let needle = format!("{fn_name}=function(");
    let idx = js.find(&needle)?;
    let after_eq = &js[idx + fn_name.len() + 1..];
    slice_balanced_braces(after_eq)
}

fn slice_balanced_braces(s: &str) -> Option<String> {
    let open = s.find('{')?;
    let mut depth = 0_usize;
    let mut in_single = false;
    let mut in_double = false;
    let mut escaped = false;

    for (rel, ch) in s[open..].char_indices() {
        if escaped {
            escaped = false;
            continue;
        }
        if (in_single || in_double) && ch == '\\' {
            escaped = true;
            continue;
        }
        if ch == '\'' && !in_double {
            in_single = !in_single;
            continue;
        }
        if ch == '"' && !in_single {
            in_double = !in_double;
            continue;
        }
        if in_single || in_double {
            continue;
        }
        match ch {
            '{' => depth += 1,
            '}' => {
                depth -= 1;
                if depth == 0 {
                    return Some(s[..=open + rel].to_owned());
                }
            }
            _ => {}
        }
    }
    None
}

fn discover_runtime(mode: JsRuntimeMode) -> Option<DiscoveredRuntime> {
    let find = |name: &str| -> Option<PathBuf> {
        let exe = if cfg!(windows) {
            format!("{name}.exe")
        } else {
            name.to_owned()
        };
        let path_var = std::env::var_os("PATH")?;
        for dir in std::env::split_paths(&path_var) {
            let cand = dir.join(&exe);
            if cand.is_file() {
                return Some(cand);
            }
        }
        None
    };

    match mode {
        JsRuntimeMode::None | JsRuntimeMode::Embedded => None,
        JsRuntimeMode::Node => find("node").map(DiscoveredRuntime::Node),
        JsRuntimeMode::Deno => find("deno").map(DiscoveredRuntime::Deno),
        JsRuntimeMode::Auto => find("deno")
            .map(DiscoveredRuntime::Deno)
            .or_else(|| find("node").map(DiscoveredRuntime::Node)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn native_solver_deciphers_youtube_signature_fixture() {
        let player_js = r#"
var Xy = {
    a1: function(a) { a.reverse(); },
    b2: function(a, b) { a.splice(0, b); },
    c3: function(a, b) { var c = a[0]; a[0] = a[b % a.length]; a[b % a.length] = c; }
};
var decSig = function(a) {
    a = a.split("");
    Xy.c3(a, 2);
    Xy.a1(a, 1);
    Xy.b2(a, 1);
    return a.join("");
};
"#;
        let solved = NativeSignatureSolver::solve_signature(player_js, "abcdef").unwrap();
        assert_eq!(solved, "edabc");
    }

    #[test]
    fn boa_evaluates_obfuscated_n_transform_in_process() {
        let js_fn = r#"function(a){var b=a.split("");b.reverse();return b.join("")+"_ok"}"#;
        let script = format!("({js_fn})(\"xyz123\")");
        let solved = eval_in_boa(&script).unwrap();
        assert_eq!(solved, "321zyx_ok");
    }

    #[test]
    fn boa_enforces_loop_iteration_limit() {
        let infinite = "(() => { while(true) {} return 'never'; })()";
        assert_eq!(eval_in_boa(infinite), None);
    }
}
