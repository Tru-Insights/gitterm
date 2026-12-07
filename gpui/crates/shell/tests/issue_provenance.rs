use gitterm_core::chat_facts::runtime::{FactPaths, RawFacts, flush_live, scan_claude_transcript};
use gitterm_core::chat_facts::{ChatFacts, ISSUE_KEYS_VERSION, facts_path, load_facts};
use gitterm_core::chats::ChatBackend;
use serde_json::{Value, json};

#[test]
fn tool_result_only_keys_are_not_typed_or_successfully_created() {
    let temp = tempfile::tempdir().unwrap();
    let transcript = temp.path().join("session.jsonl");
    let lines = [
        json!({"type":"user", "message":{"content":[{"type":"text", "text":"Fix ACME-12"}]}}),
        json!({"type":"assistant", "message":{"content":[
            {"type":"tool_use", "id":"failed", "name":"Bash", "input":{"command":"linear issue create --title failed"}},
            {"type":"tool_use", "id":"created", "name":"Bash", "input":{"command":"linear issue create --title created"}}
        ]}}),
        json!({"type":"user", "message":{"content":[
            {"type":"tool_result", "tool_use_id":"read", "content":[{"type":"text", "text":"GT-144 GT-145 GT-280 GT-281"}]},
            {"type":"tool_result", "tool_use_id":"failed", "is_error":true, "content":"Failed: https://linear.app/acme/issue/ACME-99/example"},
            {"type":"tool_result", "tool_use_id":"created", "content":"Created https://linear.app/acme/issue/ACME-13/example"}
        ]}}),
    ];
    std::fs::write(
        &transcript,
        lines
            .iter()
            .map(Value::to_string)
            .collect::<Vec<_>>()
            .join("\n"),
    )
    .unwrap();
    let raw = scan_claude_transcript(&transcript, None).unwrap();
    assert_eq!(raw.issue_keys, ["ACME-12", "ACME-13"]);
}

#[test]
fn version_one_recomputes_once_after_existing_backup_and_filters_each_text_block() {
    for reverse in [false, true] {
        let temp = tempfile::tempdir().unwrap();
        let dir = temp.path().join("chat-meta");
        std::fs::create_dir(&dir).unwrap();
        let path = facts_path(&dir, ChatBackend::Claude, "fixture").unwrap();
        let original = json!({"issue_keys_version":1, "issue_keys":["GT-144"], "future":{"keep":true}, "backfilled":true});
        std::fs::write(&path, original.to_string()).unwrap();
        let backup = temp.path().join("chat-meta.bak-issue-keys-2026-01-01");
        std::fs::create_dir(&backup).unwrap();
        std::fs::write(
            backup.join(".issue-keys-backup-complete"),
            "issue_keys_version=1\n",
        )
        .unwrap();
        std::fs::write(backup.join("claude-fixture.json"), "original backup").unwrap();
        let mut blocks = vec![
            json!({"type":"text","text":"<system-reminder>GT-280</system-reminder>"}),
            json!({"type":"text","text":"Please fix ACME-12"}),
        ];
        if reverse {
            blocks.reverse();
        }
        blocks.push(
            json!({"type":"tool_result","tool_use_id":"read","content":"GT-144 GT-145 GT-281"}),
        );
        let transcript = temp.path().join("session.jsonl");
        std::fs::write(
            &transcript,
            json!({"type":"user","message":{"content":blocks}}).to_string(),
        )
        .unwrap();
        // Make facts current so the second call exercises only the version gate.
        std::fs::File::options()
            .write(true)
            .open(&transcript)
            .unwrap()
            .set_modified(std::time::SystemTime::UNIX_EPOCH)
            .unwrap();
        let flush = || {
            flush_live(
                &dir,
                ChatBackend::Claude,
                "fixture",
                RawFacts::default(),
                vec![],
                Some(&transcript),
                FactPaths::default(),
            )
            .unwrap()
        };
        flush();
        let facts = load_facts(&path).unwrap().unwrap();
        assert_eq!(ISSUE_KEYS_VERSION, 2);
        assert_eq!(facts.issue_keys_version, ISSUE_KEYS_VERSION);
        assert_eq!(facts.issue_keys, ["ACME-12"]);
        assert_eq!(facts.extra["future"], original["future"]);
        std::fs::write(
            &transcript,
            json!({"type":"user","message":{"content":"NEW-99"}}).to_string(),
        )
        .unwrap();
        std::fs::File::options()
            .write(true)
            .open(&transcript)
            .unwrap()
            .set_modified(std::time::SystemTime::UNIX_EPOCH)
            .unwrap();
        flush();
        assert_eq!(load_facts(&path).unwrap().unwrap(), facts);
        assert_eq!(
            std::fs::read_to_string(backup.join("claude-fixture.json")).unwrap(),
            "original backup"
        );
    }
}

#[test]
fn checkout_names_do_not_create_issue_provenance() {
    use gitterm_core::chat_facts::{Resolved, TouchKind};
    let mut facts = ChatFacts::default();
    facts.record_touch(
        &Resolved {
            repo: "/repo".into(),
            checkout: "/work/gt-144".into(),
            branch: Some("gt-145".into()),
        },
        TouchKind::Edit,
        "2026-01-01T00:00:00Z",
    );
    assert!(facts.issue_keys.is_empty());
    assert_eq!(facts.checkouts.len(), 1);
}

#[test]
fn live_failed_create_output_is_not_an_issue_source() {
    use gitterm_core::chat::types::{HarnessEvent, ItemKind};
    use gitterm_core::chat_facts::runtime::LiveFacts;
    let mut live = LiveFacts::default();
    live.observe_user_text("Fix ACME-12");
    for (id, is_error, key) in [("failed", true, "ACME-99"), ("created", false, "ACME-13")] {
        live.observe(
            &HarnessEvent::ItemStarted {
                id: id.into(),
                kind: ItemKind::ToolCall {
                    name: "Bash".into(),
                    input: json!({"command":"linear issue create --title example"}),
                },
            },
            None,
        );
        live.observe(
            &HarnessEvent::ItemCompleted {
                id: id.into(),
                output: format!("https://linear.app/acme/issue/{key}/example"),
                is_error,
            },
            None,
        );
    }
    let raw = live.take_due(std::time::Instant::now(), true).unwrap();
    assert_eq!(raw.issue_keys, ["ACME-12", "ACME-13"]);
}

#[cfg(unix)]
#[test]
fn title_fetch_caches_workflow_type_through_the_cli() {
    use gitterm_core::issues::{IssueTitlesFile, RoundRequest, fetch_round};
    use std::os::unix::fs::PermissionsExt;
    let temp = tempfile::tempdir().unwrap();
    let binary = temp.path().join("linear");
    std::fs::write(&binary, r#"#!/bin/sh
if [ "$1" = auth ] && [ "$2" = list ]; then
  printf 'WORKSPACE ORG USER\nacme Acme Pat\n'
  exit 0
fi
[ "$1" = api ] || exit 2
case "$2" in *'state { name type }'*) ;; *) exit 3 ;; esac
[ "$3" = --variable ] && [ "$5" = --workspace ] && [ "$6" = acme ] || exit 4
case "$4" in
  id=ACME-1) state_type=completed ;;
  id=ACME-2) state_type=canceled ;;
  id=ACME-3) state_type=started ;;
  *) printf '{"data":{"issue":null}}'; exit 0 ;;
esac
printf '{"data":{"issue":{"identifier":"%s","title":"Example","url":"https://linear.app/acme/issue/%s/example","state":{"name":"Custom state","type":"%s"},"assignee":null}}}' "${4#id=}" "${4#id=}" "$state_type"
"#).unwrap();
    std::fs::set_permissions(&binary, std::fs::Permissions::from_mode(0o755)).unwrap();
    let keys: Vec<String> = ["ACME-1", "ACME-2", "ACME-3", "ACME-4"]
        .into_iter()
        .map(str::to_string)
        .collect();
    let outcome = tokio::runtime::Runtime::new()
        .unwrap()
        .block_on(fetch_round(RoundRequest {
            binary,
            keys: keys.clone(),
            prefixes: Default::default(),
        }));
    let mut cache = IssueTitlesFile::default();
    cache.absorb(&outcome, "2026-01-01T00:00:00Z");
    assert_eq!(cache.issues.len(), 4, "{outcome:?}");
    let path = temp.path().join("issue-titles.json");
    cache.save(&path).unwrap();
    let cache = IssueTitlesFile::load(&path);
    assert_eq!(
        cache.issues["ACME-1"].state_type.as_deref(),
        Some("completed")
    );
    assert_eq!(
        cache.issues["ACME-2"].state_type.as_deref(),
        Some("canceled")
    );
    assert!(cache.issues["ACME-4"].not_found);
    let groups = cache.grouped_keys(&keys, "2026-01-01T00:00:00Z".parse().unwrap());
    assert_eq!(groups.len(), 1);
    assert_eq!(groups[0].1, [&keys[2], &keys[3]]);
}
