//! Shell on demand (Windows, `[experimental] shell_on_demand`).
//!
//! - Dormant panes: a detached runtime shows the pane's history and holds no
//!   process; its first accepted input requests a `PaneWake`.
//! - Wake: one handler on the server loop starts the configured shell and
//!   forwards the queued input in order.
//! - Direct launches: resumed agents start as the pane's root process when the
//!   configured shell would run the same program (`launch_resolve`).
//! - Governor: shell starts are serialised and failure streaks cool down.
//! - Session references of a launch that never ran survive its exit.

use std::collections::{HashMap, VecDeque};
use std::time::{Duration, Instant};

use bytes::Bytes;

use super::App;
use crate::launch_resolve::{
    ConfiguredShell, LaunchDecision, Lookup, ShellProbeResult, SHELL_PROBE_TIMEOUT, SHELL_PROBE_TTL,
};
use crate::layout::PaneId;
use crate::terminal::TerminalId;

/// G1: a shell start is in flight until the shell is ready (see
/// `shell_ready`), it fails, or this long. Only a shell without a readiness
/// signal (a hung profile, a shell without the prompt hook that draws
/// nothing) waits the full time; see 04-implementation.md for the value.
pub(crate) const SHELL_START_IN_FLIGHT: Duration = Duration::from_secs(10);
/// G3: a failed pane is not attempted again sooner than this.
const FAILED_START_RETRY_DELAY: Duration = Duration::from_secs(1);
/// G4: this many failures within `FAILURE_WINDOW` start a cooldown.
const FAILURE_STREAK: usize = 3;
const FAILURE_WINDOW: Duration = Duration::from_secs(30);
const FAILURE_COOLDOWN: Duration = Duration::from_secs(30);
/// `pane exec` ends the replaced shell this long after its reply, so the
/// calling CLI reads the reply and exits before its shell is torn down (M3).
pub(crate) const PANE_EXEC_SHUTDOWN_DELAY: Duration = Duration::from_secs(1);
/// Time a timed-out probe gets to report after its own deadline (M2).
const PROBE_REPORT_GRACE: Duration = Duration::from_secs(2);
/// How often deferred resumes re-check the probe or governor.
const RESUME_RETRY_POLL: Duration = Duration::from_millis(250);

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum InFlight {
    Shell(TerminalId),
    Probe,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Permit {
    Go,
    WaitUntil(Instant),
}

/// Spawn governor (design section 8, G1-G5). Pure state with explicit time.
#[derive(Debug, Default)]
pub(crate) struct ShellGovernor {
    in_flight: Option<(InFlight, Instant)>,
    failures: VecDeque<Instant>,
    cooldown_until: Option<Instant>,
    cooldown_logged: bool,
    last_failure: HashMap<TerminalId, Instant>,
    attempts: u64,
}

impl ShellGovernor {
    /// May a shell start for `target` begin now? `ready` tells whether the
    /// in-flight shell is ready (which ends its window).
    pub(crate) fn permit(
        &mut self,
        now: Instant,
        target: Option<&TerminalId>,
        ready: impl Fn(&TerminalId) -> bool,
    ) -> Permit {
        self.settle(now, ready);
        if let Some(until) = self.cooldown_until.filter(|until| now < *until) {
            return Permit::WaitUntil(until);
        }
        if let Some(failed_at) = target.and_then(|target| self.last_failure.get(target)) {
            let retry_at = *failed_at + FAILED_START_RETRY_DELAY;
            if now < retry_at {
                return Permit::WaitUntil(retry_at);
            }
        }
        match &self.in_flight {
            Some((InFlight::Shell(_), started)) => {
                Permit::WaitUntil(*started + SHELL_START_IN_FLIGHT)
            }
            Some((InFlight::Probe, started)) => {
                Permit::WaitUntil(*started + crate::launch_resolve::SHELL_PROBE_TIMEOUT)
            }
            None => Permit::Go,
        }
    }

    fn settle(&mut self, now: Instant, ready: impl Fn(&TerminalId) -> bool) {
        let done = match &self.in_flight {
            Some((InFlight::Shell(target), started)) => {
                let timed_out = now >= *started + SHELL_START_IN_FLIGHT;
                let done = timed_out || ready(target);
                if done {
                    tracing::info!(
                        after_ms = now.saturating_duration_since(*started).as_millis() as u64,
                        timed_out,
                        "shell start settled"
                    );
                }
                done
            }
            Some((InFlight::Probe, started)) => {
                now >= *started + crate::launch_resolve::SHELL_PROBE_TIMEOUT
            }
            None => false,
        };
        if done {
            if matches!(self.in_flight, Some((InFlight::Shell(_), _))) {
                // The start survived its window: the failure streak is over.
                self.failures.clear();
            }
            self.in_flight = None;
        }
        if self.cooldown_until.is_some_and(|until| now >= until) {
            self.cooldown_until = None;
            self.cooldown_logged = false;
        }
    }

    pub(crate) fn started(&mut self, who: InFlight, now: Instant) {
        self.attempts += 1;
        if let InFlight::Shell(target) = &who {
            self.last_failure.remove(target);
        }
        self.in_flight = Some((who, now));
    }

    pub(crate) fn probe_finished(&mut self) {
        if matches!(self.in_flight, Some((InFlight::Probe, _))) {
            self.in_flight = None;
        }
    }

    /// Record a failed start (creation error, or an exit during startup, A3).
    /// Returns true when this failure starts a cooldown.
    pub(crate) fn failed(&mut self, target: Option<&TerminalId>, now: Instant) -> bool {
        if matches!(&self.in_flight, Some((InFlight::Shell(current), _)) if Some(current) == target)
        {
            self.in_flight = None;
        }
        if let Some(target) = target {
            self.last_failure.insert(target.clone(), now);
        }
        while self
            .failures
            .front()
            .is_some_and(|failed_at| now.duration_since(*failed_at) >= FAILURE_WINDOW)
        {
            self.failures.pop_front();
        }
        self.failures.push_back(now);
        if self.failures.len() >= FAILURE_STREAK {
            self.failures.clear();
            self.cooldown_until = Some(now + FAILURE_COOLDOWN);
            self.cooldown_logged = false;
            return true;
        }
        false
    }

    /// One log line per cooldown period, not per request (G4).
    fn take_cooldown_log(&mut self, now: Instant) -> Option<Instant> {
        let until = self.cooldown_until.filter(|until| now < *until)?;
        if self.cooldown_logged {
            return None;
        }
        self.cooldown_logged = true;
        Some(until)
    }

    #[cfg(test)]
    pub(crate) fn cooling_down(&self, now: Instant) -> bool {
        self.cooldown_until.is_some_and(|until| now < until)
    }

    #[cfg(test)]
    pub(crate) fn attempts(&self) -> u64 {
        self.attempts
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum LaunchKind {
    /// A program started as the pane root (direct exe or batch launcher).
    Direct,
    /// A configured shell started by a wake or a legacy resume.
    Shell,
}

/// What herdr started in a runtime, and whether its agent was ever observed.
#[derive(Debug, Clone)]
pub(crate) struct LaunchRecord {
    pub(crate) kind: LaunchKind,
    pub(crate) started_at: Instant,
    /// Set only by `AgentProcessDetected` from this runtime's detection (A1).
    pub(crate) seen_live: bool,
    /// The launch came from rule 2 (launcher-preserving plan) of 6.2.
    pub(crate) from_launcher_rule: bool,
}

/// Session references held by a terminal before an exit is published.
pub(crate) struct KeptRefs {
    session: Option<crate::agent_resume::PersistedAgentSession>,
    resume: Option<crate::agent_resume::ReportedAgentResume>,
    launch_argv: Option<Vec<String>>,
    early_shell_exit: bool,
}

pub(crate) enum DormantStartError {
    Busy,
    InvalidArgument,
    Input(String),
}

pub(crate) enum OnDemandResume {
    Started,
    Deferred,
    Legacy,
}

/// What a test can substitute for process creation. Unit tests never start a
/// real shell or program: without a hook every spawn fails.
#[cfg(test)]
pub(crate) type TestSpawn =
    Box<dyn FnMut(&SpawnRequest) -> std::io::Result<crate::terminal::TerminalRuntime>>;

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum SpawnRequest {
    Shell {
        pane_id: PaneId,
        history: Option<String>,
    },
    Direct {
        pane_id: PaneId,
        launch: crate::pane::DirectLaunchCommand,
        history: Option<String>,
    },
}

pub(crate) struct ShellOnDemand {
    pub(crate) enabled: bool,
    pub(crate) governor: ShellGovernor,
    wake_queue: VecDeque<(PaneId, u64)>,
    launches: HashMap<TerminalId, LaunchRecord>,
    probe: Option<(ShellProbeResult, Instant)>,
    probe_running: bool,
    resume_retry_at: Option<Instant>,
    queue_check_at: Option<Instant>,
    /// Shells replaced by `pane exec`, ended at the paired time (M3).
    retired: Vec<(Instant, crate::terminal::TerminalRuntime)>,
    /// When the running probe started; a probe past its deadline counts as
    /// unanswered (M2).
    probe_started_at: Option<Instant>,
    /// The screen a woken shell started with, to tell a shell that never
    /// showed anything from one that was told to `exit` (review m2).
    shell_screen_at_start: HashMap<TerminalId, String>,
    #[cfg(test)]
    pub(crate) test_spawn: Option<TestSpawn>,
    #[cfg(test)]
    pub(crate) test_probe: Option<fn(&str, Vec<String>) -> ShellProbeResult>,
    /// Fake pane-shell environment for the `cmd.exe` search (F3).
    #[cfg(test)]
    pub(crate) test_cmd_env: Option<Vec<(String, String)>>,
    /// Fake process snapshots for `pane exec`, one answer per call.
    #[cfg(test)]
    pub(crate) test_process_views: VecDeque<Option<crate::platform::PaneExecProcessView>>,
}

impl ShellOnDemand {
    pub(crate) fn new(enabled: bool) -> Self {
        Self {
            enabled,
            governor: ShellGovernor::default(),
            wake_queue: VecDeque::new(),
            launches: HashMap::new(),
            probe: None,
            probe_running: false,
            resume_retry_at: None,
            queue_check_at: None,
            retired: Vec::new(),
            probe_started_at: None,
            shell_screen_at_start: HashMap::new(),
            #[cfg(test)]
            test_spawn: None,
            #[cfg(test)]
            test_probe: None,
            #[cfg(test)]
            test_cmd_env: None,
            #[cfg(test)]
            test_process_views: VecDeque::new(),
        }
    }

    /// Config reload: apply the flag and drop the probe cache (design 5.2).
    pub(crate) fn reload(&mut self, enabled: bool) {
        self.enabled = enabled;
        self.probe = None;
    }

    pub(crate) fn take_resume_retry(&mut self) -> Option<Instant> {
        self.resume_retry_at.take()
    }

    fn defer_resume(&mut self, until: Instant) {
        self.resume_retry_at = Some(self.resume_retry_at.map_or(until, |at| at.min(until)));
    }

    #[cfg(test)]
    pub(crate) fn launch_record(&self, terminal_id: &TerminalId) -> Option<&LaunchRecord> {
        self.launches.get(terminal_id)
    }

    #[cfg(test)]
    pub(crate) fn queued_wakes(&self) -> usize {
        self.wake_queue.len()
    }
}

fn wake_failure_notice(err: &str) -> String {
    format!("could not start shell: {err} · press a key to retry")
}

impl App {
    /// Whether panes start PowerShell with herdr's prompt hook, which reports
    /// the cwd as OSC 9;9 each time the prompt is drawn.
    fn shell_has_prompt_hook(&self) -> bool {
        crate::pane::uses_windows_powershell_pane_shell(crate::pane::PaneShellConfig::new(
            &self.state.default_shell,
            self.state.shell_mode,
        ))
    }

    /// Whether a woken shell finished starting (canary F1, review m2, R-1).
    /// Used both to end the G1 window and by A3 to tell a failed start from a
    /// shell the user closed. ConPTY's own setup bytes (mode switches, a
    /// clear or repaint) must not count.
    fn shell_showed_output(&self, terminal_id: &TerminalId) -> bool {
        shell_ready(
            self.terminal_runtimes.get(terminal_id),
            self.shell_has_prompt_hook(),
            self.shell_on_demand.shell_screen_at_start.get(terminal_id),
        )
    }

    fn governor_permit(&mut self, now: Instant, target: Option<&TerminalId>) -> Permit {
        let prompt_hook = self.shell_has_prompt_hook();
        let runtimes = &self.terminal_runtimes;
        let start_screens = &self.shell_on_demand.shell_screen_at_start;
        let permit = self
            .shell_on_demand
            .governor
            .permit(now, target, |terminal_id| {
                let runtime = runtimes.get(terminal_id);
                let ready = shell_ready(runtime, prompt_hook, start_screens.get(terminal_id));
                if ready {
                    tracing::info!(
                        terminal = %terminal_id,
                        prompt_seen = runtime.is_some_and(|runtime| runtime.shell_prompt_seen()),
                        dormant = runtime.is_some_and(|runtime| runtime.is_detached()),
                        closed = runtime.is_none(),
                        "shell start ready"
                    );
                }
                ready
            });
        if let Some(until) = self.shell_on_demand.governor.take_cooldown_log(now) {
            tracing::warn!(
                cooldown_secs = until.saturating_duration_since(now).as_secs(),
                "shell starts failed repeatedly; pausing shell starts"
            );
        }
        permit
    }

    fn spawn_for_request(
        &mut self,
        request: &SpawnRequest,
        rows: u16,
        cols: u16,
        cwd: std::path::PathBuf,
        launch_env: &crate::pane::PaneLaunchEnv,
        base_env: Option<&[(String, String)]>,
    ) -> std::io::Result<crate::terminal::TerminalRuntime> {
        #[cfg(test)]
        {
            let _ = (rows, cols, cwd, launch_env, base_env);
            match self.shell_on_demand.test_spawn.as_mut() {
                Some(spawn) => spawn(request),
                None => Err(std::io::Error::other(
                    "unit tests never start real processes",
                )),
            }
        }
        #[cfg(not(test))]
        match request {
            SpawnRequest::Shell { pane_id, history } => {
                crate::terminal::TerminalRuntime::spawn_with_initial_history(
                    *pane_id,
                    rows,
                    cols,
                    cwd,
                    self.state.pane_scrollback_limit_bytes,
                    self.state.host_terminal_theme,
                    self.pane_host_terminal_appearance(),
                    crate::pane::PaneShellConfig::new(
                        &self.state.default_shell,
                        self.state.shell_mode,
                    ),
                    launch_env,
                    history.as_deref(),
                    self.event_tx.clone(),
                    self.render_notify.clone(),
                    self.render_dirty.clone(),
                )
            }
            SpawnRequest::Direct {
                pane_id,
                launch,
                history,
            } => crate::terminal::TerminalRuntime::spawn_direct_launch(
                *pane_id,
                rows,
                cols,
                cwd,
                launch,
                base_env,
                launch_env,
                history.as_deref(),
                self.state.pane_scrollback_limit_bytes,
                self.state.host_terminal_theme,
                self.pane_host_terminal_appearance(),
                self.event_tx.clone(),
                self.render_notify.clone(),
                self.render_dirty.clone(),
            ),
        }
    }

    fn request_render(&self) {
        self.render_dirty.request_generic();
        self.render_notify.notify_one();
    }

    // --- Wake (C2) ---------------------------------------------------------

    /// `PaneWake`: start the dormant pane's shell, or queue the wake behind
    /// the governor. Events for a runtime that is no longer installed are
    /// ignored (A6).
    pub(crate) fn handle_pane_wake(&mut self, pane_id: PaneId, generation: u64, now: Instant) {
        if !self.detached_generation_matches(pane_id, generation) {
            return;
        }
        // m4: de-duplicate per runtime, not per pane.
        if self
            .shell_on_demand
            .wake_queue
            .iter()
            .any(|entry| *entry == (pane_id, generation))
        {
            return;
        }
        self.shell_on_demand
            .wake_queue
            .push_back((pane_id, generation));
        self.run_shell_on_demand_queue(now);
    }

    fn detached_generation_matches(&self, pane_id: PaneId, generation: u64) -> bool {
        self.find_pane(pane_id)
            .and_then(|(_, pane)| self.terminal_runtimes.get(&pane.attached_terminal_id))
            .and_then(|runtime| runtime.detached_generation())
            == Some(generation)
    }

    /// Process queued wakes in FIFO order while the governor permits.
    pub(crate) fn run_shell_on_demand_queue(&mut self, now: Instant) -> bool {
        let mut changed = false;
        while let Some(&(pane_id, generation)) = self.shell_on_demand.wake_queue.front() {
            if !self.detached_generation_matches(pane_id, generation) {
                self.shell_on_demand.wake_queue.pop_front();
                continue;
            }
            let terminal_id = self
                .find_pane(pane_id)
                .map(|(_, pane)| pane.attached_terminal_id.clone());
            match self.governor_permit(now, terminal_id.as_ref()) {
                Permit::Go => {
                    self.shell_on_demand.wake_queue.pop_front();
                    changed |= self.start_woken_shell(pane_id, now);
                }
                Permit::WaitUntil(until) => {
                    // Re-check often enough to notice first output early.
                    self.shell_on_demand.queue_check_at = Some(until.min(now + RESUME_RETRY_POLL));
                    break;
                }
            }
        }
        changed
    }

    /// Next time the wake queue needs the server loop.
    pub(crate) fn shell_on_demand_deadline(&self) -> Option<Instant> {
        let queue = self
            .shell_on_demand
            .queue_check_at
            .filter(|_| !self.shell_on_demand.wake_queue.is_empty());
        let retired = self.shell_on_demand.retired.iter().map(|(at, _)| *at).min();
        match (queue, retired) {
            (Some(a), Some(b)) => Some(a.min(b)),
            (a, b) => a.or(b),
        }
    }

    /// Server-loop tick: run queued wakes whose time has come.
    pub(crate) fn run_shell_on_demand_deadline(&mut self, now: Instant) -> bool {
        if self
            .shell_on_demand_deadline()
            .is_none_or(|deadline| now < deadline)
        {
            return false;
        }
        let mut changed = false;
        let (due, kept): (Vec<_>, Vec<_>) = std::mem::take(&mut self.shell_on_demand.retired)
            .into_iter()
            .partition(|(at, _)| *at <= now);
        self.shell_on_demand.retired = kept;
        for (_, runtime) in due {
            runtime.shutdown();
            changed = true;
        }
        if self
            .shell_on_demand
            .queue_check_at
            .is_some_and(|at| at <= now)
        {
            self.shell_on_demand.queue_check_at = None;
            changed |= self.run_shell_on_demand_queue(now);
        }
        changed
    }

    fn start_woken_shell(&mut self, pane_id: PaneId, now: Instant) -> bool {
        let Some((ws_idx, pane)) = self.find_pane(pane_id) else {
            return false;
        };
        let terminal_id = pane.attached_terminal_id.clone();
        let Some(cwd) = self
            .state
            .terminals
            .get(&terminal_id)
            .map(|terminal| terminal.cwd.clone())
        else {
            return false;
        };
        let Some(detached) = self.terminal_runtimes.get(&terminal_id) else {
            return false;
        };
        if !detached.is_detached() {
            return false;
        }
        let history = detached.snapshot_history();
        let (rows, cols) = detached.current_size();
        let Some(launch_env) = self.pane_launch_env(ws_idx, pane_id, Vec::new()) else {
            return false;
        };
        let request = SpawnRequest::Shell { pane_id, history };
        match self.spawn_for_request(&request, rows, cols, cwd, &launch_env, None) {
            Ok(runtime) => {
                // Same server-loop event: no input can be accepted between
                // draining the queue and installing the shell (S7).
                let queued = self
                    .terminal_runtimes
                    .get(&terminal_id)
                    .map(|detached| detached.take_detached_input())
                    .unwrap_or_default();
                let input: Vec<u8> = queued
                    .iter()
                    .flat_map(|bytes| bytes.iter().copied())
                    .collect();
                if !input.is_empty() {
                    if let Err(err) = runtime.try_send_bytes(Bytes::from(input)) {
                        tracing::warn!(pane = pane_id.raw(), err = %err, "failed to forward queued input to woken shell");
                    }
                }
                self.shell_on_demand
                    .shell_screen_at_start
                    .insert(terminal_id.clone(), runtime.visible_text());
                self.terminal_runtimes.insert(terminal_id.clone(), runtime);
                self.shell_on_demand
                    .governor
                    .started(InFlight::Shell(terminal_id.clone()), now);
                self.shell_on_demand.launches.insert(
                    terminal_id,
                    LaunchRecord {
                        kind: LaunchKind::Shell,
                        started_at: now,
                        seen_live: false,
                        from_launcher_rule: false,
                    },
                );
                // Waking changes nothing that is persisted, so no save.
                self.request_render();
                true
            }
            Err(err) => {
                tracing::warn!(pane = pane_id.raw(), err = %err, "failed to start shell for dormant pane");
                if let Some(detached) = self.terminal_runtimes.get(&terminal_id) {
                    detached.fail_detached_wake(wake_failure_notice(&err.to_string()));
                }
                self.shell_on_demand
                    .governor
                    .failed(Some(&terminal_id), now);
                self.request_render();
                true
            }
        }
    }

    // --- Dormant transitions (C1, C4.4) -------------------------------------

    /// Replace the pane's runtime with a detached one that keeps its history.
    fn install_dormant_runtime(
        &mut self,
        pane_id: PaneId,
        notice: Option<String>,
        exit_line: bool,
    ) -> bool {
        let Some((ws_idx, pane)) = self.find_pane(pane_id) else {
            return false;
        };
        let terminal_id = pane.attached_terminal_id.clone();
        let previous = self.terminal_runtimes.get(&terminal_id);
        let mut history = previous.and_then(|runtime| runtime.snapshot_history());
        if exit_line {
            let mut text = history.take().unwrap_or_default();
            if !text.is_empty() && !text.ends_with('\n') {
                text.push_str("\r\n");
            }
            // ChildExitReason carries no exit code, so the line names none.
            text.push_str("\x1b[0m[process exited]\r\n");
            history = Some(text);
        }
        let (rows, cols) = previous
            .map(|runtime| runtime.current_size())
            .unwrap_or_else(|| {
                self.state
                    .new_pane_size(crate::ui::NewPanePlacement::Existing {
                        ws_idx,
                        pane: pane_id,
                    })
            });
        match crate::terminal::TerminalRuntime::detached(
            pane_id,
            rows,
            cols,
            self.state.pane_scrollback_limit_bytes,
            self.state.host_terminal_theme,
            self.pane_host_terminal_appearance(),
            history.as_deref(),
            notice,
            self.event_tx.clone(),
        ) {
            Ok(runtime) => {
                self.terminal_runtimes.insert(terminal_id, runtime);
                self.request_render();
                true
            }
            Err(err) => {
                tracing::warn!(pane = pane_id.raw(), err = %err, "failed to build dormant pane");
                false
            }
        }
    }

    /// `respawn_shell_for_launch_pane` with shell on demand: the pane becomes
    /// dormant instead of starting a shell. The agent identity is cleared as
    /// upstream does, except for a launch whose agent never ran (A1, A2, I5).
    pub(crate) fn respawn_dormant_for_launch_pane(
        &mut self,
        pane_id: PaneId,
        focus_pane: bool,
    ) -> bool {
        let Some((ws_idx, pane)) = self.find_pane(pane_id) else {
            return false;
        };
        let terminal_id = pane.attached_terminal_id.clone();
        let record = self.shell_on_demand.launches.remove(&terminal_id);
        let exited = self
            .terminal_runtimes
            .get(&terminal_id)
            .is_some_and(|runtime| !runtime.is_detached());
        let never_live = record.as_ref().is_some_and(|record| !record.seen_live);
        let mut notice = None;
        if let Some(terminal) = self.state.terminals.get_mut(&terminal_id) {
            if never_live {
                let session = terminal.persisted_agent_session.clone();
                let resume = terminal.reported_resume().cloned();
                let launch_argv = terminal.launch_argv.clone();
                terminal.clear_agent_runtime_identity_after_respawn();
                terminal.persisted_agent_session = session.clone();
                if let Some(resume) = resume {
                    terminal.restore_reported_resume(resume);
                }
                terminal.launch_argv = launch_argv.clone();
                if record
                    .as_ref()
                    .is_some_and(|record| record.from_launcher_rule)
                {
                    // A9: a rebuilt launcher that did not start the agent is
                    // not tried again; the next restart uses the official plan.
                    terminal.launch_argv = None;
                    append_session_ref_ledger(&serde_json::json!({
                        "pane": pane_id.raw(),
                        "cwd": terminal.cwd.display().to_string(),
                        "agent": session.as_ref().map(|session| session.agent.clone()),
                        "session": session.as_ref().map(|session| session.session_ref.value.clone()),
                        "argv": launch_argv,
                        "reason": "launcher plan exited before its agent ran; launch_argv dropped, session kept",
                    }));
                }
                if let Some(session) = &session {
                    notice = Some(format!(
                        "resume exited · session {} kept · retried at next restart or with: herdr pane exec",
                        session.session_ref.value
                    ));
                }
            } else {
                terminal.clear_agent_runtime_identity_after_respawn();
            }
        }
        if !self.install_dormant_runtime(pane_id, notice, exited) {
            // m5: never close a pane whose launch ended; keep the dead runtime
            // and its references and show why no shell follows.
            if let Some(terminal) = self.state.terminals.get_mut(&terminal_id) {
                terminal.restore_error =
                    Some("could not prepare the pane after its program exited".into());
            }
            self.schedule_session_save();
            return true;
        }
        // Unlike upstream's respawned shell, a dormant pane has nothing to
        // interact with until input arrives, so its exit never moves the
        // user's view. With shell on demand every restored agent pane exits
        // through here, including panes in background tabs and workspaces.
        let _ = (ws_idx, focus_pane);
        self.schedule_session_save();
        true
    }

    // --- Exit handling hooks (A1, A3, A4) ------------------------------------

    /// A4: a `PaneDied` whose installed runtime is detached or still running
    /// belongs to a runtime that was replaced; ignore it.
    pub(crate) fn shell_on_demand_exit_is_stale(&self, pane_id: PaneId) -> bool {
        self.find_pane(pane_id)
            .and_then(|(_, pane)| self.terminal_runtimes.get(&pane.attached_terminal_id))
            .is_some_and(|runtime| runtime.is_detached() || runtime.child_running() == Some(true))
    }

    /// Before an exit is published: remember the references of a launch whose
    /// agent never ran, and whether a shell start failed during startup (A3).
    pub(crate) fn capture_launch_refs(
        &mut self,
        pane_id: PaneId,
        now: Instant,
    ) -> Option<KeptRefs> {
        let (_, pane) = self.find_pane(pane_id)?;
        let terminal_id = pane.attached_terminal_id.clone();
        let record = self.shell_on_demand.launches.get(&terminal_id)?.clone();
        // A3 with review m2 and recheck R-1: a shell that exits before drawing
        // anything failed to start, however long it took. A shell that showed
        // its prompt and was told to `exit` closes as upstream does.
        let early_shell_exit =
            record.kind == LaunchKind::Shell && !self.shell_showed_output(&terminal_id);
        if early_shell_exit {
            tracing::warn!(
                pane = pane_id.raw(),
                after_ms = now.saturating_duration_since(record.started_at).as_millis() as u64,
                "woken shell exited without output; keeping the pane dormant"
            );
        }
        self.shell_on_demand
            .shell_screen_at_start
            .remove(&terminal_id);
        if record.seen_live && !early_shell_exit {
            return None;
        }
        let terminal = self.state.terminals.get(&terminal_id)?;
        Some(KeptRefs {
            session: terminal.persisted_agent_session.clone(),
            resume: terminal.reported_resume().cloned(),
            launch_argv: terminal.launch_argv.clone(),
            early_shell_exit,
        })
    }

    /// After the exit was published: put the references back (A1), and turn a
    /// shell that died during startup into a failed start (A3). Returns true
    /// when the exit was fully handled here.
    pub(crate) fn finish_launch_exit(
        &mut self,
        pane_id: PaneId,
        kept: KeptRefs,
        now: Instant,
    ) -> bool {
        let Some((_, pane)) = self.find_pane(pane_id) else {
            return false;
        };
        let terminal_id = pane.attached_terminal_id.clone();
        if let Some(terminal) = self.state.terminals.get_mut(&terminal_id) {
            if terminal.persisted_agent_session.is_none() {
                terminal.persisted_agent_session = kept.session;
            }
            if terminal.reported_resume().is_none() {
                if let Some(resume) = kept.resume {
                    terminal.restore_reported_resume(resume);
                }
            }
            if terminal.launch_argv.is_none() {
                terminal.launch_argv = kept.launch_argv;
            }
        }
        if !kept.early_shell_exit {
            return false;
        }
        self.shell_on_demand.launches.remove(&terminal_id);
        self.shell_on_demand
            .governor
            .failed(Some(&terminal_id), now);
        if let Some(terminal) = self.state.terminals.get_mut(&terminal_id) {
            terminal.pending_agent_resume_plan = None;
            terminal.respawn_shell_on_exit = false;
        }
        let handled = self.install_dormant_runtime(
            pane_id,
            Some(wake_failure_notice("it exited during startup")),
            true,
        );
        if handled {
            self.schedule_session_save();
        }
        handled
    }

    /// `AgentProcessDetected` from the pane's own runtime marks its launch live.
    pub(crate) fn note_agent_process_detected(&mut self, pane_id: PaneId) {
        let Some((_, pane)) = self.find_pane(pane_id) else {
            return;
        };
        let terminal_id = pane.attached_terminal_id.clone();
        if let Some(record) = self.shell_on_demand.launches.get_mut(&terminal_id) {
            record.seen_live = true;
        }
    }

    // --- Launch resolution (C3) ----------------------------------------------

    /// What the configured shell would run for `name`, or `None` while a probe
    /// has to answer first (one is then requested).
    pub(crate) fn shell_on_demand_lookup(
        &mut self,
        name: &str,
        cwd: &std::path::Path,
        now: Instant,
    ) -> Option<Lookup> {
        let shell = crate::pane::pane_shell(&self.state.default_shell);
        match crate::launch_resolve::classify_configured_shell(&shell) {
            ConfiguredShell::Unsupported => Some(Lookup::Unavailable),
            ConfiguredShell::Cmd => Some(crate::launch_resolve::search_cmd_path_in_env(
                name,
                cwd,
                &self.cmd_pane_shell_env(),
                |path| path.is_file(),
            )),
            ConfiguredShell::PowerShell => {
                self.expire_stuck_probe(&shell, now);
                if let Some((result, at)) = &self.shell_on_demand.probe {
                    if result.shell == shell && now.duration_since(*at) < SHELL_PROBE_TTL {
                        if let Some(lookup) = result.lookup(name) {
                            return Some(lookup);
                        }
                    }
                }
                self.request_shell_probe(shell, name, now);
                None
            }
        }
    }

    /// The environment a `cmd.exe` pane shell starts with (registry values
    /// over the server's own, as portable-pty builds it), so the search sees
    /// the `PATH` the pane would (F3).
    fn cmd_pane_shell_env(&self) -> Vec<(String, String)> {
        #[cfg(test)]
        if let Some(env) = &self.shell_on_demand.test_cmd_env {
            return env.clone();
        }
        crate::pane::pane_shell_environment(&crate::pane::PaneLaunchEnv::default())
    }

    /// M2: a probe that has not reported by its deadline (plus a grace for the
    /// kill) counts as unanswered, so its names resolve to the typed path.
    fn expire_stuck_probe(&mut self, shell: &str, now: Instant) {
        let stuck = self.shell_on_demand.probe_running
            && self
                .shell_on_demand
                .probe_started_at
                .is_some_and(|at| now >= at + SHELL_PROBE_TIMEOUT + PROBE_REPORT_GRACE);
        if !stuck {
            return;
        }
        tracing::warn!(shell, "shell probe did not report; launches keep the shell");
        self.shell_on_demand.probe_running = false;
        self.shell_on_demand.probe_started_at = None;
        self.shell_on_demand.governor.probe_finished();
        self.shell_on_demand.probe = Some((
            ShellProbeResult {
                shell: shell.to_string(),
                names: Vec::new(),
                answer: Err("shell probe did not report before its deadline".into()),
            },
            now,
        ));
    }

    fn request_shell_probe(&mut self, shell: String, name: &str, now: Instant) {
        if self.shell_on_demand.probe_running {
            return;
        }
        if self.governor_permit(now, None) != Permit::Go {
            return;
        }
        let mut names: Vec<String> = self
            .state
            .terminals
            .values()
            .filter_map(|terminal| terminal.pending_agent_resume_plan.as_ref())
            .filter_map(|plan| plan.argv.first().cloned())
            .chain(std::iter::once(name.to_string()))
            .collect();
        names.sort_by_key(|name| name.to_ascii_lowercase());
        names.dedup_by(|a, b| a.eq_ignore_ascii_case(b));
        self.shell_on_demand.probe_running = true;
        self.shell_on_demand.probe_started_at = Some(now);
        self.shell_on_demand.governor.started(InFlight::Probe, now);
        #[cfg(test)]
        {
            let probe =
                self.shell_on_demand
                    .test_probe
                    .unwrap_or(|shell, names| ShellProbeResult {
                        shell: shell.to_string(),
                        names,
                        answer: Err("unit tests never start a real shell probe".into()),
                    });
            let result = probe(&shell, names);
            let _ = self
                .event_tx
                .try_send(crate::events::AppEvent::ShellProbeFinished(result));
        }
        #[cfg(not(test))]
        {
            let event_tx = self.event_tx.clone();
            let spawned = crate::thread_spawn::spawn_named("herdr-shell-probe", move || {
                let result = crate::launch_resolve::run_shell_probe_blocking(&shell, names);
                let _ = event_tx.blocking_send(crate::events::AppEvent::ShellProbeFinished(result));
            });
            if let Err(err) = spawned {
                tracing::warn!(err = %err, "failed to start shell probe thread");
                self.shell_on_demand.probe_running = false;
                self.shell_on_demand.governor.probe_finished();
            }
        }
    }

    pub(crate) fn handle_shell_probe_finished(&mut self, result: ShellProbeResult, now: Instant) {
        self.shell_on_demand.probe_running = false;
        self.shell_on_demand.probe_started_at = None;
        self.shell_on_demand.governor.probe_finished();
        self.shell_on_demand.probe = Some((result, now));
        // Deferred resumes can run now.
        self.pending_agent_resume_deadline = Some(now);
    }

    /// Decide and, when possible, perform a direct resume (design 6.1).
    // Resume start threads pane identity, geometry and launch context together.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn start_pending_agent_resume_on_demand(
        &mut self,
        pane_id: PaneId,
        terminal_id: &TerminalId,
        cwd: &std::path::Path,
        plan: &crate::agent_resume::AgentResumePlan,
        rows: u16,
        cols: u16,
        launch_env: &crate::pane::PaneLaunchEnv,
        now: Instant,
    ) -> OnDemandResume {
        let Some(program) = plan.argv.first() else {
            return OnDemandResume::Legacy;
        };
        let decision = match self.shell_on_demand_lookup(program, cwd, now) {
            Some(lookup) => crate::launch_resolve::decide_launch(
                &plan.argv,
                &lookup,
                std::env::var("ComSpec").ok().as_deref(),
            ),
            None => {
                self.shell_on_demand.defer_resume(now + RESUME_RETRY_POLL);
                return OnDemandResume::Deferred;
            }
        };
        if let Some(launch) = direct_launch_command(&decision) {
            let base_env = self
                .shell_on_demand
                .probe
                .as_ref()
                .and_then(|(result, _)| result.env().map(<[_]>::to_vec));
            let request = SpawnRequest::Direct {
                pane_id,
                launch,
                history: None,
            };
            match self.spawn_for_request(
                &request,
                rows,
                cols,
                cwd.to_path_buf(),
                launch_env,
                base_env.as_deref(),
            ) {
                Ok(runtime) => {
                    self.terminal_runtimes.insert(terminal_id.clone(), runtime);
                    let from_launcher_rule = self
                        .state
                        .terminals
                        .get(terminal_id)
                        .is_some_and(|terminal| is_launcher_rule_plan(terminal, plan));
                    if let Some(terminal) = self.state.terminals.get_mut(terminal_id) {
                        terminal.pending_agent_resume_plan = None;
                        terminal.launch_argv = Some(plan.argv.clone());
                        terminal.respawn_shell_on_exit = true;
                    }
                    self.shell_on_demand.launches.insert(
                        terminal_id.clone(),
                        LaunchRecord {
                            kind: LaunchKind::Direct,
                            started_at: now,
                            seen_live: false,
                            from_launcher_rule,
                        },
                    );
                    tracing::info!(
                        pane = pane_id.raw(),
                        kind = %decision.label(),
                        program = decision.program_path().unwrap_or_default(),
                        "started agent resume without a shell"
                    );
                    return OnDemandResume::Started;
                }
                Err(err) => {
                    // Nothing ran: fall back to the shell once (design 6.1, S18).
                    tracing::warn!(
                        pane = pane_id.raw(),
                        err = %err,
                        "direct resume could not be created; using the shell"
                    );
                }
            }
        }
        // Legacy path: a shell start, serialised behind wakes (G1, G2).
        if !self.shell_on_demand.wake_queue.is_empty() {
            self.shell_on_demand.defer_resume(now + RESUME_RETRY_POLL);
            return OnDemandResume::Deferred;
        }
        match self.governor_permit(now, Some(terminal_id)) {
            Permit::Go => OnDemandResume::Legacy,
            Permit::WaitUntil(until) => {
                self.shell_on_demand
                    .defer_resume(until.min(now + RESUME_RETRY_POLL));
                OnDemandResume::Deferred
            }
        }
    }

    /// `agent start` on a dormant pane (design 6.3 with A5): start the agent
    /// directly when the configured shell would run the same program; otherwise
    /// queue the typed command as the only content of the wake queue.
    pub(crate) fn start_agent_on_dormant_pane(
        &mut self,
        ws_idx: usize,
        pane_id: PaneId,
        terminal_id: &TerminalId,
        argv: &[String],
        now: Instant,
    ) -> Result<(), DormantStartError> {
        let Some(runtime) = self.terminal_runtimes.get(terminal_id) else {
            return Err(DormantStartError::Busy);
        };
        if !runtime.is_detached() || runtime.detached_wake_pending() {
            return Err(DormantStartError::Busy);
        }
        let history = runtime.snapshot_history();
        let (rows, cols) = runtime.current_size();
        let Some(cwd) = self
            .state
            .terminals
            .get(terminal_id)
            .map(|terminal| terminal.cwd.clone())
        else {
            return Err(DormantStartError::Busy);
        };
        let launch_env = self
            .pane_launch_env(ws_idx, pane_id, Vec::new())
            .ok_or(DormantStartError::Busy)?;
        // Without a cached answer this launch keeps the shell; it never waits.
        let lookup = argv
            .first()
            .and_then(|program| self.shell_on_demand_lookup(program, &cwd, now))
            .unwrap_or(Lookup::Unavailable);
        let decision = crate::launch_resolve::decide_launch(
            argv,
            &lookup,
            std::env::var("ComSpec").ok().as_deref(),
        );
        if let Some(launch) = direct_launch_command(&decision) {
            let base_env = self
                .shell_on_demand
                .probe
                .as_ref()
                .and_then(|(result, _)| result.env().map(<[_]>::to_vec));
            let request = SpawnRequest::Direct {
                pane_id,
                launch,
                history,
            };
            match self.spawn_for_request(
                &request,
                rows,
                cols,
                cwd,
                &launch_env,
                base_env.as_deref(),
            ) {
                Ok(runtime) => {
                    self.terminal_runtimes.insert(terminal_id.clone(), runtime);
                    if let Some(terminal) = self.state.terminals.get_mut(terminal_id) {
                        terminal.launch_argv = Some(argv.to_vec());
                        terminal.respawn_shell_on_exit = true;
                    }
                    self.shell_on_demand.launches.insert(
                        terminal_id.clone(),
                        LaunchRecord {
                            kind: LaunchKind::Direct,
                            started_at: now,
                            seen_live: false,
                            from_launcher_rule: false,
                        },
                    );
                    self.request_render();
                    return Ok(());
                }
                Err(err) => {
                    tracing::warn!(pane = pane_id.raw(), err = %err, "direct agent start could not be created; using the shell");
                }
            }
        }
        let shell_name = crate::pane::pane_shell(&self.state.default_shell)
            .rsplit(['\\', '/'])
            .next()
            .unwrap_or_default()
            .to_string();
        let command = crate::platform::interactive_shell_command(argv, &shell_name)
            .ok_or(DormantStartError::InvalidArgument)?;
        let runtime = self
            .terminal_runtimes
            .get(terminal_id)
            .ok_or(DormantStartError::Busy)?;
        let bytes = super::api_helpers::encode_api_submission(runtime, &command);
        runtime
            .try_send_bytes(Bytes::from(bytes))
            .map_err(|err| DormantStartError::Input(err.to_string()))
    }

    // --- pane exec (C5, A4, A13) --------------------------------------------

    fn pane_exec_process_view(
        &mut self,
        child_pid: u32,
        caller_pid: u32,
    ) -> Option<crate::platform::PaneExecProcessView> {
        #[cfg(test)]
        {
            let _ = (child_pid, caller_pid);
            self.shell_on_demand
                .test_process_views
                .pop_front()
                .flatten()
        }
        #[cfg(not(test))]
        {
            crate::platform::pane_exec_process_view(child_pid, caller_pid)
        }
    }

    /// `pane exec`: make `argv` the pane's root process (design section 7).
    /// Every refusal and spawn failure leaves the pane as it was (I7, S23).
    pub(crate) fn pane_exec(
        &mut self,
        params: crate::api::schema::PaneExecParams,
        now: Instant,
    ) -> Result<(), PaneExecError> {
        if !self.shell_on_demand.enabled {
            return Err(PaneExecError::new(
                "unsupported",
                "pane exec needs [experimental] shell_on_demand on Windows",
            ));
        }
        if params.argv.is_empty() || params.argv.iter().any(|arg| arg.contains('\0')) {
            return Err(PaneExecError::new(
                "invalid_params",
                "argv must be non-empty and contain no NUL",
            ));
        }
        let Some((ws_idx, pane_id)) = self.parse_pane_id(&params.pane_id) else {
            return Err(PaneExecError::new(
                "pane_not_found",
                format!("pane {} not found", params.pane_id),
            ));
        };
        let Some((_, pane)) = self.find_pane(pane_id) else {
            return Err(PaneExecError::new(
                "pane_not_found",
                format!("pane {} not found", params.pane_id),
            ));
        };
        let terminal_id = pane.attached_terminal_id.clone();
        let Some(terminal) = self.state.terminals.get(&terminal_id) else {
            return Err(PaneExecError::busy("pane has no terminal"));
        };
        if terminal.pending_agent_resume_plan.is_some() {
            return Err(PaneExecError::busy("pane is waiting to resume its agent"));
        }
        let pane_cwd = terminal.cwd.clone();
        let Some(runtime) = self.terminal_runtimes.get(&terminal_id) else {
            return Err(PaneExecError::busy("pane is unavailable"));
        };
        let dormant = runtime.is_detached();
        if dormant && runtime.detached_wake_pending() {
            // A5: a typed wake owns the pane.
            return Err(PaneExecError::busy("pane is starting its shell"));
        }
        if !dormant
            && self
                .shell_on_demand
                .launches
                .get(&terminal_id)
                .is_some_and(|record| record.kind == LaunchKind::Direct)
        {
            // Includes a launcher calling exec on its own pane (S25, I6).
            return Err(PaneExecError::busy(
                "pane already runs a program as its root",
            ));
        }
        let history = runtime.snapshot_history();
        let (rows, cols) = runtime.current_size();
        let child_pid = runtime.child_pid().unwrap_or(0);
        let caller_pid = params.caller_pid.unwrap_or(0);
        if !dormant {
            match self.pane_exec_process_view(child_pid, caller_pid) {
                None => return Err(PaneExecError::busy("the pane process tree is unavailable")),
                // B1: only a caller inside this pane's shell may replace it.
                Some(view) if !view.caller_inside() => {
                    return Err(PaneExecError::new(
                        "caller_outside_pane",
                        "pane exec replaces a shell only when run from inside that pane's shell",
                    ))
                }
                Some(view) if !view.shell_idle_except_caller() => {
                    return Err(PaneExecError::busy(
                        "the pane shell is running something else",
                    ))
                }
                Some(_) => {}
            }
        }

        // B2: names resolve exactly as the configured shell resolves them (C3),
        // with or without --inherit-env. --inherit-env only supplies the
        // environment and cwd the program starts with.
        let caller_env = params.env.as_ref().filter(|_| params.inherit_env);
        let cwd = params
            .cwd
            .as_ref()
            .filter(|_| params.inherit_env)
            .map(std::path::PathBuf::from)
            .filter(|cwd| cwd.is_dir())
            .unwrap_or(pane_cwd);
        let program = &params.argv[0];
        let Some(lookup) = self.shell_on_demand_lookup(program, &cwd, now) else {
            // Design gap: the probe answers asynchronously; the CLI retries.
            return Err(PaneExecError::new(
                "probe_pending",
                "resolving the program with the pane shell; retry shortly",
            ));
        };
        let base_env = match caller_env {
            Some(env) => Some(
                env.iter()
                    .map(|(key, value)| (key.clone(), value.clone()))
                    .collect::<Vec<_>>(),
            ),
            None => self
                .shell_on_demand
                .probe
                .as_ref()
                .and_then(|(result, _)| result.env().map(<[_]>::to_vec)),
        };
        // The direct batch path runs the server's ComSpec, so check that one.
        let decision = crate::launch_resolve::decide_launch(
            &params.argv,
            &lookup,
            std::env::var("ComSpec").ok().as_deref(),
        );
        let Some(launch) = direct_launch_command(&decision) else {
            return Err(PaneExecError::new("unsupported_program", decision.label()));
        };
        let launch_env = self
            .pane_launch_env(ws_idx, pane_id, Vec::new())
            .ok_or_else(|| PaneExecError::busy("pane launch environment is unavailable"))?;
        let request = SpawnRequest::Direct {
            pane_id,
            launch,
            history,
        };
        let new_runtime = self
            .spawn_for_request(&request, rows, cols, cwd, &launch_env, base_env.as_deref())
            .map_err(|err| PaneExecError::new("spawn_failed", err.to_string()))?;
        if !dormant {
            // A13: re-check after the new process exists, before ending the shell.
            let still_idle = self
                .pane_exec_process_view(child_pid, caller_pid)
                .is_some_and(|view| view.shell_idle_except_caller());
            if !still_idle {
                new_runtime.shutdown();
                return Err(PaneExecError::busy("the pane shell started something else"));
            }
        }
        let old = self
            .terminal_runtimes
            .insert(terminal_id.clone(), new_runtime);
        if let Some(terminal) = self.state.terminals.get_mut(&terminal_id) {
            terminal.launch_argv = Some(params.argv.clone());
            terminal.respawn_shell_on_exit = true;
        }
        self.shell_on_demand.launches.insert(
            terminal_id,
            LaunchRecord {
                kind: LaunchKind::Direct,
                started_at: now,
                seen_live: false,
                from_launcher_rule: false,
            },
        );
        if let Some(mut old) = old {
            // A detection event from the old shell must not mark the new
            // launch live (review m3).
            old.stop_detection();
            // M3: the reply goes out first; the old shell (and the calling CLI
            // in it) ends on a later loop turn. Its PaneDied then arrives while
            // the new root runs and is ignored as stale (A4).
            self.shell_on_demand
                .retired
                .push((now + PANE_EXEC_SHUTDOWN_DELAY, old));
        }
        tracing::info!(
            pane = pane_id.raw(),
            kind = %decision.label(),
            program = decision.program_path().unwrap_or_default(),
            "pane exec started a root process"
        );
        self.request_render();
        self.schedule_session_save();
        Ok(())
    }

    /// The legacy resume started its shell.
    pub(crate) fn note_legacy_resume_shell_started(
        &mut self,
        terminal_id: &TerminalId,
        now: Instant,
    ) {
        self.shell_on_demand
            .governor
            .started(InFlight::Shell(terminal_id.clone()), now);
        self.shell_on_demand.launches.insert(
            terminal_id.clone(),
            LaunchRecord {
                kind: LaunchKind::Shell,
                started_at: now,
                seen_live: false,
                from_launcher_rule: false,
            },
        );
    }

    pub(crate) fn note_shell_start_failed(&mut self, terminal_id: &TerminalId, now: Instant) {
        self.shell_on_demand.governor.failed(Some(terminal_id), now);
    }

    #[cfg(test)]
    pub(crate) fn test_note_launch(&mut self, terminal_id: TerminalId, record: LaunchRecord) {
        self.shell_on_demand.launches.insert(terminal_id, record);
    }
}

/// Why `pane exec` refused; the API maps it to an error code.
/// Readiness of a started shell.
/// - No runtime (pane closed) or a dormant runtime (the start failed and A3
///   already recorded it): ready, so the window ends.
/// - PowerShell with herdr's prompt hook: ready once the prompt reported its
///   cwd. A shell that prints profile errors and dies before its first
///   prompt is a failed start.
/// - Other shells (no hook): non-blank screen text that differs from the
///   screen the start began with.
fn shell_ready(
    runtime: Option<&crate::terminal::TerminalRuntime>,
    prompt_hook: bool,
    screen_at_start: Option<&String>,
) -> bool {
    let Some(runtime) = runtime else {
        return true;
    };
    if runtime.is_detached() {
        return true;
    }
    if prompt_hook {
        return runtime.shell_prompt_seen();
    }
    let screen = runtime.visible_text();
    let screen = screen.trim();
    let start = screen_at_start.map(|text| text.trim()).unwrap_or("");
    !screen.is_empty() && screen != start
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct PaneExecError {
    pub(crate) code: &'static str,
    pub(crate) message: String,
}

impl PaneExecError {
    fn new(code: &'static str, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
        }
    }

    fn busy(message: impl Into<String>) -> Self {
        Self::new("pane_busy", message)
    }
}

fn direct_launch_command(decision: &LaunchDecision) -> Option<crate::pane::DirectLaunchCommand> {
    match decision {
        LaunchDecision::DirectExe { program, args } => {
            Some(crate::pane::DirectLaunchCommand::Argv(
                std::iter::once(program.clone())
                    .chain(args.iter().cloned())
                    .collect(),
            ))
        }
        LaunchDecision::DirectCmd { command_line, .. } => Some(
            crate::pane::DirectLaunchCommand::CommandLine(command_line.clone()),
        ),
        LaunchDecision::ViaShell(_) => None,
    }
}

/// The plan rebuilt the pane's own launcher (rule 2), as opposed to a
/// reported argv (rule 1) or the official plan (rule 3).
fn is_launcher_rule_plan(
    terminal: &crate::terminal::TerminalState,
    plan: &crate::agent_resume::AgentResumePlan,
) -> bool {
    let reported = terminal
        .reported_resume()
        .is_some_and(|resume| resume.argv == plan.argv);
    !reported
        && terminal
            .launch_argv
            .as_ref()
            .and_then(|argv| argv.first())
            .is_some_and(|launcher| plan.argv.first() == Some(launcher))
}

/// Recovery aid: one JSON line per session reference herdr changes for a pane
/// whose agent was never observed running. herdr never reads this file.
pub(crate) fn append_session_ref_ledger(entry: &serde_json::Value) {
    #[cfg(test)]
    {
        let _ = entry;
    }
    #[cfg(not(test))]
    {
        let path = crate::session::data_dir().join("session-refs.jsonl");
        if let Err(err) = append_json_line(&path, entry) {
            tracing::warn!(path = %path.display(), err = %err, "failed to append session-refs ledger");
        }
    }
}

pub(crate) fn append_json_line(
    path: &std::path::Path,
    entry: &serde_json::Value,
) -> std::io::Result<()> {
    use std::io::Write as _;
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let mut line = serde_json::to_string(&serde_json::json!({
        "time_unix_ms": std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|elapsed| elapsed.as_millis() as u64)
            .unwrap_or_default(),
        "entry": entry,
    }))?;
    line.push('\n');
    std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)?
        .write_all(line.as_bytes())
}

#[cfg(test)]
#[path = "shell_on_demand_tests.rs"]
mod tests;
