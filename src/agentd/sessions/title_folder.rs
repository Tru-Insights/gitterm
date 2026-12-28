//! Observe only distinct path candidates, off the PTY reader. The watch slot
//! coalesces titles that arrive while a path is being resolved.
use std::{
    path::{Path, PathBuf},
    sync::Arc,
};

use tokio::sync::watch;

#[derive(Clone)]
pub(super) struct Candidates {
    home: Option<Arc<Path>>,
    next: watch::Sender<Vec<PathBuf>>,
}

impl Candidates {
    pub(super) fn title(&self, title: Option<&str>) {
        let paths = title
            .map(|title| candidates(title, self.home.as_deref()))
            .unwrap_or_default();
        self.next.send_if_modified(|previous| {
            if *previous == paths {
                return false;
            }
            let changed = !paths.is_empty();
            *previous = paths;
            changed
        });
    }
}

pub(super) fn track(cwd: &str) -> Option<(Candidates, watch::Receiver<Arc<str>>)> {
    let runtime = tokio::runtime::Handle::try_current().ok()?;
    let (next, input) = watch::channel(Vec::new());
    let (current, output) = watch::channel(Arc::<str>::from(cwd));
    runtime.spawn(resolve(input, current, |path| path.is_dir()));
    Some((
        Candidates {
            home: dirs::home_dir().map(Arc::from),
            next,
        },
        output,
    ))
}

async fn resolve(
    mut input: watch::Receiver<Vec<PathBuf>>,
    current: watch::Sender<Arc<str>>,
    is_directory: impl Fn(&Path) -> bool + Send + Sync + Clone + 'static,
) {
    while input.changed().await.is_ok() {
        let paths = input.borrow_and_update().clone();
        if paths.is_empty() {
            continue;
        }
        let check = is_directory.clone();
        let work = paths.clone();
        let Ok(Some(path)) = tokio::task::spawn_blocking(move || {
            work.into_iter().find(|candidate| check(candidate))
        })
        .await
        else {
            continue;
        };
        if *input.borrow() != paths {
            continue;
        }
        let Some(path) = path.to_str() else {
            continue;
        };
        current.send_if_modified(|cwd| {
            if cwd.as_ref() == path {
                return false;
            }
            *cwd = Arc::from(path);
            true
        });
    }
}

fn candidates(title: &str, home: Option<&Path>) -> Vec<PathBuf> {
    let mut paths = Vec::new();
    let mut push = |part: &str| {
        let part = part.trim();
        let path = if part == "~" {
            home.map(Path::to_owned)
        } else if let Some(rest) = part.strip_prefix("~/") {
            home.map(|home| home.join(rest))
        } else {
            Path::new(part).is_absolute().then(|| PathBuf::from(part))
        };
        if let Some(path) = path.filter(|path| !paths.contains(path)) {
            paths.push(path);
        }
    };
    if let Some((start, _)) = title.split_once(" (") {
        push(start);
    }
    push(title);
    for separator in ['—', ':'] {
        for part in title.split(separator) {
            push(part.split_once(" (").map_or(part, |(start, _)| start));
        }
    }
    paths
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test(start_paused = true)]
    async fn one_minute_of_spinner_titles_reuses_unchanged_candidates() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        let (next, input) = watch::channel(Vec::new());
        let (current, mut output) = watch::channel(Arc::<str>::from("/fixture"));
        let sender = Candidates {
            home: Some(Arc::from(Path::new("/fixture"))),
            next,
        };
        let checks = Arc::new(AtomicUsize::new(0));
        let count = checks.clone();
        let worker = tokio::spawn(resolve(input, current, move |path| {
            count.fetch_add(1, Ordering::Relaxed);
            path == Path::new("/fixture/repo")
        }));
        sender.title(Some("0 — ~/repo"));
        output.changed().await.unwrap();
        for frame in 1..600 {
            sender.title(Some(&format!("{frame} — ~/repo")));
            tokio::time::advance(std::time::Duration::from_millis(100)).await;
        }
        for frame in 0..600 {
            sender.title(Some(&format!("working {frame}")));
        }
        drop(sender);
        worker.await.unwrap();
        assert_eq!(checks.load(Ordering::Relaxed), 1);
        assert_eq!(&**output.borrow(), "/fixture/repo");
    }

    #[test]
    fn matches_the_desktop_title_forms() {
        let home = Path::new("/fixture");
        for (title, expected) in [
            ("~", "/fixture"),
            ("~/repo (main)", "/fixture/repo"),
            ("/fixture/repo", "/fixture/repo"),
            ("claude — ~/repo", "/fixture/repo"),
            ("runner: ~/repo (active)", "/fixture/repo"),
        ] {
            assert_eq!(
                candidates(title, Some(home)).first().unwrap(),
                Path::new(expected)
            );
        }
        assert!(candidates("working", Some(home)).is_empty());
    }
}
