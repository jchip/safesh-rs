//! Job management

use std::borrow::Cow;
use std::collections::VecDeque;
use std::fmt::Display;
use std::sync::atomic::{AtomicI32, Ordering};
use std::sync::{Arc, Mutex, OnceLock, PoisonError};

use futures::FutureExt;

use crate::ExecutionExitCode;
use crate::ExecutionResult;
use crate::error;
use crate::processes;
use crate::sys;
use crate::tasks;
use crate::trace_categories;
use crate::traps;

pub(crate) type JobResult = (Job, Result<ExecutionResult, error::Error>);

/// Maximum number of completed background PID exit statuses retained for repeated `wait <pid>`.
const MAX_COMPLETED_PIDS: usize = 1024;

/// Start of the synthetic PID range assigned to in-process background jobs (subshells, groups,
/// builtins, functions).
///
/// Strictly above every OS's real PID limit (macOS/BSD `99_999`, Linux `PID_MAX_LIMIT = 4_194_304`,
/// Windows `< 67_108_864` and multiples of 4) and strictly within positive signed `i32` so no OS
/// process or process group can ever have this number and no C `pid_t` cast can wrap.
pub const SYNTHETIC_PID_BASE: sys::process::ProcessId = 2_000_000_001;

/// Upper bound of the synthetic PID range (odd, `<= i32::MAX - 2` so negation never overflows).
pub const SYNTHETIC_PID_MAX: sys::process::ProcessId = i32::MAX - 2;

static NEXT_SYNTHETIC_PID: AtomicI32 = AtomicI32::new(SYNTHETIC_PID_BASE);

/// Returns whether `pid` is a positive synthetic PID for an in-process background job.
pub const fn is_synthetic_pid(pid: sys::process::ProcessId) -> bool {
    pid >= SYNTHETIC_PID_BASE
}

/// Returns whether `pid` is a synthetic PID or its negative process-group form (`-pid`).
pub const fn is_synthetic_pid_or_group(pid: sys::process::ProcessId) -> bool {
    pid >= SYNTHETIC_PID_BASE || pid <= -SYNTHETIC_PID_BASE
}

/// Allocates the next unique odd synthetic PID in `[SYNTHETIC_PID_BASE, SYNTHETIC_PID_MAX]`.
pub fn next_synthetic_pid() -> sys::process::ProcessId {
    loop {
        let current = NEXT_SYNTHETIC_PID.load(Ordering::Relaxed);
        let next = if current >= SYNTHETIC_PID_MAX {
            SYNTHETIC_PID_BASE
        } else {
            current + 2
        };
        if NEXT_SYNTHETIC_PID
            .compare_exchange_weak(current, next, Ordering::Relaxed, Ordering::Relaxed)
            .is_ok()
        {
            return current;
        }
    }
}

/// What it takes to end an in-process background job from any shell of this process: the shell
/// that started it, a subshell, or a command substitution.
pub struct InternalJob {
    /// Synthetic PID identifying the job in `$!`, `wait`, and `kill`.
    pid: sys::process::ProcessId,
    /// Live native child PIDs spawned while running the job.
    live_children: Arc<Mutex<Vec<sys::process::ProcessId>>>,
    /// Aborts the task running the job; set right after the task is spawned.
    abort: OnceLock<tasks::AbortFn>,
    /// Exit code recorded if the job was terminated via `kill`.
    killed_exit_code: OnceLock<ExecutionExitCode>,
}

/// In-process jobs whose task hasn't ended. Synthetic PIDs are unique within this process.
static INTERNAL_JOBS: Mutex<Vec<Arc<InternalJob>>> = Mutex::new(Vec::new());

/// Keeps a job in [`INTERNAL_JOBS`]. The job's task owns it, so the entry goes away when the task
/// ends, is aborted, or panics.
pub(crate) struct InternalJobGuard(Arc<InternalJob>);

impl Drop for InternalJobGuard {
    fn drop(&mut self) {
        INTERNAL_JOBS
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .retain(|job| !Arc::ptr_eq(job, &self.0));
    }
}

impl InternalJob {
    /// Registers a new job under a synthetic PID of its own.
    pub(crate) fn register() -> (Arc<Self>, InternalJobGuard) {
        let job = Arc::new(Self {
            pid: next_synthetic_pid(),
            live_children: Arc::default(),
            abort: OnceLock::new(),
            killed_exit_code: OnceLock::new(),
        });
        INTERNAL_JOBS
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(Arc::clone(&job));
        let guard = InternalJobGuard(Arc::clone(&job));
        (job, guard)
    }

    /// Finds a job that is still running and wasn't killed.
    fn find_running(pid: sys::process::ProcessId) -> Option<Arc<Self>> {
        INTERNAL_JOBS
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .iter()
            .find(|job| job.pid == pid && job.killed_exit_code.get().is_none())
            .cloned()
    }

    pub(crate) const fn pid(&self) -> sys::process::ProcessId {
        self.pid
    }

    pub(crate) fn live_children(&self) -> Arc<Mutex<Vec<sys::process::ProcessId>>> {
        Arc::clone(&self.live_children)
    }

    /// Records how to abort the job's task.
    pub(crate) fn set_abort<T>(&self, handle: &tasks::TaskHandle<T>) {
        if let Some(abort) = handle.abort_fn() {
            let _ = self.abort.set(abort);
        }
    }

    /// Aborts the job and signals the live native children it spawned, never anything else.
    fn kill(&self, exit_code: ExecutionExitCode, signal: traps::TrapSignal) {
        // Held throughout, so no child leaves the list, and none is handed on for reaping by the
        // aborted task, before it's signaled.
        let children = self
            .live_children
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        let _ = self.killed_exit_code.set(exit_code);
        // Before the signals: the job mustn't go on to its next command when a child ends.
        if let Some(abort) = self.abort.get() {
            abort();
        }
        for &pid in children.iter() {
            let _ = sys::signal::kill_process(pid, signal);
        }
    }
}

/// Result of signaling an in-process background job by its synthetic PID.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum SyntheticKillOutcome {
    /// The job was running and was checked (`kill -0`) or terminated.
    Ok,
    /// No running job in this shell owns this synthetic PID.
    NoSuchProcess,
    /// The job is running, but the signal cannot be delivered to an in-process shell job.
    UnsupportedSignal(String),
}

/// Process identifiers discovered once an asynchronous pipeline finishes spawning its stages.
#[derive(Clone, Debug, Default)]
pub struct JobProcessInfo {
    /// Process ID of the last stage in the job, if it is a native OS child process.
    pub last_pid: Option<sys::process::ProcessId>,
    /// All native child process IDs spawned for this job (retained for `wait <pid>`).
    pub pids: Vec<sys::process::ProcessId>,
    /// Native child process IDs still running (removed immediately as each child is reaped).
    pub live_pids: Vec<sys::process::ProcessId>,
    /// First process group ID among the job's still-running native child processes, if any.
    pub live_pgid: Option<sys::process::ProcessId>,
    /// Whether the asynchronous pipeline has finished all stages.
    pub done: bool,
}

/// Outcome of resolving `$!`.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ResolveBackgroundPid {
    /// Background job published its spawned PID (or has no native child process).
    Ready(Option<sys::process::ProcessId>),
    /// Background job did not finish starting within [`LastBackgroundPid::RESOLVE_TIMEOUT`].
    TimedOut,
}

/// Handle to the process ID of the most recently started background job (`$!`).
///
/// Cloning shares the same watch channel so subshells started before a background command
/// finishes expanding its arguments still resolve the same PID when they read `$!`.
#[derive(Clone, Debug, Default)]
pub enum LastBackgroundPid {
    /// No background process ID (none started yet).
    #[default]
    None,
    /// Known immediately at job creation (e.g., synthetic PID for an in-process subshell or group).
    Static(sys::process::ProcessId),
    /// Background task is setting up or has published its spawned process info.
    Pending(tokio::sync::watch::Receiver<Option<JobProcessInfo>>),
}

impl LastBackgroundPid {
    /// Maximum time reading `$!` waits for a background job to finish starting.
    pub const RESOLVE_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(2);

    /// Waits up to [`Self::RESOLVE_TIMEOUT`] until the background job finishes spawning (or fails)
    /// and returns its last-stage PID.
    pub async fn resolve(&self) -> ResolveBackgroundPid {
        match self {
            Self::None => ResolveBackgroundPid::Ready(None),
            Self::Static(pid) => ResolveBackgroundPid::Ready(Some(*pid)),
            Self::Pending(rx) => {
                let mut rx = rx.clone();
                match tokio::time::timeout(Self::RESOLVE_TIMEOUT, rx.wait_for(Option::is_some))
                    .await
                {
                    Ok(Ok(guard)) => {
                        return ResolveBackgroundPid::Ready(
                            guard.as_ref().and_then(|info| info.last_pid),
                        );
                    }
                    Ok(Err(_)) => {}
                    Err(_) => return ResolveBackgroundPid::TimedOut,
                }
                ResolveBackgroundPid::Ready(rx.borrow().as_ref().and_then(|info| info.last_pid))
            }
        }
    }
}

/// Manages the jobs that are currently managed by the shell.
#[derive(Default)]
pub struct JobManager {
    /// The jobs that are currently managed by the shell.
    pub jobs: Vec<Job>,
    /// Exit statuses of recently completed background child PIDs, remembered for repeated
    /// `wait <pid>` calls until cleared by bare `wait` (matching bash).
    completed_pids: VecDeque<(sys::process::ProcessId, ExecutionExitCode)>,
}

/// Represents a task that is part of a job.
pub enum JobTask {
    /// An external process.
    External(processes::ChildProcess),
    /// An asynchronous pipeline running in a background task that publishes its PIDs once spawned.
    AsyncPipeline {
        /// Watch channel populated with spawned stage PIDs/PGID once the pipeline starts or fails.
        info: tokio::sync::watch::Receiver<Option<JobProcessInfo>>,
        /// Ends this task via `kill` on its synthetic PID, if the last stage has no native PID.
        job: Arc<InternalJob>,
        /// The task spawning and awaiting the pipeline's stages.
        handle: tasks::TaskHandle<Result<ExecutionResult, error::Error>>,
    },
    /// An internal asynchronous task (subshell, brace group, compound command, and-or list).
    Internal {
        /// Holds the job's synthetic PID and ends the task via `kill`.
        job: Arc<InternalJob>,
        /// The task running the job body.
        handle: tasks::TaskHandle<Result<ExecutionResult, error::Error>>,
    },
}

/// Represents the result of waiting on a job task.
pub enum JobTaskWaitResult {
    /// The task has completed.
    Completed(ExecutionResult),
    /// The task was stopped.
    Stopped,
}

impl JobTask {
    /// Returns whether the task has at least one native external process.
    pub fn is_external(&self) -> bool {
        match self {
            Self::External(_) => true,
            Self::AsyncPipeline { info, .. } => info
                .borrow()
                .as_ref()
                .is_some_and(|i| i.pids.iter().any(|&p| !is_synthetic_pid(p))),
            Self::Internal { .. } => false,
        }
    }

    /// Returns the last-stage process ID of this task (native child PID or synthetic PID).
    pub fn pid(&self) -> Option<sys::process::ProcessId> {
        match self {
            Self::External(p) => p.pid(),
            Self::AsyncPipeline { info, .. } => info.borrow().as_ref().and_then(|i| i.last_pid),
            Self::Internal { job, .. } => Some(job.pid),
        }
    }

    /// Returns all known process IDs (native or synthetic) belonging to this task.
    pub fn pids(&self) -> Vec<sys::process::ProcessId> {
        match self {
            Self::External(p) => p.pid().into_iter().collect(),
            Self::AsyncPipeline { info, .. } => info
                .borrow()
                .as_ref()
                .map_or_else(Vec::new, |i| i.pids.clone()),
            Self::Internal { job, .. } => vec![job.pid],
        }
    }

    /// Returns whether this task owns the given process ID.
    pub fn matches_pid(&self, pid: sys::process::ProcessId) -> bool {
        match self {
            Self::External(p) => p.pid() == Some(pid),
            Self::AsyncPipeline { info, .. } => {
                info.borrow().as_ref().is_some_and(|i| i.pids.contains(&pid))
            }
            Self::Internal { job, .. } => job.pid == pid,
        }
    }

    /// Returns the process group ID of this task if it has a live native child process.
    pub fn pgid(&self) -> Option<sys::process::ProcessId> {
        match self {
            Self::External(p) => p.pgid(),
            Self::AsyncPipeline { info, .. } => info
                .borrow()
                .as_ref()
                .filter(|i| !i.done)
                .and_then(|i| i.live_pgid),
            Self::Internal { .. } => None,
        }
    }

    /// Returns a still-running native child process ID of this task, if any.
    pub fn live_pid(&self) -> Option<sys::process::ProcessId> {
        match self {
            Self::External(p) => p.pid(),
            Self::AsyncPipeline { info, .. } => info
                .borrow()
                .as_ref()
                .filter(|i| !i.done)
                .and_then(|i| i.live_pids.last().copied()),
            Self::Internal { .. } => None,
        }
    }

    /// Returns whether this task is an in-process task with a synthetic PID that has not been
    /// killed yet.
    fn is_synthetic_task(&self) -> bool {
        match self {
            Self::External(_) => false,
            Self::AsyncPipeline { info, .. } => info
                .borrow()
                .as_ref()
                .and_then(|i| i.last_pid)
                .is_some_and(is_synthetic_pid),
            Self::Internal { .. } => true,
        }
    }

    /// Ends an in-process task and any still-live native child processes it spawned.
    fn abort_internal(&self, exit_code: ExecutionExitCode, signal: traps::TrapSignal) {
        match self {
            Self::External(_) => {}
            Self::AsyncPipeline { job, .. } | Self::Internal { job, .. } => {
                job.kill(exit_code, signal);
            }
        }
    }

    /// Waits for the task to complete. Returns the result of the wait.
    pub async fn wait(&mut self) -> Result<JobTaskWaitResult, error::Error> {
        match self {
            Self::External(process) => {
                let wait_result = process.wait().await?;
                match wait_result {
                    processes::ProcessWaitResult::Completed(result) => {
                        Ok(JobTaskWaitResult::Completed(result))
                    }
                    processes::ProcessWaitResult::Stopped => Ok(JobTaskWaitResult::Stopped),
                }
            }
            Self::AsyncPipeline { handle, job, .. } | Self::Internal { handle, job } => {
                if let Some(&code) = job.killed_exit_code.get() {
                    return Ok(JobTaskWaitResult::Completed(ExecutionResult::from(code)));
                }
                let result = handle.await;
                // It may have been killed meanwhile, by another shell of this process.
                match job.killed_exit_code.get() {
                    Some(&code) => Ok(JobTaskWaitResult::Completed(ExecutionResult::from(code))),
                    None => Ok(JobTaskWaitResult::Completed(result??)),
                }
            }
        }
    }

    /// Polls the task for completion. Returns `Some(result)` if the task has completed,
    /// or `None` if it is still running. The result is the execution result of the task.
    /// Behaves in a best-effort manner; if an internal error occurs during polling,
    /// it will return `None`.
    fn poll(&mut self) -> Option<Result<ExecutionResult, error::Error>> {
        match self {
            Self::External(process) => process.poll(),
            Self::AsyncPipeline { handle, job, .. } | Self::Internal { handle, job } => {
                if let Some(&code) = job.killed_exit_code.get() {
                    return Some(Ok(ExecutionResult::from(code)));
                }
                let checkable_handle = handle;
                checkable_handle.now_or_never().and_then(|r| r.ok())
            }
        }
    }
}

impl JobManager {
    /// Returns a new job manager.
    pub fn new() -> Self {
        Self::default()
    }

    /// Adds a job to the job manager and marks it as the current job;
    /// returns an immutable reference to the job.
    ///
    /// # Arguments
    ///
    /// * `job` - The job to add.
    #[allow(
        clippy::missing_panics_doc,
        reason = "push() guarantees the vector length is >= 1"
    )]
    pub fn add_as_current(&mut self, mut job: Job) -> &Job {
        for j in &mut self.jobs {
            if matches!(j.annotation, JobAnnotation::Current) {
                j.annotation = JobAnnotation::Previous;
                break;
            }
        }

        let id = self.jobs.len() + 1;
        job.id = id;
        job.annotation = JobAnnotation::Current;
        self.jobs.push(job);

        #[allow(clippy::unwrap_used, reason = "we just pushed an element")]
        self.jobs.last().unwrap()
    }

    /// Returns the current job, if there is one.
    pub fn current_job(&self) -> Option<&Job> {
        self.jobs
            .iter()
            .find(|j| matches!(j.annotation, JobAnnotation::Current))
    }

    /// Returns a mutable reference to the current job, if there is one.
    pub fn current_job_mut(&mut self) -> Option<&mut Job> {
        self.jobs
            .iter_mut()
            .find(|j| matches!(j.annotation, JobAnnotation::Current))
    }

    /// Returns the previous job, if there is one.
    pub fn prev_job(&self) -> Option<&Job> {
        self.jobs
            .iter()
            .find(|j| matches!(j.annotation, JobAnnotation::Previous))
    }

    /// Returns a mutable reference to the previous job, if there is one.
    pub fn prev_job_mut(&mut self) -> Option<&mut Job> {
        self.jobs
            .iter_mut()
            .find(|j| matches!(j.annotation, JobAnnotation::Previous))
    }

    /// Tries to resolve the given job specification to a job.
    ///
    /// # Arguments
    ///
    /// * `job_spec` - The job specification to resolve.
    pub fn resolve_job_spec(&mut self, job_spec: &str) -> Option<&mut Job> {
        let remainder = job_spec.strip_prefix('%')?;

        match remainder {
            "%" | "+" => self.current_job_mut(),
            "-" => self.prev_job_mut(),
            s if s.chars().all(char::is_numeric) => {
                let id = s.parse::<usize>().ok()?;
                self.jobs.iter_mut().find(|j| j.id == id)
            }
            _ => {
                tracing::warn!(target: trace_categories::UNIMPLEMENTED, "unimplemented: job spec naming command: '{job_spec}'");
                None
            }
        }
    }

    /// Waits for the managed job matching `job_spec` to complete and removes it if finished.
    pub async fn wait_for_job_spec(
        &mut self,
        job_spec: &str,
    ) -> Result<Option<ExecutionResult>, error::Error> {
        let Some(remainder) = job_spec.strip_prefix('%') else {
            return Ok(None);
        };
        let idx = match remainder {
            "%" | "+" => self
                .jobs
                .iter()
                .position(|j| matches!(j.annotation, JobAnnotation::Current)),
            "-" => self
                .jobs
                .iter()
                .position(|j| matches!(j.annotation, JobAnnotation::Previous)),
            s if s.chars().all(char::is_numeric) => {
                let Ok(id) = s.parse::<usize>() else {
                    return Ok(None);
                };
                self.jobs.iter().position(|j| j.id == id)
            }
            _ => {
                tracing::warn!(target: trace_categories::UNIMPLEMENTED, "unimplemented: job spec naming command: '{job_spec}'");
                None
            }
        };
        let Some(idx) = idx else {
            return Ok(None);
        };
        let result = self.jobs[idx].wait().await?;
        if self.jobs[idx].tasks.is_empty() {
            let job = self.jobs.remove(idx);
            self.record_completed_job(&job, result.exit_code);
        }
        Ok(Some(result))
    }

    /// Waits for the managed job containing `pid` to complete and removes it if finished.
    /// Remembers the exit status so repeated `wait <pid>` calls return it until bare `wait`.
    pub async fn wait_for_pid(
        &mut self,
        pid: sys::process::ProcessId,
    ) -> Result<Option<ExecutionResult>, error::Error> {
        if let Some(idx) = self.jobs.iter().position(|j| j.matches_pid(pid)) {
            let result = self.jobs[idx].wait().await?;
            if self.jobs[idx].tasks.is_empty() {
                let job = self.jobs.remove(idx);
                self.record_completed_job(&job, result.exit_code);
            }
            return Ok(Some(result));
        }

        if let Some((_, exit_code)) = self
            .completed_pids
            .iter()
            .rev()
            .find(|(recorded_pid, _)| *recorded_pid == pid)
        {
            return Ok(Some(ExecutionResult::from(*exit_code)));
        }

        Ok(None)
    }

    /// Checks or terminates an in-process background job identified by its synthetic PID, whichever
    /// shell of this process started it.
    /// Never calls OS `kill()` on the synthetic PID.
    pub fn kill_synthetic_pid(
        &mut self,
        pid: sys::process::ProcessId,
        signal_zero: bool,
        signal: traps::TrapSignal,
    ) -> Result<SyntheticKillOutcome, error::Error> {
        if let Some(idx) = self.jobs.iter().position(|j| j.matches_pid(pid)) {
            if matches!(self.jobs[idx].state, JobState::Done) {
                return Ok(SyntheticKillOutcome::NoSuchProcess);
            }
            if let Some(done_result) = self.jobs[idx].poll_done()? {
                let job = self.jobs.remove(idx);
                if let Ok(exec_res) = done_result {
                    self.record_completed_job(&job, exec_res.exit_code);
                }
                return Ok(SyntheticKillOutcome::NoSuchProcess);
            }
        }

        let Some(job) = InternalJob::find_running(pid) else {
            return Ok(SyntheticKillOutcome::NoSuchProcess);
        };

        if signal_zero {
            return Ok(SyntheticKillOutcome::Ok);
        }

        let Some(exit_code) = internal_termination_exit_code(signal) else {
            return Ok(SyntheticKillOutcome::UnsupportedSignal(signal.to_string()));
        };

        job.kill(exit_code, signal);
        Ok(SyntheticKillOutcome::Ok)
    }

    /// Waits for all managed jobs to complete.
    pub async fn wait_all(&mut self) -> Result<Vec<Job>, error::Error> {
        for job in &mut self.jobs {
            // The caller wants the jobs, not their statuses: `wait` with no operands returns 0
            // whatever they were.
            let _ = job.wait().await?;
        }

        self.completed_pids.clear();
        Ok(self.sweep_completed_jobs())
    }

    /// Polls all managed jobs for completion.
    pub fn poll(&mut self) -> Result<Vec<JobResult>, error::Error> {
        let mut results = Vec::with_capacity(self.jobs.len());

        let mut i = 0;
        while i != self.jobs.len() {
            if let Some(result) = self.jobs[i].poll_done()? {
                let job = self.jobs.remove(i);
                if let Ok(exec_res) = &result {
                    self.record_completed_job(&job, exec_res.exit_code);
                }
                results.push((job, result));
            } else if matches!(self.jobs[i].state, JobState::Done) {
                // TODO(jobs): This is a workaround to remove jobs that are done but for which we
                // don't know what happened.
                results.push((self.jobs.remove(i), Ok(ExecutionResult::success())));
            } else {
                i += 1;
            }
        }

        Ok(results)
    }

    fn record_completed_job(&mut self, job: &Job, exit_code: ExecutionExitCode) {
        for &pid in &job.finished_pids {
            self.completed_pids.retain(|(existing, _)| *existing != pid);
            if self.completed_pids.len() >= MAX_COMPLETED_PIDS {
                self.completed_pids.pop_front();
            }
            self.completed_pids.push_back((pid, exit_code));
        }
    }

    fn sweep_completed_jobs(&mut self) -> Vec<Job> {
        let mut completed_jobs = vec![];

        let mut i = 0;
        while i != self.jobs.len() {
            if self.jobs[i].tasks.is_empty() {
                completed_jobs.push(self.jobs.remove(i));
            } else {
                i += 1;
            }
        }

        completed_jobs
    }
}

/// Represents the current execution state of a job.
#[derive(Clone)]
pub enum JobState {
    /// Unknown state.
    Unknown,
    /// The job is running.
    Running,
    /// The job is stopped.
    Stopped,
    /// The job has completed.
    Done,
}

impl Display for JobState {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Unknown => write!(f, "Unknown"),
            Self::Running => write!(f, "Running"),
            Self::Stopped => write!(f, "Stopped"),
            Self::Done => write!(f, "Done"),
        }
    }
}

/// Represents an annotation for a job.
#[derive(Clone)]
pub enum JobAnnotation {
    /// No annotation.
    None,
    /// The job is the current job.
    Current,
    /// The job is the previous job.
    Previous,
}

impl Display for JobAnnotation {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::None => write!(f, ""),
            Self::Current => write!(f, "+"),
            Self::Previous => write!(f, "-"),
        }
    }
}

/// Encapsulates a set of processes managed by the shell as a single unit.
pub struct Job {
    /// The tasks that make up the job.
    tasks: VecDeque<JobTask>,

    /// Native child PIDs collected from tasks as they finish.
    finished_pids: Vec<sys::process::ProcessId>,

    /// The annotation of the job (e.g., current, previous).
    annotation: JobAnnotation,

    /// The shell-internal ID of the job.
    pub id: usize,

    /// The command line of the job.
    pub command_line: String,

    /// The current operational state of the job.
    pub state: JobState,
}

impl Display for Job {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "[{}]{:3}{}\t{}",
            self.id, self.annotation, self.state, self.command_line
        )
    }
}

impl Job {
    /// Returns a new job object.
    ///
    /// # Arguments
    ///
    /// * `children` - The job's known child processes.
    /// * `command_line` - The command line of the job.
    /// * `state` - The current operational state of the job.
    pub(crate) fn new<I>(tasks: I, command_line: String, state: JobState) -> Self
    where
        I: IntoIterator<Item = JobTask>,
    {
        Self {
            id: 0,
            tasks: tasks.into_iter().collect(),
            finished_pids: Vec::new(),
            annotation: JobAnnotation::None,
            command_line,
            state,
        }
    }

    /// Returns a pid-style string for the job.
    pub fn to_pid_style_string(&self) -> String {
        let display_pid = self
            .representative_pid()
            .map_or(Cow::Borrowed("<pid unknown>"), |pid| {
                Cow::Owned(pid.to_string())
            });
        std::format!("[{}]{}\t{}", self.id, self.annotation, display_pid)
    }

    /// Returns the annotation of the job.
    pub fn annotation(&self) -> JobAnnotation {
        self.annotation.clone()
    }

    /// Returns the command name of the job.
    pub fn command_name(&self) -> &str {
        self.command_line
            .split_ascii_whitespace()
            .next()
            .unwrap_or_default()
    }

    /// Returns whether the job is the current job.
    pub const fn is_current(&self) -> bool {
        matches!(self.annotation, JobAnnotation::Current)
    }

    /// Returns whether the job is the previous job.
    pub const fn is_prev(&self) -> bool {
        matches!(self.annotation, JobAnnotation::Previous)
    }

    /// Polls whether the job has completed.
    pub fn poll_done(
        &mut self,
    ) -> Result<Option<Result<ExecutionResult, error::Error>>, error::Error> {
        let mut result: Option<Result<ExecutionResult, error::Error>> = None;

        tracing::debug!(target: trace_categories::JOBS, "Polling job {} for completion...", self.id);

        while !self.tasks.is_empty() {
            let task = &mut self.tasks[0];
            match task.poll() {
                Some(r) => {
                    if let Some(done_task) = self.tasks.remove(0) {
                        self.finished_pids.extend(done_task.pids());
                    }
                    result = Some(r);
                }
                None => {
                    return Ok(None);
                }
            }
        }

        tracing::debug!(target: trace_categories::JOBS, "Job {} has completed.", self.id);

        self.state = JobState::Done;

        Ok(result)
    }

    /// Waits for the job to complete.
    pub async fn wait(&mut self) -> Result<ExecutionResult, error::Error> {
        let mut result = ExecutionResult::success();

        while let Some(task) = self.tasks.front_mut() {
            match task.wait().await? {
                JobTaskWaitResult::Completed(execution_result) => {
                    result = execution_result;
                    if let Some(done_task) = self.tasks.pop_front() {
                        self.finished_pids.extend(done_task.pids());
                    }
                }
                JobTaskWaitResult::Stopped => {
                    self.state = JobState::Stopped;
                    return Ok(ExecutionResult::stopped());
                }
            }
        }

        self.state = JobState::Done;

        Ok(result)
    }

    /// Moves the job to execute in the background.
    pub fn move_to_background(&mut self) -> Result<(), error::Error> {
        self.continue_job()
    }

    /// Moves the job to execute in the foreground.
    pub fn move_to_foreground(&mut self) -> Result<(), error::Error> {
        // The job gets the terminal before it's continued, so that it doesn't find itself in the
        // background and stop again on reading from the terminal. (Without a terminal, as in a
        // script that enables job control, there's none to give it, and it's continued anyway.)
        if let Some(pgid) = self.own_process_group()
            && let Err(err) = sys::terminal::move_to_foreground(pgid)
        {
            tracing::debug!(target: trace_categories::JOBS, "not giving job {} the terminal: {err}", self.id);
        }

        self.continue_job()
    }

    /// Continues the job, and records it running.
    fn continue_job(&mut self) -> Result<(), error::Error> {
        if matches!(self.state, JobState::Stopped) {
            self.continue_processes()?;
            self.state = JobState::Running;
        } else {
            // As bash does for `fg`, continue it anyway: it may have been stopped without the
            // shell noticing yet (e.g., by reading from the terminal in the background).
            let _ = self.continue_processes();
        }

        Ok(())
    }

    /// Continues the job's stopped processes: all of its process group, if it has one.
    fn continue_processes(&self) -> Result<(), error::Error> {
        if let Some(pgid) = self.signalable_pgid() {
            sys::signal::continue_process_group(pgid)
        } else if let Some(pid) = self.signalable_pid() {
            sys::signal::continue_process(pid)
        } else {
            Err(error::ErrorKind::FailedToSendSignal.into())
        }
    }

    /// Checks whether the job can be signaled.
    pub fn check_signalable(&self) -> Result<(), error::Error> {
        if let Some(pgid) = self.signalable_pgid() {
            sys::signal::check_process_group_signalable(pgid)
        } else if let Some(pid) = self.signalable_pid() {
            sys::signal::check_signalable(pid)
        } else if !matches!(self.state, JobState::Done)
            && self.tasks.iter().any(JobTask::is_synthetic_task)
        {
            Ok(())
        } else {
            Err(error::ErrorKind::FailedToSendSignal.into())
        }
    }

    /// Kills the job: sends the signal to all of its process group, if it has one. A job sent
    /// SIGTERM or SIGHUP is also continued, so that it acts on it if it's stopped.
    ///
    /// # Arguments
    ///
    /// * `signal` - The signal to send to the job.
    pub fn kill(&mut self, signal: traps::TrapSignal) -> Result<(), error::Error> {
        if matches!(self.state, JobState::Done) || self.poll_done()?.is_some() {
            return Err(error::ErrorKind::FailedToSendSignal.into());
        }

        if self.tasks.iter().any(JobTask::is_synthetic_task) {
            let Some(exit_code) = internal_termination_exit_code(signal) else {
                return Err(error::ErrorKind::FailedToSendSignal.into());
            };
            self.abort_internal_tasks(exit_code, signal);
            return Ok(());
        }

        if let Some(pgid) = self.signalable_pgid() {
            sys::signal::kill_process_group(pgid, signal)?;
        } else if let Some(pid) = self.signalable_pid() {
            sys::signal::kill_process(pid, signal)?;
        } else {
            return Err(error::ErrorKind::FailedToSendSignal.into());
        }

        // As bash does, continue a stopped job sent SIGTERM or SIGHUP, so that it acts on it;
        // and one not known to be stopped, which may have stopped without the shell's noticing.
        if sys::signal::continue_stopped_on(signal) {
            self.continue_job()?;
        }

        Ok(())
    }

    /// Aborts all in-process tasks belonging to this job and marks them with `exit_code`.
    fn abort_internal_tasks(
        &self,
        exit_code: ExecutionExitCode,
        signal: traps::TrapSignal,
    ) {
        for task in &self.tasks {
            task.abort_internal(exit_code, signal);
        }
    }

    /// Returns a live process group ID safe to signal, or `None` if the job has already ended.
    fn signalable_pgid(&self) -> Option<sys::process::ProcessId> {
        if matches!(self.state, JobState::Done) {
            return None;
        }
        self.own_process_group()
    }

    /// Returns a live process ID safe to signal, or `None` if the job has already ended.
    fn signalable_pid(&self) -> Option<sys::process::ProcessId> {
        if matches!(self.state, JobState::Done) {
            return None;
        }
        self.tasks
            .back()
            .and_then(JobTask::live_pid)
            .or_else(|| self.tasks.iter().find_map(JobTask::live_pid))
    }

    /// Returns the process ID of the last task in the job, if it is a native child process.
    /// In bash, `$!` expands to the PID of the last command in an asynchronous pipeline.
    pub fn last_pid(&self) -> Option<sys::process::ProcessId> {
        self.tasks.back().and_then(JobTask::pid)
    }

    /// Returns whether any task in this job has the given process ID.
    pub fn matches_pid(&self, pid: sys::process::ProcessId) -> bool {
        self.tasks.iter().any(|task| task.matches_pid(pid)) || self.finished_pids.contains(&pid)
    }

    /// Tries to retrieve a "representative" pid for the job.
    pub fn representative_pid(&self) -> Option<sys::process::ProcessId> {
        self.last_pid()
            .or_else(|| self.tasks.iter().find_map(JobTask::pid))
    }

    /// Tries to retrieve the process group ID (PGID) of the job: that of its own process group,
    /// if it has one, or else its representative pid.
    pub fn process_group_id(&self) -> Option<sys::process::ProcessId> {
        self.own_process_group()
            .or_else(|| self.representative_pid())
    }

    /// Returns the job's own process group, if it has one: under job control, its processes
    /// run in a group of their own, which needn't be led by the first of them.
    fn own_process_group(&self) -> Option<sys::process::ProcessId> {
        self.tasks.iter().find_map(JobTask::pgid)
    }
}

/// Maps terminating signals to their standard `128 + signum` exit status for in-process jobs.
/// Returns `None` for signals that cannot be delivered to an in-process shell task (e.g. SIGSTOP).
#[cfg(unix)]
fn internal_termination_exit_code(signal: traps::TrapSignal) -> Option<ExecutionExitCode> {
    use nix::sys::signal::Signal;

    let traps::TrapSignal::Signal(sig) = signal else {
        return None;
    };
    match sig {
        Signal::SIGHUP
        | Signal::SIGINT
        | Signal::SIGQUIT
        | Signal::SIGABRT
        | Signal::SIGKILL
        | Signal::SIGPIPE
        | Signal::SIGALRM
        | Signal::SIGTERM => {
            let num = u8::try_from(sig as i32).ok()?;
            Some(ExecutionExitCode::from(128u8.saturating_add(num)))
        }
        _ => None,
    }
}

#[cfg(not(unix))]
fn internal_termination_exit_code(_signal: traps::TrapSignal) -> Option<ExecutionExitCode> {
    None
}
