//! Command line parsing and the everyday commands.

use crate::config::{Config, Profile};
use crate::{Result, hooked, manage, server, skill, talk, tray};
use clap::{Parser, Subcommand};
use std::io::{BufRead, IsTerminal, Write};
use std::process::ExitCode;

#[derive(Parser)]
#[command(
    name = "s2",
    bin_name = "s2",
    version,
    about = "Run local language models, one at a time (also installed as s2-engine)"
)]
struct Cli {
    #[command(subcommand)]
    command: Option<Command>,
}

#[derive(Subcommand)]
enum Command {
    /// List profiles and which one is running (the default)
    List,
    /// Start a profile, replacing whatever is running
    Start {
        /// Profile name or list number; asks when omitted
        profile: Option<String>,
        /// Allow stopping a running model when not in a terminal
        #[arg(long)]
        force: bool,
        /// Print the server command instead of running it
        #[arg(long)]
        dry_run: bool,
    },
    /// Stop the running model
    Stop {
        /// Allow stopping a running model when not in a terminal
        #[arg(long)]
        force: bool,
    },
    /// Show what is running
    Status,
    /// Chat in the terminal, starting the profile first if needed
    Talk {
        profile: Option<String>,
        /// Optional system prompt
        #[arg(trailing_var_arg = true)]
        system: Vec<String>,
    },
    /// Add a profile
    Add(manage::Add),
    /// Remove a profile
    Remove {
        name: String,
        /// Also delete the model file, if no other profile uses it
        #[arg(long)]
        delete_file: bool,
        /// Skip the confirmation for --delete-file
        #[arg(long)]
        yes: bool,
    },
    /// Internal: the main process of a hooked profile's systemd unit
    #[command(name = "__serve", hide = true)]
    Serve {
        profile: String,
        #[arg(long)]
        system: bool,
    },
    /// Print one profile
    Show { name: String },
    /// Edit the config file in your editor
    Edit,
    /// Download missing models from their sources
    Pull {
        /// Only this profile
        name: Option<String>,
        /// Report only; exit 1 if something can be downloaded
        #[arg(long)]
        check: bool,
    },
    /// Show the system tray icon, or set it up to start at login
    Tray {
        #[command(subcommand)]
        action: Option<tray::Action>,
    },
    /// Install the agent skill for Claude, Codex and Hermes
    Skill {
        #[command(subcommand)]
        action: skill::Action,
    },
}

pub fn main() -> ExitCode {
    match run(Cli::parse().command.unwrap_or(Command::List)) {
        Ok(code) => code,
        Err(message) => {
            eprintln!("{message}");
            ExitCode::FAILURE
        }
    }
}

fn say(message: &str) {
    println!("{message}");
}

pub fn interactive() -> bool {
    std::io::stdin().is_terminal()
}

/// Ask a question on the terminal; None on end of input.
pub fn ask(question: &str) -> Option<String> {
    ask_raw(question).map(|line| clean(&line))
}

/// The line exactly as received, minus its newline.
fn ask_raw(question: &str) -> Option<String> {
    print!("{question}");
    std::io::stdout().flush().ok()?;
    // Bytes, so that a stray invalid one does not discard the whole answer.
    let mut answer = Vec::new();
    match std::io::stdin().lock().read_until(b'\n', &mut answer) {
        Ok(0) | Err(_) => None,
        Ok(_) => Some(
            String::from_utf8_lossy(&answer)
                .trim_end_matches(['\r', '\n'])
                .to_string(),
        ),
    }
}

/// Drop what a terminal or phone keyboard adds without showing it: escape
/// sequences, control characters and zero-width characters.
fn clean(line: &str) -> String {
    let mut out = String::new();
    let mut chars = line.chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            '\u{1b}' => {
                // `ESC [ ... letter` or `ESC O letter`; otherwise just the ESC.
                if chars.next_if(|&n| n == '[' || n == 'O').is_some() {
                    for n in chars.by_ref() {
                        if ('@'..='~').contains(&n) {
                            break;
                        }
                    }
                }
            }
            '\u{200b}'..='\u{200f}' | '\u{2060}' | '\u{feff}' => {}
            c if c.is_control() => {}
            c => out.push(c),
        }
    }
    out.trim().to_string()
}

pub fn confirm(question: &str) -> bool {
    matches!(
        ask(&format!("{question} [y/N] ")).as_deref(),
        Some("y" | "Y")
    )
}

/// An agent using the running model must not cut itself off by accident.
fn guard(config: Option<&Config>, force: bool) -> Result<()> {
    match server::running(config) {
        Some(run) if !force && !interactive() => Err(format!(
            "{} is running and this is not a terminal; stopping it needs --force \
             (agents: ask the user first)",
            run.alias
        )),
        _ => Ok(()),
    }
}

/// Show a profile's hooks before they run, and get a yes if they end the session.
fn agree(profile: &Profile) -> Result<bool> {
    let Some(hooks) = &profile.hooks else {
        return Ok(true);
    };
    if hooks.needs_terminal() && !interactive() {
        return Err(format!(
            "{} needs a person at a terminal: its hooks {}",
            profile.name,
            if hooks.closes_session {
                "close the desktop session"
            } else {
                "run with sudo"
            }
        ));
    }
    let who = if hooks.sudo { " (as root)" } else { "" };
    println!("{} runs these commands{who}:", profile.name);
    for (label, command) in [("pre ", &hooks.pre), ("post", &hooks.post)] {
        if let Some(command) = command {
            for (i, line) in command.lines().enumerate() {
                let label = if i == 0 { label } else { "    " };
                println!("  {label}  {}", printable(line));
            }
        }
    }
    if !hooks.closes_session {
        return Ok(true);
    }
    println!("This closes your desktop session and every program open in it.");
    let Some(answer) = ask_raw("Type yes to continue: ") else {
        return Ok(false);
    };
    let agreed = clean(&answer).eq_ignore_ascii_case("yes");
    if !agreed {
        // Quoted with escapes, so that anything invisible shows up.
        println!("expected yes, received {answer:?}");
    }
    Ok(agreed)
}

/// Control characters could hide part of a command from the person approving it.
fn printable(text: &str) -> String {
    text.chars()
        .map(|c| {
            if c.is_control() {
                c.escape_default().to_string()
            } else {
                c.to_string()
            }
        })
        .collect()
}

fn run(command: Command) -> Result<ExitCode> {
    // Piping into `head` should end quietly. The tray keeps Rust's default, so a
    // lost D-Bus connection reaches it as an error instead of killing it.
    if !matches!(command, Command::Tray { .. }) {
        // SAFETY: restoring the default disposition installs no handler.
        unsafe { libc::signal(libc::SIGPIPE, libc::SIG_DFL) };
    }
    match command {
        Command::List => {
            let config = Config::load()?;
            println!("Profiles:");
            list(&config);
            println!(
                "\nUsage: s2 start [profile] | stop | status | talk <profile> | \
                 add | remove | show | edit | pull | tray | skill  (s2 --help)"
            );
        }
        Command::Start {
            profile,
            force,
            dry_run,
        } => {
            let config = Config::load()?;
            let wanted = match profile {
                Some(wanted) => wanted,
                None => {
                    println!("Select a profile:");
                    list(&config);
                    if !interactive() {
                        return Ok(ExitCode::from(2));
                    }
                    ask("> ").unwrap_or_default()
                }
            };
            let profile = config.find(&wanted)?;
            if dry_run {
                let line = server::command_line(&config, profile)?;
                let quoted: Vec<_> = line.iter().map(|word| quote(word)).collect();
                println!("{}", quoted.join(" "));
                if profile.hooks.is_some() {
                    let unit: Vec<_> = hooked::command(profile)?.iter().map(|w| quote(w)).collect();
                    println!("{}", unit.join(" "));
                }
            } else {
                if !agree(profile)? {
                    println!("nothing changed");
                    return Ok(ExitCode::FAILURE);
                }
                guard(Some(&config), force)?;
                server::start(&config, profile, &mut say)?;
            }
        }
        // Stopping and status keep working when the config is broken.
        Command::Stop { force } => {
            let config = Config::load().ok();
            guard(config.as_ref(), force)?;
            println!("{}", server::stop(config.as_ref())?);
        }
        Command::Status => status(Config::load().ok().as_ref()),
        Command::Talk { profile, system } => {
            let config = Config::load()?;
            let Some(wanted) = profile else {
                println!("usage: s2 talk <profile> [system prompt]\n");
                list(&config);
                return Ok(ExitCode::from(2));
            };
            let profile = config.find(&wanted)?;
            if !server::running_is(&config, profile) {
                if profile.hooks.is_some() {
                    return Err(format!(
                        "{0} has hooks; start it first with: s2 start {0}",
                        profile.name
                    ));
                }
                if let Some(run) = server::running(Some(&config)) {
                    if !interactive() {
                        return Err(format!(
                            "{} is running, not {}; run: s2 start {} --force",
                            run.alias, profile.name, profile.name
                        ));
                    }
                    let question = format!(
                        "{} is running. Stop it and start {}?",
                        run.alias, profile.name
                    );
                    if !confirm(&question) {
                        return Ok(ExitCode::FAILURE);
                    }
                }
                server::start(&config, profile, &mut say)?;
            }
            talk::chat(profile, &system.join(" "))?;
        }
        Command::Serve { profile, system } => {
            let config = Config::load()?;
            let scope = if system {
                hooked::Scope::System
            } else {
                hooked::Scope::User
            };
            server::serve(&config, config.find(&profile)?, scope)?;
        }
        Command::Add(add) => manage::add(add)?,
        Command::Remove {
            name,
            delete_file,
            yes,
        } => manage::remove(&name, delete_file, yes)?,
        Command::Show { name } => manage::show(&name)?,
        Command::Edit => manage::edit()?,
        Command::Pull { name, check } => {
            if !manage::pull(&Config::load()?, name.as_deref(), check)? {
                return Ok(ExitCode::FAILURE);
            }
        }
        Command::Tray { action } => tray::run(action)?,
        Command::Skill { action } => skill::run(action)?,
    }
    Ok(ExitCode::SUCCESS)
}

fn list(config: &Config) {
    let running = server::running(Some(config));
    let current = running.as_ref().and_then(|r| r.profile.as_deref());
    let width = |of: fn(&Profile) -> usize, least| {
        config.profiles.iter().map(of).max().unwrap_or(0).max(least)
    };
    let name = width(|p| p.name.chars().count(), 8);
    let description = width(|p| p.description.chars().count(), 0).min(60);
    for (i, p) in config.profiles.iter().enumerate() {
        let state = if p.model_path().is_file() {
            "ok"
        } else {
            "MISSING"
        };
        let mark = if current == Some(p.name.as_str()) {
            "   <- running"
        } else {
            ""
        };
        println!(
            "  {}) {:name$} {:description$} {state}{mark}",
            i + 1,
            p.name,
            p.description
        );
    }
    if config.profiles.is_empty() {
        println!("  (none yet: s2 add <name>)");
    }
    if let Some(run) = running.as_ref().filter(|r| r.profile.is_none()) {
        println!(
            "  running: {} (pid {}), not matching a profile",
            run.alias, run.pid
        );
    }
}

fn status(config: Option<&Config>) {
    match server::running(config) {
        None => match hooked::active() {
            Some(_) => println!(
                "starting or stopping: {} is running a hook",
                hooked::unit_name()
            ),
            None => println!("not running"),
        },
        Some(run) => {
            let profile = run
                .profile
                .map(|p| format!(" [profile {p}]"))
                .unwrap_or_default();
            let ready = run.port.is_none_or(server::healthy);
            let starting = if ready { "" } else { " (starting)" };
            println!("running pid {}: {}{profile}{starting}", run.pid, run.alias);
        }
    }
}

/// Quote a word for display so it can be pasted into a shell.
fn quote(word: &str) -> String {
    let plain = |c: char| c.is_ascii_alphanumeric() || "-_./=:,+".contains(c);
    if !word.is_empty() && word.chars().all(plain) {
        word.to_string()
    } else {
        format!("'{}'", word.replace('\'', r"'\''"))
    }
}

#[cfg(test)]
mod tests {
    use super::clean;

    #[test]
    fn invisible_input_is_dropped_and_words_are_kept() {
        for raw in [
            "yes",
            " yes \r",
            "\u{1b}[Iyes",
            "y\u{200b}es\u{feff}",
            "\u{1b}[200~yes\u{1b}[201~",
        ] {
            assert_eq!(clean(raw), "yes", "{raw:?}");
        }
        assert_eq!(
            clean("/models/ünïcode file.gguf"),
            "/models/ünïcode file.gguf"
        );
        assert_ne!(clean("yess"), "yes");
        assert_ne!(clean("s2 stop"), "yes");
    }
}
