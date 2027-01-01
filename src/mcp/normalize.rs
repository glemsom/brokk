//! Normalization of `tools/call` results: text and structured content stay
//! JSON, while binary content blocks are decoded into files under the calling
//! session's temp directory and represented by path references.

use std::path::Path;

use base64::Engine as _;
use serde_json::Value;

use crate::mcp::error::McpError;

/// Normalizes one MCP `tools/call` result object. Any image/audio/resource
/// binary payload is written to `<session>/mcp/<uuid>.<ext>`; raw base64 never
/// remains in the returned value.
pub fn normalize_call_result(
    result: &Value,
    server: &str,
    session_dir: &Path,
) -> Result<Value, McpError> {
    let Some(object) = result.as_object() else {
        return Err(McpError::InvalidContent {
            server: server.to_string(),
            kind: "result".to_string(),
            reason: "tools/call result must be a JSON object".to_string(),
        });
    };
    let mut normalized = result.clone();
    let Some(content) = object.get("content") else {
        return Ok(normalized);
    };
    let Some(blocks) = content.as_array() else {
        return Err(McpError::InvalidContent {
            server: server.to_string(),
            kind: "result".to_string(),
            reason: "content must be an array".to_string(),
        });
    };
    let mut normalized_blocks = Vec::with_capacity(blocks.len());
    for block in blocks {
        normalized_blocks.push(normalize_block(block, server, session_dir)?);
    }
    normalized["content"] = Value::Array(normalized_blocks);
    Ok(normalized)
}

fn normalize_block(block: &Value, server: &str, session_dir: &Path) -> Result<Value, McpError> {
    let Some(object) = block.as_object() else {
        return Err(McpError::InvalidContent {
            server: server.to_string(),
            kind: "content block".to_string(),
            reason: "content block must be a JSON object".to_string(),
        });
    };
    let block_type = object
        .get("type")
        .and_then(Value::as_str)
        .unwrap_or_default();
    match block_type {
        "image" | "audio" => normalize_media_block(block, block_type, server, session_dir),
        "resource" => normalize_resource_block(block, server, session_dir),
        _ => Ok(block.clone()),
    }
}

fn normalize_media_block(
    block: &Value,
    block_type: &str,
    server: &str,
    session_dir: &Path,
) -> Result<Value, McpError> {
    let mut normalized = block.clone();
    let data = normalized
        .get("data")
        .and_then(Value::as_str)
        .ok_or_else(|| McpError::InvalidContent {
            server: server.to_string(),
            kind: block_type.to_string(),
            reason: "binary content block is missing string `data`".to_string(),
        })?;
    let mime = normalized
        .get("mimeType")
        .and_then(Value::as_str)
        .map(str::to_string);
    let bytes = decode_base64(data, block_type, server)?;
    let path = store_bytes(&bytes, mime.as_deref(), server, session_dir)?;
    if let Some(object) = normalized.as_object_mut() {
        object.remove("data");
        object.insert("path".to_string(), Value::String(path));
    }
    Ok(normalized)
}

fn normalize_resource_block(
    block: &Value,
    server: &str,
    session_dir: &Path,
) -> Result<Value, McpError> {
    let Some(resource) = block.get("resource") else {
        return Err(McpError::InvalidContent {
            server: server.to_string(),
            kind: "resource".to_string(),
            reason: "resource block is missing `resource`".to_string(),
        });
    };
    let Some(resource_object) = resource.as_object() else {
        return Err(McpError::InvalidContent {
            server: server.to_string(),
            kind: "resource".to_string(),
            reason: "resource must be a JSON object".to_string(),
        });
    };
    let Some(blob) = resource_object.get("blob") else {
        return Ok(block.clone());
    };
    let Some(blob) = blob.as_str() else {
        return Err(McpError::InvalidContent {
            server: server.to_string(),
            kind: "resource".to_string(),
            reason: "resource `blob` must be a base64 string".to_string(),
        });
    };
    let mime = resource_object
        .get("mimeType")
        .and_then(Value::as_str)
        .map(str::to_string);
    let bytes = decode_base64(blob, "resource", server)?;
    let path = store_bytes(&bytes, mime.as_deref(), server, session_dir)?;

    let mut normalized = block.clone();
    if let Some(normalized_resource) = normalized
        .get_mut("resource")
        .and_then(Value::as_object_mut)
    {
        normalized_resource.remove("blob");
        normalized_resource.insert("path".to_string(), Value::String(path));
    }
    Ok(normalized)
}

fn decode_base64(data: &str, kind: &str, server: &str) -> Result<Vec<u8>, McpError> {
    base64::engine::general_purpose::STANDARD
        .decode(data.trim())
        .map_err(|_| McpError::InvalidContent {
            server: server.to_string(),
            kind: kind.to_string(),
            reason: "invalid base64 payload".to_string(),
        })
}

fn store_bytes(
    bytes: &[u8],
    mime: Option<&str>,
    server: &str,
    session_dir: &Path,
) -> Result<String, McpError> {
    let dir = session_dir.join("mcp");
    crate::state_file::ensure_private_dir(&dir).map_err(|source| McpError::Storage {
        server: server.to_string(),
        reason: format!("cannot create {}: {source}", dir.display()),
    })?;
    let extension = extension_for_mime(mime);
    let filename = format!("{}.{extension}", uuid::Uuid::now_v7());
    let path = dir.join(filename);
    crate::state_file::atomic_write(&path, bytes).map_err(|source| McpError::Storage {
        server: server.to_string(),
        reason: format!("cannot write {}: {source}", path.display()),
    })?;
    Ok(path.to_string_lossy().into_owned())
}

fn extension_for_mime(mime: Option<&str>) -> &'static str {
    let Some(mime) = mime else {
        return "bin";
    };
    let essence = mime
        .split(';')
        .next()
        .unwrap_or_default()
        .trim()
        .to_ascii_lowercase();
    match essence.as_str() {
        "image/png" => "png",
        "image/jpeg" | "image/jpg" => "jpg",
        "image/gif" => "gif",
        "image/webp" => "webp",
        "image/svg+xml" => "svg",
        "audio/mpeg" => "mp3",
        "audio/wav" | "audio/x-wav" => "wav",
        "audio/ogg" => "ogg",
        "audio/webm" => "webm",
        "audio/aac" => "aac",
        "application/pdf" => "pdf",
        "application/json" => "json",
        "application/zip" => "zip",
        "application/octet-stream" => "bin",
        "text/plain" => "txt",
        _ => "bin",
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn text_and_structured_content_stay_json() {
        let dir = tempfile::tempdir().unwrap();
        let result = json!({
            "content": [{"type": "text", "text": "hello"}],
            "structuredContent": {"answer": 42},
        });
        let normalized = normalize_call_result(&result, "srv", dir.path()).unwrap();
        assert_eq!(normalized, result);
    }

    #[test]
    fn image_audio_and_resource_blobs_become_files_without_base64() {
        let dir = tempfile::tempdir().unwrap();
        let image = base64::engine::general_purpose::STANDARD.encode(b"png-bytes");
        let audio = base64::engine::general_purpose::STANDARD.encode(b"wav-bytes");
        let resource = base64::engine::general_purpose::STANDARD.encode(b"bin-bytes");
        let result = json!({
            "content": [
                {"type": "image", "data": image, "mimeType": "image/png"},
                {"type": "audio", "data": audio, "mimeType": "audio/wav"},
                {"type": "resource", "resource": {
                    "uri": "file:///x.bin",
                    "mimeType": "application/octet-stream",
                    "blob": resource
                }},
            ],
        });
        let normalized = normalize_call_result(&result, "srv", dir.path()).unwrap();
        let serialized = serde_json::to_string(&normalized).unwrap();
        assert!(!serialized.contains(&image));
        assert!(!serialized.contains(&audio));
        assert!(!serialized.contains(&resource));

        let blocks = normalized["content"].as_array().unwrap();
        let image_path = blocks[0]["path"].as_str().unwrap();
        assert_eq!(std::fs::read(image_path).unwrap(), b"png-bytes");
        assert!(image_path.starts_with(dir.path().join("mcp").to_string_lossy().as_ref()));
        let audio_path = blocks[1]["path"].as_str().unwrap();
        assert_eq!(std::fs::read(audio_path).unwrap(), b"wav-bytes");
        let resource_path = blocks[2]["resource"]["path"].as_str().unwrap();
        assert_eq!(std::fs::read(resource_path).unwrap(), b"bin-bytes");
        assert!(blocks[2]["resource"].get("blob").is_none());
    }

    #[test]
    fn stored_binary_artifacts_are_owner_only_and_symlinked_roots_are_refused() {
        use std::os::unix::fs::{symlink, PermissionsExt};

        let dir = tempfile::tempdir().unwrap();
        let image = base64::engine::general_purpose::STANDARD.encode(b"png-bytes");
        let result = json!({
            "content": [{"type": "image", "data": image, "mimeType": "image/png"}],
        });
        let normalized = normalize_call_result(&result, "srv", dir.path()).unwrap();
        let path = normalized["content"][0]["path"].as_str().unwrap();
        let mode = std::fs::symlink_metadata(path)
            .unwrap()
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(mode, 0o600);

        let outside = dir.path().join("outside");
        std::fs::create_dir_all(&outside).unwrap();
        std::fs::remove_dir_all(dir.path().join("mcp")).unwrap();
        symlink(&outside, dir.path().join("mcp")).unwrap();
        let error = normalize_call_result(&result, "srv", dir.path()).unwrap_err();
        assert!(error.to_string().contains("symlink") || error.to_string().contains("refusing"));
        assert_eq!(std::fs::read_dir(&outside).unwrap().count(), 0);
    }

    #[test]
    fn invalid_base64_is_a_content_error_without_leaking_payload() {
        let dir = tempfile::tempdir().unwrap();
        let result = json!({
            "content": [{"type": "image", "data": "not*base64", "mimeType": "image/png"}],
        });
        let error = normalize_call_result(&result, "srv", dir.path()).unwrap_err();
        assert!(error.to_string().contains("invalid base64"));
        assert!(!error.to_string().contains("not*base64"));
    }
}
