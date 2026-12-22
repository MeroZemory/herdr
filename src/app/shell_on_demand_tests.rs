use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use super::*;
use crate::api::schema::PaneExecParams;
use crate::events::AppEvent;
use crate::terminal::TerminalRuntime;

/// Fake process creation: records every request; never starts a process.
#[derive(Clone, Default)]
struct FakeSpawner {
    requests: Arc<Mutex<Vec<SpawnRequest>>>,
    inputs: Arc<Mutex<Vec<tokio::sync::mpsc::Receiver<Bytes>>>>,
    fail: Arc<AtomicBool>,
}

impl FakeSpawner {
    fn hook(&self) -> TestSpawn {
        let me = self.clone();
        Box::new(move |request| {
            me.requests.lock().unwrap().push(request.clone());
            if me.fail.load(Ordering::SeqCst) {
                return Err(std::io::Error::other("fake spawn failure"));
            }
            let (runtime, rx) = TerminalRuntime::test_with_channel(80, 24);
            me.inputs.lock().unwrap().push(rx);
            Ok(runtime)
        })
    }

    fn count(&self) -> usize {
        self.requests.lock().unwrap().len()
    }

    fn last(&self) -> SpawnRequest {
        self.requests.lock().unwrap().last().cloned().unwrap()
    }

    fn received(&self, index: usize) -> Vec<u8> {
        let mut inputs = self.inputs.lock().unwrap();
        let mut out = Vec::new();
        while let Ok(bytes) = inputs[index].try_recv() {
            out.extend_from_slice(&bytes);
        }
        out
    }
}

fn dormant_app(history: Option<&str>) -> (App, PaneId, TerminalId, FakeSpawner) {
    let (_api_tx, api_rx) = tokio::sync::mpsc::unbounded_channel();
    let mut app = App::new(
        &crate::config::Config::default(),
        crate::app::AppPolicy::TEST,
        None,
        api_rx,
        crate::api::EventHub::default(),
    );
    app.shell_on_demand.enabled = true;
    let spawner = FakeSpawner::default();
    app.shell_on_demand.test_spawn = Some(spawner.hook());
    app.state.workspaces = vec![crate::workspace::Workspace::test_new("sod")];
    app.state.active = Some(0);
    app.state.view.terminal_area = ratatui::layout::Rect::new(0, 0, 100, 30);
    app.state.ensure_test_terminals();
    let pane_id = app.state.workspaces[0].tabs[0].root_pane;
    let terminal_id = app
        .find_pane(pane_id)
        .unwrap()
        .1
        .attached_terminal_id
        .clone();
    if let Some(history) = history {
        let runtime = TerminalRuntime::detached(
            pane_id,
            24,
            80,
            0,
            crate::terminal_theme::TerminalTheme::default(),
            None,
            Some(history),
            None,
            app.event_tx.clone(),
        )
        .unwrap();
        app.terminal_runtimes.insert(terminal_id.clone(), runtime);
    } else {
        assert!(app.install_dormant_runtime(pane_id, None, false));
    }
    (app, pane_id, terminal_id, spawner)
}

fn runtime<'a>(app: &'a App, terminal_id: &TerminalId) -> &'a TerminalRuntime {
    app.terminal_runtimes.get(terminal_id).unwrap()
}

/// Drain events that are ready; returns the wakes among them.
async fn ready_wakes(app: &mut App) -> Vec<(PaneId, u64)> {
    for _ in 0..8 {
        tokio::task::yield_now().await;
    }
    let mut wakes = Vec::new();
    while let Ok(event) = app.event_rx.try_recv() {
        if let AppEvent::PaneWake {
            pane_id,
            generation,
        } = event
        {
            wakes.push((pane_id, generation));
        }
    }
    wakes
}

fn agent_session(id: &str) -> crate::agent_resume::PersistedAgentSession {
    crate::agent_resume::PersistedAgentSession {
        source: "herdr:codex".into(),
        agent: "codex".into(),
        session_ref: crate::agent_resume::AgentSessionRef::id(id).unwrap(),
    }
}

fn direct_record(seen_live: bool, from_launcher_rule: bool) -> LaunchRecord {
    LaunchRecord {
        kind: LaunchKind::Direct,
        started_at: Instant::now() - Duration::from_secs(60),
        seen_live,
        from_launcher_rule,
    }
}

fn pane_died(pane_id: PaneId) -> AppEvent {
    AppEvent::PaneDied {
        pane_id,
        exit_reason: crate::platform::ChildExitReason::Exited,
    }
}

// --- 13.1 item 5: detached runtime ------------------------------------------

#[tokio::test]
async fn detached_runtime_shows_history_and_ignores_resize_scroll_focus_and_queries() {
    let history = "RESTORED_LINE\r\n\x1b[?1000h\x1b[?2004h\x1b[?1004h\x1b[6n";
    let (mut app, _pane_id, terminal_id, spawner) = dormant_app(Some(history));
    let detached = runtime(&app, &terminal_id);
    assert!(detached.is_detached());
    assert!(detached.recent_unwrapped_text(10).contains("RESTORED_LINE"));
    // A7: input modes from the history are reset, so no mouse, paste or focus
    // reporting is aimed at a process that does not exist.
    assert!(!detached.mouse_reporting_enabled());
    assert!(!detached.bracketed_paste_enabled());
    detached.resize(30, 100, 0, 0);
    assert_eq!(detached.terminal_dimensions(), Some((100, 30)));
    detached.scroll_up(3);
    detached.scroll_reset();
    // C6: focus never wakes a dormant pane.
    assert!(!detached.try_send_focus_event(crate::ghostty::FocusEvent::Gained));
    assert!(ready_wakes(&mut app).await.is_empty());
    assert!(!runtime(&app, &terminal_id).detached_wake_pending());
    assert_eq!(spawner.count(), 0);
}

#[tokio::test]
async fn first_input_sets_the_wake_latch_once_and_keeps_fifo_order() {
    let (mut app, pane_id, terminal_id, _spawner) = dormant_app(None);
    for chunk in ["a", "b", "c"] {
        runtime(&app, &terminal_id)
            .try_send_bytes(Bytes::from(chunk))
            .unwrap();
    }
    assert!(runtime(&app, &terminal_id).detached_wake_pending());
    let wakes = ready_wakes(&mut app).await;
    assert_eq!(wakes.len(), 1, "one wake for many inputs");
    assert_eq!(wakes[0].0, pane_id);
    let queued: Vec<u8> = runtime(&app, &terminal_id)
        .take_detached_input()
        .iter()
        .flat_map(|bytes| bytes.iter().copied())
        .collect();
    assert_eq!(queued, b"abc");
}

#[tokio::test]
async fn detached_input_over_64_kib_is_refused_as_full() {
    let (app, _pane_id, terminal_id, _spawner) = dormant_app(None);
    let detached = runtime(&app, &terminal_id);
    let big = vec![b'x'; crate::launch_resolve::MAX_DETACHED_INPUT_BYTES + 1];
    assert!(detached.validate_input_submission(&big).is_err());
    assert!(matches!(
        detached.try_send_bytes(Bytes::from(big)),
        Err(tokio::sync::mpsc::error::TrySendError::Full(_))
    ));
    let exact = vec![b'x'; crate::launch_resolve::MAX_DETACHED_INPUT_BYTES];
    detached.try_send_bytes(Bytes::from(exact)).unwrap();
    assert!(detached.try_send_bytes(Bytes::from_static(b"y")).is_err());
}

// --- 13.1 item 6: wake -------------------------------------------------------

#[tokio::test]
async fn wake_starts_one_shell_and_forwards_queued_input_in_order() {
    let (mut app, pane_id, terminal_id, spawner) = dormant_app(Some("old output\r\n"));
    runtime(&app, &terminal_id)
        .try_send_bytes(Bytes::from_static(b"echo "))
        .unwrap();
    runtime(&app, &terminal_id)
        .try_send_bytes(Bytes::from_static(b"hi\r"))
        .unwrap();
    let wakes = ready_wakes(&mut app).await;
    assert_eq!(wakes.len(), 1);
    app.handle_internal_event(AppEvent::PaneWake {
        pane_id,
        generation: wakes[0].1,
    });
    assert_eq!(spawner.count(), 1);
    match spawner.last() {
        SpawnRequest::Shell {
            pane_id: spawned,
            history,
        } => {
            assert_eq!(spawned, pane_id);
            assert!(history.unwrap_or_default().contains("old output"));
        }
        other => panic!("expected a shell start, got {other:?}"),
    }
    assert!(!runtime(&app, &terminal_id).is_detached());
    assert_eq!(spawner.received(0), b"echo hi\r");
    assert_eq!(
        app.shell_on_demand
            .launch_record(&terminal_id)
            .map(|record| record.kind),
        Some(LaunchKind::Shell)
    );
    // A6: a stale wake for the replaced runtime starts nothing.
    app.handle_pane_wake(pane_id, wakes[0].1, Instant::now());
    assert_eq!(spawner.count(), 1);
}

#[tokio::test]
async fn hundred_inputs_from_two_clients_install_one_runtime() {
    let (mut app, pane_id, terminal_id, spawner) = dormant_app(None);
    for index in 0..100 {
        let client = if index % 2 == 0 { "1" } else { "2" };
        runtime(&app, &terminal_id)
            .try_send_bytes(Bytes::from(client))
            .unwrap();
    }
    let wakes = ready_wakes(&mut app).await;
    assert_eq!(wakes.len(), 1);
    for _ in 0..3 {
        app.handle_pane_wake(pane_id, wakes[0].1, Instant::now());
    }
    assert_eq!(spawner.count(), 1);
    assert_eq!(app.shell_on_demand.queued_wakes(), 0);
    assert_eq!(spawner.received(0).len(), 100);
}

#[tokio::test]
async fn failed_wake_discards_input_shows_notice_and_retries_on_new_input() {
    let (mut app, pane_id, terminal_id, spawner) = dormant_app(None);
    spawner.fail.store(true, Ordering::SeqCst);
    runtime(&app, &terminal_id)
        .try_send_bytes(Bytes::from_static(b"lost"))
        .unwrap();
    let wakes = ready_wakes(&mut app).await;
    let t0 = Instant::now();
    app.handle_pane_wake(pane_id, wakes[0].1, t0);
    assert_eq!(spawner.count(), 1);
    let detached = runtime(&app, &terminal_id);
    assert!(detached.is_detached());
    assert!(!detached.detached_wake_pending());
    assert!(detached.take_detached_input().is_empty());
    assert!(detached
        .detached_notice()
        .unwrap_or_default()
        .contains("could not start shell"));

    // G3: new input retries, but not sooner than 1 s after the failure.
    spawner.fail.store(false, Ordering::SeqCst);
    runtime(&app, &terminal_id)
        .try_send_bytes(Bytes::from_static(b"x"))
        .unwrap();
    let wakes = ready_wakes(&mut app).await;
    assert_eq!(wakes.len(), 1);
    app.handle_pane_wake(pane_id, wakes[0].1, t0 + Duration::from_millis(500));
    assert_eq!(spawner.count(), 1);
    let deadline = app.shell_on_demand_deadline().unwrap();
    assert!(deadline <= t0 + Duration::from_secs(1));
    assert!(app.run_shell_on_demand_deadline(t0 + Duration::from_millis(1100)));
    assert_eq!(spawner.count(), 2);
    assert!(!runtime(&app, &terminal_id).is_detached());
    assert_eq!(spawner.received(0), b"x");
}

// --- 13.1 item 7 and C1-C4: exits ---------------------------------------------

fn install_direct(app: &mut App, terminal_id: &TerminalId, seen_live: bool, launcher_rule: bool) {
    let (runtime, _rx) = TerminalRuntime::test_with_channel(80, 24);
    app.terminal_runtimes.insert(terminal_id.clone(), runtime);
    let terminal = app.state.terminals.get_mut(terminal_id).unwrap();
    terminal.set_persisted_agent_session(agent_session("sess-1"));
    terminal.restore_reported_resume(crate::agent_resume::ReportedAgentResume {
        source: "herdr:codex".into(),
        agent: "codex".into(),
        argv: vec!["codex-alt".into(), "resume".into(), "sess-1".into()],
        from_launcher: false,
    });
    terminal.launch_argv = Some(vec!["codex-alt".into(), "resume".into(), "sess-1".into()]);
    terminal.respawn_shell_on_exit = true;
    // M1: pre-seed the agent exactly as restore does for a resume plan, so the
    // exit publish clears the references unless the A1 guard restores them.
    let _ = terminal.set_detected_state_with_screen_signals_at(
        Some(crate::detect::Agent::Codex),
        crate::detect::AgentState::Idle,
        false,
        false,
        false,
        false,
        Instant::now(),
    );
    app.test_note_launch(terminal_id.clone(), direct_record(seen_live, launcher_rule));
}

fn captured_pane(app: &App) -> serde_json::Value {
    let snapshot = crate::persist::capture(
        &app.state.workspaces,
        &app.state.terminals,
        &app.terminal_runtimes,
        Some(0),
        0,
    );
    let value = serde_json::to_value(&snapshot).unwrap();
    assert_eq!(value["version"], 3);
    value["workspaces"][0]["tabs"][0]["panes"]
        .as_object()
        .unwrap()
        .values()
        .next()
        .unwrap()
        .clone()
}

#[tokio::test]
async fn direct_exit_without_a_live_agent_keeps_the_session_through_a_snapshot() {
    let (mut app, pane_id, terminal_id, spawner) = dormant_app(None);
    install_direct(&mut app, &terminal_id, false, false);
    app.handle_internal_event(pane_died(pane_id));
    assert!(app.find_pane(pane_id).is_some(), "pane stays in the layout");
    assert!(runtime(&app, &terminal_id).is_detached(), "pane is dormant");
    assert_eq!(spawner.count(), 0, "no shell starts on exit");
    let terminal = app.state.terminals.get(&terminal_id).unwrap();
    assert_eq!(
        terminal
            .persisted_agent_session
            .as_ref()
            .map(|session| session.session_ref.value.as_str()),
        Some("sess-1")
    );
    assert!(terminal.launch_argv.is_some());
    assert_eq!(
        terminal.reported_resume().map(|resume| resume.argv.clone()),
        Some(vec![
            "codex-alt".to_string(),
            "resume".to_string(),
            "sess-1".to_string()
        ])
    );
    assert!(runtime(&app, &terminal_id)
        .detached_notice()
        .unwrap_or_default()
        .contains("session sess-1 kept"));
    let pane = captured_pane(&app);
    assert_eq!(pane["agent_session"]["value"], "sess-1");
    // 13.1 item 11: the saved pane has only keys the 0.9.3 `PaneSnapshot` knows.
    let known = [
        "cwd",
        "label",
        "agent_name",
        "managed_agent_kind",
        "agent_session",
        "agent_resume",
        "launch_argv",
    ];
    for key in pane.as_object().unwrap().keys() {
        assert!(known.contains(&key.as_str()), "unknown key {key}");
    }
}

#[tokio::test]
async fn direct_exit_in_a_background_workspace_does_not_move_the_view() {
    // A pane that turns dormant has nothing to interact with until input, so
    // its exit must not pull the user's view to it. With shell on demand every
    // restored agent pane takes this path, including panes in background tabs.
    let (mut app, pane_id, terminal_id, spawner) = dormant_app(None);
    app.state
        .workspaces
        .push(crate::workspace::Workspace::test_new("other"));
    app.state.ensure_test_terminals();
    app.state.active = Some(1);
    install_direct(&mut app, &terminal_id, true, false);
    app.handle_internal_event(pane_died(pane_id));
    assert!(runtime(&app, &terminal_id).is_detached(), "pane is dormant");
    assert_eq!(spawner.count(), 0, "no shell starts on exit");
    assert_eq!(
        app.state.active,
        Some(1),
        "the view stays where the user is"
    );
}

#[tokio::test]
async fn direct_exit_after_a_live_agent_clears_the_identity() {
    let (mut app, pane_id, terminal_id, _spawner) = dormant_app(None);
    install_direct(&mut app, &terminal_id, false, false);
    app.note_agent_process_detected(pane_id);
    app.handle_internal_event(pane_died(pane_id));
    assert!(app.find_pane(pane_id).is_some());
    assert!(runtime(&app, &terminal_id).is_detached());
    let terminal = app.state.terminals.get(&terminal_id).unwrap();
    assert!(terminal.persisted_agent_session.is_none());
    assert!(terminal.launch_argv.is_none());
}

#[tokio::test]
async fn launcher_rule_exit_before_the_agent_ran_drops_only_launch_argv() {
    let (mut app, pane_id, terminal_id, _spawner) = dormant_app(None);
    install_direct(&mut app, &terminal_id, false, true);
    app.handle_internal_event(pane_died(pane_id));
    let terminal = app.state.terminals.get(&terminal_id).unwrap();
    assert!(terminal.persisted_agent_session.is_some());
    assert!(terminal.launch_argv.is_none(), "A9: rule 2 is not retried");
}

#[tokio::test]
async fn shell_exit_during_startup_becomes_a_failed_start() {
    let (mut app, pane_id, terminal_id, spawner) = dormant_app(None);
    runtime(&app, &terminal_id)
        .try_send_bytes(Bytes::from_static(b"x"))
        .unwrap();
    let wakes = ready_wakes(&mut app).await;
    app.handle_pane_wake(pane_id, wakes[0].1, Instant::now());
    assert_eq!(spawner.count(), 1);
    app.handle_internal_event(pane_died(pane_id));
    assert!(app.find_pane(pane_id).is_some());
    let detached = runtime(&app, &terminal_id);
    assert!(detached.is_detached(), "A3: no close and no respawn loop");
    assert!(detached
        .detached_notice()
        .unwrap_or_default()
        .contains("exited during startup"));
    assert_eq!(spawner.count(), 1);
}

#[tokio::test]
async fn exit_of_a_replaced_runtime_is_ignored() {
    let (mut app, pane_id, terminal_id, _spawner) = dormant_app(None);
    // The installed runtime is dormant: a late PaneDied belongs to an older one.
    app.handle_internal_event(pane_died(pane_id));
    assert!(app.find_pane(pane_id).is_some());
    assert!(runtime(&app, &terminal_id).is_detached());
    // A4: the installed runtime still runs.
    let (mut running, _rx) = TerminalRuntime::test_with_channel(80, 24);
    let _completed = running.test_mark_child_running();
    app.terminal_runtimes.insert(terminal_id.clone(), running);
    app.handle_internal_event(pane_died(pane_id));
    assert!(app.find_pane(pane_id).is_some());
    assert!(!runtime(&app, &terminal_id).is_detached());
}

// --- A5: busy while a wake is pending ------------------------------------------

#[tokio::test]
async fn agent_start_and_pane_exec_are_busy_while_a_wake_is_pending() {
    let (mut app, pane_id, terminal_id, spawner) = dormant_app(None);
    runtime(&app, &terminal_id)
        .try_send_bytes(Bytes::from_static(b"typed"))
        .unwrap();
    assert!(matches!(
        app.start_agent_on_dormant_pane(
            0,
            pane_id,
            &terminal_id,
            &["codex".into()],
            Instant::now()
        ),
        Err(DormantStartError::Busy)
    ));
    let public = app.public_pane_id(0, pane_id).unwrap();
    let err = app
        .pane_exec(exec_params(&public, &["tool"], None), Instant::now())
        .unwrap_err();
    assert_eq!(err.code, "pane_busy");
    assert_eq!(spawner.count(), 0);
}

// --- 13.1 item 8: governor -------------------------------------------------------

fn tid() -> TerminalId {
    TerminalId::alloc()
}

#[test]
fn governor_allows_one_start_in_flight_until_ready_or_timeout() {
    let mut governor = ShellGovernor::default();
    let (a, b) = (tid(), tid());
    let t0 = Instant::now();
    governor.started(InFlight::Shell(a.clone()), t0);
    assert_eq!(
        governor.permit(t0, Some(&b), |_| false),
        Permit::WaitUntil(t0 + SHELL_START_IN_FLIGHT)
    );
    assert_eq!(governor.permit(t0, Some(&b), |id| *id == a), Permit::Go);
    // G5: the probe counts as a start.
    governor.started(InFlight::Probe, t0);
    assert!(matches!(
        governor.permit(t0, Some(&b), |_| false),
        Permit::WaitUntil(_)
    ));
    governor.probe_finished();
    assert_eq!(governor.permit(t0, Some(&b), |_| false), Permit::Go);
    assert_eq!(governor.attempts(), 2);
}

#[test]
fn governor_cools_down_after_three_failures_and_logs_once() {
    let mut governor = ShellGovernor::default();
    let t0 = Instant::now();
    let ids: Vec<_> = (0..3).map(|_| tid()).collect();
    assert!(!governor.failed(Some(&ids[0]), t0));
    assert!(!governor.failed(Some(&ids[1]), t0 + Duration::from_secs(1)));
    assert!(governor.failed(Some(&ids[2]), t0 + Duration::from_secs(2)));
    let other = tid();
    let now = t0 + Duration::from_secs(3);
    assert!(governor.cooling_down(now));
    let until = t0 + Duration::from_secs(2) + FAILURE_COOLDOWN;
    assert_eq!(
        governor.permit(now, Some(&other), |_| false),
        Permit::WaitUntil(until)
    );
    assert!(governor.take_cooldown_log(now).is_some());
    assert!(governor.take_cooldown_log(now).is_none());
    assert_eq!(governor.permit(until, Some(&other), |_| false), Permit::Go);
}

#[test]
fn governor_failures_spread_over_more_than_thirty_seconds_do_not_cool_down() {
    let mut governor = ShellGovernor::default();
    let t0 = Instant::now();
    for step in 0..10 {
        assert!(!governor.failed(Some(&tid()), t0 + Duration::from_secs(16 * step)));
    }
}

/// S22: with a spawner that always fails, starts per 60 s stay at or below six
/// however many panes keep asking.
#[test]
fn governor_bounds_attempts_per_minute_independent_of_pane_count() {
    for panes in [1, 5, 50] {
        let mut governor = ShellGovernor::default();
        let ids: Vec<_> = (0..panes).map(|_| tid()).collect();
        let t0 = Instant::now();
        let mut attempts = 0;
        let mut now = t0;
        while now < t0 + Duration::from_secs(60) {
            for id in &ids {
                if governor.permit(now, Some(id), |_| false) == Permit::Go {
                    attempts += 1;
                    governor.failed(Some(id), now);
                }
            }
            now += Duration::from_millis(50);
        }
        assert!(attempts <= 6, "{panes} panes made {attempts} attempts");
        assert!(attempts >= 3, "{panes} panes made {attempts} attempts");
    }
}

// --- 13.1 item 9: pane exec (C5, S23-S25, A13) -------------------------------------

fn exec_params(
    pane: &str,
    argv: &[&str],
    env: Option<(&std::path::Path, &std::path::Path)>,
) -> PaneExecParams {
    PaneExecParams {
        pane_id: pane.to_string(),
        argv: argv.iter().map(|arg| arg.to_string()).collect(),
        inherit_env: env.is_some(),
        caller_pid: Some(4242),
        env: env.map(|(path, _)| {
            HashMap::from([
                ("Path".to_string(), path.display().to_string()),
                ("PATHEXT".to_string(), ".COM;.EXE;.BAT;.CMD".to_string()),
                (
                    "ComSpec".to_string(),
                    r"C:\Windows\System32\cmd.exe".to_string(),
                ),
            ])
        }),
        cwd: env.map(|(_, cwd)| cwd.display().to_string()),
    }
}

/// A PATH directory holding an empty `tool.exe` and `launcher.cmd` (never
/// executed: spawns are faked) and a separate empty cwd.
#[cfg(windows)]
fn exec_dirs(name: &str) -> (std::path::PathBuf, std::path::PathBuf) {
    let root = std::env::temp_dir().join(format!("herdr-pane-exec-{name}-{}", std::process::id()));
    let bin = root.join("bin");
    let cwd = root.join("cwd");
    std::fs::create_dir_all(&bin).unwrap();
    std::fs::create_dir_all(&cwd).unwrap();
    std::fs::write(bin.join("tool.exe"), b"").unwrap();
    std::fs::write(bin.join("launcher.cmd"), b"").unwrap();
    (bin, cwd)
}

#[cfg(windows)]
fn idle_view(extra_descendant: bool) -> Option<crate::platform::PaneExecProcessView> {
    let mut descendants = vec![4241, 4242];
    if extra_descendant {
        descendants.push(5000);
    }
    Some(crate::platform::PaneExecProcessView {
        root_pid: 4240,
        root_name: "pwsh.exe".into(),
        descendants,
        caller_chain: vec![4242, 4241, 4240, 100],
    })
}

/// Cache a probe answer as the configured PowerShell would give it. Paths
/// need not exist: spawns are faked.
fn cache_probe(app: &mut App) {
    use crate::launch_resolve::{CommandKind, ShellProbeAnswer};
    app.state.default_shell = "powershell.exe".into();
    let answer = ShellProbeAnswer::for_test(&[
        (
            "tool",
            CommandKind::Application,
            r"C:\herdr-test\bin\tool.exe",
        ),
        (
            "launcher",
            CommandKind::Application,
            r"C:\herdr-test\bin\launcher.cmd",
        ),
        (
            "codex",
            CommandKind::ExternalScript,
            r"C:\Users\u\AppData\Roaming\herdr\bin\codex.ps1",
        ),
    ]);
    app.shell_on_demand.probe = Some((
        ShellProbeResult {
            shell: "powershell.exe".into(),
            names: ["tool", "launcher", "codex", "missing-tool"]
                .iter()
                .map(|name| name.to_string())
                .collect(),
            answer: Ok(answer),
        },
        Instant::now(),
    ));
}

#[cfg(windows)]
fn install_shell(app: &mut App, terminal_id: &TerminalId) -> Arc<AtomicBool> {
    let (mut shell, _rx) = TerminalRuntime::test_with_channel(80, 24);
    let completed = shell.test_mark_child_running();
    app.terminal_runtimes.insert(terminal_id.clone(), shell);
    completed
}

#[cfg(windows)]
#[tokio::test]
async fn pane_exec_on_a_dormant_pane_starts_the_program_as_root() {
    let (bin, cwd) = exec_dirs("dormant");
    let (mut app, pane_id, terminal_id, spawner) = dormant_app(Some("kept history\r\n"));
    cache_probe(&mut app);
    let public = app.public_pane_id(0, pane_id).unwrap();
    app.pane_exec(
        exec_params(&public, &["tool", "--flag"], Some((&bin, &cwd))),
        Instant::now(),
    )
    .unwrap();
    match spawner.last() {
        SpawnRequest::Direct {
            launch, history, ..
        } => {
            let crate::pane::DirectLaunchCommand::Argv(argv) = launch else {
                panic!("expected a direct exe launch");
            };
            assert!(argv[0].to_ascii_lowercase().ends_with("tool.exe"));
            assert_eq!(argv[1], "--flag");
            assert!(history.unwrap_or_default().contains("kept history"));
        }
        other => panic!("expected a direct start, got {other:?}"),
    }
    assert!(!runtime(&app, &terminal_id).is_detached());
    assert_eq!(
        app.shell_on_demand
            .launch_record(&terminal_id)
            .map(|record| record.kind),
        Some(LaunchKind::Direct)
    );
    // I6 and S25: a second request, or the launcher itself, finds it busy.
    let err = app
        .pane_exec(
            exec_params(&public, &["tool"], Some((&bin, &cwd))),
            Instant::now(),
        )
        .unwrap_err();
    assert_eq!(err.code, "pane_busy");
    assert_eq!(spawner.count(), 1);
}

#[cfg(windows)]
#[tokio::test]
async fn pane_exec_on_an_idle_shell_swaps_and_ignores_the_old_exit() {
    let (bin, cwd) = exec_dirs("idle");
    let (mut app, pane_id, terminal_id, spawner) = dormant_app(None);
    cache_probe(&mut app);
    let old_completed = install_shell(&mut app, &terminal_id);
    app.shell_on_demand.test_process_views = VecDeque::from([idle_view(false), idle_view(false)]);
    let public = app.public_pane_id(0, pane_id).unwrap();
    app.pane_exec(
        exec_params(&public, &["tool"], Some((&bin, &cwd))),
        Instant::now(),
    )
    .unwrap();
    assert_eq!(spawner.count(), 1);
    // M3: the reply is returned while the old shell (and the calling CLI in
    // it) still runs; it ends only on a later loop turn.
    let now = Instant::now();
    assert_eq!(app.shell_on_demand.retired.len(), 1);
    let deadline = app.shell_on_demand_deadline().unwrap();
    assert!(deadline >= now + PANE_EXEC_SHUTDOWN_DELAY - Duration::from_millis(100));
    assert!(!app.run_shell_on_demand_deadline(now));
    assert_eq!(app.shell_on_demand.retired.len(), 1);
    assert!(app
        .run_shell_on_demand_deadline(now + PANE_EXEC_SHUTDOWN_DELAY + Duration::from_millis(10)));
    assert!(app.shell_on_demand.retired.is_empty());
    old_completed.store(true, Ordering::SeqCst);
    // The new root runs; then the old shell's exit arrives (A4).
    let mut new_root = app.terminal_runtimes.remove(&terminal_id).unwrap();
    let _new = new_root.test_mark_child_running();
    app.terminal_runtimes.insert(terminal_id.clone(), new_root);
    app.handle_internal_event(pane_died(pane_id));
    assert!(app.find_pane(pane_id).is_some());
    assert!(!runtime(&app, &terminal_id).is_detached());
    assert_eq!(
        app.state.terminals.get(&terminal_id).unwrap().launch_argv,
        Some(vec!["tool".to_string()])
    );
}

#[cfg(windows)]
#[tokio::test]
async fn pane_exec_refusals_leave_the_pane_unchanged() {
    let (bin, cwd) = exec_dirs("refuse");
    let (mut app, pane_id, terminal_id, spawner) = dormant_app(None);
    cache_probe(&mut app);
    let public = app.public_pane_id(0, pane_id).unwrap();
    let _shell = install_shell(&mut app, &terminal_id);
    let exec = |argv: &[&str]| exec_params(&public, argv, Some((&bin, &cwd)));

    // S24: the shell runs something else.
    app.shell_on_demand.test_process_views = VecDeque::from([idle_view(true)]);
    let err = app.pane_exec(exec(&["tool"]), Instant::now()).unwrap_err();
    assert_eq!(err.code, "pane_busy");
    assert_eq!(spawner.count(), 0);

    // A13: a job appears between the check and the swap.
    app.shell_on_demand.test_process_views = VecDeque::from([idle_view(false), idle_view(true)]);
    let err = app.pane_exec(exec(&["tool"]), Instant::now()).unwrap_err();
    assert_eq!(err.code, "pane_busy");
    assert_eq!(spawner.count(), 1, "created, then stopped");
    assert!(app.shell_on_demand.launch_record(&terminal_id).is_none());
    assert!(!runtime(&app, &terminal_id).is_detached());

    // S23: spawn failure.
    spawner.fail.store(true, Ordering::SeqCst);
    app.shell_on_demand.test_process_views = VecDeque::from([idle_view(false)]);
    let err = app.pane_exec(exec(&["tool"]), Instant::now()).unwrap_err();
    assert_eq!(err.code, "spawn_failed");
    spawner.fail.store(false, Ordering::SeqCst);
    assert!(app
        .state
        .terminals
        .get(&terminal_id)
        .unwrap()
        .launch_argv
        .is_none());

    // Batch arguments the direct path cannot pass literally.
    app.shell_on_demand.test_process_views = VecDeque::from([idle_view(false)]);
    let err = app
        .pane_exec(exec(&["launcher", "two words"]), Instant::now())
        .unwrap_err();
    assert_eq!(err.code, "unsupported_program");
    app.shell_on_demand.test_process_views = VecDeque::from([idle_view(false)]);
    let err = app
        .pane_exec(exec(&["missing-tool"]), Instant::now())
        .unwrap_err();
    assert_eq!(err.code, "unsupported_program");

    // ResumePending.
    app.state
        .terminals
        .get_mut(&terminal_id)
        .unwrap()
        .pending_agent_resume_plan = Some(crate::agent_resume::AgentResumePlan {
        agent: "codex".into(),
        argv: vec!["codex".into()],
        dedupe_key: "k".into(),
    });
    let err = app.pane_exec(exec(&["tool"]), Instant::now()).unwrap_err();
    assert_eq!(err.code, "pane_busy");
    app.state
        .terminals
        .get_mut(&terminal_id)
        .unwrap()
        .pending_agent_resume_plan = None;

    // Unavailable: no runtime.
    let shell = app.terminal_runtimes.remove(&terminal_id).unwrap();
    let err = app.pane_exec(exec(&["tool"]), Instant::now()).unwrap_err();
    assert_eq!(err.code, "pane_busy");
    app.terminal_runtimes.insert(terminal_id.clone(), shell);

    // Feature off.
    app.shell_on_demand.enabled = false;
    let err = app.pane_exec(exec(&["tool"]), Instant::now()).unwrap_err();
    assert_eq!(err.code, "unsupported");
    assert_eq!(spawner.count(), 2);
}

/// B1: a caller outside the pane's shell (another pane, an agent, a script)
/// cannot replace the shell; a dormant pane, which holds no process, may
/// still be targeted from outside.
#[cfg(windows)]
#[tokio::test]
async fn pane_exec_from_outside_the_pane_cannot_replace_its_shell() {
    let (bin, cwd) = exec_dirs("outside");
    let (mut app, pane_id, terminal_id, spawner) = dormant_app(None);
    cache_probe(&mut app);
    let public = app.public_pane_id(0, pane_id).unwrap();
    let _shell = install_shell(&mut app, &terminal_id);
    // The shell has no children at all, and the caller is elsewhere.
    app.shell_on_demand.test_process_views =
        VecDeque::from([Some(crate::platform::PaneExecProcessView {
            root_pid: 4240,
            root_name: "pwsh.exe".into(),
            descendants: Vec::new(),
            caller_chain: vec![9000, 8999, 100],
        })]);
    let err = app
        .pane_exec(
            exec_params(&public, &["tool"], Some((&bin, &cwd))),
            Instant::now(),
        )
        .unwrap_err();
    assert_eq!(err.code, "caller_outside_pane");
    // An API caller that sends no pid is outside too.
    app.shell_on_demand.test_process_views = VecDeque::from([idle_view(false)]);
    let mut params = exec_params(&public, &["tool"], Some((&bin, &cwd)));
    params.caller_pid = None;
    app.shell_on_demand.test_process_views =
        VecDeque::from([Some(crate::platform::PaneExecProcessView {
            root_pid: 4240,
            root_name: "pwsh.exe".into(),
            descendants: Vec::new(),
            caller_chain: Vec::new(),
        })]);
    let err = app.pane_exec(params, Instant::now()).unwrap_err();
    assert_eq!(err.code, "caller_outside_pane");
    assert_eq!(spawner.count(), 0);
    assert!(!runtime(&app, &terminal_id).is_detached());
    assert!(app.shell_on_demand.retired.is_empty());
}

/// B2, this PC's case: in PowerShell `codex` is `herdr\bin\codex.ps1` (it sets
/// `CODEX_HOME`), while a cmd-style `PATH` search finds `npm\codex.cmd`.
/// `pane exec --inherit-env` must follow the shell and refuse, never start
/// `codex.cmd`.
#[cfg(windows)]
#[tokio::test]
async fn pane_exec_with_inherit_env_follows_the_shell_not_the_path() {
    let (npm, cwd) = exec_dirs("codex-ps1");
    std::fs::write(npm.join("codex.cmd"), b"").unwrap();
    // The hazard is real in this environment: a PATH search would pick it.
    assert!(matches!(
        crate::launch_resolve::search_cmd_path(
            "codex",
            &cwd,
            Some(&npm.display().to_string()),
            Some(".COM;.EXE;.BAT;.CMD"),
            |path| path.is_file(),
        ),
        crate::launch_resolve::Lookup::Found { .. }
    ));
    let (mut app, pane_id, _terminal_id, spawner) = dormant_app(None);
    cache_probe(&mut app);
    let public = app.public_pane_id(0, pane_id).unwrap();
    let err = app
        .pane_exec(
            exec_params(&public, &["codex", "resume", "id-1"], Some((&npm, &cwd))),
            Instant::now(),
        )
        .unwrap_err();
    assert_eq!(err.code, "unsupported_program");
    assert!(err.message.contains("script"), "{}", err.message);
    assert_eq!(spawner.count(), 0);
}

/// F3: with `default_shell = cmd.exe` the search uses the pane shell's
/// environment (registry `PATH`), not the server process `PATH`.
#[cfg(windows)]
#[tokio::test]
async fn cmd_lookup_searches_the_pane_shell_path_not_the_server_path() {
    let (bin, cwd) = exec_dirs("cmd-pane-env");
    let (mut app, _pane_id, _terminal_id, _spawner) = dormant_app(None);
    app.state.default_shell = r"C:\Windows\System32\cmd.exe".into();
    app.shell_on_demand.test_cmd_env = Some(vec![
        ("Path".to_string(), bin.display().to_string()),
        ("PATHEXT".to_string(), ".COM;.EXE;.BAT;.CMD".to_string()),
    ]);
    assert_eq!(
        app.shell_on_demand_lookup("tool", &cwd, Instant::now()),
        Some(Lookup::Found {
            kind: crate::launch_resolve::CommandKind::Application,
            path: bin.join("tool.exe").display().to_string(),
        })
    );
    app.shell_on_demand.test_cmd_env = Some(Vec::new());
    assert_eq!(
        app.shell_on_demand_lookup("tool", &cwd, Instant::now()),
        Some(Lookup::NotFound)
    );
}

/// B2: with nothing cached the request starts the probe and asks the caller to
/// retry; it never falls back to a PATH search.
#[tokio::test]
async fn pane_exec_with_inherit_env_waits_for_the_probe() {
    let (mut app, pane_id, _terminal_id, spawner) = dormant_app(None);
    app.state.default_shell = "powershell.exe".into();
    let public = app.public_pane_id(0, pane_id).unwrap();
    let dir = std::env::temp_dir();
    let err = app
        .pane_exec(
            exec_params(&public, &["tool"], Some((&dir, &dir))),
            Instant::now(),
        )
        .unwrap_err();
    assert_eq!(err.code, "probe_pending");
    assert_eq!(spawner.count(), 0);
}

/// M2: a probe that never reports (its pipe held open by a profile child)
/// counts as unanswered after its deadline, and every name then takes the
/// typed path instead of waiting forever.
#[tokio::test]
async fn stuck_probe_expires_to_the_typed_path() {
    let (mut app, _pane_id, _terminal_id, _spawner) = dormant_app(None);
    app.state.default_shell = "powershell.exe".into();
    let t0 = Instant::now();
    app.shell_on_demand.probe_running = true;
    app.shell_on_demand.probe_started_at = Some(t0);
    app.shell_on_demand.governor.started(InFlight::Probe, t0);
    let cwd = std::env::temp_dir();
    assert_eq!(
        app.shell_on_demand_lookup("codex", &cwd, t0 + Duration::from_secs(5)),
        None
    );
    let late = t0 + SHELL_PROBE_TIMEOUT + PROBE_REPORT_GRACE;
    assert_eq!(
        app.shell_on_demand_lookup("codex", &cwd, late),
        Some(Lookup::Unavailable)
    );
    assert!(!app.shell_on_demand.probe_running);
    assert_eq!(
        app.shell_on_demand_lookup("anything-else", &cwd, late),
        Some(Lookup::Unavailable)
    );
}

/// M2 at the pipe: a fake reader that never closes its output yields an error
/// at the deadline instead of blocking.
#[test]
fn probe_output_that_never_closes_times_out() {
    let (sender, receiver) = std::sync::mpsc::channel::<Vec<u8>>();
    let started = Instant::now();
    let result =
        crate::launch_resolve::finish_probe_output(&receiver, started + Duration::from_millis(200));
    assert!(result.is_err());
    assert!(started.elapsed() < Duration::from_secs(5));
    drop(sender);
    let (sender, receiver) = std::sync::mpsc::channel::<Vec<u8>>();
    sender.send(b"done".to_vec()).unwrap();
    assert_eq!(
        crate::launch_resolve::finish_probe_output(&receiver, Instant::now()).unwrap(),
        b"done"
    );
}

/// m2: a woken shell that showed its prompt and was told to `exit` within the
/// startup window closes as upstream does; it is not a failed start.
#[tokio::test]
async fn shell_that_showed_a_prompt_and_exited_is_not_a_failed_start() {
    let (mut app, pane_id, terminal_id, spawner) = dormant_app(Some("kept history\r\n"));
    runtime(&app, &terminal_id)
        .try_send_bytes(Bytes::from_static(b"exit\r"))
        .unwrap();
    let wakes = ready_wakes(&mut app).await;
    app.handle_pane_wake(pane_id, wakes[0].1, Instant::now());
    assert_eq!(spawner.count(), 1);
    app.state.default_shell = "powershell.exe".into();
    let shell = runtime(&app, &terminal_id);
    shell.test_process_pty_bytes(b"PS C:\\> ");
    shell.test_report_prompt(std::env::temp_dir());
    app.handle_internal_event(pane_died(pane_id));
    assert!(
        app.find_pane(pane_id).is_none(),
        "the pane closes as upstream"
    );
    assert!(!app.shell_on_demand.governor.cooling_down(Instant::now()));
}

/// Recheck R-1: a woken shell that dies without drawing anything after the
/// 3 s window is still a failed start. The pane stays dormant and keeps the
/// session reference it held from an earlier refused resume.
#[tokio::test]
async fn silent_shell_exit_after_three_seconds_keeps_the_pane_and_its_session() {
    let (mut app, pane_id, terminal_id, spawner) = dormant_app(Some("kept history\r\n"));
    app.state
        .terminals
        .get_mut(&terminal_id)
        .unwrap()
        .set_persisted_agent_session(agent_session("sess-1"));
    runtime(&app, &terminal_id)
        .try_send_bytes(Bytes::from_static(b"x"))
        .unwrap();
    let wakes = ready_wakes(&mut app).await;
    app.handle_pane_wake(pane_id, wakes[0].1, Instant::now());
    assert_eq!(spawner.count(), 1);
    app.shell_on_demand
        .launches
        .get_mut(&terminal_id)
        .unwrap()
        .started_at = Instant::now() - Duration::from_secs(4);
    app.handle_internal_event(pane_died(pane_id));
    assert!(app.find_pane(pane_id).is_some(), "the pane is not closed");
    assert_eq!(
        app.state
            .terminals
            .get(&terminal_id)
            .and_then(|terminal| terminal.persisted_agent_session.as_ref())
            .map(|session| session.session_ref.value.as_str()),
        Some("sess-1")
    );
    assert!(runtime(&app, &terminal_id)
        .detached_notice()
        .unwrap_or_default()
        .contains("exited during startup"));
}

/// m2, the other side: ConPTY clearing the screen is not output, so a shell
/// that died before drawing anything is still a failed start.
#[tokio::test]
async fn shell_that_only_cleared_the_screen_is_a_failed_start() {
    let (mut app, pane_id, terminal_id, spawner) = dormant_app(Some("kept history\r\n"));
    runtime(&app, &terminal_id)
        .try_send_bytes(Bytes::from_static(b"x"))
        .unwrap();
    let wakes = ready_wakes(&mut app).await;
    app.handle_pane_wake(pane_id, wakes[0].1, Instant::now());
    assert_eq!(spawner.count(), 1);
    runtime(&app, &terminal_id).test_process_pty_bytes(b"\x1b[H\x1b[2J\x1b[?1004h");
    app.handle_internal_event(pane_died(pane_id));
    assert!(app.find_pane(pane_id).is_some());
    assert!(runtime(&app, &terminal_id)
        .detached_notice()
        .unwrap_or_default()
        .contains("exited during startup"));
}

/// Canary F1: ConPTY's setup bytes (mode switches, clear) are content but
/// not readiness. The next shell start waits for the prompt hook's OSC 9;9.
#[tokio::test]
async fn conpty_setup_bytes_do_not_release_the_shell_start_gate() {
    let (mut app, pane_id, terminal_id, spawner) = dormant_app(Some("kept history\r\n"));
    app.state.default_shell = "powershell.exe".into();
    runtime(&app, &terminal_id)
        .try_send_bytes(Bytes::from_static(b"x"))
        .unwrap();
    let wakes = ready_wakes(&mut app).await;
    let t0 = Instant::now();
    app.handle_pane_wake(pane_id, wakes[0].1, t0);
    assert_eq!(spawner.count(), 1);
    let shell = runtime(&app, &terminal_id);
    shell.test_process_pty_bytes(b"\x1b[?9001h\x1b[?1004h\x1b[H\x1b[2J\x1b[?25h");
    shell.test_process_pty_bytes(b"Windows PowerShell\r\nCopyright (C) Microsoft Corporation.\r\n");
    let other = TerminalId::alloc();
    assert_eq!(
        app.governor_permit(t0, Some(&other)),
        Permit::WaitUntil(t0 + SHELL_START_IN_FLIGHT),
        "setup bytes and banner text must not end the start window"
    );
    runtime(&app, &terminal_id).test_report_prompt(std::env::temp_dir());
    assert_eq!(app.governor_permit(t0, Some(&other)), Permit::Go);
}

/// F1 for shells without the prompt hook: a clear is not readiness, the
/// shell's own text is.
#[tokio::test]
async fn shell_without_prompt_hook_is_ready_on_its_own_text() {
    let (mut app, pane_id, terminal_id, spawner) = dormant_app(Some("kept history\r\n"));
    app.state.default_shell = "cmd.exe".into();
    runtime(&app, &terminal_id)
        .try_send_bytes(Bytes::from_static(b"x"))
        .unwrap();
    let wakes = ready_wakes(&mut app).await;
    let t0 = Instant::now();
    app.handle_pane_wake(pane_id, wakes[0].1, t0);
    assert_eq!(spawner.count(), 1);
    let other = TerminalId::alloc();
    runtime(&app, &terminal_id).test_process_pty_bytes(b"\x1b[?9001h\x1b[H\x1b[2J");
    assert!(matches!(
        app.governor_permit(t0, Some(&other)),
        Permit::WaitUntil(_)
    ));
    runtime(&app, &terminal_id)
        .test_process_pty_bytes(b"Microsoft Windows [Version 10.0]\r\n\r\nC:\\work>");
    assert_eq!(app.governor_permit(t0, Some(&other)), Permit::Go);
}

/// F1 and A3 share one notion: PowerShell that printed profile errors and
/// died before its first prompt is a failed start.
#[tokio::test]
async fn powershell_dying_before_its_first_prompt_is_a_failed_start() {
    let (mut app, pane_id, terminal_id, spawner) = dormant_app(Some("kept history\r\n"));
    app.state.default_shell = "powershell.exe".into();
    runtime(&app, &terminal_id)
        .try_send_bytes(Bytes::from_static(b"x"))
        .unwrap();
    let wakes = ready_wakes(&mut app).await;
    app.handle_pane_wake(pane_id, wakes[0].1, Instant::now());
    assert_eq!(spawner.count(), 1);
    runtime(&app, &terminal_id).test_process_pty_bytes(b"profile.ps1 : error loading module\r\n");
    app.handle_internal_event(pane_died(pane_id));
    assert!(app.find_pane(pane_id).is_some());
    assert!(runtime(&app, &terminal_id)
        .detached_notice()
        .unwrap_or_default()
        .contains("exited during startup"));
}

/// Canary F1 on a real PowerShell: the first ConPTY bytes arrive well before
/// the prompt hook's OSC 9;9, and readiness follows the marker. Starts one
/// `powershell.exe`. Run with
/// `HERDR_TEST_REAL_SHELL=1 cargo test --bin herdr real_powershell_prompt -- --ignored --test-threads=1 --nocapture`.
#[cfg(windows)]
#[tokio::test]
#[ignore = "starts a real powershell.exe; opt in with HERDR_TEST_REAL_SHELL=1"]
async fn real_powershell_prompt_marker_arrives_after_setup_bytes() {
    if std::env::var("HERDR_TEST_REAL_SHELL").as_deref() != Ok("1") {
        return;
    }
    let (events, _rx) = tokio::sync::mpsc::channel(256);
    let started = Instant::now();
    let runtime = TerminalRuntime::spawn(
        PaneId::from_raw(91),
        24,
        100,
        std::env::temp_dir(),
        0,
        Default::default(),
        None,
        crate::pane::PaneShellConfig::new(
            "powershell.exe",
            crate::config::ShellModeConfig::NonLogin,
        ),
        &crate::pane::PaneLaunchEnv::default(),
        events,
        Arc::new(tokio::sync::Notify::new()),
        Arc::new(crate::render_signal::RenderSignal::new()),
    )
    .unwrap();
    let (mut first_bytes, mut prompt) = (None, None);
    while started.elapsed() < Duration::from_secs(30) && prompt.is_none() {
        if first_bytes.is_none() && runtime.content_seq() > 0 {
            first_bytes = Some(started.elapsed());
        }
        if runtime.shell_prompt_seen() {
            prompt = Some(started.elapsed());
        }
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    runtime.shutdown();
    eprintln!("first bytes after {first_bytes:?}, prompt marker after {prompt:?}");
    let (first_bytes, prompt) = (first_bytes.unwrap(), prompt.unwrap());
    assert!(first_bytes < prompt, "setup bytes must come first");
    assert!(
        prompt < SHELL_START_IN_FLIGHT,
        "the timeout must exceed a normal start"
    );
}

#[test]
fn session_ref_ledger_lines_are_appended_as_json() {
    let path =
        std::env::temp_dir().join(format!("herdr-session-refs-{}.jsonl", std::process::id()));
    let _ = std::fs::remove_file(&path);
    append_json_line(&path, &serde_json::json!({"session": "a"})).unwrap();
    append_json_line(&path, &serde_json::json!({"session": "b"})).unwrap();
    let text = std::fs::read_to_string(&path).unwrap();
    let lines: Vec<serde_json::Value> = text
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    assert_eq!(lines.len(), 2);
    assert_eq!(lines[1]["entry"]["session"], "b");
    let _ = std::fs::remove_file(&path);
}
