//! Open canonical names without following replacements, then authorize the
//! actual descriptors. Names retained by callers are for display only.
use std::{
    ffi::{CStr, CString},
    fs::{File, Metadata},
    io::{self, Write},
    mem::MaybeUninit,
    ops::ControlFlow,
    os::{
        fd::{AsRawFd, FromRawFd},
        unix::ffi::OsStrExt,
        unix::fs::MetadataExt,
    },
    path::{Path, PathBuf},
};

use tonic::Status;

use crate::agentd::stage4::connection_credentials::is_private_service_path;

#[derive(Clone, Copy, PartialEq, Eq)]
struct Identity {
    dev: u64,
    ino: u64,
}

fn identity(metadata: &Metadata) -> Identity {
    Identity {
        dev: metadata.dev(),
        ino: metadata.ino(),
    }
}

pub(super) struct Root {
    pub(super) path: PathBuf,
    descriptor: File,
    id: Identity,
}

pub(super) struct Opened {
    pub(super) file: File,
    pub(super) metadata: Metadata,
    pub(super) path: PathBuf,
}

#[derive(Clone, Copy)]
pub(super) enum Kind {
    Directory,
    File,
}

type Result<T> = std::result::Result<T, Status>;

impl Root {
    #[allow(clippy::result_large_err)]
    pub(super) fn open(path: PathBuf) -> Result<Self> {
        let descriptor = open_directory(&path).map_err(|error| {
            Status::not_found(format!("could not open root {}: {error}", path.display()))
        })?;
        let id = identity(&descriptor.metadata().map_err(io_status)?);
        Ok(Self {
            path,
            descriptor,
            id,
        })
    }

    #[allow(clippy::result_large_err)]
    pub(super) fn require_inside(&self, boundary: &Root) -> Result<()> {
        require_ancestor(&self.descriptor, boundary.id)
    }

    #[allow(clippy::result_large_err)]
    pub(super) fn open_path(&self, path: PathBuf, kind: Kind) -> Result<Opened> {
        self.open_path_in_grants(path, kind, &[])
    }

    #[allow(clippy::result_large_err)]
    pub(super) fn open_path_in_grants(
        &self,
        path: PathBuf,
        kind: Kind,
        boundaries: &[Root],
    ) -> Result<Opened> {
        self.open_path_checked(path, kind, boundaries, || {}, || {})
    }

    pub(super) fn contains_directory(&self, directory: &File) -> io::Result<bool> {
        has_ancestor(directory, |id| id == self.id)
    }

    /// The hooks let fixtures move names at the two exact filesystem
    /// boundaries. Production passes empty closures.
    #[allow(clippy::result_large_err)]
    pub(super) fn open_path_checked(
        &self,
        path: PathBuf,
        kind: Kind,
        boundaries: &[Root],
        before_open: impl FnOnce(),
        before_walk: impl FnOnce(),
    ) -> Result<Opened> {
        refuse_private(&path)?;
        let (parent, name) = match (path.parent(), path.file_name()) {
            (Some(parent), Some(name)) => {
                (parent, Some(c_name(name.as_bytes()).map_err(io_status)?))
            }
            _ => (path.as_path(), None),
        };
        before_open();
        let parent = open_directory(parent).map_err(|error| open_status(&path, kind, error))?;
        let file = if let Some(name) = name {
            open_leaf(&parent, &name, kind).map_err(|error| open_status(&path, kind, error))?
        } else {
            open_leaf(&parent, c".", kind).map_err(|error| open_status(&path, kind, error))?
        };
        before_walk();
        // The root itself can have a parent above the boundary. In that
        // case only the directory we actually opened can match its identity.
        let start = if identity(&file.metadata().map_err(io_status)?) == self.id {
            &file
        } else {
            &parent
        };
        let mut inside_root = false;
        let mut inside_boundary = boundaries.is_empty();
        if !has_ancestor(start, |id| {
            inside_root |= id == self.id;
            inside_boundary |= boundaries.iter().any(|boundary| boundary.id == id);
            inside_root && inside_boundary
        })
        .map_err(io_status)?
        {
            return Err(Status::permission_denied("path is outside root"));
        }
        checked_leaf(file, path, kind)
    }
}

#[allow(clippy::result_large_err)]
pub(super) fn open_named_file(path: PathBuf, boundary: Option<&Root>) -> Result<Opened> {
    refuse_private(&path)?;
    let kind = Kind::File;
    let expected = std::fs::metadata(&path).map_err(|error| open_status(&path, kind, error))?;
    let parent = path
        .parent()
        .ok_or_else(|| Status::invalid_argument("file grant needs a parent directory"))?;
    let expected_parent =
        std::fs::metadata(parent).map_err(|error| open_status(&path, kind, error))?;
    let parent = Root::open(parent.to_owned())?;
    if parent.id != identity(&expected_parent) {
        return Err(Status::permission_denied(
            "file grant parent changed during open",
        ));
    }
    let leaf = c_name(path.file_name().unwrap().as_bytes()).map_err(io_status)?;
    let file = open_leaf(&parent.descriptor, &leaf, kind)
        .map_err(|error| open_status(&path, kind, error))?;
    if let Some(boundary) = boundary {
        parent.require_inside(boundary)?;
    }
    let opened = checked_leaf(file, path, kind)?;
    if identity(&opened.metadata) != identity(&expected) {
        return Err(Status::permission_denied("file grant changed during open"));
    }
    Ok(opened)
}

#[allow(clippy::result_large_err)]
fn checked_leaf(file: File, path: PathBuf, kind: Kind) -> Result<Opened> {
    let metadata = file.metadata().map_err(io_status)?;
    match kind {
        Kind::File if !metadata.is_file() => Err(Status::invalid_argument(format!(
            "{} is not a regular file",
            path.display()
        ))),
        Kind::Directory if !metadata.is_dir() => Err(Status::invalid_argument(format!(
            "{} is not a directory",
            path.display()
        ))),
        _ => Ok(Opened {
            file,
            metadata,
            path,
        }),
    }
}

fn c_name(name: &[u8]) -> io::Result<CString> {
    CString::new(name).map_err(|error| io::Error::new(io::ErrorKind::InvalidInput, error))
}

fn open_directory(path: &Path) -> io::Result<File> {
    let path = c_name(path.as_os_str().as_bytes())?;
    let fd = unsafe {
        libc::open(
            path.as_ptr(),
            // Search-only parents were valid for v6 ReadFile.
            libc::O_SEARCH | libc::O_NOFOLLOW_ANY | libc::O_CLOEXEC,
        )
    };
    owned_file(fd)
}

fn owned_file(fd: libc::c_int) -> io::Result<File> {
    if fd == -1 {
        Err(io::Error::last_os_error())
    } else {
        Ok(unsafe { File::from_raw_fd(fd) })
    }
}

fn open_leaf(parent: &File, name: &CStr, kind: Kind) -> io::Result<File> {
    let mut flags = libc::O_RDONLY | libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_CLOEXEC;
    if matches!(kind, Kind::Directory) {
        flags |= libc::O_DIRECTORY;
    }
    let fd = unsafe { libc::openat(parent.as_raw_fd(), name.as_ptr(), flags) };
    owned_file(fd)
}

#[allow(clippy::result_large_err)]
fn require_ancestor(start: &File, wanted: Identity) -> Result<()> {
    if has_ancestor(start, |id| id == wanted).map_err(io_status)? {
        Ok(())
    } else {
        Err(Status::permission_denied("path is outside root"))
    }
}

fn has_ancestor(start: &File, mut matches: impl FnMut(Identity) -> bool) -> io::Result<bool> {
    let mut directory = start.try_clone()?;
    let mut id = identity(&directory.metadata()?);
    for _ in 0..1024 {
        if matches(id) {
            return Ok(true);
        }
        let parent = owned_file(unsafe {
            libc::openat(
                directory.as_raw_fd(),
                c"..".as_ptr(),
                libc::O_SEARCH | libc::O_NOFOLLOW | libc::O_CLOEXEC,
            )
        })?;
        let parent_id = identity(&parent.metadata()?);
        if parent_id == id {
            break;
        }
        directory = parent;
        id = parent_id;
    }
    Ok(false)
}

#[allow(clippy::result_large_err)]
fn refuse_private(path: &Path) -> Result<()> {
    if is_private_service_path(path) {
        return Err(Status::permission_denied("service credential is private"));
    }
    Ok(())
}

fn io_status(error: io::Error) -> Status {
    Status::internal(format!("inspect open content descriptor: {error}"))
}

fn open_status(path: &Path, kind: Kind, error: io::Error) -> Status {
    let message = format!("could not open {}: {error}", path.display());
    match error.raw_os_error() {
        Some(libc::EACCES | libc::EPERM) if matches!(kind, Kind::Directory) => {
            Status::not_found(message)
        }
        Some(libc::ELOOP | libc::EACCES | libc::EPERM) => Status::permission_denied(message),
        // Darwin reports EOPNOTSUPP when opening a Unix socket as a file.
        Some(libc::ENOTDIR | libc::EOPNOTSUPP) => Status::invalid_argument(message),
        _ => Status::not_found(message),
    }
}

struct DirStream(*mut libc::DIR);

impl DirStream {
    fn new(file: &File) -> io::Result<Self> {
        let fd = unsafe { libc::fcntl(file.as_raw_fd(), libc::F_DUPFD_CLOEXEC, 0) };
        if fd == -1 {
            return Err(io::Error::last_os_error());
        }
        let dir = unsafe { libc::fdopendir(fd) };
        if dir.is_null() {
            let error = io::Error::last_os_error();
            unsafe { libc::close(fd) };
            return Err(error);
        }
        Ok(Self(dir))
    }

    fn read(&mut self) -> io::Result<Option<&CStr>> {
        // POSIX distinguishes end of directory from failure with errno.
        unsafe { *libc::__error() = 0 };
        let entry = unsafe { libc::readdir(self.0) };
        if entry.is_null() {
            let error = io::Error::last_os_error();
            return if error.raw_os_error() == Some(0) {
                Ok(None)
            } else {
                Err(error)
            };
        }
        Ok(Some(unsafe { CStr::from_ptr((*entry).d_name.as_ptr()) }))
    }
}

impl Drop for DirStream {
    fn drop(&mut self) {
        unsafe { libc::closedir(self.0) };
    }
}

pub(super) fn entries(
    directory: &File,
    visit: impl FnMut(&CStr, libc::mode_t) -> io::Result<ControlFlow<()>>,
) -> io::Result<()> {
    entries_checked(directory, |_| {}, visit)
}

fn entries_checked(
    directory: &File,
    mut before_stat: impl FnMut(&CStr),
    mut visit: impl FnMut(&CStr, libc::mode_t) -> io::Result<ControlFlow<()>>,
) -> io::Result<()> {
    let mut stream = DirStream::new(directory)?;
    while let Some(name) = stream.read()? {
        if name == c"." || name == c".." {
            continue;
        }
        before_stat(name);
        let mut stat = MaybeUninit::<libc::stat>::uninit();
        let result = unsafe {
            libc::fstatat(
                directory.as_raw_fd(),
                name.as_ptr(),
                stat.as_mut_ptr(),
                libc::AT_SYMLINK_NOFOLLOW,
            )
        };
        if result != 0 {
            let error = io::Error::last_os_error();
            if error.raw_os_error() == Some(libc::ENOENT) {
                continue;
            }
            return Err(error);
        }
        if visit(name, unsafe { stat.assume_init() }.st_mode & libc::S_IFMT)?.is_break() {
            break;
        }
    }
    Ok(())
}

pub(super) fn child_directory(dir: &File, name: &CStr) -> io::Result<File> {
    open_leaf(dir, name, Kind::Directory)
}

pub(super) fn symlink_points_to_directory(directory: &File, name: &CStr) -> bool {
    let mut stat = MaybeUninit::<libc::stat>::uninit();
    let result =
        unsafe { libc::fstatat(directory.as_raw_fd(), name.as_ptr(), stat.as_mut_ptr(), 0) };
    result == 0 && unsafe { stat.assume_init() }.st_mode & libc::S_IFMT == libc::S_IFDIR
}

#[allow(clippy::result_large_err)]
pub(super) fn ensure_guidelines(root: &Root) -> Result<()> {
    use gitterm_core::guidelines::{DEFAULT_GUIDELINES, GUIDELINES_FILE};

    let name = c_name(GUIDELINES_FILE.as_bytes()).map_err(io_status)?;
    let fd = root.descriptor.as_raw_fd();
    let mut stat = MaybeUninit::<libc::stat>::uninit();
    if unsafe {
        libc::fstatat(
            fd,
            name.as_ptr(),
            stat.as_mut_ptr(),
            libc::AT_SYMLINK_NOFOLLOW,
        )
    } == 0
    {
        return Ok(());
    }
    let error = io::Error::last_os_error();
    if error.kind() != io::ErrorKind::NotFound {
        return Err(io_status(error));
    }
    let scratch = CString::new(format!(".guidelines-{}", uuid::Uuid::new_v4())).unwrap();
    let mut file = owned_file(unsafe {
        libc::openat(
            fd,
            scratch.as_ptr(),
            libc::O_WRONLY | libc::O_CREAT | libc::O_EXCL | libc::O_NOFOLLOW | libc::O_CLOEXEC,
            0o666,
        )
    })
    .map_err(io_status)?;
    let result = file
        .write_all(DEFAULT_GUIDELINES.as_bytes())
        .and_then(|()| {
            if unsafe { libc::linkat(fd, scratch.as_ptr(), fd, name.as_ptr(), 0) } == 0 {
                return Ok(());
            }
            let error = io::Error::last_os_error();
            match error.kind() {
                io::ErrorKind::AlreadyExists => Ok(()),
                _ => Err(error),
            }
        });
    let cleanup = if unsafe { libc::unlinkat(fd, scratch.as_ptr(), 0) } == 0 {
        Ok(())
    } else {
        Err(io::Error::last_os_error())
    };
    result
        .and(cleanup)
        .map_err(|error| Status::internal(format!("create guidelines: {error}")))
}

pub(super) fn child_file(dir: &File, name: &CStr) -> io::Result<File> {
    let file = open_leaf(dir, name, Kind::File)?;
    if file.metadata()?.is_file() {
        Ok(file)
    } else {
        Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "not a regular file",
        ))
    }
}

pub(super) fn has_git_entry(dir: &File, child: &CStr) -> bool {
    let Ok(dir) = child_directory(dir, child) else {
        return false;
    };
    let mut stat = MaybeUninit::<libc::stat>::uninit();
    (unsafe { libc::fstatat(dir.as_raw_fd(), c".git".as_ptr(), stat.as_mut_ptr(), 0) }) == 0
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn entries_skip_file_removed_after_readdir() {
        let temp = tempfile::tempdir().unwrap();
        let removed = temp.path().join("removed");
        File::create(&removed).unwrap();
        File::create(temp.path().join("retained")).unwrap();
        let directory = File::open(temp.path()).unwrap();
        let mut names = Vec::new();
        entries_checked(
            &directory,
            |name| {
                if name == c"removed" {
                    std::fs::remove_file(&removed).unwrap();
                }
            },
            |name, _| {
                names.push(name.to_owned());
                Ok(ControlFlow::Continue(()))
            },
        )
        .unwrap();
        assert!(!removed.exists());
        assert_eq!(names, [c"retained".to_owned()]);
    }
}
