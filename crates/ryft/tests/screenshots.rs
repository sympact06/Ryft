//! Renders the real workspace offscreen and writes PNGs, for inspecting layout
//! without OS screen-capture permission. Runs on the main thread (no libtest
//! harness) because the macOS platform must be created there.
//!
//! RYFT_SCREENSHOT_DIR=/tmp/ryft-shots RYFT_SCREENSHOT_REPO=/path/to/repository \
//!     cargo test -p ryft --test screenshots
//!
//! Optional: RYFT_SCREENSHOT_NAME, RYFT_SCREENSHOT_HEIGHT (logical px, also
//! for Settings windows), RYFT_SCREENSHOT_WIDTH (logical px, the workspace
//! and Settings windows),
//! RYFT_SCREENSHOT_CLICKS (space-separated plain or `name:key` element ids),
//! RYFT_SCREENSHOT_KEYS (space-separated keys pressed after the clicks),
//! RYFT_SCREENSHOT_TYPE (text typed after the keys),
//! RYFT_SCREENSHOT_STEPS (space-separated `click:<id>`, `shift-click:<id>`,
//! `right-click:<id>`, `key:<key>`, `type:<text>`, `wait:<ms>`,
//! `reorder:<revision>`, `add-profile:<name>=<email>`, `agent-commit:<agent>`,
//! `agent-push:<agent>`, `action:fetch|pull|push|convert-repository|combine-histories` and
//! `shot:<name>` run after everything else),
//! RYFT_SCREENSHOT_AI_REVIEW (enable evidence previews using a fixture ChatGPT model;
//! requires `chatgpt-plan-preview`, does not sign in),
//! RYFT_SCREENSHOT_CLONE_DIR (the profile's clone directory),
//! RYFT_SCREENSHOT_GITHUB_TOKEN (signs the profile in to GitHub),
//! RYFT_SCREENSHOT_GITHUB_FIXTURE (local mock GitHub; use `create-pr:HEAD` in steps),
//! RYFT_SCREENSHOT_CROP=x,y,width,height (image pixels, final shot only),
//! RYFT_SCREENSHOT_ONBOARDING (set: the workspace opens on the setup
//! assistant; unset: setup counts as completed),
//! RYFT_SCREENSHOT_SIGN_IN (set: the workspace opens on the Ryft sign-in
//! screen; unset: a signed-in account is assumed),
//! RYFT_SCREENSHOT_WINDOW=general|appearance|git|profiles|command-line|shortcuts (that
//! Settings page), `about` (the About window) or `whats-new` (What's New
//! as after an update, with the newest release) instead of the workspace.

use std::{
    path::{Path, PathBuf},
    sync::Arc,
    time::{Duration, Instant},
};

use gpui_kit::{
    AnyWindowHandle, AppContext as _, ElementId, HeadlessAppContext, base::Root, px, size,
    test::TestWindowExt as _,
};
use ryft::{
    about::AboutView,
    git_helpers::{PromptRequest, SessionContext, classify_prompt},
    github,
    settings_window::{SettingsPage, SettingsView},
    updater::{Updater, UpdaterConfig},
    whats_new::WhatsNewView,
    workspace::{AppServices, Workspace, init, start_askpass},
};
use ryft_config::{ConfigStore, MemorySecretStore, RyftAccount};
use ryft_git::GitCli;
use ryft_github::Endpoints;
use semver::Version;

fn settle(cx: &mut HeadlessAppContext, handle: AnyWindowHandle, rounds: usize) -> Duration {
    let mut slowest = Duration::ZERO;
    for _ in 0..rounds {
        cx.run_until_parked();
        cx.advance_clock(Duration::from_millis(50));
        std::thread::sleep(Duration::from_millis(25));
        let start = Instant::now();
        cx.update_window(handle, |_, window, cx| window.render_frame(cx))
            .unwrap();
        slowest = slowest.max(start.elapsed());
    }
    slowest
}

/// `name:key` is a keyed id, `name#N` a GPUI `(name, N)` id, `#N` a bare
/// integer id (popup menu items), else a plain id.
fn element_id(target: &str) -> ElementId {
    if let Some(index) = target.strip_prefix('#') {
        return ElementId::from(index.parse::<usize>().unwrap());
    }
    if let Some((name, index)) = target.split_once('#') {
        let name: &'static str = Box::leak(name.to_string().into_boxed_str());
        return ElementId::from((name, index.parse::<usize>().unwrap()));
    }
    match target.split_once(':') {
        Some((name, key)) => {
            let name: &'static str = Box::leak(name.to_string().into_boxed_str());
            ryft::keyed_id(name, key.to_string())
        }
        None => ElementId::from(gpui_kit::SharedString::from(target.to_string())),
    }
}

fn shoot(
    cx: &mut HeadlessAppContext,
    handle: AnyWindowHandle,
    output: &Path,
    name: &str,
) -> image::RgbaImage {
    std::fs::create_dir_all(output).unwrap();
    let path = output.join(format!("{name}.png"));
    let image = cx.capture_screenshot(handle).unwrap();
    image.save(&path).unwrap();
    println!("screenshots: wrote {}", path.display());
    image
}

fn main() {
    let Some(output) = std::env::var_os("RYFT_SCREENSHOT_DIR").map(PathBuf::from) else {
        println!("screenshots: RYFT_SCREENSHOT_DIR not set, skipping");
        return;
    };
    let repository = std::env::var_os("RYFT_SCREENSHOT_REPO").map(PathBuf::from);
    let repository_dir = repository.clone();
    let name = std::env::var("RYFT_SCREENSHOT_NAME").unwrap_or_else(|_| "workspace".into());
    let explicit_height = std::env::var("RYFT_SCREENSHOT_HEIGHT")
        .ok()
        .and_then(|height| height.parse::<f32>().ok());
    let height = explicit_height.unwrap_or(900.);
    let explicit_width = std::env::var("RYFT_SCREENSHOT_WIDTH")
        .ok()
        .and_then(|width| width.parse::<f32>().ok());
    let clone_directory = std::env::var_os("RYFT_SCREENSHOT_CLONE_DIR").map(PathBuf::from);
    let platform = gpui_kit::platform::current_platform(true);
    let mut cx = HeadlessAppContext::with_platform(
        platform.text_system(),
        Arc::new(gpui_kit::assets::AllAssets),
        gpui_kit::platform::current_headless_renderer,
    );
    cx.allow_parking();
    let config_dir = tempfile::tempdir().unwrap();
    cx.update(|cx| {
        gpui_kit::init(cx);
        let (services, _) = AppServices::load(
            ConfigStore::at(config_dir.path().to_path_buf()),
            Arc::new(MemorySecretStore::default()),
        );
        init(services, cx);
        cx.set_global(Updater::new(UpdaterConfig {
            endpoints: Endpoints::default(),
            github: Endpoints::default(),
            current_version: Version::new(0, 1, 0),
            install: None,
            staging_directory: config_dir.path().join("updates"),
        }));
        AppServices::update_state(cx, |state| {
            state.onboarding_completed = std::env::var_os("RYFT_SCREENSHOT_ONBOARDING").is_none();
            if std::env::var_os("RYFT_SCREENSHOT_SIGN_IN").is_none() {
                state.ryft_account = Some(RyftAccount {
                    id: 1,
                    name: "Ryft".into(),
                    login: "ryft".into(),
                    avatar_url: None,
                    verified_at: chrono::Utc::now().timestamp(),
                });
            }
        });
        cx.global_mut::<AppServices>().helper_program =
            Some(PathBuf::from(env!("CARGO_BIN_EXE_ryft")));
        start_askpass(cx);
        let git = GitCli::detect(None, None).ok();
        let services = cx.global_mut::<AppServices>();
        services.signing_tools = git
            .as_ref()
            .map(ryft_git::SigningTools::detect)
            .unwrap_or_default();
        services.git = git;
        if let Some(directory) = clone_directory {
            AppServices::update_profiles(cx, |profiles, _| {
                for profile in &mut profiles.profiles {
                    profile.clone_directory = Some(directory.clone());
                }
            });
        }
        #[cfg(feature = "chatgpt-plan-preview")]
        if std::env::var_os("RYFT_SCREENSHOT_AI_REVIEW").is_some() {
            AppServices::update_profiles(cx, |profiles, _| {
                for profile in &mut profiles.profiles {
                    let registration = uuid::Uuid::new_v4().to_string();
                    profile.ai.enabled = true;
                    profile.ai.chatgpt_model = Some("fixture-chatgpt-model".into());
                    profile.ai.chatgpt_registrations.push(registration.clone());
                    profile.ai.active_chatgpt_registration = Some(registration);
                }
            });
        }
        if std::env::var_os("RYFT_SCREENSHOT_GITHUB_FIXTURE").is_some() {
            let server = ryft_github::test_support::MockServer::start(|request, _| {
                use ryft_github::test_support::reply;
                if request.path == "/repos/acme/widgets" {
                    reply(200, r#"{"full_name":"acme/widgets","name":"widgets","owner":{"login":"acme"},"private":false,"description":null,"clone_url":"https://github.com/acme/widgets.git","ssh_url":"git@github.com/acme/widgets.git","html_url":"https://github.com/acme/widgets","default_branch":"main","pushed_at":"2026-11-14T10:00:00Z"}"#)
                } else if request.path.starts_with("/repos/acme/widgets/pulls?") {
                    reply(200, "[]")
                } else {
                    reply(404, "{}")
                }
            }).unwrap();
            cx.global_mut::<AppServices>().github.endpoints = server.endpoints();
            let services = AppServices::global(cx);
            let profile_id = services.active_profile().id.clone();
            services.secrets.set(&ryft_config::SecretKey {
                profile_id,
                host: "github.com".into(),
                username: "fixture".into(),
            }, "fixture-token").unwrap();
            AppServices::update_profiles(cx, |profiles, _| {
                for profile in &mut profiles.profiles {
                    profile.github = Some(ryft_config::GitHubAccount {
                        login: "fixture".into(),
                        user_id: 1,
                        name: None,
                        avatar_url: String::new(),
                        token_source: ryft_config::TokenSource::Keychain,
                    });
                }
            });
        }
        // A real token makes the GitHub views show live, read-only data.
        if let Ok(token) = std::env::var("RYFT_SCREENSHOT_GITHUB_TOKEN") {
            let profile_id = AppServices::global(cx).active_profile().id.clone();
            let sign_in =
                github::finish_sign_in(profile_id, github::SignInToken::Pasted(token), cx);
            cx.spawn(async move |_| {
                println!("screenshots: GitHub sign-in {:?}", sign_in.await);
            })
            .detach();
        }
    });
    let window = std::env::var("RYFT_SCREENSHOT_WINDOW").ok();
    let settings_page = match window.as_deref() {
        Some("general") => Some(SettingsPage::General),
        Some("appearance") => Some(SettingsPage::Appearance),
        Some("git") => Some(SettingsPage::Git),
        Some("profiles") => Some(SettingsPage::Profiles),
        Some("shortcuts") => Some(SettingsPage::Shortcuts),
        Some("command-line") => Some(SettingsPage::CommandLine),
        _ => None,
    };
    let handle: AnyWindowHandle = match (settings_page, window.as_deref()) {
        (Some(page), _) => cx
            .open_window(
                size(
                    px(explicit_width.unwrap_or(900.)),
                    px(explicit_height.unwrap_or(640.)),
                ),
                |window, cx| {
                    let view = cx.new(|cx| SettingsView::new(page, window, cx));
                    cx.new(|cx| Root::new(view, window, cx))
                },
            )
            .unwrap()
            .into(),
        (None, Some("about")) => cx
            .open_window(size(px(360.), px(460.)), |window, cx| {
                let view = cx.new(|cx| AboutView::new(window, cx));
                cx.new(|cx| Root::new(view, window, cx))
            })
            .unwrap()
            .into(),
        (None, Some("whats-new")) => cx
            .open_window(
                size(px(520.), px(explicit_height.unwrap_or(600.))),
                |window, cx| {
                    let view = cx.new(|cx| WhatsNewView::new(1, window, cx));
                    cx.new(|cx| Root::new(view, window, cx))
                },
            )
            .unwrap()
            .into(),
        _ => cx
            .open_window(
                size(px(explicit_width.unwrap_or(1440.)), px(height)),
                |window, cx| {
                    let view = cx.new(|cx| Workspace::new(repository, Vec::new(), window, cx));
                    cx.new(|cx| Root::new(view, window, cx))
                },
            )
            .unwrap()
            .into(),
    };
    let initial = settle(&mut cx, handle, 60);
    println!("screenshots: slowest initial frame {initial:?}");
    if let Ok(clicks) = std::env::var("RYFT_SCREENSHOT_CLICKS") {
        for target in clicks.split_whitespace() {
            cx.update_window(handle, |_, window, cx| window.click(element_id(target), cx))
                .unwrap();
            let slowest = settle(&mut cx, handle, 20);
            println!("screenshots: clicked {target}, slowest frame {slowest:?}");
        }
    }
    if let Ok(keys) = std::env::var("RYFT_SCREENSHOT_KEYS") {
        for key in keys.split_whitespace() {
            cx.update_window(handle, |_, window, cx| window.press(key, cx))
                .unwrap();
            let slowest = settle(&mut cx, handle, 20);
            println!("screenshots: pressed {key}, slowest frame {slowest:?}");
        }
    }
    if let Ok(text) = std::env::var("RYFT_SCREENSHOT_TYPE") {
        cx.update_window(handle, |_, window, cx| window.input(&text, cx))
            .unwrap();
        let slowest = settle(&mut cx, handle, 60);
        println!("screenshots: typed {text:?}, slowest frame {slowest:?}");
    }
    let mut prompt_replies = Vec::new();
    let mut cli_answers = Vec::new();
    if let Ok(steps) = std::env::var("RYFT_SCREENSHOT_STEPS") {
        for step in steps.split_whitespace() {
            let Some((kind, argument)) = step.split_once(':') else {
                panic!("malformed step {step}");
            };
            match kind {
                // `scope>target` clicks `target` inside the element `scope`.
                "click" => {
                    cx.update_window(handle, |_, window, cx| match argument.split_once('>') {
                        Some((scope, target)) => window
                            .within(element_id(scope))
                            .click(element_id(target), cx),
                        None => window.click(element_id(argument), cx),
                    })
                    .unwrap();
                    settle(&mut cx, handle, 20);
                }
                "shift-click" => {
                    let shift = gpui_kit::Modifiers {
                        shift: true,
                        ..Default::default()
                    };
                    cx.update_window(handle, |_, window, cx| {
                        window.click_with_modifiers(element_id(argument), shift, cx)
                    })
                    .unwrap();
                    settle(&mut cx, handle, 20);
                }
                "right-click" => {
                    cx.update_window(handle, |_, window, cx| {
                        window.right_click(element_id(argument), cx)
                    })
                    .unwrap();
                    settle(&mut cx, handle, 20);
                }
                "key" => {
                    cx.update_window(handle, |_, window, cx| window.press(argument, cx))
                        .unwrap();
                    settle(&mut cx, handle, 20);
                }
                "type" => {
                    cx.update_window(handle, |_, window, cx| window.input(argument, cx))
                        .unwrap();
                    settle(&mut cx, handle, 20);
                }
                "wait" => {
                    let milliseconds: u64 = argument.parse().unwrap();
                    settle(&mut cx, handle, (milliseconds / 25) as usize);
                }
                "shot" => {
                    shoot(&mut cx, handle, &output, argument);
                }
                "create-pr" => {
                    cx.update_window(handle, |_, window, cx| {
                        window.dispatch_action(
                            Box::new(ryft::CreatePullRequest {
                                branch: if argument == "HEAD" {
                                    Default::default()
                                } else {
                                    argument.to_owned().into()
                                },
                            }),
                            cx,
                        )
                    })
                    .unwrap();
                    settle(&mut cx, handle, 20);
                }
                "action" => {
                    let action: Box<dyn gpui_kit::Action> = match argument {
                        "fetch" => Box::new(ryft::Fetch),
                        "pull" => Box::new(ryft::Pull),
                        "push" => Box::new(ryft::Push),
                        "convert-repository" => Box::new(ryft::ConvertRepository),
                        "combine-histories" => Box::new(ryft::CombineHistories),
                        other => panic!("unknown action {other}"),
                    };
                    cx.update_window(handle, |_, window, cx| window.dispatch_action(action, cx))
                        .unwrap();
                    settle(&mut cx, handle, 40);
                }
                "merge" | "cherry-pick" | "revert" | "rebase-from" | "reorder" => {
                    let action: Box<dyn gpui_kit::Action> = if kind == "merge" {
                        Box::new(ryft::MergeBranch {
                            name: argument.to_string().into(),
                        })
                    } else {
                        let directory = repository_dir.as_ref().unwrap();
                        let output = std::process::Command::new("git")
                            .arg("-C")
                            .arg(directory)
                            .args(["rev-parse", argument])
                            .output()
                            .unwrap();
                        let oid: gpui_kit::SharedString = String::from_utf8_lossy(&output.stdout)
                            .trim()
                            .to_string()
                            .into();
                        match kind {
                            "cherry-pick" => Box::new(ryft::CherryPickCommit { oid }),
                            "revert" => Box::new(ryft::RevertCommit { oid }),
                            "reorder" => Box::new(ryft::EditCommits {
                                oids: vec![oid],
                                edit: ryft::CommitsEdit::Reorder,
                            }),
                            _ => Box::new(ryft::InteractiveRebaseFrom { oid }),
                        }
                    };
                    cx.update_window(handle, |_, window, cx| window.dispatch_action(action, cx))
                        .unwrap();
                    settle(&mut cx, handle, 20);
                }
                // `add-profile:Name=email` adds a profile beside the active one.
                "add-profile" => {
                    let (profile_name, email) = argument.split_once('=').unwrap();
                    cx.update(|cx| {
                        AppServices::update_profiles(cx, |profiles, _| {
                            profiles.profiles.push(ryft_config::Profile {
                                name: profile_name.to_string(),
                                author_name: profile_name.to_string(),
                                author_email: email.to_string(),
                                ..ryft_config::Profile::default()
                            })
                        })
                    });
                }
                "agent-commit" | "agent-push" => {
                    let repo = repository_dir.clone().unwrap();
                    let call = if kind == "agent-commit" {
                        ryft::cli::Call::Commit {
                            repo,
                            message: "Fix the crash when a diff is empty\n\nThe diff view assumed every patch has at least one hunk.".into(),
                            profile: None,
                        }
                    } else {
                        ryft::cli::Call::Push {
                            repo,
                            remote: None,
                            branch: None,
                            force_with_lease: false,
                            profile: None,
                        }
                    };
                    let caller = ryft::cli::Caller::Agent {
                        name: argument.to_string(),
                    };
                    cli_answers.push(cx.update(|cx| {
                        cx.global_mut::<AppServices>().main_window = Some(handle);
                        AppServices::update_settings(cx, |settings| settings.allow_agents = true);
                        ryft::cli_requests::handle(caller, call, cx)
                    }));
                    settle(&mut cx, handle, 40);
                }
                "prompt" => {
                    let prompt = match argument {
                        "username" => "Username for 'https://github.com': ",
                        "password" => "Password for 'https://ada@github.com': ",
                        "passphrase" => "Enter passphrase for key '/Users/ada/.ssh/id_ed25519': ",
                        "hostkey" => {
                            "The authenticity of host 'github.com (140.82.121.4)' can't be established.\nED25519 key fingerprint is SHA256:+DiY3wvvV6TuJJhbpZisF/zLDA0zPMSvHdkr4UvCOqU.\nThis key is not known by any other names.\nAre you sure you want to continue connecting (yes/no/[fingerprint])? "
                        }
                        other => panic!("unknown prompt {other}"),
                    };
                    let (reply, replies) = std::sync::mpsc::sync_channel(1);
                    prompt_replies.push(replies);
                    let request = PromptRequest {
                        prompt: prompt.to_string(),
                        kind: classify_prompt(prompt),
                        session: SessionContext {
                            profile_name: "Work".into(),
                            ..SessionContext::default()
                        },
                        reply,
                    };
                    cx.update_window(handle, |_, window, cx| {
                        ryft::dialogs::open_prompt(request, window, cx)
                    })
                    .unwrap();
                    settle(&mut cx, handle, 20);
                }
                other => panic!("unknown step kind {other}"),
            }
            println!("screenshots: step {step}");
        }
    }
    let image = shoot(&mut cx, handle, &output, &name);
    if let Ok(crop) = std::env::var("RYFT_SCREENSHOT_CROP") {
        let numbers: Vec<u32> = crop
            .split(',')
            .filter_map(|part| part.trim().parse().ok())
            .collect();
        if let [x, y, width, height] = numbers[..] {
            let detail = image::imageops::crop_imm(&image, x, y, width, height).to_image();
            let detail_path = output.join(format!("{name}-crop.png"));
            detail.save(&detail_path).unwrap();
            println!("screenshots: wrote {}", detail_path.display());
        }
    }
}
