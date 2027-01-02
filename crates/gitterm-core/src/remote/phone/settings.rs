use crate::chat::{
    state::{AcknowledgedSettings, ConfirmedEffort},
    transcript_model::pickers::{mode_name, Catalog, OptionRow},
    types::{HarnessCommand, SettingChange},
};
use crate::chats::{
    resolve_claude_launch, ClaudeEffortChoice, ClaudeLaunchOverrides, ClaudeLaunchSettings,
};
use crate::settings::ChatDefaults;
use serde::{Deserialize, Deserializer, Serialize};
use serde_json::{json, Value};
use std::collections::BTreeMap;
use tonic::Status;

use super::phones::PhoneInfo;

pub const START_CAPABILITY: &str = "chat_start_v1";
pub const SETTINGS_CAPABILITY: &str = "chat_settings_v1";
pub use crate::remote::metadata::PHONE_CAPABILITIES as CAPABILITIES_HEADER;
pub const READY_CAPABILITY: &str = "chat_ready_v1";
pub const PAGES_CAPABILITY: &str = "chat_pages_v1";
pub const CAPABILITIES: &[&str] = &[
    START_CAPABILITY,
    SETTINGS_CAPABILITY,
    READY_CAPABILITY,
    PAGES_CAPABILITY,
];

pub fn require_start(phone: &PhoneInfo) -> Result<(), &'static str> {
    phone.scope.may_send_commands()?;
    if !phone.chat_start_grant {
        return Err("This pairing cannot start new chats");
    }
    Ok(())
}

pub fn admit_mode(phone: &PhoneInfo, mode: &str, allow_auto: bool) -> Result<(), &'static str> {
    phone.scope.may_send_commands()?;
    match mode {
        "default" | "plan" => Ok(()),
        "acceptEdits" | "auto" if !phone.chat_start_grant => {
            Err("This mode requires the new chat grant")
        }
        "acceptEdits" => Ok(()),
        "auto" if allow_auto => Ok(()),
        "auto" => Err("Auto mode is disabled on the host Mac"),
        _ => Err("This permission mode cannot be selected from a phone"),
    }
}

pub fn returns_to_pre_plan(before: Option<&str>, next: &str) -> bool {
    let rank = |mode: &str| {
        ["plan", "default", "acceptEdits", "auto"]
            .iter()
            .position(|name| *name == mode)
    };
    match (before, next) {
        (Some(before), "bypassPermissions" | "dontAsk") => before == next,
        (Some("bypassPermissions" | "dontAsk"), next) => rank(next).is_some(),
        (Some(before), next) => rank(before)
            .zip(rank(next))
            .is_some_and(|(old, new)| new <= old),
        _ => false,
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum StartSelection {
    Inherit(ClaudeLaunchOverrides),
    Explicit(ClaudeLaunchSettings),
}

#[derive(Deserialize)]
pub struct StartRequest {
    #[serde(deserialize_with = "deserialize_uuid")]
    pub session_uid: uuid::Uuid,
    #[serde(default)]
    launch_overrides: Option<LaunchFields>,
    #[serde(flatten)]
    explicit: LaunchFields,
}

#[derive(Deserialize)]
struct LaunchFields {
    model: Option<String>,
    effort: Option<String>,
    permission_mode: Option<String>,
}

fn nonblank(value: Option<String>) -> Option<String> {
    value.map(|v| v.trim().to_owned()).filter(|v| !v.is_empty())
}

impl StartRequest {
    pub fn selection(self) -> Result<(String, StartSelection), &'static str> {
        let fields = self.launch_overrides;
        let selection = if let Some(fields) = fields {
            StartSelection::Inherit(ClaudeLaunchOverrides {
                model: nonblank(fields.model),
                effort: nonblank(fields.effort).map(|effort| {
                    if effort == "auto" {
                        ClaudeEffortChoice::Auto
                    } else {
                        ClaudeEffortChoice::Explicit(effort)
                    }
                }),
                permission_mode: nonblank(fields.permission_mode),
            })
        } else {
            StartSelection::Explicit(ClaudeLaunchSettings {
                model: nonblank(self.explicit.model).filter(|model| model != "default"),
                effort: nonblank(self.explicit.effort).filter(|effort| effort != "auto"),
                permission_mode: nonblank(self.explicit.permission_mode)
                    .ok_or("Missing permission_mode")?,
            })
        };
        Ok((self.session_uid.to_string(), selection))
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct StartReceipt {
    pub chat_id: String,
    pub session_uid: String,
    pub settings: ClaudeLaunchSettings,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Choice {
    pub id: String,
    pub label: String,
    pub eligible: bool,
    pub reason: Option<String>,
}

impl Choice {
    fn new(id: String, label: String, admission: Result<(), &'static str>) -> Self {
        Self {
            id,
            label,
            eligible: admission.is_ok(),
            reason: admission.err().map(str::to_owned),
        }
    }
}

fn row_choice(row: OptionRow, admission: Result<(), &'static str>) -> Choice {
    Choice::new(
        match row.change {
            SettingChange::Model(id) | SettingChange::Mode(id) => id,
            SettingChange::Effort(id) => id.unwrap_or_else(|| "auto".into()),
        },
        row.label,
        admission.and(if row.disabled {
            Err("Claude has not offered this choice")
        } else {
            Ok(())
        }),
    )
}

fn mode_choices(phone: &PhoneInfo, allow_auto: bool) -> Vec<Choice> {
    [
        "default",
        "plan",
        "acceptEdits",
        "auto",
        "bypassPermissions",
        "dontAsk",
    ]
    .into_iter()
    .map(|id| {
        Choice::new(
            id.into(),
            mode_name(id).into(),
            admit_mode(phone, id, allow_auto),
        )
    })
    .collect()
}

fn launch_catalog(settings: &ClaudeLaunchSettings) -> Catalog {
    Catalog::from_standing(
        &AcknowledgedSettings {
            model: Some(settings.model.clone().unwrap_or_else(|| "default".into())),
            mode: Some(settings.permission_mode.clone()),
            effort: Some(ConfirmedEffort {
                effort: settings.effort.clone(),
                applied: None,
            }),
        },
        None,
        false,
        [],
    )
}

/// New chats start in Auto, but a phone may use it only when the host allows.
/// A mode nobody chose then falls back to asking; a chosen one is still refused.
fn phone_launch(
    defaults: &ChatDefaults,
    overrides: &ClaudeLaunchOverrides,
    allow_auto: bool,
) -> ClaudeLaunchSettings {
    let mut settings = resolve_claude_launch(defaults, overrides);
    if overrides.permission_mode.is_none() && settings.permission_mode == "auto" && !allow_auto {
        settings.permission_mode = "default".into();
    }
    settings
}

pub fn resolve_start(
    defaults: &ChatDefaults,
    selection: &StartSelection,
    allow_auto: bool,
) -> Result<ClaudeLaunchSettings, &'static str> {
    let inherited = phone_launch(defaults, &Default::default(), allow_auto);
    let (resolved, check_model, check_effort) = match selection {
        StartSelection::Inherit(overrides) => (
            phone_launch(defaults, overrides, allow_auto),
            overrides.model.is_some(),
            overrides.effort.is_some(),
        ),
        StartSelection::Explicit(settings) => (settings.clone(), true, true),
    };
    if check_model
        && !launch_catalog(&inherited).offers(&SettingChange::Model(
            resolved.model.clone().unwrap_or_else(|| "default".into()),
        ))
    {
        return Err("model: Claude has not offered this model");
    }
    if check_effort
        && !launch_catalog(&resolved).offers(&SettingChange::Effort(resolved.effort.clone()))
    {
        return Err("effort: Claude has not offered this effort for the selected model");
    }
    Ok(resolved)
}

pub fn launch_options(defaults: &ChatDefaults, phone: &PhoneInfo, allow_auto: bool) -> Value {
    let defaults = phone_launch(defaults, &Default::default(), allow_auto);
    let admission = require_start(phone);
    let mut models = Vec::new();
    let mut efforts = BTreeMap::new();
    for row in launch_catalog(&defaults).models {
        let model = row_choice(row, admission);
        let catalog = launch_catalog(&ClaudeLaunchSettings {
            model: Some(model.id.clone()),
            ..defaults.clone()
        });
        efforts.insert(
            model.id.clone(),
            catalog
                .efforts
                .into_iter()
                .filter(|row| matches!(row.change, SettingChange::Effort(_)))
                .map(|row| row_choice(row, admission))
                .collect::<Vec<_>>(),
        );
        models.push(model);
    }
    let mut modes = mode_choices(phone, allow_auto);
    if let Err(reason) = admission {
        for mode in &mut modes {
            mode.eligible = false;
            mode.reason = Some(reason.into());
        }
    }
    json!({
        "defaults": defaults, "models": models, "efforts": efforts, "modes": modes,
        "can_start": admission.is_ok(), "reason": admission.err()
    })
}

#[derive(Deserialize)]
pub struct ChangeRequest {
    #[serde(deserialize_with = "deserialize_uuid")]
    pub request_id: uuid::Uuid,
    pub field: SettingField,
    pub value: String,
}

fn deserialize_uuid<'de, D: Deserializer<'de>>(input: D) -> Result<uuid::Uuid, D::Error> {
    let text = String::deserialize(input)?;
    uuid::Uuid::parse_str(&text).map_err(serde::de::Error::custom)
}

#[derive(Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SettingField {
    PermissionMode,
    Model,
    Effort,
}

impl ChangeRequest {
    pub fn change(&self) -> SettingChange {
        match self.field {
            SettingField::PermissionMode => SettingChange::Mode(self.value.clone()),
            SettingField::Model => SettingChange::Model(self.value.clone()),
            SettingField::Effort => {
                SettingChange::Effort((self.value != "auto").then(|| self.value.clone()))
            }
        }
    }
}

pub fn setting_command(change: &SettingChange) -> HarnessCommand {
    match change {
        SettingChange::Mode(mode) => HarnessCommand::SetPermissionMode(mode.clone()),
        SettingChange::Model(model) => HarnessCommand::SetModel(model.clone()),
        SettingChange::Effort(effort) => HarnessCommand::SetEffort(effort.clone()),
    }
}

#[allow(clippy::result_large_err)]
pub fn admit_start_mode(phone: &PhoneInfo, mode: &str, allow_auto: bool) -> Result<(), Status> {
    admit_mode(phone, mode, allow_auto).map_err(|error| {
        let modes = mode_choices(phone, allow_auto)
            .into_iter()
            .filter(|mode| mode.eligible)
            .map(|mode| mode.label)
            .collect::<Vec<_>>()
            .join(", ");
        Status::permission_denied(format!("{error}. Available modes: {modes}"))
    })
}

pub fn live_options(catalog: Catalog, phone: &PhoneInfo, allow_auto: bool) -> Value {
    let admission = phone.scope.may_send_commands();
    let choices = |rows: Vec<OptionRow>| {
        rows.into_iter()
            .map(|row| row_choice(row, admission))
            .collect::<Vec<Choice>>()
    };
    json!({
        "models": choices(catalog.models),
        "efforts": choices(catalog.efforts.into_iter().filter(|row| matches!(row.change, SettingChange::Effort(_))).collect()),
        "modes": mode_choices(phone, allow_auto),
    })
}
