use std::{
    ffi::OsStr,
    fs,
    path::{Path, PathBuf},
    sync::atomic::{AtomicU32, Ordering},
};

use git2::Oid;
use tempfile::TempDir;

use crate::{
    ExecContext, GitCli, GitError, MergeMode, Operation, RepoLocation, RunOptions,
    discover_repository,
};

const BASE_TIME: i64 = 1_700_000_000;

pub struct TestRepo {
    pub dir: TempDir,
    pub location: RepoLocation,
    pub git: GitCli,
    home: PathBuf,
    clock: AtomicU32,
}

impl TestRepo {
    pub fn new() -> Result<TestRepo, GitError> {
        let dir = tempfile::tempdir()?;
        let home = dir.path().join("home");
        fs::create_dir_all(&home)?;
        fs::write(
            home.join("gitconfig"),
            "[user]\n\tname = Ryft Test\n\temail = test@ryft.dev\n[init]\n\tdefaultBranch = main\n[commit]\n\tgpgsign = false\n[advice]\n\tdetachedHead = false\n",
        )?;
        let workdir = dir.path().join("repo");
        fs::create_dir_all(&workdir)?;
        let git = GitCli::detect(None, None)?;
        let context = hermetic_context(&home, BASE_TIME);
        git.run(
            &workdir,
            &[OsStr::new("init"), OsStr::new("-q")],
            &context,
            RunOptions::default(),
        )?;
        let location = discover_repository(&workdir)?;
        Ok(TestRepo {
            dir,
            location,
            git,
            home,
            clock: AtomicU32::new(0),
        })
    }

    pub fn workdir(&self) -> &Path {
        &self.location.workdir
    }

    pub fn home(&self) -> &Path {
        &self.home
    }

    /// Commands share an isolated HOME and global config, and get strictly
    /// increasing timestamps so history order is deterministic.
    pub fn context(&self) -> ExecContext {
        let tick = self.clock.fetch_add(1, Ordering::Relaxed);
        hermetic_context(&self.home, BASE_TIME + i64::from(tick) * 60)
    }

    pub fn write(&self, path: &str, contents: &str) -> Result<(), GitError> {
        let full = self.location.workdir.join(path);
        if let Some(parent) = full.parent() {
            fs::create_dir_all(parent)?;
        }
        fs::write(full, contents)?;
        Ok(())
    }

    pub fn read(&self, path: &str) -> std::io::Result<String> {
        fs::read_to_string(self.location.workdir.join(path))
    }

    pub fn git(&self, args: &[&str]) -> Result<String, GitError> {
        self.git_in(&self.location.workdir, args)
    }

    pub fn git_in(&self, cwd: &Path, args: &[&str]) -> Result<String, GitError> {
        let args: Vec<&OsStr> = args.iter().map(OsStr::new).collect();
        let output = self
            .git
            .run(cwd, &args, &self.context(), RunOptions::default())?;
        Ok(output.stdout)
    }

    pub fn commit_all(&self, message: &str) -> Result<Oid, GitError> {
        self.git(&["add", "-A"])?;
        self.git(&["commit", "-q", "--allow-empty", "-m", message])?;
        self.head()
    }

    pub fn head(&self) -> Result<Oid, GitError> {
        let output = self.git(&["rev-parse", "HEAD"])?;
        Ok(crate::parse_oid(output.trim())?)
    }

    /// The merge of the local branch `branch` into HEAD the way the interface
    /// confirms it: with both tips and the checked-out branch pinned.
    pub fn merge_operation(&self, branch: &str, mode: MergeMode) -> Result<Operation, GitError> {
        let snapshot = crate::load_snapshot(self.workdir())?;
        let source = snapshot
            .local_branch(branch)
            .ok_or_else(|| GitError::Invalid(format!("There's no branch {branch}")))?
            .oid;
        Ok(Operation::Merge {
            reference: format!("refs/heads/{branch}"),
            mode,
            expected_source: source,
            target_branch: snapshot.head_branch().map(str::to_string),
            expected_target: snapshot.head_oid(),
        })
    }

    /// Creates a bare repository, registers it as `origin` and returns it.
    pub fn bare_remote(&self) -> Result<TestRepo, GitError> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("remote.git");
        let context = self.context();
        self.git.run(
            dir.path(),
            &[
                OsStr::new("init"),
                OsStr::new("-q"),
                OsStr::new("--bare"),
                path.as_os_str(),
            ],
            &context,
            RunOptions::default(),
        )?;
        let url = file_url(&path);
        self.git(&["remote", "add", "origin", &url])?;
        Ok(TestRepo {
            dir,
            location: RepoLocation {
                workdir: path.clone(),
                git_dir: path,
            },
            git: self.git.clone(),
            home: self.home.clone(),
            clock: AtomicU32::new(self.clock.load(Ordering::Relaxed) + 1000),
        })
    }

    pub fn remote_url(&self) -> String {
        file_url(&self.location.git_dir)
    }

    /// Clones `url` into a new working repository that shares this one's
    /// hermetic configuration, e.g. to act as a second developer.
    pub fn clone_from(&self, url: &str) -> Result<TestRepo, GitError> {
        let dir = tempfile::tempdir()?;
        let workdir = dir.path().join("clone");
        let context = self.context();
        self.git.run(
            dir.path(),
            &[
                OsStr::new("clone"),
                OsStr::new("-q"),
                OsStr::new(url),
                workdir.as_os_str(),
            ],
            &context,
            RunOptions::default(),
        )?;
        let location = discover_repository(&workdir)?;
        Ok(TestRepo {
            dir,
            location,
            git: self.git.clone(),
            home: self.home.clone(),
            clock: AtomicU32::new(self.clock.load(Ordering::Relaxed) + 2000),
        })
    }

    /// A context that lets git clone `file://` submodules, which it refuses by default.
    pub fn submodule_context(&self) -> ExecContext {
        let mut context = self.context();
        context
            .config_overrides
            .push(("protocol.file.allow".to_string(), "always".to_string()));
        context
    }

    /// Adds `source` as a submodule at `path` and commits it.
    pub fn add_submodule(&self, source: &TestRepo, path: &str) -> Result<Oid, GitError> {
        let url = file_url(source.workdir());
        let args = [
            OsStr::new("submodule"),
            OsStr::new("--quiet"),
            OsStr::new("add"),
            OsStr::new(&url),
            OsStr::new(path),
        ];
        self.git.run(
            &self.location.workdir,
            &args,
            &self.submodule_context(),
            RunOptions::default(),
        )?;
        self.commit_all(&format!("Add submodule {path}"))
    }
}

pub fn file_url(path: &Path) -> String {
    format!("file://{}", path.display())
}

fn hermetic_context(home: &Path, time: i64) -> ExecContext {
    let date = format!("{time} +0000");
    let home_text = home.display().to_string();
    ExecContext {
        identity: None,
        config_overrides: Vec::new(),
        env: vec![
            ("HOME".to_string(), home_text.clone()),
            ("GIT_CONFIG_NOSYSTEM".to_string(), "1".to_string()),
            (
                "GIT_CONFIG_GLOBAL".to_string(),
                format!("{home_text}/gitconfig"),
            ),
            ("GIT_AUTHOR_DATE".to_string(), date.clone()),
            ("GIT_COMMITTER_DATE".to_string(), date),
        ],
    }
}

/// Builds a deterministic history: a mainline where every 40th commit starts a
/// five-commit side branch that is merged back with a merge commit.
pub fn generate_large_history(dir: &Path, commits: usize) -> Result<(), GitError> {
    fs::create_dir_all(dir)?;
    let home_directory = tempfile::tempdir()?;
    let home = home_directory.path();
    fs::write(
        home.join("gitconfig"),
        "[user]\n\tname = Ryft Test\n\temail = test@ryft.dev\n[init]\n\tdefaultBranch = main\n",
    )?;
    let git = GitCli::detect(None, None)?;
    let context = hermetic_context(home, BASE_TIME);
    git.run(
        dir,
        &[OsStr::new("init"), OsStr::new("-q")],
        &context,
        RunOptions::default(),
    )?;

    let mut stream = String::with_capacity(commits * 220);
    let mut emitted = 0usize;
    let mut main_tip: Option<usize> = None;
    let mut main_index = 0usize;
    let emit = |stream: &mut String,
                reference: &str,
                message: &str,
                from: Option<usize>,
                merge: Option<usize>,
                emitted: &mut usize|
     -> usize {
        *emitted += 1;
        let mark = *emitted;
        let time = BASE_TIME + mark as i64 * 60;
        let content = format!("{message}\n");
        stream.push_str(&format!(
            "commit {reference}\nmark :{mark}\nauthor Ryft Test <test@ryft.dev> {time} +0000\ncommitter Ryft Test <test@ryft.dev> {time} +0000\ndata {}\n{message}\n",
            message.len() + 1
        ));
        if let Some(from) = from {
            stream.push_str(&format!("from :{from}\n"));
        }
        if let Some(merge) = merge {
            stream.push_str(&format!("merge :{merge}\n"));
        }
        stream.push_str(&format!(
            "M 644 inline file{}.txt\ndata {}\n{content}\n",
            mark % 10,
            content.len()
        ));
        mark
    };

    while emitted < commits {
        let starts_side = main_index > 0 && main_index.is_multiple_of(40) && commits - emitted >= 7;
        if starts_side && let Some(base) = main_tip {
            let reference = format!("refs/heads/side-{main_index}");
            let mut side_tip = base;
            for step in 0..5 {
                side_tip = emit(
                    &mut stream,
                    &reference,
                    &format!("Side {main_index} step {step}"),
                    Some(side_tip),
                    None,
                    &mut emitted,
                );
            }
            main_tip = Some(emit(
                &mut stream,
                "refs/heads/main",
                &format!("Merge side-{main_index}"),
                main_tip,
                Some(side_tip),
                &mut emitted,
            ));
            main_index += 1;
            continue;
        }
        main_tip = Some(emit(
            &mut stream,
            "refs/heads/main",
            &format!("Main commit {main_index}"),
            main_tip,
            None,
            &mut emitted,
        ));
        main_index += 1;
    }

    git.run(
        dir,
        &[OsStr::new("fast-import"), OsStr::new("--quiet")],
        &context,
        RunOptions {
            stdin: Some(stream.into_bytes()),
            ..RunOptions::default()
        },
    )?;
    git.run(
        dir,
        &[OsStr::new("reset"), OsStr::new("-q"), OsStr::new("--hard")],
        &context,
        RunOptions::default(),
    )?;
    Ok(())
}
