//! Pure-Rust archive builder for standalone Python executables (`shiv` / `zipapp` modes).

use std::collections::{BTreeMap, BTreeSet};
use std::io::Write;
use std::path::{Component, Path, PathBuf};
use std::process::Command;

use anyhow::{Context, Result, bail};
use globset::{Glob, GlobSet, GlobSetBuilder};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use tempfile::NamedTempFile;
use walkdir::WalkDir;
use zip::write::SimpleFileOptions;
use zip::{CompressionMethod, DateTime, ZipWriter};

use crate::config::BundleMode;

const BOOTSTRAP_PY: &str = include_str!("bootstrap.py");

/// Metadata stored at `_omni_bundle_meta.json` inside every built bundle.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BundleMetadata {
    pub name: String,
    pub version: String,
    pub mode: String,
    pub python: String,
    pub entry_point: Option<String>,
    pub script: Option<String>,
    pub content_sha256: String,
    pub file_count: usize,
}

/// Resolved specification for building a bundle.
#[derive(Debug, Clone)]
pub struct BuildSpec {
    pub project_root: PathBuf,
    pub name: String,
    pub version: String,
    pub output: PathBuf,
    pub python_shebang: String,
    pub python_executable: Option<PathBuf>,
    pub mode: BundleMode,
    pub entry_point: Option<String>,
    pub script: Option<PathBuf>,
    pub include_deps: bool,
    pub site_packages: Option<PathBuf>,
    pub extra_paths: Vec<PathBuf>,
    pub exclude: Vec<String>,
    pub compress: bool,
    pub compile_bytecode: bool,
    pub reproducible: bool,
}

/// Summary returned after successfully building a bundle.
#[derive(Debug, Clone)]
pub struct BuildResult {
    pub output: PathBuf,
    pub metadata: BundleMetadata,
    pub bundle_bytes: u64,
}

struct ArchiveEntry {
    bytes: Vec<u8>,
    executable: bool,
}

/// Validates that a bundle identifier is a safe single path component.
pub fn validate_bundle_name(name: &str) -> Result<()> {
    if name.is_empty()
        || name == "."
        || name == ".."
        || name.contains('/')
        || name.contains('\\')
        || name.contains('\0')
        || name.contains(':')
    {
        bail!("Invalid bundle name `{name}`: must be a safe single path component");
    }
    Ok(())
}

/// Validates a `module.path:callable` entry-point specification.
pub fn validate_entry_point(entry_point: &str) -> Result<()> {
    let Some((module, attr)) = entry_point.split_once(':') else {
        bail!("Invalid entry point `{entry_point}`: expected `module.path:callable`");
    };
    let valid_dotted = |segment: &str| {
        !segment.is_empty()
            && segment.split('.').all(|part| {
                !part.is_empty()
                    && part
                        .chars()
                        .all(|ch| ch.is_ascii_alphanumeric() || ch == '_')
            })
    };
    if !valid_dotted(module) || !valid_dotted(attr) {
        bail!("Invalid entry point `{entry_point}`: expected `module.path:callable`");
    }
    Ok(())
}

/// Builds a standalone executable Python bundle according to `spec`.
pub fn build_bundle(spec: &BuildSpec) -> Result<BuildResult> {
    validate_bundle_name(&spec.name)?;
    if let Some(entry_point) = &spec.entry_point {
        validate_entry_point(entry_point)?;
    }

    let exclude_set = build_globset(&spec.exclude)?;
    let mut entries: BTreeMap<String, ArchiveEntry> = BTreeMap::new();
    let mut source_paths: BTreeSet<PathBuf> = BTreeSet::new();

    let canonical_root =
        fs_err::canonicalize(&spec.project_root).unwrap_or_else(|_| spec.project_root.clone());

    // 1. Collect dependencies from site-packages first so project source overrides them.
    if spec.include_deps
        && let Some(site_packages) = &spec.site_packages
    {
        if !site_packages.is_dir() {
            bail!(
                "Configured `site-packages` path `{}` is not a directory",
                site_packages.display()
            );
        }
        collect_site_packages(site_packages, &exclude_set, &mut entries, &mut source_paths)?;
    }

    // 2. Collect project Python packages (enforcing project-root containment against symlinks).
    collect_project_sources(
        &spec.project_root,
        &canonical_root,
        &exclude_set,
        &mut entries,
        &mut source_paths,
    )?;

    // 3. Collect explicit extra paths (enforcing containment).
    for extra in &spec.extra_paths {
        let resolved = if extra.is_absolute() {
            extra.clone()
        } else {
            spec.project_root.join(extra)
        };
        if !resolved.exists() {
            bail!(
                "Configured extra path `{}` does not exist",
                resolved.display()
            );
        }
        collect_path_into(
            &resolved,
            resolved.parent().unwrap_or(&spec.project_root),
            &exclude_set,
            Some(&canonical_root),
            false,
            &mut entries,
            &mut source_paths,
        )?;
    }

    // 4. Collect explicit entry script if configured.
    let script_archive_rel = if let Some(script_path) = &spec.script {
        let resolved = if script_path.is_absolute() {
            script_path.clone()
        } else {
            spec.project_root.join(script_path)
        };
        if !resolved.is_file() {
            bail!("Entry script `{}` does not exist", resolved.display());
        }
        let filename = resolved
            .file_name()
            .and_then(|name| name.to_str())
            .context("Entry script path must have a valid UTF-8 filename")?;
        validate_bundle_name(filename)?;
        let rel_key = format!("_omni_entry_{filename}");
        if let Ok(canon) = fs_err::canonicalize(&resolved) {
            source_paths.insert(canon);
        }
        let bytes = fs_err::read(&resolved)
            .with_context(|| format!("Failed to read entry script `{}`", resolved.display()))?;
        entries.insert(
            format!("site-packages/{rel_key}"),
            ArchiveEntry {
                bytes,
                executable: false,
            },
        );
        Some(rel_key)
    } else {
        None
    };

    // Guard against overwriting any input file with the output bundle.
    if let Ok(output_canon) = fs_err::canonicalize(&spec.output)
        && source_paths.contains(&output_canon)
    {
        bail!(
            "Bundle output path `{}` aliases one of its input files",
            spec.output.display()
        );
    }

    // 5. Optional bytecode pre-compilation (isolated mode `-I` prevents cwd shadowing).
    if spec.compile_bytecode {
        compile_bytecode_entries(spec, &mut entries)?;
    }

    // 6. Compute deterministic content hash across all bundled payload entries.
    let mut hasher = Sha256::new();
    for (archive_path, entry) in &entries {
        hasher.update(archive_path.as_bytes());
        hasher.update([0u8]);
        hasher.update(&entry.bytes);
        hasher.update([0u8]);
    }
    let content_sha256 = hex_encode(&hasher.finalize());

    let metadata = BundleMetadata {
        name: spec.name.clone(),
        version: spec.version.clone(),
        mode: spec.mode.as_str().to_string(),
        python: spec.python_shebang.clone(),
        entry_point: spec.entry_point.clone(),
        script: script_archive_rel,
        content_sha256,
        file_count: entries.len(),
    };

    let output_parent = spec
        .output
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    fs_err::create_dir_all(output_parent).with_context(|| {
        format!(
            "Failed to create output directory `{}`",
            output_parent.display()
        )
    })?;

    // Write atomically to a sibling temp file so failures never clobber an existing bundle.
    let mut temp_file = NamedTempFile::new_in(output_parent).with_context(|| {
        format!(
            "Failed to create staging file in `{}`",
            output_parent.display()
        )
    })?;

    let shebang = format!("#!{}\n", spec.python_shebang.trim_start_matches("#!"));
    temp_file.write_all(shebang.as_bytes())?;

    let compression = if spec.compress {
        CompressionMethod::Deflated
    } else {
        CompressionMethod::Stored
    };
    let fixed_time =
        DateTime::from_date_and_time(1980, 1, 1, 0, 0, 0).unwrap_or_else(|_| DateTime::default());

    let base_options = make_zip_options(compression, 0o644, spec.reproducible, fixed_time);
    let dir_options = make_zip_options(
        CompressionMethod::Stored,
        0o755,
        spec.reproducible,
        fixed_time,
    );

    let mut writer = ZipWriter::new(temp_file);

    let meta_json = serde_json::to_vec_pretty(&metadata)?;
    writer.start_file("_omni_bundle_meta.json", base_options)?;
    writer.write_all(&meta_json)?;

    writer.start_file("__main__.py", base_options)?;
    writer.write_all(BOOTSTRAP_PY.as_bytes())?;

    // Emit explicit directory entries so `zipimport` discovers PEP 420 namespace packages.
    let mut dirs = BTreeSet::new();
    for archive_path in entries.keys() {
        let mut prefix = String::new();
        let parts: Vec<&str> = archive_path.split('/').collect();
        for part in &parts[..parts.len().saturating_sub(1)] {
            prefix.push_str(part);
            prefix.push('/');
            dirs.insert(prefix.clone());
        }
    }
    for dir in dirs {
        writer.add_directory(dir, dir_options)?;
    }

    for (archive_path, entry) in &entries {
        let mode = if entry.executable { 0o755 } else { 0o644 };
        let opts = make_zip_options(compression, mode, spec.reproducible, fixed_time);
        writer.start_file(archive_path, opts)?;
        writer.write_all(&entry.bytes)?;
    }

    let temp_file = writer.finish()?;
    temp_file.as_file().sync_all()?;

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs_err::set_permissions(temp_file.path(), std::fs::Permissions::from_mode(0o755))?;
    }

    temp_file.persist(&spec.output).map_err(|err| {
        anyhow::anyhow!(
            "Failed to persist bundle to `{}`: {}",
            spec.output.display(),
            err.error
        )
    })?;

    let bundle_bytes = fs_err::metadata(&spec.output)?.len();
    Ok(BuildResult {
        output: spec.output.clone(),
        metadata,
        bundle_bytes,
    })
}

fn make_zip_options(
    compression: CompressionMethod,
    unix_mode: u32,
    reproducible: bool,
    fixed_time: DateTime,
) -> SimpleFileOptions {
    let options = SimpleFileOptions::default()
        .compression_method(compression)
        .unix_permissions(unix_mode);
    if reproducible {
        options.last_modified_time(fixed_time)
    } else {
        options
    }
}

fn collect_site_packages(
    site_packages: &Path,
    exclude: &GlobSet,
    entries: &mut BTreeMap<String, ArchiveEntry>,
    source_paths: &mut BTreeSet<PathBuf>,
) -> Result<()> {
    let skip_top_level = [
        "pip",
        "setuptools",
        "wheel",
        "pkg_resources",
        "_distutils_hack",
        "__pycache__",
    ];

    for entry in fs_err::read_dir(site_packages)? {
        let entry = entry?;
        let path = entry.path();
        let Some(name) = path.file_name().and_then(|value| value.to_str()) else {
            continue;
        };

        if skip_top_level.contains(&name)
            || name.starts_with("pip-")
            || name.starts_with("setuptools-")
            || name.starts_with("wheel-")
            || name.starts_with("_editable_")
        {
            continue;
        }

        // Follow editable `.pth` files that point to a local source directory.
        if path.is_file() && has_extension(&path, "pth") {
            if let Ok(content) = fs_err::read_to_string(&path) {
                for line in content.lines() {
                    let trimmed = line.trim();
                    if trimmed.is_empty()
                        || trimmed.starts_with('#')
                        || trimmed.starts_with("import ")
                    {
                        continue;
                    }
                    let target = PathBuf::from(trimmed);
                    if target.is_dir() {
                        let target_canon =
                            fs_err::canonicalize(&target).unwrap_or_else(|_| target.clone());
                        collect_project_packages_in_dir(
                            &target,
                            &target_canon,
                            exclude,
                            entries,
                            source_paths,
                        )?;
                    }
                }
            }
            continue;
        }

        collect_path_into(
            &path,
            site_packages,
            exclude,
            None,
            false,
            entries,
            source_paths,
        )?;
    }
    Ok(())
}

fn collect_project_sources(
    project_root: &Path,
    canonical_root: &Path,
    exclude: &GlobSet,
    entries: &mut BTreeMap<String, ArchiveEntry>,
    source_paths: &mut BTreeSet<PathBuf>,
) -> Result<()> {
    let src_dir = project_root.join("src");
    if src_dir.is_dir() {
        collect_project_packages_in_dir(&src_dir, canonical_root, exclude, entries, source_paths)?;
        return Ok(());
    }
    collect_project_packages_in_dir(project_root, canonical_root, exclude, entries, source_paths)
}

fn collect_project_packages_in_dir(
    base_dir: &Path,
    canonical_root: &Path,
    exclude: &GlobSet,
    entries: &mut BTreeMap<String, ArchiveEntry>,
    source_paths: &mut BTreeSet<PathBuf>,
) -> Result<()> {
    let skip_dirs = [
        ".git",
        ".venv",
        "venv",
        "tests",
        "test",
        "docs",
        "dist",
        "build",
        "target",
        "vendor",
        "node_modules",
        ".omni_cache",
        "__pycache__",
    ];

    for entry in fs_err::read_dir(base_dir)? {
        let entry = entry?;
        let path = entry.path();
        let Some(name) = path.file_name().and_then(|value| value.to_str()) else {
            continue;
        };
        if name.starts_with('.') || skip_dirs.contains(&name) {
            continue;
        }

        if path.is_dir() && path.join("__init__.py").is_file() {
            collect_path_into(
                &path,
                base_dir,
                exclude,
                Some(canonical_root),
                false,
                entries,
                source_paths,
            )?;
        } else if path.is_dir() && dir_contains_python_module(&path) {
            // For inferred PEP 420 namespace directories (no `__init__.py`), collect only Python
            // modules so unrelated sibling files such as `.env` are never bundled accidentally.
            collect_path_into(
                &path,
                base_dir,
                exclude,
                Some(canonical_root),
                true,
                entries,
                source_paths,
            )?;
        } else if path.is_file()
            && has_extension(&path, "py")
            && name != "setup.py"
            && name != "conftest.py"
            && !name.starts_with("test_")
            && !name.ends_with("_test.py")
        {
            collect_path_into(
                &path,
                base_dir,
                exclude,
                Some(canonical_root),
                false,
                entries,
                source_paths,
            )?;
        }
    }
    Ok(())
}

fn dir_contains_python_module(dir: &Path) -> bool {
    WalkDir::new(dir)
        .follow_links(false)
        .into_iter()
        .flatten()
        .any(|entry| entry.file_type().is_file() && has_extension(entry.path(), "py"))
}

fn collect_path_into(
    path: &Path,
    strip_root: &Path,
    exclude: &GlobSet,
    containment_root: Option<&Path>,
    python_only: bool,
    entries: &mut BTreeMap<String, ArchiveEntry>,
    source_paths: &mut BTreeSet<PathBuf>,
) -> Result<()> {
    // Follow symlinks for external site-packages (uv symlink link-mode); enforce root containment
    // when collecting project sources so symlinks cannot exfiltrate files outside the project.
    let follow_links = containment_root.is_none();
    for item in WalkDir::new(path).follow_links(follow_links) {
        let item = item.with_context(|| format!("Failed to walk `{}`", path.display()))?;
        if !item.file_type().is_file() {
            continue;
        }
        let item_path = item.path();
        if python_only && !has_extension(item_path, "py") && !has_extension(item_path, "pyi") {
            continue;
        }
        let canon = fs_err::canonicalize(item_path)
            .with_context(|| format!("Failed to resolve `{}`", item_path.display()))?;
        if let Some(root) = containment_root
            && !canon.starts_with(root)
        {
            bail!(
                "Refusing to bundle `{}`: resolves outside project root `{}`",
                item_path.display(),
                root.display()
            );
        }
        let rel = item_path.strip_prefix(strip_root).unwrap_or(item_path);
        let rel_posix = validate_archive_rel_path(rel)?;
        if exclude.is_match(&rel_posix) {
            continue;
        }
        source_paths.insert(canon);
        let bytes = fs_err::read(item_path)
            .with_context(|| format!("Failed to read `{}`", item_path.display()))?;
        let executable = is_executable(item_path);
        entries.insert(
            format!("site-packages/{rel_posix}"),
            ArchiveEntry { bytes, executable },
        );
    }
    Ok(())
}

fn validate_archive_rel_path(rel: &Path) -> Result<String> {
    let mut parts = Vec::new();
    for component in rel.components() {
        match component {
            Component::Normal(part) => {
                let text = part
                    .to_str()
                    .with_context(|| format!("Non-UTF-8 path component in `{}`", rel.display()))?;
                if text.is_empty()
                    || text == "."
                    || text == ".."
                    || text.contains('/')
                    || text.contains('\\')
                    || text.contains('\0')
                {
                    bail!("Unsafe filename component `{text}` in `{}`", rel.display());
                }
                parts.push(text);
            }
            Component::CurDir => {}
            Component::ParentDir | Component::RootDir | Component::Prefix(_) => {
                bail!("Invalid relative archive path `{}`", rel.display());
            }
        }
    }
    if parts.is_empty() {
        bail!("Empty relative archive path");
    }
    Ok(parts.join("/"))
}

fn compile_bytecode_entries(
    spec: &BuildSpec,
    entries: &mut BTreeMap<String, ArchiveEntry>,
) -> Result<()> {
    let Some(python) = &spec.python_executable else {
        bail!("`--compile` requires a Python interpreter to generate `.pyc` bytecode");
    };
    let staging =
        tempfile::tempdir().context("Failed to create temp dir for bytecode compilation")?;
    let staging_site = staging.path().join("site-packages");
    fs_err::create_dir_all(&staging_site)?;

    for (archive_path, entry) in entries.iter() {
        if !has_extension(Path::new(archive_path), "py") {
            continue;
        }
        let Some(rel) = archive_path.strip_prefix("site-packages/") else {
            continue;
        };
        let safe_rel = validate_archive_rel_path(Path::new(rel))?;
        let dest = staging_site.join(&safe_rel);
        if let Some(parent) = dest.parent() {
            fs_err::create_dir_all(parent)?;
        }
        fs_err::write(&dest, &entry.bytes)?;
    }

    // Use isolated mode (`-I`) so files in the caller's cwd cannot shadow `compileall`.
    let status = Command::new(python)
        .args(["-I", "-m", "compileall", "-q", "-b"])
        .arg(&staging_site)
        .status()
        .with_context(|| format!("Failed to invoke `{}` for compileall", python.display()))?;
    if !status.success() {
        bail!("Python `compileall` exited with status {status}");
    }

    for item in WalkDir::new(&staging_site) {
        let item = item?;
        if !item.file_type().is_file() {
            continue;
        }
        let item_path = item.path();
        if item_path.extension().and_then(|ext| ext.to_str()) != Some("pyc") {
            continue;
        }
        let rel = item_path.strip_prefix(&staging_site).unwrap_or(item_path);
        let rel_posix = validate_archive_rel_path(rel)?;
        let bytes = fs_err::read(item_path)?;
        entries.insert(
            format!("site-packages/{rel_posix}"),
            ArchiveEntry {
                bytes,
                executable: false,
            },
        );
    }

    Ok(())
}

#[cfg(unix)]
fn is_executable(path: &Path) -> bool {
    use std::os::unix::fs::PermissionsExt;
    fs_err::metadata(path)
        .map(|meta| meta.permissions().mode() & 0o111 != 0)
        .unwrap_or(false)
}

#[cfg(not(unix))]
fn is_executable(_path: &Path) -> bool {
    false
}

fn build_globset(patterns: &[String]) -> Result<GlobSet> {
    let mut builder = GlobSetBuilder::new();
    for pattern in patterns {
        let glob = Glob::new(pattern)
            .with_context(|| format!("Invalid exclude glob `{pattern}` in `[tool.omni.bundle]`"))?;
        builder.add(glob);
    }
    builder.build().context("Failed to compile exclude globs")
}

fn has_extension(path: &Path, expected: &str) -> bool {
    path.extension()
        .and_then(|ext| ext.to_str())
        .is_some_and(|ext| ext.eq_ignore_ascii_case(expected))
}

fn hex_encode(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(bytes.len() * 2);
    for &byte in bytes {
        out.push(char::from(HEX[(byte >> 4) as usize]));
        out.push(char::from(HEX[(byte & 0x0f) as usize]));
    }
    out
}
