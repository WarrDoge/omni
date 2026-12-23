# omni

An all-in-one Rust toolchain for Python projects in a single binary, combining embedded `uv`, `ruff`, `ty`, and `prek` with native Rust replacements for `pytest` (with first-class Hypothesis support), `shiv`/`pex`, and `poe-the-poet`.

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
| Test Runner | `omni test` (`-k`, `-m`, `-n`, `-x`, `--maxfail`, `--lf`, `--ff`, `--collect-only`, `--timeout`, `--junitxml`, `--hypothesis-profile`, `--hypothesis-seed`, `--hypothesis-verbosity`, `--hypothesis-show-statistics`, `--hypothesis-explain`) |
| Bundler | `omni bundle` (`--mode shiv\|zipapp`, `-e`, `-c`, `-s`, `-o`, `--compile`, `omni bundle inspect`) |
| Git Hooks | `omni hooks install\|uninstall\|run\|list\|validate\|update\|cache` (embedded `prek`) |
| Task Runner | `omni task` (`--list`, `--dry-run`, `--help-task`, `<task> [args...]`) |

## Configuration (`pyproject.toml`)

```toml
[project]
name = "my-app"
version = "0.1.0"
requires-python = ">=3.12"

[project.scripts]
my-app = "my_app.cli:main"

[tool.uv]
# Standard uv configuration in pyproject.toml

[tool.ruff]
line-length = 100

[tool.ty]
# Standard ty configuration in pyproject.toml
# Pin Python versions with `.python-version` (`omni init` / `omni python pin`).

[tool.omni.test]
testpaths = ["tests"]
workers = "auto"

[tool.omni.test.hypothesis]
# Optional defaults for Hypothesis tests (CLI --hypothesis-* flags override these)
show-statistics = false

[tool.omni.bundle]
console-script = "my-app"
output = "dist/my-app.pyz"
mode = "shiv"

[tool.omni.hooks]
# Also supports [tool.prek], prek.toml, and .pre-commit-config.yaml
[[tool.omni.hooks.repos]]
repo = "builtin"
hooks = [
    { id = "trailing-whitespace" },
    { id = "end-of-file-fixer" },
]

[[tool.omni.hooks.repos]]
repo = "local"
hooks = [
    { id = "lint", name = "omni lint", entry = "omni lint", language = "system", types = ["python"] },
]

[tool.omni.task]
env = { APP_ENV = "dev" }

[tool.omni.tasks]
lint = "omni lint ."
test = "omni test"
ci = { parallel = ["lint", "test"] }
```

## Architecture (`crates/`)

- `crates/omni` — unified single CLI binary embedding upstream `uv`, `ruff`, and `ty` directly via pinned Cargo git dependencies
- `crates/omni-hooks` — Git hooks runner (embedded `prek`)
- `crates/omni-test` — Rust-based test runner (`pytest` replacer with Hypothesis support)
- `crates/omni-bundle` — Rust-based single-file bundler (`shiv`/`pex` replacer)
- `crates/omni-task` — Rust-based task runner (`poe-the-poet` replacer)
- `crates/omni-config` — shared `pyproject.toml` discovery and Python environment helpers

## Build

```sh
cargo build --release -p omni
```
