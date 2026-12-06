use std::path::Path;
use std::sync::Arc;

use reqwest::cookie::Jar;
use url::Url;

use crate::error::HttpError;

pub fn load_netscape_cookie_jar(path: impl AsRef<Path>) -> Result<Arc<Jar>, HttpError> {
    let jar = Arc::new(Jar::default());
    load_netscape_cookies_into_jar(path, &jar)?;
    Ok(jar)
}

pub fn load_netscape_cookies_into_jar(
    path: impl AsRef<Path>,
    jar: &Arc<Jar>,
) -> Result<(), HttpError> {
    let content = std::fs::read_to_string(path)?;
    parse_netscape_cookies_into_jar(&content, jar);
    Ok(())
}

#[must_use]
pub fn parse_netscape_cookies(content: &str) -> Arc<Jar> {
    let jar = Arc::new(Jar::default());
    parse_netscape_cookies_into_jar(content, &jar);
    jar
}

pub fn parse_netscape_cookies_into_jar(content: &str, jar: &Jar) {
    for raw_line in content.lines() {
        let mut line = raw_line.trim();
        if line.is_empty() {
            continue;
        }
        let http_only = if let Some(rest) = line.strip_prefix("#HttpOnly_") {
            line = rest;
            true
        } else if line.starts_with('#') {
            continue;
        } else {
            false
        };

        let fields: Vec<&str> = line.split('\t').collect();
        if fields.len() < 7 {
            continue;
        }

        let domain = fields[0].trim();
        let path = fields[2].trim();
        let secure = fields[3].trim().eq_ignore_ascii_case("TRUE");
        let name = fields[5].trim();
        let value = fields[6].trim();

        if domain.is_empty() || name.is_empty() {
            continue;
        }

        let clean_domain = domain.trim_start_matches('.');
        let scheme = if secure { "https" } else { "http" };
        let url_str = format!("{scheme}://{clean_domain}{path}");
        let Ok(url) = Url::parse(&url_str) else {
            continue;
        };

        let mut header_val = format!("{name}={value}; Domain={domain}; Path={path}");
        if secure {
            header_val.push_str("; Secure");
        }
        if http_only {
            header_val.push_str("; HttpOnly");
        }
        jar.add_cookie_str(&header_val, &url);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use reqwest::cookie::CookieStore;

    #[test]
    fn parses_netscape_cookies_and_httponly() {
        let txt = "\
# Netscape HTTP Cookie File
.youtube.com\tTRUE\t/\tTRUE\t1893456000\tPREF\ttz=UTC
#HttpOnly_.example.com\tTRUE\t/\tFALSE\t1893456000\tSID\tabc123
invalid line
";
        let jar = parse_netscape_cookies(txt);
        let yt = Url::parse("https://www.youtube.com/watch").unwrap();
        let cookies = jar.cookies(&yt).unwrap();
        assert!(cookies.to_str().unwrap().contains("PREF=tz=UTC"));

        let ex = Url::parse("http://sub.example.com/").unwrap();
        let ex_cookies = jar.cookies(&ex).unwrap();
        assert!(ex_cookies.to_str().unwrap().contains("SID=abc123"));
    }
}
