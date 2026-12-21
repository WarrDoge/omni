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
/// explicit override -> `<project_root>/.venv` -> `VIRTUAL_ENV` -> `python3` / `python` on `PATH`.
pub fn find_python(project_root: &Path, explicit: Option<&Path>) -> Option<PathBuf> {
    if let Some(path) = explicit {
        if path.is_dir() {
            return venv_python(path);
        }
        return Some(path.to_path_buf());
    }

    if let Some(venv) = find_venv(project_root)
        && let Some(python) = venv_python(&venv)
    {
        return Some(python);
    }

    find_executable_on_path("python3").or_else(|| find_executable_on_path("python"))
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
}
