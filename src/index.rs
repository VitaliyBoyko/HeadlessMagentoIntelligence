use std::{
    collections::BTreeSet,
    fs::{self, File, OpenOptions},
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex, RwLock,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant},
};

use anyhow::{Context, Result, ensure};
use notify::{Event, EventKind, RecursiveMode, Watcher};
use rusqlite::{Connection, OptionalExtension, params};
use serde::Serialize;
use sha2::{Digest, Sha256};

use crate::{
    discovery::{self, MAX_SOURCE_BYTES},
    exclusions::{PROTECTED, Policy, Scope, resolve_scope},
};

mod acl_menu;
mod dependencies;
mod di;
mod js_config;
mod layout;
mod observers;
mod php_symbols;
mod refresh;
mod ui_component;
mod ui_template;

use self::refresh::Refresh;

const SCHEMA_VERSION: i64 = 1;
pub(crate) const INITIAL_REFRESH_TIMEOUT: Duration = Duration::from_secs(30);

#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
pub struct ModuleMatch {
    pub kind: &'static str,
    pub key: String,
    pub path: String,
    pub line: Option<usize>,
    pub module: String,
    pub area: Option<String>,
    pub name: String,
    pub editable: bool,
    pub etc: String,
    pub view: Option<String>,
    pub preferred: bool,
}

#[derive(Default)]
struct WatchScope {
    exclusions: Scope,
    dependencies: BTreeSet<PathBuf>,
    missing_directories: BTreeSet<PathBuf>,
}

impl WatchScope {
    fn new(project: &Path, magento: &Path, policy: &Policy, vendor: &Path) -> Self {
        let mut scope = Self {
            exclusions: resolve_scope(project, magento, policy),
            ..Self::default()
        };
        scope.track(project, &magento.join("composer.json"), false);
        scope.track(project, &magento.join(discovery::MODULE_ORDER_PATH), false);
        for relative in PROTECTED {
            scope.track(project, &magento.join(relative), true);
        }
        scope.track(project, vendor, true);
        scope
    }

    fn track(&mut self, project: &Path, logical: &Path, directory: bool) {
        self.dependencies.insert(logical.to_owned());
        let target = discovery::prospective_target(project, logical, |path, _| {
            self.dependencies.insert(path.to_owned());
        });
        if let Some(target) = target {
            if directory && !target.is_dir() {
                self.missing_directories.insert(target.clone());
            }
            self.dependencies.insert(target);
        }
    }

    fn ignores(&self, magento: &Path, state_paths: &[PathBuf], event: &Event) -> bool {
        matches!(event.kind, EventKind::Access(_))
            || (!event.paths.is_empty()
                && event.paths.iter().all(|path| {
                    state_paths.iter().any(|base| path.starts_with(base))
                        || (self.exclusions.ignores_event(magento, path)
                            && !self
                                .dependencies
                                .iter()
                                .any(|dependency| dependency.starts_with(path))
                            && !self
                                .missing_directories
                                .iter()
                                .any(|directory| path.starts_with(directory)))
                }))
    }
}

pub struct Index {
    project: PathBuf,
    magento: PathBuf,
    connection: Connection,
    refresh: Arc<Mutex<Refresh>>,
    watcher: Option<notify::RecommendedWatcher>,
    watch_lost: Arc<AtomicBool>,
    watch_scope: Arc<RwLock<Arc<WatchScope>>>,
    next_poll: Instant,
    policy: Policy,
    initial_refresh_complete: bool,
    php_current: bool,
    _writer: File,
}

impl Index {
    pub fn open(project: &Path, magento: &Path, database: &Path) -> Result<Self> {
        let directory = database
            .parent()
            .context("Index database requires a parent directory")?;
        fs::create_dir_all(directory)?;
        let writer = acquire_lock(&database.with_extension("writer.lock"))?;
        Self::open_with_writer(project, magento, database, writer)
    }

    pub(crate) fn open_with_writer(
        project: &Path,
        magento: &Path,
        database: &Path,
        writer: File,
    ) -> Result<Self> {
        let project = project
            .canonicalize()
            .context("Canonicalize project directory")?;
        let magento = discovery::resolve_root(&project, magento)?;
        let directory = database
            .parent()
            .context("Index database requires a parent directory")?;
        fs::create_dir_all(directory)?;
        let directory = directory.canonicalize()?;
        let database = directory.join(
            database
                .file_name()
                .context("Index database needs a file name")?,
        );
        let mut state_paths = ["", "-wal", "-shm", "-journal"]
            .map(|suffix| {
                let mut path = database.as_os_str().to_os_string();
                path.push(suffix);
                PathBuf::from(path)
            })
            .to_vec();
        state_paths.push(Refresh::directory(&database));
        let refresh = Arc::new(Mutex::new(Refresh::open(&database)?));
        let changed = Arc::clone(&refresh);
        let watch_lost = Arc::new(AtomicBool::new(false));
        let lost = Arc::clone(&watch_lost);
        let watch_scope = Arc::new(RwLock::new(Arc::new(WatchScope::default())));
        let scope = Arc::clone(&watch_scope);
        let watched_root = magento.clone();
        let handler = move |event: notify::Result<Event>| {
            match event {
                Ok(event) if !event.need_rescan() => {
                    if scope
                        .read()
                        .is_ok_and(|scope| scope.ignores(&watched_root, &state_paths, &event))
                    {
                        return;
                    }
                }
                Ok(_) | Err(_) => lost.store(true, Ordering::Release),
            }
            // The watcher publishes pending state once per dirty period.
            // If publication fails, the next reconciliation retries it.
            if let Ok(mut state) = changed.lock() {
                let _ = state.invalidate();
            }
        };
        let watcher = notify::RecommendedWatcher::new(
            handler,
            notify::Config::default().with_follow_symlinks(false),
        )
        .and_then(|mut watcher| {
            watcher.watch(&project, RecursiveMode::Recursive)?;
            Ok(watcher)
        })
        .ok();

        let connection = Connection::open(database)?;
        connection.busy_timeout(Duration::from_secs(2))?;
        connection.execute_batch("PRAGMA journal_mode=WAL; PRAGMA foreign_keys=ON;")?;
        let version: i64 = connection.pragma_query_value(None, "user_version", |row| row.get(0))?;
        if version == 0 {
            connection.execute_batch(
                "BEGIN IMMEDIATE;
                 CREATE TABLE scope (project TEXT NOT NULL, magento TEXT NOT NULL);
                 CREATE TABLE source (
                     path TEXT PRIMARY KEY, root TEXT NOT NULL, etc TEXT NOT NULL, view TEXT,
                     editable INTEGER NOT NULL, fingerprint BLOB, status TEXT NOT NULL
                 );
                 CREATE TABLE module (
                     source TEXT NOT NULL REFERENCES source(path) ON DELETE CASCADE,
                     name TEXT NOT NULL, lookup_key TEXT NOT NULL, start_byte INTEGER NOT NULL,
                     end_byte INTEGER NOT NULL, PRIMARY KEY (source, name)
                 );
                 CREATE INDEX module_lookup ON module(lookup_key, name, source);
                 PRAGMA user_version=1;
                 COMMIT;",
            )?;
        }
        ensure!(
            version == 0 || version == SCHEMA_VERSION,
            "Incompatible Magento index schema."
        );
        let scope = (
            project.to_str().context("Project path is not UTF-8")?,
            magento.to_str().context("Magento root is not UTF-8")?,
        );
        let stored = connection
            .query_row("SELECT project, magento FROM scope", [], |row| {
                Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
            })
            .optional()?;
        if let Some((project, magento)) = stored {
            ensure!(
                (project.as_str(), magento.as_str()) == scope,
                "Index belongs to another Magento root."
            );
        } else {
            connection.execute(
                "INSERT INTO scope VALUES (?1, ?2)",
                params![scope.0, scope.1],
            )?;
        }
        connection.execute_batch(
            "CREATE TABLE IF NOT EXISTS index_state (
            id INTEGER PRIMARY KEY CHECK(id = 1), exclusion_policy TEXT NOT NULL
        );",
        )?;
        dependencies::create_tables(&connection)?;
        js_config::create_tables(&connection)?;
        acl_menu::create_tables(&connection)?;
        di::create_tables(&connection)?;
        layout::create_tables(&connection)?;
        ui_component::create_tables(&connection)?;
        ui_template::create_tables(&connection)?;
        observers::create_tables(&connection)?;
        php_symbols::create_tables(&connection)?;
        Ok(Self {
            project,
            magento,
            connection,
            refresh,
            watcher,
            watch_lost,
            watch_scope,
            next_poll: Instant::now(),
            policy: Policy::default(),
            initial_refresh_complete: false,
            php_current: false,
            _writer: writer,
        })
    }

    pub(crate) fn set_exclusion_policy(&mut self, policy: Policy) -> Result<()> {
        if self.policy != policy {
            self.policy = policy;
            self.refresh
                .lock()
                .expect("refresh state lock")
                .invalidate()?;
        }
        Ok(())
    }

    pub(crate) fn has_committed_scope(database: &Path, fingerprint: &str) -> Result<bool> {
        Refresh::has_committed_scope(database, fingerprint)
    }

    /// Reconcile within the given time. This also handles a lost watcher event or a restart.
    pub fn refresh(&mut self, timeout: Duration) -> Result<bool> {
        self.refresh
            .lock()
            .expect("refresh state lock")
            .invalidate()?;
        self.ensure_fresh(timeout)
    }

    pub(crate) fn ensure_fresh(&mut self, timeout: Duration) -> Result<bool> {
        self.ensure_current(timeout, false)
    }

    pub(crate) fn ensure_inspection_fresh(&mut self, php: bool) -> Result<bool> {
        if php && !self.php_current {
            self.refresh
                .lock()
                .expect("refresh state lock")
                .invalidate()?;
        }
        self.ensure_current(self.inspection_refresh_timeout(php), php)
    }

    fn inspection_refresh_timeout(&self, php: bool) -> Duration {
        if self.initial_refresh_complete {
            Duration::from_secs(if php { 20 } else { 5 })
        } else {
            INITIAL_REFRESH_TIMEOUT
        }
    }

    fn ensure_current(&mut self, timeout: Duration, php: bool) -> Result<bool> {
        let started = Instant::now();
        // A query can arrive before a rename notification is delivered.
        // Recheck the links used by the committed scope before serving it.
        let exclusion_links_changed = self
            .watch_scope
            .read()
            .expect("watch scope lock")
            .exclusions
            .exclusion_links_changed();
        if exclusion_links_changed
            || ((self.watcher.is_none() || self.watch_lost.load(Ordering::Acquire))
                && started >= self.next_poll)
        {
            self.refresh
                .lock()
                .expect("refresh state lock")
                .invalidate()?;
        }
        loop {
            let dirty = self.refresh.lock().expect("refresh state lock").start()?;
            if !dirty {
                self.initial_refresh_complete = true;
                return Ok(true);
            }
            match self.reconcile(started, timeout, php) {
                Ok(Some(fingerprint)) => {
                    self.php_current = php;
                    // Publish the resolved scope only after the SQLite transaction commits.
                    self.refresh
                        .lock()
                        .expect("refresh state lock")
                        .commit(&fingerprint)?;
                    self.next_poll = Instant::now() + Duration::from_millis(250);
                }
                result => {
                    self.refresh
                        .lock()
                        .expect("refresh state lock")
                        .invalidate()?;
                    return result.map(|_| false);
                }
            }
        }
    }

    fn reconcile(
        &mut self,
        started: Instant,
        timeout: Duration,
        php: bool,
    ) -> Result<Option<String>> {
        if started.elapsed() >= timeout {
            return Ok(None);
        }
        let manifest = discovery::composer_manifest(&self.project, &self.magento)?;
        let vendor = discovery::composer_vendor_dir(&self.magento, manifest.as_deref())?;
        let scope = Arc::new(WatchScope::new(
            &self.project,
            &self.magento,
            &self.policy,
            &vendor,
        ));
        // Use the same resolved policy for the watcher and this inventory.
        *self.watch_scope.write().expect("watch scope lock") = Arc::clone(&scope);
        let roots =
            discovery::module_roots(&self.project, &self.magento, &scope.exclusions, &vendor)?;
        let inventory =
            discovery::modules(&self.project, &self.magento, &scope.exclusions, &roots)?;
        let Some(views) = crate::view_sources::discover(
            &self.project,
            &self.magento,
            &scope.exclusions,
            &roots,
            &vendor,
            started,
            timeout,
        )?
        else {
            return Ok(None);
        };
        let tx = self.connection.transaction()?;
        let old_paths = {
            let mut statement = tx.prepare("SELECT path FROM source")?;
            statement
                .query_map([], |row| row.get::<_, String>(0))?
                .collect::<rusqlite::Result<Vec<_>>>()?
        };
        for path in old_paths {
            if !inventory.contains_key(&path) {
                tx.execute("DELETE FROM source WHERE path = ?1", [path])?;
            }
        }
        let mut dependencies =
            dependencies::Writer::new(&tx, &self.project, &self.magento, &scope.exclusions);
        for (path, source) in inventory {
            if started.elapsed() >= timeout {
                return Ok(None);
            }
            let bytes = discovery::read_limited(&source.file, MAX_SOURCE_BYTES);
            let fingerprint = bytes
                .as_ref()
                .ok()
                .map(|bytes| Sha256::digest(bytes).to_vec());
            let old = tx
                .query_row(
                    "SELECT fingerprint FROM source WHERE path = ?1",
                    [&path],
                    |row| row.get::<_, Option<Vec<u8>>>(0),
                )
                .optional()?;
            if old.as_ref() == Some(&fingerprint) && fingerprint.is_some() {
                tx.execute("UPDATE source SET root=?2, etc=?3, view=?4, editable=?5
                            WHERE path=?1 AND (root IS NOT ?2 OR etc IS NOT ?3 OR view IS NOT ?4 OR editable IS NOT ?5)",
                    params![path, source.root, source.etc, source.view, source.editable])?;
            } else {
                let (status, declarations) = match &bytes {
                    Ok(bytes) => match discovery::declarations(bytes) {
                        Ok(declarations) => ("ok", declarations),
                        Err(_) => ("malformed", Vec::new()),
                    },
                    Err(_) => ("unreadable", Vec::new()),
                };
                tx.execute("DELETE FROM source WHERE path = ?1", [&path])?;
                tx.execute(
                    "INSERT INTO source VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
                    params![
                        path,
                        &source.root,
                        source.etc,
                        source.view,
                        source.editable,
                        fingerprint,
                        status
                    ],
                )?;
                for (name, span) in declarations {
                    tx.execute(
                        "INSERT INTO module VALUES (?1, ?2, ?3, ?4, ?5)",
                        params![path, name, name.to_lowercase(), span.start, span.end],
                    )?;
                }
            }
            dependencies.update(&path, &source.root, &bytes)?;
        }
        if started.elapsed() >= timeout {
            return Ok(None);
        }
        dependencies.finish()?;
        let expired = || started.elapsed() >= timeout;
        if !js_config::reconcile(&tx, &views, expired)?
            || !layout::reconcile(&tx, views.layouts, expired)?
            || !ui_component::reconcile(&tx, views.components, expired)?
            || !ui_template::reconcile(&tx, views.templates, expired)?
        {
            return Ok(None);
        }
        if !di::reconcile(
            &tx,
            &self.project,
            &self.magento,
            &scope.exclusions,
            &roots,
            started,
            timeout,
        )? {
            return Ok(None);
        }
        if !observers::reconcile(
            &tx,
            &self.project,
            &self.magento,
            &scope.exclusions,
            &roots,
            started,
            timeout,
        )? {
            return Ok(None);
        }
        if !acl_menu::reconcile(
            &tx,
            &self.project,
            &self.magento,
            &scope.exclusions,
            &roots,
            started,
            timeout,
        )? {
            return Ok(None);
        }
        if php
            && !php_symbols::reconcile(
                &tx,
                &self.project,
                &self.magento,
                &scope.exclusions,
                &roots,
                expired,
            )?
        {
            return Ok(None);
        }
        let fingerprint = scope.exclusions.fingerprint(&self.policy)?;
        tx.execute(
            "INSERT INTO index_state (id, exclusion_policy) VALUES (1, ?1)
             ON CONFLICT(id) DO UPDATE SET exclusion_policy = excluded.exclusion_policy
             WHERE index_state.exclusion_policy != excluded.exclusion_policy",
            [&fingerprint],
        )?;
        tx.commit()?;
        Ok(Some(fingerprint))
    }

    pub(crate) fn module_dependencies(
        &self,
        request: &crate::dependencies::Request<'_>,
    ) -> Result<serde_json::Value> {
        dependencies::query(&self.connection, request)
    }

    pub(crate) fn method_plugins(
        &self,
        request: crate::plugins::Request<'_>,
        declaration_coverage: impl Fn(&crate::di::Source) -> bool,
    ) -> Result<crate::plugins::Resolution> {
        crate::plugins::resolve(
            request,
            |name| php_symbols::lookup(&self.connection, name),
            |subjects| di::plugin_declarations(&self.connection, subjects, request.area.is_some()),
            if request.area.is_some() {
                observers::module_order(&self.connection)?
            } else {
                None
            },
            || php_symbols::unreadable(&self.connection),
            declaration_coverage,
        )
    }

    pub(crate) fn event_observers(
        &self,
        event: &str,
        effective: bool,
    ) -> Result<crate::observers::Snapshot> {
        observers::query(&self.connection, event, effective)
    }

    pub(crate) fn di_config(
        &self,
        key: &str,
    ) -> Result<(Vec<crate::di::Record>, Vec<crate::di::Source>)> {
        di::query(&self.connection, key)
    }

    pub(crate) fn layout_entities(
        &self,
        key: &str,
    ) -> Result<(Vec<crate::layout::Record>, Vec<crate::view_sources::Source>)> {
        layout::query(&self.connection, key)
    }

    pub(crate) fn ui_components(
        &self,
        key: &str,
    ) -> Result<(
        Vec<crate::ui_component::Component>,
        Vec<crate::ui_component::IncompleteSource>,
    )> {
        ui_component::query(&self.connection, key)
    }

    pub(crate) fn js_config(
        &self,
        key: &str,
    ) -> Result<(
        Vec<crate::js_config::Record>,
        Vec<crate::js_config::Incomplete>,
    )> {
        js_config::query(&self.connection, key)
    }

    pub(crate) fn js_asset_paths(
        &self,
        asset: crate::js_config::Asset,
        alias: &str,
    ) -> Result<Vec<String>> {
        js_config::asset_paths(&self.connection, asset, alias)
    }

    pub(crate) fn ui_templates(
        &self,
        request: &crate::ui_template::Request<'_>,
    ) -> Result<crate::ui_template::Candidates> {
        ui_template::query(&self.connection, request)
    }

    pub(crate) fn acl_menu(
        &self,
        key: &str,
    ) -> Result<(Vec<crate::acl_menu::Record>, Vec<crate::acl_menu::Source>)> {
        acl_menu::query(&self.connection, key)
    }

    pub(crate) fn acl_tree(
        &self,
        record: &crate::acl_menu::Record,
    ) -> Result<Vec<crate::acl_menu::TreeNode>> {
        acl_menu::tree(&self.connection, record)
    }

    /// Read matching declarations from the current committed snapshot.
    pub fn query(&self, name: &str, path: Option<&str>) -> Result<Vec<ModuleMatch>> {
        let mut statement = self.connection.prepare_cached(
            "WITH candidates AS (
                 SELECT m.name, m.lookup_key, s.root, s.editable, s.etc, s.view,
                        row_number() OVER (PARTITION BY m.name ORDER BY s.editable DESC, s.root) = 1 AS preferred
                 FROM module m JOIN source s ON s.path = m.source
                 WHERE instr(m.lookup_key, ?1) > 0
             )
             SELECT name, root, editable, etc, view, preferred FROM candidates
             WHERE ?2 IS NULL OR root = ?2 OR instr(root, ?2 || '/') = 1
             ORDER BY CASE WHEN lookup_key = ?1 THEN 0 WHEN instr(lookup_key, ?1) = 1 THEN 1 ELSE 2 END,
                      lookup_key, name, preferred DESC, root"
        )?;
        let records = statement
            .query_map(params![name.trim().to_lowercase(), path], |row| {
                let name: String = row.get(0)?;
                Ok(ModuleMatch {
                    kind: "module",
                    key: name.clone(),
                    module: name.clone(),
                    name,
                    path: row.get(1)?,
                    editable: row.get(2)?,
                    etc: row.get(3)?,
                    view: row.get(4)?,
                    preferred: row.get(5)?,
                    line: None,
                    area: None,
                })
            })?
            .collect::<rusqlite::Result<_>>()?;
        Ok(records)
    }

    pub(crate) fn incomplete_sources(&self, path: Option<&str>) -> Result<Vec<String>> {
        let mut statement = self.connection.prepare_cached(
            "SELECT path FROM source WHERE status != 'ok'
             AND (?1 IS NULL OR root = ?1 OR instr(root, ?1 || '/') = 1)
             ORDER BY path",
        )?;
        Ok(statement
            .query_map([path], |row| row.get(0))?
            .collect::<rusqlite::Result<_>>()?)
    }

    pub(crate) fn root(&self) -> &Path {
        &self.magento
    }
}

pub(crate) fn acquire_lock(path: &Path) -> Result<File> {
    let file = OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(path)?;
    file.try_lock()
        .with_context(|| format!("Magento state is busy: {}", path.display()))?;
    Ok(file)
}

#[cfg(test)]
mod tests {
    use notify::event::{DataChange, ModifyKind, RenameMode};

    use super::*;

    #[test]
    fn watcher_ignores_excluded_output_but_observes_layout_and_scope_changes() {
        let project = tempfile::tempdir().unwrap();
        let root = project.path().canonicalize().unwrap();
        let log_dir = root.join("var/log");
        fs::create_dir_all(&log_dir).unwrap();
        let manifest = log_dir.join("composer-layout.json");
        let log = log_dir.join("system.log");
        let source = root.join("app/code/Acme/Module/etc/module.xml");
        let watcher = WatchScope {
            exclusions: Policy::default().scope(&root, &root, &[]),
            dependencies: BTreeSet::from([manifest.clone()]),
            ..WatchScope::default()
        };
        let update = |path| {
            Event::new(EventKind::Modify(ModifyKind::Data(DataChange::Content))).add_path(path)
        };
        assert!(watcher.ignores(&root, &[], &update(log.clone())));
        for path in [manifest, log_dir, source.clone()] {
            assert!(!watcher.ignores(&root, &[], &update(path)));
        }
        let rename = Event::new(EventKind::Modify(ModifyKind::Name(RenameMode::Both)))
            .add_path(log)
            .add_path(source);
        assert!(!watcher.ignores(&root, &[], &rename));
    }

    #[test]
    fn atomic_cache_renames_ignore_excluded_endpoints() {
        let project = tempfile::tempdir().unwrap();
        let root = project.path().canonicalize().unwrap();
        let cache = root.join("var/cache");
        fs::create_dir_all(&cache).unwrap();
        let watcher = WatchScope {
            exclusions: Policy::default().scope(&root, &root, &[]),
            ..WatchScope::default()
        };
        let temp = cache.join(".entry.tmp");
        let entry = cache.join("entry");
        let rename = |mode| Event::new(EventKind::Modify(ModifyKind::Name(mode)));
        assert!(
            watcher.ignores(
                &root,
                &[],
                &rename(RenameMode::Both)
                    .add_path(temp.clone())
                    .add_path(entry.clone())
            )
        );
        for (mode, path) in [
            (RenameMode::From, temp.clone()),
            (RenameMode::To, entry),
            (RenameMode::Any, temp.clone()),
        ] {
            assert!(watcher.ignores(&root, &[], &rename(mode).add_path(path)));
        }
        assert!(
            !watcher.ignores(
                &root,
                &[],
                &rename(RenameMode::Both)
                    .add_path(temp)
                    .add_path(root.join("app/code"))
            )
        );
        assert!(!watcher.ignores(&root, &[], &rename(RenameMode::Any).add_path(cache)));
    }

    #[test]
    fn passive_reader_sees_a_pending_source_refresh_for_the_same_scope() {
        let project = tempfile::tempdir().unwrap();
        let state = tempfile::tempdir().unwrap();
        let database = state.path().join("index.sqlite3");
        let mut writer = Index::open(project.path(), project.path(), &database).unwrap();
        let policy = Policy::default();
        let fingerprint = resolve_scope(writer.root(), writer.root(), &policy)
            .fingerprint(&policy)
            .unwrap();
        assert!(writer.refresh(Duration::from_secs(5)).unwrap());
        assert!(Index::has_committed_scope(&database, &fingerprint).unwrap());

        // Request reconciliation with a zero budget so the dirty state is
        // visible without waiting for platform-specific watcher delivery.
        assert!(!writer.refresh(Duration::ZERO).unwrap());
        assert!(!Index::has_committed_scope(&database, &fingerprint).unwrap());
        assert!(writer.refresh(Duration::from_secs(5)).unwrap());
        assert!(Index::has_committed_scope(&database, &fingerprint).unwrap());
    }

    #[test]
    fn inspection_keeps_the_setup_budget_until_the_session_has_a_snapshot() {
        let project = tempfile::tempdir().unwrap();
        let state = tempfile::tempdir().unwrap();
        let database = state.path().join("index.sqlite3");
        let open = || Index::open(project.path(), project.path(), &database).unwrap();
        let mut index = open();
        let setup_budget = Duration::from_secs(30);
        assert_eq!(index.inspection_refresh_timeout(false), setup_budget);
        assert_eq!(index.inspection_refresh_timeout(true), setup_budget);

        assert!(!index.refresh(Duration::ZERO).unwrap());
        assert_eq!(index.inspection_refresh_timeout(false), setup_budget);
        assert!(index.ensure_inspection_fresh(false).unwrap());
        assert_eq!(
            index.inspection_refresh_timeout(false),
            Duration::from_secs(5)
        );
        assert_eq!(
            index.inspection_refresh_timeout(true),
            Duration::from_secs(20)
        );
        assert!(!index.refresh(Duration::ZERO).unwrap());
        assert_eq!(
            index.inspection_refresh_timeout(false),
            Duration::from_secs(5)
        );

        drop(index);
        let mut reopened = open();
        assert_eq!(reopened.inspection_refresh_timeout(false), setup_budget);
        assert!(reopened.ensure_inspection_fresh(false).unwrap());
        assert_eq!(
            reopened.inspection_refresh_timeout(false),
            Duration::from_secs(5)
        );
    }

    #[cfg(unix)]
    #[test]
    fn watches_missing_targets_and_intermediate_aliases_inside_exclusions() {
        use std::os::unix::fs::symlink;

        let project = tempfile::tempdir().unwrap();
        let root = project.path().canonicalize().unwrap();
        let cache = root.join("var/cache");
        let files = cache.join("files");
        let modules = cache.join("modules");
        fs::create_dir_all(&cache).unwrap();
        let mut watcher = WatchScope {
            exclusions: Policy::default().scope(&root, &root, &[]),
            ..WatchScope::default()
        };
        // Build the filter from the old scope, then track the dangling links.
        // This exercises notification routing even when an exclusion covered
        // the output before its dependency was recognized.
        symlink("var/cache/alias/composer.json", root.join("composer.json")).unwrap();
        symlink("files", cache.join("alias")).unwrap();
        symlink("var/cache/modules/vendor", root.join("vendor")).unwrap();
        watcher.track(&root, &root.join("composer.json"), false);
        watcher.track(&root, &root.join("vendor"), true);

        let create =
            |path| Event::new(EventKind::Create(notify::event::CreateKind::Any)).add_path(path);
        assert!(watcher.ignores(&root, &[], &create(files.join("irrelevant"))));
        for path in [
            cache.join("alias"),
            files.join("composer.json"),
            modules.clone(),
            modules.join("vendor/acme/module/etc/module.xml"),
        ] {
            assert!(!watcher.ignores(&root, &[], &create(path)));
        }
        let scope = WatchScope::new(&root, &root, &Policy::default(), &root.join("vendor"));
        assert!(
            !scope
                .exclusions
                .ignores_event(&root, &modules.join("vendor/acme/module"))
        );
    }
    #[cfg(unix)]
    #[test]
    fn warm_lookup_detects_an_exclusion_retarget_before_the_next_poll() {
        use std::os::unix::fs::symlink;

        let fixture = tempfile::tempdir().unwrap();
        let state = tempfile::tempdir().unwrap();
        let root = fixture.path().canonicalize().unwrap();
        let project = crate::project::Project::open(&root, state.path()).unwrap();
        let mut settings = project.load().unwrap();
        settings.enabled = true;
        settings.additional_excluded_paths = vec!["var/cache/selected".into()];
        let policy = crate::exclusions::policy(&settings);
        fs::write(
            root.join("composer.json"),
            r#"{"config":{"vendor-dir":"components"}}"#,
        )
        .unwrap();
        for (directory, module) in [("one", "Acme_One"), ("two", "Acme_Two")] {
            let path = root.join("components/acme").join(directory).join("etc");
            fs::create_dir_all(&path).unwrap();
            fs::write(
                path.join("module.xml"),
                format!("<config><module name=\"{module}\"/></config>"),
            )
            .unwrap();
        }
        let cache = root.join("var/cache");
        fs::create_dir_all(&cache).unwrap();
        symlink("../../components/acme/one", cache.join("selected")).unwrap();

        let mut index = Index::open(&root, &root, &state.path().join("index.sqlite3")).unwrap();
        // Exercise the warm path deterministically without any event delivery or scheduled poll.
        index.watcher = None;
        index.set_exclusion_policy(policy).unwrap();
        let timeout = Duration::from_secs(5);
        assert!(index.ensure_fresh(timeout).unwrap());
        assert_eq!(index.query("Acme_", None).unwrap()[0].name, "Acme_Two");
        index.next_poll = Instant::now() + Duration::from_secs(60);

        symlink("../../components/acme/two", cache.join("next")).unwrap();
        fs::rename(cache.join("next"), cache.join("selected")).unwrap();
        assert!(index.ensure_fresh(timeout).unwrap());
        let matches = index.query("Acme_", None).unwrap();
        assert_eq!(matches.len(), 1);
        assert_eq!(matches[0].name, "Acme_One");
    }
}
