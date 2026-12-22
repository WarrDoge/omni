use std::ops::Add;
use std::path::{Path, PathBuf};

use fs_err as fs;
use itertools::Itertools;
use tracing::debug;
use uv_dirs::user_uv_config_dir;
use uv_fs::Simplified;
use uv_warnings::warn_user_once;

use uv_python_types::PythonRequest;

/// The file name for Python version pins.
pub static PYTHON_VERSION_FILENAME: &str = ".python-version";

/// The file name for multiple Python version declarations.
pub static PYTHON_VERSIONS_FILENAME: &str = ".python-versions";

/// The project manifest file name where omni stores `[tool.omni].python-version`.
pub static PYPROJECT_FILENAME: &str = "pyproject.toml";

/// A Python version pin source: `pyproject.toml` (`[tool.omni].python-version`),
/// `.python-version`, or `.python-versions`.
#[derive(Debug, Clone)]
pub struct PythonVersionFile {
    /// The path to the version file.
    path: PathBuf,
    /// The Python version requests declared in the file.
    versions: Vec<PythonRequest>,
}

/// Whether to prefer the `.python-version` or `.python-versions` file.
#[derive(Debug, Clone, Copy, Default)]
pub enum FilePreference {
    #[default]
    Version,
    Versions,
}

/// Whether configuration files should be discovered.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum ConfigDiscovery {
    #[default]
    Enabled,
    Disabled,
}

impl ConfigDiscovery {
    /// Determine the [`ConfigDiscovery`] setting based on the command-line arguments.
    pub fn from_args(no_config: bool) -> Self {
        if no_config {
            Self::Disabled
        } else {
            Self::Enabled
        }
    }

    /// Returns `true` if configuration discovery is enabled.
    pub const fn enabled(self) -> bool {
        matches!(self, Self::Enabled)
    }
}

#[derive(Debug, Default, Clone)]
pub struct DiscoveryOptions<'a> {
    /// The path to stop discovery at.
    stop_discovery_at: Option<&'a Path>,
    /// Ignore Python version files.
    ///
    /// Discovery will still run in order to display a log about the ignored file.
    config_discovery: ConfigDiscovery,
    /// Whether `.python-version` or `.python-versions` should be preferred.
    preference: FilePreference,
    /// Whether to ignore local version files, and only search for a global one.
    no_local: bool,
}

impl<'a> DiscoveryOptions<'a> {
    #[must_use]
    pub fn with_config_discovery(self, config_discovery: ConfigDiscovery) -> Self {
        Self {
            config_discovery,
            ..self
        }
    }

    #[must_use]
    pub fn with_preference(self, preference: FilePreference) -> Self {
        Self { preference, ..self }
    }

    #[must_use]
    pub fn with_stop_discovery_at(self, stop_discovery_at: Option<&'a Path>) -> Self {
        Self {
            stop_discovery_at,
            ..self
        }
    }

    #[must_use]
    pub fn with_no_local(self, no_local: bool) -> Self {
        Self { no_local, ..self }
    }
}

impl PythonVersionFile {
    /// Find a Python version file in the given directory or any of its parents.
    ///
    /// Prefers `[tool.omni].python-version` in `pyproject.toml`, falling back to
    /// `.python-version` / `.python-versions` in the same directory or ancestors,
    /// and finally the global `.python-version` file.
    pub async fn discover(
        working_directory: impl AsRef<Path>,
        options: &DiscoveryOptions<'_>,
    ) -> Result<Option<Self>, std::io::Error> {
        let allow_local = !options.no_local;
        let local = if allow_local {
            let local = Self::discover_nearest(&working_directory, options).await?;
            if local.is_none() {
                // Log where we searched for the file, if not found
                if let Some(stop_discovery_at) = options.stop_discovery_at {
                    if stop_discovery_at == working_directory.as_ref() {
                        debug!(
                            "No Python version file found in workspace: {}",
                            working_directory.as_ref().display()
                        );
                    } else {
                        debug!(
                            "No Python version file found between working directory `{}` and workspace root `{}`",
                            working_directory.as_ref().display(),
                            stop_discovery_at.display()
                        );
                    }
                } else {
                    debug!(
                        "No Python version file found in ancestors of working directory: {}",
                        working_directory.as_ref().display()
                    );
                }
            }
            local
        } else {
            None
        };

        let discovered = match local {
            Some(file) => Some(file),
            None => Self::discover_global(options).await?,
        };

        let Some(file) = discovered else {
            return Ok(None);
        };

        if !options.config_discovery.enabled() {
            debug!(
                "Ignoring Python version file at `{}` due to `--no-config`",
                file.path().user_display()
            );
            return Ok(None);
        }

        Ok(Some(file))
    }

    async fn discover_global(options: &DiscoveryOptions<'_>) -> Result<Option<Self>, std::io::Error> {
        let Some(user_config_dir) = user_uv_config_dir() else {
            return Ok(None);
        };
        let Some(path) = Self::find_dotfile_in_directory(&user_config_dir, options) else {
            return Ok(None);
        };
        Self::try_from_path(path).await
    }

    async fn discover_nearest(
        path: impl AsRef<Path>,
        options: &DiscoveryOptions<'_>,
    ) -> Result<Option<Self>, std::io::Error> {
        for dir in path.as_ref().ancestors().take_while(|path| {
            // Only walk up the given directory, if any.
            options
                .stop_discovery_at
                .and_then(Path::parent)
                .is_none_or(|stop_discovery_at| stop_discovery_at != *path)
        }) {
            if let Some(file) = Self::try_from_pyproject(dir.join(PYPROJECT_FILENAME)).await? {
                return Ok(Some(file));
            }
            if let Some(dotfile) = Self::find_dotfile_in_directory(dir, options) {
                if let Some(file) = Self::try_from_path(dotfile).await? {
                    return Ok(Some(file));
                }
            }
        }
        Ok(None)
    }

    fn find_dotfile_in_directory(path: &Path, options: &DiscoveryOptions<'_>) -> Option<PathBuf> {
        let version_path = path.join(PYTHON_VERSION_FILENAME);
        let versions_path = path.join(PYTHON_VERSIONS_FILENAME);

        let paths = match options.preference {
            FilePreference::Versions => [versions_path, version_path],
            FilePreference::Version => [version_path, versions_path],
        };

        paths.into_iter().find(|path| path.is_file())
    }

    /// Try to read `[tool.omni].python-version` from a `pyproject.toml` at `path`.
    ///
    /// Returns `Ok(None)` if the file does not exist or does not declare a non-empty
    /// `[tool.omni].python-version`.
    async fn try_from_pyproject(path: PathBuf) -> Result<Option<Self>, std::io::Error> {
        let content = match fs::tokio::read_to_string(&path).await {
            Ok(content) => content,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(err) => return Err(err),
        };

        let doc = match content.parse::<toml_edit::DocumentMut>() {
            Ok(doc) => doc,
            Err(err) => {
                warn_user_once!(
                    "Failed to parse `{}` while reading `[tool.omni].python-version`: {err}",
                    path.display()
                );
                return Ok(None);
            }
        };

        let Some(raw_value) = doc
            .get("tool")
            .and_then(toml_edit::Item::as_table_like)
            .and_then(|tool| tool.get("omni"))
            .and_then(toml_edit::Item::as_table_like)
            .and_then(|omni| omni.get("python-version"))
        else {
            return Ok(None);
        };

        let raw_entries: Vec<String> = match raw_value.as_value() {
            Some(toml_edit::Value::String(s)) => {
                let trimmed = s.value().trim();
                if trimmed.is_empty() {
                    return Ok(None);
                }
                vec![trimmed.to_string()]
            }
            Some(toml_edit::Value::Array(arr)) => {
                let mut entries = Vec::with_capacity(arr.len());
                for item in arr {
                    if let Some(s) = item.as_str() {
                        let trimmed = s.trim();
                        if !trimmed.is_empty() {
                            entries.push(trimmed.to_string());
                        }
                    } else {
                        warn_user_once!(
                            "Ignoring non-string entry `{item}` in `[tool.omni].python-version` in `{}`",
                            path.display()
                        );
                    }
                }
                if entries.is_empty() {
                    return Ok(None);
                }
                entries
            }
            _ => {
                warn_user_once!(
                    "Ignoring invalid `[tool.omni].python-version` in `{}`: expected a string or list of strings",
                    path.display()
                );
                return Ok(None);
            }
        };

        debug!(
            "Reading Python requests from `[tool.omni].python-version` in `{}`",
            path.display()
        );

        let versions = raw_entries
            .into_iter()
            .map(|entry| PythonRequest::parse(&entry))
            .filter(|request| {
                if let PythonRequest::ExecutableName(name) = request {
                    warn_user_once!(
                        "Ignoring unsupported Python request `{name}` in `[tool.omni].python-version` in `{}`",
                        path.display()
                    );
                    false
                } else {
                    true
                }
            })
            .collect();

        Ok(Some(Self { path, versions }))
    }

    /// Try to read a Python version file at the given path.
    ///
    /// If the file does not exist, `Ok(None)` is returned.
    async fn try_from_path(path: PathBuf) -> Result<Option<Self>, std::io::Error> {
        match fs::tokio::read_to_string(&path).await {
            Ok(content) => {
                debug!(
                    "Reading Python requests from version file at `{}`",
                    path.display()
                );
                let versions = content
                    .lines()
                    .map(str::trim)
                    .filter(|line| {
                        // Skip comments and empty lines.
                        !(line.is_empty() || line.starts_with('#'))
                    })
                    .map(PythonRequest::parse)
                    .filter(|request| {
                        if let PythonRequest::ExecutableName(name) = request {
                            warn_user_once!(
                                "Ignoring unsupported Python request `{name}` in version file: {}",
                                path.display()
                            );
                            false
                        } else {
                            true
                        }
                    })
                    .collect();
                Ok(Some(Self { path, versions }))
            }
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(err) => Err(err),
        }
    }

    /// Create a new representation of a version file at the given path.
    ///
    /// The file will not any include versions; see [`PythonVersionFile::with_versions`].
    /// The file will not be created; see [`PythonVersionFile::write`].
    pub fn new(path: PathBuf) -> Self {
        Self {
            path,
            versions: vec![],
        }
    }

    /// Create a new representation of a global Python version file.
    ///
    /// Returns [`None`] if the user configuration directory cannot be determined.
    pub fn global() -> Option<Self> {
        let path = user_uv_config_dir()?.join(PYTHON_VERSION_FILENAME);
        Some(Self::new(path))
    }

    /// Returns `true` if the version file is a global version file.
    pub fn is_global(&self) -> bool {
        user_uv_config_dir().is_some_and(|directory| {
            self.path() == directory.join(PYTHON_VERSION_FILENAME)
                || self.path() == directory.join(PYTHON_VERSIONS_FILENAME)
        })
    }

    /// Returns `true` if this version pin is stored in `pyproject.toml`.
    pub fn is_pyproject(&self) -> bool {
        self.path
            .file_name()
            .is_some_and(|name| name == PYPROJECT_FILENAME)
    }

    /// Return the first request declared in the file, if any.
    pub fn version(&self) -> Option<&PythonRequest> {
        self.versions.first()
    }

    /// Iterate of all versions declared in the file.
    pub fn versions(&self) -> impl Iterator<Item = &PythonRequest> {
        self.versions.iter()
    }

    /// Cast to a list of all versions declared in the file.
    pub fn into_versions(self) -> Vec<PythonRequest> {
        self.versions
    }

    /// Cast to the first version declared in the file, if any.
    pub fn into_version(self) -> Option<PythonRequest> {
        self.versions.into_iter().next()
    }

    /// Return the path to the version file.
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Return the file name of the version file (e.g. `pyproject.toml`, `.python-version`, or
    /// `.python-versions`).
    pub(crate) fn file_name(&self) -> &str {
        self.path.file_name().unwrap().to_str().unwrap()
    }

    /// Set the versions for the file.
    #[must_use]
    pub fn with_versions(self, versions: Vec<PythonRequest>) -> Self {
        Self {
            path: self.path,
            versions,
        }
    }

    /// Update the version file on the file system.
    ///
    /// For `pyproject.toml`, updates `[tool.omni].python-version` in place while preserving
    /// existing comments and sections.
    pub async fn write(&self) -> Result<(), std::io::Error> {
        if self.is_pyproject() {
            return self.write_pyproject().await;
        }
        debug!("Writing Python versions to `{}`", self.path.display());
        if let Some(parent) = self.path.parent() {
            fs_err::tokio::create_dir_all(parent).await?;
        }
        uv_fs::write_atomic_preserve(
            &self.path,
            self.versions
                .iter()
                .map(PythonRequest::to_canonical_string)
                .join("\n")
                .add("\n")
                .as_bytes(),
        )
        .await
    }

    /// Remove the Python version pin from disk.
    ///
    /// For `pyproject.toml`, removes only `[tool.omni].python-version` without deleting the file.
    /// For `.python-version` / `.python-versions`, deletes the file.
    pub async fn remove(&self) -> Result<(), std::io::Error> {
        if !self.is_pyproject() {
            return fs::tokio::remove_file(&self.path).await;
        }
        let content = match fs::tokio::read_to_string(&self.path).await {
            Ok(content) => content,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(()),
            Err(err) => return Err(err),
        };
        let mut doc = content.parse::<toml_edit::DocumentMut>().map_err(|err| {
            std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                format!("Failed to parse `{}`: {err}", self.path.display()),
            )
        })?;
        remove_pyproject_python_version(&mut doc);
        let output = ensure_trailing_newline(doc.to_string());
        uv_fs::write_atomic_preserve(&self.path, output.as_bytes()).await
    }

    async fn write_pyproject(&self) -> Result<(), std::io::Error> {
        debug!(
            "Writing `[tool.omni].python-version` to `{}`",
            self.path.display()
        );
        let existing = match fs::tokio::read_to_string(&self.path).await {
            Ok(content) => Some(content),
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => None,
            Err(err) => return Err(err),
        };
        let mut doc = match existing {
            Some(content) => content.parse::<toml_edit::DocumentMut>().map_err(|err| {
                std::io::Error::new(
                    std::io::ErrorKind::InvalidData,
                    format!("Failed to parse `{}`: {err}", self.path.display()),
                )
            })?,
            None => toml_edit::DocumentMut::new(),
        };

        if self.versions.is_empty() {
            remove_pyproject_python_version(&mut doc);
        } else {
            let tool_item = doc.entry("tool").or_insert_with(|| {
                let mut table = toml_edit::Table::new();
                table.set_implicit(true);
                toml_edit::Item::Table(table)
            });
            let Some(tool_table) = tool_item.as_table_like_mut() else {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::InvalidData,
                    format!("`[tool]` in `{}` is not a table", self.path.display()),
                ));
            };

            let omni_item = tool_table.entry("omni").or_insert_with(|| {
                let mut table = toml_edit::Table::new();
                table.set_implicit(false);
                toml_edit::Item::Table(table)
            });
            if let Some(table) = omni_item.as_table_mut() {
                table.set_implicit(false);
            }
            let Some(omni_table) = omni_item.as_table_like_mut() else {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::InvalidData,
                    format!("`[tool.omni]` in `{}` is not a table", self.path.display()),
                ));
            };

            let value = if self.versions.len() == 1 {
                toml_edit::value(self.versions[0].to_canonical_string().as_ref())
            } else {
                let mut array = toml_edit::Array::new();
                for version in &self.versions {
                    array.push(version.to_canonical_string().as_ref());
                }
                toml_edit::value(array)
            };
            omni_table.insert("python-version", value);
        }

        if let Some(parent) = self.path.parent() {
            fs_err::tokio::create_dir_all(parent).await?;
        }
        let output = ensure_trailing_newline(doc.to_string());
        uv_fs::write_atomic_preserve(&self.path, output.as_bytes()).await
    }
}

fn remove_pyproject_python_version(doc: &mut toml_edit::DocumentMut) {
    let mut remove_tool = false;
    if let Some(tool_table) = doc.get_mut("tool").and_then(toml_edit::Item::as_table_like_mut) {
        let mut remove_omni = false;
        if let Some(omni_item) = tool_table.get_mut("omni") {
            if let Some(omni_table) = omni_item.as_table_like_mut() {
                omni_table.remove("python-version");
                if omni_table.is_empty() {
                    remove_omni = true;
                }
            }
            // If `[tool.omni]` only contains subtables (e.g. `[tool.omni.ruff]`), hide the now-empty header.
            if !remove_omni
                && let Some(omni_table) = omni_item.as_table_mut()
                && omni_table.iter().all(|(_, item)| item.is_table_like())
            {
                omni_table.set_implicit(true);
            }
        }
        if remove_omni {
            tool_table.remove("omni");
        }
        if tool_table.is_empty() {
            remove_tool = true;
        }
    }
    if remove_tool {
        doc.remove("tool");
    }
}

fn ensure_trailing_newline(mut content: String) -> String {
    if !content.is_empty() && !content.ends_with('\n') {
        content.push('\n');
    }
    content
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn discovers_pyproject_before_dotfile_and_falls_back() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path();

        // Fallback to `.python-version` when `pyproject.toml` has no `[tool.omni].python-version`.
        fs::write(root.join("pyproject.toml"), "[project]\nname = \"demo\"\n").unwrap();
        fs::write(root.join(".python-version"), "3.11\n").unwrap();

        let opts = DiscoveryOptions::default().with_stop_discovery_at(Some(root));
        let discovered = PythonVersionFile::discover(root, &opts)
            .await
            .unwrap()
            .unwrap();
        assert!(!discovered.is_pyproject());
        assert_eq!(
            discovered
                .version()
                .map(|v| v.to_canonical_string().into_owned()),
            Some("3.11".to_string())
        );

        // `[tool.omni].python-version` takes precedence over `.python-version`.
        fs::write(
            root.join("pyproject.toml"),
            "[project]\nname = \"demo\"\n\n[tool.omni]\npython-version = \"3.12\"\n",
        )
        .unwrap();
        let discovered = PythonVersionFile::discover(root, &opts)
            .await
            .unwrap()
            .unwrap();
        assert!(discovered.is_pyproject());
        assert_eq!(
            discovered
                .version()
                .map(|v| v.to_canonical_string().into_owned()),
            Some("3.12".to_string())
        );

        // List form supports multiple versions.
        fs::write(
            root.join("pyproject.toml"),
            "[tool.omni]\npython-version = [\"3.12\", \"3.13\"]\n",
        )
        .unwrap();
        let discovered = PythonVersionFile::discover(root, &opts)
            .await
            .unwrap()
            .unwrap();
        let versions: Vec<String> = discovered
            .versions()
            .map(|v| v.to_canonical_string().into_owned())
            .collect();
        assert_eq!(versions, vec!["3.12", "3.13"]);
    }

    #[tokio::test]
    async fn write_and_remove_pyproject_preserves_other_sections() {
        let temp = tempfile::tempdir().unwrap();
        let pyproject = temp.path().join("pyproject.toml");
        fs::write(
            &pyproject,
            "# keep comment\n[project]\nname = \"demo\"\n\n[tool.omni.ruff]\nline-length = 100\n",
        )
        .unwrap();

        let pin = PythonVersionFile::new(pyproject.clone())
            .with_versions(vec![PythonRequest::parse("3.12")]);
        pin.write().await.unwrap();

        let updated = fs::read_to_string(&pyproject).unwrap();
        assert!(updated.contains("# keep comment"));
        assert!(updated.contains("line-length = 100"));
        assert!(updated.contains("python-version = \"3.12\""));

        // Removing pin must not delete pyproject.toml or `[tool.omni.ruff]`.
        pin.remove().await.unwrap();
        assert!(pyproject.is_file());
        let after_rm = fs::read_to_string(&pyproject).unwrap();
        assert!(after_rm.contains("# keep comment"));
        assert!(after_rm.contains("line-length = 100"));
        assert!(!after_rm.contains("python-version"));
    }
}
