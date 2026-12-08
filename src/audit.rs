//! Audit log: every call of a tool that changes something is logged under the tracing
//! target `audit` (client address, tool, arguments, outcome, duration). File contents and
//! `.env` values are never logged; tools that write files add a diff line of their own.
//!
//! Filter in the container log: `docker logs compose-mcp 2>&1 | grep audit`

use serde_json::{Map, Value};

/// Arguments whose values are replaced: file contents by their size, values by "***".
const CONTENT_KEYS: [&str; 1] = ["content"];
const SECRET_KEYS: [&str; 1] = ["value"];

/// Arguments of a tool call as compact JSON, without file contents and secret values.
pub fn sanitize_args(args: Option<&Map<String, Value>>) -> String {
    let Some(args) = args else {
        return "{}".into();
    };
    let mut clean = Map::new();
    for (k, v) in args {
        let v = if CONTENT_KEYS.contains(&k.as_str()) {
            let len = v.as_str().map_or(0, str::len);
            Value::String(format!("<{len} bytes>"))
        } else if SECRET_KEYS.contains(&k.as_str()) && !v.is_null() {
            Value::String("***".into())
        } else {
            v.clone()
        };
        clean.insert(k.clone(), v);
    }
    let s = Value::Object(clean).to_string();
    if s.len() > 1000 {
        let mut end = 1000;
        while !s.is_char_boundary(end) {
            end -= 1;
        }
        format!("{}…", &s[..end])
    } else {
        s
    }
}

/// The line of a tool's result text that says what happened, shortened: for failures the
/// first line marked ✘/⚠ (results can start with what did work), else the first line.
pub fn outcome(text: &str, failed: bool) -> String {
    let line = failed
        .then(|| {
            text.lines()
                .map(str::trim)
                .find(|l| l.starts_with('✘') || l.starts_with('⚠'))
        })
        .flatten()
        .or_else(|| text.lines().map(str::trim).find(|l| !l.is_empty()))
        .unwrap_or_default();
    let mut out: String = line.chars().take(200).collect();
    if line.chars().count() > 200 {
        out.push('…');
    }
    out
}

/// Writes the record of one tool call that changes something.
pub fn tool_call(client: &str, tool: &str, args: &str, ms: u64, failed: bool, outcome: &str) {
    if failed {
        tracing::warn!(target: "audit", args, "{tool} FAILED from {client} in {ms} ms: {outcome}");
    } else {
        tracing::info!(target: "audit", args, "{tool} from {client} in {ms} ms: {outcome}");
    }
}

/// Detail record for a written file: what changed, as a diff (one log line, newlines escaped).
pub fn file_changed(tool: &str, path: &std::path::Path, diff: &crate::util::Diff) {
    let mut text = diff.text.trim_end();
    if text.len() > 8192 {
        let mut end = 8192;
        while !text.is_char_boundary(end) {
            end -= 1;
        }
        text = &text[..end];
    }
    tracing::info!(
        target: "audit",
        diff = text,
        "{tool} changed {} (+{} −{} lines)",
        path.display(),
        diff.added,
        diff.removed
    );
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn sanitize() {
        let args = json!({"path": "a/compose.yaml", "content": "services: {}", "deploy": true});
        let s = sanitize_args(args.as_object());
        assert_eq!(
            s,
            r#"{"content":"<12 bytes>","deploy":true,"path":"a/compose.yaml"}"#
        );
        let args = json!({"key": "DB_PASSWORD", "value": "geheim"});
        let s = sanitize_args(args.as_object());
        assert!(!s.contains("geheim"));
        assert!(s.contains("DB_PASSWORD"));
        assert_eq!(sanitize_args(None), "{}");
    }

    #[test]
    fn line() {
        assert_eq!(outcome("✔ done\nmore", false), "✔ done");
        assert_eq!(
            outcome("✔ written\n\n⚠ Port conflicts:\n- x", true),
            "⚠ Port conflicts:"
        );
        assert_eq!(outcome("plain error", true), "plain error");
        assert_eq!(outcome("", false), "");
        assert_eq!(outcome(&"x".repeat(300), false).chars().count(), 201);
    }
}
