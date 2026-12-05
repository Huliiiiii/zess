use std::collections::{HashMap, HashSet, VecDeque};
use std::path::{Component, Path, PathBuf};
use std::sync::mpsc::TryRecvError;
use std::sync::{Arc, Weak};

use crate::query::{QueryPoll, QueryRequest, QueryResult};
use anyhow::{Result, anyhow, bail};
use zess_error::SharedError;

use crate::filesystem::{Request, Snapshot};
use crate::jobs::{Cancellation, Job, JobScheduler};
use crate::watcher::{Query, QueryKey, Registration};
use crate::workspace::Workspace;

const RELEASED_SNAPSHOTS: usize = 32;

type Outcome = Result<Arc<Snapshot>, SharedError>;

#[derive(Clone)]
struct CacheBinding {
    query: Weak<Query>,
    registration: Arc<Registration>,
}

impl CacheBinding {
    fn new(query: &Arc<Query>) -> Self {
        Self {
            query: Arc::downgrade(query),
            registration: query.registration(),
        }
    }

    fn is_current(&self) -> bool {
        self.query
            .upgrade()
            .is_some_and(|query| query.cache_is_current(&self.registration))
    }
}

struct CachedSnapshot {
    snapshot: Arc<Snapshot>,
    binding: CacheBinding,
}

struct Subscription {
    path: PathBuf,
    relative: String,
    request: Request,
    state: SubscriptionState,
    query: Arc<Query>,
    registration: Arc<Registration>,
}

enum SubscriptionState {
    Waiting,
    Reading,
    Ready(Outcome),
    Failed(anyhow::Error),
}

impl Subscription {
    fn ready(&mut self) -> Result<bool, SharedError> {
        self.registration.ready()?;
        self.registration = self.query.registration();
        self.registration.ready()?;
        Ok(self.query.cache_is_current(&self.registration))
    }
}

struct Flight {
    job: Job<Result<Arc<Snapshot>>>,
    subscribers: HashSet<u64>,
    binding: CacheBinding,
    retained_query: Option<Arc<Query>>,
}

#[derive(Default)]
struct Entry {
    snapshot: Option<CachedSnapshot>,
    flight: Option<Flight>,
}

impl Entry {
    fn current_snapshot(&self) -> Option<&CachedSnapshot> {
        self.snapshot
            .as_ref()
            .filter(|cached| cached.binding.is_current())
    }

    fn retain_live_data(&mut self) -> bool {
        if self
            .snapshot
            .as_ref()
            .is_some_and(|cached| cached.binding.query.strong_count() == 0)
        {
            self.snapshot = None;
        }
        self.snapshot.is_some() || self.flight.is_some()
    }

    fn invalidate(&mut self) {
        self.snapshot = None;
        if let Some(flight) = self.flight.take() {
            flight.job.cancel();
        }
    }
}

#[derive(Default)]
pub(crate) struct FsCache {
    entries: HashMap<PathBuf, Entry>,
    subscriptions: HashMap<u64, Subscription>,
    retained_queries: VecDeque<Arc<Query>>,
    revision: u64,
}

#[derive(Clone, Copy)]
enum Detach {
    Cancel,
    Retain,
}

impl FsCache {
    pub(crate) const fn revision(&self) -> u64 {
        self.revision
    }

    pub(crate) fn len(&self) -> usize {
        self.entries
            .values()
            .filter(|entry| entry.snapshot.is_some())
            .count()
    }

    pub(crate) fn jobs(&self) -> usize {
        self.subscriptions.len()
    }

    pub(crate) fn remove_unused_entry(&mut self, path: &Path) {
        if let Some(entry) = self.entries.get_mut(path)
            && !entry.retain_live_data()
        {
            self.entries.remove(path);
        }
    }

    pub(crate) fn remove_unused_entries(&mut self) {
        self.entries.retain(|_, entry| entry.retain_live_data());
    }

    pub(crate) fn cached_query(&self, query_request: &QueryRequest) -> Result<Option<QueryResult>> {
        if !matches!(
            query_request,
            QueryRequest::List { .. } | QueryRequest::Preview { .. }
        ) {
            return Ok(None);
        }
        let (relative, request) = Request::from_query(query_request)?;
        let path = key(relative)?;
        let Some(cached) = self.entries.get(&path).and_then(Entry::current_snapshot) else {
            return Ok(None);
        };
        cached.snapshot.response(relative, request).map(Some)
    }

    pub(crate) fn invalidate(&mut self) {
        // Dropping each receiver prevents its worker from publishing into a newer read.
        for (_, mut entry) in self.entries.drain() {
            entry.invalidate();
        }
        for subscription in self.subscriptions.values_mut() {
            subscription.state = SubscriptionState::Waiting;
        }
        self.retained_queries.clear();
        self.revision += 1;
    }

    pub(crate) fn invalidate_path(&mut self, path: &Path) {
        if let Some(mut entry) = self.entries.remove(path) {
            entry.invalidate();
        }
        self.retained_queries
            .retain(|query| !matches!(&query.key, QueryKey::Filesystem(key) if key == path));
        for subscription in self.subscriptions.values_mut() {
            if subscription.path == path {
                subscription.state = SubscriptionState::Waiting;
            }
        }
    }

    pub(crate) fn cancel_all(&mut self) {
        for entry in self.entries.values_mut() {
            if let Some(flight) = entry.flight.take() {
                flight.job.cancel();
            }
        }
        self.subscriptions.clear();
        self.retained_queries.clear();
        self.remove_unused_entries();
    }

    fn retain_query(&mut self, query: Arc<Query>) {
        self.retained_queries
            .retain(|retained| retained.key != query.key);
        self.retained_queries.push_back(query);
        if self.retained_queries.len() > RELEASED_SNAPSHOTS {
            let evicted = self.retained_queries.pop_front().unwrap();
            let QueryKey::Filesystem(path) = &evicted.key else {
                unreachable!()
            };
            let path = path.clone();
            drop(evicted);
            self.remove_unused_entry(&path);
        }
    }

    fn detach(
        &mut self,
        handle: u64,
        action: Detach,
    ) -> Option<(String, Request, SubscriptionState)> {
        let Subscription {
            path,
            relative,
            request,
            state,
            query,
            ..
        } = self.subscriptions.remove(&handle)?;
        if let Some(entry) = self.entries.get_mut(&path) {
            if let Some(flight) = &mut entry.flight
                && flight.subscribers.remove(&handle)
            {
                if matches!(action, Detach::Retain) {
                    flight.retained_query = Some(query.clone());
                }
                if flight.subscribers.is_empty() && flight.retained_query.is_none() {
                    entry.flight.take().unwrap().job.cancel();
                }
            } else if matches!(action, Detach::Retain)
                && matches!(state, SubscriptionState::Ready(Ok(_)))
                && entry.current_snapshot().is_some()
            {
                self.retain_query(query.clone());
            }
        }
        drop(query);
        self.remove_unused_entry(&path);
        Some((relative, request, state))
    }

    pub(crate) fn cancel(&mut self, handle: u64) {
        self.detach(handle, Detach::Cancel);
    }

    pub(crate) fn release(&mut self, handle: u64) {
        self.detach(handle, Detach::Retain);
    }

    pub(crate) fn query(&self, handle: u64) -> Option<Arc<Query>> {
        self.subscriptions
            .get(&handle)
            .map(|subscription| subscription.query.clone())
    }

    pub(crate) fn start(
        &mut self,
        query_request: &QueryRequest,
        handle: u64,
        scheduler: &JobScheduler,
        query: Arc<Query>,
    ) -> Result<()> {
        let (relative, request) = Request::from_query(query_request)?;
        let path = key(relative)?;
        self.pump(scheduler);
        let registration = query.registration();
        self.subscriptions.insert(
            handle,
            Subscription {
                path,
                relative: relative.to_owned(),
                request,
                state: SubscriptionState::Waiting,
                query,
                registration,
            },
        );
        self.attach(handle, scheduler);
        Ok(())
    }

    fn attach(&mut self, handle: u64, scheduler: &JobScheduler) {
        let subscription = self.subscriptions.get_mut(&handle).unwrap();
        if !matches!(subscription.state, SubscriptionState::Waiting) {
            return;
        }
        match subscription.ready() {
            Ok(true) => {}
            Ok(false) => return,
            Err(error) => {
                subscription.state = SubscriptionState::Failed(error.into());
                return;
            }
        }
        let entry = self.entries.entry(subscription.path.clone()).or_default();
        if let Some(cached) = entry.current_snapshot() {
            subscription.state = SubscriptionState::Ready(Ok(cached.snapshot.clone()));
            return;
        }
        if let Some(flight) = &mut entry.flight {
            if flight.binding.is_current() {
                flight.subscribers.insert(handle);
                subscription.state = SubscriptionState::Reading;
            }
            return;
        }
        match scheduler.start_fs(subscription.path.to_string_lossy().into_owned()) {
            Ok(Some(job)) => {
                entry.flight = Some(Flight {
                    job,
                    subscribers: HashSet::from([handle]),
                    binding: CacheBinding::new(&subscription.query),
                    retained_query: None,
                });
                subscription.state = SubscriptionState::Reading;
            }
            // A full queue leaves a live subscription to retry on the next poll.
            Ok(None) => {}
            Err(error) => {
                subscription.state = SubscriptionState::Failed(error);
            }
        }
    }

    fn publish(
        &mut self,
        path: &Path,
        outcome: &Outcome,
        binding: CacheBinding,
        retained_query: Option<Arc<Query>>,
    ) -> bool {
        if !binding.is_current() {
            self.invalidate_path(path);
            return false;
        }
        if let Ok(snapshot) = outcome {
            self.entries.entry(path.to_owned()).or_default().snapshot = Some(CachedSnapshot {
                snapshot: snapshot.clone(),
                binding,
            });
            if let Some(query) = retained_query {
                self.retain_query(query);
            }
        }
        for subscription in self.subscriptions.values_mut() {
            if subscription.path == path
                && matches!(
                    subscription.state,
                    SubscriptionState::Waiting | SubscriptionState::Reading
                )
            {
                subscription.state = match subscription.ready() {
                    Ok(true) => SubscriptionState::Ready(outcome.clone()),
                    Ok(false) => SubscriptionState::Waiting,
                    Err(error) => SubscriptionState::Failed(error.into()),
                };
            }
        }
        true
    }

    pub(crate) fn pump_completed(&mut self) {
        let completed = self
            .entries
            .iter()
            .filter_map(|(path, entry)| {
                let flight = entry.flight.as_ref()?;
                let outcome = match flight.job.result.try_recv() {
                    Ok(outcome) => outcome,
                    Err(TryRecvError::Empty) => return None,
                    Err(error @ TryRecvError::Disconnected) => {
                        Err(anyhow!(error).context("background service stopped without a result"))
                    }
                };
                Some((path.clone(), outcome))
            })
            .collect::<Vec<_>>();
        for (path, outcome) in completed {
            let flight = self.entries.get_mut(&path).unwrap().flight.take().unwrap();
            self.publish(
                &path,
                &outcome.map_err(SharedError::from),
                flight.binding,
                flight.retained_query,
            );
        }
    }

    fn pump(&mut self, scheduler: &JobScheduler) {
        self.pump_completed();
        let pending = self
            .subscriptions
            .iter()
            .filter_map(|(handle, subscription)| {
                matches!(subscription.state, SubscriptionState::Waiting).then_some(*handle)
            })
            .collect::<Vec<_>>();
        for handle in pending {
            self.attach(handle, scheduler);
        }
        self.remove_unused_entries();
    }

    pub(crate) fn poll(&mut self, handle: u64, scheduler: &JobScheduler) -> QueryPoll {
        self.pump(scheduler);
        let subscription = &self.subscriptions[&handle];
        match subscription.state {
            SubscriptionState::Waiting | SubscriptionState::Reading => return QueryPoll::Pending,
            SubscriptionState::Ready(_)
                if !subscription
                    .query
                    .cache_is_current(&subscription.registration) =>
            {
                return QueryPoll::Pending;
            }
            SubscriptionState::Ready(_) | SubscriptionState::Failed(_) => {}
        }
        let (relative, request, state) = self.detach(handle, Detach::Cancel).unwrap();
        let outcome = match state {
            SubscriptionState::Ready(outcome) => outcome.map_err(anyhow::Error::from),
            SubscriptionState::Failed(error) => Err(error),
            SubscriptionState::Waiting | SubscriptionState::Reading => unreachable!(),
        };
        let result = outcome.and_then(|snapshot| snapshot.response(&relative, request));
        QueryPoll::Ready(result)
    }

    pub(crate) fn read(
        &mut self,
        workspace: &Workspace,
        query_request: &QueryRequest,
        query: &Arc<Query>,
    ) -> Result<Option<QueryResult>> {
        let (relative, request) = Request::from_query(query_request)?;
        let path = key(relative)?;
        let (outcome, binding, retained_query) =
            if let Some(cached) = self.entries.get(&path).and_then(Entry::current_snapshot) {
                (Ok(cached.snapshot.clone()), cached.binding.clone(), None)
            } else if let Some(flight) = self
                .entries
                .get_mut(&path)
                .and_then(|entry| entry.flight.take())
            {
                if !flight.binding.is_current() {
                    flight.job.cancel();
                    self.invalidate_path(&path);
                    return Ok(None);
                }
                let outcome = flight.job.result.recv().unwrap_or_else(|error| {
                    Err(anyhow!(error).context("background service stopped without a result"))
                });
                (outcome, flight.binding, flight.retained_query)
            } else {
                let binding = CacheBinding::new(query);
                let outcome = workspace
                    .read_fs(&path.to_string_lossy(), &Cancellation::default())
                    .map(Arc::new);
                (outcome, binding, None)
            };
        let outcome = outcome.map_err(SharedError::from);
        if !self.publish(&path, &outcome, binding, retained_query) {
            return Ok(None);
        }
        outcome?.response(relative, request).map(Some)
    }
}

pub(crate) fn key(relative: &str) -> Result<PathBuf> {
    let mut path = PathBuf::new();
    for part in Path::new(relative).components() {
        match part {
            Component::Normal(name) => path.push(name),
            Component::CurDir => {}
            _ => bail!("path must remain relative to the workspace"),
        }
    }
    Ok(path)
}
