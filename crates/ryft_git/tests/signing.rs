use std::{
    ffi::OsStr,
    fs,
    path::{Path, PathBuf},
};

use ryft_git::{
    CommitSignature, ExecContext, Operation, RunOptions, SignatureCheck, SignatureFormat,
    SigningTools, SshPublicKey, allowed_signers_line, generate_ssh_key, load_commit_summaries,
    test_signing, test_support::TestRepo, verify_commit,
};

struct Fixture {
    repo: TestRepo,
    ssh_keygen: PathBuf,
    public_key: PathBuf,
    allowed_signers: PathBuf,
}

fn fixture() -> Fixture {
    let repo = TestRepo::new().unwrap();
    let ssh_keygen = SigningTools::detect(&repo.git)
        .ssh_keygen
        .expect("ssh-keygen is installed")
        .path;
    let private_key = repo.home().join("signing_key");
    generate_ssh_key(&ssh_keygen, &private_key, "test@ryft.dev", None).unwrap();
    let public_key = repo.home().join("signing_key.pub");
    let key = SshPublicKey::read(&public_key).unwrap();
    assert_eq!(key.label(), "ED25519");
    let allowed_signers = repo.home().join("allowed_signers");
    fs::write(
        &allowed_signers,
        format!("{}\n", allowed_signers_line("test@ryft.dev", &key)),
    )
    .unwrap();
    Fixture {
        repo,
        ssh_keygen,
        public_key,
        allowed_signers,
    }
}

fn with_overrides(mut context: ExecContext, overrides: &[(&str, &Path)]) -> ExecContext {
    for (key, value) in overrides {
        context
            .config_overrides
            .push((key.to_string(), value.display().to_string()));
    }
    context
}

impl Fixture {
    fn sign_context(&self) -> ExecContext {
        let mut context = with_overrides(
            self.repo.context(),
            &[
                ("user.signingkey", &self.public_key),
                ("gpg.ssh.program", &self.ssh_keygen),
            ],
        );
        context.config_overrides.extend([
            ("gpg.format".to_string(), "ssh".to_string()),
            ("commit.gpgsign".to_string(), "true".to_string()),
        ]);
        context
    }

    fn verify_context(&self) -> ExecContext {
        with_overrides(
            self.repo.context(),
            &[
                ("gpg.ssh.allowedSignersFile", &self.allowed_signers),
                ("gpg.ssh.program", &self.ssh_keygen),
            ],
        )
    }

    fn commit(&self, message: &str, context: &ExecContext) -> ryft_git::Oid {
        self.repo
            .git
            .run(
                self.repo.workdir(),
                &["commit", "-q", "--allow-empty", "-m", message].map(OsStr::new),
                context,
                RunOptions::default(),
            )
            .unwrap();
        self.repo.head().unwrap()
    }

    fn verify(&self, oid: ryft_git::Oid) -> Option<CommitSignature> {
        verify_commit(
            &self.repo.git,
            self.repo.workdir(),
            oid,
            &self.verify_context(),
        )
        .unwrap()
    }
}

#[test]
fn ssh_signed_commits_verify_against_allowed_signers() {
    let fixture = fixture();
    let signed = fixture.commit("Signed", &fixture.sign_context());
    let signature = fixture.verify(signed).expect("the commit is signed");
    assert_eq!(signature.format, SignatureFormat::Ssh);
    assert_eq!(signature.check, SignatureCheck::Good);
    assert_eq!(signature.signer, "test@ryft.dev");
    assert!(signature.key.starts_with("SHA256:"), "{signature:?}");

    fs::write(&fixture.allowed_signers, "").unwrap();
    let unknown = fixture.verify(signed).expect("the commit is signed");
    assert_eq!(unknown.check, SignatureCheck::GoodUnknownValidity);

    let unsigned = fixture.commit("Unsigned", &fixture.repo.context());
    assert_eq!(fixture.verify(unsigned), None);
    let summaries = load_commit_summaries(fixture.repo.workdir(), &[signed, unsigned]).unwrap();
    assert!(summaries[0].signed);
    assert!(!summaries[1].signed);
    let details = ryft_git::load_commit_details(fixture.repo.workdir(), signed).unwrap();
    assert_eq!(details.signature_format, Some(SignatureFormat::Ssh));
}

#[test]
fn signing_test_signs_and_verifies_a_throwaway_commit() {
    let fixture = fixture();
    let signature = test_signing(
        &fixture.repo.git,
        &fixture.sign_context(),
        &fixture.verify_context(),
    )
    .unwrap();
    assert_eq!(signature.check, SignatureCheck::Good);
    assert_eq!(signature.signer, "test@ryft.dev");
}

#[test]
fn annotated_tags_are_signed_on_request() {
    let fixture = fixture();
    fixture.commit("Base", &fixture.repo.context());
    Operation::CreateTag {
        name: "v1.0".into(),
        target: "HEAD".into(),
        message: Some("Release".into()),
        sign: true,
    }
    .run(
        &fixture.repo.git,
        &fixture.repo.location,
        &fixture.sign_context(),
        RunOptions::default(),
    )
    .unwrap();
    let tag = fixture.repo.git(&["cat-file", "tag", "v1.0"]).unwrap();
    assert!(tag.contains("-----BEGIN SSH SIGNATURE-----"), "{tag}");
}

#[test]
fn key_generation_refuses_to_overwrite() {
    let fixture = fixture();
    let error = generate_ssh_key(
        &fixture.ssh_keygen,
        &fixture.repo.home().join("signing_key"),
        "test@ryft.dev",
        None,
    )
    .unwrap_err();
    assert_eq!(error.to_string(), "A key named signing_key already exists");
}

#[test]
fn invalid_gpg_formats_are_found_and_removed() {
    let repo = TestRepo::new().unwrap();
    let config = repo.home().join("other.gitconfig");
    fs::write(&config, "[gpg]\n\tformat = \n\tprogram = gpg\n").unwrap();
    let invalid = ryft_git::invalid_gpg_formats_in(&config);
    assert_eq!(
        invalid,
        [ryft_git::InvalidGpgFormat {
            path: config.clone(),
            value: String::new(),
        }]
    );
    ryft_git::remove_invalid_gpg_format(&repo.git, &invalid[0]).unwrap();
    assert!(ryft_git::invalid_gpg_formats_in(&config).is_empty());
    let text = fs::read_to_string(&config).unwrap();
    assert!(text.contains("program = gpg"), "{text}");
    assert!(!text.contains("format"), "{text}");

    fs::write(&config, "[gpg]\n\tformat = ssh\n").unwrap();
    assert!(ryft_git::invalid_gpg_formats_in(&config).is_empty());
}
