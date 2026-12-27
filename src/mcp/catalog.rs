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
                        "description": one_line(
                            tool.get("description").and_then(Value::as_str).unwrap_or(""),
                        ),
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

fn one_line(description: &str) -> String {
    description
        .split(|c: char| c.is_whitespace() || c.is_control())
        .filter(|part| !part.is_empty())
        .collect::<Vec<_>>()
        .join(" ")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn list_entry_has_compact_one_line_summaries_without_schemas() {
        let tools = vec![json!({
            "name": "echo",
            "description": "Echo a message\nacross\nlines",
            "inputSchema": {
                "type": "object",
                "properties": {"message": {"type": "string"}},
                "required": ["message"],
            },
        })];
        let entry = server_listing("docs", "stdio", Some(&tools), None);
        assert_eq!(entry["name"], "docs");
        assert_eq!(entry["transport"], "stdio");
        assert_eq!(entry["provenance"], "user");
        assert_eq!(entry["available"], true);
        assert_eq!(
            entry["tools"],
            json!([{"name": "echo", "description": "Echo a message across lines"}])
        );
        assert!(entry["tools"][0].get("inputSchema").is_none());
        assert!(entry.get("error").is_none());

        let unavailable = server_listing(
            "broken",
            "http",
            None,
            Some("MCP server `broken` is unavailable: boom"),
        );
        assert_eq!(unavailable["transport"], "http");
        assert_eq!(unavailable["available"], false);
        assert_eq!(unavailable["tools"], json!([]));
        assert_eq!(
            unavailable["error"],
            "MCP server `broken` is unavailable: boom"
        );
    }
}
