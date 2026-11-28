//! What's New: the notes of each release in CHANGELOG.md, which
//! script/changelog.sh writes from the commit history. It opens once after
//! an update with the releases the user hasn't seen, and from the Ryft menu
//! with all of them.

use gpui_kit::component::{
    ActiveTheme as _, Sizable as _, StyledExt as _, Theme, TitleBar,
    button::{Button, ButtonVariants as _},
    h_flex,
    label::Label,
    v_flex,
};
use gpui_kit::{
    AnyWindowHandle, App, AppContext as _, Context, Global, Hsla, InteractiveElement as _,
    IntoElement, ParentElement as _, Render, SharedString, StatefulInteractiveElement as _,
    Styled as _, Subscription, Window, WindowBounds, WindowOptions, div,
    prelude::FluentBuilder as _, px, size,
};
use semver::Version;

use crate::{brand, workspace::AppServices};

const CHANGELOG: &str = include_str!("../../../CHANGELOG.md");
const VERSION: &str = env!("CARGO_PKG_VERSION");

/// One release's notes.
#[derive(Clone, Debug, PartialEq)]
pub struct Release {
    pub version: Version,
    pub date: Option<String>,
    pub sections: Vec<Section>,
}

/// A kind of change in a release, such as New or Fixed, with its items.
#[derive(Clone, Debug, PartialEq)]
pub struct Section {
    pub title: String,
    pub items: Vec<String>,
}

/// Reads the released versions of a changelog in script/changelog.sh's
/// format, in file order: `## <version> - <date>` headings, `### <kind>`
/// sections and `- ` items. Headings that aren't versions, such as
/// Unreleased, are skipped with their notes.
pub fn parse(changelog: &str) -> Vec<Release> {
    let mut releases = Vec::new();
    let mut in_release = false;
    for line in changelog.lines() {
        if let Some(heading) = line.strip_prefix("## ") {
            let (version, date) = match heading.split_once(" - ") {
                Some((version, date)) => (version, Some(date.trim().to_string())),
                None => (heading, None),
            };
            in_release = match Version::parse(version.trim()) {
                Ok(version) => {
                    releases.push(Release {
                        version,
                        date,
                        sections: Vec::new(),
                    });
                    true
                }
                Err(_) => false,
            };
        } else if !in_release {
            continue;
        } else if let Some(title) = line.strip_prefix("### ") {
            if let Some(release) = releases.last_mut() {
                release.sections.push(Section {
                    title: title.trim().to_string(),
                    items: Vec::new(),
                });
            }
        } else if let Some(item) = line.strip_prefix("- ")
            && let Some(section) = releases
                .last_mut()
                .and_then(|release| release.sections.last_mut())
        {
            section.items.push(item.trim().to_string());
        }
    }
    releases
}

/// How many releases, from the newest, came after `seen`: those the user
/// hasn't seen. Without a seen version, only `current`'s own notes count.
fn unseen(releases: &[Release], current: &Version, seen: Option<&Version>) -> usize {
    releases
        .iter()
        .take_while(|release| match seen {
            Some(seen) => release.version > *seen,
            None => release.version == *current,
        })
        .count()
}

/// The releases up to the running version, newest first.
fn releases(current: &Version) -> Vec<Release> {
    parse(CHANGELOG)
        .into_iter()
        .filter(|release| release.version <= *current)
        .collect()
}

fn current_version() -> Version {
    Version::parse(VERSION).expect("the Cargo version is a semantic version")
}

/// At launch: opens What's New when this version's differs from the last
/// one the user saw. A fresh install has nothing new to show, and a locked
/// app shows it at a later launch.
pub fn show_after_update(cx: &mut App) {
    let state = &AppServices::global(cx).state;
    if state.last_seen_version.as_deref() == Some(VERSION) {
        return;
    }
    let fresh_install = !state.onboarding_completed;
    let seen = state
        .last_seen_version
        .as_deref()
        .and_then(|version| Version::parse(version).ok());
    if !fresh_install && crate::account::is_locked(cx) {
        return;
    }
    AppServices::update_state(cx, |state| {
        state.last_seen_version = Some(VERSION.to_string())
    });
    if fresh_install {
        return;
    }
    let current = current_version();
    let shown = unseen(&releases(&current), &current, seen.as_ref());
    if shown > 0 {
        open(shown, cx);
    }
}

/// Opens What's New with every release, or brings the open window forward.
pub fn open_whats_new(cx: &mut App) {
    open(usize::MAX, cx);
}

#[derive(Default)]
struct WhatsNewWindow(Option<AnyWindowHandle>);

impl Global for WhatsNewWindow {}

fn open(shown: usize, cx: &mut App) {
    if let Some(handle) = cx.try_global::<WhatsNewWindow>().and_then(|open| open.0)
        && handle
            .update(cx, |_, window, _| window.activate_window())
            .is_ok()
    {
        return;
    }
    crate::telemetry::view_opened(ryft_telemetry::event::View::WhatsNew, cx);
    let options = WindowOptions {
        window_bounds: Some(WindowBounds::centered(size(px(520.), px(600.)), cx)),
        window_min_size: Some(size(px(400.), px(320.))),
        is_minimizable: false,
        app_id: Some("dev.ryft.Ryft".into()),
        ..TitleBar::window_options()
    };
    match gpui_kit::open_window(options, cx, |window, cx| {
        cx.new(|cx| WhatsNewView::new(shown, window, cx))
    }) {
        Ok((handle, _)) => cx.set_global(WhatsNewWindow(Some(handle))),
        Err(error) => tracing::error!("couldn't open What's New: {error}"),
    }
}

pub struct WhatsNewView {
    /// Newest first.
    releases: Vec<Release>,
    /// How many releases show, from the newest; the rest wait behind
    /// Earlier Releases.
    shown: usize,
    _subscriptions: Vec<Subscription>,
}

impl WhatsNewView {
    /// Shows the `shown` newest releases up to the running version, with
    /// the rest behind Earlier Releases.
    pub fn new(shown: usize, window: &mut Window, cx: &mut Context<Self>) -> Self {
        window.set_window_title("What's New in Ryft");
        let releases = releases(&current_version());
        Self {
            shown: shown.min(releases.len()),
            releases,
            _subscriptions: vec![
                cx.on_release(|_, cx| cx.set_global(WhatsNewWindow::default())),
                cx.observe_global::<AppServices>(|_, cx| cx.notify()),
            ],
        }
    }
}

impl Render for WhatsNewView {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme();
        let earlier = self.releases.len() - self.shown;
        v_flex()
            .size_full()
            .bg(theme.background)
            .text_color(theme.foreground)
            .child(TitleBar::new().child(div()))
            .child(
                v_flex()
                    .id("whats-new-content")
                    .flex_1()
                    .min_h_0()
                    .overflow_y_scroll()
                    .px_8()
                    .py_6()
                    .gap_6()
                    .child(
                        h_flex()
                            .gap_3()
                            .child(brand::animated_mark("whats-new-mark", px(40.)))
                            .child(
                                v_flex()
                                    .child(
                                        Label::new("What's New in Ryft").text_xl().font_semibold(),
                                    )
                                    .child(
                                        Label::new(format!("Version {VERSION}"))
                                            .text_sm()
                                            .text_color(theme.muted_foreground),
                                    ),
                            ),
                    )
                    .children(
                        self.releases[..self.shown]
                            .iter()
                            .map(|release| render_release(release, theme)),
                    )
                    .when(earlier > 0, |this| {
                        this.child(
                            h_flex().child(
                                Button::new("whats-new-earlier")
                                    .ghost()
                                    .small()
                                    .label("Earlier Releases")
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.shown = this.releases.len();
                                        cx.notify();
                                    })),
                            ),
                        )
                    }),
            )
            .child(
                h_flex()
                    .justify_end()
                    .px_4()
                    .py_3()
                    .border_t_1()
                    .border_color(theme.border)
                    .child(
                        Button::new("whats-new-close")
                            .primary()
                            .small()
                            .label("Continue")
                            .on_click(|_, window, _| window.remove_window()),
                    ),
            )
    }
}

fn render_release(release: &Release, theme: &Theme) -> impl IntoElement {
    let muted = theme.muted_foreground;
    v_flex()
        .gap_3()
        .child(
            h_flex()
                .gap_2()
                .items_end()
                .child(
                    Label::new(format!("Ryft {}", release.version))
                        .text_lg()
                        .font_semibold(),
                )
                .children(
                    release
                        .date
                        .clone()
                        .map(|date| Label::new(date).text_sm().text_color(muted)),
                ),
        )
        .when(release.sections.is_empty(), |this| {
            this.child(
                Label::new("No user-facing changes.")
                    .text_sm()
                    .text_color(muted),
            )
        })
        .children(release.sections.iter().map(|section| {
            v_flex()
                .gap_1()
                .child(
                    Label::new(section.title.clone())
                        .text_xs()
                        .font_semibold()
                        .text_color(section_color(&section.title, theme)),
                )
                .children(section.items.iter().map(|item| {
                    h_flex()
                        .gap_2()
                        .items_start()
                        .text_sm()
                        .child(div().text_color(muted).child("•"))
                        .child(
                            div()
                                .flex_1()
                                .min_w_0()
                                .child(SharedString::from(item.clone())),
                        )
                }))
        }))
}

fn section_color(title: &str, theme: &Theme) -> Hsla {
    match title {
        "New" => theme.success,
        "Changed" => theme.info,
        "Fixed" => theme.warning,
        "Removed" => theme.danger,
        _ => theme.muted_foreground,
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use gpui_kit::{
        TestAppContext,
        test::{TestAppContextExt as _, TestWindowExt as _},
    };

    use super::*;
    use crate::workspace::tests::init_test_app;

    const SAMPLE: &str = "# Changelog\n\nIntro.\n\n## Unreleased\n\n### New\n\n- Not out yet\n\n\
        ## 0.2.0 - 2026-12-01\n\n### New\n\n- Sign commits\n- Keep tabs\n\n### Removed\n\n- Drop the + button\n\n\
        ## 0.1.1 - 2026-11-17\n\nNo user-facing changes.\n\n\
        ## 0.1.0 - 2026-11-10\n\n### Fixed\n\n- Renew tokens\n";

    fn version(version: &str) -> Version {
        Version::parse(version).unwrap()
    }

    #[test]
    fn changelogs_read_as_releases_with_sections() {
        let releases = parse(SAMPLE);
        assert_eq!(
            releases,
            vec![
                Release {
                    version: version("0.2.0"),
                    date: Some("2026-12-01".into()),
                    sections: vec![
                        Section {
                            title: "New".into(),
                            items: vec!["Sign commits".into(), "Keep tabs".into()],
                        },
                        Section {
                            title: "Removed".into(),
                            items: vec!["Drop the + button".into()],
                        },
                    ],
                },
                Release {
                    version: version("0.1.1"),
                    date: Some("2026-11-17".into()),
                    sections: Vec::new(),
                },
                Release {
                    version: version("0.1.0"),
                    date: Some("2026-11-10".into()),
                    sections: vec![Section {
                        title: "Fixed".into(),
                        items: vec!["Renew tokens".into()],
                    }],
                },
            ]
        );
    }

    #[test]
    fn unseen_releases_are_those_after_the_last_seen_version() {
        let releases = parse(SAMPLE);
        let current = version("0.2.0");
        assert_eq!(unseen(&releases, &current, Some(&version("0.1.0"))), 2);
        assert_eq!(unseen(&releases, &current, Some(&version("0.1.1"))), 1);
        // Back from a newer version, nothing is new.
        assert_eq!(unseen(&releases, &current, Some(&version("0.3.0"))), 0);
        // From a version that didn't record what it saw: this one's notes.
        assert_eq!(unseen(&releases, &current, None), 1);
        assert_eq!(unseen(&releases, &version("0.2.1"), None), 0);
    }

    /// Fails when the Cargo version is bumped without running
    /// script/changelog.sh, so a release always has notes to show.
    #[test]
    fn this_version_has_release_notes() {
        let current = current_version();
        assert_eq!(
            releases(&current).first().map(|release| &release.version),
            Some(&current),
            "CHANGELOG.md has no notes for {VERSION}; run script/changelog.sh"
        );
    }

    fn window_count(cx: &mut TestAppContext) -> usize {
        cx.update(|cx| cx.windows().len())
    }

    #[gpui_kit::test]
    async fn whats_new_opens_once_after_an_update(cx: &mut TestAppContext) {
        let config_dir = tempfile::tempdir().unwrap();
        cx.update(|cx| {
            init_test_app(config_dir.path(), cx);
            AppServices::update_state(cx, |state| state.last_seen_version = Some("0.0.1".into()));
        });

        cx.update(show_after_update);
        assert_eq!(window_count(cx), 1);
        let handle = cx.update(|cx| cx.windows()[0]);
        let heading = format!("Ryft {VERSION}");
        cx.wait_for(handle, Duration::from_secs(10), move |window, _| {
            gpui_kit::base::test_support::texts(window)
                .iter()
                .any(|snapshot| snapshot.text() == heading)
        })
        .await;
        cx.update(|cx| {
            assert_eq!(
                AppServices::global(cx).state.last_seen_version.as_deref(),
                Some(VERSION)
            )
        });

        cx.update_window(handle, |_, window, cx| window.click("whats-new-close", cx))
            .unwrap();
        cx.run_until_parked();
        assert_eq!(window_count(cx), 0);
        cx.update(show_after_update);
        assert_eq!(window_count(cx), 0);
    }

    #[gpui_kit::test]
    async fn a_fresh_install_skips_whats_new(cx: &mut TestAppContext) {
        let config_dir = tempfile::tempdir().unwrap();
        cx.update(|cx| {
            init_test_app(config_dir.path(), cx);
            AppServices::update_state(cx, |state| state.onboarding_completed = false);
        });

        cx.update(show_after_update);
        assert_eq!(window_count(cx), 0);
        cx.update(|cx| {
            assert_eq!(
                AppServices::global(cx).state.last_seen_version.as_deref(),
                Some(VERSION)
            )
        });
    }
}
