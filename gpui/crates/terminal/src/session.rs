//! Per-session I/O ownership. Parsing and nonblocking PTY writes never run on GPUI.
use crate::events::EventProxy;
#[cfg(any(test, feature = "test-local-pty"))]
use crate::events::SessionState;
use alacritty_terminal::{event::WindowSize, sync::FairMutex, term::Term};
#[cfg(any(test, feature = "test-local-pty"))]
use alacritty_terminal::{
    event::{Event, EventListener, OnResize},
    tty::{self, EventedPty},
    vte::ansi::Processor,
};
use gitterm_core::remote::client::TerminalSend;
use parking_lot::Mutex;
#[cfg(any(test, feature = "test-local-pty"))]
use polling::{Event as PollEvent, Events, PollMode, Poller};
use std::{
    borrow::Cow,
    collections::VecDeque,
    io,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
};
#[cfg(any(test, feature = "test-local-pty"))]
use std::{
    io::{Read, Write},
    thread::JoinHandle,
    time::Duration,
};

pub(crate) const INPUT_LIMIT: usize = 1024 * 1024;
const REPLY_RESERVE: usize = 64 * 1024;
#[cfg(any(test, feature = "test-local-pty"))]
const IO_BUDGET: usize = 64 * 1024;

struct Input {
    bytes: Cow<'static, [u8]>,
    #[cfg(any(test, feature = "test-local-pty"))]
    offset: usize,
}
#[derive(Default)]
struct Queue {
    input: VecDeque<Input>,
    bytes: usize,
    resize: Option<WindowSize>,
    agent_size: Option<WindowSize>,
}

pub(crate) struct IoControl {
    queue: Mutex<Queue>,
    wake: Wake,
    stopped: AtomicBool,
    accepting: AtomicBool,
    close_requested: AtomicBool,
}

enum Wake {
    #[cfg(any(test, feature = "test-local-pty"))]
    Poll(Arc<Poller>),
    Agent(tokio::sync::Notify),
}
impl IoControl {
    pub(crate) fn agent() -> Self {
        Self {
            queue: Mutex::new(Queue::default()),
            wake: Wake::Agent(tokio::sync::Notify::new()),
            stopped: AtomicBool::new(false),
            accepting: AtomicBool::new(true),
            close_requested: AtomicBool::new(false),
        }
    }

    pub fn input(&self, bytes: Cow<'static, [u8]>, reply: bool) -> bool {
        if !self.accepting.load(Ordering::Acquire) {
            return false;
        }
        let mut queue = self.queue.lock();
        let limit = INPUT_LIMIT + if reply { REPLY_RESERVE } else { 0 };
        // Bound message overhead as well as bytes; an empty write is a no-op.
        if !self.accepting.load(Ordering::Acquire)
            || queue.input.len() >= if reply { 4352 } else { 4096 }
            || bytes.len() > limit.saturating_sub(queue.bytes)
        {
            return false;
        }
        if bytes.is_empty() {
            return true;
        }
        queue.bytes += bytes.len();
        queue.input.push_back(Input {
            bytes,
            #[cfg(any(test, feature = "test-local-pty"))]
            offset: 0,
        });
        drop(queue);
        self.notify();
        true
    }
    pub fn resize(&self, size: WindowSize) {
        let mut queue = self.queue.lock();
        queue.resize = Some(size);
        queue.agent_size = Some(size);
        drop(queue);
        self.notify();
    }
    pub fn is_closed(&self) -> bool {
        !self.accepting.load(Ordering::Acquire)
    }
    pub fn stop(&self) {
        self.accepting.store(false, Ordering::Release);
        self.stopped.store(true, Ordering::Release);
        self.notify();
    }
    fn notify(&self) {
        match &self.wake {
            #[cfg(any(test, feature = "test-local-pty"))]
            Wake::Poll(poll) => {
                let _ = poll.notify();
            }
            Wake::Agent(notify) => notify.notify_one(),
        }
    }
    pub(crate) fn stopped(&self) -> bool {
        self.stopped.load(Ordering::Acquire)
    }
    pub(crate) fn close_requested(&self) -> bool {
        self.close_requested.load(Ordering::Acquire)
    }
    pub(crate) async fn changed(&self) {
        match &self.wake {
            Wake::Agent(notify) => notify.notified().await,
            #[cfg(any(test, feature = "test-local-pty"))]
            Wake::Poll(_) => unreachable!("agent I/O wake"),
        }
    }
    pub(crate) fn resend_size(&self) {
        let mut queue = self.queue.lock();
        queue.resize = queue.agent_size;
    }
    pub(crate) async fn wait_or_stop(&self, delay: std::time::Duration) -> bool {
        let until = tokio::time::Instant::now() + delay;
        while !self.stopped() {
            if tokio::time::timeout_at(until, self.changed())
                .await
                .is_err()
            {
                return false;
            }
        }
        true
    }
    pub(crate) fn next_send(&self) -> Option<TerminalSend> {
        let mut queue = self.queue.lock();
        if let Some(size) = queue.resize.take() {
            return Some(TerminalSend::Resize {
                cols: size.num_cols,
                rows: size.num_lines,
            });
        }
        let input = queue.input.pop_front()?;
        queue.bytes -= input.bytes.len();
        Some(TerminalSend::Data(input.bytes.into_owned()))
    }
    fn finish(&self) {
        self.stop();
        let mut queue = self.queue.lock();
        queue.input.clear();
        queue.bytes = 0;
    }
    #[cfg(test)]
    pub fn queued_bytes(&self) -> usize {
        self.queue.lock().bytes
    }
}

pub(crate) struct Session {
    pub control: Arc<IoControl>,
    pub completion: Option<std::sync::mpsc::Receiver<Result<(), String>>>,
    #[cfg(any(test, feature = "test-local-pty"))]
    worker: Option<JoinHandle<()>>,
}
impl Session {
    pub(crate) fn start_agent(
        term: Arc<FairMutex<Term<EventProxy>>>,
        events: EventProxy,
        terminal: crate::AgentTerminal,
        size: WindowSize,
        scrollback: usize,
    ) -> io::Result<Self> {
        let control = Arc::new(IoControl::agent());
        events.set_control(control.clone());
        let io = control.clone();
        let (complete, completion) = std::sync::mpsc::channel();
        crate::agent::runtime()?.spawn(async move {
            let result = terminal.run(term, &events, &io, size, scrollback).await;
            if let Err(error) = &result {
                events.record_error(error.clone());
            }
            io.finish();
            let _ = complete.send(result);
        });
        Ok(Self {
            control,
            completion: Some(completion),
            #[cfg(any(test, feature = "test-local-pty"))]
            worker: None,
        })
    }

    #[cfg(any(test, feature = "test-local-pty"))]
    pub fn start<T>(
        term: Arc<FairMutex<Term<EventProxy>>>,
        events: EventProxy,
        pty: T,
    ) -> io::Result<Self>
    where
        T: EventedPty + OnResize + Send + 'static,
    {
        let poll = Arc::new(Poller::new()?);
        let control = Arc::new(IoControl {
            queue: Mutex::new(Queue::default()),
            wake: Wake::Poll(poll.clone()),
            stopped: AtomicBool::new(false),
            accepting: AtomicBool::new(true),
            close_requested: AtomicBool::new(false),
        });
        events.set_control(control.clone());
        let io = control.clone();
        let worker = std::thread::Builder::new()
            .name("terminal PTY".into())
            .spawn(move || {
                // Report unexpected failures as state, never unwind through the UI.
                let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    run(pty, &term, &events, &io, &poll)
                }));
                match result {
                    Ok(Ok(())) => {}
                    Ok(Err(error)) => events.record_error(format!("PTY I/O: {error}")),
                    Err(_) => events.record_error("PTY worker failed".into()),
                }
                io.finish();
            })?;
        Ok(Self {
            control,
            completion: None,
            worker: Some(worker),
        })
    }
    pub fn cancel(&mut self) {
        self.control.close_requested.store(true, Ordering::Release);
        self.detach();
    }
    pub(crate) fn detach(&mut self) {
        self.control.stop();
        #[cfg(any(test, feature = "test-local-pty"))]
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
    }
}
impl Drop for Session {
    fn drop(&mut self) {
        self.detach();
    }
}

#[cfg(any(test, feature = "test-local-pty"))]
fn run<T: EventedPty + OnResize>(
    mut pty: T,
    term: &FairMutex<Term<EventProxy>>,
    events: &EventProxy,
    io: &IoControl,
    poll: &Arc<Poller>,
) -> io::Result<()> {
    let mut interest = PollEvent::readable(0);
    // The worker owns the PTY until after deregistration, including error paths.
    unsafe {
        pty.register(poll, interest, PollMode::Level)?;
    }
    let result = drive(&mut pty, term, events, io, poll, &mut interest);
    let deregister = pty.deregister(poll);
    result.and(deregister)
}

#[cfg(any(test, feature = "test-local-pty"))]
fn drive<T: EventedPty + OnResize>(
    pty: &mut T,
    term: &FairMutex<Term<EventProxy>>,
    events: &EventProxy,
    io: &IoControl,
    poll: &Arc<Poller>,
    interest: &mut PollEvent,
) -> io::Result<()> {
    let mut polled = Events::new();
    let mut parser: Processor = Processor::new();
    let mut reports = crate::reports::Reports::default();
    let mut buffer = vec![0; IO_BUDGET];
    let mut buffered = 0;
    let mut child_exit = None;
    let mut exit_tail_bytes = 0;
    let mut writing: Option<Input> = None;
    loop {
        if io.stopped.load(Ordering::Acquire) {
            return Ok(());
        }
        // A short bounded retry also makes parser-lock contention cancellable.
        polled.clear();
        match poll.wait(&mut polled, Some(Duration::from_millis(5))) {
            Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
            result => {
                result?;
            }
        }
        if let Some(size) = io.queue.lock().resize.take() {
            pty.on_resize(size);
        }
        if let Some(tty::ChildEvent::Exited(code)) = pty.next_child_event() {
            child_exit = Some(code);
            events.set_state(SessionState::Exited(code));
            io.accepting.store(false, Ordering::Release);
        }
        // Read and parse at most one budget per turn, even for an infinite writer.
        let mut read = 0;
        if buffered == 0 {
            match pty.reader().read(&mut buffer) {
                Ok(n) => {
                    buffered = n;
                    read = n;
                }
                Err(error)
                    if matches!(
                        error.kind(),
                        io::ErrorKind::WouldBlock | io::ErrorKind::Interrupted
                    ) => {}
                #[cfg(target_os = "linux")]
                Err(error) if error.raw_os_error() == Some(libc::EIO) => {}
                Err(error) => return Err(error),
            }
        }
        if buffered > 0 {
            if let Some(mut terminal) = term.try_lock_unfair() {
                parser.advance(&mut *terminal, &buffer[..buffered]);
                reports.advance(&buffer[..buffered], events);
                events.record_output();
                events.invalidate();
                if parser.sync_bytes_count() < buffered {
                    events.send_event(Event::Wakeup);
                }
                buffered = 0;
            }
        } else if let Some(mut terminal) = term.try_lock_unfair() {
            // Preserve Alacritty's synchronized-update timeout behavior.
            if parser
                .sync_timeout()
                .sync_timeout()
                .is_some_and(|t| t <= std::time::Instant::now())
            {
                parser.stop_sync(&mut *terminal);
                events.invalidate();
                events.send_event(Event::Wakeup);
            }
        }
        if let Some(code) = child_exit {
            exit_tail_bytes += read;
            // The dead child's finite kernel tail fits in this allowance. A
            // descendant retaining the slave must not keep the reader forever.
            if buffered == 0 && (read == 0 || exit_tail_bytes >= INPUT_LIMIT) {
                events.set_state(SessionState::Exited(code));
                return Ok(());
            }
            continue;
        }
        let mut budget = IO_BUDGET;
        while budget > 0 {
            if writing.is_none() {
                writing = io.queue.lock().input.pop_front();
            }
            let Some(input) = &mut writing else {
                break;
            };
            let end = input.bytes.len().min(input.offset + budget);
            match pty.writer().write(&input.bytes[input.offset..end]) {
                Ok(0) => break,
                Ok(n) => {
                    input.offset += n;
                    budget -= n;
                    io.queue.lock().bytes -= n;
                    if input.offset == input.bytes.len() {
                        writing = None;
                    }
                }
                Err(error)
                    if matches!(
                        error.kind(),
                        io::ErrorKind::WouldBlock | io::ErrorKind::Interrupted
                    ) =>
                {
                    break;
                }
                Err(error) => return Err(error),
            }
        }
        let writable = writing.is_some() || !io.queue.lock().input.is_empty();
        if writable != interest.writable {
            interest.writable = writable;
            pty.reregister(poll, *interest, PollMode::Level)?;
        }
    }
}

#[cfg(all(unix, any(test, feature = "test-local-pty")))]
pub(crate) use crate::pty::OwnedPty;

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Backend, BackendSettings, test_support::wait};
    use std::fs::File;

    #[test]
    fn natural_exit_is_reaped_without_signalling_after_exit() {
        let dir = tempfile::tempdir().unwrap();
        let pty = OwnedPty::new(
            &BackendSettings {
                program: "/bin/sh".into(),
                args: vec!["-c".into(), "exit 7".into()],
                working_directory: Some(dir.path().into()),
                ..Default::default()
            },
            WindowSize {
                num_lines: 24,
                num_cols: 80,
                cell_width: 1,
                cell_height: 1,
            },
            283,
        )
        .unwrap();
        let mut pty = pty;
        let pid = pty.child_pid();
        wait(|| {
            matches!(
                pty.next_child_event(),
                Some(tty::ChildEvent::Exited(Some(7)))
            )
        });
        drop(pty);
        let mut status = 0;
        assert_eq!(
            unsafe { libc::waitpid(pid as i32, &mut status, libc::WNOHANG) },
            -1
        );
        assert_eq!(
            io::Error::last_os_error().raw_os_error(),
            Some(libc::ECHILD)
        );
    }

    struct BrokenReader;
    impl Read for BrokenReader {
        fn read(&mut self, _: &mut [u8]) -> io::Result<usize> {
            Err(io::Error::other("injected reader failure"))
        }
    }
    struct BrokenPty {
        pty: OwnedPty,
        reader: BrokenReader,
        registration_error: bool,
    }
    impl tty::EventedReadWrite for BrokenPty {
        type Reader = BrokenReader;
        type Writer = File;
        unsafe fn register(
            &mut self,
            poll: &Arc<Poller>,
            event: PollEvent,
            mode: PollMode,
        ) -> io::Result<()> {
            if self.registration_error {
                return Err(io::Error::other("injected registration failure"));
            }
            unsafe { self.pty.register(poll, event, mode) }
        }
        fn reregister(
            &mut self,
            poll: &Arc<Poller>,
            event: PollEvent,
            mode: PollMode,
        ) -> io::Result<()> {
            self.pty.reregister(poll, event, mode)
        }
        fn deregister(&mut self, poll: &Arc<Poller>) -> io::Result<()> {
            self.pty.deregister(poll)
        }
        fn reader(&mut self) -> &mut BrokenReader {
            &mut self.reader
        }
        fn writer(&mut self) -> &mut File {
            self.pty.writer()
        }
    }
    impl EventedPty for BrokenPty {
        fn next_child_event(&mut self) -> Option<tty::ChildEvent> {
            self.pty.next_child_event()
        }
    }
    impl OnResize for BrokenPty {
        fn on_resize(&mut self, size: WindowSize) {
            self.pty.on_resize(size);
        }
    }

    #[test]
    fn pty_read_and_registration_errors_stop_worker_reap_child_and_persist() {
        for registration_error in [false, true] {
            let pty = OwnedPty::new(
                &BackendSettings {
                    program: "/bin/sleep".into(),
                    args: vec!["60".into()],
                    ..Default::default()
                },
                WindowSize {
                    num_lines: 24,
                    num_cols: 80,
                    cell_width: 1,
                    cell_height: 1,
                },
                282,
            )
            .unwrap();
            let pid = pty.child_pid() as i32;
            let mut backend = Backend::with_pty(
                BackendSettings::default(),
                BrokenPty {
                    pty,
                    reader: BrokenReader,
                    registration_error,
                },
            )
            .unwrap();
            wait(|| matches!(backend.state(), SessionState::Error(_)));
            let message = backend.status_message().unwrap();
            assert!(message.contains(if registration_error {
                "registration failure"
            } else {
                "reader failure"
            }));
            backend.take_events();
            assert_eq!(backend.status_message().as_deref(), Some(message.as_str()));
            assert!(!backend.paste("ignored"));
            backend.cancel();
            assert_eq!(unsafe { libc::kill(pid, 0) }, -1);
            assert_eq!(io::Error::last_os_error().raw_os_error(), Some(libc::ESRCH));
            let mut status = 0;
            assert_eq!(
                unsafe { libc::waitpid(pid, &mut status, libc::WNOHANG) },
                -1
            );
            assert_eq!(
                io::Error::last_os_error().raw_os_error(),
                Some(libc::ECHILD)
            );
        }
    }
}
