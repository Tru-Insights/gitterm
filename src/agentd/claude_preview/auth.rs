//! The CLI's account schema is deliberately not inferred from documentation.
use anyhow::{ensure, Context, Result};
use serde_json::Value;
use std::path::Path;

#[derive(Clone, Copy)]
pub(super) enum Field {
    SignedIn,
    Method,
    Provider,
    Subscription,
    ConfigDirectory,
    /// Typed display-only data, never account-policy evidence.
    InformationalString,
    InformationalBool,
}
#[derive(Clone, Copy)]
pub(super) struct Schema {
    pub unverified: bool,
    pub fields: &'static [(&'static str, Field)],
    pub method: &'static str,
    pub provider: &'static str,
    pub subscriptions: &'static [&'static str],
}
// Verified by the coordinator's isolated Claude Code 2.1.327 probe.
// Personal accounts have org fields: only subscriptionType establishes the plan.
// Unknown or missing fields fail closed; never include returned values in errors.
pub(super) const AUTH_STATUS_SCHEMA: Schema = Schema {
    unverified: false,
    fields: &[
        ("loggedIn", Field::SignedIn),
        ("authMethod", Field::Method),
        ("apiProvider", Field::Provider),
        ("subscriptionType", Field::Subscription),
        ("configDirectory", Field::ConfigDirectory),
        ("planTier", Field::InformationalString),
        ("storedClaudeAiLogin", Field::InformationalBool),
        ("projectsDirectory", Field::InformationalString),
        ("loginExpiresAt", Field::InformationalString),
        ("analyticsDisabled", Field::InformationalBool),
        ("consoleProfileSignInOffered", Field::InformationalBool),
        ("email", Field::InformationalString),
        ("orgId", Field::InformationalString),
        ("orgName", Field::InformationalString),
    ],
    method: "claude.ai",
    provider: "firstParty",
    subscriptions: &["pro", "max"],
};

pub(super) fn personal_auth(
    exit: Option<i32>,
    bytes: &[u8],
    root: &Path,
    schema: Schema,
) -> Result<()> {
    ensure!(
        !schema.unverified,
        "Claude preview auth schema is UNVERIFIED until coordinator probe (chat/auth.rs AUTH_STATUS_SCHEMA); launch refused"
    );
    ensure!(
        exit == Some(0),
        "Claude preview requires a signed-in personal Pro or Max subscription; auth status failed or signed out"
    );
    ensure!(bytes.len() <= 16 * 1024, "Claude auth status exceeds limit");
    let value: Value = serde_json::from_slice(bytes).context("unparseable Claude auth status")?;
    let object = value
        .as_object()
        .context("Claude auth status must be an object")?;
    ensure!(
        object.len() == schema.fields.len(),
        "unknown or missing Claude auth fields; personal account cannot be established"
    );
    let mut required = [false; 5];
    for (name, field) in schema.fields {
        let value = object
            .get(*name)
            .context("missing required Claude auth field")?;
        match field {
            Field::SignedIn => {
                ensure!(
                    value.as_bool() == Some(true),
                    "Claude preview is signed out"
                );
                required[0] = true;
            }
            Field::Method => {
                ensure!(
                    !schema.method.is_empty() && value.as_str() == Some(schema.method),
                    "Claude preview refuses API keys, Console and third-party authentication"
                );
                required[1] = true;
            }
            Field::Provider => {
                ensure!(
                    !schema.provider.is_empty() && value.as_str() == Some(schema.provider),
                    "Claude preview requires first-party authentication"
                );
                required[4] = true;
            }
            Field::Subscription => {
                ensure!(
                    value
                        .as_str()
                        .is_some_and(|s| schema.subscriptions.contains(&s)),
                    "Claude preview requires personal Pro or Max; Team/Enterprise and other plans are refused"
                );
                required[2] = true;
            }
            Field::ConfigDirectory => {
                ensure!(
                    value
                        .as_str()
                        .is_some_and(|value| Some(value) == root.to_str()),
                    "Claude auth status provider root mismatch"
                );
                required[3] = true;
            }
            Field::InformationalString => {
                ensure!(value.is_string(), "invalid Claude account display field")
            }
            Field::InformationalBool => {
                ensure!(value.is_boolean(), "invalid Claude account boolean field")
            }
        }
    }
    ensure!(
        required.into_iter().all(|v| v),
        "incomplete verified Claude auth schema"
    );
    Ok(())
}
