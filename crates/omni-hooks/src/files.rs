//! File type classification and hook file filtering.

use std::io::Read;
use std::path::Path;

use anyhow::{Context, Result};
use regex::Regex;
use rustc_hash::FxHashSet;

use crate::config::HookDefinition;

/// Classifies a file into pre-commit-compatible type tags (`file`, `text`, `binary`, `python`, etc.).
pub fn classify_file(abs_path: &Path) -> FxHashSet<&'static str> {
    let mut tags = FxHashSet::default();
    tags.insert("file");

    let mut is_binary = false;
    let mut first_line = String::new();
    if let Ok(mut file) = fs_err::File::open(abs_path) {
        let mut buf = [0u8; 4096];
        if let Ok(count) = file.read(&mut buf) {
            let slice = &buf[..count];
            is_binary = slice.contains(&0);
            if !is_binary
                && let Ok(text) = std::str::from_utf8(slice)
                && let Some(line) = text.lines().next()
            {
                first_line = line.to_string();
            }
        }
    }

    if is_binary {
        tags.insert("binary");
    } else {
        tags.insert("text");
    }

    if is_executable(abs_path) {
        tags.insert("executable");
    } else {
        tags.insert("non-executable");
    }

    if let Some(ext) = abs_path.extension().and_then(|value| value.to_str()) {
        match ext.to_ascii_lowercase().as_str() {
            "py" => {
                tags.insert("python");
            }
            "pyi" => {
                tags.insert("python");
                tags.insert("pyi");
            }
            "rs" => {
                tags.insert("rust");
            }
            "toml" => {
                tags.insert("toml");
            }
            "json" => {
                tags.insert("json");
            }
            "yaml" | "yml" => {
                tags.insert("yaml");
            }
            "md" | "markdown" => {
                tags.insert("markdown");
            }
            "sh" | "bash" | "zsh" => {
                tags.insert("shell");
            }
            "js" | "mjs" | "cjs" => {
                tags.insert("javascript");
            }
            "ts" | "mts" | "cts" => {
                tags.insert("ts");
                tags.insert("typescript");
            }
            "c" | "h" => {
                tags.insert("c");
            }
            "cc" | "cpp" | "cxx" | "hpp" => {
                tags.insert("c++");
            }
            "html" | "htm" => {
                tags.insert("html");
            }
            "css" => {
                tags.insert("css");
            }
            "xml" => {
                tags.insert("xml");
            }
            _ => {}
        }
    }

    if let Some(filename) = abs_path.file_name().and_then(|value| value.to_str()) {
        match filename {
            "Dockerfile" => {
                tags.insert("dockerfile");
            }
            "Makefile" => {
                tags.insert("makefile");
            }
            "pyproject.toml" | "Cargo.toml" => {
                tags.insert("toml");
            }
            _ => {}
        }
    }

    if first_line.starts_with("#!") {
        if first_line.contains("python") {
            tags.insert("python");
        } else if first_line.contains("sh") || first_line.contains("bash") {
            tags.insert("shell");
        }
    }

    tags
}

/// Filters candidate repository-relative file paths for a single hook definition.
pub fn filter_files_for_hook(
    repo_root: &Path,
    candidates: &[String],
    global_exclude: Option<&Regex>,
    hook: &HookDefinition,
) -> Result<Vec<String>> {
    let files_re = hook
        .files
        .as_deref()
        .map(Regex::new)
        .transpose()
        .with_context(|| format!("Invalid `files` regex on hook `{}`", hook.id))?;

    let exclude_re = hook
        .exclude
        .as_deref()
        .map(Regex::new)
        .transpose()
        .with_context(|| format!("Invalid `exclude` regex on hook `{}`", hook.id))?;

    let needs_tags =
        !hook.types.is_empty() || !hook.types_or.is_empty() || !hook.exclude_types.is_empty();

    let mut matched = Vec::new();
    for rel_path in candidates {
        if let Some(global) = global_exclude
            && global.is_match(rel_path)
        {
            continue;
        }
        if let Some(include) = &files_re
            && !include.is_match(rel_path)
        {
            continue;
        }
        if let Some(exclude) = &exclude_re
            && exclude.is_match(rel_path)
        {
            continue;
        }

        if needs_tags {
            let tags = classify_file(&repo_root.join(rel_path));
            if !hook.types.iter().all(|tag| tags.contains(tag.as_str())) {
                continue;
            }
            if !hook.types_or.is_empty()
                && !hook.types_or.iter().any(|tag| tags.contains(tag.as_str()))
            {
                continue;
            }
            if hook
                .exclude_types
                .iter()
                .any(|tag| tags.contains(tag.as_str()))
            {
                continue;
            }
        }

        matched.push(rel_path.clone());
    }

    Ok(matched)
}

#[cfg(unix)]
fn is_executable(path: &Path) -> bool {
    use std::os::unix::fs::PermissionsExt;
    fs_err::metadata(path)
        .map(|meta| meta.permissions().mode() & 0o111 != 0)
        .unwrap_or(false)
}

#[cfg(not(unix))]
fn is_executable(_path: &Path) -> bool {
    false
}
