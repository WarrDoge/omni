//! Static Rust AST test discovery powered by `ruff_python_parser`.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};
use globset::{Glob, GlobSet, GlobSetBuilder};
use ignore::WalkBuilder;
use rayon::prelude::*;
use ruff_python_ast::visitor::{Visitor, walk_expr, walk_stmt};
use ruff_python_ast::{Decorator, Expr, Stmt, StmtClassDef, StmtFunctionDef};
use ruff_python_parser::parse_module;
use ruff_source_file::LineIndex;
use serde::{Deserialize, Serialize};

use crate::config::TestConfig;
use crate::filter::FilterExpr;

/// A statically discovered Python test target.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DiscoveredTest {
    /// Canonicalized absolute path to the Python file.
    pub file: PathBuf,
    /// Project-relative path formatted with forward slashes.
    pub rel_path: String,
    /// Enclosing class name if this is a method.
    pub class_name: Option<String>,
    /// Function or method name.
    pub function_name: String,
    /// 1-based line number of the definition.
    pub line: usize,
    /// Whether the function is `async def`.
    pub is_async: bool,
    /// Whether the enclosing class inherits from `TestCase`.
    pub is_unittest: bool,
    /// Static marker names found on the function, enclosing class, or module.
    pub markers: Vec<String>,
    /// Whether `@mark.parametrize` was statically detected on this function or class.
    pub is_parametrized: bool,
    /// Whether unresolved decorators/module marks exist (deferring `-m` decisions to runtime).
    pub has_unknown_markers: bool,
    /// Specific requested parametrized node IDs (e.g. `test_x.py::test_fn[case1]`), if selected.
    pub requested_ids: Vec<String>,
}

impl DiscoveredTest {
    /// Returns the canonical pytest-style node identifier (`rel_path::[Class::]func`).
    pub fn node_id(&self) -> String {
        match &self.class_name {
            Some(class_name) => {
                format!("{}::{}::{}", self.rel_path, class_name, self.function_name)
            }
            None => format!("{}::{}", self.rel_path, self.function_name),
        }
    }
}

#[derive(Debug, Clone)]
enum FileSelection {
    All,
    Specific(Vec<String>),
}

/// Discovers Python tests across `targets` using `ruff_python_parser` in parallel.
pub fn discover_tests(
    project_root: &Path,
    targets: &[PathBuf],
    config: &TestConfig,
    keyword_filter: Option<&FilterExpr>,
    marker_filter: Option<&FilterExpr>,
) -> Result<Vec<DiscoveredTest>> {
    let canonical_root =
        fs_err::canonicalize(project_root).unwrap_or_else(|_| project_root.to_path_buf());
    let file_matcher = build_globset(&config.python_files)?;
    let class_matcher = build_globset(&config.python_classes)?;
    let func_matcher = build_globset(&config.python_functions)?;
    let ignore_dir_matcher = build_globset(&config.norecursedirs)?;

    let search_roots = resolve_search_roots(&canonical_root, targets, config);
    let explicit_cli_targets = !targets.is_empty();
    let mut candidate_files: Vec<PathBuf> = Vec::new();
    let mut selections: BTreeMap<PathBuf, FileSelection> = BTreeMap::new();

    for raw_target in search_roots {
        // Support `path/to/test_file.py::TestClass::test_fn[param]` nodeid selection.
        if let Some(raw_str) = raw_target.to_str()
            && let Some((file_part, selector)) = raw_str.split_once("::")
        {
            let file_path = normalize_existing_path(&canonical_root, Path::new(file_part))?;
            if !file_path.is_file() {
                bail!("Test file `{file_part}` in selector `{raw_str}` does not exist");
            }
            candidate_files.push(file_path.clone());
            match selections.get_mut(&file_path) {
                Some(FileSelection::All) => {}
                Some(FileSelection::Specific(list)) => list.push(selector.to_string()),
                None => {
                    selections.insert(
                        file_path,
                        FileSelection::Specific(vec![selector.to_string()]),
                    );
                }
            }
            continue;
        }

        let resolved = match normalize_existing_path(&canonical_root, &raw_target) {
            Ok(path) => path,
            Err(err) if explicit_cli_targets => return Err(err),
            Err(_) => continue,
        };

        if resolved.is_file() {
            candidate_files.push(resolved.clone());
            selections.insert(resolved, FileSelection::All);
            continue;
        }
        if !resolved.is_dir() {
            if explicit_cli_targets {
                bail!(
                    "Test target `{}` is neither a file nor a directory",
                    raw_target.display()
                );
            }
            continue;
        }

        let ignore_dirs = ignore_dir_matcher.clone();
        let walker = WalkBuilder::new(&resolved)
            .hidden(false)
            .git_ignore(true)
            .git_global(false)
            .git_exclude(false)
            .filter_entry(move |entry| {
                let is_dir = entry.file_type().is_some_and(|ft| ft.is_dir());
                if !is_dir || entry.depth() == 0 {
                    return true;
                }
                let name = entry.file_name().to_string_lossy();
                !ignore_dirs.is_match(name.as_ref())
            })
            .build();

        for entry in walker {
            let entry =
                entry.with_context(|| format!("Failed to walk `{}`", resolved.display()))?;
            if !entry.file_type().is_some_and(|ft| ft.is_file()) {
                continue;
            }
            let path = fs_err::canonicalize(entry.path()).unwrap_or_else(|_| entry.into_path());
            if path
                .file_name()
                .and_then(|name| name.to_str())
                .is_some_and(|name| file_matcher.is_match(name))
            {
                selections.insert(path.clone(), FileSelection::All);
                candidate_files.push(path);
            }
        }
    }

    candidate_files.sort();
    candidate_files.dedup();

    let per_file: Result<Vec<Vec<DiscoveredTest>>> = candidate_files
        .par_iter()
        .map(|file| parse_test_file(&canonical_root, file, &class_matcher, &func_matcher))
        .collect();

    let mut tests: Vec<DiscoveredTest> = per_file?.into_iter().flatten().collect();

    // Apply per-file exact node selectors and validate that every requested selector matched.
    let mut unmatched_selectors: Vec<String> = Vec::new();
    let mut selected_tests = Vec::with_capacity(tests.len());

    for (file, selection) in &selections {
        let FileSelection::Specific(req_selectors) = selection else {
            continue;
        };
        for selector in req_selectors {
            let (base_selector, _) = split_param_bracket(selector);
            let any_match = tests
                .iter()
                .any(|test| &test.file == file && matches_exact_selector(test, base_selector));
            if !any_match {
                unmatched_selectors.push(format!(
                    "{}::{selector}",
                    relative_posix_path(&canonical_root, file)
                ));
            }
        }
    }

    if !unmatched_selectors.is_empty() {
        bail!(
            "No tests matched requested node selector(s): {}",
            unmatched_selectors.join(", ")
        );
    }

    for mut test in tests.drain(..) {
        match selections.get(&test.file) {
            Some(FileSelection::All) | None => selected_tests.push(test),
            Some(FileSelection::Specific(req_selectors)) => {
                let mut matched = false;
                let mut requested_param_ids = Vec::new();
                for selector in req_selectors {
                    let (base_selector, param_suffix) = split_param_bracket(selector);
                    if matches_exact_selector(&test, base_selector) {
                        matched = true;
                        if let Some(suffix) = param_suffix {
                            requested_param_ids.push(format!("{}{suffix}", test.node_id()));
                        }
                    }
                }
                if matched {
                    test.requested_ids = requested_param_ids;
                    selected_tests.push(test);
                }
            }
        }
    }
    tests = selected_tests;

    tests.retain(|test| {
        if let Some(marker_expr) = marker_filter {
            let matched =
                marker_expr.evaluate(&|atom| test.markers.iter().any(|marker| marker == atom));
            // Defer to runtime if parametrized (per-param marks) or unresolved decorator aliases exist.
            if !matched && !test.is_parametrized && !test.has_unknown_markers {
                return false;
            }
        }

        if let Some(keyword_expr) = keyword_filter {
            let node_id_lower = test.node_id().to_ascii_lowercase();
            let matched =
                keyword_expr.evaluate(&|atom| node_id_lower.contains(&atom.to_ascii_lowercase()));
            if !matched && !test.is_parametrized {
                return false;
            }
        }

        true
    });

    tests.sort_by(|left, right| {
        left.rel_path
            .cmp(&right.rel_path)
            .then_with(|| left.line.cmp(&right.line))
            .then_with(|| left.function_name.cmp(&right.function_name))
    });

    Ok(tests)
}

fn split_param_bracket(selector: &str) -> (&str, Option<&str>) {
    match selector.find('[') {
        Some(idx) => (&selector[..idx], Some(&selector[idx..])),
        None => (selector, None),
    }
}

fn matches_exact_selector(test: &DiscoveredTest, base_selector: &str) -> bool {
    match &test.class_name {
        Some(class_name) => {
            base_selector == class_name
                || base_selector == format!("{class_name}::{}", test.function_name)
        }
        None => base_selector == test.function_name,
    }
}

fn parse_test_file(
    project_root: &Path,
    file: &Path,
    class_matcher: &GlobSet,
    func_matcher: &GlobSet,
) -> Result<Vec<DiscoveredTest>> {
    let source = fs_err::read_to_string(file)
        .with_context(|| format!("Failed to read test file `{}`", file.display()))?;
    let parsed = parse_module(&source)
        .with_context(|| format!("Failed to parse Python syntax in `{}`", file.display()))?;
    let line_index = LineIndex::from_source_text(&source);
    let rel_path = relative_posix_path(project_root, file);

    let mut discovered = Vec::new();
    let (module_markers, module_unknown) = extract_module_markers(&parsed.syntax().body);

    for stmt in &parsed.syntax().body {
        match stmt {
            Stmt::FunctionDef(func) => {
                if !func_matcher.is_match(func.name.as_str()) {
                    continue;
                }
                if is_fixture_decorator_list(&func.decorator_list) {
                    continue;
                }
                if function_contains_yield(&func.body) {
                    bail!(
                        "Generator test `{rel_path}::{}` is not supported; use `@fixture` or return instead of `yield`",
                        func.name
                    );
                }
                let (mut markers, is_parametrized, unknown_dec) =
                    extract_markers(&func.decorator_list);
                extend_unique(&mut markers, &module_markers);
                let line = line_index
                    .line_column(func.range.start(), &source)
                    .line
                    .get();
                discovered.push(DiscoveredTest {
                    file: file.to_path_buf(),
                    rel_path: rel_path.clone(),
                    class_name: None,
                    function_name: func.name.to_string(),
                    line,
                    is_async: func.is_async,
                    is_unittest: false,
                    markers,
                    is_parametrized,
                    has_unknown_markers: unknown_dec || module_unknown,
                    requested_ids: Vec::new(),
                });
            }
            Stmt::ClassDef(class_def) => {
                let is_unittest = is_unittest_testcase(class_def);
                let inherits_generated_testcase = is_generated_testcase_subclass(class_def);
                let matches_class = is_unittest || class_matcher.is_match(class_def.name.as_str());
                if !matches_class || (!is_unittest && class_has_init(class_def)) {
                    continue;
                }

                let (mut class_markers, class_parametrized, class_unknown) =
                    extract_markers(&class_def.decorator_list);
                extend_unique(&mut class_markers, &module_markers);

                let mut found_methods = false;
                let mut has_run_test = false;
                for body_stmt in &class_def.body {
                    let Stmt::FunctionDef(method) = body_stmt else {
                        continue;
                    };
                    if method.name.as_str() == "runTest" {
                        has_run_test = true;
                    }
                    let matches_method = if is_unittest {
                        method.name.as_str().starts_with("test")
                    } else {
                        func_matcher.is_match(method.name.as_str())
                    };
                    if !matches_method || is_fixture_decorator_list(&method.decorator_list) {
                        continue;
                    }
                    if function_contains_yield(&method.body) {
                        bail!(
                            "Generator test `{rel_path}::{}::{}` is not supported",
                            class_def.name,
                            method.name
                        );
                    }
                    found_methods = true;
                    let (mut markers, method_parametrized, method_unknown) =
                        extract_markers(&method.decorator_list);
                    extend_unique(&mut markers, &class_markers);
                    let line = line_index
                        .line_column(method.range.start(), &source)
                        .line
                        .get();
                    discovered.push(DiscoveredTest {
                        file: file.to_path_buf(),
                        rel_path: rel_path.clone(),
                        class_name: Some(class_def.name.to_string()),
                        function_name: method.name.to_string(),
                        line,
                        is_async: method.is_async,
                        is_unittest,
                        markers,
                        is_parametrized: class_parametrized || method_parametrized,
                        has_unknown_markers: class_unknown || method_unknown || module_unknown,
                        requested_ids: Vec::new(),
                    });
                }

                // Collect `RuleBasedStateMachine.TestCase` subclasses and `TestCase` subclasses
                // that expose `runTest` without `def test_*` methods.
                if is_unittest && !found_methods && (has_run_test || inherits_generated_testcase) {
                    let mut markers = class_markers;
                    if inherits_generated_testcase
                        && !markers.iter().any(|marker| marker == "hypothesis")
                    {
                        markers.push("hypothesis".to_string());
                    }
                    let line = line_index
                        .line_column(class_def.range.start(), &source)
                        .line
                        .get();
                    discovered.push(DiscoveredTest {
                        file: file.to_path_buf(),
                        rel_path: rel_path.clone(),
                        class_name: Some(class_def.name.to_string()),
                        function_name: "runTest".to_string(),
                        line,
                        is_async: false,
                        is_unittest: true,
                        markers,
                        is_parametrized: class_parametrized,
                        has_unknown_markers: true,
                        requested_ids: Vec::new(),
                    });
                }
            }
            Stmt::Assign(assign) if is_generated_testcase_expr(assign.value.as_ref()) => {
                // Collect module-level Hypothesis stateful test assignments such as
                // `TestMachine = MyStateMachine.TestCase`.
                for target in &assign.targets {
                    let Expr::Name(name) = target else {
                        continue;
                    };
                    if !class_matcher.is_match(name.id.as_str()) {
                        continue;
                    }
                    let mut markers = module_markers.clone();
                    if !markers.iter().any(|marker| marker == "hypothesis") {
                        markers.push("hypothesis".to_string());
                    }
                    let line = line_index
                        .line_column(assign.range.start(), &source)
                        .line
                        .get();
                    discovered.push(DiscoveredTest {
                        file: file.to_path_buf(),
                        rel_path: rel_path.clone(),
                        class_name: Some(name.id.to_string()),
                        function_name: "runTest".to_string(),
                        line,
                        is_async: false,
                        is_unittest: true,
                        markers,
                        is_parametrized: false,
                        has_unknown_markers: true,
                        requested_ids: Vec::new(),
                    });
                }
            }
            _ => {}
        }
    }

    Ok(discovered)
}

struct YieldFinder {
    found: bool,
}

impl<'a> Visitor<'a> for YieldFinder {
    fn visit_stmt(&mut self, stmt: &'a Stmt) {
        if self.found {
            return;
        }
        // Do not descend into nested functions or classes; only top-level yields make this a generator.
        match stmt {
            Stmt::FunctionDef(_) | Stmt::ClassDef(_) => {}
            _ => walk_stmt(self, stmt),
        }
    }

    fn visit_expr(&mut self, expr: &'a Expr) {
        if self.found {
            return;
        }
        match expr {
            Expr::Yield(_) | Expr::YieldFrom(_) => {
                self.found = true;
            }
            Expr::Lambda(_) => {}
            _ => walk_expr(self, expr),
        }
    }
}

fn function_contains_yield(body: &[Stmt]) -> bool {
    let mut finder = YieldFinder { found: false };
    for stmt in body {
        finder.visit_stmt(stmt);
        if finder.found {
            return true;
        }
    }
    false
}

fn is_fixture_decorator_list(decorators: &[Decorator]) -> bool {
    decorators.iter().any(|decorator| {
        let target = match &decorator.expression {
            Expr::Call(call) => call.func.as_ref(),
            other => other,
        };
        match target {
            Expr::Name(name) => name.id.as_str() == "fixture",
            Expr::Attribute(attr) => attr.attr.as_str() == "fixture",
            _ => false,
        }
    })
}

fn is_unittest_testcase(class_def: &StmtClassDef) -> bool {
    let Some(arguments) = &class_def.arguments else {
        return false;
    };
    arguments.args.iter().any(|base| match base {
        Expr::Name(name) => {
            name.id.as_str() == "TestCase" || name.id.as_str() == "IsolatedAsyncioTestCase"
        }
        Expr::Attribute(attr) => {
            attr.attr.as_str() == "TestCase" || attr.attr.as_str() == "IsolatedAsyncioTestCase"
        }
        _ => false,
    })
}

fn is_generated_testcase_expr(expr: &Expr) -> bool {
    let Expr::Attribute(attr) = expr else {
        return false;
    };
    if attr.attr.as_str() != "TestCase" {
        return false;
    }
    !matches!(
        attr.value.as_ref(),
        Expr::Name(base) if base.id.as_str() == "unittest"
    )
}

fn is_generated_testcase_subclass(class_def: &StmtClassDef) -> bool {
    let Some(arguments) = &class_def.arguments else {
        return false;
    };
    arguments.args.iter().any(is_generated_testcase_expr)
}

fn class_has_init(class_def: &StmtClassDef) -> bool {
    class_def.body.iter().any(|stmt| {
        matches!(stmt, Stmt::FunctionDef(StmtFunctionDef { name, .. }) if name.as_str() == "__init__")
    })
}

fn extract_markers(decorators: &[Decorator]) -> (Vec<String>, bool, bool) {
    let mut markers = Vec::new();
    let mut is_parametrized = false;
    let mut has_unknown = false;

    for decorator in decorators {
        if let Some(marker) = extract_marker_name(&decorator.expression) {
            if marker == "parametrize" {
                is_parametrized = true;
            }
            if !markers.contains(&marker) {
                markers.push(marker);
            }
        } else {
            has_unknown = true;
        }
    }

    (markers, is_parametrized, has_unknown)
}

fn extract_module_markers(body: &[Stmt]) -> (Vec<String>, bool) {
    let mut markers = Vec::new();
    let mut has_unknown = false;

    for stmt in body {
        let Stmt::Assign(assign) = stmt else {
            continue;
        };
        let is_pytestmark = assign
            .targets
            .iter()
            .any(|target| matches!(target, Expr::Name(name) if name.id.as_str() == "pytestmark"));
        if !is_pytestmark {
            continue;
        }
        match assign.value.as_ref() {
            Expr::List(list) => {
                for elt in &list.elts {
                    if let Some(name) = extract_marker_name(elt) {
                        if !markers.contains(&name) {
                            markers.push(name);
                        }
                    } else {
                        has_unknown = true;
                    }
                }
            }
            Expr::Tuple(tuple) => {
                for elt in &tuple.elts {
                    if let Some(name) = extract_marker_name(elt) {
                        if !markers.contains(&name) {
                            markers.push(name);
                        }
                    } else {
                        has_unknown = true;
                    }
                }
            }
            other => {
                if let Some(name) = extract_marker_name(other) {
                    if !markers.contains(&name) {
                        markers.push(name);
                    }
                } else {
                    has_unknown = true;
                }
            }
        }
    }
    (markers, has_unknown)
}

fn extract_marker_name(expr: &Expr) -> Option<String> {
    let target = match expr {
        Expr::Call(call) => call.func.as_ref(),
        other => other,
    };

    if let Expr::Name(name) = target
        && name.id.as_str() == "given"
    {
        return Some("hypothesis".to_string());
    }

    let Expr::Attribute(attr) = target else {
        return None;
    };

    let marker_name = attr.attr.as_str();
    if marker_name == "given" {
        return Some("hypothesis".to_string());
    }
    match attr.value.as_ref() {
        Expr::Name(base) if base.id.as_str() == "mark" => Some(marker_name.to_string()),
        Expr::Name(base) if base.id.as_str() == "unittest" => match marker_name {
            "skip" => Some("skip".to_string()),
            "skipIf" | "skipUnless" => Some("skipif".to_string()),
            "expectedFailure" => Some("xfail".to_string()),
            _ => None,
        },
        Expr::Attribute(parent) if parent.attr.as_str() == "mark" => Some(marker_name.to_string()),
        _ => None,
    }
}

fn extend_unique(target: &mut Vec<String>, extra: &[String]) {
    for item in extra {
        if !target.contains(item) {
            target.push(item.clone());
        }
    }
}

fn resolve_search_roots(
    project_root: &Path,
    targets: &[PathBuf],
    config: &TestConfig,
) -> Vec<PathBuf> {
    if !targets.is_empty() {
        return targets.to_vec();
    }
    if !config.testpaths.is_empty() {
        return config
            .testpaths
            .iter()
            .map(|path| project_root.join(path))
            .collect();
    }
    vec![project_root.to_path_buf()]
}

fn normalize_existing_path(project_root: &Path, path: &Path) -> Result<PathBuf> {
    let candidate = if path.is_absolute() {
        path.to_path_buf()
    } else {
        let cwd_candidate = std::env::current_dir()
            .map(|cwd| cwd.join(path))
            .unwrap_or_else(|_| project_root.join(path));
        if cwd_candidate.exists() {
            cwd_candidate
        } else {
            project_root.join(path)
        }
    };

    if !candidate.exists() {
        bail!("Test path `{}` does not exist", path.display());
    }

    fs_err::canonicalize(&candidate)
        .with_context(|| format!("Failed to canonicalize test path `{}`", candidate.display()))
}

fn relative_posix_path(project_root: &Path, file: &Path) -> String {
    let relative = file.strip_prefix(project_root).unwrap_or(file);
    relative.to_string_lossy().replace('\\', "/")
}

fn build_globset(patterns: &[String]) -> Result<GlobSet> {
    let mut builder = GlobSetBuilder::new();
    for pattern in patterns {
        let glob = Glob::new(pattern)
            .with_context(|| format!("Invalid glob pattern `{pattern}` in `[tool.omni.test]`"))?;
        builder.add(glob);
    }
    builder.build().context("Failed to compile globset")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn discovers_functions_classes_async_and_excludes_fixtures() {
        let temp = tempfile::tempdir().expect("tempdir");
        let tests_dir = temp.path().join("tests");
        fs_err::create_dir_all(&tests_dir).expect("mkdir");
        fs_err::write(
            tests_dir.join("test_math.py"),
            r#"
import pytest

@pytest.fixture
def test_client():
    return "client"

@pytest.mark.slow
def test_add():
    assert 1 + 1 == 2

async def test_async_op():
    assert True

class TestCalc:
    @pytest.mark.parametrize("x", [1, 2])
    def test_double(self, x):
        assert x * 2 == x + x

    def helper(self):
        return 42

class TestIgnoredWithInit:
    def __init__(self):
        pass

    def test_should_not_collect(self):
        pass
"#,
        )
        .expect("write test file");

        let config = TestConfig::default();
        let found = discover_tests(temp.path(), &[], &config, None, None).expect("discover");
        let ids: Vec<String> = found.iter().map(DiscoveredTest::node_id).collect();
        assert_eq!(
            ids,
            vec![
                "tests/test_math.py::test_add",
                "tests/test_math.py::test_async_op",
                "tests/test_math.py::TestCalc::test_double",
            ]
        );
        assert_eq!(found[0].markers, vec!["slow"]);
        assert!(found[1].is_async);
        assert!(found[2].is_parametrized);

        let slow_only = FilterExpr::parse("slow").expect("filter");
        let filtered =
            discover_tests(temp.path(), &[], &config, None, Some(&slow_only)).expect("filtered");
        assert_eq!(filtered[0].function_name, "test_add");
    }

    #[test]
    fn discovers_hypothesis_given_markers_and_stateful_testcases() {
        let temp = tempfile::tempdir().expect("tempdir");
        let tests_dir = temp.path().join("tests");
        fs_err::create_dir_all(&tests_dir).expect("mkdir");
        fs_err::write(
            tests_dir.join("test_props.py"),
            r"
import hypothesis
from hypothesis import given, strategies as st
from hypothesis.stateful import RuleBasedStateMachine

@given(st.integers())
def test_direct_given(x):
    assert x == x

@hypothesis.given(st.text())
def test_qualified_given(s):
    assert isinstance(s, str)

def test_plain():
    assert True

class CounterMachine(RuleBasedStateMachine):
    pass

TestAssigned = CounterMachine.TestCase

class TestSubclassed(CounterMachine.TestCase):
    pass
",
        )
        .expect("write test_props.py");

        let config = TestConfig::default();
        let all = discover_tests(temp.path(), &[], &config, None, None).expect("discover all");
        let all_ids: Vec<String> = all.iter().map(DiscoveredTest::node_id).collect();
        assert_eq!(
            all_ids,
            vec![
                "tests/test_props.py::test_direct_given",
                "tests/test_props.py::test_qualified_given",
                "tests/test_props.py::test_plain",
                "tests/test_props.py::TestAssigned::runTest",
                "tests/test_props.py::TestSubclassed::runTest",
            ]
        );

        let hyp_only = FilterExpr::parse("hypothesis").expect("filter");
        let filtered =
            discover_tests(temp.path(), &[], &config, None, Some(&hyp_only)).expect("filtered");
        let hyp_ids: Vec<String> = filtered.iter().map(DiscoveredTest::node_id).collect();
        assert_eq!(
            hyp_ids,
            vec![
                "tests/test_props.py::test_direct_given",
                "tests/test_props.py::test_qualified_given",
                "tests/test_props.py::TestAssigned::runTest",
                "tests/test_props.py::TestSubclassed::runTest",
            ]
        );
    }
}
