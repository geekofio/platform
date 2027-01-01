//! A request's body, held to a size and a time.

use std::time::Duration;

use http_body_util::BodyExt;
use hyper::body::Incoming;

/// The whole body, or none where it is over `limit`, late or broken. What is over the limit is
/// read and thrown away, so that the answer reaches a caller who is still sending.
pub(crate) async fn read(mut body: Incoming, limit: usize, wait: Duration) -> Option<Vec<u8>> {
    let all = async {
        let mut kept = Vec::new();
        let mut over = false;
        while let Some(frame) = body.frame().await {
            let Ok(data) = frame.ok()?.into_data() else {
                continue;
            };
            over |= data.len() > limit.saturating_sub(kept.len());
            if !over {
                kept.extend_from_slice(&data);
            }
        }
        (!over).then_some(kept)
    };
    tokio::time::timeout(wait, all).await.ok().flatten()
}
