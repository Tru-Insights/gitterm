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

pub(super) fn retire_launches(home: &Path, install_dir: &Path) -> Result<(), String> {
    if !home.is_absolute() || !install_dir.is_absolute() {
        return Err("desktop install requires absolute home and install directories".into());
    }
    let account = account_home().map_err(|err| format!("resolve login account home: {err}"))?;
    let bundles = bundle_paths(home, install_dir, &account, registered_bundles)?;
    for (app, registered) in bundles {
        retire_bundle(&app, |app| {
            if !registered {
                return Ok(());
            }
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
        })?;
    }
    Ok(())
}

fn bundle_paths(
    home: &Path,
    install_dir: &Path,
    account: &Path,
    registered: impl FnOnce() -> Result<Vec<PathBuf>, String>,
) -> Result<BTreeMap<PathBuf, bool>, String> {
    let mut bundles = BTreeMap::from([(install_dir.join(LEGACY_NAME), false)]);
    let app_dirs = [home.join("Applications"), PathBuf::from("/Applications")];
    // Alternate homes and prefixes are isolated installations. They must
    // never consult or modify the login account's Launch Services records.
    let local_home = fs::canonicalize(home)
        .map_err(|err| format!("resolve installer home {}: {err}", home.display()))?;
    if fs::canonicalize(account).is_ok_and(|account| account == local_home)
        && app_dirs
            .iter()
            .any(|dir| fs::canonicalize(dir).is_ok_and(|dir| dir == install_dir))
    {
        bundles.extend(app_dirs.iter().map(|dir| (dir.join(LEGACY_NAME), false)));
        bundles.extend(registered()?.into_iter().map(|app| (app, true)));
    }
    Ok(bundles)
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

    unregister(app).map_err(context)?;
    let archive = app.with_extension("retired");
    rename_without_replacing(app, &archive).map_err(|err| context(err.to_string()))?;
    // A saved login/resume bookmark can follow a directory rename. Remove
    // its bundle structure at the archived location while preserving the files.
    if let Err(err) =
        rename_without_replacing(&archive.join("Contents"), &archive.join("RetiredContents"))
    {
        if let Err(restore_error) = rename_without_replacing(&archive, app) {
            return Err(context(format!(
                "{err}; could not restore {}: {restore_error}",
                archive.display()
            )));
        }
        return Err(context(err.to_string()));
    }
    println!(
        "Retired GitTerm V6 at {} (files preserved at {})",
        app.display(),
        archive.display()
    );
    Ok(())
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
            assert!(path.join("Contents/MacOS/gitterm-v6").is_file());
            Ok(())
        })
        .unwrap();
        assert!(!old.exists());
        assert!(!archive.join("Contents").exists());
        assert!(archive.join("RetiredContents/MacOS/gitterm-v6").is_file());
        retire_bundle(&old, |_| panic!("already retired")).unwrap();
    }

    #[test]
    fn an_isolated_install_only_retires_its_own_prefix() {
        let root = tempfile::tempdir().unwrap();
        let home = root.path().join("fixture");
        let account = root.path().join("account");
        let apps = home.join("Applications");
        let custom_prefix = home.join("custom");
        fs::create_dir_all(&apps).unwrap();
        fs::create_dir_all(&account).unwrap();
        for (active_home, prefix, real_home) in [
            (home.as_path(), apps.as_path(), account.as_path()),
            (home.as_path(), custom_prefix.as_path(), home.as_path()),
        ] {
            let paths = bundle_paths(active_home, prefix, real_home, || {
                panic!("isolated installation queried Launch Services")
            })
            .unwrap();
            assert_eq!(paths, BTreeMap::from([(prefix.join(LEGACY_NAME), false)]));
        }
    }

    #[test]
    fn preserves_foreign_apps_and_existing_archives() {
        let root = tempfile::tempdir().unwrap();
        let foreign = root.path().join("Other.app");
        bundle(&foreign, "com.example.other");
        retire_bundle(&foreign, |_| panic!("foreign bundle")).unwrap();
        assert!(foreign.is_dir());

        let old = root.path().join(LEGACY_NAME);
        bundle(&old, LEGACY_ID);
        let archive = old.with_extension("retired");
        fs::create_dir(&archive).unwrap();
        let err = retire_bundle(&old, |_| Ok(())).unwrap_err();
        assert!(err.contains("retry the installer"));
        assert!(old.join("Contents/MacOS/gitterm-v6").is_file());
        assert_eq!(fs::read_dir(archive).unwrap().count(), 0);
    }
}
