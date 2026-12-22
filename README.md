# omni

An all-in-one Rust toolchain for Python projects in a single binary, combining forked `uv`, `ruff`, and `ty` with native Rust replacements for `pytest`, `shiv`/`pex`, `pre-commit`, and `poe-the-poet`.

All tool configuration lives centrally in `pyproject.toml`.

## Install

macOS / Linux:

```sh
curl -LsSf https://raw.githubusercontent.com/WarrDoge/omni/main/install.sh | sh
```

Windows (PowerShell):

```powershell
irm https://raw.githubusercontent.com/WarrDoge/omni/main/install.ps1 | iex
```

Pin a specific release or install directory with `OMNI_VERSION=v0.1.0` and `OMNI_INSTALL_DIR=/path/to/bin`.

## Top-Level Commands

| Category | Commands |
| --- | --- |
| Project & Packages | `omni init`, `add`, `remove`, `sync`, `lock`, `run`, `version`, `export`, `tree`, `audit`, `python`, `venv`, `pip`, `tool`, `build`, `publish`, `workspace`, `auth`, `cache` |
| Lint & Format | `omni lint`, `format` (`fmt`), `rule`, `linter`, `analyze` |
| Type Checking & LSP | `omni check` (`typecheck`), `explain`, `server` (`--lint` for linter LSP) |
| Test Runner | `omni test` (`-k`, `-m`, `-n`, `-x`, `--maxfail`, `--lf`, `--ff`, `--collect-only`, `--timeout`, `--junitxml`) |
| Bundler | `omni bundle` (`--mode shiv\|zipapp`, `-e`, `-c`, `-s`, `-o`, `--compile`, `omni bundle inspect`) |
| Git Hooks | `omni hooks install\|uninstall\|run\|list\|validate` |
| Task Runner | `omni task` (`--list`, `--dry-run`, `--help-task`, `<task> [args...]`) |

## Configuration (`pyproject.toml`)

```toml
[project]
name = "my-app"
version = "0.1.0"
requires-python = ">=3.12"

[project.scripts]
my-app = "my_app.cli:main"

[tool.omni]
# Pin the project Python interpreter version (string or list, e.g. ["3.12", "3.13"]).
# Preferred over `.python-version`; `omni init` and `omni python pin` write here.
python-version = "3.12"

[tool.omni.uv]
# Also supports [tool.uv]

[tool.omni.ruff]
# Also supports [tool.ruff]
line-length = 100

[tool.omni.check]
# Also supports [tool.omni.ty] and [tool.ty]

[tool.omni.test]
testpaths = ["tests"]
workers = "auto"

[tool.omni.bundle]
console-script = "my-app"
output = "dist/my-app.pyz"
mode = "shiv"

[tool.omni.hooks]
default-stages = ["pre-commit"]

[[tool.omni.hooks.hooks]]
id = "trailing-whitespace"
builtin = "trailing-whitespace"

[[tool.omni.hooks.hooks]]
id = "lint"
builtin = "omni-lint"

[tool.omni.task]
env = { APP_ENV = "dev" }

[tool.omni.tasks]
lint = "omni lint ."
test = "omni test"
ci = { parallel = ["lint", "test"] }
```

## Architecture (`crates/`)

- `crates/omni` — unified single CLI binary
- `crates/omni-package` — project, environment, and Python management (forked `uv`)
- `crates/omni-lint` — Python linting, formatting, and AST/parser (forked `ruff`)
- `crates/omni-types` — Python type checking and LSP (forked `ty`)
- `crates/omni-test` — Rust-based test runner (`pytest` replacer)
- `crates/omni-bundle` — Rust-based single-file bundler (`shiv`/`pex` replacer)
- `crates/omni-hooks` — Rust-based git hooks runner (`pre-commit` replacer)
- `crates/omni-task` — Rust-based task runner (`poe-the-poet` replacer)
- `crates/omni-config` — shared `pyproject.toml` discovery and Python environment helpers

## Build

```sh
cargo build --release -p omni
```
