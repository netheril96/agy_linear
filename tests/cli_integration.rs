use std::fs::{self, File, OpenOptions};
use std::io::Write;
use std::path::Path;
use std::process::{Command, Output, Stdio};
use std::thread;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use rsy_linear::notes_reminder::{
    REMINDER_MESSAGE, URGENT_REMINDER_MESSAGE,
    state::{self, UrgentCycleState},
};
use tempfile::TempDir;

const BIN_PATH: &str = env!("CARGO_BIN_EXE_rsy-linear");

fn append_planner_step(
    path: &Path,
    created_at: &str,
    input_tokens: u64,
    cache_read_tokens: u64,
    output_tokens: u64,
) {
    let mut file = OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)
        .unwrap();
    writeln!(
        file,
        r#"{{"type":"PLANNER_RESPONSE","created_at":"{created_at}","input_tokens":{input_tokens},"cache_read_tokens":{cache_read_tokens},"output_tokens":{output_tokens}}}"#
    )
    .unwrap();
}

fn run_bin(args: &[&str], stdin_bytes: &[u8], envs: &[(&str, &str)], cwd: Option<&Path>) -> Output {
    let mut cmd = Command::new(BIN_PATH);
    cmd.args(args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    if let Some(dir) = cwd {
        cmd.current_dir(dir);
    }
    for (key, val) in envs {
        cmd.env(key, val);
    }

    let mut child = cmd.spawn().unwrap();
    if let Some(mut stdin) = child.stdin.take() {
        stdin.write_all(stdin_bytes).unwrap();
    }
    child.wait_with_output().unwrap()
}

fn hook_payload(conv_id: &str, transcript: &Path, artifacts: &Path) -> Vec<u8> {
    serde_json::to_vec(&serde_json::json!({
        "conversationId": conv_id,
        "transcriptPath": transcript.to_string_lossy(),
        "artifactDirectoryPath": artifacts.to_string_lossy(),
        "invocationNum": 1,
        "initialNumSteps": 0
    }))
    .unwrap()
}

#[test]
fn under_threshold_emits_empty_json_and_persists_cbor_under_plugin_data() {
    let tmp = TempDir::new().unwrap();
    let plugin_data = tmp.path().join("plugin_data");
    let artifacts = tmp.path().join("artifacts");
    fs::create_dir_all(&artifacts).unwrap();
    let transcript = tmp.path().join("transcript.jsonl");

    append_planner_step(&transcript, "2026-01-01T10:00:01Z", 20_000, 0, 500);
    append_planner_step(&transcript, "2026-01-01T10:00:05Z", 10_000, 20_000, 500);

    let payload = hook_payload("cli-under", &transcript, &artifacts);
    let plugin_data_str = plugin_data.to_string_lossy().into_owned();
    let out = run_bin(
        &["notes-reminder"],
        &payload,
        &[("PLUGIN_DATA", &plugin_data_str)],
        None,
    );

    assert!(out.status.success(), "stderr: {}", String::from_utf8_lossy(&out.stderr));
    assert_eq!(String::from_utf8(out.stdout).unwrap().trim(), "{}");

    let cbor_path = plugin_data.join("notes-reminder").join("cli-under.cbor");
    assert!(cbor_path.is_file());
    let loaded = state::load_state(&cbor_path).unwrap();
    assert_eq!(loaded.spent_tokens, 11_000);
}

#[test]
fn over_threshold_triggers_debounces_and_resets_after_note_update() {
    let tmp = TempDir::new().unwrap();
    let plugin_data = tmp.path().join("plugin_data");
    let artifacts = tmp.path().join("artifacts");
    fs::create_dir_all(&artifacts).unwrap();
    let transcript = tmp.path().join("transcript.jsonl");
    let plugin_data_str = plugin_data.to_string_lossy().into_owned();

    // Spend > 40k tokens.
    append_planner_step(&transcript, "2026-01-01T10:00:01Z", 20_000, 0, 500);
    append_planner_step(&transcript, "2026-01-01T10:00:10Z", 42_000, 20_000, 500);

    let payload = hook_payload("cli-over", &transcript, &artifacts);
    let out1 = run_bin(
        &["notes-reminder"],
        &payload,
        &[("PLUGIN_DATA", &plugin_data_str)],
        None,
    );
    assert!(out1.status.success());
    let stdout1 = String::from_utf8(out1.stdout).unwrap();
    let parsed: serde_json::Value = serde_json::from_str(stdout1.trim()).unwrap();
    assert_eq!(
        parsed,
        serde_json::json!({
            "injectSteps": [
                {
                    "systemMessage": {
                        "systemMessage": REMINDER_MESSAGE
                    }
                }
            ]
        })
    );

    // Immediate second run is debounced -> {}.
    let out2 = run_bin(
        &["notes-reminder"],
        &payload,
        &[("PLUGIN_DATA", &plugin_data_str)],
        None,
    );
    assert!(out2.status.success());
    assert_eq!(String::from_utf8(out2.stdout).unwrap().trim(), "{}");

    // Spend 30k tokens after reminder (under threshold).
    append_planner_step(&transcript, "2026-01-01T10:00:20Z", 29_500, 62_000, 500);
    let out3 = run_bin(
        &["notes-reminder"],
        &payload,
        &[("PLUGIN_DATA", &plugin_data_str)],
        None,
    );
    assert!(out3.status.success());
    assert_eq!(String::from_utf8(out3.stdout).unwrap().trim(), "{}");

    // Write a *.notes.md file with a 2-second-aligned whole-second mtime strictly after
    // last_reminded_at_nanos (immune to coarse-grained FS mtime truncation) and wait until
    // wall-clock time has passed it so baseline_offset is anchored on the warm run.
    let cbor_path = plugin_data.join("notes-reminder").join("cli-over.cbor");
    let reminded_nanos = state::load_state(&cbor_path)
        .unwrap()
        .last_reminded_at_nanos
        .unwrap();
    let reminded_secs = (reminded_nanos / 1_000_000_000) as u64;
    let note_mtime_secs = ((reminded_secs / 2) + 1) * 2;
    let note_time = UNIX_EPOCH + Duration::from_secs(note_mtime_secs);

    let note_path = artifacts.join("findings.notes.md");
    let mut note_file = File::create(&note_path).unwrap();
    note_file.write_all(b"- flushed finding\n").unwrap();
    note_file.set_modified(note_time).unwrap();
    drop(note_file);

    let target_now = note_time + Duration::from_millis(50);
    if let Ok(wait) = target_now.duration_since(SystemTime::now()) {
        thread::sleep(wait);
    }

    // Warm hook run sees the new note and resets spent_tokens to 0.
    let out4 = run_bin(
        &["notes-reminder"],
        &payload,
        &[("PLUGIN_DATA", &plugin_data_str)],
        None,
    );
    assert!(out4.status.success());
    assert_eq!(String::from_utf8(out4.stdout).unwrap().trim(), "{}");
    assert_eq!(state::load_state(&cbor_path).unwrap().spent_tokens, 0);

    // Adding 25k after note update stays under 40k (would have been 55k without reset).
    append_planner_step(&transcript, "2026-01-01T10:00:30Z", 24_500, 91_500, 500);
    let out5 = run_bin(
        &["notes-reminder"],
        &payload,
        &[("PLUGIN_DATA", &plugin_data_str)],
        None,
    );
    assert!(out5.status.success());
    assert_eq!(String::from_utf8(out5.stdout).unwrap().trim(), "{}");
    assert_eq!(state::load_state(&cbor_path).unwrap().spent_tokens, 25_000);
}

#[test]
fn threshold_and_state_dir_flags_override_defaults_and_plugin_data() {
    let tmp = TempDir::new().unwrap();
    let plugin_data = tmp.path().join("plugin_data");
    let custom_state_dir = tmp.path().join("custom_state");
    let artifacts = tmp.path().join("artifacts");
    fs::create_dir_all(&artifacts).unwrap();
    let transcript = tmp.path().join("transcript.jsonl");

    // 6,000 spent tokens: below default 40,000, above custom --threshold 5000.
    append_planner_step(&transcript, "2026-01-01T10:00:01Z", 20_000, 0, 0);
    append_planner_step(&transcript, "2026-01-01T10:00:05Z", 5_500, 20_000, 500);

    let payload = hook_payload("cli-flags", &transcript, &artifacts);
    let plugin_data_str = plugin_data.to_string_lossy().into_owned();
    let custom_state_str = custom_state_dir.to_string_lossy().into_owned();
    let out = run_bin(
        &[
            "notes-reminder",
            "--threshold",
            "5000",
            "--state-dir",
            &custom_state_str,
        ],
        &payload,
        &[("PLUGIN_DATA", &plugin_data_str)],
        None,
    );

    assert!(out.status.success());
    let stdout = String::from_utf8(out.stdout).unwrap();
    let parsed: serde_json::Value = serde_json::from_str(stdout.trim()).unwrap();
    assert_eq!(
        parsed["injectSteps"][0]["systemMessage"]["systemMessage"],
        REMINDER_MESSAGE
    );

    assert!(custom_state_dir.join("cli-flags.cbor").is_file());
    assert!(!plugin_data.exists());
}

#[test]
fn empty_plugin_data_falls_back_to_home_dir_and_never_writes_to_cwd() {
    let tmp = TempDir::new().unwrap();
    let temp_home = tmp.path().join("home");
    let temp_cwd = tmp.path().join("cwd");
    let artifacts = tmp.path().join("artifacts");
    fs::create_dir_all(&temp_home).unwrap();
    fs::create_dir_all(&temp_cwd).unwrap();
    fs::create_dir_all(&artifacts).unwrap();
    let transcript = tmp.path().join("transcript.jsonl");

    append_planner_step(&transcript, "2026-01-01T10:00:01Z", 20_000, 0, 250);

    let payload = hook_payload("cli-empty-env", &transcript, &artifacts);
    let home_str = temp_home.to_string_lossy().into_owned();
    let out = run_bin(
        &["notes-reminder"],
        &payload,
        &[
            ("PLUGIN_DATA", ""),
            ("HOME", &home_str),
            ("USERPROFILE", &home_str),
        ],
        Some(&temp_cwd),
    );

    assert!(out.status.success());
    assert_eq!(String::from_utf8(out.stdout).unwrap().trim(), "{}");

    let expected_cbor = temp_home
        .join(".gemini")
        .join("antigravity")
        .join("plugin_data")
        .join("rsy-linear")
        .join("notes-reminder")
        .join("cli-empty-env.cbor");
    assert!(expected_cbor.is_file());

    // Confirm nothing was created in CWD.
    assert_eq!(fs::read_dir(&temp_cwd).unwrap().count(), 0);
}

#[test]
fn fails_open_on_empty_invalid_json_and_missing_transcript() {
    let tmp = TempDir::new().unwrap();
    let state_dir = tmp.path().join("state");
    let state_dir_str = state_dir.to_string_lossy().into_owned();
    let args = ["notes-reminder", "--state-dir", &state_dir_str];

    // Empty stdin.
    let empty_out = run_bin(&args, b"", &[], None);
    assert!(empty_out.status.success());
    assert_eq!(String::from_utf8(empty_out.stdout).unwrap().trim(), "{}");

    // Malformed JSON stdin.
    let bad_json_out = run_bin(&args, b"{not valid json", &[], None);
    assert!(bad_json_out.status.success());
    assert_eq!(String::from_utf8(bad_json_out.stdout).unwrap().trim(), "{}");

    // Missing transcript file.
    let missing_payload = hook_payload(
        "missing-conv",
        &tmp.path().join("does-not-exist.jsonl"),
        &tmp.path().join("no-artifacts"),
    );
    let missing_out = run_bin(&args, &missing_payload, &[], None);
    assert!(missing_out.status.success());
    assert_eq!(String::from_utf8(missing_out.stdout).unwrap().trim(), "{}");
}

#[test]
fn urgent_flags_fail_fast_on_zero_values_and_orphan_interval() {
    let invalid_cases: &[&[&str]] = &[
        &["notes-reminder", "--urgent-ctx", "0"],
        &[
            "notes-reminder",
            "--urgent-ctx",
            "490000",
            "--urgent-interval",
            "0",
        ],
        &["notes-reminder", "--urgent-interval", "5000"],
    ];

    for args in invalid_cases {
        let out = run_bin(args, b"{}", &[], None);
        assert!(
            !out.status.success(),
            "expected non-zero exit for args {args:?}"
        );
        assert!(
            out.stdout.is_empty(),
            "expected empty stdout for failed parse {args:?}, got: {}",
            String::from_utf8_lossy(&out.stdout)
        );
        assert!(
            !out.stderr.is_empty(),
            "expected diagnostic stderr for failed parse {args:?}"
        );
    }
}

#[test]
fn urgent_ctx_full_lifecycle_via_compiled_binary() {
    let tmp = TempDir::new().unwrap();
    let plugin_data = tmp.path().join("plugin_data");
    let artifacts = tmp.path().join("artifacts");
    fs::create_dir_all(&artifacts).unwrap();
    let transcript = tmp.path().join("transcript.jsonl");
    let plugin_data_str = plugin_data.to_string_lossy().into_owned();
    let cbor_path = plugin_data
        .join("notes-reminder")
        .join("cli-urgent-lifecycle.cbor");

    let args = [
        "notes-reminder",
        "--threshold",
        "40000",
        "--urgent-ctx",
        "490000",
        "--urgent-interval",
        "5000",
    ];
    let payload = hook_payload("cli-urgent-lifecycle", &transcript, &artifacts);

    let expected_urgent = serde_json::json!({
        "injectSteps": [
            {
                "systemMessage": {
                    "systemMessage": URGENT_REMINDER_MESSAGE
                }
            }
        ]
    });
    let expected_regular = serde_json::json!({
        "injectSteps": [
            {
                "systemMessage": {
                    "systemMessage": REMINDER_MESSAGE
                }
            }
        ]
    });

    // 1. Cross 490k -> urgent reminder fires and enters Active.
    append_planner_step(&transcript, "2026-01-01T10:00:01Z", 490_500, 0, 500);
    let out1 = run_bin(&args, &payload, &[("PLUGIN_DATA", &plugin_data_str)], None);
    assert!(out1.status.success());
    let parsed1: serde_json::Value =
        serde_json::from_str(String::from_utf8(out1.stdout).unwrap().trim()).unwrap();
    assert_eq!(parsed1, expected_urgent);
    let state1 = state::load_state(&cbor_path).unwrap();
    assert_eq!(
        state1.urgent_state,
        UrgentCycleState::Active {
            baseline_note_mtime_nanos: None,
        }
    );
    assert_eq!(state1.spent_tokens, 0);

    // 2. +4k while Active (<= 5k urgent_interval) -> {}.
    append_planner_step(&transcript, "2026-01-01T10:00:05Z", 3_500, 490_500, 500);
    let out2 = run_bin(&args, &payload, &[("PLUGIN_DATA", &plugin_data_str)], None);
    assert!(out2.status.success());
    assert_eq!(String::from_utf8(out2.stdout).unwrap().trim(), "{}");
    assert_eq!(state::load_state(&cbor_path).unwrap().spent_tokens, 4_000);

    // 3. +6k more (total 10k > 5k urgent_interval) -> urgent re-fires.
    append_planner_step(&transcript, "2026-01-01T10:00:10Z", 5_500, 494_000, 500);
    let out3 = run_bin(&args, &payload, &[("PLUGIN_DATA", &plugin_data_str)], None);
    assert!(out3.status.success());
    let parsed3: serde_json::Value =
        serde_json::from_str(String::from_utf8(out3.stdout).unwrap().trim()).unwrap();
    assert_eq!(parsed3, expected_urgent);
    assert_eq!(state::load_state(&cbor_path).unwrap().spent_tokens, 0);

    // 4. Flush *.notes.md with 2-second-aligned mtime strictly after last_reminded_at_nanos -> Flushed.
    let reminded_nanos = state::load_state(&cbor_path)
        .unwrap()
        .last_reminded_at_nanos
        .unwrap();
    let reminded_secs = (reminded_nanos / 1_000_000_000) as u64;
    let note_mtime_secs = ((reminded_secs / 2) + 1) * 2;
    let note_time = UNIX_EPOCH + Duration::from_secs(note_mtime_secs);
    let expected_note_nanos = (note_mtime_secs as i64) * 1_000_000_000;

    let note_path = artifacts.join("urgent.notes.md");
    let mut note_file = File::create(&note_path).unwrap();
    note_file.write_all(b"- flushed before compaction\n").unwrap();
    note_file.set_modified(note_time).unwrap();
    drop(note_file);

    let target_now = note_time + Duration::from_millis(50);
    if let Ok(wait) = target_now.duration_since(SystemTime::now()) {
        thread::sleep(wait);
    }

    let out4 = run_bin(&args, &payload, &[("PLUGIN_DATA", &plugin_data_str)], None);
    assert!(out4.status.success());
    assert_eq!(String::from_utf8(out4.stdout).unwrap().trim(), "{}");
    let state4 = state::load_state(&cbor_path).unwrap();
    assert_eq!(state4.urgent_state, UrgentCycleState::Flushed);
    assert_eq!(state4.spent_tokens, 0);

    // 5. +10k while Flushed (> 5k urgent_interval, <= 40k regular) -> {} (urgent stood down).
    append_planner_step(&transcript, "2026-01-01T10:00:15Z", 9_500, 499_500, 500);
    let out5 = run_bin(&args, &payload, &[("PLUGIN_DATA", &plugin_data_str)], None);
    assert!(out5.status.success());
    assert_eq!(String::from_utf8(out5.stdout).unwrap().trim(), "{}");
    let state5 = state::load_state(&cbor_path).unwrap();
    assert_eq!(state5.urgent_state, UrgentCycleState::Flushed);
    assert_eq!(state5.spent_tokens, 10_000);

    // 6. +35k more while still > 490k (total 45k > 40k regular) -> regular reminder fires in Flushed.
    append_planner_step(&transcript, "2026-01-01T10:00:20Z", 34_500, 509_000, 500);
    let out6 = run_bin(&args, &payload, &[("PLUGIN_DATA", &plugin_data_str)], None);
    assert!(out6.status.success());
    let parsed6: serde_json::Value =
        serde_json::from_str(String::from_utf8(out6.stdout).unwrap().trim()).unwrap();
    assert_eq!(parsed6, expected_regular);
    let state6 = state::load_state(&cbor_path).unwrap();
    assert_eq!(state6.urgent_state, UrgentCycleState::Flushed);
    assert_eq!(state6.spent_tokens, 0);

    // 7. Compaction drop to 40k -> {} and re-arms to Armed.
    append_planner_step(&transcript, "2026-01-01T10:00:25Z", 40_000, 0, 500);
    let out7 = run_bin(&args, &payload, &[("PLUGIN_DATA", &plugin_data_str)], None);
    assert!(out7.status.success());
    assert_eq!(String::from_utf8(out7.stdout).unwrap().trim(), "{}");
    assert_eq!(
        state::load_state(&cbor_path).unwrap().urgent_state,
        UrgentCycleState::Armed
    );

    // 8. Cross 490k again -> urgent reminder fires again for the new compaction cycle.
    append_planner_step(&transcript, "2026-01-01T10:00:30Z", 491_000, 0, 500);
    let out8 = run_bin(&args, &payload, &[("PLUGIN_DATA", &plugin_data_str)], None);
    assert!(out8.status.success());
    let parsed8: serde_json::Value =
        serde_json::from_str(String::from_utf8(out8.stdout).unwrap().trim()).unwrap();
    assert_eq!(parsed8, expected_urgent);
    assert_eq!(
        state::load_state(&cbor_path).unwrap().urgent_state,
        UrgentCycleState::Active {
            baseline_note_mtime_nanos: Some(expected_note_nanos),
        }
    );
}

fn read_utf8_no_bom(path: &Path) -> String {
    let bytes = fs::read(path).unwrap_or_else(|e| panic!("failed to read {}: {e}", path.display()));
    assert!(
        !bytes.starts_with(&[0xEF, 0xBB, 0xBF]),
        "{} must be UTF-8 without BOM",
        path.display()
    );
    String::from_utf8(bytes)
        .unwrap_or_else(|e| panic!("{} must be valid UTF-8: {e}", path.display()))
}

#[test]
fn plugin_manifest_readme_and_staging_dir_are_valid() {
    let plugin_dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("plugin");

    // plugin/plugin.json: UTF-8 without BOM, valid JSON conforming to official schema allowlist.
    let manifest_raw = read_utf8_no_bom(&plugin_dir.join("plugin.json"));
    let manifest: serde_json::Value = serde_json::from_str(&manifest_raw).unwrap();
    let obj = manifest
        .as_object()
        .expect("plugin.json must be a JSON object");

    const ALLOWED_KEYS: &[&str] = &[
        "$schema",
        "name",
        "displayName",
        "description",
        "version",
        "disabled",
        "logo",
        "suggestedPrompts",
        "skills",
        "author",
        "homepage",
        "repository",
        "license",
        "keywords",
        "extensions",
    ];
    for key in obj.keys() {
        assert!(
            ALLOWED_KEYS.contains(&key.as_str()),
            "unexpected top-level key in plugin.json: {key}"
        );
    }

    assert_eq!(obj.get("name").and_then(|v| v.as_str()), Some("rsy-linear"));

    let prompts = obj
        .get("suggestedPrompts")
        .and_then(|v| v.as_array())
        .expect("suggestedPrompts must be an array");
    assert!(
        (1..=3).contains(&prompts.len()),
        "suggestedPrompts must contain 1..=3 entries, got {}",
        prompts.len()
    );
    for prompt in prompts {
        let text = prompt
            .as_str()
            .expect("each suggestedPrompt must be a string");
        assert!(!text.trim().is_empty(), "suggestedPrompt must be non-blank");
    }

    // plugin/README.md: UTF-8 without BOM and non-empty.
    let readme = read_utf8_no_bom(&plugin_dir.join("README.md"));
    assert!(!readme.trim().is_empty());

    // plugin/bin/.gitkeep exists to track the binary staging directory.
    assert!(plugin_dir.join("bin").join(".gitkeep").is_file());

    // No root plugin/hooks.json: hooks remain strictly agent-scoped.
    assert!(!plugin_dir.join("hooks.json").exists());
}

#[test]
fn agent_definition_and_scoped_hooks_json_are_valid() {
    let agent_dir = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("plugin")
        .join("agents")
        .join("rsy-linear-agent");

    // Validate agent.md (UTF-8 without BOM, YAML frontmatter + prompt body).
    let agent_md = read_utf8_no_bom(&agent_dir.join("agent.md"));
    let stripped = agent_md
        .strip_prefix("---\n")
        .or_else(|| agent_md.strip_prefix("---\r\n"))
        .expect("agent.md must start with YAML frontmatter delimiter");
    let (frontmatter, body) = stripped
        .split_once("\n---\n")
        .or_else(|| stripped.split_once("\r\n---\r\n"))
        .expect("agent.md must contain closing YAML frontmatter delimiter");

    for required_line in [
        "name: rsy-linear-agent",
        "mainAgent: true",
        "subagent: true",
        "model: inherit",
        "inheritMcp: true",
        "inheritCustomizations: true",
        "  - read_file",
        "  - write_file",
        "  - edit_file",
        "  - run_command",
        "  - manage_task",
        "  - search_web",
        "  - schedule",
        "  - generate_image",
        "hooks:",
        "  - hooks.json",
    ] {
        assert!(
            frontmatter.lines().any(|line| line.trim_end() == required_line),
            "agent.md frontmatter missing line: {required_line:?}"
        );
    }
    assert!(
        !frontmatter.contains("commandExecutionPolicy:"),
        "agent.md frontmatter must not set commandExecutionPolicy"
    );

    assert!(!body.trim().is_empty(), "agent.md body must not be empty");
    assert!(body.contains("*.notes.md"));
    assert!(body.contains("ArtifactMetadata"));
    assert!(body.contains("relevant"));
    assert!(body.to_ascii_lowercase().contains("unflushed"));

    // Validate hooks.json (UTF-8 without BOM, flat PreInvocation array).
    let hooks_raw = read_utf8_no_bom(&agent_dir.join("hooks.json"));
    let hooks_json: serde_json::Value = serde_json::from_str(&hooks_raw).unwrap();
    let hook_group = hooks_json
        .get("notes-reminder")
        .and_then(|v| v.as_object())
        .expect("hooks.json must define notes-reminder group");

    assert_eq!(
        hook_group.get("enabled").and_then(|v| v.as_bool()),
        Some(true)
    );
    let pre_invocation = hook_group
        .get("PreInvocation")
        .and_then(|v| v.as_array())
        .expect("notes-reminder.PreInvocation must be an array");
    assert_eq!(pre_invocation.len(), 1);

    let entry = pre_invocation[0]
        .as_object()
        .expect("PreInvocation entry must be an object");
    assert!(
        !entry.contains_key("matcher") && !entry.contains_key("hooks"),
        "PreInvocation entry must be flat (no matcher/hooks wrapper)"
    );
    assert_eq!(entry.get("type").and_then(|v| v.as_str()), Some("command"));
    assert_eq!(
        entry.get("command").and_then(|v| v.as_str()),
        Some("cd . && \"../../bin/rsy-linear\" notes-reminder --threshold 40000 --urgent-ctx 490000")
    );
    assert_eq!(entry.get("timeout").and_then(|v| v.as_u64()), Some(10));
}

#[test]
fn plugin_skills_have_valid_frontmatter_and_no_bom() {
    let skills_dir = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("plugin")
        .join("skills");

    for skill_name in [
        "rsy-test-coverage",
        "rsy-best-practices",
        "rsy-plan",
        "rsy-impl",
        "rsy-fast-research",
        "rsy-verified-research",
    ] {
        let skill_md_path = skills_dir.join(skill_name).join("SKILL.md");
        let raw = read_utf8_no_bom(&skill_md_path);
        let stripped = raw
            .strip_prefix("---\n")
            .or_else(|| raw.strip_prefix("---\r\n"))
            .unwrap_or_else(|| panic!("{} must start with YAML frontmatter", skill_md_path.display()));
        let (frontmatter, body) = stripped
            .split_once("\n---\n")
            .or_else(|| stripped.split_once("\r\n---\r\n"))
            .unwrap_or_else(|| {
                panic!(
                    "{} must contain closing YAML frontmatter delimiter",
                    skill_md_path.display()
                )
            });

        let expected_name = format!("name: {skill_name}");
        assert!(
            frontmatter
                .lines()
                .any(|line| line.trim_end() == expected_name),
            "{} frontmatter must match folder name: {expected_name:?}",
            skill_md_path.display()
        );
        assert!(
            frontmatter
                .lines()
                .any(|line| line.trim_start().starts_with("description:")),
            "{} frontmatter must declare description",
            skill_md_path.display()
        );
        assert!(
            !body.trim().is_empty(),
            "{} body must not be empty",
            skill_md_path.display()
        );
    }
}

#[derive(Debug, Clone, Copy)]
enum ShellMode {
    #[cfg(windows)]
    CmdRaw,
    #[cfg(windows)]
    CmdWrapped,
    #[cfg(not(windows))]
    PosixSh,
}

fn run_shell_hook(
    mode: ShellMode,
    command_str: &str,
    cwd: &Path,
    plugin_data: &Path,
    stdin_bytes: &[u8],
) -> Output {
    let mut cmd = match mode {
        #[cfg(windows)]
        ShellMode::CmdRaw => {
            use std::os::windows::process::CommandExt;
            let mut c = Command::new("cmd");
            c.arg("/c").raw_arg(command_str);
            c
        }
        #[cfg(windows)]
        ShellMode::CmdWrapped => {
            use std::os::windows::process::CommandExt;
            let mut c = Command::new("cmd");
            c.args(["/d", "/s", "/c"])
                .raw_arg(format!("\"{command_str}\""));
            c
        }
        #[cfg(not(windows))]
        ShellMode::PosixSh => {
            let mut c = Command::new("sh");
            c.arg("-c").arg(command_str);
            c
        }
    };

    cmd.current_dir(cwd)
        .env("PLUGIN_DATA", plugin_data)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());

    let mut child = cmd.spawn().unwrap();
    if let Some(mut stdin) = child.stdin.take() {
        stdin.write_all(stdin_bytes).unwrap();
    }
    child.wait_with_output().unwrap()
}

#[test]
fn shell_hook_execution_succeeds_from_spaced_plugin_and_data_paths() {
    let tmp = TempDir::new().unwrap();

    // Stage plugin bundle under a path containing spaces.
    let staged_plugin = tmp.path().join("my plugins").join("rsy-linear");
    let staged_bin_dir = staged_plugin.join("bin");
    let staged_agent_dir = staged_plugin.join("agents").join("rsy-linear-agent");
    fs::create_dir_all(&staged_bin_dir).unwrap();
    fs::create_dir_all(&staged_agent_dir).unwrap();

    let bin_name = format!("rsy-linear{}", std::env::consts::EXE_SUFFIX);
    fs::copy(BIN_PATH, staged_bin_dir.join(bin_name)).unwrap();

    let repo_hooks_path = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("plugin")
        .join("agents")
        .join("rsy-linear-agent")
        .join("hooks.json");
    let staged_hooks_path = staged_agent_dir.join("hooks.json");
    fs::copy(&repo_hooks_path, &staged_hooks_path).unwrap();

    // Parse exact command string from the staged hooks.json.
    let hooks_json: serde_json::Value =
        serde_json::from_str(&read_utf8_no_bom(&staged_hooks_path)).unwrap();
    let command_str = hooks_json["notes-reminder"]["PreInvocation"][0]["command"]
        .as_str()
        .expect("hooks.json must contain a command string");

    // Use spaced paths for PLUGIN_DATA, transcript, and artifacts as well.
    let plugin_data = tmp.path().join("plugin data").join("rsy-linear");
    let artifacts = tmp.path().join("my artifacts").join("conv 1");
    let transcript_dir = tmp.path().join("my transcripts");
    fs::create_dir_all(&artifacts).unwrap();
    fs::create_dir_all(&transcript_dir).unwrap();
    let transcript = transcript_dir.join("transcript.jsonl");

    // Over-threshold (> 40,000 tokens) transcript.
    append_planner_step(&transcript, "2026-01-01T10:00:01Z", 20_000, 0, 500);
    append_planner_step(&transcript, "2026-01-01T10:00:10Z", 42_000, 20_000, 500);

    // Urgent (> 490,000 estimated context tokens) transcript.
    let urgent_transcript = transcript_dir.join("urgent transcript.jsonl");
    append_planner_step(&urgent_transcript, "2026-01-01T10:00:01Z", 490_500, 0, 500);

    #[cfg(windows)]
    let modes = [
        ("cmd-raw", ShellMode::CmdRaw),
        ("cmd-wrapped", ShellMode::CmdWrapped),
    ];
    #[cfg(not(windows))]
    let modes = [("posix-sh", ShellMode::PosixSh)];

    for (label, mode) in modes {
        let conv_id = format!("shell-e2e-{label}");
        let payload = hook_payload(&conv_id, &transcript, &artifacts);

        // First shell invocation triggers reminder and creates CBOR state under spaced PLUGIN_DATA.
        let out1 = run_shell_hook(mode, command_str, &staged_agent_dir, &plugin_data, &payload);
        assert!(
            out1.status.success(),
            "{label}: first shell hook failed (status={:?}): stderr={}",
            out1.status.code(),
            String::from_utf8_lossy(&out1.stderr)
        );
        let stdout1 = String::from_utf8(out1.stdout).unwrap();
        let parsed1: serde_json::Value = serde_json::from_str(stdout1.trim()).unwrap();
        assert_eq!(
            parsed1,
            serde_json::json!({
                "injectSteps": [
                    {
                        "systemMessage": {
                            "systemMessage": REMINDER_MESSAGE
                        }
                    }
                ]
            }),
            "{label}: unexpected first shell hook output"
        );

        let cbor_path = plugin_data
            .join("notes-reminder")
            .join(format!("{conv_id}.cbor"));
        assert!(
            cbor_path.is_file(),
            "{label}: expected CBOR state file at {}",
            cbor_path.display()
        );
        let persisted = state::load_state(&cbor_path).unwrap();
        assert_eq!(persisted.conversation_id, conv_id);
        assert_eq!(persisted.spent_tokens, 0);
        assert!(persisted.last_reminded_at_nanos.is_some());

        // Second shell invocation with identical state is debounced and emits {}.
        let out2 = run_shell_hook(mode, command_str, &staged_agent_dir, &plugin_data, &payload);
        assert!(
            out2.status.success(),
            "{label}: second shell hook failed (status={:?}): stderr={}",
            out2.status.code(),
            String::from_utf8_lossy(&out2.stderr)
        );
        assert_eq!(
            String::from_utf8(out2.stdout).unwrap().trim(),
            "{}",
            "{label}: second invocation should be debounced"
        );

        // Urgent (> 490k) shell invocation triggers URGENT_REMINDER_MESSAGE via staged hooks.json.
        let urgent_conv_id = format!("shell-e2e-urgent-{label}");
        let urgent_payload = hook_payload(&urgent_conv_id, &urgent_transcript, &artifacts);
        let urgent_out1 = run_shell_hook(
            mode,
            command_str,
            &staged_agent_dir,
            &plugin_data,
            &urgent_payload,
        );
        assert!(
            urgent_out1.status.success(),
            "{label}: urgent shell hook failed (status={:?}): stderr={}",
            urgent_out1.status.code(),
            String::from_utf8_lossy(&urgent_out1.stderr)
        );
        let urgent_stdout1 = String::from_utf8(urgent_out1.stdout).unwrap();
        let urgent_parsed1: serde_json::Value =
            serde_json::from_str(urgent_stdout1.trim()).unwrap();
        assert_eq!(
            urgent_parsed1,
            serde_json::json!({
                "injectSteps": [
                    {
                        "systemMessage": {
                            "systemMessage": URGENT_REMINDER_MESSAGE
                        }
                    }
                ]
            }),
            "{label}: unexpected urgent shell hook output"
        );

        let urgent_cbor_path = plugin_data
            .join("notes-reminder")
            .join(format!("{urgent_conv_id}.cbor"));
        assert!(
            urgent_cbor_path.is_file(),
            "{label}: expected urgent CBOR state file at {}",
            urgent_cbor_path.display()
        );
        let urgent_persisted = state::load_state(&urgent_cbor_path).unwrap();
        assert_eq!(urgent_persisted.conversation_id, urgent_conv_id);
        assert_eq!(urgent_persisted.spent_tokens, 0);
        assert_eq!(
            urgent_persisted.urgent_state,
            UrgentCycleState::Active {
                baseline_note_mtime_nanos: None,
            }
        );

        // Second urgent invocation with unchanged transcript is debounced -> {}.
        let urgent_out2 = run_shell_hook(
            mode,
            command_str,
            &staged_agent_dir,
            &plugin_data,
            &urgent_payload,
        );
        assert!(
            urgent_out2.status.success(),
            "{label}: second urgent shell hook failed (status={:?}): stderr={}",
            urgent_out2.status.code(),
            String::from_utf8_lossy(&urgent_out2.stderr)
        );
        assert_eq!(
            String::from_utf8(urgent_out2.stdout).unwrap().trim(),
            "{}",
            "{label}: second urgent invocation should be debounced"
        );
    }
}
