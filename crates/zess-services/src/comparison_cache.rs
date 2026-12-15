use std::collections::{HashMap, VecDeque};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use anyhow::Result;
use zess_error::SharedError;
use zess_git::ComparisonContent;

use crate::watcher::{Query, QueryKey};
use crate::{
    BackgroundJob, BackgroundState, ComparisonFile, IndexDocument, JobScheduler, QueryPoll,
    QueryResult,
};

const MAX_SNAPSHOTS: usize = 128;
const MAX_TEXT_BYTES: usize = 32 * 1024 * 1024;

enum Snapshot {
    File(ComparisonFile),
    Index(IndexDocument),
    Staged(ComparisonContent<zess_git::StagedDiff>),
}

impl Snapshot {
    fn text_bytes(&self) -> usize {
        match self {
            Self::File(ComparisonFile::Text(text)) => text.len_bytes(),
            Self::Staged(ComparisonContent::Text(diff)) => {
                diff.original.len() + diff.staged.len() + diff.patch.as_ref().map_or(0, String::len)
            }
            _ => 0,
        }
    }

    fn response(&self) -> QueryResult {
        match self {
            Self::File(file) => QueryResult::ComparisonFile(file.clone()),
            Self::Index(index) => QueryResult::IndexDocument(index.clone()),
            Self::Staged(diff) => QueryResult::StagedDocument(diff.clone()),
        }
    }
}

struct Entry {
    job: BackgroundJob,
    subscribers: usize,
    revision: u64,
    snapshot: Option<Snapshot>,
}

impl Entry {
    fn poll(&mut self, scheduler: &JobScheduler, revision: &AtomicU64) -> Result<QueryPoll> {
        let current = revision.load(Ordering::Acquire);
        let query = &self.job.query;
        let registration = self.job.state.registration();
        let stale_snapshot = self.snapshot.is_some() && !query.cache_is_current(registration);
        if current != self.revision || stale_snapshot {
            self.job.state.cancel();
            self.job.state = BackgroundState::WaitingRegistration {
                registration: query.registration(),
            };
            self.revision = current;
            self.snapshot = None;
        }
        if let Some(snapshot) = &self.snapshot {
            return Ok(QueryPoll::Ready(Ok(snapshot.response())));
        }
        let result = self.job.poll(scheduler)?;
        let QueryPoll::Ready(Ok(result)) = result else {
            return Ok(result);
        };
        let registration = self.job.state.registration().clone();
        self.job.state = BackgroundState::WaitingRegistration {
            registration: registration.clone(),
        };
        if revision.load(Ordering::Acquire) != current
            || !self.job.query.cache_is_current(&registration)
        {
            return Ok(QueryPoll::Pending);
        }
        if self.subscribers == 1 && matches!(result, QueryResult::IndexDocument(_)) {
            return Ok(QueryPoll::Ready(Ok(result)));
        }
        let snapshot = match result {
            QueryResult::ComparisonFile(file) => Snapshot::File(file),
            QueryResult::IndexDocument(index) => Snapshot::Index(index),
            QueryResult::StagedDocument(diff) => Snapshot::Staged(diff),
            _ => unreachable!("comparison job returned another kind of result"),
        };
        let response = snapshot.response();
        self.snapshot = Some(snapshot);
        Ok(QueryPoll::Ready(Ok(response)))
    }
}

#[derive(Default)]
pub(crate) struct ComparisonCache {
    subscriptions: HashMap<u64, Result<Arc<Query>, SharedError>>,
    entries: HashMap<QueryKey, Entry>,
    released: VecDeque<(QueryKey, usize)>,
}

impl ComparisonCache {
    pub(crate) fn start(&mut self, handle: u64, job: BackgroundJob) {
        let key = job.query.key.clone();
        if let Some(entry) = self.entries.get(&key)
            && let Err(error) = entry.job.state.registration().ready()
        {
            self.fail(&key, &error);
        }
        self.subscriptions.insert(handle, Ok(job.query.clone()));
        self.released.retain(|(released, _)| *released != key);
        let entry = self.entries.entry(key).or_insert(Entry {
            job,
            subscribers: 0,
            revision: 0,
            snapshot: None,
        });
        if matches!(entry.snapshot, Some(Snapshot::Index(_))) {
            entry.snapshot = None;
        }
        entry.subscribers += 1;
    }

    pub(crate) fn query(&mut self, handle: u64) -> Option<Result<Arc<Query>, SharedError>> {
        let subscription = self.subscriptions.get(&handle)?.clone();
        if subscription.is_err() {
            self.subscriptions.remove(&handle);
        }
        Some(subscription)
    }

    pub(crate) fn poll(
        &mut self,
        handle: u64,
        key: &QueryKey,
        scheduler: &JobScheduler,
        revision: &AtomicU64,
    ) -> Result<QueryPoll> {
        let entry = self
            .entries
            .get_mut(key)
            .expect("each subscription should have a comparison job");
        let result = entry.poll(scheduler, revision);
        if matches!(result, Ok(QueryPoll::Pending)) {
            return result;
        }
        if entry.subscribers > 1
            && let Ok(QueryPoll::Ready(Err(error))) | Err(error) = result
        {
            let error = SharedError::from(error);
            self.subscriptions.remove(&handle);
            self.fail(key, &error);
            return Ok(QueryPoll::Ready(Err(error.into())));
        }
        self.cancel(handle);
        result
    }

    fn fail(&mut self, key: &QueryKey, error: &SharedError) {
        if let Some(entry) = self.entries.remove(key) {
            entry.job.cancel();
        }
        for subscription in self.subscriptions.values_mut() {
            if subscription.as_ref().is_ok_and(|query| query.key == *key) {
                *subscription = Err(error.clone());
            }
        }
    }

    pub(crate) fn cancel(&mut self, handle: u64) {
        let Some(Ok(query)) = self.subscriptions.remove(&handle) else {
            return;
        };
        let entry = self
            .entries
            .get_mut(&query.key)
            .expect("each subscription should have a comparison job");
        entry.subscribers -= 1;
        if entry.subscribers != 0 {
            return;
        }
        // Git applies user-configured filters to index text. A repository watch cannot
        // tell us whether a subsequent invocation would produce the same output.
        let Some(snapshot @ (Snapshot::File(_) | Snapshot::Staged(_))) = &entry.snapshot else {
            self.entries.remove(&query.key).unwrap().job.cancel();
            return;
        };
        self.released
            .push_back((query.key.clone(), snapshot.text_bytes()));
        let mut bytes = self.released.iter().map(|(_, bytes)| bytes).sum::<usize>();
        while self.released.len() > MAX_SNAPSHOTS || bytes > MAX_TEXT_BYTES {
            let (key, size) = self.released.pop_front().unwrap();
            self.entries.remove(&key);
            bytes -= size;
        }
    }

    pub(crate) fn invalidate(&mut self, key: &QueryKey) {
        if self
            .entries
            .get(key)
            .is_some_and(|entry| entry.subscribers == 0)
        {
            self.entries.remove(key);
            self.released.retain(|(released, _)| released != key);
        }
    }

    pub(crate) fn jobs(&self) -> usize {
        self.entries.len() - self.released.len()
    }

    pub(crate) fn cancel_all(&mut self) {
        self.subscriptions.clear();
        self.released.clear();
        for (_, entry) in self.entries.drain() {
            entry.job.cancel();
        }
    }
}
