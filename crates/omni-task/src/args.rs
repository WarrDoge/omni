//! Typed CLI argument parser for `[tool.omni.tasks.<name>.args]`.

use std::collections::BTreeMap;

use anyhow::{Result, bail};

use crate::config::{ArgSpec, ArgType, toml_value_to_string};

/// Parsed task arguments plus any unconsumed trailing arguments.
#[derive(Debug, Default, Clone)]
pub struct ParsedTaskArgs {
    /// Bound argument values keyed by `ArgSpec::name`.
    pub values: BTreeMap<String, String>,
    /// Extra trailing arguments to forward when a task does not declare explicit `args`.
    pub passthrough: Vec<String>,
}

/// Parses `raw_args` against a task's declared `specs`.
pub fn parse_task_args(
    task_name: &str,
    specs: &[ArgSpec],
    raw_args: &[String],
) -> Result<ParsedTaskArgs> {
    if specs.is_empty() {
        return Ok(ParsedTaskArgs {
            values: BTreeMap::new(),
            passthrough: raw_args.to_vec(),
        });
    }

    let mut bound: BTreeMap<String, Vec<String>> = BTreeMap::new();
    let mut passthrough = Vec::new();
    let positional_specs: Vec<&ArgSpec> = specs.iter().filter(|spec| spec.positional).collect();
    let mut next_positional = 0usize;

    let mut idx = 0usize;
    let mut after_double_dash = false;

    while idx < raw_args.len() {
        let token = &raw_args[idx];
        if !after_double_dash && token == "--" {
            after_double_dash = true;
            idx += 1;
            continue;
        }

        if !after_double_dash && token.starts_with('-') && token.len() > 1 {
            let (flag, inline_val) = match token.split_once('=') {
                Some((lhs, rhs)) => (lhs, Some(rhs)),
                None => (token.as_str(), None),
            };

            let Some(spec) = find_option_spec(specs, flag) else {
                bail!("Unknown option `{flag}` for task `{task_name}`");
            };

            if spec.arg_type == ArgType::Boolean {
                let bool_val = match inline_val {
                    Some(raw) => validate_typed_value(spec, raw)?,
                    None => "true".to_string(),
                };
                bound.entry(spec.name.clone()).or_default().push(bool_val);
                idx += 1;
                continue;
            }

            let raw_val = if let Some(val) = inline_val {
                val.to_string()
            } else if let Some(next) = raw_args.get(idx + 1) {
                idx += 1;
                next.clone()
            } else {
                bail!("Option `{flag}` for task `{task_name}` requires a value");
            };

            let validated = validate_typed_value(spec, &raw_val)?;
            bound.entry(spec.name.clone()).or_default().push(validated);
            idx += 1;
            continue;
        }

        if let Some(spec) = positional_specs.get(next_positional) {
            let validated = validate_typed_value(spec, token)?;
            bound.entry(spec.name.clone()).or_default().push(validated);
            if !spec.multiple {
                next_positional += 1;
            }
        } else {
            passthrough.push(token.clone());
        }
        idx += 1;
    }

    let mut values = BTreeMap::new();
    for spec in specs {
        if let Some(collected) = bound.remove(&spec.name) {
            if spec.multiple {
                values.insert(spec.name.clone(), collected.join(" "));
            } else if let Some(last) = collected.into_iter().last() {
                values.insert(spec.name.clone(), last);
            }
        } else if let Some(default_val) = &spec.default {
            values.insert(spec.name.clone(), toml_value_to_string(default_val));
        } else if spec.arg_type == ArgType::Boolean {
            values.insert(spec.name.clone(), "false".to_string());
        } else if spec.required {
            bail!(
                "Missing required argument `{}` for task `{task_name}`",
                spec.name
            );
        } else {
            values.insert(spec.name.clone(), String::new());
        }
    }

    Ok(ParsedTaskArgs {
        values,
        passthrough,
    })
}

fn find_option_spec<'a>(specs: &'a [ArgSpec], flag: &str) -> Option<&'a ArgSpec> {
    let default_long = flag.strip_prefix("--");
    specs.iter().find(|spec| {
        if !spec.options.is_empty() {
            spec.options.iter().any(|opt| opt == flag)
        } else if !spec.positional {
            default_long
                .is_some_and(|name| name == spec.name || name.replace('-', "_") == spec.name)
        } else {
            false
        }
    })
}

fn validate_typed_value(spec: &ArgSpec, raw: &str) -> Result<String> {
    match spec.arg_type {
        ArgType::String => Ok(raw.to_string()),
        ArgType::Boolean => match raw.to_ascii_lowercase().as_str() {
            "true" | "1" | "yes" => Ok("true".to_string()),
            "false" | "0" | "no" => Ok("false".to_string()),
            _ => bail!(
                "Argument `{}` expects a boolean value, got `{raw}`",
                spec.name
            ),
        },
        ArgType::Integer => {
            let parsed: i64 = raw.parse().map_err(|_| {
                anyhow::anyhow!("Argument `{}` expects an integer, got `{raw}`", spec.name)
            })?;
            Ok(parsed.to_string())
        }
        ArgType::Float => {
            let parsed: f64 = raw.parse().map_err(|_| {
                anyhow::anyhow!("Argument `{}` expects a float, got `{raw}`", spec.name)
            })?;
            Ok(parsed.to_string())
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_positional_flags_defaults_and_types() {
        let specs = vec![
            ArgSpec {
                name: "target".to_string(),
                options: Vec::new(),
                positional: true,
                default: Some(toml::Value::String("dev".to_string())),
                arg_type: ArgType::String,
                multiple: false,
                required: false,
                help: None,
            },
            ArgSpec {
                name: "retries".to_string(),
                options: vec!["-r".to_string(), "--retries".to_string()],
                positional: false,
                default: Some(toml::Value::Integer(1)),
                arg_type: ArgType::Integer,
                multiple: false,
                required: false,
                help: None,
            },
            ArgSpec {
                name: "dry".to_string(),
                options: vec!["--dry".to_string()],
                positional: false,
                default: None,
                arg_type: ArgType::Boolean,
                multiple: false,
                required: false,
                help: None,
            },
        ];

        let parsed = parse_task_args(
            "deploy",
            &specs,
            &[
                "prod".to_string(),
                "-r".to_string(),
                "3".to_string(),
                "--dry".to_string(),
            ],
        )
        .expect("parse");
        assert_eq!(
            parsed.values.get("target").map(String::as_str),
            Some("prod")
        );
        assert_eq!(parsed.values.get("retries").map(String::as_str), Some("3"));
        assert_eq!(parsed.values.get("dry").map(String::as_str), Some("true"));
    }
}
