//! Text encodings. UTF-8 and Latin-1 for now. UTF-16 is detected so it can be reported, and
//! will be supported later (`docs/architecture.md`, section 5.2).

use std::borrow::Cow;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Encoding {
    Utf8,
    /// ISO-8859-1: every byte is the code point of the same value. Never fails to decode.
    Latin1,
    /// Detected by its byte-order mark but not supported yet.
    Utf16Le,
    Utf16Be,
}

impl Encoding {
    pub fn name(self) -> &'static str {
        match self {
            Encoding::Utf8 => "UTF-8",
            Encoding::Latin1 => "Latin-1",
            Encoding::Utf16Le => "UTF-16LE",
            Encoding::Utf16Be => "UTF-16BE",
        }
    }

    pub fn is_supported(self) -> bool {
        matches!(self, Encoding::Utf8 | Encoding::Latin1)
    }

    /// The encodings a user can choose.
    pub const CHOICES: [Encoding; 2] = [Encoding::Utf8, Encoding::Latin1];

    pub(crate) fn to_u8(self) -> u8 {
        match self {
            Encoding::Utf8 => 1,
            Encoding::Latin1 => 2,
            Encoding::Utf16Le => 3,
            Encoding::Utf16Be => 4,
        }
    }

    pub(crate) fn from_u8(value: u8) -> Option<Encoding> {
        match value {
            1 => Some(Encoding::Utf8),
            2 => Some(Encoding::Latin1),
            3 => Some(Encoding::Utf16Le),
            4 => Some(Encoding::Utf16Be),
            _ => None,
        }
    }
}

/// What [`detect`] found.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Detected {
    pub encoding: Encoding,
    /// Length of the byte-order mark at the start of the file, if any.
    pub bom_len: usize,
}

/// Guesses the encoding from the start of a file (64 KiB is plenty). A byte-order mark wins.
/// Otherwise the sample is UTF-8 if it is valid UTF-8, allowing a character cut off at the end
/// of the sample, and Latin-1 if not.
pub fn detect(sample: &[u8]) -> Detected {
    let (encoding, bom_len) = if sample.starts_with(&[0xEF, 0xBB, 0xBF]) {
        (Encoding::Utf8, 3)
    } else if sample.starts_with(&[0xFF, 0xFE]) {
        (Encoding::Utf16Le, 2)
    } else if sample.starts_with(&[0xFE, 0xFF]) {
        (Encoding::Utf16Be, 2)
    } else {
        let encoding = match std::str::from_utf8(sample) {
            Ok(_) => Encoding::Utf8,
            // `error_len() == None` means the input ended mid-character: still UTF-8.
            Err(err) if err.error_len().is_none() => Encoding::Utf8,
            Err(_) => Encoding::Latin1,
        };
        (encoding, 0)
    };
    Detected { encoding, bom_len }
}

/// Decodes one line for display. Invalid UTF-8 becomes U+FFFD. A trailing CR is removed.
pub fn decode_line(bytes: &[u8], encoding: Encoding) -> Cow<'_, str> {
    let bytes = bytes.strip_suffix(b"\r").unwrap_or(bytes);
    match encoding {
        Encoding::Latin1 => {
            if bytes.is_ascii() {
                // ASCII is the same in both, and valid UTF-8.
                Cow::Borrowed(std::str::from_utf8(bytes).unwrap_or_default())
            } else {
                Cow::Owned(bytes.iter().map(|&b| char::from(b)).collect())
            }
        }
        _ => String::from_utf8_lossy(bytes),
    }
}

/// Makes control characters visible for display, one character for one, so character
/// positions still match the original text. C0 controls become the Unicode "control picture"
/// symbols (U+2400 to U+241F) and DEL becomes U+2421. Tabs are kept. Borrows when there is
/// nothing to replace.
pub fn display_text(text: &str) -> Cow<'_, str> {
    let needs = |c: char| (c < ' ' && c != '\t') || c == '\u{7f}';
    if !text.chars().any(needs) {
        return Cow::Borrowed(text);
    }
    Cow::Owned(
        text.chars()
            .map(|c| match c {
                '\t' => c,
                '\u{0}'..='\u{1f}' => char::from_u32(0x2400 + c as u32).unwrap_or(c),
                '\u{7f}' => '\u{2421}',
                _ => c,
            })
            .collect(),
    )
}

/// Drops a UTF-8 character cut off at the end of `bytes`, so a line shortened for display
/// doesn't end in U+FFFD. Complete or non-UTF-8 input is returned unchanged.
pub fn trim_partial_utf8(bytes: &[u8]) -> &[u8] {
    for back in 1..=bytes.len().min(4) {
        let b = bytes[bytes.len() - back];
        if b & 0xC0 != 0x80 {
            // The start of the last character. How many bytes should it have?
            let needed = match b {
                0xF0.. => 4,
                0xE0.. => 3,
                0xC0.. => 2,
                _ => 1,
            };
            return if needed > back {
                &bytes[..bytes.len() - back]
            } else {
                bytes
            };
        }
    }
    bytes
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn trims_only_a_cut_off_character() {
        let s = "ab\u{e9}\u{20ac}".as_bytes(); // é is 2 bytes, € is 3
        assert_eq!(trim_partial_utf8(s), s);
        assert_eq!(trim_partial_utf8(&s[..s.len() - 1]), "ab\u{e9}".as_bytes());
        assert_eq!(trim_partial_utf8(&s[..s.len() - 2]), "ab\u{e9}".as_bytes());
        assert_eq!(trim_partial_utf8(&s[..3]), b"ab");
        assert_eq!(trim_partial_utf8(b"plain"), b"plain");
        assert_eq!(trim_partial_utf8(b""), b"");
    }

    #[test]
    fn detection() {
        assert_eq!(detect(b"plain ascii\n").encoding, Encoding::Utf8);
        assert_eq!(detect("caf\u{e9}\n".as_bytes()).encoding, Encoding::Utf8);
        assert_eq!(detect(b"caf\xe9\n").encoding, Encoding::Latin1);
        // A multi-byte character cut off by the sample boundary is still UTF-8.
        assert_eq!(detect(&"ab\u{e9}".as_bytes()[..3]).encoding, Encoding::Utf8);
        assert_eq!(
            detect(b"\xEF\xBB\xBFhello"),
            Detected {
                encoding: Encoding::Utf8,
                bom_len: 3
            }
        );
        assert_eq!(detect(b"\xFF\xFEh\0").encoding, Encoding::Utf16Le);
        assert!(!Encoding::Utf16Be.is_supported());
    }

    #[test]
    fn control_characters_become_visible() {
        assert!(matches!(display_text("plain\ttext"), Cow::Borrowed(_)));
        assert_eq!(
            display_text("a\u{0}b\u{1b}[0m\u{7f}"),
            "a\u{2400}b\u{241b}[0m\u{2421}"
        );
        let original = "x\u{7}y";
        assert_eq!(
            display_text(original).chars().count(),
            original.chars().count()
        );
    }

    #[test]
    fn decoding() {
        assert_eq!(decode_line(b"abc\r", Encoding::Utf8), "abc");
        assert_eq!(decode_line(b"caf\xe9", Encoding::Latin1), "caf\u{e9}");
        assert_eq!(
            decode_line(b"bad \xff byte", Encoding::Utf8),
            "bad \u{fffd} byte"
        );
        assert!(matches!(
            decode_line(b"ascii", Encoding::Latin1),
            Cow::Borrowed(_)
        ));
    }
}
