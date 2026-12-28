//! Direct-child directory and individual file notifications on macOS.
use std::{
    collections::HashMap,
    ffi::CString,
    io,
    os::{
        fd::{AsRawFd, FromRawFd, OwnedFd},
        unix::ffi::OsStrExt,
    },
    path::{Path, PathBuf},
    sync::Arc,
};

const WAKE: usize = 0;

#[derive(Clone)]
pub(super) struct Wake(Arc<OwnedFd>);

impl Wake {
    pub(super) fn signal(&self) -> io::Result<()> {
        change(&self.0, WAKE, libc::EVFILT_USER, 0, libc::NOTE_TRIGGER, 0)
    }
}

struct Entry {
    fd: OwnedFd,
    path: PathBuf,
}

pub(super) struct Events {
    pub(super) wake: bool,
    pub(super) changed: Vec<(PathBuf, u32)>,
}

pub(super) struct Watch {
    queue: Arc<OwnedFd>,
    watched: HashMap<usize, Entry>,
    paths: HashMap<PathBuf, usize>,
    sequence: usize,
}

impl Watch {
    pub(super) fn new() -> io::Result<(Self, Wake)> {
        // SAFETY: kqueue returns a new, exclusively owned descriptor.
        let fd = unsafe { libc::kqueue() };
        if fd < 0 {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: fd was returned by kqueue and checked above.
        let queue = Arc::new(unsafe { OwnedFd::from_raw_fd(fd) });
        // SAFETY: fcntl sets the close-on-exec flag on the live descriptor.
        if unsafe { libc::fcntl(queue.as_raw_fd(), libc::F_SETFD, libc::FD_CLOEXEC) } < 0 {
            return Err(io::Error::last_os_error());
        }
        change(
            &queue,
            WAKE,
            libc::EVFILT_USER,
            libc::EV_ADD | libc::EV_CLEAR,
            0,
            0,
        )?;
        let wake = Wake(queue.clone());
        Ok((
            Self {
                queue,
                watched: HashMap::new(),
                paths: HashMap::new(),
                sequence: 0,
            },
            wake,
        ))
    }

    pub(super) fn add(&mut self, path: &Path, flags: u32) -> io::Result<()> {
        if self.paths.contains_key(path) {
            return Ok(());
        }
        let name = CString::new(path.as_os_str().as_bytes())?;
        // SAFETY: name is a valid NUL-terminated path and no mode is needed.
        let fd = unsafe { libc::open(name.as_ptr(), libc::O_EVTONLY | libc::O_CLOEXEC) };
        if fd < 0 {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: fd is newly owned by this watch.
        let fd = unsafe { OwnedFd::from_raw_fd(fd) };
        self.sequence += 1;
        change(
            &self.queue,
            fd.as_raw_fd() as usize,
            libc::EVFILT_VNODE,
            libc::EV_ADD | libc::EV_CLEAR,
            flags | libc::NOTE_DELETE | libc::NOTE_RENAME | libc::NOTE_REVOKE,
            self.sequence,
        )?;
        self.watched.insert(
            self.sequence,
            Entry {
                fd,
                path: path.to_owned(),
            },
        );
        self.paths.insert(path.to_owned(), self.sequence);
        Ok(())
    }

    pub(super) fn remove(&mut self, path: &Path) {
        if let Some(sequence) = self.paths.remove(path) {
            // Closing the file descriptor removes the matching knote.
            drop(self.watched.remove(&sequence).map(|entry| entry.fd));
        }
    }

    pub(super) fn next(&self) -> io::Result<Events> {
        self.next_with_timeout(None)
    }

    pub(super) fn next_with_timeout(
        &self,
        timeout: Option<std::time::Duration>,
    ) -> io::Result<Events> {
        let deadline = timeout.map(|timeout| std::time::Instant::now() + timeout);
        let mut raw: [std::mem::MaybeUninit<libc::kevent>; 256] =
            [std::mem::MaybeUninit::uninit(); 256];
        let count = loop {
            let time = deadline.map(|deadline| {
                let remaining = deadline.saturating_duration_since(std::time::Instant::now());
                libc::timespec {
                    tv_sec: remaining.as_secs() as libc::time_t,
                    tv_nsec: remaining.subsec_nanos().into(),
                }
            });
            // SAFETY: the only buffer is writable for exactly raw.len() events.
            let count = unsafe {
                libc::kevent(
                    self.queue.as_raw_fd(),
                    std::ptr::null(),
                    0,
                    raw.as_mut_ptr().cast(),
                    raw.len() as i32,
                    time.as_ref().map_or(std::ptr::null(), std::ptr::from_ref),
                )
            };
            if count >= 0 {
                break count as usize;
            }
            let error = io::Error::last_os_error();
            if error.kind() != io::ErrorKind::Interrupted {
                return Err(error);
            }
        };
        let mut events = Events {
            wake: false,
            changed: Vec::new(),
        };
        for raw in &raw[..count] {
            // SAFETY: kevent initialized the returned range.
            let raw = unsafe { raw.assume_init() };
            if raw.filter == libc::EVFILT_USER {
                events.wake = true;
            } else if let Some(entry) = self.watched.get(&(raw.udata as usize)) {
                events.changed.push((entry.path.clone(), raw.fflags));
            }
        }
        Ok(events)
    }
}

fn change(
    queue: &OwnedFd,
    ident: usize,
    filter: i16,
    flags: u16,
    fflags: u32,
    sequence: usize,
) -> io::Result<()> {
    let event = libc::kevent {
        ident,
        filter,
        flags,
        fflags,
        data: 0,
        udata: sequence as *mut libc::c_void,
    };
    // SAFETY: event supplies one initialized change and no output is requested.
    let result = unsafe {
        libc::kevent(
            queue.as_raw_fd(),
            &event,
            1,
            std::ptr::null_mut(),
            0,
            std::ptr::null(),
        )
    };
    if result < 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

pub(super) const MOVED: u32 = libc::NOTE_DELETE | libc::NOTE_RENAME | libc::NOTE_REVOKE;
