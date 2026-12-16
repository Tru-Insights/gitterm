use anyhow::{bail, Context, Result};
use std::{fs, path::Path};
// https://code.claude.com/docs/en/managed-settings#where-each-mechanism-stores-the-policy
// Refuse whole policy directories, including unknown future managed artifacts.
const LOCATIONS: &[&str] = &[
    "Library/Application Support/ClaudeCode",
    MANAGED_PREFERENCES,
    "Library/Preferences/com.anthropic.claudecode.plist",
    "etc/claude-code",
];
// macOS keeps every app's MDM profiles here, and the directory can exist with
// nothing in it (GitHub's macOS runners have it empty). An empty directory
// holds no policy; any entry refuses: the com.anthropic.claudecode domain, a
// per-user folder or an unknown artifact.
const MANAGED_PREFERENCES: &str = "Library/Managed Preferences";
pub(super) fn check(root: &Path) -> Result<()> {
    for location in LOCATIONS {
        let path = root.join(location);
        match fs::symlink_metadata(&path) {
            Ok(meta) if *location == MANAGED_PREFERENCES && meta.is_dir() => {
                let inspect = || format!("inspect managed settings {}", path.display());
                if let Some(entry) = fs::read_dir(&path).with_context(inspect)?.next() {
                    bail!(
                        "Claude preview refuses managed settings location {}",
                        entry.with_context(inspect)?.path().display()
                    );
                }
            }
            Ok(_) => bail!(
                "Claude preview refuses managed settings location {}",
                path.display()
            ),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => {
                return Err(e)
                    .with_context(|| format!("inspect managed settings {}", path.display()));
            }
        }
    }
    Ok(())
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn every_managed_entry_including_dangling_symlinks_refuses() {
        let dir = tempfile::tempdir().unwrap();
        check(dir.path()).unwrap();
        for location in LOCATIONS {
            let path = dir.path().join(location);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::os::unix::fs::symlink(dir.path().join("missing"), &path).unwrap();
            assert!(check(dir.path()).is_err());
            fs::remove_file(path).unwrap();
        }
    }
    #[test]
    fn an_empty_managed_preferences_directory_passes_and_any_entry_refuses() {
        let dir = tempfile::tempdir().unwrap();
        let managed = dir.path().join(MANAGED_PREFERENCES);
        fs::create_dir_all(&managed).unwrap();
        check(dir.path()).unwrap();
        let domain = managed.join("com.anthropic.claudecode.plist");
        fs::write(&domain, "").unwrap();
        assert!(check(dir.path()).is_err());
        fs::remove_file(&domain).unwrap();
        let user = managed.join("someone");
        fs::create_dir(&user).unwrap();
        assert!(check(dir.path()).is_err());
        fs::remove_dir(&user).unwrap();
        std::os::unix::fs::symlink(dir.path().join("missing"), managed.join("other")).unwrap();
        assert!(check(dir.path()).is_err());
    }
}
