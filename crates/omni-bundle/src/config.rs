//! Configuration schema for `[tool.omni.bundle]` in `pyproject.toml`.

use clap::ValueEnum;
use serde::{Deserialize, Serialize};

/// Execution strategy embedded into a built Python bundle.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Deserialize, Serialize, ValueEnum)]
#[serde(rename_all = "kebab-case")]
pub enum BundleMode {
    /// Extract dependencies once to a content-hashed cache directory (supports C extensions).
    #[default]
    Shiv,
    /// Import pure-Python packages directly from the zip archive via `zipimport`.
    Zipapp,
}

impl BundleMode {
    /// Returns the canonical lowercase identifier for metadata files.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Shiv => "shiv",
            Self::Zipapp => "zipapp",
        }
    }
}

/// Configuration loaded from `[tool.omni.bundle]` in `pyproject.toml`.
#[derive(Debug, Clone, Deserialize)]
#[serde(default, rename_all = "kebab-case")]
pub struct BundleConfig {
    /// Entry point in `module.path:callable` form.
    pub entry_point: Option<String>,
    /// Console script name defined under `[project.scripts]` in `pyproject.toml`.
    pub console_script: Option<String>,
    /// Path to a Python script to execute as `__main__`.
    pub script: Option<String>,
    /// Output bundle path relative to project root.
    pub output: Option<String>,
    /// Shebang interpreter line (without leading `#!`).
    pub python: String,
    /// Runtime loading mode (`shiv` or `zipapp`).
    pub mode: BundleMode,
    /// Include dependencies from the project's virtual environment `site-packages`.
    pub include_deps: bool,
    /// Compress archive members with deflate.
    pub compress: bool,
    /// Pre-compile `.pyc` bytecode files into the bundle.
    pub compile_bytecode: bool,
    /// Emit deterministic timestamps and entry ordering for reproducible hashes.
    pub reproducible: bool,
    /// Glob patterns excluded from the bundle.
    pub exclude: Vec<String>,
    /// Extra files or directories (relative to project root) added under `site-packages/`.
    pub extra_paths: Vec<String>,
}

impl Default for BundleConfig {
    fn default() -> Self {
        Self {
            entry_point: None,
            console_script: None,
            script: None,
            output: None,
            python: "/usr/bin/env python3".to_string(),
            mode: BundleMode::Shiv,
            include_deps: true,
            compress: true,
            compile_bytecode: false,
            reproducible: true,
            exclude: vec![
                "**/__pycache__/**".to_string(),
                "**/*.pyc".to_string(),
                "**/*.pyo".to_string(),
                "**/.DS_Store".to_string(),
            ],
            extra_paths: Vec::new(),
        }
    }
}
