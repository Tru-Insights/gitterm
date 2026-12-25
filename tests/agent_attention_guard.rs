//! The agent can publish notice data. Desktop presentation stays outside it.
use std::{fs, path::Path};

fn posting(source: &str) -> Option<&'static str> {
    [
        "post_needs_you_notification",
        "post_notification_script",
        "needs_you_notification_script",
        "osascript",
    ]
    .into_iter()
    .find(|name| source.contains(name))
}

fn check(dir: &Path) {
    for entry in fs::read_dir(dir).unwrap() {
        let entry = entry.unwrap();
        let path = entry.path();
        let name = entry.file_name();
        let name = name.to_string_lossy();
        if entry.file_type().unwrap().is_dir() {
            if name != "tests" && !name.ends_with("_tests") {
                check(&path);
            }
        } else if name.ends_with(".rs") && name != "tests.rs" && !name.ends_with("_tests.rs") {
            let source = fs::read_to_string(&path).unwrap();
            assert!(
                posting(&source).is_none(),
                "notification presentation in {}: {:?}",
                path.display(),
                posting(&source),
            );
        }
    }
}

#[test]
fn agent_attention_guard() {
    check(&Path::new(env!("CARGO_MANIFEST_DIR")).join("src/agentd"));
}

#[test]
fn agent_attention_guard_detects_a_poster() {
    assert_eq!(
        posting("gitterm_core::attention_notifications::post_notification_script(script);"),
        Some("post_notification_script"),
    );
}
