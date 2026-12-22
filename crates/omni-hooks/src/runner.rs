//! Hook execution engine with streaming file modification detection and aligned reporting.

use std::collections::BTreeMap;
use std::io::{self, Read, Write};
use std::path::Path;
use std::process::Command;

use anyhow::{Context, Result};
use omni_config::{find_python, find_venv, prepend_to_path, venv_bin_dir};
use owo_colors::OwoColorize;
use rayon::prelude::*;
use regex::Regex;
use sha2::{Digest, Sha256};

use crate::builtins::{is_readonly_builtin, run_builtin, safe_cli_path};
use crate::config::{HookDefinition, HookLanguage, HooksConfig};
use crate::files::filter_files_for_hook;

/// Execution result status for one configured hook.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HookStatus {
    Passed,
    Failed,
    Skipped,
}

/// Complete report for one executed hook.
#[derive(Debug, Clone)]
pub struct HookReport {
    pub id: String,
    pub name: String,
    pub status: HookStatus,
    pub detail: Option<String>,
    pub output: String,
}

/// Executes configured hooks for `stage` against `candidate_files`.
pub fn run_hooks(
    repo_root: &Path,
    config: &HooksConfig,
    stage: &str,
    hook_filter: Option<&str>,
    candidate_files: &[String],
    cli_fail_fast: bool,
    verbose: bool,
) -> Result<Vec<HookReport>> {
    let global_exclude = config
        .exclude
        .as_deref()
        .map(Regex::new)
        .transpose()
        .context("Invalid global `exclude` regex in `[tool.omni.hooks]`")?;

    let mut reports = Vec::new();
    let fail_fast = cli_fail_fast || config.fail_fast;
    let allow_in_place_edits = matches!(stage, "commit-msg" | "prepare-commit-msg");

    for hook in &config.hooks {
        if let Some(target_id) = hook_filter
            && hook.id != target_id
        {
            continue;
        }

        let stages = hook.effective_stages(&config.default_stages);
        if hook_filter.is_none() && !stages.iter().any(|item| item == stage) {
            continue;
        }

        let matched_files =
            filter_files_for_hook(repo_root, candidate_files, global_exclude.as_ref(), hook)?;

        if matched_files.is_empty() && !hook.always_run && !is_fileless_builtin(hook) {
            let report = HookReport {
                id: hook.id.clone(),
                name: hook.display_name().to_string(),
                status: HookStatus::Skipped,
                detail: Some("no files to check".to_string()),
                output: String::new(),
            };
            print_hook_report(&report, verbose);
            reports.push(report);
            continue;
        }

        let track_modifications = !allow_in_place_edits && hook_may_modify_files(hook);
        let before = if track_modifications {
            Some(fingerprint_files(repo_root, &matched_files)?)
        } else {
            None
        };

        let (mut passed, output) = execute_single_hook(repo_root, hook, &matched_files)?;

        let mut detail = None;
        if let Some(before_hashes) = before {
            let modified = find_modified_files(repo_root, &before_hashes)?;
            if !modified.is_empty() {
                passed = false;
                detail = Some(format!(
                    "files were modified by this hook ({})",
                    modified.join(", ")
                ));
            }
        }

        let status = if passed {
            HookStatus::Passed
        } else {
            HookStatus::Failed
        };

        let report = HookReport {
            id: hook.id.clone(),
            name: hook.display_name().to_string(),
            status,
            detail,
            output,
        };
        print_hook_report(&report, verbose);
        let failed = status == HookStatus::Failed;
        reports.push(report);

        if failed && (fail_fast || hook.fail_fast) {
            break;
        }
    }

    Ok(reports)
}

fn hook_may_modify_files(hook: &HookDefinition) -> bool {
    match hook.effective_language() {
        HookLanguage::Pygrep | HookLanguage::Fail => false,
        HookLanguage::Builtin => {
            let name = hook.builtin.as_deref().unwrap_or(&hook.id);
            !is_readonly_builtin(name)
        }
        HookLanguage::System | HookLanguage::Python | HookLanguage::Script => true,
    }
}

fn is_fileless_builtin(hook: &HookDefinition) -> bool {
    hook.effective_language() == HookLanguage::Builtin
        && matches!(
            hook.builtin.as_deref().unwrap_or(&hook.id),
            "no-commit-to-branch" | "omni-test"
        )
}

fn execute_single_hook(
    repo_root: &Path,
    hook: &HookDefinition,
    files: &[String],
) -> Result<(bool, String)> {
    match hook.effective_language() {
        HookLanguage::Builtin => {
            let builtin_name = hook.builtin.as_deref().unwrap_or(&hook.id);
            let outcome = run_builtin(builtin_name, repo_root, files, &hook.args)?;
            Ok((outcome.passed, outcome.output))
        }
        HookLanguage::Pygrep => run_pygrep_hook(repo_root, hook, files),
        HookLanguage::Fail => {
            let message = hook.entry.as_deref().unwrap_or("Matched forbidden files");
            let output = format!("{message}:\n{}", files.join("\n"));
            Ok((false, output))
        }
        HookLanguage::System | HookLanguage::Python | HookLanguage::Script => {
            run_command_hook(repo_root, hook, files)
        }
    }
}

fn run_pygrep_hook(
    repo_root: &Path,
    hook: &HookDefinition,
    files: &[String],
) -> Result<(bool, String)> {
    let pattern = hook
        .entry
        .as_deref()
        .with_context(|| format!("`pygrep` hook `{}` missing `entry` pattern", hook.id))?;
    let negate = hook.args.iter().any(|arg| arg == "--negate");
    let multiline = hook.args.iter().any(|arg| arg == "--multiline");
    let full_pattern = if multiline {
        format!("(?m){pattern}")
    } else {
        pattern.to_string()
    };
    let regex = Regex::new(&full_pattern)
        .with_context(|| format!("Invalid `pygrep` regex `{pattern}` on hook `{}`", hook.id))?;

    let findings: Vec<String> = files
        .par_iter()
        .flat_map_iter(|rel| {
            let abs = repo_root.join(rel);
            let content = match fs_err::read_to_string(&abs) {
                Ok(text) => text,
                Err(err) => return vec![format!("{rel}: failed to read: {err}")],
            };
            if negate {
                if !regex.is_match(&content) {
                    vec![format!("{rel}: pattern `{pattern}` did not match")]
                } else {
                    Vec::new()
                }
            } else {
                content
                    .lines()
                    .enumerate()
                    .filter(|(_, line)| regex.is_match(line))
                    .map(|(idx, line)| format!("{rel}:{}:{}", idx + 1, line))
                    .collect()
            }
        })
        .collect();

    if findings.is_empty() {
        Ok((true, String::new()))
    } else {
        Ok((false, findings.join("\n")))
    }
}

fn run_command_hook(
    repo_root: &Path,
    hook: &HookDefinition,
    files: &[String],
) -> Result<(bool, String)> {
    let entry = hook
        .entry
        .as_deref()
        .with_context(|| format!("Hook `{}` missing `entry`", hook.id))?;
    let parts = shlex::split(entry).with_context(|| {
        format!(
            "Failed to parse command entry `{entry}` on hook `{}`",
            hook.id
        )
    })?;
    let Some((program, entry_args)) = parts.split_first() else {
        return Ok((true, String::new()));
    };

    let program_path = if hook.effective_language() == HookLanguage::Script {
        repo_root.join(program).to_string_lossy().into_owned()
    } else {
        program.clone()
    };

    let mut cmd = Command::new(&program_path);
    cmd.args(entry_args).args(&hook.args).current_dir(repo_root);

    if hook.pass_filenames {
        for file in files {
            cmd.arg(safe_cli_path(file));
        }
    }

    if hook.effective_language() == HookLanguage::Python {
        if let Some(venv) = find_venv(repo_root) {
            cmd.env("VIRTUAL_ENV", &venv);
            cmd.env("PATH", prepend_to_path(&venv_bin_dir(&venv)));
        } else if let Some(python) = find_python(repo_root, None)
            && let Some(bin_dir) = python.parent()
        {
            cmd.env("PATH", prepend_to_path(bin_dir));
        }
    }

    for (key, value) in &hook.env {
        cmd.env(key, value);
    }

    let output = cmd
        .output()
        .with_context(|| format!("Failed to launch hook `{}` (`{program_path}`)", hook.id))?;

    let mut combined = String::new();
    combined.push_str(&String::from_utf8_lossy(&output.stdout));
    combined.push_str(&String::from_utf8_lossy(&output.stderr));

    Ok((output.status.success(), combined.trim().to_string()))
}

fn hash_file_streaming(path: &Path) -> Result<[u8; 32]> {
    let mut file = fs_err::File::open(path)?;
    let mut hasher = Sha256::new();
    let mut buf = [0u8; 8192];
    loop {
        let count = file.read(&mut buf)?;
        if count == 0 {
            break;
        }
        hasher.update(&buf[..count]);
    }
    Ok(hasher.finalize().into())
}

fn fingerprint_files(repo_root: &Path, files: &[String]) -> Result<BTreeMap<String, [u8; 32]>> {
    let mut map = BTreeMap::new();
    for rel in files {
        let digest = hash_file_streaming(&repo_root.join(rel))
            .with_context(|| format!("Failed to hash `{rel}` before hook execution"))?;
        map.insert(rel.clone(), digest);
    }
    Ok(map)
}

fn find_modified_files(
    repo_root: &Path,
    before: &BTreeMap<String, [u8; 32]>,
) -> Result<Vec<String>> {
    let mut modified = Vec::new();
    for (rel, old_digest) in before {
        let new_digest = hash_file_streaming(&repo_root.join(rel))
            .with_context(|| format!("Failed to hash `{rel}` after hook execution"))?;
        if &new_digest != old_digest {
            modified.push(rel.clone());
        }
    }
    Ok(modified)
}

fn print_hook_report(report: &HookReport, verbose: bool) {
    let mut stdout = io::stdout().lock();
    let label_width = 56usize;
    let dots = ".".repeat(label_width.saturating_sub(report.name.len()).max(3));

    let badge = match report.status {
        HookStatus::Passed => "Passed".green().bold().to_string(),
        HookStatus::Failed => "Failed".red().bold().to_string(),
        HookStatus::Skipped => "Skipped".yellow().to_string(),
    };

    let _ = writeln!(stdout, "{}{dots}{badge}", report.name);

    if let Some(detail) = &report.detail
        && (report.status == HookStatus::Failed || verbose)
    {
        let _ = writeln!(stdout, "  - {detail}");
    }

    if !report.output.is_empty() && (report.status == HookStatus::Failed || verbose) {
        for line in report.output.lines() {
            let _ = writeln!(stdout, "  {line}");
        }
    }
}
