//! Environment variable loading (`.env` files) and `${VAR}` template interpolation.

use std::collections::BTreeMap;
use std::path::Path;

use anyhow::{Context, Result};

/// Parses a `.env` file into key-value pairs, ignoring comments and blank lines.
pub fn load_envfile(path: &Path) -> Result<BTreeMap<String, String>> {
    let content = fs_err::read_to_string(path)
        .with_context(|| format!("Failed to read envfile `{}`", path.display()))?;
    let mut vars = BTreeMap::new();

    for raw_line in content.lines() {
        let trimmed = raw_line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        let line = trimmed.strip_prefix("export ").unwrap_or(trimmed).trim();
        let Some((key, raw_val)) = line.split_once('=') else {
            continue;
        };
        let key = key.trim();
        if key.is_empty() {
            continue;
        }
        let val = unquote_env_value(raw_val.trim());
        vars.insert(key.to_string(), val);
    }

    Ok(vars)
}

fn unquote_env_value(raw: &str) -> String {
    if raw.len() >= 2 && raw.starts_with('"') && raw.ends_with('"') {
        let inner = &raw[1..raw.len() - 1];
        return inner
            .replace("\\n", "\n")
            .replace("\\t", "\t")
            .replace("\\\"", "\"")
            .replace("\\\\", "\\");
    }
    if raw.len() >= 2 && raw.starts_with('\'') && raw.ends_with('\'') {
        return raw[1..raw.len() - 1].to_string();
    }
    raw.to_string()
}

/// Expands `${VAR}` and `${VAR:-default}` references (for valid ASCII identifiers only)
/// using `vars` and process environment, leaving shell parameter expansions such as
/// `${VAR:?msg}` untouched.
pub fn interpolate(template: &str, vars: &BTreeMap<String, String>) -> String {
    let mut result = String::with_capacity(template.len());
    let chars: Vec<char> = template.chars().collect();
    let mut idx = 0;

    while idx < chars.len() {
        if chars[idx] == '$' && idx + 1 < chars.len() && chars[idx + 1] == '{' {
            if let Some(close_rel) = chars[idx + 2..].iter().position(|&ch| ch == '}') {
                let expr: String = chars[idx + 2..idx + 2 + close_rel].iter().collect();
                let (name, default_val) = match expr.split_once(":-") {
                    Some((lhs, rhs)) => (lhs, Some(rhs)),
                    None => (expr.as_str(), None),
                };
                if is_valid_var_name(name) {
                    if let Some(value) = lookup_var(name, vars) {
                        if value.is_empty()
                            && let Some(fallback) = default_val
                        {
                            result.push_str(fallback);
                        } else {
                            result.push_str(&value);
                        }
                    } else if let Some(fallback) = default_val {
                        result.push_str(fallback);
                    }
                    idx += 3 + close_rel;
                    continue;
                }
            }
        }
        result.push(chars[idx]);
        idx += 1;
    }

    result
}

fn is_valid_var_name(name: &str) -> bool {
    let mut chars = name.chars();
    let Some(first) = chars.next() else {
        return false;
    };
    (first.is_ascii_alphabetic() || first == '_')
        && chars.all(|ch| ch.is_ascii_alphanumeric() || ch == '_')
}

fn lookup_var(name: &str, vars: &BTreeMap<String, String>) -> Option<String> {
    if let Some(val) = vars.get(name) {
        return Some(val.clone());
    }
    std::env::var(name).ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn interpolates_vars_and_defaults() {
        let mut vars = BTreeMap::new();
        vars.insert("FOO".to_string(), "bar".to_string());
        vars.insert("EMPTY".to_string(), String::new());

        assert_eq!(
            interpolate("echo ${FOO} ${MISSING:-fallback} ${EMPTY:-def}", &vars),
            "echo bar fallback def"
        );
    }
}
