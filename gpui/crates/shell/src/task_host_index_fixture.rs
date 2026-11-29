//! Inject a synthetic index snapshot; test Work loads never read a user's HOME.
use super::*;

pub(crate) fn seed(data: crate::data::IcedWorkData) -> WorkSidebar {
    let mut sidebar = WorkSidebar::new(data.facts.clone(), Rc::new(RefCell::new(State::default())));
    sidebar.previous_data = Some(data);
    sidebar
}
