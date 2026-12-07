//! Executor-local handles for the unchanged tab-keyed delivery reducer.
use std::collections::HashMap;

#[derive(Default)]
pub struct DeliveryState {
    pub(super) handles: HashMap<String, usize>,
    pub(super) waiting_counts: HashMap<String, usize>,
}

impl DeliveryState {
    pub(super) fn handle(&mut self, uid: &str) -> usize {
        let next = self.handles.len();
        *self.handles.entry(uid.to_string()).or_insert(next)
    }
}
