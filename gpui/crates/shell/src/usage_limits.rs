//! Manual Usage reads join the same in-flight slot and writer as scheduled reads.
impl super::TaskHostOwner {
    pub(crate) fn request_usage_codex_limits(
        &mut self,
        root: std::path::PathBuf,
    ) -> Option<tokio::sync::oneshot::Receiver<gitterm_core::limits::PlanLimitsEvent>> {
        let servers = self.servers.as_mut()?;
        let job = self
            .plan_limits
            .as_mut()?
            .begin_codex_read(Some(root), std::time::Instant::now())?;
        let (done, result) = tokio::sync::oneshot::channel();
        servers.limits_jobs.retain(|job| !job.is_finished());
        servers.limits_jobs.push(servers.runtime.spawn(async move {
            _ = done.send(job.run().await);
        }));
        Some(result)
    }
    pub(crate) fn finish_usage_codex_limits(
        &mut self,
        event: gitterm_core::limits::PlanLimitsEvent,
        cx: &mut gpui::Context<Self>,
    ) -> Option<gitterm_core::plan_limits::PlanLimitsFile> {
        self.update_live_plan_limits(event, cx);
        cx.notify();
        self.chrome_plan_limits().cloned()
    }
}
