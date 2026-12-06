use std::collections::HashMap;
use std::path::{Path, PathBuf};

use crate::error::HttpError;

#[derive(Debug, Clone, Default)]
pub struct NetrcStore {
    machines: HashMap<String, (String, String)>,
    default: Option<(String, String)>,
}

impl NetrcStore {
    pub fn load_default() -> Result<Option<Self>, HttpError> {
        let Some(path) = default_netrc_path() else {
            return Ok(None);
        };
        if !path.is_file() {
            return Ok(None);
        }
        let text = std::fs::read_to_string(&path)?;
        Ok(Some(Self::parse(&text)))
    }

    pub fn load_from(path: &Path) -> Result<Self, HttpError> {
        let text = std::fs::read_to_string(path)?;
        Ok(Self::parse(&text))
    }

    #[must_use]
    pub fn parse(content: &str) -> Self {
        let tokens = tokenize_netrc(content);
        let mut store = Self::default();

        let mut cur_machine: Option<String> = None;
        let mut cur_default = false;
        let mut cur_login: Option<String> = None;
        let mut cur_password: Option<String> = None;

        let flush = |store: &mut Self,
                     machine: &mut Option<String>,
                     is_def: &mut bool,
                     login: &mut Option<String>,
                     pass: &mut Option<String>| {
            if let (Some(u), Some(p)) = (login.take(), pass.take()) {
                if *is_def {
                    store.default = Some((u, p));
                } else if let Some(m) = machine.take() {
                    store.machines.insert(m.to_ascii_lowercase(), (u, p));
                }
            }
            *machine = None;
            *is_def = false;
            *login = None;
            *pass = None;
        };

        let mut i = 0_usize;
        while i < tokens.len() {
            match tokens[i].as_str() {
                "machine" => {
                    flush(
                        &mut store,
                        &mut cur_machine,
                        &mut cur_default,
                        &mut cur_login,
                        &mut cur_password,
                    );
                    if let Some(m) = tokens.get(i + 1) {
                        cur_machine = Some(m.clone());
                        i += 1;
                    }
                }
                "default" => {
                    flush(
                        &mut store,
                        &mut cur_machine,
                        &mut cur_default,
                        &mut cur_login,
                        &mut cur_password,
                    );
                    cur_default = true;
                }
                "login" => {
                    if let Some(u) = tokens.get(i + 1) {
                        cur_login = Some(u.clone());
                        i += 1;
                    }
                }
                "password" => {
                    if let Some(p) = tokens.get(i + 1) {
                        cur_password = Some(p.clone());
                        i += 1;
                    }
                }
                "account" => {
                    i += 1;
                }
                "macdef" => {
                    break;
                }
                _ => {}
            }
            i += 1;
        }
        flush(
            &mut store,
            &mut cur_machine,
            &mut cur_default,
            &mut cur_login,
            &mut cur_password,
        );

        store
    }

    #[must_use]
    pub fn credentials_for(&self, host: &str) -> Option<(&str, &str)> {
        let lower = host.to_ascii_lowercase();
        let stripped = lower.strip_prefix("www.").unwrap_or(&lower);
        if let Some((u, p)) = self
            .machines
            .get(&lower)
            .or_else(|| self.machines.get(stripped))
        {
            return Some((u.as_str(), p.as_str()));
        }
        self.default.as_ref().map(|(u, p)| (u.as_str(), p.as_str()))
    }
}

fn default_netrc_path() -> Option<PathBuf> {
    if let Some(p) = std::env::var_os("NETRC") {
        let path = PathBuf::from(p);
        if path.is_file() {
            return Some(path);
        }
    }
    let home = std::env::var_os("HOME")
        .or_else(|| std::env::var_os("USERPROFILE"))
        .map(PathBuf::from)?;
    for name in [".netrc", "_netrc"] {
        let cand = home.join(name);
        if cand.is_file() {
            return Some(cand);
        }
    }
    None
}

fn tokenize_netrc(content: &str) -> Vec<String> {
    let mut out = Vec::new();
    for line in content.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        let mut chars = trimmed.chars().peekable();
        while let Some(&ch) = chars.peek() {
            if ch.is_whitespace() {
                chars.next();
                continue;
            }
            if ch == '#' {
                break;
            }
            if ch == '"' || ch == '\'' {
                let quote = ch;
                chars.next();
                let mut tok = String::new();
                for c in chars.by_ref() {
                    if c == quote {
                        break;
                    }
                    tok.push(c);
                }
                out.push(tok);
            } else {
                let mut tok = String::new();
                while let Some(&c) = chars.peek() {
                    if c.is_whitespace() {
                        break;
                    }
                    tok.push(c);
                    chars.next();
                }
                out.push(tok);
            }
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_netrc_machines_and_default() {
        let raw = r#"
# comment
machine youtube.com login user1 password "secret pass"
machine vimeo.com
  login vuser
  password vpass
default login defuser password defpass
"#;
        let store = NetrcStore::parse(raw);
        assert_eq!(
            store.credentials_for("www.youtube.com"),
            Some(("user1", "secret pass"))
        );
        assert_eq!(store.credentials_for("vimeo.com"), Some(("vuser", "vpass")));
        assert_eq!(
            store.credentials_for("other.org"),
            Some(("defuser", "defpass"))
        );
    }
}
