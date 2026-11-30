use std::path::PathBuf;

use gpui_kit::component::{
    ActiveTheme as _, Sizable as _, StyledExt as _, TitleBar, button::Button, h_flex, v_flex,
};
use gpui_kit::{
    AnyWindowHandle, App, AppContext as _, Context, Global, IntoElement, ParentElement as _,
    Render, Styled as _, Subscription, WeakEntity, Window, WindowBounds, WindowOptions, div, px,
    size,
};

use crate::{brand, workspace::AppServices};

const LICENSE_URL: &str = "https://www.gnu.org/licenses/agpl-3.0.html";
const GPUI_KIT_URL: &str = "https://github.com/longbridge/gpui-kit";
/// The source of this version, as the AGPL asks binaries to point to.
const SOURCE_URL: &str = concat!(
    "https://github.com/sympact06/Ryft/tree/v",
    env!("CARGO_PKG_VERSION")
);
/// For copies without the bundled notices, such as `cargo run` builds.
const NOTICES_URL: &str = "https://github.com/sympact06/Ryft/blob/master/THIRD_PARTY_LICENSES.txt";
const COPYRIGHT: &str = "© 2026 Olivier Flentge · AGPL-3.0-or-later";

#[derive(Default)]
struct AboutWindow(Option<(AnyWindowHandle, WeakEntity<AboutView>)>);

impl Global for AboutWindow {}

/// Opens the About window, or brings the open one forward.
pub fn open_about(cx: &mut App) {
    if let Some((handle, _)) = cx
        .try_global::<AboutWindow>()
        .and_then(|about| about.0.clone())
        && handle
            .update(cx, |_, window, _| window.activate_window())
            .is_ok()
    {
        return;
    }
    crate::telemetry::view_opened(ryft_telemetry::event::View::About, cx);
    let options = WindowOptions {
        window_bounds: Some(WindowBounds::centered(size(px(360.), px(460.)), cx)),
        is_resizable: false,
        is_minimizable: false,
        app_id: Some("dev.ryft.Ryft".into()),
        ..TitleBar::window_options()
    };
    match gpui_kit::open_window(options, cx, |window, cx| {
        cx.new(|cx| AboutView::new(window, cx))
    }) {
        Ok((handle, view)) => cx.set_global(AboutWindow(Some((handle, view.downgrade())))),
        Err(error) => tracing::error!("couldn't open the About window: {error}"),
    }
}

pub struct AboutView {
    _subscriptions: Vec<Subscription>,
}

impl AboutView {
    pub fn new(window: &mut Window, cx: &mut Context<Self>) -> Self {
        window.set_window_title("About Ryft");
        Self {
            _subscriptions: vec![
                cx.on_release(|_, cx| cx.set_global(AboutWindow::default())),
                cx.observe_global::<AppServices>(|_, cx| cx.notify()),
            ],
        }
    }
}

impl Render for AboutView {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let git: String = AppServices::global(cx).git.as_ref().map_or_else(
            || "Git not found".to_string(),
            |git| format!("Using git {}", git.version()),
        );
        let muted = cx.theme().muted_foreground;
        v_flex()
            .size_full()
            .bg(cx.theme().background)
            .text_color(cx.theme().foreground)
            .child(TitleBar::new().child(div()))
            .child(
                v_flex()
                    .flex_1()
                    .items_center()
                    .justify_center()
                    .gap_3()
                    .p_8()
                    .child(brand::animated_mark("about-mark", px(88.)))
                    .child(div().text_2xl().font_semibold().child("Ryft"))
                    .child(
                        div()
                            .text_sm()
                            .text_color(muted)
                            .child(concat!("Version ", env!("CARGO_PKG_VERSION"))),
                    )
                    .child(div().text_xs().text_color(muted).child(git))
                    .child(
                        div()
                            .text_sm()
                            .text_center()
                            .child("A native Git client built with Rust and GPUI."),
                    )
                    .child(
                        h_flex()
                            .flex_wrap()
                            .justify_center()
                            .gap_2()
                            .pt_2()
                            .child(
                                Button::new("about-source")
                                    .outline()
                                    .small()
                                    .label("Source Code")
                                    .on_click(|_, _, cx| cx.open_url(SOURCE_URL)),
                            )
                            .child(
                                Button::new("about-license")
                                    .outline()
                                    .small()
                                    .label("License")
                                    .on_click(|_, _, cx| cx.open_url(LICENSE_URL)),
                            )
                            .child(
                                Button::new("about-third-party")
                                    .outline()
                                    .small()
                                    .label("Third-Party Licenses")
                                    .on_click(|_, _, cx| match bundled_notices() {
                                        Some(path) => cx.open_with_system(&path),
                                        None => cx.open_url(NOTICES_URL),
                                    }),
                            )
                            .child(
                                Button::new("about-gpui")
                                    .outline()
                                    .small()
                                    .label("Built with gpui-kit")
                                    .on_click(|_, _, cx| cx.open_url(GPUI_KIT_URL)),
                            ),
                    )
                    .child(div().text_xs().text_color(muted).child(COPYRIGHT)),
            )
    }
}

/// The notices that ship with this copy: in the app bundle's Resources on
/// macOS, beside the executable on Windows and Linux.
fn bundled_notices() -> Option<PathBuf> {
    let executable = std::env::current_exe().ok()?;
    let directory = executable.parent()?;
    [
        directory.join("../Resources/THIRD_PARTY_LICENSES.txt"),
        directory.join("THIRD_PARTY_LICENSES.txt"),
    ]
    .into_iter()
    .find(|path| path.is_file())
}
