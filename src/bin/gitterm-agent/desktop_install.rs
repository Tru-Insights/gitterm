//! Retire the installed macOS launch paths after the GPUI bundle is in place.
use objc2::{class, msg_send, msg_send_id, rc::autoreleasepool, runtime::AnyObject};
use std::{
    collections::BTreeMap,
    ffi::{CStr, CString, OsStr},
    fs, io,
    mem::MaybeUninit,
    os::unix::ffi::OsStrExt,
    path::{Path, PathBuf},
    process::Command,
    ptr,
};

const LEGACY_ID: &str = "com.cree8.gitterm.v6";
const LEGACY_NAME: &str = "GitTerm V6.app";
const LSREGISTER: &str = "/System/Library/Frameworks/CoreServices.framework/Frameworks/LaunchServices.framework/Support/lsregister";

pub(super) fn retire_if_iced_closed(
    home: &Path,
    install_dir: Option<&Path>,
    probe: impl FnOnce() -> Result<(), String>,
) {
    if let Err(reason) = probe() {
        eprintln!("Warning: close GitTerm V6 to finish retiring it ({reason}).");
        return;
    }

    let user_apps = home.join("Applications");
    let prefix = install_dir.unwrap_or(&user_apps);
    if !home.is_absolute() || !prefix.is_absolute() {
        eprintln!("Warning: Iced retirement requires absolute home and install directories.");
        return;
    }
    let mut dirs = vec![prefix.to_path_buf()];
    // An alternate HOME must never reach the account's real Applications or
    // Launch Services records.
    let registered = match account_home().and_then(fs::canonicalize) {
        Ok(account) if home.canonicalize().is_ok_and(|home| home == account) => {
            dirs.extend([user_apps, PathBuf::from("/Applications")]);
            registered_bundles().unwrap_or_else(|err| {
                eprintln!("Warning: could not inspect GitTerm V6 registrations: {err}");
                Vec::new()
            })
        }
        Ok(_) => Vec::new(),
        Err(err) => {
            eprintln!("Warning: could not resolve the login account home: {err}");
            Vec::new()
        }
    };
    retire_bundles(&dirs, &registered, unregister);
}

fn retire_bundles(
    dirs: &[PathBuf],
    registered: &[PathBuf],
    unregister: impl Fn(&Path) -> Result<(), String>,
) {
    for (app, registered) in bundle_paths(dirs, registered) {
        if let Err(err) = retire_bundle(&app, |app| {
            if registered {
                unregister(app)?;
            }
            Ok(())
        }) {
            eprintln!("Warning: {err}");
        }
    }
}

fn bundle_paths(dirs: &[PathBuf], registered: &[PathBuf]) -> BTreeMap<PathBuf, bool> {
    let mut bundles = BTreeMap::new();
    for dir in dirs {
        let canonical = dir.canonicalize().unwrap_or_else(|_| dir.clone());
        bundles.entry(canonical.join(LEGACY_NAME)).or_insert(false);
        for app in registered {
            if app.parent() != Some(dir) && app.parent() != Some(&canonical) {
                continue;
            }
            let Some(stem) = app.file_stem() else {
                continue;
            };
            let stem = stem.to_string_lossy();
            if app.extension() != Some(OsStr::new("app"))
                || stem.ends_with(".prev")
                || stem.contains(".prev-")
                || stem.contains(".prev.")
            {
                continue;
            }
            if let Some(name) = app.file_name() {
                bundles.insert(canonical.join(name), true);
            }
        }
    }
    bundles
}

fn unregister(app: &Path) -> Result<(), String> {
    let output = Command::new(LSREGISTER)
        .arg("-u")
        .arg(app)
        .output()
        .map_err(|err| format!("could not run Launch Services unregister: {err}"))?;
    if !output.status.success() {
        return Err(format!(
            "Launch Services could not unregister {} ({}): {}",
            app.display(),
            output.status,
            String::from_utf8_lossy(&output.stderr).trim()
        ));
    }
    Ok(())
}

fn account_home() -> io::Result<PathBuf> {
    let mut user = MaybeUninit::<libc::passwd>::uninit();
    let mut entry = ptr::null_mut();
    let mut buffer = [0; 4096];
    // SAFETY: the caller owns the output buffers and keeps them alive while
    // copying the home directory returned by getpwuid_r.
    unsafe {
        let status = libc::getpwuid_r(
            libc::getuid(),
            user.as_mut_ptr(),
            buffer.as_mut_ptr(),
            buffer.len(),
            &mut entry,
        );
        if status != 0 {
            return Err(io::Error::from_raw_os_error(status));
        }
        if entry.is_null() || (*entry).pw_dir.is_null() {
            return Err(io::Error::new(
                io::ErrorKind::NotFound,
                "no home for the login account",
            ));
        }
        let home = CStr::from_ptr((*entry).pw_dir);
        Ok(PathBuf::from(OsStr::from_bytes(home.to_bytes())))
    }
}

fn registered_bundles() -> Result<Vec<PathBuf>, String> {
    #[link(name = "AppKit", kind = "framework")]
    unsafe extern "C" {}

    // SAFETY: NSWorkspace returns an NSArray of file URLs for this documented
    // selector. Copy the path bytes while each URL is retained by the array.
    autoreleasepool(|_| unsafe {
        let workspace: objc2::rc::Retained<AnyObject> =
            msg_send_id![class!(NSWorkspace), sharedWorkspace];
        let identifier: objc2::rc::Retained<AnyObject> = msg_send_id![
            class!(NSString), stringWithUTF8String: c"com.cree8.gitterm.v6".as_ptr()
        ];
        let urls: objc2::rc::Retained<AnyObject> =
            msg_send_id![&*workspace, URLsForApplicationsWithBundleIdentifier: &*identifier];
        let count: usize = msg_send![&*urls, count];
        (0..count)
            .map(|index| {
                let url: objc2::rc::Retained<AnyObject> =
                    msg_send_id![&*urls, objectAtIndex: index];
                let path: *const libc::c_char = msg_send![&*url, fileSystemRepresentation];
                if path.is_null() {
                    return Err(
                        "Launch Services returned a GitTerm V6 URL without a file path".into(),
                    );
                }
                Ok(PathBuf::from(OsStr::from_bytes(
                    CStr::from_ptr(path).to_bytes(),
                )))
            })
            .collect()
    })
}

fn retire_bundle(
    app: &Path,
    unregister: impl FnOnce(&Path) -> Result<(), String>,
) -> Result<(), String> {
    let context = |err| {
        format!(
        "could not retire {}: {err}. Move the old GitTerm V6 app out of its launch location and retry the installer",
        app.display()
    )
    };
    match fs::symlink_metadata(app) {
        Ok(meta) if meta.is_dir() && app.extension() == Some(OsStr::new("app")) => {}
        Ok(_) => return Ok(()),
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(err) => return Err(context(err.to_string())),
    }
    let contents = app.join("Contents");
    let contents_meta = fs::symlink_metadata(&contents).map_err(|err| context(err.to_string()))?;
    if !contents_meta.is_dir() {
        return Err(context("legacy bundle Contents must be a directory".into()));
    }
    let info = plist::Value::from_file(contents.join("Info.plist"))
        .map_err(|err| context(err.to_string()))?;
    let bundle = info
        .as_dictionary()
        .ok_or_else(|| context("invalid legacy Info.plist".into()))?;
    if bundle
        .get("CFBundleIdentifier")
        .and_then(plist::Value::as_string)
        != Some(LEGACY_ID)
    {
        return Ok(());
    }
    let executable = bundle
        .get("CFBundleExecutable")
        .and_then(plist::Value::as_string);
    if !matches!(
        executable,
        Some("GitTerm V6" | "gitterm-v6" | "gitterm-v6-bin")
    ) {
        return Err(context("unexpected legacy executable".into()));
    }

    let mut archive = app.with_extension("retired");
    for suffix in 1.. {
        match rename_without_replacing(app, &archive) {
            Ok(()) => break,
            Err(err) if err.kind() == io::ErrorKind::AlreadyExists => {
                archive = app.with_extension(format!("retired-{suffix}"));
            }
            Err(err) => return Err(context(err.to_string())),
        }
    }
    // A saved login/resume bookmark can follow a directory rename. Remove
    // its bundle structure at the archived location while preserving the files.
    rename_without_replacing(&archive.join("Contents"), &archive.join("RetiredContents")).map_err(
        |err| {
            format!(
                "moved {} to {}, but could not disable its bundle: {err}",
                app.display(),
                archive.display()
            )
        },
    )?;
    println!(
        "Retired GitTerm V6 at {} (files preserved at {})",
        app.display(),
        archive.display()
    );
    // A stale registration is cosmetic once the bundle's launch path is gone.
    unregister(app)
}

fn rename_without_replacing(from: &Path, to: &Path) -> io::Result<()> {
    let from = CString::new(from.as_os_str().as_bytes())?;
    let to = CString::new(to.as_os_str().as_bytes())?;
    // SAFETY: the NUL-terminated path buffers outlive the call.
    let result = unsafe { libc::renamex_np(from.as_ptr(), to.as_ptr(), libc::RENAME_EXCL) };
    if result == 0 {
        Ok(())
    } else {
        Err(io::Error::last_os_error())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::RefCell;

    fn bundle(app: &Path, identifier: &str) {
        fs::create_dir_all(app.join("Contents/MacOS")).unwrap();
        fs::write(app.join("Contents/MacOS/gitterm-v6"), "fixture").unwrap();
        let mut info = plist::Dictionary::new();
        info.insert("CFBundleIdentifier".into(), identifier.into());
        info.insert("CFBundleExecutable".into(), "gitterm-v6".into());
        plist::Value::Dictionary(info)
            .to_file_xml(app.join("Contents/Info.plist"))
            .unwrap();
    }

    #[test]
    fn unregisters_verified_bundle_and_disables_saved_launch_paths() {
        let root = tempfile::tempdir().unwrap();
        let old = root.path().join(LEGACY_NAME);
        bundle(&old, LEGACY_ID);
        let archive = old.with_extension("retired");
        retire_bundle(&old, |path| {
            assert_eq!(path, old);
            assert!(!path.exists());
            assert!(archive.join("RetiredContents/MacOS/gitterm-v6").is_file());
            Ok(())
        })
        .unwrap();
        assert!(!old.exists());
        assert!(!archive.join("Contents").exists());
        assert!(archive.join("RetiredContents/MacOS/gitterm-v6").is_file());
        retire_bundle(&old, |_| panic!("already retired")).unwrap();
    }

    #[test]
    fn sweep_skips_builds_and_staged_backups_and_preserves_existing_archives() {
        let root = tempfile::tempdir().unwrap();
        let root_path = root.path().canonicalize().unwrap();
        let apps = root_path.join("Applications");
        let installed = apps.join(LEGACY_NAME);
        let backup = apps.join("GitTerm V6.prev-123.app");
        let build = root_path.join("worktree/gt-target-debug").join(LEGACY_NAME);
        let nested_build = apps.join("target").join(LEGACY_NAME);
        for app in [&installed, &backup, &build, &nested_build] {
            bundle(app, LEGACY_ID);
        }
        let archive = installed.with_extension("retired");
        fs::write(&archive, "existing archive").unwrap();
        let unregistered = RefCell::new(Vec::new());
        retire_bundles(
            &[apps],
            &[
                build.clone(),
                nested_build.clone(),
                installed.clone(),
                backup.clone(),
            ],
            |app| {
                unregistered.borrow_mut().push(app.to_path_buf());
                Ok(())
            },
        );
        assert_eq!(unregistered.into_inner(), std::slice::from_ref(&installed));
        assert!(!installed.exists());
        assert_eq!(fs::read_to_string(archive).unwrap(), "existing archive");
        assert!(installed
            .with_extension("retired-1")
            .join("RetiredContents/MacOS/gitterm-v6")
            .is_file());
        for app in [backup, build, nested_build] {
            assert!(app.join("Contents/MacOS/gitterm-v6").is_file());
        }
    }

    #[test]
    fn preserves_foreign_apps_and_skips_unregister_when_renaming_fails() {
        let root = tempfile::tempdir().unwrap();
        let foreign = root.path().join("Other.app");
        bundle(&foreign, "com.example.other");
        retire_bundle(&foreign, |_| panic!("foreign bundle")).unwrap();
        assert!(foreign.is_dir());

        let old = root.path().join(LEGACY_NAME);
        bundle(&old, LEGACY_ID);
        fs::write(old.join("RetiredContents"), "existing file").unwrap();
        let err = retire_bundle(&old, |_| panic!("incomplete retirement")).unwrap_err();
        assert!(err.contains("could not disable its bundle"), "{err}");
        let archive = old.with_extension("retired");
        assert!(archive.join("Contents/MacOS/gitterm-v6").is_file());
        assert_eq!(
            fs::read_to_string(archive.join("RetiredContents")).unwrap(),
            "existing file"
        );
    }
}
