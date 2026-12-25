use std::path::Path;

use quick_xml::XmlVersion;
use quick_xml::escape::resolve_predefined_entity;
use quick_xml::events::Event;
use quick_xml::reader::Reader;
use tracing::warn;
use unicode_normalization::UnicodeNormalization;

use crate::error::NzbError;
use crate::models::{Article, JobStatus, NzbFile, NzbJob, Priority};

/// Parse an NZB XML file into an NzbJob.
pub fn parse_nzb(name: &str, data: &[u8]) -> Result<NzbJob, NzbError> {
    parse_nzb_with_passwords(name, data).map(|(job, _)| job)
}

fn parse_nzb_with_passwords(name: &str, data: &[u8]) -> Result<(NzbJob, Vec<String>), NzbError> {
    if data.is_empty() {
        return Err(NzbError::InvalidNzb("NZB data is empty".into()));
    }

    // Detect obviously non-NZB content so the error is actionable rather than
    // "No files found in NZB". Gzip magic, JSON, and HTML are the three most
    // common things an indexer returns when the NZB is unavailable.
    if data.starts_with(&[0x1f, 0x8b]) {
        return Err(NzbError::InvalidNzb(
            "NZB data appears to be gzip-compressed; decompress before parsing".into(),
        ));
    }
    let prefix = &data[..data.len().min(512)];
    let prefix_str = String::from_utf8_lossy(prefix);
    let prefix_lower = prefix_str.to_ascii_lowercase();
    if prefix_lower.trim_start().starts_with('{') || prefix_lower.trim_start().starts_with('[') {
        return Err(NzbError::InvalidNzb(
            "NZB data appears to be a JSON response rather than an NZB XML file".into(),
        ));
    }
    if prefix_lower.contains("<html") || prefix_lower.contains("<!doctype html") {
        return Err(NzbError::InvalidNzb(
            "NZB data appears to be an HTML error page rather than an NZB XML file".into(),
        ));
    }

    let mut reader = Reader::from_reader(data);
    let decoder = reader.decoder();

    let mut files: Vec<NzbFile> = Vec::new();
    let mut current_file: Option<FileBuilder> = None;
    let mut current_groups: Vec<String> = Vec::new();
    let mut current_segments: Vec<SegmentBuilder> = Vec::new();
    let mut in_groups = false;
    let mut in_segments = false;
    let mut buf = Vec::new();
    let mut meta_passwords: Vec<String> = Vec::new();
    let mut reading_password_meta = false;
    // quick-xml >= 0.38 no longer unescapes text inline: `&amp;` arrives as a
    // separate `GeneralRef` event between two `Text` events, and CDATA is its
    // own event too. Element content is therefore accumulated here and only
    // consumed when the element closes.
    let mut text_buf = String::new();

    loop {
        match reader.read_event_into(&mut buf) {
            Ok(Event::Start(ref e)) => match e.local_name().as_ref() {
                b"file" => {
                    text_buf.clear();
                    let mut subject = String::new();
                    let mut date = 0i64;
                    for attr in e.attributes().flatten() {
                        match attr.key.as_ref() {
                            b"subject" => {
                                subject = attr
                                    .decoded_and_normalized_value(XmlVersion::Explicit1_0, decoder)
                                    .map(|v| v.into_owned())
                                    .unwrap_or_else(|_| {
                                        String::from_utf8_lossy(&attr.value).into_owned()
                                    });
                            }
                            b"date" => {
                                date = String::from_utf8_lossy(&attr.value).parse().unwrap_or(0);
                            }
                            _ => {}
                        }
                    }
                    current_file = Some(FileBuilder {
                        subject,
                        _date: date,
                    });
                    current_groups.clear();
                    current_segments.clear();
                }
                b"groups" => in_groups = true,
                b"group" => text_buf.clear(),
                b"segments" => in_segments = true,
                b"segment" => {
                    text_buf.clear();
                    let mut number = 0u32;
                    let mut bytes = 0u64;
                    for attr in e.attributes().flatten() {
                        match attr.key.as_ref() {
                            b"number" => {
                                number = String::from_utf8_lossy(&attr.value).parse().unwrap_or(0);
                            }
                            b"bytes" => {
                                bytes = String::from_utf8_lossy(&attr.value).parse().unwrap_or(0);
                            }
                            _ => {}
                        }
                    }
                    current_segments.push(SegmentBuilder {
                        number,
                        bytes,
                        message_id: String::new(),
                    });
                }
                b"meta" => {
                    text_buf.clear();
                    for attr in e.attributes().flatten() {
                        if attr.key.as_ref() == b"type" && attr.value.as_ref() == b"password" {
                            reading_password_meta = true;
                        }
                    }
                }
                _ => {}
            },
            Ok(Event::End(ref e)) => match e.local_name().as_ref() {
                b"file" => {
                    if let Some(fb) = current_file.take() {
                        let filename = sanitize_filename(&extract_filename(&fb.subject));

                        // Filter out invalid segments: number=0, bytes=0, or
                        // empty message-ID are malformed and would cause
                        // zero-byte files or assembly failures downstream.
                        let valid_count = current_segments.len();
                        current_segments
                            .retain(|s| s.number > 0 && s.bytes > 0 && !s.message_id.is_empty());
                        let dropped = valid_count - current_segments.len();
                        if dropped > 0 {
                            warn!(
                                filename = %filename,
                                dropped,
                                "Dropped {dropped} invalid segment(s) (zero bytes, zero number, or empty message-ID)"
                            );
                        }

                        // Segment numbers are the article identity used by the
                        // assembler. Sort by number (stable, so the first
                        // declaration of a duplicated number wins) and drop
                        // re-declarations: a duplicate would otherwise be
                        // counted twice and the file could never complete.
                        current_segments.sort_by_key(|s| s.number);
                        let before_dedup = current_segments.len();
                        current_segments.dedup_by_key(|s| s.number);
                        let duplicates = before_dedup - current_segments.len();
                        if duplicates > 0 {
                            warn!(
                                filename = %filename,
                                duplicates,
                                "Dropped {duplicates} duplicate segment number(s); kept the first declaration"
                            );
                        }

                        let total_bytes: u64 = current_segments.iter().map(|s| s.bytes).sum();
                        let articles: Vec<Article> = current_segments
                            .drain(..)
                            .map(|s| Article {
                                message_id: s.message_id,
                                segment_number: s.number,
                                bytes: s.bytes,
                                downloaded: false,
                                data_begin: None,
                                data_size: None,
                                crc32: None,
                                tried_servers: Vec::new(),
                                tries: 0,
                            })
                            .collect();

                        let is_par2 = filename.to_lowercase().ends_with(".par2");
                        let (par2_setname, par2_vol, par2_blocks) = if is_par2 {
                            parse_par2_filename(&filename)
                        } else {
                            (None, None, None)
                        };

                        files.push(NzbFile {
                            id: uuid::Uuid::new_v4().to_string(),
                            filename,
                            bytes: total_bytes,
                            bytes_downloaded: 0,
                            is_par2,
                            par2_setname,
                            par2_vol,
                            par2_blocks,
                            assembled: false,
                            groups: current_groups.clone(),
                            articles,
                        });
                    }
                }
                b"groups" => in_groups = false,
                b"group" => {
                    let group = text_buf.trim();
                    if in_groups && !group.is_empty() {
                        current_groups.push(group.to_string());
                    }
                    text_buf.clear();
                }
                b"segments" => in_segments = false,
                b"segment" => {
                    if in_segments && let Some(seg) = current_segments.last_mut() {
                        seg.message_id = text_buf.trim().to_string();
                    }
                    text_buf.clear();
                }
                b"meta" => {
                    if reading_password_meta {
                        meta_passwords.push(text_buf.trim().to_string());
                        reading_password_meta = false;
                    }
                    text_buf.clear();
                }
                _ => {}
            },
            Ok(Event::Text(ref t)) => match t.decode() {
                Ok(text) => text_buf.push_str(&text),
                Err(_) => text_buf.push_str(&String::from_utf8_lossy(t)),
            },
            // Some NZB generators wrap message-IDs in CDATA sections.
            Ok(Event::CData(ref c)) => {
                text_buf.push_str(&String::from_utf8_lossy(c.as_ref()));
            }
            // `&amp;`, `&#38;`, `&#x26;` and friends inside element content.
            Ok(Event::GeneralRef(ref r)) => {
                let name = String::from_utf8_lossy(r.as_ref());
                if let Some(ch) = resolve_char_ref(&name) {
                    text_buf.push(ch);
                } else if let Some(text) = resolve_predefined_entity(&name) {
                    text_buf.push_str(text);
                } else {
                    // Unknown entity: keep it verbatim rather than dropping data.
                    text_buf.push('&');
                    text_buf.push_str(&name);
                    text_buf.push(';');
                }
            }
            Ok(Event::Eof) => break,
            Err(e) => return Err(NzbError::ParseError(format!("XML error: {e}"))),
            _ => {}
        }
        buf.clear();
    }

    if files.is_empty() {
        // Log a snippet of the raw data to help diagnose unexpected content.
        let snippet = String::from_utf8_lossy(&data[..data.len().min(256)]);
        warn!(
            %name,
            first_bytes = %snippet,
            "No <file> elements found in NZB; possible format mismatch or empty/error response"
        );
        return Err(NzbError::InvalidNzb("No files found in NZB".into()));
    }

    disambiguate_duplicate_filenames(&mut files, name);

    let total_bytes: u64 = files.iter().map(|f| f.bytes).sum();
    let article_count: usize = files.iter().map(|f| f.articles.len()).sum();
    let file_count = files.len();

    let job = NzbJob {
        slice_map: None,
        held_par2_bytes: 0,
        id: uuid::Uuid::new_v4().to_string(),
        name: crate::path::sanitize_job_name(name),
        category: "Default".into(),
        status: JobStatus::Queued,
        priority: Priority::Normal,
        total_bytes,
        downloaded_bytes: 0,
        file_count,
        files_completed: 0,
        article_count,
        articles_downloaded: 0,
        articles_failed: 0,
        added_at: chrono::Utc::now(),
        completed_at: None,
        work_dir: std::path::PathBuf::new(), // Set by queue manager
        output_dir: std::path::PathBuf::new(),
        password: meta_passwords.last().cloned(),
        error_message: None,
        speed_bps: 0,
        pp_override: None,
        delete_archives: None,
        server_stats: Vec::new(),
        files,
    };
    Ok((job, meta_passwords))
}

/// Every `<meta type="password">` of an NZB, in document order, without blanks
/// and repeats. An NZB that cannot be parsed has none.
pub fn nzb_passwords(data: &[u8]) -> Vec<String> {
    let mut passwords: Vec<String> = Vec::new();
    if let Ok((_, found)) = parse_nzb_with_passwords("", data) {
        for password in found {
            if !password.is_empty() && !passwords.contains(&password) {
                passwords.push(password);
            }
        }
    }
    passwords
}

/// Parse NZB from a file path.
/// Resolve a numeric character reference body (`#38` or `#x26`) to its char.
fn resolve_char_ref(name: &str) -> Option<char> {
    let digits = name.strip_prefix('#')?;
    let code = match digits.strip_prefix(['x', 'X']) {
        Some(hex) => u32::from_str_radix(hex, 16).ok()?,
        None => digits.parse::<u32>().ok()?,
    };
    char::from_u32(code)
}

pub fn parse_nzb_file(path: &Path) -> Result<NzbJob, NzbError> {
    let data = std::fs::read(path)?;
    let name = path
        .file_stem()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_else(|| "Unknown".into());
    parse_nzb(&name, &data)
}

// ---------------------------------------------------------------------------
// Helpers
// ---------------------------------------------------------------------------

struct FileBuilder {
    subject: String,
    _date: i64,
}

struct SegmentBuilder {
    number: u32,
    bytes: u64,
    message_id: String,
}

/// Sanitize a filename by keeping only its last path component and removing
/// characters that are unsafe on common filesystems (Windows NTFS, Linux ext4,
/// macOS HFS+).
pub fn sanitize_filename(name: &str) -> String {
    // Normalize to NFC first — filenames from NZB subjects may arrive in
    // decomposed (NFD) form, causing duplicate files or lookup failures
    // across platforms (macOS HFS+/APFS uses NFD internally).
    let normalized: String = name.nfc().collect();
    // Keep only the last non-empty path component across both `/` and `\` so
    // crafted NZB subjects like `../../escaped.txt` or `/etc/cron.d/pwn`
    // cannot escape the job's work directory.
    let last_component = normalized
        .rsplit(['/', '\\'])
        .find(|segment| !segment.is_empty())
        .unwrap_or("");
    let mut out = String::with_capacity(last_component.len());
    for ch in last_component.chars() {
        match ch {
            // Illegal on Windows / problematic everywhere
            '<' | '>' | ':' | '"' | '|' | '?' | '*' => {}
            // Control characters (including null)
            c if c.is_control() => {}
            // Bidi overrides/isolates/marks and zero-width spaces enable
            // RTL-override filename spoofing; ZWJ/ZWNJ are kept.
            c if crate::path::is_bidi_or_invisible_control(c) => {}
            _ => out.push(ch),
        }
    }
    // Trim leading/trailing whitespace and trailing dots (Windows rejects
    // trailing dots, and trimming trailing dots also turns `.` and `..` into
    // empty strings).
    let trimmed = out.trim().trim_end_matches('.');
    if trimmed.is_empty() || crate::path::safe_component(trimmed).is_none() {
        // Extremely unlikely, but don't return an empty or unsafe filename
        return "unnamed".to_string();
    }
    trimmed.to_string()
}

/// Give every file in a job its own on-disk name.
///
/// Each file is assembled at `work_dir/<filename>`. Some indexers rewrite
/// every subject of an obfuscated post to the release name, so all of its
/// files (the video, the PAR2 index and the PAR2 volumes) arrive with the
/// same name. Without this they were all written into one file, which left a
/// single corrupt file with no PAR2 set to repair it (rustnzb#368).
///
/// An entry that repeats an earlier one exactly (same name and same article
/// message-ids, as some reposts and fills produce) is dropped: it is the same
/// file, and keeping it would deliver a second copy.
///
/// Otherwise the first file keeps its name; later ones get ` (2)`, ` (3)`,
/// ... before a short extension, or at the end of the name. Names are
/// compared case-insensitively so case-insensitive filesystems cannot collide
/// either. The real names are restored later from the yEnc headers or PAR2
/// metadata.
fn disambiguate_duplicate_filenames(files: &mut Vec<NzbFile>, job_name: &str) {
    let mut entries: std::collections::HashSet<(String, Vec<String>)> =
        std::collections::HashSet::with_capacity(files.len());
    let before = files.len();
    files.retain(|file| {
        let mut ids: Vec<String> = file.articles.iter().map(|a| a.message_id.clone()).collect();
        ids.sort();
        entries.insert((file.filename.to_lowercase(), ids))
    });
    let dropped = before - files.len();
    if dropped > 0 {
        warn!(
            job = %job_name,
            dropped,
            "NZB lists the same file more than once; kept one copy"
        );
    }

    let mut taken: std::collections::HashSet<String> =
        std::collections::HashSet::with_capacity(files.len());
    let mut seen: std::collections::HashSet<String> =
        std::collections::HashSet::with_capacity(files.len());
    // Reserve every original name first so a suffixed name never takes one.
    for file in files.iter() {
        taken.insert(file.filename.to_lowercase());
    }
    let mut renamed = 0usize;
    for file in files.iter_mut() {
        if seen.insert(file.filename.to_lowercase()) {
            continue;
        }
        let (stem, ext) = split_short_extension(&file.filename);
        let mut n = 2usize;
        let candidate = loop {
            let candidate = format!("{stem} ({n}){ext}");
            if taken.insert(candidate.to_lowercase()) {
                break candidate;
            }
            n += 1;
        };
        seen.insert(candidate.to_lowercase());
        file.filename = candidate;
        renamed += 1;
    }
    if renamed > 0 {
        warn!(
            job = %job_name,
            renamed,
            "NZB lists several files under the same name; gave the duplicates unique names"
        );
    }
}

/// Split `name` into `(stem, ".ext")` when it ends in a short alphanumeric
/// extension (1-5 characters), otherwise `(name, "")`. Release names such as
/// `Show.S01E01.1080p.WEB.H264-GROUP` have no extension.
fn split_short_extension(name: &str) -> (&str, &str) {
    if let Some(dot) = name.rfind('.')
        && dot > 0
    {
        let ext = &name[dot + 1..];
        if (1..=5).contains(&ext.len()) && ext.bytes().all(|c| c.is_ascii_alphanumeric()) {
            return (&name[..dot], &name[dot..]);
        }
    }
    (name, "")
}

/// Extract a filename from an NZB subject line.
/// Common pattern: `"Some Post" filename.ext (01/10)`
fn extract_filename(subject: &str) -> String {
    // Try to find quoted filename first
    if let Some(start) = subject.find('"')
        && let Some(end) = subject[start + 1..].find('"')
    {
        return subject[start + 1..start + 1 + end].to_string();
    }

    // Try to find filename before (xx/yy) pattern
    if let Some(paren_pos) = subject.rfind('(') {
        let before_paren = subject[..paren_pos].trim();
        // Take the last space-separated token as filename
        if let Some(last_space) = before_paren.rfind(' ') {
            let candidate = &before_paren[last_space + 1..];
            if candidate.contains('.') {
                return candidate.to_string();
            }
        }
        if before_paren.contains('.') {
            return before_paren.to_string();
        }
    }

    subject.to_string()
}

/// Parse par2 filename for volume/block info.
/// Patterns: `setname.vol00+01.par2` and `setname.vol00-01.par2`.
///
/// Both separators are emitted by real PAR2 creators/indexers. The plus form
/// is the traditional par2cmdline spelling; the hyphen form is also common in
/// NZBs generated by newer posting tools.
pub fn parse_par2_filename(filename: &str) -> (Option<String>, Option<u32>, Option<u32>) {
    let lower = filename.to_lowercase();
    if !lower.ends_with(".par2") {
        return (None, None, None);
    }

    let without_ext = &filename[..filename.len() - 5];

    // Check for .volNN+NN / .volNN-NN pattern.
    if let Some(vol_pos) = without_ext.to_lowercase().rfind(".vol") {
        let setname = without_ext[..vol_pos].to_string();
        let vol_part = &without_ext[vol_pos + 4..];

        if let Some(separator_pos) = vol_part.find(['+', '-']) {
            let vol_text = &vol_part[..separator_pos];
            let blocks_text = &vol_part[separator_pos + 1..];
            if !vol_text.is_empty()
                && !blocks_text.is_empty()
                && vol_text.chars().all(|c| c.is_ascii_digit())
                && blocks_text.chars().all(|c| c.is_ascii_digit())
                && let (Ok(vol), Ok(blocks)) = (vol_text.parse(), blocks_text.parse())
            {
                return (Some(setname), Some(vol), Some(blocks));
            }
        }
    }

    // No volume info — this is the index par2
    let setname = without_ext.to_string();
    (Some(setname), None, None)
}

#[cfg(test)]
mod tests {
    use super::*;

    // -----------------------------------------------------------------------
    // extract_filename tests
    // -----------------------------------------------------------------------

    #[test]
    fn test_extract_filename_quoted() {
        let subject = r#"Some Poster "myfile.rar" (01/10)"#;
        assert_eq!(extract_filename(subject), "myfile.rar");
    }

    #[test]
    fn test_extract_filename_quoted_with_spaces() {
        let subject = r#"Poster "My File Name.part01.rar" (01/10)"#;
        assert_eq!(extract_filename(subject), "My File Name.part01.rar");
    }

    #[test]
    fn test_extract_filename_before_parens() {
        let subject = "Some.Movie.2024.720p.BluRay.x264-GROUP file.rar (01/50)";
        assert_eq!(extract_filename(subject), "file.rar");
    }

    #[test]
    fn test_extract_filename_dotted_name_before_parens() {
        let subject = "movie.mkv (1/1)";
        assert_eq!(extract_filename(subject), "movie.mkv");
    }

    #[test]
    fn test_extract_filename_no_pattern() {
        // No quotes, no parens — returns whole subject
        let subject = "just some text without pattern";
        assert_eq!(extract_filename(subject), "just some text without pattern");
    }

    #[test]
    fn test_extract_filename_obfuscated_hash() {
        // Common obfuscated pattern — no quotes, hash before parens, no dot
        // Falls through all patterns → returns full subject
        let subject = "a8f3c72d1e4b5689 (1/50)";
        assert_eq!(extract_filename(subject), "a8f3c72d1e4b5689 (1/50)");
    }

    // -----------------------------------------------------------------------
    // parse_par2_filename tests
    // -----------------------------------------------------------------------

    #[test]
    fn test_parse_par2_with_volume() {
        let (set, vol, blocks) = parse_par2_filename("MyDownload.vol00+01.par2");
        assert_eq!(set, Some("MyDownload".into()));
        assert_eq!(vol, Some(0));
        assert_eq!(blocks, Some(1));
    }

    #[test]
    fn test_parse_par2_with_large_volume() {
        let (set, vol, blocks) = parse_par2_filename("data.vol15+16.par2");
        assert_eq!(set, Some("data".into()));
        assert_eq!(vol, Some(15));
        assert_eq!(blocks, Some(16));
    }

    #[test]
    fn test_parse_par2_with_hyphenated_volume() {
        let (set, vol, blocks) = parse_par2_filename("data.vol63-67.par2");
        assert_eq!(set, Some("data".into()));
        assert_eq!(vol, Some(63));
        assert_eq!(blocks, Some(67));
    }

    #[test]
    fn test_parse_par2_index() {
        let (set, vol, blocks) = parse_par2_filename("MyDownload.par2");
        assert_eq!(set, Some("MyDownload".into()));
        assert_eq!(vol, None);
        assert_eq!(blocks, None);
    }

    #[test]
    fn test_parse_par2_not_par2() {
        let (set, vol, blocks) = parse_par2_filename("myfile.rar");
        assert_eq!(set, None);
        assert_eq!(vol, None);
        assert_eq!(blocks, None);
    }

    #[test]
    fn test_parse_par2_case_insensitive() {
        let (set, _, _) = parse_par2_filename("MyFile.PAR2");
        assert_eq!(set, Some("MyFile".into()));

        let (set2, vol, blocks) = parse_par2_filename("MyFile.Vol00+01.PAR2");
        assert_eq!(set2, Some("MyFile".into()));
        assert_eq!(vol, Some(0));
        assert_eq!(blocks, Some(1));

        let (set3, vol3, blocks3) = parse_par2_filename("MyFile.Vol63-67.PAR2");
        assert_eq!(set3, Some("MyFile".into()));
        assert_eq!(vol3, Some(63));
        assert_eq!(blocks3, Some(67));
    }

    // -----------------------------------------------------------------------
    // parse_nzb tests
    // -----------------------------------------------------------------------

    #[test]
    fn test_parse_nzb_basic() {
        let nzb_data = br#"<?xml version="1.0" encoding="UTF-8"?>
<nzb xmlns="http://www.newzbin.com/DTD/2003/nzb">
  <file poster="test@example.com" date="1234567890" subject="test.rar (1/2)">
    <groups><group>alt.binaries.test</group></groups>
    <segments>
      <segment number="1" bytes="768000">article1@example.com</segment>
      <segment number="2" bytes="768000">article2@example.com</segment>
    </segments>
  </file>
</nzb>"#;

        let job = parse_nzb("test", nzb_data).unwrap();
        assert_eq!(job.name, "test");
        assert_eq!(job.file_count, 1);
        assert_eq!(job.article_count, 2);
        assert_eq!(job.total_bytes, 1536000);
        assert_eq!(job.files[0].articles[0].message_id, "article1@example.com");
    }

    /// quick-xml >= 0.38 splits element content around entity references, so
    /// a message-ID or password containing `&amp;` must be reassembled rather
    /// than truncated to its last fragment.
    #[test]
    fn test_parse_nzb_entities_in_text_and_attributes() {
        let nzb_data = br#"<?xml version="1.0" encoding="UTF-8"?>
<nzb xmlns="http://www.newzbin.com/DTD/2003/nzb">
  <head>
    <meta type="password">my &amp; secret &#38; more &#x26; end</meta>
  </head>
  <file poster="p@x.com" date="100" subject="&quot;a &amp; b.rar&quot; (1/1)">
    <groups>
      <group>alt.binaries.test</group>
      <group>alt.binaries.b&amp;w</group>
    </groups>
    <segments>
      <segment number="1" bytes="100">part1&amp;2@example.com</segment>
      <segment number="2" bytes="100"><![CDATA[cdata&raw@example.com]]></segment>
    </segments>
  </file>
</nzb>"#;

        let job = parse_nzb("entities", nzb_data).unwrap();
        assert_eq!(job.password.as_deref(), Some("my & secret & more & end"));
        assert_eq!(job.files[0].filename, "a & b.rar");
        assert_eq!(
            job.files[0].groups,
            vec![
                "alt.binaries.test".to_string(),
                "alt.binaries.b&w".to_string()
            ]
        );
        assert_eq!(job.files[0].articles[0].message_id, "part1&2@example.com");
        assert_eq!(job.files[0].articles[1].message_id, "cdata&raw@example.com");
    }

    #[test]
    fn test_parse_nzb_multiple_files() {
        let nzb_data = br#"<?xml version="1.0" encoding="UTF-8"?>
<nzb xmlns="http://www.newzbin.com/DTD/2003/nzb">
  <file poster="p@x.com" date="100" subject="Some Post file1.rar (1/2)">
    <groups><group>alt.test</group></groups>
    <segments>
      <segment number="1" bytes="500000">seg1@x</segment>
    </segments>
  </file>
  <file poster="p@x.com" date="100" subject="Some Post file2.rar (2/2)">
    <groups><group>alt.test</group></groups>
    <segments>
      <segment number="1" bytes="300000">seg2@x</segment>
    </segments>
  </file>
</nzb>"#;

        let job = parse_nzb("multi", nzb_data).unwrap();
        assert_eq!(job.file_count, 2);
        assert_eq!(job.article_count, 2);
        assert_eq!(job.total_bytes, 800000);
        assert_eq!(job.files[0].filename, "file1.rar");
        assert_eq!(job.files[1].filename, "file2.rar");
    }

    #[test]
    fn test_parse_nzb_multiple_groups() {
        let nzb_data = br#"<?xml version="1.0" encoding="UTF-8"?>
<nzb xmlns="http://www.newzbin.com/DTD/2003/nzb">
  <file poster="p@x.com" date="100" subject="test.rar (1/1)">
    <groups>
      <group>alt.binaries.test</group>
      <group>alt.binaries.misc</group>
    </groups>
    <segments>
      <segment number="1" bytes="100000">seg@x</segment>
    </segments>
  </file>
</nzb>"#;

        let job = parse_nzb("groups", nzb_data).unwrap();
        assert_eq!(job.files[0].groups.len(), 2);
        assert_eq!(job.files[0].groups[0], "alt.binaries.test");
        assert_eq!(job.files[0].groups[1], "alt.binaries.misc");
    }

    #[test]
    fn every_meta_password_is_listed_once_in_order() {
        let nzb = br#"<nzb xmlns="http://www.newzbin.com/DTD/2003/nzb"><head>
<meta type="password">one</meta><meta type="password">a &amp; b</meta>
<meta type="password"> </meta><meta type="password">one</meta></head>
<file poster="a" date="1" subject="&quot;x.rar&quot; yEnc (1/1)"><groups><group>a.b</group></groups>
<segments><segment bytes="10" number="1">a@b</segment></segments></file></nzb>"#;
        assert_eq!(nzb_passwords(nzb), ["one", "a & b"]);
        assert!(nzb_passwords(b"not an nzb").is_empty());
    }

    #[test]
    fn test_parse_nzb_with_password() {
        let nzb_data = br#"<?xml version="1.0" encoding="UTF-8"?>
<nzb xmlns="http://www.newzbin.com/DTD/2003/nzb">
  <head>
    <meta type="password">secret123</meta>
  </head>
  <file poster="p@x.com" date="100" subject="test.rar (1/1)">
    <groups><group>alt.test</group></groups>
    <segments>
      <segment number="1" bytes="100">seg@x</segment>
    </segments>
  </file>
</nzb>"#;

        let job = parse_nzb("password", nzb_data).unwrap();
        assert_eq!(job.password.as_deref(), Some("secret123"));
    }

    #[test]
    fn test_parse_nzb_par2_detection() {
        let nzb_data = br#"<?xml version="1.0" encoding="UTF-8"?>
<nzb xmlns="http://www.newzbin.com/DTD/2003/nzb">
  <file poster="p@x.com" date="100" subject="Post data.par2 (1/1)">
    <groups><group>alt.test</group></groups>
    <segments>
      <segment number="1" bytes="1000">s1@x</segment>
    </segments>
  </file>
  <file poster="p@x.com" date="100" subject="Post data.vol00-01.par2 (1/1)">
    <groups><group>alt.test</group></groups>
    <segments>
      <segment number="1" bytes="2000">s2@x</segment>
    </segments>
  </file>
  <file poster="p@x.com" date="100" subject="Post data.rar (1/1)">
    <groups><group>alt.test</group></groups>
    <segments>
      <segment number="1" bytes="3000">s3@x</segment>
    </segments>
  </file>
</nzb>"#;

        let job = parse_nzb("par2", nzb_data).unwrap();
        assert_eq!(job.file_count, 3);

        // Index par2
        assert!(job.files[0].is_par2);
        assert_eq!(job.files[0].par2_setname.as_deref(), Some("data"));
        assert!(job.files[0].par2_vol.is_none());

        // Volume par2
        assert!(job.files[1].is_par2);
        assert_eq!(job.files[1].par2_setname.as_deref(), Some("data"));
        assert_eq!(job.files[1].par2_vol, Some(0));
        assert_eq!(job.files[1].par2_blocks, Some(1));

        // Not par2
        assert!(!job.files[2].is_par2);
        assert!(job.files[2].par2_setname.is_none());
    }

    /// rustnzb#368: an obfuscated post whose subjects all carry the release
    /// name must not assemble every file into the same path.
    #[test]
    fn duplicate_subject_names_get_unique_filenames() {
        let mut nzb = String::from(
            r#"<?xml version="1.0" encoding="UTF-8"?>
<nzb xmlns="http://www.newzbin.com/DTD/2003/nzb">"#,
        );
        for i in 1..=12 {
            nzb.push_str(&format!(
                r#"<file poster="p@x.com" date="100" subject="[{i}/12] - &quot;Show.S06E05.German.1080p.WEB.H264-GRP&quot; yEnc (1/1)">
    <groups><group>alt.test</group></groups>
    <segments><segment number="1" bytes="100">m{i}@x</segment></segments>
  </file>"#
            ));
        }
        nzb.push_str("</nzb>");

        let job = parse_nzb("dup", nzb.as_bytes()).unwrap();
        assert_eq!(job.file_count, 12);
        let names: std::collections::HashSet<String> = job
            .files
            .iter()
            .map(|f| f.filename.to_lowercase())
            .collect();
        assert_eq!(names.len(), 12, "every file needs its own name: {names:?}");
        assert_eq!(
            job.files[0].filename,
            "Show.S06E05.German.1080p.WEB.H264-GRP"
        );
        assert_eq!(
            job.files[1].filename,
            "Show.S06E05.German.1080p.WEB.H264-GRP (2)"
        );
        assert_eq!(
            job.files[11].filename,
            "Show.S06E05.German.1080p.WEB.H264-GRP (12)"
        );
    }

    #[test]
    fn duplicate_names_keep_extension_and_skip_taken_names() {
        let nzb = br#"<?xml version="1.0" encoding="UTF-8"?>
<nzb xmlns="http://www.newzbin.com/DTD/2003/nzb">
  <file poster="p" date="1" subject="&quot;a.mkv&quot; (1/1)"><groups><group>g</group></groups>
    <segments><segment number="1" bytes="1">m1@x</segment></segments></file>
  <file poster="p" date="1" subject="&quot;A.MKV&quot; (1/1)"><groups><group>g</group></groups>
    <segments><segment number="1" bytes="1">m2@x</segment></segments></file>
  <file poster="p" date="1" subject="&quot;a (2).mkv&quot; (1/1)"><groups><group>g</group></groups>
    <segments><segment number="1" bytes="1">m3@x</segment></segments></file>
  <file poster="p" date="1" subject="&quot;b.par2&quot; (1/1)"><groups><group>g</group></groups>
    <segments><segment number="1" bytes="1">m4@x</segment></segments></file>
</nzb>"#;
        let job = parse_nzb("dup", nzb).unwrap();
        let names: Vec<&str> = job.files.iter().map(|f| f.filename.as_str()).collect();
        assert_eq!(names, ["a.mkv", "A (3).MKV", "a (2).mkv", "b.par2"]);
    }

    /// A repost listing the very same file twice is one file, not two.
    #[test]
    fn exact_repeated_entries_are_dropped_not_renamed() {
        let nzb = br#"<?xml version="1.0" encoding="UTF-8"?>
<nzb xmlns="http://www.newzbin.com/DTD/2003/nzb">
  <file poster="p" date="1" subject="&quot;a.mkv&quot; (1/2)"><groups><group>g</group></groups>
    <segments><segment number="1" bytes="1">m1@x</segment><segment number="2" bytes="1">m2@x</segment></segments></file>
  <file poster="p" date="2" subject="&quot;a.mkv&quot; (1/2)"><groups><group>g</group></groups>
    <segments><segment number="2" bytes="1">m2@x</segment><segment number="1" bytes="1">m1@x</segment></segments></file>
  <file poster="p" date="3" subject="&quot;a.mkv&quot; (1/1)"><groups><group>g</group></groups>
    <segments><segment number="1" bytes="1">m9@x</segment></segments></file>
</nzb>"#;
        let job = parse_nzb("repost", nzb).unwrap();
        let names: Vec<&str> = job.files.iter().map(|f| f.filename.as_str()).collect();
        assert_eq!(names, ["a.mkv", "a (2).mkv"]);
        assert_eq!(job.file_count, 2);
        assert_eq!(job.article_count, 3);
    }

    #[test]
    fn test_parse_nzb_empty_returns_error() {
        let nzb_data = br#"<?xml version="1.0" encoding="UTF-8"?>
<nzb xmlns="http://www.newzbin.com/DTD/2003/nzb">
</nzb>"#;

        let result = parse_nzb("empty", nzb_data);
        assert!(result.is_err());
        match result {
            Err(NzbError::InvalidNzb(msg)) => assert!(msg.contains("No files")),
            _ => panic!("Expected InvalidNzb error"),
        }
    }

    #[test]
    fn test_parse_nzb_invalid_xml() {
        let result = parse_nzb("bad", b"this is not xml at all <<<<");
        // Should either parse error or return InvalidNzb (no files)
        assert!(result.is_err());
    }

    #[test]
    fn test_parse_nzb_segment_ordering() {
        let nzb_data = br#"<?xml version="1.0" encoding="UTF-8"?>
<nzb xmlns="http://www.newzbin.com/DTD/2003/nzb">
  <file poster="p@x.com" date="100" subject="test.rar (1/1)">
    <groups><group>alt.test</group></groups>
    <segments>
      <segment number="3" bytes="100">seg3@x</segment>
      <segment number="1" bytes="100">seg1@x</segment>
      <segment number="2" bytes="100">seg2@x</segment>
    </segments>
  </file>
</nzb>"#;

        let job = parse_nzb("order", nzb_data).unwrap();
        let articles = &job.files[0].articles;
        assert_eq!(articles.len(), 3);
        // Segments are sorted by segment number regardless of XML order,
        // and each keeps the message-ID it was declared with.
        assert_eq!(articles[0].segment_number, 1);
        assert_eq!(articles[0].message_id, "seg1@x");
        assert_eq!(articles[1].segment_number, 2);
        assert_eq!(articles[1].message_id, "seg2@x");
        assert_eq!(articles[2].segment_number, 3);
        assert_eq!(articles[2].message_id, "seg3@x");
    }

    #[test]
    fn test_parse_nzb_duplicate_segment_numbers_keep_first() {
        let nzb_data = br#"<?xml version="1.0" encoding="UTF-8"?>
<nzb xmlns="http://www.newzbin.com/DTD/2003/nzb">
  <file poster="p@x.com" date="100" subject="test.rar (1/1)">
    <groups><group>alt.test</group></groups>
    <segments>
      <segment number="2" bytes="200">seg2@x</segment>
      <segment number="1" bytes="100">seg1-first@x</segment>
      <segment number="1" bytes="999">seg1-repost@x</segment>
    </segments>
  </file>
</nzb>"#;

        let job = parse_nzb("dups", nzb_data).unwrap();
        let file = &job.files[0];
        let numbers: Vec<u32> = file.articles.iter().map(|a| a.segment_number).collect();
        assert_eq!(numbers, vec![1, 2]);
        assert_eq!(file.articles[0].message_id, "seg1-first@x");
        assert_eq!(file.articles[0].bytes, 100);
        // File size and job counters must not include the dropped duplicate.
        assert_eq!(file.bytes, 300);
        assert_eq!(job.total_bytes, 300);
        assert_eq!(job.article_count, 2);
    }

    #[test]
    fn test_parse_nzb_segment_gaps_are_preserved_sorted() {
        let nzb_data = br#"<?xml version="1.0" encoding="UTF-8"?>
<nzb xmlns="http://www.newzbin.com/DTD/2003/nzb">
  <file poster="p@x.com" date="100" subject="test.rar (1/1)">
    <groups><group>alt.test</group></groups>
    <segments>
      <segment number="4" bytes="100">seg4@x</segment>
      <segment number="1" bytes="100">seg1@x</segment>
      <segment number="2" bytes="100">seg2@x</segment>
    </segments>
  </file>
</nzb>"#;

        let job = parse_nzb("gaps", nzb_data).unwrap();
        let numbers: Vec<u32> = job.files[0]
            .articles
            .iter()
            .map(|a| a.segment_number)
            .collect();
        assert_eq!(numbers, vec![1, 2, 4]);
    }

    #[test]
    fn test_parse_nzb_article_initial_state() {
        let nzb_data = br#"<?xml version="1.0" encoding="UTF-8"?>
<nzb xmlns="http://www.newzbin.com/DTD/2003/nzb">
  <file poster="p@x.com" date="100" subject="test.rar (1/1)">
    <groups><group>alt.test</group></groups>
    <segments>
      <segment number="1" bytes="50000">art@x</segment>
    </segments>
  </file>
</nzb>"#;

        let job = parse_nzb("state", nzb_data).unwrap();
        let article = &job.files[0].articles[0];
        assert_eq!(article.message_id, "art@x");
        assert_eq!(article.segment_number, 1);
        assert_eq!(article.bytes, 50000);
        assert!(!article.downloaded);
        assert!(article.data_begin.is_none());
        assert!(article.data_size.is_none());
        assert!(article.crc32.is_none());
        assert!(article.tried_servers.is_empty());
        assert_eq!(article.tries, 0);
    }

    #[test]
    fn test_parse_nzb_job_initial_state() {
        let nzb_data = br#"<?xml version="1.0" encoding="UTF-8"?>
<nzb xmlns="http://www.newzbin.com/DTD/2003/nzb">
  <file poster="p@x.com" date="100" subject="test.rar (1/1)">
    <groups><group>alt.test</group></groups>
    <segments>
      <segment number="1" bytes="100">s@x</segment>
    </segments>
  </file>
</nzb>"#;

        let job = parse_nzb("init", nzb_data).unwrap();
        assert_eq!(job.status, JobStatus::Queued);
        assert_eq!(job.priority, Priority::Normal);
        assert_eq!(job.downloaded_bytes, 0);
        assert_eq!(job.files_completed, 0);
        assert_eq!(job.articles_downloaded, 0);
        assert_eq!(job.articles_failed, 0);
        assert!(job.completed_at.is_none());
        assert!(job.password.is_none());
        assert!(job.error_message.is_none());
        assert_eq!(job.category, "Default");
    }

    // -----------------------------------------------------------------------
    // sanitize_filename tests
    // -----------------------------------------------------------------------

    #[test]
    fn test_sanitize_removes_unsafe_chars() {
        assert_eq!(sanitize_filename(r#"file<name>.rar"#), "filename.rar");
        assert_eq!(sanitize_filename(r#""myfile.mkv""#), "myfile.mkv");
        assert_eq!(sanitize_filename("file:name.rar"), "filename.rar");
        assert_eq!(sanitize_filename("file|name?.rar"), "filename.rar");
    }

    #[test]
    fn test_sanitize_preserves_normal_names() {
        assert_eq!(sanitize_filename("movie.part01.rar"), "movie.part01.rar");
        assert_eq!(
            sanitize_filename("My.Movie.2024.1080p.WEB-DL.mkv"),
            "My.Movie.2024.1080p.WEB-DL.mkv"
        );
    }

    #[test]
    fn test_sanitize_trims_whitespace_and_dots() {
        assert_eq!(sanitize_filename("  file.rar  "), "file.rar");
        assert_eq!(sanitize_filename("file.rar..."), "file.rar");
    }

    #[test]
    fn test_sanitize_empty_returns_unnamed() {
        assert_eq!(sanitize_filename(""), "unnamed");
        assert_eq!(sanitize_filename("<>:"), "unnamed");
    }

    #[test]
    fn test_sanitize_strips_path_traversal_and_keeps_last_component() {
        assert_eq!(sanitize_filename("../../escaped.txt"), "escaped.txt");
        assert_eq!(sanitize_filename("/some/absolute/path/abs.txt"), "abs.txt");
        assert_eq!(sanitize_filename(r"..\..\windows\evil.txt"), "evil.txt");
        assert_eq!(sanitize_filename(r"C:\Users\victim\evil.txt"), "evil.txt");
        assert_eq!(sanitize_filename("folder/sub/"), "sub");
        for degenerate in [".", "..", "../../..", "/", "\\", "dir/.."] {
            assert_eq!(sanitize_filename(degenerate), "unnamed", "{degenerate}");
        }
        for input in [
            "../../escaped.txt",
            "/some/absolute/path/abs.txt",
            r"C:\Users\victim\evil.txt",
            "dir/..",
            "...",
        ] {
            let cleaned = sanitize_filename(input);
            assert!(
                crate::path::safe_component(&cleaned).is_some(),
                "sanitize_filename({input:?}) = {cleaned:?} must be a safe component"
            );
            assert!(
                crate::path::safe_join(Path::new("/work"), &cleaned).is_some(),
                "sanitize_filename({input:?}) = {cleaned:?} must safe_join"
            );
        }
    }

    #[test]
    fn test_parse_nzb_strips_traversal_and_absolute_paths_in_subjects() {
        let nzb_data = br#"<?xml version="1.0" encoding="UTF-8"?>
<nzb xmlns="http://www.newzbin.com/DTD/2003/nzb">
  <file poster="p@x.com" date="100" subject="&quot;../../escaped.txt&quot; yEnc (1/1)">
    <groups><group>alt.test</group></groups>
    <segments>
      <segment number="1" bytes="10">seg1@x</segment>
    </segments>
  </file>
  <file poster="p@x.com" date="100" subject="&quot;/some/absolute/path/abs.txt&quot; yEnc (1/1)">
    <groups><group>alt.test</group></groups>
    <segments>
      <segment number="1" bytes="10">seg2@x</segment>
    </segments>
  </file>
</nzb>"#;

        let job = parse_nzb("traversal_test", nzb_data).unwrap();
        assert_eq!(job.files[0].filename, "escaped.txt");
        assert_eq!(job.files[1].filename, "abs.txt");
    }

    // -----------------------------------------------------------------------
    // XML entity unescaping in subject attributes
    // -----------------------------------------------------------------------

    #[test]
    fn test_parse_nzb_unescapes_xml_entities_in_subject() {
        // NZB subjects commonly contain &#34; (numeric entity for ")
        // and &lt;/&gt; for angle brackets. The parser must unescape
        // these so extract_filename can find the quoted filename.
        let nzb_data = br#"<?xml version="1.0" encoding="UTF-8"?>
<nzb xmlns="http://www.newzbin.com/DTD/2003/nzb">
  <file poster="p@x.com" date="100" subject="&lt; Release.Name &gt; - &#34;Release.Name.part01.rar&#34; yEnc (01/10)">
    <groups><group>alt.test</group></groups>
    <segments>
      <segment number="1" bytes="100">seg@x</segment>
    </segments>
  </file>
</nzb>"#;

        let job = parse_nzb("entity_test", nzb_data).unwrap();
        // After unescaping &#34; → ", extract_filename should find the
        // quoted name "Release.Name.part01.rar"
        assert_eq!(job.files[0].filename, "Release.Name.part01.rar");
    }

    #[test]
    fn test_parse_nzb_unescapes_amp_entities() {
        let nzb_data = br#"<?xml version="1.0" encoding="UTF-8"?>
<nzb xmlns="http://www.newzbin.com/DTD/2003/nzb">
  <file poster="p@x.com" date="100" subject="His &amp; Hers S01E01 &#34;His.and.Hers.S01E01.mkv&#34; (1/1)">
    <groups><group>alt.test</group></groups>
    <segments>
      <segment number="1" bytes="100">seg@x</segment>
    </segments>
  </file>
</nzb>"#;

        let job = parse_nzb("amp_test", nzb_data).unwrap();
        assert_eq!(job.files[0].filename, "His.and.Hers.S01E01.mkv");
    }

    // -----------------------------------------------------------------------
    // Unicode NFC normalization tests
    // -----------------------------------------------------------------------

    #[test]
    fn test_sanitize_normalizes_nfd_to_nfc() {
        // "café.rar" in NFD: 'e' + combining acute accent (U+0301)
        let nfd = "caf\u{0065}\u{0301}.rar";
        // Should produce NFC: precomposed 'é' (U+00E9)
        assert_eq!(sanitize_filename(nfd), "caf\u{00E9}.rar");
    }

    #[test]
    fn test_sanitize_strips_bidi_and_invisible_controls() {
        assert_eq!(sanitize_filename("clip\u{202E}4pm.exe"), "clip4pm.exe");
        assert_eq!(
            sanitize_filename("\u{FEFF}\u{2066}a\u{200B}b\u{200E}.mkv\u{2069}"),
            "ab.mkv"
        );
        assert_eq!(sanitize_filename("\u{202E}\u{200F}"), "unnamed");
    }

    #[test]
    fn test_sanitize_keeps_joiners_cjk_and_accents() {
        let family = "\u{1F468}\u{200D}\u{1F469}\u{200D}\u{1F467}.jpg";
        assert_eq!(sanitize_filename(family), family);
        let persian = "\u{0645}\u{06CC}\u{200C}\u{062E}\u{0648}\u{0627}\u{0647}\u{0645}.txt";
        assert_eq!(sanitize_filename(persian), persian);
        for text in [
            "進撃の巨人 第1話.mkv",
            "Amélie.Poulain.mkv",
            "Ñandú über straße.rar",
        ] {
            assert_eq!(sanitize_filename(text), text);
        }
    }

    #[test]
    fn test_parse_nzb_normalizes_job_name() {
        let nzb_data = br#"<?xml version="1.0" encoding="UTF-8"?>
<nzb xmlns="http://www.newzbin.com/DTD/2003/nzb">
  <file poster="p@x.com" date="100" subject="test.rar (1/1)">
    <groups><group>alt.test</group></groups>
    <segments>
      <segment number="1" bytes="100">s@x</segment>
    </segments>
  </file>
</nzb>"#;

        // Pass NFD name: "café" decomposed
        let job = parse_nzb("caf\u{0065}\u{0301}", nzb_data).unwrap();
        // Job name should be NFC
        assert_eq!(job.name, "caf\u{00E9}");
    }

    #[test]
    fn test_parse_nzb_sanitizes_job_name() {
        let nzb_data = br#"<?xml version="1.0" encoding="UTF-8"?>
<nzb xmlns="http://www.newzbin.com/DTD/2003/nzb">
  <file poster="p@x.com" date="100" subject="test.rar (1/1)">
    <groups><group>alt.test</group></groups>
    <segments>
      <segment number="1" bytes="100">s@x</segment>
    </segments>
  </file>
</nzb>"#;

        for (input, expected) in [
            ("a:b*c?d", "a-b_c_d"),
            (".", "unnamed"),
            ("Trailing.Dot.", "Trailing.Dot"),
            (" padded ", "padded"),
            ("CON", "_CON"),
        ] {
            assert_eq!(parse_nzb(input, nzb_data).unwrap().name, expected);
        }
    }

    #[test]
    fn test_extract_filename_with_angle_brackets() {
        // After XML unescaping, subjects look like:
        // < Release > - "filename.rar" yEnc (01/10)
        let subject = r#"< Mayday.S26E10 > - "Mayday.S26E10.part01.rar" yEnc (01/57)"#;
        assert_eq!(extract_filename(subject), "Mayday.S26E10.part01.rar");
    }

    // -----------------------------------------------------------------------
    // Empty / zero-byte segment handling tests
    // -----------------------------------------------------------------------

    #[test]
    fn test_parse_nzb_drops_zero_byte_segments() {
        let nzb_data = br#"<?xml version="1.0" encoding="UTF-8"?>
<nzb xmlns="http://www.newzbin.com/DTD/2003/nzb">
  <file poster="p@x.com" date="100" subject="test.rar (1/1)">
    <groups><group>alt.test</group></groups>
    <segments>
      <segment number="1" bytes="500000">good@x</segment>
      <segment number="2" bytes="0">zerobytes@x</segment>
      <segment number="3" bytes="300000">also-good@x</segment>
    </segments>
  </file>
</nzb>"#;

        let job = parse_nzb("zero_bytes", nzb_data).unwrap();
        assert_eq!(
            job.files[0].articles.len(),
            2,
            "Zero-byte segment should be dropped"
        );
        assert_eq!(job.files[0].articles[0].message_id, "good@x");
        assert_eq!(job.files[0].articles[1].message_id, "also-good@x");
        assert_eq!(
            job.total_bytes, 800000,
            "Total bytes should exclude zero-byte segment"
        );
    }

    #[test]
    fn test_parse_nzb_drops_zero_number_segments() {
        let nzb_data = br#"<?xml version="1.0" encoding="UTF-8"?>
<nzb xmlns="http://www.newzbin.com/DTD/2003/nzb">
  <file poster="p@x.com" date="100" subject="test.rar (1/1)">
    <groups><group>alt.test</group></groups>
    <segments>
      <segment number="0" bytes="500000">bad-number@x</segment>
      <segment number="1" bytes="500000">good@x</segment>
    </segments>
  </file>
</nzb>"#;

        let job = parse_nzb("zero_num", nzb_data).unwrap();
        assert_eq!(
            job.files[0].articles.len(),
            1,
            "Zero-number segment should be dropped"
        );
        assert_eq!(job.files[0].articles[0].message_id, "good@x");
    }

    #[test]
    fn test_parse_nzb_drops_empty_message_id_segments() {
        let nzb_data = br#"<?xml version="1.0" encoding="UTF-8"?>
<nzb xmlns="http://www.newzbin.com/DTD/2003/nzb">
  <file poster="p@x.com" date="100" subject="test.rar (1/1)">
    <groups><group>alt.test</group></groups>
    <segments>
      <segment number="1" bytes="500000"></segment>
      <segment number="2" bytes="500000">good@x</segment>
    </segments>
  </file>
</nzb>"#;

        let job = parse_nzb("empty_msgid", nzb_data).unwrap();
        assert_eq!(
            job.files[0].articles.len(),
            1,
            "Empty message-ID segment should be dropped"
        );
        assert_eq!(job.files[0].articles[0].message_id, "good@x");
    }

    #[test]
    fn test_parse_nzb_all_segments_invalid_creates_empty_file() {
        // All segments are invalid — file should still be created but with
        // zero articles and zero bytes. This matches NZB spec (file exists
        // but has no downloadable content).
        let nzb_data = br#"<?xml version="1.0" encoding="UTF-8"?>
<nzb xmlns="http://www.newzbin.com/DTD/2003/nzb">
  <file poster="p@x.com" date="100" subject="test.rar (1/1)">
    <groups><group>alt.test</group></groups>
    <segments>
      <segment number="0" bytes="0"></segment>
      <segment number="0" bytes="500000">bad@x</segment>
    </segments>
  </file>
</nzb>"#;

        let job = parse_nzb("all_invalid", nzb_data).unwrap();
        assert_eq!(job.files[0].articles.len(), 0);
        assert_eq!(job.files[0].bytes, 0);
        assert_eq!(job.total_bytes, 0);
        assert_eq!(job.article_count, 0);
    }

    #[test]
    fn test_parse_nzb_mixed_valid_invalid_segments_across_files() {
        let nzb_data = br#"<?xml version="1.0" encoding="UTF-8"?>
<nzb xmlns="http://www.newzbin.com/DTD/2003/nzb">
  <file poster="p@x.com" date="100" subject="file1.rar (1/2)">
    <groups><group>alt.test</group></groups>
    <segments>
      <segment number="1" bytes="100">s1@x</segment>
      <segment number="2" bytes="0">bad@x</segment>
    </segments>
  </file>
  <file poster="p@x.com" date="100" subject="file2.rar (2/2)">
    <groups><group>alt.test</group></groups>
    <segments>
      <segment number="1" bytes="200">s2@x</segment>
      <segment number="2" bytes="300">s3@x</segment>
    </segments>
  </file>
</nzb>"#;

        let job = parse_nzb("mixed", nzb_data).unwrap();
        assert_eq!(job.file_count, 2);
        assert_eq!(
            job.files[0].articles.len(),
            1,
            "file1 should have 1 valid segment"
        );
        assert_eq!(job.files[0].bytes, 100);
        assert_eq!(
            job.files[1].articles.len(),
            2,
            "file2 should have 2 valid segments"
        );
        assert_eq!(job.files[1].bytes, 500);
        assert_eq!(job.total_bytes, 600);
        assert_eq!(job.article_count, 3);
    }

    #[test]
    fn test_parse_nzb_negative_bytes_parsed_as_zero() {
        // Negative values in unsigned parse → unwrap_or(0) → dropped
        let nzb_data = br#"<?xml version="1.0" encoding="UTF-8"?>
<nzb xmlns="http://www.newzbin.com/DTD/2003/nzb">
  <file poster="p@x.com" date="100" subject="test.rar (1/1)">
    <groups><group>alt.test</group></groups>
    <segments>
      <segment number="1" bytes="-1">neg@x</segment>
      <segment number="2" bytes="500000">good@x</segment>
    </segments>
  </file>
</nzb>"#;

        let job = parse_nzb("neg_bytes", nzb_data).unwrap();
        // "-1" fails u64 parse → unwrap_or(0) → dropped by bytes > 0 filter
        assert_eq!(job.files[0].articles.len(), 1);
        assert_eq!(job.files[0].articles[0].message_id, "good@x");
    }

    #[test]
    fn test_parse_nzb_missing_bytes_attr_treated_as_zero() {
        // Missing bytes attribute → unwrap_or(0) → dropped
        let nzb_data = br#"<?xml version="1.0" encoding="UTF-8"?>
<nzb xmlns="http://www.newzbin.com/DTD/2003/nzb">
  <file poster="p@x.com" date="100" subject="test.rar (1/1)">
    <groups><group>alt.test</group></groups>
    <segments>
      <segment number="1">no-bytes@x</segment>
      <segment number="2" bytes="500000">good@x</segment>
    </segments>
  </file>
</nzb>"#;

        let job = parse_nzb("no_bytes_attr", nzb_data).unwrap();
        assert_eq!(job.files[0].articles.len(), 1);
        assert_eq!(job.files[0].articles[0].message_id, "good@x");
    }

    // -----------------------------------------------------------------------
    // Namespace-prefix handling (local_name fix)
    // -----------------------------------------------------------------------

    #[test]
    fn test_parse_nzb_namespace_prefixed_elements() {
        // Some indexers/generators use namespace-prefixed elements like <nzb:file>.
        // local_name() strips the prefix, so this must parse correctly.
        let nzb_data = br#"<?xml version="1.0" encoding="UTF-8"?>
<nzb:nzb xmlns:nzb="http://www.newzbin.com/DTD/2003/nzb">
  <nzb:file poster="p@x.com" date="100" subject="test.rar (1/1)">
    <nzb:groups><nzb:group>alt.test</nzb:group></nzb:groups>
    <nzb:segments>
      <nzb:segment number="1" bytes="500000">ns-seg@x</nzb:segment>
    </nzb:segments>
  </nzb:file>
</nzb:nzb>"#;

        let job = parse_nzb("ns_test", nzb_data).unwrap();
        assert_eq!(job.file_count, 1);
        assert_eq!(job.files[0].articles.len(), 1);
        assert_eq!(job.files[0].articles[0].message_id, "ns-seg@x");
        assert_eq!(job.files[0].groups, vec!["alt.test"]);
    }

    // -----------------------------------------------------------------------
    // CDATA segment message-ID handling
    // -----------------------------------------------------------------------

    #[test]
    fn test_parse_nzb_cdata_segment_message_id() {
        // Message-IDs wrapped in CDATA sections must be extracted correctly.
        let nzb_data = br#"<?xml version="1.0" encoding="UTF-8"?>
<nzb xmlns="http://www.newzbin.com/DTD/2003/nzb">
  <file poster="p@x.com" date="100" subject="test.rar (1/1)">
    <groups><group>alt.test</group></groups>
    <segments>
      <segment number="1" bytes="500000"><![CDATA[cdata-msgid@example.com]]></segment>
      <segment number="2" bytes="300000">plain-msgid@example.com</segment>
    </segments>
  </file>
</nzb>"#;

        let job = parse_nzb("cdata_test", nzb_data).unwrap();
        assert_eq!(job.files[0].articles.len(), 2);
        assert_eq!(
            job.files[0].articles[0].message_id,
            "cdata-msgid@example.com"
        );
        assert_eq!(
            job.files[0].articles[1].message_id,
            "plain-msgid@example.com"
        );
    }

    // -----------------------------------------------------------------------
    // Early detection of non-NZB content
    // -----------------------------------------------------------------------

    #[test]
    fn test_parse_nzb_empty_data_returns_error() {
        let result = parse_nzb("empty", b"");
        assert!(result.is_err());
        match result {
            Err(NzbError::InvalidNzb(msg)) => assert!(msg.contains("empty")),
            _ => panic!("Expected InvalidNzb error for empty data"),
        }
    }

    #[test]
    fn test_parse_nzb_gzip_data_returns_error() {
        // Gzip magic bytes — should be detected before XML parsing.
        let result = parse_nzb("gzip", &[0x1f, 0x8b, 0x08, 0x00]);
        assert!(result.is_err());
        match result {
            Err(NzbError::InvalidNzb(msg)) => assert!(msg.contains("gzip")),
            _ => panic!("Expected InvalidNzb error for gzip data"),
        }
    }

    #[test]
    fn test_parse_nzb_json_data_returns_error() {
        let result = parse_nzb("json", b"{\"error\": \"not found\"}");
        assert!(result.is_err());
        match result {
            Err(NzbError::InvalidNzb(msg)) => assert!(msg.contains("JSON")),
            _ => panic!("Expected InvalidNzb error for JSON data"),
        }
    }

    #[test]
    fn test_parse_nzb_html_data_returns_error() {
        let result = parse_nzb(
            "html",
            b"<!DOCTYPE html><html><body>NZB not found</body></html>",
        );
        assert!(result.is_err());
        match result {
            Err(NzbError::InvalidNzb(msg)) => assert!(msg.contains("HTML")),
            _ => panic!("Expected InvalidNzb error for HTML data"),
        }
    }
}
