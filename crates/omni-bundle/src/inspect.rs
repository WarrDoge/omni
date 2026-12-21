//! Pure-Rust inspector for existing `omni bundle` archives.

use std::collections::BTreeSet;
use std::io::{self, Read, Write};
use std::path::Path;

use anyhow::{Context, Result};
use serde::Serialize;
use zip::ZipArchive;

use crate::builder::BundleMetadata;

/// Inspection report for a built Python bundle.
#[derive(Debug, Serialize)]
pub struct BundleInspection {
    pub metadata: BundleMetadata,
    pub total_entries: usize,
    pub compressed_bytes: u64,
    pub uncompressed_bytes: u64,
    pub top_level_packages: Vec<String>,
}

/// Reads metadata and archive statistics from an `omni` bundle file without running Python.
pub fn inspect_bundle(path: &Path) -> Result<BundleInspection> {
    let file = fs_err::File::open(path)
        .with_context(|| format!("Failed to open bundle `{}`", path.display()))?;
    let mut archive = ZipArchive::new(file)
        .with_context(|| format!("`{}` is not a valid zip bundle", path.display()))?;

    let metadata: BundleMetadata = {
        let mut meta_file = archive
            .by_name("_omni_bundle_meta.json")
            .with_context(|| format!("`{}` is missing `_omni_bundle_meta.json`", path.display()))?;
        let mut raw = String::new();
        meta_file.read_to_string(&mut raw)?;
        serde_json::from_str(&raw).context("Invalid `_omni_bundle_meta.json`")?
    };

    let mut compressed_bytes = 0u64;
    let mut uncompressed_bytes = 0u64;
    let mut packages = BTreeSet::new();
    let total_entries = archive.len();

    for idx in 0..total_entries {
        let entry = archive.by_index(idx)?;
        compressed_bytes += entry.compressed_size();
        uncompressed_bytes += entry.size();

        if let Some(rest) = entry.name()?.strip_prefix("site-packages/") {
            let mut segments = rest.split('/');
            if let Some(top) = segments.next()
                && !top.is_empty()
                && !top.ends_with(".dist-info")
                && !top.starts_with("_omni_")
            {
                let is_dir_pkg = segments.next().is_some();
                if is_dir_pkg {
                    packages.insert(top.to_string());
                } else if let Some(stem) = top.strip_suffix(".py") {
                    packages.insert(stem.to_string());
                }
            }
        }
    }

    Ok(BundleInspection {
        metadata,
        total_entries,
        compressed_bytes,
        uncompressed_bytes,
        top_level_packages: packages.into_iter().collect(),
    })
}

/// Prints a bundle inspection summary in human-readable or JSON format.
pub fn print_inspection(inspection: &BundleInspection, json: bool) -> Result<()> {
    let mut stdout = io::stdout().lock();
    if json {
        serde_json::to_writer_pretty(&mut stdout, inspection)?;
        writeln!(stdout)?;
        return Ok(());
    }

    writeln!(
        stdout,
        "Bundle:      {} {}",
        inspection.metadata.name, inspection.metadata.version
    )?;
    writeln!(stdout, "Mode:        {}", inspection.metadata.mode)?;
    writeln!(stdout, "Python:      {}", inspection.metadata.python)?;
    if let Some(ep) = &inspection.metadata.entry_point {
        writeln!(stdout, "Entry point: {ep}")?;
    }
    if let Some(script) = &inspection.metadata.script {
        writeln!(stdout, "Script:      {script}")?;
    }
    writeln!(
        stdout,
        "SHA-256:     {}",
        inspection.metadata.content_sha256
    )?;
    writeln!(
        stdout,
        "Entries:     {} ({} bytes compressed / {} bytes uncompressed)",
        inspection.total_entries, inspection.compressed_bytes, inspection.uncompressed_bytes
    )?;
    if !inspection.top_level_packages.is_empty() {
        writeln!(
            stdout,
            "Packages:    {}",
            inspection.top_level_packages.join(", ")
        )?;
    }
    Ok(())
}
