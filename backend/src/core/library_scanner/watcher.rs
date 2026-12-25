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
use std::path::PathBuf;
use std::sync::{
    Arc,
    atomic::{AtomicBool, Ordering},
};
use std::time::Duration;
use tokio::sync::{RwLock, mpsc};
use tracing::{info, warn};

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
            let mut root = PathBuf::new();
            let mut timer = tokio::time::interval(Duration::from_secs(15 * 60));
            timer.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
            let mut pending = HashSet::new();
            let mut first_event = None;
            let mut deadline = tokio::time::Instant::now();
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
                            deadline = (now + Duration::from_secs(10)).min(first + Duration::from_secs(60));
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
                        pending.clear();
                        first_event = None;
                        warn!(%id, %error, "Library unavailable, will retry on the next check");
                        continue;
                    }
                };
                if root != current {
                    root = current;
                    watcher = None;
                    pending.clear();
                }
                if watcher.is_none() {
                    watcher = register(&root, tx.clone(), overflow.clone());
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
                    deadline = now + Duration::from_secs(10);
                    continue;
                }
                let paths = pending.drain().collect();
                if let Err(error) =
                    reconcile(&id, &root.to_string_lossy(), paths, &repo, &plugins, &queue).await
                {
                    warn!(%error, %id, "Could not verify library changes, will retry on the next check");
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

fn register(
    path: &std::path::Path,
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

fn collect_event(
    pending: &mut HashSet<PathBuf>,
    root: &std::path::Path,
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
            for path in event.paths {
                if let Ok(relative) = path.strip_prefix(root) {
                    pending.insert(root.join(relative));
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
) -> Result<()> {
    let extensions = super::supported_extensions(plugins).await;
    let previous = repo.local_file_fingerprints(id).await?;
    let base = PathBuf::from(root);
    let changed = tokio::task::spawn_blocking(move || {
        super::local::changed_audio_dirs(&base, paths, &extensions, previous)
    })
    .await
    .map_err(std::io::Error::other)??;
    if !changed.is_empty() {
        persist_dirty_paths(repo, id, &changed).await?;
        queue
            .enqueue_scan_library_scoped(id, root, super::ScanMode::Incremental, Some(changed))
            .await?;
    }
    Ok(())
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
