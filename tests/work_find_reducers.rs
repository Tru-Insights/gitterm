//! The new Find reader consumes the same baseline inputs without rewriting
//! Iced's recorded traces (including Iced's historical late-preview caching).
use gitterm_core::chats::{ChatBackend, ChatIndexEntry, ChatScope};
use gitterm_core::find::state::{Filter, Intent, State};
use serde_json::Value;
use std::path::PathBuf;
use std::time::SystemTime;

#[test]
fn agent_filtered_pages_preserve_stage45_fixture() {
    let input: Vec<Value> =
        serde_json::from_str(include_str!("fixtures/stage45/work/find.input.json")).unwrap();
    let entries: Vec<_> = input
        .iter()
        .map(|row| ChatIndexEntry {
            id: row["id"].as_str().unwrap().into(),
            backend: ChatBackend::from_label(row["backend"].as_str().unwrap()).unwrap(),
            path: PathBuf::from("/fixture/transcript.jsonl"),
            cwd: PathBuf::from(row["cwd"].as_str().unwrap()),
            repo_root: row["repo_root"].as_str().map(PathBuf::from),
            is_worktree: false,
            branch: None,
            title: row["title"].as_str().unwrap().into(),
            latest: None,
            mtime: SystemTime::UNIX_EPOCH,
            size: 0,
            dead_cwd: false,
            facts: row
                .get("facts")
                .map(|facts| serde_json::from_value(facts.clone()).unwrap()),
            root_id: None,
        })
        .collect();
    let mut state = State::<gitterm_core::chats::ChatPreview>::default();
    let expected: Vec<Value> =
        serde_json::from_str(include_str!("fixtures/stage45/work/find.trace.json")).unwrap();
    for row in expected.iter().take(4) {
        let filter = Filter {
            query: row["query"].as_str().unwrap().into(),
            scope: match row["scope"].as_str().unwrap() {
                "Workspace" => ChatScope::Workspace,
                "Machine" => ChatScope::Machine,
                "Everywhere" => ChatScope::Everywhere,
                _ => panic!("unknown fixture scope"),
            },
            backend: row["backend"]
                .as_str()
                .map(|label| ChatBackend::from_label(label).unwrap()),
            machine: None,
            workspace_root: Some(PathBuf::from("/fixture/alpha")),
            workspace_chat_ids: Vec::new(),
        };
        let scope = (filter.scope == ChatScope::Workspace)
            .then_some(filter.workspace_root.as_deref())
            .flatten();
        let page = gitterm_core::find::filter_chat_entries(
            &entries,
            scope,
            &filter.workspace_chat_ids,
            filter.backend,
            &filter.query.to_lowercase(),
        )
        .into_iter()
        .cloned()
        .collect();
        state.reduce(Intent::SetFilter(filter.clone()));
        state.set_agent_results(None, Ok((filter, page)));
        let ids: Vec<_> = state
            .filtered_entries()
            .iter()
            .map(|(_, entry)| entry.id.as_str())
            .collect();
        let expected: Vec<_> = row["ids"]
            .as_array()
            .unwrap()
            .iter()
            .map(|id| id.as_str().unwrap())
            .collect();
        assert_eq!(ids, expected);
    }
}
