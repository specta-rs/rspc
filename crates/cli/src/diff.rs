use std::{
    ffi::OsString,
    fs, io,
    path::{Component, Path, PathBuf},
    process::ExitCode,
};

use anyhow::{Context, Result, ensure};
use clap::{Args, ValueEnum};
use rspc::diff::{ContractDiff, Severity, diff_contracts};

#[derive(Args)]
#[command(after_help = "Examples:
  cargo rspc diff base.json head.json --fail-on breaking
  cargo rspc diff base.json --format json -- cargo run -- generate

Exit codes: 0 accepted, 1 policy failed, 2 invalid input or generator error.")]
pub struct Diff {
    /// Canonical snapshot used by deployed clients.
    base: PathBuf,
    /// New canonical snapshot. Omit when running a generator after --.
    #[arg(required_unless_present = "command", conflicts_with = "command")]
    head: Option<PathBuf>,
    /// Snapshot path relative to RSPC_OUT_DIR.
    #[arg(long, conflicts_with = "head", default_value = "contract.json")]
    contract: PathBuf,
    /// Output grouped text or a machine-readable report on stdout.
    #[arg(long, value_enum, default_value_t = Format::Text)]
    format: Format,
    /// Fail on breaking changes, on warnings and breaks, or never on findings.
    #[arg(long, value_enum, default_value_t = FailOn::None)]
    fail_on: FailOn,
    /// Generate the head snapshot in a fresh RSPC_OUT_DIR.
    #[arg(last = true, num_args = 1..)]
    command: Vec<OsString>,
}

#[derive(Clone, Copy, ValueEnum)]
enum Format {
    Text,
    Json,
}

#[derive(Clone, Copy, ValueEnum)]
enum FailOn {
    None,
    Breaking,
    Warning,
}

fn read(path: &Path) -> Result<String> {
    fs::read_to_string(path).with_context(|| format!("reading {}", path.display()))
}

impl Diff {
    pub fn run(self) -> Result<ExitCode> {
        let base = read(&self.base)?;
        let head = if let Some(head) = &self.head {
            read(head)?
        } else {
            let path = &self.contract;
            ensure!(
                path.components()
                    .all(|c| matches!(c, Component::Normal(_) | Component::CurDir)),
                "--contract must be relative to RSPC_OUT_DIR without '..'"
            );
            let path = path.strip_prefix(".").unwrap_or(path);
            let stage = tempfile::tempdir()?;
            // Keep stdout reserved for the report, including when a generator prints logs.
            super::run_generator(&self.command, stage.path(), io::stderr().into())?;
            ensure!(
                super::files(stage.path())?.contains_key(path),
                "generator did not produce {} in RSPC_OUT_DIR (select a file with --contract)",
                path.display()
            );
            read(&stage.path().join(path))?
        };
        let report = diff_contracts(&base, &head)?;
        match self.format {
            Format::Text => print_text(&report),
            Format::Json => println!("{}", serde_json::to_string_pretty(&report)?),
        }
        let summary = report.summary;
        Ok(match self.fail_on {
            FailOn::Breaking if summary.breaking > 0 => ExitCode::FAILURE,
            FailOn::Warning if summary.breaking + summary.warning > 0 => ExitCode::FAILURE,
            _ => ExitCode::SUCCESS,
        })
    }
}

fn print_text(report: &ContractDiff) {
    println!("{} -> {}", report.base_hash, report.head_hash);
    for group in report.findings.chunk_by(|a, b| a.operation == b.operation) {
        let op = &group[0].operation;
        let name = if op.is_empty() {
            "HTTP plan".into()
        } else if op.iter().any(|segment| segment.contains('.')) {
            // A literal dot in one segment is distinct from a nested route.
            format!("{op:?}")
        } else {
            op.join(".")
        };
        println!("\n{name}");
        for finding in group {
            let severity = match finding.severity {
                Severity::Breaking => "breaking",
                Severity::Warning => "warning",
                Severity::Safe => "safe",
            };
            println!(
                "  {severity:8}  {}  {}  {}",
                finding.code, finding.path, finding.message
            );
        }
    }
    let counts = &report.summary;
    println!(
        "\n{} breaking, {} warning, {} safe",
        counts.breaking, counts.warning, counts.safe
    );
}
