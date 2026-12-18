//! Shell-on-demand launch decisions.
//!
//! On Windows a pane shell costs about 65 MiB and cannot `exec` the agent it
//! starts, so every agent pane keeps a waiting shell. With
//! `[experimental] shell_on_demand` herdr starts a program directly when it can
//! show that the configured shell would run exactly that program, and leaves
//! panes without a process until the first input otherwise.
//!
//! Everything here is pure and platform-neutral so every branch is unit-tested
//! on every host. The decision points take the launch target as a parameter;
//! only the Windows target enables the feature.

use std::path::Path;

/// Input a dormant pane accepts before its shell has started.
pub(crate) const MAX_DETACHED_INPUT_BYTES: usize = 64 * 1024;
/// `cmd.exe` rejects longer command lines.
const MAX_DIRECT_CMD_UTF16_UNITS: usize = 8000;
/// Environment variable that marks a process herdr started as a pane root.
// Read by real direct launches only; unit tests never start one.
#[cfg_attr(test, allow(dead_code))]
pub(crate) const HERDR_PANE_DIRECT_ENV_VAR: &str = "HERDR_PANE_DIRECT";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum LaunchTarget {
    Windows,
    Other,
}

impl LaunchTarget {
    pub(crate) fn current() -> Self {
        if cfg!(windows) {
            Self::Windows
        } else {
            Self::Other
        }
    }
}

/// Whether the feature applies for a target and configured flag.
pub(crate) fn shell_on_demand_applies(target: LaunchTarget, configured: bool) -> bool {
    target == LaunchTarget::Windows && configured
}

/// `[experimental] shell_on_demand` defaults to on; only Windows enables it.
pub(crate) fn shell_on_demand_from_config(configured: Option<bool>) -> bool {
    shell_on_demand_applies(LaunchTarget::current(), configured.unwrap_or(true))
}

/// The configured pane shell, as far as launch resolution is concerned.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ConfiguredShell {
    /// PowerShell 5.1 or 7: resolution asks the shell itself (probe).
    PowerShell,
    /// `cmd.exe`: resolution is `PATH` + `PATHEXT`, no probe.
    Cmd,
    /// Any other shell: every launch keeps the legacy path.
    Unsupported,
}

pub(crate) fn classify_configured_shell(default_shell: &str) -> ConfiguredShell {
    let name = default_shell
        .trim()
        .rsplit(['\\', '/'])
        .next()
        .unwrap_or_default()
        .to_ascii_lowercase();
    let stem = name.strip_suffix(".exe").unwrap_or(&name);
    match stem {
        "powershell" | "pwsh" => ConfiguredShell::PowerShell,
        "cmd" => ConfiguredShell::Cmd,
        _ => ConfiguredShell::Unsupported,
    }
}

/// `Get-Command` command types, reduced to what the decision needs.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum CommandKind {
    Application,
    ExternalScript,
    Function,
    Alias,
    Cmdlet,
    Other(String),
}

impl CommandKind {
    pub(crate) fn from_powershell(value: &str) -> Self {
        match value {
            "Application" => Self::Application,
            "ExternalScript" => Self::ExternalScript,
            "Function" | "Filter" => Self::Function,
            "Alias" => Self::Alias,
            "Cmdlet" => Self::Cmdlet,
            other => Self::Other(other.to_string()),
        }
    }

    fn label(&self) -> &str {
        match self {
            Self::Application => "application",
            Self::ExternalScript => "script",
            Self::Function => "function",
            Self::Alias => "alias",
            Self::Cmdlet => "cmdlet",
            Self::Other(value) => value,
        }
    }
}

/// What the configured shell would run for one command name.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Lookup {
    /// The shell could not be asked (probe failed, timed out, unsupported).
    Unavailable,
    NotFound,
    /// `cmd.exe` would run a file in the pane cwd before searching `PATH`.
    ShadowedByCwd,
    Found {
        kind: CommandKind,
        path: String,
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum ViaShellReason {
    FeatureOff,
    UnsupportedShell,
    ProbeUnavailable,
    NotFound,
    ShadowedByCwd,
    NotAnApplication(String),
    Extension,
    Arguments,
    LauncherPath,
    ComSpec,
    TooLong,
    EmptyArgv,
}

impl std::fmt::Display for ViaShellReason {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::FeatureOff => f.write_str("shell_on_demand off"),
            Self::UnsupportedShell => f.write_str("unsupported default_shell"),
            Self::ProbeUnavailable => f.write_str("shell probe unavailable"),
            Self::NotFound => f.write_str("command not found"),
            Self::ShadowedByCwd => f.write_str("a file in the pane cwd shadows the command"),
            Self::NotAnApplication(kind) => write!(f, "resolves to a {kind}"),
            Self::Extension => f.write_str("unsupported program extension"),
            Self::Arguments => f.write_str("arguments need shell quoting"),
            Self::LauncherPath => f.write_str("launcher path is not a plain absolute path"),
            Self::ComSpec => f.write_str("ComSpec is not cmd.exe"),
            Self::TooLong => f.write_str("command line too long"),
            Self::EmptyArgv => f.write_str("empty argv"),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum LaunchDecision {
    /// Start the program itself as the pane root.
    DirectExe { program: String, args: Vec<String> },
    /// Start `%ComSpec% /d /c <command_line>` for a batch launcher.
    DirectCmd {
        launcher: String,
        command_line: String,
    },
    /// Spawn the configured shell and type the command (upstream behaviour).
    ViaShell(ViaShellReason),
}

impl LaunchDecision {
    #[cfg(test)]
    pub(crate) fn is_direct(&self) -> bool {
        !matches!(self, Self::ViaShell(_))
    }

    /// Dry-run label shared with `session restore-plan`.
    pub(crate) fn label(&self) -> String {
        match self {
            Self::DirectExe { .. } => "direct-exe".into(),
            Self::DirectCmd { .. } => "direct-cmd".into(),
            Self::ViaShell(reason) => format!("via-shell ({reason})"),
        }
    }

    pub(crate) fn program_path(&self) -> Option<&str> {
        match self {
            Self::DirectExe { program, .. } => Some(program),
            Self::DirectCmd { launcher, .. } => Some(launcher),
            Self::ViaShell(_) => None,
        }
    }
}

/// Decide how to launch `argv` from what the configured shell would run for
/// `argv[0]` (design section 5.3). Anything that cannot be shown to be the same
/// program with the same arguments keeps the legacy shell path (I3).
pub(crate) fn decide_launch(
    argv: &[String],
    lookup: &Lookup,
    comspec: Option<&str>,
) -> LaunchDecision {
    let Some(args) = argv.get(1..) else {
        return LaunchDecision::ViaShell(ViaShellReason::EmptyArgv);
    };
    let path = match lookup {
        Lookup::Unavailable => return LaunchDecision::ViaShell(ViaShellReason::ProbeUnavailable),
        Lookup::NotFound => return LaunchDecision::ViaShell(ViaShellReason::NotFound),
        Lookup::ShadowedByCwd => return LaunchDecision::ViaShell(ViaShellReason::ShadowedByCwd),
        Lookup::Found {
            kind: CommandKind::Application,
            path,
        } => path,
        Lookup::Found { kind, .. } => {
            return LaunchDecision::ViaShell(ViaShellReason::NotAnApplication(
                kind.label().to_string(),
            ))
        }
    };
    if !is_plain_absolute_windows_path(path) {
        return LaunchDecision::ViaShell(ViaShellReason::LauncherPath);
    }
    match windows_extension(path).as_deref() {
        Some("exe" | "com") => LaunchDecision::DirectExe {
            program: path.clone(),
            args: args.to_vec(),
        },
        Some("cmd" | "bat") => direct_cmd_decision(path, args, comspec),
        _ => LaunchDecision::ViaShell(ViaShellReason::Extension),
    }
}

fn direct_cmd_decision(launcher: &str, args: &[String], comspec: Option<&str>) -> LaunchDecision {
    // cmd reparses the batch file's %*; only literal tokens pass through it
    // unchanged, so anything else keeps the shell's own quoting.
    if !args.iter().all(|arg| is_literal_batch_argument(arg)) {
        return LaunchDecision::ViaShell(ViaShellReason::Arguments);
    }
    if launcher.contains(['%', '!', '"', '\r', '\n']) || launcher.starts_with(['\\', '/']) {
        return LaunchDecision::ViaShell(ViaShellReason::LauncherPath);
    }
    if let Some(comspec) = comspec.filter(|value| !value.is_empty()) {
        let file_name = comspec.rsplit(['\\', '/']).next().unwrap_or_default();
        if !is_plain_absolute_windows_path(comspec) || !file_name.eq_ignore_ascii_case("cmd.exe") {
            return LaunchDecision::ViaShell(ViaShellReason::ComSpec);
        }
    }
    let command_line = direct_cmd_command_line(launcher, args);
    if command_line.encode_utf16().count() >= MAX_DIRECT_CMD_UTF16_UNITS {
        return LaunchDecision::ViaShell(ViaShellReason::TooLong);
    }
    LaunchDecision::DirectCmd {
        launcher: launcher.to_string(),
        command_line,
    }
}

/// `cmd /c` strips the outer quotes and keeps the inner pair around the
/// absolute launcher path, including paths with spaces.
pub(crate) fn direct_cmd_command_line(launcher: &str, args: &[String]) -> String {
    if args.is_empty() {
        format!(r#"""{launcher}"""#)
    } else {
        format!(r#"""{launcher}" {}""#, args.join(" "))
    }
}

pub(crate) fn is_literal_batch_argument(arg: &str) -> bool {
    !arg.is_empty()
        && arg.bytes().all(|byte| {
            byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.' | b'=' | b'/' | b':')
        })
}

/// `C:\dir\file`, not UNC, not relative, not drive-relative.
fn is_plain_absolute_windows_path(path: &str) -> bool {
    let bytes = path.as_bytes();
    bytes.len() > 3
        && bytes[0].is_ascii_alphabetic()
        && bytes[1] == b':'
        && matches!(bytes[2], b'\\' | b'/')
        && !path.contains(['\r', '\n', '"'])
}

fn windows_extension(path: &str) -> Option<String> {
    let file_name = path.rsplit(['\\', '/']).next()?;
    let (_, extension) = file_name.rsplit_once('.')?;
    Some(extension.to_ascii_lowercase())
}

/// `cmd.exe` command search: the pane cwd first, then each `PATH` entry, with
/// every `PATHEXT` extension. Used for `default_shell = cmd.exe` and for
/// `pane exec --inherit-env` with the caller's environment.
pub(crate) fn search_cmd_path(
    name: &str,
    cwd: &Path,
    path_var: Option<&str>,
    pathext: Option<&str>,
    is_file: impl Fn(&Path) -> bool,
) -> Lookup {
    if name.is_empty() || name.contains(['\\', '/', ':', '"', '%', '!']) {
        return Lookup::Unavailable;
    }
    let extensions: Vec<String> = pathext
        .filter(|value| !value.trim().is_empty())
        .unwrap_or(".COM;.EXE;.BAT;.CMD")
        .split(';')
        .map(|ext| ext.trim().to_ascii_lowercase())
        .filter(|ext| ext.starts_with('.') && ext.len() > 1)
        .collect();
    let lower = name.to_ascii_lowercase();
    let candidates: Vec<String> = if extensions.iter().any(|ext| lower.ends_with(ext.as_str())) {
        vec![name.to_string()]
    } else {
        extensions
            .iter()
            .map(|ext| format!("{name}{ext}"))
            .collect()
    };
    if candidates
        .iter()
        .any(|candidate| is_file(&cwd.join(candidate)))
    {
        return Lookup::ShadowedByCwd;
    }
    for dir in path_var.unwrap_or_default().split(';') {
        let dir = dir.trim().trim_matches('"');
        if dir.is_empty() {
            continue;
        }
        if !is_plain_absolute_windows_path(dir) && !Path::new(dir).is_absolute() {
            // A relative PATH entry depends on the process cwd; give up.
            return Lookup::Unavailable;
        }
        for candidate in &candidates {
            let full = Path::new(dir).join(candidate);
            if is_file(&full) {
                return Lookup::Found {
                    kind: CommandKind::Application,
                    path: full.display().to_string(),
                };
            }
        }
    }
    Lookup::NotFound
}

/// A variable from a Windows environment block, matched without regard to
/// case (`Path` and `PATH` are the same variable).
pub(crate) fn env_value<'a>(env: &'a [(String, String)], key: &str) -> Option<&'a str> {
    env.iter()
        .rev()
        .find(|(name, _)| name.eq_ignore_ascii_case(key))
        .map(|(_, value)| value.as_str())
}

/// [`search_cmd_path`] with `PATH` and `PATHEXT` taken from `env`, the
/// environment a `cmd.exe` pane shell would start with (F3: not the server's
/// own process environment).
pub(crate) fn search_cmd_path_in_env(
    name: &str,
    cwd: &Path,
    env: &[(String, String)],
    is_file: impl Fn(&Path) -> bool,
) -> Lookup {
    search_cmd_path(
        name,
        cwd,
        env_value(env, "PATH"),
        env_value(env, "PATHEXT"),
        is_file,
    )
}

/// Programs that are shells or interpreters. A saved launcher argv naming one of
/// these is a shell pane or a script runner, never an agent launcher (A9).
pub(crate) fn is_shell_or_interpreter(program: &str) -> bool {
    if crate::platform::is_pane_shell_process_name(program) {
        return true;
    }
    let name = program
        .rsplit(['\\', '/'])
        .next()
        .unwrap_or_default()
        .to_ascii_lowercase();
    let stem = name
        .strip_suffix(".exe")
        .or_else(|| name.strip_suffix(".cmd"))
        .or_else(|| name.strip_suffix(".bat"))
        .unwrap_or(&name);
    matches!(
        stem,
        "wsl" | "ssh" | "node" | "npx" | "python" | "python3" | "py"
    )
}

fn token_names_id(token: &str, id: &str) -> bool {
    token == id || token.split_once('=').is_some_and(|(_, value)| value == id)
}

/// Rule 1 of the resume order (A8): a reported argv is used only when the pane
/// has no session reference, or when the argv names the current one.
pub(crate) fn reported_argv_names_session(argv: &[String], session_value: &str) -> bool {
    argv.iter()
        .skip(1)
        .any(|token| token_names_id(token, session_value))
}

/// Rule 2 of the resume order (design 6.2 with A9 and A10).
///
/// `launch_argv` is the launcher herdr itself started in this pane,
/// `official` is the official resume plan for the pane's current session.
/// Returns `None` when the official plan should be used.
pub(crate) fn launcher_preserving_argv(
    launch_argv: &[String],
    official: &[String],
    current_id: &str,
) -> Option<Vec<String>> {
    let (launcher, launcher_args) = launch_argv.split_first()?;
    let (official_program, official_args) = official.split_first()?;
    if launcher.is_empty() || launcher == official_program || current_id.is_empty() {
        return None;
    }
    if crate::agent_resume::validate_resume_argv(launch_argv).is_err() {
        return None;
    }
    if launcher_args.is_empty() {
        if is_shell_or_interpreter(launcher) {
            return None;
        }
        let mut argv = vec![launcher.clone()];
        argv.extend_from_slice(official_args);
        return Some(argv);
    }
    if launcher_args.len() < official_args.len() {
        return None;
    }
    // Match L's prefix against P's shape: tokens equal, except tokens of P that
    // carry the session id, where L must carry one consistent other id.
    let mut old_id: Option<&str> = None;
    for (saved, planned) in launcher_args.iter().zip(official_args) {
        if token_names_id(planned, current_id) {
            let prefix = &planned[..planned.len() - current_id.len()];
            let candidate = saved.strip_prefix(prefix)?;
            if candidate.is_empty() || old_id.is_some_and(|old| old != candidate) {
                return None;
            }
            old_id = Some(candidate);
        } else if saved != planned {
            return None;
        }
    }
    let old_id = old_id?;
    let extras = &launcher_args[official_args.len()..];
    if old_id != current_id
        && (launcher.contains(old_id) || extras.iter().any(|token| token.contains(old_id)))
    {
        // The old id appears outside the resume shape (A10): substituting
        // it there would change the launcher's other arguments.
        return None;
    }
    let mut argv = vec![launcher.clone()];
    argv.extend_from_slice(official_args);
    argv.extend_from_slice(extras);
    Some(argv)
}

/// One-line hint on a dormant pane. The UI draws it; it is never written
/// into the emulator, so it is never saved into history.
pub(crate) fn dormant_hint(notice: Option<String>, cwd: &Path) -> String {
    notice.unwrap_or_else(|| format!("shell starts on first key · {}", cwd.display()))
}

/// How long a probe may run before it is terminated.
pub(crate) const SHELL_PROBE_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(15);
/// How long a probe answer is reused.
pub(crate) const SHELL_PROBE_TTL: std::time::Duration = std::time::Duration::from_secs(600);

/// What the configured shell reported after its profile ran.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ShellProbeAnswer {
    /// The full environment after the profile ran.
    pub(crate) env: Vec<(String, String)>,
    /// First `Get-Command` result per requested name (lowercased key).
    commands: std::collections::HashMap<String, (CommandKind, String)>,
}

/// One probe run: which shell, which names were asked, and the answer.
#[derive(Debug, Clone)]
pub(crate) struct ShellProbeResult {
    pub(crate) shell: String,
    pub(crate) names: Vec<String>,
    pub(crate) answer: Result<ShellProbeAnswer, String>,
}

#[cfg(test)]
impl ShellProbeAnswer {
    pub(crate) fn for_test(commands: &[(&str, CommandKind, &str)]) -> Self {
        Self {
            env: vec![("PATH".into(), r"C:\Windows\System32".into())],
            commands: commands
                .iter()
                .map(|(name, kind, path)| {
                    (name.to_ascii_lowercase(), (kind.clone(), path.to_string()))
                })
                .collect(),
        }
    }
}

impl ShellProbeResult {
    /// The answer for `name`, or `None` when this probe did not ask for it.
    pub(crate) fn lookup(&self, name: &str) -> Option<Lookup> {
        // A failed probe answers every name: the shell cannot be asked, so
        // launches take the typed path until the cache expires.
        if self.answer.is_err() {
            return Some(Lookup::Unavailable);
        }
        if !self
            .names
            .iter()
            .any(|asked| asked.eq_ignore_ascii_case(name))
        {
            return None;
        }
        Some(match &self.answer {
            Err(_) => Lookup::Unavailable,
            Ok(answer) => match answer.commands.get(&name.to_ascii_lowercase()) {
                Some((kind, path)) => Lookup::Found {
                    kind: kind.clone(),
                    path: path.clone(),
                },
                None => Lookup::NotFound,
            },
        })
    }

    pub(crate) fn env(&self) -> Option<&[(String, String)]> {
        self.answer
            .as_ref()
            .ok()
            .map(|answer| answer.env.as_slice())
    }
}

fn quote_powershell_literal(value: &str) -> String {
    format!("'{}'", value.replace('\'', "''"))
}

/// The probe script: print, between two nonce sentinels, one JSON object with
/// the environment after the profile ran and the first `Get-Command` result
/// for each requested name (PowerShell lists results in the order it uses).
pub(crate) fn shell_probe_script(nonce: &str, names: &[String]) -> String {
    let names = names
        .iter()
        .map(|name| quote_powershell_literal(name))
        .collect::<Vec<_>>()
        .join(",");
    format!(
        "$ErrorActionPreference='SilentlyContinue'\n\
         try{{[Console]::OutputEncoding=New-Object System.Text.UTF8Encoding($false)}}catch{{}}\n\
         $r=[ordered]@{{env=[ordered]@{{}};commands=[ordered]@{{}}}}\n\
         foreach($e in [Environment]::GetEnvironmentVariables().GetEnumerator()){{$r.env[[string]$e.Key]=[string]$e.Value}}\n\
         foreach($n in @({names})){{$c=Get-Command -Name $n -CommandType All -ErrorAction SilentlyContinue|Select-Object -First 1;\
         if($c){{$r.commands[$n]=[ordered]@{{type=[string]$c.CommandType;source=[string]$c.Source}}}}}}\n\
         [Console]::Out.WriteLine('HERDR-PROBE-BEGIN-{nonce}')\n\
         [Console]::Out.WriteLine(($r|ConvertTo-Json -Compress -Depth 4))\n\
         [Console]::Out.WriteLine('HERDR-PROBE-END-{nonce}')\n"
    )
}

/// `-EncodedCommand` takes base64 of the UTF-16LE script.
pub(crate) fn encode_powershell_command(script: &str) -> String {
    use base64::Engine as _;
    let utf16 = script
        .encode_utf16()
        .flat_map(u16::to_le_bytes)
        .collect::<Vec<_>>();
    base64::engine::general_purpose::STANDARD.encode(utf16)
}

#[derive(serde::Deserialize)]
struct ProbeJson {
    #[serde(default)]
    env: std::collections::BTreeMap<String, String>,
    #[serde(default)]
    commands: std::collections::BTreeMap<String, ProbeCommandJson>,
}

#[derive(serde::Deserialize)]
struct ProbeCommandJson {
    #[serde(rename = "type")]
    command_type: String,
    #[serde(default)]
    source: String,
}

/// Parse probe stdout. Profile output around the sentinels is ignored; a
/// missing sentinel or invalid JSON is an error (the probe is unavailable).
pub(crate) fn parse_shell_probe_output(
    stdout: &str,
    nonce: &str,
) -> Result<ShellProbeAnswer, String> {
    let begin = format!("HERDR-PROBE-BEGIN-{nonce}");
    let end = format!("HERDR-PROBE-END-{nonce}");
    let mut lines = stdout.lines().map(|line| line.trim_end_matches('\r'));
    if !lines.any(|line| line == begin) {
        return Err("probe output has no begin sentinel".into());
    }
    let mut body = String::new();
    let mut closed = false;
    for line in lines {
        if line == end {
            closed = true;
            break;
        }
        body.push_str(line);
    }
    if !closed {
        return Err("probe output has no end sentinel".into());
    }
    let parsed: ProbeJson =
        serde_json::from_str(&body).map_err(|err| format!("probe output is not JSON: {err}"))?;
    Ok(ShellProbeAnswer {
        env: parsed.env.into_iter().collect(),
        commands: parsed
            .commands
            .into_iter()
            .map(|(name, command)| {
                (
                    name.to_ascii_lowercase(),
                    (
                        CommandKind::from_powershell(&command.command_type),
                        command.source,
                    ),
                )
            })
            .collect(),
    })
}

/// Run the configured shell once and ask it about `names` (design 5.2).
/// Blocks for at most `SHELL_PROBE_TIMEOUT`; any failure is recorded in the
/// result and makes every lookup `Unavailable`.
/// Wait for the probe's complete stdout until `deadline`. The shell may have
/// exited while a child it started still holds the pipe open; then the output
/// never completes and the probe counts as unanswered (M2).
// Only the Windows probe and the tests call it.
#[cfg_attr(not(windows), allow(dead_code))]
pub(crate) fn finish_probe_output(
    output: &std::sync::mpsc::Receiver<Vec<u8>>,
    deadline: std::time::Instant,
) -> Result<Vec<u8>, String> {
    let wait = deadline.saturating_duration_since(std::time::Instant::now());
    output
        .recv_timeout(wait)
        .map_err(|_| "shell probe output did not close before the deadline".to_string())
}

pub(crate) fn run_shell_probe_blocking(
    default_shell: &str,
    names: Vec<String>,
) -> ShellProbeResult {
    let nonce = format!(
        "{:x}{:x}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|elapsed| elapsed.as_nanos())
            .unwrap_or_default()
    );
    let script = shell_probe_script(&nonce, &names);
    let env = crate::pane::pane_shell_environment(
        &crate::pane::PaneLaunchEnv::default().without_pane_identity(),
    );
    let answer = crate::platform::run_shell_probe(
        default_shell,
        &encode_powershell_command(&script),
        &env,
        SHELL_PROBE_TIMEOUT,
    )
    .and_then(|stdout| parse_shell_probe_output(&stdout, &nonce));
    if let Err(err) = &answer {
        tracing::warn!(shell = default_shell, err = %err, "shell probe unavailable; launches keep the shell");
    }
    ShellProbeResult {
        shell: default_shell.to_string(),
        names,
        answer,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn argv(parts: &[&str]) -> Vec<String> {
        parts.iter().map(|part| part.to_string()).collect()
    }

    fn found(kind: CommandKind, path: &str) -> Lookup {
        Lookup::Found {
            kind,
            path: path.to_string(),
        }
    }

    const CMD: &str = r"C:\Windows\System32\cmd.exe";

    #[test]
    fn shell_on_demand_applies_only_to_windows_with_the_flag() {
        assert!(shell_on_demand_applies(LaunchTarget::Windows, true));
        assert!(!shell_on_demand_applies(LaunchTarget::Windows, false));
        assert!(!shell_on_demand_applies(LaunchTarget::Other, true));
        assert!(!shell_on_demand_applies(LaunchTarget::Other, false));
    }

    #[test]
    fn configured_shell_classification() {
        assert_eq!(
            classify_configured_shell("powershell.exe"),
            ConfiguredShell::PowerShell
        );
        assert_eq!(
            classify_configured_shell(r"C:\Users\u\AppData\Local\Microsoft\WindowsApps\pwsh.exe"),
            ConfiguredShell::PowerShell
        );
        assert_eq!(
            classify_configured_shell("PWSH"),
            ConfiguredShell::PowerShell
        );
        assert_eq!(classify_configured_shell("cmd.exe"), ConfiguredShell::Cmd);
        assert_eq!(
            classify_configured_shell(r"C:\msys64\usr\bin\bash.exe"),
            ConfiguredShell::Unsupported
        );
        assert_eq!(
            classify_configured_shell("nu"),
            ConfiguredShell::Unsupported
        );
    }

    // Acceptance check 1: every row of the decision table in 5.3.
    #[test]
    fn decision_table_rows() {
        let exe = decide_launch(
            &argv(&["agy", "--conversation", "a b"]),
            &found(CommandKind::Application, r"C:\Tools\agy.exe"),
            Some(CMD),
        );
        assert_eq!(
            exe,
            LaunchDecision::DirectExe {
                program: r"C:\Tools\agy.exe".into(),
                args: argv(&["--conversation", "a b"]),
            }
        );
        let com = decide_launch(
            &argv(&["tool"]),
            &found(CommandKind::Application, r"C:\Tools\tool.COM"),
            None,
        );
        assert!(matches!(com, LaunchDecision::DirectExe { .. }));

        let cmd = decide_launch(
            &argv(&["launcher-alt", "resume", "019a-b_c.d", "--model=x/y:z"]),
            &found(
                CommandKind::Application,
                r"C:\Users\u\AppData\Roaming\npm\launcher-alt.cmd",
            ),
            Some(CMD),
        );
        assert_eq!(
            cmd,
            LaunchDecision::DirectCmd {
                launcher: r"C:\Users\u\AppData\Roaming\npm\launcher-alt.cmd".into(),
                command_line: r#"""C:\Users\u\AppData\Roaming\npm\launcher-alt.cmd" resume 019a-b_c.d --model=x/y:z""#.into(),
            }
        );
        let bat = decide_launch(
            &argv(&["x"]),
            &found(CommandKind::Application, r"C:\Program Files\x\x.bat"),
            None,
        );
        assert_eq!(
            bat,
            LaunchDecision::DirectCmd {
                launcher: r"C:\Program Files\x\x.bat".into(),
                command_line: r#"""C:\Program Files\x\x.bat"""#.into(),
            }
        );

        for kind in [
            CommandKind::ExternalScript,
            CommandKind::Function,
            CommandKind::Alias,
            CommandKind::Cmdlet,
        ] {
            assert!(matches!(
                decide_launch(&argv(&["codex"]), &found(kind, r"C:\a\codex.ps1"), None),
                LaunchDecision::ViaShell(ViaShellReason::NotAnApplication(_))
            ));
        }
        assert_eq!(
            decide_launch(&argv(&["codex"]), &Lookup::NotFound, None),
            LaunchDecision::ViaShell(ViaShellReason::NotFound)
        );
        assert_eq!(
            decide_launch(&argv(&["codex"]), &Lookup::Unavailable, None),
            LaunchDecision::ViaShell(ViaShellReason::ProbeUnavailable)
        );
        assert_eq!(
            decide_launch(&argv(&["codex"]), &Lookup::ShadowedByCwd, None),
            LaunchDecision::ViaShell(ViaShellReason::ShadowedByCwd)
        );
        assert_eq!(
            decide_launch(&[], &found(CommandKind::Application, r"C:\a\b.exe"), None),
            LaunchDecision::ViaShell(ViaShellReason::EmptyArgv)
        );
        assert_eq!(
            decide_launch(
                &argv(&["x"]),
                &found(CommandKind::Application, r"C:\a\x.ps1"),
                None
            ),
            LaunchDecision::ViaShell(ViaShellReason::Extension)
        );
    }

    // Acceptance check 1: every DirectCmd rejection.
    #[test]
    fn direct_cmd_rejections() {
        let launch = |args: &[&str], path: &str, comspec: Option<&str>| {
            decide_launch(
                &argv(&[&["x"], args].concat()),
                &found(CommandKind::Application, path),
                comspec,
            )
        };
        let ok_path = r"C:\npm\x.cmd";
        assert!(launch(&["resume", "id"], ok_path, Some(CMD)).is_direct());
        // UNC and relative launcher paths.
        assert_eq!(
            launch(&[], r"\\server\share\x.cmd", None),
            LaunchDecision::ViaShell(ViaShellReason::LauncherPath)
        );
        assert_eq!(
            launch(&[], r"npm\x.cmd", None),
            LaunchDecision::ViaShell(ViaShellReason::LauncherPath)
        );
        for path in [r"C:\a%PATH%\x.cmd", r"C:\a!b\x.cmd"] {
            assert_eq!(
                launch(&[], path, None),
                LaunchDecision::ViaShell(ViaShellReason::LauncherPath),
                "{path}"
            );
        }
        // ComSpec must be an absolute cmd.exe.
        for comspec in [r"C:\tools\tcc.exe", "cmd.exe", r"\\srv\cmd.exe"] {
            assert_eq!(
                launch(&[], ok_path, Some(comspec)),
                LaunchDecision::ViaShell(ViaShellReason::ComSpec),
                "{comspec}"
            );
        }
        // Arguments outside the literal set.
        for arg in [
            "a b", "a\"b", "a&b", "%PATH%", "", "a^b", "a|b", "a!b", r"C:\x", "é",
        ] {
            assert_eq!(
                launch(&[arg], ok_path, Some(CMD)),
                LaunchDecision::ViaShell(ViaShellReason::Arguments),
                "{arg:?}"
            );
        }
        // Over-long command line.
        let long = "a".repeat(8000);
        assert_eq!(
            launch(&[&long], ok_path, Some(CMD)),
            LaunchDecision::ViaShell(ViaShellReason::TooLong)
        );
    }

    // S17: one quoted program path, arguments unchanged, nothing outside the
    // quoted path that cmd would expand.
    #[test]
    fn direct_cmd_command_line_quotes_only_the_launcher() {
        let args = argv(&["resume", "a-1", "--x=y"]);
        let line = direct_cmd_command_line(r"C:\Program Files (x86)\a&b\l.cmd", &args);
        let inner = line.strip_prefix('"').unwrap().strip_suffix('"').unwrap();
        let rest = inner
            .strip_prefix(r#""C:\Program Files (x86)\a&b\l.cmd" "#)
            .unwrap();
        assert_eq!(
            rest.split(' ').collect::<Vec<_>>(),
            ["resume", "a-1", "--x=y"]
        );
        assert!(rest
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || "-_.=/: ".contains(c)));
    }

    #[test]
    fn cmd_search_follows_cwd_then_path_and_pathext() {
        let files = [
            r"C:\bin\tool.cmd",
            r"C:\bin2\tool.exe",
            r"C:\work\shadow.bat",
        ];
        let is_file = |path: &Path| files.iter().any(|file| Path::new(file) == path);
        let cwd = Path::new(r"C:\work");
        assert_eq!(
            search_cmd_path(
                "tool",
                cwd,
                Some(r"C:\bin;C:\bin2"),
                Some(".COM;.EXE;.BAT;.CMD"),
                is_file
            ),
            found(CommandKind::Application, r"C:\bin\tool.cmd")
        );
        assert_eq!(
            search_cmd_path("tool", cwd, Some(r"C:\bin2;C:\bin"), None, is_file),
            found(CommandKind::Application, r"C:\bin2\tool.exe")
        );
        assert_eq!(
            search_cmd_path("shadow", cwd, Some(r"C:\bin"), None, is_file),
            Lookup::ShadowedByCwd
        );
        assert_eq!(
            search_cmd_path("missing", cwd, Some(r"C:\bin"), None, is_file),
            Lookup::NotFound
        );
        assert_eq!(
            search_cmd_path(r"..\tool", cwd, Some(r"C:\bin"), None, is_file),
            Lookup::Unavailable
        );
    }

    // Acceptance check 2: launcher-preserving plan.
    #[test]
    fn cmd_search_in_env_reads_path_and_pathext_from_the_given_environment() {
        let is_file = |path: &Path| path == Path::new(r"C:\pane-bin\tool.cmd");
        let cwd = Path::new(r"C:\work");
        let env = vec![
            ("Path".to_string(), r"C:\pane-bin".to_string()),
            ("pathext".to_string(), ".CMD".to_string()),
        ];
        assert_eq!(
            search_cmd_path_in_env("tool", cwd, &env, is_file),
            found(CommandKind::Application, r"C:\pane-bin\tool.cmd")
        );
        assert_eq!(
            search_cmd_path_in_env("tool", cwd, &[], is_file),
            Lookup::NotFound
        );
    }

    #[test]
    fn launcher_preserving_plan_shapes() {
        let official = argv(&["codex", "resume", "new-1"]);
        // Bare launcher.
        assert_eq!(
            launcher_preserving_argv(&argv(&["launcher-alt"]), &official, "new-1"),
            Some(argv(&["launcher-alt", "resume", "new-1"]))
        );
        // Launcher in resume shape with extra flags.
        assert_eq!(
            launcher_preserving_argv(
                &argv(&["launcher-alt", "resume", "old-1", "-m", "gpt"]),
                &official,
                "new-1"
            ),
            Some(argv(&["launcher-alt", "resume", "new-1", "-m", "gpt"]))
        );
        // Unrelated launcher falls back to the official plan.
        assert_eq!(
            launcher_preserving_argv(&argv(&["npx", "tool"]), &official, "new-1"),
            None
        );
        // Same program as the official plan: rule 3 applies.
        assert_eq!(
            launcher_preserving_argv(&argv(&["codex", "resume", "old"]), &official, "new-1"),
            None
        );
        // `--flag=<id>` shapes.
        assert_eq!(
            launcher_preserving_argv(
                &argv(&["cop-wrap", "--resume=old"]),
                &argv(&["copilot", "--resume=new"]),
                "new"
            ),
            Some(argv(&["cop-wrap", "--resume=new"]))
        );
    }

    // C8 / A9: a shell or interpreter is never used as a bare launcher.
    #[test]
    fn launcher_preserving_plan_rejects_shells_and_interpreters() {
        let official = argv(&["codex", "resume", "s1"]);
        for shell in [
            "pwsh",
            "powershell",
            "cmd",
            "bash",
            "wsl",
            "ssh",
            "node",
            "npx",
            "python",
        ] {
            assert_eq!(
                launcher_preserving_argv(&argv(&[shell]), &official, "s1"),
                None,
                "{shell}"
            );
        }
    }

    // C9 / A10 / S19 / S19b: substitution only inside the resume shape.
    #[test]
    fn launcher_preserving_plan_never_keeps_the_old_id() {
        let official = argv(&["codex", "resume", "a12"]);
        assert_eq!(
            launcher_preserving_argv(
                &argv(&["launcher-alt", "resume", "a1", "--fork", "a1"]),
                &official,
                "a12"
            ),
            None
        );
        assert_eq!(
            launcher_preserving_argv(
                &argv(&["launcher-alt", "resume", "a1", "--max=a10"]),
                &official,
                "a12"
            ),
            None
        );
        // Other arguments are kept unchanged when the old id is not among them.
        let kept = launcher_preserving_argv(
            &argv(&["launcher-alt", "resume", "b7", "--max=a10"]),
            &official,
            "a12",
        )
        .unwrap();
        assert_eq!(kept, argv(&["launcher-alt", "resume", "a12", "--max=a10"]));
        assert!(kept.iter().any(|token| token == "a12"));
        assert!(!kept.iter().any(|token| token == "b7"));
    }

    #[test]
    fn exhaustive_launcher_plan_contains_current_id_never_old() {
        let ids = ["a1", "a12", "b", "s-1", "x.y", "q"];
        let shapes: [&[&str]; 3] = [&["resume"], &["--resume"], &["--conversation"]];
        let extras: [&[&str]; 4] = [&[], &["-m", "gpt"], &["--fork", "a1"], &["--max=a10"]];
        for shape in shapes {
            for old in ids {
                for new in ids {
                    for extra in extras {
                        let official: Vec<String> = ["agent"]
                            .iter()
                            .chain(shape)
                            .map(|s| s.to_string())
                            .chain([new.to_string()])
                            .collect();
                        let saved: Vec<String> = ["wrap"]
                            .iter()
                            .chain(shape)
                            .map(|s| s.to_string())
                            .chain([old.to_string()])
                            .chain(extra.iter().map(|s| s.to_string()))
                            .collect();
                        let Some(result) = launcher_preserving_argv(&saved, &official, new) else {
                            continue;
                        };
                        assert!(result.iter().any(|t| t == new), "{saved:?} {new}");
                        if old != new {
                            assert!(!result.iter().any(|t| t == old), "{saved:?} -> {result:?}");
                        }
                        // S19b: the launcher's other arguments are unchanged.
                        assert_eq!(
                            &result[result.len() - extra.len()..],
                            &saved[saved.len() - extra.len()..]
                        );
                    }
                }
            }
        }
    }

    #[test]
    fn reported_argv_must_name_the_current_session() {
        let resume = argv(&["launcher-alt", "resume", "s2"]);
        assert!(reported_argv_names_session(&resume, "s2"));
        assert!(!reported_argv_names_session(&resume, "s1"));
        assert!(!reported_argv_names_session(
            &argv(&["launcher-alt", "resume", "s12"]),
            "s1"
        ));
        assert!(reported_argv_names_session(
            &argv(&["copilot", "--resume=s1"]),
            "s1"
        ));
        assert!(!reported_argv_names_session(&argv(&["s1"]), "s1"));
    }

    #[test]
    fn probe_output_parsing_ignores_profile_noise_and_requires_sentinels() {
        let out = "profile says hi\r\nHERDR-PROBE-BEGIN-n1\r\n{\"env\":{\"PATH\":\"C:\\\\bin\",\"CODEX_HOME\":\"C:\\\\h\"},\"commands\":{\"launcher-alt\":{\"type\":\"Application\",\"source\":\"C:\\\\npm\\\\launcher-alt.cmd\"},\"codex\":{\"type\":\"ExternalScript\",\"source\":\"C:\\\\h\\\\codex.ps1\"}}}\r\nHERDR-PROBE-END-n1\r\nbye";
        let answer = parse_shell_probe_output(out, "n1").unwrap();
        assert!(answer.env.contains(&("CODEX_HOME".into(), r"C:\h".into())));
        let result = ShellProbeResult {
            shell: "powershell.exe".into(),
            names: argv(&["launcher-alt", "codex", "missing"]),
            answer: Ok(answer),
        };
        assert_eq!(
            result.lookup("launcher-alt"),
            Some(found(CommandKind::Application, r"C:\npm\launcher-alt.cmd"))
        );
        assert_eq!(
            result.lookup("CODEX"),
            Some(found(CommandKind::ExternalScript, r"C:\h\codex.ps1"))
        );
        assert_eq!(result.lookup("missing"), Some(Lookup::NotFound));
        assert_eq!(result.lookup("never-asked"), None);

        assert!(parse_shell_probe_output("HERDR-PROBE-BEGIN-n1\n{}", "n1").is_err());
        assert!(parse_shell_probe_output(
            "HERDR-PROBE-BEGIN-other\n{}\nHERDR-PROBE-END-other",
            "n1"
        )
        .is_err());
        assert!(parse_shell_probe_output(
            "HERDR-PROBE-BEGIN-n1\nnot json\nHERDR-PROBE-END-n1",
            "n1"
        )
        .is_err());
        let failed = ShellProbeResult {
            shell: "powershell.exe".into(),
            names: argv(&["x"]),
            answer: Err("timeout".into()),
        };
        assert_eq!(failed.lookup("x"), Some(Lookup::Unavailable));
    }

    /// Design 13.1 item 14, opt-in: the probe against the real profile, then a
    /// probe that outlives its timeout. Starts one PowerShell at a time. Run with
    /// `HERDR_TEST_REAL_SHELL=1 cargo test --bin herdr real_shell_probe -- --ignored --test-threads=1`.
    #[cfg(windows)]
    #[test]
    #[ignore = "starts a real PowerShell; opt in with HERDR_TEST_REAL_SHELL=1"]
    fn real_shell_probe_resolves_through_the_profile_and_times_out() {
        if std::env::var("HERDR_TEST_REAL_SHELL").as_deref() != Ok("1") {
            return;
        }
        let shell = crate::pane::pane_shell("");
        let names = vec![
            "cmd".to_string(),
            "codex-alt".to_string(),
            "codex".to_string(),
        ];
        let result = run_shell_probe_blocking(&shell, names);
        assert!(result.answer.is_ok(), "{:?}", result.answer);
        match result.lookup("cmd") {
            Some(Lookup::Found {
                kind: CommandKind::Application,
                path,
            }) => assert!(path.to_ascii_lowercase().ends_with("cmd.exe")),
            other => panic!("cmd resolved to {other:?}"),
        }
        eprintln!("codex-alt: {:?}", result.lookup("codex-alt"));
        eprintln!("codex: {:?}", result.lookup("codex"));

        let started = std::time::Instant::now();
        let answer = crate::platform::run_shell_probe(
            &shell,
            &encode_powershell_command("Start-Sleep -Seconds 30"),
            result.env().unwrap_or_default(),
            std::time::Duration::from_secs(2),
        );
        assert!(answer.is_err());
        assert!(started.elapsed() < std::time::Duration::from_secs(10));
    }

    #[test]
    fn probe_script_quotes_names_and_carries_the_nonce() {
        let script = shell_probe_script("abc", &argv(&["o'brien", "x"]));
        assert!(script.contains("@('o''brien','x')"));
        assert!(script.contains("HERDR-PROBE-BEGIN-abc"));
        assert!(script.contains("HERDR-PROBE-END-abc"));
        assert!(script.contains("Get-Command -Name $n -CommandType All"));
        let encoded = encode_powershell_command("A");
        assert_eq!(encoded, "QQA=");
    }
}
