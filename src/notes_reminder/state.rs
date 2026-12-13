use std::borrow::Cow;
use std::ffi::OsStr;
use std::fs::{self, File, OpenOptions};
use std::io::{self, BufReader, BufWriter, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::thread;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use anyhow::Context;
use serde::{Deserialize, Serialize};

pub const STATE_VERSION: u32 = 2;

static TEMP_FILE_COUNTER: AtomicU64 = AtomicU64::new(0);

#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize, PartialEq, Eq)]
pub enum UrgentCycleState {
    #[default]
    Armed,
    Active {
        baseline_note_mtime_nanos: Option<i64>,
    },
    Flushed,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ConversationState {
    pub version: u32,
    pub conversation_id: String,
    pub transcript_path: String,
    pub transcript_offset: u64,
    pub last_processed_ts_nanos: Option<i64>,
    pub baseline_ts_nanos: Option<i64>,
    pub baseline_offset: Option<u64>,
    pub last_seen_note_mtime_nanos: Option<i64>,
    pub last_reminded_at_nanos: Option<i64>,
    pub prev_ctx: Option<u64>,
    pub last_output_tokens: u64,
    pub spent_tokens: u64,
    pub urgent_state: UrgentCycleState,
}

impl ConversationState {
    pub fn fresh(
        conversation_id: impl Into<String>,
        transcript_path: impl Into<String>,
    ) -> Self {
        Self {
            version: STATE_VERSION,
            conversation_id: conversation_id.into(),
            transcript_path: transcript_path.into(),
            transcript_offset: 0,
            last_processed_ts_nanos: None,
            baseline_ts_nanos: None,
            baseline_offset: None,
            last_seen_note_mtime_nanos: None,
            last_reminded_at_nanos: None,
            prev_ctx: None,
            last_output_tokens: 0,
            spent_tokens: 0,
            urgent_state: UrgentCycleState::Armed,
        }
    }

    /// Estimates the upcoming prompt context size (`prev_ctx + last_output_tokens`),
    /// saturating on overflow and returning `None` until a non-zero context step is observed.
    pub fn estimated_next_ctx(&self) -> Option<u64> {
        self.prev_ctx
            .map(|ctx| ctx.saturating_add(self.last_output_tokens))
    }
}

const MAX_VERBATIM_KEY_LEN: usize = 80;
const MAX_SANITIZED_PREFIX_LEN: usize = 48;

const FNV1A_64_OFFSET_BASIS: u64 = 0xcbf2_9ce4_8422_2325;
const FNV1A_64_PRIME: u64 = 0x0100_0000_01b3;

fn fnv1a_64(bytes: &[u8]) -> u64 {
    let mut hash = FNV1A_64_OFFSET_BASIS;
    for &byte in bytes {
        hash ^= u64::from(byte);
        hash = hash.wrapping_mul(FNV1A_64_PRIME);
    }
    hash
}

fn is_safe_key_byte(byte: u8) -> bool {
    byte.is_ascii_alphanumeric() || byte == b'-' || byte == b'_'
}

fn is_safe_key_char(ch: char) -> bool {
    ch.is_ascii_alphanumeric() || ch == '-' || ch == '_'
}

fn is_windows_reserved_name(name: &str) -> bool {
    matches!(
        name.to_ascii_uppercase().as_str(),
        "CON"
            | "PRN"
            | "AUX"
            | "NUL"
            | "COM1"
            | "COM2"
            | "COM3"
            | "COM4"
            | "COM5"
            | "COM6"
            | "COM7"
            | "COM8"
            | "COM9"
            | "LPT1"
            | "LPT2"
            | "LPT3"
            | "LPT4"
            | "LPT5"
            | "LPT6"
            | "LPT7"
            | "LPT8"
            | "LPT9"
    )
}

fn is_blank_os_str(value: &OsStr) -> bool {
    if value.is_empty() {
        return true;
    }
    value.to_str().is_some_and(|s| s.trim().is_empty())
}

/// Produces a filesystem-safe, collision-resistant filename stem for a conversation.
///
/// Clean ASCII `[A-Za-z0-9_-]` IDs up to 80 bytes that are not Windows reserved device names
/// are kept verbatim. Unsafe, over-long, or reserved IDs are mapped to a bounded sanitized prefix
/// plus an FNV-1a 64-bit hex digest of the raw ID. When `conversation_id` is absent or blank,
/// falls back to hashing `transcript_path`.
pub fn sanitize_conversation_key(
    conversation_id: Option<&str>,
    transcript_path: Option<&str>,
) -> Option<String> {
    if let Some(id) = conversation_id
        && !id.trim().is_empty()
    {
        if id.len() <= MAX_VERBATIM_KEY_LEN
            && id.bytes().all(is_safe_key_byte)
            && !is_windows_reserved_name(id)
        {
            return Some(id.to_owned());
        }

        let sanitized: String = id
            .chars()
            .take(MAX_SANITIZED_PREFIX_LEN)
            .map(|ch| if is_safe_key_char(ch) { ch } else { '_' })
            .collect();
        let trimmed = sanitized.trim_matches('_');
        let prefix = if trimmed.is_empty() || is_windows_reserved_name(trimmed) {
            "conv"
        } else {
            trimmed
        };
        let hash = fnv1a_64(id.as_bytes());
        return Some(format!("{prefix}-{hash:016x}"));
    }

    if let Some(tp) = transcript_path
        && !tp.trim().is_empty()
    {
        let hash = fnv1a_64(tp.as_bytes());
        return Some(format!("transcript-{hash:016x}"));
    }

    None
}

/// Resolves the directory used to store per-conversation state files.
///
/// Precedence:
/// 1. Explicit `state_dir_override` (`--state-dir`) if non-blank.
/// 2. `plugin_data_env` (`$PLUGIN_DATA`) joined with `notes-reminder` if non-blank.
/// 3. `home_dir` joined with `.gemini/antigravity/plugin_data/rsy-linear/notes-reminder` if non-blank.
pub fn resolve_state_dir(
    state_dir_override: Option<&Path>,
    plugin_data_env: Option<&OsStr>,
    home_dir: Option<&Path>,
) -> Option<PathBuf> {
    if let Some(override_dir) = state_dir_override
        && !is_blank_os_str(override_dir.as_os_str())
    {
        return Some(override_dir.to_path_buf());
    }

    if let Some(plugin_data) = plugin_data_env
        && !is_blank_os_str(plugin_data)
    {
        return Some(PathBuf::from(plugin_data).join("notes-reminder"));
    }

    if let Some(home) = home_dir
        && !is_blank_os_str(home.as_os_str())
    {
        return Some(
            home.join(".gemini")
                .join("antigravity")
                .join("plugin_data")
                .join("rsy-linear")
                .join("notes-reminder"),
        );
    }

    None
}

/// Resolves the state directory from the process environment (`PLUGIN_DATA` and home directory).
pub fn default_state_dir(state_dir_override: Option<&Path>) -> Option<PathBuf> {
    let plugin_data = std::env::var_os("PLUGIN_DATA");
    let home = std::env::home_dir();
    resolve_state_dir(state_dir_override, plugin_data.as_deref(), home.as_deref())
}

/// Returns the `.cbor` state file path for a sanitized conversation key inside `state_dir`.
pub fn resolve_state_file_path(state_dir: &Path, conv_key: &str) -> PathBuf {
    state_dir.join(format!("{conv_key}.cbor"))
}

/// Loads a persisted `ConversationState` from CBOR.
///
/// Returns `None` if the file is missing, unreadable, contains corrupt CBOR, or has a
/// schema version other than [`STATE_VERSION`].
pub fn load_state(path: &Path) -> Option<ConversationState> {
    let file = File::open(path).ok()?;
    let reader = BufReader::new(file);
    let state: ConversationState = ciborium::from_reader(reader).ok()?;
    if state.version != STATE_VERSION {
        return None;
    }
    Some(state)
}

/// Atomically persists `state` as CBOR at `path` using a unique sibling temporary file
/// and a short retry loop on transient rename errors.
pub fn save_state_atomic(path: &Path, state: &ConversationState) -> anyhow::Result<()> {
    let parent = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    fs::create_dir_all(parent)
        .with_context(|| format!("failed to create state directory {}", parent.display()))?;

    let file_name = path
        .file_name()
        .map(|n| n.to_string_lossy())
        .filter(|n| !n.is_empty())
        .unwrap_or(Cow::Borrowed("state"));
    let pid = std::process::id();
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    let seq = TEMP_FILE_COUNTER.fetch_add(1, Ordering::Relaxed);
    let tmp_path = parent.join(format!(".{file_name}.{pid}.{nanos}.{seq}.tmp"));

    let file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&tmp_path)
        .with_context(|| format!("failed to create temp state file {}", tmp_path.display()))?;

    let write_result = (|| -> anyhow::Result<()> {
        let mut writer = BufWriter::new(file);
        ciborium::into_writer(state, &mut writer)
            .with_context(|| format!("failed to serialize state to {}", tmp_path.display()))?;
        writer
            .flush()
            .with_context(|| format!("failed to flush temp state file {}", tmp_path.display()))?;
        Ok(())
    })();

    if let Err(err) = write_result {
        let _ = fs::remove_file(&tmp_path);
        return Err(err);
    }

    const RETRY_BACKOFFS_MS: &[u64] = &[5, 10];
    let mut last_err = None;
    for attempt in 0..=RETRY_BACKOFFS_MS.len() {
        match fs::rename(&tmp_path, path) {
            Ok(()) => return Ok(()),
            Err(err) => {
                last_err = Some(err);
                if let Some(&backoff_ms) = RETRY_BACKOFFS_MS.get(attempt) {
                    thread::sleep(Duration::from_millis(backoff_ms));
                }
            }
        }
    }

    let _ = fs::remove_file(&tmp_path);
    let err = last_err.unwrap_or_else(|| io::Error::other("rename failed"));
    Err(err).with_context(|| {
        format!(
            "failed to rename temp state file {} to {}",
            tmp_path.display(),
            path.display()
        )
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn assert_safe_key(key: &str) {
        assert!(!key.is_empty());
        assert!(key.len() <= MAX_VERBATIM_KEY_LEN);
        assert!(key.bytes().all(is_safe_key_byte));
        assert!(!is_windows_reserved_name(key));
    }

    #[test]
    fn keeps_clean_ids_verbatim() {
        let uuid = "ddcdd67d-5a46-41e0-b81c-6c0eeaad8c0a";
        assert_eq!(
            sanitize_conversation_key(Some(uuid), None).as_deref(),
            Some(uuid)
        );

        let mixed = "conv_ABC_123-xyz";
        assert_eq!(
            sanitize_conversation_key(Some(mixed), None).as_deref(),
            Some(mixed)
        );

        let exact_80 = "a".repeat(80);
        assert_eq!(
            sanitize_conversation_key(Some(&exact_80), None).as_deref(),
            Some(exact_80.as_str())
        );
    }

    #[test]
    fn sanitizes_traversal_and_separates_colliding_unsafe_ids() {
        let slash = sanitize_conversation_key(Some("a/b"), None).unwrap();
        let underscore = sanitize_conversation_key(Some("a_b"), None).unwrap();
        assert_safe_key(&slash);
        assert_safe_key(&underscore);
        assert_eq!(underscore, "a_b");
        assert_ne!(slash, underscore);

        let posix_traversal = sanitize_conversation_key(Some("../x"), None).unwrap();
        let win_traversal = sanitize_conversation_key(Some("..\\foo"), None).unwrap();
        let dots_only = sanitize_conversation_key(Some(".."), None).unwrap();
        assert_safe_key(&posix_traversal);
        assert_safe_key(&win_traversal);
        assert_safe_key(&dots_only);
        assert!(dots_only.starts_with("conv-"));
        assert_ne!(posix_traversal, win_traversal);
    }

    #[test]
    fn handles_overlong_ids_without_collision() {
        let prefix = "a".repeat(80);
        let id1 = format!("{prefix}1");
        let id2 = format!("{prefix}2");

        let key1 = sanitize_conversation_key(Some(&id1), None).unwrap();
        let key2 = sanitize_conversation_key(Some(&id2), None).unwrap();
        assert_safe_key(&key1);
        assert_safe_key(&key2);
        assert_ne!(key1, key2);
    }

    #[test]
    fn avoids_windows_reserved_names_case_insensitively() {
        for reserved in ["CON", "con", "NUL", "PRN", "AUX", "COM1", "com9", "LPT1", "LPT9"] {
            let key = sanitize_conversation_key(Some(reserved), None).unwrap();
            assert_safe_key(&key);
            assert!(
                key.starts_with("conv-"),
                "expected reserved name {reserved:?} to use conv- prefix, got {key:?}"
            );
        }

        // Case variants of the same reserved name still remain distinct because raw bytes are hashed.
        let upper = sanitize_conversation_key(Some("CON"), None).unwrap();
        let lower = sanitize_conversation_key(Some("con"), None).unwrap();
        assert_ne!(upper, lower);
    }

    #[test]
    fn falls_back_to_transcript_path_when_conversation_id_missing_or_blank() {
        let tp = "/home/user/.gemini/transcript.jsonl";
        let from_none = sanitize_conversation_key(None, Some(tp)).unwrap();
        let from_empty = sanitize_conversation_key(Some(""), Some(tp)).unwrap();
        let from_spaces = sanitize_conversation_key(Some("   \t\n"), Some(tp)).unwrap();

        assert_safe_key(&from_none);
        assert!(from_none.starts_with("transcript-"));
        assert_eq!(from_none, from_empty);
        assert_eq!(from_none, from_spaces);

        let other = sanitize_conversation_key(None, Some("/other/transcript.jsonl")).unwrap();
        assert_ne!(from_none, other);

        assert_eq!(sanitize_conversation_key(None, None), None);
        assert_eq!(sanitize_conversation_key(Some("  "), Some("")), None);
        assert_eq!(sanitize_conversation_key(Some(""), Some("   ")), None);
    }

    #[test]
    fn resolves_state_dir_with_proper_precedence() {
        let override_dir = Path::new("/custom/state");
        let plugin_data = OsStr::new("/data/plugin");
        let home = Path::new("/home/tester");

        // 1. Explicit override wins over PLUGIN_DATA and home.
        assert_eq!(
            resolve_state_dir(Some(override_dir), Some(plugin_data), Some(home)),
            Some(override_dir.to_path_buf())
        );

        // 2. Non-empty PLUGIN_DATA wins over home.
        assert_eq!(
            resolve_state_dir(None, Some(plugin_data), Some(home)),
            Some(PathBuf::from("/data/plugin").join("notes-reminder"))
        );

        // 3. Empty or whitespace-only PLUGIN_DATA falls back cleanly to home (never CWD).
        let expected_home_fallback = home
            .join(".gemini")
            .join("antigravity")
            .join("plugin_data")
            .join("rsy-linear")
            .join("notes-reminder");
        assert_eq!(
            resolve_state_dir(None, Some(OsStr::new("")), Some(home)),
            Some(expected_home_fallback.clone())
        );
        assert_eq!(
            resolve_state_dir(None, Some(OsStr::new("   ")), Some(home)),
            Some(expected_home_fallback.clone())
        );
        assert_eq!(
            resolve_state_dir(Some(Path::new("")), None, Some(home)),
            Some(expected_home_fallback)
        );

        // 4. Missing home dir (with no override or PLUGIN_DATA) returns None.
        assert_eq!(resolve_state_dir(None, None, None), None);
        assert_eq!(resolve_state_dir(None, Some(OsStr::new("")), None), None);
    }

    #[test]
    fn builds_cbor_state_file_path() {
        let dir = Path::new("/data/plugin/notes-reminder");
        assert_eq!(
            resolve_state_file_path(dir, "conv-1234"),
            dir.join("conv-1234.cbor")
        );
    }

    #[test]
    fn sanitizes_unicode_ids_and_reserved_name_with_separator() {
        let uni_a = sanitize_conversation_key(Some("会话A"), None).unwrap();
        let uni_b = sanitize_conversation_key(Some("会话B"), None).unwrap();
        assert_safe_key(&uni_a);
        assert_safe_key(&uni_b);
        assert_ne!(uni_a, uni_b);

        let con_slash = sanitize_conversation_key(Some("CON/"), None).unwrap();
        assert_safe_key(&con_slash);
        assert!(
            con_slash.starts_with("conv-"),
            "expected CON/ to fall back to conv- prefix, got {con_slash:?}"
        );
    }

    #[test]
    fn cbor_round_trip_fresh_populated_and_overwrite_without_leftover_tmp() {
        let tmp = tempfile::TempDir::new().unwrap();
        let state_dir = tmp.path().join("nested").join("notes-reminder");
        let path = resolve_state_file_path(&state_dir, "conv-1");

        // Fresh state with all optional fields None.
        let fresh = ConversationState::fresh("conv-1", "/logs/transcript.jsonl");
        save_state_atomic(&path, &fresh).unwrap();
        assert_eq!(load_state(&path), Some(fresh));

        // Overwrite with fully populated state.
        let populated = ConversationState {
            version: STATE_VERSION,
            conversation_id: "conv-1".to_owned(),
            transcript_path: "/logs/transcript.jsonl".to_owned(),
            transcript_offset: 8_192,
            last_processed_ts_nanos: Some(1_700_000_010_000_000_000),
            baseline_ts_nanos: Some(1_700_000_005_000_000_000),
            baseline_offset: Some(4_096),
            last_seen_note_mtime_nanos: Some(1_700_000_005_000_000_000),
            last_reminded_at_nanos: Some(1_700_000_002_000_000_000),
            prev_ctx: Some(120_000),
            last_output_tokens: 1_250,
            spent_tokens: 18_500,
            urgent_state: UrgentCycleState::Active {
                baseline_note_mtime_nanos: Some(1_700_000_005_000_000_000),
            },
        };
        save_state_atomic(&path, &populated).unwrap();
        assert_eq!(load_state(&path), Some(populated));

        // Verify no leftover .tmp files remain in state_dir.
        let entries: Vec<_> = fs::read_dir(&state_dir)
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        assert_eq!(entries, vec!["conv-1.cbor".to_owned()]);
    }

    #[test]
    fn cbor_round_trips_all_urgent_cycle_state_variants_and_last_output_tokens() {
        let tmp = tempfile::TempDir::new().unwrap();
        let path = resolve_state_file_path(tmp.path(), "urgent-variants");

        let cases = [
            (UrgentCycleState::Armed, 0_u64),
            (
                UrgentCycleState::Active {
                    baseline_note_mtime_nanos: Some(1_700_000_005_000_000_000),
                },
                4_321_u64,
            ),
            (
                UrgentCycleState::Active {
                    baseline_note_mtime_nanos: None,
                },
                u64::MAX,
            ),
            (UrgentCycleState::Flushed, 987_u64),
        ];

        for (urgent_state, last_output_tokens) in cases {
            let mut state = ConversationState::fresh("urgent-variants", "/logs/t.jsonl");
            state.prev_ctx = Some(485_000);
            state.last_output_tokens = last_output_tokens;
            state.urgent_state = urgent_state;

            save_state_atomic(&path, &state).unwrap();
            let loaded = load_state(&path).unwrap();
            assert_eq!(loaded, state);
            assert_eq!(loaded.urgent_state, urgent_state);
            assert_eq!(loaded.last_output_tokens, last_output_tokens);
        }
    }

    #[test]
    fn estimated_next_ctx_handles_none_exact_sum_and_saturation() {
        let mut state = ConversationState::fresh("est", "/logs/t.jsonl");
        assert_eq!(state.estimated_next_ctx(), None);

        // Even with non-zero last_output_tokens, None prev_ctx yields None.
        state.last_output_tokens = 2_500;
        assert_eq!(state.estimated_next_ctx(), None);

        // Exact sum.
        state.prev_ctx = Some(488_000);
        state.last_output_tokens = 2_001;
        assert_eq!(state.estimated_next_ctx(), Some(490_001));

        // Zero output tokens.
        state.last_output_tokens = 0;
        assert_eq!(state.estimated_next_ctx(), Some(488_000));

        // Overflow saturates cleanly at u64::MAX.
        state.prev_ctx = Some(u64::MAX - 10);
        state.last_output_tokens = 50;
        assert_eq!(state.estimated_next_ctx(), Some(u64::MAX));

        state.prev_ctx = Some(u64::MAX);
        state.last_output_tokens = u64::MAX;
        assert_eq!(state.estimated_next_ctx(), Some(u64::MAX));
    }

    #[test]
    fn load_state_rejects_genuine_v1_cbor_without_v2_fields() {
        #[derive(Serialize)]
        struct ConversationStateV1 {
            version: u32,
            conversation_id: String,
            transcript_path: String,
            transcript_offset: u64,
            last_processed_ts_nanos: Option<i64>,
            baseline_ts_nanos: Option<i64>,
            baseline_offset: Option<u64>,
            last_seen_note_mtime_nanos: Option<i64>,
            last_reminded_at_nanos: Option<i64>,
            prev_ctx: Option<u64>,
            spent_tokens: u64,
        }

        let tmp = tempfile::TempDir::new().unwrap();
        let v1_path = resolve_state_file_path(tmp.path(), "legacy-v1");
        let legacy = ConversationStateV1 {
            version: 1,
            conversation_id: "legacy-v1".to_owned(),
            transcript_path: "/logs/transcript.jsonl".to_owned(),
            transcript_offset: 4_096,
            last_processed_ts_nanos: Some(1_700_000_010_000_000_000),
            baseline_ts_nanos: Some(1_700_000_005_000_000_000),
            baseline_offset: Some(2_048),
            last_seen_note_mtime_nanos: Some(1_700_000_005_000_000_000),
            last_reminded_at_nanos: Some(1_700_000_002_000_000_000),
            prev_ctx: Some(120_000),
            spent_tokens: 18_500,
        };

        let mut file = File::create(&v1_path).unwrap();
        ciborium::into_writer(&legacy, &mut file).unwrap();
        file.flush().unwrap();

        assert_eq!(load_state(&v1_path), None);
    }

    #[test]
    fn isolates_different_conversations_in_same_state_dir() {
        let tmp = tempfile::TempDir::new().unwrap();
        let key_a = sanitize_conversation_key(Some("conv-alpha"), None).unwrap();
        let key_b = sanitize_conversation_key(Some("conv-beta"), None).unwrap();
        let path_a = resolve_state_file_path(tmp.path(), &key_a);
        let path_b = resolve_state_file_path(tmp.path(), &key_b);

        let mut state_a = ConversationState::fresh("conv-alpha", "/a/transcript.jsonl");
        state_a.spent_tokens = 12_000;
        let mut state_b = ConversationState::fresh("conv-beta", "/b/transcript.jsonl");
        state_b.spent_tokens = 39_500;

        save_state_atomic(&path_a, &state_a).unwrap();
        save_state_atomic(&path_b, &state_b).unwrap();

        assert_eq!(load_state(&path_a), Some(state_a));
        assert_eq!(load_state(&path_b), Some(state_b));
    }

    #[test]
    fn load_state_handles_missing_corrupt_and_version_mismatch() {
        let tmp = tempfile::TempDir::new().unwrap();

        // Missing file -> None.
        let missing = resolve_state_file_path(tmp.path(), "missing");
        assert_eq!(load_state(&missing), None);

        // Corrupt/truncated bytes -> None.
        let corrupt = resolve_state_file_path(tmp.path(), "corrupt");
        fs::write(&corrupt, b"\xff\xfe\x00not valid cbor").unwrap();
        assert_eq!(load_state(&corrupt), None);

        // Empty file -> None.
        let empty = resolve_state_file_path(tmp.path(), "empty");
        fs::write(&empty, b"").unwrap();
        assert_eq!(load_state(&empty), None);

        // Version mismatch -> None.
        let wrong_version = resolve_state_file_path(tmp.path(), "wrong-version");
        let mut stale = ConversationState::fresh("wrong-version", "/logs/t.jsonl");
        stale.version = 999;
        save_state_atomic(&wrong_version, &stale).unwrap();
        assert_eq!(load_state(&wrong_version), None);
    }
}
