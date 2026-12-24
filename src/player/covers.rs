use crate::{info::is_video_still, Framework, Hit};
use std::collections::VecDeque;
use tokio::task::JoinSet;

const MAX_CACHED: usize = 64;

/// Finds missing covers of played tracks.
#[derive(Default)]
pub(super) struct CoverLoader {
    jobs: JoinSet<(Hit, Option<String>)>,
    pending: Vec<Hit>,
    known: VecDeque<(Hit, Option<String>)>,
}

impl CoverLoader {
    /// The best address so far. Starts a lookup if a better one may exist.
    pub(super) fn get(&mut self, sdk: &Framework, hit: &Hit) -> Option<String> {
        let own = hit.cover_url.clone();
        if own.as_ref().is_some_and(|url| !is_video_still(url)) {
            return own;
        }
        if let Some((_, found)) = self.known.iter().find(|(known, _)| known == hit) {
            return found.clone().or(own);
        }
        if !self.pending.contains(hit) {
            self.pending.push(hit.clone());
            let (sdk, hit) = (sdk.clone(), hit.clone());
            self.jobs.spawn(async move {
                let cover = sdk.cover(&hit).await.ok().flatten();
                (hit, cover.map(|cover| cover.url))
            });
        }
        own
    }

    pub(super) fn is_busy(&self) -> bool {
        !self.jobs.is_empty()
    }

    /// Cancel safe. True after a lookup has finished.
    pub(super) async fn finished(&mut self) -> bool {
        match self.jobs.join_next().await {
            Some(Ok((hit, found))) => {
                self.pending.retain(|pending| *pending != hit);
                self.known.push_back((hit, found));
                if self.known.len() > MAX_CACHED {
                    self.known.pop_front();
                }
                true
            }
            Some(Err(_)) => {
                self.pending.clear();
                false
            }
            None => false,
        }
    }
}
