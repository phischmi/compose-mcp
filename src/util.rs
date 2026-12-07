use serde::Serialize;
use serde_json::Value;

/// Behält das Ende eines Textes (Fehler stehen meist unten) und kürzt auf `max` Bytes.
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
    format!("[… {} Bytes gekürzt …]\n{cut}", s.len() - cut.len())
}

/// Kompaktes JSON: spart gegenüber pretty rund ein Drittel der Tokens.
pub fn to_json<T: Serialize>(v: &T) -> Result<String, String> {
    serde_json::to_string(v).map_err(|e| e.to_string())
}

/// Ersetzt Werte in `KEY=VALUE`-Listen durch `***` (Container-Env).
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

/// Entfernt Felder aus einem JSON-Objekt.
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
}
