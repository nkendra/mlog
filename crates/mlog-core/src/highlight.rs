//! Highlighters: rules that colour whole lines. Each is a pattern with a text colour, a
//! background colour or both. They are tried in order, and the first that matches a line
//! decides its colours (`docs/features.md`, Highlighting).

use std::fmt;

use serde::{Deserialize, Deserializer, Serialize, Serializer};

use crate::search::{Matcher, Mode, Query};

/// An sRGB colour, written `#rrggbb` in settings files.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct Rgb(pub u8, pub u8, pub u8);

impl Rgb {
    pub fn parse(text: &str) -> Option<Rgb> {
        let hex = text.trim().strip_prefix('#')?;
        if hex.len() != 6 || !hex.is_ascii() {
            return None;
        }
        let byte = |i: usize| u8::from_str_radix(&hex[i..i + 2], 16).ok();
        Some(Rgb(byte(0)?, byte(2)?, byte(4)?))
    }
}

impl fmt::Display for Rgb {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "#{:02x}{:02x}{:02x}", self.0, self.1, self.2)
    }
}

impl Serialize for Rgb {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.collect_str(self)
    }
}

impl<'de> Deserialize<'de> for Rgb {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Rgb, D::Error> {
        let text = String::deserialize(deserializer)?;
        Rgb::parse(&text).ok_or_else(|| {
            serde::de::Error::custom(format!("expected a colour like \"#ff8800\", got {text:?}"))
        })
    }
}

/// One highlighter, as saved in the settings.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Rule {
    pub pattern: String,
    pub mode: Mode,
    pub ignore_case: bool,
    /// Text colour; `None` keeps the theme's.
    pub foreground: Option<Rgb>,
    /// Line background; `None` keeps the theme's.
    pub background: Option<Rgb>,
    pub enabled: bool,
}

impl Default for Rule {
    /// No colours: a colour missing from a settings file means "keep the theme's".
    fn default() -> Self {
        Rule {
            pattern: String::new(),
            mode: Mode::Regex,
            ignore_case: false,
            foreground: None,
            background: None,
            enabled: true,
        }
    }
}

impl Rule {
    /// A new rule for the editor, with a background colour to start from.
    pub fn starter() -> Rule {
        Rule {
            background: Some(Rgb(0x7a, 0x2e, 0x2e)),
            ..Rule::default()
        }
    }

    pub fn query(&self) -> Query {
        Query {
            pattern: self.pattern.clone(),
            mode: self.mode,
            ignore_case: self.ignore_case,
            invert: false,
        }
    }

    /// Why the rule can't be used, if it can't.
    pub fn problem(&self) -> Option<String> {
        if self.pattern.is_empty() {
            return Some("Type a pattern".into());
        }
        Matcher::new(&self.query()).err()
    }
}

/// The colours a highlighter gives a line.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct LineStyle {
    pub foreground: Option<Rgb>,
    pub background: Option<Rgb>,
}

/// A compiled list of highlighters, ready to apply to lines.
#[derive(Default)]
pub struct Highlighters {
    compiled: Vec<(Matcher, LineStyle)>,
}

impl Highlighters {
    /// Compiles the enabled rules. Rules that are empty or don't compile are skipped (the
    /// editor shows why).
    pub fn new(rules: &[Rule]) -> Highlighters {
        let compiled = rules
            .iter()
            .filter(|r| r.enabled && (r.foreground.is_some() || r.background.is_some()))
            .filter_map(|r| {
                let matcher = Matcher::new(&r.query()).ok()?;
                Some((
                    matcher,
                    LineStyle {
                        foreground: r.foreground,
                        background: r.background,
                    },
                ))
            })
            .collect();
        Highlighters { compiled }
    }

    pub fn is_empty(&self) -> bool {
        self.compiled.is_empty()
    }

    /// The colours of the first highlighter that matches `line`.
    pub fn style(&self, line: &str) -> Option<LineStyle> {
        self.compiled
            .iter()
            .find(|(m, _)| m.matches_text(line))
            .map(|(_, style)| *style)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rule(pattern: &str, fg: Option<Rgb>, bg: Option<Rgb>) -> Rule {
        Rule {
            pattern: pattern.into(),
            foreground: fg,
            background: bg,
            ..Rule::default()
        }
    }

    #[test]
    fn colours_parse_and_print() {
        assert_eq!(Rgb::parse("#ff8800"), Some(Rgb(255, 136, 0)));
        assert_eq!(Rgb::parse(" #FF8800 "), Some(Rgb(255, 136, 0)));
        assert_eq!(Rgb::parse("ff8800"), None);
        assert_eq!(Rgb::parse("#ff88"), None);
        assert_eq!(Rgb::parse("#ff88zz"), None);
        assert_eq!(Rgb::parse("#ff88é"), None);
        assert_eq!(Rgb(1, 2, 255).to_string(), "#0102ff");
    }

    #[test]
    fn the_first_matching_rule_wins() {
        let red = Some(Rgb(200, 0, 0));
        let blue = Some(Rgb(0, 0, 200));
        let rules = vec![
            rule("ERROR", red, None),
            rule("db", None, blue),
            Rule {
                enabled: false,
                ..rule("cache", red, blue)
            },
            rule("(", red, None),      // doesn't compile: skipped
            rule("", red, None),       // empty: skipped
            rule("plain", None, None), // no colours: skipped
        ];
        let h = Highlighters::new(&rules);
        assert_eq!(h.compiled.len(), 2);
        let style = |line| h.style(line);
        assert_eq!(style("ERROR [db] down").unwrap().foreground, red);
        assert_eq!(style("INFO [db] up").unwrap().background, blue);
        assert_eq!(style("INFO [cache] hit"), None);
        assert!(rules[3].problem().is_some());
        assert_eq!(rules[4].problem().as_deref(), Some("Type a pattern"));
        assert_eq!(rules[0].problem(), None);
    }
}
