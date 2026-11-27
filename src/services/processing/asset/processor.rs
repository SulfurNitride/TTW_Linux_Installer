use anyhow::{Context, Result};
use rayon::prelude::*;
use std::collections::HashMap;
use std::fs;
use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Instant;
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

    /// Order source BSAs so output archives complete as early as possible.
    ///
    /// Sources are visited largest first, but whenever a source feeds an output
    /// archive, that archive's other sources are processed immediately after
    /// it. Small sources that complete a large output therefore no longer wait
    /// until the very end of the run.
    fn plan_source_order(
        bsa_assets: &HashMap<PathBuf, Vec<&Asset>>,
        is_target: impl Fn(i32) -> bool,
    ) -> Vec<PathBuf> {
        let size_of: HashMap<&PathBuf, u64> = bsa_assets
            .keys()
            .map(|p| (p, fs::metadata(p).map(|m| m.len()).unwrap_or(0)))
            .collect();
        let by_size = |paths: &mut Vec<&PathBuf>| {
            paths.sort_by(|a, b| size_of[b].cmp(&size_of[a]).then_with(|| a.cmp(b)))
        };

        let mut targets_of: HashMap<&PathBuf, Vec<i32>> = HashMap::new();
        let mut sources_of: HashMap<i32, Vec<&PathBuf>> = HashMap::new();
        for (path, assets) in bsa_assets {
            let mut targets: Vec<i32> = assets
                .iter()
                .map(|a| a.target_loc)
                .filter(|t| is_target(*t))
                .collect();
            targets.sort_unstable();
            targets.dedup();
            for t in &targets {
                sources_of.entry(*t).or_default().push(path);
            }
            targets_of.insert(path, targets);
        }
        for sources in sources_of.values_mut() {
            by_size(sources);
        }

        let mut roots: Vec<&PathBuf> = bsa_assets.keys().collect();
        by_size(&mut roots);

        let mut order = Vec::with_capacity(roots.len());
        let mut seen = std::collections::HashSet::new();
        let mut stack: Vec<&PathBuf> = Vec::new();
        for root in roots {
            stack.push(root);
            while let Some(path) = stack.pop() {
                if !seen.insert(path) {
                    continue;
                }
                order.push(path.clone());
                // Push in reverse so the largest sibling source is visited next.
                for target in targets_of[path].iter().rev() {
                    for sibling in sources_of[target].iter().rev() {
                        if !seen.contains(sibling) {
                            stack.push(sibling);
                        }
                    }
                }
            }
        }
        order
    }

    /// Process all assets, building each output BSA on a background thread as
    /// soon as every asset destined for it has been processed.
    pub fn process_assets_streaming_with_callback<F>(
        &self,
        assets: &[Asset],
        callback: F,
    ) -> Result<ProcessingStats>
    where
        F: Fn(usize, usize, &str) + Send + Sync,
    {
        use crossbeam_channel::unbounded;

        info!("Using overlapped BSA pipeline with progress callback");
        let total = assets.len();

        // === Step 1: group assets by source and count assets per output BSA ===
        let mut bsa_assets: HashMap<PathBuf, Vec<&Asset>> = HashMap::new();
        let mut dir_assets: Vec<&Asset> = Vec::new();
        let mut remaining: HashMap<i32, AtomicUsize> = HashMap::new();
        let target_locations: std::collections::HashSet<i32> = {
            let writer = self
                .bsa_writer
                .lock()
                .map_err(|_| anyhow::anyhow!("BSA writer lock poisoned"))?;
            writer.bsa_location_indices().into_iter().collect()
        };

        for asset in assets {
            if self.resolver.is_bsa_location(asset.source_loc) {
                match self.resolver.get_bsa_path(asset.source_loc) {
                    Ok(bsa_path) => bsa_assets.entry(bsa_path).or_default().push(asset),
                    Err(_) => dir_assets.push(asset),
                }
            } else {
                dir_assets.push(asset);
            }
            if target_locations.contains(&asset.target_loc) {
                remaining
                    .entry(asset.target_loc)
                    .or_insert_with(|| AtomicUsize::new(0))
                    .fetch_add(1, Ordering::Relaxed);
            }
        }

        let source_order =
            Self::plan_source_order(&bsa_assets, |loc| target_locations.contains(&loc));
        let num_bsas = source_order.len();

        let success = AtomicUsize::new(0);
        let failed = AtomicUsize::new(0);
        let processed = AtomicUsize::new(0);
        let errors: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
        let bsa_build_success = Arc::new(AtomicUsize::new(0));
        let bsa_build_fail = Arc::new(AtomicUsize::new(0));

        // === Background builder: writes each output BSA once it is complete ===
        let (bsa_ready_tx, bsa_ready_rx) = unbounded::<i32>();
        let bsa_builder_handle = {
            let bsa_writer = self.bsa_writer.clone();
            let dest_dir = self.dest_dir.clone();
            let ok = bsa_build_success.clone();
            let fail = bsa_build_fail.clone();
            std::thread::Builder::new()
                .name("bsa-builder".into())
                .spawn(move || {
                    for loc_idx in bsa_ready_rx {
                        let taken = match bsa_writer.lock() {
                            Ok(mut writer) => writer.take_builder(loc_idx),
                            Err(_) => {
                                warn!("BSA writer lock poisoned while building ready archive");
                                fail.fetch_add(1, Ordering::Relaxed);
                                continue;
                            }
                        };
                        let Some((bsa_name, builder)) = taken else {
                            continue;
                        };
                        let started = Instant::now();
                        info!("Building ready BSA: {} ({} files)", bsa_name, builder.file_count());
                        match builder.build(&dest_dir.join(&bsa_name)) {
                            Ok(()) => {
                                ok.fetch_add(1, Ordering::Relaxed);
                                info!(
                                    "Built ready BSA: {} in {:.1}s",
                                    bsa_name,
                                    started.elapsed().as_secs_f64()
                                );
                            }
                            Err(e) => {
                                warn!("BSA build failed: {} - {:#}", bsa_name, e);
                                fail.fetch_add(1, Ordering::Relaxed);
                            }
                        }
                    }
                })
                .context("Failed to spawn BSA builder thread")?
        };

        // Called exactly once per asset, whether it succeeded or failed, so a
        // failed asset never holds its output archive back until the end.
        let finish = |asset: &Asset, result: Result<()>, phase: &str| {
            match result {
                Ok(()) => {
                    success.fetch_add(1, Ordering::Relaxed);
                }
                Err(e) => {
                    failed.fetch_add(1, Ordering::Relaxed);
                    let error_msg = format!("{} (op={}): {:#}", asset.source_path, asset.op_type, e);
                    warn!("Asset failed: {}", error_msg);
                    push_limited_error(&errors, error_msg, 100);
                }
            }
            if let Some(counter) = remaining.get(&asset.target_loc) {
                if counter.fetch_sub(1, Ordering::AcqRel) == 1 {
                    let _ = bsa_ready_tx.send(asset.target_loc);
                }
            }
            let current = processed.fetch_add(1, Ordering::Relaxed) + 1;
            if current.is_multiple_of(100) || current <= 5 || current == total {
                callback(current, total, phase);
            }
        };

        // === Step 2: open every source BSA and queue all work in planned order ===
        // Memory maps are cheap, so all archives are opened up front and their
        // files go into one queue. Workers pull from it in order (par_bridge),
        // which keeps every core busy across archive boundaries instead of
        // idling at the end of each archive, while still finishing output
        // archives roughly in the planned order.
        use ba2::tes4::{
            Archive as TesArchive, ArchiveOptions, File as TesFile, FileCompressionOptions,
        };
        use ba2::{ByteSlice, Reader as BsaReader};
        use rayon::iter::ParallelBridge;

        struct OpenSource {
            phase: String,
            archive: TesArchive<'static>,
            options: FileCompressionOptions,
        }
        let mut opened: Vec<(OpenSource, &Vec<&Asset>)> = Vec::with_capacity(num_bsas);
        for (bsa_idx, bsa_path) in source_order.iter().enumerate() {
            let assets_for_bsa = &bsa_assets[bsa_path];
            let bsa_name = bsa_path
                .file_name()
                .map(|n| n.to_string_lossy().to_string())
                .unwrap_or_else(|| "unknown".to_string());
            let phase = format!("BSA {}/{}: {}", bsa_idx + 1, num_bsas, bsa_name);
            match TesArchive::read(bsa_path.as_path()) {
                Ok((archive, options)) => {
                    let options: ArchiveOptions = options;
                    opened.push((
                        OpenSource {
                            phase,
                            archive,
                            options: FileCompressionOptions::from(&options),
                        },
                        assets_for_bsa,
                    ));
                }
                Err(e) => {
                    for asset in assets_for_bsa {
                        finish(
                            asset,
                            Err(anyhow::anyhow!("failed to open {}: {}", bsa_name, e)),
                            &phase,
                        );
                    }
                }
            }
        }

        enum Work<'a> {
            Loose(&'a Asset),
            Packed {
                source: usize,
                file: &'a TesFile<'static>,
                assets: Vec<&'a Asset>,
            },
        }

        // Loose-file and MPI assets go first: they are cheap (MPI data is
        // already in memory), include the large ESM patches, and three TTW
        // output archives depend on them.
        let mut work: Vec<Work> = dir_assets.iter().map(|asset| Work::Loose(asset)).collect();
        for (source, (open, assets_for_bsa)) in opened.iter().enumerate() {
            let mut path_to_assets: HashMap<String, Vec<&Asset>> = HashMap::new();
            for asset in assets_for_bsa.iter() {
                let normalized = asset.source_path.replace('/', "\\").to_lowercase();
                path_to_assets.entry(normalized).or_default().push(asset);
            }

            for (dir_key, folder) in open.archive.iter() {
                if path_to_assets.is_empty() {
                    break;
                }
                let dir_name = String::from_utf8_lossy(dir_key.name().as_bytes()).to_lowercase();
                for (file_key, file) in folder.iter() {
                    let file_name =
                        String::from_utf8_lossy(file_key.name().as_bytes()).to_lowercase();
                    let full_path = if dir_name.is_empty() || dir_name == "." {
                        file_name
                    } else {
                        format!("{}\\{}", dir_name, file_name)
                    };
                    if let Some(assets) = path_to_assets.remove(&full_path) {
                        work.push(Work::Packed {
                            source,
                            file,
                            assets,
                        });
                    }
                }
            }

            // Files the manifest expects but the archive lacks used to be
            // skipped silently; report them as failures.
            for (path, assets_missing) in path_to_assets {
                for asset in assets_missing {
                    finish(
                        asset,
                        Err(anyhow::anyhow!("{} not found in source archive", path)),
                        &open.phase,
                    );
                }
            }
        }

        callback(
            processed.load(Ordering::Relaxed),
            total,
            &format!("Processing {} files from {} archives...", work.len(), opened.len()),
        );

        work.into_iter().par_bridge().for_each(|item| match item {
            Work::Loose(asset) => {
                finish(
                    asset,
                    self.process_asset(asset),
                    "Processing package and loose files",
                );
            }
            Work::Packed {
                source,
                file,
                assets,
            } => {
                let open = &opened[source].0;
                let decompressed;
                let data: &[u8] = if file.is_decompressed() {
                    file.as_bytes()
                } else {
                    match file.decompress(&open.options) {
                        Ok(d) => {
                            decompressed = d;
                            decompressed.as_bytes()
                        }
                        Err(e) => {
                            for asset in assets {
                                finish(
                                    asset,
                                    Err(anyhow::anyhow!("decompression failed: {}", e)),
                                    &open.phase,
                                );
                            }
                            return;
                        }
                    }
                };

                for asset in assets {
                    let result = if asset.op_type == OpType::Copy as i32 {
                        self.copy_bsa_file(asset, file, data)
                    } else {
                        self.process_asset_with_data(asset, data)
                    };
                    finish(asset, result, &open.phase);
                }
            }
        });
        drop(opened);

        // === Step 3: build anything not already built ===
        drop(bsa_ready_tx);
        bsa_builder_handle
            .join()
            .map_err(|_| anyhow::anyhow!("BSA builder thread panicked"))?;

        loop {
            let next = {
                let mut writer = self
                    .bsa_writer
                    .lock()
                    .map_err(|_| anyhow::anyhow!("BSA writer lock poisoned"))?;
                let key = writer
                    .bsa_location_indices()
                    .into_iter()
                    .find(|idx| writer.file_count(*idx).unwrap_or(0) > 0);
                key.and_then(|idx| writer.take_builder(idx))
            };
            let Some((bsa_name, builder)) = next else {
                break;
            };
            callback(
                processed.load(Ordering::Relaxed),
                total,
                &format!(
                    "Building remaining BSA: {} ({} files)",
                    bsa_name,
                    builder.file_count()
                ),
            );
            match builder.build(&self.dest_dir.join(&bsa_name)) {
                Ok(()) => {
                    bsa_build_success.fetch_add(1, Ordering::Relaxed);
                }
                Err(e) => {
                    warn!("BSA build failed: {} - {:#}", bsa_name, e);
                    bsa_build_fail.fetch_add(1, Ordering::Relaxed);
                }
            }
        }

        let final_success = success.load(Ordering::Relaxed);
        let final_failed = failed.load(Ordering::Relaxed);
        if final_failed > 0 {
            warn!(
                "Processing complete: {} succeeded, {} failed",
                final_success, final_failed
            );
        }

        Ok(ProcessingStats {
            success: final_success,
            failed: final_failed,
            bsa_success: bsa_build_success.load(Ordering::Relaxed),
            bsa_failed: bsa_build_fail.load(Ordering::Relaxed),
            errors: take_errors(errors),
            memory: None,
            timings: None,
        })
    }
}
