//! Agent adapter for the shared protocol-1 phone server.
pub use gitterm_core::remote::phone::{
    agent_host::AgentPhoneHost,
    phone_http::{phone_chat_html, routes, spawn, PhoneServerConfig, PhoneState},
};
