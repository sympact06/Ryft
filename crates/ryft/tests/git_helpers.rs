use std::{
    io::Write as _,
    path::{Path, PathBuf},
    process::{Command, Output, Stdio},
    sync::mpsc,
    time::Duration,
};

use ryft::git_helpers::{
    AskpassServer, PendingToken, PromptKind, PromptReply, SessionContext, helper_commands,
};
use ryft_git::{
    CommandErrorKind, GitError, Oid, Operation, OperationOutcome, RebaseAction, RebaseEntry,
    RunOptions, SequenceKind, SequenceState, SignatureCheck, SigningTools, SshPublicKey,
    allowed_signers_line, edit_entries, generate_ssh_key, load_commits_range, load_edit_range,
    load_snapshot, squash_entries, test_support::TestRepo, verify_commit,
};

const TIMEOUT: Duration = Duration::from_secs(30);

fn askpass_program() -> PathBuf {
    PathBuf::from(env!("CARGO_BIN_EXE_ryft"))
}

/// A HOME whose credential store holds other identities for example.com, so a
/// `password=s3cret` answer proves the stored helper was bypassed.
fn home_with_stored_credentials() -> tempfile::TempDir {
    let home = tempfile::tempdir().unwrap();
    std::fs::write(home.path().join(".gitconfig"), "").unwrap();
    std::fs::write(
        home.path().join(".git-credentials"),
        "https://alice:alice-password@example.com\nhttps://bob:stored-password@example.com\n",
    )
    .unwrap();
    home
}

fn credential_fill(home: &Path, env: Vec<(String, String)>) -> Output {
    credential_fill_for(home, "example.com", env)
}

fn credential_fill_for(home: &Path, host: &str, env: Vec<(String, String)>) -> Output {
    let mut child = Command::new("git")
        .args([
            "-c",
            "credential.helper=store",
            "-c",
            &format!("credential.https://{host}.helper="),
            "-c",
            "credential.https://example.com.username=bob",
            "credential",
            "fill",
        ])
        .env("HOME", home)
        .env("XDG_CONFIG_HOME", home.join(".config"))
        .env("GIT_CONFIG_GLOBAL", home.join(".gitconfig"))
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_TERMINAL_PROMPT", "0")
        .envs(env)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    child
        .stdin
        .take()
        .unwrap()
        .write_all(format!("protocol=https\nhost={host}\n\n").as_bytes())
        .unwrap();
    let (sender, receiver) = mpsc::channel();
    std::thread::spawn(move || sender.send(child.wait_with_output()));
    receiver
        .recv_timeout(TIMEOUT)
        .expect("git credential fill timed out")
        .unwrap()
}

fn session(tokens: Vec<(String, String, String)>) -> SessionContext {
    SessionContext {
        profile_id: "work".into(),
        profile_name: "Work".into(),
        accounts: vec![("https://example.com".into(), "bob".into())],
        tokens,
        interactive: true,
        ..SessionContext::default()
    }
}

#[test]
fn stored_token_is_answered_without_other_helpers() {
    let home = home_with_stored_credentials();
    let (server, _prompts) = AskpassServer::start(askpass_program()).unwrap();
    let handle = server.register(session(vec![(
        "https://example.com".into(),
        "bob".into(),
        "s3cret".into(),
    )]));
    let output = credential_fill(home.path(), server.env(&handle));
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(output.status.success(), "{output:?}");
    assert!(stdout.contains("username=bob\n"), "{stdout}");
    assert!(stdout.contains("password=s3cret\n"), "{stdout}");
}

#[test]
fn interactive_prompt_is_answered_and_saved() {
    let home = home_with_stored_credentials();
    let (server, prompts) = AskpassServer::start(askpass_program()).unwrap();
    let handle = server.register(session(Vec::new()));
    let responder = std::thread::spawn(move || {
        let request = prompts.recv_blocking().unwrap();
        assert!(request.session.tokens.is_empty());
        request
            .reply
            .send(PromptReply {
                answer: Some("typed".into()),
                save_token: true,
                ..PromptReply::default()
            })
            .unwrap();
        request.kind
    });
    let output = credential_fill(home.path(), server.env(&handle));
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(output.status.success(), "{output:?}");
    assert!(stdout.contains("password=typed\n"), "{stdout}");
    assert_eq!(
        responder.join().unwrap(),
        PromptKind::Password {
            username: "bob".into(),
            host: "example.com".into(),
            origin: "https://example.com".into(),
        }
    );
    assert_eq!(
        handle.take_pending_tokens(),
        vec![PendingToken {
            profile_id: "work".into(),
            host: "example.com".into(),
            username: "bob".into(),
            token: "typed".into(),
        }]
    );
}

#[test]
fn github_logins_fail_instead_of_prompting() {
    let home = home_with_stored_credentials();
    let (server, prompts) = AskpassServer::start(askpass_program()).unwrap();
    // With a known username git still asks for the password; without one it
    // asks for the username first. Neither may reach a dialog.
    for accounts in [
        vec![("https://github.com".into(), "bob".into())],
        Vec::new(),
    ] {
        let handle = server.register(SessionContext {
            accounts,
            interactive: true,
            ..session(Vec::new())
        });
        let output = credential_fill_for(home.path(), "github.com", server.env(&handle));
        assert!(!output.status.success(), "{output:?}");
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(stderr.contains("could not read"), "{stderr}");
        assert!(
            prompts.try_recv().is_err(),
            "a github.com login opened a dialog"
        );
    }
}

/// Runs the askpass helper the way git and Git LFS do: the program with the
/// prompt as its one argument, reading the answer from stdout.
fn run_askpass(
    server: &AskpassServer,
    handle: &ryft::git_helpers::AskpassSessionHandle,
    prompt: &str,
) -> Option<String> {
    let output = Command::new(askpass_program())
        .arg(prompt)
        .envs(server.env(handle))
        .stdin(Stdio::null())
        .output()
        .unwrap();
    output
        .status
        .success()
        .then(|| String::from_utf8_lossy(&output.stdout).trim().to_string())
}

#[test]
fn git_lfs_logins_are_answered_from_the_profile() {
    let (server, prompts) = AskpassServer::start(askpass_program()).unwrap();
    // Answers any dialog at once, so a prompt that reaches one fails the
    // test instead of waiting for the dialog's timeout.
    let (dialogs, opened) = mpsc::channel();
    std::thread::spawn(move || {
        while let Ok(request) = prompts.recv_blocking() {
            request
                .reply
                .send(PromptReply {
                    answer: Some("from-dialog".into()),
                    ..PromptReply::default()
                })
                .ok();
            dialogs.send(request.prompt).ok();
        }
    });
    let signed_in = server.register(SessionContext {
        accounts: vec![("https://github.com".into(), "bob".into())],
        tokens: vec![("https://github.com".into(), "bob".into(), "s3cret".into())],
        ..session(Vec::new())
    });
    assert_eq!(
        run_askpass(&server, &signed_in, "Username for \"https://github.com\"").as_deref(),
        Some("bob")
    );
    assert_eq!(
        run_askpass(
            &server,
            &signed_in,
            "Password for \"https://bob@github.com\""
        )
        .as_deref(),
        Some("s3cret")
    );
    // Without a token the github.com login fails instead of asking.
    let signed_out = server.register(session(Vec::new()));
    assert_eq!(
        run_askpass(
            &server,
            &signed_out,
            "Password for \"https://bob@github.com\""
        ),
        None
    );
    assert_eq!(
        opened.try_recv().ok(),
        None,
        "a github.com login opened a dialog"
    );
}

/// Git LFS asks again after every rejection: a token GitHub rejects, or an
/// LFS retry loop, must stop being answered, while separate git processes
/// that each ask once keep getting the token.
#[test]
fn repeated_token_requests_stop_only_when_rejected_or_looping() {
    use ryft_github::test_support::{MockServer, reply};

    let (server, _prompts) = AskpassServer::start(askpass_program()).unwrap();
    let github = |status: u16| {
        MockServer::start(move |_, _| match status {
            200 => reply(200, r#"{"login":"bob","id":1,"name":null,"avatar_url":""}"#),
            _ => reply(401, r#"{"message":"Bad credentials"}"#),
        })
        .unwrap()
    };
    let password = "Password for 'https://bob@github.com': ";
    let register = |api: &MockServer| {
        server.register(SessionContext {
            accounts: vec![("https://github.com".into(), "bob".into())],
            tokens: vec![("https://github.com".into(), "bob".into(), "s3cret".into())],
            github_api: Some(api.endpoints()),
            ..session(Vec::new())
        })
    };

    let rejecting = github(401);
    let rejected = register(&rejecting);
    assert_eq!(
        run_askpass(&server, &rejected, password).as_deref(),
        Some("s3cret")
    );
    for _ in 0..3 {
        assert_eq!(run_askpass(&server, &rejected, password), None);
    }
    assert_eq!(rejecting.requests().len(), 1, "GitHub is asked only once");

    // A token GitHub accepts answers every process, such as one per
    // submodule, however many there are.
    let accepting = github(200);
    let accepted = register(&accepting);
    for _ in 0..25 {
        assert_eq!(
            run_askpass(&server, &accepted, password).as_deref(),
            Some("s3cret")
        );
    }
    assert_eq!(accepting.requests().len(), 1, "GitHub is asked only once");

    // Hosts Ryft can't check answer every git process too.
    let other_token = || {
        session(vec![(
            "https://example.com".into(),
            "bob".into(),
            "s3cret".into(),
        )])
    };
    let other = server.register(other_token());
    let other_password = "Password for 'https://bob@example.com': ";
    for _ in 0..25 {
        assert_eq!(
            run_askpass(&server, &other, other_password).as_deref(),
            Some("s3cret")
        );
    }

    // Only Git LFS asks again after a rejection: past 20 of its requests the
    // host is refused, including git's own, which LFS falls back to.
    let looping = server.register(other_token());
    let lfs_password = "Password for \"https://bob@example.com\"";
    for _ in 0..20 {
        assert_eq!(
            run_askpass(&server, &looping, lfs_password).as_deref(),
            Some("s3cret")
        );
    }
    assert_eq!(run_askpass(&server, &looping, lfs_password), None);
    assert_eq!(run_askpass(&server, &looping, other_password), None);
}

#[test]
fn unknown_session_fails_without_hanging() {
    let home = home_with_stored_credentials();
    let (server, _prompts) = AskpassServer::start(askpass_program()).unwrap();
    let handle = server.register(session(Vec::new()));
    let env = server
        .env(&handle)
        .into_iter()
        .map(|(key, value)| {
            if key == "RYFT_ASKPASS_SESSION" {
                (key, "unknown".to_string())
            } else {
                (key, value)
            }
        })
        .collect();
    let output = credential_fill(home.path(), env);
    assert!(!output.status.success());
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains("could not read Password"), "{stderr}");
}

/// A non-interactive session that knows only the passphrase of `key`.
fn passphrase_session(key: &Path) -> SessionContext {
    SessionContext {
        profile_id: "work".into(),
        passphrases: vec![(key.display().to_string(), "s3cret".into())],
        interactive: false,
        ..SessionContext::default()
    }
}

#[test]
fn remembered_passphrases_protect_new_keys_and_unlock_them_for_signing() {
    let repo = TestRepo::new().unwrap();
    repo.commit_all("Base").unwrap();
    let ssh_keygen = SigningTools::detect(&repo.git)
        .ssh_keygen
        .expect("ssh-keygen is installed")
        .path;
    let (server, _prompts) = AskpassServer::start(askpass_program()).unwrap();
    let private_key = repo.home().join("protected");
    let generation = server.register(passphrase_session(&private_key));
    // ssh-keygen asks twice ("Enter same passphrase again"); both come from
    // the session.
    generate_ssh_key(
        &ssh_keygen,
        &private_key,
        "test@ryft.dev",
        Some(&server.env(&generation)),
    )
    .unwrap();
    let unlocked = Command::new(&ssh_keygen)
        .args(["-y", "-P", "s3cret", "-f"])
        .arg(&private_key)
        .stdin(Stdio::null())
        .output()
        .unwrap();
    assert!(unlocked.status.success(), "{unlocked:?}");
    let unprotected = Command::new(&ssh_keygen)
        .args(["-y", "-P", "", "-f"])
        .arg(&private_key)
        .stdin(Stdio::null())
        .output()
        .unwrap();
    assert!(!unprotected.status.success(), "the key has no passphrase");

    let public_key = repo.home().join("protected.pub");
    let allowed_signers = repo.home().join("allowed_signers");
    std::fs::write(
        &allowed_signers,
        allowed_signers_line("test@ryft.dev", &SshPublicKey::read(&public_key).unwrap()),
    )
    .unwrap();
    let signing = server.register(passphrase_session(&private_key));
    let mut context = repo.context();
    context.config_overrides.extend([
        ("gpg.format".into(), "ssh".into()),
        ("user.signingkey".into(), public_key.display().to_string()),
        ("gpg.ssh.program".into(), ssh_keygen.display().to_string()),
        ("commit.gpgsign".into(), "true".into()),
    ]);
    context.env.extend(server.env(&signing));
    repo.git
        .run(
            repo.workdir(),
            &["commit", "-q", "--allow-empty", "-m", "Signed"].map(std::ffi::OsStr::new),
            &context,
            RunOptions::default(),
        )
        .unwrap();
    let mut verify = repo.context();
    verify.config_overrides.push((
        "gpg.ssh.allowedSignersFile".into(),
        allowed_signers.display().to_string(),
    ));
    let signature = verify_commit(&repo.git, repo.workdir(), repo.head().unwrap(), &verify)
        .unwrap()
        .expect("the commit is signed");
    assert_eq!(signature.check, SignatureCheck::Good);
    assert_eq!(
        signing.take_answered_saved_passphrases(),
        vec![private_key.display().to_string()]
    );
}

fn rebase(repo: &TestRepo, operation: Operation) -> Result<OperationOutcome, GitError> {
    operation.run(
        &repo.git,
        &repo.location,
        &repo.context(),
        RunOptions::default(),
    )
}

fn entry(action: RebaseAction, oid: Oid, summary: &str, message: Option<&str>) -> RebaseEntry {
    RebaseEntry {
        action,
        oid,
        summary: summary.to_string(),
        new_message: message.map(str::to_string),
    }
}

fn subjects(repo: &TestRepo) -> Vec<String> {
    repo.git(&["log", "--format=%s"])
        .unwrap()
        .lines()
        .map(str::to_string)
        .collect()
}

#[test]
fn interactive_rebase_follows_the_plan_through_the_editors() {
    let repo = TestRepo::new().unwrap();
    repo.write("base.txt", "base\n").unwrap();
    let base = repo.commit_all("Base").unwrap();
    let mut commits = Vec::new();
    for (file, summary) in [
        ("one.txt", "One"),
        ("two.txt", "Two"),
        ("three.txt", "Three"),
        ("four.txt", "Four"),
    ] {
        repo.write(file, &format!("{summary}\n")).unwrap();
        commits.push(repo.commit_all(summary).unwrap());
    }
    let [one, two, three, four] = commits[..] else {
        panic!("expected four commits");
    };
    rebase(
        &repo,
        Operation::InteractiveRebase {
            base,
            head: four,
            entries: vec![
                entry(
                    RebaseAction::Reword,
                    three,
                    "Three",
                    Some("Three reworded\n\nWith a body\n"),
                ),
                entry(RebaseAction::Squash, one, "One", None),
                entry(RebaseAction::Fixup, two, "Two", None),
                entry(RebaseAction::Drop, four, "Four", None),
            ],
            helpers: helper_commands(&askpass_program()),
        },
    )
    .unwrap();
    assert_eq!(subjects(&repo), vec!["Three reworded", "Base"]);
    assert_eq!(
        repo.git(&["log", "-1", "--format=%B"]).unwrap().trim_end(),
        "Three reworded\n\nWith a body\n\nOne"
    );
    assert!(repo.read("one.txt").is_ok());
    assert!(repo.read("two.txt").is_ok());
    assert!(repo.read("three.txt").is_ok());
    assert!(repo.read("four.txt").is_err());
}

#[test]
fn reword_still_applies_after_resolving_a_conflict() {
    let repo = TestRepo::new().unwrap();
    repo.write("f.txt", "base\n").unwrap();
    let base = repo.commit_all("Base").unwrap();
    repo.write("f.txt", "one\n").unwrap();
    let one = repo.commit_all("One").unwrap();
    repo.write("f.txt", "two\n").unwrap();
    let two = repo.commit_all("Two").unwrap();
    repo.write("g.txt", "g\n").unwrap();
    let three = repo.commit_all("Three").unwrap();
    let helpers = helper_commands(&askpass_program());
    let result = rebase(
        &repo,
        Operation::InteractiveRebase {
            base,
            head: three,
            entries: vec![
                entry(RebaseAction::Drop, one, "One", None),
                entry(RebaseAction::Pick, two, "Two", None),
                entry(
                    RebaseAction::Reword,
                    three,
                    "Three",
                    Some("Three after the conflict"),
                ),
            ],
            helpers: helpers.clone(),
        },
    );
    match result {
        Err(GitError::Command(error)) => assert_eq!(error.kind, CommandErrorKind::Conflict),
        other => panic!("expected a conflict, got {other:?}"),
    }
    assert_eq!(
        load_snapshot(repo.workdir()).unwrap().state,
        SequenceState::Rebase
    );
    repo.write("f.txt", "two\n").unwrap();
    rebase(&repo, Operation::MarkResolved(vec!["f.txt".into()])).unwrap();
    rebase(
        &repo,
        Operation::Continue(SequenceKind::Rebase, Some(helpers)),
    )
    .unwrap();
    assert_eq!(
        subjects(&repo),
        vec!["Three after the conflict", "Two", "Base"]
    );
    assert_eq!(
        load_snapshot(repo.workdir()).unwrap().state,
        SequenceState::Clean
    );
}

#[test]
fn commit_menu_edits_rewrite_the_branch() {
    let repo = TestRepo::new().unwrap();
    let mut commits = Vec::new();
    for (file, summary) in [
        ("one.txt", "One"),
        ("two.txt", "Two"),
        ("three.txt", "Three"),
        ("four.txt", "Four"),
    ] {
        repo.write(file, &format!("{summary}\n")).unwrap();
        commits.push(repo.commit_all(summary).unwrap());
    }
    let three = commits[2];
    let helpers = helper_commands(&askpass_program());
    let edit = |target: Oid, fold_into_parent: bool, action, message: Option<&str>| {
        let range = load_edit_range(repo.workdir(), target, fold_into_parent)
            .unwrap()
            .unwrap();
        rebase(
            &repo,
            Operation::InteractiveRebase {
                base: range.base,
                head: range.commits.last().unwrap().oid,
                entries: edit_entries(&range, target, action, message.map(str::to_string)),
                helpers: helpers.clone(),
            },
        )
        .unwrap();
    };

    edit(three, true, RebaseAction::Squash, None);
    assert_eq!(subjects(&repo), vec!["Four", "Two", "One"]);
    let squashed = repo.git(&["log", "-1", "--format=%B", "HEAD~1"]).unwrap();
    assert!(
        squashed.contains("Two") && squashed.contains("Three"),
        "{squashed}"
    );

    edit(repo.head().unwrap(), false, RebaseAction::Drop, None);
    assert_eq!(subjects(&repo), vec!["Two", "One"]);
    assert!(repo.read("four.txt").is_err());

    edit(
        repo.head().unwrap(),
        false,
        RebaseAction::Reword,
        Some("Two and three"),
    );
    assert_eq!(subjects(&repo), vec!["Two and three", "One"]);
    assert!(repo.read("three.txt").is_ok());
}

#[test]
fn selected_commits_squash_and_reorder() {
    let repo = TestRepo::new().unwrap();
    repo.write("base.txt", "base\n").unwrap();
    repo.commit_all("Base").unwrap();
    let mut commits = Vec::new();
    for summary in ["One", "Two", "Three", "Four", "Five"] {
        repo.write(&format!("{summary}.txt"), &format!("{summary}\n"))
            .unwrap();
        commits.push(repo.commit_all(summary).unwrap());
    }
    let [_, two, _, four, five] = commits[..] else {
        panic!("expected five commits");
    };
    let helpers = helper_commands(&askpass_program());

    // Two commits with one between them: Three moves after the squashed one.
    let range = load_commits_range(repo.workdir(), &[four, two], 0)
        .unwrap()
        .unwrap();
    assert_eq!(range.commits.len(), 4);
    rebase(
        &repo,
        Operation::InteractiveRebase {
            base: range.base,
            head: five,
            entries: squash_entries(&range, &[four, two]),
            helpers: helpers.clone(),
        },
    )
    .unwrap();
    assert_eq!(subjects(&repo), vec!["Five", "Three", "Two", "One", "Base"]);
    let squashed = repo.git(&["log", "-1", "--format=%B", "HEAD~2"]).unwrap();
    assert!(
        squashed.contains("Two") && squashed.contains("Four"),
        "{squashed}"
    );
    assert_eq!(
        repo.git(&["show", "--format=", "--name-only", "HEAD~2"])
            .unwrap()
            .lines()
            .collect::<Vec<_>>(),
        vec!["Four.txt", "Two.txt"]
    );

    // Reordering lists older commits too, down to the root's child.
    let head = repo.head().unwrap();
    let range = load_commits_range(repo.workdir(), &[head], 10)
        .unwrap()
        .unwrap();
    assert_eq!(range.commits.len(), 4);
    let mut entries = edit_entries(&range, head, RebaseAction::Pick, None);
    let newest = entries.pop().unwrap();
    entries.insert(0, newest);
    rebase(
        &repo,
        Operation::InteractiveRebase {
            base: range.base,
            head,
            entries,
            helpers,
        },
    )
    .unwrap();
    assert_eq!(subjects(&repo), vec!["Three", "Two", "One", "Five", "Base"]);
}

#[test]
fn interactive_rebase_refuses_a_plan_the_branch_outgrew() {
    let repo = TestRepo::new().unwrap();
    repo.write("base.txt", "base\n").unwrap();
    let base = repo.commit_all("Base").unwrap();
    repo.write("one.txt", "one\n").unwrap();
    let one = repo.commit_all("One").unwrap();
    repo.write("two.txt", "two\n").unwrap();
    let two = repo.commit_all("Two").unwrap();
    let helpers = helper_commands(&askpass_program());
    let plan = |head| Operation::InteractiveRebase {
        base,
        head,
        entries: vec![
            entry(RebaseAction::Pick, one, "One", None),
            entry(RebaseAction::Drop, two, "Two", None),
        ],
        helpers: helpers.clone(),
    };

    // A commit made after the plan was built would be lost by replaying it.
    repo.write("three.txt", "three\n").unwrap();
    let three = repo.commit_all("Three").unwrap();
    let result = rebase(&repo, plan(two));
    assert!(matches!(result, Err(GitError::Invalid(_))), "{result:?}");
    assert_eq!(subjects(&repo), vec!["Three", "Two", "One", "Base"]);

    // The sequence editor checks git's own list too, whatever HEAD claims.
    match rebase(&repo, plan(three)) {
        Err(GitError::Command(error)) => assert!(
            error.summary.contains("doesn't include"),
            "{}",
            error.summary
        ),
        other => panic!("expected the editor to refuse the plan, got {other:?}"),
    }
    assert_eq!(subjects(&repo), vec!["Three", "Two", "One", "Base"]);
    assert_eq!(repo.head().unwrap(), three);
    assert_eq!(
        load_snapshot(repo.workdir()).unwrap().state,
        SequenceState::Clean
    );

    rebase(
        &repo,
        Operation::InteractiveRebase {
            base,
            head: three,
            entries: vec![
                entry(RebaseAction::Pick, one, "One", None),
                entry(RebaseAction::Drop, two, "Two", None),
                entry(RebaseAction::Pick, three, "Three", None),
            ],
            helpers,
        },
    )
    .unwrap();
    assert_eq!(subjects(&repo), vec!["Three", "One", "Base"]);
    assert!(repo.read("two.txt").is_err());
}
