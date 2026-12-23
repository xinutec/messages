//! The backfill's walk over the conversations that still have history to read.

use signal_archiver::telegram::each_or_later;

/// A conversation whose history cannot be read is left for the next sweep, and
/// the ones after it are still walked: an error out of here would end the
/// process, and the live stream with it.
#[tokio::test]
async fn a_failing_conversation_does_not_stop_the_ones_after_it() {
    let mut walked = Vec::new();
    let failed = each_or_later(vec![1, 2, 3], |id| {
        walked.push(id);
        async move {
            anyhow::ensure!(id != 2, "conversation {id} is private now");
            Ok(())
        }
    })
    .await;
    assert_eq!(walked, [1, 2, 3]);
    assert!(failed, "the sweep comes again sooner than its idle hour");
}

#[tokio::test]
async fn a_clean_sweep_says_so() {
    assert!(!each_or_later(vec![1, 2], |_| async { Ok(()) }).await);
}
