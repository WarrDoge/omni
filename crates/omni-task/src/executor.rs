//! Task execution engine with dependency graph resolution, cycle detection, and parallel runs.

use std::collections::BTreeMap;
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::thread;

use anyhow::{Context, Result, bail};
use omni_config::{find_python, find_venv, prepend_to_path, venv_bin_dir};
use owo_colors::OwoColorize;

use crate::args::parse_task_args;
use crate::config::{IgnoreFail, TaskDef, TaskGlobalConfig, TaskItem, TaskKind};
use crate::env::{interpolate, load_envfile};

const EXPR_RUNNER_PY: &str = "\
import os, pathlib, sys
expr = sys.argv[1]
try:
    code = compile(expr, '<omni-expr>', 'eval')
    value = eval(code, {'__builtins__': __builtins__, 'os': os, 'pathlib': pathlib, 'sys': sys})
    if value is not None:
        print(value)
except SyntaxError:
    exec(compile(expr, '<omni-expr>', 'exec'), {'__builtins__': __builtins__, 'os': os, 'pathlib': pathlib, 'sys': sys})
";

const SCRIPT_RUNNER_PY: &str = "\
import importlib, sys
spec = sys.argv[1]
module_path, sep, target = spec.partition(':')
if not sep or not module_path or not target.strip():
    raise SystemExit(f'Invalid script target {spec!r}; expected module:callable')
call_expr = target.strip()
if '(' not in call_expr:
    call_expr = f'{call_expr}()'
sys.argv = [module_path, *sys.argv[2:]]
mod = importlib.import_module(module_path)
result = eval(call_expr, mod.__dict__)
if isinstance(result, int):
    raise SystemExit(result)
";

/// Shared execution context across a task invocation tree.
#[derive(Debug)]
pub struct ExecutionContext<'a> {
    pub project_root: &'a Path,
    pub global: &'a TaskGlobalConfig,
    pub tasks: &'a BTreeMap<String, TaskDef>,
    pub python_override: Option<&'a Path>,
    pub dry_run: bool,
    pub quiet: bool,
}

/// Result of running a task (status code and optional captured stdout).
#[derive(Debug, Clone)]
pub struct TaskOutcome {
    pub exit_code: i32,
    pub captured_stdout: String,
}

impl TaskOutcome {
    pub const fn success() -> Self {
        Self {
            exit_code: 0,
            captured_stdout: String::new(),
        }
    }

    pub const fn is_success(&self) -> bool {
        self.exit_code == 0
    }
}

/// Executes a named task with CLI arguments.
pub fn run_named_task(
    ctx: &ExecutionContext<'_>,
    task_name: &str,
    cli_args: &[String],
    capture_stdout: bool,
) -> Result<TaskOutcome> {
    let mut stack = Vec::new();
    run_named_task_inner(ctx, task_name, cli_args, capture_stdout, &mut stack)
}

fn run_named_task_inner(
    ctx: &ExecutionContext<'_>,
    task_name: &str,
    cli_args: &[String],
    capture_stdout: bool,
    stack: &mut Vec<String>,
) -> Result<TaskOutcome> {
    if stack.iter().any(|active| active == task_name) {
        let chain = stack
            .iter()
            .cloned()
            .chain(std::iter::once(task_name.to_string()))
            .collect::<Vec<_>>()
            .join(" -> ");
        bail!("Cyclic task dependency detected: {chain}");
    }

    let task = ctx.tasks.get(task_name).with_context(|| {
        let available: Vec<&str> = ctx.tasks.keys().map(String::as_str).collect();
        if available.is_empty() {
            format!("Task `{task_name}` not found (no tasks defined under `[tool.omni.tasks]`)")
        } else {
            format!(
                "Task `{task_name}` not found. Available tasks: {}",
                available.join(", ")
            )
        }
    })?;

    stack.push(task_name.to_string());
    let outcome = run_task_def(ctx, task, cli_args, capture_stdout, stack);
    stack.pop();
    outcome
}

fn run_task_def(
    ctx: &ExecutionContext<'_>,
    task: &TaskDef,
    cli_args: &[String],
    capture_stdout: bool,
    stack: &mut Vec<String>,
) -> Result<TaskOutcome> {
    // 1. Validate task CLI arguments before executing any side-effectful `deps` or `uses`.
    let parsed_args = parse_task_args(&task.name, &task.args, cli_args)?;

    // 2. Run prerequisite `deps` tasks in order.
    for dep_ref in &task.deps {
        let (dep_name, dep_args) = split_task_ref(dep_ref, &BTreeMap::new())?;
        let dep_outcome = run_named_task_inner(ctx, &dep_name, &dep_args, false, stack)?;
        if !dep_outcome.is_success() {
            return Ok(dep_outcome);
        }
    }

    // 3. Build merged environment: global envfile -> global env -> task envfile -> task env -> uses -> args.
    let mut env_vars = BTreeMap::new();
    if let Some(envfile) = &ctx.global.envfile {
        for rel in envfile.paths() {
            env_vars.extend(load_envfile(&ctx.project_root.join(rel))?);
        }
    }
    env_vars.extend(ctx.global.env.clone());

    if let Some(envfile) = &task.envfile {
        for rel in envfile.paths() {
            env_vars.extend(load_envfile(&ctx.project_root.join(rel))?);
        }
    }
    env_vars.extend(task.env.clone());

    // 4. Evaluate `uses` dependencies and capture their stdout into env vars.
    for (var_name, ref_spec) in &task.uses {
        let (dep_name, dep_args) = split_task_ref(ref_spec, &env_vars)?;
        let dep_outcome = run_named_task_inner(ctx, &dep_name, &dep_args, true, stack)?;
        if !dep_outcome.is_success() {
            return Ok(dep_outcome);
        }
        env_vars.insert(
            var_name.clone(),
            dep_outcome.captured_stdout.trim().to_string(),
        );
    }

    // Merge validated CLI args last so explicit arguments override defaults/env.
    env_vars.extend(parsed_args.values);

    // 5. Resolve working directory.
    let cwd = resolve_cwd(
        ctx.project_root,
        ctx.global.cwd.as_deref(),
        task.cwd.as_deref(),
    );

    match &task.kind {
        TaskKind::Cmd(template) => {
            // Tokenize BEFORE interpolation so values with quotes/spaces cannot split arguments.
            let raw_parts = shlex::split(template).with_context(|| {
                format!("Failed to tokenize `cmd` template in task `{}`", task.name)
            })?;
            let mut parts: Vec<String> = raw_parts
                .iter()
                .map(|token| interpolate(token, &env_vars))
                .collect();
            let Some(program) = parts.first().cloned() else {
                bail!("Task `{}` has an empty `cmd` command", task.name);
            };
            if program.trim().is_empty() {
                bail!(
                    "Task `{}` resolved to an empty executable name in `cmd`",
                    task.name
                );
            }
            parts.remove(0);
            parts.extend(parsed_args.passthrough);
            run_subprocess(
                ctx,
                &task.name,
                template,
                &program,
                &parts,
                &cwd,
                &env_vars,
                capture_stdout,
            )
        }
        TaskKind::Shell(script_template) => {
            // Do not pre-interpolate untrusted env/arg values into shell code; they are exported
            // in the child environment so the shell expands `"$VAR"` safely without injection.
            let (shell_bin, shell_flag) = resolve_shell(ctx.global.shell_interpreter.as_deref());
            let mut args = vec![shell_flag.to_string(), script_template.clone()];
            if !parsed_args.passthrough.is_empty() {
                if shell_flag == "/C" {
                    bail!(
                        "Passthrough arguments are not supported for `cmd.exe` shell task `{}`; declare typed `args` instead",
                        task.name
                    );
                }
                args.push("--".to_string());
                args.extend(parsed_args.passthrough);
            }
            run_subprocess(
                ctx,
                &task.name,
                "shell",
                &shell_bin,
                &args,
                &cwd,
                &env_vars,
                capture_stdout,
            )
        }
        TaskKind::Script(script_spec) => {
            if !script_spec.contains(':') {
                bail!(
                    "Invalid script target `{script_spec}`; expected `module.path:callable` or `module.path:callable(args)`"
                );
            }
            let python = resolve_python(ctx)?;
            let mut args = vec![
                "-c".to_string(),
                SCRIPT_RUNNER_PY.to_string(),
                script_spec.clone(),
            ];
            args.extend(parsed_args.passthrough);
            run_subprocess(
                ctx,
                &task.name,
                script_spec,
                &python.to_string_lossy(),
                &args,
                &cwd,
                &env_vars,
                capture_stdout,
            )
        }
        TaskKind::Expr(expr_template) => {
            let python = resolve_python(ctx)?;
            let mut args = vec![
                "-c".to_string(),
                EXPR_RUNNER_PY.to_string(),
                expr_template.clone(),
            ];
            args.extend(parsed_args.passthrough);
            run_subprocess(
                ctx,
                &task.name,
                "expr",
                &python.to_string_lossy(),
                &args,
                &cwd,
                &env_vars,
                capture_stdout,
            )
        }
        TaskKind::Ref(reference) => {
            let (target_name, mut target_args) = split_task_ref(reference, &env_vars)?;
            target_args.extend(parsed_args.passthrough);
            run_named_task_inner(ctx, &target_name, &target_args, capture_stdout, stack)
        }
        TaskKind::Sequence { items, ignore_fail } => {
            let mut had_failure = false;
            let mut last_nonzero = 0i32;
            let mut combined_stdout = String::new();

            for item in items {
                let outcome = run_task_item(ctx, item, &env_vars, capture_stdout, stack)?;
                if capture_stdout {
                    combined_stdout.push_str(&outcome.captured_stdout);
                }
                if !outcome.is_success() {
                    had_failure = true;
                    last_nonzero = outcome.exit_code;
                    if *ignore_fail == IgnoreFail::Never {
                        return Ok(TaskOutcome {
                            exit_code: outcome.exit_code,
                            captured_stdout: combined_stdout,
                        });
                    }
                }
            }

            let final_code = match (had_failure, ignore_fail) {
                (false, _) | (true, IgnoreFail::ReturnZero) => 0,
                (true, IgnoreFail::Never | IgnoreFail::ReturnNonZero) => last_nonzero,
            };
            Ok(TaskOutcome {
                exit_code: final_code,
                captured_stdout: combined_stdout,
            })
        }
        TaskKind::Parallel { items } => {
            let stack_snapshot = stack.clone();
            let results: Vec<Result<TaskOutcome>> = thread::scope(|scope| {
                let handles: Vec<_> = items
                    .iter()
                    .map(|item| {
                        let mut local_stack = stack_snapshot.clone();
                        let local_env = env_vars.clone();
                        scope.spawn(move || {
                            run_task_item(ctx, item, &local_env, capture_stdout, &mut local_stack)
                        })
                    })
                    .collect();

                handles
                    .into_iter()
                    .map(|handle| {
                        handle.join().unwrap_or_else(|_| {
                            Err(anyhow::anyhow!("Parallel task thread panicked"))
                        })
                    })
                    .collect()
            });

            let mut exit_code = 0i32;
            let mut combined_stdout = String::new();
            for res in results {
                let outcome = res?;
                if capture_stdout {
                    combined_stdout.push_str(&outcome.captured_stdout);
                }
                if !outcome.is_success() && exit_code == 0 {
                    exit_code = outcome.exit_code;
                }
            }
            Ok(TaskOutcome {
                exit_code,
                captured_stdout: combined_stdout,
            })
        }
        TaskKind::Switch { control, cases } => {
            if ctx.dry_run {
                if !ctx.quiet {
                    let mut stderr = io::stderr().lock();
                    let _ = writeln!(
                        stderr,
                        "{} {} {}",
                        "[dry-run]".cyan().bold(),
                        task.name.bold(),
                        format!("=> switch ({} branch(es), control deferred)", cases.len())
                            .dimmed()
                    );
                }
                return Ok(TaskOutcome::success());
            }

            let control_outcome = run_task_item(ctx, control, &env_vars, true, stack)?;
            if !control_outcome.is_success() {
                return Ok(control_outcome);
            }
            let value = control_outcome.captured_stdout.trim();

            let matched = cases
                .iter()
                .find(|case| {
                    case.cases
                        .as_ref()
                        .is_some_and(|vals| vals.iter().any(|candidate| candidate == value))
                })
                .or_else(|| cases.iter().find(|case| case.default_policy.is_some()));

            let Some(branch) = matched else {
                bail!(
                    "Switch task `{}` produced control value `{value}` with no matching case or default",
                    task.name
                );
            };

            if let Some(action) = &branch.action {
                return run_task_def(ctx, action, &parsed_args.passthrough, capture_stdout, stack);
            }

            match branch.default_policy.as_deref() {
                Some("fail") => Ok(TaskOutcome {
                    exit_code: 1,
                    captured_stdout: String::new(),
                }),
                _ => Ok(TaskOutcome::success()),
            }
        }
    }
}

fn run_task_item(
    ctx: &ExecutionContext<'_>,
    item: &TaskItem,
    parent_env: &BTreeMap<String, String>,
    capture_stdout: bool,
    stack: &mut Vec<String>,
) -> Result<TaskOutcome> {
    match item {
        TaskItem::Ref(reference) => {
            let (name, args) = split_task_ref(reference, parent_env)?;
            run_named_task_inner(ctx, &name, &args, capture_stdout, stack)
        }
        TaskItem::Inline(def) => {
            let mut merged = def.as_ref().clone();
            for (key, value) in parent_env {
                merged
                    .env
                    .entry(key.clone())
                    .or_insert_with(|| value.clone());
            }
            run_task_def(ctx, &merged, &[], capture_stdout, stack)
        }
    }
}

fn run_subprocess(
    ctx: &ExecutionContext<'_>,
    task_name: &str,
    summary_label: &str,
    program: &str,
    args: &[String],
    cwd: &Path,
    env_vars: &BTreeMap<String, String>,
    capture_stdout: bool,
) -> Result<TaskOutcome> {
    if !ctx.quiet {
        let mut stderr = io::stderr().lock();
        let prefix = if ctx.dry_run { "dry-run" } else { "omni task" };
        // Log only the task name and unexpanded template/kind to avoid leaking env secrets.
        let _ = writeln!(
            stderr,
            "{} {} {}",
            format!("[{prefix}]").cyan().bold(),
            task_name.bold(),
            format!("=> {summary_label}").dimmed()
        );
    }

    if ctx.dry_run {
        return Ok(TaskOutcome::success());
    }

    let mut cmd = Command::new(program);
    cmd.args(args).current_dir(cwd);

    if let Some(venv) = find_venv(ctx.project_root) {
        cmd.env("VIRTUAL_ENV", &venv);
        cmd.env("PATH", prepend_to_path(&venv_bin_dir(&venv)));
    }

    for (key, value) in env_vars {
        cmd.env(key, value);
    }

    if capture_stdout {
        let output = cmd
            .stdin(Stdio::inherit())
            .stderr(Stdio::inherit())
            .output()
            .with_context(|| format!("Failed to execute `{program}` for task `{task_name}`"))?;
        Ok(TaskOutcome {
            exit_code: output.status.code().unwrap_or(1),
            captured_stdout: String::from_utf8_lossy(&output.stdout).into_owned(),
        })
    } else {
        let status = cmd
            .stdin(Stdio::inherit())
            .stdout(Stdio::inherit())
            .stderr(Stdio::inherit())
            .status()
            .with_context(|| format!("Failed to execute `{program}` for task `{task_name}`"))?;
        Ok(TaskOutcome {
            exit_code: status.code().unwrap_or(1),
            captured_stdout: String::new(),
        })
    }
}

fn split_task_ref(raw: &str, env_vars: &BTreeMap<String, String>) -> Result<(String, Vec<String>)> {
    let parts = shlex::split(raw).context("Failed to parse task reference")?;
    let interpolated: Vec<String> = parts
        .iter()
        .map(|token| interpolate(token, env_vars))
        .collect();
    let Some((name, rest)) = interpolated.split_first() else {
        bail!("Empty task reference");
    };
    if name.trim().is_empty() {
        bail!("Task reference resolved to an empty task name");
    }
    Ok((name.clone(), rest.to_vec()))
}

fn resolve_cwd(project_root: &Path, global_cwd: Option<&str>, task_cwd: Option<&str>) -> PathBuf {
    let chosen = task_cwd.or(global_cwd);
    match chosen {
        Some(rel) => {
            let path = Path::new(rel);
            if path.is_absolute() {
                path.to_path_buf()
            } else {
                project_root.join(path)
            }
        }
        None => project_root.to_path_buf(),
    }
}

fn resolve_shell(configured: Option<&str>) -> (String, &'static str) {
    if let Some(shell) = configured {
        if shell.eq_ignore_ascii_case("cmd") || shell.eq_ignore_ascii_case("cmd.exe") {
            return (shell.to_string(), "/C");
        }
        return (shell.to_string(), "-c");
    }
    if cfg!(windows) {
        ("cmd".to_string(), "/C")
    } else {
        ("sh".to_string(), "-c")
    }
}

fn resolve_python(ctx: &ExecutionContext<'_>) -> Result<PathBuf> {
    find_python(ctx.project_root, ctx.python_override)
        .context("Could not find a Python interpreter for task execution")
}
