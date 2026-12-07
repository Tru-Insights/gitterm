use super::*;

struct Terminals;
impl WorkerTerminals for Terminals {
    fn spawn(&self, _: TerminalCommand, _: String) -> ExecFuture<'_, WorkerId> {
        Box::pin(async { Ok("agent-pty-id".into()) })
    }
    fn screen_text(&self, _: &str) -> Result<String, String> {
        Ok(String::new())
    }
    fn state(&self, _: &str) -> Result<WorkerState, String> {
        Ok(WorkerState::Running)
    }
    fn child_identity(&self, _: &str) -> Result<Option<LaunchIdentity>, String> {
        Ok(None)
    }
    fn paste<'a>(&'a self, _: &'a str, _: &'a str) -> ExecFuture<'a, ()> {
        Box::pin(async { Ok(()) })
    }
    fn terminate<'a>(
        &'a self,
        _: &'a str,
        _: &'a LaunchIdentity,
        _: Duration,
    ) -> ExecFuture<'a, ()> {
        Box::pin(async { Ok(()) })
    }
    fn take_exit_events(&self) -> Result<tokio::sync::mpsc::UnboundedReceiver<WorkerExit>, String> {
        Ok(tokio::sync::mpsc::unbounded_channel().1)
    }
}
struct Sink;
impl DeliverySink for Sink {
    fn chat_state(&self, _: &str) -> Result<Option<DeliveryChatState>, String> {
        Ok(None)
    }
    fn receipt(&self, _: &str) -> Result<Option<DeliveryStatus>, String> {
        Ok(None)
    }
    fn deliver(&self, _: DeliveryRequest) -> ExecFuture<'_, DeliveryStatus> {
        Box::pin(async { Ok(DeliveryStatus::Held) })
    }
}
struct Callers;
impl CallerFacts for Callers {
    fn caller(&self, uid: &str) -> Result<Caller, String> {
        Err(format!("no open chat {uid}"))
    }
    fn chat_sessions(&self) -> Vec<session::State> {
        Vec::new()
    }
}
#[test]
fn adapters_and_executor_are_implementable_without_a_frontend() {
    fn assert_send_sync<T: Send + Sync>() {}
    assert_send_sync::<Terminals>();
    assert_send_sync::<Sink>();
    // Type-check the constructor without opening an ingress or creating a host.
    assert_send_sync::<Callers>();
    type Constructor =
        fn(TaskHost, Terminals, Sink, Arc<dyn CallerFacts>) -> Executor<Terminals, Sink>;
    let _: Constructor = Executor::new;
    // Both traits remain object-safe for a host's adapter boundary.
    let _: &dyn WorkerTerminals = &Terminals;
    let _: &dyn DeliverySink = &Sink;
    let _: &dyn CallerFacts = &Callers;
}
