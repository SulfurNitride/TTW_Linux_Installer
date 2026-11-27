use anyhow::{Context, Result};
use ba2::tes4::{Archive, File as BsaFile, FileCompressionOptions};
use ba2::{ByteSlice, Reader};
use std::borrow::Cow;
use std::collections::HashMap;
use std::path::Path;

use super::extractor::MpiExtractor;
use super::normalize_mpi_path;
use super::LZ4_FRAME_MAGIC;

/// Memory-mapped MPI package store.
///
/// Only the archive index is read up front. Each file is decompressed when it
/// is requested, straight from the memory-mapped package, so the 3.7 GB of
/// TTW package data never has to sit in RAM (or be extracted to disk).
/// Mapped pages are file-backed, so the kernel can drop them under memory
/// pressure.
pub struct MpiStore {
    /// Lowercase normalized path -> file. Cloning a mapped `ba2` file only
    /// bumps the mapping's reference count.
    files: HashMap<String, BsaFile<'static>>,
    compression_options: FileCompressionOptions,
    /// Total decompressed bytes in the package
    total_bytes: usize,
}

impl MpiStore {
    /// Open an MPI file and index its contents.
    pub fn load(mpi_path: &Path) -> Result<Self> {
        if !mpi_path.exists() {
            anyhow::bail!("MPI file not found: {}", mpi_path.display());
        }

        println!(
            "\nOpening MPI package: {}",
            mpi_path.file_name().unwrap_or_default().to_string_lossy()
        );

        let (archive, options): (Archive<'static>, _) =
            Archive::read(mpi_path).context("Failed to open MPI archive")?;
        let compression_options: FileCompressionOptions = (&options).into();

        let mut files = HashMap::new();
        let mut total_bytes = 0usize;
        for (dir_key, folder) in archive.iter() {
            let dir_name = String::from_utf8_lossy(dir_key.name().as_bytes()).replace('\\', "/");
            for (file_key, file) in folder.iter() {
                let file_name = String::from_utf8_lossy(file_key.name().as_bytes());
                let path = if dir_name.is_empty() || dir_name == "." {
                    normalize_mpi_path(&file_name)
                } else {
                    normalize_mpi_path(&format!("{}/{}", dir_name, file_name))
                };
                total_bytes += file.decompressed_len().unwrap_or(file.len());
                files.insert(path, file.clone());
            }
        }

        println!(
            "  MPI indexed: {} files, {:.1} MB (decompressed on demand)",
            files.len(),
            total_bytes as f64 / 1024.0 / 1024.0
        );

        Ok(Self {
            files,
            compression_options,
            total_bytes,
        })
    }

    /// Get a file by path (case-insensitive, handles both / and \ separators).
    /// Returns `Ok(None)` when the package has no such file.
    pub fn get(&self, path: &str) -> Result<Option<Cow<'_, [u8]>>> {
        let normalized = normalize_mpi_path(path);
        let Some(file) = self.files.get(&normalized) else {
            return Ok(None);
        };

        if !file.is_compressed() {
            return Ok(Some(Cow::Borrowed(file.as_bytes())));
        }

        let compressed = file.as_bytes();
        let data = if compressed.starts_with(&LZ4_FRAME_MAGIC) {
            MpiExtractor::decompress_lz4_frame(compressed)
        } else {
            file.decompress(&self.compression_options)
                .map(|d| d.as_bytes().to_vec())
                .map_err(anyhow::Error::from)
        }
        .with_context(|| format!("Failed to decompress {} from MPI", path))?;
        Ok(Some(Cow::Owned(data)))
    }

    /// Get the manifest file (tries common locations).
    pub fn get_manifest(&self) -> Result<Option<Cow<'_, [u8]>>> {
        for name in ["_package/index.json", "manifest.json", "index.json"] {
            if let Some(data) = self.get(name)? {
                return Ok(Some(data));
            }
        }
        Ok(None)
    }

    /// Total decompressed size of the package.
    pub fn total_bytes(&self) -> usize {
        self.total_bytes
    }

    /// Number of files in the package.
    pub fn file_count(&self) -> usize {
        self.files.len()
    }
}
