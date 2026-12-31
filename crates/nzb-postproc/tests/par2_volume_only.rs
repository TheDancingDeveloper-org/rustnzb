//! A post can ship only `.volNN+NN.par2` recovery volumes, without the plain
//! `.par2` index. Those volumes carry the critical packets too, so a readable
//! volume must still drive verification instead of the first file being used
//! as the index.

mod support;

use std::fs;

use nzb_core::models::StageStatus;
use nzb_postproc::{PostProcConfig, run_pipeline};
use support::par2_fixture::Par2Fixture;

#[tokio::test]
async fn volume_only_par2_set_survives_a_corrupt_first_volume() {
    let dir = tempfile::tempdir().unwrap();
    let contents = b"intact-media-payload";
    let mut fixture = Par2Fixture::new();
    fixture = fixture.add_file("clip.mkv", contents);
    fixture.write_index(&dir.path().join("release.vol01+02.par2"));
    fs::write(dir.path().join("release.vol00+01.par2"), b"not a par2 file").unwrap();
    fs::write(dir.path().join("clip.mkv"), contents).unwrap();

    let config = PostProcConfig {
        articles_failed: 1,
        content_articles_failed: 1,
        skip_extract: true,
        cleanup_after_extract: false,
        ..Default::default()
    };
    let result = run_pipeline(dir.path(), &config).await;
    assert!(result.success, "{:?}", result.stages);
    let verify = result
        .stages
        .iter()
        .find(|stage| stage.name == "Verify")
        .unwrap();
    assert_eq!(verify.status, StageStatus::Success);
    assert!(
        result.stages.iter().all(|stage| stage.name != "Repair"),
        "{:?}",
        result.stages
    );
}
