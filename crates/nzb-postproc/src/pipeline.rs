//! Post-processing pipeline orchestrator.
//!
//! Stages:
//! - **Verify** — native PAR2 verification (skipped when all articles arrived
//!   and neither the download nor its in-flight slice map calls for a check)
//! - **Repair** — native PAR2 repair when files are damaged
//! - **Extract** — unpack RAR, 7z, ZIP archives
//! - **Cleanup** — remove archive/par2 files

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Instant;

use nzb_core::models::{JobFailureCode, SliceMapSummary, StageResult, StageStatus};
use nzb_core::sidecar::is_sidecar_name;
use tracing::{debug, error, info, warn};

use crate::content_check::{self, ContentCheckConfig};
use crate::detect::{
    ArchiveType, find_archives, find_cleanup_files, find_par2_files, is_par2_volume,
    label_unnamed_par2_files,
};
use crate::fold_repair::repair_from_fold;
use crate::inflight::{VerifySource, map_fits, verify_set};
use crate::par2::par2_repair;
use crate::resources::PostProcResourcePool;
use crate::unpack::{
    ArchivePasswordRequired, UnpackResult, extract_7z, extract_rar, extract_tar,
    extract_zip_with_password,
};
use nzb_decode::SharedFold;

fn increment_counter(name: &'static str) {
    opentelemetry::global::meter_provider()
        .meter("rustnzb")
        .u64_counter(name)
        .build()
        .add(1, &[]);
}

/// One observation of `rustnzb.stage.duration` for `stage`, in seconds. The
/// histogram is built once; the global meter is a noop until `main` installs a
/// provider, so this is safe to call from tests.
fn record_stage(stage: &'static str, seconds: f64) {
    use opentelemetry::KeyValue;
    use opentelemetry::metrics::Histogram;
    static H: std::sync::OnceLock<Histogram<f64>> = std::sync::OnceLock::new();
    H.get_or_init(|| {
        opentelemetry::global::meter("rustnzb")
            .f64_histogram("rustnzb.stage.duration")
            .with_unit("s")
            .with_description("Wall or cumulative time per download stage")
            .build()
    })
    .record(seconds, &[KeyValue::new("stage", stage)]);
}

/// Outcome of the combined verify+repair spawn_blocking task.
/// Keeps VerifyResult (which is !Send) on the blocking thread, then returns
/// only Send-safe data back to the async context.
enum VerifyRepairOutcome {
    AllCorrect {
        intact_count: usize,
        verify: VerifyNote,
    },
    Damaged {
        verify: VerifyNote,
        repair: RepairNote,
        intact: usize,
        damaged: usize,
        missing: usize,
        blocks_needed: u32,
        blocks_available: u32,
        /// Every damaged or missing file is a sidecar and other files are
        /// intact, so a failed repair leaves the content usable.
        sidecars_only: bool,
        repair_result: Result<rust_par2::RepairResult, rust_par2::RepairError>,
    },
}

/// Parse every distinct PAR2 recovery set present in `paths`.
///
/// Every PAR2 file of a set carries the same file and slice metadata, so the
/// small index files are read first. Volumes (`*.volNNN+NNN.par2`) are large
/// and are only read for a set none of whose files gave complete metadata: a
/// post may ship without an index, or with a damaged one. They are read in
/// turn until the set is complete, and what each one still carries is merged.
///
/// Files describing the same recovery set are collapsed by `recovery_set_id`.
/// A job that carries two independently posted releases yields two sets.
/// Failures are collected so the caller can report them without aborting the
/// other sets. This reads whole files, so call it from a blocking thread.
fn parse_par2_sets(paths: &[PathBuf]) -> ParsedPar2Sets {
    let mut sets: Vec<rust_par2::Par2FileSet> = Vec::new();
    let mut errors = Vec::new();
    // Names (without `.volNNN+NNN.par2`) whose metadata is complete.
    let mut complete_names = HashSet::new();
    let (volumes, indexes): (Vec<_>, Vec<_>) = paths
        .iter()
        .map(|path| (path, par2_set_name(path)))
        .partition(|(path, _)| {
            path.file_name()
                .and_then(|name| name.to_str())
                .is_some_and(|name| is_par2_volume(&name.to_ascii_lowercase()))
        });
    let mut index_ids = HashSet::new();
    for (path, name) in indexes {
        match rust_par2::parse(path) {
            Ok(set) => {
                index_ids.insert(set.recovery_set_id);
                if merge_par2_set(&mut sets, set) {
                    complete_names.insert(name);
                }
            }
            Err(error) => errors.push(format!("{}: {error}", path.display())),
        }
    }
    for (path, name) in volumes {
        if complete_names.contains(&name) {
            continue;
        }
        match rust_par2::parse(path) {
            Ok(set) => {
                if merge_par2_set(&mut sets, set) {
                    complete_names.insert(name);
                }
            }
            Err(error) => errors.push(format!("{}: {error}", path.display())),
        }
    }
    // Incomplete metadata from volumes alone would vouch for files it does
    // not mention. An incomplete index is still used, as it always was.
    let found = sets.len();
    let mut unsafe_names = false;
    sets.retain(|set| {
        let problem = if !par2_names_stay_in_job(set) {
            unsafe_names = true;
            "PAR2 metadata names a file outside the download folder"
        } else if !index_ids.contains(&set.recovery_set_id) && !par2_set_is_complete(set) {
            "PAR2 volumes carry incomplete file metadata"
        } else {
            return true;
        };
        warn!("Recovery set not used: {problem}");
        errors.insert(0, problem.to_string());
        false
    });
    ParsedPar2Sets {
        rejected: found - sets.len(),
        unsafe_names,
        sets,
        errors,
    }
}

/// What [`parse_par2_sets`] found.
#[derive(Default)]
struct ParsedPar2Sets {
    sets: Vec<rust_par2::Par2FileSet>,
    /// Sets that were readable but can't be trusted to verify the job.
    rejected: usize,
    /// Whether one of them was rejected for its filenames.
    unsafe_names: bool,
    errors: Vec<String>,
}

/// Whether every filename in `set` stays below the job directory. The names
/// come from the post, and both rename and repair write to them.
fn par2_names_stay_in_job(set: &rust_par2::Par2FileSet) -> bool {
    set.files.values().all(|file| {
        Path::new(&file.filename).components().all(|part| {
            matches!(
                part,
                std::path::Component::Normal(_) | std::path::Component::CurDir
            )
        })
    })
}

/// The set name a PAR2 file belongs to, going by its filename.
fn par2_set_name(path: &Path) -> String {
    let name = path
        .file_name()
        .map(|name| name.to_string_lossy().to_ascii_lowercase())
        .unwrap_or_default();
    let stem = name.strip_suffix(".par2").unwrap_or(&name);
    match stem.rfind(".vol") {
        Some(end) if is_par2_volume(&name) => stem[..end].to_string(),
        _ => stem.to_string(),
    }
}

/// Whether `set` describes every file of the recovery set, slices included.
fn par2_set_is_complete(set: &rust_par2::Par2FileSet) -> bool {
    !set.file_order.is_empty()
        && set.slice_size > 0
        && set.file_order.iter().all(|id| {
            set.files
                .get(id)
                .is_some_and(|file| file.slices.len() as u64 == file.size.div_ceil(set.slice_size))
        })
}

/// Add `set` to `sets`, filling gaps when that recovery set is already there.
/// Returns whether the recovery set is now complete.
fn merge_par2_set(sets: &mut Vec<rust_par2::Par2FileSet>, set: rust_par2::Par2FileSet) -> bool {
    let Some(known) = sets
        .iter_mut()
        .find(|known| known.recovery_set_id == set.recovery_set_id)
    else {
        let complete = par2_set_is_complete(&set);
        sets.push(set);
        return complete;
    };
    if known.file_order.is_empty() {
        known.file_order = set.file_order;
    }
    for (id, file) in set.files {
        match known.files.entry(id) {
            std::collections::hash_map::Entry::Vacant(entry) => {
                entry.insert(file);
            }
            std::collections::hash_map::Entry::Occupied(mut entry) => {
                if entry.get().slices.is_empty() {
                    entry.get_mut().slices = file.slices;
                }
            }
        }
    }
    par2_set_is_complete(known)
}

/// How one recovery set was verified, for its stage result (WI-147).
#[derive(Debug, Clone, Copy)]
struct VerifyNote {
    source: VerifySource,
    bytes_skipped: u64,
    seconds: f64,
}

impl VerifyNote {
    /// Suffix for the Verify stage message, parsed by benchnzb:
    /// `[verify: in-flight, 5368709120 bytes not re-read]`.
    fn tag(&self) -> String {
        format!(
            " [verify: {}, {} bytes not re-read, {:.3}s]",
            self.source.as_str(),
            self.bytes_skipped,
            self.seconds
        )
    }
}

/// How one recovery set was repaired, for its stage result (WI-148).
#[derive(Debug, Clone)]
struct RepairNote {
    /// `fold` when solved from the in-flight fold, `disk` otherwise.
    path: &'static str,
    /// Why the fold was not used, when it was offered and refused.
    fallback: Option<String>,
    /// Intact slices read from disk by the repair itself.
    slices_read: usize,
    seconds: f64,
}

impl RepairNote {
    /// Suffix for the Repair stage message, parsed by benchnzb:
    /// `[repair: fold, 3 slices read, 0.012s]`.
    fn tag(&self) -> String {
        let fallback = self
            .fallback
            .as_ref()
            .map(|r| format!(", fold refused: {r}"))
            .unwrap_or_default();
        format!(
            " [repair: {}, {} slices read, {:.3}s{fallback}]",
            self.path, self.slices_read, self.seconds
        )
    }
}

/// Pick the in-flight slice map for each set. The map carries no recovery set
/// id, so it is matched by slice count, and only when exactly one set fits.
///
/// A set in which files share their start gets none. The map goes by PAR2
/// position, and the download may have put such a file in another position than
/// the name it got here, so its damage could be repaired in the wrong file.
fn maps_for_sets<'a>(
    file_sets: &[rust_par2::Par2FileSet],
    config: &'a PostProcConfig,
) -> Vec<Option<&'a SliceMapSummary>> {
    let map = config
        .slice_map
        .as_ref()
        .filter(|_| config.trust_inflight_verify);
    let fits: Vec<bool> = file_sets
        .iter()
        .map(|set| map.is_some_and(|m| map_fits(set, m)))
        .collect();
    let unique = fits.iter().filter(|f| **f).count() == 1;
    fits.into_iter()
        .zip(file_sets)
        .map(|(fit, set)| map.filter(|_| fit && unique && !files_share_start(set)))
        .collect()
}

/// Whether two files of `set` have the same hash of their first 16 KiB.
fn files_share_start(set: &rust_par2::Par2FileSet) -> bool {
    let mut seen = HashSet::new();
    set.files.values().any(|file| !seen.insert(file.hash_16k))
}

/// Verify one recovery set and, if it is damaged, attempt a native repair using
/// the pre-computed verify result (no redundant second verification pass).
///
/// With a slice map, files the map decides are not read (WI-147). The repair
/// then skips its own re-verification pass too: the map came from per-slice
/// MD5s, and a disk-verified set keeps the post-repair check.
fn verify_repair_set(
    file_set: &rust_par2::Par2FileSet,
    dir: &Path,
    map: Option<&SliceMapSummary>,
    fold: Option<&SharedFold>,
) -> VerifyRepairOutcome {
    let started = Instant::now();
    let set_verify = verify_set(file_set, dir, map);
    let verify = VerifyNote {
        source: set_verify.source,
        bytes_skipped: set_verify.bytes_skipped,
        seconds: started.elapsed().as_secs_f64(),
    };
    let verify_result = set_verify.result;
    if verify_result.all_correct() {
        return VerifyRepairOutcome::AllCorrect {
            intact_count: verify_result.intact.len(),
            verify,
        };
    }

    let intact = verify_result.intact.len();
    let damaged = verify_result.damaged.len();
    let missing = verify_result.missing.len();
    let blocks_needed = verify_result.blocks_needed();
    let blocks_available = verify_result.recovery_blocks_available;
    let sidecars_only = verify_result
        .damaged
        .iter()
        .map(|file| &file.filename)
        .chain(verify_result.missing.iter().map(|file| &file.filename))
        .all(|name| is_sidecar_name(name))
        && verify_result
            .intact
            .iter()
            .any(|file| !is_sidecar_name(&file.filename));
    info!(
        intact,
        damaged,
        missing,
        blocks_needed,
        "Native PAR2 verify: damage detected, attempting native repair"
    );
    let started = Instant::now();
    let mut fallback = None;
    if let Some(fold) = fold
        && blocks_needed <= blocks_available
    {
        match repair_from_fold(file_set, dir, &verify_result, fold) {
            Ok(done) => {
                // A disk-verified set keeps the post-repair check.
                let checked = verify.source != VerifySource::Disk || {
                    let after = rust_par2::verify(file_set, dir);
                    after.all_correct()
                };
                if checked {
                    return VerifyRepairOutcome::Damaged {
                        verify,
                        repair: RepairNote {
                            path: "fold",
                            fallback: None,
                            slices_read: done.slices_read_at_solve,
                            seconds: started.elapsed().as_secs_f64(),
                        },
                        intact,
                        damaged,
                        missing,
                        blocks_needed,
                        blocks_available,
                        sidecars_only,
                        repair_result: Ok(rust_par2::RepairResult {
                            success: true,
                            blocks_repaired: done.blocks_repaired,
                            files_repaired: done.files_repaired,
                            message: format!(
                                "All files repaired from the in-flight fold ({} blocks)",
                                done.blocks_repaired
                            ),
                        }),
                    };
                }
                warn!("Fold repair did not verify; repairing from disk");
                fallback = Some("post-repair verify failed".to_string());
            }
            Err(e) => {
                info!("In-flight repair fold not usable, repairing from disk: {e}");
                fallback = Some(e.to_string());
            }
        }
    }
    let started = Instant::now();
    let repair_result = if verify.source == VerifySource::Disk {
        rust_par2::repair_from_verify(file_set, dir, &verify_result)
    } else {
        rust_par2::repair_from_verify_no_reverify(file_set, dir, &verify_result)
    };
    let repair = RepairNote {
        path: "disk",
        fallback,
        // The disk path reads every intact slice of the set.
        slices_read: file_set
            .files
            .values()
            .map(|f| f.size.div_ceil(file_set.slice_size.max(1)) as usize)
            .sum::<usize>()
            .saturating_sub(blocks_needed as usize),
        seconds: started.elapsed().as_secs_f64(),
    };
    VerifyRepairOutcome::Damaged {
        verify,
        repair,
        intact,
        damaged,
        missing,
        blocks_needed,
        blocks_available,
        sidecars_only,
        repair_result,
    }
}

/// Count a set's verify source and the data bytes it did not re-read.
fn record_verify(note: &VerifyNote) {
    let meter = opentelemetry::global::meter_provider().meter("rustnzb");
    let source = opentelemetry::KeyValue::new("source", note.source.as_str());
    meter
        .u64_counter("rustnzb.par2.verify_sets")
        .with_description("PAR2 recovery sets verified, by where the verdicts came from")
        .build()
        .add(1, std::slice::from_ref(&source));
    meter
        .u64_counter("rustnzb.par2.verify_bytes_skipped")
        .with_unit("By")
        .with_description("Data-file bytes the in-flight slice map spared the verify pass")
        .build()
        .add(note.bytes_skipped, &[source]);
}

/// Final result of the complete post-processing pipeline.
#[derive(Debug)]
pub struct PostProcResult {
    /// Whether all stages completed successfully.
    pub success: bool,
    /// Results from each stage that was attempted.
    pub stages: Vec<StageResult>,
    /// Error message if the pipeline failed.
    pub error: Option<String>,
    /// Typed terminal failure code when the pipeline failed.
    pub failure_code: Option<JobFailureCode>,
    /// The password that opened the job's archives, when one was needed
    /// other than [`PostProcConfig::password`].
    pub password: Option<String>,
}

/// Configuration for the post-processing pipeline.
#[derive(Debug, Clone)]
pub struct PostProcConfig {
    /// Remove par2 and archive files after successful extraction.
    pub cleanup_after_extract: bool,
    /// Whether cleanup removes the archive volumes it extracted. When false
    /// (SABnzbd `pp=2`, "+Unpack" without "+Delete") the archives are kept
    /// and cleanup only removes PAR2 files and the category's cleanup
    /// patterns / unwanted extensions.
    pub delete_archives: bool,
    /// Directory where extracted files should be placed.
    /// If None, extracts into the job directory itself.
    pub output_dir: Option<PathBuf>,
    /// Number of articles that failed during download.
    /// When 0, par2 verification is skipped (files are known-good).
    /// When > 0, `par2 repair` is run directly (which verifies + repairs
    /// in a single pass), avoiding the redundant verify-then-repair double-scan.
    pub articles_failed: usize,
    /// Verify against PAR2 even when no article failed. Set when the download
    /// cannot vouch for where every byte went: segments overlapped, or a
    /// resumed job has no record of its earlier writes. Each article's CRC
    /// says nothing about the offset it was written at.
    pub verify_required: bool,
    /// Failed articles belonging to source/content files. PAR2 volume
    /// failures do not make an otherwise intact archive unextractable.
    pub content_articles_failed: usize,
    /// Failed articles belonging to sidecars (see [`nzb_core::sidecar`]).
    /// Counted in `articles_failed`, not in `content_articles_failed`.
    pub sidecar_articles_failed: usize,
    /// When true, the extract stage is skipped because direct unpack already
    /// handled RAR extraction during the download phase.
    pub skip_extract: bool,
    /// Optional archive password (from NZB metadata or indexer API).
    pub password: Option<String>,
    /// Passwords to try, in order, when an archive needs one that
    /// [`password`](Self::password) does not supply.
    pub password_candidates: Vec<String>,
    /// Maximum archive nesting depth processed automatically. Zero permits
    /// the outer archive only; the default handles five nested layers.
    pub max_nested_archive_depth: u8,
    /// In-flight PAR2 slice verdicts from the download (WI-147). When set and
    /// trusted, files it fully decides are not re-read to verify.
    pub slice_map: Option<SliceMapSummary>,
    /// `par2.trust_inflight_verify`: false forces the full disk verify pass
    /// even when a slice map is present.
    pub trust_inflight_verify: bool,
    /// The download's in-flight repair fold (WI-148). Used for the set the
    /// slice map was matched to; any shortfall falls back to disk repair.
    pub repair_fold: Option<SharedFold>,
    /// Video sanity check run after extraction (rustnzb#369). On by default.
    pub content_check: ContentCheckConfig,
}

impl Default for PostProcConfig {
    fn default() -> Self {
        Self {
            cleanup_after_extract: true,
            delete_archives: true,
            output_dir: None,
            articles_failed: 0,
            verify_required: false,
            content_articles_failed: 0,
            sidecar_articles_failed: 0,
            skip_extract: false,
            password: None,
            password_candidates: Vec::new(),
            max_nested_archive_depth: 5,
            slice_map: None,
            trust_inflight_verify: true,
            repair_fold: None,
            content_check: ContentCheckConfig::default(),
        }
    }
}

/// Run the full post-processing pipeline on a completed job directory.
///
/// Stages executed in order:
/// 1. **Verify** — par2 verification
/// 2. **Repair** — par2 repair (only if verify found issues)
/// 3. **Extract** — unpack RAR, 7z, ZIP archives
/// 4. **Check** — video content sanity check (if enabled)
/// 5. **Cleanup** — remove archive/par2 files (if configured)
pub async fn run_pipeline(job_dir: &Path, config: &PostProcConfig) -> PostProcResult {
    run_pipeline_with_resources(job_dir, config, None).await
}

/// Run the pipeline under optional shared stage-specific resource gates.
///
/// This additive entry point keeps [`PostProcConfig`] source-compatible for
/// library consumers while allowing applications to coordinate independent
/// jobs through one [`PostProcResourcePool`].
pub async fn run_pipeline_with_resources(
    job_dir: &Path,
    config: &PostProcConfig,
    resources: Option<&Arc<PostProcResourcePool>>,
) -> PostProcResult {
    run_pipeline_with_cleanup(job_dir, config, resources, &[], &[]).await
}

/// Run the pipeline with optional category cleanup rules.
pub async fn run_pipeline_with_cleanup(
    job_dir: &Path,
    config: &PostProcConfig,
    resources: Option<&Arc<PostProcResourcePool>>,
    cleanup_patterns: &[String],
    unwanted_extensions: &[String],
) -> PostProcResult {
    run_stages(
        job_dir,
        config,
        resources,
        cleanup_patterns,
        unwanted_extensions,
        true,
        true,
    )
    .await
}

/// Run extraction, content check, and cleanup without PAR2 verification or repair.
///
/// This is RustNZB's unpack-only post-processing level (`pp=2`): archives are
/// extracted directly without verifying or repairing PAR2 sets.
pub async fn run_unpack_pipeline(
    job_dir: &Path,
    config: &PostProcConfig,
    resources: Option<&Arc<PostProcResourcePool>>,
    cleanup_patterns: &[String],
    unwanted_extensions: &[String],
) -> PostProcResult {
    run_stages(
        job_dir,
        config,
        resources,
        cleanup_patterns,
        unwanted_extensions,
        false,
        true,
    )
    .await
}

/// Run PAR2 verification, repair, and PAR2 cleanup without extraction.
///
/// This is SABnzbd's "repair only" post-processing level (`pp=1`): the
/// archives themselves are the job's output, so they are neither unpacked
/// nor removed, while PAR2 index and recovery files are cleaned up after
/// a successful repair.
pub async fn run_repair_pipeline(
    job_dir: &Path,
    config: &PostProcConfig,
    resources: Option<&Arc<PostProcResourcePool>>,
) -> PostProcResult {
    run_stages(job_dir, config, resources, &[], &[], true, false).await
}

async fn run_stages(
    job_dir: &Path,
    config: &PostProcConfig,
    resources: Option<&Arc<PostProcResourcePool>>,
    cleanup_patterns: &[String],
    unwanted_extensions: &[String],
    repair: bool,
    unpack: bool,
) -> PostProcResult {
    let mut stages: Vec<StageResult> = Vec::new();
    let mut pipeline_ok = true;
    let mut failure_code = None;

    info!(dir = %job_dir.display(), "Starting post-processing pipeline");

    // ------------------------------------------------------------------
    // Stage 1: Native PAR2 verification
    // ------------------------------------------------------------------
    if repair {
        run_par2_stage(
            job_dir,
            config,
            resources,
            &mut stages,
            &mut pipeline_ok,
            &mut failure_code,
        )
        .await;
    }

    let mut passwords =
        PasswordAttempts::new(config.password.as_deref(), &config.password_candidates);
    // ------------------------------------------------------------------
    // Stage 3: Extract
    // ------------------------------------------------------------------
    // Extraction is safe only after verification/repair succeeded (or source
    // content was already known-good). Confirmed unrepaired content damage
    // must not be mistaken for a successful archive.
    let should_extract = unpack && pipeline_ok;
    let mut extracted_archives = Vec::new();
    if should_extract {
        let output_dir = config.output_dir.as_deref().unwrap_or(job_dir);
        // Direct unpack has already extracted the outer archive, but its output
        // can itself contain archives. Scan that directory so a nested archive
        // cannot be silently left behind just because direct unpack was used.
        let source_dir = if config.skip_extract {
            info!("Outer extraction completed by direct unpack; checking for nested archives");
            output_dir
        } else {
            job_dir
        };
        // Direct unpack only handles RAR sets. Any ZIP/7z/TAR posted alongside
        // them is still in the job directory and must be extracted here, or
        // cleanup would delete it without its contents ever reaching output.
        let job_dir_archives: Vec<_> = if config.skip_extract && source_dir != job_dir {
            find_archives(job_dir)
                .into_iter()
                .filter(|(archive_type, _)| *archive_type != ArchiveType::Rar)
                .collect()
        } else {
            Vec::new()
        };
        let _extract_permit = if let Some(resources) = resources {
            Some(resources.acquire_extract().await)
        } else {
            None
        };
        let (result, processed_archives, extract_failure_code) = tracing::Instrument::instrument(
            run_extract_stage(
                source_dir,
                job_dir_archives,
                output_dir,
                &mut passwords,
                config.max_nested_archive_depth,
            ),
            tracing::info_span!("extract"),
        )
        .await;
        extracted_archives = processed_archives;
        if result.status == StageStatus::Failed {
            pipeline_ok = false;
            failure_code = extract_failure_code.or(Some(JobFailureCode::ArchiveInvalid));
        } else if result.status == StageStatus::Success {
            // Extraction succeeded despite verify/repair failure — recover
            pipeline_ok = true;
        }
        stages.push(result);
    }

    // ------------------------------------------------------------------
    // Stage 4: Content check (rustnzb#369)
    // ------------------------------------------------------------------
    // PAR2 only proves the files match what the poster hashed. A fake or
    // broken post can carry a zero-filled video with no container header
    // and still verify, so check the finished videos before reporting the
    // job complete; a failure makes the *arr blocklist the release.
    if pipeline_ok && config.content_check.enabled {
        let stage = run_content_check_stage(job_dir, config).await;
        if stage.status == StageStatus::Failed {
            pipeline_ok = false;
            failure_code = Some(JobFailureCode::ContentInvalid);
        }
        // A skip with nothing to say (no eligible video) is not reported.
        if stage.status != StageStatus::Skipped || stage.message.is_some() {
            stages.push(stage);
        }
    }

    // ------------------------------------------------------------------
    // Stage 5: Cleanup
    // ------------------------------------------------------------------
    if pipeline_ok && config.cleanup_after_extract {
        let cleanup_root = config.output_dir.as_deref().unwrap_or(job_dir);
        let started = Instant::now();
        let result = tracing::info_span!("cleanup").in_scope(|| {
            run_cleanup_stage_with_rules(
                job_dir,
                cleanup_root,
                &extracted_archives,
                cleanup_patterns,
                unwanted_extensions,
                unpack && config.delete_archives,
            )
        });
        record_stage("cleanup", started.elapsed().as_secs_f64());
        stages.push(result);
    }

    let error = if pipeline_ok {
        None
    } else {
        // Collect failure messages from stages
        let msgs: Vec<String> = stages
            .iter()
            .filter(|s| s.status == StageStatus::Failed)
            .filter_map(|s| s.message.clone())
            .collect();
        Some(msgs.join("; "))
    };

    info!(
        success = pipeline_ok,
        stages = stages.len(),
        "Post-processing pipeline finished"
    );

    PostProcResult {
        success: pipeline_ok,
        stages,
        error,
        failure_code: if pipeline_ok {
            None
        } else {
            failure_code.or(Some(JobFailureCode::DownloadFailed))
        },
        password: passwords.listed_password.map(str::to_string),
    }
}

async fn run_par2_stage(
    job_dir: &Path,
    config: &PostProcConfig,
    resources: Option<&Arc<PostProcResourcePool>>,
    stages: &mut Vec<StageResult>,
    pipeline_ok: &mut bool,
    failure_code: &mut Option<JobFailureCode>,
) {
    // Parse the PAR2 index file and verify all files via MD5 hashing.
    // This is pure Rust — no process spawn, no stdout parsing.
    //
    // If all files pass → done (no par2cmdline needed).
    // If files are damaged → attempt native repair.
    //
    // When articles_failed == 0 the files are known-good from CRC checks
    // during yEnc decode, so we skip the expensive MD5 verification pass,
    // unless the download or slice map could not verify the assembled bytes.
    // Obfuscated posts may carry PAR2 files with no `.par2` extension
    // (rustnzb#368); name them by content so the set is found below.
    let labelled = label_unnamed_par2_files(job_dir);
    if labelled > 0 {
        info!(labelled, "Labelled PAR2 files identified by content");
    }
    let par2_files = find_par2_files(job_dir);
    let verify_required = config.verify_required
        || config
            .slice_map
            .as_ref()
            .is_some_and(|map| map.damaged > 0 || map.unknown > 0);

    info!(
        par2_files = par2_files.len(),
        "PAR2 files discovered for post-processing"
    );

    if par2_files.is_empty() {
        if config.content_articles_failed > 0 {
            *pipeline_ok = false;
            *failure_code = Some(JobFailureCode::ArticlesUnavailable);
            stages.push(StageResult {
                name: "Verify".to_string(),
                status: StageStatus::Failed,
                message: Some(format!(
                    "{} content article(s) missing and no PAR2 recovery set is available",
                    config.content_articles_failed
                )),
                duration_secs: 0.0,
            });
        } else {
            stages.push(StageResult {
                name: "Verify".to_string(),
                status: StageStatus::Skipped,
                message: Some("No par2 files found".to_string()),
                duration_secs: 0.0,
            });
        }
    } else {
        let started = Instant::now();
        let ParsedPar2Sets {
            sets: file_sets,
            rejected,
            unsafe_names,
            errors: parse_errors,
        } = match tokio::task::spawn_blocking(move || parse_par2_sets(&par2_files)).await {
            Ok(parsed) => parsed,
            Err(error) => ParsedPar2Sets {
                errors: vec![format!("PAR2 parser stopped: {error}")],
                ..Default::default()
            },
        };
        debug!(
            recovery_sets = file_sets.len(),
            parse_failures = parse_errors.len(),
            "Parsed distinct PAR2 recovery sets"
        );

        if rejected > 0 && !file_sets.is_empty() && (config.articles_failed > 0 || verify_required)
        {
            // The other sets say nothing about the files of this one. Stray
            // volumes may leave a set incomplete in a good download, so that
            // alone is only reported.
            if unsafe_names {
                *pipeline_ok = false;
                *failure_code = Some(JobFailureCode::RepairFailed);
            }
            stages.push(StageResult {
                name: "Verify".to_string(),
                status: if unsafe_names {
                    StageStatus::Failed
                } else {
                    StageStatus::Skipped
                },
                message: Some(format!(
                    "{rejected} recovery set(s) not used: {}",
                    parse_errors
                        .first()
                        .map_or("unusable metadata", String::as_str)
                )),
                duration_secs: started.elapsed().as_secs_f64(),
            });
        }

        if file_sets.is_empty() {
            // Nothing parsed into a usable recovery set (every index file failed
            // to parse). Fall back to main's existing behaviour.
            let error = parse_errors
                .first()
                .map(String::as_str)
                .unwrap_or("no PAR2 index file found");
            if config.articles_failed <= config.sidecar_articles_failed && !verify_required {
                let failures = if config.articles_failed == 0 {
                    "zero article failures"
                } else {
                    "no content article failed"
                };
                stages.push(StageResult {
                    name: "Verify".to_string(),
                    status: StageStatus::Skipped,
                    message: Some(format!("PAR2 parse failed ({error}), but {failures}")),
                    duration_secs: started.elapsed().as_secs_f64(),
                });
            } else if rejected > 0 {
                // Repairing straight from the files would use the same metadata.
                *pipeline_ok = false;
                *failure_code = Some(JobFailureCode::RepairFailed);
                stages.push(StageResult {
                    name: "Verify".to_string(),
                    status: StageStatus::Failed,
                    message: Some(format!("The download can't be verified: {error}")),
                    duration_secs: started.elapsed().as_secs_f64(),
                });
            } else {
                stages.push(StageResult {
                    name: "Verify".to_string(),
                    status: StageStatus::Skipped,
                    message: Some(format!("PAR2 parse failed ({error}), attempting repair")),
                    duration_secs: started.elapsed().as_secs_f64(),
                });
                let repair_result = run_repair_stage(job_dir).await;
                increment_counter(if repair_result.status == StageStatus::Failed {
                    "par2.repair_failure"
                } else {
                    "par2.repair_success"
                });
                if repair_result.status == StageStatus::Failed {
                    *pipeline_ok = false;
                    *failure_code = Some(JobFailureCode::RepairFailed);
                }
                stages.push(repair_result);
            }
        } else if config.articles_failed == 0 && !verify_required {
            // Files are known-good from CRC checks during yEnc decode, so the
            // expensive MD5 verification pass is skipped.
            //
            // PAR2-guided deobfuscation still has to run for every recovery set.
            // Obfuscated posts arrive with meaningless filenames whether or not
            // an article failed, and the PAR2 metadata is the only record of the
            // real names. A *clean* download of an obfuscated post must be
            // deobfuscated too, or it completes with raw volumes on disk — a
            // damaged download self-heals while a healthy one would not (issue
            // #87). Before this, only the first recovery set was ever renamed.
            info!(
                recovery_sets = file_sets.len(),
                "Skipping PAR2 verification — zero article failures (CRC-verified)"
            );
            let file_sets = rename_sets(file_sets, job_dir, false).await;
            stages.push(StageResult {
                name: "Verify".to_string(),
                status: StageStatus::Skipped,
                message: Some(format!(
                    "Skipped — zero article failures (PAR2-guided rename applied to {} recovery set(s))",
                    file_sets.len()
                )),
                duration_secs: started.elapsed().as_secs_f64(),
            });
        } else {
            let _repair_permit = if let Some(resources) = resources {
                Some(resources.acquire_repair().await)
            } else {
                None
            };
            // Deobfuscate before verification so damaged obfuscated posts match
            // their PAR2-expected names. Every distinct recovery set participates.
            let file_sets = rename_sets(file_sets, job_dir, true).await;
            let recovery_set_count = file_sets.len();
            let dir = job_dir.to_path_buf();
            let maps: Vec<Option<SliceMapSummary>> = maps_for_sets(&file_sets, config)
                .into_iter()
                .map(|m| m.cloned())
                .collect();
            let fold = config.repair_fold.clone();
            // Verify (and repair when needed) every set in a single
            // spawn_blocking call. This keeps CPU-intensive work off the async
            // runtime and keeps each non-Send VerifyResult on one thread so the
            // repair can reuse it — no redundant second verification pass.
            let outcomes = tracing::Instrument::instrument(
                tokio::task::spawn_blocking(move || {
                    file_sets
                        .iter()
                        .zip(&maps)
                        .map(|(file_set, map)| {
                            let fold = map.as_ref().and(fold.as_ref());
                            verify_repair_set(file_set, &dir, map.as_ref(), fold)
                        })
                        .collect::<Vec<_>>()
                }),
                tracing::info_span!("par2_verify", recovery_sets = recovery_set_count),
            )
            .await;
            let duration = started.elapsed().as_secs_f64();
            record_stage("par2_verify", duration);

            match outcomes {
                Ok(outcomes) => {
                    for (index, outcome) in outcomes.into_iter().enumerate() {
                        let set_number = index + 1;
                        match outcome {
                            VerifyRepairOutcome::AllCorrect {
                                intact_count,
                                verify,
                            } => {
                                record_verify(&verify);
                                increment_counter("par2.verify_success");
                                info!(
                                    set_number,
                                    recovery_set_count,
                                    files = intact_count,
                                    "Native PAR2 verify: all files correct"
                                );
                                stages.push(StageResult {
                                    name: "Verify".to_string(),
                                    status: StageStatus::Success,
                                    message: Some(format!(
                                        "Recovery set {set_number}/{recovery_set_count}: all {intact_count} files correct{}",
                                        verify.tag()
                                    )),
                                    duration_secs: duration,
                                });
                            }
                            VerifyRepairOutcome::Damaged {
                                verify,
                                repair,
                                intact,
                                damaged,
                                missing,
                                blocks_needed,
                                blocks_available,
                                sidecars_only,
                                repair_result,
                            } => {
                                record_verify(&verify);
                                stages.push(StageResult {
                                    name: "Verify".to_string(),
                                    status: StageStatus::Success,
                                    message: Some(format!(
                                        "Recovery set {set_number}/{recovery_set_count}: {intact} intact, {damaged} damaged, {missing} missing — {blocks_needed} blocks needed{}",
                                        verify.tag()
                                    )),
                                    duration_secs: duration,
                                });
                                match repair_result {
                                    Ok(rust_par2::RepairResult { success: false, .. }) | Err(_)
                                        if sidecars_only && config.content_articles_failed == 0 =>
                                    {
                                        info!(
                                            set_number,
                                            recovery_set_count,
                                            "PAR2 could not repair a sidecar; the content is intact"
                                        );
                                        stages.push(StageResult {
                                            name: "Repair".to_string(),
                                            status: StageStatus::Skipped,
                                            message: Some(format!(
                                                "Recovery set {set_number}/{recovery_set_count}: only release info or checksum files are damaged and could not be repaired; the content is intact"
                                            )),
                                            duration_secs: duration,
                                        });
                                    }
                                    Ok(result) => {
                                        increment_counter(if result.success {
                                            "par2.repair_success"
                                        } else {
                                            "par2.repair_failure"
                                        });
                                        info!(
                                            set_number,
                                            recovery_set_count,
                                            blocks_repaired = result.blocks_repaired,
                                            files_repaired = result.files_repaired,
                                            "Native PAR2 repair complete"
                                        );
                                        if !result.success {
                                            *pipeline_ok = false;
                                            *failure_code = Some(JobFailureCode::RepairFailed);
                                        }
                                        stages.push(StageResult {
                                            name: "Repair".to_string(),
                                            status: if result.success {
                                                StageStatus::Success
                                            } else {
                                                StageStatus::Failed
                                            },
                                            message: Some(format!(
                                                "Recovery set {set_number}/{recovery_set_count}: {}{}",
                                                result.message,
                                                repair.tag()
                                            )),
                                            duration_secs: duration,
                                        });
                                    }
                                    Err(e) => {
                                        increment_counter("par2.repair_failure");
                                        error!(
                                            error = %e,
                                            blocks_needed,
                                            blocks_available,
                                            damaged,
                                            missing,
                                            set_number,
                                            recovery_set_count,
                                            "Native PAR2 repair failed"
                                        );
                                        *pipeline_ok = false;
                                        *failure_code = Some(JobFailureCode::RepairFailed);
                                        stages.push(StageResult {
                                            name: "Repair".to_string(),
                                            status: StageStatus::Failed,
                                            message: Some(format!(
                                                "Recovery set {set_number}/{recovery_set_count}: repair failed: {e}{}",
                                                repair.tag()
                                            )),
                                            duration_secs: duration,
                                        });
                                    }
                                }
                            }
                        }
                    }
                }
                Err(e) => {
                    error!(error = %e, "Verify/repair task panicked");
                    *pipeline_ok = false;
                    *failure_code = Some(JobFailureCode::RepairFailed);
                    stages.push(StageResult {
                        name: "Verify".to_string(),
                        status: StageStatus::Failed,
                        message: Some(format!("Verify task panicked: {e}")),
                        duration_secs: duration,
                    });
                }
            }
        }
    }
}

/// Check the job's finished videos in the job and output directories.
/// Skipped (and not reported) when there is no eligible video.
async fn run_content_check_stage(job_dir: &Path, config: &PostProcConfig) -> StageResult {
    let started = Instant::now();
    let mut dirs = vec![job_dir.to_path_buf()];
    if let Some(output_dir) = config.output_dir.as_ref().filter(|d| *d != job_dir) {
        dirs.push(output_dir.clone());
    }
    let check = config.content_check.clone();
    let report = tokio::task::spawn_blocking(move || {
        let dirs: Vec<&Path> = dirs.iter().map(PathBuf::as_path).collect();
        content_check::check_dirs(&dirs, &check)
    })
    .await;
    let duration_secs = started.elapsed().as_secs_f64();
    record_stage("content_check", duration_secs);
    let report = match report {
        Ok(report) => report,
        Err(e) => {
            // A panic here is a bug in the check, not evidence about the
            // download: report it but do not fail the job.
            error!(error = %e, "Content check task panicked");
            return StageResult {
                name: "Check".to_string(),
                status: StageStatus::Skipped,
                message: Some(format!("Content check did not run: {e}")),
                duration_secs,
            };
        }
    };
    if report.checked == 0 {
        return StageResult {
            name: "Check".to_string(),
            status: StageStatus::Skipped,
            message: None,
            duration_secs,
        };
    }
    if report.failures.is_empty() {
        info!(
            files = report.checked,
            unreadable = report.unreadable,
            "Content check passed"
        );
        let unreadable = if report.unreadable > 0 {
            format!(
                " ({} could not be read and were not checked)",
                report.unreadable
            )
        } else {
            String::new()
        };
        return StageResult {
            name: "Check".to_string(),
            status: StageStatus::Success,
            message: Some(format!(
                "{} video file(s) look valid{unreadable}",
                report.checked - report.unreadable
            )),
            duration_secs,
        };
    }
    let details: Vec<String> = report.failures.iter().map(ToString::to_string).collect();
    warn!(failures = ?details, "Content check failed");
    increment_counter("content_check.failure");
    StageResult {
        name: "Check".to_string(),
        status: StageStatus::Failed,
        message: Some(format!(
            "Video is zero-filled or has an invalid container (likely a fake or broken post): {}",
            details.join("; ")
        )),
        duration_secs,
    }
}

// ---------------------------------------------------------------------------
// PAR2-guided deobfuscation
// ---------------------------------------------------------------------------

/// Rename files on disk to match PAR2 expected filenames.
///
/// Obfuscated Usenet posts often have readable names in NZB subjects but the
/// actual PAR2 metadata references the original obfuscated filenames. This
/// causes PAR2 verify to report all files as "missing" even though they exist.
///
/// This function matches files by MD5 hash of their first 16 KiB (which PAR2
/// stores for each file) and renames them to what PAR2 expects. This is the
/// same approach used by SABnzbd's `decode_par2()`.
///
/// Several PAR2 files can share that hash, such as volumes full of padding.
/// Those are told apart by the slices in which they differ. A file that fits
/// none of them is left alone, unless `guess` is set: then it gets one of the
/// names left over, because its start still says it belongs to the group.
///
/// This reads files, so call it from a blocking thread.
fn rename_to_par2_names(file_set: &rust_par2::Par2FileSet, dir: &Path, guess: bool) {
    // Map expected hash_16k → par2 files, for the files not yet present
    // under their PAR2 name. A set where some files kept their names and
    // others were obfuscated (rustnzb#368) still gets the rest renamed.
    let mut expected: HashMap<[u8; 16], Vec<&rust_par2::Par2File>> = HashMap::new();
    let mut present: HashSet<&str> = HashSet::new();
    for par2_file in file_set.files.values() {
        if dir.join(&par2_file.filename).exists() {
            present.insert(&par2_file.filename);
        } else {
            expected
                .entry(par2_file.hash_16k)
                .or_default()
                .push(par2_file);
        }
    }
    if expected.is_empty() {
        return;
    }

    // Scan all files on disk and try to match by hash_16k
    let entries: Vec<_> = match std::fs::read_dir(dir) {
        Ok(rd) => rd.filter_map(|e| e.ok()).collect(),
        Err(_) => return,
    };

    let mut found: HashMap<[u8; 16], Vec<PathBuf>> = HashMap::new();
    for entry in &entries {
        let path = entry.path();
        if !path.is_file() {
            continue;
        }
        let current_name = match path.file_name().and_then(|n| n.to_str()) {
            Some(n) => n.to_string(),
            None => continue,
        };

        // Skip PAR2 files themselves, and files already under a PAR2 name.
        if current_name.to_lowercase().ends_with(".par2") || present.contains(current_name.as_str())
        {
            continue;
        }

        let hash = match rust_par2::compute_hash_16k(&path) {
            Ok(h) => h,
            Err(_) => continue,
        };

        if expected.contains_key(&hash) {
            found.entry(hash).or_default().push(path);
        }
    }

    let mut renamed = 0u32;
    for (hash, mut paths) in found {
        let mut files = expected.remove(&hash).unwrap_or_default();
        paths.sort();
        files.sort_by(|a, b| a.filename.cmp(&b.filename));
        if files.len() > 1 {
            let slices: Vec<Vec<[u8; 16]>> = files
                .iter()
                .map(|file| file.slices.iter().map(|slice| slice.md5).collect())
                .collect();
            let differing = nzb_core::distinguishing_slices(&slices);
            paths.retain(|path| {
                let Some(index) = match_by_content(path, &files, &differing, file_set.slice_size)
                else {
                    return true;
                };
                renamed += u32::from(rename_to(path, dir, &files.remove(index).filename));
                false
            });
            if !guess {
                continue;
            }
        }
        for (path, file) in paths.iter().zip(files) {
            renamed += u32::from(rename_to(path, dir, &file.filename));
        }
    }

    if renamed > 0 {
        info!(
            renamed,
            "PAR2-guided deobfuscation: renamed files to match PAR2 expected names"
        );
    }
}

/// The index of the file in `files` that the one at `path` equals in size and
/// in every slice listed in `differing`. `None` when comparing them would read
/// more than the limits allow.
fn match_by_content(
    path: &Path,
    files: &[&rust_par2::Par2File],
    differing: &[usize],
    slice_size: u64,
) -> Option<usize> {
    use std::io::{Seek, SeekFrom};

    let bytes = slice_size.checked_mul(differing.len() as u64)?;
    if differing.len() > MAX_IDENTIFY_SLICES || bytes > MAX_IDENTIFY_BYTES {
        return None;
    }
    let mut file = std::fs::File::open(path).ok()?;
    let size = file.metadata().ok()?.len();
    let mut slices = Vec::with_capacity(differing.len());
    for &index in differing {
        let offset = (index as u64).checked_mul(slice_size)?;
        file.seek(SeekFrom::Start(offset)).ok()?;
        slices.push(hash_slice(&mut file, slice_size).ok()?.map(|hash| hash.md5));
    }
    files.iter().position(|known| {
        known.size == size
            && differing
                .iter()
                .zip(&slices)
                .all(|(&index, md5)| known.slices.get(index).map(|slice| slice.md5) == *md5)
    })
}

/// Rename `path` to `par2_name` in `dir` unless that name is taken.
fn rename_to(path: &Path, dir: &Path, par2_name: &str) -> bool {
    let new_path = dir.join(par2_name);
    if new_path.exists() {
        return false;
    }
    if let Err(e) = std::fs::rename(path, &new_path) {
        warn!(
            from = %path.display(),
            to = %par2_name,
            "Failed to rename file to PAR2 expected name: {e}"
        );
        return false;
    }
    debug!(
        from = %path.display(),
        to = %par2_name,
        "Renamed file to match PAR2 metadata"
    );
    true
}

/// Limits on what is read from one file to identify it. The slice size comes
/// from the post, so it can't be trusted to be reasonable.
const MAX_IDENTIFY_SLICES: usize = 64;
const MAX_IDENTIFY_BYTES: u64 = 256 * 1024 * 1024;

/// Rename files that are damaged in their first 16 KiB, which
/// [`rename_to_par2_names`] can't match, by any slice that is still intact.
/// Under its own name such a file counts as missing in full, which needs far
/// more recovery blocks than its damage does (rustnzb#460).
///
/// Only for sets that are verified afterwards. Files that already carry a name
/// from any of `file_sets` are left alone.
fn rename_damaged_to_par2_names(file_sets: &[rust_par2::Par2FileSet], dir: &Path) {
    let missing = |file: &rust_par2::Par2File| !dir.join(&file.filename).exists();
    if !file_sets
        .iter()
        .flat_map(|set| set.files.values())
        .any(missing)
    {
        return;
    }
    let known: HashSet<&str> = file_sets
        .iter()
        .flat_map(|set| set.files.values())
        .map(|file| file.filename.as_str())
        .collect();
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    let mut renamed = 0u32;
    for entry in entries.filter_map(Result::ok).collect::<Vec<_>>() {
        let path = entry.path();
        let Some(name) = path.file_name().and_then(|name| name.to_str()) else {
            continue;
        };
        if !path.is_file() || known.contains(name) || name.to_lowercase().ends_with(".par2") {
            continue;
        }
        let Ok(size) = entry.metadata().map(|metadata| metadata.len()) else {
            continue;
        };
        for set in file_sets {
            // Lost articles can only make a file shorter than it was.
            if !set
                .files
                .values()
                .any(|file| size <= file.size && missing(file))
            {
                continue;
            }
            if let Some(file) = match_by_slice(&path, set)
                && size <= file.size
                && missing(file)
            {
                renamed += u32::from(rename_to(&path, dir, &file.filename));
                break;
            }
        }
    }
    if renamed > 0 {
        info!(renamed, "Renamed damaged files by their intact PAR2 slices");
    }
}

/// The one file in `set` with a slice that is intact, at the same position, in
/// the file at `path`. A slice that several files share, or that repeats a
/// single byte such as a gap left by a lost article, identifies nothing.
fn match_by_slice<'a>(
    path: &Path,
    set: &'a rust_par2::Par2FileSet,
) -> Option<&'a rust_par2::Par2File> {
    if set.slice_size == 0 {
        return None;
    }
    let most_slices = set.files.values().map(|file| file.slices.len()).max()?;
    let affordable = usize::try_from(MAX_IDENTIFY_BYTES / set.slice_size).unwrap_or(usize::MAX);
    let mut file = std::fs::File::open(path).ok()?;
    for index in 0..most_slices.min(MAX_IDENTIFY_SLICES).min(affordable) {
        let SliceHash {
            crc32,
            md5,
            uniform,
        } = hash_slice(&mut file, set.slice_size).ok()??;
        if uniform {
            continue;
        }
        let mut matches = set.files.values().filter(|file| {
            file.slices
                .get(index)
                .is_some_and(|slice| slice.crc32 == crc32 && slice.md5 == md5)
        });
        if let (Some(only), None) = (matches.next(), matches.next()) {
            return Some(only);
        }
    }
    None
}

struct SliceHash {
    crc32: u32,
    md5: [u8; 16],
    /// Every byte read was the same.
    uniform: bool,
}

/// Hash the next slice of `file`, zero-padded to `slice_size` as PAR2 does,
/// without holding it in memory. `None` at the end of the file.
fn hash_slice(file: &mut std::fs::File, slice_size: u64) -> std::io::Result<Option<SliceHash>> {
    use md5::{Digest, Md5};
    use std::io::Read;

    let mut buffer = vec![0u8; 64 * 1024];
    let (mut crc32, mut md5) = (crc32fast::Hasher::new(), Md5::new());
    let mut remaining = slice_size;
    let mut first = None;
    let mut uniform = true;
    while remaining > 0 {
        let want = usize::try_from(remaining).map_or(buffer.len(), |n| n.min(buffer.len()));
        let read = file.read(&mut buffer[..want])?;
        if read == 0 {
            break;
        }
        let first = *first.get_or_insert(buffer[0]);
        uniform = uniform && buffer[..read].iter().all(|byte| *byte == first);
        crc32.update(&buffer[..read]);
        md5.update(&buffer[..read]);
        remaining -= read as u64;
    }
    if first.is_none() {
        return Ok(None);
    }
    buffer.fill(0);
    while remaining > 0 {
        let pad = usize::try_from(remaining).map_or(buffer.len(), |n| n.min(buffer.len()));
        crc32.update(&buffer[..pad]);
        md5.update(&buffer[..pad]);
        remaining -= pad as u64;
    }
    Ok(Some(SliceHash {
        crc32: crc32.finalize(),
        md5: md5.finalize().into(),
        uniform,
    }))
}

/// Give the files of every set their PAR2 names, on a blocking thread.
/// `damaged` also names files that are damaged at the start or can only be
/// guessed; use it only when the sets are verified afterwards.
async fn rename_sets(
    file_sets: Vec<rust_par2::Par2FileSet>,
    dir: &Path,
    damaged: bool,
) -> Vec<rust_par2::Par2FileSet> {
    let file_sets = Arc::new(file_sets);
    let (sets, dir) = (Arc::clone(&file_sets), dir.to_path_buf());
    let renamed = tokio::task::spawn_blocking(move || {
        for file_set in sets.iter() {
            rename_to_par2_names(file_set, &dir, false);
        }
        if damaged {
            rename_damaged_to_par2_names(&sets, &dir);
            // Only once every file that can be identified has its name, and
            // only here: nothing would catch a wrong guess without verifying.
            for file_set in sets.iter() {
                rename_to_par2_names(file_set, &dir, true);
            }
        }
    })
    .await;
    if let Err(error) = renamed {
        warn!("PAR2-guided rename stopped: {error}");
    }
    Arc::unwrap_or_clone(file_sets)
}

// ---------------------------------------------------------------------------
// Internal stage runners
// ---------------------------------------------------------------------------

/// Repair stage when we don't have a pre-computed verify result.
/// Uses par2_repair which does its own parse + verify + repair.
async fn run_repair_stage(job_dir: &Path) -> StageResult {
    let start = Instant::now();
    let par2_files = find_par2_files(job_dir);

    if par2_files.is_empty() {
        return StageResult {
            name: "Repair".to_string(),
            status: StageStatus::Skipped,
            message: Some("No par2 files found".to_string()),
            duration_secs: start.elapsed().as_secs_f64(),
        };
    }

    let index_par2 = &par2_files[0];
    info!(file = %index_par2.display(), "Running native par2 repair");

    match par2_repair(index_par2).await {
        Ok(result) => {
            let status = if result.repaired || result.success {
                StageStatus::Success
            } else {
                StageStatus::Failed
            };

            StageResult {
                name: "Repair".to_string(),
                status,
                message: Some(result.message),
                duration_secs: start.elapsed().as_secs_f64(),
            }
        }
        Err(e) => {
            error!(error = %e, "par2 repair failed with error");
            StageResult {
                name: "Repair".to_string(),
                status: StageStatus::Failed,
                message: Some(format!("par2 repair error: {e}")),
                duration_secs: start.elapsed().as_secs_f64(),
            }
        }
    }
}

/// The passwords to try on a job's archives, in order: the job's own (or none),
/// then the configured candidates. One that works is tried first on the
/// archives after it, since a release normally uses a single password.
struct PasswordAttempts<'a> {
    order: Vec<Option<&'a str>>,
    /// The candidate that opened an archive, if one had to.
    listed_password: Option<&'a str>,
}

impl<'a> PasswordAttempts<'a> {
    fn new(password: Option<&'a str>, candidates: &'a [String]) -> Self {
        let mut order = vec![password.filter(|password| !password.is_empty())];
        for candidate in candidates {
            let candidate = Some(candidate.as_str()).filter(|candidate| !candidate.is_empty());
            if candidate.is_some() && !order.contains(&candidate) {
                order.push(candidate);
            }
        }
        Self {
            order,
            listed_password: None,
        }
    }

    /// Whether to try the next password after attempt `index` gave `result`.
    /// Only a password failure is worth another try. A listed password that
    /// worked moves to the front.
    fn try_next(&mut self, index: usize, result: &anyhow::Result<UnpackResult>) -> bool {
        match result {
            Err(error) if error.downcast_ref::<ArchivePasswordRequired>().is_some() => {
                index + 1 < self.order.len()
            }
            Ok(result) if result.success && index > 0 => {
                info!("A password from the password list opened the archive");
                let working = self.order.remove(index);
                self.order.insert(0, working);
                self.listed_password = working;
                false
            }
            _ => false,
        }
    }
}

/// Extract a RAR, 7z or ZIP archive, trying `passwords` in order.
async fn extract_with_passwords(
    archive_type: ArchiveType,
    path: &Path,
    output_dir: &Path,
    passwords: &mut PasswordAttempts<'_>,
) -> anyhow::Result<UnpackResult> {
    let mut index = 0;
    loop {
        let password = passwords.order[index];
        let result = match archive_type {
            ArchiveType::Rar => extract_rar(path, output_dir, password).await,
            ArchiveType::Zip => extract_zip_with_password(path, output_dir, password).await,
            _ => extract_7z(path, output_dir, password).await,
        };
        if !passwords.try_next(index, &result) {
            return result;
        }
        index += 1;
    }
}

/// `extra_archives` are extracted alongside the first-level archives found in
/// `source_dir` (used for non-RAR archives left in the job directory after
/// direct unpack).
async fn run_extract_stage(
    source_dir: &Path,
    extra_archives: Vec<(ArchiveType, PathBuf)>,
    output_dir: &Path,
    passwords: &mut PasswordAttempts<'_>,
    max_nested_archive_depth: u8,
) -> (StageResult, Vec<PathBuf>, Option<JobFailureCode>) {
    let start = Instant::now();
    let mut all_ok = true;
    let mut messages: Vec<String> = Vec::new();
    // The completed directory can pre-exist (for example a category
    // directory). Do not recurse into archives that were already there before
    // this job extracted anything. Direct unpack writes to a job-specific
    // output directory, so its initial archives are the intended input.
    let mut processed: HashSet<PathBuf> = if source_dir == output_dir {
        HashSet::new()
    } else {
        find_archives(output_dir)
            .into_iter()
            .map(|(_, path)| path)
            .collect()
    };
    let mut extracted_archives = Vec::new();
    let mut scan_dir = source_dir;
    let mut extracted_any = false;
    let mut failure_code = None;
    let mut extra_archives = Some(extra_archives);

    for depth in 0..=max_nested_archive_depth {
        let archives: Vec<_> = find_archives(scan_dir)
            .into_iter()
            .chain(extra_archives.take().unwrap_or_default())
            .filter(|(_, path)| processed.insert(path.clone()))
            .collect();
        if archives.is_empty() {
            break;
        }

        extracted_any = true;
        extracted_archives.extend(archives.iter().map(|(_, path)| path.clone()));
        for (archive_type, path) in &archives {
            info!(depth, kind = %archive_type, file = %path.display(), "Extracting archive");
            let result = match archive_type {
                ArchiveType::Rar | ArchiveType::SevenZip | ArchiveType::Zip => {
                    extract_with_passwords(*archive_type, path, output_dir, passwords).await
                }
                ArchiveType::Tar => extract_tar(path, output_dir).await,
            };

            match result {
                Ok(unpack_result) if unpack_result.success => {
                    messages.push(format!("depth {depth} {archive_type}: OK"));
                }
                Ok(unpack_result) => {
                    all_ok = false;
                    failure_code = Some(JobFailureCode::ArchiveInvalid);
                    let detail = unpack_result
                        .error_output
                        .trim()
                        .lines()
                        .find(|line| !line.trim().is_empty());
                    messages.push(match detail {
                        Some(detail) => format!("depth {depth} {archive_type}: failed ({detail})"),
                        None => format!("depth {depth} {archive_type}: failed"),
                    });
                }
                Err(e) => {
                    all_ok = false;
                    failure_code = Some(if e.downcast_ref::<ArchivePasswordRequired>().is_some() {
                        JobFailureCode::ArchivePasswordRequired
                    } else {
                        JobFailureCode::ArchiveInvalid
                    });
                    error!(depth, kind = %archive_type, file = %path.display(), error = %e, "Extraction error");
                    messages.push(format!("depth {depth} {archive_type}: {e}"));
                }
            }
        }

        if !all_ok {
            break;
        }
        scan_dir = output_dir;
    }

    if all_ok
        && !find_archives(scan_dir)
            .into_iter()
            .all(|(_, path)| processed.contains(&path))
    {
        all_ok = false;
        failure_code = Some(JobFailureCode::ArchiveInvalid);
        messages.push(format!(
            "nested archive depth limit ({max_nested_archive_depth}) reached; source files retained"
        ));
    }

    if !extracted_any {
        info!("No archives found — skipping extraction");
        record_stage("extract", start.elapsed().as_secs_f64());
        return (
            StageResult {
                name: "Extract".to_string(),
                status: StageStatus::Skipped,
                message: Some("No archives found".to_string()),
                duration_secs: start.elapsed().as_secs_f64(),
            },
            Vec::new(),
            None,
        );
    }

    record_stage("extract", start.elapsed().as_secs_f64());
    (
        StageResult {
            name: "Extract".to_string(),
            status: if all_ok {
                StageStatus::Success
            } else {
                StageStatus::Failed
            },
            message: Some(messages.join("; ")),
            duration_secs: start.elapsed().as_secs_f64(),
        },
        extracted_archives,
        failure_code,
    )
}

#[cfg(test)]
fn run_cleanup_stage(job_dir: &Path, extracted_archives: &[PathBuf]) -> StageResult {
    run_cleanup_stage_with_rules(job_dir, job_dir, extracted_archives, &[], &[], true)
}

fn wildcard_match(pattern: &str, value: &str) -> bool {
    let (mut pattern_index, mut value_index) = (0usize, 0usize);
    let mut star = None;
    let mut star_value = 0usize;
    let pattern = pattern.as_bytes();
    let value = value.as_bytes();

    while value_index < value.len() {
        if pattern_index < pattern.len()
            && (pattern[pattern_index] == value[value_index] || pattern[pattern_index] == b'?')
        {
            pattern_index += 1;
            value_index += 1;
        } else if pattern_index < pattern.len() && pattern[pattern_index] == b'*' {
            star = Some(pattern_index);
            pattern_index += 1;
            star_value = value_index;
        } else if let Some(star_index) = star {
            pattern_index = star_index + 1;
            star_value += 1;
            value_index = star_value;
        } else {
            return false;
        }
    }
    while pattern_index < pattern.len() && pattern[pattern_index] == b'*' {
        pattern_index += 1;
    }
    pattern_index == pattern.len()
}

fn run_cleanup_stage_with_rules(
    job_dir: &Path,
    cleanup_root: &Path,
    extracted_archives: &[PathBuf],
    cleanup_patterns: &[String],
    unwanted_extensions: &[String],
    delete_archives: bool,
) -> StageResult {
    let start = Instant::now();
    let mut files = find_cleanup_files(job_dir);
    if delete_archives {
        files.extend(
            extracted_archives
                .iter()
                .filter(|path| {
                    std::fs::symlink_metadata(path)
                        .map(|metadata| metadata.file_type().is_file())
                        .unwrap_or(false)
                })
                .cloned(),
        );
    } else {
        // Keep the archive set; PAR2 recovery files are still removed, as
        // SABnzbd does after a successful verify regardless of "+Delete".
        files.retain(|path| {
            path.extension()
                .is_some_and(|extension| extension.eq_ignore_ascii_case("par2"))
        });
    }

    let normalized_extensions: Vec<String> = unwanted_extensions
        .iter()
        .map(|extension| {
            let extension = extension.trim().to_ascii_lowercase();
            if extension.starts_with('.') {
                extension
            } else {
                format!(".{extension}")
            }
        })
        .filter(|extension| extension.len() > 1)
        .collect();
    let patterns: Vec<String> = cleanup_patterns
        .iter()
        .map(|pattern| pattern.replace('\\', "/").to_ascii_lowercase())
        .filter(|pattern| !pattern.is_empty())
        .collect();
    for root in [job_dir, cleanup_root] {
        for entry in walkdir::WalkDir::new(root).into_iter().flatten() {
            let path = entry.path();
            let Ok(metadata) = std::fs::symlink_metadata(path) else {
                continue;
            };
            if !metadata.file_type().is_file() {
                continue;
            }
            let Ok(relative) = path.strip_prefix(root) else {
                continue;
            };
            let relative = relative.to_string_lossy().replace('\\', "/");
            let filename = path
                .file_name()
                .map(|name| name.to_string_lossy().to_string())
                .unwrap_or_default();
            if normalized_extensions
                .iter()
                .any(|extension| filename.to_ascii_lowercase().ends_with(extension))
                || patterns.iter().any(|pattern| {
                    wildcard_match(pattern, &relative.to_ascii_lowercase())
                        || wildcard_match(pattern, &filename.to_ascii_lowercase())
                })
            {
                files.push(path.to_path_buf());
            }
        }
    }
    files.sort();
    files.dedup();

    if files.is_empty() {
        return StageResult {
            name: "Cleanup".to_string(),
            status: StageStatus::Skipped,
            message: Some("No files to clean up".to_string()),
            duration_secs: start.elapsed().as_secs_f64(),
        };
    }

    let mut removed = 0u32;
    let mut errors = 0u32;

    for path in &files {
        let under_allowed_root = path.starts_with(job_dir) || path.starts_with(cleanup_root);
        let is_regular_file = std::fs::symlink_metadata(path)
            .map(|metadata| metadata.file_type().is_file())
            .unwrap_or(false);
        if !under_allowed_root || !is_regular_file {
            warn!(file = %path.display(), "Skipping cleanup path outside job roots or through a link");
            errors += 1;
            continue;
        }
        match std::fs::remove_file(path) {
            Ok(()) => {
                removed += 1;
            }
            Err(e) => {
                warn!(file = %path.display(), error = %e, "Failed to remove cleanup file");
                errors += 1;
            }
        }
    }

    let status = if errors == 0 {
        StageStatus::Success
    } else {
        StageStatus::Failed
    };

    record_stage("extract_cleanup", start.elapsed().as_secs_f64());
    StageResult {
        name: "Cleanup".to_string(),
        status,
        message: Some(format!("Removed {removed} files, {errors} errors")),
        duration_secs: start.elapsed().as_secs_f64(),
    }
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::io::Write;

    fn make_test_dir(files: &[&str]) -> tempfile::TempDir {
        let dir = tempfile::tempdir().unwrap();
        for name in files {
            let path = dir.path().join(name);
            if let Some(parent) = path.parent() {
                fs::create_dir_all(parent).unwrap();
            }
            fs::write(&path, b"").unwrap();
        }
        dir
    }

    #[test]
    fn test_post_proc_result_default() {
        let result = PostProcResult {
            success: true,
            stages: vec![],
            error: None,
            failure_code: None,
            password: None,
        };
        assert!(result.success);
        assert!(result.stages.is_empty());
        assert!(result.error.is_none());
        assert!(result.failure_code.is_none());
    }

    #[test]
    fn test_config_default() {
        let config = PostProcConfig::default();
        assert!(config.cleanup_after_extract);
        assert!(config.output_dir.is_none());
        assert_eq!(config.articles_failed, 0);
    }

    #[tokio::test]
    async fn test_pipeline_no_files() {
        // An empty directory should skip all stages
        let dir = make_test_dir(&[]);
        let config = PostProcConfig::default();
        let result = run_pipeline(dir.path(), &config).await;

        assert!(result.success, "Pipeline should succeed for empty dir");

        // Verify should be skipped (no par2), Extract should be skipped (no archives)
        let verify_stage = result.stages.iter().find(|s| s.name == "Verify");
        assert!(verify_stage.is_some(), "Verify stage should be present");
        assert_eq!(verify_stage.unwrap().status, StageStatus::Skipped);

        let extract_stage = result.stages.iter().find(|s| s.name == "Extract");
        assert!(extract_stage.is_some(), "Extract stage should be present");
        assert_eq!(extract_stage.unwrap().status, StageStatus::Skipped);
    }

    #[tokio::test]
    async fn test_pipeline_only_text_files() {
        let dir = make_test_dir(&["readme.txt", "info.nfo"]);
        let config = PostProcConfig::default();
        let result = run_pipeline(dir.path(), &config).await;

        assert!(result.success);
        // All stages should be skipped
        for stage in &result.stages {
            assert_eq!(
                stage.status,
                StageStatus::Skipped,
                "Stage '{}' should be skipped",
                stage.name
            );
        }
    }

    #[test]
    fn test_cleanup_removes_files() {
        let dir = make_test_dir(&[
            "movie.par2",
            "movie.vol00+01.par2",
            "movie.rar",
            "movie.r00",
            "movie.mkv", // should NOT be removed
        ]);

        let result = run_cleanup_stage(dir.path(), &[]);
        assert_eq!(result.status, StageStatus::Success);

        // movie.mkv should still exist
        assert!(dir.path().join("movie.mkv").exists());
        // par2 and rar files should be gone
        assert!(!dir.path().join("movie.par2").exists());
        assert!(!dir.path().join("movie.vol00+01.par2").exists());
        assert!(!dir.path().join("movie.rar").exists());
        assert!(!dir.path().join("movie.r00").exists());
    }

    fn write_zip(path: &Path, entries: &[(&str, &[u8])]) {
        let file = fs::File::create(path).unwrap();
        let mut writer = zip::ZipWriter::new(file);
        for (name, contents) in entries {
            writer
                .start_file(*name, zip::write::SimpleFileOptions::default())
                .unwrap();
            writer.write_all(contents).unwrap();
        }
        writer.finish().unwrap();
    }

    /// Extract with a fake archive that opens only for `correct`, recording
    /// every password tried.
    fn attempt(
        passwords: &mut PasswordAttempts<'_>,
        correct: Option<&str>,
    ) -> (anyhow::Result<UnpackResult>, Vec<Option<String>>) {
        let mut tried = Vec::new();
        loop {
            let index = tried.len();
            let password = passwords.order[index];
            tried.push(password.map(str::to_string));
            let result = if password == correct {
                Ok(UnpackResult {
                    success: true,
                    files_extracted: Vec::new(),
                    output: String::new(),
                    error_output: String::new(),
                })
            } else {
                Err(ArchivePasswordRequired.into())
            };
            if !passwords.try_next(index, &result) {
                return (result, tried);
            }
        }
    }

    #[test]
    fn password_candidates_follow_the_job_password_and_the_working_one_is_reused() {
        let candidates = ["job", "", "two", "three"].map(str::to_string);
        let mut passwords = PasswordAttempts::new(Some("job"), &candidates);

        let (result, tried) = attempt(&mut passwords, Some("two"));
        assert!(result.unwrap().success);
        assert_eq!(tried, [Some("job".to_string()), Some("two".to_string())]);

        let (result, tried) = attempt(&mut passwords, Some("two"));
        assert!(result.unwrap().success);
        assert_eq!(tried, [Some("two".to_string())]);
    }

    #[test]
    fn password_candidates_are_not_tried_on_an_unencrypted_archive() {
        let candidates = ["one".to_string()];
        let mut passwords = PasswordAttempts::new(None, &candidates);
        let (result, tried) = attempt(&mut passwords, None);
        assert!(result.unwrap().success);
        assert_eq!(tried, [None]);
    }

    #[test]
    fn exhausted_password_candidates_stay_a_typed_password_failure() {
        let candidates = ["one".to_string(), "two".to_string()];
        let mut passwords = PasswordAttempts::new(None, &candidates);
        let (result, tried) = attempt(&mut passwords, Some("other"));
        let error = result.unwrap_err();
        assert!(error.downcast_ref::<ArchivePasswordRequired>().is_some());
        assert_eq!(tried.len(), 3);
    }

    #[test]
    fn other_extraction_failures_do_not_try_more_passwords() {
        let candidates = ["one".to_string()];
        let mut passwords = PasswordAttempts::new(None, &candidates);
        assert!(!passwords.try_next(0, &Err(anyhow::anyhow!("disk full"))));
    }

    #[tokio::test]
    async fn nested_zip_archives_are_extracted_recursively() {
        let source = tempfile::tempdir().unwrap();
        let output = tempfile::tempdir().unwrap();
        let inner = source.path().join("inner.zip");
        write_zip(&inner, &[("payload.txt", b"nested payload")]);
        let outer = source.path().join("outer.zip");
        write_zip(&outer, &[("inner.zip", &fs::read(&inner).unwrap())]);
        fs::remove_file(inner).unwrap();

        let (result, _, failure_code) = run_extract_stage(
            source.path(),
            Vec::new(),
            output.path(),
            &mut PasswordAttempts::new(None, &[]),
            1,
        )
        .await;

        assert_eq!(result.status, StageStatus::Success, "{result:?}");
        assert_eq!(failure_code, None);
        assert_eq!(
            fs::read(output.path().join("payload.txt")).unwrap(),
            b"nested payload"
        );
    }

    #[tokio::test]
    async fn nested_archive_depth_limit_fails_without_discarding_inner_archive() {
        let source = tempfile::tempdir().unwrap();
        let output = tempfile::tempdir().unwrap();
        let inner = source.path().join("inner.zip");
        write_zip(&inner, &[("payload.txt", b"nested payload")]);
        let outer = source.path().join("outer.zip");
        write_zip(&outer, &[("inner.zip", &fs::read(&inner).unwrap())]);
        fs::remove_file(inner).unwrap();

        let (result, _, failure_code) = run_extract_stage(
            source.path(),
            Vec::new(),
            output.path(),
            &mut PasswordAttempts::new(None, &[]),
            0,
        )
        .await;

        assert_eq!(result.status, StageStatus::Failed, "{result:?}");
        assert_eq!(failure_code, Some(JobFailureCode::ArchiveInvalid));
        assert!(output.path().join("inner.zip").exists());
        assert!(!output.path().join("payload.txt").exists());
    }

    #[tokio::test]
    async fn repair_pipeline_cleans_par2_without_extracting_or_deleting_archives() {
        let source = tempfile::tempdir().unwrap();
        let output = tempfile::tempdir().unwrap();
        let archive = source.path().join("release.zip");
        write_zip(&archive, &[("payload.txt", b"payload")]);
        let par2 = source.path().join("release.par2");
        fs::write(&par2, b"par2 index").unwrap();

        let config = PostProcConfig {
            output_dir: Some(output.path().to_path_buf()),
            ..Default::default()
        };
        let result = run_repair_pipeline(source.path(), &config, None).await;

        assert!(result.success, "{result:?}");
        assert!(
            result.stages.iter().all(|stage| stage.name != "Extract"),
            "{:?}",
            result.stages
        );
        assert!(
            result.stages.iter().any(|stage| stage.name == "Cleanup"),
            "{:?}",
            result.stages
        );
        assert!(archive.exists());
        assert!(!par2.exists());
        assert!(!output.path().join("payload.txt").exists());
    }

    #[tokio::test]
    async fn unpack_pipeline_skips_par2_verify_and_repair() {
        let source = tempfile::tempdir().unwrap();
        let output = tempfile::tempdir().unwrap();
        let archive = source.path().join("release.zip");
        write_zip(&archive, &[("payload.txt", b"unpacked payload")]);

        // Even with failed content articles and no PAR2 files, unpack-only
        // skips Stage 1 verify/repair and proceeds directly to extraction.
        let config = PostProcConfig {
            output_dir: Some(output.path().to_path_buf()),
            articles_failed: 2,
            content_articles_failed: 2,
            ..Default::default()
        };
        let result = run_unpack_pipeline(source.path(), &config, None, &[], &[]).await;

        assert!(result.success, "{result:?}");
        assert!(
            result
                .stages
                .iter()
                .all(|stage| stage.name != "Verify" && stage.name != "Repair"),
            "{:?}",
            result.stages
        );
        assert_eq!(
            fs::read(output.path().join("payload.txt")).unwrap(),
            b"unpacked payload"
        );
    }

    #[tokio::test]
    async fn recursive_cleanup_removes_nested_archives_from_output_directory() {
        let source = tempfile::tempdir().unwrap();
        let output = tempfile::tempdir().unwrap();
        let inner = source.path().join("inner.zip");
        write_zip(&inner, &[("payload.txt", b"nested payload")]);
        let outer = source.path().join("outer.zip");
        write_zip(&outer, &[("inner.zip", &fs::read(&inner).unwrap())]);
        fs::remove_file(inner).unwrap();

        let config = PostProcConfig {
            output_dir: Some(output.path().to_path_buf()),
            ..Default::default()
        };
        let result = run_pipeline(source.path(), &config).await;

        assert!(result.success, "{result:?}");
        assert_eq!(
            fs::read(output.path().join("payload.txt")).unwrap(),
            b"nested payload"
        );
        assert!(!output.path().join("inner.zip").exists());
        assert!(!source.path().join("outer.zip").exists());
    }

    #[tokio::test]
    async fn cleanup_keeps_unrelated_archives_in_the_output_directory() {
        let source = tempfile::tempdir().unwrap();
        let output = tempfile::tempdir().unwrap();
        let inner = source.path().join("inner.zip");
        write_zip(&inner, &[("payload.txt", b"nested payload")]);
        let outer = source.path().join("outer.zip");
        write_zip(&outer, &[("inner.zip", &fs::read(&inner).unwrap())]);
        fs::remove_file(inner).unwrap();
        let unrelated = output.path().join("keep-me.zip");
        write_zip(&unrelated, &[("unrelated.txt", b"keep")]);

        let config = PostProcConfig {
            output_dir: Some(output.path().to_path_buf()),
            ..Default::default()
        };
        let result = run_pipeline(source.path(), &config).await;

        assert!(result.success, "{result:?}");
        assert!(unrelated.exists());
        assert!(!output.path().join("inner.zip").exists());
    }

    #[tokio::test]
    async fn cleanup_keeps_letter_digit_payload_when_no_archive_exists() {
        let job_dir = tempfile::tempdir().unwrap();
        let output = tempfile::tempdir().unwrap();
        fs::write(job_dir.path().join("Game.n64"), b"rom").unwrap();
        fs::write(job_dir.path().join("disk.d64"), b"disk").unwrap();

        let config = PostProcConfig {
            output_dir: Some(output.path().to_path_buf()),
            ..Default::default()
        };
        let result = run_pipeline(job_dir.path(), &config).await;

        assert!(result.success, "{result:?}");
        assert_eq!(fs::read(job_dir.path().join("Game.n64")).unwrap(), b"rom");
        assert_eq!(fs::read(job_dir.path().join("disk.d64")).unwrap(), b"disk");
    }

    #[tokio::test]
    async fn direct_unpack_still_extracts_nested_archives() {
        let job_dir = tempfile::tempdir().unwrap();
        let output = tempfile::tempdir().unwrap();
        let nested = output.path().join("nested.zip");
        write_zip(&nested, &[("payload.txt", b"nested payload")]);

        let config = PostProcConfig {
            output_dir: Some(output.path().to_path_buf()),
            skip_extract: true,
            ..Default::default()
        };
        let result = run_pipeline(job_dir.path(), &config).await;

        assert!(result.success, "{result:?}");
        assert_eq!(
            fs::read(output.path().join("payload.txt")).unwrap(),
            b"nested payload"
        );
        assert!(!nested.exists());
    }

    #[tokio::test]
    async fn direct_unpack_still_extracts_non_rar_archives_in_job_dir() {
        // Direct unpack only handles RAR sets. A ZIP posted alongside the RAR
        // set must still be extracted before cleanup removes it.
        let job_dir = tempfile::tempdir().unwrap();
        let output = tempfile::tempdir().unwrap();
        fs::write(job_dir.path().join("movie.part01.rar"), b"already unpacked").unwrap();
        fs::write(output.path().join("movie.mkv"), b"movie").unwrap();
        let subs = job_dir.path().join("Subs.zip");
        write_zip(&subs, &[("movie.en.srt", b"subtitles")]);

        let config = PostProcConfig {
            output_dir: Some(output.path().to_path_buf()),
            skip_extract: true,
            ..Default::default()
        };
        let result = run_pipeline(job_dir.path(), &config).await;

        assert!(result.success, "{result:?}");
        assert_eq!(
            fs::read(output.path().join("movie.en.srt")).unwrap(),
            b"subtitles"
        );
        assert_eq!(fs::read(output.path().join("movie.mkv")).unwrap(), b"movie");
        assert!(!subs.exists());
    }

    #[tokio::test]
    async fn keep_archives_preserves_unpacked_rar_set_and_removes_par2() {
        // SABnzbd pp=2 ("+Unpack" without "+Delete"): the RAR set is unpacked
        // (here by direct unpack) but its volumes must survive cleanup.
        let job_dir = tempfile::tempdir().unwrap();
        let output = tempfile::tempdir().unwrap();
        let volumes = ["movie.part01.rar", "movie.part02.rar", "movie.r00"];
        for volume in volumes {
            fs::write(job_dir.path().join(volume), b"Rar!\x1a\x07\x01\x00 volume").unwrap();
        }
        fs::write(job_dir.path().join("movie.par2"), b"par2").unwrap();
        fs::write(output.path().join("movie.mkv"), b"movie").unwrap();

        let config = PostProcConfig {
            output_dir: Some(output.path().to_path_buf()),
            skip_extract: true,
            delete_archives: false,
            ..Default::default()
        };
        let result = run_pipeline(job_dir.path(), &config).await;

        assert!(result.success, "{result:?}");
        for volume in volumes {
            assert!(job_dir.path().join(volume).exists(), "{volume} was deleted");
        }
        assert!(!job_dir.path().join("movie.par2").exists());
        assert_eq!(fs::read(output.path().join("movie.mkv")).unwrap(), b"movie");
    }

    #[tokio::test]
    async fn keep_archives_preserves_extracted_zip_and_nested_archives() {
        let source = tempfile::tempdir().unwrap();
        let output = tempfile::tempdir().unwrap();
        let inner = source.path().join("inner.zip");
        write_zip(&inner, &[("payload.txt", b"nested payload")]);
        let outer = source.path().join("outer.zip");
        write_zip(&outer, &[("inner.zip", &fs::read(&inner).unwrap())]);
        fs::remove_file(inner).unwrap();

        let config = PostProcConfig {
            output_dir: Some(output.path().to_path_buf()),
            delete_archives: false,
            ..Default::default()
        };
        let result = run_pipeline(source.path(), &config).await;

        assert!(result.success, "{result:?}");
        assert_eq!(
            fs::read(output.path().join("payload.txt")).unwrap(),
            b"nested payload"
        );
        assert!(outer.exists());
        assert!(output.path().join("inner.zip").exists());
    }

    #[tokio::test]
    async fn direct_unpack_keeps_non_rar_archive_that_fails_to_extract() {
        let job_dir = tempfile::tempdir().unwrap();
        let output = tempfile::tempdir().unwrap();
        fs::write(output.path().join("movie.mkv"), b"movie").unwrap();
        let broken = job_dir.path().join("Subs.zip");
        fs::write(&broken, b"not a zip").unwrap();

        let config = PostProcConfig {
            output_dir: Some(output.path().to_path_buf()),
            skip_extract: true,
            ..Default::default()
        };
        let result = run_pipeline(job_dir.path(), &config).await;

        assert!(!result.success, "{result:?}");
        assert!(broken.exists(), "unextracted archive must not be deleted");
    }

    #[tokio::test]
    async fn test_pipeline_stage_order() {
        // With an empty dir, we can at least verify the stages that run
        // are in the correct order.
        let dir = make_test_dir(&[]);
        let config = PostProcConfig {
            cleanup_after_extract: false,
            ..Default::default()
        };
        let result = run_pipeline(dir.path(), &config).await;

        // Should have Verify and Extract (both skipped). Cleanup is disabled.
        let stage_names: Vec<&str> = result.stages.iter().map(|s| s.name.as_str()).collect();
        assert!(stage_names.contains(&"Verify"), "Should have Verify stage");
        assert!(
            stage_names.contains(&"Extract"),
            "Should have Extract stage"
        );

        // Verify should come before Extract
        let verify_idx = stage_names.iter().position(|&n| n == "Verify").unwrap();
        let extract_idx = stage_names.iter().position(|&n| n == "Extract").unwrap();
        assert!(
            verify_idx < extract_idx,
            "Verify ({verify_idx}) should come before Extract ({extract_idx})"
        );
    }

    #[tokio::test]
    async fn test_pipeline_skips_verify_with_zero_failures() {
        // With par2 files present and articles_failed == 0, verify is skipped
        // because files are known-good from CRC checks during yEnc decode.
        let dir = make_test_dir(&["movie.par2", "movie.vol00+01.par2", "movie.mkv"]);
        let config = PostProcConfig {
            cleanup_after_extract: false,
            ..Default::default()
        };
        let result = run_pipeline(dir.path(), &config).await;
        assert!(result.success);

        let verify_stage = result.stages.iter().find(|s| s.name == "Verify").unwrap();
        assert_eq!(
            verify_stage.status,
            StageStatus::Skipped,
            "Verify should be skipped when articles_failed == 0"
        );
        assert!(
            verify_stage
                .message
                .as_deref()
                .unwrap_or("")
                .contains("zero article failures"),
            "Skip message should indicate zero failures"
        );
    }

    #[tokio::test]
    async fn test_pipeline_no_par2_with_content_failures_is_terminal() {
        // Confirmed source damage without PAR2 cannot be repaired and must
        // not continue into extraction.
        let dir = make_test_dir(&["movie.mkv"]);
        let config = PostProcConfig {
            cleanup_after_extract: false,
            articles_failed: 5,
            content_articles_failed: 5,
            ..Default::default()
        };
        let result = run_pipeline(dir.path(), &config).await;
        assert!(!result.success);
        assert_eq!(
            result.failure_code,
            Some(JobFailureCode::ArticlesUnavailable)
        );

        let verify_stage = result.stages.iter().find(|s| s.name == "Verify").unwrap();
        assert_eq!(
            verify_stage.status,
            StageStatus::Failed,
            "No-PAR content damage is unrecoverable"
        );
        assert!(
            verify_stage
                .message
                .as_deref()
                .unwrap_or("")
                .contains("no PAR2 recovery set"),
            "Failure should explain that recovery data is unavailable"
        );
        assert!(result.stages.iter().all(|stage| stage.name != "Extract"));
    }

    #[tokio::test]
    async fn test_pipeline_runs_verify_then_repair_when_failures() {
        // With par2 files and articles_failed > 0, native verify should run first.
        // Since these are dummy empty par2 files, native parse will fail and
        // the pipeline should fall back to par2cmdline for repair.
        let dir = make_test_dir(&["movie.par2", "movie.vol00+01.par2", "movie.mkv"]);
        let config = PostProcConfig {
            cleanup_after_extract: false,
            articles_failed: 3,
            ..Default::default()
        };
        let result = run_pipeline(dir.path(), &config).await;

        // Should always have a Verify stage now (native par2 verify runs first)
        let stage_names: Vec<&str> = result.stages.iter().map(|s| s.name.as_str()).collect();
        assert!(
            stage_names.contains(&"Verify"),
            "Should have Verify stage (native par2), got: {stage_names:?}"
        );
        // Repair stage should also be present since dummy par2 files
        // will either fail to parse or report damage
        assert!(
            stage_names.contains(&"Repair"),
            "Should have Repair stage when articles_failed > 0, got: {stage_names:?}"
        );
    }

    // -----------------------------------------------------------------------
    // PAR2-guided deobfuscation tests
    // -----------------------------------------------------------------------

    /// Helper to build a Par2FileSet with given filename→content mappings.
    /// Computes hash_16k by writing content to temp files and using rust_par2.
    fn make_par2_file_set(tmp: &Path, files: &[(&str, &[u8])]) -> rust_par2::Par2FileSet {
        use rust_par2::{Par2File, Par2FileSet};
        let mut map = std::collections::HashMap::new();
        let mut file_order = Vec::with_capacity(files.len());
        for (i, (name, content)) in files.iter().enumerate() {
            // Write to temp file so we can use compute_hash_16k
            let tmp_path = tmp.join(format!("_par2_tmp_{i}"));
            fs::write(&tmp_path, content).unwrap();
            let hash_16k = rust_par2::compute_hash_16k(&tmp_path).unwrap();
            let _ = fs::remove_file(&tmp_path);

            let file_id = [i as u8; 16];
            file_order.push(file_id);
            map.insert(
                file_id,
                Par2File {
                    file_id,
                    hash: [0u8; 16],
                    hash_16k,
                    size: content.len() as u64,
                    filename: name.to_string(),
                    slices: vec![],
                },
            );
        }
        Par2FileSet {
            recovery_set_id: [0u8; 16],
            slice_size: 16384,
            file_order,
            files: map,
            recovery_block_count: 0,
            creator: None,
        }
    }

    #[test]
    fn test_rename_to_par2_names_renames_mismatched() {
        let dir = tempfile::tempdir().unwrap();

        // Write files with "readable" names
        let content_a = b"AAAA test data for part01";
        let content_b = b"BBBB test data for part02";
        fs::write(dir.path().join("Movie.Name.part01.rar"), content_a).unwrap();
        fs::write(dir.path().join("Movie.Name.part02.rar"), content_b).unwrap();

        // PAR2 expects obfuscated names with the same content
        let file_set = make_par2_file_set(
            dir.path(),
            &[
                ("xY7kQ3.part01.rar", content_a),
                ("xY7kQ3.part02.rar", content_b),
            ],
        );

        rename_to_par2_names(&file_set, dir.path(), true);

        // Files should be renamed to PAR2 expected names
        assert!(
            dir.path().join("xY7kQ3.part01.rar").exists(),
            "part01 should be renamed to obfuscated name"
        );
        assert!(
            dir.path().join("xY7kQ3.part02.rar").exists(),
            "part02 should be renamed to obfuscated name"
        );
        assert!(
            !dir.path().join("Movie.Name.part01.rar").exists(),
            "old readable name should no longer exist"
        );
        assert!(
            !dir.path().join("Movie.Name.part02.rar").exists(),
            "old readable name should no longer exist"
        );
    }

    #[test]
    fn test_rename_to_par2_names_skips_when_already_correct() {
        let dir = tempfile::tempdir().unwrap();

        // Files already have the PAR2-expected names
        let content = b"test data already correct";
        fs::write(dir.path().join("xY7kQ3.part01.rar"), content).unwrap();

        let file_set = make_par2_file_set(dir.path(), &[("xY7kQ3.part01.rar", content)]);

        rename_to_par2_names(&file_set, dir.path(), true);

        // File should still exist with same name (no rename needed)
        assert!(dir.path().join("xY7kQ3.part01.rar").exists());
    }

    #[test]
    fn test_rename_to_par2_names_skips_par2_files() {
        let dir = tempfile::tempdir().unwrap();

        // PAR2 files should not be renamed even if hash matches
        let content = b"par2 file content";
        fs::write(dir.path().join("Movie.Name.par2"), content).unwrap();
        fs::write(dir.path().join("Movie.Name.part01.rar"), b"rar data").unwrap();

        let file_set = make_par2_file_set(dir.path(), &[("obfuscated.par2", content)]);

        rename_to_par2_names(&file_set, dir.path(), true);

        // PAR2 file should NOT be renamed
        assert!(
            dir.path().join("Movie.Name.par2").exists(),
            "PAR2 files should be skipped"
        );
    }

    #[test]
    fn test_rename_to_par2_names_no_match() {
        let dir = tempfile::tempdir().unwrap();

        // File content doesn't match any PAR2 entry
        fs::write(dir.path().join("Movie.Name.part01.rar"), b"unrelated data").unwrap();

        let file_set = make_par2_file_set(
            dir.path(),
            &[("xY7kQ3.part01.rar", b"different data" as &[u8])],
        );

        rename_to_par2_names(&file_set, dir.path(), true);

        // File should remain with original name (no hash match)
        assert!(dir.path().join("Movie.Name.part01.rar").exists());
        assert!(!dir.path().join("xY7kQ3.part01.rar").exists());
    }
}
