use super::*;
use crate::agentd::{
    stage4::{
        host::{DesktopSource, Stage4Host},
        receipt::HandoffReceipt,
    },
    stage6::{browser, pane, work},
    state_handoff::HandoffError,
};

impl AgentTaskHost {
    pub(crate) async fn activate_pane_receipts(
        &self,
        host: Arc<Stage4Host>,
        source: DesktopSource,
    ) -> Result<HandoffReceipt, HandoffError> {
        let _transfer = self.transfer.lock().await;
        let local = self
            .local
            .upgrade()
            .ok_or_else(|| work::bad("The local agent is stopping"))?;
        pane::activate(host, source, local).await
    }

    pub(crate) fn stage6_progress(&self, agent_root: &Path) -> (bool, bool) {
        (
            self.prs().root == agent_root,
            *self.browser_root.read().unwrap() == agent_root,
        )
    }

    pub(crate) async fn activate_work(
        self: &Arc<Self>,
        host: Arc<Stage4Host>,
        source: DesktopSource,
    ) -> Result<HandoffReceipt, HandoffError> {
        let owner = self.clone();
        self.run_transfer(async move { owner.move_work(host, source).await })
            .await
    }

    async fn move_work(
        &self,
        host: Arc<Stage4Host>,
        source: DesktopSource,
    ) -> Result<HandoffReceipt, HandoffError> {
        let agent = host.root().to_owned();
        if self.prs().root == agent {
            let host = host.clone();
            return host
                .clone()
                .jobs()
                .run(move || {
                    let active = work::active(host.root(), "rfl", &source)?
                        .ok_or_else(|| work::bad("Missing active PR and chat data receipt"))?;
                    work::archive(host.stage6_writer(&source)?, active.clone())?;
                    Ok(active)
                })
                .await
                .map_err(writer_error)?;
        }

        // Stage off the runtime while normal readers and writers remain admitted.
        let prepare_host = host.clone();
        let prepare_source = source.clone();
        let pending = host
            .jobs()
            .run(move || {
                // The source fence is also the Stage 4 fence. The task owner holds
                // its task-store lease separately throughout the transfer.
                let writer = prepare_host.stage6_writer(&prepare_source)?;
                work::Pending::precopy(writer, &prepare_source)
            })
            .await
            .map_err(writer_error)??;
        let _pr_commands = self.pr_commands.write().await;
        let previous = self.prs();
        {
            let mut hold = self.pr_index_hold.lock().unwrap();
            if hold.is_none() {
                *hold = previous.hold_background_index().map_err(HandoffError::Io)?;
            }
        }
        if let Err(error) = self.stop_prs().await {
            let mut exec = self.executor.lock().await;
            self.install_pr_root(&mut exec, &previous, previous.root.clone());
            return Err(HandoffError::Io(error));
        }

        let mut exec = self.executor.lock().await;
        let result = match exec.flush_worker_plan_limits().await {
            Ok(()) => {
                let finishing = host.clone();
                let final_source = source.clone();
                host.jobs()
                    .run(move || {
                        pending.activate(
                            finishing.stage6_writer(&final_source)?,
                            &final_source,
                            finishing.floor(),
                        )
                    })
                    .await
                    .map_err(writer_error)
                    .and_then(|result| result)
            }
            Err(error) => Err(HandoffError::Io(error)),
        };
        // A receipt rename followed by a failed fsync is uncertain. Use the
        // same commit point as a restart before allowing task mutations again.
        let active = match result {
            Ok(receipt) => receipt,
            Err(error) => {
                let check = agent.clone();
                let source = source.clone();
                // The writer may have refused the activation (its queue is
                // bounded). Check the receipt independently of that queue.
                let checked =
                    tokio::task::spawn_blocking(move || work::active(&check, "rfl", &source))
                        .await
                        .map_err(|error| {
                            HandoffError::Io(format!("Read Stage 6 commit receipt: {error}"))
                        })
                        .and_then(|result| result);
                match checked {
                    Ok(Some(active)) => active,
                    Ok(None) => {
                        self.install_pr_root(&mut exec, &previous, previous.root.clone());
                        return Err(error);
                    }
                    Err(receipt_error) => {
                        exec.stop_effects();
                        return Err(receipt_error);
                    }
                }
            }
        };
        let next = Arc::new(previous.moved_to(agent.clone()));
        exec.host.set_work_root(agent);
        exec.effects.prs = Some(next.clone());
        let settings_root = exec.host.desktop_root().to_owned();
        *self.prs.write().unwrap() = next.clone();
        drop(exec);

        let finishing = host.clone();
        let active_for_archive = active.clone();
        let archive = host
            .jobs()
            .run(move || {
                let writer = finishing.stage6_writer(&source)?;
                // The active receipt is visible. Finish syncing a possibly
                // uncertain commit before archiving the original rollback state.
                crate::agentd::state_handoff::sync_root(writer)?;
                work::archive(writer, active_for_archive)
            })
            .await
            .map_err(writer_error);
        self.launch_prs(next, settings_root);
        archive??;
        Ok(active)
    }

    fn install_pr_root(
        &self,
        exec: &mut AgentExecutor,
        previous: &gitterm_core::work::pr_watch::LivePrs,
        root: PathBuf,
    ) {
        let next = Arc::new(previous.moved_to(root));
        exec.effects.prs = Some(next.clone());
        *self.prs.write().unwrap() = next.clone();
        self.launch_prs(next, exec.host.desktop_root().to_owned());
    }

    pub(crate) async fn activate_browser(
        self: &Arc<Self>,
        host: Arc<Stage4Host>,
        source: DesktopSource,
    ) -> Result<HandoffReceipt, HandoffError> {
        let owner = self.clone();
        self.run_transfer(async move { owner.move_browser(host, source).await })
            .await
    }

    async fn run_transfer(
        &self,
        operation: impl std::future::Future<Output = Result<HandoffReceipt, HandoffError>>
            + Send
            + 'static,
    ) -> Result<HandoffReceipt, HandoffError> {
        let transfer = self.transfer.clone().lock_owned().await;
        if self.stopped.is_cancelled() {
            return Err(work::bad("The task owner is stopping"));
        }
        // Shutdown and retries wait for this task even if the RPC goes away.
        tokio::spawn(async move {
            let _transfer = transfer;
            operation.await
        })
        .await
        .map_err(|error| HandoffError::Io(format!("Join Stage 6 transfer: {error}")))?
    }

    async fn move_browser(
        &self,
        host: Arc<Stage4Host>,
        source: DesktopSource,
    ) -> Result<HandoffReceipt, HandoffError> {
        use gitterm_core::loopback::{ListenerBind, ListenerReservation};
        let agent = host.root().to_owned();
        let checking = host.clone();
        let checked_source = source.clone();
        let active = host
            .jobs()
            .run(move || work::active(checking.root(), "b", &checked_source))
            .await
            .map_err(writer_error)??;
        if let Some(receipt) = active.as_ref() {
            if *self.browser_root.read().unwrap() == agent && self.browser.read().unwrap().is_some()
            {
                return Ok(receipt.clone());
            }
        }

        self.browser_restart.ready.store(false, Ordering::Release);
        if let Some(local) = self.local.upgrade() {
            local.install_browser(None);
        }
        let previous = self.browser.write().unwrap().take();
        if let Some(previous) = previous {
            previous.shutdown().await.map_err(|error| {
                self.browser_status("unavailable", &error);
                HandoffError::Io(error)
            })?;
        }
        self.browser_status("moving_data", "Moving browser data");
        let finishing = host.clone();
        let activated = match active {
            Some(receipt) => Ok(receipt),
            None => host
                .jobs()
                .run(move || {
                    browser::activate(
                        finishing.stage6_writer(&source)?,
                        &source,
                        finishing.floor(),
                    )
                })
                .await
                .map_err(writer_error)?,
        };
        let activated = activated.inspect_err(|error| {
            let reason = if error.to_string().contains("Close the GitTerm browser") {
                "profile_busy"
            } else {
                "moving_data"
            };
            self.browser_status(reason, &error.to_string());
        })?;
        *self.browser_root.write().unwrap() = agent.clone();

        let restart = &self.browser_restart;
        let listener = ListenerReservation::reserve(ListenerBind::Addr(restart.address))
            .map_err(|error| HandoffError::Io(format!("bind moved browser: {error}")))?;
        let bind_error = listener.error().map(str::to_owned);
        let prepared = gitterm_browser::browser_mcp::prepare_scoped_reserved(
            restart.services.clone(),
            &agent,
            listener,
            restart.token.clone(),
            super::super::config::AGENT_VERSION,
        )
        .map_err(|error| HandoffError::Io(format!("open moved browser: {error}")))?;
        let browser = start_browser(
            &self.executor,
            restart.callers.clone(),
            self.local.clone(),
            prepared,
            self.snapshots.clone(),
            restart.ready.clone(),
        )
        .map_err(HandoffError::Io)?;
        *self.browser.write().unwrap() = Some(browser);
        mcp_status(&self.snapshots, subsystem("browser", "", ""));
        if let Some(error) = bind_error {
            mcp_status(
                &self.snapshots,
                subsystem("browser_mcp", "port_in_use", &error),
            );
        }
        Ok(activated)
    }

    fn browser_status(&self, reason: &str, error: &str) {
        for name in ["browser", "browser_mcp"] {
            mcp_status(&self.snapshots, subsystem(name, reason, error));
        }
    }
}

fn writer_error(error: crate::agentd::stage4::writer::WriterError) -> HandoffError {
    HandoffError::Io(format!("Stage 6 state writer: {error}"))
}

#[cfg(test)]
mod tests;
