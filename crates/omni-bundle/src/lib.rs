//! Rust-based single-file Python executable bundler (`omni bundle`), replacing `shiv` / `pex`
//! and configured exclusively via `[tool.omni.bundle]` in `pyproject.toml`.

pub mod builder;
pub mod config;
pub mod inspect;

use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::process::ExitCode;

use anyhow::{Context, Result, bail};
use clap::{Parser, Subcommand};
use omni_config::{PyProject, find_python, find_site_packages, find_venv};
use owo_colors::OwoColorize;

use crate::builder::{BuildSpec, build_bundle};
use crate::config::{BundleConfig, BundleMode};
use crate::inspect::{inspect_bundle, print_inspection};

/// Command-line arguments for `omni bundle`.
#[derive(Debug, Parser)]
#[command(
    name = "omni bundle",
    about = "Bundle a Python application into a single executable (configured via [tool.omni.bundle] in pyproject.toml)."
)]
pub struct BundleArgs {
    #[command(subcommand)]
    pub command: Option<BundleSubcommand>,

    /// Entry point in `module:callable` form.
    #[arg(short = 'e', long = "entry-point", value_name = "MODULE:ATTR")]
    pub entry_point: Option<String>,

    /// Console script name from `[project.scripts]` in `pyproject.toml`.
    #[arg(short = 'c', long = "console-script", value_name = "NAME")]
    pub console_script: Option<String>,

    /// Standalone Python script to run as `__main__`.
    #[arg(short = 's', long = "script", value_name = "PATH")]
    pub script: Option<PathBuf>,

    /// Output path for the built bundle executable.
    #[arg(short = 'o', long = "output", value_name = "PATH")]
    pub output: Option<PathBuf>,

    /// Shebang Python interpreter (e.g. `/usr/bin/env python3`).
    #[arg(short = 'p', long = "python", value_name = "SHEBANG")]
    pub python: Option<String>,

    /// Runtime loading mode (`shiv` extracts to a content-hashed cache; `zipapp` uses zipimport).
    #[arg(long = "mode", value_enum)]
    pub mode: Option<BundleMode>,

    /// Explicit `site-packages` directory to bundle instead of auto-discovering `.venv`.
    #[arg(long = "site-packages", value_name = "DIR")]
    pub site_packages: Option<PathBuf>,

    /// Skip bundling third-party dependencies from `site-packages`.
    #[arg(long = "no-deps")]
    pub no_deps: bool,

    /// Store files uncompressed inside the archive.
    #[arg(long = "no-compress")]
    pub no_compress: bool,

    /// Pre-compile `.pyc` bytecode into the bundle.
    #[arg(long = "compile")]
    pub compile: bool,

    /// Disable deterministic timestamps for reproducible output.
    #[arg(long = "no-reproducible")]
    pub no_reproducible: bool,

    /// Additional files or directories to include in the bundle.
    #[arg(long = "add-path", value_name = "PATH")]
    pub extra_paths: Vec<PathBuf>,

    /// Additional exclusion glob patterns.
    #[arg(long = "exclude", value_name = "GLOB")]
    pub exclude: Vec<String>,
}

/// Subcommands for `omni bundle`.
#[derive(Debug, Subcommand)]
pub enum BundleSubcommand {
    /// Inspect metadata and contents of an existing bundle archive.
    Inspect {
        /// Path to the `.pyz` bundle to inspect.
        bundle: PathBuf,
        /// Emit inspection output as JSON.
        #[arg(long)]
        json: bool,
    },
}

/// Executes `omni bundle`.
pub fn run(args: BundleArgs) -> Result<ExitCode> {
    if let Some(BundleSubcommand::Inspect { bundle, json }) = args.command {
        let inspection = inspect_bundle(&bundle)?;
        print_inspection(&inspection, json)?;
        return Ok(ExitCode::SUCCESS);
    }

    let cwd = std::env::current_dir().context("Failed to determine current directory")?;
    let pyproject = PyProject::discover(&cwd)?;

    let (project_root, config, project_name, project_version, project_scripts) = match pyproject {
        Some(project) => {
            let section: BundleConfig = project.omni_section("bundle")?;
            let name = project
                .project
                .name
                .clone()
                .unwrap_or_else(|| dir_basename(&project.root));
            let version = project
                .project
                .version
                .clone()
                .unwrap_or_else(|| "0.0.0".to_string());
            (
                project.root,
                section,
                name,
                version,
                project.project.scripts,
            )
        }
        None => (
            cwd.clone(),
            BundleConfig::default(),
            dir_basename(&cwd),
            "0.0.0".to_string(),
            std::collections::BTreeMap::new(),
        ),
    };

    let console_script = args.console_script.or(config.console_script);
    let entry_point = if let Some(ep) = args.entry_point {
        Some(ep)
    } else if let Some(script_name) = &console_script {
        let resolved = project_scripts.get(script_name).with_context(|| {
            format!("Console script `{script_name}` not found under `[project.scripts]` in `pyproject.toml`")
        })?;
        Some(resolved.clone())
    } else {
        config.entry_point
    };

    let script = args.script.or_else(|| config.script.map(PathBuf::from));
    if entry_point.is_some() && script.is_some() {
        bail!("Specify only one of `--entry-point`/`--console-script` or `--script`");
    }

    builder::validate_bundle_name(&project_name)?;
    if let Some(ep) = &entry_point {
        builder::validate_entry_point(ep)?;
    }

    let output = args.output.unwrap_or_else(|| {
        if let Some(configured) = config.output {
            project_root.join(configured)
        } else {
            project_root
                .join("dist")
                .join(format!("{project_name}.pyz"))
        }
    });

    let include_deps = config.include_deps && !args.no_deps;
    let site_packages = if let Some(explicit) = args.site_packages {
        Some(explicit)
    } else if include_deps {
        find_venv(&project_root).and_then(|venv| find_site_packages(&venv))
    } else {
        None
    };

    let mut extra_paths: Vec<PathBuf> = config.extra_paths.into_iter().map(PathBuf::from).collect();
    extra_paths.extend(args.extra_paths);

    let mut exclude = config.exclude;
    exclude.extend(args.exclude);

    let spec = BuildSpec {
        project_root: project_root.clone(),
        name: project_name,
        version: project_version,
        output,
        python_shebang: args.python.unwrap_or(config.python),
        python_executable: find_python(&project_root, None),
        mode: args.mode.unwrap_or(config.mode),
        entry_point,
        script,
        include_deps,
        site_packages,
        extra_paths,
        exclude,
        compress: config.compress && !args.no_compress,
        compile_bytecode: config.compile_bytecode || args.compile,
        reproducible: config.reproducible && !args.no_reproducible,
    };

    let result = build_bundle(&spec)?;
    let mut stdout = io::stdout().lock();
    writeln!(
        stdout,
        "{} {} ({} files, {} bytes, mode={}, sha256={})",
        "Built".green().bold(),
        result.output.display(),
        result.metadata.file_count,
        result.bundle_bytes,
        result.metadata.mode,
        &result.metadata.content_sha256[..12],
    )?;

    Ok(ExitCode::SUCCESS)
}

fn dir_basename(path: &Path) -> String {
    path.file_name()
        .and_then(|name| name.to_str())
        .unwrap_or("app")
        .to_string()
}

#[cfg(test)]
mod tests {
    use std::process::Command;

    use super::*;

    #[test]
    fn builds_executes_inspects_and_reproduces_shiv_and_zipapp_bundles() {
        let Some(python) = find_python(Path::new("."), None) else {
            return;
        };

        let temp = tempfile::tempdir().expect("tempdir");
        let pkg_dir = temp.path().join("src").join("greeter");
        fs_err::create_dir_all(&pkg_dir).expect("mkdir");
        fs_err::write(
            pkg_dir.join("__init__.py"),
            "def main():\n    import sys\n    name = sys.argv[1] if len(sys.argv) > 1 else 'world'\n    print(f'hello {name}')\n    return 0\n",
        )
        .expect("write pkg");

        let out_shiv_1 = temp.path().join("dist").join("greeter-1.pyz");
        let out_shiv_2 = temp.path().join("dist").join("greeter-2.pyz");
        let out_zipapp = temp.path().join("dist").join("greeter-zipapp.pyz");

        let make_spec = |output: PathBuf, mode: BundleMode| BuildSpec {
            project_root: temp.path().to_path_buf(),
            name: "greeter".to_string(),
            version: "1.0.0".to_string(),
            output,
            python_shebang: python.display().to_string(),
            python_executable: Some(python.clone()),
            mode,
            entry_point: Some("greeter:main".to_string()),
            script: None,
            include_deps: false,
            site_packages: None,
            extra_paths: Vec::new(),
            exclude: BundleConfig::default().exclude,
            compress: true,
            compile_bytecode: false,
            reproducible: true,
        };

        let res1 = build_bundle(&make_spec(out_shiv_1.clone(), BundleMode::Shiv)).expect("shiv 1");
        let res2 = build_bundle(&make_spec(out_shiv_2.clone(), BundleMode::Shiv)).expect("shiv 2");
        assert_eq!(res1.metadata.content_sha256, res2.metadata.content_sha256);
        assert_eq!(
            fs_err::read(&out_shiv_1).expect("read 1"),
            fs_err::read(&out_shiv_2).expect("read 2"),
            "reproducible bundles must be byte-for-byte identical"
        );

        let cache_dir = temp.path().join("bundle-cache");
        let shiv_out = Command::new(&out_shiv_1)
            .arg("omni")
            .env("OMNI_BUNDLE_ROOT", &cache_dir)
            .output()
            .expect("run shiv bundle");
        assert!(
            shiv_out.status.success(),
            "shiv bundle failed: {}",
            String::from_utf8_lossy(&shiv_out.stderr)
        );
        assert_eq!(
            String::from_utf8_lossy(&shiv_out.stdout).trim(),
            "hello omni"
        );

        build_bundle(&make_spec(out_zipapp.clone(), BundleMode::Zipapp)).expect("zipapp");
        let zipapp_out = Command::new(&out_zipapp)
            .arg("zip")
            .output()
            .expect("run zipapp bundle");
        assert!(
            zipapp_out.status.success(),
            "zipapp bundle failed: {}",
            String::from_utf8_lossy(&zipapp_out.stderr)
        );
        assert_eq!(
            String::from_utf8_lossy(&zipapp_out.stdout).trim(),
            "hello zip"
        );

        let inspection = inspect_bundle(&out_shiv_1).expect("inspect");
        assert_eq!(inspection.metadata.name, "greeter");
        assert_eq!(inspection.top_level_packages, vec!["greeter"]);
    }
}
