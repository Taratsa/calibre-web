//! A small in-process job queue: the Rust counterpart of `cps/services/worker.py`.
//!
//! It keeps Flask's semantics because the `/tasks` page, the cancel button and every task's own code depend on them:
//! one worker runs tasks one at a time in the order they were added; a task has a status (`Waiting` 0, `Fail` 1, `Started` 2,
//! `Success` 3, `Ended` 4, `Cancelled` 5), a progress fraction, a message and an error; a `hidden` task is listed while it
//! waits and runs and then forgotten; visible finished tasks are kept in SQLite across restarts.
//! Cancelling a waiting task marks it `Cancelled`; cancelling a running cancellable task marks it
//! `Ended` at once and raises the flag the task polls with [`Ctx::cancelled`].
//!
//! Tasks run on `spawn_blocking`. A restart does not resume jobs.
//!
//! History is written by one thread of its own, in the order the snapshots were taken, so a slow or locked `app.db`
//! never stalls a runtime worker. [`Queue::flush`] waits for it; the server calls that before it exits.
//!
//! One task at a time is the default. An administrator may raise the number of workers (`Queue::set_workers`, stored in
//! app.db): a task then starts beside the running ones only when it says it is [`Job::parallel_safe`] and so are all
//! running tasks, and never beside another task of the same kind. Any other task still runs alone. Start order stays
//! first come, first served: a task that has to wait for room holds the ones behind it.

use chrono::{DateTime, Utc};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use tokio::sync::{Notify, mpsc};

/// The most tasks the administrator may allow at once.
pub const MAX_WORKERS: usize = 3;

use rusqlite::{Connection, params};

/// Flask's `STAT_*` numbers, which `plain_tasks_rows.html` and the cancel rule read.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Stat {
    Waiting = 0,
    Fail = 1,
    Started = 2,
    Success = 3,
    Ended = 4,
    Cancelled = 5,
}

impl Stat {
    /// `CalibreTask.dead`: nothing more will happen to this task.
    pub fn dead(self) -> bool {
        matches!(
            self,
            Stat::Fail | Stat::Success | Stat::Ended | Stat::Cancelled
        )
    }
}

/// What a task is. Implementations do the work in [`Job::run`] and report through the [`Ctx`].
pub trait Job: Send + 'static {
    /// The human-readable kind ("Cover Thumbnails"); the page prefixes the message with it.
    fn name(&self) -> String;
    /// Does `run` poll [`Ctx::cancelled`] and stop? Only such a task shows a cancel button.
    fn cancellable(&self) -> bool {
        false
    }
    /// Does this task support checkpoint-and-resume pause? Paused tasks must return from `run` promptly.
    fn pausable(&self) -> bool {
        false
    }
    /// May this task run beside other tasks when more than one worker is allowed? True only for work that touches
    /// no state another task of a different kind writes (the OCR cache, the analysis stores, ...). Default: no.
    fn parallel_safe(&self) -> bool {
        false
    }
    /// The work. `Err` becomes the task's error text and the `Fail` status.
    fn run(self: Box<Self>, ctx: &Ctx) -> Result<(), String>;
    /// The queue calls this one. A [`Job::pausable`] job may answer [`JobResult::Paused`] with itself once it has
    /// checkpointed; every other job just runs.
    fn run_resumable(self: Box<Self>, ctx: &Ctx) -> JobResult {
        JobResult::Completed(self.run(ctx))
    }
}

/// The result of one cooperative job run. A paused job is returned to the queue with its state intact.
pub enum JobResult {
    Completed(Result<(), String>),
    Paused(Box<dyn Job>),
}

/// The task's view of its own record.
pub struct Ctx {
    shared: Arc<Shared>,
    num: u64,
    cancel: Arc<AtomicBool>,
    pause: Arc<AtomicBool>,
}

impl Ctx {
    /// Progress in `[0, 1]`; anything outside is clamped (Flask raises).
    pub fn progress(&self, fraction: f64) {
        let fraction = fraction.clamp(0.0, 1.0);
        self.shared
            .with(self.num, |record| record.progress = fraction);
    }

    pub fn message(&self, text: impl Into<String>) {
        let text = text.into();
        self.shared.with(self.num, |record| record.message = text);
    }

    /// True once a cancel arrived; a cancellable task returns promptly when it sees this.
    pub fn cancelled(&self) -> bool {
        self.cancel.load(Ordering::SeqCst)
    }

    /// True once an administrator has requested a cooperative pause.
    pub fn pause_requested(&self) -> bool {
        self.pause.load(Ordering::SeqCst)
    }

    /// `task.self_cleanup = True`: a run that found nothing to do should not clutter the list.
    pub fn forget_when_done(&self) {
        self.shared.with(self.num, |record| record.hidden = true);
        self.shared.persist(self.num);
    }
}

/// One row of the task list, copied out so no lock is held while rendering.
#[derive(Debug, Clone)]
pub struct TaskView {
    pub num: u64,
    pub user: String,
    pub name: String,
    pub message: String,
    pub stat: Stat,
    pub progress: f64,
    pub error: Option<String>,
    pub added: DateTime<Utc>,
    pub started: Option<DateTime<Utc>>,
    pub ended: Option<DateTime<Utc>>,
    pub hidden: bool,
    pub cancellable: bool,
    pub pausable: bool,
    pub paused: bool,
    pub pause_requested: bool,
    pub scheduled: bool,
}

struct Record {
    view: TaskView,
    cancel: Arc<AtomicBool>,
    pause: Arc<AtomicBool>,
}

impl std::ops::Deref for Record {
    type Target = TaskView;
    fn deref(&self) -> &TaskView {
        &self.view
    }
}

impl std::ops::DerefMut for Record {
    fn deref_mut(&mut self) -> &mut TaskView {
        &mut self.view
    }
}

struct Shared {
    records: Mutex<Vec<Record>>,
    next: AtomicU64,
    database: Option<PathBuf>,
    /// The history writer thread; `None` without a database. It ends once this is dropped and the backlog is written.
    history: Option<std::sync::mpsc::Sender<HistoryWrite>>,
    /// How many tasks may run at once (1 = strictly one at a time).
    workers: AtomicUsize,
    running: Mutex<Running>,
    /// Wakes the dispatcher when room appears: a task ended, the limit rose, a waiting task was cancelled or paused.
    wake: Notify,
}

/// The tasks the dispatcher has started and not yet seen end.
#[derive(Default)]
struct Running {
    names: Vec<String>,
    /// A task that is not parallel-safe is running; it is always alone.
    exclusive: bool,
}

/// A writer can hold `app.db` for seconds (a duplicate scan chunk, a bulk write) and SQLite's default 5 s wait gave up:
/// the old code then switched history off for the rest of the process, so later tasks vanished after a restart.
const PERSIST_ATTEMPTS: u32 = 3;
const PERSIST_BUSY_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(30);

fn open_history(path: &Path) -> rusqlite::Result<Connection> {
    let db = Connection::open(path)?;
    db.busy_timeout(PERSIST_BUSY_TIMEOUT)?;
    Ok(db)
}

enum HistoryWrite {
    /// The next task ID to hand out after a restart.
    Reserve(u64),
    View(TaskView),
    /// Answered once everything sent before it has been written (or given up on).
    Flush(std::sync::mpsc::SyncSender<()>),
}

fn write_history(path: &Path, writes: std::sync::mpsc::Receiver<HistoryWrite>) {
    for write in writes {
        match write {
            HistoryWrite::Reserve(next) => {
                // Only a hint: start-up takes max(next_id, max(id) + 1), so a missed write cannot reuse an ID.
                let result = open_history(path).and_then(|db| {
                    db.execute(
                        "UPDATE task_history_sequence SET next_id = max(next_id, ?1) WHERE id = 1",
                        [next as i64],
                    )
                });
                if let Err(error) = result {
                    tracing::error!(%error, "could not reserve task ID");
                }
            }
            HistoryWrite::View(view) => save_snapshot(path, &view),
            HistoryWrite::Flush(done) => {
                let _ = done.send(());
            }
        }
    }
}

/// Store one snapshot. A failed write is retried and never disables later ones: every write is a full-row upsert, so
/// the next snapshot of this task repairs a miss.
fn save_snapshot(path: &Path, view: &TaskView) {
    let mut result = Ok(());
    for attempt in 0..PERSIST_ATTEMPTS {
        if attempt > 0 {
            std::thread::sleep(std::time::Duration::from_millis(500));
        }
        result = if view.hidden {
            open_history(path).and_then(|db| {
                db.execute("DELETE FROM task_history WHERE id = ?1", [view.num as i64])
                    .map(|_| ())
            })
        } else {
            save_view(path, view)
        };
        if result.is_ok() {
            break;
        }
    }
    match result {
        Err(error) => {
            tracing::error!(%error, task = view.num, name = %view.name, "could not persist task history");
        }
        Ok(()) if view.hidden && view.stat.dead() => {
            tracing::info!(task = view.num, name = %view.name, "hidden task finished; no history row kept");
        }
        Ok(()) => {}
    }
}

impl Shared {
    fn with<T>(&self, num: u64, change: impl FnOnce(&mut Record) -> T) -> Option<T> {
        let mut records = self.records.lock().expect("task list lock");
        records
            .iter_mut()
            .find(|record| record.num == num)
            .map(change)
    }

    /// Drop hidden tasks once they are done; visible history has no automatic retention limit.
    fn clean(&self) {
        self.records
            .lock()
            .expect("task list lock")
            .retain(|record| !(record.hidden && record.stat.dead()));
    }

    /// Queue a snapshot of the task for the history writer; never blocks on SQLite.
    fn persist(&self, num: u64) {
        let Some(history) = &self.history else { return };
        // Snapshot and send under the task-list lock, so a later cancellation/completion cannot be overwritten
        // by an older snapshot.
        self.with(num, |record| {
            let _ = history.send(HistoryWrite::View(record.view.clone()));
        });
    }

    /// Take a slot for a task of this kind if the rules allow it now.
    fn try_begin(&self, safe: bool, name: &str) -> bool {
        let mut running = self.running.lock().expect("running lock");
        let allowed = if running.names.is_empty() {
            true
        } else {
            let limit = self.workers.load(Ordering::SeqCst).max(1);
            safe && !running.exclusive
                && running.names.len() < limit
                && !running.names.iter().any(|running| running == name)
        };
        if allowed {
            running.names.push(name.to_owned());
            running.exclusive = !safe;
        }
        allowed
    }

    fn end(&self, name: &str) {
        let mut running = self.running.lock().expect("running lock");
        if let Some(at) = running.names.iter().position(|running| running == name) {
            running.names.swap_remove(at);
        }
        if running.names.is_empty() {
            running.exclusive = false;
        }
        drop(running);
        self.wake.notify_one();
    }

    fn allocate(&self) -> u64 {
        let num = self.next.fetch_add(1, Ordering::SeqCst);
        if let Some(history) = &self.history {
            let _ = history.send(HistoryWrite::Reserve(num + 1));
        }
        num
    }
}

fn init_history(path: &Path) -> rusqlite::Result<(Vec<Record>, u64)> {
    let db = Connection::open(path)?;
    db.execute_batch("CREATE TABLE IF NOT EXISTS job_queue_settings (id INTEGER PRIMARY KEY CHECK (id = 1), workers INTEGER NOT NULL);
        CREATE TABLE IF NOT EXISTS task_history (id INTEGER PRIMARY KEY, user TEXT NOT NULL, name TEXT NOT NULL, message TEXT NOT NULL, status INTEGER NOT NULL, progress REAL NOT NULL, error TEXT, added TEXT NOT NULL, started TEXT, ended TEXT, scheduled INTEGER NOT NULL);
        CREATE TABLE IF NOT EXISTS task_history_sequence (id INTEGER PRIMARY KEY CHECK (id = 1), next_id INTEGER NOT NULL);
        INSERT OR IGNORE INTO task_history_sequence (id, next_id) VALUES (1, 1);")?;
    db.execute("UPDATE task_history SET status = 1, error = 'Interrupted by backend restart', ended = ?1 WHERE status IN (0, 2)", [Utc::now().to_rfc3339()])?;
    let next: i64 = db.query_row("SELECT max(next_id, coalesce((SELECT max(id) + 1 FROM task_history), 1)) FROM task_history_sequence WHERE id = 1", [], |row| row.get(0))?;
    let mut statement = db.prepare("SELECT id, user, name, message, status, progress, error, added, started, ended, scheduled FROM task_history ORDER BY id")?;
    let records = statement
        .query_map([], |row| {
            let date = |index| -> rusqlite::Result<Option<DateTime<Utc>>> {
                let value: Option<String> = row.get(index)?;
                value
                    .map(|value| {
                        DateTime::parse_from_rfc3339(&value)
                            .map(|date| date.with_timezone(&Utc))
                            .map_err(|error| {
                                rusqlite::Error::FromSqlConversionFailure(
                                    index,
                                    rusqlite::types::Type::Text,
                                    Box::new(error),
                                )
                            })
                    })
                    .transpose()
            };
            let status: i64 = row.get(4)?;
            let stat = match status {
                1 => Stat::Fail,
                3 => Stat::Success,
                4 => Stat::Ended,
                5 => Stat::Cancelled,
                _ => return Err(rusqlite::Error::IntegralValueOutOfRange(4, status)),
            };
            Ok(Record {
                view: TaskView {
                    num: row.get::<_, i64>(0)? as u64,
                    user: row.get(1)?,
                    name: row.get(2)?,
                    message: row.get(3)?,
                    stat,
                    progress: row.get(5)?,
                    error: row.get(6)?,
                    added: date(7)?.ok_or(rusqlite::Error::InvalidQuery)?,
                    started: date(8)?,
                    ended: date(9)?,
                    hidden: false,
                    cancellable: false,
                    pausable: false,
                    paused: false,
                    pause_requested: false,
                    scheduled: row.get(10)?,
                },
                cancel: Arc::new(AtomicBool::new(false)),
                pause: Arc::new(AtomicBool::new(false)),
            })
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    Ok((records, next as u64))
}

fn read_workers(path: &Path) -> Option<usize> {
    let db = Connection::open(path).ok()?;
    let workers: i64 = db
        .query_row(
            "SELECT workers FROM job_queue_settings WHERE id = 1",
            [],
            |row| row.get(0),
        )
        .ok()?;
    Some((workers.max(1) as usize).min(MAX_WORKERS))
}

fn save_workers(path: &Path, workers: usize) -> rusqlite::Result<()> {
    let db = open_history(path)?;
    db.execute(
        "INSERT INTO job_queue_settings (id, workers) VALUES (1, ?1) ON CONFLICT(id) DO UPDATE SET workers = excluded.workers",
        [workers as i64],
    )?;
    Ok(())
}

fn save_view(path: &Path, view: &TaskView) -> rusqlite::Result<()> {
    let db = open_history(path)?;
    db.execute("INSERT INTO task_history (id, user, name, message, status, progress, error, added, started, ended, scheduled) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11) ON CONFLICT(id) DO UPDATE SET user=excluded.user, name=excluded.name, message=excluded.message, status=excluded.status, progress=excluded.progress, error=excluded.error, added=excluded.added, started=excluded.started, ended=excluded.ended, scheduled=excluded.scheduled", params![view.num as i64, view.user, view.name, view.message, view.stat as i64, view.progress, view.error, view.added.to_rfc3339(), view.started.map(|v| v.to_rfc3339()), view.ended.map(|v| v.to_rfc3339()), view.scheduled])?;
    Ok(())
}

struct Entry {
    num: u64,
    job: Box<dyn Job>,
    cancel: Arc<AtomicBool>,
    pause: Arc<AtomicBool>,
}

enum Command {
    Run(Entry),
    Resume(u64),
}

/// The queue handle: clone it into whatever enqueues work.
#[derive(Clone)]
pub struct Queue {
    shared: Arc<Shared>,
    sender: mpsc::UnboundedSender<Command>,
}

impl Queue {
    /// Start the worker on the current Tokio runtime.
    pub fn start() -> Self {
        Self::start_inner(None)
    }

    /// Start a queue whose completed visible tasks are stored in the application database.
    pub fn start_persistent(path: PathBuf) -> Self {
        Self::start_inner(Some(path))
    }

    fn start_inner(database: Option<PathBuf>) -> Self {
        let (database, records, next) = match database {
            Some(path) => match init_history(&path) {
                Ok((records, next)) => (Some(path), records, next),
                Err(error) => {
                    tracing::error!(%error, "could not load task history; persistence disabled for this queue");
                    (None, Vec::new(), 1)
                }
            },
            None => (None, Vec::new(), 1),
        };
        let workers = database.as_deref().and_then(read_workers).unwrap_or(1);
        let history = database.clone().map(|path| {
            let (sender, writes) = std::sync::mpsc::channel();
            std::thread::Builder::new()
                .name("task-history".to_owned())
                .spawn(move || write_history(&path, writes))
                .expect("task history thread");
            sender
        });
        let shared = Arc::new(Shared {
            records: Mutex::new(records),
            next: AtomicU64::new(next),
            database,
            history,
            workers: AtomicUsize::new(workers),
            running: Mutex::new(Running::default()),
            wake: Notify::new(),
        });
        let (sender, receiver) = mpsc::unbounded_channel();
        tokio::spawn(worker(shared.clone(), receiver, sender.downgrade()));
        Self { shared, sender }
    }

    /// Block until every history write queued so far is done. Not for runtime worker threads.
    pub fn flush(&self) {
        let Some(history) = &self.shared.history else {
            return;
        };
        let (done, written) = std::sync::mpsc::sync_channel(1);
        if history.send(HistoryWrite::Flush(done)).is_ok() {
            let _ = written.recv();
        }
    }

    /// How many tasks may run at once.
    pub fn workers(&self) -> usize {
        self.shared.workers.load(Ordering::SeqCst).max(1)
    }

    /// Allow `count` tasks at once (clamped to `1..=MAX_WORKERS`) and remember it across restarts. Returns the value
    /// in force. Lowering it never stops a running task; it only holds back the next start.
    pub fn set_workers(&self, count: usize) -> Result<usize, String> {
        let count = count.clamp(1, MAX_WORKERS);
        if let Some(path) = &self.shared.database {
            save_workers(path, count).map_err(|error| error.to_string())?;
        }
        self.shared.workers.store(count, Ordering::SeqCst);
        self.shared.wake.notify_one();
        Ok(count)
    }

    /// `WorkerThread.add`. `user` is `None` for system tasks, who are listed as "System".
    pub fn add(&self, user: Option<&str>, job: impl Job, hidden: bool) -> u64 {
        self.add_boxed(user, Box::new(job), hidden, false)
    }

    /// The scheduler's variant: `scheduled` marks a task the end of the window may cancel (`end_scheduled_tasks`).
    pub fn add_scheduled(&self, job: impl Job, hidden: bool) -> u64 {
        self.add_boxed(None, Box::new(job), hidden, true)
    }

    fn add_boxed(
        &self,
        user: Option<&str>,
        job: Box<dyn Job>,
        hidden: bool,
        scheduled: bool,
    ) -> u64 {
        let num = self.shared.allocate();
        let cancel = Arc::new(AtomicBool::new(false));
        let pause = Arc::new(AtomicBool::new(false));
        let view = TaskView {
            num,
            user: user.unwrap_or("System").to_owned(),
            name: job.name(),
            message: String::new(),
            stat: Stat::Waiting,
            progress: 0.0,
            error: None,
            added: Utc::now(),
            started: None,
            ended: None,
            hidden,
            cancellable: job.cancellable(),
            pausable: job.pausable(),
            paused: false,
            pause_requested: false,
            scheduled,
        };
        self.shared
            .records
            .lock()
            .expect("task list lock")
            .push(Record {
                view,
                cancel: cancel.clone(),
                pause: pause.clone(),
            });
        self.shared.persist(num);
        // The worker owns the receiver for the life of the process; a send only fails during shutdown.
        let _ = self.sender.send(Command::Run(Entry {
            num,
            job,
            cancel,
            pause,
        }));
        num
    }

    /// A task that is NOT run by the worker: it waits on something else (another process) and a small follower
    /// reports into it. It is listed as started at once and ends through [`Tracker::finish`]. Because it never occupies
    /// the single worker, a long wait cannot hold OCR, analysis or thumbnails back.
    pub fn track(&self, user: Option<&str>, name: &str) -> Tracker {
        let num = self.shared.allocate();
        let now = Utc::now();
        let view = TaskView {
            num,
            user: user.unwrap_or("System").to_owned(),
            name: name.to_owned(),
            message: String::new(),
            stat: Stat::Started,
            progress: 0.0,
            error: None,
            added: now,
            started: Some(now),
            ended: None,
            hidden: false,
            cancellable: false,
            pausable: false,
            paused: false,
            pause_requested: false,
            scheduled: false,
        };
        self.shared
            .records
            .lock()
            .expect("task list lock")
            .push(Record {
                view,
                cancel: Arc::new(AtomicBool::new(false)),
                pause: Arc::new(AtomicBool::new(false)),
            });
        self.shared.persist(num);
        Tracker {
            shared: self.shared.clone(),
            num,
        }
    }

    /// Name and progress (`0..=1`) of the tasks running now.
    pub fn running(&self) -> Vec<(String, f64)> {
        let records = self.shared.records.lock().expect("task list lock");
        records
            .iter()
            .filter(|record| record.view.stat == Stat::Started)
            .map(|record| (record.view.name.clone(), record.view.progress))
            .collect()
    }

    /// Every listed task, oldest first (`WorkerThread.tasks`).
    pub fn tasks(&self) -> Vec<TaskView> {
        let records = self.shared.records.lock().expect("task list lock");
        let mut views: Vec<TaskView> = records.iter().map(|record| record.view.clone()).collect();
        views.sort_by_key(|view| view.num);
        views
    }

    /// `WorkerThread.end_task`: true when the task exists, is cancellable and was not already finished.
    pub fn cancel(&self, num: u64) -> bool {
        let was_paused = {
            let mut records = self.shared.records.lock().expect("task list lock");
            let Some(record) = records.iter_mut().find(|record| record.num == num) else {
                return false;
            };
            if !record.cancellable || record.stat.dead() {
                return false;
            }
            record.cancel.store(true, Ordering::SeqCst);
            self.shared.wake.notify_one();
            record.stat = if record.stat == Stat::Waiting {
                Stat::Cancelled
            } else {
                Stat::Ended
            };
            record.ended = Some(Utc::now());
            record.pause_requested = false;
            std::mem::take(&mut record.paused)
        };
        self.shared.persist(num);
        if was_paused {
            // The worker still holds the parked job; this lets it go (the dead task is skipped when it comes up).
            let _ = self.sender.send(Command::Resume(num));
        }
        true
    }

    /// Ask a pausable task to stop at its next checkpoint. The task is only `paused` once its job has handed itself back.
    pub fn pause(&self, num: u64) -> bool {
        let mut records = self.shared.records.lock().expect("task list lock");
        let Some(record) = records.iter_mut().find(|record| record.num == num) else {
            return false;
        };
        if !record.pausable || record.stat.dead() || record.paused || record.pause_requested {
            return false;
        }
        record.pause.store(true, Ordering::SeqCst);
        record.pause_requested = true;
        self.shared.wake.notify_one();
        true
    }

    /// Put a paused task back at the end of the queue; its job continues from its checkpoint.
    pub fn resume(&self, num: u64) -> bool {
        {
            let mut records = self.shared.records.lock().expect("task list lock");
            let Some(record) = records.iter_mut().find(|record| record.num == num) else {
                return false;
            };
            if !record.paused || record.stat.dead() {
                return false;
            }
            record.pause.store(false, Ordering::SeqCst);
            record.paused = false;
            record.pause_requested = false;
            record.stat = Stat::Waiting;
        }
        let _ = self.sender.send(Command::Resume(num));
        true
    }

    /// `schedule.end_scheduled_tasks`: cancel every scheduled, cancellable task still waiting or running.
    pub fn cancel_scheduled(&self) -> usize {
        let numbers: Vec<u64> = self
            .tasks()
            .iter()
            .filter(|view| view.scheduled && view.cancellable && !view.stat.dead())
            .map(|view| view.num)
            .collect();
        numbers.into_iter().filter(|num| self.cancel(*num)).count()
    }
}

/// The handle of a task made by [`Queue::track`].
pub struct Tracker {
    shared: Arc<Shared>,
    num: u64,
}

impl Tracker {
    pub fn message(&self, text: impl Into<String>) {
        let text = text.into();
        self.shared.with(self.num, |record| record.message = text);
    }

    pub fn progress(&self, fraction: f64) {
        let fraction = fraction.clamp(0.0, 1.0);
        self.shared
            .with(self.num, |record| record.progress = fraction);
    }

    /// End the task: `Ok` is a success, `Err` the failure text the page shows.
    pub fn finish(self, result: Result<(), String>) {
        self.shared.with(self.num, |record| {
            record.ended = Some(Utc::now());
            record.progress = 1.0;
            match result {
                Ok(()) => record.stat = Stat::Success,
                Err(error) => {
                    record.stat = Stat::Fail;
                    record.error = Some(error);
                }
            }
        });
        self.shared.persist(self.num);
        self.shared.clean();
    }
}

enum Start {
    Go,
    Park,
    Skip,
}

type Parked = Arc<Mutex<HashMap<u64, Entry>>>;

/// The dispatcher: takes entries in order, waits until the rules let one start, and runs it on its own task so the
/// next entry can be considered while it runs.
async fn worker(
    shared: Arc<Shared>,
    mut receiver: mpsc::UnboundedReceiver<Command>,
    requeue: mpsc::WeakUnboundedSender<Command>,
) {
    // Paused jobs wait here, not in a worker: the queue keeps running other tasks meanwhile.
    let parked: Parked = Arc::new(Mutex::new(HashMap::new()));
    while let Some(command) = receiver.recv().await {
        let entry = match command {
            Command::Run(entry) => entry,
            Command::Resume(num) => {
                // A resumed task goes to the back of the queue; a cancelled one is skipped when it comes up.
                let entry = parked.lock().expect("parked lock").remove(&num);
                if let Some(entry) = entry
                    && let Some(sender) = requeue.upgrade()
                {
                    let _ = sender.send(Command::Run(entry));
                }
                continue;
            }
        };
        let (safe, name) = (entry.job.parallel_safe(), entry.job.name());
        let num = entry.num;
        // Decide what to do with the entry; a task that must wait for room stays `Waiting` meanwhile.
        let go = loop {
            // `Park` is decided here but done after the loop, where `entry` may be moved.
            // Cancelled while it waited: it never starts. Paused while it waited: it is parked without running.
            let state = shared
                .with(num, |record| {
                    if record.stat != Stat::Waiting {
                        Start::Skip
                    } else if record.pause.load(Ordering::SeqCst) {
                        record.pause.store(false, Ordering::SeqCst);
                        record.paused = true;
                        record.pause_requested = false;
                        Start::Park
                    } else {
                        Start::Go
                    }
                })
                .unwrap_or(Start::Skip);
            match state {
                Start::Go => {
                    if shared.try_begin(safe, &name) {
                        let marked = shared
                            .with(num, |record| {
                                if record.stat != Stat::Waiting {
                                    return false;
                                }
                                record.stat = Stat::Started;
                                if record.started.is_none() {
                                    record.started = Some(Utc::now());
                                }
                                true
                            })
                            .unwrap_or(false);
                        if marked {
                            break Start::Go;
                        }
                        // Cancelled between the check and the start: give the slot back.
                        shared.end(&name);
                        break Start::Skip;
                    }
                    shared.wake.notified().await;
                }
                Start::Park => {
                    break Start::Park;
                }
                Start::Skip => {
                    shared.clean();
                    break Start::Skip;
                }
            }
        };
        match go {
            Start::Go => {}
            Start::Park => {
                parked.lock().expect("parked lock").insert(num, entry);
                continue;
            }
            Start::Skip => continue,
        }
        let Entry {
            num,
            job,
            cancel,
            pause,
        } = entry;
        shared.persist(num);
        let ctx = Ctx {
            shared: shared.clone(),
            num,
            cancel: cancel.clone(),
            pause: pause.clone(),
        };
        let (shared, parked) = (shared.clone(), parked.clone());
        tokio::spawn(async move {
            let outcome = tokio::task::spawn_blocking(move || job.run_resumable(&ctx)).await;
            finish(&shared, &parked, num, cancel, pause, outcome);
            shared.end(&name);
        });
    }
}

/// Record how a task ended (or park it, when it paused) and persist the result.
fn finish(
    shared: &Arc<Shared>,
    parked: &Parked,
    num: u64,
    cancel: Arc<AtomicBool>,
    pause: Arc<AtomicBool>,
    outcome: Result<JobResult, tokio::task::JoinError>,
) {
    let result = match outcome {
        Ok(JobResult::Completed(result)) => result,
        Ok(JobResult::Paused(job)) => {
            // A cancel that arrived while the job was checkpointing wins: the job is dropped, not parked.
            let park = shared
                .with(num, |record| {
                    if record.stat == Stat::Started && !record.cancel.load(Ordering::SeqCst) {
                        record.pause.store(false, Ordering::SeqCst);
                        record.paused = true;
                        record.pause_requested = false;
                        true
                    } else {
                        false
                    }
                })
                .unwrap_or(false);
            if park {
                parked.lock().expect("parked lock").insert(
                    num,
                    Entry {
                        num,
                        job,
                        cancel,
                        pause,
                    },
                );
            }
            shared.clean();
            return;
        }
        Err(join) => Err(if join.is_panic() {
            "the task panicked".to_owned()
        } else {
            join.to_string()
        }),
    };
    shared.with(num, |record| {
        record.ended = Some(Utc::now());
        record.pause_requested = false;
        record.paused = false;
        // A cancel already moved a running task to `Ended`; the result of the work does not undo that.
        if record.stat == Stat::Started {
            match &result {
                Ok(()) => {
                    record.stat = Stat::Success;
                    record.progress = 1.0;
                }
                Err(error) => {
                    record.stat = Stat::Fail;
                    record.progress = 1.0;
                    record.error = Some(error.clone());
                }
            }
        }
    });
    shared.persist(num);
    shared.clean();
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::AtomicUsize;
    use std::time::Duration;

    struct Steps {
        name: &'static str,
        order: Arc<Mutex<Vec<&'static str>>>,
        outcome: Result<(), String>,
        hide: bool,
    }

    impl Job for Steps {
        fn name(&self) -> String {
            self.name.to_owned()
        }
        fn run(self: Box<Self>, ctx: &Ctx) -> Result<(), String> {
            self.order.lock().unwrap().push(self.name);
            ctx.message("working");
            ctx.progress(0.5);
            if self.hide {
                ctx.forget_when_done();
            }
            self.outcome
        }
    }

    struct Waits {
        release: Arc<AtomicBool>,
        saw_cancel: Arc<AtomicBool>,
    }

    impl Job for Waits {
        fn name(&self) -> String {
            "Waits".to_owned()
        }
        fn cancellable(&self) -> bool {
            true
        }
        fn run(self: Box<Self>, ctx: &Ctx) -> Result<(), String> {
            while !self.release.load(Ordering::SeqCst) {
                if ctx.cancelled() {
                    self.saw_cancel.store(true, Ordering::SeqCst);
                    return Ok(());
                }
                std::thread::sleep(Duration::from_millis(5));
            }
            Ok(())
        }
    }

    struct Panics;
    impl Job for Panics {
        fn name(&self) -> String {
            "Panics".to_owned()
        }
        fn run(self: Box<Self>, _: &Ctx) -> Result<(), String> {
            panic!("boom")
        }
    }

    async fn until(queue: &Queue, done: impl Fn(&[TaskView]) -> bool) {
        for _ in 0..400 {
            if done(&queue.tasks()) {
                return;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        panic!("timed out: {:?}", queue.tasks());
    }

    fn steps(
        name: &'static str,
        order: &Arc<Mutex<Vec<&'static str>>>,
        outcome: Result<(), String>,
    ) -> Steps {
        Steps {
            name,
            order: order.clone(),
            outcome,
            hide: false,
        }
    }

    #[tokio::test]
    async fn tasks_run_one_at_a_time_in_the_order_they_were_added() {
        let queue = Queue::start();
        let order = Arc::new(Mutex::new(Vec::new()));
        queue.add(Some("adminzxc"), steps("first", &order, Ok(())), false);
        queue.add(
            None,
            steps("second", &order, Err("disk full".into())),
            false,
        );
        queue.add(None, steps("third", &order, Ok(())), false);
        until(&queue, |tasks| {
            tasks.len() == 3 && tasks.iter().all(|t| t.stat.dead())
        })
        .await;
        assert_eq!(*order.lock().unwrap(), ["first", "second", "third"]);
        let tasks = queue.tasks();
        assert_eq!(tasks[0].user, "adminzxc");
        assert_eq!(
            tasks[1].user, "System",
            "a task added without a user is the system's"
        );
        assert_eq!((tasks[0].stat, tasks[0].progress), (Stat::Success, 1.0));
        assert_eq!(tasks[1].stat, Stat::Fail);
        assert_eq!(tasks[1].error.as_deref(), Some("disk full"));
        assert_eq!(tasks[0].message, "working");
        assert!(tasks[0].started.is_some() && tasks[0].ended.is_some());
    }

    #[tokio::test]
    async fn a_waiting_task_cancels_without_starting_and_a_running_one_ends() {
        let queue = Queue::start();
        let (release, saw) = (
            Arc::new(AtomicBool::new(false)),
            Arc::new(AtomicBool::new(false)),
        );
        let running = queue.add(
            None,
            Waits {
                release: release.clone(),
                saw_cancel: saw.clone(),
            },
            false,
        );
        let order = Arc::new(Mutex::new(Vec::new()));
        let waiting = queue.add(
            None,
            Waits {
                release: release.clone(),
                saw_cancel: Arc::new(AtomicBool::new(false)),
            },
            false,
        );
        let other = queue.add(None, steps("after", &order, Ok(())), false);
        until(&queue, |tasks| tasks[0].stat == Stat::Started).await;
        assert!(
            queue.cancel(waiting),
            "a waiting cancellable task can be cancelled"
        );
        assert!(
            !queue.cancel(other),
            "a task that is not cancellable has no cancel"
        );
        assert!(queue.cancel(running));
        until(&queue, |tasks| tasks.iter().all(|t| t.stat.dead())).await;
        let tasks = queue.tasks();
        assert_eq!(tasks[0].stat, Stat::Ended, "a running task ends");
        assert!(saw.load(Ordering::SeqCst), "and its code saw the flag");
        assert_eq!(
            tasks[1].stat,
            Stat::Cancelled,
            "a waiting task is cancelled"
        );
        assert!(tasks[1].started.is_none(), "and never ran");
        assert_eq!(tasks[2].stat, Stat::Success, "the task behind it still ran");
        assert!(
            !queue.cancel(running),
            "a finished task cannot be cancelled again"
        );
        assert!(!queue.cancel(9999));
    }

    #[tokio::test]
    async fn a_panicking_task_fails_and_the_worker_keeps_going() {
        let queue = Queue::start();
        let order = Arc::new(Mutex::new(Vec::new()));
        queue.add(None, Panics, false);
        queue.add(None, steps("after", &order, Ok(())), false);
        until(&queue, |tasks| {
            tasks.len() == 2 && tasks.iter().all(|t| t.stat.dead())
        })
        .await;
        let tasks = queue.tasks();
        assert_eq!(tasks[0].stat, Stat::Fail);
        assert_eq!(tasks[0].error.as_deref(), Some("the task panicked"));
        assert_eq!(*order.lock().unwrap(), ["after"]);
    }

    #[tokio::test]
    async fn hidden_and_self_cleaning_tasks_disappear_once_done() {
        let queue = Queue::start();
        let order = Arc::new(Mutex::new(Vec::new()));
        queue.add(None, steps("hidden", &order, Ok(())), true);
        let mut quiet = steps("quiet", &order, Ok(()));
        quiet.hide = true;
        queue.add(None, quiet, false);
        queue.add(None, steps("shown", &order, Ok(())), false);
        until(&queue, |_| order.lock().unwrap().len() == 3).await;
        until(&queue, |tasks| tasks.len() == 1 && tasks[0].stat.dead()).await;
        assert_eq!(queue.tasks()[0].name, "shown");
    }

    #[tokio::test]
    async fn all_finished_tasks_are_kept() {
        let queue = Queue::start();
        const RETAIN_DEAD: usize = 20;
        let order = Arc::new(Mutex::new(Vec::new()));
        for _ in 0..(RETAIN_DEAD + 7) {
            queue.add(None, steps("job", &order, Ok(())), false);
        }
        until(&queue, |_| order.lock().unwrap().len() == RETAIN_DEAD + 7).await;
        until(&queue, |tasks| {
            tasks.len() == RETAIN_DEAD + 7 && tasks.iter().all(|t| t.stat.dead())
        })
        .await;
        let kept: Vec<u64> = queue.tasks().iter().map(|t| t.num).collect();
        assert_eq!(kept.first(), Some(&1));
        assert_eq!(kept.last(), Some(&(RETAIN_DEAD as u64 + 7)));
    }

    #[tokio::test]
    async fn persistent_history_survives_restart_and_preserves_ids() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("app.db");
        let queue = Queue::start_persistent(path.clone());
        let tracker = queue.track(Some("alice"), "import");
        tracker.message("failed to read");
        tracker.progress(0.25);
        tracker.finish(Err("disk full".into()));
        let abandoned = queue.track(Some("bob"), "unfinished");
        drop(abandoned);
        queue.flush();
        drop(queue);

        let restarted = Queue::start_persistent(path);
        let tasks = restarted.tasks();
        assert_eq!(tasks.len(), 2);
        assert_eq!(
            (tasks[0].num, tasks[0].user.as_str(), tasks[0].name.as_str()),
            (1, "alice", "import")
        );
        assert_eq!(
            (
                tasks[0].stat,
                tasks[0].message.as_str(),
                tasks[0].error.as_deref()
            ),
            (Stat::Fail, "failed to read", Some("disk full"))
        );
        assert!(tasks[0].started.is_some() && tasks[0].ended.is_some());
        assert_eq!(
            (tasks[1].num, tasks[1].user.as_str(), tasks[1].stat),
            (2, "bob", Stat::Fail)
        );
        assert_eq!(
            tasks[1].error.as_deref(),
            Some("Interrupted by backend restart")
        );
        assert!(tasks[1].ended.is_some());
        assert!(!restarted.cancel(1));
        let next = restarted.track(None, "next");
        assert_eq!(next.num, 3);
        next.finish(Ok(()));
    }

    #[tokio::test]
    async fn a_failed_id_reservation_does_not_switch_history_off() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("app.db");
        let queue = Queue::start_persistent(path.clone());
        let db = Connection::open(&path).unwrap();
        // The reservation write fails (the old code then dropped every later save for the life of the process).
        db.execute_batch("ALTER TABLE task_history_sequence RENAME TO moved")
            .unwrap();
        let tracker = queue.track(Some("alice"), "import");
        queue.flush();
        db.execute_batch("ALTER TABLE moved RENAME TO task_history_sequence")
            .unwrap();
        tracker.finish(Ok(()));
        queue.flush();
        let stored: (i64, i64) = db
            .query_row(
                "SELECT id, status FROM task_history WHERE name = 'import'",
                [],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .unwrap();
        assert_eq!(stored, (1, Stat::Success as i64));
    }

    #[tokio::test]
    async fn persistent_waiting_cancellation_is_not_executed() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("app.db");
        let queue = Queue::start_persistent(path.clone());
        let release = Arc::new(AtomicBool::new(false));
        queue.add(
            None,
            Waits {
                release: release.clone(),
                saw_cancel: Arc::new(AtomicBool::new(false)),
            },
            false,
        );
        until(&queue, |tasks| tasks[0].stat == Stat::Started).await;
        let waiting = queue.add(
            Some("alice"),
            Waits {
                release: release.clone(),
                saw_cancel: Arc::new(AtomicBool::new(false)),
            },
            false,
        );
        assert!(queue.cancel(waiting));
        queue.flush();
        let restarted = Queue::start_persistent(path);
        let tasks = restarted.tasks();
        assert_eq!(tasks.len(), 2);
        assert_eq!(
            (tasks[1].num, tasks[1].stat, tasks[1].user.as_str()),
            (waiting, Stat::Cancelled, "alice")
        );
        assert_eq!(tasks[0].stat, Stat::Fail);
        assert!(tasks[1].started.is_none());
        assert!(!restarted.cancel(waiting));
        release.store(true, Ordering::SeqCst);
    }

    #[tokio::test]
    async fn the_end_of_the_window_cancels_only_scheduled_cancellable_tasks() {
        let queue = Queue::start();
        let release = Arc::new(AtomicBool::new(false));
        let counter = Arc::new(AtomicUsize::new(0));
        let scheduled = queue.add_scheduled(
            Waits {
                release: release.clone(),
                saw_cancel: Arc::new(AtomicBool::new(false)),
            },
            false,
        );
        let manual = queue.add(
            None,
            Waits {
                release: release.clone(),
                saw_cancel: Arc::new(AtomicBool::new(false)),
            },
            false,
        );
        until(&queue, |tasks| tasks[0].stat == Stat::Started).await;
        assert_eq!(queue.cancel_scheduled(), 1);
        counter.fetch_add(1, Ordering::SeqCst);
        until(&queue, |tasks| tasks[0].stat == Stat::Ended).await;
        release.store(true, Ordering::SeqCst);
        until(&queue, |tasks| tasks.iter().all(|t| t.stat.dead())).await;
        let tasks = queue.tasks();
        assert_eq!(tasks[0].num, scheduled);
        assert_eq!(tasks[0].stat, Stat::Ended);
        assert_eq!(
            (tasks[1].num, tasks[1].stat),
            (manual, Stat::Success),
            "a manual task is untouched"
        );
    }

    /// Counts to `target`, one step per poll; hands itself back when a pause is requested, keeping its count.
    struct Counts {
        done: Arc<AtomicUsize>,
        target: usize,
    }

    impl Job for Counts {
        fn name(&self) -> String {
            "Counts".to_owned()
        }
        fn cancellable(&self) -> bool {
            true
        }
        fn pausable(&self) -> bool {
            true
        }
        fn run(self: Box<Self>, ctx: &Ctx) -> Result<(), String> {
            match self.run_resumable(ctx) {
                JobResult::Completed(result) => result,
                JobResult::Paused(_) => Err("paused".to_owned()),
            }
        }
        fn run_resumable(self: Box<Self>, ctx: &Ctx) -> JobResult {
            while self.done.load(Ordering::SeqCst) < self.target {
                if ctx.cancelled() {
                    return JobResult::Completed(Ok(()));
                }
                if ctx.pause_requested() {
                    return JobResult::Paused(self);
                }
                self.done.fetch_add(1, Ordering::SeqCst);
                std::thread::sleep(Duration::from_millis(5));
            }
            JobResult::Completed(Ok(()))
        }
    }

    #[tokio::test]
    async fn a_paused_task_frees_the_worker_and_resumes_where_it_stopped() {
        let queue = Queue::start();
        let done = Arc::new(AtomicUsize::new(0));
        let counting = queue.add(
            None,
            Counts {
                done: done.clone(),
                target: 400,
            },
            false,
        );
        until(&queue, |tasks| tasks[0].stat == Stat::Started).await;
        // `Started` is set before the job's thread runs; wait for its first step so the pause lands part way.
        for _ in 0..400 {
            if done.load(Ordering::SeqCst) > 0 {
                break;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        assert!(queue.pause(counting));
        assert!(!queue.pause(counting), "a second request is refused");
        until(&queue, |tasks| tasks[0].paused).await;
        let at_pause = done.load(Ordering::SeqCst);
        assert!(
            at_pause > 0 && at_pause < 400,
            "it stopped part way: {at_pause}"
        );
        let order = Arc::new(Mutex::new(Vec::new()));
        queue.add(None, steps("other", &order, Ok(())), false);
        until(&queue, |tasks| tasks[1].stat == Stat::Success).await;
        assert_eq!(
            done.load(Ordering::SeqCst),
            at_pause,
            "a paused task does no work while another runs"
        );
        assert!(queue.resume(counting));
        assert!(
            !queue.resume(counting),
            "a task that runs is not resumed twice"
        );
        until(&queue, |tasks| tasks[0].stat == Stat::Success).await;
        assert_eq!(
            done.load(Ordering::SeqCst),
            400,
            "each step ran exactly once"
        );
        assert!(!queue.pause(counting), "a finished task cannot be paused");
    }

    #[tokio::test]
    async fn a_task_paused_while_waiting_never_starts_until_resumed_and_cancel_drops_it() {
        let queue = Queue::start();
        let release = Arc::new(AtomicBool::new(false));
        queue.add(
            None,
            Waits {
                release: release.clone(),
                saw_cancel: Arc::new(AtomicBool::new(false)),
            },
            false,
        );
        let first = Arc::new(AtomicUsize::new(0));
        let second = Arc::new(AtomicUsize::new(0));
        let waiting = queue.add(
            None,
            Counts {
                done: first.clone(),
                target: 3,
            },
            false,
        );
        let doomed = queue.add(
            None,
            Counts {
                done: second.clone(),
                target: 3,
            },
            false,
        );
        until(&queue, |tasks| tasks[0].stat == Stat::Started).await;
        assert!(queue.pause(waiting));
        assert!(queue.pause(doomed));
        release.store(true, Ordering::SeqCst);
        until(&queue, |tasks| tasks[1].paused && tasks[2].paused).await;
        assert_eq!(first.load(Ordering::SeqCst), 0, "it never ran");
        assert!(queue.cancel(doomed), "a paused task can be cancelled");
        assert!(queue.resume(waiting));
        until(&queue, |tasks| tasks[1].stat == Stat::Success).await;
        assert_eq!(first.load(Ordering::SeqCst), 3);
        assert_eq!(
            second.load(Ordering::SeqCst),
            0,
            "the cancelled one never ran"
        );
        assert_eq!(queue.tasks()[2].stat, Stat::Cancelled);
        assert!(!queue.resume(doomed));
    }

    /// A parallel-safe `Waits` with its own kind name.
    struct Safe {
        kind: &'static str,
        release: Arc<AtomicBool>,
    }

    impl Job for Safe {
        fn name(&self) -> String {
            self.kind.to_owned()
        }
        fn parallel_safe(&self) -> bool {
            true
        }
        fn run(self: Box<Self>, _: &Ctx) -> Result<(), String> {
            while !self.release.load(Ordering::SeqCst) {
                std::thread::sleep(Duration::from_millis(5));
            }
            Ok(())
        }
    }

    #[tokio::test]
    async fn parallel_safe_tasks_of_different_kinds_overlap_only_when_allowed() {
        let release = Arc::new(AtomicBool::new(false));
        let safe = |kind| Safe {
            kind,
            release: release.clone(),
        };
        // One worker (the default): strictly one at a time.
        let queue = Queue::start();
        let a = queue.add(None, safe("a"), false);
        let b = queue.add(None, safe("b"), false);
        until(&queue, |tasks| tasks[0].stat == Stat::Started).await;
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert_eq!(queue.tasks()[1].stat, Stat::Waiting, "one worker: b waits");
        // Raising the limit lets b start beside a.
        assert_eq!(queue.set_workers(2).unwrap(), 2);
        until(&queue, |tasks| tasks[1].stat == Stat::Started).await;
        assert_eq!(queue.tasks()[0].stat, Stat::Started);
        // The same kind never overlaps itself, and a task that is not parallel-safe waits for an empty queue.
        let again = queue.add(None, safe("a"), false);
        let order = Arc::new(Mutex::new(Vec::new()));
        let alone = queue.add(None, steps("alone", &order, Ok(())), false);
        tokio::time::sleep(Duration::from_millis(50)).await;
        let tasks = queue.tasks();
        let stat = |num| tasks.iter().find(|t| t.num == num).unwrap().stat;
        assert_eq!(stat(again), Stat::Waiting, "same kind as a running task");
        assert_eq!(stat(alone), Stat::Waiting, "not parallel-safe runs alone");
        assert!(order.lock().unwrap().is_empty());
        release.store(true, Ordering::SeqCst);
        until(&queue, |tasks| tasks.iter().all(|t| t.stat.dead())).await;
        assert_eq!(*order.lock().unwrap(), ["alone"]);
        let _ = (a, b);
    }

    #[tokio::test]
    async fn the_worker_limit_is_clamped_and_remembered() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("app.db");
        let queue = Queue::start_persistent(path.clone());
        assert_eq!(queue.workers(), 1);
        assert_eq!(queue.set_workers(99).unwrap(), MAX_WORKERS);
        assert_eq!(queue.set_workers(0).unwrap(), 1);
        assert_eq!(queue.set_workers(2).unwrap(), 2);
        let restarted = Queue::start_persistent(path);
        assert_eq!(restarted.workers(), 2);
    }

    #[tokio::test]
    async fn a_task_that_cannot_pause_refuses_it() {
        let queue = Queue::start();
        let release = Arc::new(AtomicBool::new(false));
        let num = queue.add(
            None,
            Waits {
                release: release.clone(),
                saw_cancel: Arc::new(AtomicBool::new(false)),
            },
            false,
        );
        until(&queue, |tasks| tasks[0].stat == Stat::Started).await;
        assert!(!queue.pause(num));
        assert!(!queue.resume(num));
        release.store(true, Ordering::SeqCst);
    }

    #[test]
    fn progress_is_clamped_and_dead_means_finished() {
        assert!(
            Stat::Fail.dead()
                && Stat::Success.dead()
                && Stat::Ended.dead()
                && Stat::Cancelled.dead()
        );
        assert!(!Stat::Waiting.dead() && !Stat::Started.dead());
        assert_eq!(Stat::Cancelled as i32, 5, "Flask's STAT_CANCELLED");
    }
}
