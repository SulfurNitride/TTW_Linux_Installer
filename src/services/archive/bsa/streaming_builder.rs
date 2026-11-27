use anyhow::{bail, Context, Result};
use ba2::tes4::{
    Archive, ArchiveFlags, ArchiveKey, ArchiveOptions, ArchiveTypes, Directory, DirectoryKey,
    File as BsaFile, FileCompressionOptions, Version,
};
use ba2::CompressableFrom;
use memmap2::Mmap;
use rayon::prelude::*;
use std::collections::HashMap;
use std::fs::{self, File, OpenOptions};
use std::io::{BufWriter, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::Mutex;

/// Where the bytes for one archive entry live until the archive is built.
enum Entry {
    /// Uncompressed file borrowed straight from a memory-mapped source BSA.
    /// Cloning a mapped `ba2` file only bumps the mapping's reference count,
    /// so plain copies never touch RAM or the staging file.
    Mapped(BsaFile<'static>),
    /// Generated data (patched, re-encoded, MPI-provided) in the staging file.
    Staged { offset: u64, size: usize },
}

/// Thread-safe, low-memory BSA builder.
///
/// * Generated files are written once to a per-archive staging file with
///   positional writes, so worker threads never serialize on a lock while
///   copying bytes.
/// * Unmodified files copied from an uncompressed source BSA are kept as
///   references into that archive's memory map; their bytes are read exactly
///   once, when the output archive is written.
/// * `build` memory-maps the staging file instead of reading it into RAM.
///   Every byte the builder holds is backed by a file, so the kernel can evict
///   it under memory pressure instead of the process running out of RAM.
pub struct StreamingBsaBuilder {
    staging_path: PathBuf,
    staging_file: File,
    next_offset: AtomicU64,
    /// dir_path -> file_name -> entry. Later additions of the same path win.
    entries: Mutex<HashMap<String, HashMap<String, Entry>>>,
    file_count: AtomicUsize,
    archive_flags: ArchiveFlags,
    archive_types: ArchiveTypes,
    version: Version,
}

#[cfg(unix)]
fn write_all_at(file: &File, buf: &[u8], offset: u64) -> std::io::Result<()> {
    use std::os::unix::fs::FileExt;
    file.write_all_at(buf, offset)
}

#[cfg(windows)]
fn write_all_at(file: &File, mut buf: &[u8], mut offset: u64) -> std::io::Result<()> {
    use std::os::windows::fs::FileExt;
    while !buf.is_empty() {
        let written = file.seek_write(buf, offset)?;
        if written == 0 {
            return Err(std::io::ErrorKind::WriteZero.into());
        }
        buf = &buf[written..];
        offset += written as u64;
    }
    Ok(())
}

fn split_archive_path(file_path: &str) -> (String, String) {
    let normalized = file_path.replace('\\', "/");
    let normalized = normalized.trim_start_matches('/');
    match normalized.rfind('/') {
        Some(idx) => (
            normalized[..idx].to_string(),
            normalized[idx + 1..].to_string(),
        ),
        None => (".".to_string(), normalized.to_string()),
    }
}

impl StreamingBsaBuilder {
    /// Create with specific archive settings
    pub fn with_settings(
        staging_dir: &Path,
        flags: ArchiveFlags,
        types: ArchiveTypes,
        version: Version,
    ) -> Result<Self> {
        // Staging lives in the output directory, not /tmp, which is often a
        // small tmpfs that would put the data back in RAM.
        let staging_path = staging_dir.join(format!(
            ".ttw_bsa_staging_{}_{}.tmp",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default()
                .as_nanos()
        ));

        let staging_file = OpenOptions::new()
            .read(true)
            .write(true)
            .create_new(true)
            .open(&staging_path)
            .with_context(|| {
                format!("Failed to create staging file: {}", staging_path.display())
            })?;

        Ok(Self {
            staging_path,
            staging_file,
            next_offset: AtomicU64::new(0),
            entries: Mutex::new(HashMap::new()),
            file_count: AtomicUsize::new(0),
            archive_flags: flags,
            archive_types: types,
            version,
        })
    }

    fn insert_entry(&self, file_path: &str, entry: Entry) -> Result<()> {
        let (dir_path, file_name) = split_archive_path(file_path);
        let mut entries = self
            .entries
            .lock()
            .map_err(|_| anyhow::anyhow!("BSA staging entries lock poisoned"))?;
        entries.entry(dir_path).or_default().insert(file_name, entry);
        drop(entries);
        self.file_count.fetch_add(1, Ordering::Relaxed);
        Ok(())
    }

    /// Add generated file data (thread-safe). The bytes go to the staging
    /// file immediately; only ~100 bytes of metadata stay in RAM.
    pub fn add_file(&self, file_path: &str, data: &[u8]) -> Result<()> {
        let offset = self
            .next_offset
            .fetch_add(data.len() as u64, Ordering::Relaxed);
        write_all_at(&self.staging_file, data, offset)
            .with_context(|| format!("Failed to write {} to BSA staging file", file_path))?;
        self.insert_entry(
            file_path,
            Entry::Staged {
                offset,
                size: data.len(),
            },
        )
    }

    /// Add an unmodified file from a memory-mapped source archive without
    /// copying it. Returns `false` (and adds nothing) when the file is
    /// compressed, in which case the caller should decompress it and use
    /// [`add_file`](Self::add_file).
    pub fn add_mapped(&self, file_path: &str, file: &BsaFile<'static>) -> Result<bool> {
        if !file.is_decompressed() {
            return Ok(false);
        }
        self.insert_entry(file_path, Entry::Mapped(file.clone()))?;
        Ok(true)
    }

    /// Get the number of files added
    pub fn file_count(&self) -> usize {
        self.file_count.load(Ordering::Relaxed)
    }

    /// Check if the builder is empty
    pub fn is_empty(&self) -> bool {
        self.file_count() == 0
    }

    /// Build and write the BSA archive to disk.
    ///
    /// Uncompressed archives (everything TTW 3.4 creates) are written straight
    /// from the source and staging memory maps. Compressed archives compress
    /// each file in parallel first.
    pub fn build(&self, output_path: &Path) -> Result<()> {
        if self.is_empty() {
            bail!("Cannot create empty BSA archive");
        }

        let entries = {
            let mut guard = self
                .entries
                .lock()
                .map_err(|_| anyhow::anyhow!("BSA staging entries lock poisoned"))?;
            std::mem::take(&mut *guard)
        };

        let staged_len = self.next_offset.load(Ordering::Relaxed);
        // SAFETY: the staging file is private to this builder, which has
        // finished writing to it; nothing modifies it while it is mapped.
        let staging_map = if staged_len > 0 {
            Some(unsafe { Mmap::map(&self.staging_file) }.with_context(|| {
                format!(
                    "Failed to map staging file: {}",
                    self.staging_path.display()
                )
            })?)
        } else {
            None
        };
        let staged: &[u8] = staging_map.as_deref().unwrap_or(&[]);

        let mut files: Vec<(String, String, BsaFile<'_>)> = Vec::with_capacity(self.file_count());
        for (dir_path, dir_entries) in entries {
            for (file_name, entry) in dir_entries {
                let file = match entry {
                    Entry::Mapped(file) => file,
                    Entry::Staged { offset, size } => {
                        let start = offset as usize;
                        let bytes = staged.get(start..start + size).with_context(|| {
                            format!("Staging data out of range for {dir_path}/{file_name}")
                        })?;
                        BsaFile::from_decompressed(bytes)
                    }
                };
                files.push((dir_path.clone(), file_name, file));
            }
        }

        if self.archive_flags.contains(ArchiveFlags::COMPRESSED) {
            let version = self.version;
            files = files
                .into_par_iter()
                .map(|(dir_path, file_name, file)| {
                    let options = FileCompressionOptions::builder().version(version).build();
                    let compressed = file.compress(&options).with_context(|| {
                        format!("Failed to compress: {}/{}", dir_path, file_name)
                    })?;
                    Ok((dir_path, file_name, compressed))
                })
                .collect::<Result<_>>()?;
        }

        let mut archive = Archive::new();
        for (dir_path, file_name, file) in files {
            let archive_key = ArchiveKey::from(dir_path.as_bytes());
            let directory_key = DirectoryKey::from(file_name.as_bytes());
            match archive.get_mut(&archive_key) {
                Some(directory) => {
                    directory.insert(directory_key, file);
                }
                None => {
                    let mut directory = Directory::default();
                    directory.insert(directory_key, file);
                    archive.insert(archive_key, directory);
                }
            }
        }

        let options = ArchiveOptions::builder()
            .version(self.version)
            .flags(self.archive_flags)
            .types(self.archive_types)
            .build();

        if let Some(parent) = output_path.parent() {
            fs::create_dir_all(parent)?;
        }

        let file = File::create(output_path)
            .with_context(|| format!("Failed to create BSA file: {}", output_path.display()))?;
        let mut writer = BufWriter::with_capacity(8 * 1024 * 1024, file);
        archive
            .write(&mut writer, &options)
            .with_context(|| format!("Failed to write BSA: {}", output_path.display()))?;
        writer
            .flush()
            .with_context(|| format!("Failed to write BSA: {}", output_path.display()))?;

        // Release source mappings and the staging data as soon as possible.
        drop(archive);
        drop(staging_map);
        let _ = fs::remove_file(&self.staging_path);
        Ok(())
    }

    /// Get the staging file path (for diagnostics)
    pub fn staging_path(&self) -> &Path {
        &self.staging_path
    }
}

impl Drop for StreamingBsaBuilder {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.staging_path);
    }
}
