use std::{
    fs::{self, File},
    io::{self, Read, Seek, SeekFrom, Write},
    os::{
        fd::AsRawFd,
        unix::fs::{MetadataExt, PermissionsExt},
    },
    path::{Path, PathBuf},
};

use anyhow::{bail, Context, Result};

use super::receipt::{sync_directory, FileIdentity};
use crate::agentd::state_handoff::open_regular;

pub const AGENT_EXECUTABLE: &str = "gitterm-v6-agent";

pub fn account_home() -> Result<PathBuf> {
    use std::{
        ffi::{CStr, OsStr},
        os::unix::ffi::OsStrExt,
    };

    let mut entry = std::mem::MaybeUninit::<libc::passwd>::uninit();
    let mut found = std::ptr::null_mut();
    let mut storage = vec![0u8; 16384];
    // SAFETY: The provided buffers are writable for their stated lengths.
    let status = unsafe {
        libc::getpwuid_r(
            libc::getuid(),
            entry.as_mut_ptr(),
            storage.as_mut_ptr().cast(),
            storage.len(),
            &mut found,
        )
    };
    if status != 0 {
        return Err(io::Error::from_raw_os_error(status)).context("resolve agent account home");
    }
    if found.is_null() {
        bail!("agent account has no home");
    }
    // SAFETY: getpwuid_r returned a record backed by storage, which remains live.
    let home = unsafe { CStr::from_ptr(entry.assume_init().pw_dir) };
    let home = PathBuf::from(OsStr::from_bytes(home.to_bytes()));
    if !home.is_absolute() {
        bail!("agent account home is not absolute");
    }
    Ok(home)
}

pub fn file_identity(file: &File) -> io::Result<FileIdentity> {
    let metadata = file.metadata()?;
    Ok(FileIdentity {
        device: metadata.dev(),
        inode: metadata.ino(),
    })
}

pub fn hash_file(path: &Path) -> Result<String> {
    let mut file = open_regular(path).with_context(|| format!("open {}", path.display()))?;
    hash_reader(&mut file).with_context(|| format!("hash {}", path.display()))
}

pub(in crate::agentd) fn hash_reader(reader: &mut impl Read) -> Result<String> {
    let mut digest = ring::digest::Context::new(&ring::digest::SHA256);
    let mut buffer = [0; 64 * 1024];
    loop {
        let count = reader.read(&mut buffer)?;
        if count == 0 {
            break;
        }
        digest.update(&buffer[..count]);
    }
    Ok(digest
        .finish()
        .as_ref()
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect())
}

pub fn write_synced(
    path: &Path,
    mode: u32,
    write: impl FnOnce(&mut File) -> Result<()>,
) -> Result<()> {
    let parent = path.parent().context("update file must have a parent")?;
    write_synced_from(parent, path, mode, write)
}

pub fn write_synced_from(
    temporary_directory: &Path,
    path: &Path,
    mode: u32,
    write: impl FnOnce(&mut File) -> Result<()>,
) -> Result<()> {
    let result: Result<()> = (|| {
        let mut temporary = tempfile::NamedTempFile::new_in(temporary_directory)?;
        temporary
            .as_file()
            .set_permissions(fs::Permissions::from_mode(mode))?;
        write(temporary.as_file_mut())?;
        #[cfg(test)]
        faults::interrupt(path, faults::Point::BeforeSync);
        fully_sync(temporary.as_file())?;
        temporary.persist(path).map_err(|error| error.error)?;
        #[cfg(test)]
        faults::interrupt(path, faults::Point::AfterRename);
        let parent = path.parent().context("update file must have a parent")?;
        sync_directory(parent)?;
        if parent != temporary_directory {
            sync_directory(temporary_directory)?;
        }
        #[cfg(test)]
        super::guard::tests::durable_step();
        Ok(())
    })();
    result.with_context(|| format!("publish {}", path.display()))
}

/// Flush through the drive's own cache, which `sync_all` does not on macOS.
pub(in crate::agentd) fn fully_sync(file: &File) -> io::Result<()> {
    // SAFETY: F_FULLFSYNC takes only the open descriptor, borrowed for the call.
    if unsafe { libc::fcntl(file.as_raw_fd(), libc::F_FULLFSYNC) } == -1 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

pub fn copy_checked(
    source: &Path,
    destination: &Path,
    temporary_directory: &Path,
    mode: u32,
    expected: &str,
) -> Result<()> {
    let mut file = open_regular(source).with_context(|| format!("open {}", source.display()))?;
    check_hash(&hash_reader(&mut file)?, expected, source)?;
    file.seek(SeekFrom::Start(0))?;
    write_synced_from(temporary_directory, destination, mode, |out| {
        #[cfg(test)]
        if faults::selected(destination, faults::Point::PartialCopy) {
            io::copy(&mut (&mut file).take(16), &mut *out)?;
            faults::interrupt(destination, faults::Point::PartialCopy);
        }
        io::copy(&mut file, &mut *out)?;
        out.flush()?;
        out.seek(SeekFrom::Start(0))?;
        check_hash(&hash_reader(out)?, expected, destination)
    })?;
    check_hash(&hash_file(destination)?, expected, destination)
}

fn check_hash(actual: &str, expected: &str, path: &Path) -> Result<()> {
    if actual != expected {
        bail!("{} no longer matches its verified SHA-256", path.display());
    }
    Ok(())
}

/// The descriptor still has to name the kernel mapping of this process's image.
/// current_exe alone can name a replacement installed after this exec.
pub fn open_running_image() -> Result<File> {
    // Darwin sys/proc_info.h. The first 96 bytes hold proc_regioninfo;
    // the rest contains vnode_info_path beginning with vinfo_stat.
    #[repr(C)]
    struct ProcRegionWithPathInfo {
        region: [u64; 12],
        device: u32,
        mode: u16,
        links: u16,
        inode: u64,
        vnode_and_path: [u64; 145],
    }

    const PROC_PIDREGIONPATHINFO: libc::c_int = 8;
    unsafe extern "C" {
        static _mh_execute_header: u8;
    }
    let mut info = std::mem::MaybeUninit::<ProcRegionWithPathInfo>::uninit();
    let size = std::mem::size_of::<ProcRegionWithPathInfo>() as libc::c_int;
    // SAFETY: The linker supplies the main executable's mach header symbol.
    // proc_pidinfo receives a writable buffer for the Darwin struct.
    let result = unsafe {
        libc::proc_pidinfo(
            libc::getpid(),
            PROC_PIDREGIONPATHINFO,
            (&raw const _mh_execute_header) as u64,
            info.as_mut_ptr().cast(),
            size,
        )
    };
    if result != size {
        bail!(
            "cannot identify the mapped agent executable: {}",
            io::Error::last_os_error()
        );
    }
    // SAFETY: proc_pidinfo returned the full buffer size.
    let mapped = unsafe { info.assume_init() };
    let running = FileIdentity {
        device: u64::from(mapped.device),
        inode: mapped.inode,
    };
    let file = open_regular(&std::env::current_exe()?)?;
    if file_identity(&file)? != running {
        bail!("the executable path no longer names the running agent");
    }
    Ok(file)
}

pub fn running_sha256() -> Result<String> {
    hash_reader(&mut open_running_image()?)
}

#[cfg(test)]
pub(super) mod faults {
    use super::*;
    use std::sync::Mutex;

    #[derive(Clone, Copy, PartialEq, Eq, Debug)]
    pub(in crate::agentd::update) enum Point {
        PartialCopy,
        BeforeSync,
        AfterRename,
    }

    static POINTS: Mutex<Vec<(PathBuf, Point)>> = Mutex::new(Vec::new());

    pub(in crate::agentd::update) struct Interrupt(PathBuf, Point);

    impl Interrupt {
        pub(in crate::agentd::update) fn at(path: PathBuf, point: Point) -> Self {
            POINTS.lock().unwrap().push((path.clone(), point));
            Self(path, point)
        }
    }

    impl Drop for Interrupt {
        fn drop(&mut self) {
            POINTS
                .lock()
                .unwrap()
                .retain(|(path, point)| path != &self.0 || *point != self.1);
        }
    }

    pub(super) fn selected(path: &Path, point: Point) -> bool {
        POINTS
            .lock()
            .unwrap()
            .iter()
            .any(|(target, at)| target == path && *at == point)
    }

    pub(super) fn interrupt(path: &Path, point: Point) {
        if selected(path, point) {
            panic!("fixture interruption {point:?} at {}", path.display());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{
        process::Command,
        time::{Duration, Instant},
    };

    const IMAGE_TEST_ROOT: &str = "GITTERM_SLICE4_IMAGE_TEST_ROOT";

    #[test]
    fn running_image_matches_the_open_executable() {
        let file = open_running_image().unwrap();
        assert_eq!(
            file_identity(&file).unwrap(),
            file_identity(&File::open(std::env::current_exe().unwrap()).unwrap()).unwrap()
        );
    }

    #[test]
    #[ignore = "only executed by the isolated executable-replacement fixture"]
    fn mapped_image_fixture_child() {
        let Ok(root) = std::env::var(IMAGE_TEST_ROOT) else {
            return;
        };
        let root = PathBuf::from(root).canonicalize().unwrap();
        assert!(std::env::current_exe().unwrap().starts_with(&root));
        assert!(open_running_image().is_ok());
        fs::write(root.join("ready"), b"").unwrap();
        let deadline = Instant::now() + Duration::from_secs(30);
        while !root.join("replaced").exists() {
            assert!(
                Instant::now() < deadline,
                "parent did not replace the fixture image"
            );
            std::thread::sleep(Duration::from_millis(10));
        }
        assert!(open_running_image().is_err());
    }

    #[test]
    fn running_image_refuses_replaced_path() {
        let scratch = tempfile::tempdir().unwrap();
        let root = scratch.path().canonicalize().unwrap();
        let image = root.join("fixture-agent");
        fs::copy(std::env::current_exe().unwrap(), &image).unwrap();
        let mut child = Command::new(&image)
            .args([
                "--ignored",
                "--exact",
                "agentd::update::files::tests::mapped_image_fixture_child",
            ])
            .env(IMAGE_TEST_ROOT, &root)
            .spawn()
            .unwrap();
        let deadline = Instant::now() + Duration::from_secs(30);
        while !root.join("ready").exists() && Instant::now() < deadline {
            assert!(
                child.try_wait().unwrap().is_none(),
                "fixture exited before its image was replaced"
            );
            std::thread::sleep(Duration::from_millis(10));
        }
        if !root.join("ready").exists() {
            child.kill().unwrap();
            child.wait().unwrap();
            panic!("fixture did not check its original image");
        }
        let replacement = root.join("replacement");
        fs::copy("/usr/bin/true", &replacement).unwrap();
        fs::rename(&replacement, &image).unwrap();
        fs::write(root.join("replaced"), b"").unwrap();
        assert!(child.wait().unwrap().success());
    }

    #[test]
    fn changed_source_cannot_replace_verified_destination() {
        let root = tempfile::tempdir().unwrap();
        let source = root.path().join("source");
        let dest = root.path().join("dest");
        fs::write(&source, "verified").unwrap();
        let expected = hash_file(&source).unwrap();
        fs::write(&source, "changed").unwrap();
        fs::write(&dest, "old").unwrap();
        assert!(copy_checked(&source, &dest, root.path(), 0o755, &expected).is_err());
        assert_eq!(fs::read_to_string(&dest).unwrap(), "old");
    }
}
