//! Rust-based git hooks runner (`omni hooks`), replacing `pre-commit` and configured
//! exclusively via `[tool.omni.hooks]` in `pyproject.toml`.

pub mod builtins;
pub mod config;
pub mod files;
pub mod git;
pub mod runner;

use std::io::{self, Write};
use std::path::PathBuf;
use std::process::ExitCode;

use anyhow::{Context, Result};
use clap::{Parser, Subcommand};
use omni_config::PyProject;
use owo_colors::OwoColorize;

use crate::config::HooksConfig;
use crate::git::{
    StagedOnlyGuard, all_tracked_files, changed_files_in_range, diff_output, install_hook,
    is_regular_non_symlink_file, repo_root, staged_files, uninstall_hook,
};
use crate::runner::{HookStatus, run_hooks};

/// Command-line arguments for `omni hooks`.
#[derive(Debug, Parser)]
#[command(
    name = "omni hooks",
    about = "Manage and run git hooks defined under [tool.omni.hooks] in pyproject.toml."
)]
pub struct HooksArgs {
    #[command(subcommand)]
    pub command: HooksSubcommand,
}

/// Subcommands for `omni hooks`.
#[derive(Debug, Subcommand)]
pub enum HooksSubcommand {
    /// Install git hook shims into the repository.
    Install {
        /// Hook stages to install (defaults to `default-stages` in `pyproject.toml`).
        #[arg(short = 't', long = "hook-type", value_name = "STAGE")]
        hook_types: Vec<String>,
        /// Overwrite existing hooks instead of chaining them as `.legacy`.
        #[arg(short = 'f', long = "overwrite")]
        overwrite: bool,
    },
    /// Remove omni-managed git hook shims and restore `.legacy` hooks.
    Uninstall {
        /// Hook stages to uninstall (defaults to `default-stages` in `pyproject.toml`).
        #[arg(short = 't', long = "hook-type", value_name = "STAGE")]
        hook_types: Vec<String>,
    },
    /// Run configured hooks against staged, changed, explicit, or all tracked files.
    Run {
        /// Optional single hook ID to execute.
        hook_id: Option<String>,
        /// Run against all tracked files in the repository.
        #[arg(short = 'a', long = "all-files")]
        all_files: bool,
        /// Run against an explicit list of files.
        #[arg(long = "files", num_args = 1..)]
        files: Vec<PathBuf>,
        /// Run against files changed since this git ref.
        #[arg(long = "from-ref", value_name = "REF")]
        from_ref: Option<String>,
        /// End ref paired with `--from-ref` (defaults to `HEAD`).
        #[arg(long = "to-ref", value_name = "REF", default_value = "HEAD")]
        to_ref: String,
        /// Git hook stage to run (default `pre-commit`).
        #[arg(long = "hook-stage", default_value = "pre-commit")]
        hook_stage: String,
        /// Stop on first hook failure.
        #[arg(long = "fail-fast")]
        fail_fast: bool,
        /// Print `git diff` if any hook fails.
        #[arg(long = "show-diff-on-failure")]
        show_diff_on_failure: bool,
        /// Show output even for passing and skipped hooks.
        #[arg(short = 'v', long = "verbose")]
        verbose: bool,
    },
    /// List configured hooks from `[tool.omni.hooks]` in `pyproject.toml`.
    List,
    /// Validate `[tool.omni.hooks]` configuration in `pyproject.toml`.
    Validate,
}

/// Executes `omni hooks`.
pub fn run(args: HooksArgs) -> Result<ExitCode> {
    let cwd = std::env::current_dir().context("Failed to determine current directory")?;
    let pyproject = PyProject::discover_required(&cwd)?;
    let config: HooksConfig = pyproject.omni_section("hooks")?;

    match args.command {
        HooksSubcommand::Validate => {
            config.validate()?;
            let mut stdout = io::stdout().lock();
            writeln!(
                stdout,
                "{} {} hook(s) validated in {}",
                "OK".green().bold(),
                config.hooks.len(),
                pyproject.path.display()
            )?;
            Ok(ExitCode::SUCCESS)
        }
        HooksSubcommand::List => {
            config.validate()?;
            let mut stdout = io::stdout().lock();
            if config.hooks.is_empty() {
                writeln!(
                    stdout,
                    "No hooks configured under [tool.omni.hooks] in {}",
                    pyproject.path.display()
                )?;
                return Ok(ExitCode::SUCCESS);
            }
            for hook in &config.hooks {
                let stages = hook.effective_stages(&config.default_stages).join(",");
                let kind = match hook.effective_language() {
                    config::HookLanguage::Builtin => {
                        format!("builtin:{}", hook.builtin.as_deref().unwrap_or(&hook.id))
                    }
                    config::HookLanguage::System => "system".to_string(),
                    config::HookLanguage::Python => "python".to_string(),
                    config::HookLanguage::Script => "script".to_string(),
                    config::HookLanguage::Pygrep => "pygrep".to_string(),
                    config::HookLanguage::Fail => "fail".to_string(),
                };
                writeln!(
                    stdout,
                    "{:<24} {:<24} [{}] {}",
                    hook.id,
                    kind,
                    stages,
                    hook.display_name()
                )?;
            }
            Ok(ExitCode::SUCCESS)
        }
        HooksSubcommand::Install {
            hook_types,
            overwrite,
        } => {
            config.validate()?;
            let root = repo_root(&pyproject.root)?;
            let stages = if hook_types.is_empty() {
                config.default_stages
            } else {
                hook_types
            };
            let mut stdout = io::stdout().lock();
            for stage in stages {
                let installed = install_hook(&root, &stage, overwrite)?;
                writeln!(
                    stdout,
                    "{} hook `{stage}` at {}",
                    "Installed".green().bold(),
                    installed.display()
                )?;
            }
            Ok(ExitCode::SUCCESS)
        }
        HooksSubcommand::Uninstall { hook_types } => {
            let root = repo_root(&pyproject.root)?;
            let stages = if hook_types.is_empty() {
                config.default_stages
            } else {
                hook_types
            };
            let mut stdout = io::stdout().lock();
            for stage in stages {
                if uninstall_hook(&root, &stage)? {
                    writeln!(stdout, "{} hook `{stage}`", "Uninstalled".green().bold())?;
                } else {
                    writeln!(stdout, "No omni hook installed for `{stage}`")?;
                }
            }
            Ok(ExitCode::SUCCESS)
        }
        HooksSubcommand::Run {
            hook_id,
            all_files,
            files,
            from_ref,
            to_ref,
            hook_stage,
            fail_fast,
            show_diff_on_failure,
            verbose,
        } => {
            config.validate()?;
            let root = repo_root(&pyproject.root).unwrap_or_else(|_| pyproject.root.clone());

            let mut _staged_guard = None;
            let candidate_files = if !files.is_empty() {
                files
                    .into_iter()
                    .filter_map(|path| {
                        let abs = if path.is_absolute() {
                            path
                        } else {
                            cwd.join(path)
                        };
                        if !is_regular_non_symlink_file(&abs) {
                            return None;
                        }
                        Some(
                            abs.strip_prefix(&root)
                                .unwrap_or(&abs)
                                .to_string_lossy()
                                .replace('\\', "/"),
                        )
                    })
                    .collect()
            } else if all_files {
                all_tracked_files(&root)?
            } else if let Some(from) = &from_ref {
                changed_files_in_range(&root, from, &to_ref)?
            } else {
                let staged = staged_files(&root)?;
                if hook_stage == "pre-commit" {
                    _staged_guard = Some(StagedOnlyGuard::enter(&root, &staged)?);
                }
                staged
            };

            let reports = run_hooks(
                &root,
                &config,
                &hook_stage,
                hook_id.as_deref(),
                &candidate_files,
                fail_fast,
                verbose,
            )?;

            let any_failed = reports
                .iter()
                .any(|report| report.status == HookStatus::Failed);

            if any_failed && show_diff_on_failure {
                if let Ok(diff) = diff_output(&root)
                    && !diff.is_empty()
                {
                    let mut stdout = io::stdout().lock();
                    let _ = writeln!(stdout, "\n{diff}");
                }
            }

            Ok(if any_failed {
                ExitCode::from(1)
            } else {
                ExitCode::SUCCESS
            })
        }
    }
}

#[cfg(test)]
mod tests {
    use std::process::Command;

    use super::*;

    #[test]
    fn runs_builtin_pygrep_and_install_uninstall_in_git_repo() {
        let temp = tempfile::tempdir().expect("tempdir");
        let root = temp.path();

        assert!(
            Command::new("git")
                .args(["init", "-q"])
                .current_dir(root)
                .status()
                .expect("git init")
                .success()
        );

        fs_err::write(
            root.join("pyproject.toml"),
            r#"
[project]
name = "hooks-demo"
version = "0.1.0"

[tool.omni.hooks]
default-stages = ["pre-commit"]

[[tool.omni.hooks.hooks]]
id = "trailing-ws"
builtin = "trailing-whitespace"

[[tool.omni.hooks.hooks]]
id = "eof"
builtin = "end-of-file-fixer"

[[tool.omni.hooks.hooks]]
id = "ast"
builtin = "check-ast"

[[tool.omni.hooks.hooks]]
id = "no-pdb"
name = "Forbid pdb"
language = "pygrep"
entry = "import pdb"
types = ["python"]
"#,
        )
        .expect("write pyproject");

        fs_err::write(root.join("app.py"), "x = 1   \nprint(x)").expect("write app.py");

        let pyproject = PyProject::discover_required(root).expect("discover");
        let config: HooksConfig = pyproject.omni_section("hooks").expect("hooks config");
        config.validate().expect("validate");

        // First run modifies `app.py` (trailing whitespace + missing final newline) -> fails.
        let files = vec!["app.py".to_string()];
        let reports =
            run_hooks(root, &config, "pre-commit", None, &files, false, false).expect("first run");
        assert_eq!(reports[0].status, HookStatus::Failed);
        assert_eq!(reports[1].status, HookStatus::Failed);
        assert_eq!(reports[2].status, HookStatus::Passed);
        assert_eq!(reports[3].status, HookStatus::Passed);

        // Second run after automatic fix passes completely.
        let second =
            run_hooks(root, &config, "pre-commit", None, &files, false, false).expect("second run");
        assert!(second.iter().all(|r| r.status == HookStatus::Passed));
        assert_eq!(
            fs_err::read_to_string(root.join("app.py")).expect("read"),
            "x = 1\nprint(x)\n"
        );

        // Install and uninstall shims cleanly.
        let installed = install_hook(root, "pre-commit", false).expect("install");
        assert!(installed.is_file());
        assert!(uninstall_hook(root, "pre-commit").expect("uninstall"));
        assert!(!installed.exists());
    }
}
