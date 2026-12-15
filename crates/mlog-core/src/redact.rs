//! Redaction for text that leaves mlog through the query layer (`docs/architecture.md`,
//! section 9.5). Each kind of value (IP addresses, emails, MAC addresses, tokens, and custom
//! patterns) is replaced by a pseudonym such as `<ip-3>`. The same value always gets the same
//! pseudonym, so equal values still look equal, and a pseudonym that comes back in a request
//! (a search pattern, a path) is turned back into the value before it is used.

use std::collections::HashMap;
use std::sync::Mutex;

use regex::Regex;
use serde::{Deserialize, Serialize};

/// What to redact. Saved in the `[claude.redact]` settings.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct RedactSettings {
    pub ip: bool,
    pub email: bool,
    pub mac: bool,
    /// Long strings of hex or base64 letters, like keys and session tokens.
    pub tokens: bool,
    /// More patterns (regexes), each redacted as `<custom-N>`.
    pub custom: Vec<String>,
}

impl Default for RedactSettings {
    fn default() -> Self {
        RedactSettings {
            ip: true,
            email: true,
            mac: true,
            tokens: true,
            custom: Vec::new(),
        }
    }
}

impl RedactSettings {
    pub fn none() -> RedactSettings {
        RedactSettings {
            ip: false,
            email: false,
            mac: false,
            tokens: false,
            custom: Vec::new(),
        }
    }
}

struct Kind {
    name: &'static str,
    regex: Regex,
}

/// Replaces sensitive values with pseudonyms, consistently for its lifetime.
pub struct Redactor {
    kinds: Vec<Kind>,
    /// Value to pseudonym, and back.
    names: Mutex<Names>,
}

#[derive(Default)]
struct Names {
    forward: HashMap<String, String>,
    back: HashMap<String, String>,
    counts: HashMap<&'static str, u64>,
}

const EMAIL: &str = r"[A-Za-z0-9._%+-]+@[A-Za-z0-9-]+(?:\.[A-Za-z0-9-]+)*\.[A-Za-z]{2,}";
const MAC: &str = r"\b[0-9A-Fa-f]{2}(?:[:-][0-9A-Fa-f]{2}){5}\b";
const IPV4: &str =
    r"\b(?:(?:25[0-5]|2[0-4]\d|1\d\d|[1-9]?\d)\.){3}(?:25[0-5]|2[0-4]\d|1\d\d|[1-9]?\d)\b";
/// Full and compressed IPv6 forms with at least three groups; not `::` alone or times.
const IPV6: &str = r"\b(?:[0-9A-Fa-f]{1,4}:){7}[0-9A-Fa-f]{1,4}\b|\b(?:[0-9A-Fa-f]{1,4}:){1,6}:(?:[0-9A-Fa-f]{1,4}:){0,5}[0-9A-Fa-f]{1,4}\b";
/// 32 or more hex or base64 characters with at least one digit and one letter.
const TOKEN: &str = r"\b[A-Za-z0-9+/_-]{32,}={0,2}";

/// The kinds `settings` turns on, as (pseudonym prefix, regex), in the order they apply:
/// emails before tokens, MACs before IPv6. A `token` match counts only if
/// [`looks_like_token`].
pub(crate) fn patterns(settings: &RedactSettings) -> Vec<(&'static str, &str)> {
    let mut out = Vec::new();
    if settings.email {
        out.push(("email", EMAIL));
    }
    if settings.mac {
        out.push(("mac", MAC));
    }
    if settings.ip {
        out.push(("ip", IPV4));
        out.push(("ip", IPV6));
    }
    if settings.tokens {
        out.push(("token", TOKEN));
    }
    for pattern in &settings.custom {
        out.push(("custom", pattern.as_str()));
    }
    out
}

impl Redactor {
    /// A redactor for `settings`. A custom pattern that isn't a valid regex is an error.
    pub fn new(settings: &RedactSettings) -> Result<Redactor, String> {
        let mut kinds = Vec::new();
        for (name, pattern) in patterns(settings) {
            let regex =
                Regex::new(pattern).map_err(|e| format!("Redaction pattern {pattern:?}: {e}"))?;
            kinds.push(Kind { name, regex });
        }
        Ok(Redactor {
            kinds,
            names: Mutex::new(Names::default()),
        })
    }

    pub fn is_off(&self) -> bool {
        self.kinds.is_empty()
    }

    /// `text` with every sensitive value replaced by its pseudonym.
    pub fn redact(&self, text: &str) -> String {
        if self.kinds.is_empty() {
            return text.to_string();
        }
        let mut out = text.to_string();
        let mut names = self.names.lock().unwrap();
        for kind in &self.kinds {
            if !kind.regex.is_match(&out) {
                continue;
            }
            out = kind
                .regex
                .replace_all(&out, |caps: &regex::Captures| {
                    let value = &caps[0];
                    if kind.name == "token" && !looks_like_token(value.as_bytes()) {
                        return value.to_string();
                    }
                    names.pseudonym(kind.name, value)
                })
                .into_owned();
        }
        out
    }

    /// `text` with pseudonyms turned back into the values they stand for. With `as_regex`,
    /// each value is escaped, for use inside a regex.
    pub fn restore(&self, text: &str, as_regex: bool) -> String {
        let names = self.names.lock().unwrap();
        if names.back.is_empty() || !text.contains('<') {
            return text.to_string();
        }
        let pseudonym = Regex::new(r"<(?:ip|email|mac|token|custom)-\d+>").unwrap();
        pseudonym
            .replace_all(text, |caps: &regex::Captures| {
                match names.back.get(&caps[0]) {
                    Some(value) if as_regex => regex::escape(value),
                    Some(value) => value.clone(),
                    None => caps[0].to_string(),
                }
            })
            .into_owned()
    }
}

impl Names {
    fn pseudonym(&mut self, kind: &'static str, value: &str) -> String {
        if let Some(name) = self.forward.get(value) {
            return name.clone();
        }
        let n = self.counts.entry(kind).or_insert(0);
        *n += 1;
        let name = format!("<{kind}-{n}>");
        self.forward.insert(value.to_string(), name.clone());
        self.back.insert(name.clone(), value.to_string());
        name
    }
}

/// A token has letters and digits mixed, so long words and long numbers aren't tokens.
pub(crate) fn looks_like_token(s: &[u8]) -> bool {
    s.iter().any(u8::is_ascii_digit) && s.iter().any(u8::is_ascii_alphabetic)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn values_get_consistent_pseudonyms() {
        let r = Redactor::new(&RedactSettings::default()).unwrap();
        let text = "from 10.1.2.3 to 10.1.2.4, again 10.1.2.3; mail ops@example.com \
                    mac 00:1a:2b:3c:4d:5e v6 2001:db8::8a2e:370:7334 key \
                    a1b2c3d4e5f60718293a4b5c6d7e8f90a1b2c3d4";
        let out = r.redact(text);
        assert_eq!(
            out,
            "from <ip-1> to <ip-2>, again <ip-1>; mail <email-1> mac <mac-1> v6 <ip-3> key \
             <token-1>"
        );
        // Times, versions, plain numbers and long words stay.
        let plain = "12:30:45 v1.2.3 build 20260101 averyveryverylongidentifierwithoutanydigits";
        assert_eq!(r.redact(plain), plain);
        // Pseudonyms come back as their values.
        assert_eq!(
            r.restore("host <ip-2> or <ip-9>", false),
            "host 10.1.2.4 or <ip-9>"
        );
        assert_eq!(r.restore("<ip-1>", true), r"10\.1\.2\.3");
    }

    #[test]
    fn custom_patterns_and_off() {
        let settings = RedactSettings {
            custom: vec![r"SITE-\d+".into()],
            ..RedactSettings::none()
        };
        let r = Redactor::new(&settings).unwrap();
        assert_eq!(r.redact("SITE-12 at 10.0.0.1"), "<custom-1> at 10.0.0.1");
        assert!(Redactor::new(&RedactSettings::none()).unwrap().is_off());
        assert!(
            Redactor::new(&RedactSettings {
                custom: vec!["(".into()],
                ..RedactSettings::none()
            })
            .is_err()
        );
    }
}
