//! Guards the reproducible devbox build.

use std::path::Path;

#[test]
fn devbox_runs_cargo_test() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR"));
    let text = std::fs::read_to_string(root.join("devbox.json")).unwrap();
    let json: serde_json::Value = serde_json::from_str(&text).unwrap();

    let packages = json["packages"].as_array().unwrap();
    let names: Vec<&str> = packages.iter().filter_map(|v| v.as_str()).collect();
    assert!(names.iter().any(|p| p.starts_with("rustc")));
    assert!(names.iter().any(|p| p.starts_with("cargo")));
    assert!(names.iter().any(|p| p.starts_with("bubblewrap")));
    assert!(names.iter().any(|p| p.starts_with("ripgrep")));

    let test_script = &json["shell"]["scripts"]["test"];
    let lines: Vec<&str> = if let Some(array) = test_script.as_array() {
        array.iter().filter_map(|v| v.as_str()).collect()
    } else {
        vec![test_script.as_str().unwrap()]
    };
    assert!(lines.iter().any(|line| line.contains("cargo test")));
}

#[test]
fn rust_toolchain_is_pinned() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR"));
    let text = std::fs::read_to_string(root.join("rust-toolchain.toml")).unwrap();
    assert!(text.contains("1.100.1"));
}
