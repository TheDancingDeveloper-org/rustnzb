//! Post-processing pipeline: par2 verify/repair, RAR/7z/TAR/ZIP extraction, cleanup.
//!
//! This crate contains:
//! - `detect` — File detection helpers (par2, RAR, 7z, TAR, ZIP, cleanup candidates)
//! - `par2` — Native PAR2 verify/repair via `rust-par2`
//! - `unpack` — RAR/7z extraction (system tools), TAR/ZIP (native crates)
//! - `content_check` — Video sanity check (container magic, zero-fill sampling)
//! - `pipeline` — Orchestrate: verify -> repair -> extract -> content check -> cleanup

pub mod content_check;
pub mod detect;
mod encryption;
pub mod fold_repair;
pub mod inflight;
pub mod par2;
pub mod par2_fold;
pub mod pipeline;
pub mod resources;
pub mod unpack;

// Re-export nzb-core (and transitively nzb-nntp) so consumers only
// need nzb-postproc as a single dependency.
pub use nzb_core;

pub use content_check::{ContentCheckConfig, ContentCheckReport, ContentFailure, ContentProblem};
pub use detect::{
    ArchiveType, RarVolumeInfo, has_rar_signature, has_usable_output, label_unnamed_par2_files,
    parse_rar_volume, parse_rar_volume_at,
};
pub use encryption::rar_is_encrypted;
pub use par2::recovery_can_cover;
pub use par2_fold::{
    Feed, FoldError as RepairFoldError, MAX_ROW_BYTES, MAX_SLICE_SIZE, RepairBudget, RepairFold,
};
pub use pipeline::{
    PostProcConfig, PostProcResult, run_pipeline, run_pipeline_with_cleanup,
    run_pipeline_with_resources, run_repair_pipeline, run_unpack_pipeline,
};
pub use resources::{PostProcLimits, PostProcResourcePool, PostProcResourceSnapshot};
pub use unpack::{
    extract_tar, extractor_reads_password_from_stdin, find_7z_for_rar, find_unrar,
    normalize_extracted_permissions, rar_password_rejected,
};
