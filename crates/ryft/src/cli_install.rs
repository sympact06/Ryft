//! Puts the `ryft` command on PATH and gives coding agents a skill that
//! tells them to commit and push through it.

use std::{
    ffi::OsString,
    io::Write as _,
    path::{Path, PathBuf},
};

/// Where Ryft links the command on macOS and Linux: per user, so no
/// administrator password is needed.
fn link_directory(home: &Path) -> PathBuf {
    home.join(".local").join("bin")
}

const COMMAND: &str = if cfg!(windows) { "ryft.exe" } else { "ryft" };
const PATH_MARKER: &str = "# Added by Ryft for the ryft command";
const SKILL_MARKER: &str = "<!-- Managed by Ryft. Edit it and Ryft stops updating it. -->";

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum CliState {
    /// `ryft` on PATH runs this Ryft.
    Installed(PathBuf),
    /// The link exists but its folder isn't on PATH yet.
    NotOnPath(PathBuf),
    /// Another `ryft` comes first on PATH.
    Shadowed(PathBuf),
    Missing,
    /// This copy can't provide the command, with the reason.
    Unavailable(String),
}

/// The executable the command runs: Ryft itself, or on Windows the console
/// `bin\ryft.exe` the installer puts next to it.
fn command_executable() -> Result<PathBuf, String> {
    let executable = std::env::current_exe()
        .and_then(std::fs::canonicalize)
        .map_err(|error| format!("Ryft couldn't find its own executable: {error}"))?;
    if cfg!(windows) {
        let console = executable
            .parent()
            .map(|folder| folder.join("bin").join(COMMAND))
            .filter(|console| console.exists())
            .ok_or_else(|| {
                "This copy of Ryft has no command line tool. Install Ryft with the Windows installer to get it.".to_string()
            })?;
        return Ok(console);
    }
    Ok(executable)
}

fn same_file(a: &Path, b: &Path) -> bool {
    match (std::fs::canonicalize(a), std::fs::canonicalize(b)) {
        (Ok(a), Ok(b)) => a == b,
        _ => false,
    }
}

/// The PATH new terminals and agents get: the login shell's on macOS and
/// Linux, the user's and the system's on Windows. Slow; call it off the
/// main thread.
pub fn search_path() -> Option<OsString> {
    if cfg!(windows) {
        let user = powershell()
            .args([
                "-NoProfile",
                "-Command",
                "[Environment]::GetEnvironmentVariable('Path','User')",
            ])
            .output()
            .ok()
            .map(|output| String::from_utf8_lossy(&output.stdout).trim().to_string())
            .unwrap_or_default();
        let current = std::env::var("PATH").unwrap_or_default();
        return Some(format!("{user};{current}").into());
    }
    crate::workspace::login_shell_path().or_else(|| std::env::var_os("PATH"))
}

/// PowerShell without a console window: Ryft has no console on Windows, so
/// PowerShell would otherwise flash one of its own.
fn powershell() -> std::process::Command {
    #[allow(unused_mut)]
    let mut command = std::process::Command::new("powershell");
    #[cfg(windows)]
    {
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        std::os::windows::process::CommandExt::creation_flags(&mut command, CREATE_NO_WINDOW);
    }
    command
}

pub fn check(path: Option<&OsString>, home: &Path) -> CliState {
    let target = match command_executable() {
        Ok(target) => target,
        Err(reason) => return CliState::Unavailable(reason),
    };
    let current_dir = std::env::current_dir().unwrap_or_else(|_| home.to_path_buf());
    if let Ok(found) = which::which_in("ryft", path, current_dir) {
        return if same_file(&found, &target) {
            CliState::Installed(found)
        } else {
            CliState::Shadowed(found)
        };
    }
    if cfg!(windows) {
        let folder = target.parent().map(Path::to_path_buf).unwrap_or_default();
        return CliState::NotOnPath(folder);
    }
    let link = link_directory(home).join(COMMAND);
    if same_file(&link, &target) {
        CliState::NotOnPath(link)
    } else {
        CliState::Missing
    }
}

/// Links the command into `~/.local/bin` (or adds the installer's `bin`
/// folder to the user's PATH on Windows) and makes sure new shells find it.
/// Returns what it did, for a notification.
pub fn install(path: Option<&OsString>, home: &Path) -> Result<String, String> {
    let target = command_executable()?;
    if cfg!(windows) {
        let folder = target
            .parent()
            .ok_or("the command has no folder")?
            .display()
            .to_string();
        if path_contains(path, Path::new(&folder)) {
            return Ok("The ryft command is already on PATH.".into());
        }
        let script = format!(
            "$p=[Environment]::GetEnvironmentVariable('Path','User'); if (-not $p) {{ $p='' }}; if (($p -split ';') -notcontains '{folder}') {{ [Environment]::SetEnvironmentVariable('Path', ($p.TrimEnd(';') + ';{folder}').TrimStart(';'), 'User') }}"
        );
        let status = powershell()
            .args(["-NoProfile", "-Command", &script])
            .status()
            .map_err(|error| format!("Couldn't run PowerShell: {error}"))?;
        if !status.success() {
            return Err(format!("PowerShell couldn't change PATH ({status})."));
        }
        return Ok(format!(
            "Added {folder} to your PATH. Open a new terminal to use ryft."
        ));
    }
    let directory = link_directory(home);
    std::fs::create_dir_all(&directory)
        .map_err(|error| format!("Couldn't create {}: {error}", directory.display()))?;
    let link = directory.join(COMMAND);
    if !same_file(&link, &target) {
        // Replaces a copy installed by hand, such as the Linux README's.
        if link.symlink_metadata().is_ok() {
            std::fs::remove_file(&link)
                .map_err(|error| format!("Couldn't replace {}: {error}", link.display()))?;
        }
        #[cfg(unix)]
        std::os::unix::fs::symlink(&target, &link)
            .map_err(|error| format!("Couldn't create {}: {error}", link.display()))?;
    }
    if path_contains(path, &directory) {
        return Ok(format!("Installed the ryft command at {}.", link.display()));
    }
    let profile = add_to_shell_profile(home, &directory)?;
    Ok(format!(
        "Installed the ryft command at {} and added its folder to PATH in {}. Open a new terminal to use it.",
        link.display(),
        profile.display()
    ))
}

fn path_contains(path: Option<&OsString>, directory: &Path) -> bool {
    path.is_some_and(|path| {
        std::env::split_paths(path).any(|entry| entry == directory || same_file(&entry, directory))
    })
}

/// Adds `directory` to PATH in the profile file the user's login shell
/// reads, once.
fn add_to_shell_profile(home: &Path, directory: &Path) -> Result<PathBuf, String> {
    let shell = std::env::var("SHELL").unwrap_or_default();
    let shell = Path::new(&shell)
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or_default();
    let shown = match directory.strip_prefix(home) {
        Ok(relative) => format!("$HOME/{}", relative.display()),
        Err(_) => directory.display().to_string(),
    };
    let (profile, line) = match shell {
        "fish" => (
            home.join(".config/fish/conf.d/ryft.fish"),
            format!("fish_add_path {shown}"),
        ),
        "zsh" => (
            home.join(".zprofile"),
            format!("export PATH=\"{shown}:$PATH\""),
        ),
        "bash" if home.join(".bash_profile").exists() => (
            home.join(".bash_profile"),
            format!("export PATH=\"{shown}:$PATH\""),
        ),
        _ => (
            home.join(".profile"),
            format!("export PATH=\"{shown}:$PATH\""),
        ),
    };
    let existing = std::fs::read_to_string(&profile).unwrap_or_default();
    if existing.contains(PATH_MARKER) {
        return Ok(profile);
    }
    if let Some(parent) = profile.parent() {
        std::fs::create_dir_all(parent).ok();
    }
    let mut file = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(&profile)
        .map_err(|error| format!("Couldn't open {}: {error}", profile.display()))?;
    let separator = if existing.is_empty() || existing.ends_with('\n') {
        ""
    } else {
        "\n"
    };
    write!(file, "{separator}\n{PATH_MARKER}\n{line}\n")
        .map_err(|error| format!("Couldn't write {}: {error}", profile.display()))?;
    Ok(profile)
}

/// A coding agent Ryft knows how to give its skill.
pub struct Agent {
    pub name: &'static str,
    /// What it passes to `--agent`.
    pub id: &'static str,
    /// Folders in the home directory, one of which shows it's installed.
    markers: &'static [&'static str],
    /// The home-relative folder it reads personal skills from, as the
    /// agents document it (several share `~/.agents/skills`).
    skills: &'static str,
}

/// The most used coding agents, most used first, and omp and Pi. The skills
/// folders follow each agent's own documentation, as collected by
/// `npx skills` (vercel-labs/skills, `docs/agents.md`).
pub const AGENTS: &[Agent] = &[
    Agent {
        name: "Claude Code",
        id: "claude-code",
        markers: &[".claude"],
        skills: ".claude/skills",
    },
    Agent {
        name: "Codex",
        id: "codex",
        markers: &[".codex"],
        skills: ".agents/skills",
    },
    Agent {
        name: "Cursor",
        id: "cursor",
        markers: &[".cursor"],
        skills: ".cursor/skills",
    },
    Agent {
        name: "GitHub Copilot",
        id: "github-copilot",
        markers: &[".copilot"],
        skills: ".copilot/skills",
    },
    Agent {
        name: "Gemini CLI",
        id: "gemini-cli",
        markers: &[".gemini"],
        skills: ".gemini/skills",
    },
    Agent {
        name: "Antigravity",
        id: "antigravity",
        markers: &[".gemini/antigravity"],
        skills: ".gemini/config/skills",
    },
    Agent {
        name: "Windsurf",
        id: "windsurf",
        markers: &[".codeium/windsurf"],
        skills: ".codeium/windsurf/skills",
    },
    Agent {
        name: "Cline",
        id: "cline",
        markers: &[".cline"],
        skills: ".agents/skills",
    },
    Agent {
        name: "Amp",
        id: "amp",
        markers: &[".config/amp"],
        skills: ".config/agents/skills",
    },
    Agent {
        name: "OpenCode",
        id: "opencode",
        markers: &[".config/opencode"],
        skills: ".config/opencode/skills",
    },
    Agent {
        name: "Roo Code",
        id: "roo",
        markers: &[".roo"],
        skills: ".roo/skills",
    },
    Agent {
        name: "Kilo Code",
        id: "kilo",
        markers: &[".kilo", ".kilocode"],
        skills: ".kilo/skills",
    },
    Agent {
        name: "Droid",
        id: "droid",
        markers: &[".factory"],
        skills: ".factory/skills",
    },
    Agent {
        name: "Kiro",
        id: "kiro",
        markers: &[".kiro"],
        skills: ".kiro/skills",
    },
    Agent {
        name: "Goose",
        id: "goose",
        markers: &[".config/goose"],
        skills: ".config/goose/skills",
    },
    Agent {
        name: "omp",
        id: "omp",
        markers: &[".omp"],
        skills: ".agents/skills",
    },
    Agent {
        name: "Pi",
        id: "pi",
        markers: &[".pi/agent"],
        skills: ".agents/skills",
    },
];

impl Agent {
    pub fn is_installed(&self, home: &Path) -> bool {
        self.markers.iter().any(|marker| home.join(marker).is_dir())
    }

    pub fn skill_path(&self, home: &Path) -> PathBuf {
        home.join(self.skills).join("ryft").join("SKILL.md")
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SkillState {
    Missing,
    Current,
    /// Written by an older Ryft or for another command path.
    Outdated,
    /// A `ryft` skill Ryft didn't write, or one the user edited.
    Custom,
}

pub fn skill_state(path: &Path, command: &str) -> SkillState {
    match std::fs::read_to_string(path) {
        Err(_) => SkillState::Missing,
        Ok(text) if text == skill_text(command) => SkillState::Current,
        Ok(text) if is_managed(&text) => SkillState::Outdated,
        Ok(_) => SkillState::Custom,
    }
}

/// A file Ryft wrote that nobody edited since: it matches the skill for the
/// command it names, which changes when the command is installed or Ryft
/// moves.
fn is_managed(text: &str) -> bool {
    text.split_once("use the `")
        .and_then(|(_, rest)| rest.split_once("` command"))
        .is_some_and(|(command, _)| text == skill_text(command))
}

pub fn write_skill(path: &Path, command: &str) -> Result<(), String> {
    let folder = path.parent().ok_or("the skill has no folder")?;
    std::fs::create_dir_all(folder)
        .map_err(|error| format!("Couldn't create {}: {error}", folder.display()))?;
    std::fs::write(path, skill_text(command))
        .map_err(|error| format!("Couldn't write {}: {error}", path.display()))
}

/// Removes a skill Ryft wrote; a custom one stays.
pub fn remove_skill(path: &Path) -> Result<(), String> {
    match std::fs::read_to_string(path) {
        Ok(text) if is_managed(&text) => {
            std::fs::remove_file(path)
                .map_err(|error| format!("Couldn't remove {}: {error}", path.display()))?;
            if let Some(folder) = path.parent() {
                std::fs::remove_dir(folder).ok();
            }
            Ok(())
        }
        Ok(_) => Err(format!(
            "{} isn't Ryft's, so Ryft left it alone.",
            path.display()
        )),
        Err(_) => Ok(()),
    }
}

/// The command agents run: `ryft` once it's on PATH, else this Ryft's full
/// path, so the skill works before the command is installed.
pub fn command_for_skill(state: &CliState) -> String {
    match state {
        CliState::Installed(_) => "ryft".to_string(),
        _ => match command_executable() {
            Ok(path) => {
                let text = path.display().to_string();
                if text.contains(' ') {
                    format!("\"{text}\"")
                } else {
                    text
                }
            }
            Err(_) => "ryft".to_string(),
        },
    }
}

pub fn skill_text(command: &str) -> String {
    format!(
        r#"---
name: ryft
description: Commit and push through the Ryft Git app, so commits use the user's Ryft profile, identity, signing and accounts. Use whenever you would run `git commit` or `git push`.
---
{SKILL_MARKER}
# Committing and pushing with Ryft

The user manages Git with Ryft. Don't run `git commit` or `git push` yourself; use the `{command}` command, which asks the running Ryft app to do it.

1. Stage exactly what belongs in the commit with `git add` and `git restore --staged`.
2. Commit: `{command} commit --agent <your name> -m "<subject>" -m "<body>"`, or pass the message on stdin with `-F -`.
3. Push only when the user asked for it: `{command} push --agent <your name>`.
4. `{command} status --json` shows the profile Ryft commits with here (`repo.profile`) and the repository's state. Ryft picks the profile the repository belongs to; pass `--profile <name>` only when the user names one (`{command} profile list` lists them).

Pass your own name to `--agent`, such as `claude-code`, `codex`, `cursor`, `github-copilot`, `gemini-cli`, `amp`, `omp` or `pi`. The user approves each commit and push in Ryft, so the command may wait a while.

Exit codes:
- 0: done; the output names the commit or what was pushed.
- 1: failed; read the message. A rejected push means the remote has new commits: pull first.
- 2: the user declined or didn't answer. Stop and ask the user.
- 3: Ryft isn't available or coding agents are off. Tell the user; don't fall back to git unless they say so.
- 4: Ryft is busy in this repository, or 5: the changes moved since they were shown. Wait a moment and try once more.
- 6: Ryft can't tell which profile to use. Ask the user which profile, then pass `--profile`.
"#
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn skills_are_updated_only_while_they_are_ryfts() {
        let home = tempfile::tempdir().unwrap();
        let path = AGENTS[1].skill_path(home.path());
        assert_eq!(AGENTS[1].name, "Codex");
        assert_eq!(path, home.path().join(".agents/skills/ryft/SKILL.md"));
        assert_eq!(skill_state(&path, "ryft"), SkillState::Missing);
        write_skill(&path, "/opt/ryft").unwrap();
        assert_eq!(skill_state(&path, "/opt/ryft"), SkillState::Current);
        assert_eq!(skill_state(&path, "ryft"), SkillState::Outdated);
        let edited = skill_text("/opt/ryft").replace("Pass your own name", "Always pass your name");
        std::fs::write(&path, edited).unwrap();
        assert_eq!(
            skill_state(&path, "ryft"),
            SkillState::Custom,
            "an edited skill is the user's"
        );
        assert!(remove_skill(&path).is_err());
        assert!(path.exists(), "a custom skill stays");
        write_skill(&path, "ryft").unwrap();
        remove_skill(&path).unwrap();
        assert!(!path.parent().unwrap().exists());
    }

    #[test]
    fn each_agent_gets_the_skill_where_it_reads_skills() {
        let home = Path::new("/home/ada");
        let path = |id: &str| {
            let agent = AGENTS.iter().find(|agent| agent.id == id).unwrap();
            agent.skill_path(home)
        };
        // Amp reads the XDG folder, not the ~/.agents one Codex and omp share.
        assert_eq!(
            path("amp"),
            home.join(".config/agents/skills/ryft/SKILL.md")
        );
        assert_eq!(path("omp"), home.join(".agents/skills/ryft/SKILL.md"));
        assert_eq!(path("cursor"), home.join(".cursor/skills/ryft/SKILL.md"));
        assert_eq!(
            crate::cli::agent_display_name("github-copilot"),
            "GitHub Copilot"
        );
        assert_eq!(AGENTS.len(), 17, "the top 15, omp and Pi");
    }

    #[cfg(unix)]
    #[test]
    fn installing_links_the_command_and_adds_its_folder_to_path_once() {
        let home = tempfile::tempdir().unwrap();
        let empty_path = OsString::from("/nonexistent");
        // SAFETY: no other test reads SHELL.
        unsafe { std::env::set_var("SHELL", "/bin/zsh") };
        assert_eq!(check(Some(&empty_path), home.path()), CliState::Missing);
        install(Some(&empty_path), home.path()).unwrap();
        install(Some(&empty_path), home.path()).unwrap();
        let link = home.path().join(".local/bin/ryft");
        assert_eq!(
            check(Some(&empty_path), home.path()),
            CliState::NotOnPath(link.clone())
        );
        let profile = std::fs::read_to_string(home.path().join(".zprofile")).unwrap();
        assert_eq!(profile.matches(PATH_MARKER).count(), 1);
        assert!(profile.contains("export PATH=\"$HOME/.local/bin:$PATH\""));
        let with_link = OsString::from(home.path().join(".local/bin"));
        assert_eq!(
            check(Some(&with_link), home.path()),
            CliState::Installed(link)
        );
    }
}
