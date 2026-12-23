//! Rust-based Python test runner (`omni test`), configured exclusively via
//! `[tool.omni.test]` in `pyproject.toml`.

pub mod config;
pub mod discovery;
pub mod filter;
pub mod reporter;
pub mod runner;

use std::collections::HashSet;
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::time::Instant;

use anyhow::{Context, Result};
use clap::Parser;
use omni_config::{PyProject, find_python};

use crate::config::{HypothesisDeadline, TestConfig};
use crate::discovery::{DiscoveredTest, discover_tests};
use crate::filter::FilterExpr;
use crate::reporter::{
    SessionSummary, TestCaseResult, TestOutcome, print_header, print_summary, write_junit_xml,
};
use crate::runner::{HypothesisOptions, RunOptions, execute_tests};

/// Command-line arguments for `omni test`.
#[derive(Debug, Parser)]
#[command(
    name = "omni test",
    about = "Run Python tests (configured via [tool.omni.test] in pyproject.toml)."
)]
pub struct TestArgs {
    /// Files, directories, or node IDs (`path/test_x.py::test_fn`) to run.
    pub paths: Vec<PathBuf>,

    /// Only run tests whose node ID matches this boolean expression (`and`, `or`, `not`).
    #[arg(short = 'k', long = "keyword", value_name = "EXPRESSION")]
    pub keyword: Option<String>,

    /// Only run tests matching this marker expression (`and`, `or`, `not`).
    #[arg(short = 'm', long = "marker", value_name = "EXPRESSION")]
    pub marker: Option<String>,

    /// Exit instantly on the first error or failed test.
    #[arg(short = 'x', long = "exitfirst")]
    pub exitfirst: bool,

    /// Exit after `N` failures or errors.
    #[arg(long = "maxfail", value_name = "NUM")]
    pub maxfail: Option<usize>,

    /// Number of parallel worker processes (`auto` or positive integer).
    #[arg(short = 'n', long = "workers", value_name = "WORKERS")]
    pub workers: Option<String>,

    /// Only collect and display tests without executing them.
    #[arg(long = "collect-only")]
    pub collect_only: bool,

    /// Re-run only the tests that failed in the last session.
    #[arg(long = "lf", alias = "last-failed")]
    pub last_failed: bool,

    /// Run previously failed tests before remaining tests.
    #[arg(long = "ff", alias = "failed-first")]
    pub failed_first: bool,

    /// Disable stdout/stderr capture during test execution.
    #[arg(short = 's', long = "no-capture")]
    pub no_capture: bool,

    /// Traceback print mode: `short`, `long`, `line`, or `no`.
    #[arg(
        long = "tb",
        default_value = "short",
        value_name = "STYLE",
        value_parser = ["short", "long", "line", "no"]
    )]
    pub tb: String,

    /// Show the `N` slowest test durations (`0` for all).
    #[arg(long = "durations", value_name = "N")]
    pub durations: Option<usize>,

    /// Write JUnit XML report to the given path.
    #[arg(long = "junitxml", value_name = "PATH")]
    pub junitxml: Option<PathBuf>,

    /// Per-test timeout in seconds (`0` disables timeout).
    #[arg(long = "timeout", value_name = "SECONDS")]
    pub timeout: Option<u64>,

    /// Explicit Python interpreter or virtual environment path.
    #[arg(long = "python", value_name = "PATH")]
    pub python: Option<PathBuf>,

    /// Load a registered Hypothesis settings profile.
    #[arg(long = "hypothesis-profile", value_name = "PROFILE")]
    pub hypothesis_profile: Option<String>,

    /// Override Hypothesis verbosity (`quiet`, `normal`, `verbose`, `debug`).
    #[arg(
        long = "hypothesis-verbosity",
        value_name = "LEVEL",
        value_parser = ["quiet", "normal", "verbose", "debug"]
    )]
    pub hypothesis_verbosity: Option<String>,

    /// Print Hypothesis statistics after the test session.
    #[arg(long = "hypothesis-show-statistics")]
    pub hypothesis_show_statistics: bool,

    /// Set a deterministic seed for all Hypothesis tests.
    #[arg(long = "hypothesis-seed", value_name = "SEED")]
    pub hypothesis_seed: Option<String>,

    /// Enable the Hypothesis `explain` phase for failing tests.
    #[arg(long = "hypothesis-explain")]
    pub hypothesis_explain: bool,

    /// Increase verbosity (print each test node ID and outcome).
    #[arg(short = 'v', long = "verbose", conflicts_with = "quiet")]
    pub verbose: bool,

    /// Decrease verbosity.
    #[arg(short = 'q', long = "quiet", conflicts_with = "verbose")]
    pub quiet: bool,
}

/// Runs `omni test` with the parsed command-line arguments.
pub fn run(args: TestArgs) -> Result<ExitCode> {
    let started = Instant::now();
    let cwd = std::env::current_dir().context("Failed to determine current directory")?;
    let pyproject = PyProject::discover(&cwd)?;

    let (project_root, config): (PathBuf, TestConfig) = match pyproject {
        Some(project) => {
            let section: TestConfig = project.omni_section("test")?;
            (project.root, section)
        }
        None => (cwd, TestConfig::default()),
    };

    let keyword_filter = args
        .keyword
        .as_deref()
        .map(FilterExpr::parse)
        .transpose()
        .context("Invalid `-k` keyword expression")?;

    let marker_filter = args
        .marker
        .as_deref()
        .map(FilterExpr::parse)
        .transpose()
        .context("Invalid `-m` marker expression")?;

    let mut discovered = discover_tests(
        &project_root,
        &args.paths,
        &config,
        keyword_filter.as_ref(),
        marker_filter.as_ref(),
    )?;

    if args.last_failed || args.failed_first {
        let last_failed = load_last_failed(&project_root);
        if !last_failed.is_empty() {
            if args.last_failed {
                discovered.retain(|test| matches_last_failed(test, &last_failed));
            } else if args.failed_first {
                discovered
                    .sort_by_key(|test| usize::from(!matches_last_failed(test, &last_failed)));
            }
        }
    }

    if args.collect_only {
        let mut stdout = io::stdout().lock();
        for test in &discovered {
            writeln!(stdout, "{}", test.node_id())?;
        }
        writeln!(stdout, "\n{} tests collected", discovered.len())?;
        return Ok(if discovered.is_empty() {
            ExitCode::from(5)
        } else {
            ExitCode::SUCCESS
        });
    }

    if discovered.is_empty() {
        let mut stdout = io::stdout().lock();
        writeln!(
            stdout,
            "no tests ran in {:.2}s",
            started.elapsed().as_secs_f64()
        )?;
        return Ok(ExitCode::from(5));
    }

    let python = find_python(&project_root, args.python.as_deref()).context(
        "Could not find a Python interpreter (checked .venv, VIRTUAL_ENV, .python-version, and PATH)",
    )?;

    let workers = resolve_workers(args.workers.as_deref(), config.workers.as_ref());
    let maxfail = if args.exitfirst || config.fail_fast {
        Some(1)
    } else {
        args.maxfail
    };

    let timeout = args.timeout.or(config.timeout).filter(|&secs| secs > 0);

    print_header(
        &python,
        &project_root,
        discovered.len(),
        workers,
        args.quiet,
    );

    let hypothesis = resolve_hypothesis_options(&args, &config)?;
    let tb_style = args.tb;
    let run_options = RunOptions {
        project_root: project_root.clone(),
        python,
        workers,
        verbose: args.verbose,
        quiet: args.quiet,
        capture: !args.no_capture,
        maxfail,
        timeout,
        tb_style: tb_style.clone(),
        keyword_expr: args.keyword,
        marker_expr: args.marker,
        hypothesis,
    };

    let (results, summary): (Vec<TestCaseResult>, SessionSummary) =
        execute_tests(&discovered, &config, &run_options)?;
    let elapsed = started.elapsed();

    save_last_failed(&project_root, &results);
    print_summary(
        &results,
        &summary,
        elapsed,
        args.verbose,
        args.quiet,
        args.durations,
        &tb_style,
    );

    if let Some(junit_path) = &args.junitxml {
        write_junit_xml(junit_path, &results, &summary, elapsed)?;
    }

    if results.is_empty() {
        return Ok(ExitCode::from(5));
    }
    if summary.has_failures() {
        return Ok(ExitCode::from(1));
    }
    Ok(ExitCode::SUCCESS)
}

fn resolve_hypothesis_options(args: &TestArgs, config: &TestConfig) -> Result<HypothesisOptions> {
    let verbosity = args
        .hypothesis_verbosity
        .clone()
        .or_else(|| config.hypothesis.verbosity.clone());
    if let Some(level) = &verbosity
        && !matches!(level.as_str(), "quiet" | "normal" | "verbose" | "debug")
    {
        anyhow::bail!(
            "Invalid `[tool.omni.test.hypothesis].verbosity` `{level}`: expected `quiet`, `normal`, `verbose`, or `debug`"
        );
    }

    let cli_profile = args.hypothesis_profile.is_some();
    let (deadline_ms, deadline_disabled) = if cli_profile {
        (None, false)
    } else {
        match &config.hypothesis.deadline {
            Some(HypothesisDeadline::Flag(false) | HypothesisDeadline::Millis(0)) => (None, true),
            Some(HypothesisDeadline::Millis(ms)) => (Some(*ms), false),
            Some(HypothesisDeadline::Flag(true)) | None => (None, false),
        }
    };

    Ok(HypothesisOptions {
        profile: args
            .hypothesis_profile
            .clone()
            .or_else(|| config.hypothesis.profile.clone()),
        verbosity: if cli_profile {
            args.hypothesis_verbosity.clone()
        } else {
            verbosity
        },
        show_statistics: args.hypothesis_show_statistics || config.hypothesis.show_statistics,
        seed: args.hypothesis_seed.clone().or_else(|| {
            config
                .hypothesis
                .seed
                .as_ref()
                .map(config::HypothesisSeed::as_string)
        }),
        explain: args.hypothesis_explain || (!cli_profile && config.hypothesis.explain),
        max_examples: if cli_profile {
            None
        } else {
            config.hypothesis.max_examples
        },
        deadline_ms,
        deadline_disabled,
        derandomize: if cli_profile {
            None
        } else {
            config.hypothesis.derandomize
        },
        database: if cli_profile {
            None
        } else {
            config.hypothesis.database.clone()
        },
    })
}

fn resolve_workers(cli: Option<&str>, configured: Option<&config::WorkersSetting>) -> usize {
    if let Some(raw) = cli {
        if raw.eq_ignore_ascii_case("auto") {
            return std::thread::available_parallelism()
                .map(std::num::NonZeroUsize::get)
                .unwrap_or(1);
        }
        return raw.parse::<usize>().ok().unwrap_or(1).max(1);
    }
    if let Some(setting) = configured {
        return setting.resolve();
    }
    std::thread::available_parallelism()
        .map(std::num::NonZeroUsize::get)
        .unwrap_or(1)
}

fn last_failed_cache_path(project_root: &Path) -> PathBuf {
    project_root.join(".omni_cache").join("lastfailed.json")
}

fn load_last_failed(project_root: &Path) -> HashSet<String> {
    let path = last_failed_cache_path(project_root);
    let Ok(content) = fs_err::read_to_string(path) else {
        return HashSet::new();
    };
    serde_json::from_str(&content).unwrap_or_default()
}

fn save_last_failed(project_root: &Path, results: &[TestCaseResult]) {
    let failed: Vec<&str> = results
        .iter()
        .filter(|result| matches!(result.outcome, TestOutcome::Failed | TestOutcome::Error))
        .map(|result| result.node_id.as_str())
        .collect();

    let path = last_failed_cache_path(project_root);
    if failed.is_empty() {
        let _ = fs_err::remove_file(path);
        return;
    }
    if let Some(parent) = path.parent() {
        let _ = fs_err::create_dir_all(parent);
    }
    if let Ok(encoded) = serde_json::to_string_pretty(&failed) {
        let _ = fs_err::write(path, encoded);
    }
}

fn matches_last_failed(test: &DiscoveredTest, last_failed: &HashSet<String>) -> bool {
    let base = test.node_id();
    if last_failed.contains(&base) {
        return true;
    }
    let prefix = format!("{base}[");
    last_failed.iter().any(|entry| entry.starts_with(&prefix))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn executes_fixtures_parametrize_async_and_assertions_end_to_end() {
        let Some(python) = find_python(Path::new("."), None) else {
            return;
        };

        let temp = tempfile::tempdir().expect("tempdir");
        fs_err::write(
            temp.path().join("pyproject.toml"),
            r#"
[project]
name = "sample-proj"
version = "0.1.0"

[tool.omni.test]
testpaths = ["tests"]
env = { OMNI_SAMPLE_ENV = "ok" }
"#,
        )
        .expect("write pyproject");

        let tests_dir = temp.path().join("tests");
        fs_err::create_dir_all(&tests_dir).expect("mkdir");
        fs_err::write(
            tests_dir.join("conftest.py"),
            "import omni_test\n\n@omni_test.fixture\ndef base_value():\n    yield 40\n",
        )
        .expect("write conftest");

        fs_err::write(
            tests_dir.join("test_suite.py"),
            r#"
import os
import unittest
import omni_test

def test_fixture_and_env(base_value, tmp_path, monkeypatch):
    assert base_value == 40
    assert os.environ["OMNI_SAMPLE_ENV"] == "ok"
    p = tmp_path / "hello.txt"
    p.write_text("hi")
    assert p.read_text() == "hi"
    monkeypatch.setenv("TEMP_VAR", "123")
    assert os.environ["TEMP_VAR"] == "123"

@omni_test.mark.parametrize("a,b,expected", [
    (1, 2, 3),
    omni_test.param(2, 3, 5, id="two-plus-three"),
])
def test_parametrized(a, b, expected):
    assert a + b == expected

async def test_async():
    assert omni_test.approx(0.3) == 0.1 + 0.2

def test_raises_and_capsys(capsys):
    print("captured line")
    out = capsys.readouterr().out
    assert "captured line" in out
    with omni_test.raises(ValueError, match="boom"):
        raise ValueError("kaboom")

@omni_test.mark.skip(reason="not now")
def test_skipped():
    assert False

@omni_test.mark.xfail(reason="known")
def test_expected_fail():
    assert 1 == 2

class TestUnitStyle(unittest.TestCase):
    def test_eq(self):
        self.assertEqual(2 * 3, 6)

def test_failing():
    left = 10
    right = 20
    assert left == right
"#,
        )
        .expect("write test_suite.py");

        let config = TestConfig {
            testpaths: vec!["tests".to_string()],
            env: [("OMNI_SAMPLE_ENV".to_string(), "ok".to_string())]
                .into_iter()
                .collect(),
            ..TestConfig::default()
        };

        let discovered = discover_tests(temp.path(), &[], &config, None, None).expect("discover");
        assert_eq!(discovered.len(), 8);

        let options = RunOptions {
            project_root: temp.path().to_path_buf(),
            python,
            workers: 2,
            verbose: false,
            quiet: true,
            capture: true,
            maxfail: None,
            timeout: None,
            tb_style: "short".to_string(),
            keyword_expr: None,
            marker_expr: None,
            hypothesis: HypothesisOptions::default(),
        };

        let (results, summary) = execute_tests(&discovered, &config, &options).expect("execute");
        assert_eq!(summary.passed, 6);
        assert_eq!(summary.skipped, 1);
        assert_eq!(summary.xfailed, 1);
        assert_eq!(summary.failed, 1);
        let failure = results
            .iter()
            .find(|r| r.outcome == TestOutcome::Failed)
            .expect("one failure");
        let tb = failure.traceback.as_deref().unwrap_or("");
        assert!(
            tb.contains("assert left == right"),
            "expected failing source line in: {tb}"
        );
    }

    #[test]
    fn formats_pep678_notes_and_exception_groups_in_short_traceback() {
        let Some(python) = find_python(Path::new("."), None) else {
            return;
        };

        let temp = tempfile::tempdir().expect("tempdir");
        let tests_dir = temp.path().join("tests");
        fs_err::create_dir_all(&tests_dir).expect("mkdir");
        fs_err::write(
            tests_dir.join("test_notes_and_groups.py"),
            r#"
import sys
import unittest

def test_with_note():
    err = AssertionError("boom")
    if hasattr(err, "add_note"):
        err.add_note("Failing test case: test_with_note(x=10)")
    raise err

def test_with_group():
    if sys.version_info < (3, 11):
        raise AssertionError("fallback")
    first = ValueError("neg")
    first.add_note("Failing test case: x=-1")
    second = TypeError("pos")
    second.add_note("Failing test case: x=1")
    raise ExceptionGroup("Hypothesis found 2 distinct failures.", [first, second])

class _Holder:
    class TestCase(unittest.TestCase):
        def runTest(self):
            self.assertEqual(1 + 1, 2)

TestAssigned = _Holder.TestCase
"#,
        )
        .expect("write test_notes_and_groups.py");

        let config = TestConfig {
            testpaths: vec!["tests".to_string()],
            ..TestConfig::default()
        };
        let discovered = discover_tests(temp.path(), &[], &config, None, None).expect("discover");
        assert_eq!(discovered.len(), 3);

        let options = RunOptions {
            project_root: temp.path().to_path_buf(),
            python,
            workers: 1,
            verbose: false,
            quiet: true,
            capture: true,
            maxfail: None,
            timeout: None,
            tb_style: "short".to_string(),
            keyword_expr: None,
            marker_expr: None,
            hypothesis: HypothesisOptions::default(),
        };
        let (results, summary) = execute_tests(&discovered, &config, &options).expect("execute");
        assert_eq!(summary.passed, 1);
        assert_eq!(summary.failed, 2);

        let note_case = results
            .iter()
            .find(|r| r.node_id.ends_with("test_with_note"))
            .expect("note failure");
        let note_tb = note_case.traceback.as_deref().unwrap_or("");
        assert!(
            note_tb.contains("Failing test case: test_with_note(x=10)"),
            "expected PEP 678 note in short traceback:\n{note_tb}"
        );

        let group_case = results
            .iter()
            .find(|r| r.node_id.ends_with("test_with_group"))
            .expect("group failure");
        let group_tb = group_case.traceback.as_deref().unwrap_or("");
        assert!(
            group_tb.contains("Sub-exception 1/2")
                && group_tb.contains("Failing test case: x=-1")
                && group_tb.contains("Failing test case: x=1"),
            "expected ExceptionGroup sub-exceptions and notes in short traceback:\n{group_tb}"
        );
    }

    #[test]
    fn parses_hypothesis_pyproject_config() {
        let temp = tempfile::tempdir().expect("tempdir");
        fs_err::write(
            temp.path().join("pyproject.toml"),
            r#"
[project]
name = "hyp-cfg"
version = "0.1.0"

[tool.omni.test]
testpaths = ["tests"]

[tool.omni.test.hypothesis]
profile = "ci"
verbosity = "verbose"
show-statistics = true
seed = 12345
explain = true
max-examples = 250
deadline = false
derandomize = true
database = "none"
"#,
        )
        .expect("write pyproject.toml");

        let project = PyProject::discover(temp.path())
            .expect("discover")
            .expect("pyproject");
        let parsed: TestConfig = project
            .omni_section("test")
            .expect("parse [tool.omni.test]");
        assert_eq!(parsed.hypothesis.profile.as_deref(), Some("ci"));
        assert_eq!(parsed.hypothesis.verbosity.as_deref(), Some("verbose"));
        assert!(parsed.hypothesis.show_statistics);
        assert_eq!(
            parsed
                .hypothesis
                .seed
                .as_ref()
                .map(config::HypothesisSeed::as_string),
            Some("12345".to_string())
        );
        assert!(parsed.hypothesis.explain);
        assert_eq!(parsed.hypothesis.max_examples, Some(250));
        assert_eq!(
            parsed.hypothesis.deadline,
            Some(HypothesisDeadline::Flag(false))
        );
        assert_eq!(parsed.hypothesis.derandomize, Some(true));
        assert_eq!(parsed.hypothesis.database.as_deref(), Some("none"));
    }
}
