//! The one running model server: start it, find it, stop it.

use crate::config::{Config, Profile};
use crate::hooked::{self, Scope};
use crate::{Result, hermes, paths, pi};
use serde::{Deserialize, Serialize};
use std::fs::File;
use std::net::{Ipv4Addr, SocketAddr, TcpStream};
use std::os::unix::process::CommandExt;
use std::process::{Child, Command, Stdio};
use std::thread;
use std::time::{Duration, Instant};

#[derive(Debug, Clone)]
pub struct Running {
    pub pid: i32,
    /// The server's `--alias`.
    pub alias: String,
    /// Name of the profile, when it can be told apart.
    pub profile: Option<String>,
    pub port: Option<u16>,
    /// Set when a systemd unit runs this server between its hooks.
    pub unit: Option<Scope>,
}

#[derive(Serialize, Deserialize)]
struct State {
    pid: i32,
    profile: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    unit: Option<Scope>,
    /// A hooked unit's "ready" line, present once its start is complete.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    ready: Option<String>,
}

fn state_file() -> std::path::PathBuf {
    paths::state_dir().join("running.json")
}

pub(crate) fn seconds(name: &str, default: u64) -> Duration {
    let value = std::env::var(name).ok().and_then(|v| v.parse().ok());
    Duration::from_secs(value.unwrap_or(default))
}

/// The process arguments, or None once the process is gone (zombies have none).
fn cmdline(pid: i32) -> Option<Vec<String>> {
    let raw = std::fs::read(format!("/proc/{pid}/cmdline")).ok()?;
    if raw.is_empty() {
        return None;
    }
    Some(
        raw.split(|b| *b == 0)
            .filter(|part| !part.is_empty())
            .map(|part| String::from_utf8_lossy(part).into_owned())
            .collect(),
    )
}

fn read_pid() -> Option<i32> {
    let pid: i32 = std::fs::read_to_string(paths::pidfile())
        .ok()?
        .trim()
        .parse()
        .ok()?;
    (pid > 1).then_some(pid)
}

fn value_after<'a>(args: &'a [String], flag: &str) -> Option<&'a str> {
    // The last occurrence wins, as it does for the server.
    let at = args.iter().rposition(|a| a == flag)?;
    args.get(at + 1).map(String::as_str)
}

fn serves(args: &[String], profile: &Profile) -> bool {
    value_after(args, "-m") == Some(profile.model_path().to_string_lossy().as_ref())
        && value_after(args, "-c") == Some(profile.context.to_string().as_str())
}

pub fn running(config: Option<&Config>) -> Option<Running> {
    let pid = read_pid()?;
    let args = cmdline(pid)?;
    let recorded = std::fs::read_to_string(state_file())
        .ok()
        .and_then(|text| serde_json::from_str::<State>(&text).ok())
        .filter(|state| state.pid == pid);
    let unit = recorded.as_ref().and_then(|state| state.unit);
    let recorded = recorded.map(|state| state.profile);
    // A server started some other way is recognised by its model and context.
    let profile = recorded.or_else(|| {
        let matches: Vec<_> = config?
            .profiles
            .iter()
            .filter(|p| serves(&args, p))
            .collect();
        match matches.as_slice() {
            [only] => Some(only.name.clone()),
            _ => None,
        }
    });
    Some(Running {
        pid,
        alias: value_after(&args, "--alias")
            .unwrap_or_default()
            .to_string(),
        profile,
        port: value_after(&args, "--port").and_then(|p| p.parse().ok()),
        unit,
    })
}

/// Is the running server exactly this profile, with this model and context?
pub fn running_is(config: &Config, profile: &Profile) -> bool {
    running(Some(config)).is_some_and(|run| {
        run.profile
            .as_deref()
            .is_none_or(|name| name == profile.name)
            && cmdline(run.pid).is_some_and(|args| serves(&args, profile))
    })
}

/// Does the running server have this file on its command line?
pub fn uses(path: &std::path::Path) -> bool {
    let wanted = path.to_string_lossy();
    read_pid()
        .and_then(cmdline)
        .is_some_and(|args| args.iter().any(|a| *a == wanted))
}

pub fn healthy(port: u16) -> bool {
    let agent: ureq::Agent = ureq::Agent::config_builder()
        .timeout_global(Some(Duration::from_secs(1)))
        .proxy(None)
        .build()
        .into();
    agent
        .get(format!("http://127.0.0.1:{port}/health"))
        .call()
        .is_ok()
}

fn port_in_use(port: u16) -> bool {
    let address = SocketAddr::from((Ipv4Addr::LOCALHOST, port));
    TcpStream::connect_timeout(&address, Duration::from_millis(300)).is_ok()
}

/// The full command for a profile: program first.
pub fn command_line(config: &Config, profile: &Profile) -> Result<Vec<String>> {
    let mut line = vec![
        config.runtime_of(profile)?,
        "-m".into(),
        profile.model_path().to_string_lossy().into_owned(),
        "-c".into(),
        profile.context.to_string(),
    ];
    line.extend(profile.args.iter().map(|a| paths::expand(a)));
    line.extend([
        "--alias".into(),
        profile.alias.clone(),
        "--host".into(),
        "127.0.0.1".into(),
        "--port".into(),
        profile.port.to_string(),
    ]);
    Ok(line)
}

/// Held while the pid file changes hands, so two starts cannot interleave.
fn lock() -> Result<File> {
    let dir = paths::state_dir();
    let fail = |e: std::io::Error| format!("cannot lock {}: {e}", dir.display());
    std::fs::create_dir_all(&dir).map_err(fail)?;
    let file = File::create(dir.join("lock")).map_err(fail)?;
    file.lock().map_err(fail)?;
    Ok(file)
}

fn alive(pid: i32) -> bool {
    cmdline(pid).is_some()
}

fn stop_locked(config: Option<&Config>) -> Result<String> {
    let message = match running(config) {
        None => "no model running".to_string(),
        Some(run) => {
            // SAFETY: kill takes no pointers; the pid was just read and is above 1.
            unsafe { libc::kill(run.pid, libc::SIGTERM) };
            let deadline = Instant::now() + seconds("S2_STOP_TIMEOUT", 30);
            while alive(run.pid) && Instant::now() < deadline {
                thread::sleep(Duration::from_millis(100));
            }
            if alive(run.pid) {
                return Err(format!("pid {0} did not stop; try: kill -9 {0}", run.pid));
            }
            let alias = if run.alias.is_empty() {
                "model"
            } else {
                &run.alias
            };
            format!("{alias} stopped (pid {})", run.pid)
        }
    };
    let _ = std::fs::remove_file(paths::pidfile());
    let _ = std::fs::remove_file(state_file());
    Ok(message)
}

/// Stop the running server and, for a hooked one, wait for its `post` command.
pub fn stop(config: Option<&Config>) -> Result<String> {
    let guard = lock()?;
    let run = running(config);
    let message = stop_locked(config)?;
    // Released first: the unit's own process needs it on its way out.
    drop(guard);
    match run.and_then(|r| r.unit) {
        Some(scope) => {
            hooked::wait_until_gone(scope)?;
            Ok(message)
        }
        None => match hooked::active() {
            // Between hooks: there is no server to signal, only the unit.
            Some(scope) => hooked::interrupt(scope),
            None => Ok(message),
        },
    }
}

pub(crate) fn log_tail() -> String {
    let bytes = std::fs::read(paths::log()).unwrap_or_default();
    let text = String::from_utf8_lossy(&bytes);
    let lines: Vec<_> = text.lines().collect();
    lines[lines.len().saturating_sub(5)..].join("\n")
}

fn spawn(config: &Config, profile: &Profile) -> Result<Child> {
    let line = command_line(config, profile)?;
    let log = paths::log();
    let fail = |e: std::io::Error| format!("cannot write {}: {e}", log.display());
    let out = File::create(&log).map_err(fail)?;
    let err = out.try_clone().map_err(fail)?;
    // Its own process group, so closing the terminal or Ctrl-C leaves it running.
    Command::new(&line[0])
        .args(&line[1..])
        .stdin(Stdio::null())
        .stdout(out)
        .stderr(err)
        .process_group(0)
        .spawn()
        .map_err(|e| format!("cannot run {}: {e}", line[0]))
}

/// Stop whatever is running ahead of a start, and refuse if the port or the
/// hooked unit is still taken.
pub(crate) fn clear_the_way(
    config: &Config,
    profile: &Profile,
    say: &mut dyn FnMut(&str),
) -> Result<()> {
    let model = profile.model_path();
    if !model.is_file() {
        return Err(format!("model file missing: {}", model.display()));
    }
    if running(Some(config)).is_some() {
        say(&stop(Some(config))?);
    }
    if hooked::active().is_some() {
        return Err(format!(
            "{} is still running its hooks; wait for it or stop it",
            hooked::unit_name()
        ));
    }
    if port_in_use(profile.port) {
        return Err(format!(
            "port {} is already in use by a process s2 did not start",
            profile.port
        ));
    }
    Ok(())
}

/// Start the server process and record it. The caller owns the returned child.
fn launch(config: &Config, profile: &Profile, unit: Option<Scope>) -> Result<Child> {
    let _guard = lock()?;
    if running(Some(config)).is_some() {
        return Err("another model was started meanwhile".into());
    }
    let mut child = spawn(config, profile)?;
    let pid = child.id() as i32;
    let state = State {
        pid,
        profile: profile.name.clone(),
        unit,
        ready: None,
    };
    let recorded = paths::write_file(&paths::pidfile(), &format!("{pid}\n")).and_then(|()| {
        let json = serde_json::to_string(&state).expect("state serializes");
        paths::write_file(&state_file(), &json)
    });
    if let Err(e) = recorded {
        let _ = child.kill();
        return Err(e);
    }
    Ok(child)
}

fn starting_line(profile: &Profile, child: &Child) -> String {
    format!(
        "{} ({}) starting, pid {} — waiting for health...",
        profile.name,
        profile.alias,
        child.id()
    )
}

fn read_state() -> Option<State> {
    let text = std::fs::read_to_string(state_file()).ok()?;
    serde_json::from_str(&text).ok()
}

/// The "ready" line of the hooked start of `profile`, once there is one.
pub(crate) fn ready_line(profile: &str) -> Option<String> {
    let state = read_state()?;
    (state.profile == profile && read_pid() == Some(state.pid) && cmdline(state.pid).is_some())
        .then_some(state.ready)?
}

fn announce_ready(profile: &Profile, say: &mut dyn FnMut(&str)) {
    let pi = match pi::update(profile) {
        Ok(()) => "PI config updated (start `pi` to use it)".to_string(),
        Err(e) => format!("PI config NOT updated: {e}"),
    };
    if profile.hermes {
        let hermes = match hermes::update(&profile.alias, profile.context) {
            Ok(()) => format!(
                "hermes config updated (ctx {}); restart hermes sessions",
                profile.context
            ),
            Err(e) => format!("hermes config NOT updated: {e}"),
        };
        say(&format!(
            "ready: {} on :{} — {hermes}; {pi}",
            profile.alias, profile.port
        ));
    } else {
        say(&format!(
            "ready: {} on :{} — {pi}",
            profile.alias, profile.port
        ));
    }
}

/// Replace whatever is running with `profile` and wait until it answers.
/// Callers decide whether replacing is allowed.
pub fn start(config: &Config, profile: &Profile, say: &mut dyn FnMut(&str)) -> Result<()> {
    if profile.hooks.is_some() {
        return hooked::start(config, profile, say);
    }
    clear_the_way(config, profile, say)?;
    let mut child = launch(config, profile, None)?;
    say(&starting_line(profile, &child));
    wait_for_health(&mut child, profile).map_err(|e| match e {
        StartError::Stopped(message) | StartError::Failed(message) => message,
    })?;
    // Reap the server if it exits while this process (the tray) lives on.
    thread::spawn(move || child.wait());
    announce_ready(profile, say);
    Ok(())
}

/// The main process of a hooked unit: run the server and stay until it ends, so
/// that systemd runs `post` exactly then.
pub(crate) fn serve(config: &Config, profile: &Profile, scope: Scope) -> Result<()> {
    let mut child = launch(config, profile, Some(scope))?;
    println!("{}", starting_line(profile, &child));
    let pid = child.id() as i32;
    match wait_for_health(&mut child, profile) {
        Ok(()) => {}
        // Stopping a model that is still loading is not a failure.
        Err(StartError::Stopped(message)) => {
            println!("{message}");
            return Ok(());
        }
        Err(StartError::Failed(message)) => {
            // Unlike a plain start, a slow server cannot stay: `post` is waiting on it.
            let _ = child.kill();
            let _ = child.wait();
            forget(pid)?;
            return Err(message);
        }
    }
    let mut line = String::new();
    announce_ready(profile, &mut |text| line = text.to_string());
    println!("{line}");
    mark_ready(pid, line)?;
    let status = child.wait().map_err(|e| e.to_string())?;
    let stopped_on_purpose = !forget(pid)?;
    if stopped_on_purpose || status.success() {
        Ok(())
    } else {
        Err(format!(
            "server ended unexpectedly: {status}\n{}",
            log_tail()
        ))
    }
}

fn mark_ready(pid: i32, line: String) -> Result<()> {
    let _guard = lock()?;
    match read_state().filter(|state| state.pid == pid) {
        Some(mut state) => {
            state.ready = Some(line);
            let json = serde_json::to_string(&state).expect("state serializes");
            paths::write_file(&state_file(), &json)
        }
        // Stopped in the meantime: nothing to mark.
        None => Ok(()),
    }
}

/// Remove the records if they still describe `pid`; false if someone else already did.
fn forget(pid: i32) -> Result<bool> {
    let _guard = lock()?;
    let ours = read_pid() == Some(pid);
    if ours {
        let _ = std::fs::remove_file(paths::pidfile());
        let _ = std::fs::remove_file(state_file());
    }
    Ok(ours)
}

enum StartError {
    /// Someone stopped or replaced it while it loaded.
    Stopped(String),
    Failed(String),
}

fn wait_for_health(child: &mut Child, profile: &Profile) -> std::result::Result<(), StartError> {
    let deadline = Instant::now() + seconds("S2_START_TIMEOUT", 240);
    loop {
        if !matches!(child.try_wait(), Ok(None)) {
            let _guard = lock().map_err(StartError::Failed)?;
            // Someone else may have replaced it; only clean up our own record.
            let ours = read_pid() == Some(child.id() as i32);
            if ours {
                let _ = std::fs::remove_file(paths::pidfile());
                let _ = std::fs::remove_file(state_file());
                return Err(StartError::Failed(format!(
                    "server died; see {}\n{}",
                    paths::log().display(),
                    log_tail()
                )));
            }
            return Err(StartError::Stopped(format!(
                "{} was stopped before it was ready",
                profile.name
            )));
        }
        if healthy(profile.port) {
            return Ok(());
        }
        if Instant::now() >= deadline {
            return Err(StartError::Failed(format!(
                "timed out; see {}",
                paths::log().display()
            )));
        }
        thread::sleep(Duration::from_secs(1).min(seconds("S2_START_TIMEOUT", 240)));
    }
}
