//! Configuration schema for `[tool.omni.test]` in `pyproject.toml`.

use std::collections::BTreeMap;

use serde::Deserialize;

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
        }
    }
}
