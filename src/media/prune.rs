//! Age-based cleanup of staged picture copies.
//!
//! Two folders only ever grow otherwise:
//!
//! * `<agy_projects_dir>/<group>/img/` — the viewing copies of chat pictures
//!   (`<16 hex>.jpg`) and the web pictures `fetch_url` downloads
//!   (`web-<16 hex>.jpg`). They exist so she can open a picture during the
//!   turn that showed it; a week later nothing points at them any more, and a
//!   repost simply stages the file again.
//! * `<imagegen_dir>/web-<16 hex>.jpg` — copies of shared web pictures, made at
//!   commit and sent within minutes.
//!
//! Only files with exactly those generated names are touched, never a
//! symlink, never a subfolder, never a generated picture (`<job id>.jpg`).

use std::path::Path;
use std::sync::atomic::{AtomicI64, Ordering};
use std::time::{Duration, SystemTime};

/// How long a staged viewing copy is kept.
pub const PICTURE_RETENTION: Duration = Duration::from_secs(7 * 86_400);
/// How long a shared web picture's send copy is kept.
pub const SHARED_RETENTION: Duration = Duration::from_secs(2 * 86_400);
/// Seconds between two sweeps.
const SWEEP_INTERVAL_SECS: i64 = 3_600;

static LAST_SWEEP: AtomicI64 = AtomicI64::new(0);

/// `<16 hex>.jpg` (a chat picture's viewing copy) or `web-<16 hex>.jpg`.
fn is_staged_name(name: &str) -> bool {
    is_web_name(name) || is_hex16_jpg(name)
}

fn is_web_name(name: &str) -> bool {
    name.strip_prefix("web-").is_some_and(is_hex16_jpg)
}

fn is_hex16_jpg(name: &str) -> bool {
    name.strip_suffix(".jpg")
        .is_some_and(|stem| stem.len() == 16 && stem.bytes().all(|b| b.is_ascii_hexdigit()))
}

/// Delete regular files in `dir` (not recursive) whose name passes `matches`
/// and whose modification time is older than `max_age`. Returns how many
/// were removed. A missing folder is zero, not an error.
pub fn prune_dir(
    dir: &Path,
    max_age: Duration,
    now: SystemTime,
    matches: impl Fn(&str) -> bool,
) -> usize {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return 0;
    };
    let mut removed = 0;
    for entry in entries.flatten() {
        let name = entry.file_name();
        let Some(name) = name.to_str() else { continue };
        if !matches(name) {
            continue;
        }
        // `DirEntry::metadata` does not follow symlinks.
        let Ok(meta) = entry.metadata() else { continue };
        if !meta.file_type().is_file() {
            continue;
        }
        let old = meta
            .modified()
            .ok()
            .and_then(|m| now.duration_since(m).ok())
            .is_some_and(|age| age > max_age);
        if old && std::fs::remove_file(entry.path()).is_ok() {
            removed += 1;
        }
    }
    removed
}

/// One full sweep over every group's `img/` folder and the shared copies.
pub fn prune_staged_pictures(projects_dir: &Path, imagegen_dir: &Path, now: SystemTime) -> usize {
    let mut removed = 0;
    if let Ok(groups) = std::fs::read_dir(projects_dir) {
        for group in groups.flatten() {
            let Ok(meta) = group.metadata() else { continue };
            if !meta.file_type().is_dir() {
                continue;
            }
            removed += prune_dir(
                &group.path().join("img"),
                PICTURE_RETENTION,
                now,
                is_staged_name,
            );
        }
    }
    removed + prune_dir(imagegen_dir, SHARED_RETENTION, now, is_web_name)
}

/// Run a sweep off the async loop at most once an hour. Called from the
/// scheduler's housekeeping tick.
pub fn maybe_prune(projects_dir: &Path, imagegen_dir: &Path, now_unix: i64) {
    let last = LAST_SWEEP.load(Ordering::Relaxed);
    if now_unix - last < SWEEP_INTERVAL_SECS
        || LAST_SWEEP
            .compare_exchange(last, now_unix, Ordering::Relaxed, Ordering::Relaxed)
            .is_err()
    {
        return;
    }
    let projects_dir = projects_dir.to_path_buf();
    let imagegen_dir = imagegen_dir.to_path_buf();
    tokio::task::spawn_blocking(move || {
        let removed = prune_staged_pictures(&projects_dir, &imagegen_dir, SystemTime::now());
        if removed > 0 {
            tracing::info!(removed, "清理过期的图片副本");
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    fn touch(path: &Path) {
        std::fs::write(path, b"x").unwrap();
    }

    #[test]
    fn only_old_generated_names_are_removed() {
        let root = tempfile::tempdir().unwrap();
        let projects = root.path().join("projects");
        let img = projects.join("718432457").join("img");
        std::fs::create_dir_all(&img).unwrap();
        let imagegen = root.path().join("imagegen");
        std::fs::create_dir_all(&imagegen).unwrap();

        touch(&img.join("0123456789abcdef.jpg"));
        touch(&img.join("web-0123456789abcdef.jpg"));
        touch(&img.join("keep-me.jpg"));
        touch(&img.join("0123456789abcdef.png"));
        std::fs::create_dir_all(img.join("fedcba9876543210.jpg")).unwrap();
        touch(&imagegen.join("web-0123456789abcdef.jpg"));
        touch(&imagegen.join("job_abc.jpg"));
        touch(&imagegen.join("0123456789abcdef.jpg"));
        touch(&projects.join("718432457").join("AGENTS.md"));

        // Nothing is old yet.
        assert_eq!(
            prune_staged_pictures(&projects, &imagegen, SystemTime::now()),
            0
        );

        // Three days on: shared copies (2 days) go, viewing copies (7) stay.
        let later = SystemTime::now() + Duration::from_secs(3 * 86_400);
        assert_eq!(prune_staged_pictures(&projects, &imagegen, later), 1);
        assert!(!imagegen.join("web-0123456789abcdef.jpg").exists());
        assert!(img.join("web-0123456789abcdef.jpg").exists());

        // Eight days on: the two staged viewing copies go too.
        let much_later = SystemTime::now() + Duration::from_secs(8 * 86_400);
        assert_eq!(prune_staged_pictures(&projects, &imagegen, much_later), 2);
        for kept in [
            img.join("keep-me.jpg"),
            img.join("0123456789abcdef.png"),
            img.join("fedcba9876543210.jpg"),
            imagegen.join("job_abc.jpg"),
            imagegen.join("0123456789abcdef.jpg"),
            projects.join("718432457").join("AGENTS.md"),
        ] {
            assert!(kept.exists(), "{} must survive", kept.display());
        }
    }

    #[test]
    fn a_missing_folder_is_not_an_error() {
        let root = tempfile::tempdir().unwrap();
        assert_eq!(
            prune_staged_pictures(
                &root.path().join("nope"),
                &root.path().join("nope2"),
                SystemTime::now()
            ),
            0
        );
    }
}
