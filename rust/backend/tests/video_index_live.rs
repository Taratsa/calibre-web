//! Needs a scratch Manticore: `MANTICORE_URL=http://127.0.0.1:19308 VIDEO_DATA_DIR=../../frontend/src/data
//! cargo test --release --test video_index_live -- --ignored`. Never point it at production.

use taratsa_backend::{manticore::Manticore, video_index};

#[tokio::test]
#[ignore = "needs a scratch Manticore"]
async fn rebuild_indexes_titles_and_subtitles_of_the_catalogue() {
    let manticore = Manticore::from_env().expect("MANTICORE_URL");
    let source = video_index::load(&video_index::data_directory()).expect("catalogue loads");
    assert!(!source.is_empty());
    let (videos, passages) = manticore.rebuild_videos(&source).await.expect("rebuild");
    assert_eq!(videos, source.len());
    assert!(passages >= videos, "every video has at least its title");
    // A second run replaces, never duplicates.
    let (_, again) = manticore
        .rebuild_videos(&source)
        .await
        .expect("rebuild again");
    assert_eq!(again, passages);
}
