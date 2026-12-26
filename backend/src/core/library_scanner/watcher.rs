use super::local::DirChangeObservation;
use crate::core::app::config::Config;
use crate::core::app::error::Result;
use crate::core::storage::local_paths::{
    path_to_display_string, resolve_existing_local_library_root,
};
use crate::core::task_queue::TaskQueue;
use crate::db::models::{Library, ScraperConfig};
use crate::db::repository::{LibraryRepository, LibraryScanState, LibraryScanStateRepository};
use crate::plugin::manager::PluginManager;
use notify::event::ModifyKind;
use notify::{Event, EventKind, RecursiveMode, Watcher};
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::{
    Arc,
    atomic::{AtomicBool, Ordering},
};
use std::time::Duration;
use tokio::sync::{RwLock, mpsc};
use tracing::{debug, info, warn};

const PERIODIC_VERIFY_INTERVAL: Duration = Duration::from_secs(15 * 60);
const STARTUP_VERIFY_DELAY: Duration = Duration::from_secs(15);
const EVENT_DEBOUNCE_DELAY: Duration = Duration::from_secs(10);
const EVENT_MAX_WAIT: Duration = Duration::from_secs(60);
const SETTLE_RECHECK_DELAY: Duration = Duration::from_secs(10);
const RECENT_WRITE_GUARD_SECS: i64 = 6;
const IDLE_IMMEDIATE_AGE_SECS: i64 = 15;
const MAX_TEMP_DOWNLOAD_WAIT: Duration = Duration::from_secs(10 * 60);
const WATCH_RETRY_BACKOFF: Duration = Duration::from_secs(60 * 60);
const FAILURE_BASE_COOLDOWN_SECS: u64 = 15 * 60;
const FAILURE_MAX_COOLDOWN_SECS: u64 = 6 * 60 * 60;

pub struct LibraryWatcher {
    library_repo: Arc<LibraryRepository>,
    scan_state_repo: Arc<LibraryScanStateRepository>,
    task_queue: Arc<TaskQueue>,
    config: Config,
    plugin_manager: Arc<PluginManager>,
    watchers: RwLock<HashMap<String, tokio::task::JoinHandle<()>>>,
}

impl LibraryWatcher {
    pub fn new(
        library_repo: Arc<LibraryRepository>,
        scan_state_repo: Arc<LibraryScanStateRepository>,
        task_queue: Arc<TaskQueue>,
        config: Config,
        plugin_manager: Arc<PluginManager>,
    ) -> Self {
        Self {
            library_repo,
            scan_state_repo,
            task_queue,
            config,
            watchers: RwLock::new(HashMap::new()),
            plugin_manager,
        }
    }

    pub async fn start_all(&self) -> Result<()> {
        for library in self.library_repo.find_all().await? {
            self.configure(&library).await;
        }
        Ok(())
    }

    pub async fn configure(&self, library: &Library) {
        let settings: ScraperConfig = library
            .scraper_config
            .as_deref()
            .and_then(|json| serde_json::from_str(json).ok())
            .unwrap_or_default();
        if library.library_type != "local" || settings.disable_watcher {
            self.stop_watching(&library.id).await;
            return;
        }
        let library = library.clone();
        let id = library.id.clone();
        let config = self.config.clone();
        let repo = self.scan_state_repo.clone();
        let queue = self.task_queue.clone();
        let plugins = self.plugin_manager.clone();
        let (tx, mut rx) = mpsc::channel(256);
        let overflow = Arc::new(AtomicBool::new(false));
        let mut watchers = self.watchers.write().await;
        if let Some(old) = watchers.remove(&id) {
            old.abort();
        }
        let library_id = id.clone();
        let task = tokio::spawn(async move {
            let mut watcher = None;
            let mut watch_retry_after: Option<tokio::time::Instant> = None;
            let mut root = PathBuf::new();
            let mut timer = tokio::time::interval_at(
                tokio::time::Instant::now() + STARTUP_VERIFY_DELAY,
                PERIODIC_VERIFY_INTERVAL,
            );
            timer.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
            let mut pending = HashSet::new();
            let mut first_event = None;
            let mut deadline = tokio::time::Instant::now();
            let mut tracker = WatcherDecisionTracker::default();
            loop {
                let verify_root = tokio::select! {
                    biased;
                    _ = timer.tick() => true,
                    _ = tokio::time::sleep_until(deadline), if first_event.is_some() => false,
                    Some(event) = rx.recv() => {
                        let lost_events = overflow.swap(false, Ordering::AcqRel);
                        collect_event(&mut pending, &root, event, lost_events);
                        if !pending.is_empty() {
                            let now = tokio::time::Instant::now();
                            let first = *first_event.get_or_insert(now);
                            deadline = (now + EVENT_DEBOUNCE_DELAY).min(first + EVENT_MAX_WAIT);
                        }
                        continue;
                    }
                };
                // Recheck access after remounts and fnOS authorization changes.
                // A missing root must never be reconciled as an empty library.
                let current = match resolve_existing_local_library_root(&library, &config) {
                    Ok(path) => PathBuf::from(path_to_display_string(&path)),
                    Err(error) => {
                        watcher = None;
                        watch_retry_after = None;
                        pending.clear();
                        first_event = None;
                        warn!(%id, %error, "Library unavailable, will retry on the next check");
                        continue;
                    }
                };
                if root != current {
                    root = current;
                    watcher = None;
                    watch_retry_after = None;
                    pending.clear();
                    tracker.clear();
                }
                let now = tokio::time::Instant::now();
                if watcher.is_none() && watch_retry_after.is_none_or(|retry_at| now >= retry_at) {
                    watcher = register(&root, tx.clone(), overflow.clone());
                    watch_retry_after = if watcher.is_none() {
                        Some(now + WATCH_RETRY_BACKOFF)
                    } else {
                        None
                    };
                }
                if verify_root || pending.is_empty() {
                    pending.clear();
                    pending.insert(root.clone());
                }
                first_event = None;
                // During a scan its persisted snapshot is still the previous
                // one. Compare again when that scan finishes, not against stale data.
                if queue.has_active_library_scan(&id).await {
                    let now = tokio::time::Instant::now();
                    first_event = Some(now);
                    deadline = now + EVENT_DEBOUNCE_DELAY;
                    continue;
                }
                let paths: Vec<PathBuf> = pending.drain().collect();
                match reconcile(
                    &id,
                    &root.to_string_lossy(),
                    paths,
                    &repo,
                    &plugins,
                    &queue,
                    &mut tracker,
                )
                .await
                {
                    Ok(recheck_dirs) if !recheck_dirs.is_empty() => {
                        for dir in recheck_dirs {
                            pending.insert(PathBuf::from(dir));
                        }
                        let now = tokio::time::Instant::now();
                        first_event = Some(now);
                        deadline = now + SETTLE_RECHECK_DELAY;
                    }
                    Ok(_) => {}
                    Err(error) => {
                        warn!(%error, %id, "Could not verify library changes, will retry on the next check");
                    }
                }
            }
        });
        watchers.insert(library_id, task);
    }

    pub async fn stop_watching(&self, library_id: &str) {
        if let Some(task) = self.watchers.write().await.remove(library_id) {
            task.abort();
            info!(%library_id, "Stopped watching library");
        }
    }
}

impl Drop for LibraryWatcher {
    fn drop(&mut self) {
        for task in self.watchers.get_mut().values() {
            task.abort();
        }
    }
}

#[derive(Debug, Clone)]
struct SettlingRecord {
    signature: String,
    first_seen: tokio::time::Instant,
}

#[derive(Debug, Clone)]
struct DispatchedRecord {
    signature: String,
    dispatched_at: tokio::time::Instant,
    attempts: u32,
}

#[derive(Debug, Default)]
struct WatcherDecisionTracker {
    settling: HashMap<String, SettlingRecord>,
    dispatched: HashMap<String, DispatchedRecord>,
}

#[derive(Debug, Default, PartialEq, Eq)]
struct WatcherDecision {
    ready_dirs: Vec<String>,
    recheck_dirs: Vec<String>,
}

impl WatcherDecisionTracker {
    fn clear(&mut self) {
        self.settling.clear();
        self.dispatched.clear();
    }

    fn evaluate(
        &mut self,
        scanned_scopes: &[PathBuf],
        observations: Vec<DirChangeObservation>,
        now: tokio::time::Instant,
        now_unix_secs: i64,
    ) -> WatcherDecision {
        let observed_dirs: HashSet<&str> =
            observations.iter().map(|obs| obs.dir.as_str()).collect();
        // Any previously tracked dir inside the checked scopes that no longer
        // differs from DB has been successfully reconciled; clear its backoff.
        self.settling.retain(|dir, _| {
            observed_dirs.contains(dir.as_str())
                || !path_covered_by_scopes(Path::new(dir), scanned_scopes)
        });
        self.dispatched.retain(|dir, _| {
            observed_dirs.contains(dir.as_str())
                || !path_covered_by_scopes(Path::new(dir), scanned_scopes)
        });

        let mut decision = WatcherDecision::default();
        for obs in observations {
            // Suppress infinite rescan loops when a directory keeps producing
            // the exact same unresolved diff (e.g. corrupt audio or permission error).
            if let Some(previous) = self.dispatched.get(&obs.dir)
                && previous.signature == obs.signature
            {
                let cooldown = failure_cooldown(previous.attempts);
                if now.saturating_duration_since(previous.dispatched_at) < cooldown {
                    debug!(
                        dir = %obs.dir,
                        attempts = previous.attempts,
                        cooldown_secs = cooldown.as_secs(),
                        "Skipping repeated scan for unchanged unresolved directory during backoff"
                    );
                    continue;
                }
            }

            let recently_modified = obs
                .newest_mtime_secs
                .is_some_and(|mtime| now_unix_secs.saturating_sub(mtime) < RECENT_WRITE_GUARD_SECS);
            let already_idle = !obs.has_temp_download
                && obs.newest_mtime_secs.is_none_or(|mtime| {
                    now_unix_secs.saturating_sub(mtime) >= IDLE_IMMEDIATE_AGE_SECS
                });

            let settled = match self.settling.get_mut(&obs.dir) {
                Some(entry) if entry.signature == obs.signature => {
                    let waited_past_cap =
                        now.saturating_duration_since(entry.first_seen) >= MAX_TEMP_DOWNLOAD_WAIT;
                    !recently_modified && (!obs.has_temp_download || waited_past_cap)
                }
                Some(entry) => {
                    entry.signature = obs.signature.clone();
                    false
                }
                None if already_idle => true,
                None => {
                    self.settling.insert(
                        obs.dir.clone(),
                        SettlingRecord {
                            signature: obs.signature.clone(),
                            first_seen: now,
                        },
                    );
                    false
                }
            };

            if settled {
                self.settling.remove(&obs.dir);
                let attempts = match self.dispatched.get(&obs.dir) {
                    Some(prev) if prev.signature == obs.signature => {
                        prev.attempts.saturating_add(1)
                    }
                    _ => 1,
                };
                self.dispatched.insert(
                    obs.dir.clone(),
                    DispatchedRecord {
                        signature: obs.signature,
                        dispatched_at: now,
                        attempts,
                    },
                );
                decision.ready_dirs.push(obs.dir);
            } else {
                decision.recheck_dirs.push(obs.dir);
            }
        }

        decision
    }
}

fn failure_cooldown(attempts: u32) -> Duration {
    let shift = attempts.saturating_sub(1).min(5);
    let secs = FAILURE_BASE_COOLDOWN_SECS
        .saturating_mul(1_u64 << shift)
        .min(FAILURE_MAX_COOLDOWN_SECS);
    Duration::from_secs(secs)
}

fn path_covered_by_scopes(path: &Path, scopes: &[PathBuf]) -> bool {
    scopes
        .iter()
        .any(|scope| path.starts_with(scope) || scope.starts_with(path))
}

fn register(
    path: &Path,
    sender: mpsc::Sender<notify::Result<Event>>,
    overflow: Arc<AtomicBool>,
) -> Option<notify::RecommendedWatcher> {
    notify::recommended_watcher(move |event: notify::Result<Event>| {
        if let Ok(event) = &event
            && !event.need_rescan()
            && !matches!(
                event.kind,
                EventKind::Create(_)
                    | EventKind::Remove(_)
                    | EventKind::Modify(
                        ModifyKind::Data(_) | ModifyKind::Name(_) | ModifyKind::Any
                    )
                    | EventKind::Any
            )
        {
            return;
        }
        if sender.try_send(event).is_err() {
            overflow.store(true, Ordering::Release);
        }
    })
    .and_then(|mut watcher| {
        watcher.watch(path, RecursiveMode::Recursive)?;
        Ok(watcher)
    })
    .map_err(|error| {
        warn!(%error, path = %path.display(), "Native watch unavailable, using periodic verification");
    })
    .ok()
}

fn normalize_event_path(root: &Path, path: &Path, prefer_parent: bool) -> Option<PathBuf> {
    let resolved = if path.starts_with(root) {
        path.to_path_buf()
    } else if let Ok(canonical) = std::fs::canonicalize(path)
        && canonical.starts_with(root)
    {
        canonical
    } else if let Some(parent) = path.parent()
        && let Ok(canonical_parent) = std::fs::canonicalize(parent)
        && canonical_parent.starts_with(root)
    {
        if let Some(name) = path.file_name() {
            canonical_parent.join(name)
        } else {
            canonical_parent
        }
    } else {
        return None;
    };

    let candidate = if prefer_parent {
        resolved
            .parent()
            .filter(|parent| parent.starts_with(root))
            .unwrap_or(root)
            .to_path_buf()
    } else {
        resolved
    };

    candidate
        .strip_prefix(root)
        .ok()
        .map(|relative| root.join(relative))
}

fn collect_event(
    pending: &mut HashSet<PathBuf>,
    root: &Path,
    event: notify::Result<Event>,
    lost_events: bool,
) {
    if pending.contains(root) {
        return;
    }
    match event {
        Ok(event)
            if !lost_events
                && !event.need_rescan()
                && !event.paths.is_empty()
                && pending.len() + event.paths.len() <= 512 =>
        {
            let prefer_parent = matches!(
                event.kind,
                EventKind::Remove(_) | EventKind::Modify(ModifyKind::Name(_))
            );
            for path in event.paths {
                if let Some(normalized) = normalize_event_path(root, &path, prefer_parent) {
                    pending.insert(normalized);
                }
            }
        }
        other => {
            if let Err(error) = other {
                warn!(%error, "Filesystem watch error, verifying library");
            }
            pending.clear();
            pending.insert(root.to_owned());
        }
    }
}

async fn reconcile(
    id: &str,
    root: &str,
    paths: Vec<PathBuf>,
    repo: &LibraryScanStateRepository,
    plugins: &PluginManager,
    queue: &TaskQueue,
    tracker: &mut WatcherDecisionTracker,
) -> Result<Vec<String>> {
    let extensions = super::supported_extensions(plugins).await;
    let previous = repo.local_file_fingerprints(id).await?;
    let base = PathBuf::from(root);
    let scopes_for_eval = paths.clone();
    let observations = tokio::task::spawn_blocking(move || {
        super::local::changed_audio_dir_observations(&base, paths, &extensions, previous)
    })
    .await
    .map_err(std::io::Error::other)??;

    let now = tokio::time::Instant::now();
    let now_unix_secs = chrono::Utc::now().timestamp();
    let decision = tracker.evaluate(&scopes_for_eval, observations, now, now_unix_secs);

    if !decision.ready_dirs.is_empty() {
        persist_dirty_paths(repo, id, &decision.ready_dirs).await?;
        queue
            .enqueue_scan_library_scoped(
                id,
                root,
                super::ScanMode::Incremental,
                Some(decision.ready_dirs),
            )
            .await?;
    }
    Ok(decision.recheck_dirs)
}

async fn persist_dirty_paths(
    scan_state_repo: &LibraryScanStateRepository,
    library_id: &str,
    paths: &[String],
) -> Result<()> {
    let generation = uuid::Uuid::new_v4().to_string();
    let states = paths
        .iter()
        .filter(|path| !path.trim().is_empty())
        .map(|path| {
            let mut state = LibraryScanState::new(library_id, path, "local_dirty", &generation);
            state.parent_path = PathBuf::from(path)
                .parent()
                .map(|parent| parent.to_string_lossy().to_string());
            state
        })
        .collect();
    scan_state_repo.upsert_many(states).await
}

#[cfg(test)]
mod tests {
    use super::*;

    fn obs(dir: &str, sig: &str, temp: bool, mtime: Option<i64>) -> DirChangeObservation {
        DirChangeObservation {
            dir: dir.to_string(),
            signature: sig.to_string(),
            has_temp_download: temp,
            newest_mtime_secs: mtime,
        }
    }

    #[test]
    fn waits_for_active_download_to_settle_before_dispatching() {
        let mut tracker = WatcherDecisionTracker::default();
        let scopes = vec![PathBuf::from("/lib")];
        let t0 = tokio::time::Instant::now();
        let now_unix = 1_800_000_000;

        // Brand-new write + .part file must not trigger a mid-download scan.
        let d1 = tracker.evaluate(
            &scopes,
            vec![obs("/lib/book-a", "sig-1", true, Some(now_unix - 1))],
            t0,
            now_unix,
        );
        assert!(d1.ready_dirs.is_empty());
        assert_eq!(d1.recheck_dirs, vec!["/lib/book-a"]);

        // File still growing (.part still present, signature changed).
        let d2 = tracker.evaluate(
            &scopes,
            vec![obs("/lib/book-a", "sig-2", true, Some(now_unix + 9))],
            t0 + Duration::from_secs(10),
            now_unix + 10,
        );
        assert!(d2.ready_dirs.is_empty());
        assert_eq!(d2.recheck_dirs, vec!["/lib/book-a"]);

        // Download finished (.part gone), signature updated once more -> hold one recheck.
        let d3 = tracker.evaluate(
            &scopes,
            vec![obs("/lib/book-a", "sig-3", false, Some(now_unix + 18))],
            t0 + Duration::from_secs(20),
            now_unix + 20,
        );
        assert!(d3.ready_dirs.is_empty());
        assert_eq!(d3.recheck_dirs, vec!["/lib/book-a"]);

        // Next check: unchanged signature, no .part, mtime > 6s old -> dispatches once!
        let d4 = tracker.evaluate(
            &scopes,
            vec![obs("/lib/book-a", "sig-3", false, Some(now_unix + 18))],
            t0 + Duration::from_secs(30),
            now_unix + 30,
        );
        assert_eq!(d4.ready_dirs, vec!["/lib/book-a"]);
        assert!(d4.recheck_dirs.is_empty());
    }

    #[test]
    fn suppresses_repeated_scans_for_unchanged_unresolved_directory() {
        let mut tracker = WatcherDecisionTracker::default();
        let scopes = vec![PathBuf::from("/lib")];
        let t0 = tokio::time::Instant::now();
        let now_unix = 1_800_000_000;

        // Idle change dispatches immediately.
        let d1 = tracker.evaluate(
            &scopes,
            vec![obs("/lib/corrupt", "sig-bad", false, Some(now_unix - 120))],
            t0,
            now_unix,
        );
        assert_eq!(d1.ready_dirs, vec!["/lib/corrupt"]);

        // 5 minutes later, same unresolved diff is suppressed during 15m backoff.
        let d2 = tracker.evaluate(
            &scopes,
            vec![obs("/lib/corrupt", "sig-bad", false, Some(now_unix - 120))],
            t0 + Duration::from_secs(5 * 60),
            now_unix + 5 * 60,
        );
        assert!(d2.ready_dirs.is_empty());
        assert!(d2.recheck_dirs.is_empty());

        // If the user repairs/replaces the file (new signature), backoff resets immediately!
        let d3 = tracker.evaluate(
            &scopes,
            vec![obs(
                "/lib/corrupt",
                "sig-fixed",
                false,
                Some(now_unix + 240),
            )],
            t0 + Duration::from_secs(5 * 60 + 30),
            now_unix + 5 * 60 + 30,
        );
        assert_eq!(d3.ready_dirs, vec!["/lib/corrupt"]);
    }
}
