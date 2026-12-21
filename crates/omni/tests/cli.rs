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
