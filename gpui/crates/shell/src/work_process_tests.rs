use std::{os::unix::fs::PermissionsExt, path::Path};
fn script(path: &Path, text: &str) {
    std::fs::write(path, text).unwrap();
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755)).unwrap();
}
// Process-local PATH avoids races with the rest of the shell tests. Every
// CLI name the fixtures could reach is replaced before the child starts.
pub(crate) fn fixture_process(name: &str, body: impl FnOnce(&Path)) {
    if let Some(root) = std::env::var_os("GITTERM_PARITY_FIXTURE") {
        body(Path::new(&root));
        return;
    }
    let temp = tempfile::tempdir().unwrap();
    let bin = temp.path().join("bin");
    std::fs::create_dir(&bin).unwrap();
    script(
        &bin.join("git"),
        r#"#!/bin/sh
printf '%s\n' "$*" >> "$GITTERM_PARITY_FIXTURE/git-calls"
case "$*" in
  'rev-parse --show-toplevel') pwd ;;
  'rev-parse --absolute-git-dir') printf '%s/.git\n' "$PWD" ;;
  'remote get-url origin') printf 'https://example.invalid/notes.git\n' ;;
  status*) if [ ! -f .committed ]; then printf '?? alpha/note.md\000'; fi ;;
  'diff --cached --name-only -z') if [ ! -f .committed ]; then printf 'alpha/note.md\000'; fi ;;
  commit*) : > .committed ;;
  'push origin HEAD') if [ ! -f .first-push ]; then : > .first-push; printf 'offline\n' >&2; exit 1; fi ;;
esac
"#,
    );
    script(
        &bin.join("linear"),
        r#"#!/bin/sh
printf '%s\n' "$*" >> "$GITTERM_PARITY_FIXTURE/linear-calls"
case "$*" in
  'auth list') printf 'WORKSPACE TOKEN\nfixture token\n' ;;
  api*' --variable id=TEST-42 --workspace fixture') printf '{"data":{"issue":{"identifier":"TEST-42","title":"Example title","url":"https://linear.app/fixture/issue/TEST-42","state":{"name":"In Progress","type":"started"}}}}\n' ;;
  *) printf 'fixture CLI failure\n' >&2; exit 1 ;;
esac
"#,
    );
    script(&bin.join("gh"), "#!/bin/sh\nexit 99\n");
    let output = std::process::Command::new(std::env::current_exe().unwrap())
        .args(["--exact", name, "--nocapture", "--test-threads=1"])
        .env("PATH", &bin)
        .env("GITTERM_PARITY_FIXTURE", temp.path())
        .env("HOME", temp.path())
        .env("GITTERM_V6_CONFIG_DIR", temp.path().join("config"))
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
}
