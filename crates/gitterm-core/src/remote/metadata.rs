//! Request metadata read by agent handlers, with its policy at the relay.
pub const AUTHORIZATION: &str = "authorization";
pub const DEVICE_METADATA: &str = "x-gitterm-device";
pub const GPUI_INSTANCE: &str = "gitterm-gpui-instance";
pub const GPUI_ROOT: &str = "gitterm-gpui-root";
pub const LOCAL_DESKTOP_PID: &str = "gitterm-local-desktop-pid";
pub const WORKSPACE_CAPABILITY: &str = "gitterm-workspace-catalog";
pub const WORKSPACE_UID_SELECTOR: &str = "gitterm-workspace-uid";
pub const PHONE_CAPABILITIES: &str = "x-gitterm-phone-capabilities";
pub const CHAT_EXTERNAL_RUNS_HEADER: &str = "x-gitterm-chat-external-runs";
pub const CHAT_FRESH_START_HEADER: &str = "x-gitterm-chat-fresh-start";
pub const STAGE7_CAPABILITY: &str = "gitterm-stage7";
pub const STAGE8_CAPABILITY: &str = "gitterm-stage8";
pub const STAGE4_CAPABILITY: &str = "gitterm-stage4";
pub const STORES_HEADER: &str = "gitterm-stage4-stores";
/// Capability opt-in on the authenticated local desktop link.
pub const BROWSER_PUSH_HEADER: &str = "gitterm-browser-push";
pub const CONNECTION: &str = "gitterm-connection";
/// The terminal-log HTTP listener validates its own authority on loopback.
pub const HOST: &str = "host";

/// gRPC protocol headers and agent metadata safe to send to a shared bearer.
pub const FORWARD: &[&str] = &[
    "content-type",
    "te",
    "grpc-timeout",
    "grpc-encoding",
    "grpc-accept-encoding",
    "user-agent",
    WORKSPACE_CAPABILITY,
    WORKSPACE_UID_SELECTOR,
    CHAT_EXTERNAL_RUNS_HEADER,
    STAGE7_CAPABILITY,
    STAGE8_CAPABILITY,
];

pub const STRIP: &[&str] = &[
    AUTHORIZATION,
    DEVICE_METADATA,
    LOCAL_DESKTOP_PID,
    GPUI_INSTANCE,
    GPUI_ROOT,
    PHONE_CAPABILITIES,
    STAGE4_CAPABILITY,
    STORES_HEADER,
    BROWSER_PUSH_HEADER,
    CHAT_FRESH_START_HEADER,
    CONNECTION,
    HOST,
];

pub const RELAY_STREAM_WINDOW: u32 = 1024 * 1024;
pub const RELAY_CONNECTION_WINDOW: u32 = 16 * 1024 * 1024;

#[cfg(feature = "runtime")]
pub fn connection_selector(id: &str) -> String {
    // gRPC ASCII metadata cannot carry non-ASCII IDs or leading/trailing
    // whitespace. Escape the selector without changing the stored ID.
    const ESCAPED: &percent_encoding::AsciiSet = &percent_encoding::CONTROLS.add(b' ').add(b'%');
    percent_encoding::utf8_percent_encode(id, ESCAPED).to_string()
}

#[cfg(feature = "runtime")]
pub fn connection_id(selector: &str) -> Option<std::borrow::Cow<'_, str>> {
    percent_encoding::percent_decode_str(selector)
        .decode_utf8()
        .ok()
}

#[cfg(all(test, feature = "runtime"))]
mod tests {
    use super::*;

    #[test]
    fn relay_selector_round_trips_historical_ids() {
        let id = " mini 50% 日本 ";
        let selector = connection_selector(id);
        assert_eq!(selector, "%20mini%2050%25%20%E6%97%A5%E6%9C%AC%20");
        assert_eq!(connection_id(&selector).as_deref(), Some(id));
        assert_eq!(connection_selector("mini"), "mini");
    }
}
