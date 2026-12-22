//! Reads how a launcher wants its agent resumed, once per agent process.
//!
//! A wrapper that starts an agent can set `HERDR_AGENT_RESUME` for it. The
//! agent process carries that variable, so detection reads it from there. No
//! hook has to forward it, and a report cannot arrive before detection.

use std::time::{Duration, Instant};

use super::AgentProcessLiveness;
use crate::agent_resume::LauncherResume;
use crate::detect::Agent;
use crate::platform::{is_pane_shell_process_name, ForegroundJob, ForegroundProcess};

/// A process that has just started can refuse inspection for a moment.
const MAX_UNREADABLE_ATTEMPTS: u8 = 5;
const FIRST_RECHECK: Duration = Duration::from_millis(500);
const MAX_RECHECK: Duration = Duration::from_secs(60);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Owner {
    agent: Agent,
    pid: u32,
    start_token: u64,
}

/// `resume` is `None` when the process was read and names no usable command.
#[derive(Debug, PartialEq, Eq)]
pub(super) struct LaunchResumeObservation {
    pub(super) agent: Agent,
    pub(super) resume: Option<LauncherResume>,
}

/// What the process a probe identified as the agent turns out to be.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum AgentBehind {
    Itself,
    /// A wrapper that only stands for the agent, for example through
    /// `HERDR_AGENT`, and the agent process it started, once that is visible.
    Wrapper(Option<u32>),
}

/// Process facts needed only while no launcher command has been read yet.
pub(super) trait LauncherProcesses: AgentProcessLiveness {
    /// The outer `None` means the environment could not be read.
    fn launcher_env(&self, pid: u32) -> Option<Option<String>>;
    fn agent_behind(&self, shell_pid: u32, agent: Agent, pid: u32) -> AgentBehind;
}

pub(super) fn agent_behind_in_job(
    job: &ForegroundJob,
    agent: Agent,
    pid: u32,
    start_token: impl Fn(u32) -> Option<u64>,
) -> AgentBehind {
    let runs_agent = |process: &ForegroundProcess| {
        // A script can carry the agent's name while a shell runs it.
        let command = process.argv.as_ref().and_then(|argv| argv.first());
        let interpreter = command.or(process.argv0.as_ref());
        !is_pane_shell_process_name(&process.name)
            && !interpreter.is_some_and(|name| is_pane_shell_process_name(name))
            && crate::detect::identify_agent_in_job(&ForegroundJob {
                process_group_id: process.pid,
                processes: vec![process.clone()],
            })
            .is_some_and(|(identified, _)| identified == agent)
    };
    match job.processes.iter().find(|process| process.pid == pid) {
        Some(process) if !runs_agent(process) => AgentBehind::Wrapper(
            job.processes
                .iter()
                .filter(|process| process.pid != pid && runs_agent(process))
                // A nested run starts after the agent it is nested in.
                .filter_map(|process| Some((start_token(process.pid)?, process.pid)))
                .min()
                .map(|(_, pid)| pid),
        ),
        _ => AgentBehind::Itself,
    }
}

/// Doubles the wait between checks that may never succeed.
#[derive(Debug, Clone, Copy)]
struct Backoff {
    due_at: Instant,
    delay: Duration,
}

impl Backoff {
    fn due(slot: &mut Option<Self>, now: Instant) -> bool {
        let delay = match *slot {
            Some(backoff) if now < backoff.due_at => return false,
            Some(backoff) => (backoff.delay * 2).min(MAX_RECHECK),
            None => FIRST_RECHECK,
        };
        *slot = Some(Self {
            due_at: now + delay,
            delay,
        });
        true
    }
}

#[derive(Debug, Default)]
pub(super) struct LaunchResumeTracker {
    owner: Option<Owner>,
    /// The pane may have dropped the command, so the owner is read once more.
    reread_owner: bool,
    unreadable: Option<(Owner, u8)>,
    wrapper: Option<(Owner, Option<Backoff>)>,
    reported_status_recheck: Option<Backoff>,
}

impl LaunchResumeTracker {
    /// Returns an observation the first time an agent process is readable.
    ///
    /// While the owning process lives, another process of the same agent, such
    /// as a nested run started by one of its tools, is ignored.
    pub(super) fn observe(
        &mut self,
        shell_pid: u32,
        agent: Agent,
        pid: u32,
        processes: &impl LauncherProcesses,
        now: Instant,
    ) -> Option<LaunchResumeObservation> {
        let live_owner = self
            .owner
            .filter(|owner| owner.agent == agent && owner_is_live(*owner, shell_pid, processes));
        let candidate = match live_owner {
            Some(_) if !self.reread_owner => return None,
            Some(owner) => owner,
            None => Owner {
                agent,
                pid,
                start_token: processes.start_token(pid)?,
            },
        };
        if self
            .wrapper
            .is_some_and(|(wrapper, _)| wrapper != candidate)
        {
            self.wrapper = None;
        }
        if let Some((_, backoff)) = self.wrapper.as_mut() {
            if !Backoff::due(backoff, now) {
                return None;
            }
        }

        let mut source = candidate;
        let mut value = self.read(source, processes)?;
        if value.is_none() && live_owner.is_none() {
            if let AgentBehind::Wrapper(started) = processes.agent_behind(shell_pid, agent, pid) {
                if self.wrapper.is_none() {
                    let mut backoff = None;
                    Backoff::due(&mut backoff, now);
                    self.wrapper = Some((candidate, backoff));
                }
                let pid = started?;
                source = Owner {
                    agent,
                    pid,
                    start_token: processes.start_token(pid)?,
                };
                value = self.read(source, processes)?;
            }
        }
        self.wrapper = None;
        self.owner = Some(source);
        self.reread_owner = false;
        let resume = value.and_then(|value| match LauncherResume::parse(&value, agent) {
            Ok(resume) => Some(resume),
            Err(reason) => {
                tracing::debug!(pid, ?agent, reason, "ignored HERDR_AGENT_RESUME");
                None
            }
        });
        Some(LaunchResumeObservation { agent, resume })
    }

    fn read(
        &mut self,
        process: Owner,
        processes: &impl LauncherProcesses,
    ) -> Option<Option<String>> {
        let attempts = match self.unreadable {
            Some((unreadable, attempts)) if unreadable == process => attempts,
            _ => 0,
        };
        if attempts >= MAX_UNREADABLE_ATTEMPTS {
            return None;
        }
        let value = processes.launcher_env(process.pid);
        self.unreadable = value.is_none().then_some((process, attempts + 1));
        value
    }

    /// Detection starts over, but the agent process may still be running.
    pub(super) fn detection_reset(&mut self) {
        *self = Self {
            owner: self.owner,
            reread_owner: true,
            ..Self::default()
        };
    }

    /// The exit of the owning process is being reported, so the next process of
    /// the same agent is a new run.
    pub(super) fn exit_reported(&mut self) {
        *self = Self::default();
    }

    /// The agent whose process ended while detection was not following it, for
    /// example because a program status had taken over. Returned once.
    pub(super) fn take_unreported_exit(
        &mut self,
        shell_pid: u32,
        processes: &impl AgentProcessLiveness,
    ) -> Option<Agent> {
        let owner = self.owner?;
        // The process list can be unavailable for a moment, so ask for the
        // process itself too.
        if owner_is_live(owner, shell_pid, processes)
            || processes.start_token(owner.pid) == Some(owner.start_token)
        {
            return None;
        }
        self.exit_reported();
        Some(owner.agent)
    }

    /// Process detection pauses while a program reports its own status, so the
    /// read needs its own schedule then. It backs off, because the program may
    /// be one Herdr does not recognize as an agent.
    pub(super) fn reported_status_check_due(&mut self, now: Instant) -> bool {
        Backoff::due(&mut self.reported_status_recheck, now)
    }
}

fn owner_is_live(owner: Owner, shell_pid: u32, processes: &impl AgentProcessLiveness) -> bool {
    // An agent started directly in the pane is not below the pane's process.
    if owner.pid == shell_pid {
        return processes.start_token(owner.pid) == Some(owner.start_token);
    }
    processes
        .live_process_group(shell_pid, owner.pid, owner.start_token)
        .is_some()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::RefCell;
    use std::collections::HashMap;

    const SHELL: u32 = 1;

    #[derive(Default)]
    struct Processes {
        running: HashMap<u32, u64>,
        env: HashMap<u32, Option<Option<String>>>,
        wrappers: HashMap<u32, Option<u32>>,
        reads: RefCell<Vec<u32>>,
    }

    impl Processes {
        fn start(&mut self, pid: u32, start_token: u64, env: Option<Option<String>>) {
            self.running.insert(pid, start_token);
            self.env.insert(pid, env);
        }

        fn reads_of(&self, pid: u32) -> usize {
            self.reads
                .borrow()
                .iter()
                .filter(|read| **read == pid)
                .count()
        }
    }

    impl AgentProcessLiveness for Processes {
        fn start_token(&self, pid: u32) -> Option<u64> {
            self.running.get(&pid).copied()
        }

        fn live_process_group(&self, shell_pid: u32, pid: u32, start_token: u64) -> Option<u32> {
            (pid != shell_pid && self.running.get(&pid) == Some(&start_token)).then_some(pid)
        }
    }

    impl LauncherProcesses for Processes {
        fn launcher_env(&self, pid: u32) -> Option<Option<String>> {
            self.reads.borrow_mut().push(pid);
            self.env.get(&pid).cloned().flatten()
        }

        fn agent_behind(&self, _shell_pid: u32, _agent: Agent, pid: u32) -> AgentBehind {
            self.wrappers
                .get(&pid)
                .map_or(AgentBehind::Itself, |started| {
                    AgentBehind::Wrapper(*started)
                })
        }
    }

    fn value(launcher: &str) -> Option<Option<String>> {
        Some(Some(format!(
            r#"{{"agent":"claude","argv":["{launcher}","--resume","{{session_id}}"]}}"#
        )))
    }

    fn launcher(observation: Option<LaunchResumeObservation>) -> Option<String> {
        observation?.resume.map(|resume| resume.argv[0].clone())
    }

    fn observe(
        tracker: &mut LaunchResumeTracker,
        processes: &Processes,
        pid: u32,
    ) -> Option<LaunchResumeObservation> {
        tracker.observe(SHELL, Agent::Claude, pid, processes, Instant::now())
    }

    fn no_command(agent: Agent) -> Option<LaunchResumeObservation> {
        Some(LaunchResumeObservation {
            agent,
            resume: None,
        })
    }

    #[test]
    fn nested_run_cannot_replace_a_live_owner() {
        let mut tracker = LaunchResumeTracker::default();
        let mut processes = Processes::default();
        processes.start(10, 1, value("outer"));
        processes.start(20, 2, value("later"));
        let first = observe(&mut tracker, &processes, 10);
        assert_eq!(launcher(first).as_deref(), Some("outer"));
        assert_eq!(observe(&mut tracker, &processes, 20), None);

        // Nor when detection starts over while the owner still runs.
        tracker.detection_reset();
        let again = observe(&mut tracker, &processes, 20);
        assert_eq!(launcher(again).as_deref(), Some("outer"));
        assert_eq!(processes.reads_of(20), 0, "a nested process is not read");

        processes.running.remove(&10);
        let next = observe(&mut tracker, &processes, 20);
        assert_eq!(launcher(next).as_deref(), Some("later"));
    }

    #[test]
    fn owner_without_the_variable_also_blocks_a_nested_run() {
        let mut tracker = LaunchResumeTracker::default();
        let mut processes = Processes::default();
        processes.start(10, 1, Some(None));
        processes.start(20, 2, value("nested"));
        assert_eq!(
            observe(&mut tracker, &processes, 10),
            no_command(Agent::Claude)
        );
        assert_eq!(observe(&mut tracker, &processes, 20), None);
    }

    #[test]
    fn a_reused_pid_and_another_agent_are_read_again() {
        let mut tracker = LaunchResumeTracker::default();
        let mut processes = Processes::default();
        processes.start(10, 1, value("first"));
        processes.start(30, 3, value("claude-only"));
        observe(&mut tracker, &processes, 10);

        processes.start(10, 7, value("second"));
        let reused = observe(&mut tracker, &processes, 10);
        assert_eq!(launcher(reused).as_deref(), Some("second"));

        let other = tracker.observe(SHELL, Agent::Codex, 30, &processes, Instant::now());
        assert_eq!(
            other,
            no_command(Agent::Codex),
            "a value for another agent must not be used"
        );
    }

    #[test]
    fn an_unreadable_process_is_retried_a_few_times_and_reports_nothing() {
        let mut tracker = LaunchResumeTracker::default();
        let mut processes = Processes::default();
        processes.start(10, 1, None);
        for _ in 0..20 {
            assert_eq!(observe(&mut tracker, &processes, 10), None);
        }
        assert_eq!(processes.reads_of(10), usize::from(MAX_UNREADABLE_ATTEMPTS));

        let mut tracker = LaunchResumeTracker::default();
        observe(&mut tracker, &processes, 10);
        processes.start(10, 1, value("late"));
        let late = observe(&mut tracker, &processes, 10);
        assert_eq!(launcher(late).as_deref(), Some("late"));
    }

    #[test]
    fn an_agent_started_directly_in_the_pane_is_read_once() {
        let mut tracker = LaunchResumeTracker::default();
        let mut processes = Processes::default();
        processes.start(SHELL, 1, value("direct"));
        let first = observe(&mut tracker, &processes, SHELL);
        assert_eq!(launcher(first).as_deref(), Some("direct"));
        assert_eq!(observe(&mut tracker, &processes, SHELL), None);
        tracker.detection_reset();
        assert_eq!(tracker.take_unreported_exit(SHELL, &processes), None);
    }

    #[test]
    fn a_wrapper_standing_for_the_agent_gives_way_to_the_agent_it_starts() {
        let mut tracker = LaunchResumeTracker::default();
        let mut processes = Processes::default();
        let start = Instant::now();
        let at = |tracker: &mut LaunchResumeTracker, processes: &Processes, seconds| {
            tracker.observe(
                SHELL,
                Agent::Claude,
                10,
                processes,
                start + Duration::from_secs(seconds),
            )
        };
        processes.start(10, 1, Some(None));
        processes.wrappers.insert(10, None);
        assert_eq!(at(&mut tracker, &processes, 0), None);
        assert_eq!(at(&mut tracker, &processes, 0), None);
        assert_eq!(processes.reads_of(10), 1, "rechecks wait for their turn");

        processes.start(11, 2, value("my-launcher"));
        processes.wrappers.insert(10, Some(11));
        let started = at(&mut tracker, &processes, 1);
        assert_eq!(launcher(started).as_deref(), Some("my-launcher"));
        assert_eq!(at(&mut tracker, &processes, 90), None);

        // The wrapper starts the agent again with another command.
        processes.running.remove(&11);
        processes.start(12, 3, value("my-other-launcher"));
        processes.wrappers.insert(10, Some(12));
        let restarted = at(&mut tracker, &processes, 91);
        assert_eq!(launcher(restarted).as_deref(), Some("my-other-launcher"));
    }

    #[test]
    fn a_wrapper_that_turns_into_the_agent_is_read_again() {
        let mut tracker = LaunchResumeTracker::default();
        let mut processes = Processes::default();
        let start = Instant::now();
        processes.start(10, 1, Some(None));
        processes.wrappers.insert(10, None);
        assert_eq!(
            tracker.observe(SHELL, Agent::Claude, 10, &processes, start),
            None
        );
        // `exec` keeps the pid and the start time.
        processes.start(10, 1, value("my-launcher"));
        processes.wrappers.clear();
        let agent = tracker.observe(
            SHELL,
            Agent::Claude,
            10,
            &processes,
            start + Duration::from_secs(1),
        );
        assert_eq!(launcher(agent).as_deref(), Some("my-launcher"));
    }

    #[test]
    fn a_job_tells_a_wrapper_from_the_agent() {
        let process = |pid, name: &str, argv: &[&str]| ForegroundProcess {
            pid,
            name: name.into(),
            // Linux leaves this out and reports `argv` only.
            argv0: None,
            argv: Some(argv.iter().map(|arg| arg.to_string()).collect()),
            cmdline: Some(argv.join(" ")),
        };
        let behind = |processes: Vec<ForegroundProcess>| {
            agent_behind_in_job(
                &ForegroundJob {
                    process_group_id: 10,
                    processes,
                },
                Agent::Claude,
                10,
                |pid| Some(u64::from(pid)),
            )
        };
        let agent = |pid| process(pid, "claude", &["claude", "--resume", "s1"]);
        assert_eq!(behind(vec![agent(10), agent(11)]), AgentBehind::Itself);
        assert_eq!(
            behind(vec![
                process(10, "my-wrapper", &["my-wrapper"]),
                agent(12),
                agent(11),
            ]),
            AgentBehind::Wrapper(Some(11)),
            "the first agent started, not one nested in it"
        );
        assert_eq!(
            behind(vec![process(10, "bwrap", &["bwrap", "claude"])]),
            AgentBehind::Wrapper(None)
        );
        // Linux names a script's process after the script.
        assert_eq!(
            behind(vec![
                process(10, "claude", &["/bin/sh", "/home/me/bin/claude"]),
                agent(11),
            ]),
            AgentBehind::Wrapper(Some(11))
        );
        assert_eq!(behind(Vec::new()), AgentBehind::Itself);
    }

    #[test]
    fn an_exit_detection_did_not_follow_is_returned_once() {
        let mut tracker = LaunchResumeTracker::default();
        let mut processes = Processes::default();
        assert_eq!(tracker.take_unreported_exit(SHELL, &processes), None);
        processes.start(10, 1, value("outer"));
        observe(&mut tracker, &processes, 10);
        tracker.detection_reset();
        assert_eq!(tracker.take_unreported_exit(SHELL, &processes), None);

        processes.running.remove(&10);
        assert_eq!(
            tracker.take_unreported_exit(SHELL, &processes),
            Some(Agent::Claude)
        );
        assert_eq!(tracker.take_unreported_exit(SHELL, &processes), None);
    }

    #[test]
    fn a_new_run_is_read_after_the_exit_of_a_suspended_one_was_reported() {
        let mut tracker = LaunchResumeTracker::default();
        let mut processes = Processes::default();
        processes.start(10, 1, value("suspended"));
        processes.start(20, 2, value("in-front"));
        observe(&mut tracker, &processes, 10);
        tracker.exit_reported();
        let next = observe(&mut tracker, &processes, 20);
        assert_eq!(launcher(next).as_deref(), Some("in-front"));
    }

    #[test]
    fn reported_status_checks_back_off() {
        let mut tracker = LaunchResumeTracker::default();
        let start = Instant::now();
        let checks = (0..36_000)
            .filter(|tick| {
                tracker.reported_status_check_due(start + Duration::from_millis(100) * *tick)
            })
            .count();
        assert!((50..80).contains(&checks), "{checks} checks in an hour");
    }
}
