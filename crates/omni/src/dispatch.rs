//! Unified top-level command dispatch for `omni`.
//!
//! Routes top-level commands in-process across embedded `uv`, `ruff`, `ty`, and `prek` libraries
//! as well as native `omni-test`, `omni-bundle`, and `omni-task` crates.

use std::ffi::OsString;
use std::io::{self, Write};
use std::process::{ExitCode, Termination};

use anyhow::Context;
use clap::{CommandFactory, Parser};
use colored::Colorize;

const VERSION: &str = env!("CARGO_PKG_VERSION");

const HELP_TEXT: &str = "\
An all-in-one Rust toolchain for Python projects.

Usage: omni <COMMAND> [OPTIONS]

Project & Package Management:
  init        Create a new Python project
  add         Add dependencies to pyproject.toml
  remove      Remove dependencies from pyproject.toml
  sync        Sync the project environment with the lockfile
  lock        Update the project lockfile
  run         Run a command or script in the project environment
  version     Read or update the project version
  export      Export the project lockfile
  tree        Display the project dependency tree
  audit       Audit project dependencies for vulnerabilities
  python      Manage Python versions and installations
  venv        Create a virtual environment (aliases: virtualenv, v)
  pip         Manage packages with a pip-compatible interface
  tool        Run and install Python tools
  build       Build source distributions and wheels
  publish     Upload distributions to an index
  workspace   Inspect workspaces
  auth        Manage authentication
  cache       Manage cache

Linting & Formatting:
  lint        Lint Python files
  format      Format Python files (alias: fmt)
  rule        Explain a lint rule
  linter      List supported upstream linters
  analyze     Analyze Python source dependency graphs

Type Checking & Language Server:
  check       Type check Python files (alias: typecheck)
  explain     Explain a type-checking rule
  server      Start the language server (--lint for linter LSP, default type checker LSP)

Testing, Tasks, Bundling & Git Hooks (configured in pyproject.toml):
  test        Run Python tests ([tool.omni.test])
  bundle      Bundle a Python app into a standalone executable ([tool.omni.bundle])
  hooks       Manage and run git hooks (embedded prek; [tool.omni.hooks])
  task        Run project tasks and scripts ([tool.omni.tasks])

Options:
  -h, --help      Print help
  -V, --version   Print version

Use `omni <command> --help` for command-specific options.
All tool configuration lives centrally in `pyproject.toml`.
";

/// Dispatches `omni` CLI arguments to the appropriate in-process tool.
pub(crate) fn run(args: Vec<OsString>) -> ExitCode {
    let Some(first_raw) = args.get(1) else {
        return print_help();
    };
    let Some(first) = first_raw.to_str() else {
        let mut stderr = io::stderr().lock();
        let _ = writeln!(
            stderr,
            "{}: command name must be valid UTF-8",
            "omni failed".red().bold()
        );
        return ExitCode::from(2);
    };

    let rest = &args[2..];

    match first {
        "-h" | "--help" => print_help(),
        "-V" | "--version" => print_version(),
        "help" => dispatch_help(rest),

        // Linting & formatting (upstream ruff, in-process)
        "lint" => run_ruff("check", rest),
        "format" | "fmt" => run_ruff("format", rest),
        "rule" => run_ruff("rule", rest),
        "linter" => run_ruff("linter", rest),
        "analyze" => run_ruff("analyze", rest),

        // Type checking & LSP (upstream ty, in-process)
        "check" | "explain" => run_ty(),
        "typecheck" => run_omni_alias("check", rest),
        "server" => dispatch_server(rest),

        // Git hooks (embedded prek, in-process)
        "hooks" => run_prek(rest),

        // Native omni tools (configured via pyproject.toml)
        "test" => dispatch_clap("omni test", rest, omni_test::run),
        "bundle" => dispatch_clap("omni bundle", rest, omni_bundle::run),
        "task" => dispatch_clap("omni task", rest, omni_task::run),

        // Project, environment, Python & package management (upstream uv, in-process)
        _ => run_uv(args),
    }
}

fn dispatch_help(rest: &[OsString]) -> ExitCode {
    let Some(target_raw) = rest.first() else {
        return print_help();
    };
    let Some(target) = target_raw.to_str() else {
        let mut stderr = io::stderr().lock();
        let _ = writeln!(
            stderr,
            "{}: help topic must be valid UTF-8",
            "omni failed".red().bold()
        );
        return ExitCode::from(2);
    };

    // Never execute handlers for `omni help ...`; render clap help metadata directly for
    // native omni commands and only forward validated subcommand paths to embedded tools.
    match target {
        "test" => print_clap_help::<omni_test::TestArgs>(&rest[1..]),
        "bundle" => print_clap_help::<omni_bundle::BundleArgs>(&rest[1..]),
        "task" => print_clap_help::<omni_task::TaskArgs>(&rest[1..]),
        "check" | "explain" | "server" => print_clap_help::<ty::Cli>(rest),
        "typecheck" => {
            let mut mapped = Vec::with_capacity(rest.len());
            mapped.push(OsString::from("check"));
            mapped.extend(rest[1..].iter().cloned());
            print_clap_help::<ty::Cli>(&mapped)
        }
        "lint" | "format" | "fmt" | "rule" | "linter" | "analyze" | "hooks" => {
            if rest.len() > 2 || rest[1..].iter().any(|arg| arg == "--") {
                let mut stderr = io::stderr().lock();
                let _ = writeln!(
                    stderr,
                    "{}: unexpected arguments to `omni help {target}`",
                    "omni failed".red().bold()
                );
                return ExitCode::from(2);
            }
            let mut forwarded = Vec::with_capacity(rest.len() + 2);
            forwarded.push(OsString::from("omni"));
            forwarded.push(OsString::from(target));
            forwarded.extend(rest[1..].iter().cloned());
            forwarded.push(OsString::from("--help"));
            run(forwarded)
        }
        _ => {
            let mut forwarded = Vec::with_capacity(rest.len() + 2);
            forwarded.push(OsString::from("omni"));
            forwarded.push(OsString::from("help"));
            forwarded.extend(rest.iter().cloned());
            run_uv(forwarded)
        }
    }
}

fn print_clap_help<T: CommandFactory>(subpath: &[OsString]) -> ExitCode {
    let mut cmd = T::command();
    for segment in subpath {
        let Some(name) = segment.to_str() else {
            let mut stderr = io::stderr().lock();
            let _ = writeln!(
                stderr,
                "{}: invalid help subcommand",
                "omni failed".red().bold()
            );
            return ExitCode::from(2);
        };
        if let Some(sub) = cmd.find_subcommand(name).cloned() {
            cmd = sub;
        } else {
            let mut stderr = io::stderr().lock();
            let _ = writeln!(
                stderr,
                "{}: unknown help topic `{name}`",
                "omni failed".red().bold()
            );
            return ExitCode::from(2);
        }
    }

    let mut stdout = io::stdout().lock();
    if let Err(err) = cmd.write_long_help(&mut stdout) {
        if err.kind() == io::ErrorKind::BrokenPipe {
            return ExitCode::SUCCESS;
        }
        return ExitCode::from(2);
    }
    let _ = writeln!(stdout);
    ExitCode::SUCCESS
}

fn dispatch_server(rest: &[OsString]) -> ExitCode {
    let mut use_lint_server = false;
    let mut forwarded = Vec::with_capacity(rest.len());
    for arg in rest {
        if arg == "--lint" {
            use_lint_server = true;
        } else {
            forwarded.push(arg.clone());
        }
    }

    if use_lint_server {
        run_ruff("server", &forwarded)
    } else {
        run_ty()
    }
}

fn dispatch_clap<T, F>(bin_name: &str, rest: &[OsString], handler: F) -> ExitCode
where
    T: Parser,
    F: FnOnce(T) -> anyhow::Result<ExitCode>,
{
    let mut argv = Vec::with_capacity(rest.len() + 1);
    argv.push(OsString::from(bin_name));
    argv.extend(rest.iter().cloned());

    let parsed = match T::try_parse_from(argv) {
        Ok(parsed) => parsed,
        Err(err) => {
            let _ = err.print();
            return ExitCode::from(u8::try_from(err.exit_code()).unwrap_or(2));
        }
    };

    match handler(parsed) {
        Ok(code) => code,
        Err(err) => report_error(bin_name, &err),
    }
}

fn run_ruff(subcommand: &str, rest: &[OsString]) -> ExitCode {
    #[cfg(windows)]
    let _ = colored::control::set_virtual_terminal(true);

    let mut raw_args = Vec::with_capacity(rest.len() + 2);
    raw_args.push(OsString::from("omni"));
    raw_args.push(OsString::from(subcommand));
    raw_args.extend(rest.iter().cloned());

    let expanded = match ruff_command_line::expand_args(raw_args.into_iter())
        .context("Failed to read CLI arguments from files")
    {
        Ok(expanded) => expanded,
        Err(err) => return report_error("omni", &err),
    };

    let args = match ruff::args::Args::try_parse_from(expanded) {
        Ok(args) => args,
        Err(err) => {
            let _ = err.print();
            return ExitCode::from(u8::try_from(err.exit_code()).unwrap_or(2));
        }
    };

    match ruff::run(args) {
        Ok(status) => status.into(),
        Err(err) => report_error("omni", &err),
    }
}

fn run_ty() -> ExitCode {
    match ty::run() {
        Ok(status) => status.report(),
        Err(err) => report_error("omni", &err),
    }
}

fn run_omni_alias(canonical: &str, rest: &[OsString]) -> ExitCode {
    let exe = match std::env::current_exe().context("Failed to locate current `omni` executable") {
        Ok(path) => path,
        Err(err) => return report_error("omni", &err),
    };
    match std::process::Command::new(exe)
        .arg(canonical)
        .args(rest)
        .status()
    {
        Ok(status) => ExitCode::from(u8::try_from(status.code().unwrap_or(1)).unwrap_or(1)),
        Err(err) => report_error("omni", &anyhow::Error::new(err)),
    }
}

fn run_prek(rest: &[OsString]) -> ExitCode {
    let mut raw_args = Vec::with_capacity(rest.len() + 1);
    raw_args.push(OsString::from("omni hooks"));
    raw_args.extend(rest.iter().cloned());

    omni_hooks::main(raw_args)
}

#[expect(unsafe_code)]
fn run_uv(args: Vec<OsString>) -> ExitCode {
    // SAFETY: `run_uv` is invoked from `main` before spawning background threads.
    unsafe { uv::main(args) }
}

fn print_help() -> ExitCode {
    let mut stdout = io::stdout().lock();
    let _ = stdout.write_all(HELP_TEXT.as_bytes());
    ExitCode::SUCCESS
}

fn print_version() -> ExitCode {
    let mut stdout = io::stdout().lock();
    let _ = writeln!(stdout, "omni {VERSION}");
    ExitCode::SUCCESS
}

fn report_error(tool: &str, err: &anyhow::Error) -> ExitCode {
    let mut stderr = io::stderr().lock();
    let _ = writeln!(stderr, "{}", format!("{tool} failed").red().bold());
    for cause in err.chain() {
        let _ = writeln!(stderr, "  {} {cause}", "Cause:".bold());
    }
    ExitCode::from(2)
}
