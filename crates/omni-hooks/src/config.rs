//! Configuration schema for `[tool.omni.hooks]` in `pyproject.toml`.

use std::collections::{BTreeMap, HashSet};

use anyhow::{Context, Result, bail};
use regex::Regex;
use serde::Deserialize;

/// Supported git hook stages.
pub const VALID_STAGES: &[&str] = &[
    "pre-commit",
    "pre-merge-commit",
    "pre-push",
    "prepare-commit-msg",
    "commit-msg",
    "post-commit",
    "post-checkout",
    "post-merge",
    "post-rewrite",
    "manual",
];

/// Supported built-in native Rust hook names.
pub const VALID_BUILTINS: &[&str] = &[
    "trailing-whitespace",
    "end-of-file-fixer",
    "mixed-line-ending",
    "check-merge-conflict",
    "check-added-large-files",
    "check-toml",
    "check-json",
    "detect-private-key",
    "check-case-conflict",
    "no-commit-to-branch",
    "check-ast",
    "omni-lint",
    "omni-format",
    "omni-check",
    "omni-test",
];

/// Execution language/mechanism of a hook.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum HookLanguage {
    /// Built-in pure-Rust hook provided directly by `omni`.
    Builtin,
    /// System executable resolved from `PATH`.
    #[default]
    System,
    /// Command executed with the project's `.venv` activated on `PATH`.
    Python,
    /// Repository-relative executable script.
    Script,
    /// Native Rust regular-expression grep check against matched files.
    Pygrep,
    /// Always fails when any matching file is present.
    Fail,
}

/// Top-level `[tool.omni.hooks]` table in `pyproject.toml`.
#[derive(Debug, Clone, Deserialize)]
#[serde(default, rename_all = "kebab-case")]
pub struct HooksConfig {
    /// Stages applied to hooks that do not specify their own `stages`.
    pub default_stages: Vec<String>,
    /// Stop executing remaining hooks after the first failure.
    pub fail_fast: bool,
    /// Global exclusion regex applied to all hooks.
    pub exclude: Option<String>,
    /// Ordered list of hook definitions (`[[tool.omni.hooks.hooks]]`).
    pub hooks: Vec<HookDefinition>,
}

impl Default for HooksConfig {
    fn default() -> Self {
        Self {
            default_stages: vec!["pre-commit".to_string()],
            fail_fast: false,
            exclude: None,
            hooks: Vec::new(),
        }
    }
}

/// Definition of an individual git hook under `[[tool.omni.hooks.hooks]]`.
#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub struct HookDefinition {
    /// Unique identifier for the hook.
    pub id: String,
    /// Human-readable display name (defaults to `id`).
    pub name: Option<String>,
    /// Built-in hook name (implies `language = "builtin"`).
    pub builtin: Option<String>,
    /// Command line or regex pattern (`pygrep`) or error message (`fail`).
    pub entry: Option<String>,
    /// Hook execution language (inferred as `builtin` when `builtin` is set).
    pub language: Option<HookLanguage>,
    /// Extra arguments appended to the hook command or passed to a built-in hook.
    #[serde(default)]
    pub args: Vec<String>,
    /// Regex matching candidate repository-relative file paths.
    pub files: Option<String>,
    /// Regex excluding candidate repository-relative file paths.
    pub exclude: Option<String>,
    /// Require all of these file type tags (logical AND).
    #[serde(default)]
    pub types: Vec<String>,
    /// Require at least one of these file type tags (logical OR).
    #[serde(default)]
    pub types_or: Vec<String>,
    /// Exclude files matching any of these type tags.
    #[serde(default)]
    pub exclude_types: Vec<String>,
    /// Git hook stages on which this hook runs.
    #[serde(default)]
    pub stages: Vec<String>,
    /// Pass matched filenames as trailing arguments (default `true`).
    #[serde(default = "default_true")]
    pub pass_filenames: bool,
    /// Run even when no files match (default `false`).
    #[serde(default)]
    pub always_run: bool,
    /// Run sequentially instead of splitting filenames across threads.
    #[serde(default)]
    pub require_serial: bool,
    /// Stop remaining hooks if this specific hook fails.
    #[serde(default)]
    pub fail_fast: bool,
    /// Environment variables set while running the hook.
    #[serde(default)]
    pub env: BTreeMap<String, String>,
}

const fn default_true() -> bool {
    true
}

impl HookDefinition {
    /// Returns the display label shown in terminal output.
    pub fn display_name(&self) -> &str {
        self.name.as_deref().unwrap_or(&self.id)
    }

    /// Resolves the effective language of this hook.
    pub fn effective_language(&self) -> HookLanguage {
        if let Some(language) = self.language {
            return language;
        }
        if self.builtin.is_some() {
            HookLanguage::Builtin
        } else {
            HookLanguage::System
        }
    }

    /// Resolves the effective stages for this hook.
    pub fn effective_stages<'a>(&'a self, defaults: &'a [String]) -> &'a [String] {
        if self.stages.is_empty() {
            defaults
        } else {
            &self.stages
        }
    }
}

impl HooksConfig {
    /// Validates hook definitions, regex patterns, built-in names, and stage identifiers.
    pub fn validate(&self) -> Result<()> {
        for stage in &self.default_stages {
            if !VALID_STAGES.contains(&stage.as_str()) {
                bail!("Unknown default stage `{stage}` in `[tool.omni.hooks]`");
            }
        }
        if let Some(pattern) = &self.exclude {
            Regex::new(pattern)
                .with_context(|| format!("Invalid global exclude regex `{pattern}`"))?;
        }

        let mut seen_ids = HashSet::new();
        for hook in &self.hooks {
            if !seen_ids.insert(hook.id.as_str()) {
                bail!("Duplicate hook id `{}` in `[tool.omni.hooks]`", hook.id);
            }
            for stage in &hook.stages {
                if !VALID_STAGES.contains(&stage.as_str()) {
                    bail!("Unknown stage `{stage}` on hook `{}`", hook.id);
                }
            }
            if let Some(files) = &hook.files {
                Regex::new(files).with_context(|| {
                    format!("Invalid `files` regex `{files}` on hook `{}`", hook.id)
                })?;
            }
            if let Some(exclude) = &hook.exclude {
                Regex::new(exclude).with_context(|| {
                    format!("Invalid `exclude` regex `{exclude}` on hook `{}`", hook.id)
                })?;
            }

            match hook.effective_language() {
                HookLanguage::Builtin => {
                    let name = hook.builtin.as_deref().unwrap_or(&hook.id);
                    if !VALID_BUILTINS.contains(&name) {
                        bail!(
                            "Unknown built-in hook `{name}` on hook `{}`. Valid built-ins: {}",
                            hook.id,
                            VALID_BUILTINS.join(", ")
                        );
                    }
                }
                HookLanguage::Pygrep => {
                    let pattern = hook.entry.as_deref().with_context(|| {
                        format!(
                            "Hook `{}` with language `pygrep` requires an `entry` regex",
                            hook.id
                        )
                    })?;
                    Regex::new(pattern).with_context(|| {
                        format!("Invalid `pygrep` regex `{pattern}` on hook `{}`", hook.id)
                    })?;
                }
                HookLanguage::System | HookLanguage::Python | HookLanguage::Script => {
                    if hook
                        .entry
                        .as_deref()
                        .is_none_or(|value| value.trim().is_empty())
                    {
                        bail!("Hook `{}` requires a non-empty `entry` command", hook.id);
                    }
                }
                HookLanguage::Fail => {}
            }
        }

        Ok(())
    }
}
