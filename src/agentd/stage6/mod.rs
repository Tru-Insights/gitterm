use std::path::{Path, PathBuf};

use super::{
    stage4::{
        host::{DesktopSource, Stage4Host},
        receipt::{self, HandoffReceipt, ReceiptState},
    },
    state_handoff,
};

pub(super) mod browser;
pub(super) mod pane;
#[cfg(test)]
mod tests;
#[cfg(test)]
pub(super) mod test_write {
    use std::{cell::Cell, path::Path};

    use super::state_handoff::{HandoffError, Result};

    thread_local! {
        static REMAINING: Cell<usize> = const { Cell::new(0) };
    }

    pub(in crate::agentd) fn after<T>(
        number: usize,
        writes: impl FnOnce() -> Result<T>,
    ) -> Result<T> {
        REMAINING.set(number);
        let result = writes();
        REMAINING.set(0);
        result
    }

    pub(in crate::agentd) fn published(path: &Path) -> Result<()> {
        let remaining = REMAINING.get();
        if remaining == 0 {
            return Ok(());
        }
        REMAINING.set(remaining - 1);
        if remaining == 1 {
            return Err(HandoffError::Uncertain(format!(
                "fixture stopped after publishing {}",
                path.display()
            )));
        }
        Ok(())
    }
}
pub(super) mod work;

pub(super) fn startup_roots(desktop: &Path, agent: &Path) -> Result<(PathBuf, PathBuf), String> {
    let root =
        gitterm_core::state_lock::resolve_root(desktop).map_err(|error| error.to_string())?;
    let identity = state_handoff::source_identity(&root).map_err(|error| error.to_string())?;
    let source = DesktopSource { root, identity };
    let pick = |name| -> Result<PathBuf, String> {
        Ok(
            if work::active(agent, name, &source)
                .map_err(|error| error.to_string())?
                .is_some()
            {
                agent.to_owned()
            } else {
                desktop.to_owned()
            },
        )
    };
    Ok((pick("rfl")?, pick("b")?))
}

pub(super) fn browser_is_staged(agent: &Path) -> Result<bool, String> {
    state_handoff::read_optional::<HandoffReceipt>(&receipt::receipt_path(agent, "b"))
        .map(|receipt| receipt.is_some_and(|receipt| receipt.state == ReceiptState::Staged))
        .map_err(|error| error.to_string())
}

pub(super) fn resume(host: &Stage4Host, source: &DesktopSource) -> state_handoff::Result<()> {
    let mut historical = Vec::new();
    if let Some(active) = work::active(host.root(), "rfl", source)? {
        work::archive(host.stage6_writer(source)?, active)?;
        historical.extend(["f", "l"]);
    }
    if work::active(host.root(), "b", source)?.is_some() {
        historical.push("b");
    }
    work::report_divergence(host.root(), &historical)
}

pub(super) fn check_update_stores(root: &Path, work: bool, browser: bool) -> anyhow::Result<()> {
    if work {
        self::work::check_update_stores(root)?;
    }
    if browser {
        self::browser::check_update_stores(root)?;
    }
    Ok(())
}
