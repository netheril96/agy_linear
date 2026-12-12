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
}
