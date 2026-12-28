//! Markdown document naming, filtering and viewer markup.

#[cfg(feature = "runtime")]
use std::fs;
use std::path::{Path, PathBuf};

use serde::Serialize;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DocumentSource {
    Plans,
    Docs,
}

impl DocumentSource {
    pub fn route_segment(self) -> &'static str {
        match self {
            Self::Plans => "plans",
            Self::Docs => "docs",
        }
    }
}

#[derive(Serialize)]
pub struct PlanEntry {
    pub name: String,
    pub title: String,
}

#[derive(Serialize)]
pub struct PlansList {
    pub plans: Vec<PlanEntry>,
}

pub fn is_safe_relative_md_path(path: &str) -> bool {
    !path.is_empty()
        && path.ends_with(".md")
        && !path.starts_with('/')
        && !path.starts_with('\\')
        && path.split('/').all(|segment| {
            !segment.is_empty()
                && segment != "."
                && segment != ".."
                && segment != "_archive"
                && !segment.starts_with('.')
                && !segment.contains('\\')
        })
}

/// Failure categories distinguish a missing root from an invalid document path.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ContainmentError {
    InvalidPath,
    RootMissing,
    NotFound,
}

impl std::fmt::Display for ContainmentError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::InvalidPath => "invalid document path",
            Self::RootMissing => "document dir missing",
            Self::NotFound => "document not found",
        })
    }
}
impl std::error::Error for ContainmentError {}

/// Resolve an existing candidate beneath a captured root, including symlink containment.
/// This accepts filesystem paths, not URLs: percent escapes are never decoded.
/// This extracts the raw routes' canonical check unchanged. Callers must apply
/// their lexical policy first: plans use `is_safe_relative_md_path`, while the
/// root-bound content reader requires a nonempty relative path without parents.
/// Like the raw routes, this checks canonical paths at resolution time; it does
/// not defend against a concurrent filesystem writer replacing path components.
pub fn resolve_contained(root: &Path, relative: &Path) -> Result<PathBuf, ContainmentError> {
    let canon_root = root
        .canonicalize()
        .map_err(|_| ContainmentError::RootMissing)?;
    let canon_path = root
        .join(relative)
        .canonicalize()
        .map_err(|_| ContainmentError::NotFound)?;
    if !canon_path.starts_with(&canon_root) {
        return Err(ContainmentError::InvalidPath);
    }
    Ok(canon_path)
}

pub fn extract_title(md: &str, fallback: &str) -> String {
    md.lines()
        .find_map(heading_title)
        .unwrap_or_else(|| fallback.trim_end_matches(".md"))
        .to_owned()
}

pub fn heading_title(line: &str) -> Option<&str> {
    line.trim_start().strip_prefix("# ").map(str::trim)
}

#[cfg(feature = "runtime")]
fn collect_markdown_entries(root: &Path, dir: &Path, entries: &mut Vec<PlanEntry>) {
    let Ok(read_dir) = fs::read_dir(dir) else {
        return;
    };
    for entry in read_dir.flatten() {
        let path = entry.path();
        let Some(file_name) = path.file_name().and_then(|n| n.to_str()) else {
            continue;
        };
        if file_name.starts_with('.') || file_name == "_archive" {
            continue;
        }
        let Ok(file_type) = entry.file_type() else {
            continue;
        };
        if file_type.is_dir() {
            collect_markdown_entries(root, &path, entries);
            continue;
        }
        if !file_type.is_file() {
            continue;
        }
        let Ok(rel_path) = path.strip_prefix(root) else {
            continue;
        };
        let name = rel_path.to_string_lossy().replace('\\', "/");
        if !is_safe_relative_md_path(&name) {
            continue;
        }
        let content = fs::read_to_string(&path).unwrap_or_default();
        let title = extract_title(&content, &name);
        entries.push(PlanEntry { name, title });
    }
}

/// The same read-only inventory used by the HTTP routes and embedded desktop viewer.
#[cfg(feature = "runtime")]
pub fn list_documents(dir: &Path) -> PlansList {
    let mut entries = Vec::new();
    collect_markdown_entries(dir, dir, &mut entries);
    entries.sort_by_key(|a| a.title.to_lowercase());
    PlansList { plans: entries }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn safe_relative_md_path_accepts_normal_md() {
        assert!(is_safe_relative_md_path("foo.md"));
        assert!(is_safe_relative_md_path("agent-tab-integration.md"));
    }

    #[test]
    fn safe_relative_md_path_accepts_nested_md() {
        assert!(is_safe_relative_md_path("guides/setup.md"));
        assert!(is_safe_relative_md_path("guides/deep/setup.md"));
    }

    #[test]
    fn safe_relative_md_path_rejects_traversal() {
        assert!(!is_safe_relative_md_path("../foo.md"));
        assert!(!is_safe_relative_md_path("foo/../bar.md"));
        assert!(!is_safe_relative_md_path("/foo.md"));
        assert!(!is_safe_relative_md_path("foo\\bar.md"));
        assert!(!is_safe_relative_md_path(".hidden.md"));
        assert!(!is_safe_relative_md_path("foo/.hidden.md"));
        assert!(!is_safe_relative_md_path("_archive/old.md"));
        assert!(!is_safe_relative_md_path("foo/_archive/old.md"));
        assert!(!is_safe_relative_md_path("foo//bar.md"));
        assert!(!is_safe_relative_md_path(""));
    }

    #[test]
    fn safe_relative_md_path_requires_md_suffix() {
        assert!(!is_safe_relative_md_path("foo"));
        assert!(!is_safe_relative_md_path("foo.txt"));
        assert!(!is_safe_relative_md_path("foo.md.exe"));
    }

    #[cfg(feature = "runtime")]
    #[test]
    fn collect_markdown_entries_walks_nested_md_files() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("root.md"), "# Root\n").unwrap();
        std::fs::write(dir.path().join("notes.txt"), "# Ignore\n").unwrap();

        let nested_dir = dir.path().join("guides").join("deep");
        std::fs::create_dir_all(&nested_dir).unwrap();
        std::fs::write(nested_dir.join("setup.md"), "# Setup\n").unwrap();

        let hidden_dir = dir.path().join(".hidden");
        std::fs::create_dir_all(&hidden_dir).unwrap();
        std::fs::write(hidden_dir.join("ignored.md"), "# Hidden\n").unwrap();

        let archive_dir = dir.path().join("_archive");
        std::fs::create_dir_all(&archive_dir).unwrap();
        std::fs::write(archive_dir.join("old.md"), "# Old\n").unwrap();

        let mut entries = Vec::new();
        collect_markdown_entries(dir.path(), dir.path(), &mut entries);
        entries.sort_by_key(|entry| entry.name.clone());

        let names: Vec<_> = entries.iter().map(|entry| entry.name.as_str()).collect();
        let titles: Vec<_> = entries.iter().map(|entry| entry.title.as_str()).collect();
        assert_eq!(names, vec!["guides/deep/setup.md", "root.md"]);
        assert_eq!(titles, vec!["Setup", "Root"]);
    }

    #[test]
    fn extract_title_finds_first_h1() {
        let md = "Some text\n# The Title\n## Sub\nbody";
        assert_eq!(extract_title(md, "fallback.md"), "The Title");
    }

    #[test]
    fn extract_title_falls_back_to_filename() {
        let md = "no heading here\njust text";
        assert_eq!(extract_title(md, "my-plan.md"), "my-plan");
    }

    #[test]
    fn extract_title_ignores_h2_and_lower() {
        let md = "## Not the title\n# Actual Title";
        assert_eq!(extract_title(md, "x.md"), "Actual Title");
    }
}

#[cfg(all(test, feature = "runtime", unix))]
#[test]
fn document_discovery_skips_symlinks_and_admission_refuses_external_targets() {
    use std::os::unix::fs::symlink;
    let dir = tempfile::tempdir().unwrap();
    let outside = tempfile::tempdir().unwrap();
    fs::write(outside.path().join("secret.md"), "# Outside").unwrap();
    fs::write(dir.path().join("good.md"), "# Good").unwrap();
    symlink(outside.path().join("secret.md"), dir.path().join("file.md")).unwrap();
    symlink(outside.path(), dir.path().join("directory")).unwrap();
    symlink(dir.path().join("good.md"), dir.path().join("internal.md")).unwrap();

    let listing = list_documents(dir.path()).plans;
    assert_eq!(listing.len(), 1);
    assert_eq!(listing[0].name, "good.md");
    for path in ["file.md", "directory/secret.md"] {
        assert_eq!(
            resolve_contained(dir.path(), Path::new(path)),
            Err(ContainmentError::InvalidPath)
        );
    }
    let internal = resolve_contained(dir.path(), Path::new("internal.md")).unwrap();
    assert_eq!(fs::read_to_string(internal).unwrap(), "# Good");
}
