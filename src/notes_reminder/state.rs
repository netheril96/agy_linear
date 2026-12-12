use std::ffi::OsStr;
use std::path::{Path, PathBuf};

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
}
