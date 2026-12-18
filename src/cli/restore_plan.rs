//! `herdr session restore-plan`: offline dry run of what the next restore does
//! for every saved pane (shell on demand, design section 11). It reads the
//! saved snapshot and config, asks the configured shell once, and writes
//! nothing.

use crate::launch_resolve::{ConfiguredShell, LaunchDecision, Lookup, ViaShellReason};
use crate::persist::{RestorePlanEntry, RestorePlanKind};

pub(super) fn run(args: &[String]) -> std::io::Result<i32> {
    let usage = "usage: herdr [--session <name>] session restore-plan [--json]";
    let mut json = false;
    for arg in args {
        match arg.as_str() {
            "--json" => json = true,
            "help" | "--help" | "-h" => {
                eprintln!("{usage}");
                return Ok(0);
            }
            _ => {
                eprintln!("{usage}");
                return Ok(2);
            }
        }
    }
    let Some(snapshot) = crate::persist::load() else {
        eprintln!("no readable saved session");
        return Ok(1);
    };
    let config = crate::config::Config::load().config;
    let shell_on_demand =
        crate::launch_resolve::shell_on_demand_from_config(config.experimental.shell_on_demand);
    let entries = crate::persist::restore_plan_preview(
        &snapshot,
        config.session.resume_agents_on_restore,
        shell_on_demand,
    );
    let shell = crate::pane::pane_shell(&config.terminal.default_shell);
    let resolver = Resolver::new(&shell, shell_on_demand, &entries);
    let rows: Vec<serde_json::Value> = entries
        .iter()
        .map(|entry| plan_row(entry, &resolver))
        .collect();
    if json {
        println!(
            "{}",
            serde_json::to_string(&serde_json::json!({
                "shell": shell,
                "shell_on_demand": shell_on_demand,
                "panes": rows,
            }))
            .map_err(std::io::Error::other)?
        );
    } else {
        println!("shell: {shell} · shell_on_demand: {shell_on_demand}");
        for row in &rows {
            println!("{}", text_row(row));
        }
    }
    Ok(0)
}

/// Launch decisions for resumes, with one shell probe for all programs.
struct Resolver {
    shell_on_demand: bool,
    configured: ConfiguredShell,
    probe: Option<crate::launch_resolve::ShellProbeResult>,
    /// The environment a `cmd.exe` pane shell would start with, read once, so
    /// the dry run searches the same `PATH` as the restore (F3).
    cmd_env: std::cell::OnceCell<Vec<(String, String)>>,
}

impl Resolver {
    fn new(shell: &str, shell_on_demand: bool, entries: &[RestorePlanEntry]) -> Self {
        let configured = crate::launch_resolve::classify_configured_shell(shell);
        let probe = (shell_on_demand && configured == ConfiguredShell::PowerShell).then(|| {
            let mut names: Vec<String> = entries
                .iter()
                .filter_map(|entry| match &entry.kind {
                    RestorePlanKind::Resume { argv, .. } => argv.first().cloned(),
                    _ => None,
                })
                .collect();
            names.sort_by_key(|name| name.to_ascii_lowercase());
            names.dedup_by(|a, b| a.eq_ignore_ascii_case(b));
            crate::launch_resolve::run_shell_probe_blocking(shell, names)
        });
        Self {
            shell_on_demand,
            configured,
            probe,
            cmd_env: std::cell::OnceCell::new(),
        }
    }

    fn decide(&self, argv: &[String], cwd: &std::path::Path) -> LaunchDecision {
        if !self.shell_on_demand {
            return LaunchDecision::ViaShell(ViaShellReason::FeatureOff);
        }
        let Some(program) = argv.first() else {
            return LaunchDecision::ViaShell(ViaShellReason::EmptyArgv);
        };
        let lookup = match self.configured {
            ConfiguredShell::Unsupported => {
                return LaunchDecision::ViaShell(ViaShellReason::UnsupportedShell)
            }
            ConfiguredShell::Cmd => crate::launch_resolve::search_cmd_path_in_env(
                program,
                cwd,
                self.cmd_env.get_or_init(|| {
                    crate::pane::pane_shell_environment(&crate::pane::PaneLaunchEnv::default())
                }),
                |path| path.is_file(),
            ),
            ConfiguredShell::PowerShell => self
                .probe
                .as_ref()
                .and_then(|probe| probe.lookup(program))
                .unwrap_or(Lookup::Unavailable),
        };
        crate::launch_resolve::decide_launch(
            argv,
            &lookup,
            std::env::var("ComSpec").ok().as_deref(),
        )
    }
}

fn plan_row(entry: &RestorePlanEntry, resolver: &Resolver) -> serde_json::Value {
    let (kind, program, argv, agent) = match &entry.kind {
        RestorePlanKind::Unavailable(reason) => {
            (format!("unavailable ({reason})"), None, None, None)
        }
        RestorePlanKind::Dormant { duplicate: false } => ("dormant".to_string(), None, None, None),
        RestorePlanKind::Dormant { duplicate: true } => {
            ("dormant (duplicate session)".to_string(), None, None, None)
        }
        RestorePlanKind::Shell => ("shell".to_string(), None, None, None),
        RestorePlanKind::Resume { agent, argv } => {
            let decision = resolver.decide(argv, &entry.cwd);
            (
                decision.label(),
                decision.program_path().map(str::to_string),
                Some(argv.clone()),
                Some(agent.clone()),
            )
        }
    };
    serde_json::json!({
        "workspace": entry.workspace,
        "tab": entry.tab,
        "pane": entry.pane,
        "kind": kind,
        "program": program,
        "argv": argv,
        "cwd": entry.cwd.display().to_string(),
        "cwd_exists": entry.cwd.is_dir(),
        "agent": agent.or_else(|| entry.agent_session.as_ref().map(|(agent, _)| agent.clone())),
        "session": entry.agent_session.as_ref().map(|(_, session)| session.clone()),
    })
}

fn text_row(row: &serde_json::Value) -> String {
    let field = |name: &str| row[name].as_str().unwrap_or("-").to_string();
    let argv = row["argv"]
        .as_array()
        .map(|argv| {
            argv.iter()
                .filter_map(|arg| arg.as_str())
                .collect::<Vec<_>>()
                .join(" ")
        })
        .unwrap_or_else(|| "-".into());
    format!(
        "{}/{}/{}\t{}\tagent={} session={}\tprogram={}\targv={}\tcwd={}",
        field("workspace"),
        row["tab"],
        row["pane"],
        field("kind"),
        field("agent"),
        field("session"),
        field("program"),
        argv,
        field("cwd"),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn flag_off_resumes_keep_the_shell() {
        let resolver = Resolver {
            shell_on_demand: false,
            configured: ConfiguredShell::PowerShell,
            probe: None,
            cmd_env: std::cell::OnceCell::new(),
        };
        assert_eq!(
            resolver.decide(&["codex".into()], std::path::Path::new(".")),
            LaunchDecision::ViaShell(ViaShellReason::FeatureOff)
        );
    }

    #[test]
    fn unsupported_shell_and_missing_probe_keep_the_shell() {
        let mut resolver = Resolver {
            shell_on_demand: true,
            configured: ConfiguredShell::Unsupported,
            probe: None,
            cmd_env: std::cell::OnceCell::new(),
        };
        assert_eq!(
            resolver.decide(&["codex".into()], std::path::Path::new(".")),
            LaunchDecision::ViaShell(ViaShellReason::UnsupportedShell)
        );
        resolver.configured = ConfiguredShell::PowerShell;
        assert_eq!(
            resolver.decide(&["codex".into()], std::path::Path::new(".")),
            LaunchDecision::ViaShell(ViaShellReason::ProbeUnavailable)
        );
    }

    #[test]
    fn rows_name_kind_agent_and_session() {
        let resolver = Resolver {
            shell_on_demand: true,
            configured: ConfiguredShell::Unsupported,
            probe: None,
            cmd_env: std::cell::OnceCell::new(),
        };
        let entry = RestorePlanEntry {
            workspace: "w".into(),
            tab: 0,
            pane: 3,
            cwd: std::path::PathBuf::from("."),
            agent_session: Some(("codex".into(), "id-1".into())),
            kind: RestorePlanKind::Dormant { duplicate: true },
        };
        let row = plan_row(&entry, &resolver);
        assert_eq!(row["kind"], "dormant (duplicate session)");
        assert_eq!(row["agent"], "codex");
        assert_eq!(row["session"], "id-1");
        assert!(text_row(&row).contains("dormant (duplicate session)"));
    }
}
