use super::intents::{ChatIntent, PermissionDecision};

pub fn answer_label(intent: &ChatIntent) -> String {
    match intent {
        ChatIntent::Permission { decision, .. } => match decision {
            PermissionDecision::Allow => "Allow".into(),
            PermissionDecision::AllowAlways { .. } => "Allow always".into(),
            PermissionDecision::Deny { .. } => "Deny".into(),
        },
        ChatIntent::AnswerQuestion { answers, .. } => answers
            .iter()
            .map(|answer| {
                let mut values = answer.selected.clone();
                values.extend(answer.free_text.clone());
                format!("{}: {}", answer.question, values.join(", "))
            })
            .collect::<Vec<_>>()
            .join("; "),
        ChatIntent::DismissQuestion { .. } => "Dismissed".into(),
        _ => unreachable!("only card intents are submitted"),
    }
}
pub fn offered_options(suggestions: &[serde_json::Value]) -> Vec<(&serde_json::Value, String)> {
    suggestions
        .iter()
        .find(|value| value["destination"] == "localSettings")
        .map(|value| (value, "Allow and remember".into()))
        .into_iter()
        .chain(
            suggestions
                .iter()
                .filter(|value| value["type"] == "acp_option")
                .map(|value| {
                    (
                        value,
                        value["name"]
                            .as_str()
                            .filter(|name| !name.is_empty())
                            .unwrap_or("Always allow")
                            .to_owned(),
                    )
                }),
        )
        .collect()
}

pub fn permission_salient(tool: &str, input: &serde_json::Value) -> String {
    let key = match tool {
        "Bash" => Some("command"),
        "Read" | "Write" | "Edit" | "MultiEdit" => Some("file_path"),
        "NotebookEdit" => Some("notebook_path"),
        "WebFetch" => Some("url"),
        "WebSearch" => Some("query"),
        _ => None,
    };
    key.and_then(|key| input[key].as_str())
        .filter(|value| !value.is_empty())
        .map(str::to_owned)
        .unwrap_or_else(|| serde_json::to_string_pretty(input).expect("JSON value"))
}

pub fn describe_rule(value: &serde_json::Value) -> String {
    if let Some(rules) = value["rules"].as_array() {
        return rules
            .iter()
            .map(|rule| {
                let name = rule["toolName"].as_str().unwrap_or("");
                match rule["ruleContent"]
                    .as_str()
                    .filter(|content| !content.is_empty())
                {
                    Some(content) => format!("{name}({content})"),
                    None => name.to_owned(),
                }
            })
            .collect::<Vec<_>>()
            .join(", ");
    }
    if let Some(mode) = value["mode"].as_str() {
        return format!("mode {mode}");
    }
    value["type"].as_str().unwrap_or("").to_owned()
}

#[cfg(test)]
mod tests;
