use serde::Serialize;
use serde_json::Value;

/// Keeps the end of a text (errors are usually at the bottom) and truncates to `max` bytes.
pub fn truncate_tail(s: &str, max: usize) -> String {
    if s.len() <= max {
        return s.to_string();
    }
    let mut start = s.len() - max;
    while !s.is_char_boundary(start) {
        start += 1;
    }
    let cut = &s[start..];
    let cut = cut.find('\n').map(|i| &cut[i + 1..]).unwrap_or(cut);
    format!("[… {} bytes truncated …]\n{cut}", s.len() - cut.len())
}

/// Compact JSON: about a third fewer tokens than pretty-printed.
pub fn to_json<T: Serialize>(v: &T) -> Result<String, String> {
    serde_json::to_string(v).map_err(|e| e.to_string())
}

/// Replaces the values in `KEY=VALUE` lists with `***` (container env).
pub fn redact_env_list(v: &mut Value) {
    if let Value::Array(items) = v {
        for item in items {
            if let Value::String(s) = item
                && let Some((k, _)) = s.split_once('=')
            {
                *s = format!("{k}=***");
            }
        }
    }
}

/// Removes fields from a JSON object.
pub fn drop_keys(v: &mut Value, keys: &[&str]) {
    if let Value::Object(map) = v {
        for k in keys {
            map.remove(*k);
        }
    }
}

pub fn short_id(id: &str) -> String {
    let id = id.strip_prefix("sha256:").unwrap_or(id);
    id.chars().take(12).collect()
}

pub fn human_bytes(b: u64) -> String {
    const UNITS: [&str; 5] = ["B", "KiB", "MiB", "GiB", "TiB"];
    let mut v = b as f64;
    let mut i = 0;
    while v >= 1024.0 && i < UNITS.len() - 1 {
        v /= 1024.0;
        i += 1;
    }
    if i == 0 {
        format!("{b} B")
    } else {
        format!("{v:.1} {}", UNITS[i])
    }
}

/// Unix time (seconds) as "YYYY-MM-DD HH:MM:SS" in UTC.
pub fn fmt_unix_utc(secs: i64) -> String {
    let days = secs.div_euclid(86400);
    let rem = secs.rem_euclid(86400);
    let (y, m, d) = civil_from_days(days);
    format!(
        "{y:04}-{m:02}-{d:02} {:02}:{:02}:{:02}",
        rem / 3600,
        rem % 3600 / 60,
        rem % 60
    )
}

/// Parses the RFC 3339 timestamps Docker returns ("2026-12-08T12:00:40.123456789Z",
/// also with a "+01:00" offset) into unix seconds. Docker's "zero" time
/// (0001-01-01…) and anything unparsable give `None`.
pub fn parse_rfc3339(s: &str) -> Option<i64> {
    let b = s.as_bytes();
    if b.len() < 20 || b[4] != b'-' || b[7] != b'-' || b[10] != b'T' {
        return None;
    }
    let num = |r: std::ops::Range<usize>| s.get(r)?.parse::<i64>().ok();
    let (y, mo, d) = (num(0..4)?, num(5..7)?, num(8..10)?);
    let (h, mi, sec) = (num(11..13)?, num(14..16)?, num(17..19)?);
    if y < 1970 {
        return None;
    }
    // Skip fractional seconds, then read the zone.
    let mut i = 19;
    if b.get(i) == Some(&b'.') {
        i += 1;
        while b.get(i).is_some_and(u8::is_ascii_digit) {
            i += 1;
        }
    }
    let offset = match b.get(i)? {
        b'Z' | b'z' => 0,
        sign @ (b'+' | b'-') => {
            let oh = num(i + 1..i + 3)?;
            let om = num(i + 4..i + 6)?;
            let o = oh * 3600 + om * 60;
            if *sign == b'+' { o } else { -o }
        }
        _ => return None,
    };
    Some(days_from_civil(y, mo, d) * 86400 + h * 3600 + mi * 60 + sec - offset)
}

pub fn now_unix() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_secs() as i64)
}

// Howard Hinnant's algorithms for the proleptic Gregorian calendar.
fn days_from_civil(y: i64, m: i64, d: i64) -> i64 {
    let y = if m <= 2 { y - 1 } else { y };
    let era = y.div_euclid(400);
    let yoe = y - era * 400;
    let doy = (153 * (if m > 2 { m - 3 } else { m + 9 }) + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146097 + doe - 719468
}

fn civil_from_days(z: i64) -> (i64, i64, i64) {
    let z = z + 719468;
    let era = z.div_euclid(146097);
    let doe = z - era * 146097;
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    (
        if m <= 2 {
            yoe + era * 400 + 1
        } else {
            yoe + era * 400
        },
        m,
        d,
    )
}

/// Line diff between two texts.
pub struct Diff {
    pub added: usize,
    pub removed: usize,
    /// Unified-style hunks with `context` lines around each change; empty if equal.
    pub text: String,
}

/// Simple line diff (common prefix/suffix, LCS on the rest). Compose and config files are
/// small; for very large changed regions the whole region is shown as replaced.
pub fn line_diff(old: &str, new: &str, context: usize) -> Diff {
    let a: Vec<&str> = old.lines().collect();
    let b: Vec<&str> = new.lines().collect();
    let pre = a.iter().zip(&b).take_while(|(x, y)| x == y).count();
    let suf = a[pre..]
        .iter()
        .rev()
        .zip(b[pre..].iter().rev())
        .take_while(|(x, y)| x == y)
        .count();
    let (am, bm) = (&a[pre..a.len() - suf], &b[pre..b.len() - suf]);

    // ops: (kind, old line index, new line index); kind ' ', '-', '+'
    let mut ops: Vec<(char, usize, usize)> = (0..pre).map(|i| (' ', i, i)).collect();
    if am.len().saturating_mul(bm.len()) <= 4_000_000 {
        let (n, m) = (am.len(), bm.len());
        let mut lcs = vec![0u32; (n + 1) * (m + 1)];
        for i in (0..n).rev() {
            for j in (0..m).rev() {
                lcs[i * (m + 1) + j] = if am[i] == bm[j] {
                    lcs[(i + 1) * (m + 1) + j + 1] + 1
                } else {
                    lcs[(i + 1) * (m + 1) + j].max(lcs[i * (m + 1) + j + 1])
                };
            }
        }
        let (mut i, mut j) = (0, 0);
        while i < n || j < m {
            if i < n && j < m && am[i] == bm[j] {
                ops.push((' ', pre + i, pre + j));
                i += 1;
                j += 1;
            } else if i < n && (j == m || lcs[(i + 1) * (m + 1) + j] >= lcs[i * (m + 1) + j + 1]) {
                ops.push(('-', pre + i, pre + j));
                i += 1;
            } else {
                ops.push(('+', pre + i, pre + j));
                j += 1;
            }
        }
    } else {
        ops.extend((0..am.len()).map(|i| ('-', pre + i, pre)));
        ops.extend((0..bm.len()).map(|j| ('+', pre + am.len(), pre + j)));
    }
    ops.extend((0..suf).map(|k| (' ', a.len() - suf + k, b.len() - suf + k)));

    let added = ops.iter().filter(|o| o.0 == '+').count();
    let removed = ops.iter().filter(|o| o.0 == '-').count();
    let mut text = String::new();
    let changed: Vec<usize> = (0..ops.len()).filter(|&k| ops[k].0 != ' ').collect();
    let mut k = 0;
    while k < changed.len() {
        // Group changes whose context windows touch into one hunk.
        let start = changed[k].saturating_sub(context);
        let mut end = changed[k];
        while k + 1 < changed.len() && changed[k + 1] <= end + 2 * context + 1 {
            k += 1;
            end = changed[k];
        }
        let end = (end + context).min(ops.len() - 1);
        let (_, oi, ni) = ops[start];
        text.push_str(&format!("@@ -{} +{} @@\n", oi + 1, ni + 1));
        for &(kind, oi, ni) in &ops[start..=end] {
            let line = if kind == '+' { b[ni] } else { a[oi] };
            text.push(kind);
            text.push_str(line);
            text.push('\n');
        }
        k += 1;
    }
    Diff {
        added,
        removed,
        text,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tail() {
        let s = "line1\nline2\nline3\n";
        assert_eq!(truncate_tail(s, 100), s);
        let t = truncate_tail(s, 8);
        assert!(t.ends_with("line3\n"));
        assert!(t.starts_with("[…"));
    }

    #[test]
    fn redact() {
        let mut v = serde_json::json!(["A=1", "PASSWORD=geheim", "NOEQ"]);
        redact_env_list(&mut v);
        assert_eq!(v, serde_json::json!(["A=***", "PASSWORD=***", "NOEQ"]));
    }

    #[test]
    fn time() {
        assert_eq!(fmt_unix_utc(0), "1970-01-01 00:00:00");
        assert_eq!(fmt_unix_utc(1_796_731_200), "2026-12-08 12:00:00");
        assert_eq!(
            parse_rfc3339("2026-12-08T12:00:00.123456789Z"),
            Some(1_796_731_200)
        );
        assert_eq!(
            parse_rfc3339("2026-12-08T13:00:00+01:00"),
            Some(1_796_731_200)
        );
        assert_eq!(parse_rfc3339("0001-01-01T00:00:00Z"), None);
        assert_eq!(parse_rfc3339("garbage"), None);
    }

    #[test]
    fn diff() {
        let d = line_diff("a\nb\nc\nd\ne\nf\ng\n", "a\nb\nC\nd\ne\nf\ng\nh\n", 1);
        assert_eq!((d.added, d.removed), (2, 1));
        assert_eq!(d.text, "@@ -2 +2 @@\n b\n-c\n+C\n d\n@@ -7 +7 @@\n g\n+h\n");
        let same = line_diff("x\ny\n", "x\ny\n", 3);
        assert_eq!((same.added, same.removed, same.text.as_str()), (0, 0, ""));
        let new = line_diff("", "a\nb\n", 3);
        assert_eq!((new.added, new.text.as_str()), (2, "@@ -1 +1 @@\n+a\n+b\n"));
    }
}
