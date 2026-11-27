use anyhow::{Context, Result};
use rayon::prelude::*;
use std::collections::HashMap;
use std::fs;
use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use tracing::{info, warn};

use super::stats::{OpType, ProcessingStats};
use crate::models::{Asset, Location};
use crate::services::{
    BsaHandler, BsaWriterManager, LocationResolver, MpiPathIndex, MpiStore, StreamingBsaBuilder,
    XdeltaManager,
};

/// Processes assets from TTW manifest (thread-safe)
pub struct AssetProcessor {
    pub(super) resolver: Arc<LocationResolver>,
    pub(super) bsa_handler: Arc<Mutex<BsaHandler>>,
    pub(super) bsa_writer: Arc<Mutex<BsaWriterManager>>,
    pub(super) xdelta: Arc<XdeltaManager>,
    /// In-memory MPI package (if loaded). Used for instant file lookups.
    pub(super) mpi_store: Option<Arc<MpiStore>>,
    /// Extracted MPI files keyed by normalized, case-insensitive path.
    pub(super) mpi_index: Option<Arc<MpiPathIndex>>,
    pub(super) mpi_dir: PathBuf,
    pub(super) dest_dir: PathBuf,
    pub(super) dry_run: bool,
}

fn push_limited_error(errors: &Mutex<Vec<String>>, error_msg: String, limit: usize) {
    match errors.lock() {
        Ok(mut errs) => {
            if errs.len() < limit {
                errs.push(error_msg);
            }
        }
        Err(_) => warn!("Failed to record asset error because the error list lock is poisoned"),
    }
}

fn take_errors(errors: Arc<Mutex<Vec<String>>>) -> Vec<String> {
    match Arc::try_unwrap(errors) {
        Ok(mutex) => mutex
            .into_inner()
            .unwrap_or_else(|poisoned| poisoned.into_inner()),
        Err(errors) => errors
            .lock()
            .map(|errs| errs.clone())
            .unwrap_or_else(|poisoned| poisoned.into_inner().clone()),
    }
}

impl AssetProcessor {
    pub fn new(
        resolver: LocationResolver,
        xdelta: XdeltaManager,
        mpi_dir: PathBuf,
        dest_dir: PathBuf,
        locations: &[Location],
        bsa_targets: &[Location], // Separate BSA target locations (may come from different profile)
    ) -> Result<Self> {
        let mut bsa_writer = BsaWriterManager::new(dest_dir.clone());

        let mut type_counts = std::collections::HashMap::new();
        for loc in locations.iter() {
            *type_counts.entry(loc.loc_type).or_insert(0) += 1;
        }
        println!("\nLocation type counts: {:?}", type_counts);

        // Build a mapping from BSA name to location index in the main locations array
        // This is needed because assets reference location indices, not names
        let mut bsa_name_to_index: HashMap<String, i32> = HashMap::new();
        for (i, loc) in locations.iter().enumerate() {
            let name = loc.name.as_deref().unwrap_or("");
            if name.starts_with("NEW ") || name.to_lowercase().ends_with(".bsa") {
                bsa_name_to_index.insert(name.to_lowercase(), i as i32);
            }
        }

        // Register BSA targets using the proper configuration from bsa_targets
        // These may come from a different profile (e.g., Profile 1 for Windows)
        // but the location indices are matched by name to the current profile
        if !bsa_targets.is_empty() {
            println!(
                "\nRegistering {} BSA targets with manifest flags:",
                bsa_targets.len()
            );
            for bsa_loc in bsa_targets {
                let name = bsa_loc.name.as_deref().unwrap_or("");
                let value = bsa_loc.value.as_deref().unwrap_or("");

                // Find matching location index in the main profile
                let name_lower = name.to_lowercase();
                let location_idx =
                    bsa_name_to_index
                        .get(&name_lower)
                        .copied()
                        .unwrap_or_else(|| {
                            // Try without "NEW " prefix
                            let stripped = name
                                .strip_prefix("NEW ")
                                .map(|s| s.to_lowercase())
                                .unwrap_or_else(|| name_lower.clone());
                            bsa_name_to_index.get(&stripped).copied().unwrap_or(-1)
                        });

                if location_idx >= 0 {
                    // Extract filename from Value path for the output name
                    let normalized = value.replace('\\', "/");
                    let bsa_filename = normalized.rsplit('/').next().unwrap_or(&normalized);

                    println!(
                        "  BSA: {} -> loc[{}] type={:?} flags={:?} types={:?} compressed={:?}",
                        bsa_filename,
                        location_idx,
                        bsa_loc.archive_type,
                        bsa_loc.archive_flags,
                        bsa_loc.files_flags,
                        bsa_loc.archive_compressed
                    );

                    bsa_writer.register_bsa(
                        location_idx,
                        bsa_filename,
                        bsa_loc.archive_type,
                        bsa_loc.archive_flags,
                        bsa_loc.files_flags,
                        bsa_loc.archive_compressed,
                    )?;
                }
            }
        } else {
            // Fallback: detect BSA targets from main locations array
            println!("\nNo separate BSA targets provided, detecting from locations...");
            for (i, loc) in locations.iter().enumerate() {
                let name = loc.name.as_deref().unwrap_or("");
                let value = loc.value.as_deref().unwrap_or("");

                let is_bsa_name = name.to_lowercase().ends_with(".bsa");
                let is_bsa_value = value.to_lowercase().ends_with(".bsa");
                let has_new_prefix = name.starts_with("NEW ") || name.starts_with("new ");

                // Format 1: Type 0 with .bsa in NAME (TTW 3.4 style)
                if loc.loc_type == 0 && is_bsa_name {
                    bsa_writer.register_bsa(
                        i as i32,
                        name,
                        loc.archive_type,
                        loc.archive_flags,
                        loc.files_flags,
                        loc.archive_compressed,
                    )?;
                }
                // Format 2: Type 2 with .bsa in VALUE (original MPI format)
                else if loc.loc_type == 2 && is_bsa_value {
                    let normalized = value.replace('\\', "/");
                    let bsa_name = normalized.rsplit('/').next().unwrap_or(&normalized);
                    bsa_writer.register_bsa(
                        i as i32,
                        bsa_name,
                        loc.archive_type,
                        loc.archive_flags,
                        loc.files_flags,
                        loc.archive_compressed,
                    )?;
                }
                // Format 3: Type 1 with "NEW " prefix
                else if loc.loc_type == 1 && has_new_prefix && is_bsa_value {
                    bsa_writer.register_bsa(
                        i as i32,
                        name,
                        loc.archive_type,
                        loc.archive_flags,
                        loc.files_flags,
                        loc.archive_compressed,
                    )?;
                }
            }
        }

        Ok(Self {
            resolver: Arc::new(resolver),
            bsa_handler: Arc::new(Mutex::new(BsaHandler::new())),
            bsa_writer: Arc::new(Mutex::new(bsa_writer)),
            xdelta: Arc::new(xdelta),
            mpi_store: None,
            mpi_index: None,
            mpi_dir,
            dest_dir,
            dry_run: false,
        })
    }

    pub fn with_dry_run(mut self, dry_run: bool) -> Self {
        self.dry_run = dry_run;
        self
    }

    /// Attach an in-memory MPI store for instant file lookups.
    pub fn with_mpi_store(mut self, store: MpiStore) -> Self {
        self.mpi_store = Some(Arc::new(store));
        self
    }

    /// Attach an index for case-insensitive extracted MPI file lookups.
    pub fn with_mpi_index(mut self, index: MpiPathIndex) -> Self {
        self.mpi_index = Some(Arc::new(index));
        self
    }

    /// Handle to the BSA builder for a target location, if it is a BSA target.
    /// The manager lock is held only long enough to clone the handle.
    pub(super) fn target_builder(
        &self,
        location_index: i32,
    ) -> Result<Option<Arc<StreamingBsaBuilder>>> {
        Ok(self
            .bsa_writer
            .lock()
            .map_err(|_| anyhow::anyhow!("BSA writer lock poisoned"))?
            .builder(location_index))
    }

    /// Copy an unmodified file out of a source BSA. Uncompressed source files
    /// going into a BSA are referenced from the source memory map rather than
    /// copied through RAM and the staging file.
    fn copy_bsa_file(
        &self,
        asset: &Asset,
        file: &ba2::tes4::File<'static>,
        data: &[u8],
    ) -> Result<()> {
        if self.dry_run {
            return Ok(());
        }
        if let Some(builder) = self.target_builder(asset.target_loc)? {
            let target = asset.effective_target_path().replace('\\', "/");
            if builder.add_mapped(&target, file)? {
                return Ok(());
            }
            return builder.add_file(&target, data);
        }
        self.write_to_target(asset, data)
    }

    /// Process assets with sequential BSA pipeline and progress callback for GUI.
    /// Same algorithm as `process_assets_streaming` but with GUI progress callbacks.
    pub fn process_assets_streaming_with_callback<F>(
        &self,
        assets: &[Asset],
        callback: F,
    ) -> Result<ProcessingStats>
    where
        F: Fn(usize, usize, &str) + Send + Sync,
    {
        use crossbeam_channel::bounded;

        let callback = Arc::new(callback);
        info!("Using overlapped BSA pipeline with progress callback");

        // === Step 1: Group assets by source BSA and build readiness map ===
        let mut bsa_assets: HashMap<PathBuf, Vec<&Asset>> = HashMap::new();
        let mut dir_assets: Vec<&Asset> = Vec::new();
        let mut expected_counts: HashMap<i32, AtomicUsize> = HashMap::new();

        for asset in assets {
            if self.resolver.is_bsa_location(asset.source_loc) {
                if let Ok(bsa_path) = self.resolver.get_bsa_path(asset.source_loc) {
                    bsa_assets.entry(bsa_path).or_default().push(asset);
                }
            } else {
                dir_assets.push(asset);
            }

            let writer = self
                .bsa_writer
                .lock()
                .map_err(|_| anyhow::anyhow!("BSA writer lock poisoned"))?;
            if writer.is_bsa_location(asset.target_loc) {
                expected_counts
                    .entry(asset.target_loc)
                    .or_insert_with(|| AtomicUsize::new(0))
                    .fetch_add(1, Ordering::Relaxed);
            }
        }

        let expected: HashMap<i32, usize> = expected_counts
            .iter()
            .map(|(k, v)| (*k, v.load(Ordering::Relaxed)))
            .collect();
        let staged_counts: HashMap<i32, AtomicUsize> =
            expected.keys().map(|k| (*k, AtomicUsize::new(0))).collect();
        let staged_counts = Arc::new(staged_counts);

        let mut bsa_entries: Vec<_> = bsa_assets.into_iter().collect();
        bsa_entries.sort_by(|a, b| {
            let size_a = fs::metadata(&a.0).map(|m| m.len()).unwrap_or(0);
            let size_b = fs::metadata(&b.0).map(|m| m.len()).unwrap_or(0);
            size_b.cmp(&size_a)
        });

        let total = assets.len();
        let num_bsas = bsa_entries.len();
        let processed = Arc::new(AtomicUsize::new(0));

        callback(0, total, &format!("Processing {} BSAs...", num_bsas));

        let success = AtomicUsize::new(0);
        let failed = AtomicUsize::new(0);
        let errors: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
        let bsa_build_success = Arc::new(AtomicUsize::new(0));
        let bsa_build_fail = Arc::new(AtomicUsize::new(0));

        let (bsa_ready_tx, bsa_ready_rx) = bounded::<i32>(32);
        let bsa_writer_clone = self.bsa_writer.clone();
        let dest_dir = self.dest_dir.clone();
        let bsa_build_success_ref = bsa_build_success.clone();
        let bsa_build_fail_ref = bsa_build_fail.clone();

        let bsa_builder_handle = std::thread::Builder::new()
            .name("bsa-builder".into())
            .spawn(move || {
                for loc_idx in bsa_ready_rx {
                    let mut writer = match bsa_writer_clone.lock() {
                        Ok(writer) => writer,
                        Err(_) => {
                            warn!("BSA writer lock poisoned while building ready archive");
                            bsa_build_fail_ref.fetch_add(1, Ordering::Relaxed);
                            continue;
                        }
                    };

                    if let Some((bsa_name, builder)) = writer.take_builder(loc_idx) {
                        let file_count = builder.file_count();
                        let output_path = dest_dir.join(&bsa_name);
                        drop(writer);

                        tracing::info!("Building ready BSA: {} ({} files)", bsa_name, file_count);

                        match builder.build(&output_path) {
                            Ok(_) => {
                                bsa_build_success_ref.fetch_add(1, Ordering::Relaxed);
                                tracing::info!("Built ready BSA: {}", bsa_name);
                            }
                            Err(e) => {
                                warn!("BSA build failed: {} - {}", bsa_name, e);
                                bsa_build_fail_ref.fetch_add(1, Ordering::Relaxed);
                            }
                        }
                    }
                }
            })
            .context("Failed to spawn BSA builder thread")?;

        // === Step 2: Process BSAs sequentially, decompress+process in parallel ===
        for (bsa_idx, (bsa_path, assets_for_bsa)) in bsa_entries.iter().enumerate() {
            let bsa_name = bsa_path
                .file_name()
                .map(|n| n.to_string_lossy().to_string())
                .unwrap_or_else(|| "unknown".to_string());

            callback(
                processed.load(Ordering::Relaxed),
                total,
                &format!(
                    "BSA {}/{}: {} ({} files)",
                    bsa_idx + 1,
                    num_bsas,
                    bsa_name,
                    assets_for_bsa.len()
                ),
            );

            let mut path_to_assets: HashMap<String, Vec<&Asset>> = HashMap::new();
            for asset in assets_for_bsa {
                let normalized = asset.source_path.replace('/', "\\").to_lowercase();
                path_to_assets.entry(normalized).or_default().push(asset);
            }

            let (archive, compression_options) = {
                use ba2::tes4::{
                    Archive as TesArchive, ArchiveOptions, FileCompressionOptions as FcOpts,
                };
                use ba2::Reader as BsaReader;
                let (archive, options): (TesArchive<'static>, ArchiveOptions) =
                    match TesArchive::read(bsa_path.as_path()) {
                        Ok(a) => a,
                        Err(e) => {
                            warn!("Failed to open {}: {}", bsa_name, e);
                            let missing_count = assets_for_bsa.len();
                            failed.fetch_add(missing_count, Ordering::Relaxed);
                            processed.fetch_add(missing_count, Ordering::Relaxed);
                            continue;
                        }
                    };
                (archive, FcOpts::from(&options))
            };

            let matched = {
                let mut matched: Vec<(Vec<&Asset>, &ba2::tes4::File<'static>)> = Vec::new();
                use ba2::ByteSlice;
                for (dir_key, folder) in archive.iter() {
                    if path_to_assets.is_empty() {
                        break;
                    }
                    let dir_name =
                        String::from_utf8_lossy(dir_key.name().as_bytes()).to_lowercase();
                    for (file_key, file) in folder.iter() {
                        let file_name =
                            String::from_utf8_lossy(file_key.name().as_bytes()).to_lowercase();
                        let full_path = if dir_name.is_empty() || dir_name == "." {
                            file_name
                        } else {
                            format!("{}\\{}", dir_name, file_name)
                        };
                        if let Some(assets_needing) = path_to_assets.remove(&full_path) {
                            matched.push((assets_needing, file));
                        }
                    }
                }
                matched
            };

            let success_ref = &success;
            let failed_ref = &failed;
            let errors_ref = &errors;
            let processed_ref = &processed;
            let callback_ref = &callback;
            let staged_ref = &staged_counts;
            let expected_ref = &expected;
            let ready_tx = &bsa_ready_tx;

            matched.par_iter().for_each(|(assets_needing, file)| {
                let decompressed;
                let data: &[u8] = if file.is_decompressed() {
                    file.as_bytes()
                } else {
                    match file.decompress(&compression_options) {
                        Ok(d) => {
                            decompressed = d;
                            decompressed.as_bytes()
                        }
                        Err(e) => {
                            for asset in assets_needing {
                                failed_ref.fetch_add(1, Ordering::Relaxed);
                                let error_msg = format!(
                                    "{} (op={}): decompression failed: {}",
                                    asset.source_path, asset.op_type, e
                                );
                                warn!("{}", error_msg);
                                if let Ok(mut errs) = errors_ref.lock() {
                                    if errs.len() < 100 {
                                        errs.push(error_msg);
                                    }
                                }
                                processed_ref.fetch_add(1, Ordering::Relaxed);
                            }
                            return;
                        }
                    }
                };

                for asset in assets_needing {
                    let result = if asset.op_type == OpType::Copy as i32 {
                        self.copy_bsa_file(asset, file, data)
                    } else {
                        self.process_asset_with_data(asset, data)
                    };
                    match &result {
                        Ok(_) => {
                            success_ref.fetch_add(1, Ordering::Relaxed);
                        }
                        Err(e) => {
                            failed_ref.fetch_add(1, Ordering::Relaxed);
                            let error_msg =
                                format!("{} (op={}): {}", asset.source_path, asset.op_type, e);
                            warn!("{}", error_msg);
                            if let Ok(mut errs) = errors_ref.lock() {
                                if errs.len() < 100 {
                                    errs.push(error_msg);
                                }
                            }
                        }
                    }
                    let current = processed_ref.fetch_add(1, Ordering::Relaxed) + 1;
                    if current.is_multiple_of(100) || current <= 5 {
                        callback_ref(current, total, &format!("BSA {}/{}", bsa_idx + 1, num_bsas));
                    }
                    if result.is_ok() {
                        if let Some(counter) = staged_ref.get(&asset.target_loc) {
                            let new_count = counter.fetch_add(1, Ordering::Relaxed) + 1;
                            if let Some(&expected_count) = expected_ref.get(&asset.target_loc) {
                                if new_count == expected_count {
                                    let _ = ready_tx.send(asset.target_loc);
                                }
                            }
                        }
                    }
                }
            });
        }

        // === Step 3: Process directory assets ===
        if !dir_assets.is_empty() {
            callback(
                processed.load(Ordering::Relaxed),
                total,
                "Processing directory assets...",
            );

            dir_assets.par_iter().for_each(|asset| {
                let result = self.process_asset(asset);
                match &result {
                    Ok(_) => {
                        success.fetch_add(1, Ordering::Relaxed);
                    }
                    Err(e) => {
                        failed.fetch_add(1, Ordering::Relaxed);
                        let error_msg =
                            format!("{} (op={}): {}", asset.source_path, asset.op_type, e);
                        warn!("{}", error_msg);
                        push_limited_error(&errors, error_msg, 100);
                    }
                }

                let current = processed.fetch_add(1, Ordering::Relaxed) + 1;
                if current.is_multiple_of(100) || current == total {
                    callback(current, total, "Processing loose files");
                }
                if result.is_ok() {
                    if let Some(counter) = staged_counts.get(&asset.target_loc) {
                        let new_count = counter.fetch_add(1, Ordering::Relaxed) + 1;
                        if let Some(&expected_count) = expected.get(&asset.target_loc) {
                            if new_count == expected_count {
                                let _ = bsa_ready_tx.send(asset.target_loc);
                            }
                        }
                    }
                }
            });
        }

        drop(bsa_ready_tx);
        bsa_builder_handle
            .join()
            .map_err(|_| anyhow::anyhow!("BSA builder thread panicked"))?;

        {
            let mut writer = self
                .bsa_writer
                .lock()
                .map_err(|_| anyhow::anyhow!("BSA writer lock poisoned"))?;
            let remaining_keys: Vec<i32> = writer
                .bsa_location_indices()
                .into_iter()
                .filter(|idx| writer.file_count(*idx).unwrap_or(0) > 0)
                .collect();

            for loc_idx in remaining_keys {
                if let Some((bsa_name, builder)) = writer.take_builder(loc_idx) {
                    let file_count = builder.file_count();
                    let output_path = self.dest_dir.join(&bsa_name);
                    drop(writer);

                    callback(
                        processed.load(Ordering::Relaxed),
                        total,
                        &format!(
                            "Building remaining BSA: {} ({} files)",
                            bsa_name, file_count
                        ),
                    );
                    match builder.build(&output_path) {
                        Ok(_) => {
                            bsa_build_success.fetch_add(1, Ordering::Relaxed);
                        }
                        Err(e) => {
                            warn!("BSA build failed: {} - {}", bsa_name, e);
                            bsa_build_fail.fetch_add(1, Ordering::Relaxed);
                        }
                    }

                    writer = self
                        .bsa_writer
                        .lock()
                        .map_err(|_| anyhow::anyhow!("BSA writer lock poisoned"))?;
                }
            }
        }

        let final_success = success.load(Ordering::Relaxed);
        let final_failed = failed.load(Ordering::Relaxed);
        let bsa_ok = bsa_build_success.load(Ordering::Relaxed);
        let bsa_err = bsa_build_fail.load(Ordering::Relaxed);

        if final_failed > 0 {
            warn!(
                "Processing complete: {} succeeded, {} failed",
                final_success, final_failed
            );
        }

        let final_errors = take_errors(errors);

        Ok(ProcessingStats {
            success: final_success,
            failed: final_failed,
            bsa_success: bsa_ok,
            bsa_failed: bsa_err,
            errors: final_errors,
            memory: None,
            timings: None,
        })
    }
}
