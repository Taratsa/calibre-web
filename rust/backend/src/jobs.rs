//! A small in-process job queue: the Rust counterpart of `cps/services/worker.py`.
//!
//! It keeps Flask's semantics because the `/tasks` page, the cancel button and every task's own code depend on them:
//! one worker runs tasks one at a time in the order they were added; a task has a status (`Waiting` 0, `Fail` 1, `Started` 2,
//! `Success` 3, `Ended` 4, `Cancelled` 5), a progress fraction, a message and an error; a `hidden` task is listed while it
//! waits and runs and then forgotten; a finished task stays listed, and only the newest [`RETAIN_DEAD`] of those are kept;
//! cancelling a WAITING task marks it `Cancelled` and it never starts, cancelling a RUNNING cancellable task marks it
//! `Ended` at once and raises the flag the task polls with [`Ctx::cancelled`].
//!
//! Tasks are blocking (SQLite, image decoding, files), so each one runs on `spawn_blocking`. A task that panics fails with
//! the panic text instead of taking the worker down. Nothing is persisted: every job this is meant for is idempotent and
//! re-runnable (cover thumbnails, the metadata backup, the OCR cache, the corpus rebuild), so a restart that drops the queue
//! costs a re-run, not data.

use chrono::{DateTime, Utc};
use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use tokio::sync::mpsc;

/// Finished tasks kept in the list (Flask's `TASK_CLEANUP_TRIGGER`).
pub const RETAIN_DEAD: usize = 20;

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
    /// The work. `Err` becomes the task's error text and the `Fail` status.
    fn run(self: Box<Self>, ctx: &Ctx) -> Result<(), String>;
}

/// The task's view of its own record.
pub struct Ctx {
    shared: Arc<Shared>,
    num: u64,
    cancel: Arc<AtomicBool>,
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

    /// `task.self_cleanup = True`: a run that found nothing to do should not clutter the list.
    pub fn forget_when_done(&self) {
        self.shared.with(self.num, |record| record.hidden = true);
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
    pub scheduled: bool,
}

struct Record {
    view: TaskView,
    cancel: Arc<AtomicBool>,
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
}

impl Shared {
    fn with<T>(&self, num: u64, change: impl FnOnce(&mut Record) -> T) -> Option<T> {
        let mut records = self.records.lock().expect("task list lock");
        records
            .iter_mut()
            .find(|record| record.num == num)
            .map(change)
    }

    /// Drop hidden tasks that are done and keep the newest [`RETAIN_DEAD`] dead ones (`cleanup_tasks`).
    fn clean(&self) {
        let mut records = self.records.lock().expect("task list lock");
        records.retain(|record| !(record.hidden && record.stat.dead()));
        let dead: Vec<u64> = {
            let mut dead: Vec<(DateTime<Utc>, u64)> = records
                .iter()
                .filter(|record| record.stat.dead())
                .map(|record| (record.ended.unwrap_or(record.added), record.num))
                .collect();
            dead.sort();
            dead.into_iter().map(|(_, num)| num).collect()
        };
        if dead.len() > RETAIN_DEAD {
            let drop: Vec<u64> = dead[..dead.len() - RETAIN_DEAD].to_vec();
            records.retain(|record| !drop.contains(&record.num));
        }
    }
}

struct Entry {
    num: u64,
    job: Box<dyn Job>,
    cancel: Arc<AtomicBool>,
}

/// The queue handle: clone it into whatever enqueues work.
#[derive(Clone)]
pub struct Queue {
    shared: Arc<Shared>,
    sender: mpsc::UnboundedSender<Entry>,
}

impl Queue {
    /// Start the worker on the current Tokio runtime.
    pub fn start() -> Self {
        let shared = Arc::new(Shared {
            records: Mutex::new(Vec::new()),
            next: AtomicU64::new(1),
        });
        let (sender, receiver) = mpsc::unbounded_channel();
        tokio::spawn(worker(shared.clone(), receiver));
        Self { shared, sender }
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
        let num = self.shared.next.fetch_add(1, Ordering::SeqCst);
        let cancel = Arc::new(AtomicBool::new(false));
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
            scheduled,
        };
        self.shared
            .records
            .lock()
            .expect("task list lock")
            .push(Record {
                view,
                cancel: cancel.clone(),
            });
        // The worker owns the receiver for the life of the process; a send only fails during shutdown.
        let _ = self.sender.send(Entry { num, job, cancel });
        num
    }

    /// A task that is NOT run by the worker: it waits on something else (another process) and a small follower
    /// reports into it. It is listed as started at once and ends through [`Tracker::finish`]. Because it never occupies
    /// the single worker, a long wait cannot hold OCR, analysis or thumbnails back.
    pub fn track(&self, user: Option<&str>, name: &str) -> Tracker {
        let num = self.shared.next.fetch_add(1, Ordering::SeqCst);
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
            scheduled: false,
        };
        self.shared
            .records
            .lock()
            .expect("task list lock")
            .push(Record {
                view,
                cancel: Arc::new(AtomicBool::new(false)),
            });
        Tracker {
            shared: self.shared.clone(),
            num,
        }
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
        let mut records = self.shared.records.lock().expect("task list lock");
        let Some(record) = records.iter_mut().find(|record| record.num == num) else {
            return false;
        };
        if !record.cancellable || record.stat.dead() {
            return false;
        }
        record.cancel.store(true, Ordering::SeqCst);
        record.stat = if record.stat == Stat::Waiting {
            Stat::Cancelled
        } else {
            Stat::Ended
        };
        record.ended = Some(Utc::now());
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
        self.shared.clean();
    }
}

async fn worker(shared: Arc<Shared>, mut receiver: mpsc::UnboundedReceiver<Entry>) {
    let mut backlog: VecDeque<Entry> = VecDeque::new();
    loop {
        let entry = match backlog.pop_front() {
            Some(entry) => entry,
            None => match receiver.recv().await {
                Some(entry) => entry,
                None => return,
            },
        };
        let Entry { num, job, cancel } = entry;
        // Cancelled while it waited: it never starts.
        let skip = shared
            .with(num, |record| {
                if record.stat == Stat::Waiting {
                    record.stat = Stat::Started;
                    record.started = Some(Utc::now());
                    false
                } else {
                    true
                }
            })
            .unwrap_or(true);
        if skip {
            shared.clean();
            continue;
        }
        let ctx = Ctx {
            shared: shared.clone(),
            num,
            cancel,
        };
        let outcome = tokio::task::spawn_blocking(move || job.run(&ctx)).await;
        let result = match outcome {
            Ok(result) => result,
            Err(join) => Err(if join.is_panic() {
                "the task panicked".to_owned()
            } else {
                join.to_string()
            }),
        };
        shared.with(num, |record| {
            record.ended = Some(Utc::now());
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
        shared.clean();
    }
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
    async fn only_the_newest_finished_tasks_are_kept() {
        let queue = Queue::start();
        let order = Arc::new(Mutex::new(Vec::new()));
        for _ in 0..(RETAIN_DEAD + 7) {
            queue.add(None, steps("job", &order, Ok(())), false);
        }
        until(&queue, |_| order.lock().unwrap().len() == RETAIN_DEAD + 7).await;
        until(&queue, |tasks| {
            tasks.len() == RETAIN_DEAD && tasks.iter().all(|t| t.stat.dead())
        })
        .await;
        let kept: Vec<u64> = queue.tasks().iter().map(|t| t.num).collect();
        assert_eq!(kept.first(), Some(&8), "the oldest seven were dropped");
        assert_eq!(kept.last(), Some(&(RETAIN_DEAD as u64 + 7)));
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
