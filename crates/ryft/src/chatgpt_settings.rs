use std::{
    collections::HashMap,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
};

use gpui_kit::component::{
    ActiveTheme as _, Disableable as _, Sizable as _, WindowExt as _,
    button::{Button, ButtonVariants as _},
    h_flex,
    notification::Notification,
    v_flex,
};
use gpui_kit::{
    App, AppContext as _, Entity, InteractiveElement as _, IntoElement, ParentElement as _,
    SharedString, StatefulInteractiveElement as _, Styled as _, Window, div,
    prelude::FluentBuilder as _, px,
};
use ryft_ai::{
    AiError, ErrorCategory, Model,
    chatgpt::{self, SignIn},
};
use ryft_config::Profile;
use ryft_telemetry::event::{Event, Name, Outcome, SettingValue};

use crate::{
    ResultExt as _, ai_requests,
    chatgpt_session::Sessions,
    keyed_id,
    profile::{find_profile, update_profile},
    telemetry, ui,
    workspace::AppServices,
};

pub(crate) const USAGE: &str = "https://chatgpt.com/settings/usage";

#[derive(Default)]
pub(crate) struct Work {
    active: HashMap<String, Arc<AtomicBool>>,
    models: HashMap<String, Vec<Model>>,
}

pub(crate) fn sessions(cx: &App) -> Sessions {
    let services = AppServices::global(cx);
    Sessions::new(
        services.config.directory(),
        services.ai_chatgpt_secrets.clone(),
        services.chatgpt_client.clone(),
    )
}

pub(crate) fn busy(profile: &str, cx: &App) -> bool {
    AppServices::global(cx)
        .chatgpt_work
        .active
        .contains_key(profile)
}

pub(crate) fn row(profile: &Profile, cx: &App) -> impl IntoElement {
    let id = profile.id.clone();
    let toggle_id = id.clone();
    let enabled = profile.ai.enabled;
    let has_model =
        profile.ai.active_chatgpt_registration.is_some() && profile.ai.chatgpt_model.is_some();
    let busy = busy(&id, cx);
    let first_account = profile.ai.chatgpt_registrations.is_empty();
    let model = profile
        .ai
        .active_chatgpt_registration
        .as_ref()
        .and_then(|id| {
            AppServices::global(cx)
                .chatgpt_work
                .models
                .get(id)?
                .iter()
                .find(|model| Some(&model.id) == profile.ai.chatgpt_model.as_ref())
                .map(|model| format!("Model: {}", model.display_name).into())
        });
    v_flex().child(ui::setting_row(
        "ChatGPT Plan (Preview)",
        if enabled {
            model.or(Some("Using your ChatGPT plan when eligible.".into()))
        } else {
            Some("Off. Uses your ChatGPT plan when eligible.".into())
        },
        h_flex()
            .gap_2()
            .child(
                Button::new("ai-chatgpt-manage")
                    .small()
                    .outline()
                    .label(if first_account {
                        "Continue with ChatGPT (Preview)"
                    } else {
                        "ChatGPT Accounts…"
                    })
                    .disabled(busy)
                    .on_click(move |_, window, cx| open_accounts(&id, first_account, window, cx)),
            )
            .when(has_model, |row| {
                row.child(
                    Button::new("profile-ai-toggle")
                        .small()
                        .ghost()
                        .label(if enabled { "Turn Off" } else { "Enable AI Drafts" })
                        .disabled(busy)
                        .on_click(move |_, _, cx| {
                            ai_requests::invalidate(&toggle_id, cx);
                            update_profile(&toggle_id, cx, |profile| {
                                profile.ai.enabled = !profile.ai.enabled
                            });
                            if let Some(profile) = find_profile(&toggle_id, cx) {
                                telemetry::record(
                                    cx,
                                    Event::SettingChanged {
                                        setting: Name::new("ai_drafts"),
                                        value: SettingValue::Bool(profile.ai.enabled),
                                    },
                                );
                            }
                        }),
                )
            })
            .child(
                Button::new("ai-chatgpt-usage")
                    .small()
                    .ghost()
                    .label("Manage usage")
                    .on_click(|_, _, cx| cx.open_url(USAGE)),
            ),
        cx,
    )).child(div().px_3().pb_3().text_xs().text_color(cx.theme().muted_foreground)
        .child("With AI drafts enabled, Generate Commit Message sends staged text changes to OpenAI. You’ll review what’s sent for pull requests and commit plans."))
}

struct AccountRow {
    id: String,
    name: SharedString,
    connected: bool,
    allowed: bool,
}

#[derive(Default)]
struct Picker {
    accounts: Option<Vec<AccountRow>>,
    pending: Option<Arc<AtomicBool>>,
    message: Option<SharedString>,
}

fn open_accounts(profile: &str, first_account: bool, window: &mut Window, cx: &mut App) {
    let id = profile.to_owned();
    let state = cx.new(|_| Picker::default());
    reload(&id, &state, cx);
    let login_state = state.clone();
    window.open_dialog(cx, move |dialog, _, cx| {
        let picker = state.read(cx);
        let mut content = v_flex().gap_3();
        let current = find_profile(&id, cx);
        let active = current
            .as_ref()
            .and_then(|p| p.ai.active_chatgpt_registration.as_deref());
        let disabled = picker.pending.is_some();
        if let Some(accounts) = &picker.accounts {
            content = content.child(
                v_flex()
                    .gap_2()
                    .max_h(px(290.))
                    .id("ai-chatgpt-accounts")
                    .overflow_y_scroll()
                    .children(accounts.iter().map(|account| {
                        let registration = account.id.clone();
                        let profile = id.clone();
                        let state = state.clone();
                        let for_select = state.clone();
                        let selected = active == Some(&account.id);
                        let connected = account.connected;
                        let allowed = account.allowed;
                        let label = if !connected {
                            "Sign In"
                        } else if !allowed {
                            "Enable ChatGPT Plan Usage"
                        } else {
                            "Choose Model…"
                        };
                        let login_id = registration.clone();
                        let login_profile = profile.clone();
                        let reconnect_profile = profile.clone();
                        let reconnect_id = registration.clone();
                        let reconnect = state.clone();
                        h_flex()
                            .gap_2()
                            .child(
                                v_flex()
                                    .flex_1()
                                    .min_w_0()
                                    .child(div().text_sm().truncate().child(account.name.clone()))
                                    .child(
                                        div()
                                            .text_xs()
                                            .text_color(cx.theme().muted_foreground)
                                            .child(if selected {
                                                "Selected account"
                                            } else if connected {
                                                "Connected"
                                            } else {
                                                "Signed out"
                                            }),
                                    ),
                            )
                            .child(
                                Button::new(keyed_id("ai-chatgpt-select", registration.clone()))
                                    .small()
                                    .outline()
                                    .label(label)
                                    .disabled(disabled)
                                    .on_click(move |_, window, cx| {
                                        if !connected || !allowed {
                                            sign_in(
                                                &login_profile,
                                                Some(login_id.clone()),
                                                connected,
                                                &for_select,
                                                window,
                                                cx,
                                            );
                                        } else {
                                            choose_account(
                                                &login_profile,
                                                &login_id,
                                                &for_select,
                                                window,
                                                cx,
                                            );
                                        }
                                    }),
                            )
                            .when(connected && allowed, |row| {
                                row.child(
                                    Button::new(keyed_id(
                                        "ai-chatgpt-reconnect",
                                        registration.clone(),
                                    ))
                                    .small()
                                    .ghost()
                                    .label("Sign In Again")
                                    .disabled(disabled)
                                    .on_click(
                                        move |_, window, cx| {
                                            sign_in(
                                                &reconnect_profile,
                                                Some(reconnect_id.clone()),
                                                false,
                                                &reconnect,
                                                window,
                                                cx,
                                            )
                                        },
                                    ),
                                )
                            })
                            .when(connected, |row| {
                                row.child(
                                    Button::new(keyed_id(
                                        "ai-chatgpt-disconnect",
                                        registration.clone(),
                                    ))
                                    .small()
                                    .ghost()
                                    .label("Disconnect ChatGPT")
                                    .disabled(disabled)
                                    .on_click(
                                        move |_, _, cx| {
                                            disconnect(&profile, &registration, &state, cx)
                                        },
                                    ),
                                )
                            })
                    })),
            );
        } else {
            content = content.child("Loading accounts…");
        }
        if disabled {
            content = content.child("Waiting for ChatGPT… Close this dialog to cancel.");
        }
        if let Some(message) = &picker.message {
            content = content.child(div().text_sm().child(message.clone()));
        }
        let add_profile = id.clone();
        let add_state = state.clone();
        let close = state.clone();
        dialog
            .title("ChatGPT Accounts (Preview)")
            .w(px(595.))
            .child(
                content.child(
                    Button::new("ai-chatgpt-add")
                        .small()
                        .outline()
                        .disabled(disabled)
                        .label(
                            if current
                                .is_some_and(|profile| profile.ai.chatgpt_registrations.is_empty())
                            {
                                "Continue with ChatGPT (Preview)"
                            } else {
                                "Add ChatGPT Account"
                            },
                        )
                        .on_click(move |_, window, cx| {
                            sign_in(&add_profile, None, false, &add_state, window, cx)
                        }),
                ),
            )
            .on_close(move |_, _, cx| {
                if let Some(cancelled) = &close.read(cx).pending {
                    cancelled.store(true, Ordering::Release);
                }
            })
    });
    if first_account {
        sign_in(profile, None, false, &login_state, window, cx);
    }
}

fn reload(id: &str, state: &Entity<Picker>, cx: &mut App) {
    let Some(profile) = find_profile(id, cx) else {
        return;
    };
    let session_store = sessions(cx);
    let id = id.to_owned();
    let worker = cx.background_spawn(async move {
        let cancelled = AtomicBool::new(false);
        profile
            .ai
            .chatgpt_registrations
            .into_iter()
            .enumerate()
            .map(|(index, registration)| {
                let account = session_store.lock(&id, &registration, &cancelled)?.read()?;
                Ok(match account {
                    Some(account) => AccountRow {
                        id: registration,
                        name: format!("{} · {}", account.email, index + 1).into(),
                        connected: account.signed_in(),
                        allowed: account.permits_inference(),
                    },
                    None => AccountRow {
                        id: registration,
                        name: format!("Account {}", index + 1).into(),
                        connected: false,
                        allowed: false,
                    },
                })
            })
            .collect::<Result<Vec<_>, AiError>>()
    });
    let state = state.clone();
    cx.spawn(async move |cx| {
        let result = worker.await;
        state.update(cx, |state, cx| {
            match result {
                Ok(accounts) => state.accounts = Some(accounts),
                Err(error) => {
                    state.accounts = Some(Vec::new());
                    state.message = Some(error.to_string().into());
                }
            }
            cx.notify();
        });
    })
    .detach();
}

fn begin(profile: &str, state: &Entity<Picker>, cx: &mut App) -> Option<Arc<AtomicBool>> {
    if find_profile(profile, cx).is_none() || busy(profile, cx) {
        return None;
    }
    ai_requests::invalidate(profile, cx);
    let cancelled = Arc::new(AtomicBool::new(false));
    cx.global_mut::<AppServices>()
        .chatgpt_work
        .active
        .insert(profile.to_owned(), cancelled.clone());
    state.update(cx, |state, cx| {
        state.pending = Some(cancelled.clone());
        state.message = None;
        cx.notify();
    });
    Some(cancelled)
}

fn finish(profile: &str, state: &Entity<Picker>, message: Option<SharedString>, cx: &mut App) {
    cx.global_mut::<AppServices>()
        .chatgpt_work
        .active
        .remove(profile);
    state.update(cx, |state, cx| {
        state.pending = None;
        state.message = message;
        cx.notify();
    });
    reload(profile, state, cx);
}

fn host_id(cx: &mut App) -> Result<String, AiError> {
    let services = AppServices::global(cx);
    if let Some(id) = &services.settings.chatgpt_host_id {
        return Ok(id.clone());
    }
    let mut settings = services.settings.clone();
    let id = format!("urn:uuid:{}", uuid::Uuid::new_v4());
    settings.chatgpt_host_id = Some(id.clone());
    services
        .config
        .stage_settings(&settings)
        .and_then(|()| services.config.flush())
        .map_err(|_| ErrorCategory::Rejected)?;
    cx.global_mut::<AppServices>().settings = settings;
    Ok(id)
}

fn sign_in(
    id: &str,
    existing: Option<String>,
    reconsent: bool,
    state: &Entity<Picker>,
    window: &mut Window,
    cx: &mut App,
) {
    let Some(cancelled) = begin(id, state, cx) else {
        return;
    };
    let host = match host_id(cx) {
        Ok(host) => host,
        Err(_) => {
            finish(
                id,
                state,
                Some("Ryft could not save its ChatGPT host ID.".into()),
                cx,
            );
            sign_in_finished(Outcome::Failed, cx);
            return;
        }
    };
    let store = sessions(cx);
    let new_registration = existing.is_none();
    let registration = existing.unwrap_or_else(|| uuid::Uuid::new_v4().to_string());
    let client = AppServices::global(cx).chatgpt_client.clone();
    let profile_id = id.to_owned();
    let state = state.clone();
    let handle = window.window_handle();
    let prepared = cx.background_spawn({
        let profile = profile_id.clone();
        let registration = registration.clone();
        let cancelled = cancelled.clone();
        let store = store.clone();
        async move {
            let previous = if new_registration {
                None
            } else {
                Some(
                    store
                        .lock(&profile, &registration, &cancelled)?
                        .read()?
                        .ok_or(ErrorCategory::Authentication)?,
                )
            };
            SignIn::start(&host, previous, reconsent)
        }
    });
    cx.spawn(async move |cx| {
        let login = match prepared.await {
            Ok(login) if !cancelled.load(Ordering::Acquire) => login,
            result => {
                cx.update(|cx| {
                    let outcome = if cancelled.load(Ordering::Acquire)
                        || result
                            .as_ref()
                            .is_err_and(|error| error.category == ErrorCategory::Cancelled)
                    {
                        Outcome::Cancelled
                    } else {
                        Outcome::Failed
                    };
                    finish(
                        &profile_id,
                        &state,
                        result.err().map(|error| error.to_string().into()),
                        cx,
                    );
                    sign_in_finished(outcome, cx);
                });
                return;
            }
        };
        cx.update(|cx| cx.open_url(login.authorization_url()));
        let task = cx.update(|cx| {
            cx.background_spawn({
                let profile = profile_id.clone();
                let registration = registration.clone();
                let cancelled = cancelled.clone();
                let client = client.clone();
                async move {
                    let account = login.finish(&client, &cancelled)?;
                    let session = store.lock(&profile, &registration, &cancelled)?;
                    if cancelled.load(Ordering::Acquire) {
                        return Err(ErrorCategory::Cancelled.into());
                    }
                    session.write(&account)?;
                    let catalog = if account.permits_inference() {
                        Some(chatgpt::models(&client, &account, &cancelled))
                    } else {
                        None
                    };
                    Ok::<_, AiError>(catalog)
                }
            })
        });
        let result = task.await;
        let mut catalog = None;
        cx.update(|cx| {
            sign_in_finished(
                match &result {
                    Ok(_) => Outcome::Succeeded,
                    Err(error)
                        if error.category == ErrorCategory::Cancelled
                            || cancelled.load(Ordering::Acquire) =>
                    {
                        Outcome::Cancelled
                    }
                    Err(_) => Outcome::Failed,
                },
                cx,
            );
            let message = match result {
                Ok(models) if find_profile(&profile_id, cx).is_some() => {
                    update_profile(&profile_id, cx, |profile| {
                        if new_registration {
                            profile.ai.chatgpt_registrations.push(registration.clone());
                        }
                        if models.is_none()
                            && profile.ai.active_chatgpt_registration.as_deref()
                                == Some(&registration)
                        {
                            profile.ai.enabled = false;
                            profile.ai.chatgpt_model = None;
                        }
                    });
                    match models {
                        Some(Ok(models)) if !cancelled.load(Ordering::Acquire) => {
                            catalog = Some(models);
                            None
                        }
                        Some(Ok(_)) => None,
                        Some(Err(error)) => Some(error.to_string().into()),
                        None => Some("ChatGPT is connected but plan usage is not enabled.".into()),
                    }
                }
                Ok(_) => {
                    // The profile can disappear after the worker saves its
                    // new account but before the UI records its registration.
                    let store = sessions(cx);
                    let profile = profile_id.clone();
                    let orphan = registration.clone();
                    cx.background_spawn(async move {
                        store
                            .lock(&profile, &orphan, &AtomicBool::new(false))
                            .and_then(|session| session.disconnect(true))
                            .log_err();
                    })
                    .detach();
                    None
                }
                Err(error) => Some(error.to_string().into()),
            };
            finish(&profile_id, &state, message, cx);
        });
        if let Some(models) = catalog {
            handle
                .update(cx, |_, window, cx| {
                    install_catalog(&profile_id, &registration, models, window, cx)
                })
                .log_err();
        }
    })
    .detach();
}

fn sign_in_finished(outcome: Outcome, cx: &mut App) {
    telemetry::record(cx, Event::ChatgptSignIn { outcome });
}

fn choose_account(
    profile: &str,
    registration: &str,
    state: &Entity<Picker>,
    window: &mut Window,
    cx: &mut App,
) {
    let Some(cancelled) = begin(profile, state, cx) else {
        return;
    };
    let store = sessions(cx);
    let client = AppServices::global(cx).chatgpt_client.clone();
    let profile = profile.to_owned();
    let registration = registration.to_owned();
    let state = state.clone();
    let handle = window.window_handle();
    let task = cx.background_spawn({
        let profile = profile.clone();
        let registration = registration.clone();
        let cancelled = cancelled.clone();
        async move {
            let account = store
                .lock(&profile, &registration, &cancelled)?
                .current(&cancelled)?;
            chatgpt::models(&client, &account, &cancelled)
        }
    });
    cx.spawn(async move |cx| {
        let result = task.await;
        cx.update(|cx| {
            finish(
                &profile,
                &state,
                result.as_ref().err().map(|error| error.to_string().into()),
                cx,
            )
        });
        if let Ok(models) = result
            && !cancelled.load(Ordering::Acquire)
        {
            handle
                .update(cx, |_, window, cx| {
                    install_catalog(&profile, &registration, models, window, cx)
                })
                .log_err();
        }
    })
    .detach();
}

fn install_catalog(
    id: &str,
    registration: &str,
    models: Vec<Model>,
    window: &mut Window,
    cx: &mut App,
) {
    let Some(profile) = find_profile(id, cx) else {
        return;
    };
    let selected = if profile.ai.active_chatgpt_registration.as_deref() == Some(registration) {
        profile
            .ai
            .chatgpt_model
            .filter(|id| models.iter().any(|model| model.id == *id))
    } else {
        None
    };
    let selected = selected.or_else(|| models.first().map(|model| model.id.clone()));
    select_model(id, registration, selected, cx);
    if models.is_empty() {
        window.push_notification(
            Notification::warning("This ChatGPT account has no available models."),
            cx,
        );
        return;
    }
    let id = id.to_owned();
    let registration = registration.to_owned();
    cx.global_mut::<AppServices>()
        .chatgpt_work
        .models
        .insert(registration.clone(), models.clone());
    if !AppServices::global(cx).state.chatgpt_plan_notice_seen {
        AppServices::update_state(cx, |state| state.chatgpt_plan_notice_seen = true);
        window.push_notification(Notification::success("You’re using your ChatGPT plan."), cx);
    }
    window.close_dialog(cx);
    window.open_dialog(cx, move |dialog, _, _cx| {
        dialog.title("Choose ChatGPT Model").w(px(440.)).child(
            v_flex()
                .gap_2()
                .id("ai-chatgpt-models")
                .max_h(px(330.))
                .overflow_y_scroll()
                .children(models.iter().map(|model| {
                    let id = id.clone();
                    let registration = registration.clone();
                    let model_id = model.id.clone();
                    Button::new(keyed_id("chatgpt-model", model.id.clone()))
                        .outline()
                        .label(model.display_name.clone())
                        .on_click(move |_, window, cx| {
                            select_model(&id, &registration, Some(model_id.clone()), cx);
                            window.close_dialog(cx);
                        })
                })),
        )
    });
}

fn select_model(profile: &str, registration: &str, model: Option<String>, cx: &mut App) {
    ai_requests::invalidate(profile, cx);
    update_profile(profile, cx, |profile| {
        profile.ai.enabled &= model.is_some();
        profile.ai.active_chatgpt_registration = Some(registration.into());
        profile.ai.chatgpt_model = model;
    });
}

fn disconnect(profile: &str, registration: &str, state: &Entity<Picker>, cx: &mut App) {
    if begin(profile, state, cx).is_none() {
        return;
    }
    let store = sessions(cx);
    let profile = profile.to_owned();
    let registration = registration.to_owned();
    let task = cx.background_spawn({
        let profile = profile.clone();
        let registration = registration.clone();
        async move {
            store
                .lock(&profile, &registration, &AtomicBool::new(false))?
                .disconnect(false)
        }
    });
    let state = state.clone();
    cx.spawn(async move |cx| {
        let result = task.await;
        cx.update(|cx| {
            update_profile(&profile, cx, |profile| {
                if profile.ai.active_chatgpt_registration.as_deref() == Some(&registration) {
                    profile.ai.active_chatgpt_registration = None;
                    profile.ai.chatgpt_model = None;
                    profile.ai.enabled = false;
                }
            });
            if result.is_ok() {
                telemetry::record(cx, Event::ChatgptSignedOut {});
            }
            let message = match result {
                Ok(true) => None,
                Ok(false) => Some("Signed out locally. Remote revocation could not be confirmed. Disconnect the app in ChatGPT settings.".into()),
                Err(error) => Some(format!("Could not clear the saved session: {error}").into()),
            };
            finish(&profile, &state, message, cx);
        });
    }).detach();
}

pub(crate) fn remove_profile(profile: &Profile, window: &mut Window, cx: &mut App) {
    ai_requests::invalidate(&profile.id, cx);
    if let Some(running) = cx
        .global_mut::<AppServices>()
        .chatgpt_work
        .active
        .remove(&profile.id)
    {
        running.store(true, Ordering::Release);
    }
    if profile.ai.chatgpt_registrations.is_empty() {
        return;
    }
    let store = sessions(cx);
    let id = profile.id.clone();
    let registrations = profile.ai.chatgpt_registrations.clone();
    let handle = window.window_handle();
    let task = cx.background_spawn(async move {
        let cancelled = AtomicBool::new(false);
        let mut warning = None;
        for registration in registrations {
            match store
                .lock(&id, &registration, &cancelled)
                .and_then(|session| session.disconnect(true))
            {
                Ok(true) => {}
                Ok(false) if warning.is_none() => {
                    warning = Some("Remote ChatGPT revocation was not confirmed.")
                }
                Ok(false) => {}
                Err(_) => {
                    warning = Some(
                        "Some ChatGPT credentials could not be removed from the system keychain.",
                    )
                }
            }
        }
        warning
    });
    cx.spawn(async move |cx| {
        if let Some(warning) = task.await {
            handle
                .update(cx, |_, window, cx| {
                    window.push_notification(Notification::warning(warning), cx)
                })
                .log_err();
        }
    })
    .detach();
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use gpui_kit::{
        TestAppContext, WindowOptions,
        test::{TestAppContextExt as _, TestWindowExt as _},
    };
    use ryft_github::test_support::{MockServer, reply};
    use serde_json::json;

    use super::*;
    use crate::{
        settings_window::{SettingsPage, SettingsView, ui_tests::click_scrolled_into_view},
        workspace::tests::init_test_app,
    };

    #[gpui_kit::test]
    async fn chatgpt_catalog_opens_model_picker_for_connected_account(cx: &mut TestAppContext) {
        cx.executor().allow_parking();
        let config_dir = tempfile::tempdir().unwrap();
        let registration = uuid::Uuid::new_v4().to_string();
        let metadata = "instructions\n".repeat(22_000);
        let catalog = json!({"models": [
            {"slug": "first", "display_name": "First", "visibility": "list", "base_instructions": metadata},
            {"slug": "hidden", "display_name": "Hidden", "visibility": "hidden", "base_instructions": metadata},
            {"slug": "second", "display_name": "Second", "visibility": "list"}
        ]})
        .to_string();
        let server = MockServer::start(move |request, _| {
            if request.method == "GET" && request.path == "/v1/models" {
                reply(200, &catalog)
            } else {
                reply(404, "")
            }
        })
        .unwrap();
        let handle = cx.update(|cx| {
            init_test_app(config_dir.path(), cx);
            let address = server
                .base()
                .strip_prefix("http://")
                .unwrap()
                .parse()
                .unwrap();
            cx.global_mut::<AppServices>().chatgpt_client = ryft_ai::Client::for_loopback(address);
            let profile = AppServices::global(cx).active_profile().id.clone();
            sessions(cx)
                .lock(&profile, &registration, &AtomicBool::new(false))
                .unwrap()
                .write(&chatgpt::Account::for_test())
                .unwrap();
            update_profile(&profile, cx, |profile| {
                profile.ai.chatgpt_registrations.push(registration.clone());
            });
            gpui_kit::open_window(WindowOptions::default(), cx, |window, cx| {
                cx.new(|cx| SettingsView::new(SettingsPage::Profiles, window, cx))
            })
            .unwrap()
            .0
        });
        click_scrolled_into_view(cx, handle, "ai-chatgpt-manage").await;
        click_scrolled_into_view(cx, handle, keyed_id("ai-chatgpt-select", registration)).await;
        cx.wait_for(handle, Duration::from_secs(5), |window, _| {
            window
                .try_find(keyed_id("chatgpt-model", "second"))
                .is_some()
        })
        .await;
        cx.update_window(handle, |_, window, cx| {
            assert!(
                window
                    .try_find(keyed_id("chatgpt-model", "first"))
                    .is_some()
            );
            assert!(
                window
                    .try_find(keyed_id("chatgpt-model", "hidden"))
                    .is_none()
            );
            window.click(keyed_id("chatgpt-model", "second"), cx);
        })
        .unwrap();
        cx.update(|cx| {
            let ai = &AppServices::global(cx).active_profile().ai;
            assert_eq!(ai.chatgpt_model.as_deref(), Some("second"));
            assert!(!ai.enabled);
        });
        let requests = server.requests();
        assert_eq!(requests.len(), 1);
        assert_eq!(requests[0].headers["authorization"], "Bearer test-token");
    }
}
