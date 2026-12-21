//! Native pure-Rust built-in hooks executed without Python or shell overhead.

use std::collections::BTreeMap;
use std::path::Path;
use std::process::Command;

use anyhow::{Context, Result, bail};
use rayon::prelude::*;
use ruff_python_parser::parse_module;

use crate::files::classify_file;
use crate::git::current_branch;

/// Result of running a single built-in hook.
#[derive(Debug, Clone)]
pub struct BuiltinOutcome {
    pub passed: bool,
    pub output: String,
}

impl BuiltinOutcome {
    fn pass() -> Self {
        Self {
            passed: true,
            output: String::new(),
        }
    }

    fn fail(output: String) -> Self {
        Self {
            passed: false,
            output,
        }
    }
}

/// Returns `true` if a built-in hook is strictly read-only and never modifies files on disk.
pub fn is_readonly_builtin(name: &str) -> bool {
    matches!(
        name,
        "check-merge-conflict"
            | "check-added-large-files"
            | "check-toml"
            | "check-json"
            | "detect-private-key"
            | "check-case-conflict"
            | "no-commit-to-branch"
            | "check-ast"
    )
}

/// Dispatches execution of a named built-in hook.
pub fn run_builtin(
    name: &str,
    repo_root: &Path,
    files: &[String],
    args: &[String],
) -> Result<BuiltinOutcome> {
    match name {
        "trailing-whitespace" => Ok(hook_trailing_whitespace(repo_root, files, args)),
        "end-of-file-fixer" => Ok(hook_end_of_file_fixer(repo_root, files)),
        "mixed-line-ending" => hook_mixed_line_ending(repo_root, files, args),
        "check-merge-conflict" => Ok(hook_check_merge_conflict(repo_root, files)),
        "check-added-large-files" => Ok(hook_check_large_files(repo_root, files, args)),
        "check-toml" => Ok(hook_check_toml(repo_root, files)),
        "check-json" => Ok(hook_check_json(repo_root, files)),
        "detect-private-key" => Ok(hook_detect_private_key(repo_root, files)),
        "check-case-conflict" => Ok(hook_check_case_conflict(files)),
        "no-commit-to-branch" => hook_no_commit_to_branch(repo_root, args),
        "check-ast" => Ok(hook_check_ast(repo_root, files)),
        "omni-lint" => hook_omni_subcommand("lint", repo_root, files, args, true),
        "omni-format" => hook_omni_subcommand("format", repo_root, files, args, true),
        "omni-check" => hook_omni_subcommand("check", repo_root, files, args, true),
        "omni-test" => hook_omni_subcommand("test", repo_root, files, args, false),
        other => bail!("Unknown built-in hook `{other}`"),
    }
}

fn hook_trailing_whitespace(repo_root: &Path, files: &[String], args: &[String]) -> BuiltinOutcome {
    let preserve_markdown = args
        .iter()
        .any(|arg| arg.starts_with("--markdown-linebreak-ext"));
    let mut messages = Vec::new();

    for rel in files {
        let abs = repo_root.join(rel);
        if !classify_file(&abs).contains("text") {
            continue;
        }
        let content = match fs_err::read_to_string(&abs) {
            Ok(text) => text,
            Err(err) => {
                messages.push(format!("{rel}: failed to read: {err}"));
                continue;
            }
        };
        let is_md = preserve_markdown
            && abs
                .extension()
                .and_then(|ext| ext.to_str())
                .is_some_and(|ext| ext.eq_ignore_ascii_case("md"));

        let mut changed = false;
        let mut out = String::with_capacity(content.len());
        for segment in content.split_inclusive('\n') {
            let (line, ending) = if let Some(stripped) = segment.strip_suffix("\r\n") {
                (stripped, "\r\n")
            } else if let Some(stripped) = segment.strip_suffix('\n') {
                (stripped, "\n")
            } else {
                (segment, "")
            };

            let trimmed = if is_md && line.ends_with("  ") {
                let without = line.trim_end_matches([' ', '\t']);
                if without.is_empty() {
                    String::new()
                } else {
                    format!("{without}  ")
                }
            } else {
                line.trim_end_matches([' ', '\t']).to_string()
            };

            if trimmed != line {
                changed = true;
            }
            out.push_str(&trimmed);
            out.push_str(ending);
        }

        if changed {
            match fs_err::write(&abs, out) {
                Ok(()) => messages.push(format!("Fixing {rel}")),
                Err(err) => messages.push(format!("{rel}: failed to write fix: {err}")),
            }
        }
    }

    if messages.is_empty() {
        BuiltinOutcome::pass()
    } else {
        BuiltinOutcome::fail(messages.join("\n"))
    }
}

fn hook_end_of_file_fixer(repo_root: &Path, files: &[String]) -> BuiltinOutcome {
    let mut messages = Vec::new();

    for rel in files {
        let abs = repo_root.join(rel);
        if !classify_file(&abs).contains("text") {
            continue;
        }
        let content = match fs_err::read_to_string(&abs) {
            Ok(text) => text,
            Err(err) => {
                messages.push(format!("{rel}: failed to read: {err}"));
                continue;
            }
        };
        if content.is_empty() {
            continue;
        }

        let trimmed = content.trim_end_matches(['\r', '\n']);
        let expected = if trimmed.is_empty() {
            String::new()
        } else {
            format!("{trimmed}\n")
        };

        if expected != content {
            match fs_err::write(&abs, expected) {
                Ok(()) => messages.push(format!("Fixing {rel}")),
                Err(err) => messages.push(format!("{rel}: failed to write fix: {err}")),
            }
        }
    }

    if messages.is_empty() {
        BuiltinOutcome::pass()
    } else {
        BuiltinOutcome::fail(messages.join("\n"))
    }
}

fn parse_mixed_line_ending_mode(args: &[String]) -> Result<&str> {
    let mut mode = "auto";
    let mut idx = 0usize;
    while idx < args.len() {
        if let Some(value) = args[idx].strip_prefix("--fix=") {
            mode = value;
            idx += 1;
        } else if args[idx] == "--fix" || args[idx] == "-f" {
            let value = args
                .get(idx + 1)
                .context("`--fix` option on `mixed-line-ending` requires a value (`auto`, `lf`, `crlf`, `no`)")?;
            mode = value.as_str();
            idx += 2;
        } else {
            bail!("Unknown argument `{}` for `mixed-line-ending`", args[idx]);
        }
    }

    match mode {
        "auto" | "lf" | "crlf" | "no" => Ok(mode),
        other => bail!(
            "Invalid `mixed-line-ending` mode `{other}`: expected `auto`, `lf`, `crlf`, or `no`"
        ),
    }
}

fn hook_mixed_line_ending(
    repo_root: &Path,
    files: &[String],
    args: &[String],
) -> Result<BuiltinOutcome> {
    let mode = parse_mixed_line_ending_mode(args)?;
    let mut messages = Vec::new();

    for rel in files {
        let abs = repo_root.join(rel);
        if !classify_file(&abs).contains("text") {
            continue;
        }
        let content = match fs_err::read_to_string(&abs) {
            Ok(text) => text,
            Err(err) => {
                messages.push(format!("{rel}: failed to read: {err}"));
                continue;
            }
        };

        let crlf_count = content.matches("\r\n").count();
        let lf_count = content.matches('\n').count().saturating_sub(crlf_count);
        let is_mixed = crlf_count > 0 && lf_count > 0;

        match mode {
            "no" => {
                if is_mixed {
                    messages.push(format!("{rel}: mixed line endings"));
                }
            }
            "lf" => {
                if crlf_count > 0 {
                    let normalized = content.replace("\r\n", "\n");
                    match fs_err::write(&abs, normalized) {
                        Ok(()) => messages.push(format!("Fixing {rel}")),
                        Err(err) => messages.push(format!("{rel}: failed to write fix: {err}")),
                    }
                }
            }
            "crlf" => {
                if lf_count > 0 {
                    let normalized = content.replace("\r\n", "\n").replace('\n', "\r\n");
                    match fs_err::write(&abs, normalized) {
                        Ok(()) => messages.push(format!("Fixing {rel}")),
                        Err(err) => messages.push(format!("{rel}: failed to write fix: {err}")),
                    }
                }
            }
            "auto" if is_mixed => {
                // Preserve uniform files; for mixed files normalize to the dominant line ending.
                let normalized = if crlf_count > lf_count {
                    content.replace("\r\n", "\n").replace('\n', "\r\n")
                } else {
                    content.replace("\r\n", "\n")
                };
                match fs_err::write(&abs, normalized) {
                    Ok(()) => messages.push(format!("Fixing {rel}")),
                    Err(err) => messages.push(format!("{rel}: failed to write fix: {err}")),
                }
            }
            _ => {}
        }
    }

    if messages.is_empty() {
        Ok(BuiltinOutcome::pass())
    } else {
        Ok(BuiltinOutcome::fail(messages.join("\n")))
    }
}

fn hook_check_merge_conflict(repo_root: &Path, files: &[String]) -> BuiltinOutcome {
    let mut hits = Vec::new();

    for rel in files {
        let abs = repo_root.join(rel);
        if !classify_file(&abs).contains("text") {
            continue;
        }
        let content = match fs_err::read_to_string(&abs) {
            Ok(text) => text,
            Err(err) => {
                hits.push(format!("{rel}: failed to read: {err}"));
                continue;
            }
        };
        for (idx, line) in content.lines().enumerate() {
            if line == "=======" || line.starts_with("<<<<<<< ") || line.starts_with(">>>>>>> ") {
                hits.push(format!(
                    "Merge conflict string `{}` found in {rel}:{}",
                    line.trim(),
                    idx + 1
                ));
            }
        }
    }

    if hits.is_empty() {
        BuiltinOutcome::pass()
    } else {
        BuiltinOutcome::fail(hits.join("\n"))
    }
}

fn hook_check_large_files(repo_root: &Path, files: &[String], args: &[String]) -> BuiltinOutcome {
    let max_kb: u64 = args
        .iter()
        .find_map(|arg| arg.strip_prefix("--maxkb="))
        .and_then(|val| val.parse().ok())
        .unwrap_or(500);
    let max_bytes = max_kb.saturating_mul(1024);

    let mut violations = Vec::new();
    for rel in files {
        let abs = repo_root.join(rel);
        match fs_err::metadata(&abs) {
            Ok(meta) if meta.len() > max_bytes => {
                violations.push(format!(
                    "{rel} ({} KB) exceeds maximum allowed size ({max_kb} KB)",
                    meta.len() / 1024
                ));
            }
            Ok(_) => {}
            Err(err) => violations.push(format!("{rel}: failed to stat: {err}")),
        }
    }

    if violations.is_empty() {
        BuiltinOutcome::pass()
    } else {
        BuiltinOutcome::fail(violations.join("\n"))
    }
}

fn hook_check_toml(repo_root: &Path, files: &[String]) -> BuiltinOutcome {
    let mut errors = Vec::new();
    for rel in files {
        if !has_extension(rel, "toml") {
            continue;
        }
        let abs = repo_root.join(rel);
        match fs_err::read_to_string(&abs) {
            Ok(content) => {
                if let Err(err) = toml::from_str::<toml::Value>(&content) {
                    errors.push(format!("{rel}: {err}"));
                }
            }
            Err(err) => errors.push(format!("{rel}: {err}")),
        }
    }

    if errors.is_empty() {
        BuiltinOutcome::pass()
    } else {
        BuiltinOutcome::fail(errors.join("\n"))
    }
}

fn hook_check_json(repo_root: &Path, files: &[String]) -> BuiltinOutcome {
    let mut errors = Vec::new();
    for rel in files {
        if !has_extension(rel, "json") {
            continue;
        }
        let abs = repo_root.join(rel);
        match fs_err::read_to_string(&abs) {
            Ok(content) => {
                if let Err(err) = serde_json::from_str::<serde_json::Value>(&content) {
                    errors.push(format!("{rel}: {err}"));
                }
            }
            Err(err) => errors.push(format!("{rel}: {err}")),
        }
    }

    if errors.is_empty() {
        BuiltinOutcome::pass()
    } else {
        BuiltinOutcome::fail(errors.join("\n"))
    }
}

fn hook_detect_private_key(repo_root: &Path, files: &[String]) -> BuiltinOutcome {
    let markers = [
        "BEGIN RSA PRIVATE KEY",
        "BEGIN DSA PRIVATE KEY",
        "BEGIN EC PRIVATE KEY",
        "BEGIN OPENSSH PRIVATE KEY",
        "BEGIN ENCRYPTED PRIVATE KEY",
        "BEGIN PRIVATE KEY",
        "BEGIN PGP PRIVATE KEY BLOCK",
    ];

    let mut hits = Vec::new();
    for rel in files {
        let abs = repo_root.join(rel);
        let bytes = match fs_err::read(&abs) {
            Ok(data) => data,
            Err(err) => {
                hits.push(format!("{rel}: failed to read: {err}"));
                continue;
            }
        };
        let content = String::from_utf8_lossy(&bytes);
        if markers.iter().any(|marker| content.contains(marker)) {
            hits.push(format!("Private key found: {rel}"));
        }
    }

    if hits.is_empty() {
        BuiltinOutcome::pass()
    } else {
        BuiltinOutcome::fail(hits.join("\n"))
    }
}

fn hook_check_case_conflict(files: &[String]) -> BuiltinOutcome {
    let mut seen: BTreeMap<String, Vec<&str>> = BTreeMap::new();
    for rel in files {
        seen.entry(rel.to_ascii_lowercase()).or_default().push(rel);
    }

    let mut conflicts = Vec::new();
    for group in seen.values() {
        if group.len() > 1 {
            conflicts.push(format!(
                "Case-insensitivity conflict found: {}",
                group.join(", ")
            ));
        }
    }

    if conflicts.is_empty() {
        BuiltinOutcome::pass()
    } else {
        BuiltinOutcome::fail(conflicts.join("\n"))
    }
}

fn hook_no_commit_to_branch(repo_root: &Path, args: &[String]) -> Result<BuiltinOutcome> {
    let mut protected: Vec<String> = Vec::new();
    let mut idx = 0;
    while idx < args.len() {
        if args[idx] == "--branch" || args[idx] == "-b" {
            if let Some(branch) = args.get(idx + 1) {
                protected.push(branch.clone());
                idx += 2;
                continue;
            }
        } else if let Some(branch) = args[idx].strip_prefix("--branch=") {
            protected.push(branch.to_string());
        }
        idx += 1;
    }
    if protected.is_empty() {
        protected.push("main".to_string());
        protected.push("master".to_string());
    }

    if let Some(branch) = current_branch(repo_root)?
        && protected.iter().any(|name| name == &branch)
    {
        return Ok(BuiltinOutcome::fail(format!(
            "Direct commits to protected branch `{branch}` are not allowed"
        )));
    }

    Ok(BuiltinOutcome::pass())
}

fn hook_check_ast(repo_root: &Path, files: &[String]) -> BuiltinOutcome {
    let py_files: Vec<&String> = files
        .iter()
        .filter(|rel| has_extension(rel, "py") || has_extension(rel, "pyi"))
        .collect();

    let errors: Vec<String> = py_files
        .par_iter()
        .filter_map(|rel| {
            let abs = repo_root.join(rel.as_str());
            let source = match fs_err::read_to_string(&abs) {
                Ok(content) => content,
                Err(err) => return Some(format!("{rel}: {err}")),
            };
            if let Err(err) = parse_module(&source) {
                return Some(format!("{rel}: {err}"));
            }
            None
        })
        .collect();

    if errors.is_empty() {
        BuiltinOutcome::pass()
    } else {
        BuiltinOutcome::fail(errors.join("\n"))
    }
}

fn hook_omni_subcommand(
    subcommand: &str,
    repo_root: &Path,
    files: &[String],
    args: &[String],
    pass_python_files: bool,
) -> Result<BuiltinOutcome> {
    let exe = std::env::current_exe().context("Failed to locate current `omni` executable")?;
    let mut cmd = Command::new(exe);
    cmd.arg(subcommand).args(args).current_dir(repo_root);

    if pass_python_files {
        let py_files: Vec<String> = files
            .iter()
            .filter(|rel| has_extension(rel, "py") || has_extension(rel, "pyi"))
            .map(|rel| safe_cli_path(rel))
            .collect();
        if py_files.is_empty() {
            return Ok(BuiltinOutcome::pass());
        }
        cmd.args(py_files);
    }

    let output = cmd
        .output()
        .with_context(|| format!("Failed to execute `omni {subcommand}`"))?;

    let mut combined = String::new();
    combined.push_str(&String::from_utf8_lossy(&output.stdout));
    combined.push_str(&String::from_utf8_lossy(&output.stderr));

    Ok(BuiltinOutcome {
        passed: output.status.success(),
        output: combined.trim().to_string(),
    })
}

/// Prefixes relative paths starting with `-` with `./` so downstream tools never parse them as flags.
pub(crate) fn safe_cli_path(rel: &str) -> String {
    if rel.starts_with('-') {
        format!("./{rel}")
    } else {
        rel.to_string()
    }
}

fn has_extension(path: &str, expected: &str) -> bool {
    Path::new(path)
        .extension()
        .and_then(|ext| ext.to_str())
        .is_some_and(|ext| ext.eq_ignore_ascii_case(expected))
}
