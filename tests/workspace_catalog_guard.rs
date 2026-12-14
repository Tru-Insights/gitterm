use std::{fs, path::Path};

#[test]
fn clients_do_not_open_the_catalog_file() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR"));
    for client in [
        "src",
        "gpui/crates",
        "crates/gitterm-core/src",
        "crates/gitterm-mobile/src",
    ] {
        assert_no_direct_catalog_access(
            &root.join(client),
            &root.join("src/agentd/workspace_catalog"),
        );
    }
}

fn assert_no_direct_catalog_access(dir: &Path, agent_writer: &Path) {
    for entry in fs::read_dir(dir).unwrap() {
        let entry = entry.unwrap();
        let path = entry.path();
        if entry.file_type().unwrap().is_dir() {
            if path != agent_writer {
                assert_no_direct_catalog_access(&path, agent_writer);
            }
        } else if path.extension().is_some_and(|ext| ext == "rs") {
            let source = fs::read_to_string(&path).unwrap();
            assert!(
                !source.contains("workspace-catalog.json"),
                "catalog filename in client source at {}",
                path.display(),
            );
        }
    }
}
