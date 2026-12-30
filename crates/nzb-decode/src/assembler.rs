//! File assembler — writes decoded articles into final output files.
//!
//! Articles can arrive out of order from multiple NNTP connections.
//! Uses `pwrite` (`write_at`) for lock-free concurrent writes — multiple
//! threads can write to the same file at different offsets without
//! serialization. File handles are opened once at registration and
//! reused for all segments.
//!
//! The offset of a write comes from the article itself, so every write first
//! claims its byte range. A range that overlaps another segment's claim is
//! refused before any byte is written ([`AssemblerError::SegmentOverlap`]).

use std::collections::{BTreeMap, HashMap, HashSet};
use std::fs::{self, File, OpenOptions};
use std::io;
#[cfg(unix)]
use std::os::unix::fs::FileExt;
#[cfg(windows)]
use std::os::windows::fs::FileExt;
use std::path::PathBuf;
#[cfg(any(test, feature = "test-support"))]
use std::sync::Arc;
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::Instant;

use parking_lot::{Condvar, Mutex, RwLock};
use thiserror::Error;
use tracing::{debug, info};

// ---------------------------------------------------------------------------
// Error type
// ---------------------------------------------------------------------------

#[derive(Error, Debug)]
pub enum AssemblerError {
    #[error("I/O error writing file: {0}")]
    Io(#[from] io::Error),
    #[error("File not registered: job={job_id}, file={file_id}")]
    FileNotRegistered { job_id: String, file_id: String },
    #[error("Segment number {segment} is not one of the file's {total} expected segments")]
    SegmentOutOfRange { segment: u32, total: u32 },
    #[error("Empty segment data for segment {segment} — decoded to zero bytes")]
    EmptySegmentData { segment: u32 },
    #[error(
        "Segment {segment} writes bytes {begin}..{end}, past the NZB-declared file size of {declared} bytes"
    )]
    WriteBeyondDeclaredSize {
        segment: u32,
        begin: u64,
        end: u64,
        declared: u64,
    },
    /// The write would land on bytes another segment has claimed. Nothing was
    /// written. The two articles cannot both be placed correctly, and which
    /// one is wrong is not known from this error alone.
    #[error(
        "Segment {segment} writes bytes {begin}..{end}, overlapping bytes {other_begin}..{other_end} of segment {other}"
    )]
    SegmentOverlap {
        segment: u32,
        begin: u64,
        end: u64,
        other: u32,
        other_begin: u64,
        other_end: u64,
    },
}

/// A segment written before a resume, with where its bytes went.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct WrittenSegment {
    pub segment_number: u32,
    /// `(offset, length)` of the decoded bytes, or `None` when the record of
    /// the earlier download did not keep it. Such a segment counts as written
    /// but cannot be checked for overlap.
    pub range: Option<(u64, u64)>,
}

/// The result of [`FileAssembler::place_article`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Placement {
    /// The write completed the file.
    pub file_complete: bool,
    /// Segments whose earlier write was discarded because this article has the
    /// better claim to the bytes. They are missing again and must be fetched
    /// again.
    pub displaced: Vec<u32>,
}

pub type AssemblerResult<T> = std::result::Result<T, AssemblerError>;

/// A gate a test can hold closed to stall positional writes.
///
/// Open on creation: a write passes straight through unless the test calls
/// [`WriteStall::hold`] first. It is deliberately narrow, because the point of
/// the seam is to make writes stall while the rest of the process keeps
/// running; [`WriteStall::release`] then lets them finish normally.
#[cfg(any(test, feature = "test-support"))]
#[derive(Debug)]
pub struct WriteStall {
    open: Mutex<bool>,
    changed: Condvar,
    stalled: AtomicU32,
}

#[cfg(any(test, feature = "test-support"))]
impl WriteStall {
    /// Create an open gate: writes pass through.
    pub fn new() -> Self {
        Self {
            open: Mutex::new(true),
            changed: Condvar::new(),
            stalled: AtomicU32::new(0),
        }
    }

    /// How many writes are blocked in `wait` right now.
    pub fn stalled_writes(&self) -> u32 {
        self.stalled.load(Ordering::SeqCst)
    }

    /// Close the gate. Writes that arrive from now on block in `wait`.
    pub fn hold(&self) {
        *self.open.lock() = false;
    }

    /// Open the gate and wake every stalled write.
    pub fn release(&self) {
        *self.open.lock() = true;
        self.changed.notify_all();
    }

    /// Block while the gate is closed.
    pub fn wait(&self) {
        let mut open = self.open.lock();
        if *open {
            return;
        }
        self.stalled.fetch_add(1, Ordering::SeqCst);
        while !*open {
            self.changed.wait(&mut open);
        }
        self.stalled.fetch_sub(1, Ordering::SeqCst);
    }
}

#[cfg(any(test, feature = "test-support"))]
impl Default for WriteStall {
    fn default() -> Self {
        Self::new()
    }
}

/// The arguments of one file registration, grouped so the registration
/// function stays under clippy's argument cap.
struct FileRegistration<'a> {
    job_id: &'a str,
    file_id: &'a str,
    output_path: PathBuf,
    segment_numbers: Option<Vec<u32>>,
    total_segments: u32,
    written_segments: &'a [WrittenSegment],
    declared_bytes: Option<u64>,
}

// ---------------------------------------------------------------------------
// Byte-range claims
// ---------------------------------------------------------------------------

/// How often one segment's write may be discarded in favour of another's. A
/// backstop against articles that keep displacing each other; a segment that
/// reaches it keeps its place and the conflict is reported instead.
const MAX_DISPLACEMENTS: u8 = 4;

/// The byte range one segment occupies, or is about to.
#[derive(Debug, Clone, Copy)]
struct Claim {
    begin: u64,
    end: u64,
    /// Writes into the range still in flight. More than one only when the same
    /// segment is written twice at once.
    writers: u32,
    /// A write into the range has finished.
    written: bool,
}

/// The claimed byte ranges of one file, by segment index. Ranges of different
/// segments never overlap.
#[derive(Debug, Default)]
struct Claims {
    by_segment: HashMap<usize, Claim>,
    by_begin: BTreeMap<u64, usize>,
    displacements: HashMap<usize, u8>,
    /// Segments that were ever party to an overlap.
    overlapped: HashSet<usize>,
}

impl Claims {
    fn insert(&mut self, index: usize, claim: Claim) {
        self.by_begin.insert(claim.begin, index);
        self.by_segment.insert(index, claim);
    }

    fn remove(&mut self, index: usize) {
        if let Some(claim) = self.by_segment.remove(&index) {
            self.by_begin.remove(&claim.begin);
        }
    }

    /// The claims overlapping `begin..end`. Claims are disjoint, so walking
    /// back from `end` can stop at the first one that ends before `begin`.
    fn overlapping(&self, begin: u64, end: u64) -> Vec<(usize, Claim)> {
        self.by_begin
            .range(..end)
            .rev()
            .map(|(_, index)| (*index, self.by_segment[index]))
            .take_while(|(_, claim)| claim.end > begin)
            .collect()
    }
}

/// How far `begin` is from where segment `number` belongs when every part is
/// `part_len` bytes long. yEnc parts are equally long except the last, so this
/// is 0 for a correctly placed segment of an ordinary post.
fn misplacement(number: u32, begin: u64, part_len: u64) -> u64 {
    begin.abs_diff(u64::from(number.saturating_sub(1)).saturating_mul(part_len))
}

// ---------------------------------------------------------------------------
// Per-file tracking
// ---------------------------------------------------------------------------

/// Tracks assembly progress for a single output file.
struct FileState {
    /// Path to the output file on disk, as registered. The retained copy is
    /// write-only: the handle in `file` does every write, and diagnostics name
    /// the file by `job_id`/`file_id`.
    #[expect(
        dead_code,
        reason = "nothing reads it once the file is registered: the handle in `file` does every write and `sync_data`, and every diagnostic and error here names the file by `job_id`/`file_id`, not by path. The path is used only in `register_inner` before construction, so the stored copy is write-only"
    )]
    output_path: PathBuf,
    /// Persistent file handle — opened once, reused for all segment writes.
    file: File,
    /// Total number of segments expected.
    total_segments: u32,
    /// The expected segment numbers, sorted and de-duplicated, when they are
    /// not exactly `1..=total_segments` (an NZB may skip numbers). `None`
    /// means the contiguous range.
    segment_numbers: Option<Vec<u32>>,
    /// Size of the file declared by the NZB, in bytes. Writes are bounded by
    /// this rather than by the `size=` in a yEnc header, which comes from the
    /// article itself and cannot be trusted. `None` means the caller did not
    /// know the size (tests, single-segment files).
    declared_bytes: Option<u64>,
    /// Which segments have been written, indexed by the segment's position
    /// in the expected set (`segment_number - 1` for the contiguous case).
    /// Uses a Vec<AtomicU8> as atomic bitflags so bitmap updates don't
    /// need a write-lock on the outer HashMap.
    written: Vec<std::sync::atomic::AtomicU8>,
    /// How many segments have been written so far.
    written_count: AtomicU32,
    /// Who owns which bytes. Held only to take or settle a claim, never
    /// across a write.
    claims: Mutex<Claims>,
    /// Signalled when a claim has no write in flight any more.
    claim_settled: Condvar,
}

impl FileState {
    /// Build the state, seeding `written_segments`. Also returns the seeded
    /// segments whose recorded ranges overlap each other: none of them can be
    /// trusted, so they start out missing.
    fn new(
        output_path: PathBuf,
        file: File,
        segment_numbers: Option<Vec<u32>>,
        total_segments: u32,
        written_segments: &[WrittenSegment],
        declared_bytes: Option<u64>,
    ) -> (Self, Vec<u32>) {
        let written: Vec<std::sync::atomic::AtomicU8> = (0..total_segments)
            .map(|_| std::sync::atomic::AtomicU8::new(0))
            .collect();
        let state = Self {
            output_path,
            file,
            total_segments,
            segment_numbers,
            declared_bytes,
            written,
            written_count: AtomicU32::new(0),
            claims: Mutex::new(Claims::default()),
            claim_settled: Condvar::new(),
        };
        let disputed = state.seed(written_segments);
        (state, disputed)
    }

    /// Mark segments written before a resume and claim their ranges.
    fn seed(&self, written_segments: &[WrittenSegment]) -> Vec<u32> {
        let mut disputed: HashSet<usize> = HashSet::new();
        let mut seeded: HashMap<usize, Option<(u64, u64)>> = HashMap::new();
        for segment in written_segments {
            let Some(idx) = self.index_of(segment.segment_number) else {
                continue;
            };
            let range = segment
                .range
                .filter(|(_, len)| *len > 0)
                .and_then(|(begin, len)| Some((begin, begin.checked_add(len)?)));
            let known = seeded.entry(idx).or_insert(range);
            match (*known, range) {
                (None, Some(_)) => *known = range,
                (Some(a), Some(b)) if a != b => {
                    disputed.insert(idx);
                }
                _ => {}
            }
        }
        let mut ranges: Vec<(u64, u64, usize)> = seeded
            .iter()
            .filter_map(|(idx, range)| range.map(|(begin, end)| (begin, end, *idx)))
            .collect();
        ranges.sort_unstable();
        let mut furthest: Option<(u64, usize)> = None;
        for &(begin, end, idx) in &ranges {
            if let Some((reach, holder)) = furthest
                && begin < reach
            {
                disputed.insert(idx);
                disputed.insert(holder);
            }
            if furthest.is_none_or(|(reach, _)| end > reach) {
                furthest = Some((end, idx));
            }
        }
        let mut claims = self.claims.lock();
        for (idx, range) in seeded {
            if disputed.contains(&idx) {
                continue;
            }
            self.set_written(idx);
            if let Some((begin, end)) = range {
                claims.insert(
                    idx,
                    Claim {
                        begin,
                        end,
                        writers: 0,
                        written: true,
                    },
                );
            }
        }
        let mut numbers: Vec<u32> = disputed.iter().map(|&idx| self.number_of(idx)).collect();
        numbers.sort_unstable();
        claims.overlapped = disputed;
        numbers
    }

    /// Position of `segment_number` in the expected set, or `None` if the
    /// file does not expect that segment.
    fn index_of(&self, segment_number: u32) -> Option<usize> {
        match &self.segment_numbers {
            None => (segment_number != 0 && segment_number <= self.total_segments)
                .then(|| (segment_number - 1) as usize),
            Some(numbers) => numbers.binary_search(&segment_number).ok(),
        }
    }

    /// The segment number at position `index` of the expected set.
    fn number_of(&self, index: usize) -> u32 {
        match &self.segment_numbers {
            None => (index + 1) as u32,
            Some(numbers) => numbers[index],
        }
    }

    /// Claim `begin..end` for the segment at `index`, before writing it.
    ///
    /// The check and the claim happen under one lock, so of two overlapping
    /// writes only one can ever proceed. The same segment may claim the same
    /// range again: NZBs can list a segment twice, and a fetch that timed out
    /// may be retried while its write is still running.
    ///
    /// With `displace`, a claim that is further from its segment's expected
    /// position than this one is discarded instead of winning by having come
    /// first. The discarded segments are returned and are missing again.
    fn claim(
        &self,
        index: usize,
        begin: u64,
        end: u64,
        displace: bool,
    ) -> AssemblerResult<Vec<u32>> {
        let segment = self.number_of(index);
        let refused = |other: usize, claim: Claim| AssemblerError::SegmentOverlap {
            segment,
            begin,
            end,
            other: self.number_of(other),
            other_begin: claim.begin,
            other_end: claim.end,
        };
        let mut claims = self.claims.lock();
        loop {
            if let Some(own) = claims.by_segment.get_mut(&index) {
                if (own.begin, own.end) == (begin, end) {
                    own.writers += 1;
                    return Ok(Vec::new());
                }
                let own = *own;
                claims.overlapped.insert(index);
                return Err(refused(index, own));
            }
            let conflicts = claims.overlapping(begin, end);
            if !conflicts.is_empty() {
                claims.overlapped.insert(index);
                claims.overlapped.extend(conflicts.iter().map(|(i, _)| *i));
                // The first claim this one does not beat.
                let holds = conflicts.iter().find(|(other, claim)| {
                    let part_len = (end - begin).max(claim.end - claim.begin);
                    let misplaced = misplacement(segment, begin, part_len);
                    let other_misplaced =
                        misplacement(self.number_of(*other), claim.begin, part_len);
                    !displace
                        || misplaced >= other_misplaced
                        || claims
                            .displacements
                            .get(other)
                            .is_some_and(|n| *n >= MAX_DISPLACEMENTS)
                });
                if let Some(&(other, claim)) = holds {
                    return Err(refused(other, claim));
                }
                if conflicts.iter().any(|(_, claim)| claim.writers > 0) {
                    // Let the write finish, or it could land on top of ours.
                    // The waiter holds no claim, so writers never wait on it.
                    self.claim_settled.wait(&mut claims);
                    continue;
                }
            }
            for (other, _) in &conflicts {
                claims.remove(*other);
                *claims.displacements.entry(*other).or_default() += 1;
                if self.written[*other].swap(0, Ordering::AcqRel) == 1 {
                    self.written_count.fetch_sub(1, Ordering::AcqRel);
                }
            }
            claims.insert(
                index,
                Claim {
                    begin,
                    end,
                    writers: 1,
                    written: false,
                },
            );
            return Ok(conflicts.iter().map(|(i, _)| self.number_of(*i)).collect());
        }
    }

    /// Settle a claim once its write returned. A failed first write releases
    /// the range. Returns `true` if the file just became complete.
    fn settle(&self, index: usize, ok: bool) -> bool {
        let mut claims = self.claims.lock();
        let Some(claim) = claims.by_segment.get_mut(&index) else {
            return false;
        };
        claim.writers -= 1;
        claim.written |= ok;
        let idle = claim.writers == 0;
        if idle && !claim.written {
            claims.remove(index);
        }
        let complete = ok && self.set_written(index);
        if idle {
            self.claim_settled.notify_all();
        }
        complete
    }

    fn is_complete(&self) -> bool {
        self.written_count.load(Ordering::Acquire) == self.total_segments
    }

    /// Return (segments_written, total_segments).
    fn progress(&self) -> (u32, u32) {
        (
            self.written_count.load(Ordering::Relaxed),
            self.total_segments,
        )
    }

    /// Flag the segment at `index` as written. Returns `true` if the file just
    /// became complete.
    fn set_written(&self, index: usize) -> bool {
        // Only increment the counter the first time this segment is marked.
        self.written[index].swap(1, Ordering::AcqRel) == 0
            && self.written_count.fetch_add(1, Ordering::AcqRel) + 1 == self.total_segments
    }

    /// Return a list of missing segment numbers (1-based).
    fn missing_segments(&self) -> Vec<u32> {
        self.written
            .iter()
            .enumerate()
            .filter(|(_, w)| w.load(Ordering::Relaxed) == 0)
            .map(|(i, _)| self.number_of(i))
            .collect()
    }
}

// ---------------------------------------------------------------------------
// Composite key for the file state map
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
struct FileKey {
    job_id: String,
    file_id: String,
}

/// Completed segments whose byte ranges are not known.
fn without_ranges(segments: &[u32]) -> Vec<WrittenSegment> {
    segments
        .iter()
        .map(|&segment_number| WrittenSegment {
            segment_number,
            range: None,
        })
        .collect()
}

#[cfg(unix)]
fn write_all_at(file: &File, data: &[u8], offset: u64) -> io::Result<()> {
    file.write_all_at(data, offset)
}

#[cfg(windows)]
fn write_all_at(file: &File, data: &[u8], mut offset: u64) -> io::Result<()> {
    let mut remaining = data;
    while !remaining.is_empty() {
        let n = file.seek_write(remaining, offset)?;
        offset += n as u64;
        remaining = &remaining[n..];
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// FileAssembler
// ---------------------------------------------------------------------------

/// Assembles decoded articles into final output files.
///
/// Thread-safe: multiple NNTP connections can call `assemble_article`
/// concurrently. Uses `pwrite` (write_at) for lock-free writes at
/// arbitrary offsets. A per-file mutex guards only the byte-range claims.
pub struct FileAssembler {
    /// Per-file state, behind a RwLock for safe concurrent registration and lookup.
    files: RwLock<HashMap<FileKey, FileState>>,
    /// Test-only stall applied before each positional write, so a test can
    /// hold a write in flight and observe what the rest of the process does.
    /// Absent unless the `test-support` feature is on.
    #[cfg(any(test, feature = "test-support"))]
    write_stall: RwLock<Option<Arc<WriteStall>>>,
}

impl FileAssembler {
    /// Create a new file assembler.
    pub fn new() -> Self {
        Self {
            files: RwLock::new(HashMap::new()),
            #[cfg(any(test, feature = "test-support"))]
            write_stall: RwLock::new(None),
        }
    }

    /// Stall every positional write until `gate` is released.
    ///
    /// Test support only (behind the `test-support` feature): it exists so a
    /// test can reproduce a disk writeback stall at line rate without needing
    /// a slow disk, and assert that a stalled write does not block unrelated
    /// work. Calling it again replaces the gate.
    #[cfg(any(test, feature = "test-support"))]
    pub fn stall_writes(&self, gate: Arc<WriteStall>) {
        *self.write_stall.write() = Some(gate);
    }

    /// Register a file for assembly.
    ///
    /// Must be called before any articles for this file are assembled.
    /// `output_path` is the full path where the final file will be written.
    /// `total_segments` is the total number of article segments for this file.
    pub fn register_file(
        &self,
        job_id: &str,
        file_id: &str,
        output_path: PathBuf,
        total_segments: u32,
    ) -> AssemblerResult<()> {
        self.register_file_with_completed_segments(
            job_id,
            file_id,
            output_path,
            total_segments,
            &[],
        )
    }

    /// Register a file and seed any segments already written before resume.
    pub fn register_file_with_completed_segments(
        &self,
        job_id: &str,
        file_id: &str,
        output_path: PathBuf,
        total_segments: u32,
        completed_segments: &[u32],
    ) -> AssemblerResult<()> {
        self.register_inner(FileRegistration {
            job_id,
            file_id,
            output_path,
            segment_numbers: None,
            total_segments,
            written_segments: &without_ranges(completed_segments),
            declared_bytes: None,
        })
        .map(drop)
    }

    /// Register a file whose expected segments are exactly `segment_numbers`.
    ///
    /// NZBs are not guaranteed to number segments `1..=N`: numbers may be
    /// skipped or repeated. The file completes once every distinct expected
    /// number has been written; any other number is rejected as
    /// [`AssemblerError::SegmentOutOfRange`]. `completed_segments` seeds
    /// segments already written before a resume. `declared_bytes` is the
    /// file size from the NZB and bounds every write.
    ///
    /// The completed segments' byte ranges are taken as unknown; use
    /// [`register_file_with_written_segments`](Self::register_file_with_written_segments)
    /// when they are recorded, so later writes are checked against them.
    pub fn register_file_with_segment_numbers(
        &self,
        job_id: &str,
        file_id: &str,
        output_path: PathBuf,
        segment_numbers: &[u32],
        completed_segments: &[u32],
        declared_bytes: Option<u64>,
    ) -> AssemblerResult<()> {
        self.register_file_with_written_segments(
            job_id,
            file_id,
            output_path,
            segment_numbers,
            &without_ranges(completed_segments),
            declared_bytes,
        )
        .map(drop)
    }

    /// Like [`register_file_with_segment_numbers`](Self::register_file_with_segment_numbers),
    /// with the byte range of each segment written before a resume. Those
    /// ranges are claimed, so a later segment cannot overwrite them.
    ///
    /// Returns the written segments whose recorded ranges overlap each other.
    /// They are not counted as written and must be fetched again.
    pub fn register_file_with_written_segments(
        &self,
        job_id: &str,
        file_id: &str,
        output_path: PathBuf,
        segment_numbers: &[u32],
        written_segments: &[WrittenSegment],
        declared_bytes: Option<u64>,
    ) -> AssemblerResult<Vec<u32>> {
        let mut numbers: Vec<u32> = segment_numbers
            .iter()
            .copied()
            .filter(|&n| n != 0)
            .collect();
        numbers.sort_unstable();
        numbers.dedup();
        let total_segments = numbers.len() as u32;
        let contiguous = numbers.last().is_none_or(|&last| last == total_segments);
        self.register_inner(FileRegistration {
            job_id,
            file_id,
            output_path,
            segment_numbers: (!contiguous).then_some(numbers),
            total_segments,
            written_segments,
            declared_bytes,
        })
    }

    fn register_inner(&self, reg: FileRegistration<'_>) -> AssemblerResult<Vec<u32>> {
        let FileRegistration {
            job_id,
            file_id,
            output_path,
            segment_numbers,
            total_segments,
            written_segments,
            declared_bytes,
        } = reg;
        // Ensure parent directory exists.
        if let Some(parent) = output_path.parent() {
            fs::create_dir_all(parent)?;
        }

        // Open file handle once — kept open for all segment writes.
        let file = OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(false)
            .open(&output_path)?;

        let key = FileKey {
            job_id: job_id.to_string(),
            file_id: file_id.to_string(),
        };

        let (state, disputed) = FileState::new(
            output_path,
            file,
            segment_numbers,
            total_segments,
            written_segments,
            declared_bytes,
        );
        self.files.write().insert(key, state);
        Ok(disputed)
    }

    /// Whether `segment_number` was ever party to an overlap: refused,
    /// displaced, displacing, or the one that held its ground.
    pub fn segment_overlapped(&self, job_id: &str, file_id: &str, segment_number: u32) -> bool {
        let key = FileKey {
            job_id: job_id.to_string(),
            file_id: file_id.to_string(),
        };
        self.files.read().get(&key).is_some_and(|state| {
            state
                .index_of(segment_number)
                .is_some_and(|index| state.claims.lock().overlapped.contains(&index))
        })
    }

    /// The file size declared by the NZB at registration, if one was given.
    pub fn declared_bytes(&self, job_id: &str, file_id: &str) -> Option<u64> {
        let key = FileKey {
            job_id: job_id.to_string(),
            file_id: file_id.to_string(),
        };
        self.files
            .read()
            .get(&key)
            .and_then(|state| state.declared_bytes)
    }

    /// `(listed, highest)` for a file whose NZB segment numbers are not
    /// exactly `1..=N`: how many distinct numbers the NZB listed and the
    /// highest of them. `None` for a contiguous or unregistered file.
    pub fn segment_gap(&self, job_id: &str, file_id: &str) -> Option<(u32, u32)> {
        let key = FileKey {
            job_id: job_id.to_string(),
            file_id: file_id.to_string(),
        };
        let files = self.files.read();
        let state = files.get(&key)?;
        let numbers = state.segment_numbers.as_ref()?;
        Some((state.total_segments, numbers.last().copied().unwrap_or(0)))
    }

    /// Write a decoded article directly to the output file at the given offset.
    ///
    /// Uses `pwrite` (write_at) for lock-free concurrent writes — multiple
    /// threads can write to different offsets of the same file simultaneously
    /// without any mutex. The kernel handles synchronization.
    ///
    /// A write that would overlap another segment's bytes is refused with
    /// [`AssemblerError::SegmentOverlap`] before anything is written.
    ///
    /// Returns `true` if the file is now complete (all segments written).
    pub fn assemble_article(
        &self,
        job_id: &str,
        file_id: &str,
        segment_number: u32,
        data_begin: u64,
        data: &[u8],
    ) -> AssemblerResult<bool> {
        self.write_article(job_id, file_id, segment_number, data_begin, data, false)
            .map(|placement| placement.file_complete)
    }

    /// Like [`assemble_article`](Self::assemble_article), but arrival order
    /// does not decide an overlap.
    ///
    /// The first writer may be the misplaced one. When the overlapped segments
    /// are all further from their expected position than this one, their
    /// writes are discarded and returned in [`Placement::displaced`]; the
    /// caller must fetch them again. Otherwise this article is refused with
    /// [`AssemblerError::SegmentOverlap`].
    pub fn place_article(
        &self,
        job_id: &str,
        file_id: &str,
        segment_number: u32,
        data_begin: u64,
        data: &[u8],
    ) -> AssemblerResult<Placement> {
        self.write_article(job_id, file_id, segment_number, data_begin, data, true)
    }

    fn write_article(
        &self,
        job_id: &str,
        file_id: &str,
        segment_number: u32,
        data_begin: u64,
        data: &[u8],
        displace: bool,
    ) -> AssemblerResult<Placement> {
        #[cfg(any(test, feature = "test-support"))]
        let stall = self.write_stall.read().clone();

        let key = FileKey {
            job_id: job_id.to_string(),
            file_id: file_id.to_string(),
        };

        // Read-lock only — claims, pwrite and bitmap need no write-lock.
        let files = self.files.read();
        let state = files
            .get(&key)
            .ok_or_else(|| AssemblerError::FileNotRegistered {
                job_id: job_id.to_string(),
                file_id: file_id.to_string(),
            })?;

        let Some(index) = state.index_of(segment_number) else {
            return Err(AssemblerError::SegmentOutOfRange {
                segment: segment_number,
                total: state.total_segments,
            });
        };

        // Reject empty decoded data — writing zero bytes is a no-op that
        // silently produces incomplete files (the NZBGet v26.1 bug).
        if data.is_empty() {
            return Err(AssemblerError::EmptySegmentData {
                segment: segment_number,
            });
        }

        // Bound the write by the size the NZB declared, never by the size
        // the article claims. A write past it would extend the file.
        let end = data_begin.saturating_add(data.len() as u64);
        if let Some(declared) = state.declared_bytes
            && end > declared
        {
            return Err(AssemblerError::WriteBeyondDeclaredSize {
                segment: segment_number,
                begin: data_begin,
                end,
                declared,
            });
        }

        // Claim the range before touching the file: a check made after a
        // concurrent write would come too late.
        let displaced = state.claim(index, data_begin, end, displace)?;

        // pwrite: write at offset without seeking — concurrent-safe on the same fd.
        #[cfg(any(test, feature = "test-support"))]
        if let Some(gate) = stall {
            gate.wait();
        }
        let io_start = Instant::now();
        let written = write_all_at(&state.file, data, data_begin);
        // Atomic bitmap update — no write-lock needed.
        let complete = state.settle(index, written.is_ok());
        written?;
        let io_us = io_start.elapsed().as_micros();

        debug!(
            job_id,
            file_id,
            segment = segment_number,
            offset = data_begin,
            len = data.len(),
            io_us,
            "Wrote article segment to file"
        );

        if complete {
            // Flush data to disk so downstream consumers (e.g. direct unpack)
            // can safely read the file immediately after completion.
            if let Err(e) = state.file.sync_data() {
                debug!(job_id, file_id, error = %e, "sync_data failed on completed file");
            }
            info!(
                job_id,
                file_id,
                total_segments = state.total_segments,
                "File assembly complete"
            );
        }

        Ok(Placement {
            file_complete: complete,
            displaced,
        })
    }

    /// Check whether all segments for a file have been written.
    pub fn is_file_complete(&self, job_id: &str, file_id: &str) -> bool {
        let key = FileKey {
            job_id: job_id.to_string(),
            file_id: file_id.to_string(),
        };
        let files = self.files.read();
        files.get(&key).is_some_and(|s| s.is_complete())
    }

    /// Get assembly progress: (segments_written, total_segments).
    ///
    /// Returns `(0, 0)` if the file is not registered.
    pub fn get_file_progress(&self, job_id: &str, file_id: &str) -> (u32, u32) {
        let key = FileKey {
            job_id: job_id.to_string(),
            file_id: file_id.to_string(),
        };
        let files = self.files.read();
        files.get(&key).map(|s| s.progress()).unwrap_or((0, 0))
    }

    /// Get the list of missing segment numbers for a file (1-based).
    ///
    /// Returns an empty vec if the file is complete or not registered.
    pub fn missing_segments(&self, job_id: &str, file_id: &str) -> Vec<u32> {
        let key = FileKey {
            job_id: job_id.to_string(),
            file_id: file_id.to_string(),
        };
        let files = self.files.read();
        files
            .get(&key)
            .map(|s| s.missing_segments())
            .unwrap_or_default()
    }

    /// Remove tracking state for all files belonging to a job.
    pub fn clear_job(&self, job_id: &str) {
        let mut files = self.files.write();
        files.retain(|k, _| k.job_id != job_id);
    }
}

impl Default for FileAssembler {
    fn default() -> Self {
        Self::new()
    }
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::Path;
    use tempfile::TempDir;

    /// Helper: register a file and return its output path.
    fn setup_file(
        assembler: &FileAssembler,
        dir: &Path,
        job: &str,
        file: &str,
        filename: &str,
        total_segments: u32,
    ) -> PathBuf {
        let path = dir.join(filename);
        assembler
            .register_file(job, file, path.clone(), total_segments)
            .unwrap();
        path
    }

    #[test]
    fn test_sequential_assembly() {
        let tmp = TempDir::new().unwrap();
        let assembler = FileAssembler::new();
        let path = setup_file(&assembler, tmp.path(), "j1", "f1", "test.bin", 3);

        // Write 3 segments in order.
        let seg1 = b"AAAA";
        let seg2 = b"BBBB";
        let seg3 = b"CC";

        assert!(!assembler.assemble_article("j1", "f1", 1, 0, seg1).unwrap());
        assert_eq!(assembler.get_file_progress("j1", "f1"), (1, 3));

        assert!(!assembler.assemble_article("j1", "f1", 2, 4, seg2).unwrap());
        assert_eq!(assembler.get_file_progress("j1", "f1"), (2, 3));

        assert!(assembler.assemble_article("j1", "f1", 3, 8, seg3).unwrap());
        assert!(assembler.is_file_complete("j1", "f1"));

        // Verify file contents.
        let contents = fs::read(&path).unwrap();
        assert_eq!(&contents[0..4], b"AAAA");
        assert_eq!(&contents[4..8], b"BBBB");
        assert_eq!(&contents[8..10], b"CC");
    }

    #[test]
    fn test_sparse_segment_numbers_complete() {
        let tmp = TempDir::new().unwrap();
        let assembler = FileAssembler::new();
        assembler
            .register_file_with_segment_numbers(
                "j1",
                "f1",
                tmp.path().join("sparse.bin"),
                &[4, 1, 2, 2],
                &[],
                None,
            )
            .unwrap();
        assert_eq!(assembler.get_file_progress("j1", "f1"), (0, 3));
        assert_eq!(assembler.missing_segments("j1", "f1"), vec![1, 2, 4]);

        assert!(!assembler.assemble_article("j1", "f1", 4, 8, b"DD").unwrap());
        assert!(matches!(
            assembler.assemble_article("j1", "f1", 3, 6, b"CC"),
            Err(AssemblerError::SegmentOutOfRange { segment: 3, .. })
        ));
        assert!(!assembler.assemble_article("j1", "f1", 1, 0, b"AA").unwrap());
        assert_eq!(assembler.missing_segments("j1", "f1"), vec![2]);
        assert!(assembler.assemble_article("j1", "f1", 2, 2, b"BB").unwrap());
        assert!(assembler.is_file_complete("j1", "f1"));
        assert_eq!(assembler.get_file_progress("j1", "f1"), (3, 3));
    }

    #[test]
    fn test_sparse_segment_numbers_seed_completed() {
        let tmp = TempDir::new().unwrap();
        let assembler = FileAssembler::new();
        assembler
            .register_file_with_segment_numbers(
                "j1",
                "f1",
                tmp.path().join("resume.bin"),
                &[1, 5, 9],
                &[5, 9, 7],
                None,
            )
            .unwrap();
        assert_eq!(assembler.get_file_progress("j1", "f1"), (2, 3));
        assert!(assembler.assemble_article("j1", "f1", 1, 0, b"A").unwrap());
    }

    #[test]
    fn test_out_of_order_assembly() {
        let tmp = TempDir::new().unwrap();
        let assembler = FileAssembler::new();
        let path = setup_file(&assembler, tmp.path(), "j1", "f1", "ooo.bin", 3);

        // Write segments out of order: 3, 1, 2.
        let seg1 = b"AAAA";
        let seg2 = b"BBBB";
        let seg3 = b"CC";

        assert!(!assembler.assemble_article("j1", "f1", 3, 8, seg3).unwrap());
        assert_eq!(assembler.get_file_progress("j1", "f1"), (1, 3));

        assert!(!assembler.assemble_article("j1", "f1", 1, 0, seg1).unwrap());
        assert_eq!(assembler.get_file_progress("j1", "f1"), (2, 3));

        assert!(assembler.assemble_article("j1", "f1", 2, 4, seg2).unwrap());
        assert!(assembler.is_file_complete("j1", "f1"));

        // Verify file contents — should be correctly assembled despite ordering.
        let contents = fs::read(&path).unwrap();
        assert_eq!(&contents[0..4], b"AAAA");
        assert_eq!(&contents[4..8], b"BBBB");
        assert_eq!(&contents[8..10], b"CC");
    }

    #[test]
    fn test_completion_detection() {
        let tmp = TempDir::new().unwrap();
        let assembler = FileAssembler::new();
        setup_file(&assembler, tmp.path(), "j1", "f1", "complete.bin", 2);

        assert!(!assembler.is_file_complete("j1", "f1"));
        assert_eq!(assembler.missing_segments("j1", "f1"), vec![1, 2]);

        assembler
            .assemble_article("j1", "f1", 1, 0, b"data")
            .unwrap();
        assert!(!assembler.is_file_complete("j1", "f1"));
        assert_eq!(assembler.missing_segments("j1", "f1"), vec![2]);

        assembler
            .assemble_article("j1", "f1", 2, 4, b"more")
            .unwrap();
        assert!(assembler.is_file_complete("j1", "f1"));
        assert!(assembler.missing_segments("j1", "f1").is_empty());
    }

    #[test]
    fn test_unregistered_file_error() {
        let assembler = FileAssembler::new();
        let result = assembler.assemble_article("j1", "nope", 1, 0, b"data");
        assert!(result.is_err());
        match result.unwrap_err() {
            AssemblerError::FileNotRegistered { job_id, file_id } => {
                assert_eq!(job_id, "j1");
                assert_eq!(file_id, "nope");
            }
            other => panic!("Expected FileNotRegistered, got: {other}"),
        }
    }

    #[test]
    fn test_segment_out_of_range() {
        let tmp = TempDir::new().unwrap();
        let assembler = FileAssembler::new();
        setup_file(&assembler, tmp.path(), "j1", "f1", "range.bin", 3);

        let result = assembler.assemble_article("j1", "f1", 0, 0, b"bad");
        assert!(matches!(
            result.unwrap_err(),
            AssemblerError::SegmentOutOfRange {
                segment: 0,
                total: 3
            }
        ));

        let result = assembler.assemble_article("j1", "f1", 4, 0, b"bad");
        assert!(matches!(
            result.unwrap_err(),
            AssemblerError::SegmentOutOfRange {
                segment: 4,
                total: 3
            }
        ));
    }

    #[test]
    fn test_progress_unregistered() {
        let assembler = FileAssembler::new();
        assert_eq!(assembler.get_file_progress("x", "y"), (0, 0));
        assert!(!assembler.is_file_complete("x", "y"));
    }

    #[test]
    fn test_clear_job() {
        let tmp = TempDir::new().unwrap();
        let assembler = FileAssembler::new();
        setup_file(&assembler, tmp.path(), "j1", "f1", "a.bin", 2);
        setup_file(&assembler, tmp.path(), "j1", "f2", "b.bin", 3);
        setup_file(&assembler, tmp.path(), "j2", "f3", "c.bin", 1);

        assembler.clear_job("j1");
        assert_eq!(assembler.get_file_progress("j1", "f1"), (0, 0));
        assert_eq!(assembler.get_file_progress("j1", "f2"), (0, 0));
        // j2 should still exist.
        assert_eq!(assembler.get_file_progress("j2", "f3"), (0, 1));
    }

    #[test]
    fn test_duplicate_segment_write() {
        let tmp = TempDir::new().unwrap();
        let assembler = FileAssembler::new();
        setup_file(&assembler, tmp.path(), "j1", "f1", "dup.bin", 2);

        assembler
            .assemble_article("j1", "f1", 1, 0, b"first")
            .unwrap();
        assert_eq!(assembler.get_file_progress("j1", "f1"), (1, 2));

        // Writing the same segment again should be idempotent for progress tracking.
        assembler
            .assemble_article("j1", "f1", 1, 0, b"retry")
            .unwrap();
        assert_eq!(assembler.get_file_progress("j1", "f1"), (1, 2));
    }

    #[test]
    fn test_concurrent_different_files() {
        // Ensure the assembler handles multiple files for the same job.
        let tmp = TempDir::new().unwrap();
        let assembler = FileAssembler::new();
        let path_a = setup_file(&assembler, tmp.path(), "j1", "f1", "a.bin", 1);
        let path_b = setup_file(&assembler, tmp.path(), "j1", "f2", "b.bin", 1);

        assert!(
            assembler
                .assemble_article("j1", "f1", 1, 0, b"AAA")
                .unwrap()
        );
        assert!(
            assembler
                .assemble_article("j1", "f2", 1, 0, b"BBB")
                .unwrap()
        );

        assert_eq!(fs::read(&path_a).unwrap(), b"AAA");
        assert_eq!(fs::read(&path_b).unwrap(), b"BBB");
    }

    // -----------------------------------------------------------------------
    // Empty segment data tests (NZBGet v26.1 bug prevention)
    // -----------------------------------------------------------------------

    #[test]
    fn test_empty_data_rejected() {
        let tmp = TempDir::new().unwrap();
        let assembler = FileAssembler::new();
        setup_file(&assembler, tmp.path(), "j1", "f1", "empty.bin", 2);

        let result = assembler.assemble_article("j1", "f1", 1, 0, b"");
        assert!(result.is_err());
        match result.unwrap_err() {
            AssemblerError::EmptySegmentData { segment } => {
                assert_eq!(segment, 1);
            }
            other => panic!("Expected EmptySegmentData, got: {other}"),
        }

        // File should not be marked as having any segments written.
        assert_eq!(assembler.get_file_progress("j1", "f1"), (0, 2));
    }

    #[test]
    fn test_empty_data_does_not_advance_progress() {
        let tmp = TempDir::new().unwrap();
        let assembler = FileAssembler::new();
        setup_file(&assembler, tmp.path(), "j1", "f1", "partial.bin", 3);

        // Write a valid segment first.
        assembler
            .assemble_article("j1", "f1", 1, 0, b"GOOD")
            .unwrap();
        assert_eq!(assembler.get_file_progress("j1", "f1"), (1, 3));

        // Empty segment should fail without advancing progress.
        let result = assembler.assemble_article("j1", "f1", 2, 4, b"");
        assert!(result.is_err());
        assert_eq!(
            assembler.get_file_progress("j1", "f1"),
            (1, 3),
            "Progress must not advance after empty segment error"
        );
        assert_eq!(
            assembler.missing_segments("j1", "f1"),
            vec![2, 3],
            "Empty segment should still be listed as missing"
        );
    }

    #[test]
    fn test_empty_data_does_not_create_zero_byte_file() {
        let tmp = TempDir::new().unwrap();
        let assembler = FileAssembler::new();
        let path = setup_file(&assembler, tmp.path(), "j1", "f1", "zero.bin", 1);

        // Single segment with empty data — must not produce a completed file.
        let result = assembler.assemble_article("j1", "f1", 1, 0, b"");
        assert!(result.is_err());
        assert!(!assembler.is_file_complete("j1", "f1"));

        // File on disk should be empty (opened but never written to).
        let contents = fs::read(&path).unwrap();
        assert!(
            contents.is_empty(),
            "File should have no content after rejected empty segment"
        );
    }

    #[test]
    fn test_valid_data_after_empty_rejection_succeeds() {
        // After an empty segment error, retrying with valid data should work.
        let tmp = TempDir::new().unwrap();
        let assembler = FileAssembler::new();
        let path = setup_file(&assembler, tmp.path(), "j1", "f1", "retry.bin", 1);

        // First attempt: empty → rejected.
        let result = assembler.assemble_article("j1", "f1", 1, 0, b"");
        assert!(result.is_err());

        // Retry with valid data → should succeed and complete.
        assert!(
            assembler
                .assemble_article("j1", "f1", 1, 0, b"VALID")
                .unwrap()
        );
        assert!(assembler.is_file_complete("j1", "f1"));
        assert_eq!(fs::read(&path).unwrap(), b"VALID");
    }

    #[test]
    fn test_duplicate_write_after_completion_does_not_recomplete_file() {
        let tmp = TempDir::new().unwrap();
        let assembler = FileAssembler::new();
        setup_file(&assembler, tmp.path(), "j1", "f1", "dup.bin", 2);

        assert!(
            !assembler
                .assemble_article("j1", "f1", 1, 0, b"AAAA")
                .unwrap()
        );
        assert!(
            assembler
                .assemble_article("j1", "f1", 2, 4, b"BBBB")
                .unwrap()
        );
        assert!(
            !assembler
                .assemble_article("j1", "f1", 2, 4, b"BBBB")
                .unwrap(),
            "rewriting an already-complete segment must not report completion again"
        );
        assert_eq!(assembler.get_file_progress("j1", "f1"), (2, 2));
    }

    #[test]
    fn test_register_with_completed_segments_restores_progress() {
        let tmp = TempDir::new().unwrap();
        let assembler = FileAssembler::new();
        let path = tmp.path().join("restored.bin");
        assembler
            .register_file_with_completed_segments("j1", "f1", path, 3, &[3, 1, 3])
            .unwrap();

        assert_eq!(assembler.get_file_progress("j1", "f1"), (2, 3));
        assert_eq!(assembler.missing_segments("j1", "f1"), vec![2]);
        assert!(!assembler.is_file_complete("j1", "f1"));
    }

    // -----------------------------------------------------------------------
    // Overlapping segments
    // -----------------------------------------------------------------------

    fn is_overlap(result: AssemblerResult<bool>, segment: u32, other: u32) -> bool {
        matches!(
            result,
            Err(AssemblerError::SegmentOverlap { segment: s, other: o, .. })
                if s == segment && o == other
        )
    }

    #[test]
    fn overlapping_segment_is_refused_and_leaves_the_bytes_alone() {
        let tmp = TempDir::new().unwrap();
        let assembler = FileAssembler::new();
        let path = setup_file(&assembler, tmp.path(), "j1", "f1", "o.bin", 2);

        assembler
            .assemble_article("j1", "f1", 1, 0, b"AAAA")
            .unwrap();
        let result = assembler.assemble_article("j1", "f1", 2, 0, b"BBBB");

        assert!(is_overlap(result, 2, 1));
        assert_eq!(fs::read(&path).unwrap(), b"AAAA");
        assert_eq!(assembler.get_file_progress("j1", "f1"), (1, 2));
        assert_eq!(assembler.missing_segments("j1", "f1"), vec![2]);
        assert!(assembler.segment_overlapped("j1", "f1", 2));

        // The refusal left no claim behind: a good copy still fits.
        assert!(
            assembler
                .assemble_article("j1", "f1", 2, 4, b"BBBB")
                .unwrap()
        );
        assert_eq!(fs::read(&path).unwrap(), b"AAAABBBB");
    }

    #[test]
    fn partial_overlap_is_refused_and_adjacent_ranges_are_not() {
        let tmp = TempDir::new().unwrap();
        let assembler = FileAssembler::new();
        let path = setup_file(&assembler, tmp.path(), "j1", "f1", "o.bin", 3);

        assembler
            .assemble_article("j1", "f1", 2, 4, b"BBBB")
            .unwrap();
        // One byte into the segment from either side, and right across it.
        for (begin, data) in [
            (1, b"AAAA".as_slice()),
            (7, b"CCCC".as_slice()),
            (3, b"XXXXXX".as_slice()),
        ] {
            let result = assembler.assemble_article("j1", "f1", 1, begin, data);
            assert!(is_overlap(result, 1, 2), "begin {begin}");
        }
        assembler
            .assemble_article("j1", "f1", 1, 0, b"AAAA")
            .unwrap();
        assert!(assembler.assemble_article("j1", "f1", 3, 8, b"CC").unwrap());
        assert_eq!(fs::read(&path).unwrap(), b"AAAABBBBCC");
        assert!(!assembler.segment_overlapped("j1", "f1", 3));
    }

    #[test]
    fn same_segment_may_rewrite_only_the_same_range() {
        let tmp = TempDir::new().unwrap();
        let assembler = FileAssembler::new();
        setup_file(&assembler, tmp.path(), "j1", "f1", "o.bin", 2);

        for _ in 0..2 {
            assert!(
                !assembler
                    .assemble_article("j1", "f1", 1, 0, b"AAAA")
                    .unwrap()
            );
        }
        assert!(!assembler.segment_overlapped("j1", "f1", 1));
        assert!(is_overlap(
            assembler.assemble_article("j1", "f1", 1, 0, b"AAAAAA"),
            1,
            1
        ));
        assert_eq!(assembler.get_file_progress("j1", "f1"), (1, 2));
    }

    /// Spin until `ready`; a hang fails the test instead of blocking it.
    fn wait_until(ready: impl Fn() -> bool) {
        let deadline = Instant::now() + std::time::Duration::from_secs(30);
        while !ready() {
            assert!(Instant::now() < deadline, "condition never became true");
            std::thread::yield_now();
        }
    }

    #[test]
    fn concurrent_overlapping_writes_have_one_winner() {
        let tmp = TempDir::new().unwrap();
        let assembler = FileAssembler::new();
        let path = setup_file(&assembler, tmp.path(), "j1", "f1", "o.bin", 2);
        let gate = Arc::new(WriteStall::new());
        gate.hold();
        assembler.stall_writes(Arc::clone(&gate));

        std::thread::scope(|scope| {
            let first = scope.spawn(|| assembler.assemble_article("j1", "f1", 1, 0, b"AAAA"));
            wait_until(|| gate.stalled_writes() == 1);
            // The first write has not reached the file yet; its claim counts.
            let second = scope.spawn(|| assembler.assemble_article("j1", "f1", 2, 2, b"BBBB"));
            wait_until(|| second.is_finished() || gate.stalled_writes() == 2);
            gate.release();
            first.join().unwrap().unwrap();
            assert!(is_overlap(second.join().unwrap(), 2, 1));
        });
        assert_eq!(fs::read(&path).unwrap(), b"AAAA");
        assert_eq!(assembler.get_file_progress("j1", "f1"), (1, 2));
    }

    #[test]
    fn a_failed_write_releases_its_claim() {
        let tmp = TempDir::new().unwrap();
        let assembler = FileAssembler::new();
        setup_file(&assembler, tmp.path(), "j1", "f1", "o.bin", 2);
        // Offsets past i64::MAX are refused by the OS.
        let far = u64::MAX - 16;
        assert!(matches!(
            assembler.assemble_article("j1", "f1", 1, far, b"AAAA"),
            Err(AssemblerError::Io(_))
        ));
        assert_eq!(assembler.get_file_progress("j1", "f1"), (0, 2));
        assembler
            .assemble_article("j1", "f1", 1, 0, b"AAAA")
            .unwrap();
        assert_eq!(assembler.get_file_progress("j1", "f1"), (1, 2));
    }

    #[test]
    fn a_misplaced_first_writer_is_displaced() {
        let tmp = TempDir::new().unwrap();
        let assembler = FileAssembler::new();
        let path = setup_file(&assembler, tmp.path(), "j1", "f1", "o.bin", 3);

        // Segment 3 claims segment 2's place first.
        assembler.place_article("j1", "f1", 3, 4, b"CC").unwrap();
        let placed = assembler.place_article("j1", "f1", 2, 4, b"BBBB").unwrap();
        assert_eq!(placed.displaced, vec![3]);
        assert!(!placed.file_complete);
        assert_eq!(assembler.missing_segments("j1", "f1"), vec![1, 3]);

        // The same bad copy again does not take the place back.
        assert!(matches!(
            assembler.place_article("j1", "f1", 3, 4, b"CC"),
            Err(AssemblerError::SegmentOverlap { other: 2, .. })
        ));
        assembler.place_article("j1", "f1", 1, 0, b"AAAA").unwrap();
        let last = assembler.place_article("j1", "f1", 3, 8, b"CC").unwrap();
        assert!(last.file_complete);
        assert!(last.displaced.is_empty());
        assert_eq!(fs::read(&path).unwrap(), b"AAAABBBBCC");
        assert!(assembler.segment_overlapped("j1", "f1", 2));
        assert!(assembler.segment_overlapped("j1", "f1", 3));
        assert!(!assembler.segment_overlapped("j1", "f1", 1));
    }

    #[test]
    fn displacing_waits_for_the_misplaced_write_to_finish() {
        let tmp = TempDir::new().unwrap();
        let assembler = FileAssembler::new();
        let path = setup_file(&assembler, tmp.path(), "j1", "f1", "o.bin", 2);
        let gate = Arc::new(WriteStall::new());
        gate.hold();
        assembler.stall_writes(Arc::clone(&gate));

        std::thread::scope(|scope| {
            let bad = scope.spawn(|| assembler.place_article("j1", "f1", 2, 0, b"BBBB"));
            wait_until(|| gate.stalled_writes() == 1);
            let good = scope.spawn(|| assembler.place_article("j1", "f1", 1, 0, b"AAAA"));
            wait_until(|| assembler.segment_overlapped("j1", "f1", 1));
            assert_eq!(gate.stalled_writes(), 1, "the good write must not start");
            gate.release();
            bad.join().unwrap().unwrap();
            assert_eq!(good.join().unwrap().unwrap().displaced, vec![2]);
        });
        assert_eq!(fs::read(&path).unwrap(), b"AAAA");
        assert_eq!(assembler.missing_segments("j1", "f1"), vec![2]);
    }

    fn written(segment_number: u32, range: Option<(u64, u64)>) -> WrittenSegment {
        WrittenSegment {
            segment_number,
            range,
        }
    }

    #[test]
    fn restored_ranges_are_claimed() {
        let tmp = TempDir::new().unwrap();
        let path = tmp.path().join("r.bin");
        fs::write(&path, b"AAAA").unwrap();
        let assembler = FileAssembler::new();
        let disputed = assembler
            .register_file_with_written_segments(
                "j1",
                "f1",
                path.clone(),
                &[1, 2, 3],
                // Segment 3's place was never recorded.
                &[written(1, Some((0, 4))), written(3, None)],
                None,
            )
            .unwrap();
        assert!(disputed.is_empty());
        assert_eq!(assembler.get_file_progress("j1", "f1"), (2, 3));

        assert!(is_overlap(
            assembler.assemble_article("j1", "f1", 2, 0, b"BBBB"),
            2,
            1
        ));
        assert_eq!(fs::read(&path).unwrap(), b"AAAA");
        assert!(
            assembler
                .assemble_article("j1", "f1", 2, 4, b"BBBB")
                .unwrap(),
            "a segment of unknown range still counts and blocks nothing"
        );
    }

    #[test]
    fn restored_ranges_that_overlap_are_fetched_again() {
        let tmp = TempDir::new().unwrap();
        let assembler = FileAssembler::new();
        let disputed = assembler
            .register_file_with_written_segments(
                "j1",
                "f1",
                tmp.path().join("r.bin"),
                &[1, 2, 3],
                &[
                    written(1, Some((0, 4))),
                    written(2, Some((0, 4))),
                    written(3, Some((8, 4))),
                    written(3, Some((8, 4))),
                ],
                None,
            )
            .unwrap();
        assert_eq!(disputed, vec![1, 2]);
        assert_eq!(assembler.missing_segments("j1", "f1"), vec![1, 2]);
        assert!(assembler.segment_overlapped("j1", "f1", 1));
        assert!(!assembler.segment_overlapped("j1", "f1", 3));
    }
}
