use crate::{LiveIndexError, ReloadError, SharedGenerationEngine};
use notify::event::{CreateKind, ModifyKind, RemoveKind};
use notify::{Event, EventKind, RecommendedWatcher, RecursiveMode, Watcher};
use std::collections::BTreeMap;
use std::error::Error;
use std::fmt;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

const DEFAULT_DEBOUNCE: Duration = Duration::from_millis(250);
const MAX_BATCH_AGE: Duration = Duration::from_secs(2);
const IDLE_POLL: Duration = Duration::from_millis(50);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct WatcherConfig {
    pub debounce: Duration,
}

impl Default for WatcherConfig {
    fn default() -> Self {
        Self {
            debounce: DEFAULT_DEBOUNCE,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WatcherStatus {
    pub running: bool,
    pub events_seen: u64,
    pub batches_seen: u64,
    pub data_events_skipped: u64,
    pub unchanged_batches: u64,
    pub incremental_batches: u64,
    pub rebuilds_succeeded: u64,
    pub rebuilds_failed: u64,
    pub last_generation: u64,
    pub last_error: Option<String>,
}

#[derive(Debug)]
pub enum WatcherError {
    LiveIndex(LiveIndexError),
    Notify(notify::Error),
    StartupChannelClosed,
    StatusPoisoned,
    WorkerPanicked,
}

impl fmt::Display for WatcherError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::LiveIndex(error) => error.fmt(f),
            Self::Notify(error) => error.fmt(f),
            Self::StartupChannelClosed => write!(f, "watcher startup channel closed unexpectedly"),
            Self::StatusPoisoned => write!(f, "watcher status lock is poisoned"),
            Self::WorkerPanicked => write!(f, "watcher worker thread panicked"),
        }
    }
}

impl Error for WatcherError {}

impl From<LiveIndexError> for WatcherError {
    fn from(value: LiveIndexError) -> Self {
        Self::LiveIndex(value)
    }
}

impl From<notify::Error> for WatcherError {
    fn from(value: notify::Error) -> Self {
        Self::Notify(value)
    }
}

pub struct LiveWatcher {
    stop: Arc<AtomicBool>,
    status: Arc<Mutex<WatcherStatus>>,
    worker: Option<JoinHandle<()>>,
}

impl LiveWatcher {
    pub fn start(
        engine: SharedGenerationEngine,
        config: WatcherConfig,
    ) -> Result<Self, WatcherError> {
        let root = PathBuf::from(engine.active_root()?);
        let generation = engine.generation()?;
        let stop = Arc::new(AtomicBool::new(false));
        let status = Arc::new(Mutex::new(WatcherStatus {
            running: false,
            events_seen: 0,
            batches_seen: 0,
            data_events_skipped: 0,
            unchanged_batches: 0,
            incremental_batches: 0,
            rebuilds_succeeded: 0,
            rebuilds_failed: 0,
            last_generation: generation,
            last_error: None,
        }));
        let (ready_tx, ready_rx) = mpsc::sync_channel(1);

        let worker_stop = Arc::clone(&stop);
        let worker_status = Arc::clone(&status);
        let worker = thread::Builder::new()
            .name("skb-v2-watcher".to_string())
            .spawn(move || {
                run_worker(engine, root, config, worker_stop, worker_status, ready_tx);
            })
            .map_err(|error| WatcherError::Notify(notify::Error::generic(&error.to_string())))?;

        match ready_rx.recv() {
            Ok(Ok(())) => Ok(Self {
                stop,
                status,
                worker: Some(worker),
            }),
            Ok(Err(error)) => {
                stop.store(true, Ordering::Release);
                let _ = worker.join();
                Err(error)
            }
            Err(_) => {
                stop.store(true, Ordering::Release);
                let _ = worker.join();
                Err(WatcherError::StartupChannelClosed)
            }
        }
    }

    pub fn status(&self) -> Result<WatcherStatus, WatcherError> {
        self.status
            .lock()
            .map(|status| status.clone())
            .map_err(|_| WatcherError::StatusPoisoned)
    }

    pub fn stop(mut self) -> Result<(), WatcherError> {
        self.stop_inner()
    }

    fn stop_inner(&mut self) -> Result<(), WatcherError> {
        self.stop.store(true, Ordering::Release);
        if let Some(worker) = self.worker.take() {
            worker.join().map_err(|_| WatcherError::WorkerPanicked)?;
        }
        Ok(())
    }
}

impl Drop for LiveWatcher {
    fn drop(&mut self) {
        let _ = self.stop_inner();
    }
}

fn run_worker(
    engine: SharedGenerationEngine,
    root: PathBuf,
    config: WatcherConfig,
    stop: Arc<AtomicBool>,
    status: Arc<Mutex<WatcherStatus>>,
    ready_tx: mpsc::SyncSender<Result<(), WatcherError>>,
) {
    let (event_tx, event_rx) = mpsc::channel();
    let mut watcher = match build_watcher(event_tx) {
        Ok(watcher) => watcher,
        Err(error) => {
            let _ = ready_tx.send(Err(error));
            return;
        }
    };

    if let Err(error) = watcher.watch(&root, RecursiveMode::Recursive) {
        let _ = ready_tx.send(Err(error.into()));
        return;
    }

    // Subscribe first so changes during reconciliation stay queued. Do not
    // acknowledge startup while the saved snapshot may still be out of date.
    let initial = match engine.rebuild_from_disk() {
        Ok(report) => report,
        Err(error) => {
            let _ = ready_tx.send(Err(error.into()));
            return;
        }
    };
    update_status(&status, |current| {
        current.last_generation = initial.generation;
        current.running = true;
    });
    if ready_tx.send(Ok(())).is_err() {
        return;
    }

    while !stop.load(Ordering::Acquire) {
        let first = match event_rx.recv_timeout(IDLE_POLL) {
            Ok(event) => event,
            Err(mpsc::RecvTimeoutError::Timeout) => continue,
            Err(mpsc::RecvTimeoutError::Disconnected) => {
                record_error(&status, "filesystem event channel disconnected".to_string());
                break;
            }
        };

        let mut paths = Batch::default();
        if !handle_event_result(first, &root, &status, &mut paths) {
            continue;
        }

        let started = Instant::now();
        let mut deadline = batch_deadline(started, started, config.debounce);
        loop {
            if stop.load(Ordering::Acquire) {
                break;
            }
            let now = Instant::now();
            if now >= deadline {
                break;
            }
            let wait = deadline.saturating_duration_since(now).min(IDLE_POLL);
            match event_rx.recv_timeout(wait) {
                Ok(event) => {
                    if handle_event_result(event, &root, &status, &mut paths) {
                        deadline = batch_deadline(started, Instant::now(), config.debounce);
                    }
                }
                Err(mpsc::RecvTimeoutError::Timeout) => continue,
                Err(mpsc::RecvTimeoutError::Disconnected) => break,
            }
        }

        if stop.load(Ordering::Acquire) {
            break;
        }

        update_status(&status, |current| {
            current.batches_seen = current.batches_seen.saturating_add(1);
        });

        let before = engine.generation().ok();
        let result = paths
            .apply(&engine)
            .and_then(|generation| match generation {
                Some(value) => Ok((value, true)),
                None => engine.rebuild_from_disk().map(|r| (r.generation, false)),
            });
        match result {
            Ok((generation, partial)) => update_status(&status, |current| {
                if partial && before == Some(generation) {
                    current.unchanged_batches += 1;
                } else if partial {
                    current.incremental_batches += 1;
                } else {
                    current.rebuilds_succeeded += 1;
                }
                current.last_generation = generation;
                current.last_error = None;
            }),
            Err(LiveIndexError::Reload(ReloadError::GenerationChangedDuringBuild { .. })) => {
                if let Ok(generation) = engine.generation() {
                    update_status(&status, |current| {
                        current.last_generation = generation;
                    });
                }
            }
            Err(error) => update_status(&status, |current| {
                current.rebuilds_failed = current.rebuilds_failed.saturating_add(1);
                current.last_error = Some(error.to_string());
            }),
        }
    }

    update_status(&status, |current| {
        current.running = false;
    });
}

fn build_watcher(
    event_tx: mpsc::Sender<notify::Result<Event>>,
) -> Result<RecommendedWatcher, WatcherError> {
    Ok(notify::recommended_watcher(move |event| {
        let _ = event_tx.send(event);
    })?)
}

#[derive(Default)]
struct Batch {
    paths: BTreeMap<PathBuf, Change>,
    full: bool,
}

#[derive(Default)]
struct Change {
    created: bool,
    structural: bool,
}

impl Batch {
    fn add(&mut self, event: Event) {
        if self.full || event.need_rescan() || event.paths.is_empty() {
            self.full = true;
            return;
        }
        let created = matches!(event.kind, EventKind::Create(_));
        let structural = match event.kind {
            EventKind::Create(CreateKind::File | CreateKind::Any)
            | EventKind::Remove(RemoveKind::File | RemoveKind::Any)
            | EventKind::Modify(ModifyKind::Name(_)) => true,
            // ReadDirectoryChangesW reports ordinary edits as Modify(Any).
            // Check final membership instead of discarding an ambiguous event.
            EventKind::Modify(ModifyKind::Any | ModifyKind::Metadata(_)) => false,
            _ => {
                self.full = true;
                return;
            }
        };
        for path in event.paths {
            let change = self.paths.entry(path).or_default();
            change.created |= created;
            change.structural |= structural;
            if self.paths.len() > 256 {
                self.full = true;
                break;
            }
        }
    }

    fn apply(self, engine: &SharedGenerationEngine) -> Result<Option<u64>, LiveIndexError> {
        if self.full {
            return Ok(None);
        }
        let mut paths = Vec::new();
        for (path, change) in self.paths {
            let meta = std::fs::symlink_metadata(&path);
            // A temporary file created and consumed by one atomic save may
            // already have vanished. Never suppress a known indexed removal.
            let transient = change.created
                && matches!(&meta, Err(e) if e.kind() == std::io::ErrorKind::NotFound);
            let directory_notice = !change.structural && meta.is_ok_and(|m| m.is_dir());
            if transient || directory_notice {
                if let Some(name) = path.file_name().and_then(|n| n.to_str()) {
                    if engine.find_first_ref(name)?.is_none() {
                        continue;
                    }
                }
            }
            paths.push(path);
        }
        if paths.is_empty() {
            return engine.generation().map(Some);
        }
        engine.refresh_files(&paths)
    }
}

fn handle_event_result(
    result: notify::Result<Event>,
    root: &std::path::Path,
    status: &Arc<Mutex<WatcherStatus>>,
    paths: &mut Batch,
) -> bool {
    match result {
        Ok(mut event) => {
            let rebuild = event_requires_rebuild(&event);
            update_status(status, |current| {
                if !rebuild && matches!(event.kind, EventKind::Modify(_)) {
                    current.data_events_skipped = current.data_events_skipped.saturating_add(1);
                }
                current.events_seen = current.events_seen.saturating_add(1);
            });
            if rebuild {
                // A rename can cross the exclusion boundary. Keep the visible side.
                if !event.need_rescan() && !event.paths.is_empty() {
                    event
                        .paths
                        .retain(|path| !path.strip_prefix(root).is_ok_and(crate::delta::excluded));
                    if event.paths.is_empty() {
                        return false;
                    }
                }
                paths.add(event);
            }
            rebuild
        }
        Err(error) => {
            record_error(status, error.to_string());
            paths.full = true;
            true
        }
    }
}

fn batch_deadline(start: Instant, now: Instant, debounce: Duration) -> Instant {
    (now + debounce.min(MAX_BATCH_AGE)).min(start + MAX_BATCH_AGE)
}

fn event_requires_rebuild(event: &Event) -> bool {
    // Pure data writes do not affect the filename index. Other modifications
    // enter the batch for reconciliation, even if they are likely writes.
    event.need_rescan()
        || !matches!(
            event.kind,
            EventKind::Access(_) | EventKind::Modify(ModifyKind::Data(_))
        )
}

fn update_status(status: &Arc<Mutex<WatcherStatus>>, update: impl FnOnce(&mut WatcherStatus)) {
    if let Ok(mut current) = status.lock() {
        update(&mut current);
    }
}

fn record_error(status: &Arc<Mutex<WatcherStatus>>, error: String) {
    update_status(status, |current| {
        current.last_error = Some(error);
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use skb::state::UsageState;
    use skb::FileIndex;
    use std::fs;
    use std::path::Path;
    use std::sync::atomic::{AtomicU64, Ordering};

    static TEMP_COUNTER: AtomicU64 = AtomicU64::new(0);

    fn temp_root(label: &str) -> PathBuf {
        let id = TEMP_COUNTER.fetch_add(1, Ordering::Relaxed);
        let root = std::env::temp_dir().join(format!(
            "skb-v2-watcher-{label}-{}-{id}",
            std::process::id()
        ));
        fs::create_dir_all(&root).unwrap();
        root
    }

    fn shared_from_root(root: &Path) -> SharedGenerationEngine {
        let (index, _) = FileIndex::scan(root).unwrap();
        SharedGenerationEngine::from_parts(
            index,
            UsageState::default(),
            root.join(".skb-v2-test-state.json"),
        )
    }

    fn wait_until(timeout: Duration, mut condition: impl FnMut() -> bool) -> bool {
        let deadline = Instant::now() + timeout;
        while Instant::now() < deadline {
            if condition() {
                return true;
            }
            thread::sleep(Duration::from_millis(25));
        }
        condition()
    }

    #[test]
    fn data_edits_skip_scans_but_rescans_and_uncertain_changes_win() {
        use notify::event::{DataChange, Flag, RenameMode};

        let edit = Event::new(EventKind::Modify(ModifyKind::Data(DataChange::Content)));
        assert!(!event_requires_rebuild(&edit));
        assert!(event_requires_rebuild(&edit.set_flag(Flag::Rescan)));
        for kind in [ModifyKind::Any, ModifyKind::Name(RenameMode::Both)] {
            assert!(event_requires_rebuild(&Event::new(EventKind::Modify(kind))));
        }
    }

    #[test]
    fn a_continuous_burst_cannot_extend_the_first_deadline_forever() {
        let start = Instant::now();
        let end = start + MAX_BATCH_AGE;
        let quiet = Duration::from_millis(200);
        assert_eq!(batch_deadline(start, start, quiet), start + quiet);
        assert_eq!(batch_deadline(start, end - IDLE_POLL, quiet), end);
        assert_eq!(batch_deadline(start, start, Duration::MAX), end);
    }

    #[test]
    fn access_events_do_not_trigger_rebuild() {
        let event = Event::new(EventKind::Access(notify::event::AccessKind::Any));
        assert!(!event_requires_rebuild(&event));
    }

    #[test]
    fn watcher_reconciles_offline_changes_before_returning() {
        let root = temp_root("offline");
        fs::write(root.join("old.rs"), b"").unwrap();
        let shared = shared_from_root(&root);
        fs::rename(root.join("old.rs"), root.join("new.rs")).unwrap();
        let watcher = LiveWatcher::start(shared.clone(), WatcherConfig::default()).unwrap();
        assert!(shared.find_first_ref("new.rs").unwrap().is_some());
        assert!(shared.find_first_ref("old.rs").unwrap().is_none());
        let status = watcher.status().unwrap();
        assert_eq!(status.last_generation, shared.generation().unwrap());
        assert_eq!(status.rebuilds_succeeded, 0);
        watcher.stop().unwrap();
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn generic_modify_reconciles_membership_and_retains_known_references() {
        use notify::event::Flag;

        let root = temp_root("generic").canonicalize().unwrap();
        let path = root.join("notes.txt");
        fs::write(&path, b"v1").unwrap();
        let engine = shared_from_root(&root);
        let before = engine.generation().unwrap();
        let event = Event::new(EventKind::Modify(ModifyKind::Any)).add_path(path.clone());
        let mut batch = Batch::default();
        for _ in 0..300 {
            batch.add(event.clone());
        }
        assert_eq!(batch.apply(&engine).unwrap(), Some(before));
        let mut loss = Batch::default();
        loss.add(event.clone().set_flag(Flag::Rescan));
        assert_eq!(loss.apply(&engine).unwrap(), None);
        fs::remove_file(path).unwrap();
        let mut gone = Batch::default();
        gone.add(event);
        assert_eq!(gone.apply(&engine).unwrap(), Some(before + 1));
        assert!(engine.find_first_ref("notes.txt").unwrap().is_none());
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn native_edit_and_atomic_save_do_not_rescan_or_stale_other_files() {
        let root = temp_root("ordinary-save");
        let path = root.join("editor.rs");
        fs::write(&path, b"v1").unwrap();
        fs::write(root.join("other.rs"), b"").unwrap();
        let engine = shared_from_root(&root);
        let watcher = LiveWatcher::start(engine.clone(), WatcherConfig::default()).unwrap();
        let other = engine
            .find_first_ref("other.rs")
            .unwrap()
            .unwrap()
            .reference;
        fs::write(&path, b"v2").unwrap();
        assert!(wait_until(Duration::from_secs(8), || {
            let s = watcher.status().unwrap();
            s.unchanged_batches + s.data_events_skipped + s.rebuilds_succeeded > 0
        }));
        let before = watcher.status().unwrap().batches_seen;
        let temp = root.join("editor.tmp");
        fs::write(&temp, b"v3").unwrap();
        fs::rename(&temp, &path).unwrap();
        assert!(wait_until(Duration::from_secs(8), || {
            let s = watcher.status().unwrap();
            s.unchanged_batches + s.rebuilds_succeeded + s.incremental_batches > before
        }));
        let status = watcher.status().unwrap();
        assert_eq!(status.rebuilds_succeeded, 0, "{status:?}");
        assert_eq!(status.rebuilds_failed, 0);
        assert_eq!(engine.resolve(other).unwrap().name, "other.rs");
        assert!(engine.find_first_ref("editor.tmp").unwrap().is_none());
        watcher.stop().unwrap();
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn generated_tree_is_hidden_and_rename_out_keeps_the_visible_side() {
        let root = temp_root("excluded");
        let dir = root.join("target");
        fs::create_dir(&dir).unwrap();
        fs::write(dir.join("inside.rs"), b"").unwrap();
        let shared = shared_from_root(&root);
        let watcher = LiveWatcher::start(shared.clone(), WatcherConfig::default()).unwrap();
        assert!(shared.find_first_ref("inside.rs").unwrap().is_none());
        fs::create_dir(dir.join("objects")).unwrap();
        fs::write(dir.join("objects/a.rs"), b"").unwrap();
        fs::rename(dir.join("inside.rs"), root.join("outside.rs")).unwrap();
        assert!(wait_until(Duration::from_secs(8), || {
            shared.find_first_ref("outside.rs").unwrap().is_some()
        }));
        assert_eq!(watcher.status().unwrap().rebuilds_succeeded, 0);
        assert!(shared.find_first_ref("a.rs").unwrap().is_none());
        watcher.stop().unwrap();
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn native_watcher_tracks_create_rename_and_delete() {
        let root = temp_root("native-events");
        fs::write(root.join("alpha.txt"), b"alpha").unwrap();
        let shared = shared_from_root(&root);
        let watcher = LiveWatcher::start(
            shared.clone(),
            WatcherConfig {
                debounce: Duration::from_millis(75),
            },
        )
        .unwrap();

        let beta = root.join("beta.txt");
        fs::write(&beta, b"beta").unwrap();
        assert!(wait_until(Duration::from_secs(10), || {
            shared.find_first_ref("beta.txt").unwrap().is_some()
        }));

        let gamma = root.join("gamma.txt");
        fs::rename(&beta, &gamma).unwrap();
        assert!(wait_until(Duration::from_secs(10), || {
            shared.find_first_ref("gamma.txt").unwrap().is_some()
                && shared.find_first_ref("beta.txt").unwrap().is_none()
        }));

        fs::remove_file(&gamma).unwrap();
        assert!(wait_until(Duration::from_secs(10), || {
            shared.find_first_ref("gamma.txt").unwrap().is_none()
        }));

        assert!(wait_until(Duration::from_secs(2), || {
            let status = watcher.status().unwrap();
            status.events_seen >= 3 && status.incremental_batches >= 3
        }));
        assert_eq!(watcher.status().unwrap().rebuilds_succeeded, 0);
        watcher.stop().unwrap();
        fs::remove_dir_all(root).unwrap();
    }
}
