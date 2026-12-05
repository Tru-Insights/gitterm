use super::*;
use serde_json::json;

#[test]
fn permission_presentation_matches_iced_offered_order_and_salient_text() {
    let suggestions = vec![
        json!({"type":"acp_option", "name":"Allow for session", "option_id":"session"}),
        json!({"type":"addRules", "destination":"userSettings"}),
        json!({"type":"addRules", "destination":"localSettings", "rules":[{"toolName":"Bash", "ruleContent":"echo synthetic"}, {"toolName":"Read"}]}),
        json!({"type":"addRules", "destination":"localSettings", "rules":[]}),
        json!({"type":"acp_option", "option_id":"always"}),
    ];
    let offered = offered_options(&suggestions);
    assert_eq!(
        offered
            .iter()
            .map(|(_, label)| label.as_str())
            .collect::<Vec<_>>(),
        vec!["Allow and remember", "Allow for session", "Always allow"]
    );
    assert_eq!(offered[0].0, &suggestions[2]);
    assert_eq!(describe_rule(offered[0].0), "Bash(echo synthetic), Read");
    assert_eq!(
        permission_salient(
            "Bash",
            &json!({"command":"echo synthetic", "description":"Fixture"})
        ),
        "echo synthetic"
    );
    assert_eq!(
        permission_salient("Read", &json!({"file_path":"fixture.rs"})),
        "fixture.rs"
    );
    assert_eq!(
        permission_salient("NotebookEdit", &json!({"notebook_path":"fixture.ipynb"})),
        "fixture.ipynb"
    );
    assert_eq!(
        permission_salient("WebFetch", &json!({"url":"https://example.invalid"})),
        "{\n  \"url\": \"https://example.invalid\"\n}"
    );
}
