// Copyright Motia LLC and/or licensed to Motia LLC under one or more
// contributor license agreements. Licensed under the Elastic License 2.0.

//! Observable operations for long Compose mutations.
//!
//! Every progress event is a call of [`PROGRESS_FUNCTION_ID`], a private
//! function whose handler returns the event. Clients observe it before
//! submitting an add, update, or remove, with filters on `input.operation_id`
//! and `input.terminal`, and receive structured mutation transitions. A
//! compact snapshot remains available for reconnect/recovery only; normal
//! progress delivery never polls.

use std::{
    collections::{BTreeMap, BTreeSet},
    sync::{
        Arc, Mutex, OnceLock, Weak,
        atomic::{AtomicUsize, Ordering},
    },
    time::{Duration, Instant},
};

use iii_sdk::{
    CallAction, Error, IIIClient, RegisterFunction, protocol::CallRequest, runtime::FunctionRef,
};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use tokio::sync::{RwLock, mpsc, watch};

/// The function every progress event is a call of. Observers filter on
/// `input.operation_id` to follow one operation and on `input.terminal` for
/// its final success or failure.
pub const PROGRESS_FUNCTION_ID: &str = "compose::on-operation-progress";

/// The phase of a registry artifact's download: `current` bytes of `total` (absent when the
/// server sent no length), per container.
pub const DOWNLOADING_PHASE: &str = "downloading";

/// The least time between two `downloading` events of one container. The last one, where
/// `current` equals `total`, is sent whatever the time.
pub const DOWNLOAD_EVENT_INTERVAL: Duration = Duration::from_millis(250);

tokio::task_local! {
    /// The operation the registry downloads of this task report their bytes to.
    static DOWNLOADS: Option<Arc<Operation>>;
}

/// Runs `future` with the registry downloads it makes reporting their bytes to `operation` as
/// [`DOWNLOADING_PHASE`] events. Without an operation, they report nothing.
///
/// No `async fn`: its state would hold `future` twice, and a mutation's future is already large.
pub(crate) fn reporting_downloads<F: std::future::Future>(
    operation: Option<Arc<Operation>>,
    future: F,
) -> impl std::future::Future<Output = F::Output> {
    DOWNLOADS.scope(operation, future)
}

/// The operation the downloads of this task report to: see [`reporting_downloads`].
pub(crate) fn downloads() -> Option<Arc<Operation>> {
    DOWNLOADS.try_with(Clone::clone).ok().flatten()
}

/// Lets one `downloading` event through per [`DOWNLOAD_EVENT_INTERVAL`].
#[derive(Debug, Default)]
struct DownloadThrottle {
    last: Option<Instant>,
}

impl DownloadThrottle {
    /// Whether an event at `now` goes out; one that does starts the next interval.
    fn admit(&mut self, now: Instant) -> bool {
        if self
            .last
            .is_some_and(|last| now.saturating_duration_since(last) < DOWNLOAD_EVENT_INTERVAL)
        {
            return false;
        }
        self.last = Some(now);
        true
    }
}

/// What one artifact's download sent its operation, across every attempt at it.
///
/// A retry counts its bytes from 0 again, but a caller drawing a bar must never see it go back:
/// nothing at or below the highest `current` sent goes out again, the start of a retry
/// included.
#[derive(Debug, Default)]
pub(crate) struct DownloadReport {
    throttle: DownloadThrottle,
    sent: Option<(u64, Option<u64>)>,
}

impl DownloadReport {
    /// Whether `(current, total)`, seen at `now`, goes out: above what was sent, and once per
    /// [`DOWNLOAD_EVENT_INTERVAL`].
    pub(crate) fn admit(&mut self, current: u64, total: Option<u64>, now: Instant) -> bool {
        if self.sent.is_some_and(|(sent, _)| current <= sent) || !self.throttle.admit(now) {
            return false;
        }
        self.sent = Some((current, total));
        true
    }

    /// Whether the last event, `downloaded` of `downloaded`, still has to go out: not when the
    /// last chunk already said exactly that.
    pub(crate) fn finish(&mut self, downloaded: u64) -> bool {
        let last = (downloaded, Some(downloaded));
        if self.sent == Some(last) {
            return false;
        }
        self.sent = Some(last);
        true
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema, PartialEq, Eq)]
pub struct ProgressEvent {
    pub sequence: u64,
    pub operation_id: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub container: Option<String>,
    pub phase: String,
    pub detail: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub current: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub total: Option<u64>,
    /// The workers an engine update still waits for, on its `verifying` event and each `ready`
    /// or `stopped` event that follows it: all of them first, then fewer, `[]` once none is left.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub awaiting: Option<Vec<String>>,
    pub elapsed_ms: u64,
    pub terminal: bool,
    /// What a finished operation reports per container, such as `compose::build`'s results.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub results: Option<serde_json::Value>,
}

/// What a subscriber of an operation receives, in the order it happened.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Delivery {
    /// A progress event, as observers of [`PROGRESS_FUNCTION_ID`] see it.
    Event(ProgressEvent),
    /// A line a container wrote while the operation ran, such as a build's.
    Output { container: String, line: String },
    /// Lines of output the subscriber did not get, because it was [`OUTPUT_BACKLOG`] lines
    /// behind. The logs keep them.
    Omitted { lines: usize },
}

/// The most lines of output a subscriber may have unread. A reader that stalls (a caller that
/// stopped reading its stream) must not make the daemon hold a verbose build's whole output.
pub const OUTPUT_BACKLOG: usize = 1_000;

/// The subscribers of one operation, and whether its terminal event was delivered.
#[derive(Default)]
struct Subscribers {
    list: Vec<Subscriber>,
    finished: bool,
}

struct Subscriber {
    sender: mpsc::UnboundedSender<Delivery>,
    /// Lines of output sent and not read yet.
    backlog: Arc<AtomicUsize>,
    /// Lines of output not sent, since the backlog was full.
    omitted: usize,
}

impl Subscriber {
    /// Sends `delivery`, after the count of the output it missed if it missed any. `false` once
    /// the receiver is gone.
    fn send(&mut self, delivery: Delivery) -> bool {
        if self.omitted > 0 {
            let lines = std::mem::take(&mut self.omitted);
            if self.sender.send(Delivery::Omitted { lines }).is_err() {
                return false;
            }
        }
        self.sender.send(delivery).is_ok()
    }
}

/// What [`Operation::subscribe`] returns: the deliveries, in order.
pub struct Subscription {
    receiver: mpsc::UnboundedReceiver<Delivery>,
    backlog: Arc<AtomicUsize>,
}

impl Subscription {
    /// The next delivery; `None` after the terminal event.
    pub async fn recv(&mut self) -> Option<Delivery> {
        let delivery = self.receiver.recv().await;
        if matches!(delivery, Some(Delivery::Output { .. })) {
            self.backlog.fetch_sub(1, Ordering::AcqRel);
        }
        delivery
    }
}

#[derive(Clone)]
pub struct ProgressEmitter {
    client: IIIClient,
    source: FunctionRef,
}

impl ProgressEmitter {
    pub fn register(client: &IIIClient) -> Self {
        // An event source: the handler returns the event it is called with,
        // and only this daemon calls it. Each call is traced whether or not
        // anything observes it.
        let source = client.register_function(
            PROGRESS_FUNCTION_ID,
            RegisterFunction::new(|event: ProgressEvent| Ok::<_, Error>(event))
                .description(
                    "Structured progress of Compose dependency-tree operations. Observe it \
                     with filters on input.operation_id and input.terminal.",
                )
                .private(),
        );
        Self {
            client: client.clone(),
            source,
        }
    }

    async fn publish(&self, event: &ProgressEvent) {
        // An in-process call runs inline, so its observers see events in
        // order. A call through the engine is fire-and-forget: a slow or
        // unreachable engine never holds up the operation.
        let action = (!self.source.local_dispatch_active()).then_some(CallAction::Void);
        let request = CallRequest {
            function_id: PROGRESS_FUNCTION_ID.into(),
            payload: serde_json::to_value(event).unwrap_or_default(),
            action,
            timeout_ms: Some(5_000),
        };
        // Through the console, as every compose line: a progress event is
        // published while a spinner turns, and a raw write past it shreds
        // both.
        if let Err(err) = self.client.call(request).await {
            crate::report::daemon_line(
                &format!(
                    "warning: progress delivery failed ({}): {err}",
                    event.operation_id
                ),
                true,
            );
        }
    }
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, JsonSchema, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum OperationStatus {
    Running,
    Succeeded,
    Failed,
    Cancelled,
}

#[derive(Debug, Clone, Serialize, JsonSchema)]
pub struct OperationSnapshot {
    pub operation_id: String,
    pub status: OperationStatus,
    pub phase: String,
    pub requested: usize,
    pub total: usize,
    pub completed: usize,
    pub last_sequence: u64,
    pub last_event: Option<ProgressEvent>,
    /// What the finished operation reports per container, such as `compose::build`'s results.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub results: Option<serde_json::Value>,
    /// With `events: true`: the operation's events so far, oldest first, at most
    /// [`TRAIL_LIMIT`] of them, each worker's `downloading` events as its latest one. An engine
    /// update's reach across its restarts.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub events: Option<Vec<ProgressEvent>>,
}

/// The most events an operation keeps for `compose::operation` with `events: true`: the
/// latest ones. A client tells that older ones are gone by the first `sequence` above 1.
pub const TRAIL_LIMIT: usize = 128;

/// Adds `event` to `trail`: a `downloading` event replaces the one before it for the same
/// worker, since only its latest count says anything, and the oldest event goes past
/// [`TRAIL_LIMIT`].
fn keep(trail: &mut std::collections::VecDeque<ProgressEvent>, event: &ProgressEvent) {
    if event.phase == DOWNLOADING_PHASE
        && let Some(last) = trail.back_mut()
        && last.phase == DOWNLOADING_PHASE
        && last.container == event.container
    {
        *last = event.clone();
        return;
    }
    trail.push_back(event.clone());
    while trail.len() > TRAIL_LIMIT {
        trail.pop_front();
    }
}

/// Keeps `event` as its worker's latest phase: the trail drops old events, and this never does.
/// A warning is no phase of the worker, and an event of the whole operation names none.
fn note_latest(latest: &mut BTreeMap<String, ProgressEvent>, event: &ProgressEvent) {
    if event.phase == "warning" {
        return;
    }
    if let Some(container) = &event.container {
        latest.insert(container.clone(), event.clone());
    }
}

fn active_operations() -> &'static Mutex<BTreeMap<String, Weak<Operation>>> {
    static ACTIVE: OnceLock<Mutex<BTreeMap<String, Weak<Operation>>>> = OnceLock::new();
    ACTIVE.get_or_init(|| Mutex::new(BTreeMap::new()))
}

pub fn active(id: &str) -> Option<Arc<Operation>> {
    let operations = active_operations()
        .lock()
        .unwrap_or_else(|p| p.into_inner());
    if let Some(operation) = operations.get(id).and_then(Weak::upgrade) {
        return Some(operation);
    }
    // Reconciliation appends descriptive child suffixes (`-up`,
    // `-restart-<key>`). Choose the longest active prefix so those lifecycle
    // events remain attached to the caller-visible root operation.
    operations
        .iter()
        .filter(|(root, _)| id.starts_with(root.as_str()))
        .max_by_key(|(root, _)| root.len())
        .and_then(|(_, operation)| Weak::upgrade(operation))
}

struct State {
    status: OperationStatus,
    phase: String,
    requested: usize,
    total: usize,
    completed: usize,
    sequence: u64,
    last_event: Option<ProgressEvent>,
    /// The events so far, for `compose::operation` with `events: true` ([`keep`]).
    trail: std::collections::VecDeque<ProgressEvent>,
    /// Each worker's latest event, for a `PROJECT_BUSY` answer ([`note_latest`]).
    latest: BTreeMap<String, ProgressEvent>,
    warnings: BTreeSet<String>,
    results: Option<serde_json::Value>,
}

pub struct Operation {
    id: String,
    began: Instant,
    state: RwLock<State>,
    cancel: watch::Sender<bool>,
    emitter: ProgressEmitter,
    /// In-process readers of every event, such as the caller a `compose::add` draws for. Sent
    /// while the state lock is held, so each reader gets the events in sequence order, and
    /// dropped after the terminal event, which ends their streams.
    subscribers: Mutex<Subscribers>,
}

/// Where an operation a previous process of this daemon ran picks up after the restart: an
/// engine update outlives the binary that started it.
#[derive(Debug, Clone)]
pub struct Resumed {
    pub phase: String,
    pub requested: usize,
    pub total: usize,
    pub completed: usize,
    /// The last event sent before the restart: the next one follows it.
    pub last_sequence: u64,
    /// How long ago the operation was accepted.
    pub elapsed: Duration,
    /// The last event sent before the restart, which `compose::operation` shows until the next.
    pub last_event: Option<ProgressEvent>,
    /// The events sent before the restart, oldest first: the ones up to `last_sequence` are kept.
    pub events: Vec<ProgressEvent>,
}

impl Operation {
    fn new(id: String, requested: usize, emitter: ProgressEmitter) -> Arc<Self> {
        Self::resumed(
            id,
            Resumed {
                phase: "accepted".into(),
                requested,
                total: 0,
                completed: 0,
                last_sequence: 0,
                elapsed: Duration::ZERO,
                last_event: None,
                events: Vec::new(),
            },
            emitter,
        )
    }

    fn resumed(id: String, from: Resumed, emitter: ProgressEmitter) -> Arc<Self> {
        let (cancel, _) = watch::channel(false);
        let now = Instant::now();
        // An event past `last_sequence` is sent again, under its own sequence.
        let mut trail = std::collections::VecDeque::new();
        let mut latest = BTreeMap::new();
        for event in from
            .events
            .iter()
            .filter(|event| event.sequence <= from.last_sequence)
        {
            keep(&mut trail, event);
            note_latest(&mut latest, event);
        }
        Arc::new(Self {
            id,
            began: now.checked_sub(from.elapsed).unwrap_or(now),
            state: RwLock::new(State {
                status: OperationStatus::Running,
                phase: from.phase,
                requested: from.requested,
                total: from.total,
                completed: from.completed,
                sequence: from.last_sequence,
                last_event: from.last_event,
                trail,
                latest,
                warnings: BTreeSet::new(),
                results: None,
            }),
            cancel,
            emitter,
            subscribers: Mutex::new(Subscribers::default()),
        })
    }

    /// How long ago the operation was accepted.
    pub fn elapsed(&self) -> Duration {
        self.began.elapsed()
    }
    pub fn id(&self) -> &str {
        &self.id
    }
    /// Every event emitted from now on, and every line of [`Self::output`], in the order they
    /// happened, ending after the terminal event. An operation that already finished yields
    /// nothing: the subscription ends at once.
    pub fn subscribe(&self) -> Subscription {
        let (sender, receiver) = mpsc::unbounded_channel();
        let backlog = Arc::new(AtomicUsize::new(0));
        let mut subscribers = self
            .subscribers
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        // Dropped at once after the terminal event: nothing would ever end its channel.
        if !subscribers.finished {
            subscribers.list.push(Subscriber {
                sender,
                backlog: Arc::clone(&backlog),
                omitted: 0,
            });
        }
        Subscription { receiver, backlog }
    }

    /// Hands `event` to every subscriber still reading; the terminal event is the last.
    fn deliver(&self, event: &ProgressEvent) {
        let mut subscribers = self
            .subscribers
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        subscribers
            .list
            .retain_mut(|subscriber| subscriber.send(Delivery::Event(event.clone())));
        if event.terminal {
            subscribers.finished = true;
            subscribers.list.clear();
        }
    }

    /// One line a container of this operation wrote, such as a build's, for the subscribers that
    /// draw it. Not an event: nothing outside this daemon sees it, and the logs keep it. A
    /// subscriber already [`OUTPUT_BACKLOG`] lines behind does not get it: it is counted, and the
    /// subscriber learns how many lines it missed before what it gets next.
    pub fn output(&self, container: &str, line: &str) {
        let mut subscribers = self
            .subscribers
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        subscribers.list.retain_mut(|subscriber| {
            if subscriber.backlog.load(Ordering::Acquire) >= OUTPUT_BACKLOG {
                subscriber.omitted += 1;
                return true;
            }
            subscriber.backlog.fetch_add(1, Ordering::AcqRel);
            subscriber.send(Delivery::Output {
                container: container.to_string(),
                line: line.to_string(),
            })
        });
    }

    /// Lines that each subscriber gets, however far behind it is: a final report,
    /// whose size the caller bounds. Ordinary output goes through [`Self::output`].
    pub fn output_whole(&self, container: &str, lines: &[String]) {
        let mut subscribers = self
            .subscribers
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        subscribers.list.retain_mut(|subscriber| {
            lines.iter().all(|line| {
                subscriber.backlog.fetch_add(1, Ordering::AcqRel);
                subscriber.send(Delivery::Output {
                    container: container.to_string(),
                    line: line.clone(),
                })
            })
        });
    }

    pub fn cancellation(&self) -> watch::Receiver<bool> {
        self.cancel.subscribe()
    }
    /// Reports whether cancellation has been requested for this operation.
    pub fn is_cancelled(&self) -> bool {
        *self.cancel.borrow()
    }
    pub fn cancel(&self) {
        self.cancel.send_replace(true);
    }
    pub async fn emit_tree(&self, container: &str, depth: usize, detail: impl Into<String>) {
        self.emit_progress(
            Some(container),
            "waiting",
            detail,
            None,
            Some(depth as u64),
            None,
        )
        .await;
    }

    async fn emit_progress(
        &self,
        container: Option<&str>,
        phase: &str,
        detail: impl Into<String>,
        current: Option<u64>,
        total: Option<u64>,
        awaiting: Option<Vec<String>>,
    ) {
        let event = {
            let mut state = self.state.write().await;
            // Nothing follows the terminal event: a late download or warning would land after
            // the stream its subscribers read has ended, under a sequence they never see.
            if state.status != OperationStatus::Running {
                return;
            }
            state.phase = phase.into();
            state.sequence += 1;
            let event = ProgressEvent {
                sequence: state.sequence,
                operation_id: self.id.clone(),
                container: container.map(str::to_string),
                phase: phase.into(),
                detail: detail.into(),
                current,
                total,
                awaiting,
                elapsed_ms: self.began.elapsed().as_millis() as u64,
                // The terminal event is sent apart, as the operation ends.
                terminal: false,
                results: None,
            };
            keep(&mut state.trail, &event);
            note_latest(&mut state.latest, &event);
            state.last_event = Some(event.clone());
            self.deliver(&event);
            event
        };
        self.emitter.publish(&event).await;
    }
    pub async fn emit(&self, container: Option<&str>, phase: &str, detail: impl Into<String>) {
        self.emit_progress(container, phase, detail, None, None, None)
            .await;
    }

    /// An engine update's verification event: `current` of `total` workers verified, and the
    /// ones it still waits for.
    pub(crate) async fn emit_count(
        &self,
        container: Option<&str>,
        phase: &str,
        detail: impl Into<String>,
        (current, total): (u64, u64),
        awaiting: Vec<String>,
    ) {
        self.emit_progress(
            container,
            phase,
            detail,
            Some(current),
            Some(total),
            Some(awaiting),
        )
        .await;
    }

    /// `container`'s registry artifact: `current` bytes of `total` received so far.
    ///
    /// A boxed `dyn` future: a download emits from deep inside a mutation's future, and the type
    /// of the engine call behind the event would otherwise nest in it, past the depth the trait
    /// solver follows when it proves that mutation `Send` (E0275 on rustc 1.100).
    pub fn emit_download<'a>(
        &'a self,
        container: &'a str,
        current: u64,
        total: Option<u64>,
    ) -> futures::future::BoxFuture<'a, ()> {
        Box::pin(self.emit_progress(
            Some(container),
            DOWNLOADING_PHASE,
            format!("Downloading {container}"),
            Some(current),
            total,
            None,
        ))
    }

    pub(crate) async fn warn_once(&self, key: String, container: &str, detail: String) {
        if !self.state.write().await.warnings.insert(key) {
            return;
        }
        crate::report::daemon_line(&format!("warning: {detail}"), true);
        self.emit(Some(container), "warning", detail).await;
    }
    pub async fn plan(&self, total: usize) {
        self.state.write().await.total = total;
    }
    pub async fn completed_one(&self) {
        self.state.write().await.completed += 1;
    }
    pub async fn finish(&self, status: OperationStatus, detail: impl Into<String>) {
        self.finish_with_results(status, detail, None).await;
    }

    /// [`Self::finish`], carrying `results` in the terminal event and the snapshot.
    pub async fn finish_with_results(
        &self,
        status: OperationStatus,
        detail: impl Into<String>,
        results: Option<serde_json::Value>,
    ) {
        let event = self.end(status, detail.into(), results).await;
        self.emitter.publish(&event).await;
    }

    /// Ends the operation as a previous process of this daemon already did, without sending
    /// the terminal event again: `compose::operation` answers for it, and nobody hears it twice.
    pub(crate) async fn settle(
        &self,
        status: OperationStatus,
        detail: impl Into<String>,
        results: Option<serde_json::Value>,
    ) {
        let _ = self.end(status, detail.into(), results).await;
    }

    async fn end(
        &self,
        status: OperationStatus,
        detail: String,
        results: Option<serde_json::Value>,
    ) -> ProgressEvent {
        let mut state = self.state.write().await;
        state.status = status;
        state.results.clone_from(&results);
        state.phase = "complete".into();
        state.sequence += 1;
        let event = ProgressEvent {
            sequence: state.sequence,
            operation_id: self.id.clone(),
            container: None,
            phase: "complete".into(),
            detail,
            current: Some(state.completed as u64),
            total: Some(state.total as u64),
            awaiting: None,
            elapsed_ms: self.began.elapsed().as_millis() as u64,
            terminal: true,
            results,
        };
        keep(&mut state.trail, &event);
        state.last_event = Some(event.clone());
        self.deliver(&event);
        event
    }
    pub async fn snapshot(&self) -> OperationSnapshot {
        let s = self.state.read().await;
        OperationSnapshot {
            operation_id: self.id.clone(),
            status: s.status,
            phase: s.phase.clone(),
            requested: s.requested,
            total: s.total,
            completed: s.completed,
            last_sequence: s.sequence,
            last_event: s.last_event.clone(),
            results: s.results.clone(),
            events: None,
        }
    }

    /// [`Self::snapshot`] with the operation's events so far.
    pub async fn snapshot_with_events(&self) -> OperationSnapshot {
        let mut snapshot = self.snapshot().await;
        snapshot.events = Some(self.events().await);
        snapshot
    }

    /// The events so far, oldest first ([`TRAIL_LIMIT`]).
    pub async fn events(&self) -> Vec<ProgressEvent> {
        self.state.read().await.trail.iter().cloned().collect()
    }

    /// Each worker's latest event, by worker key: what each one does now, or where it ended.
    pub async fn latest_by_container(&self) -> Vec<ProgressEvent> {
        self.state.read().await.latest.values().cloned().collect()
    }
}

pub struct OperationManager {
    operations: RwLock<BTreeMap<String, Arc<Operation>>>,
    emitter: ProgressEmitter,
}

/// The caller-selected operation id is already registered in this daemon.
#[derive(Debug, thiserror::Error, PartialEq, Eq)]
#[error("compose operation '{operation_id}' already exists")]
pub struct OperationIdAlreadyExists {
    /// The id that is still owned by the first operation.
    pub operation_id: String,
}

impl OperationManager {
    pub fn new(client: &IIIClient) -> Self {
        Self {
            operations: RwLock::new(BTreeMap::new()),
            emitter: ProgressEmitter::register(client),
        }
    }
    /// Creates an operation with a generated unique id.
    pub async fn create(&self, requested: usize) -> Arc<Operation> {
        loop {
            let id = format!("compose:{}", uuid::Uuid::new_v4());
            if let Ok(operation) = self.create_with_id(id, requested).await {
                return operation;
            }
        }
    }
    /// Creates an operation with a caller-selected id.
    ///
    /// # Errors
    ///
    /// Returns [`OperationIdAlreadyExists`] without replacing the first
    /// operation when `id` is already registered.
    pub async fn create_with_id(
        &self,
        id: String,
        requested: usize,
    ) -> std::result::Result<Arc<Operation>, OperationIdAlreadyExists> {
        let mut operations = self.operations.write().await;
        if operations.contains_key(&id) {
            return Err(OperationIdAlreadyExists { operation_id: id });
        }

        let op = Operation::new(id.clone(), requested, self.emitter.clone());
        operations.insert(id.clone(), Arc::clone(&op));
        active_operations()
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .insert(id, Arc::downgrade(&op));
        Ok(op)
    }
    /// Takes up operation `id` where a previous process of this daemon left it, under the same
    /// id: `compose::operation` answers for it, and its events continue its sequence.
    pub async fn resume(&self, id: String, from: Resumed) -> Arc<Operation> {
        let op = Operation::resumed(id.clone(), from, self.emitter.clone());
        self.operations
            .write()
            .await
            .insert(id.clone(), Arc::clone(&op));
        active_operations()
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .insert(id, Arc::downgrade(&op));
        op
    }
    pub async fn get(&self, id: &str) -> Option<Arc<Operation>> {
        self.operations.read().await.get(id).cloned()
    }
    pub async fn cancel(&self, id: &str) -> bool {
        let Some(op) = self.get(id).await else {
            return false;
        };
        op.cancel();
        true
    }
    pub async fn cancel_all(&self) {
        for operation in self.operations.read().await.values() {
            if operation.snapshot().await.status == OperationStatus::Running {
                operation.cancel();
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[tokio::test]
    async fn a_subscriber_that_falls_behind_is_told_how_many_lines_it_missed() {
        let client = IIIClient::new("ws://127.0.0.1:1/ws");
        let operation = OperationManager::new(&client).create(1).await;
        let mut subscription = operation.subscribe();
        for index in 0..OUTPUT_BACKLOG + 5 {
            operation.output("web", &index.to_string());
        }
        operation.finish(OperationStatus::Succeeded, "done").await;

        let mut lines = 0;
        let mut omitted = 0;
        let mut terminal = false;
        while let Some(delivery) = subscription.recv().await {
            match delivery {
                Delivery::Output { .. } => lines += 1,
                Delivery::Omitted { lines } => omitted += lines,
                Delivery::Event(event) => terminal = event.terminal,
            }
        }
        assert_eq!(lines, OUTPUT_BACKLOG, "the backlog bounds what is held");
        assert_eq!(omitted, 5, "and says what it did not hold");
        assert!(terminal, "the terminal event still arrives, last");
        client.shutdown_async().await;
    }

    #[test]
    fn the_download_throttle_lets_one_event_through_per_interval() {
        let start = Instant::now();
        let mut throttle = DownloadThrottle::default();
        assert!(throttle.admit(start), "the first event goes out");
        assert!(!throttle.admit(start + Duration::from_millis(100)));
        assert!(!throttle.admit(start + Duration::from_millis(249)));
        assert!(throttle.admit(start + DOWNLOAD_EVENT_INTERVAL));
        assert!(!throttle.admit(start + Duration::from_millis(400)));
        assert!(throttle.admit(start + Duration::from_millis(500)));
    }

    #[test]
    fn a_retried_download_never_reports_fewer_bytes_than_it_already_did() {
        let start = Instant::now();
        let at = |ms| start + Duration::from_millis(ms);
        let mut report = DownloadReport::default();
        assert!(
            report.admit(0, Some(100), at(0)),
            "the first start goes out"
        );
        assert!(report.admit(80, Some(100), at(300)));
        // The retry starts again from 0, and counts up through what was already sent.
        assert!(
            !report.admit(0, Some(100), at(900)),
            "a retry's start does not"
        );
        assert!(!report.admit(40, Some(100), at(1200)));
        assert!(
            !report.admit(80, Some(100), at(1500)),
            "nor the same count again"
        );
        assert!(report.admit(90, Some(100), at(1800)));
        assert!(report.finish(100), "the last event goes out once");
        assert!(!report.finish(100));
    }

    #[test]
    fn the_last_event_is_not_sent_twice() {
        let start = Instant::now();
        let mut report = DownloadReport::default();
        assert!(report.admit(0, Some(100), start));
        assert!(report.admit(100, Some(100), start + DOWNLOAD_EVENT_INTERVAL));
        assert!(
            !report.finish(100),
            "the last chunk already said 100 of 100"
        );

        // An empty body: its start is already its end.
        let mut empty = DownloadReport::default();
        assert!(empty.admit(0, Some(0), start));
        assert!(!empty.finish(0));

        // Without a length, the last chunk did not say the total: the last event does.
        let mut unsized_body = DownloadReport::default();
        assert!(unsized_body.admit(0, None, start));
        assert!(unsized_body.admit(100, None, start + DOWNLOAD_EVENT_INTERVAL));
        assert!(unsized_body.finish(100));
    }

    #[tokio::test]
    async fn an_operation_keeps_its_latest_events_for_a_client_that_was_away() {
        let client = IIIClient::new("ws://127.0.0.1:1/ws");
        let manager = OperationManager::new(&client);
        let operation = manager.create(1).await;
        operation.emit(None, "resolving", "resolving").await;
        // A worker's downloads count as their latest event; another worker's stay apart.
        operation.emit_download("api", 10, Some(30)).await;
        operation.emit_download("api", 30, Some(30)).await;
        operation.emit_download("db", 5, None).await;
        operation
            .emit(None, "warning", "demo must be brought up again")
            .await;
        operation.finish(OperationStatus::Succeeded, "done").await;

        assert_eq!(operation.snapshot().await.events, None, "only when asked");
        let snapshot = operation.snapshot_with_events().await;
        let events = snapshot.events.unwrap();
        let seen = events
            .iter()
            .map(|event| {
                (
                    event.sequence,
                    event.phase.as_str(),
                    event.container.as_deref(),
                    event.current,
                )
            })
            .collect::<Vec<_>>();
        assert_eq!(
            seen,
            [
                (1, "resolving", None, None),
                (3, "downloading", Some("api"), Some(30)),
                (4, "downloading", Some("db"), Some(5)),
                (5, "warning", None, None),
                (6, "complete", None, Some(0)),
            ]
        );
        assert_eq!(events.last(), snapshot.last_event.as_ref());

        // Past the limit, the oldest go: a client tells by the first sequence above 1.
        let busy = manager.create(1).await;
        for index in 0..TRAIL_LIMIT + 10 {
            busy.emit(Some("api"), "waiting", index.to_string()).await;
        }
        let kept = busy.events().await;
        assert_eq!(kept.len(), TRAIL_LIMIT);
        assert_eq!(kept[0].sequence, 11);
        assert_eq!(kept.last().unwrap().sequence, (TRAIL_LIMIT + 10) as u64);

        // Resumed after a restart, it keeps the events up to where it picks up; one past that
        // is sent again under its own sequence.
        let resumed = manager
            .resume(
                "compose:resumed".to_string(),
                Resumed {
                    phase: "restarting".to_string(),
                    requested: 1,
                    total: 0,
                    completed: 0,
                    last_sequence: 5,
                    elapsed: Duration::from_secs(3),
                    last_event: events.get(3).cloned(),
                    events: events.clone(),
                },
            )
            .await;
        resumed
            .emit(None, "verifying", "waiting for 1 worker")
            .await;
        let sequences = resumed
            .events()
            .await
            .iter()
            .map(|event| (event.sequence, event.phase.clone()))
            .collect::<Vec<_>>();
        assert_eq!(
            sequences,
            [
                (1, "resolving".to_string()),
                (3, "downloading".to_string()),
                (4, "downloading".to_string()),
                (5, "warning".to_string()),
                (6, "verifying".to_string()),
            ]
        );
        client.shutdown_async().await;
    }

    #[tokio::test]
    async fn each_worker_keeps_its_latest_phase_past_the_trail_and_its_warnings() {
        let client = IIIClient::new("ws://127.0.0.1:1/ws");
        let manager = OperationManager::new(&client);
        let operation = manager.create(1).await;
        operation
            .emit(Some("fxbare"), "starting", "starting worker")
            .await;
        operation
            .emit(Some("fxbare"), "sealing", "starting the sealed run")
            .await;
        operation
            .emit(Some("fxbare"), "ready", "registered with engine")
            .await;
        operation
            .emit(
                Some("state"),
                "building",
                "no build yet; running scripts.build",
            )
            .await;
        // A warning is no phase: the worker still builds.
        operation
            .emit(Some("state"), "warning", "state is an alias")
            .await;
        operation.emit(None, "resolving", "resolving").await;
        // The trail drops the oldest events; the latest phase of a worker stays.
        for index in 0..TRAIL_LIMIT {
            operation
                .emit_download("api", index as u64, Some(TRAIL_LIMIT as u64))
                .await;
            operation.emit(Some("other"), "waiting", "for api").await;
        }
        assert!(
            !operation
                .events()
                .await
                .iter()
                .any(|event| event.container.as_deref() == Some("fxbare")),
            "the trail no longer holds fxbare"
        );

        let latest = operation
            .latest_by_container()
            .await
            .into_iter()
            .map(|event| {
                (
                    event.container.unwrap(),
                    event.phase,
                    event.detail,
                    event.current,
                )
            })
            .collect::<Vec<_>>();
        assert_eq!(
            latest,
            [
                (
                    "api".to_string(),
                    DOWNLOADING_PHASE.to_string(),
                    "Downloading api".to_string(),
                    Some(TRAIL_LIMIT as u64 - 1),
                ),
                (
                    "fxbare".to_string(),
                    "ready".to_string(),
                    "registered with engine".to_string(),
                    None,
                ),
                (
                    "other".to_string(),
                    "waiting".to_string(),
                    "for api".to_string(),
                    None,
                ),
                (
                    "state".to_string(),
                    "building".to_string(),
                    "no build yet; running scripts.build".to_string(),
                    None,
                ),
            ]
        );
        client.shutdown_async().await;
    }

    #[tokio::test]
    async fn nothing_is_emitted_after_the_terminal_event() {
        let client = IIIClient::new("ws://127.0.0.1:1/ws");
        let operation = OperationManager::new(&client).create(1).await;
        operation
            .finish(OperationStatus::Succeeded, "done".to_string())
            .await;
        let finished = operation.snapshot().await.last_sequence;
        operation.emit_download("api", 10, Some(10)).await;
        operation.emit(None, "warning", "late").await;
        let snapshot = operation.snapshot().await;
        assert_eq!(snapshot.last_sequence, finished);
        assert_eq!(snapshot.phase, "complete");
        client.shutdown_async().await;
    }

    #[tokio::test]
    async fn downloads_report_to_the_operation_of_their_scope_only() {
        let client = IIIClient::new("ws://127.0.0.1:1/ws");
        let operation = OperationManager::new(&client).create(1).await;
        assert!(downloads().is_none());
        let inside = reporting_downloads(Some(Arc::clone(&operation)), async { downloads() }).await;
        assert!(inside.is_some_and(|inside| Arc::ptr_eq(&inside, &operation)));
        assert!(
            reporting_downloads(None, async { downloads() })
                .await
                .is_none()
        );
        client.shutdown_async().await;
    }

    #[tokio::test]
    async fn a_whole_report_reaches_a_subscriber_that_fell_behind() {
        let client = IIIClient::new("ws://127.0.0.1:1/ws");
        let operation = OperationManager::new(&client).create(1).await;
        let mut subscription = operation.subscribe();
        for index in 0..OUTPUT_BACKLOG + 5 {
            operation.output("web", &index.to_string());
        }
        operation.output_whole("web", &["a".to_string(), "summary".to_string()]);
        operation.finish(OperationStatus::Succeeded, "done").await;

        let mut out = Vec::new();
        while let Some(delivery) = subscription.recv().await {
            match delivery {
                Delivery::Output { line, .. } => out.push(line),
                Delivery::Omitted { lines } => out.push(format!("({lines} omitted)")),
                Delivery::Event(_) => {}
            }
        }
        assert_eq!(out.len(), OUTPUT_BACKLOG + 3);
        assert_eq!(out[OUTPUT_BACKLOG..], ["(5 omitted)", "a", "summary"]);
        client.shutdown_async().await;
    }

    #[tokio::test]
    async fn a_subscription_after_the_terminal_event_ends_at_once() {
        let client = IIIClient::new("ws://127.0.0.1:1/ws");
        let operation = OperationManager::new(&client).create(1).await;
        operation.finish(OperationStatus::Succeeded, "done").await;
        let mut late = operation.subscribe();
        let ended = tokio::time::timeout(std::time::Duration::from_secs(1), late.recv()).await;
        assert_eq!(ended, Ok(None));
        client.shutdown_async().await;
    }

    #[tokio::test]
    async fn cancellation_is_latched_before_a_receiver_subscribes() {
        let client = IIIClient::new("ws://127.0.0.1:1/ws");
        let manager = OperationManager::new(&client);
        let operation = manager.create(1).await;
        operation.cancel();
        assert!(operation.is_cancelled());
        assert!(*operation.cancellation().borrow());
        client.shutdown_async().await;
    }

    #[tokio::test]
    async fn alias_warnings_are_emitted_once_per_operation_even_with_concurrent_installs() {
        let emitter = ProgressEmitter::register(&IIIClient::new("ws://127.0.0.1:1/ws"));
        let operation = Operation::new("compose:alias-warning".into(), 1, emitter.clone());
        tokio::join!(
            crate::registry::warn_alias("shell", "console", Some("shell"), Some(&operation)),
            crate::registry::warn_alias(
                "shell",
                "api.workers.iii.dev/console",
                Some("shell"),
                Some(&operation)
            ),
        );
        let snapshot = operation.snapshot().await;
        assert_eq!(snapshot.last_sequence, 1);
        let event = snapshot.last_event.unwrap();
        assert_eq!(event.phase, "warning");
        assert_eq!(event.container.as_deref(), Some("shell"));
        assert!(event.detail.contains("'console' is an alias of 'shell'"));
        assert!(!event.terminal);
        let next = Operation::new("compose:next-alias-warning".into(), 1, emitter);
        crate::registry::warn_alias("shell", "console", Some("shell"), Some(&next)).await;
        assert_eq!(next.snapshot().await.last_sequence, 1);
    }

    /// iii fx: a package of the default registry whose lock entry records no author is warned
    /// about once, with what records it; one with an author is not.
    #[tokio::test]
    async fn a_package_without_an_author_is_warned_about_once() {
        let emitter = ProgressEmitter::register(&IIIClient::new("ws://127.0.0.1:1/ws"));
        let operation = Operation::new("compose:author-warning".into(), 1, emitter);
        let mut file = crate::ComposeFile::parse(
            "containers:\n  state: {worker: package://state, version: 1.0.0}\n  queue: {worker: package://queue, version: 1.0.0}\n",
            "/srv/app/worker-compose.yaml",
        )
        .unwrap();
        for (key, author) in [("state", None), ("queue", Some("iii"))] {
            let mut package: crate::registry::ResolvedPackage = serde_yaml::from_str(&format!(
                "{{name: {key}, version: 1.0.0, type: binary, artifacts: {{}}}}"
            ))
            .unwrap();
            package.author = author.map(str::to_string);
            file.containers[key].resolved_package = Some(package);
        }
        for key in ["state", "state", "queue"] {
            crate::fx::trust::warn_unrecorded_author(key, &file.containers[key], Some(&operation))
                .await;
        }
        let snapshot = operation.snapshot().await;
        assert_eq!(snapshot.last_sequence, 1);
        let event = snapshot.last_event.unwrap();
        assert_eq!(event.phase, "warning");
        assert_eq!(event.container.as_deref(), Some("state"));
        assert!(
            event.detail.contains("self-declared")
                && event
                    .detail
                    .contains("iii call compose::update worker=state"),
            "{}",
            event.detail
        );
    }

    #[test]
    fn lifecycle_suffixes_resolve_to_the_root_operation() {
        let client = IIIClient::new("ws://127.0.0.1:1/ws");
        let emitter = ProgressEmitter::register(&client);
        let root = Operation::new("compose:test-root".into(), 1, emitter);
        active_operations()
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .insert(root.id().into(), Arc::downgrade(&root));

        assert!(Arc::ptr_eq(&active("compose:test-root-up").unwrap(), &root));
        assert!(Arc::ptr_eq(
            &active("compose:test-root-restart-worker").unwrap(),
            &root
        ));
    }

    #[tokio::test]
    async fn duplicate_id_keeps_the_first_operation() {
        let client = IIIClient::new("ws://127.0.0.1:1/ws");
        let manager = OperationManager::new(&client);
        let id = format!("compose:test-{}", uuid::Uuid::new_v4());

        let first = manager
            .create_with_id(id.clone(), 1)
            .await
            .expect("first operation should be created");
        let error = match manager.create_with_id(id.clone(), 2).await {
            Ok(_) => panic!("duplicate operation should be rejected"),
            Err(error) => error,
        };

        assert_eq!(error.operation_id, id);
        assert!(Arc::ptr_eq(
            &manager
                .get(&id)
                .await
                .expect("first operation should remain"),
            &first
        ));
    }

    #[test]
    fn observer_filters_select_one_operation_and_its_terminal_event() {
        let filter = iii_sdk::Filter::parse(&serde_json::json!({
            "input.operation_id": { "$eq": "compose:test" },
            "input.terminal": { "$eq": true },
        }))
        .expect("filters should parse");

        let progress = ProgressEvent {
            sequence: 1,
            operation_id: "compose:test".into(),
            container: None,
            phase: "waiting".into(),
            detail: "resolving".into(),
            current: None,
            total: None,
            awaiting: None,
            elapsed_ms: 0,
            terminal: false,
            results: None,
        };
        let terminal = ProgressEvent {
            terminal: true,
            sequence: 2,
            phase: "complete".into(),
            detail: "done".into(),
            ..progress.clone()
        };
        let other = ProgressEvent {
            operation_id: "compose:other".into(),
            ..terminal.clone()
        };

        let call = |event: &ProgressEvent| serde_json::json!({ "input": event, "output": event });
        assert!(!filter.matches_value(&call(&progress)));
        assert!(filter.matches_value(&call(&terminal)));
        assert!(!filter.matches_value(&call(&other)));
    }
}
