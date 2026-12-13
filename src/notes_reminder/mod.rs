pub mod notes;
pub mod state;
pub mod transcript;

use std::io::Read;
use std::num::NonZeroU64;
use std::path::PathBuf;

use chrono::Utc;
use serde::{Deserialize, Serialize};

use self::state::{ConversationState, UrgentCycleState};

pub const DEFAULT_THRESHOLD: u64 = 40_000;
pub const DEFAULT_URGENT_INTERVAL: NonZeroU64 = NonZeroU64::new(5_000).unwrap();
pub const REMINDER_MESSAGE: &str = "Reminder: re-read your system prompt instructions regarding *.notes.md and flush any unflushed findings if applicable.";
pub const URGENT_REMINDER_MESSAGE: &str = "URGENT: Context is approaching the compaction limit. Re-read your system prompt regarding *.notes.md and flush any unflushed findings immediately before compaction occurs.";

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

    pub fn urgent_reminder() -> Self {
        Self {
            inject_steps: Some(vec![InjectStep {
                system_message: SystemMessagePayload {
                    system_message: URGENT_REMINDER_MESSAGE.to_owned(),
                },
            }]),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct UrgentPolicy {
    pub ctx_limit: NonZeroU64,
    pub interval: NonZeroU64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Config {
    pub threshold: u64,
    pub urgent: Option<UrgentPolicy>,
    pub state_dir_override: Option<PathBuf>,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            threshold: DEFAULT_THRESHOLD,
            urgent: None,
            state_dir_override: None,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReminderKind {
    None,
    Regular,
    Urgent,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ReminderDecisionInput {
    pub estimated_next_ctx: Option<u64>,
    pub spent_tokens: u64,
    pub last_processed_ts_nanos: Option<i64>,
    pub latest_note_mtime_nanos: Option<i64>,
    pub current_urgent_state: UrgentCycleState,
    pub transcript_reset: bool,
    pub regular_threshold: u64,
    pub urgent_policy: Option<UrgentPolicy>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ReminderOutcome {
    pub kind: ReminderKind,
    pub next_urgent_state: UrgentCycleState,
}

fn regular_kind(spent_tokens: u64, regular_threshold: u64) -> ReminderKind {
    if spent_tokens > regular_threshold {
        ReminderKind::Regular
    } else {
        ReminderKind::None
    }
}

/// Pure decision engine for regular and urgent near-compaction reminders.
pub fn decide_reminder(input: &ReminderDecisionInput) -> ReminderOutcome {
    let Some(policy) = input.urgent_policy else {
        return ReminderOutcome {
            kind: regular_kind(input.spent_tokens, input.regular_threshold),
            next_urgent_state: input.current_urgent_state,
        };
    };

    let base_state = if input.transcript_reset {
        UrgentCycleState::Armed
    } else {
        input.current_urgent_state
    };

    let above_urgent_ctx = input
        .estimated_next_ctx
        .is_some_and(|ctx| ctx > policy.ctx_limit.get());
    if !above_urgent_ctx {
        return ReminderOutcome {
            kind: regular_kind(input.spent_tokens, input.regular_threshold),
            next_urgent_state: UrgentCycleState::Armed,
        };
    }

    match base_state {
        UrgentCycleState::Armed => {
            let fresh_note_flush = input.latest_note_mtime_nanos.is_some_and(|mtime| {
                input
                    .last_processed_ts_nanos
                    .is_some_and(|last| mtime >= last)
            }) && input.spent_tokens == 0;

            if fresh_note_flush {
                ReminderOutcome {
                    kind: ReminderKind::None,
                    next_urgent_state: UrgentCycleState::Flushed,
                }
            } else {
                ReminderOutcome {
                    kind: ReminderKind::Urgent,
                    next_urgent_state: UrgentCycleState::Active {
                        baseline_note_mtime_nanos: input.latest_note_mtime_nanos,
                    },
                }
            }
        }
        UrgentCycleState::Active {
            baseline_note_mtime_nanos,
        } => {
            if input.latest_note_mtime_nanos > baseline_note_mtime_nanos {
                ReminderOutcome {
                    kind: ReminderKind::None,
                    next_urgent_state: UrgentCycleState::Flushed,
                }
            } else {
                let next_baseline = baseline_note_mtime_nanos.min(input.latest_note_mtime_nanos);
                let kind = if input.spent_tokens > policy.interval.get() {
                    ReminderKind::Urgent
                } else {
                    ReminderKind::None
                };
                ReminderOutcome {
                    kind,
                    next_urgent_state: UrgentCycleState::Active {
                        baseline_note_mtime_nanos: next_baseline,
                    },
                }
            }
        }
        UrgentCycleState::Flushed => ReminderOutcome {
            kind: regular_kind(input.spent_tokens, input.regular_threshold),
            next_urgent_state: UrgentCycleState::Flushed,
        },
    }
}

fn record_reminder_fired(state: &mut ConversationState, now_nanos: i64, hit_partial_line: bool) {
    let reminded_ts = [
        Some(now_nanos),
        state.last_processed_ts_nanos,
        state.last_reminded_at_nanos,
        state.baseline_ts_nanos,
    ]
    .into_iter()
    .flatten()
    .max()
    .unwrap_or(now_nanos);

    state.last_reminded_at_nanos = Some(reminded_ts);
    state.baseline_ts_nanos = Some(reminded_ts);
    state.baseline_offset = (!hit_partial_line).then_some(state.transcript_offset);
    state.spent_tokens = 0;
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

    let decision = decide_reminder(&ReminderDecisionInput {
        estimated_next_ctx: working_state.estimated_next_ctx(),
        spent_tokens: working_state.spent_tokens,
        last_processed_ts_nanos: working_state.last_processed_ts_nanos,
        latest_note_mtime_nanos: latest_note_mtime,
        current_urgent_state: working_state.urgent_state,
        transcript_reset: outcome.transcript_reset,
        regular_threshold: config.threshold,
        urgent_policy: config.urgent,
    });

    working_state.urgent_state = decision.next_urgent_state;

    let output = match decision.kind {
        ReminderKind::None => HookOutput::empty(),
        ReminderKind::Regular => {
            record_reminder_fired(&mut working_state, now_nanos, outcome.hit_partial_line);
            HookOutput::reminder()
        }
        ReminderKind::Urgent => {
            record_reminder_fired(&mut working_state, now_nanos, outcome.hit_partial_line);
            HookOutput::urgent_reminder()
        }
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
        assert!(!REMINDER_MESSAGE.contains("*.notes.md notes"));

        let urgent_json = serde_json::to_string(&HookOutput::urgent_reminder()).unwrap();
        let expected_urgent = format!(
            r#"{{"injectSteps":[{{"systemMessage":{{"systemMessage":"{URGENT_REMINDER_MESSAGE}"}}}}]}}"#
        );
        assert_eq!(urgent_json, expected_urgent);
        assert!(URGENT_REMINDER_MESSAGE.starts_with("URGENT:"));
        assert!(!URGENT_REMINDER_MESSAGE.contains("*.notes.md notes"));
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
            urgent: None,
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
            urgent: None,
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
            urgent: None,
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
            urgent: None,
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
            urgent: None,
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
            urgent: None,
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
            urgent: None,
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
            urgent: None,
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
            urgent: None,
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

    fn urgent_policy(ctx_limit: u64, interval: u64) -> UrgentPolicy {
        UrgentPolicy {
            ctx_limit: NonZeroU64::new(ctx_limit).unwrap(),
            interval: NonZeroU64::new(interval).unwrap(),
        }
    }

    fn urgent_config(state_dir: &Path, threshold: u64, ctx_limit: u64, interval: u64) -> Config {
        Config {
            threshold,
            urgent: Some(urgent_policy(ctx_limit, interval)),
            state_dir_override: Some(state_dir.to_path_buf()),
        }
    }

    fn base_decision_input(urgent: Option<UrgentPolicy>) -> ReminderDecisionInput {
        ReminderDecisionInput {
            estimated_next_ctx: Some(490_001),
            spent_tokens: 0,
            last_processed_ts_nanos: Some(1_000),
            latest_note_mtime_nanos: None,
            current_urgent_state: UrgentCycleState::Armed,
            transcript_reset: false,
            regular_threshold: DEFAULT_THRESHOLD,
            urgent_policy: urgent,
        }
    }

    #[test]
    fn decide_reminder_disabled_policy_preserves_urgent_state_and_evaluates_regular() {
        for state in [
            UrgentCycleState::Armed,
            UrgentCycleState::Active {
                baseline_note_mtime_nanos: Some(500),
            },
            UrgentCycleState::Flushed,
        ] {
            let mut at_boundary = base_decision_input(None);
            at_boundary.current_urgent_state = state;
            at_boundary.spent_tokens = DEFAULT_THRESHOLD;
            at_boundary.transcript_reset = true;
            assert_eq!(
                decide_reminder(&at_boundary),
                ReminderOutcome {
                    kind: ReminderKind::None,
                    next_urgent_state: state,
                }
            );

            let mut over_boundary = at_boundary;
            over_boundary.spent_tokens = DEFAULT_THRESHOLD + 1;
            assert_eq!(
                decide_reminder(&over_boundary),
                ReminderOutcome {
                    kind: ReminderKind::Regular,
                    next_urgent_state: state,
                }
            );
        }
    }

    #[test]
    fn decide_reminder_below_limit_or_none_ctx_rearms_and_evaluates_regular() {
        let policy = Some(urgent_policy(490_000, DEFAULT_URGENT_INTERVAL.get()));

        for initial_state in [
            UrgentCycleState::Armed,
            UrgentCycleState::Active {
                baseline_note_mtime_nanos: Some(500),
            },
            UrgentCycleState::Flushed,
        ] {
            for ctx in [None, Some(0), Some(490_000)] {
                let mut under_regular = base_decision_input(policy);
                under_regular.estimated_next_ctx = ctx;
                under_regular.current_urgent_state = initial_state;
                under_regular.spent_tokens = DEFAULT_THRESHOLD;
                assert_eq!(
                    decide_reminder(&under_regular),
                    ReminderOutcome {
                        kind: ReminderKind::None,
                        next_urgent_state: UrgentCycleState::Armed,
                    }
                );

                let mut over_regular = under_regular;
                over_regular.spent_tokens = DEFAULT_THRESHOLD + 1;
                assert_eq!(
                    decide_reminder(&over_regular),
                    ReminderOutcome {
                        kind: ReminderKind::Regular,
                        next_urgent_state: UrgentCycleState::Armed,
                    }
                );
            }
        }
    }

    #[test]
    fn decide_reminder_armed_above_limit_fires_urgent_or_transitions_to_flushed_on_fresh_note() {
        let policy = Some(urgent_policy(490_000, DEFAULT_URGENT_INTERVAL.get()));

        // No note -> Urgent, Active { baseline: None }.
        let no_note = base_decision_input(policy);
        assert_eq!(
            decide_reminder(&no_note),
            ReminderOutcome {
                kind: ReminderKind::Urgent,
                next_urgent_state: UrgentCycleState::Active {
                    baseline_note_mtime_nanos: None,
                },
            }
        );

        // Stale note (mtime < last_processed) with spent == 0 -> Urgent, captures stale baseline.
        let mut stale_note = base_decision_input(policy);
        stale_note.latest_note_mtime_nanos = Some(999);
        assert_eq!(
            decide_reminder(&stale_note),
            ReminderOutcome {
                kind: ReminderKind::Urgent,
                next_urgent_state: UrgentCycleState::Active {
                    baseline_note_mtime_nanos: Some(999),
                },
            }
        );

        // Fresh note (mtime == last_processed or mtime > last_processed) with spent == 0 -> Flushed.
        for fresh_mtime in [1_000, 1_001] {
            let mut fresh = base_decision_input(policy);
            fresh.latest_note_mtime_nanos = Some(fresh_mtime);
            fresh.spent_tokens = 0;
            assert_eq!(
                decide_reminder(&fresh),
                ReminderOutcome {
                    kind: ReminderKind::None,
                    next_urgent_state: UrgentCycleState::Flushed,
                }
            );
        }

        // Fresh note mtime, but spent_tokens > 0 (e.g., same-second step after note) -> Urgent.
        let mut fresh_with_spend = base_decision_input(policy);
        fresh_with_spend.latest_note_mtime_nanos = Some(1_000);
        fresh_with_spend.spent_tokens = 1;
        assert_eq!(
            decide_reminder(&fresh_with_spend),
            ReminderOutcome {
                kind: ReminderKind::Urgent,
                next_urgent_state: UrgentCycleState::Active {
                    baseline_note_mtime_nanos: Some(1_000),
                },
            }
        );

        // Missing last_processed_ts_nanos cannot qualify as fresh flush -> Urgent.
        let mut missing_last = base_decision_input(policy);
        missing_last.last_processed_ts_nanos = None;
        missing_last.latest_note_mtime_nanos = Some(1_000);
        assert_eq!(
            decide_reminder(&missing_last),
            ReminderOutcome {
                kind: ReminderKind::Urgent,
                next_urgent_state: UrgentCycleState::Active {
                    baseline_note_mtime_nanos: Some(1_000),
                },
            }
        );

        // When regular threshold is also exceeded, Urgent supersedes Regular.
        let mut both_exceeded = base_decision_input(policy);
        both_exceeded.spent_tokens = DEFAULT_THRESHOLD + 10_000;
        assert_eq!(
            decide_reminder(&both_exceeded),
            ReminderOutcome {
                kind: ReminderKind::Urgent,
                next_urgent_state: UrgentCycleState::Active {
                    baseline_note_mtime_nanos: None,
                },
            }
        );
    }

    #[test]
    fn decide_reminder_active_above_limit_handles_cadence_suppression_flush_and_min_clamping() {
        let policy = Some(urgent_policy(490_000, DEFAULT_URGENT_INTERVAL.get()));

        // Exact urgent_interval boundary: 5_000 -> None, 5_001 -> Urgent.
        let mut at_interval = base_decision_input(policy);
        at_interval.current_urgent_state = UrgentCycleState::Active {
            baseline_note_mtime_nanos: Some(500),
        };
        at_interval.latest_note_mtime_nanos = Some(500);
        at_interval.spent_tokens = 5_000;
        assert_eq!(
            decide_reminder(&at_interval),
            ReminderOutcome {
                kind: ReminderKind::None,
                next_urgent_state: UrgentCycleState::Active {
                    baseline_note_mtime_nanos: Some(500),
                },
            }
        );

        let mut over_interval = at_interval;
        over_interval.spent_tokens = 5_001;
        assert_eq!(
            decide_reminder(&over_interval),
            ReminderOutcome {
                kind: ReminderKind::Urgent,
                next_urgent_state: UrgentCycleState::Active {
                    baseline_note_mtime_nanos: Some(500),
                },
            }
        );

        // Regular reminder is suppressed while Active even if regular_threshold == 0 (< urgent_interval).
        let mut zero_regular = at_interval;
        zero_regular.regular_threshold = 0;
        zero_regular.spent_tokens = 1_500;
        assert_eq!(
            decide_reminder(&zero_regular),
            ReminderOutcome {
                kind: ReminderKind::None,
                next_urgent_state: UrgentCycleState::Active {
                    baseline_note_mtime_nanos: Some(500),
                },
            }
        );

        // Note update strictly newer than baseline transitions Active -> Flushed and emits None,
        // even when spent_tokens exceeds both regular_threshold and urgent_interval.
        let mut flushed_from_some = at_interval;
        flushed_from_some.latest_note_mtime_nanos = Some(501);
        flushed_from_some.spent_tokens = 100_000;
        assert_eq!(
            decide_reminder(&flushed_from_some),
            ReminderOutcome {
                kind: ReminderKind::None,
                next_urgent_state: UrgentCycleState::Flushed,
            }
        );

        let mut flushed_from_none = base_decision_input(policy);
        flushed_from_none.current_urgent_state = UrgentCycleState::Active {
            baseline_note_mtime_nanos: None,
        };
        flushed_from_none.latest_note_mtime_nanos = Some(1);
        flushed_from_none.spent_tokens = 100_000;
        assert_eq!(
            decide_reminder(&flushed_from_none),
            ReminderOutcome {
                kind: ReminderKind::None,
                next_urgent_state: UrgentCycleState::Flushed,
            }
        );

        // Note deletion min-clamps baseline watermark from Some(500) down to None or Some(300).
        for (latest_note, expected_baseline) in [(None, None), (Some(300), Some(300))] {
            let mut deleted_under = at_interval;
            deleted_under.latest_note_mtime_nanos = latest_note;
            deleted_under.spent_tokens = 5_000;
            assert_eq!(
                decide_reminder(&deleted_under),
                ReminderOutcome {
                    kind: ReminderKind::None,
                    next_urgent_state: UrgentCycleState::Active {
                        baseline_note_mtime_nanos: expected_baseline,
                    },
                }
            );

            let mut deleted_over = deleted_under;
            deleted_over.spent_tokens = 5_001;
            assert_eq!(
                decide_reminder(&deleted_over),
                ReminderOutcome {
                    kind: ReminderKind::Urgent,
                    next_urgent_state: UrgentCycleState::Active {
                        baseline_note_mtime_nanos: expected_baseline,
                    },
                }
            );
        }
    }

    #[test]
    fn decide_reminder_flushed_above_limit_stands_down_urgent_while_keeping_regular_active() {
        let policy = Some(urgent_policy(490_000, DEFAULT_URGENT_INTERVAL.get()));

        // Above urgent_interval (5k) but at/under regular_threshold (40k) -> None, stays Flushed.
        let mut under_regular = base_decision_input(policy);
        under_regular.current_urgent_state = UrgentCycleState::Flushed;
        under_regular.spent_tokens = DEFAULT_THRESHOLD;
        under_regular.latest_note_mtime_nanos = None; // even if note was deleted
        assert_eq!(
            decide_reminder(&under_regular),
            ReminderOutcome {
                kind: ReminderKind::None,
                next_urgent_state: UrgentCycleState::Flushed,
            }
        );

        // Strictly above regular_threshold -> Regular fires while remaining Flushed.
        let mut over_regular = under_regular;
        over_regular.spent_tokens = DEFAULT_THRESHOLD + 1;
        assert_eq!(
            decide_reminder(&over_regular),
            ReminderOutcome {
                kind: ReminderKind::Regular,
                next_urgent_state: UrgentCycleState::Flushed,
            }
        );
    }

    #[test]
    fn decide_reminder_transcript_reset_rearms_before_evaluating() {
        let policy = Some(urgent_policy(490_000, DEFAULT_URGENT_INTERVAL.get()));

        // Reset from Flushed while new transcript is already above urgent_ctx -> fires Urgent.
        let mut from_flushed = base_decision_input(policy);
        from_flushed.current_urgent_state = UrgentCycleState::Flushed;
        from_flushed.transcript_reset = true;
        from_flushed.latest_note_mtime_nanos = Some(500); // stale vs last_processed 1_000
        assert_eq!(
            decide_reminder(&from_flushed),
            ReminderOutcome {
                kind: ReminderKind::Urgent,
                next_urgent_state: UrgentCycleState::Active {
                    baseline_note_mtime_nanos: Some(500),
                },
            }
        );

        // Reset from Active with small spent_tokens while above urgent_ctx -> re-arms and fires Urgent.
        let mut from_active = base_decision_input(policy);
        from_active.current_urgent_state = UrgentCycleState::Active {
            baseline_note_mtime_nanos: Some(900),
        };
        from_active.transcript_reset = true;
        from_active.spent_tokens = 100;
        assert_eq!(
            decide_reminder(&from_active),
            ReminderOutcome {
                kind: ReminderKind::Urgent,
                next_urgent_state: UrgentCycleState::Active {
                    baseline_note_mtime_nanos: None,
                },
            }
        );
    }

    #[test]
    fn urgent_exact_ctx_and_interval_boundaries() {
        let tmp = TempDir::new().unwrap();
        let state_dir = tmp.path().join("state");
        let artifacts = tmp.path().join("artifacts");
        fs::create_dir_all(&artifacts).unwrap();
        let transcript = tmp.path().join("transcript.jsonl");

        let config = urgent_config(&state_dir, DEFAULT_THRESHOLD, 490_000, 5_000);
        let input = make_input("urgent-bounds", &transcript, &artifacts);
        let cbor_path = state::resolve_state_file_path(&state_dir, "urgent-bounds");

        // prev_ctx = 489_000, output = 1_000 -> estimated_next_ctx = 490_000 (exact boundary: must NOT fire).
        append_planner_step(&transcript, "2026-12-12T10:00:01Z", 489_000, 0, 1_000);
        assert_eq!(
            evaluate_hook(&input, &config, ts("2026-12-12T10:00:02Z")),
            HookOutput::empty()
        );
        assert_eq!(
            state::load_state(&cbor_path).unwrap().urgent_state,
            UrgentCycleState::Armed
        );

        // prev_ctx = 489_001, output = 1_000 -> estimated_next_ctx = 490_001 (must fire Urgent).
        append_planner_step(&transcript, "2026-12-12T10:00:05Z", 1, 489_000, 1_000);
        assert_eq!(
            evaluate_hook(&input, &config, ts("2026-12-12T10:00:06Z")),
            HookOutput::urgent_reminder()
        );
        let after_first = state::load_state(&cbor_path).unwrap();
        assert_eq!(
            after_first.urgent_state,
            UrgentCycleState::Active {
                baseline_note_mtime_nanos: None,
            }
        );
        assert_eq!(after_first.spent_tokens, 0);

        // Spend exactly 5_000 (+4_500 ctx delta + 500 output) while Active -> must NOT re-fire.
        append_planner_step(&transcript, "2026-12-12T10:00:10Z", 4_500, 489_001, 500);
        assert_eq!(
            evaluate_hook(&input, &config, ts("2026-12-12T10:00:11Z")),
            HookOutput::empty()
        );
        assert_eq!(state::load_state(&cbor_path).unwrap().spent_tokens, 5_000);

        // Spend +1 output token -> spent_tokens = 5_001 -> must re-fire Urgent.
        append_planner_step(&transcript, "2026-12-12T10:00:15Z", 0, 493_501, 1);
        assert_eq!(
            evaluate_hook(&input, &config, ts("2026-12-12T10:00:16Z")),
            HookOutput::urgent_reminder()
        );
        assert_eq!(state::load_state(&cbor_path).unwrap().spent_tokens, 0);
    }

    #[test]
    fn urgent_supersedes_regular_reminder_and_resets_shared_baseline() {
        let tmp = TempDir::new().unwrap();
        let state_dir = tmp.path().join("state");
        let artifacts = tmp.path().join("artifacts");
        fs::create_dir_all(&artifacts).unwrap();
        let transcript = tmp.path().join("transcript.jsonl");

        let config = urgent_config(&state_dir, DEFAULT_THRESHOLD, 490_000, 5_000);
        let input = make_input("urgent-supersedes", &transcript, &artifacts);

        // Step 0 anchors at 440k; Step 1 jumps to 495k (+55k > 40k regular AND > 490k urgent).
        append_planner_step(&transcript, "2026-12-12T10:00:01Z", 440_000, 0, 500);
        append_planner_step(&transcript, "2026-12-12T10:00:10Z", 55_000, 440_000, 500);

        let out = evaluate_hook(&input, &config, ts("2026-12-12T10:00:11Z"));
        assert_eq!(out, HookOutput::urgent_reminder());

        let cbor_path = state::resolve_state_file_path(&state_dir, "urgent-supersedes");
        let persisted = state::load_state(&cbor_path).unwrap();
        assert_eq!(persisted.spent_tokens, 0);
        assert_eq!(
            persisted.last_reminded_at_nanos,
            Some(ts("2026-12-12T10:00:11Z"))
        );
        assert_eq!(
            persisted.urgent_state,
            UrgentCycleState::Active {
                baseline_note_mtime_nanos: None,
            }
        );
    }

    #[test]
    fn urgent_b1_stale_note_with_partial_line_does_not_falsely_flush() {
        let tmp = TempDir::new().unwrap();
        let state_dir = tmp.path().join("state");
        let artifacts = tmp.path().join("artifacts");
        fs::create_dir_all(&artifacts).unwrap();
        let transcript = tmp.path().join("transcript.jsonl");

        let stale_mtime = ts("2026-12-12T10:00:00Z");
        write_note_with_mtime(&artifacts.join("old.notes.md"), "2026-12-12T10:00:00Z");

        // Step 0 crosses 490k; partial trailing line is in flight without '\n'.
        append_planner_step(&transcript, "2026-12-12T10:00:10Z", 491_000, 0, 500);
        {
            let mut f = OpenOptions::new().append(true).open(&transcript).unwrap();
            write!(
                f,
                r#"{{"type":"PLANNER_RESPONSE","created_at":"2026-12-12T10:00:12Z","input_tokens":1000,"cache_read_tokens":491000,"output_tokens":200}}"#
            )
            .unwrap();
        }

        let config = urgent_config(&state_dir, DEFAULT_THRESHOLD, 490_000, 5_000);
        let input = make_input("b1-partial", &transcript, &artifacts);
        let cbor_path = state::resolve_state_file_path(&state_dir, "b1-partial");

        // First hook fires Urgent and captures stale_mtime as baseline while transcript.rs defers last_seen_note_mtime_nanos.
        assert_eq!(
            evaluate_hook(&input, &config, ts("2026-12-12T10:00:13Z")),
            HookOutput::urgent_reminder()
        );
        let persisted1 = state::load_state(&cbor_path).unwrap();
        assert_eq!(persisted1.last_seen_note_mtime_nanos, None);
        assert_eq!(
            persisted1.urgent_state,
            UrgentCycleState::Active {
                baseline_note_mtime_nanos: Some(stale_mtime),
            }
        );

        // Complete the partial line without writing any new note -> must stay Active, NOT Flushed.
        {
            let mut f = OpenOptions::new().append(true).open(&transcript).unwrap();
            f.write_all(b"\n").unwrap();
        }
        assert_eq!(
            evaluate_hook(&input, &config, ts("2026-12-12T10:00:14Z")),
            HookOutput::empty()
        );
        let persisted2 = state::load_state(&cbor_path).unwrap();
        assert_eq!(persisted2.last_seen_note_mtime_nanos, Some(stale_mtime));
        assert_eq!(
            persisted2.urgent_state,
            UrgentCycleState::Active {
                baseline_note_mtime_nanos: Some(stale_mtime),
            }
        );

        // Actually updating the note transitions Active -> Flushed.
        write_note_with_mtime(&artifacts.join("old.notes.md"), "2026-12-12T10:00:20Z");
        assert_eq!(
            evaluate_hook(&input, &config, ts("2026-12-12T10:00:21Z")),
            HookOutput::empty()
        );
        assert_eq!(
            state::load_state(&cbor_path).unwrap().urgent_state,
            UrgentCycleState::Flushed
        );
    }

    #[test]
    fn urgent_b2_coarse_mtime_flush_rescan_and_note_deletions() {
        let tmp = TempDir::new().unwrap();
        let state_dir = tmp.path().join("state");
        let config = urgent_config(&state_dir, DEFAULT_THRESHOLD, 490_000, 5_000);

        // Case 1: Coarse-mtime note flush in Active triggers baseline full rescan (not transcript_reset),
        // transitioning cleanly Active -> Flushed without firing a duplicate Urgent.
        let artifacts1 = tmp.path().join("artifacts-coarse");
        fs::create_dir_all(&artifacts1).unwrap();
        let transcript1 = tmp.path().join("coarse.jsonl");
        let note1 = artifacts1.join("a.notes.md");
        write_note_with_mtime(&note1, "2026-12-12T10:00:00Z");

        append_planner_step(&transcript1, "2026-12-12T10:00:10Z", 491_000, 0, 500);
        let input1 = make_input("b2-coarse", &transcript1, &artifacts1);
        let cbor1 = state::resolve_state_file_path(&state_dir, "b2-coarse");

        assert_eq!(
            evaluate_hook(&input1, &config, ts("2026-12-12T10:00:10Z")),
            HookOutput::urgent_reminder()
        );
        assert_eq!(
            state::load_state(&cbor1).unwrap().urgent_state,
            UrgentCycleState::Active {
                baseline_note_mtime_nanos: Some(ts("2026-12-12T10:00:00Z")),
            }
        );

        // First advance last_processed_ts_nanos to 10:00:20Z with +3k spent (under 5k interval -> stays Active).
        append_planner_step(&transcript1, "2026-12-12T10:00:20Z", 2_500, 491_000, 500);
        assert_eq!(
            evaluate_hook(&input1, &config, ts("2026-12-12T10:00:20Z")),
            HookOutput::empty()
        );
        assert_eq!(
            state::load_state(&cbor1).unwrap().last_processed_ts_nanos,
            Some(ts("2026-12-12T10:00:20Z"))
        );

        // Now flush note with coarse mtime 10:00:15Z (baseline 10:00:10Z < 10:00:15Z < last_processed 10:00:20Z),
        // which genuinely triggers needs_full_rescan (with transcript_reset == false), while appending +3k more
        // (recounted spent = 6k > urgent_interval 5k). Must transition Active -> Flushed without duplicate Urgent.
        append_planner_step(&transcript1, "2026-12-12T10:00:22Z", 2_500, 493_500, 500);
        write_note_with_mtime(&note1, "2026-12-12T10:00:15Z");
        assert_eq!(
            evaluate_hook(&input1, &config, ts("2026-12-12T10:00:23Z")),
            HookOutput::empty()
        );
        let after_coarse = state::load_state(&cbor1).unwrap();
        assert_eq!(after_coarse.urgent_state, UrgentCycleState::Flushed);
        assert_eq!(after_coarse.baseline_ts_nanos, Some(ts("2026-12-12T10:00:15Z")));
        assert_eq!(after_coarse.spent_tokens, 6_000);

        // Case 2: Note deletion while Flushed stays Flushed (does not re-trigger Urgent).
        fs::remove_file(&note1).unwrap();
        assert_eq!(
            evaluate_hook(&input1, &config, ts("2026-12-12T10:00:22Z")),
            HookOutput::empty()
        );
        assert_eq!(
            state::load_state(&cbor1).unwrap().urgent_state,
            UrgentCycleState::Flushed
        );

        // Case 3: Note deletion while Active lowers baseline watermark and respects urgent_interval.
        let artifacts2 = tmp.path().join("artifacts-del-active");
        fs::create_dir_all(&artifacts2).unwrap();
        let transcript2 = tmp.path().join("del-active.jsonl");
        let note2 = artifacts2.join("b.notes.md");
        write_note_with_mtime(&note2, "2026-12-12T10:00:00Z");

        append_planner_step(&transcript2, "2026-12-12T10:00:10Z", 491_000, 0, 500);
        let input2 = make_input("b2-del-active", &transcript2, &artifacts2);
        let cbor2 = state::resolve_state_file_path(&state_dir, "b2-del-active");

        assert_eq!(
            evaluate_hook(&input2, &config, ts("2026-12-12T10:00:11Z")),
            HookOutput::urgent_reminder()
        );

        // Delete note while spent_tokens == 0 (<= urgent_interval): stays Active with baseline min-clamped to None.
        fs::remove_file(&note2).unwrap();
        assert_eq!(
            evaluate_hook(&input2, &config, ts("2026-12-12T10:00:12Z")),
            HookOutput::empty()
        );
        assert_eq!(
            state::load_state(&cbor2).unwrap().urgent_state,
            UrgentCycleState::Active {
                baseline_note_mtime_nanos: None,
            }
        );

        // Spend +6k (> urgent_interval) -> re-fires Urgent.
        append_planner_step(&transcript2, "2026-12-12T10:00:15Z", 5_500, 491_000, 500);
        assert_eq!(
            evaluate_hook(&input2, &config, ts("2026-12-12T10:00:16Z")),
            HookOutput::urgent_reminder()
        );

        // Recreating a note even with an older mtime (09:59:00Z) flushes because baseline was clamped to None.
        write_note_with_mtime(&note2, "2026-12-12T09:59:00Z");
        assert_eq!(
            evaluate_hook(&input2, &config, ts("2026-12-12T10:00:17Z")),
            HookOutput::empty()
        );
        assert_eq!(
            state::load_state(&cbor2).unwrap().urgent_state,
            UrgentCycleState::Flushed
        );
    }

    #[test]
    fn urgent_backward_clock_jump_in_active_then_note_write_transitions_to_flushed() {
        let tmp = TempDir::new().unwrap();
        let state_dir = tmp.path().join("state");
        let artifacts = tmp.path().join("artifacts");
        fs::create_dir_all(&artifacts).unwrap();
        let transcript = tmp.path().join("transcript.jsonl");

        let config = urgent_config(&state_dir, DEFAULT_THRESHOLD, 490_000, 5_000);
        let input = make_input("urgent-backclock", &transcript, &artifacts);
        let cbor_path = state::resolve_state_file_path(&state_dir, "urgent-backclock");

        // Fire Urgent at 10:05:00Z -> Active { baseline: None }, last_reminded_at = 10:05:00Z.
        append_planner_step(&transcript, "2026-12-12T10:00:10Z", 491_000, 0, 500);
        assert_eq!(
            evaluate_hook(&input, &config, ts("2026-12-12T10:05:00Z")),
            HookOutput::urgent_reminder()
        );

        // Clock jumps backward to 10:01:00Z; agent spends 6k -> re-fires Urgent while clamped at 10:05:00Z.
        append_planner_step(&transcript, "2026-12-12T10:01:00Z", 5_500, 491_000, 500);
        assert_eq!(
            evaluate_hook(&input, &config, ts("2026-12-12T10:01:00Z")),
            HookOutput::urgent_reminder()
        );
        assert_eq!(
            state::load_state(&cbor_path).unwrap().last_reminded_at_nanos,
            Some(ts("2026-12-12T10:05:00Z"))
        );

        // Agent flushes a note under the jumped-back clock (10:01:05Z < last_reminded_at 10:05:00Z),
        // even alongside a >40k step -> Active transitions cleanly to Flushed and returns empty.
        append_planner_step(&transcript, "2026-12-12T10:01:04Z", 45_000, 496_500, 500);
        write_note_with_mtime(&artifacts.join("sync.notes.md"), "2026-12-12T10:01:05Z");
        assert_eq!(
            evaluate_hook(&input, &config, ts("2026-12-12T10:01:06Z")),
            HookOutput::empty()
        );
        assert_eq!(
            state::load_state(&cbor_path).unwrap().urgent_state,
            UrgentCycleState::Flushed
        );
    }

    #[test]
    fn urgent_flushed_above_limit_still_fires_regular_reminder_after_40k() {
        let tmp = TempDir::new().unwrap();
        let state_dir = tmp.path().join("state");
        let artifacts = tmp.path().join("artifacts");
        fs::create_dir_all(&artifacts).unwrap();
        let transcript = tmp.path().join("transcript.jsonl");

        let config = urgent_config(&state_dir, DEFAULT_THRESHOLD, 490_000, 5_000);
        let input = make_input("urgent-flushed-reg", &transcript, &artifacts);
        let cbor_path = state::resolve_state_file_path(&state_dir, "urgent-flushed-reg");

        // Cross 490k -> Urgent, then flush note -> Flushed.
        append_planner_step(&transcript, "2026-12-12T10:00:01Z", 491_000, 0, 500);
        assert_eq!(
            evaluate_hook(&input, &config, ts("2026-12-12T10:00:02Z")),
            HookOutput::urgent_reminder()
        );
        write_note_with_mtime(&artifacts.join("f.notes.md"), "2026-12-12T10:00:05Z");
        assert_eq!(
            evaluate_hook(&input, &config, ts("2026-12-12T10:00:06Z")),
            HookOutput::empty()
        );
        assert_eq!(
            state::load_state(&cbor_path).unwrap().urgent_state,
            UrgentCycleState::Flushed
        );

        // Spend +20k (> 5k urgent_interval, <= 40k regular) -> empty, stays Flushed.
        append_planner_step(&transcript, "2026-12-12T10:00:10Z", 19_500, 491_000, 500);
        assert_eq!(
            evaluate_hook(&input, &config, ts("2026-12-12T10:00:11Z")),
            HookOutput::empty()
        );

        // Spend another +25k (total 45k > 40k regular, still > 490k) -> Regular fires, stays Flushed.
        append_planner_step(&transcript, "2026-12-12T10:00:15Z", 24_500, 510_500, 500);
        assert_eq!(
            evaluate_hook(&input, &config, ts("2026-12-12T10:00:16Z")),
            HookOutput::reminder()
        );
        let persisted = state::load_state(&cbor_path).unwrap();
        assert_eq!(persisted.urgent_state, UrgentCycleState::Flushed);
        assert_eq!(persisted.spent_tokens, 0);
    }

    #[test]
    fn urgent_compaction_drop_rearms_from_flushed_and_active_across_two_cycles() {
        let tmp = TempDir::new().unwrap();
        let state_dir = tmp.path().join("state");
        let artifacts = tmp.path().join("artifacts");
        fs::create_dir_all(&artifacts).unwrap();
        let transcript = tmp.path().join("transcript.jsonl");

        let config = urgent_config(&state_dir, DEFAULT_THRESHOLD, 490_000, 5_000);
        let input = make_input("urgent-compaction", &transcript, &artifacts);
        let cbor_path = state::resolve_state_file_path(&state_dir, "urgent-compaction");

        // Cycle 1: Armed -> Active -> Flushed.
        append_planner_step(&transcript, "2026-12-12T10:00:01Z", 491_000, 0, 500);
        assert_eq!(
            evaluate_hook(&input, &config, ts("2026-12-12T10:00:02Z")),
            HookOutput::urgent_reminder()
        );
        write_note_with_mtime(&artifacts.join("c.notes.md"), "2026-12-12T10:00:05Z");
        assert_eq!(
            evaluate_hook(&input, &config, ts("2026-12-12T10:00:06Z")),
            HookOutput::empty()
        );
        assert_eq!(
            state::load_state(&cbor_path).unwrap().urgent_state,
            UrgentCycleState::Flushed
        );

        // Compaction drops ctx to 40k -> Flushed -> Armed.
        append_planner_step(&transcript, "2026-12-12T10:00:10Z", 40_000, 0, 500);
        assert_eq!(
            evaluate_hook(&input, &config, ts("2026-12-12T10:00:11Z")),
            HookOutput::empty()
        );
        assert_eq!(
            state::load_state(&cbor_path).unwrap().urgent_state,
            UrgentCycleState::Armed
        );

        // Cycle 2: grow back above 490k -> Urgent fires again (Active).
        append_planner_step(&transcript, "2026-12-12T10:00:20Z", 492_000, 0, 500);
        assert_eq!(
            evaluate_hook(&input, &config, ts("2026-12-12T10:00:21Z")),
            HookOutput::urgent_reminder()
        );
        assert_eq!(
            state::load_state(&cbor_path).unwrap().urgent_state,
            UrgentCycleState::Active {
                baseline_note_mtime_nanos: Some(ts("2026-12-12T10:00:05Z")),
            }
        );

        // Compaction drops ctx to 35k directly from Active -> Active -> Armed.
        append_planner_step(&transcript, "2026-12-12T10:00:30Z", 35_000, 0, 500);
        assert_eq!(
            evaluate_hook(&input, &config, ts("2026-12-12T10:00:31Z")),
            HookOutput::empty()
        );
        assert_eq!(
            state::load_state(&cbor_path).unwrap().urgent_state,
            UrgentCycleState::Armed
        );

        // Cycle 3: grow back above 490k -> Urgent fires again.
        append_planner_step(&transcript, "2026-12-12T10:00:40Z", 495_000, 0, 500);
        assert_eq!(
            evaluate_hook(&input, &config, ts("2026-12-12T10:00:41Z")),
            HookOutput::urgent_reminder()
        );
    }

    #[test]
    fn urgent_crossing_fresh_flush_stale_cold_start_and_v1_cbor_migration() {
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

        let tmp = TempDir::new().unwrap();
        let state_dir = tmp.path().join("state");
        let config = urgent_config(&state_dir, DEFAULT_THRESHOLD, 490_000, 5_000);

        // 1. Crossing-step fresh flush: note mtime >= last_processed_ts_nanos with spent == 0 -> Armed -> Flushed.
        let art_fresh = tmp.path().join("art-fresh");
        fs::create_dir_all(&art_fresh).unwrap();
        let t_fresh = tmp.path().join("fresh.jsonl");
        append_planner_step(&t_fresh, "2026-12-12T10:00:10Z", 492_000, 0, 500);
        write_note_with_mtime(&art_fresh.join("fresh.notes.md"), "2026-12-12T10:00:12Z");

        let input_fresh = make_input("crossing-fresh", &t_fresh, &art_fresh);
        assert_eq!(
            evaluate_hook(&input_fresh, &config, ts("2026-12-12T10:00:13Z")),
            HookOutput::empty()
        );
        let cbor_fresh = state::resolve_state_file_path(&state_dir, "crossing-fresh");
        assert_eq!(
            state::load_state(&cbor_fresh).unwrap().urgent_state,
            UrgentCycleState::Flushed
        );

        // 2. Cold-start stale note: note mtime < last_processed_ts_nanos -> Urgent fires.
        let art_stale = tmp.path().join("art-stale");
        fs::create_dir_all(&art_stale).unwrap();
        let t_stale = tmp.path().join("stale.jsonl");
        append_planner_step(&t_stale, "2026-12-12T10:00:10Z", 492_000, 0, 500);
        write_note_with_mtime(&art_stale.join("stale.notes.md"), "2026-12-12T10:00:05Z");

        let input_stale = make_input("cold-stale", &t_stale, &art_stale);
        assert_eq!(
            evaluate_hook(&input_stale, &config, ts("2026-12-12T10:00:13Z")),
            HookOutput::urgent_reminder()
        );
        let cbor_stale = state::resolve_state_file_path(&state_dir, "cold-stale");
        assert_eq!(
            state::load_state(&cbor_stale).unwrap().urgent_state,
            UrgentCycleState::Active {
                baseline_note_mtime_nanos: Some(ts("2026-12-12T10:00:05Z")),
            }
        );

        // 3. Genuine v1 CBOR file on disk fails open, rescans cleanly, and migrates to v2.
        let art_v1 = tmp.path().join("art-v1");
        fs::create_dir_all(&art_v1).unwrap();
        let t_v1 = tmp.path().join("v1.jsonl");
        append_planner_step(&t_v1, "2026-12-12T10:00:10Z", 489_500, 0, 1_000);

        fs::create_dir_all(&state_dir).unwrap();
        let cbor_v1 = state::resolve_state_file_path(&state_dir, "migrate-v1");
        let legacy = ConversationStateV1 {
            version: 1,
            conversation_id: "migrate-v1".to_owned(),
            transcript_path: t_v1.to_string_lossy().into_owned(),
            transcript_offset: 10,
            last_processed_ts_nanos: Some(ts("2026-12-12T10:00:01Z")),
            baseline_ts_nanos: None,
            baseline_offset: None,
            last_seen_note_mtime_nanos: None,
            last_reminded_at_nanos: None,
            prev_ctx: Some(100_000),
            spent_tokens: 1_000,
        };
        let mut f = File::create(&cbor_v1).unwrap();
        ciborium::into_writer(&legacy, &mut f).unwrap();
        f.flush().unwrap();
        drop(f);
        assert_eq!(state::load_state(&cbor_v1), None);

        let input_v1 = make_input("migrate-v1", &t_v1, &art_v1);
        assert_eq!(
            evaluate_hook(&input_v1, &config, ts("2026-12-12T10:00:11Z")),
            HookOutput::urgent_reminder()
        );
        let migrated = state::load_state(&cbor_v1).unwrap();
        assert_eq!(migrated.version, state::STATE_VERSION);
        assert_eq!(migrated.last_output_tokens, 1_000);
        assert_eq!(migrated.estimated_next_ctx(), Some(490_500));
        assert_eq!(
            migrated.urgent_state,
            UrgentCycleState::Active {
                baseline_note_mtime_nanos: None,
            }
        );
    }

    #[test]
    fn urgent_dirty_check_skips_noops_and_persists_silent_transitions() {
        let tmp = TempDir::new().unwrap();
        let state_dir = tmp.path().join("state");
        let artifacts = tmp.path().join("artifacts");
        fs::create_dir_all(&artifacts).unwrap();
        let transcript = tmp.path().join("transcript.jsonl");

        let config = urgent_config(&state_dir, DEFAULT_THRESHOLD, 490_000, 5_000);
        let input = make_input("urgent-dirty", &transcript, &artifacts);
        let cbor_path = state::resolve_state_file_path(&state_dir, "urgent-dirty");

        // Enter Active.
        append_planner_step(&transcript, "2026-12-12T10:00:01Z", 491_000, 0, 500);
        assert_eq!(
            evaluate_hook(&input, &config, ts("2026-12-12T10:00:02Z")),
            HookOutput::urgent_reminder()
        );

        let old_mtime = UNIX_EPOCH + Duration::from_secs(1_600_000_000);
        OpenOptions::new()
            .write(true)
            .open(&cbor_path)
            .unwrap()
            .set_modified(old_mtime)
            .unwrap();

        // No-op turn while Active must skip rewriting CBOR.
        assert_eq!(
            evaluate_hook(&input, &config, ts("2026-12-12T10:00:03Z")),
            HookOutput::empty()
        );
        assert_eq!(fs::metadata(&cbor_path).unwrap().modified().unwrap(), old_mtime);

        // Silent Active -> Flushed transition returns {} AND updates CBOR mtime.
        write_note_with_mtime(&artifacts.join("d.notes.md"), "2026-12-12T10:00:05Z");
        assert_eq!(
            evaluate_hook(&input, &config, ts("2026-12-12T10:00:06Z")),
            HookOutput::empty()
        );
        assert_ne!(fs::metadata(&cbor_path).unwrap().modified().unwrap(), old_mtime);
        assert_eq!(
            state::load_state(&cbor_path).unwrap().urgent_state,
            UrgentCycleState::Flushed
        );

        // No-op turn while Flushed must skip rewriting CBOR.
        OpenOptions::new()
            .write(true)
            .open(&cbor_path)
            .unwrap()
            .set_modified(old_mtime)
            .unwrap();
        assert_eq!(
            evaluate_hook(&input, &config, ts("2026-12-12T10:00:07Z")),
            HookOutput::empty()
        );
        assert_eq!(fs::metadata(&cbor_path).unwrap().modified().unwrap(), old_mtime);

        // Silent Flushed -> Armed transition on compaction drop returns {} AND updates CBOR mtime.
        append_planner_step(&transcript, "2026-12-12T10:00:10Z", 30_000, 0, 500);
        assert_eq!(
            evaluate_hook(&input, &config, ts("2026-12-12T10:00:11Z")),
            HookOutput::empty()
        );
        assert_ne!(fs::metadata(&cbor_path).unwrap().modified().unwrap(), old_mtime);
        assert_eq!(
            state::load_state(&cbor_path).unwrap().urgent_state,
            UrgentCycleState::Armed
        );
    }
}
