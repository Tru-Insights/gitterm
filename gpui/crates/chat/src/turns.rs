//! Compatibility re-exports for the UI-free turn grouping in gitterm-core.
use gitterm_core::chat::transcript_model::model::{ChatModel, Row};
#[cfg(test)]
pub use gitterm_core::chat::transcript_model::turns::substantial;
pub use gitterm_core::chat::transcript_model::turns::{Turn, WorkFold, containing, group};

#[cfg(test)]
pub fn work_folds(model: &ChatModel) -> Vec<WorkFold> {
    work_folds_with(model, &mut substantial)
}

pub fn work_folds_with(
    model: &ChatModel,
    substantial: &mut impl FnMut(&Row) -> bool,
) -> Vec<WorkFold> {
    #[cfg(all(test, target_os = "macos"))]
    crate::view::perf::FOLDS.set(crate::view::perf::FOLDS.get() + 1);
    gitterm_core::chat::transcript_model::turns::work_folds_with(model, substantial)
}
