//! Rust-based `pyproject.toml` task runner (`omni task`), replacing `poe-the-poet`
//! and configured exclusively via `[tool.omni.tasks]` (and optional `[tool.omni.task]`).

pub mod args;
pub mod config;
pub mod env;
pub mod executor;

use std::collections::BTreeMap;
use std::io::{self, Write};
use std::path::PathBuf;
use std::process::ExitCode;

use anyhow::{Context, Result, bail};
use clap::Parser;
use omni_config::PyProject;
use owo_colors::OwoColorize;

use crate::config::{TaskDef, TaskGlobalConfig, TaskKind, parse_tasks_table};
use crate::executor::{ExecutionContext, run_named_task};

/// Command-line arguments for `omni task`.
#[derive(Debug, Parser)]
#[command(
    name = "omni task",
    about = "Run project tasks and scripts defined under [tool.omni.tasks] in pyproject.toml.",
    trailing_var_arg = true
)]
pub struct TaskArgs {
    /// List all configured tasks and their descriptions.
    #[arg(short = 'l', long = "list")]
    pub list: bool,

    /// Print resolved commands without executing them.
    #[arg(short = 'd', long = "dry-run")]
    pub dry_run: bool,

    /// Show detailed help and arguments for a specific task.
    #[arg(long = "help-task", value_name = "TASK")]
    pub help_task: Option<String>,

    /// Explicit directory to search for `pyproject.toml`.
    #[arg(short = 'C', long = "directory", value_name = "DIR")]
    pub directory: Option<PathBuf>,

    /// Explicit Python interpreter for `script` and `expr` tasks.
    #[arg(long = "python", value_name = "PATH")]
    pub python: Option<PathBuf>,

    /// Suppress task runner banner output.
    #[arg(short = 'q', long = "quiet")]
    pub quiet: bool,

    /// Name of the task to run (omit to list tasks).
    pub task: Option<String>,

    /// Arguments forwarded to the target task.
    #[arg(allow_hyphen_values = true)]
    pub task_args: Vec<String>,
}

/// Executes `omni task`.
pub fn run(args: TaskArgs) -> Result<ExitCode> {
    let start_dir = match args.directory {
        Some(dir) => std::path::absolute(dir).context("Failed to resolve project directory")?,
        None => std::env::current_dir().context("Failed to determine current directory")?,
    };
    let pyproject = PyProject::discover_required(&start_dir)?;
    let global: TaskGlobalConfig = pyproject.omni_section("task")?;
    let tasks = match pyproject.raw_omni_section("tasks") {
        Some(raw) => parse_tasks_table(raw)?,
        None => BTreeMap::new(),
    };

    if let Some(target) = args.help_task {
        print_task_help(&target, &tasks)?;
        return Ok(ExitCode::SUCCESS);
    }

    let Some(task_name) = args.task.filter(|_| !args.list) else {
        print_task_list(&pyproject.path, &tasks)?;
        return Ok(ExitCode::SUCCESS);
    };

    let ctx = ExecutionContext {
        project_root: &pyproject.root,
        global: &global,
        tasks: &tasks,
        python_override: args.python.as_deref(),
        dry_run: args.dry_run,
        quiet: args.quiet,
    };

    let outcome = run_named_task(&ctx, &task_name, &args.task_args, false)?;
    Ok(ExitCode::from(
        u8::try_from(outcome.exit_code.clamp(0, 255)).unwrap_or(1),
    ))
}

fn print_task_list(
    pyproject_path: &std::path::Path,
    tasks: &BTreeMap<String, TaskDef>,
) -> Result<()> {
    let mut stdout = io::stdout().lock();
    if tasks.is_empty() {
        writeln!(
            stdout,
            "No tasks defined under `[tool.omni.tasks]` in {}",
            pyproject_path.display()
        )?;
        return Ok(());
    }

    writeln!(stdout, "{}", "Configured tasks:".bold())?;
    let width = tasks.keys().map(String::len).max().unwrap_or(12).max(12) + 2;

    for (name, def) in tasks {
        let desc = def
            .help
            .as_deref()
            .unwrap_or_else(|| task_kind_label(&def.kind));
        writeln!(stdout, "  {:<width$}{desc}", name.cyan().bold())?;
    }
    Ok(())
}

fn print_task_help(name: &str, tasks: &BTreeMap<String, TaskDef>) -> Result<()> {
    let Some(def) = tasks.get(name) else {
        bail!("Task `{name}` not found in `[tool.omni.tasks]`");
    };
    let mut stdout = io::stdout().lock();
    writeln!(
        stdout,
        "{} ({})",
        def.name.cyan().bold(),
        task_kind_label(&def.kind)
    )?;
    if let Some(help) = &def.help {
        writeln!(stdout, "  {help}")?;
    }
    if !def.deps.is_empty() {
        writeln!(stdout, "  deps: {}", def.deps.join(", "))?;
    }
    if !def.args.is_empty() {
        writeln!(stdout, "  args:")?;
        for arg in &def.args {
            let flags = if arg.positional {
                format!("<{}>", arg.name)
            } else if !arg.options.is_empty() {
                arg.options.join(", ")
            } else {
                format!("--{}", arg.name)
            };
            let help = arg.help.as_deref().unwrap_or("");
            writeln!(stdout, "    {flags:<20} {help}")?;
        }
    }
    Ok(())
}

const fn task_kind_label(kind: &TaskKind) -> &'static str {
    match kind {
        TaskKind::Cmd(_) => "cmd",
        TaskKind::Shell(_) => "shell",
        TaskKind::Script(_) => "script",
        TaskKind::Expr(_) => "expr",
        TaskKind::Ref(_) => "ref",
        TaskKind::Sequence { .. } => "sequence",
        TaskKind::Parallel { .. } => "parallel",
        TaskKind::Switch { .. } => "switch",
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    #[cfg(unix)]
    fn executes_cmd_shell_expr_sequence_parallel_uses_args_and_detects_cycles() {
        let temp = tempfile::tempdir().expect("tempdir");
        fs_err::write(temp.path().join(".env"), "FROM_DOTENV=loaded_ok\n").expect("write .env");
        fs_err::write(
            temp.path().join("pyproject.toml"),
            r#"
[project]
name = "task-demo"
version = "0.1.0"

[tool.omni.task]
envfile = ".env"
env = { GLOBAL_TAG = "v1" }

[tool.omni.tasks]
get-tag = { expr = "f'{os.environ[\"FROM_DOTENV\"]}-{os.environ[\"GLOBAL_TAG\"]}'" }

[tool.omni.tasks.write-file]
help = "Write greeting using captured uses output and typed args"
shell = "printf '%s:%s:%s' \"$TAG\" \"$WHO\" \"$COUNT\" > out.txt"
uses = { TAG = "get-tag" }
args = [
  { name = "WHO", positional = true, default = "omni" },
  { name = "COUNT", options = ["-c", "--count"], type = "integer", default = 3 },
]

[tool.omni.tasks.all]
sequence = ["write-file"]

[tool.omni.tasks.par]
parallel = [
  { shell = "printf 'a' > a.txt" },
  { shell = "printf 'b' > b.txt" },
]

[tool.omni.tasks.choose]
control = { expr = "'prod'" }
switch = [
  { case = "prod", shell = "printf 'matched-prod' > switch.txt" },
  { default = "fail" },
]

[tool.omni.tasks.cyc-a]
deps = ["cyc-b"]
cmd = "true"

[tool.omni.tasks.cyc-b]
deps = ["cyc-a"]
cmd = "true"
"#,
        )
        .expect("write pyproject");

        let pyproject = PyProject::discover_required(temp.path()).expect("discover");
        let global: TaskGlobalConfig = pyproject.omni_section("task").expect("global");
        let tasks = parse_tasks_table(pyproject.raw_omni_section("tasks").expect("tasks"))
            .expect("parse tasks");

        let ctx = ExecutionContext {
            project_root: &pyproject.root,
            global: &global,
            tasks: &tasks,
            python_override: None,
            dry_run: false,
            quiet: true,
        };

        let outcome = run_named_task(
            &ctx,
            "write-file",
            &["world".to_string(), "--count".to_string(), "7".to_string()],
            false,
        )
        .expect("run write-file");
        assert!(outcome.is_success());
        assert_eq!(
            fs_err::read_to_string(temp.path().join("out.txt")).expect("read out"),
            "loaded_ok-v1:world:7"
        );

        assert!(
            run_named_task(&ctx, "par", &[], false)
                .expect("par")
                .is_success()
        );
        assert_eq!(
            fs_err::read_to_string(temp.path().join("a.txt")).expect("a"),
            "a"
        );
        assert_eq!(
            fs_err::read_to_string(temp.path().join("b.txt")).expect("b"),
            "b"
        );

        assert!(
            run_named_task(&ctx, "choose", &[], false)
                .expect("choose")
                .is_success()
        );
        assert_eq!(
            fs_err::read_to_string(temp.path().join("switch.txt")).expect("switch"),
            "matched-prod"
        );

        let cyc_err = run_named_task(&ctx, "cyc-a", &[], false).expect_err("cycle should fail");
        assert!(cyc_err.to_string().contains("Cyclic task dependency"));
    }
}
