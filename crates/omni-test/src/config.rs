//! Configuration schema for `[tool.omni.test]` in `pyproject.toml`.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

/// Worker parallelism setting for `omni test`.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(untagged)]
pub enum WorkersSetting {
    /// Explicit worker count.
    Count(usize),
    /// Keyword such as `"auto"`.
    Keyword(String),
}

impl WorkersSetting {
    /// Resolves this setting into a concrete non-zero worker count.
    pub(crate) fn resolve(&self) -> usize {
        match self {
            Self::Count(count) => (*count).max(1),
            Self::Keyword(keyword) if keyword.eq_ignore_ascii_case("auto") => {
                std::thread::available_parallelism()
                    .map(std::num::NonZeroUsize::get)
                    .unwrap_or(1)
            }
            Self::Keyword(other) => other.parse::<usize>().ok().unwrap_or(1).max(1),
        }
    }
}

/// Seed value in `[tool.omni.test.hypothesis]`, accepting either integer or string.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize)]
#[serde(untagged)]
pub enum HypothesisSeed {
    /// Numeric seed.
    Int(i64),
    /// String seed (parsed as int if numeric, otherwise hashed by Hypothesis).
    Str(String),
}

impl HypothesisSeed {
    /// Converts this seed into its string representation for worker configuration.
    pub fn as_string(&self) -> String {
        match self {
            Self::Int(val) => val.to_string(),
            Self::Str(val) => val.clone(),
        }
    }
}

/// Per-example deadline in `[tool.omni.test.hypothesis]`.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize)]
#[serde(untagged)]
pub enum HypothesisDeadline {
    /// Set `false` to disable the deadline (`true` keeps Hypothesis default).
    Flag(bool),
    /// Deadline duration in milliseconds (`0` disables the deadline).
    Millis(u64),
}

/// Hypothesis settings loaded from `[tool.omni.test.hypothesis]` in `pyproject.toml`.
#[derive(Debug, Default, Clone, PartialEq, Eq, Deserialize)]
#[serde(default, rename_all = "kebab-case")]
pub struct HypothesisConfig {
    /// Registered Hypothesis settings profile to load.
    pub profile: Option<String>,
    /// Verbosity override (`quiet`, `normal`, `verbose`, `debug`).
    pub verbosity: Option<String>,
    /// Print Hypothesis statistics summary after the test session.
    pub show_statistics: bool,
    /// Deterministic global seed.
    pub seed: Option<HypothesisSeed>,
    /// Enable the `explain` phase on failing Hypothesis tests.
    pub explain: bool,
    /// Maximum number of generated examples per test.
    pub max_examples: Option<usize>,
    /// Per-example deadline in milliseconds, or `false`/`0` to disable.
    pub deadline: Option<HypothesisDeadline>,
    /// Run Hypothesis in derandomized mode.
    pub derandomize: Option<bool>,
    /// Path to Hypothesis example database directory, or `"none"` to disable.
    pub database: Option<String>,
}

/// Configuration loaded from `[tool.omni.test]` in `pyproject.toml`.
#[derive(Debug, Clone, Deserialize)]
#[serde(default, rename_all = "kebab-case")]
pub struct TestConfig {
    /// Directories or files searched when no CLI paths are given.
    pub testpaths: Vec<String>,
    /// Glob patterns matching test filenames.
    pub python_files: Vec<String>,
    /// Glob patterns matching test class names.
    pub python_classes: Vec<String>,
    /// Glob patterns matching test function/method names.
    pub python_functions: Vec<String>,
    /// Directory globs excluded from test discovery.
    pub norecursedirs: Vec<String>,
    /// Registered custom markers (`name: description`).
    pub markers: Vec<String>,
    /// Default worker count (`"auto"` or positive integer).
    pub workers: Option<WorkersSetting>,
    /// Stop on first failure.
    pub fail_fast: bool,
    /// Optional per-test timeout in seconds.
    pub timeout: Option<u64>,
    /// Environment variables injected into test workers.
    pub env: BTreeMap<String, String>,
    /// Extra `PYTHONPATH` entries relative to project root.
    pub pythonpath: Vec<String>,
    /// First-class Hypothesis property-testing settings (`[tool.omni.test.hypothesis]`).
    pub hypothesis: HypothesisConfig,
}

impl Default for TestConfig {
    fn default() -> Self {
        Self {
            testpaths: Vec::new(),
            python_files: vec!["test_*.py".to_string(), "*_test.py".to_string()],
            python_classes: vec!["Test*".to_string()],
            python_functions: vec!["test_*".to_string()],
            norecursedirs: vec![
                ".git".to_string(),
                ".hg".to_string(),
                ".venv".to_string(),
                "venv".to_string(),
                "__pycache__".to_string(),
                "node_modules".to_string(),
                "build".to_string(),
                "dist".to_string(),
                "target".to_string(),
                "vendor".to_string(),
                ".omni_cache".to_string(),
                "*.egg-info".to_string(),
            ],
            markers: Vec::new(),
            workers: None,
            fail_fast: false,
            timeout: None,
            env: BTreeMap::new(),
            pythonpath: Vec::new(),
            hypothesis: HypothesisConfig::default(),
        }
    }
}
