use std::io::{self, Read, Write};
use std::num::NonZeroU64;
use std::path::PathBuf;

use clap::{Args, Parser, Subcommand};
use rsy_linear::notes_reminder::{
    Config, DEFAULT_THRESHOLD, DEFAULT_URGENT_INTERVAL, UrgentPolicy, run_from_reader,
};

#[derive(Debug, Parser, PartialEq, Eq)]
#[command(
    name = "rsy-linear",
    version,
    about = "CLI helpers and hooks for the rsy-linear plugin"
)]
struct Cli {
    #[command(subcommand)]
    command: Commands,
}

#[derive(Debug, Subcommand, PartialEq, Eq)]
enum Commands {
    /// PreInvocation hook that reminds the agent to flush *.notes.md notebooks.
    NotesReminder(NotesReminderArgs),
}

#[derive(Debug, Args, PartialEq, Eq)]
struct NotesReminderArgs {
    /// Token delta threshold above which a reminder is injected.
    #[arg(long, default_value_t = DEFAULT_THRESHOLD)]
    threshold: u64,

    /// Optional estimated context limit above which an urgent near-compaction reminder fires.
    #[arg(long, value_name = "TOKENS")]
    urgent_ctx: Option<NonZeroU64>,

    /// Token delta cadence for re-reminding while above --urgent-ctx (default: 5000).
    #[arg(long, value_name = "TOKENS", requires = "urgent_ctx")]
    urgent_interval: Option<NonZeroU64>,

    /// Optional override for the per-conversation state directory.
    #[arg(long, value_name = "DIR")]
    state_dir: Option<PathBuf>,
}

impl NotesReminderArgs {
    fn to_config(&self) -> Config {
        let urgent = self.urgent_ctx.map(|ctx_limit| UrgentPolicy {
            ctx_limit,
            interval: self.urgent_interval.unwrap_or(DEFAULT_URGENT_INTERVAL),
        });
        Config {
            threshold: self.threshold,
            urgent,
            state_dir_override: self.state_dir.clone(),
        }
    }
}

fn run_notes_reminder(
    args: &NotesReminderArgs,
    input: impl Read,
    out: &mut impl Write,
) -> io::Result<()> {
    let config = args.to_config();
    let output = run_from_reader(input, &config);
    let json = match serde_json::to_string(&output) {
        Ok(serialized) => serialized,
        Err(err) => {
            eprintln!("rsy-linear notes-reminder: failed to serialize output: {err}");
            "{}".to_owned()
        }
    };
    writeln!(out, "{json}")?;
    out.flush()
}

fn run(cli: &Cli, input: impl Read, out: &mut impl Write) -> io::Result<()> {
    match &cli.command {
        Commands::NotesReminder(args) => run_notes_reminder(args, input, out),
    }
}

fn main() {
    let cli = Cli::parse();
    let stdin = io::stdin().lock();
    let mut stdout = io::stdout().lock();
    if let Err(err) = run(&cli, stdin, &mut stdout) {
        eprintln!("rsy-linear: failed to write output: {err}");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_notes_reminder_defaults() {
        let cli = Cli::try_parse_from(["rsy-linear", "notes-reminder"]).unwrap();
        let expected_args = NotesReminderArgs {
            threshold: DEFAULT_THRESHOLD,
            urgent_ctx: None,
            urgent_interval: None,
            state_dir: None,
        };
        assert_eq!(
            cli,
            Cli {
                command: Commands::NotesReminder(expected_args),
            }
        );
        let Commands::NotesReminder(args) = &cli.command;
        assert_eq!(
            args.to_config(),
            Config {
                threshold: DEFAULT_THRESHOLD,
                urgent: None,
                state_dir_override: None,
            }
        );
    }

    #[test]
    fn parses_notes_reminder_custom_args() {
        let cli = Cli::try_parse_from([
            "rsy-linear",
            "notes-reminder",
            "--threshold",
            "12345",
            "--state-dir",
            "/tmp/rsy-linear-state",
        ])
        .unwrap();
        assert_eq!(
            cli,
            Cli {
                command: Commands::NotesReminder(NotesReminderArgs {
                    threshold: 12_345,
                    urgent_ctx: None,
                    urgent_interval: None,
                    state_dir: Some(PathBuf::from("/tmp/rsy-linear-state")),
                }),
            }
        );
    }

    #[test]
    fn parses_equals_flag_syntax() {
        let cli = Cli::try_parse_from([
            "rsy-linear",
            "notes-reminder",
            "--threshold=12345",
            "--state-dir=/tmp/eq-state",
        ])
        .unwrap();
        assert_eq!(
            cli,
            Cli {
                command: Commands::NotesReminder(NotesReminderArgs {
                    threshold: 12_345,
                    urgent_ctx: None,
                    urgent_interval: None,
                    state_dir: Some(PathBuf::from("/tmp/eq-state")),
                }),
            }
        );
    }

    #[test]
    fn parses_zero_threshold() {
        let cli = Cli::try_parse_from(["rsy-linear", "notes-reminder", "--threshold", "0"])
            .unwrap();
        assert_eq!(
            cli.command,
            Commands::NotesReminder(NotesReminderArgs {
                threshold: 0,
                urgent_ctx: None,
                urgent_interval: None,
                state_dir: None,
            })
        );
    }

    #[test]
    fn parses_urgent_ctx_with_default_and_custom_interval() {
        let default_interval_cli =
            Cli::try_parse_from(["rsy-linear", "notes-reminder", "--urgent-ctx", "490000"])
                .unwrap();
        let Commands::NotesReminder(default_args) = &default_interval_cli.command;
        assert_eq!(
            default_args.to_config().urgent,
            Some(UrgentPolicy {
                ctx_limit: NonZeroU64::new(490_000).unwrap(),
                interval: DEFAULT_URGENT_INTERVAL,
            })
        );

        let custom_cli = Cli::try_parse_from([
            "rsy-linear",
            "notes-reminder",
            "--urgent-ctx",
            "490000",
            "--urgent-interval",
            "8000",
        ])
        .unwrap();
        let Commands::NotesReminder(custom_args) = &custom_cli.command;
        assert_eq!(
            custom_args.to_config().urgent,
            Some(UrgentPolicy {
                ctx_limit: NonZeroU64::new(490_000).unwrap(),
                interval: NonZeroU64::new(8_000).unwrap(),
            })
        );

        let equals_cli = Cli::try_parse_from([
            "rsy-linear",
            "notes-reminder",
            "--urgent-ctx=490000",
            "--urgent-interval=8000",
        ])
        .unwrap();
        assert_eq!(equals_cli, custom_cli);
    }

    #[test]
    fn rejects_invalid_args() {
        assert!(Cli::try_parse_from(["rsy-linear"]).is_err());
        assert!(Cli::try_parse_from(["rsy-linear", "unknown"]).is_err());
        assert!(
            Cli::try_parse_from(["rsy-linear", "notes-reminder", "--threshold", "-1"]).is_err()
        );
        assert!(
            Cli::try_parse_from(["rsy-linear", "notes-reminder", "--threshold", "abc"]).is_err()
        );
        assert!(Cli::try_parse_from(["rsy-linear", "notes-reminder", "--unknown"]).is_err());
        assert!(Cli::try_parse_from(["rsy-linear", "notes-reminder", "--state-dir"]).is_err());
        assert!(
            Cli::try_parse_from(["rsy-linear", "notes-reminder", "--urgent-ctx", "0"]).is_err()
        );
        assert!(
            Cli::try_parse_from([
                "rsy-linear",
                "notes-reminder",
                "--urgent-ctx",
                "490000",
                "--urgent-interval",
                "0"
            ])
            .is_err()
        );
        assert!(
            Cli::try_parse_from(["rsy-linear", "notes-reminder", "--urgent-interval", "5000"])
                .is_err()
        );
        assert!(
            Cli::try_parse_from(["rsy-linear", "notes-reminder", "--urgent-interval", "0"])
                .is_err()
        );
    }

    #[test]
    fn handler_fails_open_with_empty_json_on_empty_stdin() {
        let cli = Cli::try_parse_from(["rsy-linear", "notes-reminder"]).unwrap();
        let mut buf = Vec::new();
        run(&cli, &b""[..], &mut buf).unwrap();
        assert_eq!(String::from_utf8(buf).unwrap(), "{}\n");
    }
}
