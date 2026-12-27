use gitterm_core::{
    chats::{ChatIndexEntry, ChatRef},
    remote::protocol::v6::FindRecreateDirectoryRequest,
};
use gpui::{Context, Window};

use crate::{Shell, WorkspaceId, find_sidebar::ResumeMode};

impl Shell {
    pub(super) fn recreate_indexed_directory(
        &mut self,
        chat: &ChatRef,
        mut entry: ChatIndexEntry,
        into: Option<WorkspaceId>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> anyhow::Result<()> {
        anyhow::ensure!(chat.remote_id.is_none(), "Recreate directory is local only");
        let backend = self.find_backend(cx, &None).map_err(anyhow::Error::msg)?;
        let executor = self
            .owner
            .read(cx)
            .repo_executor()
            .ok_or_else(|| anyhow::anyhow!("Find agent executor is unavailable"))?;
        let recorded = entry
            .cwd
            .to_str()
            .ok_or_else(|| anyhow::anyhow!("Recorded directory is not UTF-8"))?;
        let request = FindRecreateDirectoryRequest {
            conversation_id: format!("{}:{}", entry.backend.label(), chat.id),
            expected_cwd: recorded.to_owned(),
        };
        if !self.find_recreate_pending.insert(chat.clone()) {
            return Ok(());
        }
        let chat = chat.clone();
        let job = executor.spawn(async move {
            let mut client = backend.find_client().await?;
            let mut request = backend.find_request(request)?;
            request.set_timeout(std::time::Duration::from_secs(10));
            client.recreate_directory(request).await?;
            Ok::<_, Box<gitterm_core::remote::repo::Status>>(())
        });
        cx.spawn_in(window, async move |shell, cx| {
            let result = job.await.map_err(anyhow::Error::from).and_then(|result| {
                result.map_err(|error| {
                    if error.code() == gitterm_core::remote::repo::Code::Unimplemented {
                        anyhow::anyhow!("Update the GitTerm agent to recreate directories")
                    } else {
                        anyhow::anyhow!("{}", error.message())
                    }
                })
            });
            let _ = shell.update_in(cx, |shell, window, cx| {
                shell.find_recreate_pending.remove(&chat);
                let result = result.and_then(|()| {
                    entry.dead_cwd = false;
                    shell.resume_indexed_chat(
                        &chat,
                        Some(entry),
                        ResumeMode::Session,
                        into,
                        window,
                        cx,
                    )
                });
                if let Err(error) = result {
                    shell.owner.update(cx, |owner, cx| {
                        owner.error = Some(format!("Resume chat: {error:#}"));
                        cx.notify();
                    });
                }
            });
        })
        .detach();
        Ok(())
    }
}
