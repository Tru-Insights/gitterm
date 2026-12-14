//! Persistent inode, exclusive kernel lock. Marker contents never grant ownership.
use anyhow::{ensure, Context, Result};
use gitterm_core::preview::Preview;
use std::{
    fs::{self, File, OpenOptions},
    os::unix::fs::{MetadataExt, OpenOptionsExt},
    path::Path,
};

pub(super) struct ProviderLease {
    file: File,
    path: std::path::PathBuf,
}
impl ProviderLease {
    pub fn claim(preview: &Preview) -> Result<Self> {
        let path = preview.provider().join(".writer");
        preview.scoped(&path)?;
        let file = match OpenOptions::new()
            .read(true)
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&path)
        {
            Ok(file) => file,
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
                check(&path)?;
                OpenOptions::new().read(true).write(true).open(&path)?
            }
            Err(e) => return Err(e.into()),
        };
        file.try_lock().context("Claude provider root already owned by another preview; close and drain that chat first")?;
        let lease = Self { file, path };
        lease.validate(preview)?;
        Ok(lease)
    }
    pub fn validate(&self, preview: &Preview) -> Result<()> {
        preview.scoped(&self.path)?;
        let actual = check(&self.path)?;
        let opened = self.file.metadata()?;
        ensure!(
            actual.dev() == opened.dev() && actual.ino() == opened.ino(),
            "Claude provider lock replaced"
        );
        Ok(())
    }
}
impl Drop for ProviderLease {
    fn drop(&mut self) {
        // A concurrent fork can retain this open file description until exec.
        // Ownership ends with the lease, even while that inherited fd exists.
        if let Err(error) = self.file.unlock() {
            eprintln!(
                "Unlock Claude provider lease {}: {error}",
                self.path.display()
            );
        }
    }
}
fn check(path: &Path) -> Result<fs::Metadata> {
    let meta = fs::symlink_metadata(path)?;
    ensure!(
        meta.is_file() && meta.nlink() == 1 && meta.mode() & 0o077 == 0,
        "Claude provider lock must be a private, unaliased regular file"
    );
    Ok(meta)
}
