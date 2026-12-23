//! `label_unnamed_par2_files` (rustnzb#368): PAR2 files that arrive without a
//! `.par2` extension are identified by their packet magic and named as an
//! index or a volume, and nothing else is touched.
#![cfg(unix)]

use std::path::Path;

use mock_nntp_server::damage::{DamageRelease, RECOVERY_VOLUME_BLOCKS};
use nzb_postproc::label_unnamed_par2_files;

const RELEASE: &str = "Show.S06E05.German.1080p.WEB.H264-GRP";

/// The video under the release name, the PAR2 index and volumes as
/// `RELEASE (2)`, `RELEASE (3)`, ... with no extensions.
fn write_unlabelled(release: &DamageRelease, dir: &Path) {
    std::fs::write(dir.join(RELEASE), &release.data_files[0].payload).unwrap();
    let par2_payloads = std::iter::once(&release.par2_index.payload)
        .chain(release.volumes.iter().map(|v| &v.file.payload));
    for (n, payload) in (2..).zip(par2_payloads) {
        std::fs::write(dir.join(format!("{RELEASE} ({n})")), payload).unwrap();
    }
}

#[test]
fn labelling_names_index_and_volumes_and_ignores_other_files() {
    let release = DamageRelease::generate_with_volumes(RELEASE, 368, &RECOVERY_VOLUME_BLOCKS);
    let job = tempfile::tempdir().unwrap();
    write_unlabelled(&release, job.path());
    std::fs::write(job.path().join("PAR2-lookalike"), b"PAR2 but not a packet").unwrap();

    let labelled = label_unnamed_par2_files(job.path());
    assert_eq!(labelled, 1 + release.volumes.len());

    let mut names: Vec<String> = std::fs::read_dir(job.path())
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    names.sort();
    assert!(
        names.contains(&RELEASE.to_string()),
        "video untouched: {names:?}"
    );
    assert!(names.contains(&"PAR2-lookalike".to_string()), "{names:?}");
    assert!(
        names.contains(&format!("{RELEASE} (2).par2")),
        "index: {names:?}"
    );
    let volumes = names
        .iter()
        .filter(|n| n.contains(".vol") && n.ends_with(".par2"))
        .count();
    assert_eq!(volumes, release.volumes.len(), "{names:?}");

    // Running it again changes nothing.
    assert_eq!(label_unnamed_par2_files(job.path()), 0);
}
