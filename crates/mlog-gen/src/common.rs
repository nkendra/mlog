//! Shared helpers: size parsing, a synthetic clock, and fake values (IPs, UUIDs, hosts).

use std::fmt::Write as _;

use crate::rng::Rng;

/// Parses a size such as `1000`, `64K`, `100M` or `5G` (binary units: K = 1024).
pub fn parse_size(text: &str) -> Result<u64, String> {
    let text = text.trim();
    let (digits, multiplier) = match text.char_indices().last() {
        Some((i, c)) if c.is_ascii_alphabetic() => {
            let multiplier = match c.to_ascii_uppercase() {
                'K' => 1u64 << 10,
                'M' => 1u64 << 20,
                'G' => 1u64 << 30,
                'T' => 1u64 << 40,
                _ => return Err(format!("unknown size unit '{c}' (use K, M, G or T)")),
            };
            (&text[..i], multiplier)
        }
        _ => (text, 1),
    };
    let value: u64 = digits
        .parse()
        .map_err(|_| format!("'{text}' is not a size such as 100M or 5G"))?;
    value
        .checked_mul(multiplier)
        .ok_or_else(|| format!("size '{text}' is too large"))
}

/// A monotonically advancing fake clock, formatted as `YYYY-MM-DD HH:MM:SS.mmm`.
pub struct Clock {
    /// Milliseconds since 1970-01-01T00:00:00.
    ms: i64,
}

impl Clock {
    /// Starts at midnight on the given date.
    pub fn starting(year: i64, month: u32, day: u32) -> Self {
        Clock {
            ms: days_from_civil(year, month, day) * 86_400_000,
        }
    }

    pub fn advance(&mut self, ms: u64) {
        self.ms += ms as i64;
    }

    /// Appends `YYYY-MM-DD HH:MM:SS.mmm`, or `YYYY-MM-DDTHH:MM:SS.mmmZ` when `iso` is true.
    pub fn write(&self, out: &mut String, iso: bool) {
        let days = self.ms.div_euclid(86_400_000);
        let ms_of_day = self.ms.rem_euclid(86_400_000);
        let (y, m, d) = civil_from_days(days);
        let (hh, mm, ss, ms) = (
            ms_of_day / 3_600_000,
            ms_of_day / 60_000 % 60,
            ms_of_day / 1000 % 60,
            ms_of_day % 1000,
        );
        let (sep, suffix) = if iso { ('T', "Z") } else { (' ', "") };
        let _ = write!(
            out,
            "{y:04}-{m:02}-{d:02}{sep}{hh:02}:{mm:02}:{ss:02}.{ms:03}{suffix}"
        );
    }
}

/// Days since 1970-01-01 for a proleptic Gregorian date (Howard Hinnant's algorithm).
pub fn days_from_civil(year: i64, month: u32, day: u32) -> i64 {
    let y = if month <= 2 { year - 1 } else { year };
    let era = (if y >= 0 { y } else { y - 399 }) / 400;
    let yoe = (y - era * 400) as u64;
    let mp = u64::from((month + 9) % 12);
    let doy = (153 * mp + 2) / 5 + u64::from(day) - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe as i64 - 719_468
}

/// The inverse of [`days_from_civil`].
pub fn civil_from_days(days: i64) -> (i64, u32, u32) {
    let z = days + 719_468;
    let era = (if z >= 0 { z } else { z - 146_096 }) / 146_097;
    let doe = (z - era * 146_097) as u64;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let month = (if mp < 10 { mp + 3 } else { mp - 9 }) as u32;
    let year = yoe as i64 + era * 400 + i64::from(month <= 2);
    (year, month, day)
}

pub fn write_ip(out: &mut String, rng: &mut Rng) {
    let _ = write!(
        out,
        "10.{}.{}.{}",
        rng.below(256),
        rng.below(256),
        rng.range(1, 254)
    );
}

pub fn write_uuid(out: &mut String, rng: &mut Rng) {
    let a = rng.next_u64();
    let b = rng.next_u64();
    let _ = write!(
        out,
        "{:08x}-{:04x}-4{:03x}-{:04x}-{:012x}",
        a >> 32,
        (a >> 16) & 0xffff,
        a & 0xfff,
        (b >> 48) & 0x3fff | 0x8000,
        b & 0xffff_ffff_ffff
    );
}

pub fn write_host(out: &mut String, rng: &mut Rng) {
    let role = rng.pick(&["db", "cache", "api", "queue", "auth", "storage"]);
    let _ = write!(out, "{role}-{:02}.example.internal", rng.range(1, 24));
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sizes() {
        assert_eq!(parse_size("1000"), Ok(1000));
        assert_eq!(parse_size("64K"), Ok(64 * 1024));
        assert_eq!(parse_size("100m"), Ok(100 * 1024 * 1024));
        assert_eq!(parse_size("5G"), Ok(5 * 1024 * 1024 * 1024));
        assert!(parse_size("5X").is_err());
        assert!(parse_size("big").is_err());
        assert!(parse_size("99999999999T").is_err());
    }

    #[test]
    fn dates_round_trip() {
        assert_eq!(days_from_civil(1970, 1, 1), 0);
        assert_eq!(days_from_civil(2000, 3, 1), 11_017);
        for days in [-1, 0, 59, 11_016, 11_017, 20_468, 20_833] {
            let (y, m, d) = civil_from_days(days);
            assert_eq!(days_from_civil(y, m, d), days);
        }
        assert_eq!(civil_from_days(days_from_civil(2026, 1, 15)), (2026, 1, 15));
        assert_eq!(civil_from_days(days_from_civil(2024, 2, 29)), (2024, 2, 29));
    }

    #[test]
    fn clock_formats_and_rolls_over_midnight() {
        let mut clock = Clock::starting(2026, 12, 31);
        clock.advance(86_399_999);
        let mut s = String::new();
        clock.write(&mut s, false);
        assert_eq!(s, "2026-12-31 23:59:59.999");
        clock.advance(1);
        s.clear();
        clock.write(&mut s, true);
        assert_eq!(s, "2027-01-01T00:00:00.000Z");
    }
}
