use std::fs::File;
use std::io::{BufRead, BufReader, Seek, SeekFrom};
use std::path::Path;

use anyhow::Context;
use chrono::DateTime;
use serde::Deserialize;

use super::state::ConversationState;

/// Minimal extracted fields from a `PLANNER_RESPONSE` line in `transcript.jsonl`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ParsedPlannerStep {
    pub created_at_nanos: i64,
    pub input_tokens: u64,
    pub cache_read_tokens: u64,
    pub output_tokens: u64,
}

impl ParsedPlannerStep {
    /// Effective prompt context size (`input_tokens + cache_read_tokens`), saturating on overflow.
    pub fn ctx(&self) -> u64 {
        self.input_tokens.saturating_add(self.cache_read_tokens)
    }
}

#[derive(Deserialize)]
struct MinimalTranscriptLine {
    #[serde(rename = "type", default)]
    step_type: Option<String>,
    #[serde(default)]
    created_at: Option<String>,
    #[serde(default)]
    input_tokens: Option<u64>,
    #[serde(default)]
    cache_read_tokens: Option<u64>,
    #[serde(default)]
    output_tokens: Option<u64>,
}

/// Parses a single JSONL line from `transcript.jsonl` into a [`ParsedPlannerStep`].
///
/// Returns `None` for non-`PLANNER_RESPONSE` entries, malformed JSON, raw non-UTF8 bytes,
/// or lines with missing/invalid RFC3339 `created_at` timestamps. Omitted or `null` token
/// fields default to `0`.
pub fn parse_planner_response_line(line_bytes: &[u8]) -> Option<ParsedPlannerStep> {
    let parsed: MinimalTranscriptLine = serde_json::from_slice(line_bytes).ok()?;
    if parsed.step_type.as_deref() != Some("PLANNER_RESPONSE") {
        return None;
    }

    let created_at = parsed.created_at.as_deref()?;
    let created_at_nanos = DateTime::parse_from_rfc3339(created_at)
        .ok()?
        .timestamp_nanos_opt()?;

    Some(ParsedPlannerStep {
        created_at_nanos,
        input_tokens: parsed.input_tokens.unwrap_or(0),
        cache_read_tokens: parsed.cache_read_tokens.unwrap_or(0),
        output_tokens: parsed.output_tokens.unwrap_or(0),
    })
}

/// Updates `state` with a single parsed `PLANNER_RESPONSE` step starting at `line_start_offset`.
///
/// Accounting rules:
/// - `last_processed_ts_nanos` tracks the maximum `created_at` timestamp seen.
/// - A step is post-baseline when `baseline_offset` is set and `line_start_offset >= baseline_offset`,
///   or when `baseline_offset` is `None` and `baseline_ts_nanos` is either `None` or strictly less
///   than `step.created_at_nanos`.
/// - Pre-baseline steps update `prev_ctx` and `last_output_tokens` only when `ctx > 0`
///   without adding to `spent_tokens`.
/// - Post-baseline steps with `ctx > 0` add `ctx.saturating_sub(prev) + output_tokens` when
///   `prev_ctx` is already anchored, or anchor `prev_ctx` and add only `output_tokens` on the
///   first non-zero context step, and update `last_output_tokens = step.output_tokens`.
/// - Post-baseline steps with `ctx == 0` (e.g., errored/canceled steps) add `output_tokens`
///   without overwriting `prev_ctx` or `last_output_tokens`.
pub fn apply_planner_step(
    state: &mut ConversationState,
    step: &ParsedPlannerStep,
    line_start_offset: u64,
) {
    state.last_processed_ts_nanos = Some(
        state
            .last_processed_ts_nanos
            .map_or(step.created_at_nanos, |prev| prev.max(step.created_at_nanos)),
    );

    let is_after_baseline = if let Some(baseline_offset) = state.baseline_offset {
        line_start_offset >= baseline_offset
    } else {
        state
            .baseline_ts_nanos
            .is_none_or(|baseline_ts| step.created_at_nanos > baseline_ts)
    };

    let ctx = step.ctx();
    if !is_after_baseline {
        if ctx > 0 {
            state.prev_ctx = Some(ctx);
            state.last_output_tokens = step.output_tokens;
        }
        return;
    }

    if ctx > 0 {
        if let Some(prev) = state.prev_ctx {
            state.spent_tokens = state
                .spent_tokens
                .saturating_add(ctx.saturating_sub(prev))
                .saturating_add(step.output_tokens);
        } else {
            state.spent_tokens = state.spent_tokens.saturating_add(step.output_tokens);
        }
        state.prev_ctx = Some(ctx);
        state.last_output_tokens = step.output_tokens;
    } else {
        state.spent_tokens = state.spent_tokens.saturating_add(step.output_tokens);
    }
}

/// Outcome metadata returned by [`advance_from_transcript`].
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct AdvanceOutcome {
    /// Whether scanning stopped before EOF due to an unterminated trailing line (missing `\n`).
    pub hit_partial_line: bool,
    /// Whether the transcript path changed or the file shrank/truncated below the saved offset.
    pub transcript_reset: bool,
}

/// Incrementally advances `state` by reading newly appended `\n`-terminated lines from
/// `transcript_path`, falling back to a full rescan from offset `0` whenever the transcript
/// path changed, the file shrank, or the effective baseline regressed / moved earlier than
/// already-processed entries.
pub fn advance_from_transcript(
    state: &mut ConversationState,
    transcript_path: &Path,
    latest_note_mtime_nanos: Option<i64>,
    now_nanos: i64,
) -> anyhow::Result<AdvanceOutcome> {
    let mut file = File::open(transcript_path)
        .with_context(|| format!("failed to open transcript {}", transcript_path.display()))?;
    let file_len = file
        .metadata()
        .with_context(|| format!("failed to stat transcript {}", transcript_path.display()))?
        .len();

    let path_str = transcript_path.to_string_lossy();
    let effective_baseline = latest_note_mtime_nanos.max(state.last_reminded_at_nanos);

    let transcript_reset = state.transcript_path != path_str || file_len < state.transcript_offset;
    let needs_full_rescan = transcript_reset
        || effective_baseline < state.baseline_ts_nanos
        || (effective_baseline > state.baseline_ts_nanos
            && effective_baseline < state.last_processed_ts_nanos);

    if needs_full_rescan {
        state.transcript_path = path_str.into_owned();
        state.transcript_offset = 0;
        state.last_processed_ts_nanos = None;
        state.prev_ctx = None;
        state.last_output_tokens = 0;
        state.spent_tokens = 0;
        state.baseline_offset = None;
        state.baseline_ts_nanos = effective_baseline;
    } else if effective_baseline > state.baseline_ts_nanos {
        state.spent_tokens = 0;
        state.baseline_ts_nanos = effective_baseline;
        state.baseline_offset = None;
    }

    file.seek(SeekFrom::Start(state.transcript_offset))
        .with_context(|| {
            format!(
                "failed to seek transcript {} to offset {}",
                transcript_path.display(),
                state.transcript_offset
            )
        })?;

    let mut reader = BufReader::new(file);
    let mut buf = Vec::new();
    let mut line_start = state.transcript_offset;
    let mut hit_partial_line = false;

    loop {
        buf.clear();
        let bytes_read = reader.read_until(b'\n', &mut buf).with_context(|| {
            format!(
                "failed to read transcript {} at offset {}",
                transcript_path.display(),
                line_start
            )
        })?;
        if bytes_read == 0 {
            break;
        }
        if !buf.ends_with(b"\n") {
            hit_partial_line = true;
            break;
        }

        if let Some(step) = parse_planner_response_line(&buf) {
            apply_planner_step(state, &step, line_start);
        }

        line_start = line_start.saturating_add(bytes_read as u64);
        state.transcript_offset = line_start;
    }

    if !hit_partial_line {
        if let Some(note_ts) = latest_note_mtime_nanos
            && effective_baseline == Some(note_ts)
            && note_ts <= now_nanos
            && latest_note_mtime_nanos > state.last_seen_note_mtime_nanos
        {
            state.baseline_offset = Some(state.transcript_offset);
        }
        state.last_seen_note_mtime_nanos = latest_note_mtime_nanos;
    }

    Ok(AdvanceOutcome {
        hit_partial_line,
        transcript_reset,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ts(rfc3339: &str) -> i64 {
        DateTime::parse_from_rfc3339(rfc3339)
            .unwrap()
            .timestamp_nanos_opt()
            .unwrap()
    }

    #[test]
    fn parses_valid_planner_response_lines() {
        // Standard UTC Z timestamp with extra large unrelated fields ignored.
        let line = br#"{"type":"PLANNER_RESPONSE","created_at":"2026-12-12T10:47:15Z","input_tokens":1200,"cache_read_tokens":50000,"output_tokens":345,"content":"huge text","thinking":"deep thoughts","tool_calls":[{"name":"read_file"}]}"#;
        let step = parse_planner_response_line(line).unwrap();
        assert_eq!(
            step,
            ParsedPlannerStep {
                created_at_nanos: ts("2026-12-12T10:47:15Z"),
                input_tokens: 1_200,
                cache_read_tokens: 50_000,
                output_tokens: 345,
            }
        );
        assert_eq!(step.ctx(), 51_200);

        // Fractional nanoseconds and numeric timezone offset (+08:00), with CRLF ending.
        let offset_line = b"{\"type\":\"PLANNER_RESPONSE\",\"created_at\":\"2026-12-12T18:47:15.123456789+08:00\",\"input_tokens\":10,\"cache_read_tokens\":20,\"output_tokens\":30}\r\n";
        let offset_step = parse_planner_response_line(offset_line).unwrap();
        assert_eq!(
            offset_step.created_at_nanos,
            ts("2026-12-12T10:47:15.123456789Z")
        );
        assert_eq!(offset_step.ctx(), 30);

        // Missing or null token fields and status: CANCELED default to 0.
        let null_tokens = br#"{"type":"PLANNER_RESPONSE","status":"CANCELED","created_at":"2026-12-12T10:48:00Z","input_tokens":null,"output_tokens":null}"#;
        let canceled = parse_planner_response_line(null_tokens).unwrap();
        assert_eq!(
            canceled,
            ParsedPlannerStep {
                created_at_nanos: ts("2026-12-12T10:48:00Z"),
                input_tokens: 0,
                cache_read_tokens: 0,
                output_tokens: 0,
            }
        );
        assert_eq!(canceled.ctx(), 0);
    }

    #[test]
    fn ignores_non_planner_malformed_non_utf8_and_bad_timestamp_lines() {
        assert_eq!(
            parse_planner_response_line(
                br#"{"type":"USER_INPUT","created_at":"2026-12-12T10:47:15Z","input_tokens":100}"#
            ),
            None
        );
        assert_eq!(
            parse_planner_response_line(
                br#"{"type":"GENERIC","created_at":"2026-12-12T10:47:15Z"}"#
            ),
            None
        );
        assert_eq!(parse_planner_response_line(b"{not valid json"), None);
        assert_eq!(parse_planner_response_line(b""), None);
        assert_eq!(
            parse_planner_response_line(&[0xFF, 0xFE, b'{', b'"', b'a', b'"', b'}']),
            None
        );
        assert_eq!(
            parse_planner_response_line(br#"{"type":"PLANNER_RESPONSE","input_tokens":10}"#),
            None
        );
        assert_eq!(
            parse_planner_response_line(
                br#"{"type":"PLANNER_RESPONSE","created_at":"not-a-timestamp","input_tokens":10}"#
            ),
            None
        );
    }

    #[test]
    fn step_zero_anchoring_excludes_initial_system_prompt_context() {
        // Case A: No baseline yet (no notes, no reminders).
        let mut state = ConversationState::fresh("c1", "/t.jsonl");
        let step0 = ParsedPlannerStep {
            created_at_nanos: ts("2026-12-12T10:00:01Z"),
            input_tokens: 25_000,
            cache_read_tokens: 0,
            output_tokens: 500,
        };
        apply_planner_step(&mut state, &step0, 0);
        assert_eq!(state.prev_ctx, Some(25_000));
        assert_eq!(state.spent_tokens, 500);
        assert_eq!(state.last_processed_ts_nanos, Some(step0.created_at_nanos));

        // Case B: Note already existed before step 0.
        let mut state_with_note = ConversationState::fresh("c2", "/t.jsonl");
        state_with_note.baseline_ts_nanos = Some(ts("2026-12-12T09:59:00Z"));
        apply_planner_step(&mut state_with_note, &step0, 0);
        assert_eq!(state_with_note.prev_ctx, Some(25_000));
        assert_eq!(state_with_note.spent_tokens, 500);
    }

    #[test]
    fn accumulates_multi_step_deltas_and_saturates_on_overflow() {
        let mut state = ConversationState::fresh("c1", "/t.jsonl");

        // Step 0: anchor at 20k, output 400 -> spent 400
        apply_planner_step(
            &mut state,
            &ParsedPlannerStep {
                created_at_nanos: ts("2026-12-12T10:00:01Z"),
                input_tokens: 20_000,
                cache_read_tokens: 0,
                output_tokens: 400,
            },
            0,
        );
        // Step 1: ctx grows to 32k (+12k), output 600 -> spent 400 + 12_600 = 13_000
        apply_planner_step(
            &mut state,
            &ParsedPlannerStep {
                created_at_nanos: ts("2026-12-12T10:00:10Z"),
                input_tokens: 12_000,
                cache_read_tokens: 20_000,
                output_tokens: 600,
            },
            100,
        );
        // Step 2: ctx grows to 45k (+13k), output 1_000 -> spent 13_000 + 14_000 = 27_000
        apply_planner_step(
            &mut state,
            &ParsedPlannerStep {
                created_at_nanos: ts("2026-12-12T10:00:20Z"),
                input_tokens: 15_000,
                cache_read_tokens: 30_000,
                output_tokens: 1_000,
            },
            200,
        );
        assert_eq!(state.prev_ctx, Some(45_000));
        assert_eq!(state.spent_tokens, 27_000);

        // Saturating arithmetic guard: extreme token counts do not overflow or panic.
        let huge = ParsedPlannerStep {
            created_at_nanos: ts("2026-12-12T10:00:30Z"),
            input_tokens: u64::MAX - 10,
            cache_read_tokens: 100,
            output_tokens: u64::MAX,
        };
        assert_eq!(huge.ctx(), u64::MAX);
        apply_planner_step(&mut state, &huge, 300);
        assert_eq!(state.spent_tokens, u64::MAX);
        assert_eq!(state.prev_ctx, Some(u64::MAX));
    }

    #[test]
    fn prompt_cache_miss_causes_zero_false_inflation() {
        let mut state = ConversationState::fresh("c1", "/t.jsonl");
        state.prev_ctx = Some(100_000);
        state.spent_tokens = 5_000;

        // Cache expired: cache_read_tokens drops from ~98k to 0 while input_tokens jumps to 102k.
        apply_planner_step(
            &mut state,
            &ParsedPlannerStep {
                created_at_nanos: ts("2026-12-12T10:01:00Z"),
                input_tokens: 102_000,
                cache_read_tokens: 0,
                output_tokens: 500,
            },
            100,
        );

        assert_eq!(state.prev_ctx, Some(102_000));
        assert_eq!(state.spent_tokens, 5_000 + 2_000 + 500);
    }

    #[test]
    fn compaction_drop_preserves_spent_and_reanchors_cleanly() {
        let mut state = ConversationState::fresh("c1", "/t.jsonl");
        state.prev_ctx = Some(150_000);
        state.spent_tokens = 20_000;

        // Post-compaction drop: 150k -> 30k, output 800.
        apply_planner_step(
            &mut state,
            &ParsedPlannerStep {
                created_at_nanos: ts("2026-12-12T10:05:00Z"),
                input_tokens: 30_000,
                cache_read_tokens: 0,
                output_tokens: 800,
            },
            500,
        );
        assert_eq!(state.prev_ctx, Some(30_000));
        assert_eq!(state.spent_tokens, 20_800);

        // Next turn after compaction grows 30k -> 45k (+15k), output 700.
        apply_planner_step(
            &mut state,
            &ParsedPlannerStep {
                created_at_nanos: ts("2026-12-12T10:05:10Z"),
                input_tokens: 15_000,
                cache_read_tokens: 30_000,
                output_tokens: 700,
            },
            600,
        );
        assert_eq!(state.prev_ctx, Some(45_000));
        assert_eq!(state.spent_tokens, 20_800 + 15_000 + 700);
    }

    #[test]
    fn zero_ctx_errored_or_canceled_step_preserves_prev_ctx() {
        let mut state = ConversationState::fresh("c1", "/t.jsonl");
        state.prev_ctx = Some(150_000);
        state.spent_tokens = 10_000;

        // Canceled/errored step with ctx == 0 (and optional small output).
        apply_planner_step(
            &mut state,
            &ParsedPlannerStep {
                created_at_nanos: ts("2026-12-12T10:02:00Z"),
                input_tokens: 0,
                cache_read_tokens: 0,
                output_tokens: 50,
            },
            200,
        );
        assert_eq!(state.prev_ctx, Some(150_000));
        assert_eq!(state.spent_tokens, 10_050);

        // Following valid step at 152k adds only 2k (+ output), not 152k.
        apply_planner_step(
            &mut state,
            &ParsedPlannerStep {
                created_at_nanos: ts("2026-12-12T10:02:05Z"),
                input_tokens: 2_000,
                cache_read_tokens: 150_000,
                output_tokens: 300,
            },
            300,
        );
        assert_eq!(state.prev_ctx, Some(152_000));
        assert_eq!(state.spent_tokens, 10_050 + 2_000 + 300);
    }

    #[test]
    fn filters_by_baseline_ts_and_overrides_with_baseline_offset_for_same_second() {
        // Timestamp-based baseline: steps <= baseline update prev_ctx only (ignoring ctx == 0).
        let mut ts_state = ConversationState::fresh("c1", "/t.jsonl");
        ts_state.baseline_ts_nanos = Some(ts("2026-12-12T10:00:05Z"));

        apply_planner_step(
            &mut ts_state,
            &ParsedPlannerStep {
                created_at_nanos: ts("2026-12-12T10:00:04Z"),
                input_tokens: 40_000,
                cache_read_tokens: 0,
                output_tokens: 1_000,
            },
            0,
        );
        // Step at exact baseline timestamp is still pre-baseline.
        apply_planner_step(
            &mut ts_state,
            &ParsedPlannerStep {
                created_at_nanos: ts("2026-12-12T10:00:05Z"),
                input_tokens: 50_000,
                cache_read_tokens: 0,
                output_tokens: 1_000,
            },
            100,
        );
        // Pre-baseline zero-ctx step does not clobber prev_ctx.
        apply_planner_step(
            &mut ts_state,
            &ParsedPlannerStep {
                created_at_nanos: ts("2026-12-12T10:00:05Z"),
                input_tokens: 0,
                cache_read_tokens: 0,
                output_tokens: 500,
            },
            150,
        );
        assert_eq!(ts_state.prev_ctx, Some(50_000));
        assert_eq!(ts_state.spent_tokens, 0);

        // Strictly after baseline counts delta from 50k.
        apply_planner_step(
            &mut ts_state,
            &ParsedPlannerStep {
                created_at_nanos: ts("2026-12-12T10:00:06Z"),
                input_tokens: 55_000,
                cache_read_tokens: 0,
                output_tokens: 200,
            },
            200,
        );
        assert_eq!(ts_state.prev_ctx, Some(55_000));
        assert_eq!(ts_state.spent_tokens, 5_200);

        // Offset-based baseline: same-second step at line_start_offset >= baseline_offset IS counted.
        let mut offset_state = ConversationState::fresh("c2", "/t.jsonl");
        offset_state.baseline_ts_nanos = Some(ts("2026-12-12T10:00:05.500Z"));
        offset_state.baseline_offset = Some(256);
        offset_state.prev_ctx = Some(60_000);

        // Offset before baseline_offset is pre-baseline.
        apply_planner_step(
            &mut offset_state,
            &ParsedPlannerStep {
                created_at_nanos: ts("2026-12-12T10:00:05Z"),
                input_tokens: 62_000,
                cache_read_tokens: 0,
                output_tokens: 500,
            },
            200,
        );
        assert_eq!(offset_state.prev_ctx, Some(62_000));
        assert_eq!(offset_state.spent_tokens, 0);

        // Step starting at baseline_offset with same-second (earlier subsec) timestamp IS counted.
        apply_planner_step(
            &mut offset_state,
            &ParsedPlannerStep {
                created_at_nanos: ts("2026-12-12T10:00:05Z"),
                input_tokens: 94_000,
                cache_read_tokens: 0,
                output_tokens: 1_000,
            },
            256,
        );
        assert_eq!(offset_state.prev_ctx, Some(94_000));
        assert_eq!(offset_state.spent_tokens, 32_000 + 1_000);
    }

    fn planner_line(created_at: &str, input: u64, cache_read: u64, output: u64) -> String {
        format!(
            r#"{{"type":"PLANNER_RESPONSE","created_at":"{created_at}","input_tokens":{input},"cache_read_tokens":{cache_read},"output_tokens":{output}}}"#
        )
    }

    fn append_bytes(path: &Path, data: &[u8]) {
        use std::fs::OpenOptions;
        use std::io::Write;
        let mut f = OpenOptions::new()
            .create(true)
            .append(true)
            .open(path)
            .unwrap();
        f.write_all(data).unwrap();
    }

    fn overwrite_prefix_with_garbage(path: &Path, len: usize) {
        use std::fs::OpenOptions;
        use std::io::Write;
        let mut f = OpenOptions::new().write(true).open(path).unwrap();
        f.seek(SeekFrom::Start(0)).unwrap();
        let garbage = vec![b'X'; len];
        f.write_all(&garbage).unwrap();
    }

    #[test]
    fn incremental_resumption_never_rereads_prior_bytes() {
        let tmp = tempfile::TempDir::new().unwrap();
        let transcript = tmp.path().join("transcript.jsonl");
        let line1 = format!("{}\n", planner_line("2026-12-12T10:00:01Z", 20_000, 0, 500));
        append_bytes(&transcript, line1.as_bytes());

        let mut state = ConversationState::fresh("c1", transcript.to_string_lossy());
        advance_from_transcript(&mut state, &transcript, None, ts("2026-12-12T10:00:02Z"))
            .unwrap();
        assert_eq!(state.transcript_offset, line1.len() as u64);
        assert_eq!(state.prev_ctx, Some(20_000));
        assert_eq!(state.spent_tokens, 500);

        // Overwrite already-processed bytes with garbage to prove the fast path skips them.
        overwrite_prefix_with_garbage(&transcript, line1.len());

        let line2 = format!(
            "{}\n",
            planner_line("2026-12-12T10:00:10Z", 5_000, 25_000, 1_000)
        );
        append_bytes(&transcript, line2.as_bytes());

        advance_from_transcript(&mut state, &transcript, None, ts("2026-12-12T10:00:11Z"))
            .unwrap();
        assert_eq!(state.transcript_offset, (line1.len() + line2.len()) as u64);
        assert_eq!(state.prev_ctx, Some(30_000));
        assert_eq!(state.spent_tokens, 500 + 10_000 + 1_000);
    }

    #[test]
    fn partial_trailing_line_holds_offset_until_newline_arrives() {
        let tmp = tempfile::TempDir::new().unwrap();
        let transcript = tmp.path().join("transcript.jsonl");
        let line1 = format!("{}\n", planner_line("2026-12-12T10:00:01Z", 10_000, 0, 200));
        let partial = planner_line("2026-12-12T10:00:05Z", 22_000, 0, 300);
        append_bytes(&transcript, line1.as_bytes());
        append_bytes(&transcript, partial.as_bytes());

        let mut state = ConversationState::fresh("c1", transcript.to_string_lossy());
        advance_from_transcript(&mut state, &transcript, None, ts("2026-12-12T10:00:06Z"))
            .unwrap();
        assert_eq!(state.transcript_offset, line1.len() as u64);
        assert_eq!(state.prev_ctx, Some(10_000));
        assert_eq!(state.spent_tokens, 200);

        // Completing the line with '\n' allows the next call to consume it cleanly.
        append_bytes(&transcript, b"\n");
        advance_from_transcript(&mut state, &transcript, None, ts("2026-12-12T10:00:07Z"))
            .unwrap();
        assert_eq!(
            state.transcript_offset,
            (line1.len() + partial.len() + 1) as u64
        );
        assert_eq!(state.prev_ctx, Some(22_000));
        assert_eq!(state.spent_tokens, 200 + 12_000 + 300);
    }

    #[test]
    fn handles_mixed_crlf_lf_malformed_json_and_raw_non_utf8_bytes() {
        let tmp = tempfile::TempDir::new().unwrap();
        let transcript = tmp.path().join("transcript.jsonl");

        let mut raw = Vec::new();
        raw.extend_from_slice(
            format!(
                "{}\r\n",
                planner_line("2026-12-12T10:00:01Z", 15_000, 0, 100)
            )
            .as_bytes(),
        );
        raw.extend_from_slice(b"{corrupt json line\r\n");
        // GENERIC line containing invalid raw UTF-8 bytes.
        raw.extend_from_slice(b"{\"type\":\"GENERIC\",\"raw\":\"");
        raw.extend_from_slice(&[0xFF, 0xFE, 0x80]);
        raw.extend_from_slice(b"\"}\n");
        raw.extend_from_slice(
            format!(
                "{}\n",
                planner_line("2026-12-12T10:00:10Z", 25_000, 0, 400)
            )
            .as_bytes(),
        );
        append_bytes(&transcript, &raw);

        let mut state = ConversationState::fresh("c1", transcript.to_string_lossy());
        advance_from_transcript(&mut state, &transcript, None, ts("2026-12-12T10:00:11Z"))
            .unwrap();
        assert_eq!(state.transcript_offset, raw.len() as u64);
        assert_eq!(state.prev_ctx, Some(25_000));
        assert_eq!(state.spent_tokens, 100 + 10_000 + 400);
    }

    #[test]
    fn warm_note_update_resets_without_rescan_and_counts_same_second_step() {
        let tmp = tempfile::TempDir::new().unwrap();
        let transcript = tmp.path().join("transcript.jsonl");
        let line1 = format!("{}\n", planner_line("2026-12-12T10:00:05Z", 50_000, 0, 500));
        append_bytes(&transcript, line1.as_bytes());

        let mut state = ConversationState::fresh("c1", transcript.to_string_lossy());
        advance_from_transcript(&mut state, &transcript, None, ts("2026-12-12T10:00:05.100Z"))
            .unwrap();
        assert_eq!(state.spent_tokens, 500);
        assert_eq!(state.transcript_offset, line1.len() as u64);

        // Mutate processed prefix to verify warm-run note update does NOT rescan from 0.
        overwrite_prefix_with_garbage(&transcript, line1.len());

        // Note updated at 10:00:05.300Z (same second as step 1 and upcoming step 2).
        let note_mtime = ts("2026-12-12T10:00:05.300Z");
        advance_from_transcript(
            &mut state,
            &transcript,
            Some(note_mtime),
            ts("2026-12-12T10:00:05.400Z"),
        )
        .unwrap();
        assert_eq!(state.spent_tokens, 0);
        assert_eq!(state.prev_ctx, Some(50_000));
        assert_eq!(state.baseline_ts_nanos, Some(note_mtime));
        assert_eq!(state.baseline_offset, Some(line1.len() as u64));
        assert_eq!(state.last_seen_note_mtime_nanos, Some(note_mtime));

        // Step 2 appended with 1-second timestamp "10:00:05Z" (earlier subsec than note_mtime!).
        let line2 = format!(
            "{}\n",
            planner_line("2026-12-12T10:00:05Z", 75_000, 0, 1_000)
        );
        append_bytes(&transcript, line2.as_bytes());
        advance_from_transcript(
            &mut state,
            &transcript,
            Some(note_mtime),
            ts("2026-12-12T10:00:05.900Z"),
        )
        .unwrap();
        assert_eq!(state.spent_tokens, 25_000 + 1_000);
        assert_eq!(state.prev_ctx, Some(75_000));
    }

    #[test]
    fn note_deletion_or_backward_mtime_regression_triggers_full_rescan() {
        let tmp = tempfile::TempDir::new().unwrap();
        let transcript = tmp.path().join("transcript.jsonl");

        let t1 = ts("2026-12-12T10:00:10Z");
        let t2 = ts("2026-12-12T10:00:20Z");
        let lines = format!(
            "{}\n{}\n{}\n",
            planner_line("2026-12-12T10:00:05Z", 10_000, 0, 100), // <= T1
            planner_line("2026-12-12T10:00:15Z", 20_000, 0, 200), // between T1 and T2 (+10_200)
            planner_line("2026-12-12T10:00:25Z", 35_000, 0, 300), // > T2 (+15_300)
        );
        append_bytes(&transcript, lines.as_bytes());

        // Initially newest note is T2 -> only step 3 counts (+15_300).
        let mut state = ConversationState::fresh("c1", transcript.to_string_lossy());
        advance_from_transcript(
            &mut state,
            &transcript,
            Some(t2),
            ts("2026-12-12T10:00:30Z"),
        )
        .unwrap();
        assert_eq!(state.spent_tokens, 15_300);
        assert_eq!(state.prev_ctx, Some(35_000));

        // Delete newest note so latest regresses T2 -> T1: must full-rescan and count steps 2 & 3.
        advance_from_transcript(
            &mut state,
            &transcript,
            Some(t1),
            ts("2026-12-12T10:00:31Z"),
        )
        .unwrap();
        assert_eq!(state.spent_tokens, 10_200 + 15_300);
        assert_eq!(state.prev_ctx, Some(35_000));
        assert_eq!(state.baseline_ts_nanos, Some(t1));
        assert_eq!(state.baseline_offset, None);

        // Delete remaining note so latest regresses T1 -> None: must full-rescan from step 0.
        advance_from_transcript(&mut state, &transcript, None, ts("2026-12-12T10:00:32Z"))
            .unwrap();
        assert_eq!(state.spent_tokens, 100 + 10_200 + 15_300);
        assert_eq!(state.baseline_ts_nanos, None);
        assert_eq!(state.baseline_offset, None);
    }

    #[test]
    fn transcript_truncation_and_path_change_trigger_clean_full_rescan() {
        let tmp = tempfile::TempDir::new().unwrap();
        let transcript_a = tmp.path().join("a.jsonl");
        let transcript_b = tmp.path().join("b.jsonl");

        let long_content = format!(
            "{}\n{}\n",
            planner_line("2026-12-12T10:00:01Z", 20_000, 0, 500),
            planner_line("2026-12-12T10:00:10Z", 50_000, 0, 1_000),
        );
        std::fs::write(&transcript_a, &long_content).unwrap();

        let mut state = ConversationState::fresh("c1", transcript_a.to_string_lossy());
        advance_from_transcript(
            &mut state,
            &transcript_a,
            None,
            ts("2026-12-12T10:00:11Z"),
        )
        .unwrap();
        assert_eq!(state.spent_tokens, 31_500);

        // Truncate/rewind transcript_a to a shorter file -> triggers full rescan from offset 0.
        let rewound = format!("{}\n", planner_line("2026-12-12T10:00:02Z", 12_000, 0, 250));
        std::fs::write(&transcript_a, &rewound).unwrap();
        advance_from_transcript(
            &mut state,
            &transcript_a,
            None,
            ts("2026-12-12T10:00:12Z"),
        )
        .unwrap();
        assert_eq!(state.transcript_offset, rewound.len() as u64);
        assert_eq!(state.prev_ctx, Some(12_000));
        assert_eq!(state.spent_tokens, 250);

        // Switching to a different transcript_path triggers full rescan even if longer.
        let other_content = format!(
            "{}\n{}\n",
            planner_line("2026-12-12T10:01:00Z", 30_000, 0, 400),
            planner_line("2026-12-12T10:01:10Z", 38_000, 0, 600),
        );
        std::fs::write(&transcript_b, &other_content).unwrap();
        advance_from_transcript(
            &mut state,
            &transcript_b,
            None,
            ts("2026-12-12T10:01:11Z"),
        )
        .unwrap();
        assert_eq!(state.transcript_path, transcript_b.to_string_lossy());
        assert_eq!(state.transcript_offset, other_content.len() as u64);
        assert_eq!(state.prev_ctx, Some(38_000));
        assert_eq!(state.spent_tokens, 400 + 8_000 + 600);
    }

    #[test]
    fn older_than_processed_note_mtime_triggers_full_rescan() {
        let tmp = tempfile::TempDir::new().unwrap();
        let transcript = tmp.path().join("transcript.jsonl");
        let lines = format!(
            "{}\n{}\n",
            planner_line("2026-12-12T10:00:05Z", 20_000, 0, 200),
            planner_line("2026-12-12T10:00:20Z", 40_000, 0, 400),
        );
        std::fs::write(&transcript, &lines).unwrap();

        let mut state = ConversationState::fresh("c1", transcript.to_string_lossy());
        advance_from_transcript(&mut state, &transcript, None, ts("2026-12-12T10:00:25Z"))
            .unwrap();
        assert_eq!(state.spent_tokens, 200 + 20_000 + 400);
        assert_eq!(
            state.last_processed_ts_nanos,
            Some(ts("2026-12-12T10:00:20Z"))
        );

        // A note suddenly appears with an older mtime (10:00:10Z < last_processed 10:00:20Z),
        // e.g. copied/restored with preserved timestamp: must rescan to recount only step 2.
        let backdated_note = ts("2026-12-12T10:00:10Z");
        advance_from_transcript(
            &mut state,
            &transcript,
            Some(backdated_note),
            ts("2026-12-12T10:00:26Z"),
        )
        .unwrap();
        assert_eq!(state.baseline_ts_nanos, Some(backdated_note));
        assert_eq!(state.prev_ctx, Some(40_000));
        assert_eq!(state.spent_tokens, 20_000 + 400);
    }

    #[test]
    fn partial_line_during_warm_note_update_anchors_baseline_offset_once_newline_arrives() {
        let tmp = tempfile::TempDir::new().unwrap();
        let transcript = tmp.path().join("transcript.jsonl");
        let line1 = format!("{}\n", planner_line("2026-12-12T10:00:01Z", 30_000, 0, 200));
        append_bytes(&transcript, line1.as_bytes());

        let mut state = ConversationState::fresh("c1", transcript.to_string_lossy());
        advance_from_transcript(&mut state, &transcript, None, ts("2026-12-12T10:00:02Z"))
            .unwrap();
        assert_eq!(state.spent_tokens, 200);
        assert_eq!(state.transcript_offset, line1.len() as u64);

        // A partial line is in flight (pre-note timestamp) while a note update occurs.
        let partial_line2 = planner_line("2026-12-12T10:00:05Z", 40_000, 0, 300);
        append_bytes(&transcript, partial_line2.as_bytes());
        let note_mtime = ts("2026-12-12T10:00:05.300Z");

        advance_from_transcript(
            &mut state,
            &transcript,
            Some(note_mtime),
            ts("2026-12-12T10:00:05.400Z"),
        )
        .unwrap();
        // Partial line held back offset, deferred last_seen_note_mtime_nanos, and did not anchor baseline_offset yet.
        assert_eq!(state.transcript_offset, line1.len() as u64);
        assert_eq!(state.baseline_offset, None);
        assert_eq!(state.last_seen_note_mtime_nanos, None);
        assert_eq!(state.spent_tokens, 0);

        // Once '\n' arrives, line2 is evaluated by timestamp (<= note_mtime -> pre-baseline, prev_ctx = 40k),
        // and baseline_offset is anchored at the new EOF.
        append_bytes(&transcript, b"\n");
        let expected_eof = (line1.len() + partial_line2.len() + 1) as u64;
        advance_from_transcript(
            &mut state,
            &transcript,
            Some(note_mtime),
            ts("2026-12-12T10:00:05.500Z"),
        )
        .unwrap();
        assert_eq!(state.transcript_offset, expected_eof);
        assert_eq!(state.prev_ctx, Some(40_000));
        assert_eq!(state.spent_tokens, 0);
        assert_eq!(state.baseline_offset, Some(expected_eof));
        assert_eq!(state.last_seen_note_mtime_nanos, Some(note_mtime));

        // Subsequent same-second PLANNER_RESPONSE starting at baseline_offset IS counted.
        let line3 = format!(
            "{}\n",
            planner_line("2026-12-12T10:00:05Z", 62_000, 0, 500)
        );
        append_bytes(&transcript, line3.as_bytes());
        advance_from_transcript(
            &mut state,
            &transcript,
            Some(note_mtime),
            ts("2026-12-12T10:00:05.900Z"),
        )
        .unwrap();
        assert_eq!(state.prev_ctx, Some(62_000));
        assert_eq!(state.spent_tokens, 22_000 + 500);
    }

    #[test]
    fn future_dated_note_does_not_set_baseline_offset() {
        let tmp = tempfile::TempDir::new().unwrap();
        let transcript = tmp.path().join("transcript.jsonl");
        let line1 = format!("{}\n", planner_line("2026-12-12T10:00:01Z", 20_000, 0, 100));
        append_bytes(&transcript, line1.as_bytes());

        let mut state = ConversationState::fresh("c1", transcript.to_string_lossy());
        let future_note = ts("2026-12-12T11:00:00Z");
        advance_from_transcript(
            &mut state,
            &transcript,
            Some(future_note),
            ts("2026-12-12T10:00:05Z"),
        )
        .unwrap();

        assert_eq!(state.baseline_ts_nanos, Some(future_note));
        assert_eq!(state.baseline_offset, None);
        assert_eq!(state.spent_tokens, 0);

        // Steps still before the future note mtime remain pre-baseline (not counted).
        let line2 = format!("{}\n", planner_line("2026-12-12T10:05:00Z", 50_000, 0, 500));
        append_bytes(&transcript, line2.as_bytes());
        advance_from_transcript(
            &mut state,
            &transcript,
            Some(future_note),
            ts("2026-12-12T10:05:05Z"),
        )
        .unwrap();
        assert_eq!(state.baseline_offset, None);
        assert_eq!(state.prev_ctx, Some(50_000));
        assert_eq!(state.spent_tokens, 0);
    }

    struct SplitMix64(u64);

    impl SplitMix64 {
        fn new(seed: u64) -> Self {
            Self(seed)
        }

        fn next_u64(&mut self) -> u64 {
            self.0 = self.0.wrapping_add(0x9e37_79b9_7f4a_7c15);
            let mut z = self.0;
            z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
            z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
            z ^ (z >> 31)
        }

        fn gen_range(&mut self, upper: u64) -> u64 {
            self.next_u64() % upper
        }
    }

    fn fmt_rfc3339_secs(epoch_secs: i64) -> String {
        DateTime::from_timestamp(epoch_secs, 0)
            .unwrap()
            .to_rfc3339_opts(chrono::SecondsFormat::Secs, true)
    }

    fn build_step_line(
        rng: &mut SplitMix64,
        clock_secs: i64,
        current_ctx: &mut u64,
        kind: u64,
    ) -> Vec<u8> {
        let ts_str = fmt_rfc3339_secs(clock_secs);
        let eol = if rng.gen_range(4) == 0 { "\r\n" } else { "\n" };

        match kind {
            // Normal growth with mixed input + cache_read tokens.
            0 => {
                let delta = 500 + rng.gen_range(14_500);
                *current_ctx = (*current_ctx).max(20_000).saturating_add(delta);
                let cache = if *current_ctx > 1_000 {
                    rng.gen_range(*current_ctx - 500)
                } else {
                    0
                };
                let input = *current_ctx - cache;
                let output = 100 + rng.gen_range(2_000);
                format!("{}{eol}", planner_line(&ts_str, input, cache, output)).into_bytes()
            }
            // Prompt cache miss (cache_read = 0, input = full ctx).
            1 => {
                let delta = 500 + rng.gen_range(8_000);
                *current_ctx = (*current_ctx).max(20_000).saturating_add(delta);
                let output = 100 + rng.gen_range(1_500);
                format!("{}{eol}", planner_line(&ts_str, *current_ctx, 0, output)).into_bytes()
            }
            // Compaction drop (ctx shrinks sharply, cache = 0).
            2 => {
                *current_ctx = 15_000 + rng.gen_range(20_000);
                let output = 200 + rng.gen_range(1_000);
                format!("{}{eol}", planner_line(&ts_str, *current_ctx, 0, output)).into_bytes()
            }
            // Zero-context ERROR / CANCELED step (either null or 0 fields).
            3 => {
                if rng.gen_range(2) == 0 {
                    format!(
                        r#"{{"type":"PLANNER_RESPONSE","status":"CANCELED","created_at":"{ts_str}","input_tokens":null,"cache_read_tokens":null,"output_tokens":null}}{eol}"#
                    )
                    .into_bytes()
                } else {
                    let output = rng.gen_range(100);
                    format!(
                        r#"{{"type":"PLANNER_RESPONSE","status":"ERROR","created_at":"{ts_str}","input_tokens":0,"cache_read_tokens":0,"output_tokens":{output}}}{eol}"#
                    )
                    .into_bytes()
                }
            }
            // Non-PLANNER_RESPONSE / malformed / raw non-UTF8 noise line.
            _ => match rng.gen_range(3) {
                0 => {
                    let mut raw = Vec::new();
                    raw.extend_from_slice(br#"{"type":"GENERIC","payload":""#);
                    raw.extend_from_slice(&[0xFF, 0xFE, 0x80]);
                    raw.extend_from_slice(format!(r#""}}{eol}"#).as_bytes());
                    raw
                }
                1 => format!("{{malformed json line {clock_secs}{eol}").into_bytes(),
                _ => format!(
                    r#"{{"type":"USER_INPUT","created_at":"{ts_str}","input_tokens":99999}}{eol}"#
                )
                .into_bytes(),
            },
        }
    }

    #[test]
    fn differential_incremental_matches_full_rescan_across_seeded_traces() {
        const NUM_SEEDS: u64 = 40;
        const STEPS_PER_SEED: usize = 60;
        const THRESHOLD: u64 = 40_000;

        let tmp = tempfile::TempDir::new().unwrap();
        let mut reminders_fired = 0usize;
        let mut truncations = 0usize;
        let mut note_deletes = 0usize;
        let mut partial_lines = 0usize;

        for seed in 0..NUM_SEEDS {
            let mut rng = SplitMix64::new(0x5eed_cafe_0000_0000 ^ seed);
            let transcript = tmp.path().join(format!("diff_{seed}.jsonl"));
            std::fs::write(&transcript, b"").unwrap();

            let mut inc_state =
                ConversationState::fresh(format!("diff-{seed}"), transcript.to_string_lossy());
            let mut clock_secs: i64 = 1_797_069_600; // 2026-12-12T10:00:00Z
            let mut current_ctx: u64 = 25_000;
            let mut note_mtimes: Vec<i64> = Vec::new();
            let mut committed_offsets: Vec<usize> = vec![0];
            let mut file_bytes: Vec<u8> = Vec::new();
            let mut pending_partial = false;

            for step_idx in 0..STEPS_PER_SEED {
                if pending_partial {
                    match rng.gen_range(10) {
                        // Complete the pending partial line with '\n'.
                        0..=5 => {
                            append_bytes(&transcript, b"\n");
                            file_bytes.push(b'\n');
                            committed_offsets.push(file_bytes.len());
                            pending_partial = false;
                        }
                        // Advance note while partial line is still in flight (strictly after partial's ts).
                        6..=7 => {
                            clock_secs += 1 + rng.gen_range(2) as i64;
                            let note_ts =
                                clock_secs * 1_000_000_000 + (rng.gen_range(400) as i64) * 1_000_000;
                            note_mtimes.push(note_ts);
                        }
                        // Leave partial line unfinished for another invocation (no-op).
                        _ => {}
                    }
                } else {
                    match rng.gen_range(100) {
                        // Normal step (30%)
                        0..=29 => {
                            clock_secs += 1 + rng.gen_range(3) as i64;
                            let line = build_step_line(&mut rng, clock_secs, &mut current_ctx, 0);
                            append_bytes(&transcript, &line);
                            file_bytes.extend_from_slice(&line);
                            committed_offsets.push(file_bytes.len());
                        }
                        // Cache miss (10%)
                        30..=39 => {
                            clock_secs += 1 + rng.gen_range(2) as i64;
                            let line = build_step_line(&mut rng, clock_secs, &mut current_ctx, 1);
                            append_bytes(&transcript, &line);
                            file_bytes.extend_from_slice(&line);
                            committed_offsets.push(file_bytes.len());
                        }
                        // Compaction drop (8%)
                        40..=47 => {
                            clock_secs += 1 + rng.gen_range(2) as i64;
                            let line = build_step_line(&mut rng, clock_secs, &mut current_ctx, 2);
                            append_bytes(&transcript, &line);
                            file_bytes.extend_from_slice(&line);
                            committed_offsets.push(file_bytes.len());
                        }
                        // Zero-context ERROR / CANCELED step (8%)
                        48..=55 => {
                            clock_secs += 1 + rng.gen_range(2) as i64;
                            let line = build_step_line(&mut rng, clock_secs, &mut current_ctx, 3);
                            append_bytes(&transcript, &line);
                            file_bytes.extend_from_slice(&line);
                            committed_offsets.push(file_bytes.len());
                        }
                        // Noise line: GENERIC non-UTF8, malformed JSON, USER_INPUT (10%)
                        56..=65 => {
                            clock_secs += 1;
                            let line = build_step_line(&mut rng, clock_secs, &mut current_ctx, 4);
                            append_bytes(&transcript, &line);
                            file_bytes.extend_from_slice(&line);
                            committed_offsets.push(file_bytes.len());
                        }
                        // Partial trailing line without '\n' (10%)
                        66..=75 => {
                            clock_secs += 1 + rng.gen_range(2) as i64;
                            let mut line =
                                build_step_line(&mut rng, clock_secs, &mut current_ctx, 0);
                            while line.ends_with(b"\n") || line.ends_with(b"\r") {
                                line.pop();
                            }
                            append_bytes(&transcript, &line);
                            file_bytes.extend_from_slice(&line);
                            pending_partial = true;
                            partial_lines += 1;
                        }
                        // Note create/update strictly after all prior steps (10%)
                        76..=85 => {
                            clock_secs += 1 + rng.gen_range(2) as i64;
                            let note_ts =
                                clock_secs * 1_000_000_000 + (rng.gen_range(400) as i64) * 1_000_000;
                            note_mtimes.push(note_ts);
                        }
                        // Note deletion / mtime regression (7%)
                        86..=92 => {
                            if note_mtimes.pop().is_some() {
                                note_deletes += 1;
                            }
                        }
                        // Transcript truncation / rewind to an earlier valid prefix (7%)
                        _ => {
                            let target_idx = rng.gen_range(committed_offsets.len() as u64) as usize;
                            let target_len = committed_offsets[target_idx];
                            if target_len < file_bytes.len() {
                                truncations += 1;
                            }
                            file_bytes.truncate(target_len);
                            committed_offsets.truncate(target_idx + 1);
                            std::fs::write(&transcript, &file_bytes).unwrap();
                        }
                    }
                }

                let latest_note = note_mtimes.last().copied();
                let now_nanos = clock_secs * 1_000_000_000 + 500_000_000;

                advance_from_transcript(&mut inc_state, &transcript, latest_note, now_nanos)
                    .unwrap();

                let mut fresh_state = ConversationState::fresh(
                    format!("diff-{seed}"),
                    transcript.to_string_lossy(),
                );
                fresh_state.last_reminded_at_nanos = inc_state.last_reminded_at_nanos;
                advance_from_transcript(&mut fresh_state, &transcript, latest_note, now_nanos)
                    .unwrap();

                assert_eq!(
                    inc_state.spent_tokens, fresh_state.spent_tokens,
                    "seed={seed} step={step_idx}: spent_tokens mismatch"
                );
                assert_eq!(
                    inc_state.prev_ctx, fresh_state.prev_ctx,
                    "seed={seed} step={step_idx}: prev_ctx mismatch"
                );
                assert_eq!(
                    inc_state.last_output_tokens, fresh_state.last_output_tokens,
                    "seed={seed} step={step_idx}: last_output_tokens mismatch"
                );
                assert_eq!(
                    inc_state.estimated_next_ctx(),
                    fresh_state.estimated_next_ctx(),
                    "seed={seed} step={step_idx}: estimated_next_ctx mismatch"
                );
                assert_eq!(
                    inc_state.transcript_offset, fresh_state.transcript_offset,
                    "seed={seed} step={step_idx}: transcript_offset mismatch"
                );
                assert_eq!(
                    inc_state.last_processed_ts_nanos, fresh_state.last_processed_ts_nanos,
                    "seed={seed} step={step_idx}: last_processed_ts_nanos mismatch"
                );
                assert_eq!(
                    inc_state.spent_tokens > THRESHOLD,
                    fresh_state.spent_tokens > THRESHOLD,
                    "seed={seed} step={step_idx}: threshold decision mismatch"
                );

                // Simulate reminder trigger when threshold exceeded on a clean line boundary.
                if inc_state.spent_tokens > THRESHOLD && !pending_partial {
                    reminders_fired += 1;
                    let reminded_ts = inc_state
                        .last_processed_ts_nanos
                        .map_or(now_nanos, |last| now_nanos.max(last));
                    inc_state.last_reminded_at_nanos = Some(reminded_ts);
                    inc_state.baseline_ts_nanos = Some(
                        inc_state
                            .baseline_ts_nanos
                            .map_or(reminded_ts, |b| b.max(reminded_ts)),
                    );
                    inc_state.baseline_offset = Some(inc_state.transcript_offset);
                    inc_state.spent_tokens = 0;

                    let mut post_reminder_fresh = ConversationState::fresh(
                        format!("diff-{seed}"),
                        transcript.to_string_lossy(),
                    );
                    post_reminder_fresh.last_reminded_at_nanos = Some(reminded_ts);
                    advance_from_transcript(
                        &mut post_reminder_fresh,
                        &transcript,
                        latest_note,
                        now_nanos,
                    )
                    .unwrap();

                    assert_eq!(
                        inc_state.spent_tokens, post_reminder_fresh.spent_tokens,
                        "seed={seed} step={step_idx}: post-reminder spent_tokens mismatch"
                    );
                    assert_eq!(
                        inc_state.prev_ctx, post_reminder_fresh.prev_ctx,
                        "seed={seed} step={step_idx}: post-reminder prev_ctx mismatch"
                    );
                    assert_eq!(
                        inc_state.last_output_tokens, post_reminder_fresh.last_output_tokens,
                        "seed={seed} step={step_idx}: post-reminder last_output_tokens mismatch"
                    );
                    assert_eq!(
                        inc_state.estimated_next_ctx(),
                        post_reminder_fresh.estimated_next_ctx(),
                        "seed={seed} step={step_idx}: post-reminder estimated_next_ctx mismatch"
                    );
                }
            }
        }

        assert!(reminders_fired > 0, "expected reminders to fire in traces");
        assert!(truncations > 0, "expected truncations in traces");
        assert!(note_deletes > 0, "expected note deletions in traces");
        assert!(partial_lines > 0, "expected partial lines in traces");
    }

    #[test]
    fn same_second_interleaved_reminders_notes_and_partial_lines_match_oracle() {
        let tmp = tempfile::TempDir::new().unwrap();
        let transcript = tmp.path().join("same_second.jsonl");

        // Step 0 + Step 1 at 10:00:05Z -> spent = 500 + (85_000 - 40_000) + 1_000 = 46_500.
        let s0 = format!("{}\n", planner_line("2026-12-12T10:00:05Z", 40_000, 0, 500));
        let s1 = format!(
            "{}\n",
            planner_line("2026-12-12T10:00:05Z", 45_000, 40_000, 1_000)
        );
        append_bytes(&transcript, s0.as_bytes());
        append_bytes(&transcript, s1.as_bytes());

        let mut state = ConversationState::fresh("same-sec", transcript.to_string_lossy());
        advance_from_transcript(&mut state, &transcript, None, ts("2026-12-12T10:00:05.150Z"))
            .unwrap();
        assert_eq!(state.spent_tokens, 46_500);
        assert_eq!(state.prev_ctx, Some(85_000));

        // Simulate same-second reminder firing at 10:00:05.200Z.
        let reminder_ts = ts("2026-12-12T10:00:05.200Z");
        state.last_reminded_at_nanos = Some(reminder_ts);
        state.baseline_ts_nanos = Some(reminder_ts);
        state.baseline_offset = Some(state.transcript_offset);
        state.spent_tokens = 0;

        // Step 2 appended at 10:00:05Z (same second as reminder, subsec 0 < 200ms).
        let s2 = format!(
            "{}\n",
            planner_line("2026-12-12T10:00:05Z", 20_000, 85_000, 800)
        );
        append_bytes(&transcript, s2.as_bytes());
        advance_from_transcript(&mut state, &transcript, None, ts("2026-12-12T10:00:05.300Z"))
            .unwrap();
        // Ground-truth oracle: +20_000 ctx delta + 800 output = 20_800.
        assert_eq!(state.spent_tokens, 20_800);
        assert_eq!(state.prev_ctx, Some(105_000));

        // Contrast: a timestamp-only cold rescan loses Step 2 because 10:00:05.000Z <= 10:00:05.200Z.
        let mut cold_ts_only = ConversationState::fresh("same-sec", transcript.to_string_lossy());
        cold_ts_only.last_reminded_at_nanos = Some(reminder_ts);
        advance_from_transcript(
            &mut cold_ts_only,
            &transcript,
            None,
            ts("2026-12-12T10:00:05.300Z"),
        )
        .unwrap();
        assert_eq!(cold_ts_only.spent_tokens, 0);

        // Partial Step 3 arrives without '\n' while a note is updated at 10:00:05.400Z.
        let s3_partial = planner_line("2026-12-12T10:00:05Z", 10_000, 105_000, 200);
        append_bytes(&transcript, s3_partial.as_bytes());
        let note_ts = ts("2026-12-12T10:00:05.400Z");
        advance_from_transcript(
            &mut state,
            &transcript,
            Some(note_ts),
            ts("2026-12-12T10:00:05.450Z"),
        )
        .unwrap();
        assert_eq!(state.spent_tokens, 0);
        assert_eq!(state.baseline_offset, None);
        assert_eq!(state.last_seen_note_mtime_nanos, None);

        // '\n' arrives for Step 3: Step 3 (10:00:05.000Z <= 10:00:05.400Z) updates prev_ctx only
        // and baseline_offset anchors at EOF after Step 3.
        append_bytes(&transcript, b"\n");
        advance_from_transcript(
            &mut state,
            &transcript,
            Some(note_ts),
            ts("2026-12-12T10:00:05.500Z"),
        )
        .unwrap();
        assert_eq!(state.spent_tokens, 0);
        assert_eq!(state.prev_ctx, Some(115_000));
        assert_eq!(state.baseline_offset, Some(state.transcript_offset));
        assert_eq!(state.last_seen_note_mtime_nanos, Some(note_ts));

        // Step 4 appended at 10:00:05Z (same second as note_ts 10:00:05.400Z!).
        let s4 = format!(
            "{}\n",
            planner_line("2026-12-12T10:00:05Z", 25_000, 115_000, 1_000)
        );
        append_bytes(&transcript, s4.as_bytes());
        advance_from_transcript(
            &mut state,
            &transcript,
            Some(note_ts),
            ts("2026-12-12T10:00:05.800Z"),
        )
        .unwrap();
        // Ground-truth oracle: +25_000 ctx delta + 1_000 output = 26_000.
        assert_eq!(state.spent_tokens, 26_000);
        assert_eq!(state.prev_ctx, Some(140_000));

        // Step 5 appended in the next second (10:00:06Z): +20_000 ctx delta + 500 output.
        let s5 = format!(
            "{}\n",
            planner_line("2026-12-12T10:00:06Z", 20_000, 140_000, 500)
        );
        append_bytes(&transcript, s5.as_bytes());
        advance_from_transcript(
            &mut state,
            &transcript,
            Some(note_ts),
            ts("2026-12-12T10:00:06.200Z"),
        )
        .unwrap();
        assert_eq!(state.spent_tokens, 26_000 + 20_000 + 500);
        assert_eq!(state.prev_ctx, Some(160_000));
    }

    #[test]
    fn tracks_last_output_tokens_across_baseline_zero_ctx_compaction_and_full_rescan() {
        // Pre-baseline and post-baseline ctx > 0 steps update last_output_tokens;
        // ctx == 0 steps preserve it; compaction drops update it.
        let mut state = ConversationState::fresh("out-track", "/t.jsonl");
        state.baseline_ts_nanos = Some(ts("2026-12-12T10:00:10Z"));

        // Pre-baseline ctx > 0 updates prev_ctx and last_output_tokens.
        apply_planner_step(
            &mut state,
            &ParsedPlannerStep {
                created_at_nanos: ts("2026-12-12T10:00:05Z"),
                input_tokens: 40_000,
                cache_read_tokens: 0,
                output_tokens: 1_200,
            },
            0,
        );
        assert_eq!(state.prev_ctx, Some(40_000));
        assert_eq!(state.last_output_tokens, 1_200);
        assert_eq!(state.estimated_next_ctx(), Some(41_200));

        // Pre-baseline ctx == 0 preserves both prev_ctx and last_output_tokens.
        apply_planner_step(
            &mut state,
            &ParsedPlannerStep {
                created_at_nanos: ts("2026-12-12T10:00:08Z"),
                input_tokens: 0,
                cache_read_tokens: 0,
                output_tokens: 77,
            },
            100,
        );
        assert_eq!(state.prev_ctx, Some(40_000));
        assert_eq!(state.last_output_tokens, 1_200);
        assert_eq!(state.spent_tokens, 0);

        // Post-baseline ctx > 0 updates last_output_tokens.
        apply_planner_step(
            &mut state,
            &ParsedPlannerStep {
                created_at_nanos: ts("2026-12-12T10:00:15Z"),
                input_tokens: 10_000,
                cache_read_tokens: 40_000,
                output_tokens: 2_400,
            },
            200,
        );
        assert_eq!(state.prev_ctx, Some(50_000));
        assert_eq!(state.last_output_tokens, 2_400);
        assert_eq!(state.estimated_next_ctx(), Some(52_400));

        // Post-baseline ctx == 0 (errored/canceled) adds output_tokens to spent_tokens
        // but leaves prev_ctx and last_output_tokens unchanged.
        apply_planner_step(
            &mut state,
            &ParsedPlannerStep {
                created_at_nanos: ts("2026-12-12T10:00:16Z"),
                input_tokens: 0,
                cache_read_tokens: 0,
                output_tokens: 50,
            },
            300,
        );
        assert_eq!(state.prev_ctx, Some(50_000));
        assert_eq!(state.last_output_tokens, 2_400);
        assert_eq!(state.spent_tokens, 10_000 + 2_400 + 50);

        // Compaction drop (ctx shrinks from 50k to 18k) updates both prev_ctx and last_output_tokens.
        apply_planner_step(
            &mut state,
            &ParsedPlannerStep {
                created_at_nanos: ts("2026-12-12T10:00:20Z"),
                input_tokens: 18_000,
                cache_read_tokens: 0,
                output_tokens: 650,
            },
            400,
        );
        assert_eq!(state.prev_ctx, Some(18_000));
        assert_eq!(state.last_output_tokens, 650);
        assert_eq!(state.estimated_next_ctx(), Some(18_650));

        // Full rescan resets last_output_tokens to 0 when the rewound transcript has no ctx > 0 steps.
        let tmp = tempfile::TempDir::new().unwrap();
        let transcript = tmp.path().join("rescan.jsonl");
        let initial = format!(
            "{}\n{}\n",
            planner_line("2026-12-12T10:00:01Z", 100_000, 0, 3_500),
            planner_line("2026-12-12T10:00:05Z", 120_000, 0, 4_200),
        );
        std::fs::write(&transcript, &initial).unwrap();

        let mut file_state = ConversationState::fresh("rescan-out", transcript.to_string_lossy());
        advance_from_transcript(
            &mut file_state,
            &transcript,
            None,
            ts("2026-12-12T10:00:06Z"),
        )
        .unwrap();
        assert_eq!(file_state.last_output_tokens, 4_200);
        assert_eq!(file_state.estimated_next_ctx(), Some(124_200));

        // Truncate to a file containing only a ctx == 0 step: full rescan must clear last_output_tokens.
        let zero_ctx_only = format!("{}\n", planner_line("2026-12-12T10:00:07Z", 0, 0, 99));
        std::fs::write(&transcript, &zero_ctx_only).unwrap();
        let outcome = advance_from_transcript(
            &mut file_state,
            &transcript,
            None,
            ts("2026-12-12T10:00:08Z"),
        )
        .unwrap();
        assert!(outcome.transcript_reset);
        assert_eq!(file_state.prev_ctx, None);
        assert_eq!(file_state.last_output_tokens, 0);
        assert_eq!(file_state.estimated_next_ctx(), None);
        assert_eq!(file_state.spent_tokens, 99);
    }

    #[test]
    fn transcript_reset_flag_distinguishes_transcript_resets_from_baseline_rescans_and_preserves_urgent_state() {
        use super::super::state::UrgentCycleState;

        let tmp = tempfile::TempDir::new().unwrap();
        let transcript_a = tmp.path().join("a.jsonl");
        let transcript_b = tmp.path().join("b.jsonl");

        let t1 = ts("2026-12-12T10:00:10Z");
        let t2 = ts("2026-12-12T10:00:20Z");
        let lines = format!(
            "{}\n{}\n{}\n",
            planner_line("2026-12-12T10:00:05Z", 100_000, 0, 500),
            planner_line("2026-12-12T10:00:15Z", 200_000, 0, 600),
            planner_line("2026-12-12T10:00:25Z", 300_000, 0, 700),
        );
        std::fs::write(&transcript_a, &lines).unwrap();

        let mut state = ConversationState::fresh("reset-flag", transcript_a.to_string_lossy());
        state.urgent_state = UrgentCycleState::Active {
            baseline_note_mtime_nanos: Some(t1),
        };

        // Normal initial scan on matching path: not a transcript reset.
        let out_initial = advance_from_transcript(
            &mut state,
            &transcript_a,
            Some(t2),
            ts("2026-12-12T10:00:30Z"),
        )
        .unwrap();
        assert!(!out_initial.transcript_reset);
        assert_eq!(
            state.urgent_state,
            UrgentCycleState::Active {
                baseline_note_mtime_nanos: Some(t1),
            }
        );

        // Note deletion / mtime regression (t2 -> t1) triggers full rescan, but transcript_reset is false.
        let out_note_del = advance_from_transcript(
            &mut state,
            &transcript_a,
            Some(t1),
            ts("2026-12-12T10:00:31Z"),
        )
        .unwrap();
        assert!(!out_note_del.transcript_reset);
        assert_eq!(state.last_output_tokens, 700);
        assert_eq!(
            state.urgent_state,
            UrgentCycleState::Active {
                baseline_note_mtime_nanos: Some(t1),
            }
        );

        // Older-than-processed note baseline rescan (t1 -> t_mid where t_mid < last_processed 10:00:25Z):
        // triggers full rescan, but transcript_reset is false.
        let t_mid = ts("2026-12-12T10:00:18Z");
        let out_older_note = advance_from_transcript(
            &mut state,
            &transcript_a,
            Some(t_mid),
            ts("2026-12-12T10:00:32Z"),
        )
        .unwrap();
        assert!(!out_older_note.transcript_reset);
        assert_eq!(state.last_output_tokens, 700);
        assert_eq!(
            state.urgent_state,
            UrgentCycleState::Active {
                baseline_note_mtime_nanos: Some(t1),
            }
        );

        // Truncating transcript_a sets transcript_reset = true (while still leaving urgent_state untouched).
        state.urgent_state = UrgentCycleState::Flushed;
        let shorter = format!("{}\n", planner_line("2026-12-12T10:00:05Z", 50_000, 0, 250));
        std::fs::write(&transcript_a, &shorter).unwrap();
        let out_trunc = advance_from_transcript(
            &mut state,
            &transcript_a,
            Some(t_mid),
            ts("2026-12-12T10:00:33Z"),
        )
        .unwrap();
        assert!(out_trunc.transcript_reset);
        assert_eq!(state.last_output_tokens, 250);
        assert_eq!(state.urgent_state, UrgentCycleState::Flushed);

        // Switching transcript_path sets transcript_reset = true (even if new file is longer)
        // and leaves urgent_state untouched.
        std::fs::write(&transcript_b, &lines).unwrap();
        let out_path_change = advance_from_transcript(
            &mut state,
            &transcript_b,
            Some(t_mid),
            ts("2026-12-12T10:00:34Z"),
        )
        .unwrap();
        assert!(out_path_change.transcript_reset);
        assert_eq!(state.last_output_tokens, 700);
        assert_eq!(state.urgent_state, UrgentCycleState::Flushed);
    }
}
