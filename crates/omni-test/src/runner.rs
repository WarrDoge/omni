//! Parallel Python worker pool and execution coordinator for `omni test`.

use std::collections::{BTreeMap, VecDeque};
use std::io::{BufRead, BufReader, Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use tempfile::Builder;

use crate::config::TestConfig;
use crate::discovery::DiscoveredTest;
use crate::reporter::{SessionSummary, TestCaseResult, TestOutcome, print_case_progress};

const WORKER_SCRIPT: &str = include_str!("worker.py");
const MAX_STDERR_TAIL_BYTES: usize = 64 * 1024;

/// Runtime Hypothesis options forwarded to Python test workers.
#[derive(Debug, Default, Clone, Serialize)]
pub struct HypothesisOptions {
    pub profile: Option<String>,
    pub verbosity: Option<String>,
    pub show_statistics: bool,
    pub seed: Option<String>,
    pub explain: bool,
    pub max_examples: Option<usize>,
    pub deadline_ms: Option<u64>,
    pub deadline_disabled: bool,
    pub derandomize: Option<bool>,
    pub database: Option<String>,
}

/// Runtime execution options for a test session.
#[derive(Debug, Clone)]
pub struct RunOptions {
    pub project_root: PathBuf,
    pub python: PathBuf,
    pub workers: usize,
    pub verbose: bool,
    pub quiet: bool,
    pub capture: bool,
    pub maxfail: Option<usize>,
    pub timeout: Option<u64>,
    pub tb_style: String,
    pub keyword_expr: Option<String>,
    pub marker_expr: Option<String>,
    pub hypothesis: HypothesisOptions,
}

#[derive(Debug, Serialize)]
struct BatchItem<'a> {
    node_id: String,
    class_name: Option<&'a str>,
    function_name: &'a str,
    requested_ids: &'a [String],
}

#[derive(Debug, Serialize)]
struct FileBatchPayload<'a> {
    file: &'a Path,
    tb_style: &'a str,
    capture: bool,
    timeout: Option<u64>,
    max_failures: Option<usize>,
    keyword_expr: Option<&'a str>,
    marker_expr: Option<&'a str>,
    hypothesis: &'a HypothesisOptions,
    items: Vec<BatchItem<'a>>,
}

#[derive(Debug, Deserialize)]
#[serde(tag = "event", rename_all = "snake_case")]
enum WorkerEvent {
    Case(TestCaseResult),
    BatchDone,
}

struct FileGroup {
    file: PathBuf,
    tests: Vec<DiscoveredTest>,
}

/// Runs all discovered tests across a pool of persistent Python worker processes.
pub fn execute_tests(
    tests: &[DiscoveredTest],
    config: &TestConfig,
    options: &RunOptions,
) -> Result<(Vec<TestCaseResult>, SessionSummary)> {
    let mut grouped: BTreeMap<PathBuf, Vec<DiscoveredTest>> = BTreeMap::new();
    for test in tests {
        grouped
            .entry(test.file.clone())
            .or_default()
            .push(test.clone());
    }

    // Write the embedded worker once to a temp `.py` file to avoid OS command-line length limits.
    let mut worker_file = Builder::new()
        .prefix("omni-test-worker-")
        .suffix(".py")
        .tempfile()
        .context("Failed to create temporary worker script file")?;
    worker_file.write_all(WORKER_SCRIPT.as_bytes())?;
    worker_file.flush()?;
    let worker_script_path = worker_file.path().to_path_buf();

    let queue: Arc<Mutex<VecDeque<FileGroup>>> = Arc::new(Mutex::new(
        grouped
            .into_iter()
            .map(|(file, tests)| FileGroup { file, tests })
            .collect(),
    ));

    let num_workers = options
        .workers
        .max(1)
        .min(queue.lock().map_or(1, |q| q.len().max(1)));
    let results: Arc<Mutex<Vec<TestCaseResult>>> = Arc::new(Mutex::new(Vec::new()));
    let summary: Arc<Mutex<SessionSummary>> = Arc::new(Mutex::new(SessionSummary::default()));
    let stop_flag = Arc::new(AtomicBool::new(false));
    let failure_count = Arc::new(AtomicUsize::new(0));
    let print_lock = Arc::new(Mutex::new(()));
    let first_error: Arc<Mutex<Option<anyhow::Error>>> = Arc::new(Mutex::new(None));

    thread::scope(|scope| {
        for _ in 0..num_workers {
            let queue = Arc::clone(&queue);
            let results = Arc::clone(&results);
            let summary = Arc::clone(&summary);
            let stop_flag = Arc::clone(&stop_flag);
            let failure_count = Arc::clone(&failure_count);
            let print_lock = Arc::clone(&print_lock);
            let first_error = Arc::clone(&first_error);
            let script_path = worker_script_path.as_path();

            scope.spawn(move || {
                if let Err(err) = worker_loop(
                    script_path,
                    &queue,
                    &results,
                    &summary,
                    &stop_flag,
                    &failure_count,
                    &print_lock,
                    config,
                    options,
                ) {
                    if let Ok(mut guard) = first_error.lock()
                        && guard.is_none()
                    {
                        *guard = Some(err);
                    }
                    stop_flag.store(true, Ordering::Relaxed);
                }
            });
        }
    });

    drop(worker_file);

    if let Some(err) = first_error.lock().ok().and_then(|mut g| g.take()) {
        return Err(err);
    }

    let final_results = results
        .lock()
        .map_err(|_| anyhow::anyhow!("Test results lock poisoned"))?
        .clone();
    let final_summary = summary
        .lock()
        .map_err(|_| anyhow::anyhow!("Test summary lock poisoned"))?
        .clone();

    Ok((final_results, final_summary))
}

fn worker_loop(
    worker_script_path: &Path,
    queue: &Mutex<VecDeque<FileGroup>>,
    results: &Mutex<Vec<TestCaseResult>>,
    summary: &Mutex<SessionSummary>,
    stop_flag: &AtomicBool,
    failure_count: &AtomicUsize,
    print_lock: &Mutex<()>,
    config: &TestConfig,
    options: &RunOptions,
) -> Result<()> {
    let mut cmd = Command::new(&options.python);
    cmd.arg("-u")
        .arg(worker_script_path)
        .current_dir(&options.project_root)
        .env("OMNI_TEST_ROOT", &options.project_root)
        .env("PYTHONDONTWRITEBYTECODE", "1")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(if options.capture {
            Stdio::piped()
        } else {
            Stdio::inherit()
        });

    if !config.pythonpath.is_empty() {
        let mut paths: Vec<PathBuf> = config
            .pythonpath
            .iter()
            .map(|entry| options.project_root.join(entry))
            .collect();
        if let Some(existing) = std::env::var_os("PYTHONPATH") {
            paths.extend(std::env::split_paths(&existing));
        }
        if let Ok(joined) = std::env::join_paths(paths) {
            cmd.env("PYTHONPATH", joined);
        }
    }

    for (key, value) in &config.env {
        cmd.env(key, value);
    }

    let mut child = cmd.spawn().with_context(|| {
        format!(
            "Failed to spawn Python test worker `{}`",
            options.python.display()
        )
    })?;

    let mut stdin = child.stdin.take().context("Failed to open worker stdin")?;
    let stdout = child
        .stdout
        .take()
        .context("Failed to open worker stdout")?;

    // Drain stderr concurrently on a dedicated thread so verbose imports cannot fill the pipe.
    let stderr_handle = child.stderr.take().map(|mut err_pipe| {
        thread::spawn(move || {
            let mut tail = Vec::new();
            let mut buf = [0u8; 4096];
            while let Ok(count) = err_pipe.read(&mut buf) {
                if count == 0 {
                    break;
                }
                tail.extend_from_slice(&buf[..count]);
                if tail.len() > MAX_STDERR_TAIL_BYTES {
                    let excess = tail.len() - MAX_STDERR_TAIL_BYTES;
                    tail.drain(..excess);
                }
            }
            String::from_utf8_lossy(&tail).into_owned()
        })
    });

    let mut reader = BufReader::new(stdout);
    let mut loop_error: Option<anyhow::Error> = None;

    loop {
        if stop_flag.load(Ordering::Relaxed) {
            break;
        }
        let next_group = {
            let Ok(mut guard) = queue.lock() else {
                break;
            };
            guard.pop_front()
        };
        let Some(group) = next_group else {
            break;
        };

        let remaining_failures = options.maxfail.map(|limit| {
            let current = failure_count.load(Ordering::Relaxed);
            limit.saturating_sub(current).max(1)
        });

        let items: Vec<BatchItem<'_>> = group
            .tests
            .iter()
            .map(|test| BatchItem {
                node_id: test.node_id(),
                class_name: test.class_name.as_deref(),
                function_name: &test.function_name,
                requested_ids: &test.requested_ids,
            })
            .collect();

        let payload = FileBatchPayload {
            file: &group.file,
            tb_style: &options.tb_style,
            capture: options.capture,
            timeout: options.timeout,
            max_failures: remaining_failures,
            keyword_expr: options.keyword_expr.as_deref(),
            marker_expr: options.marker_expr.as_deref(),
            hypothesis: &options.hypothesis,
            items,
        };

        let encoded = match serde_json::to_string(&payload) {
            Ok(val) => val,
            Err(err) => {
                loop_error = Some(err.into());
                break;
            }
        };

        if let Err(err) = writeln!(stdin, "{encoded}").and_then(|()| stdin.flush()) {
            loop_error = Some(anyhow::anyhow!(
                "Failed sending batch `{}` to Python worker: {err}",
                group.file.display()
            ));
            break;
        }

        let mut line = String::new();
        let mut batch_done = false;
        loop {
            line.clear();
            let read_bytes = match reader.read_line(&mut line) {
                Ok(n) => n,
                Err(err) => {
                    loop_error = Some(err.into());
                    break;
                }
            };
            if read_bytes == 0 {
                break;
            }
            let trimmed = line.trim();
            if trimmed.is_empty() {
                continue;
            }

            let event: WorkerEvent = match serde_json::from_str(trimmed) {
                Ok(ev) => ev,
                Err(err) => {
                    loop_error = Some(anyhow::anyhow!(
                        "Failed to decode worker event `{trimmed}`: {err}"
                    ));
                    break;
                }
            };

            match event {
                WorkerEvent::BatchDone => {
                    batch_done = true;
                    break;
                }
                WorkerEvent::Case(case_result) => {
                    let is_failure = matches!(
                        case_result.outcome,
                        TestOutcome::Failed | TestOutcome::Error
                    );

                    if let Ok(_guard) = print_lock.lock() {
                        print_case_progress(&case_result, options.verbose, options.quiet);
                    }

                    if let Ok(mut guard) = summary.lock() {
                        guard.record(case_result.outcome);
                    }
                    if let Ok(mut guard) = results.lock() {
                        guard.push(case_result);
                    }

                    if is_failure {
                        let total_failures = failure_count.fetch_add(1, Ordering::Relaxed) + 1;
                        if let Some(maxfail) = options.maxfail
                            && total_failures >= maxfail
                        {
                            stop_flag.store(true, Ordering::Relaxed);
                        }
                    }
                }
            }
        }

        if loop_error.is_some() {
            break;
        }

        if !batch_done {
            loop_error = Some(anyhow::anyhow!(
                "Python test worker terminated unexpectedly while running `{}`",
                group.file.display()
            ));
            break;
        }
    }

    let _ = writeln!(stdin, "{{\"cmd\":\"shutdown\"}}");
    drop(stdin);
    let status = child.wait().ok();
    let stderr_tail = stderr_handle
        .and_then(|handle| handle.join().ok())
        .unwrap_or_default();

    if let Some(err) = loop_error {
        let tail = stderr_tail.trim();
        if tail.is_empty() {
            return Err(err);
        }
        anyhow::bail!(
            "{err} (status: {:?})\nWorker stderr:\n{tail}",
            status.and_then(|s| s.code())
        );
    }

    Ok(())
}
