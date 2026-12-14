use std::{
    env, fs,
    io::{self, Write},
    os::unix::{fs::OpenOptionsExt, process::CommandExt},
    path::{Path, PathBuf},
    process::Command,
};

pub(super) const SYSTEM_ZSH: &str = "/bin/zsh";
pub(super) const ARGV0_PREFIX: &str = "/gitterm-worker/";
const CLAUDE_SHELL: &str = "CLAUDE_CODE_SHELL";

// Darwin omits the environment of the system zsh from KERN_PROCARGS2. The
// executable basename stays zsh so its emulation mode is unchanged.
const LAUNCHER: &str = r#"#!/bin/bash -p
if [[ -n "$GITTERM_V6_WORKER_ATTEMPT" ]]; then
    # Login profiles can move the system directories ahead of the launcher.
    if [[ "$(type -P zsh)" == /bin/zsh ]]; then
        export PATH="${0%/*}:$PATH"
    fi
    exec -a "/gitterm-worker/$GITTERM_V6_WORKER_ATTEMPT/zsh" /bin/zsh "$@"
fi
exec /bin/zsh "$@"
"#;

pub(super) fn configure(child: &mut Command, receipts: &Path, marker: &str) -> io::Result<()> {
    if child.get_program() == SYSTEM_ZSH {
        child.arg0(format!("{ARGV0_PREFIX}{marker}/zsh"));
    }

    let path = env::var_os("PATH");
    let path_zsh = path.as_ref().and_then(|path| {
        env::split_paths(path)
            .map(|dir| dir.join("zsh"))
            .find(|candidate| {
                use std::os::unix::fs::PermissionsExt;
                candidate
                    .metadata()
                    .is_ok_and(|meta| meta.is_file() && meta.permissions().mode() & 0o111 != 0)
            })
            .and_then(|candidate| candidate.canonicalize().ok())
    });
    let mark_path = path_zsh.as_deref() == Some(Path::new(SYSTEM_ZSH));
    let claude_shell = env::var_os(CLAUDE_SHELL).or_else(|| env::var_os("SHELL"));
    let mark_claude = claude_shell
        .as_deref()
        .is_some_and(|shell| shell == SYSTEM_ZSH);
    if !mark_path && !mark_claude {
        return Ok(());
    }

    let launcher = install_launcher(receipts)?;
    if let Some(path) = path.filter(|_| mark_path) {
        let entries = std::iter::once(launcher.parent().unwrap().to_path_buf())
            .chain(env::split_paths(&path));
        child.env("PATH", env::join_paths(entries).map_err(io::Error::other)?);
    }
    if mark_claude {
        child.env(CLAUDE_SHELL, launcher);
    }
    Ok(())
}

fn install_launcher(receipts: &Path) -> io::Result<PathBuf> {
    let dir = receipts.join("worker-shell");
    fs::create_dir_all(&dir)?;
    let launcher = dir.join("zsh");
    if fs::read(&launcher).is_ok_and(|bytes| bytes == LAUNCHER.as_bytes()) {
        return Ok(launcher);
    }
    let temporary = dir.join(format!(".zsh-{}.tmp", uuid::Uuid::new_v4()));
    let install = || {
        let mut file = fs::OpenOptions::new()
            .create_new(true)
            .write(true)
            .mode(0o700)
            .open(&temporary)?;
        file.write_all(LAUNCHER.as_bytes())?;
        fs::rename(&temporary, &launcher)
    };
    if let Err(error) = install() {
        let _ = fs::remove_file(&temporary);
        return Err(io::Error::other(format!(
            "install worker shell {}: {error}",
            launcher.display(),
        )));
    }
    Ok(launcher)
}
