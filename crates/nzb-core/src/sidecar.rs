//! Release sidecars: small files such as an NFO or a checksum list that
//! describe a release without being part of it. Losing one must not fail a
//! job whose real content is intact.

use std::collections::HashSet;

use crate::models::NzbJob;

/// Whether `name` is a release sidecar by its extension.
///
/// Only formats that never hold a download's content are listed. Images and
/// text files are left out: they can be what the user asked for.
pub fn is_sidecar_name(name: &str) -> bool {
    let Some((_, extension)) = name.rsplit_once('.') else {
        return false;
    };
    [
        "nfo", "sfv", "srr", "srs", "md5", "sha1", "sha256", "sha512",
    ]
    .iter()
    .any(|sidecar| extension.eq_ignore_ascii_case(sidecar))
}

/// Ids of the job's sidecar files. Empty when the job holds nothing else
/// besides PAR2 files: its sidecars are then the content.
pub fn sidecar_file_ids(job: &NzbJob) -> HashSet<String> {
    let (sidecars, content): (Vec<_>, Vec<_>) = job
        .files
        .iter()
        .filter(|file| !file.is_par2)
        .partition(|file| is_sidecar_name(&file.filename));
    if content.is_empty() {
        return HashSet::new();
    }
    sidecars.into_iter().map(|file| file.id.clone()).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_formats_that_never_hold_content_are_sidecars() {
        for name in ["release.nfo", "RELEASE.NFO", "sums.sfv", "a.b.sha256"] {
            assert!(is_sidecar_name(name), "{name}");
        }
        for name in [
            "photo.jpg",
            "book.txt",
            "movie.mkv",
            "release.par2",
            "nfo",
            "noext",
        ] {
            assert!(!is_sidecar_name(name), "{name}");
        }
    }
}
