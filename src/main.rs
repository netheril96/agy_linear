use std::io::{self, Read, Write};
use std::path::PathBuf;

use clap::{Args, Parser, Subcommand};
use rsy_linear::notes_reminder::{Config, DEFAULT_THRESHOLD, run_from_reader};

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

    /// Optional override for the per-conversation state directory.
    #[arg(long, value_name = "DIR")]
    state_dir: Option<PathBuf>,
}

fn run_notes_reminder(
    args: &NotesReminderArgs,
    input: impl Read,
    out: &mut impl Write,
) -> io::Result<()> {
    let config = Config {
        threshold: args.threshold,
        urgent: None,
        state_dir_override: args.state_dir.clone(),
    };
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
        assert_eq!(
            cli,
            Cli {
                command: Commands::NotesReminder(NotesReminderArgs {
                    threshold: DEFAULT_THRESHOLD,
                    state_dir: None,
                }),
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
                state_dir: None,
            })
        );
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
    }

    #[test]
    fn handler_fails_open_with_empty_json_on_empty_stdin() {
        let cli = Cli::try_parse_from(["rsy-linear", "notes-reminder"]).unwrap();
        let mut buf = Vec::new();
        run(&cli, &b""[..], &mut buf).unwrap();
        assert_eq!(String::from_utf8(buf).unwrap(), "{}\n");
    }
}
