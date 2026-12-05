//! Runs the `ryft` command line against a stand-in for the app's server; no
//! Ryft window opens.

use std::{
    path::Path,
    process::{Command, Output},
};

use ryft::cli::{Approval, Call, Caller, CliServer, CommitResult, ErrorCode, Failure, Response};

fn ryft(config: &Path, arguments: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_ryft"))
        .args(arguments)
        .env("RYFT_CONFIG_DIR", config)
        .env("RYFT_CLI_NO_LAUNCH", "1")
        .env_remove("RYFT_AGENT")
        .env_remove("CLAUDECODE")
        .output()
        .unwrap()
}

/// Answers the next request with `response` and returns what was asked.
fn answer_once(config: &Path, response: Response) -> std::thread::JoinHandle<(Caller, Call)> {
    let (server, requests) = CliServer::start(config).unwrap();
    std::thread::spawn(move || {
        let incoming = requests.recv_blocking().unwrap();
        incoming.reply.send_blocking(response).unwrap();
        drop(server);
        (incoming.caller, incoming.call)
    })
}

#[test]
fn commands_report_that_ryft_isnt_running() {
    let config = tempfile::tempdir().unwrap();
    let output = ryft(config.path(), &["status"]);
    assert_eq!(output.status.code(), Some(3));
    assert!(String::from_utf8_lossy(&output.stderr).contains("Ryft isn't running"));

    let output = ryft(config.path(), &["commit"]);
    assert_eq!(
        output.status.code(),
        Some(64),
        "a missing message is a usage error"
    );
}

#[test]
fn commit_prints_the_result_and_exits_with_the_error_code() {
    let config = tempfile::tempdir().unwrap();
    let repo = tempfile::tempdir().unwrap();
    let repo_arg = repo.path().to_str().unwrap();
    let asked = answer_once(
        config.path(),
        Response::success(CommitResult {
            sha: "9b1e3c0d5f".into(),
            branch: Some("main".into()),
            author: "Ada <ada@example.com>".into(),
            profile: "Work".into(),
            profile_reason: Some(ryft::cli_profile::ProfileReason::RepositoryEmail),
            signature: Some("ssh".into()),
            approval: Approval::Dialog,
        }),
    );
    let output = ryft(
        config.path(),
        &[
            "commit",
            "-m",
            "Subject",
            "-m",
            "Body",
            "--repo",
            repo_arg,
            "--agent",
            "codex",
            "--profile",
            "Work",
        ],
    );
    assert_eq!(output.status.code(), Some(0));
    assert_eq!(
        String::from_utf8_lossy(&output.stdout).trim(),
        "Committed 9b1e3c0 on main as Ada <ada@example.com> (signed, ssh, profile Work: the repository's email is this profile's)"
    );
    let (caller, call) = asked.join().unwrap();
    assert_eq!(
        caller,
        Caller::Agent {
            name: "codex".into()
        }
    );
    assert_eq!(
        call,
        Call::Commit {
            repo: std::fs::canonicalize(repo.path()).unwrap(),
            message: "Subject\n\nBody".into(),
            profile: Some("Work".into()),
        }
    );

    let asked = answer_once(
        config.path(),
        Response::failure(Failure::new(ErrorCode::Declined, "Declined in Ryft.")),
    );
    let output = ryft(
        config.path(),
        &["commit", "-m", "x", "--repo", repo_arg, "--json"],
    );
    assert_eq!(output.status.code(), Some(2));
    let printed: Response = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(printed.error.unwrap().code, ErrorCode::Declined);
    // Run without a terminal, the command counts as an unnamed agent.
    assert_eq!(
        asked.join().unwrap().0,
        Caller::Agent {
            name: String::new()
        }
    );
}

#[test]
fn a_second_launch_hands_its_path_to_the_running_ryft() {
    let config = tempfile::tempdir().unwrap();
    // SAFETY: the other tests here pass the folder to child processes only.
    unsafe { std::env::set_var("RYFT_CONFIG_DIR", config.path()) };
    assert!(!ryft::cli::open_in_running_app(None), "nothing runs yet");
    let repo = tempfile::tempdir().unwrap();
    let asked = answer_once(
        config.path(),
        Response::success(ryft::cli::OpenResult {
            opened: Some(repo.path().to_path_buf()),
        }),
    );
    assert!(ryft::cli::open_in_running_app(Some(
        repo.path().to_path_buf()
    )));
    assert_eq!(
        asked.join().unwrap(),
        (
            Caller::Terminal,
            Call::Open {
                repo: Some(repo.path().to_path_buf())
            }
        )
    );
}
