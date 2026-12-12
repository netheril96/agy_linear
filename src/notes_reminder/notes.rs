use std::ffi::OsStr;
use std::path::Path;

use chrono::{DateTime, Utc};
use walkdir::{DirEntry, WalkDir};

const PRUNED_DIRS: &[&str] = &[".system_generated", "scratch"];
const NOTES_SUFFIX: &[u8] = b".notes.md";

fn should_descend(entry: &DirEntry) -> bool {
    if entry.depth() == 0 {
        return true;
    }
    if entry.file_type().is_dir()
        && let Some(name) = entry.file_name().to_str()
        && PRUNED_DIRS
            .iter()
            .any(|pruned| name.eq_ignore_ascii_case(pruned))
    {
        return false;
    }
    true
}

fn is_notes_file_name(name: &OsStr) -> bool {
    let bytes = name.as_encoded_bytes();
    bytes.len() >= NOTES_SUFFIX.len()
        && bytes[bytes.len() - NOTES_SUFFIX.len()..].eq_ignore_ascii_case(NOTES_SUFFIX)
}

/// Recursively scans `artifact_dir` for regular `*.notes.md` files (case-insensitive)
/// and returns the maximum modification time as UTC epoch nanoseconds.
///
/// Subdirectories named `.system_generated` or `scratch` are pruned (though `artifact_dir`
/// itself is never pruned even if it bears one of those names). Per-entry walk and metadata
/// errors are ignored so a single unreadable entry never aborts the scan.
pub fn find_latest_note_mtime(artifact_dir: &Path) -> Option<i64> {
    if !artifact_dir.is_dir() {
        return None;
    }

    let mut latest: Option<i64> = None;

    let walker = WalkDir::new(artifact_dir)
        .follow_links(false)
        .into_iter()
        .filter_entry(should_descend);

    for entry in walker {
        let Ok(entry) = entry else {
            continue;
        };
        if !entry.file_type().is_file() {
            continue;
        }
        if !is_notes_file_name(entry.file_name()) {
            continue;
        }
        let Ok(metadata) = entry.metadata() else {
            continue;
        };
        let Ok(modified) = metadata.modified() else {
            continue;
        };
        let Some(nanos) = DateTime::<Utc>::from(modified).timestamp_nanos_opt() else {
            continue;
        };
        latest = Some(latest.map_or(nanos, |current| current.max(nanos)));
    }

    latest
}

#[cfg(test)]
mod tests {
    use std::fs::{self, File};
    use std::io::Write;
    use std::time::{Duration, UNIX_EPOCH};

    use tempfile::TempDir;

    use super::*;

    fn create_file_with_mtime(path: &Path, secs: u64, subsec_nanos: u32) -> i64 {
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).unwrap();
        }
        let mut file = File::create(path).unwrap();
        file.write_all(b"notes content\n").unwrap();
        let mtime = UNIX_EPOCH + Duration::new(secs, subsec_nanos);
        file.set_modified(mtime).unwrap();
        DateTime::<Utc>::from(mtime).timestamp_nanos_opt().unwrap()
    }

    #[test]
    fn missing_and_empty_dirs_return_none() {
        let tmp = TempDir::new().unwrap();
        assert_eq!(find_latest_note_mtime(tmp.path()), None);

        let missing = tmp.path().join("does-not-exist");
        assert_eq!(find_latest_note_mtime(&missing), None);

        let file_path = tmp.path().join("single.notes.md");
        create_file_with_mtime(&file_path, 1_700_000_000, 0);
        assert_eq!(find_latest_note_mtime(&file_path), None);
    }

    #[test]
    fn finds_top_level_and_nested_notes() {
        let tmp = TempDir::new().unwrap();
        let top_ts = create_file_with_mtime(&tmp.path().join("review.notes.md"), 1_700_000_100, 0);
        assert_eq!(find_latest_note_mtime(tmp.path()), Some(top_ts));

        let nested_ts = create_file_with_mtime(
            &tmp.path().join("deep/sub/topic.notes.md"),
            1_700_000_200,
            0,
        );
        assert_eq!(find_latest_note_mtime(tmp.path()), Some(nested_ts));
    }

    #[test]
    fn matches_case_insensitively() {
        let tmp = TempDir::new().unwrap();
        let ts = create_file_with_mtime(&tmp.path().join("RESEARCH.NOTES.MD"), 1_700_000_300, 0);
        assert_eq!(find_latest_note_mtime(tmp.path()), Some(ts));

        let mixed_ts =
            create_file_with_mtime(&tmp.path().join("Mixed.Notes.Md"), 1_700_000_400, 0);
        assert_eq!(find_latest_note_mtime(tmp.path()), Some(mixed_ts));
    }

    #[test]
    fn ignores_non_matching_files_and_matching_dir_names() {
        let tmp = TempDir::new().unwrap();
        create_file_with_mtime(&tmp.path().join("notes.md"), 1_700_000_500, 0);
        create_file_with_mtime(&tmp.path().join("foo.md"), 1_700_000_501, 0);
        create_file_with_mtime(&tmp.path().join("foo.notes.txt"), 1_700_000_502, 0);
        create_file_with_mtime(&tmp.path().join("foo.notes.md.bak"), 1_700_000_503, 0);
        fs::create_dir_all(tmp.path().join("dir.notes.md")).unwrap();

        assert_eq!(find_latest_note_mtime(tmp.path()), None);
    }

    #[test]
    fn prunes_system_generated_and_scratch_subdirs() {
        let tmp = TempDir::new().unwrap();
        let valid_ts = create_file_with_mtime(&tmp.path().join("keep.notes.md"), 1_700_000_100, 0);

        create_file_with_mtime(
            &tmp.path().join(".system_generated/ignored.notes.md"),
            1_700_000_900,
            0,
        );
        create_file_with_mtime(
            &tmp.path().join("scratch/ignored.notes.md"),
            1_700_000_950,
            0,
        );
        create_file_with_mtime(
            &tmp.path().join("nested/scratch/deep.notes.md"),
            1_700_000_999,
            0,
        );
        create_file_with_mtime(
            &tmp.path().join("nested/.system_generated/deep.notes.md"),
            1_700_001_000,
            0,
        );

        assert_eq!(find_latest_note_mtime(tmp.path()), Some(valid_ts));
    }

    #[test]
    fn prunes_mixed_case_scratch_and_system_generated_subdirs() {
        let tmp = TempDir::new().unwrap();
        let valid_ts = create_file_with_mtime(&tmp.path().join("keep.notes.md"), 1_700_000_100, 0);

        create_file_with_mtime(
            &tmp.path().join("Scratch/ignored.notes.md"),
            1_700_000_900,
            0,
        );
        create_file_with_mtime(
            &tmp.path().join(".System_Generated/ignored.notes.md"),
            1_700_000_950,
            0,
        );
        create_file_with_mtime(
            &tmp.path().join("sub/SCRATCH/deep.notes.md"),
            1_700_000_999,
            0,
        );
        create_file_with_mtime(
            &tmp.path().join("sub/.SYSTEM_GENERATED/deep.notes.md"),
            1_700_001_000,
            0,
        );

        assert_eq!(find_latest_note_mtime(tmp.path()), Some(valid_ts));
    }

    #[test]
    fn does_not_prune_artifact_dir_named_scratch_or_system_generated() {
        let tmp = TempDir::new().unwrap();

        let scratch_root = tmp.path().join("scratch");
        let scratch_ts =
            create_file_with_mtime(&scratch_root.join("top.notes.md"), 1_700_000_600, 0);
        // Nested scratch inside scratch_root should still be pruned.
        create_file_with_mtime(
            &scratch_root.join("scratch/ignored.notes.md"),
            1_700_000_900,
            0,
        );
        assert_eq!(find_latest_note_mtime(&scratch_root), Some(scratch_ts));

        let sys_root = tmp.path().join(".system_generated");
        let sys_ts = create_file_with_mtime(&sys_root.join("root.notes.md"), 1_700_000_700, 0);
        assert_eq!(find_latest_note_mtime(&sys_root), Some(sys_ts));
    }

    #[test]
    fn picks_maximum_mtime_across_multiple_files() {
        let tmp = TempDir::new().unwrap();
        let _early = create_file_with_mtime(&tmp.path().join("a.notes.md"), 1_700_000_100, 0);
        let latest = create_file_with_mtime(
            &tmp.path().join("sub/b.notes.md"),
            1_700_000_500,
            250_000_000,
        );
        let _middle = create_file_with_mtime(&tmp.path().join("c.notes.md"), 1_700_000_300, 0);

        assert_eq!(find_latest_note_mtime(tmp.path()), Some(latest));
    }
}
