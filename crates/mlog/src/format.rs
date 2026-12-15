//! Number formatting for the UI.

/// Decimal digits in `n`.
pub fn digits(n: u64) -> usize {
    n.checked_ilog10().map_or(1, |d| d as usize + 1)
}

/// `1234567` → `"1,234,567"`.
pub fn count(n: u64) -> String {
    let plain = n.to_string();
    let mut out = String::with_capacity(plain.len() + plain.len() / 3);
    for (i, c) in plain.chars().enumerate() {
        if i > 0 && (plain.len() - i).is_multiple_of(3) {
            out.push(',');
        }
        out.push(c);
    }
    out
}

/// `1234567` → `"1234567"`, for the line-number gutter.
pub fn count_plain(n: u64) -> String {
    n.to_string()
}

/// A byte size in binary units: `"512 B"`, `"1.50 KiB"`, `"45.0 GiB"`.
pub fn bytes(n: u64) -> String {
    const UNITS: [&str; 5] = ["KiB", "MiB", "GiB", "TiB", "PiB"];
    if n < 1024 {
        return format!("{n} B");
    }
    let mut value = n as f64 / 1024.0;
    let mut unit = 0;
    while value >= 1024.0 && unit < UNITS.len() - 1 {
        value /= 1024.0;
        unit += 1;
    }
    let decimals = if value < 10.0 {
        2
    } else if value < 100.0 {
        1
    } else {
        0
    };
    format!("{value:.decimals$} {}", UNITS[unit])
}

/// A percentage, with one decimal below 10% so slow progress is visible. Never shows 100%
/// before the end.
pub fn percent(done: u64, total: u64) -> String {
    if total == 0 || done >= total {
        return "100%".into();
    }
    let p = done as f64 * 100.0 / total as f64;
    if p < 10.0 {
        format!("{:.1}%", (p * 10.0).floor() / 10.0)
    } else {
        format!("{:.0}%", p.floor().min(99.0))
    }
}

/// A number from a table, with separators: whole numbers as they are (`"1,234"`), others with
/// up to four decimals (`"4,609.6538"`), tiny ones in exponent form.
pub fn number(v: f64) -> String {
    if v.abs() >= 1e15 || !v.is_finite() {
        return format!("{v:e}");
    }
    let sign = if v < 0.0 { "-" } else { "" };
    if v.fract() == 0.0 {
        return format!("{sign}{}", count(v.abs() as u64));
    }
    let fixed = format!("{:.4}", v.abs());
    let fixed = fixed.trim_end_matches('0').trim_end_matches('.');
    if fixed == "0" {
        return format!("{v:.3e}");
    }
    let (whole, decimals) = fixed.split_once('.').unwrap_or((fixed, ""));
    let whole = count(whole.parse().unwrap_or(0));
    if decimals.is_empty() {
        format!("{sign}{whole}")
    } else {
        format!("{sign}{whole}.{decimals}")
    }
}

/// `n` as a share of `total`, with one decimal: `"30.0%"`; `"<0.1%"` for a little.
pub fn share(n: u64, total: u64) -> String {
    if total == 0 {
        return "0%".into();
    }
    let p = n as f64 * 100.0 / total as f64;
    if n > 0 && p < 0.05 {
        return "<0.1%".into();
    }
    format!("{p:.1}%")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn formats() {
        assert_eq!(digits(0), 1);
        assert_eq!(digits(9), 1);
        assert_eq!(digits(10), 2);
        assert_eq!(digits(123_456_789), 9);
        assert_eq!(count(0), "0");
        assert_eq!(count(999), "999");
        assert_eq!(count(1000), "1,000");
        assert_eq!(count(123_456_789), "123,456,789");
        assert_eq!(bytes(512), "512 B");
        assert_eq!(bytes(1536), "1.50 KiB");
        assert_eq!(bytes(48_318_382_080), "45.0 GiB");
        assert_eq!(bytes(5 * 1024 * 1024 * 1024), "5.00 GiB");
        assert_eq!(percent(1, 2), "50%");
        assert_eq!(percent(3, 1000), "0.3%");
        assert_eq!(percent(999, 1000), "99%");
        assert_eq!(percent(5, 0), "100%");
        assert_eq!(number(1234.0), "1,234");
        assert_eq!(number(-7.0), "-7");
        assert_eq!(number(13.5), "13.5");
        assert_eq!(number(2.0 / 3.0), "0.6667");
        assert_eq!(number(0.00001), "1.000e-5");
        assert_eq!(number(4609.65381), "4,609.6538");
        assert_eq!(number(-10735361.5), "-10,735,361.5");
        assert_eq!(number(2.99999), "3");
        assert_eq!(share(1, 4000), "<0.1%");
        assert_eq!(share(0, 4000), "0.0%");
        assert_eq!(share(3, 10), "30.0%");
        assert_eq!(share(1, 0), "0%");
    }
}
