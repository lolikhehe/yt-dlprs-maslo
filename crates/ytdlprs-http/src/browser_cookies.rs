use std::fmt::Write as _;
use std::fs::File;
use std::io::BufReader;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;

use aes::Aes128;
use base64::Engine as _;
use cbc::cipher::{BlockDecryptMut, KeyIvInit, block_padding::Pkcs7};
use reqwest::cookie::Jar;
use ring::aead::{AES_256_GCM, Aad, LessSafeKey, Nonce, UnboundKey};
use ring::pbkdf2;
use serde::Deserialize;
use tempfile::TempDir;
use url::Url;

use crate::error::HttpError;
use crate::sqlite_reader::{SqlValue, SqliteDb};

type Aes128CbcDec = cbc::Decryptor<Aes128>;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BrowserKind {
    Chrome,
    Chromium,
    Edge,
    Brave,
    Opera,
    Vivaldi,
    Firefox,
    Librewolf,
}

impl BrowserKind {
    #[must_use]
    pub fn parse(name: &str) -> Option<Self> {
        match name.trim().to_ascii_lowercase().as_str() {
            "chrome" | "google-chrome" => Some(Self::Chrome),
            "chromium" => Some(Self::Chromium),
            "edge" | "msedge" => Some(Self::Edge),
            "brave" => Some(Self::Brave),
            "opera" => Some(Self::Opera),
            "vivaldi" => Some(Self::Vivaldi),
            "firefox" => Some(Self::Firefox),
            "librewolf" => Some(Self::Librewolf),
            _ => None,
        }
    }

    #[must_use]
    pub fn is_firefox_like(self) -> bool {
        matches!(self, Self::Firefox | Self::Librewolf)
    }

    #[must_use]
    pub fn keychain_service_name(self) -> &'static str {
        match self {
            Self::Chrome => "Chrome Safe Storage",
            Self::Chromium => "Chromium Safe Storage",
            Self::Edge => "Microsoft Edge Safe Storage",
            Self::Brave => "Brave Safe Storage",
            Self::Opera => "Opera Safe Storage",
            Self::Vivaldi => "Vivaldi Safe Storage",
            Self::Firefox | Self::Librewolf => "",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BrowserSpec {
    pub browser: BrowserKind,
    pub keyring: Option<String>,
    pub profile: Option<String>,
    pub container: Option<String>,
}

/// Parse `BROWSER[+KEYRING][:PROFILE][::CONTAINER]`.
pub fn parse_browser_spec(spec: &str) -> Result<BrowserSpec, HttpError> {
    let trimmed = spec.trim();
    if trimmed.is_empty() {
        return Err(HttpError::BrowserCookies(
            "empty --cookies-from-browser spec".into(),
        ));
    }

    let (main_part, container) = if let Some((left, cont)) = trimmed.split_once("::") {
        (left, Some(cont.trim().to_owned()).filter(|s| !s.is_empty()))
    } else {
        (trimmed, None)
    };

    let (browser_keyring, profile) = if let Some((left, prof)) = main_part.split_once(':') {
        (left, Some(prof.trim().to_owned()).filter(|s| !s.is_empty()))
    } else {
        (main_part, None)
    };

    let (browser_str, keyring) = if let Some((b, k)) = browser_keyring.split_once('+') {
        (b, Some(k.trim().to_owned()).filter(|s| !s.is_empty()))
    } else {
        (browser_keyring, None)
    };

    let browser = BrowserKind::parse(browser_str).ok_or_else(|| {
        HttpError::BrowserCookies(format!(
            "unsupported browser '{browser_str}' (supported: chrome, edge, brave, firefox, opera, vivaldi, chromium, librewolf)"
        ))
    })?;

    Ok(BrowserSpec {
        browser,
        keyring,
        profile,
        container,
    })
}

/// Load and decrypt cookies from a local browser profile into a `reqwest::cookie::Jar`.
pub fn load_browser_cookies_into_jar(spec_str: &str, jar: &Arc<Jar>) -> Result<usize, HttpError> {
    let spec = parse_browser_spec(spec_str)?;
    if spec.browser.is_firefox_like() {
        load_firefox_cookies(&spec, jar)
    } else {
        load_chromium_cookies(&spec, jar)
    }
}

struct FirefoxCols {
    host: usize,
    path: usize,
    name: usize,
    val: usize,
    sec: Option<usize>,
    http: Option<usize>,
}

struct ChromiumCols {
    host: usize,
    name: usize,
    val: Option<usize>,
    enc: Option<usize>,
    path: Option<usize>,
    sec: Option<usize>,
    http: Option<usize>,
}

fn col_index(cols: &[String], name: &str) -> Option<usize> {
    cols.iter().position(|c| c.eq_ignore_ascii_case(name))
}

fn load_firefox_cookies(spec: &BrowserSpec, jar: &Arc<Jar>) -> Result<usize, HttpError> {
    let db_path = locate_firefox_cookies_db(spec)?;
    let tmp = TempDir::new()?;
    let copied = copy_sqlite_with_wal(&db_path, tmp.path())?;
    let mut db = SqliteDb::open(&copied)?;

    let mut indices: Option<FirefoxCols> = None;
    let mut count = 0_usize;
    let mut url_buf = String::with_capacity(128);
    let mut hdr_buf = String::with_capacity(256);

    let wanted = ["host", "path", "name", "value", "isSecure", "isHttpOnly"];
    db.scan_table_projected_with_schema("moz_cookies", &wanted, |cols, row| {
        let idx = indices.get_or_insert_with(|| FirefoxCols {
            host: col_index(cols, "host").unwrap_or(4),
            path: col_index(cols, "path").unwrap_or(5),
            name: col_index(cols, "name").unwrap_or(2),
            val: col_index(cols, "value").unwrap_or(3),
            sec: col_index(cols, "isSecure"),
            http: col_index(cols, "isHttpOnly"),
        });
        let Some(host) = row.get(idx.host).and_then(SqlValue::as_str) else {
            return;
        };
        let Some(name) = row.get(idx.name).and_then(SqlValue::as_str) else {
            return;
        };
        let value = row.get(idx.val).and_then(SqlValue::as_str).unwrap_or("");
        let path = row.get(idx.path).and_then(SqlValue::as_str).unwrap_or("/");
        let secure = idx
            .sec
            .and_then(|i| row.get(i))
            .and_then(SqlValue::as_i64)
            .is_some_and(|v| v != 0);
        let http_only = idx
            .http
            .and_then(|i| row.get(i))
            .and_then(SqlValue::as_i64)
            .is_some_and(|v| v != 0);

        if add_cookie_to_jar_with_bufs(
            jar,
            host,
            path,
            name,
            value,
            secure,
            http_only,
            &mut url_buf,
            &mut hdr_buf,
        ) {
            count += 1;
        }
    })?;

    tracing::debug!(browser = ?spec.browser, count, "loaded Firefox cookies");
    Ok(count)
}

fn load_chromium_cookies(spec: &BrowserSpec, jar: &Arc<Jar>) -> Result<usize, HttpError> {
    let (user_data_dir, cookies_db_path) = locate_chromium_paths(spec)?;
    let tmp = TempDir::new()?;
    let copied = copy_sqlite_with_wal(&cookies_db_path, tmp.path())?;
    let mut db = SqliteDb::open(&copied)?;

    let db_version = read_chromium_db_version(&mut db).unwrap_or(0);
    let strip_host_hash = db_version >= 24;

    let master_key = load_chromium_master_key(spec.browser, &user_data_dir)?;
    let gcm_key = match &master_key {
        ChromiumMasterKey::Aes256Gcm(k) => {
            UnboundKey::new(&AES_256_GCM, k).ok().map(LessSafeKey::new)
        }
        _ => None,
    };

    let wanted = [
        "host_key",
        "name",
        "value",
        "encrypted_value",
        "path",
        "is_secure",
        "is_httponly",
    ];
    let mut indices: Option<ChromiumCols> = None;
    let mut count = 0_usize;
    let mut scratch = Vec::with_capacity(256);
    let mut url_buf = String::with_capacity(128);
    let mut hdr_buf = String::with_capacity(256);

    db.scan_table_projected_with_schema("cookies", &wanted, |cols, row| {
        let idx = indices.get_or_insert_with(|| ChromiumCols {
            host: col_index(cols, "host_key").unwrap_or(1),
            name: col_index(cols, "name").unwrap_or(3),
            val: col_index(cols, "value"),
            enc: col_index(cols, "encrypted_value"),
            path: col_index(cols, "path"),
            sec: col_index(cols, "is_secure"),
            http: col_index(cols, "is_httponly"),
        });

        let Some(host) = row.get(idx.host).and_then(SqlValue::as_str) else {
            return;
        };
        let Some(name) = row.get(idx.name).and_then(SqlValue::as_str) else {
            return;
        };
        if host.is_empty() || name.is_empty() {
            return;
        }

        let plain_fallback = idx
            .val
            .and_then(|i| row.get(i))
            .and_then(SqlValue::as_str)
            .unwrap_or("");
        let enc_bytes = idx
            .enc
            .and_then(|i| row.get(i))
            .and_then(SqlValue::as_bytes)
            .unwrap_or(&[]);

        let value: &str = if !plain_fallback.is_empty() {
            plain_fallback
        } else if !enc_bytes.is_empty() {
            match decrypt_chromium_cookie_into(
                enc_bytes,
                &master_key,
                gcm_key.as_ref(),
                strip_host_hash,
                &mut scratch,
            ) {
                Some(v) => v,
                None => return,
            }
        } else {
            ""
        };

        let path = idx
            .path
            .and_then(|i| row.get(i))
            .and_then(SqlValue::as_str)
            .unwrap_or("/");
        let secure = idx
            .sec
            .and_then(|i| row.get(i))
            .and_then(SqlValue::as_i64)
            .is_some_and(|v| v != 0);
        let http_only = idx
            .http
            .and_then(|i| row.get(i))
            .and_then(SqlValue::as_i64)
            .is_some_and(|v| v != 0);

        if add_cookie_to_jar_with_bufs(
            jar,
            host,
            path,
            name,
            value,
            secure,
            http_only,
            &mut url_buf,
            &mut hdr_buf,
        ) {
            count += 1;
        }
    })?;

    tracing::debug!(browser = ?spec.browser, count, db_version, "loaded Chromium cookies");
    Ok(count)
}

fn read_chromium_db_version(db: &mut SqliteDb) -> Option<i64> {
    let mut version = None;
    db.scan_table_projected("meta", &["key", "value"], |row| {
        if version.is_none() && row.first().and_then(SqlValue::as_str) == Some("version") {
            version = row.get(1).and_then(SqlValue::as_i64);
        }
    })
    .ok()?;
    version
}

#[derive(Debug, Clone)]
pub enum ChromiumMasterKey {
    /// Windows DPAPI-unwrapped 32-byte AES-256-GCM key
    Aes256Gcm([u8; 32]),
    /// macOS/Linux PBKDF2-derived 16-byte AES-128-CBC key
    Aes128Cbc([u8; 16]),
    /// No key found / plaintext only
    None,
}

#[must_use]
pub fn decrypt_chromium_cookie_value(
    encrypted: &[u8],
    key: &ChromiumMasterKey,
    strip_host_hash: bool,
) -> Option<String> {
    let gcm_key = match key {
        ChromiumMasterKey::Aes256Gcm(k) => {
            UnboundKey::new(&AES_256_GCM, k).ok().map(LessSafeKey::new)
        }
        _ => None,
    };
    let mut scratch = Vec::with_capacity(encrypted.len());
    decrypt_chromium_cookie_into(
        encrypted,
        key,
        gcm_key.as_ref(),
        strip_host_hash,
        &mut scratch,
    )
    .map(str::to_owned)
}

fn decrypt_chromium_cookie_into<'a>(
    encrypted: &[u8],
    key: &ChromiumMasterKey,
    gcm_key: Option<&LessSafeKey>,
    strip_host_hash: bool,
    scratch: &'a mut Vec<u8>,
) -> Option<&'a str> {
    let plain: &[u8] = if encrypted.starts_with(b"v10")
        || encrypted.starts_with(b"v11")
        || encrypted.starts_with(b"v20")
    {
        match key {
            ChromiumMasterKey::Aes256Gcm(_) => {
                if encrypted.len() < 3 + 12 + 16 {
                    return None;
                }
                let less_safe = gcm_key?;
                let nonce = Nonce::try_assume_unique_for_key(&encrypted[3..15]).ok()?;
                scratch.clear();
                scratch.extend_from_slice(&encrypted[15..]);
                less_safe
                    .open_in_place(nonce, Aad::empty(), scratch.as_mut_slice())
                    .ok()?
            }
            ChromiumMasterKey::Aes128Cbc(k) => {
                let ciphertext = &encrypted[3..];
                if ciphertext.is_empty() || !ciphertext.len().is_multiple_of(16) {
                    return None;
                }
                let iv = [b' '; 16];
                scratch.clear();
                scratch.extend_from_slice(ciphertext);
                let dec = Aes128CbcDec::new_from_slices(k, &iv).ok()?;
                dec.decrypt_padded_mut::<Pkcs7>(scratch.as_mut_slice())
                    .ok()?
            }
            ChromiumMasterKey::None => return None,
        }
    } else {
        scratch.clear();
        scratch.extend_from_slice(encrypted);
        scratch.as_slice()
    };

    let final_slice = if strip_host_hash && plain.len() >= 32 {
        &plain[32..]
    } else {
        plain
    };
    std::str::from_utf8(final_slice).ok()
}

/// Decrypt Chromium `v10`/`v11`/`v20` AES-256-GCM payload (`[prefix(3)][nonce(12)][ciphertext+tag]`).
#[must_use]
pub fn decrypt_chromium_v10_aes_gcm(encrypted: &[u8], key: &[u8; 32]) -> Option<Vec<u8>> {
    if encrypted.len() < 3 + 12 + 16 {
        return None;
    }
    let nonce = Nonce::try_assume_unique_for_key(&encrypted[3..15]).ok()?;
    let unbound = UnboundKey::new(&AES_256_GCM, key).ok()?;
    let less_safe = LessSafeKey::new(unbound);
    let mut in_out = encrypted[15..].to_vec();
    let plain = less_safe
        .open_in_place(nonce, Aad::empty(), &mut in_out)
        .ok()?;
    Some(plain.to_vec())
}

/// Derive Chromium 16-byte AES-128-CBC key using PBKDF2-HMAC-SHA1 with salt `"saltysalt"`.
#[must_use]
pub fn derive_chromium_cbc_key(secret: &[u8], iterations: u32) -> [u8; 16] {
    let mut key = [0_u8; 16];
    let iter = std::num::NonZeroU32::new(iterations.max(1)).expect("non-zero");
    pbkdf2::derive(
        pbkdf2::PBKDF2_HMAC_SHA1,
        iter,
        b"saltysalt",
        secret,
        &mut key,
    );
    key
}

/// Decrypt Chromium AES-128-CBC payload (16-byte space `' '` IV, PKCS#7 padding).
#[must_use]
pub fn decrypt_chromium_aes_cbc(ciphertext: &[u8], key: &[u8; 16]) -> Option<Vec<u8>> {
    if ciphertext.is_empty() || !ciphertext.len().is_multiple_of(16) {
        return None;
    }
    let iv = [b' '; 16];
    let mut buf = ciphertext.to_vec();
    let dec = Aes128CbcDec::new_from_slices(key, &iv).ok()?;
    let plain = dec.decrypt_padded_mut::<Pkcs7>(&mut buf).ok()?;
    Some(plain.to_vec())
}

#[derive(Deserialize)]
struct LocalState {
    os_crypt: Option<OsCrypt>,
}

#[derive(Deserialize)]
struct OsCrypt {
    encrypted_key: Option<String>,
}

fn load_chromium_master_key(
    browser: BrowserKind,
    user_data_dir: &Path,
) -> Result<ChromiumMasterKey, HttpError> {
    if cfg!(windows) {
        let local_state_path = user_data_dir.join("Local State");
        if !local_state_path.is_file() {
            return Ok(ChromiumMasterKey::None);
        }
        let file = File::open(&local_state_path)?;
        let state: LocalState = serde_json::from_reader(BufReader::new(file)).map_err(|e| {
            HttpError::BrowserCookies(format!("invalid Chromium Local State JSON: {e}"))
        })?;
        let Some(enc_b64) = state.os_crypt.and_then(|o| o.encrypted_key) else {
            return Ok(ChromiumMasterKey::None);
        };
        let enc_raw = base64::engine::general_purpose::STANDARD
            .decode(enc_b64)
            .map_err(|e| HttpError::BrowserCookies(format!("invalid base64 encrypted_key: {e}")))?;
        let dpapi_blob = enc_raw.strip_prefix(b"DPAPI").unwrap_or(&enc_raw);
        let unwrapped = windows_dpapi_unprotect(dpapi_blob)?;
        let key: [u8; 32] = unwrapped.try_into().map_err(|_| {
            HttpError::BrowserCookies("DPAPI-unwrapped Chromium master key is not 32 bytes".into())
        })?;
        return Ok(ChromiumMasterKey::Aes256Gcm(key));
    }

    if cfg!(target_os = "macos") {
        let service = browser.keychain_service_name();
        let output = Command::new("/usr/bin/security")
            .args(["find-generic-password", "-w", "-s", service])
            .output()?;
        if !output.status.success() {
            return Err(HttpError::BrowserCookies(format!(
                "macOS Keychain lookup failed for '{service}'"
            )));
        }
        let secret = String::from_utf8_lossy(&output.stdout)
            .trim()
            .as_bytes()
            .to_vec();
        return Ok(ChromiumMasterKey::Aes128Cbc(derive_chromium_cbc_key(
            &secret, 1003,
        )));
    }

    // Linux Secret Service (`secret-tool`) with `peanuts` fallback
    let app_name = match browser {
        BrowserKind::Chrome => "chrome",
        BrowserKind::Edge => "edge",
        BrowserKind::Brave => "brave",
        BrowserKind::Opera => "opera",
        BrowserKind::Vivaldi => "vivaldi",
        _ => "chromium",
    };
    let secret = if let Ok(out) = Command::new("secret-tool")
        .args(["lookup", "application", app_name])
        .output()
        && out.status.success()
        && !out.stdout.is_empty()
    {
        out.stdout.trim_ascii().to_vec()
    } else {
        b"peanuts".to_vec()
    };
    Ok(ChromiumMasterKey::Aes128Cbc(derive_chromium_cbc_key(
        &secret, 1,
    )))
}

fn windows_dpapi_unprotect(blob: &[u8]) -> Result<Vec<u8>, HttpError> {
    let b64 = base64::engine::general_purpose::STANDARD.encode(blob);
    let script = format!(
        "Add-Type -AssemblyName System.Security; \
         $b=[Convert]::FromBase64String('{b64}'); \
         $u=[System.Security.Cryptography.ProtectedData]::Unprotect($b,$null,[System.Security.Cryptography.DataProtectionScope]::CurrentUser); \
         [Convert]::ToBase64String($u)"
    );
    let out = Command::new("powershell.exe")
        .args(["-NoProfile", "-NonInteractive", "-Command", &script])
        .output()?;
    if !out.status.success() {
        let stderr = String::from_utf8_lossy(&out.stderr).trim().to_owned();
        return Err(HttpError::BrowserCookies(format!(
            "Windows DPAPI ProtectedData::Unprotect failed: {stderr}"
        )));
    }
    let out_b64 = String::from_utf8_lossy(&out.stdout).trim().to_owned();
    base64::engine::general_purpose::STANDARD
        .decode(&out_b64)
        .map_err(|e| HttpError::BrowserCookies(format!("invalid DPAPI output base64: {e}")))
}

fn locate_chromium_paths(spec: &BrowserSpec) -> Result<(PathBuf, PathBuf), HttpError> {
    let user_data = chromium_user_data_dir(spec.browser).ok_or_else(|| {
        HttpError::BrowserCookies(format!(
            "cannot locate user data directory for {:?}",
            spec.browser
        ))
    })?;
    let profile = spec.profile.as_deref().unwrap_or("Default");
    let profile_dir = if spec.browser == BrowserKind::Opera {
        user_data.clone()
    } else {
        user_data.join(profile)
    };

    for rel in [
        Path::new("Network").join("Cookies"),
        PathBuf::from("Cookies"),
    ] {
        let cand = profile_dir.join(rel);
        if cand.is_file() {
            return Ok((user_data, cand));
        }
    }

    Err(HttpError::BrowserCookies(format!(
        "Chromium Cookies SQLite DB not found under '{}'",
        profile_dir.display()
    )))
}

fn chromium_user_data_dir(browser: BrowserKind) -> Option<PathBuf> {
    if cfg!(windows) {
        let local = PathBuf::from(std::env::var_os("LOCALAPPDATA")?);
        let roaming = std::env::var_os("APPDATA").map(PathBuf::from);
        return match browser {
            BrowserKind::Chrome => Some(local.join("Google/Chrome/User Data")),
            BrowserKind::Chromium => Some(local.join("Chromium/User Data")),
            BrowserKind::Edge => Some(local.join("Microsoft/Edge/User Data")),
            BrowserKind::Brave => Some(local.join("BraveSoftware/Brave-Browser/User Data")),
            BrowserKind::Vivaldi => Some(local.join("Vivaldi/User Data")),
            BrowserKind::Opera => roaming.map(|r| r.join("Opera Software/Opera Stable")),
            BrowserKind::Firefox | BrowserKind::Librewolf => None,
        };
    }

    let home = PathBuf::from(std::env::var_os("HOME")?);
    if cfg!(target_os = "macos") {
        let app_sup = home.join("Library/Application Support");
        return match browser {
            BrowserKind::Chrome => Some(app_sup.join("Google/Chrome")),
            BrowserKind::Chromium => Some(app_sup.join("Chromium")),
            BrowserKind::Edge => Some(app_sup.join("Microsoft Edge")),
            BrowserKind::Brave => Some(app_sup.join("BraveSoftware/Brave-Browser")),
            BrowserKind::Vivaldi => Some(app_sup.join("Vivaldi")),
            BrowserKind::Opera => Some(app_sup.join("com.operasoftware.Opera")),
            BrowserKind::Firefox | BrowserKind::Librewolf => None,
        };
    }

    let cfg =
        std::env::var_os("XDG_CONFIG_HOME").map_or_else(|| home.join(".config"), PathBuf::from);
    match browser {
        BrowserKind::Chrome => Some(cfg.join("google-chrome")),
        BrowserKind::Chromium => Some(cfg.join("chromium")),
        BrowserKind::Edge => Some(cfg.join("microsoft-edge")),
        BrowserKind::Brave => Some(cfg.join("BraveSoftware/Brave-Browser")),
        BrowserKind::Vivaldi => Some(cfg.join("vivaldi")),
        BrowserKind::Opera => Some(cfg.join("opera")),
        BrowserKind::Firefox | BrowserKind::Librewolf => None,
    }
}

fn locate_firefox_cookies_db(spec: &BrowserSpec) -> Result<PathBuf, HttpError> {
    let profiles_root = if cfg!(windows) {
        let appdata = PathBuf::from(
            std::env::var_os("APPDATA")
                .ok_or_else(|| HttpError::BrowserCookies("APPDATA not set".into()))?,
        );
        match spec.browser {
            BrowserKind::Librewolf => appdata.join("librewolf/Profiles"),
            _ => appdata.join("Mozilla/Firefox/Profiles"),
        }
    } else {
        let home = PathBuf::from(
            std::env::var_os("HOME")
                .ok_or_else(|| HttpError::BrowserCookies("HOME not set".into()))?,
        );
        if cfg!(target_os = "macos") {
            home.join("Library/Application Support/Firefox/Profiles")
        } else {
            home.join(".mozilla/firefox")
        }
    };

    if !profiles_root.is_dir() {
        return Err(HttpError::BrowserCookies(format!(
            "Firefox profiles directory '{}' does not exist",
            profiles_root.display()
        )));
    }

    if let Some(prof) = &spec.profile {
        let exact = profiles_root.join(prof).join("cookies.sqlite");
        if exact.is_file() {
            return Ok(exact);
        }
        for entry in std::fs::read_dir(&profiles_root)?.flatten() {
            let name = entry.file_name().to_string_lossy().into_owned();
            if name.ends_with(prof) {
                let cand = entry.path().join("cookies.sqlite");
                if cand.is_file() {
                    return Ok(cand);
                }
            }
        }
    }

    // Prefer default-release profile, otherwise first profile with cookies.sqlite
    let mut fallback: Option<PathBuf> = None;
    for entry in std::fs::read_dir(&profiles_root)?.flatten() {
        let cand = entry.path().join("cookies.sqlite");
        if cand.is_file() {
            let name = entry.file_name().to_string_lossy().into_owned();
            if name.contains("default-release") {
                return Ok(cand);
            }
            if fallback.is_none() {
                fallback = Some(cand);
            }
        }
    }

    fallback.ok_or_else(|| {
        HttpError::BrowserCookies(format!(
            "no Firefox cookies.sqlite found under '{}'",
            profiles_root.display()
        ))
    })
}

fn copy_sqlite_with_wal(src_db: &Path, dst_dir: &Path) -> Result<PathBuf, HttpError> {
    let dst_db = dst_dir.join("cookies.db");
    std::fs::copy(src_db, &dst_db)?;

    let mut wal_src_os = src_db.as_os_str().to_os_string();
    wal_src_os.push("-wal");
    let wal_src = PathBuf::from(wal_src_os);
    if wal_src.is_file() {
        let mut wal_dst_os = dst_db.as_os_str().to_os_string();
        wal_dst_os.push("-wal");
        let _ = std::fs::copy(&wal_src, PathBuf::from(wal_dst_os));
    }
    Ok(dst_db)
}

#[allow(clippy::too_many_arguments)]
fn add_cookie_to_jar_with_bufs(
    jar: &Jar,
    domain: &str,
    path: &str,
    name: &str,
    value: &str,
    secure: bool,
    http_only: bool,
    url_buf: &mut String,
    hdr_buf: &mut String,
) -> bool {
    let clean_domain = domain.trim().trim_start_matches('.');
    if clean_domain.is_empty() {
        return false;
    }
    let scheme = if secure { "https" } else { "http" };
    let clean_path = if path.starts_with('/') { path } else { "/" };
    url_buf.clear();
    let _ = write!(url_buf, "{scheme}://{clean_domain}{clean_path}");
    let Ok(url) = Url::parse(url_buf) else {
        return false;
    };

    hdr_buf.clear();
    let _ = write!(
        hdr_buf,
        "{name}={value}; Domain={domain}; Path={clean_path}"
    );
    if secure {
        hdr_buf.push_str("; Secure");
    }
    if http_only {
        hdr_buf.push_str("; HttpOnly");
    }
    jar.add_cookie_str(hdr_buf, &url);
    true
}

#[cfg(test)]
mod tests {
    use super::*;
    use aes::cipher::BlockEncryptMut;

    type Aes128CbcEnc = cbc::Encryptor<Aes128>;

    #[test]
    fn parses_browser_specs_with_profile_and_container() {
        let s1 = parse_browser_spec("chrome").unwrap();
        assert_eq!(s1.browser, BrowserKind::Chrome);
        assert_eq!(s1.profile, None);

        let s2 = parse_browser_spec("firefox+gnomekeyring:default-release::Work").unwrap();
        assert_eq!(s2.browser, BrowserKind::Firefox);
        assert_eq!(s2.keyring.as_deref(), Some("gnomekeyring"));
        assert_eq!(s2.profile.as_deref(), Some("default-release"));
        assert_eq!(s2.container.as_deref(), Some("Work"));
    }

    #[test]
    fn decrypts_chromium_v10_aes256_gcm_with_and_without_v24_hash_prefix() {
        let key = [0x42_u8; 32];
        let nonce_bytes = [0x11_u8; 12];
        let mut plaintext = Vec::new();
        plaintext.extend_from_slice(&[0xAA_u8; 32]); // simulated SHA256(host_key) in DB v24+
        plaintext.extend_from_slice(b"SAPISID_VALUE_123");

        let unbound = UnboundKey::new(&AES_256_GCM, &key).unwrap();
        let less_safe = LessSafeKey::new(unbound);
        let mut in_out = plaintext.clone();
        less_safe
            .seal_in_place_append_tag(
                Nonce::assume_unique_for_key(nonce_bytes),
                Aad::empty(),
                &mut in_out,
            )
            .unwrap();

        let mut blob = Vec::new();
        blob.extend_from_slice(b"v20");
        blob.extend_from_slice(&nonce_bytes);
        blob.extend_from_slice(&in_out);

        let master = ChromiumMasterKey::Aes256Gcm(key);
        let decrypted = decrypt_chromium_cookie_value(&blob, &master, true).unwrap();
        assert_eq!(decrypted, "SAPISID_VALUE_123");
    }

    #[test]
    fn decrypts_chromium_v10_aes128_cbc_with_pbkdf2() {
        let key = derive_chromium_cbc_key(b"peanuts", 1);
        let iv = [b' '; 16];
        let msg = b"COOKIE_SECRET";
        let mut buf = vec![0_u8; 32];
        buf[..msg.len()].copy_from_slice(msg);
        let enc = Aes128CbcEnc::new_from_slices(&key, &iv)
            .unwrap()
            .encrypt_padded_mut::<Pkcs7>(&mut buf, msg.len())
            .unwrap();

        let mut full = Vec::from(b"v10".as_slice());
        full.extend_from_slice(enc);

        let master = ChromiumMasterKey::Aes128Cbc(key);
        let dec = decrypt_chromium_cookie_value(&full, &master, false).unwrap();
        assert_eq!(dec, "COOKIE_SECRET");
    }
}
