//! Configuration schema for `[tool.omni.task]` and `[tool.omni.tasks]` in `pyproject.toml`.

use std::collections::BTreeMap;

use anyhow::{Context, Result, bail};
use serde::Deserialize;

/// One or more `.env` file paths specified in `pyproject.toml`.
#[derive(Debug, Clone, Deserialize)]
#[serde(untagged)]
pub enum EnvFileSpec {
    Single(String),
    Multiple(Vec<String>),
}

impl EnvFileSpec {
    /// Returns all configured `.env` paths in order.
    pub fn paths(&self) -> Vec<&str> {
        match self {
            Self::Single(path) => vec![path.as_str()],
            Self::Multiple(paths) => paths.iter().map(String::as_str).collect(),
        }
    }
}

/// Global task runner settings under `[tool.omni.task]`.
#[derive(Debug, Default, Clone, Deserialize)]
#[serde(default, rename_all = "kebab-case")]
pub struct TaskGlobalConfig {
    /// Environment variables available to all tasks.
    pub env: BTreeMap<String, String>,
    /// One or more `.env` files loaded for all tasks.
    pub envfile: Option<EnvFileSpec>,
    /// Default working directory relative to project root.
    pub cwd: Option<String>,
    /// Shell executable for `shell` tasks (defaults to `sh` on Unix, `cmd` on Windows).
    pub shell_interpreter: Option<String>,
}

/// Value type for a declared task CLI argument.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ArgType {
    #[default]
    String,
    Boolean,
    Integer,
    Float,
}

/// Declaration of a named CLI argument on a task.
#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub struct ArgSpec {
    /// Variable name exposed in env and `${name}` templates.
    pub name: String,
    /// Optional flag aliases such as `["-e", "--env"]`.
    #[serde(default)]
    pub options: Vec<String>,
    /// Whether this argument is accepted positionally.
    #[serde(default)]
    pub positional: bool,
    /// Default value serialized as TOML primitive.
    pub default: Option<toml::Value>,
    /// Expected argument value type.
    #[serde(default, rename = "type")]
    pub arg_type: ArgType,
    /// Accept multiple values (space-joined into env var).
    #[serde(default)]
    pub multiple: bool,
    /// Fail if no value is supplied and no default exists.
    #[serde(default)]
    pub required: bool,
    /// Description shown in task help output.
    pub help: Option<String>,
}

/// Failure handling policy for `sequence` tasks.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub enum IgnoreFail {
    /// Stop immediately on first failing step and return non-zero.
    #[default]
    Never,
    /// Continue remaining steps and return zero.
    ReturnZero,
    /// Continue remaining steps and return non-zero if any step failed.
    ReturnNonZero,
}

impl IgnoreFail {
    fn from_toml(value: &toml::Value) -> Result<Self> {
        match value {
            toml::Value::Boolean(false) => Ok(Self::Never),
            toml::Value::Boolean(true) => Ok(Self::ReturnZero),
            toml::Value::String(text) => match text.as_str() {
                "return_zero" | "return-zero" => Ok(Self::ReturnZero),
                "return_non_zero" | "return-non-zero" => Ok(Self::ReturnNonZero),
                "false" | "never" => Ok(Self::Never),
                other => bail!("Invalid `ignore-fail` value `{other}`"),
            },
            _ => bail!("`ignore-fail` must be a boolean or string"),
        }
    }
}

/// Concrete execution kind of a task.
#[derive(Debug, Clone)]
pub enum TaskKind {
    /// Direct executable command parsed with `shlex`.
    Cmd(String),
    /// Shell script passed to `sh -c` (or configured interpreter).
    Shell(String),
    /// Python module callable (`package.module:func` or `package.module:func(arg)`).
    Script(String),
    /// Python expression or statement executed in the project Python interpreter.
    Expr(String),
    /// Reference to another task with optional preset arguments.
    Ref(String),
    /// Ordered sequence of subtasks.
    Sequence {
        items: Vec<TaskItem>,
        ignore_fail: IgnoreFail,
    },
    /// Concurrent subtasks executed in parallel threads.
    Parallel { items: Vec<TaskItem> },
    /// Conditional dispatch over the trimmed stdout of `control`.
    Switch {
        control: Box<TaskItem>,
        cases: Vec<SwitchCase>,
    },
}

/// An inline step inside `sequence`, `parallel`, or `switch.control`.
#[derive(Debug, Clone)]
pub enum TaskItem {
    /// Reference to a named task (with optional CLI args, e.g. `"test -k fast"`).
    Ref(String),
    /// Inline task definition.
    Inline(Box<TaskDef>),
}

/// A single branch in a `switch` task.
#[derive(Debug, Clone)]
pub struct SwitchCase {
    /// Case match values (`None` for the `default` branch).
    pub cases: Option<Vec<String>>,
    /// Default fallback policy (`"pass"` or `"fail"`) when no action is attached.
    pub default_policy: Option<String>,
    /// Task to execute when this case matches.
    pub action: Option<Box<TaskDef>>,
}

/// Full definition of a single task under `[tool.omni.tasks.<name>]`.
#[derive(Debug, Clone)]
pub struct TaskDef {
    pub name: String,
    pub help: Option<String>,
    pub kind: TaskKind,
    pub args: Vec<ArgSpec>,
    pub env: BTreeMap<String, String>,
    pub envfile: Option<EnvFileSpec>,
    pub cwd: Option<String>,
    pub deps: Vec<String>,
    pub uses: BTreeMap<String, String>,
}

/// Parses all tasks from the raw `[tool.omni.tasks]` TOML table.
pub fn parse_tasks_table(value: &toml::Value) -> Result<BTreeMap<String, TaskDef>> {
    let table = value
        .as_table()
        .context("`[tool.omni.tasks]` in `pyproject.toml` must be a TOML table")?;
    let mut tasks = BTreeMap::new();
    for (name, raw) in table {
        let def = parse_task_value(name, raw, "ref")
            .with_context(|| format!("Invalid task definition `[tool.omni.tasks.{name}]`"))?;
        tasks.insert(name.clone(), def);
    }
    Ok(tasks)
}

fn parse_task_value(name: &str, raw: &toml::Value, default_str_kind: &str) -> Result<TaskDef> {
    match raw {
        toml::Value::String(text) => {
            let kind = match default_str_kind {
                "shell" => TaskKind::Shell(text.clone()),
                "script" => TaskKind::Script(text.clone()),
                "expr" => TaskKind::Expr(text.clone()),
                "ref" => TaskKind::Cmd(text.clone()),
                _ => TaskKind::Cmd(text.clone()),
            };
            Ok(TaskDef {
                name: name.to_string(),
                help: None,
                kind,
                args: Vec::new(),
                env: BTreeMap::new(),
                envfile: None,
                cwd: None,
                deps: Vec::new(),
                uses: BTreeMap::new(),
            })
        }
        toml::Value::Array(items) => {
            let parsed_items = parse_item_list(name, items, "ref")?;
            Ok(TaskDef {
                name: name.to_string(),
                help: None,
                kind: TaskKind::Sequence {
                    items: parsed_items,
                    ignore_fail: IgnoreFail::Never,
                },
                args: Vec::new(),
                env: BTreeMap::new(),
                envfile: None,
                cwd: None,
                deps: Vec::new(),
                uses: BTreeMap::new(),
            })
        }
        toml::Value::Table(table) => parse_task_table(name, table),
        _ => bail!("Task `{name}` must be a string, array, or table"),
    }
}

fn parse_task_table(name: &str, table: &toml::Table) -> Result<TaskDef> {
    let help = table
        .get("help")
        .and_then(toml::Value::as_str)
        .map(ToOwned::to_owned);
    let cwd = table
        .get("cwd")
        .and_then(toml::Value::as_str)
        .map(ToOwned::to_owned);

    let env = match table.get("env") {
        Some(value) => value
            .clone()
            .try_into::<BTreeMap<String, String>>()
            .context("`env` must be a map of strings")?,
        None => BTreeMap::new(),
    };

    let envfile = match table.get("envfile") {
        Some(value) => Some(
            value
                .clone()
                .try_into::<EnvFileSpec>()
                .context("`envfile` must be a string or list of strings")?,
        ),
        None => None,
    };

    let args = match table.get("args") {
        Some(value) => value
            .clone()
            .try_into::<Vec<ArgSpec>>()
            .context("`args` must be a list of argument specifications")?,
        None => Vec::new(),
    };

    let deps = match table.get("deps") {
        Some(value) => value
            .clone()
            .try_into::<Vec<String>>()
            .context("`deps` must be a list of task names")?,
        None => Vec::new(),
    };

    let uses = match table.get("uses") {
        Some(value) => value
            .clone()
            .try_into::<BTreeMap<String, String>>()
            .context("`uses` must be a map of `ENV_VAR = \"task\"`")?,
        None => BTreeMap::new(),
    };

    let default_item_type = table
        .get("default-item-type")
        .or_else(|| table.get("default_item_type"))
        .and_then(toml::Value::as_str)
        .unwrap_or("ref");

    let ignore_fail = match table
        .get("ignore-fail")
        .or_else(|| table.get("ignore_fail"))
    {
        Some(value) => IgnoreFail::from_toml(value)?,
        None => IgnoreFail::Never,
    };

    let kind = if let Some(cmd) = table.get("cmd").and_then(toml::Value::as_str) {
        TaskKind::Cmd(cmd.to_string())
    } else if let Some(shell) = table.get("shell").and_then(toml::Value::as_str) {
        TaskKind::Shell(shell.to_string())
    } else if let Some(script) = table.get("script").and_then(toml::Value::as_str) {
        TaskKind::Script(script.to_string())
    } else if let Some(expr) = table.get("expr").and_then(toml::Value::as_str) {
        TaskKind::Expr(expr.to_string())
    } else if let Some(reference) = table.get("ref").and_then(toml::Value::as_str) {
        TaskKind::Ref(reference.to_string())
    } else if let Some(seq) = table.get("sequence").and_then(toml::Value::as_array) {
        TaskKind::Sequence {
            items: parse_item_list(name, seq, default_item_type)?,
            ignore_fail,
        }
    } else if let Some(par) = table.get("parallel").and_then(toml::Value::as_array) {
        TaskKind::Parallel {
            items: parse_item_list(name, par, default_item_type)?,
        }
    } else if let Some(cases_arr) = table.get("switch").and_then(toml::Value::as_array) {
        let control_raw = table
            .get("control")
            .context("`switch` task requires a `control` field")?;
        let control = parse_task_item(&format!("{name}.control"), control_raw, "ref")?;
        let mut cases = Vec::with_capacity(cases_arr.len());
        let mut seen_default = false;
        for (idx, raw_case) in cases_arr.iter().enumerate() {
            let case_table = raw_case
                .as_table()
                .context("Each entry in `switch` must be a TOML table")?;
            let match_values = match case_table.get("case") {
                Some(toml::Value::String(single)) => Some(vec![single.clone()]),
                Some(toml::Value::Array(list)) => {
                    let mut values = Vec::new();
                    for item in list {
                        values.push(toml_value_to_string(item));
                    }
                    Some(values)
                }
                Some(other) => Some(vec![toml_value_to_string(other)]),
                None => None,
            };
            let default_policy = match case_table.get("default") {
                Some(toml::Value::String(policy)) if policy == "pass" || policy == "fail" => {
                    Some(policy.clone())
                }
                Some(toml::Value::Boolean(true)) => Some("pass".to_string()),
                Some(other) => {
                    bail!(
                        "Invalid `default` value `{other}` in `{name}.switch[{idx}]`; expected `\"pass\"`, `\"fail\"`, or `true`"
                    );
                }
                None => None,
            };
            if match_values.is_some() && default_policy.is_some() {
                bail!("`{name}.switch[{idx}]` cannot specify both `case` and `default`");
            }
            if match_values.is_none() && default_policy.is_none() {
                bail!("`{name}.switch[{idx}]` must specify either `case` or `default`");
            }
            if default_policy.is_some() {
                if seen_default {
                    bail!("Duplicate `default` branch in `{name}.switch`");
                }
                seen_default = true;
            }
            let has_action = [
                "cmd", "shell", "script", "expr", "ref", "sequence", "parallel",
            ]
            .iter()
            .any(|key| case_table.contains_key(*key));
            let action = if has_action {
                Some(Box::new(parse_task_table(
                    &format!("{name}.switch[{idx}]"),
                    case_table,
                )?))
            } else {
                None
            };
            cases.push(SwitchCase {
                cases: match_values,
                default_policy,
                action,
            });
        }
        TaskKind::Switch {
            control: Box::new(control),
            cases,
        }
    } else {
        bail!(
            "Task `{name}` must define one of `cmd`, `shell`, `script`, `expr`, `ref`, `sequence`, `parallel`, or `switch`"
        );
    };

    Ok(TaskDef {
        name: name.to_string(),
        help,
        kind,
        args,
        env,
        envfile,
        cwd,
        deps,
        uses,
    })
}

fn parse_item_list(
    parent_name: &str,
    items: &[toml::Value],
    default_item_type: &str,
) -> Result<Vec<TaskItem>> {
    let mut parsed = Vec::with_capacity(items.len());
    for (idx, item) in items.iter().enumerate() {
        parsed.push(parse_task_item(
            &format!("{parent_name}[{idx}]"),
            item,
            default_item_type,
        )?);
    }
    Ok(parsed)
}

fn parse_task_item(name: &str, raw: &toml::Value, default_item_type: &str) -> Result<TaskItem> {
    match raw {
        toml::Value::String(text) => match default_item_type {
            "ref" => Ok(TaskItem::Ref(text.clone())),
            other => Ok(TaskItem::Inline(Box::new(parse_task_value(
                name, raw, other,
            )?))),
        },
        toml::Value::Table(table) => Ok(TaskItem::Inline(Box::new(parse_task_table(name, table)?))),
        _ => bail!("Task step `{name}` must be a string or table"),
    }
}

/// Converts a TOML primitive into its string representation for env/arg defaults.
pub fn toml_value_to_string(value: &toml::Value) -> String {
    match value {
        toml::Value::String(text) => text.clone(),
        toml::Value::Integer(num) => num.to_string(),
        toml::Value::Float(num) => num.to_string(),
        toml::Value::Boolean(flag) => flag.to_string(),
        other => other.to_string(),
    }
}
