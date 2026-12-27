//! Pipe-friendly JSON projections for `brokk mcp list` and `describe`.
//! Full schemas stay in `describe`; list entries carry compact tool summaries.

use serde_json::{json, Value};

pub fn server_listing(
    name: &str,
    transport: &str,
    tools: Option<&[Value]>,
    error: Option<&str>,
) -> Value {
    let available = tools.is_some();
    let tools = tools
        .map(|tools| {
            tools
                .iter()
                .map(|tool| {
                    json!({
                        "name": tool.get("name").and_then(Value::as_str).unwrap_or(""),
                        "description": tool.get("description").and_then(Value::as_str).unwrap_or(""),
                    })
                })
                .collect::<Vec<_>>()
        })
        .unwrap_or_default();
    let mut entry = json!({
        "name": name,
        "transport": transport,
        "provenance": "user",
        "available": available,
        "tools": tools,
    });
    if let Some(error) = error {
        entry["error"] = Value::String(error.to_string());
    }
    entry
}
