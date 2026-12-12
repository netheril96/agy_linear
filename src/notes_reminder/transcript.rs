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
/// - Pre-baseline steps update `prev_ctx` only when `ctx > 0` without adding to `spent_tokens`.
/// - Post-baseline steps with `ctx > 0` add `ctx.saturating_sub(prev) + output_tokens` when
///   `prev_ctx` is already anchored, or anchor `prev_ctx` and add only `output_tokens` on the
///   first non-zero context step.
/// - Post-baseline steps with `ctx == 0` (e.g., errored/canceled steps) add `output_tokens`
///   without overwriting `prev_ctx`.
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
    } else {
        state.spent_tokens = state.spent_tokens.saturating_add(step.output_tokens);
    }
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
) -> anyhow::Result<()> {
    let mut file = File::open(transcript_path)
        .with_context(|| format!("failed to open transcript {}", transcript_path.display()))?;
    let file_len = file
        .metadata()
        .with_context(|| format!("failed to stat transcript {}", transcript_path.display()))?
        .len();

    let path_str = transcript_path.to_string_lossy();
    let effective_baseline = latest_note_mtime_nanos.max(state.last_reminded_at_nanos);

    let needs_full_rescan = state.transcript_path != path_str
        || file_len < state.transcript_offset
        || effective_baseline < state.baseline_ts_nanos
        || (effective_baseline > state.baseline_ts_nanos
            && effective_baseline < state.last_processed_ts_nanos);

    if needs_full_rescan {
        state.transcript_path = path_str.into_owned();
        state.transcript_offset = 0;
        state.last_processed_ts_nanos = None;
        state.prev_ctx = None;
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

    Ok(())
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
}
