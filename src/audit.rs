//! Audit log: every call of a tool that changes something is logged under the tracing
//! target `audit` (client address, tool, arguments, outcome, duration). File contents and
//! `.env` values are never logged; tools that write files add a diff line of their own.
//!
//! Filter in the container log: `docker logs compose-mcp 2>&1 | grep audit`

use serde_json::{Map, Value};

/// Arguments whose values are replaced: file contents by their size, values by "***".
const CONTENT_KEY: &str = "content";
const SECRET_KEY: &str = "value";

/// Arguments of a tool call as compact JSON, without file contents and secret values.
pub fn sanitize_args(args: Option<&Map<String, Value>>) -> String {
    let Some(args) = args else {
        return "{}".into();
    };
    let mut clean = Map::new();
    for (k, v) in args {
        let v = if k == CONTENT_KEY {
            let len = v.as_str().map_or(0, str::len);
            Value::String(format!("<{len} bytes>"))
        } else if k == SECRET_KEY && !v.is_null() {
            Value::String("***".into())
        } else {
            v.clone()
        };
        clean.insert(k.clone(), v);
    }
    let s = Value::Object(clean).to_string();
    if s.len() > 1000 {
        format!("{}…", &s[..s.floor_char_boundary(1000)])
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
    let text = diff.text.trim_end();
    let text = &text[..text.floor_char_boundary(8192)];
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
