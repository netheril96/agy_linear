pub mod notes;
pub mod state;
pub mod transcript;

use std::io::Read;
use std::path::PathBuf;

use chrono::Utc;
use serde::{Deserialize, Serialize};

use self::state::ConversationState;

pub const DEFAULT_THRESHOLD: u64 = 40_000;
pub const REMINDER_MESSAGE: &str = "Reminder: re-read your system prompt instructions regarding *.notes.md notes and flush any unflushed findings if applicable.";

#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct HookInput {
    #[serde(default)]
    pub conversation_id: Option<String>,
    #[serde(default)]
    pub transcript_path: Option<String>,
    #[serde(default)]
    pub artifact_directory_path: Option<String>,
    #[serde(default)]
    pub invocation_num: u64,
    #[serde(default)]
    pub initial_num_steps: u64,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct HookOutput {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub inject_steps: Option<Vec<InjectStep>>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct InjectStep {
    pub system_message: SystemMessagePayload,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct SystemMessagePayload {
    pub system_message: String,
}

impl HookOutput {
    pub fn empty() -> Self {
        Self { inject_steps: None }
    }

    pub fn reminder() -> Self {
        Self {
            inject_steps: Some(vec![InjectStep {
                system_message: SystemMessagePayload {
                    system_message: REMINDER_MESSAGE.to_owned(),
                },
            }]),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Config {
    pub threshold: u64,
    pub state_dir_override: Option<PathBuf>,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            threshold: DEFAULT_THRESHOLD,
            state_dir_override: None,
        }
    }
}

fn expand_tilde(raw: &str) -> PathBuf {
    if raw == "~" {
        return std::env::home_dir().unwrap_or_else(|| PathBuf::from(raw));
    }
    if let Some(rest) = raw.strip_prefix("~/").or_else(|| raw.strip_prefix("~\\"))
        && let Some(home) = std::env::home_dir()
    {
        #[cfg(windows)]
        {
            let mut expanded = home;
            for segment in rest.split(['/', '\\']).filter(|s| !s.is_empty()) {
                expanded.push(segment);
            }
            return expanded;
        }
        #[cfg(not(windows))]
        {
            return home.join(rest);
        }
    }
    PathBuf::from(raw)
}

fn resolve_conversation_key(
    conversation_id: Option<&str>,
    expanded_transcript_path: &std::path::Path,
) -> Option<String> {
    let expanded = expanded_transcript_path.to_string_lossy();
    state::sanitize_conversation_key(conversation_id, Some(expanded.as_ref()))
}

/// Evaluates a `PreInvocation` hook payload against the transcript and `*.notes.md` files,
/// persisting updated per-conversation CBOR state when changed.
///
/// Fails open (returning [`HookOutput::empty`]) on missing inputs or I/O errors so a hook
/// failure never interrupts an agent turn.
pub fn evaluate_hook(input: &HookInput, config: &Config, now_nanos: i64) -> HookOutput {
    let Some(raw_transcript) = input
        .transcript_path
        .as_deref()
        .filter(|s| !s.trim().is_empty())
    else {
        return HookOutput::empty();
    };
    let transcript_path = expand_tilde(raw_transcript);

    let conv_key = resolve_conversation_key(input.conversation_id.as_deref(), &transcript_path);
    let state_file = conv_key.as_deref().and_then(|key| {
        state::default_state_dir(config.state_dir_override.as_deref())
            .map(|dir| state::resolve_state_file_path(&dir, key))
    });

    let loaded_state = state_file.as_deref().and_then(state::load_state);
    let mut working_state = loaded_state.clone().unwrap_or_else(|| {
        ConversationState::fresh(
            input.conversation_id.as_deref().unwrap_or_default(),
            transcript_path.to_string_lossy(),
        )
    });

    let latest_note_mtime = input
        .artifact_directory_path
        .as_deref()
        .filter(|s| !s.trim().is_empty())
        .map(expand_tilde)
        .and_then(|dir| notes::find_latest_note_mtime(&dir));

    let outcome = match transcript::advance_from_transcript(
        &mut working_state,
        &transcript_path,
        latest_note_mtime,
        now_nanos,
    ) {
        Ok(outcome) => outcome,
        Err(err) => {
            eprintln!("rsy-linear notes-reminder: failed to scan transcript: {err}");
            return HookOutput::empty();
        }
    };

    let output = if working_state.spent_tokens > config.threshold {
        let reminded_ts = [
            Some(now_nanos),
            working_state.last_processed_ts_nanos,
            working_state.last_reminded_at_nanos,
            working_state.baseline_ts_nanos,
        ]
        .into_iter()
        .flatten()
        .max()
        .unwrap_or(now_nanos);

        working_state.last_reminded_at_nanos = Some(reminded_ts);
        working_state.baseline_ts_nanos = Some(reminded_ts);
        working_state.baseline_offset =
            (!outcome.hit_partial_line).then_some(working_state.transcript_offset);
        working_state.spent_tokens = 0;
        HookOutput::reminder()
    } else {
        HookOutput::empty()
    };

    if let Some(path) = state_file.as_deref()
        && loaded_state.as_ref() != Some(&working_state)
        && let Err(err) = state::save_state_atomic(path, &working_state)
    {
        eprintln!("rsy-linear notes-reminder: failed to persist state: {err}");
    }

    output
}

/// Reads a JSON [`HookInput`] payload from `reader` and evaluates it using the current UTC clock.
///
/// Fails open on read errors, empty input, or malformed JSON.
pub fn run_from_reader<R: Read>(mut reader: R, config: &Config) -> HookOutput {
    let mut raw = Vec::new();
    if let Err(err) = reader.read_to_end(&mut raw) {
        eprintln!("rsy-linear notes-reminder: failed to read stdin: {err}");
        return HookOutput::empty();
    }

    let input: HookInput = match serde_json::from_slice(&raw) {
        Ok(parsed) => parsed,
        Err(err) => {
            eprintln!("rsy-linear notes-reminder: failed to parse hook input: {err}");
            return HookOutput::empty();
        }
    };

    let Some(now_nanos) = Utc::now().timestamp_nanos_opt() else {
        eprintln!("rsy-linear notes-reminder: system clock out of nanosecond range");
        return HookOutput::empty();
    };

    evaluate_hook(&input, config, now_nanos)
}

#[cfg(test)]
mod tests {
    use std::fs::{self, File, OpenOptions};
    use std::io::Write;
    use std::path::Path;
    use std::time::{Duration, UNIX_EPOCH};

    use chrono::DateTime;
    use tempfile::TempDir;

    use super::*;

    fn ts(rfc3339: &str) -> i64 {
        DateTime::parse_from_rfc3339(rfc3339)
            .unwrap()
            .timestamp_nanos_opt()
            .unwrap()
    }

    fn append_planner_step(
        path: &Path,
        created_at: &str,
        input_tokens: u64,
        cache_read_tokens: u64,
        output_tokens: u64,
    ) {
        let mut f = OpenOptions::new()
            .create(true)
            .append(true)
            .open(path)
            .unwrap();
        writeln!(
            f,
            r#"{{"type":"PLANNER_RESPONSE","created_at":"{created_at}","input_tokens":{input_tokens},"cache_read_tokens":{cache_read_tokens},"output_tokens":{output_tokens}}}"#
        )
        .unwrap();
    }

    fn write_note_with_mtime(path: &Path, rfc3339: &str) {
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).unwrap();
        }
        let mut f = File::create(path).unwrap();
        f.write_all(b"- finding\n").unwrap();
        let dt = DateTime::parse_from_rfc3339(rfc3339).unwrap();
        let secs = dt.timestamp() as u64;
        let subsec = dt.timestamp_subsec_nanos();
        f.set_modified(UNIX_EPOCH + Duration::new(secs, subsec))
            .unwrap();
    }

    fn make_input(conv_id: &str, transcript: &Path, artifact_dir: &Path) -> HookInput {
        HookInput {
            conversation_id: Some(conv_id.to_owned()),
            transcript_path: Some(transcript.to_string_lossy().into_owned()),
            artifact_directory_path: Some(artifact_dir.to_string_lossy().into_owned()),
            invocation_num: 1,
            initial_num_steps: 0,
        }
    }

    #[test]
    fn hook_output_serializes_strict_pre_invocation_schema() {
        assert_eq!(serde_json::to_string(&HookOutput::empty()).unwrap(), "{}");

        let reminder_json = serde_json::to_string(&HookOutput::reminder()).unwrap();
        let expected = format!(
            r#"{{"injectSteps":[{{"systemMessage":{{"systemMessage":"{REMINDER_MESSAGE}"}}}}]}}"#
        );
        assert_eq!(reminder_json, expected);
        assert!(REMINDER_MESSAGE.ends_with("if applicable."));
    }

    #[test]
    fn exact_threshold_boundary_40000_does_not_trigger_40001_triggers() {
        let tmp = TempDir::new().unwrap();
        let state_dir = tmp.path().join("state");
        let artifacts = tmp.path().join("artifacts");
        fs::create_dir_all(&artifacts).unwrap();
        let transcript = tmp.path().join("transcript.jsonl");

        // Step 0 anchors at 20k with output 0 -> spent = 0.
        // Step 1 grows by 39_500 + output 500 -> spent = 40_000 (exact boundary: must NOT trigger).
        append_planner_step(&transcript, "2026-12-12T10:00:01Z", 20_000, 0, 0);
        append_planner_step(&transcript, "2026-12-12T10:00:05Z", 39_500, 20_000, 500);

        let config = Config {
            threshold: DEFAULT_THRESHOLD,
            state_dir_override: Some(state_dir.clone()),
        };
        let input = make_input("boundary-conv", &transcript, &artifacts);

        let out1 = evaluate_hook(&input, &config, ts("2026-12-12T10:00:06Z"));
        assert_eq!(out1, HookOutput::empty());

        // Step 2 adds 1 output token -> spent = 40_001 (must trigger).
        append_planner_step(&transcript, "2026-12-12T10:00:10Z", 0, 59_500, 1);
        let out2 = evaluate_hook(&input, &config, ts("2026-12-12T10:00:11Z"));
        assert_eq!(out2, HookOutput::reminder());
    }

    #[test]
    fn debouncing_lifecycle_and_note_update_reset() {
        let tmp = TempDir::new().unwrap();
        let state_dir = tmp.path().join("state");
        let artifacts = tmp.path().join("artifacts");
        fs::create_dir_all(&artifacts).unwrap();
        let transcript = tmp.path().join("transcript.jsonl");

        let config = Config {
            threshold: DEFAULT_THRESHOLD,
            state_dir_override: Some(state_dir.clone()),
        };
        let input = make_input("lifecycle-conv", &transcript, &artifacts);

        // Exceed 40k -> first reminder fires and persists CBOR.
        append_planner_step(&transcript, "2026-12-12T10:00:01Z", 20_000, 0, 500);
        append_planner_step(&transcript, "2026-12-12T10:00:10Z", 41_000, 20_000, 500);
        assert_eq!(
            evaluate_hook(&input, &config, ts("2026-12-12T10:00:11Z")),
            HookOutput::reminder()
        );
        let cbor_path = state::resolve_state_file_path(&state_dir, "lifecycle-conv");
        assert!(cbor_path.is_file());

        // Immediate next call without new steps returns {}.
        assert_eq!(
            evaluate_hook(&input, &config, ts("2026-12-12T10:00:12Z")),
            HookOutput::empty()
        );

        // Spend another 42k -> second reminder fires.
        append_planner_step(&transcript, "2026-12-12T10:00:20Z", 41_500, 61_000, 500);
        assert_eq!(
            evaluate_hook(&input, &config, ts("2026-12-12T10:00:21Z")),
            HookOutput::reminder()
        );

        // Spend 30k (under threshold), then flush a *.notes.md file -> resets counter to 0.
        append_planner_step(&transcript, "2026-12-12T10:00:30Z", 29_500, 102_500, 500);
        assert_eq!(
            evaluate_hook(&input, &config, ts("2026-12-12T10:00:31Z")),
            HookOutput::empty()
        );

        write_note_with_mtime(&artifacts.join("review.notes.md"), "2026-12-12T10:00:35Z");
        assert_eq!(
            evaluate_hook(&input, &config, ts("2026-12-12T10:00:36Z")),
            HookOutput::empty()
        );

        // Another 25k after note update stays under 40k (would have been 55k without note reset).
        append_planner_step(&transcript, "2026-12-12T10:00:40Z", 24_500, 132_000, 500);
        assert_eq!(
            evaluate_hook(&input, &config, ts("2026-12-12T10:00:41Z")),
            HookOutput::empty()
        );

        let persisted = state::load_state(&cbor_path).unwrap();
        assert_eq!(persisted.spent_tokens, 25_000);
    }

    #[test]
    fn same_second_reminder_retains_subsequent_same_second_tokens() {
        let tmp = TempDir::new().unwrap();
        let state_dir = tmp.path().join("state");
        let artifacts = tmp.path().join("artifacts");
        fs::create_dir_all(&artifacts).unwrap();
        let transcript = tmp.path().join("transcript.jsonl");

        let config = Config {
            threshold: DEFAULT_THRESHOLD,
            state_dir_override: Some(state_dir.clone()),
        };
        let input = make_input("same-sec-reminder", &transcript, &artifacts);

        append_planner_step(&transcript, "2026-12-12T10:00:01Z", 20_000, 0, 500);
        append_planner_step(&transcript, "2026-12-12T10:00:05Z", 45_000, 20_000, 500);
        assert_eq!(
            evaluate_hook(&input, &config, ts("2026-12-12T10:00:05.500Z")),
            HookOutput::reminder()
        );

        // Next PLANNER_RESPONSE stamped in the exact same second ("10:00:05Z") adding 32k tokens.
        append_planner_step(&transcript, "2026-12-12T10:00:05Z", 31_000, 65_000, 1_000);
        assert_eq!(
            evaluate_hook(&input, &config, ts("2026-12-12T10:00:05.800Z")),
            HookOutput::empty()
        );

        let cbor_path = state::resolve_state_file_path(&state_dir, "same-sec-reminder");
        let persisted = state::load_state(&cbor_path).unwrap();
        assert_eq!(persisted.spent_tokens, 32_000);

        // Adding 10k more pushes total to 42k -> triggers reminder (would be only 10k if 32k were lost).
        append_planner_step(&transcript, "2026-12-12T10:00:06Z", 9_500, 96_000, 500);
        assert_eq!(
            evaluate_hook(&input, &config, ts("2026-12-12T10:00:06.200Z")),
            HookOutput::reminder()
        );
    }

    #[test]
    fn same_second_note_write_retains_subsequent_same_second_tokens() {
        let tmp = TempDir::new().unwrap();
        let state_dir = tmp.path().join("state");
        let artifacts = tmp.path().join("artifacts");
        fs::create_dir_all(&artifacts).unwrap();
        let transcript = tmp.path().join("transcript.jsonl");

        let config = Config {
            threshold: DEFAULT_THRESHOLD,
            state_dir_override: Some(state_dir.clone()),
        };
        let input = make_input("same-sec-note", &transcript, &artifacts);

        append_planner_step(&transcript, "2026-12-12T10:00:05Z", 50_000, 0, 500);
        assert_eq!(
            evaluate_hook(&input, &config, ts("2026-12-12T10:00:05.100Z")),
            HookOutput::empty()
        );

        // Write a.notes.md at 10:00:05.300Z; warm hook run resets spent_tokens to 0.
        write_note_with_mtime(&artifacts.join("a.notes.md"), "2026-12-12T10:00:05.300Z");
        assert_eq!(
            evaluate_hook(&input, &config, ts("2026-12-12T10:00:05.400Z")),
            HookOutput::empty()
        );

        // Step 2 appended at "10:00:05Z" (+25k tokens) MUST be counted via baseline_offset.
        append_planner_step(&transcript, "2026-12-12T10:00:05Z", 24_000, 50_000, 1_000);
        assert_eq!(
            evaluate_hook(&input, &config, ts("2026-12-12T10:00:05.900Z")),
            HookOutput::empty()
        );

        let cbor_path = state::resolve_state_file_path(&state_dir, "same-sec-note");
        let persisted = state::load_state(&cbor_path).unwrap();
        assert_eq!(persisted.spent_tokens, 25_000);
    }

    #[test]
    fn clock_skew_clamps_reminded_ts_and_prevents_duplicate_reminders() {
        let tmp = TempDir::new().unwrap();
        let state_dir = tmp.path().join("state");
        let artifacts = tmp.path().join("artifacts");
        fs::create_dir_all(&artifacts).unwrap();
        let transcript = tmp.path().join("transcript.jsonl");

        let config = Config {
            threshold: DEFAULT_THRESHOLD,
            state_dir_override: Some(state_dir.clone()),
        };
        let input = make_input("clock-skew", &transcript, &artifacts);

        append_planner_step(&transcript, "2026-12-12T10:00:01Z", 20_000, 0, 500);
        append_planner_step(&transcript, "2026-12-12T10:00:20Z", 45_000, 20_000, 500);

        // System clock lags behind transcript timestamps (10:00:10Z < 10:00:20Z).
        assert_eq!(
            evaluate_hook(&input, &config, ts("2026-12-12T10:00:10Z")),
            HookOutput::reminder()
        );

        let cbor_path = state::resolve_state_file_path(&state_dir, "clock-skew");
        let persisted = state::load_state(&cbor_path).unwrap();
        assert_eq!(
            persisted.last_reminded_at_nanos,
            Some(ts("2026-12-12T10:00:20Z"))
        );

        // Next incremental run under skewed clock must NOT duplicate the reminder.
        assert_eq!(
            evaluate_hook(&input, &config, ts("2026-12-12T10:00:11Z")),
            HookOutput::empty()
        );

        // Even a forced full rescan (preserving last_reminded_at_nanos, e.g. transcript path change
        // or rewound offset) must NOT duplicate the reminder.
        let mut forced_rescan_state = persisted;
        forced_rescan_state.transcript_offset = u64::MAX; // forces file_len < transcript_offset rescan
        state::save_state_atomic(&cbor_path, &forced_rescan_state).unwrap();

        assert_eq!(
            evaluate_hook(&input, &config, ts("2026-12-12T10:00:12Z")),
            HookOutput::empty()
        );
    }

    #[test]
    fn dirty_check_skips_rewriting_cbor_when_state_unchanged() {
        let tmp = TempDir::new().unwrap();
        let state_dir = tmp.path().join("state");
        let artifacts = tmp.path().join("artifacts");
        fs::create_dir_all(&artifacts).unwrap();
        let transcript = tmp.path().join("transcript.jsonl");

        append_planner_step(&transcript, "2026-12-12T10:00:01Z", 20_000, 0, 500);

        let config = Config {
            threshold: DEFAULT_THRESHOLD,
            state_dir_override: Some(state_dir.clone()),
        };
        let input = make_input("dirty-check", &transcript, &artifacts);

        assert_eq!(
            evaluate_hook(&input, &config, ts("2026-12-12T10:00:02Z")),
            HookOutput::empty()
        );

        let cbor_path = state::resolve_state_file_path(&state_dir, "dirty-check");
        let old_mtime = UNIX_EPOCH + Duration::from_secs(1_600_000_000);
        OpenOptions::new()
            .write(true)
            .open(&cbor_path)
            .unwrap()
            .set_modified(old_mtime)
            .unwrap();

        // Second identical invocation with no new transcript bytes or notes must skip saving.
        assert_eq!(
            evaluate_hook(&input, &config, ts("2026-12-12T10:00:03Z")),
            HookOutput::empty()
        );
        let after_mtime = fs::metadata(&cbor_path).unwrap().modified().unwrap();
        assert_eq!(after_mtime, old_mtime);
    }

    #[test]
    fn fails_open_on_missing_paths_extra_fields_and_invalid_json() {
        let tmp = TempDir::new().unwrap();
        let state_dir = tmp.path().join("state");
        let config = Config {
            threshold: DEFAULT_THRESHOLD,
            state_dir_override: Some(state_dir),
        };

        // Missing transcript file -> {}.
        let missing_input = HookInput {
            conversation_id: Some("missing-t".to_owned()),
            transcript_path: Some(tmp.path().join("nonexistent.jsonl").to_string_lossy().into()),
            artifact_directory_path: Some(tmp.path().join("no-artifacts").to_string_lossy().into()),
            invocation_num: 1,
            initial_num_steps: 0,
        };
        assert_eq!(
            evaluate_hook(&missing_input, &config, ts("2026-12-12T10:00:00Z")),
            HookOutput::empty()
        );

        // Valid transcript with missing artifact dir and extra unknown JSON fields works cleanly.
        let transcript = tmp.path().join("valid.jsonl");
        append_planner_step(&transcript, "2026-12-12T10:00:01Z", 20_000, 0, 500);
        append_planner_step(&transcript, "2026-12-12T10:00:05Z", 45_000, 20_000, 500);
        let payload = serde_json::json!({
            "conversationId": "extra-fields",
            "transcriptPath": transcript.to_string_lossy(),
            "artifactDirectoryPath": tmp.path().join("absent-artifacts").to_string_lossy(),
            "invocationNum": 3,
            "initialNumSteps": 2,
            "unknownFutureField": { "nested": true }
        });
        let payload_bytes = serde_json::to_vec(&payload).unwrap();
        assert_eq!(
            run_from_reader(payload_bytes.as_slice(), &config),
            HookOutput::reminder()
        );

        // Empty and malformed JSON payloads fail open with {}.
        assert_eq!(run_from_reader(&b""[..], &config), HookOutput::empty());
        assert_eq!(
            run_from_reader(&b"{not valid json"[..], &config),
            HookOutput::empty()
        );
    }

    #[test]
    fn backward_clock_jump_across_two_reminders_keeps_reminded_ts_monotonic() {
        use std::io::{Seek, SeekFrom};

        let tmp = TempDir::new().unwrap();
        let state_dir = tmp.path().join("state");
        let artifacts = tmp.path().join("artifacts");
        fs::create_dir_all(&artifacts).unwrap();
        let transcript = tmp.path().join("transcript.jsonl");

        let config = Config {
            threshold: DEFAULT_THRESHOLD,
            state_dir_override: Some(state_dir.clone()),
        };
        let input = make_input("monotonic-clock", &transcript, &artifacts);

        // Reminder 1 fires at 10:05:00Z (ahead of step timestamps).
        append_planner_step(&transcript, "2026-12-12T10:00:01Z", 20_000, 0, 500);
        append_planner_step(&transcript, "2026-12-12T10:00:10Z", 45_000, 20_000, 500);
        let first_now = ts("2026-12-12T10:05:00Z");
        assert_eq!(
            evaluate_hook(&input, &config, first_now),
            HookOutput::reminder()
        );

        // Wall clock jumps backward to 10:01:00Z while a new >40k step arrives (counted via baseline_offset).
        append_planner_step(&transcript, "2026-12-12T10:01:00Z", 45_000, 65_000, 500);
        let jumped_back_now = ts("2026-12-12T10:01:00Z");
        assert_eq!(
            evaluate_hook(&input, &config, jumped_back_now),
            HookOutput::reminder()
        );

        // last_reminded_at_nanos and baseline_ts_nanos must remain clamped >= first_now (10:05:00Z).
        let cbor_path = state::resolve_state_file_path(&state_dir, "monotonic-clock");
        let persisted = state::load_state(&cbor_path).unwrap();
        assert_eq!(persisted.last_reminded_at_nanos, Some(first_now));
        assert_eq!(persisted.baseline_ts_nanos, Some(first_now));
        let offset_after_r2 = persisted.transcript_offset as usize;

        // Corrupt bytes before offset_after_r2 to prove next run stays on fast path (no spurious rescan).
        let mut f = OpenOptions::new().write(true).open(&transcript).unwrap();
        f.seek(SeekFrom::Start(0)).unwrap();
        f.write_all(&vec![b'X'; offset_after_r2]).unwrap();
        drop(f);

        assert_eq!(
            evaluate_hook(&input, &config, ts("2026-12-12T10:01:05Z")),
            HookOutput::empty()
        );
    }

    #[test]
    fn reminder_firing_with_in_flight_partial_line_defers_baseline_offset() {
        let tmp = TempDir::new().unwrap();
        let state_dir = tmp.path().join("state");
        let artifacts = tmp.path().join("artifacts");
        fs::create_dir_all(&artifacts).unwrap();
        let transcript = tmp.path().join("transcript.jsonl");

        let config = Config {
            threshold: DEFAULT_THRESHOLD,
            state_dir_override: Some(state_dir.clone()),
        };
        let input = make_input("partial-reminder", &transcript, &artifacts);

        // Steps 0 & 1 exceed threshold (> 40k).
        append_planner_step(&transcript, "2026-12-12T10:00:01Z", 20_000, 0, 500);
        append_planner_step(&transcript, "2026-12-12T10:00:05Z", 45_000, 20_000, 500);

        // Step 2 is in flight (no trailing '\n') with a pre-reminder timestamp (10:00:08Z).
        {
            let mut f = OpenOptions::new().append(true).open(&transcript).unwrap();
            write!(
                f,
                r#"{{"type":"PLANNER_RESPONSE","created_at":"2026-12-12T10:00:08Z","input_tokens":15000,"cache_read_tokens":65000,"output_tokens":400}}"#
            )
            .unwrap();
        }

        // Reminder fires at 10:00:10Z while partial line is held back -> baseline_offset must be None.
        assert_eq!(
            evaluate_hook(&input, &config, ts("2026-12-12T10:00:10Z")),
            HookOutput::reminder()
        );
        let cbor_path = state::resolve_state_file_path(&state_dir, "partial-reminder");
        let persisted = state::load_state(&cbor_path).unwrap();
        assert_eq!(persisted.baseline_offset, None);
        assert_eq!(
            persisted.last_reminded_at_nanos,
            Some(ts("2026-12-12T10:00:10Z"))
        );

        // Once '\n' arrives, Step 2 (10:00:08Z <= 10:00:10Z) is evaluated by timestamp as pre-baseline,
        // updating prev_ctx to 80k without adding to spent_tokens (matching full rescan).
        {
            let mut f = OpenOptions::new().append(true).open(&transcript).unwrap();
            f.write_all(b"\n").unwrap();
        }
        assert_eq!(
            evaluate_hook(&input, &config, ts("2026-12-12T10:00:11Z")),
            HookOutput::empty()
        );
        let after_partial = state::load_state(&cbor_path).unwrap();
        assert_eq!(after_partial.prev_ctx, Some(80_000));
        assert_eq!(after_partial.spent_tokens, 0);

        // Subsequent post-reminder Step 3 (10:00:12Z) counts cleanly from prev_ctx = 80k.
        append_planner_step(&transcript, "2026-12-12T10:00:12Z", 10_000, 80_000, 500);
        assert_eq!(
            evaluate_hook(&input, &config, ts("2026-12-12T10:00:13Z")),
            HookOutput::empty()
        );
        let after_step3 = state::load_state(&cbor_path).unwrap();
        assert_eq!(after_step3.spent_tokens, 10_500);
    }

    #[test]
    fn fallback_conversation_key_uses_expanded_transcript_path() {
        let Some(home) = std::env::home_dir() else {
            return;
        };
        let tilde_slash = expand_tilde("~/.gemini/test/transcript.jsonl");
        let absolute = home.join(".gemini").join("test").join("transcript.jsonl");

        let key_from_tilde = resolve_conversation_key(None, &tilde_slash);
        let key_from_abs = resolve_conversation_key(None, &absolute);
        assert!(key_from_tilde.is_some());
        assert_eq!(key_from_tilde, key_from_abs);

        #[cfg(windows)]
        {
            let tilde_backslash = expand_tilde("~\\.gemini\\test\\transcript.jsonl");
            assert_eq!(
                resolve_conversation_key(None, &tilde_backslash),
                key_from_abs
            );
        }
    }
}
