use std::path::PathBuf;

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use utoipa::ToSchema;

// ---------------------------------------------------------------------------
// Job status lifecycle
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum JobStatus {
    Queued,
    Downloading,
    Paused,
    Verifying,
    Repairing,
    Extracting,
    PostProcessing,
    Completed,
    Failed,
}

impl std::fmt::Display for JobStatus {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Queued => write!(f, "Queued"),
            Self::Downloading => write!(f, "Downloading"),
            Self::Paused => write!(f, "Paused"),
            Self::Verifying => write!(f, "Verifying"),
            Self::Repairing => write!(f, "Repairing"),
            Self::Extracting => write!(f, "Extracting"),
            Self::PostProcessing => write!(f, "PostProcessing"),
            Self::Completed => write!(f, "Completed"),
            Self::Failed => write!(f, "Failed"),
        }
    }
}

/// Engine-owned reason a job reached a terminal Failed state.
///
/// These carry stable snake_case wire values so consumers key off a typed code
/// instead of parsing human-readable diagnostic prose.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum JobFailureCode {
    ArticlesUnavailable,
    RepairFailed,
    ArchivePasswordRequired,
    ArchiveInvalid,
    StorageUnavailable,
    DownloadFailed,
    /// A finished video failed the content check: zero-filled or without a
    /// valid container header, so the post is fake or broken.
    ContentInvalid,
}

impl std::fmt::Display for JobFailureCode {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::ArticlesUnavailable => write!(f, "articles_unavailable"),
            Self::RepairFailed => write!(f, "repair_failed"),
            Self::ArchivePasswordRequired => write!(f, "archive_password_required"),
            Self::ArchiveInvalid => write!(f, "archive_invalid"),
            Self::StorageUnavailable => write!(f, "storage_unavailable"),
            Self::DownloadFailed => write!(f, "download_failed"),
            Self::ContentInvalid => write!(f, "content_invalid"),
        }
    }
}

impl std::str::FromStr for JobFailureCode {
    type Err = String;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        match value {
            "articles_unavailable" => Ok(Self::ArticlesUnavailable),
            "repair_failed" => Ok(Self::RepairFailed),
            "archive_password_required" => Ok(Self::ArchivePasswordRequired),
            "archive_invalid" => Ok(Self::ArchiveInvalid),
            "storage_unavailable" => Ok(Self::StorageUnavailable),
            "download_failed" => Ok(Self::DownloadFailed),
            "content_invalid" => Ok(Self::ContentInvalid),
            _ => Err(value.to_string()),
        }
    }
}

// ---------------------------------------------------------------------------
// Priority
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, PartialOrd, Ord, ToSchema)]
pub enum Priority {
    Low = 0,
    #[default]
    Normal = 1,
    High = 2,
    Force = 3,
}

impl From<Priority> for u8 {
    fn from(p: Priority) -> u8 {
        p as u8
    }
}

impl TryFrom<u8> for Priority {
    type Error = u8;
    fn try_from(v: u8) -> Result<Self, u8> {
        match v {
            0 => Ok(Self::Low),
            1 => Ok(Self::Normal),
            2 => Ok(Self::High),
            3 => Ok(Self::Force),
            other => Err(other),
        }
    }
}

impl Serialize for Priority {
    fn serialize<S: serde::Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        s.serialize_u8(*self as u8)
    }
}

impl<'de> Deserialize<'de> for Priority {
    fn deserialize<D: serde::Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        let v = u8::deserialize(d)?;
        Self::try_from(v).map_err(|_| serde::de::Error::custom(format!("invalid priority {v}")))
    }
}

// ---------------------------------------------------------------------------
// NZB data model
// ---------------------------------------------------------------------------

/// Per-server article download statistics for a job.
#[derive(Debug, Clone, Default, Serialize, Deserialize, ToSchema)]
pub struct ServerArticleStats {
    pub server_id: String,
    pub server_name: String,
    pub articles_downloaded: usize,
    pub articles_failed: usize,
    pub bytes_downloaded: u64,
}

/// The verdict for one PAR2 slice, as the download engine left it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum SliceVerdict {
    /// Not fully written, not checked, or its only gap is an article whose
    /// absence was not confirmed by every server.
    Unknown,
    /// Fully written and its MD5 and CRC32 match the PAR2 checksums.
    Verified,
    /// A checksum mismatched, or an article overlapping it is confirmed
    /// missing on every server.
    Damaged,
}

/// The per-job slice map the download engine emits with `JobFinished`
/// (WI-1228), read by the hopeless check (WI-145) and the verify skip
/// (WI-147).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct SliceMapSummary {
    /// One verdict per global slice, in PAR2 Main-packet file order.
    pub states: Vec<SliceVerdict>,
    /// Recovery slices carried by the PAR2 file the map was built from.
    pub recovery_block_count: u32,
    pub damaged: usize,
    pub unknown: usize,
}

/// A complete download job (parsed from one NZB file).
#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct NzbJob {
    /// Unique job identifier
    pub id: String,
    /// Human-readable name (from NZB filename or metadata)
    pub name: String,
    /// Category for this download
    pub category: String,
    /// Current status
    pub status: JobStatus,
    /// Download priority
    pub priority: Priority,
    /// Total size in bytes (sum of all articles)
    pub total_bytes: u64,
    /// Bytes downloaded so far
    pub downloaded_bytes: u64,
    /// Number of files in this job
    pub file_count: usize,
    /// Number of files completed
    pub files_completed: usize,
    /// Number of articles total
    pub article_count: usize,
    /// Number of articles downloaded
    pub articles_downloaded: usize,
    /// Number of articles failed
    pub articles_failed: usize,
    /// When the job was added
    pub added_at: DateTime<Utc>,
    /// When the job completed (if applicable)
    pub completed_at: Option<DateTime<Utc>>,
    /// Working directory for this job (incomplete)
    #[schema(value_type = String)]
    pub work_dir: PathBuf,
    /// Final output directory
    #[schema(value_type = String)]
    pub output_dir: PathBuf,
    /// Optional password for extraction
    pub password: Option<String>,
    /// Error message if failed
    pub error_message: Option<String>,
    /// Current download speed for this job (bytes/sec)
    #[serde(default)]
    pub speed_bps: u64,
    /// Per-server download statistics
    #[serde(default)]
    pub server_stats: Vec<ServerArticleStats>,
    /// Per-job post-processing level overriding the category's (0=none,
    /// 1=repair, 2=unpack, 3=repair+unpack), e.g. SABnzbd's `pp` parameter.
    /// `None` uses the category setting.
    #[serde(default)]
    pub pp_override: Option<u8>,
    /// Whether a successful unpack deletes the archive volumes it extracted.
    /// `Some(false)` keeps them (SABnzbd `pp=2`, "+Unpack" without
    /// "+Delete"); `None` or `Some(true)` deletes them, the default.
    #[serde(default)]
    pub delete_archives: Option<bool>,
    /// In-flight PAR2 slice verdicts from the download phase (WI-144). Set
    /// when the download ends, if the job's PAR2 index arrived during it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub slice_map: Option<SliceMapSummary>,
    /// Bytes of PAR2 recovery volumes held back by `par2.defer_volumes` and
    /// not yet released. Queue sizes and ETAs leave them out, as SABnzbd
    /// does; a release grows the job's size by the volumes it lets through.
    /// Filled in by the queue snapshot, never persisted.
    #[serde(default)]
    pub held_par2_bytes: u64,
    /// Files in this job
    #[serde(skip)]
    pub files: Vec<NzbFile>,
}

/// A single file within an NZB job (collection of NNTP articles).
#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct NzbFile {
    /// Unique file identifier
    pub id: String,
    /// Filename (from yEnc header or NZB subject)
    pub filename: String,
    /// Total size in bytes
    pub bytes: u64,
    /// Bytes downloaded
    pub bytes_downloaded: u64,
    /// Is this a par2 file?
    pub is_par2: bool,
    /// Par2 set name (if par2)
    pub par2_setname: Option<String>,
    /// Par2 volume number (if par2)
    pub par2_vol: Option<u32>,
    /// Par2 block count (if par2)
    pub par2_blocks: Option<u32>,
    /// File assembly complete
    pub assembled: bool,
    /// Newsgroup(s) this file was posted to
    pub groups: Vec<String>,
    /// Article segments
    #[serde(skip)]
    pub articles: Vec<Article>,
}

/// A single NNTP article (segment of a file) — re-exported from the `nzb-nntp` crate.
pub use nzb_nntp::Article;

// ---------------------------------------------------------------------------
// History record (for completed/failed jobs)
// ---------------------------------------------------------------------------

/// A history entry for a completed or failed job.
#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct HistoryEntry {
    pub id: String,
    pub name: String,
    pub category: String,
    pub status: JobStatus,
    pub total_bytes: u64,
    pub downloaded_bytes: u64,
    pub added_at: DateTime<Utc>,
    pub completed_at: DateTime<Utc>,
    /// Active download duration, excluding queue wait and pauses.
    #[serde(default)]
    pub download_time_secs: Option<f64>,
    #[schema(value_type = String)]
    pub output_dir: PathBuf,
    /// Post-processing stages with results
    pub stages: Vec<StageResult>,
    pub error_message: Option<String>,
    pub failure_code: Option<JobFailureCode>,
    /// Effective post-processing level the job ran with (0=none, 1=repair,
    /// 2=unpack, 3=repair+unpack). `None` for rows recorded before it was
    /// stored.
    #[serde(default)]
    pub post_processing: Option<u8>,
    /// The job's [`NzbJob::delete_archives`] flag, so history reports an
    /// unpack that kept its archives. `None` for rows recorded before it was
    /// stored, or when the default (delete) applied.
    #[serde(default)]
    pub delete_archives: Option<bool>,
    /// Per-server download statistics
    #[serde(default)]
    pub server_stats: Vec<ServerArticleStats>,
    /// PAR2 recovery volumes downloaded, out of
    /// [`par2_volumes_available`](Self::par2_volumes_available) in the NZB.
    /// Fewer than available when `par2.defer_volumes` left some unfetched.
    /// `None` for rows recorded before it was stored.
    #[serde(default)]
    pub par2_volumes_fetched: Option<u32>,
    /// PAR2 recovery volumes the NZB carries.
    #[serde(default)]
    pub par2_volumes_available: Option<u32>,
    /// Set when an *arr removed the job through the SABnzbd API and the row
    /// was kept (`general.keep_history_on_arr_delete`).
    #[serde(default)]
    pub client_removal: Option<HistoryClientRemoval>,
    /// Raw NZB XML data (for retry)
    #[serde(skip_serializing)]
    pub nzb_data: Option<Vec<u8>>,
    /// Serialized per-article outcomes used for missing-only retry.
    #[serde(skip_serializing)]
    pub retry_data: Option<Vec<u8>>,
}

/// How an external client (an *arr, through the SABnzbd API) removed a
/// history entry that rustnzb kept.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, ToSchema)]
pub struct HistoryClientRemoval {
    /// Client name, from its `User-Agent` (e.g. `Sonarr`).
    pub removed_by: String,
    pub removed_at: DateTime<Utc>,
    /// Whether the client asked for the files to be deleted (`del_files=1`).
    pub files_deleted: bool,
}

/// Immutable statistics ledger row recorded when a job leaves the queue.
/// Unlike history, these compact rows are retained when users clear or prune
/// individual history entries so lifetime counters remain meaningful.
#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct DownloadStatistic {
    pub job_id: String,
    pub completed_at: DateTime<Utc>,
    pub status: JobStatus,
    pub total_bytes: u64,
    pub downloaded_bytes: u64,
    pub duration_secs: f64,
    pub average_speed_bps: u64,
    pub server_stats: Vec<ServerArticleStats>,
}

/// Durable binding between a caller idempotency key and one admitted job.
///
/// This row intentionally outlives queue and history retention so a caller can
/// resolve an ambiguous admission response without creating another job.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct QueueAdmission {
    pub idempotency_key: String,
    pub payload_digest: String,
    pub job_id: String,
    pub accepted_at: DateTime<Utc>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(tag = "location", rename_all = "snake_case")]
pub enum QueueAdmissionState {
    Queue {
        status: JobStatus,
        total_bytes: u64,
        downloaded_bytes: u64,
        #[schema(value_type = String)]
        output_dir: PathBuf,
        error_message: Option<String>,
    },
    History {
        status: JobStatus,
        total_bytes: u64,
        downloaded_bytes: u64,
        completed_at: DateTime<Utc>,
        #[schema(value_type = String)]
        output_dir: PathBuf,
        error_message: Option<String>,
        failure_code: Option<JobFailureCode>,
    },
    Unobserved,
}

/// Exact observation of a durable admission and its current engine location.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct QueueAdmissionObservation {
    pub admission: QueueAdmission,
    pub state: QueueAdmissionState,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum QueueAdmissionOutcome {
    Inserted(QueueAdmission),
    Existing(QueueAdmission),
}

#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct StageResult {
    pub name: String,
    pub status: StageStatus,
    pub message: Option<String>,
    pub duration_secs: f64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum StageStatus {
    Success,
    Failed,
    Skipped,
}

// ---------------------------------------------------------------------------
// RSS feed items and download rules
// ---------------------------------------------------------------------------

/// A discovered item from an RSS feed, persisted in the database.
#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct RssItem {
    /// Feed entry ID (from the RSS feed)
    pub id: String,
    /// Name of the feed this came from
    pub feed_name: String,
    /// Title of the entry
    pub title: String,
    /// NZB download URL
    pub url: Option<String>,
    /// When the entry was published (from feed)
    pub published_at: Option<DateTime<Utc>>,
    /// When we first saw this item
    pub first_seen_at: DateTime<Utc>,
    /// Whether this item has been downloaded
    pub downloaded: bool,
    /// When it was downloaded (if applicable)
    pub downloaded_at: Option<DateTime<Utc>>,
    /// Category used when downloaded
    pub category: Option<String>,
    /// Size in bytes (if available from feed)
    pub size_bytes: u64,
}

/// A download rule that automatically enqueues matching RSS feed items.
#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct RssRule {
    /// Unique rule identifier
    pub id: String,
    /// Human-readable name for the rule
    pub name: String,
    /// Which feed(s) this rule applies to; empty means every feed
    pub feed_names: Vec<String>,
    /// Category to assign to downloaded NZBs
    pub category: Option<String>,
    /// Download priority (0=low, 1=normal, 2=high, 3=force)
    pub priority: i32,
    /// Regex to match against feed item titles (applied to pre-filtered items)
    pub match_regex: String,
    /// Whether this rule is active
    pub enabled: bool,
}

// ---------------------------------------------------------------------------
// Newsgroup browsing
// ---------------------------------------------------------------------------

#[cfg(feature = "groups-db")]
#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct GroupRow {
    pub id: i64,
    pub name: String,
    pub description: Option<String>,
    pub subscribed: bool,
    pub article_count: i64,
    pub first_article: i64,
    pub last_article: i64,
    pub last_scanned: i64,
    pub last_updated: Option<String>,
    pub created_at: String,
    #[serde(default)]
    pub unread_count: i64,
}

#[cfg(feature = "groups-db")]
#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct HeaderRow {
    pub id: i64,
    pub group_id: i64,
    pub article_num: i64,
    pub subject: String,
    pub author: String,
    pub date: String,
    pub message_id: String,
    pub references_: String,
    pub bytes: i64,
    pub lines: i64,
    pub read: bool,
    pub downloaded_at: String,
}

#[cfg(feature = "groups-db")]
#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct ThreadSummary {
    pub root_message_id: String,
    pub subject: String,
    pub author: String,
    pub date: String,
    pub last_reply_date: String,
    pub reply_count: i64,
    pub unread_count: i64,
}

#[cfg(feature = "groups-db")]
#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct ThreadArticle {
    #[serde(flatten)]
    pub header: HeaderRow,
    pub depth: i32,
}

#[cfg(feature = "groups-db")]
#[derive(Debug, Clone, Deserialize, ToSchema)]
pub struct MarkReadInput {
    pub header_ids: Vec<i64>,
}

#[cfg(feature = "groups-db")]
#[derive(Debug, Clone, Deserialize, ToSchema)]
pub struct DownloadSelectedInput {
    pub message_ids: Vec<String>,
    pub name: Option<String>,
    pub category: Option<String>,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_job_status_display() {
        assert_eq!(JobStatus::Queued.to_string(), "Queued");
        assert_eq!(JobStatus::Downloading.to_string(), "Downloading");
        assert_eq!(JobStatus::Paused.to_string(), "Paused");
        assert_eq!(JobStatus::Verifying.to_string(), "Verifying");
        assert_eq!(JobStatus::Repairing.to_string(), "Repairing");
        assert_eq!(JobStatus::Extracting.to_string(), "Extracting");
        assert_eq!(JobStatus::PostProcessing.to_string(), "PostProcessing");
        assert_eq!(JobStatus::Completed.to_string(), "Completed");
        assert_eq!(JobStatus::Failed.to_string(), "Failed");
    }

    #[test]
    fn terminal_failure_codes_have_stable_wire_values() {
        let code = JobFailureCode::ArchivePasswordRequired;
        assert_eq!(code.to_string(), "archive_password_required");
        assert_eq!(
            serde_json::to_string(&code).unwrap(),
            "\"archive_password_required\""
        );
        assert_eq!(
            "archive_password_required".parse(),
            Ok(JobFailureCode::ArchivePasswordRequired)
        );
        assert!("private extractor prose".parse::<JobFailureCode>().is_err());
    }

    #[test]
    fn test_job_status_serde_roundtrip() {
        let statuses = [
            JobStatus::Queued,
            JobStatus::Downloading,
            JobStatus::Paused,
            JobStatus::Completed,
            JobStatus::Failed,
        ];

        for status in &statuses {
            let json = serde_json::to_string(status).unwrap();
            let restored: JobStatus = serde_json::from_str(&json).unwrap();
            assert_eq!(*status, restored);
        }
    }

    #[test]
    fn test_job_status_serde_snake_case() {
        let json = serde_json::to_string(&JobStatus::PostProcessing).unwrap();
        assert_eq!(json, "\"post_processing\"");

        let restored: JobStatus = serde_json::from_str("\"post_processing\"").unwrap();
        assert_eq!(restored, JobStatus::PostProcessing);
    }

    #[test]
    fn test_priority_default() {
        let p = Priority::default();
        assert_eq!(p, Priority::Normal);
    }

    #[test]
    fn test_priority_ordering() {
        assert!(Priority::Low < Priority::Normal);
        assert!(Priority::Normal < Priority::High);
        assert!(Priority::High < Priority::Force);
    }

    #[test]
    fn test_priority_values() {
        assert_eq!(Priority::Low as i32, 0);
        assert_eq!(Priority::Normal as i32, 1);
        assert_eq!(Priority::High as i32, 2);
        assert_eq!(Priority::Force as i32, 3);
    }

    #[test]
    fn test_priority_serde_roundtrip() {
        for p in [
            Priority::Low,
            Priority::Normal,
            Priority::High,
            Priority::Force,
        ] {
            let json = serde_json::to_string(&p).unwrap();
            let restored: Priority = serde_json::from_str(&json).unwrap();
            assert_eq!(p, restored);
        }
    }

    #[test]
    fn test_stage_status_serde() {
        let statuses = [
            StageStatus::Success,
            StageStatus::Failed,
            StageStatus::Skipped,
        ];
        for s in &statuses {
            let json = serde_json::to_string(s).unwrap();
            let restored: StageStatus = serde_json::from_str(&json).unwrap();
            assert_eq!(*s, restored);
        }
    }

    #[test]
    fn test_stage_status_snake_case() {
        assert_eq!(
            serde_json::to_string(&StageStatus::Success).unwrap(),
            "\"success\""
        );
        assert_eq!(
            serde_json::to_string(&StageStatus::Failed).unwrap(),
            "\"failed\""
        );
        assert_eq!(
            serde_json::to_string(&StageStatus::Skipped).unwrap(),
            "\"skipped\""
        );
    }

    #[test]
    fn test_stage_result_serde() {
        let sr = StageResult {
            name: "Verify".into(),
            status: StageStatus::Success,
            message: Some("OK".into()),
            duration_secs: 2.5,
        };
        let json = serde_json::to_string(&sr).unwrap();
        let restored: StageResult = serde_json::from_str(&json).unwrap();
        assert_eq!(restored.name, "Verify");
        assert_eq!(restored.status, StageStatus::Success);
        assert_eq!(restored.message.as_deref(), Some("OK"));
        assert!((restored.duration_secs - 2.5).abs() < 0.001);
    }

    #[test]
    fn test_server_article_stats_default() {
        let stats = ServerArticleStats::default();
        assert!(stats.server_id.is_empty());
        assert_eq!(stats.articles_downloaded, 0);
        assert_eq!(stats.articles_failed, 0);
        assert_eq!(stats.bytes_downloaded, 0);
    }

    #[test]
    fn test_server_article_stats_serde() {
        let stats = ServerArticleStats {
            server_id: "srv-1".into(),
            server_name: "Provider".into(),
            articles_downloaded: 100,
            articles_failed: 5,
            bytes_downloaded: 75_000_000,
        };
        let json = serde_json::to_string(&stats).unwrap();
        let restored: ServerArticleStats = serde_json::from_str(&json).unwrap();
        assert_eq!(restored.server_id, "srv-1");
        assert_eq!(restored.articles_downloaded, 100);
        assert_eq!(restored.articles_failed, 5);
        assert_eq!(restored.bytes_downloaded, 75_000_000);
    }
}

// ---------------------------------------------------------------------------
// Duplicate detection
// ---------------------------------------------------------------------------

/// Where a duplicate candidate was found.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DuplicateLocation {
    Queue,
    History,
}

/// A queued or history job that an incoming NZB matches by name (ignoring
/// ASCII case) or by content digest.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DuplicateMatch {
    pub id: String,
    pub name: String,
    pub location: DuplicateLocation,
    pub by_name: bool,
    pub by_digest: bool,
}
