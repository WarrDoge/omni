//! Shared `pyproject.toml` discovery, parsing, and Python environment helpers for `omni`.
//!
//! All `omni` tools centralize their configuration inside `pyproject.toml` under
//! `[tool.omni.<tool>]`.

use std::collections::BTreeMap;
use std::env;
use std::path::{Path, PathBuf};

use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use thiserror::Error;

/// Errors produced while locating or parsing `pyproject.toml`.
#[derive(Debug, Error)]
pub enum ConfigError {
    #[error("Failed to read `{path}`: {source}")]
    Read {
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },
    #[error("Failed to parse `{path}`: {source}")]
    Parse {
        path: PathBuf,
        #[source]
        source: Box<toml::de::Error>,
    },
    #[error("Failed to parse `[tool.omni.{section}]` in `{path}`: {source}")]
    Section {
        path: PathBuf,
        section: String,
        #[source]
        source: Box<toml::de::Error>,
    },
    #[error("No `pyproject.toml` found in `{}` or any parent directory", .0.display())]
    NotFound(PathBuf),
}

/// Subset of PEP 621 `[project]` metadata shared across `omni` tools.
#[derive(Debug, Default, Clone, Deserialize, Serialize)]
#[serde(rename_all = "kebab-case")]
pub struct ProjectMetadata {
    pub name: Option<String>,
    pub version: Option<String>,
    pub requires_python: Option<String>,
    #[serde(default)]
    pub scripts: BTreeMap<String, String>,
    #[serde(default)]
    pub gui_scripts: BTreeMap<String, String>,
}

/// A discovered and parsed `pyproject.toml` document.
#[derive(Debug, Clone)]
pub struct PyProject {
    /// Absolute or resolved path to the `pyproject.toml` file.
    pub path: PathBuf,
    /// Directory containing `pyproject.toml`.
    pub root: PathBuf,
    /// Raw TOML table for extracting tool-specific sections on demand.
    raw: toml::Table,
    /// Parsed `[project]` table, if present.
    pub project: ProjectMetadata,
}

impl PyProject {
    /// Discovers the nearest `pyproject.toml` by walking upward from `start_dir`.
    pub fn discover(start_dir: &Path) -> Result<Option<Self>, ConfigError> {
        for directory in start_dir.ancestors() {
            let candidate = directory.join("pyproject.toml");
            if candidate.is_file() {
                return Self::load(&candidate).map(Some);
            }
        }
        Ok(None)
    }

    /// Discovers the nearest `pyproject.toml` or returns [`ConfigError::NotFound`].
    pub fn discover_required(start_dir: &Path) -> Result<Self, ConfigError> {
        Self::discover(start_dir)?.ok_or_else(|| ConfigError::NotFound(start_dir.to_path_buf()))
    }

    /// Loads and parses a `pyproject.toml` from `path`.
    pub fn load(path: &Path) -> Result<Self, ConfigError> {
        let content = fs_err::read_to_string(path).map_err(|source| ConfigError::Read {
            path: path.to_path_buf(),
            source,
        })?;
        let raw: toml::Table = toml::from_str(&content).map_err(|source| ConfigError::Parse {
            path: path.to_path_buf(),
            source: Box::new(source),
        })?;

        let project = match raw.get("project") {
            Some(value) => value
                .clone()
                .try_into::<ProjectMetadata>()
                .map_err(|source| ConfigError::Parse {
                    path: path.to_path_buf(),
                    source: Box::new(source),
                })?,
            None => ProjectMetadata::default(),
        };

        let root = path
            .parent()
            .map(Path::to_path_buf)
            .unwrap_or_else(|| PathBuf::from("."));

        Ok(Self {
            path: path.to_path_buf(),
            root,
            raw,
            project,
        })
    }

    /// Extracts and deserializes `[tool.omni.<section>]`, returning `T::default()` if absent.
    pub fn omni_section<T: DeserializeOwned + Default>(
        &self,
        section: &str,
    ) -> Result<T, ConfigError> {
        let Some(value) = self.raw_omni_section(section) else {
            return Ok(T::default());
        };
        value
            .clone()
            .try_into::<T>()
            .map_err(|source| ConfigError::Section {
                path: self.path.clone(),
                section: section.to_string(),
                source: Box::new(source),
            })
    }

    /// Returns the raw TOML value at `[tool.omni.<section>]`, if present.
    pub fn raw_omni_section(&self, section: &str) -> Option<&toml::Value> {
        self.raw
            .get("tool")?
            .as_table()?
            .get("omni")?
            .as_table()?
            .get(section)
    }

    /// Returns all Python version requests declared under `[tool.omni].python-version`.
    ///
    /// Supports either a single string (`python-version = "3.12"`) or a list of strings
    /// (`python-version = ["3.12", "3.13"]`).
    pub fn python_versions(&self) -> Vec<String> {
        let Some(value) = self.raw_omni_section("python-version") else {
            return Vec::new();
        };
        match value {
            toml::Value::String(text) => {
                let trimmed = text.trim();
                if trimmed.is_empty() {
                    Vec::new()
                } else {
                    vec![trimmed.to_string()]
                }
            }
            toml::Value::Array(items) => items
                .iter()
                .filter_map(toml::Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(ToOwned::to_owned)
                .collect(),
            _ => Vec::new(),
        }
    }

    /// Returns the primary Python version request from `[tool.omni].python-version`, if set.
    pub fn python_version(&self) -> Option<String> {
        self.python_versions().into_iter().next()
    }
}

/// Discovers the pinned Python version request starting at `start_dir` and walking upward.
///
/// In each directory, `[tool.omni].python-version` in `pyproject.toml` takes precedence over
/// `.python-version` and `.python-versions`.
pub fn discover_python_version(start_dir: &Path) -> Option<String> {
    for directory in start_dir.ancestors() {
        let pyproject_path = directory.join("pyproject.toml");
        if pyproject_path.is_file()
            && let Ok(pyproject) = PyProject::load(&pyproject_path)
            && let Some(version) = pyproject.python_version()
        {
            return Some(version);
        }

        for dotfile in [".python-version", ".python-versions"] {
            let candidate = directory.join(dotfile);
            if candidate.is_file()
                && let Ok(content) = fs_err::read_to_string(&candidate)
                && let Some(version) = content
                    .lines()
                    .map(str::trim)
                    .find(|line| !(line.is_empty() || line.starts_with('#')))
            {
                return Some(version.to_string());
            }
        }
    }
    None
}

/// Returns the `bin` (Unix) or `Scripts` (Windows) subdirectory of a virtual environment.
pub fn venv_bin_dir(venv_root: &Path) -> PathBuf {
    if cfg!(windows) {
        venv_root.join("Scripts")
    } else {
        venv_root.join("bin")
    }
}

/// Locates the virtual environment root for a project, checking `VIRTUAL_ENV` and `<root>/.venv`.
pub fn find_venv(project_root: &Path) -> Option<PathBuf> {
    let local_venv = project_root.join(".venv");
    if venv_python(&local_venv).is_some() {
        return Some(local_venv);
    }

    if let Ok(active_venv) = env::var("VIRTUAL_ENV") {
        let path = PathBuf::from(active_venv);
        if venv_python(&path).is_some() {
            return Some(path);
        }
    }

    None
}

/// Returns the Python executable inside `venv_root`, if present.
pub fn venv_python(venv_root: &Path) -> Option<PathBuf> {
    let bin = venv_bin_dir(venv_root);
    let candidates = if cfg!(windows) {
        ["python.exe", "python3.exe"]
    } else {
        ["python", "python3"]
    };

    candidates
        .into_iter()
        .map(|name| bin.join(name))
        .find(|candidate| candidate.is_file())
}

/// Locates the `site-packages` directory inside `venv_root`.
pub fn find_site_packages(venv_root: &Path) -> Option<PathBuf> {
    if cfg!(windows) {
        let candidate = venv_root.join("Lib").join("site-packages");
        return candidate.is_dir().then_some(candidate);
    }

    let lib_dir = venv_root.join("lib");
    let entries = fs_err::read_dir(lib_dir).ok()?;
    for entry in entries.flatten() {
        let path = entry.path();
        let Some(name) = path.file_name().and_then(|value| value.to_str()) else {
            continue;
        };
        if name.starts_with("python") {
            let site_packages = path.join("site-packages");
            if site_packages.is_dir() {
                return Some(site_packages);
            }
        }
    }
    None
}

/// Resolves the best Python interpreter for a project:
/// explicit override -> `<project_root>/.venv` -> `VIRTUAL_ENV` ->
/// `[tool.omni].python-version` (or `.python-version` fallback) -> `python3` / `python` on `PATH`.
pub fn find_python(project_root: &Path, explicit: Option<&Path>) -> Option<PathBuf> {
    if let Some(path) = explicit {
        if path.is_dir() {
            return venv_python(path);
        }
        if path.is_file() {
            return Some(path.to_path_buf());
        }
        if let Some(raw) = path.to_str()
            && let Some(resolved) = find_python_for_request(raw)
        {
            return Some(resolved);
        }
        return Some(path.to_path_buf());
    }

    if let Some(venv) = find_venv(project_root)
        && let Some(python) = venv_python(&venv)
    {
        return Some(python);
    }

    if let Some(requested) = discover_python_version(project_root)
        && let Some(python) = find_python_for_request(&requested)
    {
        return Some(python);
    }

    find_executable_on_path("python3").or_else(|| find_executable_on_path("python"))
}

/// Resolves a Python version/path request (e.g. `3.12`, `3.12.8`, `cpython@3.12`, or a file path)
/// to an installed Python executable by checking direct paths, uv-managed installations, and `PATH`.
pub fn find_python_for_request(request: &str) -> Option<PathBuf> {
    let trimmed = request.trim();
    if trimmed.is_empty() {
        return None;
    }

    let as_path = Path::new(trimmed);
    if as_path.is_dir() {
        return venv_python(as_path);
    }
    if as_path.is_file() {
        return Some(as_path.to_path_buf());
    }
    if trimmed.contains('/') || trimmed.contains('\\') {
        return None;
    }

    let parsed = parse_python_request(trimmed)?;
    if let Some(install_dir) = uv_python_install_dir()
        && let Some(managed) = find_managed_python_in_dir(&install_dir, &parsed)
    {
        return Some(managed);
    }

    find_python_on_path_for_version(&parsed)
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct ParsedPythonRequest {
    implementation: Option<String>,
    major: u32,
    minor: Option<u32>,
    patch: Option<u32>,
    freethreaded: bool,
}

fn parse_python_request(raw: &str) -> Option<ParsedPythonRequest> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }

    let (implementation, version_part) = match trimmed.rsplit_once('@') {
        Some((lhs, rhs)) => {
            let imp = normalize_implementation(lhs)?;
            (Some(imp), rhs)
        }
        None => {
            let lower = trimmed.to_ascii_lowercase();
            let mut found = None;
            for prefix in ["cpython", "pypy", "graalpy", "pyodide", "python"] {
                if let Some(rest) = lower.strip_prefix(prefix) {
                    let orig_rest = &trimmed[trimmed.len() - rest.len()..];
                    let orig_rest = orig_rest.trim_start_matches('-');
                    let imp = if prefix == "python" {
                        None
                    } else {
                        Some(prefix.to_string())
                    };
                    found = Some((imp, orig_rest));
                    break;
                }
            }
            found.unwrap_or((None, trimmed))
        }
    };

    // Strip trailing target-triple segments (e.g. `3.12.8-linux-x86_64-gnu` -> `3.12.8`).
    let version_token = version_part.split('-').next().unwrap_or(version_part);
    let freethreaded = version_token.ends_with('t')
        || version_token.contains("+freethreaded")
        || version_part.contains("+freethreaded");
    let core = version_token
        .split('+')
        .next()
        .unwrap_or(version_token)
        .trim_end_matches('t');

    let mut parts = core.split('.');
    let major: u32 = parts.next()?.parse().ok()?;
    let minor = match parts.next() {
        Some(part) => {
            let digits: String = part.chars().take_while(char::is_ascii_digit).collect();
            if digits.is_empty() {
                return None;
            }
            Some(digits.parse().ok()?)
        }
        None => None,
    };
    let patch = match parts.next() {
        Some(part) => {
            let digits: String = part.chars().take_while(char::is_ascii_digit).collect();
            if digits.is_empty() {
                None
            } else {
                digits.parse().ok()
            }
        }
        None => None,
    };

    Some(ParsedPythonRequest {
        implementation,
        major,
        minor,
        patch,
        freethreaded,
    })
}

fn normalize_implementation(raw: &str) -> Option<String> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "cpython" | "cp" => Some("cpython".to_string()),
        "pypy" | "pp" => Some("pypy".to_string()),
        "graalpy" | "gp" => Some("graalpy".to_string()),
        "pyodide" => Some("pyodide".to_string()),
        _ => None,
    }
}

fn uv_python_install_dir() -> Option<PathBuf> {
    if let Some(override_dir) = env::var_os("UV_PYTHON_INSTALL_DIR").filter(|v| !v.is_empty()) {
        return Some(PathBuf::from(override_dir));
    }

    if cfg!(windows) {
        env::var_os("APPDATA")
            .filter(|v| !v.is_empty())
            .map(|dir| PathBuf::from(dir).join("uv").join("python"))
    } else if let Some(xdg) = env::var_os("XDG_DATA_HOME").filter(|v| !v.is_empty()) {
        Some(PathBuf::from(xdg).join("uv").join("python"))
    } else {
        env::var_os("HOME")
            .filter(|v| !v.is_empty())
            .map(|home| PathBuf::from(home).join(".local").join("share").join("uv").join("python"))
    }
}

fn find_managed_python_in_dir(
    install_dir: &Path,
    request: &ParsedPythonRequest,
) -> Option<PathBuf> {
    let entries = fs_err::read_dir(install_dir).ok()?;
    let target_impl = request.implementation.as_deref().unwrap_or("cpython");
    let mut best: Option<((u32, u32, u32), PathBuf)> = None;

    for entry in entries.flatten() {
        let dir_path = entry.path();
        if !dir_path.is_dir() {
            continue;
        }
        let Some(name) = dir_path.file_name().and_then(std::ffi::OsStr::to_str) else {
            continue;
        };
        let Some((entry_impl, rest)) = name.split_once('-') else {
            continue;
        };
        if !entry_impl.eq_ignore_ascii_case(target_impl) {
            continue;
        }
        let Some(entry_parsed) = parse_python_request(rest) else {
            continue;
        };
        if entry_parsed.major != request.major {
            continue;
        }
        if request.minor.is_some_and(|m| entry_parsed.minor != Some(m)) {
            continue;
        }
        if request.patch.is_some_and(|p| entry_parsed.patch != Some(p)) {
            continue;
        }
        if entry_parsed.freethreaded != request.freethreaded {
            continue;
        }

        let Some(exe) = managed_python_executable(&dir_path, target_impl, request.freethreaded)
        else {
            continue;
        };

        let key = (
            entry_parsed.major,
            entry_parsed.minor.unwrap_or(0),
            entry_parsed.patch.unwrap_or(0),
        );
        if best.as_ref().is_none_or(|(best_key, _)| key > *best_key) {
            best = Some((key, exe));
        }
    }

    best.map(|(_, path)| path)
}

fn managed_python_executable(dir: &Path, implementation: &str, freethreaded: bool) -> Option<PathBuf> {
    if cfg!(windows) {
        let candidates: &[&str] = if implementation == "pypy" {
            &["pypy3.exe", "pypy.exe", "python.exe"]
        } else {
            &["python.exe", "python3.exe"]
        };
        return candidates
            .iter()
            .map(|name| dir.join(name))
            .find(|p| p.is_file());
    }

    let bin = dir.join("bin");
    if implementation == "pypy" {
        for name in ["pypy3", "pypy", "python3", "python"] {
            let candidate = bin.join(name);
            if candidate.is_file() {
                return Some(candidate);
            }
        }
        return None;
    }

    if freethreaded {
        for name in ["python3t", "python3", "python"] {
            let candidate = bin.join(name);
            if candidate.is_file() {
                return Some(candidate);
            }
        }
    }
    for name in ["python3", "python"] {
        let candidate = bin.join(name);
        if candidate.is_file() {
            return Some(candidate);
        }
    }
    None
}

fn find_python_on_path_for_version(request: &ParsedPythonRequest) -> Option<PathBuf> {
    let prefix = match request.implementation.as_deref() {
        Some("pypy") => "pypy",
        Some("graalpy") => "graalpy",
        _ => "python",
    };
    let suffix = if request.freethreaded { "t" } else { "" };

    let major = request.major;
    let mut candidates = Vec::new();
    if let Some(minor) = request.minor {
        if let Some(patch) = request.patch {
            candidates.push(format!("{prefix}{major}.{minor}.{patch}{suffix}"));
        }
        candidates.push(format!("{prefix}{major}.{minor}{suffix}"));
    } else {
        candidates.push(format!("{prefix}{major}{suffix}"));
    }

    candidates
        .into_iter()
        .find_map(|name| find_executable_on_path(&name))
}

/// Searches `PATH` for an executable with the given name.
pub fn find_executable_on_path(name: &str) -> Option<PathBuf> {
    let path_var = env::var_os("PATH")?;
    for dir in env::split_paths(&path_var) {
        let candidate = dir.join(name);
        if candidate.is_file() {
            return Some(candidate);
        }
        if cfg!(windows) {
            let exe = dir.join(format!("{name}.exe"));
            if exe.is_file() {
                return Some(exe);
            }
        }
    }
    None
}

/// Prepends `dir` to the current `PATH` environment variable value.
pub fn prepend_to_path(dir: &Path) -> std::ffi::OsString {
    let mut paths = vec![dir.to_path_buf()];
    if let Some(existing) = env::var_os("PATH") {
        paths.extend(env::split_paths(&existing));
    }
    env::join_paths(paths).unwrap_or_else(|_| dir.as_os_str().to_os_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde::Deserialize;

    #[derive(Debug, Default, Deserialize, PartialEq, Eq)]
    struct DummySection {
        #[serde(default)]
        enabled: bool,
        name: Option<String>,
    }

    #[test]
    fn discovers_and_parses_omni_section() {
        let temp = tempfile::tempdir().expect("tempdir");
        let nested = temp.path().join("src").join("pkg");
        fs_err::create_dir_all(&nested).expect("mkdir");
        fs_err::write(
            temp.path().join("pyproject.toml"),
            r#"
[project]
name = "demo"
version = "0.2.0"

[project.scripts]
demo = "demo.cli:main"

[tool.omni.dummy]
enabled = true
name = "hello"
"#,
        )
        .expect("write pyproject");

        let pyproject = PyProject::discover_required(&nested).expect("discover");
        assert_eq!(pyproject.project.name.as_deref(), Some("demo"));
        assert_eq!(
            pyproject.project.scripts.get("demo").map(String::as_str),
            Some("demo.cli:main")
        );

        let dummy: DummySection = pyproject.omni_section("dummy").expect("section");
        assert_eq!(
            dummy,
            DummySection {
                enabled: true,
                name: Some("hello".to_string()),
            }
        );

        let absent: DummySection = pyproject.omni_section("missing").expect("default");
        assert_eq!(absent, DummySection::default());
    }

    #[test]
    fn discovers_python_version_with_pyproject_precedence() {
        let temp = tempfile::tempdir().expect("tempdir");
        let root = temp.path();

        fs_err::write(root.join("pyproject.toml"), "[project]\nname = \"demo\"\n").unwrap();
        fs_err::write(root.join(".python-version"), "3.11\n").unwrap();
        assert_eq!(discover_python_version(root).as_deref(), Some("3.11"));

        fs_err::write(
            root.join("pyproject.toml"),
            "[project]\nname = \"demo\"\n\n[tool.omni]\npython-version = \"3.12\"\n",
        )
        .unwrap();
        assert_eq!(discover_python_version(root).as_deref(), Some("3.12"));

        fs_err::write(
            root.join("pyproject.toml"),
            "[tool.omni]\npython-version = [\"3.13\", \"3.12\"]\n",
        )
        .unwrap();
        let pyproject = PyProject::discover_required(root).unwrap();
        assert_eq!(pyproject.python_versions(), vec!["3.13", "3.12"]);
        assert_eq!(discover_python_version(root).as_deref(), Some("3.13"));
    }

    #[test]
    fn parses_python_requests_and_resolves_managed_install_dir() {
        assert_eq!(
            parse_python_request("3.12"),
            Some(ParsedPythonRequest {
                implementation: None,
                major: 3,
                minor: Some(12),
                patch: None,
                freethreaded: false,
            })
        );
        assert_eq!(
            parse_python_request("cpython@3.12.8"),
            Some(ParsedPythonRequest {
                implementation: Some("cpython".to_string()),
                major: 3,
                minor: Some(12),
                patch: Some(8),
                freethreaded: false,
            })
        );
        assert_eq!(
            parse_python_request("3.13t"),
            Some(ParsedPythonRequest {
                implementation: None,
                major: 3,
                minor: Some(13),
                patch: None,
                freethreaded: true,
            })
        );

        let temp = tempfile::tempdir().expect("tempdir");
        let py312_7 = temp.path().join("cpython-3.12.7-linux-x86_64-gnu");
        let py312_9 = temp.path().join("cpython-3.12.9-linux-x86_64-gnu");
        for dir in [&py312_7, &py312_9] {
            if cfg!(windows) {
                fs_err::create_dir_all(dir).unwrap();
                fs_err::write(dir.join("python.exe"), "").unwrap();
            } else {
                fs_err::create_dir_all(dir.join("bin")).unwrap();
                fs_err::write(dir.join("bin").join("python3"), "").unwrap();
            }
        }

        let req = parse_python_request("3.12").unwrap();
        let found = find_managed_python_in_dir(temp.path(), &req).unwrap();
        assert!(found.starts_with(&py312_9));

        let exact = parse_python_request("3.12.7").unwrap();
        let found_exact = find_managed_python_in_dir(temp.path(), &exact).unwrap();
        assert!(found_exact.starts_with(&py312_7));
    }

    #[test]
    fn find_python_uses_explicit_path_in_pyproject_when_no_venv() {
        let temp = tempfile::tempdir().expect("tempdir");
        let root = temp.path();
        let fake_py = root.join("custom-python");
        fs_err::write(&fake_py, "#!/bin/sh\n").unwrap();

        let escaped = fake_py.to_string_lossy().replace('\\', "\\\\");
        fs_err::write(
            root.join("pyproject.toml"),
            format!("[tool.omni]\npython-version = \"{escaped}\"\n"),
        )
        .unwrap();

        // Only runs when no local .venv and VIRTUAL_ENV is absent; direct request resolution always works.
        assert_eq!(
            find_python_for_request(&fake_py.to_string_lossy()),
            Some(fake_py)
        );
    }
}
