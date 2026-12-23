//! Terminal and JUnit XML reporting for `omni test`.

use std::fmt::Write as _;
use std::io::{self, Write};
use std::path::Path;
use std::time::Duration;

use anyhow::{Context, Result};
use owo_colors::OwoColorize;
use serde::{Deserialize, Serialize};

/// Outcome of a single executed test item.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TestOutcome {
    Passed,
    Failed,
    Skipped,
    #[serde(rename = "xfailed")]
    XFailed,
    #[serde(rename = "xpassed")]
    XPassed,
    Error,
}

/// Execution report for one concrete test case (including parametrized instances).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TestCaseResult {
    pub node_id: String,
    pub outcome: TestOutcome,
    pub duration_ms: f64,
    pub message: Option<String>,
    pub traceback: Option<String>,
    pub stdout: String,
    pub stderr: String,
    #[serde(default)]
    pub hypothesis_stats: Option<String>,
}

/// Aggregate session statistics.
#[derive(Debug, Default, Clone)]
pub struct SessionSummary {
    pub passed: usize,
    pub failed: usize,
    pub skipped: usize,
    pub xfailed: usize,
    pub xpassed: usize,
    pub errors: usize,
}

impl SessionSummary {
    /// Accumulates one test case result into the summary counts.
    pub fn record(&mut self, outcome: TestOutcome) {
        match outcome {
            TestOutcome::Passed => self.passed += 1,
            TestOutcome::Failed => self.failed += 1,
            TestOutcome::Skipped => self.skipped += 1,
            TestOutcome::XFailed => self.xfailed += 1,
            TestOutcome::XPassed => self.xpassed += 1,
            TestOutcome::Error => self.errors += 1,
        }
    }

    /// Returns true if any test failed or errored (non-strict `XPassed` is informational).
    pub const fn has_failures(&self) -> bool {
        self.failed > 0 || self.errors > 0
    }
}

/// Prints the session banner before executing tests.
pub fn print_header(
    python_path: &Path,
    root: &Path,
    collected: usize,
    workers: usize,
    quiet: bool,
) {
    if quiet {
        return;
    }
    let mut stdout = io::stdout().lock();
    let _ = writeln!(stdout, "{}", "=== omni test session starts ===".bold());
    let _ = writeln!(
        stdout,
        "rootdir: {} | python: {} | workers: {}",
        root.display(),
        python_path.display(),
        workers
    );
    let _ = writeln!(
        stdout,
        "{}",
        format!(
            "collected {collected} item{}",
            if collected == 1 { "" } else { "s" }
        )
        .bold()
    );
    let _ = writeln!(stdout);
}

/// Prints incremental progress for a single completed test case.
pub fn print_case_progress(result: &TestCaseResult, verbose: bool, quiet: bool) {
    let mut stdout = io::stdout().lock();
    if verbose {
        let label = match result.outcome {
            TestOutcome::Passed => "PASSED".green().bold().to_string(),
            TestOutcome::Failed => "FAILED".red().bold().to_string(),
            TestOutcome::Skipped => "SKIPPED".yellow().bold().to_string(),
            TestOutcome::XFailed => "XFAIL".yellow().to_string(),
            TestOutcome::XPassed => "XPASS".red().to_string(),
            TestOutcome::Error => "ERROR".red().bold().to_string(),
        };
        let _ = writeln!(
            stdout,
            "{} {label} ({:.1}ms)",
            result.node_id, result.duration_ms
        );
    } else if !quiet {
        let symbol = match result.outcome {
            TestOutcome::Passed => ".".green().to_string(),
            TestOutcome::Failed => "F".red().bold().to_string(),
            TestOutcome::Skipped => "s".yellow().to_string(),
            TestOutcome::XFailed => "x".yellow().to_string(),
            TestOutcome::XPassed => "X".red().to_string(),
            TestOutcome::Error => "E".red().bold().to_string(),
        };
        let _ = write!(stdout, "{symbol}");
        let _ = stdout.flush();
    }
}

/// Prints detailed failure diagnostics, optional slowest durations, and final summary bar.
pub fn print_summary(
    results: &[TestCaseResult],
    summary: &SessionSummary,
    elapsed: Duration,
    verbose: bool,
    quiet: bool,
    durations: Option<usize>,
    tb_style: &str,
) {
    let mut stdout = io::stdout().lock();
    if !verbose && !quiet && !results.is_empty() {
        let _ = writeln!(stdout);
    }

    let failures: Vec<&TestCaseResult> = results
        .iter()
        .filter(|result| matches!(result.outcome, TestOutcome::Failed | TestOutcome::Error))
        .collect();

    if !failures.is_empty() {
        let _ = writeln!(stdout);
        let _ = writeln!(stdout, "{}", "=== FAILURES ===".red().bold());
        for failure in &failures {
            let _ = writeln!(
                stdout,
                "{}",
                format!("___ {} ___", failure.node_id).red().bold()
            );
            if tb_style != "no" {
                if let Some(traceback) = &failure.traceback
                    && !traceback.is_empty()
                {
                    let _ = writeln!(stdout, "{traceback}");
                } else if let Some(message) = &failure.message {
                    let _ = writeln!(stdout, "{message}");
                }
            } else if let Some(message) = &failure.message {
                let _ = writeln!(stdout, "{message}");
            }

            if !failure.stdout.is_empty() {
                let _ = writeln!(stdout, "{}", "--- Captured stdout ---".dimmed());
                let _ = write!(stdout, "{}", failure.stdout);
                if !failure.stdout.ends_with('\n') {
                    let _ = writeln!(stdout);
                }
            }
            if !failure.stderr.is_empty() {
                let _ = writeln!(stdout, "{}", "--- Captured stderr ---".dimmed());
                let _ = write!(stdout, "{}", failure.stderr);
                if !failure.stderr.ends_with('\n') {
                    let _ = writeln!(stdout);
                }
            }
        }
    }

    let hyp_stats: Vec<&str> = results
        .iter()
        .filter_map(|result| result.hypothesis_stats.as_deref())
        .filter(|text| !text.trim().is_empty())
        .collect();
    if !hyp_stats.is_empty() {
        let _ = writeln!(stdout);
        let _ = writeln!(stdout, "{}", "=== Hypothesis Statistics ===".bold());
        for stats in hyp_stats {
            let _ = writeln!(stdout, "{stats}");
            let _ = writeln!(stdout);
        }
    }

    if let Some(limit) = durations {
        let mut sorted: Vec<&TestCaseResult> = results.iter().collect();
        sorted.sort_by(|left, right| right.duration_ms.total_cmp(&left.duration_ms));
        let count = if limit == 0 {
            sorted.len()
        } else {
            limit.min(sorted.len())
        };
        if count > 0 {
            let _ = writeln!(stdout);
            let _ = writeln!(
                stdout,
                "{}",
                format!("=== slowest {count} durations ===").bold()
            );
            for item in sorted.into_iter().take(count) {
                let _ = writeln!(stdout, "{:>8.2}ms  {}", item.duration_ms, item.node_id);
            }
        }
    }

    let mut parts = Vec::new();
    if summary.failed > 0 {
        parts.push(format!("{} failed", summary.failed));
    }
    if summary.errors > 0 {
        parts.push(format!("{} error", summary.errors));
    }
    if summary.xpassed > 0 {
        parts.push(format!("{} xpassed", summary.xpassed));
    }
    if summary.passed > 0 {
        parts.push(format!("{} passed", summary.passed));
    }
    if summary.skipped > 0 {
        parts.push(format!("{} skipped", summary.skipped));
    }
    if summary.xfailed > 0 {
        parts.push(format!("{} xfailed", summary.xfailed));
    }
    if parts.is_empty() {
        parts.push("0 tests ran".to_string());
    }

    let line = format!(
        "=== {} in {:.2}s ===",
        parts.join(", "),
        elapsed.as_secs_f64()
    );
    let _ = writeln!(stdout);
    if summary.has_failures() {
        let _ = writeln!(stdout, "{}", line.red().bold());
    } else if summary.passed > 0 {
        let _ = writeln!(stdout, "{}", line.green().bold());
    } else {
        let _ = writeln!(stdout, "{}", line.yellow().bold());
    }
}

/// Writes test execution results in JUnit XML format.
pub fn write_junit_xml(
    path: &Path,
    results: &[TestCaseResult],
    summary: &SessionSummary,
    elapsed: Duration,
) -> Result<()> {
    if let Some(parent) = path.parent()
        && !parent.as_os_str().is_empty()
    {
        fs_err::create_dir_all(parent)
            .with_context(|| format!("Failed to create directory `{}`", parent.display()))?;
    }

    let mut xml = String::new();
    xml.push_str("<?xml version=\"1.0\" encoding=\"utf-8\"?>\n");
    let _ = writeln!(
        xml,
        "<testsuite name=\"omni-test\" tests=\"{}\" failures=\"{}\" errors=\"{}\" skipped=\"{}\" time=\"{:.3}\">",
        results.len(),
        summary.failed,
        summary.errors,
        summary.skipped + summary.xfailed,
        elapsed.as_secs_f64()
    );

    for result in results {
        let (classname, name) = split_junit_name(&result.node_id);
        let _ = write!(
            xml,
            "  <testcase classname=\"{}\" name=\"{}\" time=\"{:.4}\"",
            xml_escape(&classname),
            xml_escape(&name),
            result.duration_ms / 1000.0
        );

        match result.outcome {
            TestOutcome::Passed | TestOutcome::XPassed => xml.push_str(" />\n"),
            TestOutcome::Skipped | TestOutcome::XFailed => {
                let message = result.message.as_deref().unwrap_or("skipped");
                let _ = writeln!(
                    xml,
                    ">\n    <skipped message=\"{}\" />\n  </testcase>",
                    xml_escape(message)
                );
            }
            TestOutcome::Failed => {
                let message = result.message.as_deref().unwrap_or("test failed");
                let body = result.traceback.as_deref().unwrap_or(message);
                let _ = writeln!(
                    xml,
                    ">\n    <failure message=\"{}\">{}</failure>\n  </testcase>",
                    xml_escape(message),
                    xml_escape(body)
                );
            }
            TestOutcome::Error => {
                let message = result.message.as_deref().unwrap_or("test error");
                let body = result.traceback.as_deref().unwrap_or(message);
                let _ = writeln!(
                    xml,
                    ">\n    <error message=\"{}\">{}</error>\n  </testcase>",
                    xml_escape(message),
                    xml_escape(body)
                );
            }
        }
    }

    xml.push_str("</testsuite>\n");
    fs_err::write(path, xml)
        .with_context(|| format!("Failed to write JUnit XML to `{}`", path.display()))
}

fn split_junit_name(node_id: &str) -> (String, String) {
    if let Some((left, right)) = node_id.rsplit_once("::") {
        (left.replace("::", "."), right.to_string())
    } else {
        ("omni".to_string(), node_id.to_string())
    }
}

fn xml_escape(input: &str) -> String {
    let mut escaped = String::with_capacity(input.len());
    for ch in input.chars() {
        match ch {
            '&' => escaped.push_str("&amp;"),
            '<' => escaped.push_str("&lt;"),
            '>' => escaped.push_str("&gt;"),
            '"' => escaped.push_str("&quot;"),
            '\'' => escaped.push_str("&apos;"),
            _ => escaped.push(ch),
        }
    }
    escaped
}
