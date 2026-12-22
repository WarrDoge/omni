//! End-to-end integration tests exercising the single unified `omni` binary across
//! project management (uv), linting/formatting (ruff), type checking (ty), testing,
//! bundling, git hooks, and task running — all configured centrally in `pyproject.toml`.

use std::path::Path;
use std::process::Command;

fn omni_bin() -> &'static Path {
    Path::new(env!("CARGO_BIN_EXE_omni"))
}

fn run_omni(dir: &Path, args: &[&str]) -> std::process::Output {
    Command::new(omni_bin())
        .args(args)
        .current_dir(dir)
        .output()
        .expect("spawn omni")
}

#[test]
fn help_and_version_work() {
    let temp = tempfile::tempdir().expect("tempdir");

    let version = run_omni(temp.path(), &["--version"]);
    assert!(version.status.success());
    assert!(String::from_utf8_lossy(&version.stdout).starts_with("omni "));

    let help = run_omni(temp.path(), &["--help"]);
    assert!(help.status.success());
    let text = String::from_utf8_lossy(&help.stdout);
    for expected in [
        "init", "add", "sync", "venv", "lint", "format", "check", "test", "bundle", "hooks", "task",
    ] {
        assert!(
            text.contains(expected),
            "missing `{expected}` in help:\n{text}"
        );
    }
}

#[test]
fn full_single_binary_workflow_with_pyproject_only_config() {
    let temp = tempfile::tempdir().expect("tempdir");
    let root = temp.path();

    // Initialize git repository for hooks test.
    assert!(
        Command::new("git")
            .args(["init", "-q"])
            .current_dir(root)
            .status()
            .expect("git init")
            .success()
    );

    // Put a stray ruff.toml & ty.toml that would contradict pyproject.toml; omni must ignore them.
    fs_err::write(root.join("ruff.toml"), "line-length = 10\n").expect("write stray ruff.toml");
    fs_err::write(
        root.join("ty.toml"),
        "[rules]\npossibly-unresolved-reference = \"ignore\"\n",
    )
    .expect("write stray ty.toml");

    fs_err::write(
        root.join("pyproject.toml"),
        r#"
[project]
name = "omni-e2e"
version = "0.1.0"
requires-python = ">=3.10"

[project.scripts]
omni-e2e = "demo:main"

[tool.omni.ruff]
line-length = 100

[tool.omni.check.rules]
unresolved-reference = "error"

[tool.omni.test]
testpaths = ["tests"]

[tool.omni.bundle]
console-script = "omni-e2e"
output = "dist/demo.pyz"
mode = "zipapp"
include-deps = false

[tool.omni.hooks]
default-stages = ["pre-commit"]

[[tool.omni.hooks.hooks]]
id = "check-ast"
builtin = "check-ast"

[[tool.omni.hooks.hooks]]
id = "lint"
builtin = "omni-lint"

[tool.omni.tasks]
hello = { expr = "'hello-from-omni-task'" }
pipeline = ["hello"]
"#,
    )
    .expect("write pyproject.toml");

    let pkg_dir = root.join("src").join("demo");
    fs_err::create_dir_all(&pkg_dir).expect("mkdir src/demo");
    fs_err::write(
        pkg_dir.join("__init__.py"),
        "def add(left: int, right: int) -> int:\n    return left + right\n\n\ndef main() -> int:\n    print(add(20, 22))\n    return 0\n",
    )
    .expect("write demo/__init__.py");

    let tests_dir = root.join("tests");
    fs_err::create_dir_all(&tests_dir).expect("mkdir tests");
    fs_err::write(
        tests_dir.join("test_demo.py"),
        "from demo import add\n\n\ndef test_add() -> None:\n    assert add(2, 3) == 5\n",
    )
    .expect("write test_demo.py");

    // 1. Lint (`ruff` in-process, obeying `[tool.omni.ruff]` line-length=100 rather than stray ruff.toml=10).
    let lint = run_omni(root, &["lint", "src", "tests"]);
    assert!(
        lint.status.success(),
        "omni lint failed:\nstdout: {}\nstderr: {}",
        String::from_utf8_lossy(&lint.stdout),
        String::from_utf8_lossy(&lint.stderr)
    );

    // 2. Format check (`ruff format` in-process).
    let fmt = run_omni(root, &["format", "--check", "src", "tests"]);
    assert!(
        fmt.status.success(),
        "omni format --check failed:\nstdout: {}\nstderr: {}",
        String::from_utf8_lossy(&fmt.stdout),
        String::from_utf8_lossy(&fmt.stderr)
    );

    // 3. Type check (`ty` in-process via `omni-types`, obeying `[tool.omni.check]`).
    let check = run_omni(root, &["check", "src", "tests"]);
    assert!(
        check.status.success(),
        "omni check failed:\nstdout: {}\nstderr: {}",
        String::from_utf8_lossy(&check.stdout),
        String::from_utf8_lossy(&check.stderr)
    );

    // Confirm `omni check` actually catches real type errors via `omni-types` (`ty`).
    let bad_types = root.join("bad_types.py");
    fs_err::write(&bad_types, "value: int = 'not an int'\n").expect("write bad_types.py");
    let check_fail = run_omni(root, &["check", "bad_types.py"]);
    assert!(
        !check_fail.status.success(),
        "expected `omni check` to reject invalid type assignment"
    );
    fs_err::remove_file(&bad_types).expect("remove bad_types.py");

    // 4. Test runner (`omni test`).
    let test_run = run_omni(root, &["test", "-v"]);
    assert!(
        test_run.status.success(),
        "omni test failed:\nstdout: {}\nstderr: {}",
        String::from_utf8_lossy(&test_run.stdout),
        String::from_utf8_lossy(&test_run.stderr)
    );
    assert!(String::from_utf8_lossy(&test_run.stdout).contains("1 passed"));

    // 5. Bundler (`omni bundle` + executing generated .pyz + `omni bundle inspect`).
    let bundle = run_omni(root, &["bundle"]);
    assert!(
        bundle.status.success(),
        "omni bundle failed:\nstdout: {}\nstderr: {}",
        String::from_utf8_lossy(&bundle.stdout),
        String::from_utf8_lossy(&bundle.stderr)
    );
    let bundle_path = root.join("dist").join("demo.pyz");
    assert!(bundle_path.is_file());
    let bundle_exec = Command::new(&bundle_path)
        .output()
        .expect("execute built bundle");
    assert!(
        bundle_exec.status.success(),
        "bundle execution failed: {}",
        String::from_utf8_lossy(&bundle_exec.stderr)
    );
    assert_eq!(String::from_utf8_lossy(&bundle_exec.stdout).trim(), "42");

    let inspect = run_omni(root, &["bundle", "inspect", "dist/demo.pyz"]);
    assert!(inspect.status.success());
    assert!(String::from_utf8_lossy(&inspect.stdout).contains("omni-e2e"));

    // 6. Git hooks (`omni hooks validate` + `omni hooks run --files ...`).
    let validate = run_omni(root, &["hooks", "validate"]);
    assert!(validate.status.success());
    let hooks_run = run_omni(
        root,
        &[
            "hooks",
            "run",
            "--files",
            "src/demo/__init__.py",
            "tests/test_demo.py",
        ],
    );
    assert!(
        hooks_run.status.success(),
        "omni hooks run failed:\nstdout: {}\nstderr: {}",
        String::from_utf8_lossy(&hooks_run.stdout),
        String::from_utf8_lossy(&hooks_run.stderr)
    );

    // 7. Task runner (`omni task pipeline`).
    let task = run_omni(root, &["task", "pipeline"]);
    assert!(
        task.status.success(),
        "omni task failed:\nstdout: {}\nstderr: {}",
        String::from_utf8_lossy(&task.stdout),
        String::from_utf8_lossy(&task.stderr)
    );
    assert!(String::from_utf8_lossy(&task.stdout).contains("hello-from-omni-task"));

    // 8. Package/project command (`omni version --short` via forked `uv` in-process).
    let proj_ver = run_omni(root, &["version", "--short"]);
    assert!(
        proj_ver.status.success(),
        "omni version failed:\nstdout: {}\nstderr: {}",
        String::from_utf8_lossy(&proj_ver.stdout),
        String::from_utf8_lossy(&proj_ver.stderr)
    );
    assert_eq!(String::from_utf8_lossy(&proj_ver.stdout).trim(), "0.1.0");

    // 9. Verify pyproject.toml-only contract rejects standalone uv.toml `--config-file` and `UV_CONFIG_FILE`.
    let stray_uv = root.join("uv.toml");
    fs_err::write(&stray_uv, "offline = true\n").expect("write stray uv.toml");
    let rejected_flag = run_omni(root, &["--config-file", "uv.toml", "version", "--short"]);
    assert!(!rejected_flag.status.success());
    let rejected_env = Command::new(omni_bin())
        .args(["version", "--short"])
        .env("UV_CONFIG_FILE", &stray_uv)
        .current_dir(root)
        .output()
        .expect("spawn omni with UV_CONFIG_FILE");
    assert!(!rejected_env.status.success());

    // 10. Verify `omni lint --help` reports `omni lint` and `omni help task` never executes tasks.
    let lint_help = run_omni(root, &["lint", "--help"]);
    assert!(lint_help.status.success());
    assert!(String::from_utf8_lossy(&lint_help.stdout).contains("Usage: omni lint"));

    let help_task = run_omni(root, &["help", "task", "pipeline", "--"]);
    assert!(!help_task.status.success());
}

#[test]
fn python_version_from_pyproject_across_omni_tools() {
    let temp = tempfile::tempdir().expect("tempdir");
    let isolated_config = temp.path().join("xdg-config");
    fs_err::create_dir_all(&isolated_config).expect("mkdir xdg-config");

    // 1. `omni init` pins `[tool.omni].python-version` inside `pyproject.toml` (no `.python-version`).
    let init_dir = temp.path().join("inited");
    fs_err::create_dir_all(&init_dir).expect("mkdir init_dir");
    let init_out = Command::new(omni_bin())
        .args(["init", "--no-readme", "--vcs", "none"])
        .env("UV_PYTHON_DOWNLOADS", "never")
        .env("XDG_CONFIG_HOME", &isolated_config)
        .current_dir(&init_dir)
        .output()
        .expect("spawn omni init");
    assert!(
        init_out.status.success(),
        "omni init failed:\nstdout: {}\nstderr: {}",
        String::from_utf8_lossy(&init_out.stdout),
        String::from_utf8_lossy(&init_out.stderr)
    );
    assert!(
        !init_dir.join(".python-version").exists(),
        "omni init should write pin to pyproject.toml instead of creating .python-version"
    );
    let init_pyproject = fs_err::read_to_string(init_dir.join("pyproject.toml")).expect("read init pyproject");
    assert!(
        init_pyproject.contains("[tool.omni]") && init_pyproject.contains("python-version = "),
        "expected `[tool.omni].python-version` in init pyproject.toml:\n{init_pyproject}"
    );

    // 2. `omni python pin` reads `.python-version` fallback, prefers & writes `pyproject.toml`,
    //    and `--rm` removes only the key without deleting `pyproject.toml`.
    let pin_dir = temp.path().join("pin-demo");
    fs_err::create_dir_all(&pin_dir).expect("mkdir pin_dir");
    fs_err::write(
        pin_dir.join("pyproject.toml"),
        "# keep this comment\n[project]\nname = \"pin-demo\"\nversion = \"0.1.0\"\nrequires-python = \">=3.9\"\n\n[tool.omni.ruff]\nline-length = 100\n",
    )
    .expect("write pin pyproject");
    fs_err::write(pin_dir.join(".python-version"), "3.10\n").expect("write fallback .python-version");

    let pin_read_fallback = Command::new(omni_bin())
        .args(["python", "pin"])
        .env("UV_PYTHON_DOWNLOADS", "never")
        .env("XDG_CONFIG_HOME", &isolated_config)
        .current_dir(&pin_dir)
        .output()
        .expect("omni python pin");
    assert!(
        pin_read_fallback.status.success(),
        "omni python pin (fallback) failed: {}",
        String::from_utf8_lossy(&pin_read_fallback.stderr)
    );
    assert_eq!(
        String::from_utf8_lossy(&pin_read_fallback.stdout).trim(),
        "3.10"
    );

    let pin_set = Command::new(omni_bin())
        .args(["python", "pin", "3.12"])
        .env("UV_PYTHON_DOWNLOADS", "never")
        .env("XDG_CONFIG_HOME", &isolated_config)
        .current_dir(&pin_dir)
        .output()
        .expect("omni python pin 3.12");
    assert!(
        pin_set.status.success(),
        "omni python pin 3.12 failed: {}",
        String::from_utf8_lossy(&pin_set.stderr)
    );
    let pinned_toml = fs_err::read_to_string(pin_dir.join("pyproject.toml")).expect("read pinned");
    assert!(pinned_toml.contains("# keep this comment"));
    assert!(pinned_toml.contains("line-length = 100"));
    assert!(pinned_toml.contains("python-version = \"3.12\""));

    let pin_read_pyproject = Command::new(omni_bin())
        .args(["python", "pin"])
        .env("UV_PYTHON_DOWNLOADS", "never")
        .env("XDG_CONFIG_HOME", &isolated_config)
        .current_dir(&pin_dir)
        .output()
        .expect("omni python pin (pyproject)");
    assert!(pin_read_pyproject.status.success());
    assert_eq!(
        String::from_utf8_lossy(&pin_read_pyproject.stdout).trim(),
        "3.12"
    );

    let pin_rm = Command::new(omni_bin())
        .args(["python", "pin", "--rm"])
        .env("UV_PYTHON_DOWNLOADS", "never")
        .env("XDG_CONFIG_HOME", &isolated_config)
        .current_dir(&pin_dir)
        .output()
        .expect("omni python pin --rm");
    assert!(
        pin_rm.status.success(),
        "omni python pin --rm failed: {}",
        String::from_utf8_lossy(&pin_rm.stderr)
    );
    assert!(pin_dir.join("pyproject.toml").is_file());
    let after_rm = fs_err::read_to_string(pin_dir.join("pyproject.toml")).expect("read after rm");
    assert!(after_rm.contains("# keep this comment"));
    assert!(after_rm.contains("line-length = 100"));
    assert!(!after_rm.contains("python-version"));

    // Falls back to `.python-version` again after removing from `pyproject.toml`.
    let pin_read_after_rm = Command::new(omni_bin())
        .args(["python", "pin"])
        .env("UV_PYTHON_DOWNLOADS", "never")
        .env("XDG_CONFIG_HOME", &isolated_config)
        .current_dir(&pin_dir)
        .output()
        .expect("omni python pin after rm");
    assert!(pin_read_after_rm.status.success());
    assert_eq!(
        String::from_utf8_lossy(&pin_read_after_rm.stdout).trim(),
        "3.10"
    );

    // 3. `omni python find` resolves `[tool.omni].python-version` and warns referencing `pyproject.toml` on mismatch.
    let host_python_out = Command::new(omni_bin())
        .args(["python", "find", "--no-project"])
        .env("UV_PYTHON_DOWNLOADS", "never")
        .env("XDG_CONFIG_HOME", &isolated_config)
        .current_dir(temp.path())
        .output()
        .expect("omni python find host");
    assert!(host_python_out.status.success());
    let host_python = String::from_utf8_lossy(&host_python_out.stdout)
        .trim()
        .to_string();
    let escaped_host_python = host_python.replace('\\', "\\\\");

    let find_dir = temp.path().join("find-demo");
    fs_err::create_dir_all(&find_dir).expect("mkdir find_dir");
    fs_err::write(
        find_dir.join("pyproject.toml"),
        format!(
            "[project]\nname = \"find-demo\"\nversion = \"0.1.0\"\nrequires-python = \">=3.99\"\n\n[tool.omni]\npython-version = \"{escaped_host_python}\"\n"
        ),
    )
    .expect("write find pyproject");
    let find_mismatch = Command::new(omni_bin())
        .args(["python", "find"])
        .env("UV_PYTHON_DOWNLOADS", "never")
        .env("XDG_CONFIG_HOME", &isolated_config)
        .current_dir(&find_dir)
        .output()
        .expect("omni python find mismatch");
    assert!(
        find_mismatch.status.success(),
        "omni python find should warn and succeed on mismatch:\nstderr: {}",
        String::from_utf8_lossy(&find_mismatch.stderr)
    );
    let mismatch_stderr = String::from_utf8_lossy(&find_mismatch.stderr);
    assert!(
        mismatch_stderr.contains("pyproject.toml") && mismatch_stderr.contains("omni python pin"),
        "expected mismatch warning to mention pyproject.toml and omni python pin:\n{mismatch_stderr}"
    );

    // 4. `omni lint` uses `[tool.omni].python-version` as fallback target-version (overridden by `[tool.omni.ruff]`).
    let lint_dir = temp.path().join("lint-ver");
    fs_err::create_dir_all(&lint_dir).expect("mkdir lint_dir");
    fs_err::write(
        lint_dir.join("sample.py"),
        "from typing import Optional\n\nx: Optional[int] = None\n",
    )
    .expect("write sample.py");

    fs_err::write(
        lint_dir.join("pyproject.toml"),
        "[project]\nname = \"lint-ver\"\nversion = \"0.1.0\"\nrequires-python = \">=3.9\"\n\n[tool.omni]\npython-version = \"3.9\"\n\n[tool.omni.ruff.lint]\nselect = [\"UP045\"]\n",
    )
    .expect("write lint py39");
    let lint_39 = run_omni(&lint_dir, &["lint", "--no-cache", "sample.py"]);
    assert!(
        lint_39.status.success(),
        "expected UP045 to pass for python-version=3.9:\n{}",
        String::from_utf8_lossy(&lint_39.stdout)
    );

    fs_err::write(
        lint_dir.join("pyproject.toml"),
        "[project]\nname = \"lint-ver\"\nversion = \"0.1.0\"\nrequires-python = \">=3.9\"\n\n[tool.omni]\npython-version = \"3.12\"\n\n[tool.omni.ruff.lint]\nselect = [\"UP045\"]\n",
    )
    .expect("write lint py312");
    let lint_312 = run_omni(&lint_dir, &["lint", "--no-cache", "sample.py"]);
    assert!(
        !lint_312.status.success(),
        "expected UP045 to flag Optional[int] for python-version=3.12"
    );

    fs_err::write(
        lint_dir.join("pyproject.toml"),
        "[project]\nname = \"lint-ver\"\nversion = \"0.1.0\"\nrequires-python = \">=3.9\"\n\n[tool.omni]\npython-version = \"3.12\"\n\n[tool.omni.ruff]\ntarget-version = \"py39\"\n\n[tool.omni.ruff.lint]\nselect = [\"UP045\"]\n",
    )
    .expect("write lint explicit override");
    let lint_override = run_omni(&lint_dir, &["lint", "--no-cache", "sample.py"]);
    assert!(
        lint_override.status.success(),
        "expected explicit [tool.omni.ruff].target-version to override [tool.omni].python-version"
    );

    // 5. `omni check` uses `[tool.omni].python-version` as fallback python-version (overridden by `[tool.omni.check.environment]`).
    let check_dir = temp.path().join("check-ver");
    fs_err::create_dir_all(&check_dir).expect("mkdir check_dir");
    fs_err::write(
        check_dir.join("sample.py"),
        // `sys.last_exc` was added in Python 3.12.
        "import sys\n\n_ = sys.last_exc\n",
    )
    .expect("write check sample.py");

    fs_err::write(
        check_dir.join("pyproject.toml"),
        "[project]\nname = \"check-ver\"\nversion = \"0.1.0\"\nrequires-python = \">=3.10\"\n\n[tool.omni]\npython-version = \"3.11\"\n",
    )
    .expect("write check py311");
    let check_311 = run_omni(&check_dir, &["check", "sample.py"]);
    assert!(
        !check_311.status.success(),
        "expected check to reject sys.last_exc when python-version=3.11"
    );

    fs_err::write(
        check_dir.join("pyproject.toml"),
        "[project]\nname = \"check-ver\"\nversion = \"0.1.0\"\nrequires-python = \">=3.10\"\n\n[tool.omni]\npython-version = \"3.12\"\n",
    )
    .expect("write check py312");
    let check_312 = run_omni(&check_dir, &["check", "sample.py"]);
    assert!(
        check_312.status.success(),
        "expected check to accept sys.last_exc when python-version=3.12:\nstdout: {}\nstderr: {}",
        String::from_utf8_lossy(&check_312.stdout),
        String::from_utf8_lossy(&check_312.stderr)
    );

    fs_err::write(
        check_dir.join("pyproject.toml"),
        "[project]\nname = \"check-ver\"\nversion = \"0.1.0\"\nrequires-python = \">=3.10\"\n\n[tool.omni]\npython-version = \"3.12\"\n\n[tool.omni.check.environment]\npython-version = \"3.11\"\n",
    )
    .expect("write check explicit override");
    let check_override = run_omni(&check_dir, &["check", "sample.py"]);
    assert!(
        !check_override.status.success(),
        "expected explicit [tool.omni.check.environment].python-version to override [tool.omni].python-version"
    );

    // 6. `omni test` and `omni task` pick up the configured interpreter from `[tool.omni].python-version`.
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;

        let native_dir = temp.path().join("native-ver");
        fs_err::create_dir_all(native_dir.join("tests")).expect("mkdir tests");
        let wrapper = native_dir.join("custom-python");
        fs_err::write(
            &wrapper,
            format!("#!/bin/sh\nexport OMNI_FROM_PYPROJECT_PY=1\nexec \"{host_python}\" \"$@\"\n"),
        )
        .expect("write wrapper");
        let mut perms = fs_err::metadata(&wrapper).expect("meta").permissions();
        perms.set_mode(0o755);
        fs_err::set_permissions(&wrapper, perms).expect("chmod");

        fs_err::write(
            native_dir.join("pyproject.toml"),
            format!(
                "[project]\nname = \"native-ver\"\nversion = \"0.1.0\"\n\n[tool.omni]\npython-version = \"{}\"\n\n[tool.omni.test]\ntestpaths = [\"tests\"]\n\n[tool.omni.tasks]\ncheck-py = {{ expr = \"__import__('os').environ.get('OMNI_FROM_PYPROJECT_PY')\" }}\n",
                wrapper.display()
            ),
        )
        .expect("write native pyproject");
        fs_err::write(
            native_dir.join("tests").join("test_env.py"),
            "import os\n\ndef test_uses_pyproject_python():\n    assert os.environ.get('OMNI_FROM_PYPROJECT_PY') == '1'\n",
        )
        .expect("write test_env.py");

        let test_out = Command::new(omni_bin())
            .args(["test"])
            .env_remove("VIRTUAL_ENV")
            .current_dir(&native_dir)
            .output()
            .expect("omni test");
        assert!(
            test_out.status.success(),
            "omni test did not use pyproject python-version:\nstdout: {}\nstderr: {}",
            String::from_utf8_lossy(&test_out.stdout),
            String::from_utf8_lossy(&test_out.stderr)
        );

        let task_out = Command::new(omni_bin())
            .args(["task", "check-py"])
            .env_remove("VIRTUAL_ENV")
            .current_dir(&native_dir)
            .output()
            .expect("omni task");
        assert!(
            task_out.status.success(),
            "omni task failed:\nstdout: {}\nstderr: {}",
            String::from_utf8_lossy(&task_out.stdout),
            String::from_utf8_lossy(&task_out.stderr)
        );
        assert!(
            String::from_utf8_lossy(&task_out.stdout).contains('1'),
            "expected omni task to run under custom pyproject python:\n{}",
            String::from_utf8_lossy(&task_out.stdout)
        );
    }
}
