use std::{
    ffi::{OsStr, OsString},
    io::Write,
    path::{Path, PathBuf},
    process::{Command, Stdio},
};

use git2::Oid;

use crate::{
    CommandError, CommandErrorKind, CommandOutput, ExecContext, GitCli, GitError, RunOptions,
};

/// The kind of cryptographic signature on a commit.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SignatureFormat {
    OpenPgp,
    Ssh,
    X509,
    Unknown,
}

/// Git's verdict on a signature, from `%G?`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SignatureCheck {
    Good,
    GoodUnknownValidity,
    Bad,
    ExpiredSignature,
    ExpiredKey,
    RevokedKey,
    CannotCheck,
    Unreadable,
}

impl SignatureCheck {
    fn from_code(code: &str, signer: &str) -> SignatureCheck {
        match code {
            "G" if signer.is_empty() => SignatureCheck::GoodUnknownValidity,
            "G" => SignatureCheck::Good,
            "U" => SignatureCheck::GoodUnknownValidity,
            "B" => SignatureCheck::Bad,
            "X" => SignatureCheck::ExpiredSignature,
            "Y" => SignatureCheck::ExpiredKey,
            "R" => SignatureCheck::RevokedKey,
            "E" => SignatureCheck::CannotCheck,
            _ => SignatureCheck::Unreadable,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CommitSignature {
    pub format: SignatureFormat,
    pub check: SignatureCheck,
    /// `%GS`: the principal or user id that signed.
    pub signer: String,
    /// `%GK`
    pub key: String,
    /// `%GF`
    pub fingerprint: String,
    /// `%GP`
    pub primary_fingerprint: String,
    /// `%GG`: the verifier's raw output.
    pub output: String,
}

/// The format of `oid`'s signature, or `None` when it isn't signed.
pub fn signature_format(repository: &git2::Repository, oid: Oid) -> Option<SignatureFormat> {
    // Git names the header after the repository's hash algorithm.
    let field = match repository.object_format() {
        git2::ObjectFormat::Sha1 => "gpgsig",
        git2::ObjectFormat::Sha256 => "gpgsig-sha256",
    };
    let (signature, _) = repository.extract_signature(&oid, Some(field)).ok()?;
    let text = signature.as_str().unwrap_or_default().trim_start();
    Some(if text.starts_with("-----BEGIN SSH SIGNATURE-----") {
        SignatureFormat::Ssh
    } else if text.starts_with("-----BEGIN PGP SIGNATURE-----") {
        SignatureFormat::OpenPgp
    } else if text.starts_with("-----BEGIN SIGNED MESSAGE-----") {
        SignatureFormat::X509
    } else {
        SignatureFormat::Unknown
    })
}

/// Checks `oid`'s signature with git, which runs gpg or ssh-keygen as
/// `context` configures them. `None` when the commit isn't signed.
pub fn verify_commit(
    git: &GitCli,
    workdir: &Path,
    oid: Oid,
    context: &ExecContext,
) -> Result<Option<CommitSignature>, GitError> {
    let repository = git2::Repository::open(workdir)?;
    let Some(format) = signature_format(&repository, oid) else {
        return Ok(None);
    };
    let oid_text = oid.to_string();
    let output = git.run(
        workdir,
        &[
            OsStr::new("-c"),
            OsStr::new("log.showSignature=false"),
            OsStr::new("show"),
            OsStr::new("-s"),
            OsStr::new("--format=%G?%x00%GS%x00%GK%x00%GF%x00%GP%x00%GG"),
            OsStr::new(&oid_text),
        ],
        context,
        RunOptions::default(),
    )?;
    Ok(Some(parse_verification(format, &output.stdout)))
}

fn parse_verification(format: SignatureFormat, stdout: &str) -> CommitSignature {
    let mut fields = stdout.splitn(6, '\0');
    let mut next = || fields.next().unwrap_or_default().to_string();
    let code = next();
    let signer = next();
    let key = next();
    let fingerprint = next();
    let primary_fingerprint = next();
    let output = next().trim().to_string();
    CommitSignature {
        format,
        check: SignatureCheck::from_code(code.trim(), &signer),
        signer,
        key,
        fingerprint,
        primary_fingerprint,
        output,
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SigningTool {
    pub path: PathBuf,
    /// Git's configuration names this program, so git finds it without help.
    pub from_git_config: bool,
}

/// The programs git signs and verifies with, from the global configuration
/// or found on this computer; never from a repository's own configuration.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct SigningTools {
    pub ssh_keygen: Option<SigningTool>,
    pub gpg: Option<SigningTool>,
    /// GnuPG's `gpgsm`, which checks X.509 signatures.
    pub gpgsm: Option<SigningTool>,
    /// The global configuration's `gpg.ssh.allowedSignersFile`.
    pub allowed_signers_file: Option<String>,
}

impl SigningTools {
    pub fn detect(git: &GitCli) -> SigningTools {
        let config = git2::Config::open_default().ok();
        let setting = |key: &str| {
            config
                .as_ref()
                .and_then(|config| config.get_string(key).ok())
                .filter(|value| !value.trim().is_empty())
        };
        let search_path: Option<OsString> = git
            .path_env()
            .map(OsStr::to_os_string)
            .or_else(|| std::env::var_os("PATH"));
        let find = |name: &str| which::which_in(name, search_path.as_ref(), ".").ok();
        let configured = |key: &str| {
            setting(key).map(|value| {
                let value = value.trim();
                let path = if Path::new(value).components().count() > 1 {
                    PathBuf::from(value)
                } else {
                    find(value).unwrap_or_else(|| PathBuf::from(value))
                };
                SigningTool {
                    path,
                    from_git_config: true,
                }
            })
        };
        let detected = |path: PathBuf| SigningTool {
            path,
            from_git_config: false,
        };
        let bundled = |relative: &str| {
            git.program()
                .ancestors()
                .map(|ancestor| ancestor.join(relative))
                .find(|candidate| candidate.is_file())
        };
        let existing = |path: PathBuf| path.is_file().then_some(path);
        let windows_dir = |variable: &str, relative: &str| {
            std::env::var_os(variable).and_then(|root| existing(PathBuf::from(root).join(relative)))
        };

        let ssh_keygen = configured("gpg.ssh.program").or_else(|| {
            let windows = cfg!(windows);
            windows
                .then(|| bundled("usr\\bin\\ssh-keygen.exe"))
                .flatten()
                .or_else(|| find("ssh-keygen"))
                .or_else(|| {
                    windows
                        .then(|| windows_dir("SystemRoot", "System32\\OpenSSH\\ssh-keygen.exe"))
                        .flatten()
                })
                .map(detected)
        });
        let gpg = configured("gpg.openpgp.program")
            .or_else(|| configured("gpg.program"))
            .or_else(|| {
                let windows = cfg!(windows);
                windows
                    .then(|| {
                        windows_dir("ProgramFiles(x86)", "GnuPG\\bin\\gpg.exe")
                            .or_else(|| windows_dir("ProgramFiles", "GnuPG\\bin\\gpg.exe"))
                    })
                    .flatten()
                    .or_else(|| find("gpg"))
                    .or_else(|| find("gpg2"))
                    .or_else(|| {
                        cfg!(target_os = "macos")
                            .then(|| existing(PathBuf::from("/usr/local/MacGPG2/bin/gpg2")))
                            .flatten()
                    })
                    .or_else(|| windows.then(|| bundled("usr\\bin\\gpg.exe")).flatten())
                    .map(detected)
            });
        let gpgsm = configured("gpg.x509.program").or_else(|| find("gpgsm").map(detected));
        SigningTools {
            ssh_keygen,
            gpg,
            gpgsm,
            allowed_signers_file: setting("gpg.ssh.allowedSignersFile"),
        }
    }
}

fn tool_command(program: &Path, path_env: Option<&OsStr>) -> Command {
    let mut command = Command::new(program);
    if let Some(path) = path_env {
        command.env("PATH", path);
    }
    command.env("LC_MESSAGES", "C");
    // Ryft is a GUI app without a console on Windows; see `GitCli::command`.
    #[cfg(windows)]
    {
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        std::os::windows::process::CommandExt::creation_flags(&mut command, CREATE_NO_WINDOW);
    }
    command
}

fn run_tool(
    program: &Path,
    path_env: Option<&OsStr>,
    args: &[&OsStr],
    env: &[(String, String)],
    stdin: Option<&[u8]>,
) -> Result<CommandOutput, GitError> {
    let mut command = tool_command(program, path_env);
    command
        .args(args)
        .envs(env.iter().map(|(key, value)| (key, value)))
        .stdin(if stdin.is_some() {
            Stdio::piped()
        } else {
            Stdio::null()
        })
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let mut child = command.spawn().map_err(|error| {
        if error.kind() == std::io::ErrorKind::NotFound {
            GitError::Invalid(format!("{} wasn't found", program.display()))
        } else {
            GitError::Io(error)
        }
    })?;
    if let (Some(mut pipe), Some(bytes)) = (child.stdin.take(), stdin) {
        // A process that exits without reading stdin closes the pipe; its
        // exit status reports the real failure.
        if let Err(error) = pipe.write_all(bytes) {
            tracing::debug!("{} stdin closed early: {error}", program.display());
        }
    }
    let output = child.wait_with_output()?;
    let stdout = String::from_utf8_lossy(&output.stdout).into_owned();
    let stderr = String::from_utf8_lossy(&output.stderr).into_owned();
    if !output.status.success() {
        return Err(tool_error(program, stderr, args));
    }
    Ok(CommandOutput { stdout, stderr })
}

fn tool_error(program: &Path, stderr: String, args: &[&OsStr]) -> GitError {
    let summary = stderr
        .lines()
        .map(str::trim)
        .find(|line| !line.is_empty())
        .map(str::to_string)
        .unwrap_or_else(|| {
            let name = program
                .file_name()
                .map(|name| name.to_string_lossy().into_owned())
                .unwrap_or_else(|| program.display().to_string());
            format!("{name} failed")
        });
    GitError::Command(CommandError {
        kind: CommandErrorKind::Signing,
        summary,
        stderr,
        args: args
            .iter()
            .map(|arg| arg.to_string_lossy().into_owned())
            .collect(),
    })
}

/// An OpenSSH public key line: `<algorithm> <blob> [comment]`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SshPublicKey {
    pub algorithm: String,
    pub blob: String,
    pub comment: String,
}

impl SshPublicKey {
    pub fn parse(text: &str) -> Option<SshPublicKey> {
        let mut fields = text.split_whitespace();
        let algorithm = fields.next()?;
        let blob = fields.next()?;
        let known_algorithm = ["ssh-", "ecdsa-", "sk-"]
            .iter()
            .any(|prefix| algorithm.starts_with(prefix));
        let base64 = blob
            .chars()
            .all(|character| character.is_ascii_alphanumeric() || "+/=".contains(character));
        if !known_algorithm || !base64 {
            return None;
        }
        Some(SshPublicKey {
            algorithm: algorithm.to_string(),
            blob: blob.to_string(),
            comment: fields.collect::<Vec<_>>().join(" "),
        })
    }

    pub fn read(path: &Path) -> Result<SshPublicKey, GitError> {
        let text = std::fs::read_to_string(path)?;
        SshPublicKey::parse(&text)
            .ok_or_else(|| GitError::Invalid(format!("{} isn't an SSH public key", path.display())))
    }

    /// The key without its comment, as GitHub stores it.
    pub fn openssh(&self) -> String {
        format!("{} {}", self.algorithm, self.blob)
    }

    pub fn label(&self) -> &'static str {
        let algorithm = self.algorithm.as_str();
        if algorithm == "ssh-ed25519" {
            "ED25519"
        } else if algorithm == "ssh-rsa" {
            "RSA"
        } else if algorithm.starts_with("ecdsa-sha2-") {
            "ECDSA"
        } else if algorithm == "sk-ssh-ed25519@openssh.com" {
            "ED25519-SK"
        } else if algorithm.starts_with("sk-ecdsa-") {
            "ECDSA-SK"
        } else {
            "SSH"
        }
    }

    /// Whether `openssh` names the same key, ignoring comments.
    pub fn same_key(&self, openssh: &str) -> bool {
        let mut fields = openssh.split_whitespace();
        fields.next() == Some(self.algorithm.as_str()) && fields.next() == Some(self.blob.as_str())
    }
}

/// A line for git's `gpg.ssh.allowedSignersFile`.
pub fn allowed_signers_line(principal: &str, key: &SshPublicKey) -> String {
    format!(
        "{principal} namespaces=\"git\" {} {}",
        key.algorithm, key.blob
    )
}

/// Generates an ED25519 key at `private_key` and `<private_key>.pub`. Without
/// `askpass_env` the key has no passphrase; with it, the askpass session
/// answers ssh-keygen's passphrase prompts, so the passphrase never appears
/// on the command line.
pub fn generate_ssh_key(
    ssh_keygen: &Path,
    private_key: &Path,
    comment: &str,
    askpass_env: Option<&[(String, String)]>,
) -> Result<(), GitError> {
    let mut public_key = private_key.as_os_str().to_os_string();
    public_key.push(".pub");
    if private_key.exists() || Path::new(&public_key).exists() {
        let name = private_key
            .file_name()
            .map(|name| name.to_string_lossy().into_owned())
            .unwrap_or_else(|| private_key.display().to_string());
        return Err(GitError::Invalid(format!(
            "A key named {name} already exists"
        )));
    }
    let mut args = vec![
        OsStr::new("-q"),
        OsStr::new("-t"),
        OsStr::new("ed25519"),
        OsStr::new("-C"),
        OsStr::new(comment),
        OsStr::new("-f"),
        private_key.as_os_str(),
    ];
    if askpass_env.is_none() {
        args.extend([OsStr::new("-N"), OsStr::new("")]);
    }
    run_tool(
        ssh_keygen,
        None,
        &args,
        askpass_env.unwrap_or_default(),
        None,
    )?;
    Ok(())
}

/// An OpenPGP secret key that can sign.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct GpgSecretKey {
    pub fingerprint: String,
    pub key_id: String,
    pub subkey_ids: Vec<String>,
    pub user_ids: Vec<String>,
    /// Seconds since the epoch.
    pub expires: Option<i64>,
}

impl GpgSecretKey {
    /// Whether `configured`, a `user.signingkey` value, names this key: a key
    /// id or fingerprint, or else part of a user id.
    pub fn matches(&self, configured: &str) -> bool {
        let trimmed = configured.trim().trim_end_matches('!');
        let compact: String = trimmed
            .chars()
            .filter(|character| !character.is_whitespace())
            .collect();
        let hex = compact
            .strip_prefix("0x")
            .or_else(|| compact.strip_prefix("0X"))
            .unwrap_or(&compact)
            .to_uppercase();
        if hex.len() >= 8 && hex.chars().all(|character| character.is_ascii_hexdigit()) {
            return self.fingerprint.to_uppercase().ends_with(&hex)
                || self.key_id.to_uppercase().ends_with(&hex)
                || self
                    .subkey_ids
                    .iter()
                    .any(|id| id.to_uppercase().ends_with(&hex));
        }
        if trimmed.is_empty() {
            return false;
        }
        let needle = trimmed.to_lowercase();
        self.user_ids
            .iter()
            .any(|user_id| user_id.to_lowercase().contains(&needle))
    }
}

/// Parses `gpg --with-colons --list-secret-keys`, keeping the keys that can
/// sign and aren't revoked, expired, disabled or invalid at `now`.
pub fn parse_gpg_secret_keys(colons: &str, now: i64) -> Vec<GpgSecretKey> {
    struct Pending {
        key: GpgSecretKey,
        usable: bool,
        awaiting_fingerprint: bool,
    }
    let mut keys = Vec::new();
    let mut current: Option<Pending> = None;
    let finish = |pending: Option<Pending>, keys: &mut Vec<GpgSecretKey>| {
        if let Some(pending) = pending
            && pending.usable
            && !pending.key.fingerprint.is_empty()
        {
            keys.push(pending.key);
        }
    };
    for line in colons.lines() {
        let fields: Vec<&str> = line.split(':').collect();
        let field = |number: usize| fields.get(number - 1).copied().unwrap_or_default();
        match field(1) {
            "sec" => {
                finish(current.take(), &mut keys);
                let validity = field(2);
                let expires = field(7).parse::<i64>().ok();
                let usable = field(12).contains('S')
                    && !matches!(validity, "r" | "e" | "d" | "i")
                    && expires.is_none_or(|expires| expires > now);
                current = Some(Pending {
                    key: GpgSecretKey {
                        fingerprint: String::new(),
                        key_id: field(5).to_string(),
                        subkey_ids: Vec::new(),
                        user_ids: Vec::new(),
                        expires,
                    },
                    usable,
                    awaiting_fingerprint: true,
                });
            }
            "fpr" => {
                if let Some(pending) = current.as_mut()
                    && pending.awaiting_fingerprint
                {
                    pending.key.fingerprint = field(10).to_string();
                    pending.awaiting_fingerprint = false;
                }
            }
            "uid" => {
                if let Some(pending) = current.as_mut()
                    && field(2) != "r"
                {
                    pending.key.user_ids.push(field(10).to_string());
                }
            }
            "ssb" => {
                if let Some(pending) = current.as_mut() {
                    pending.awaiting_fingerprint = false;
                    pending.key.subkey_ids.push(field(5).to_string());
                }
            }
            "pub" | "sub" | "crt" | "crs" => finish(current.take(), &mut keys),
            _ => {}
        }
    }
    finish(current, &mut keys);
    keys
}

pub fn list_gpg_secret_keys(
    gpg: &Path,
    path_env: Option<&OsStr>,
) -> Result<Vec<GpgSecretKey>, GitError> {
    let output = run_tool(
        gpg,
        path_env,
        &[
            OsStr::new("--batch"),
            OsStr::new("--with-colons"),
            OsStr::new("--fixed-list-mode"),
            OsStr::new("--list-secret-keys"),
        ],
        &[],
        None,
    )?;
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |elapsed| elapsed.as_secs() as i64);
    Ok(parse_gpg_secret_keys(&output.stdout, now))
}

/// The ASCII-armored public key, as GitHub accepts it.
pub fn export_gpg_public_key(
    gpg: &Path,
    path_env: Option<&OsStr>,
    fingerprint: &str,
) -> Result<String, GitError> {
    let args = [
        OsStr::new("--batch"),
        OsStr::new("--armor"),
        OsStr::new("--export"),
        OsStr::new(fingerprint),
    ];
    let output = run_tool(gpg, path_env, &args, &[], None)?;
    if output.stdout.trim().is_empty() {
        return Err(tool_error(gpg, output.stderr, &args));
    }
    Ok(output.stdout)
}

/// Generates an ED25519 signing key and returns its fingerprint. `expiry` is
/// one of gpg's expiry forms, such as `2y` or `never`; an empty passphrase
/// leaves the key unprotected.
pub fn generate_gpg_key(
    gpg: &Path,
    path_env: Option<&OsStr>,
    user_id: &str,
    expiry: &str,
    passphrase: &str,
) -> Result<String, GitError> {
    let mut args = vec![
        OsStr::new("--batch"),
        OsStr::new("--status-fd"),
        OsStr::new("1"),
        OsStr::new("--pinentry-mode"),
        OsStr::new("loopback"),
    ];
    let stdin = if passphrase.is_empty() {
        args.extend([OsStr::new("--passphrase"), OsStr::new("")]);
        None
    } else {
        args.extend([OsStr::new("--passphrase-fd"), OsStr::new("0")]);
        Some(format!("{passphrase}\n").into_bytes())
    };
    args.extend([
        OsStr::new("--quick-generate-key"),
        OsStr::new(user_id),
        OsStr::new("ed25519"),
        OsStr::new("sign"),
        OsStr::new(expiry),
    ]);
    let output = run_tool(gpg, path_env, &args, &[], stdin.as_deref())?;
    parse_key_created(&output.stdout).ok_or_else(|| tool_error(gpg, output.stderr, &args))
}

/// The fingerprint from gpg's `[GNUPG:] KEY_CREATED <P|B> <FPR>` status line.
pub fn parse_key_created(status: &str) -> Option<String> {
    status.lines().find_map(|line| {
        let mut fields = line
            .trim()
            .strip_prefix("[GNUPG:] KEY_CREATED ")?
            .split_whitespace();
        let _kind = fields.next()?;
        fields.next().map(str::to_string)
    })
}

/// Signs a commit in a throwaway repository with `sign`, then checks it with
/// `verify`: the same pipeline a real commit goes through, including the
/// agent, askpass and `gpg.program`.
pub fn test_signing(
    git: &GitCli,
    sign: &ExecContext,
    verify: &ExecContext,
) -> Result<CommitSignature, GitError> {
    let directory = tempfile::tempdir()?;
    let path = directory.path();
    git.run(
        path,
        &[
            OsStr::new("init"),
            OsStr::new("-q"),
            OsStr::new("--bare"),
            OsStr::new("."),
        ],
        sign,
        RunOptions::default(),
    )?;
    let tree = git.run(
        path,
        &[OsStr::new("mktree")],
        sign,
        RunOptions {
            stdin: Some(Vec::new()),
            ..RunOptions::default()
        },
    )?;
    let tree = tree.stdout.trim().to_string();
    let commit = git.run(
        path,
        &[
            OsStr::new("commit-tree"),
            OsStr::new("-S"),
            OsStr::new("-m"),
            OsStr::new("Ryft signing test"),
            OsStr::new(&tree),
        ],
        sign,
        RunOptions::default(),
    )?;
    let oid = crate::parse_oid(commit.stdout.trim())?;
    verify_commit(git, path, oid, verify)?.ok_or_else(|| {
        GitError::Invalid("Git made the test commit without a signature.".to_string())
    })
}

/// Signing set up in the global Git configuration.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ConfiguredSigning {
    /// `gpg.format`: `openpgp`, `ssh` or `x509`.
    pub format: String,
    /// `user.signingkey`, empty when unset.
    pub key: String,
}

/// The global configuration's signing setup when `commit.gpgsign` is on.
pub fn configured_signing() -> Option<ConfiguredSigning> {
    let config = git2::Config::open_default().ok()?;
    if !config.get_bool("commit.gpgsign").unwrap_or(false) {
        return None;
    }
    Some(ConfiguredSigning {
        format: config
            .get_string("gpg.format")
            .unwrap_or_else(|_| "openpgp".to_string()),
        key: config.get_string("user.signingkey").unwrap_or_default(),
    })
}

/// A `gpg.format` value in one of the user's Git configuration files that
/// Git rejects, such as the empty value other Git apps leave behind when
/// their signing settings are cleared. Git then refuses to sign, and a
/// `-c gpg.format=…` can't override it because Git fails on the file first.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct InvalidGpgFormat {
    pub path: PathBuf,
    pub value: String,
}

/// The invalid `gpg.format` values of the global and XDG configuration.
pub fn invalid_gpg_formats() -> Vec<InvalidGpgFormat> {
    [git2::Config::find_global(), git2::Config::find_xdg()]
        .into_iter()
        .filter_map(Result::ok)
        .flat_map(|path| invalid_gpg_formats_in(&path))
        .collect()
}

pub fn invalid_gpg_formats_in(path: &Path) -> Vec<InvalidGpgFormat> {
    let mut invalid = Vec::new();
    let Ok(config) = git2::Config::open(path) else {
        return invalid;
    };
    let Ok(mut entries) = config.multivar("gpg.format", None) else {
        return invalid;
    };
    while let Some(Ok(entry)) = entries.next() {
        if let Ok(value) = entry.value()
            && !matches!(value, "openpgp" | "x509" | "ssh")
        {
            invalid.push(InvalidGpgFormat {
                path: path.to_path_buf(),
                value: value.to_string(),
            });
        }
    }
    invalid
}

/// Removes the invalid value from its file, leaving the rest as it is.
pub fn remove_invalid_gpg_format(git: &GitCli, invalid: &InvalidGpgFormat) -> Result<(), GitError> {
    let directory = invalid.path.parent().unwrap_or(Path::new("."));
    git.run(
        directory,
        &[
            OsStr::new("config"),
            OsStr::new("--file"),
            invalid.path.as_os_str(),
            OsStr::new("--fixed-value"),
            OsStr::new("--unset-all"),
            OsStr::new("gpg.format"),
            OsStr::new(&invalid.value),
        ],
        &ExecContext::default(),
        RunOptions::default(),
    )?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn maps_signature_codes() {
        let check = |code: &str, signer: &str| SignatureCheck::from_code(code, signer);
        assert_eq!(check("G", "a@b.c"), SignatureCheck::Good);
        assert_eq!(check("G", ""), SignatureCheck::GoodUnknownValidity);
        assert_eq!(check("U", "a@b.c"), SignatureCheck::GoodUnknownValidity);
        assert_eq!(check("B", ""), SignatureCheck::Bad);
        assert_eq!(check("X", ""), SignatureCheck::ExpiredSignature);
        assert_eq!(check("Y", ""), SignatureCheck::ExpiredKey);
        assert_eq!(check("R", ""), SignatureCheck::RevokedKey);
        assert_eq!(check("E", ""), SignatureCheck::CannotCheck);
        assert_eq!(check("N", ""), SignatureCheck::Unreadable);
    }

    #[test]
    fn parses_verification_fields() {
        let signature = parse_verification(
            SignatureFormat::Ssh,
            "G\0test@ryft.dev\0SHA256:abc\0SHA256:abc\0\0Good \"git\" signature\n\n",
        );
        assert_eq!(signature.check, SignatureCheck::Good);
        assert_eq!(signature.signer, "test@ryft.dev");
        assert_eq!(signature.key, "SHA256:abc");
        assert_eq!(signature.primary_fingerprint, "");
        assert_eq!(signature.output, "Good \"git\" signature");
    }

    const COLONS: &str = "\
sec:u:255:22:AAAA1111BBBB2222:1700000000:::u:::scESC:::+::ed25519:::0:
fpr:::::::::0000000000000000000000000000AAAA1111BBBB2222:
grp:::::::::1111:
uid:u::::1700000000::HASH::Ada Lovelace <ada@example.com>::::::::::0:
uid:r::::1700000000::HASH::Old Name <old@example.com>::::::::::0:
ssb:u:255:18:CCCC3333DDDD4444:1700000000::::::e:::+::cv25519::
fpr:::::::::1111111111111111111111111111CCCC3333DDDD4444:
sec:e:255:22:EEEE5555FFFF6666:1600000000:1650000000::u:::scESC:::+::ed25519:::0:
fpr:::::::::2222222222222222222222222222EEEE5555FFFF6666:
uid:e::::1600000000::HASH::Expired <expired@example.com>::::::::::0:
sec:u:255:22:9999888877776666:1700000000:::u:::eE:::+::cv25519:::0:
fpr:::::::::33333333333333333333333333339999888877776666:
uid:u::::1700000000::HASH::Encrypt Only <enc@example.com>::::::::::0:
sec:u:255:22:1234123412341234:1700000000:1900000000::u:::scSC:::+::ed25519:::0:
fpr:::::::::44444444444444444444444444441234123412341234:
uid:u::::1700000000::HASH::Future <future@example.com>::::::::::0:
";

    #[test]
    fn parses_signing_secret_keys() {
        let keys = parse_gpg_secret_keys(COLONS, 1_800_000_000);
        assert_eq!(keys.len(), 2);
        assert_eq!(
            keys[0],
            GpgSecretKey {
                fingerprint: "0000000000000000000000000000AAAA1111BBBB2222".into(),
                key_id: "AAAA1111BBBB2222".into(),
                subkey_ids: vec!["CCCC3333DDDD4444".into()],
                user_ids: vec!["Ada Lovelace <ada@example.com>".into()],
                expires: None,
            }
        );
        assert_eq!(keys[1].key_id, "1234123412341234");
        assert_eq!(keys[1].expires, Some(1_900_000_000));
        assert!(parse_gpg_secret_keys(COLONS, 1_950_000_000).len() == 1);
    }

    #[test]
    fn matches_configured_gpg_keys() {
        let key = &parse_gpg_secret_keys(COLONS, 1_800_000_000)[0];
        assert!(key.matches("0xAAAA1111BBBB2222"));
        assert!(key.matches("aaaa1111bbbb2222"));
        assert!(key.matches("1111BBBB2222"));
        assert!(key.matches("0000000000000000000000000000AAAA1111BBBB2222"));
        assert!(key.matches("CCCC3333DDDD4444!"));
        assert!(key.matches("ada@example.com"));
        assert!(key.matches("Ada Lovelace"));
        assert!(!key.matches("old@example.com"));
        assert!(!key.matches("DEADBEEF"));
        assert!(!key.matches(""));
    }

    #[test]
    fn parses_created_key_fingerprints() {
        let status = "[GNUPG:] KEY_CONSIDERED ABC 0\n[GNUPG:] KEY_CREATED P 0123456789ABCDEF0123456789ABCDEF01234567\n";
        assert_eq!(
            parse_key_created(status).as_deref(),
            Some("0123456789ABCDEF0123456789ABCDEF01234567")
        );
        assert_eq!(parse_key_created("[GNUPG:] PROGRESS\n"), None);
    }

    #[test]
    fn parses_ssh_public_keys() {
        let key =
            SshPublicKey::parse("ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAIJ ada@example.com laptop\n")
                .unwrap();
        assert_eq!(key.algorithm, "ssh-ed25519");
        assert_eq!(key.blob, "AAAAC3NzaC1lZDI1NTE5AAAAIJ");
        assert_eq!(key.comment, "ada@example.com laptop");
        assert_eq!(key.label(), "ED25519");
        assert_eq!(key.openssh(), "ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAIJ");
        assert!(key.same_key("ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAIJ other comment"));
        assert!(!key.same_key("ssh-ed25519 AAAAB"));
        assert!(SshPublicKey::parse("-----BEGIN OPENSSH PRIVATE KEY-----").is_none());
        assert!(SshPublicKey::parse("ssh-rsa").is_none());
        let label = |algorithm: &str| {
            SshPublicKey::parse(&format!("{algorithm} AAAA"))
                .unwrap()
                .label()
        };
        assert_eq!(label("ssh-rsa"), "RSA");
        assert_eq!(label("ecdsa-sha2-nistp256"), "ECDSA");
        assert_eq!(label("sk-ssh-ed25519@openssh.com"), "ED25519-SK");
        assert_eq!(label("sk-ecdsa-sha2-nistp256@openssh.com"), "ECDSA-SK");
        assert_eq!(label("ssh-dss"), "SSH");
        assert_eq!(
            allowed_signers_line("ada@example.com", &key),
            "ada@example.com namespaces=\"git\" ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAIJ"
        );
    }
}
