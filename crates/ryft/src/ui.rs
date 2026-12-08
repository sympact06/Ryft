//! Building blocks shared by onboarding, Settings, the welcome screen and
//! About.

use std::rc::Rc;

use gpui_kit::assets::IconName;
use gpui_kit::component::{
    ActiveTheme as _, Icon, Selectable as _, Sizable as _, StyledExt as _,
    button::{Button, ButtonGroup, ButtonVariants as _},
    empty::{Empty, EmptyDescription, EmptyHeader, EmptyMedia, EmptyMediaVariant, EmptyTitle},
    group_box::{GroupBox, GroupBoxVariants as _},
    h_flex,
    kbd::Kbd,
    separator::Separator,
    v_flex,
};
use gpui_kit::{
    AnyElement, App, ClickEvent, Div, ElementId, InteractiveElement as _, IntoElement,
    ParentElement as _, Pixels, SharedString, StatefulInteractiveElement as _, Styled as _,
    TestSupportExt as _, Window, div, prelude::FluentBuilder as _, px, relative, rgb,
};
use ryft_config::{Appearance, HashAlgorithm, PullMode};

use crate::{keyed_id, theme, theme::lane_color, workspace::AppServices};

/// A rounded square in a lane color holding a white icon, like the tiles in
/// macOS System Settings.
pub fn icon_tile(icon: IconName, color: u8, size: Pixels, cx: &App) -> Div {
    div()
        .flex_none()
        .size(size)
        .rounded(size * 0.28)
        .bg(lane_color(color))
        .flex()
        .items_center()
        .justify_center()
        .child(
            Icon::new(icon)
                .with_size(size * 0.55)
                .text_color(cx.theme().primary_foreground),
        )
}

pub fn setting_row(
    title: impl Into<SharedString>,
    description: Option<SharedString>,
    control: impl IntoElement,
    cx: &App,
) -> AnyElement {
    h_flex()
        .w_full()
        .justify_between()
        .gap_4()
        .py_2()
        .child(
            v_flex()
                .flex_1()
                .min_w_0()
                .gap_0p5()
                .child(div().text_sm().child(title.into()))
                .when_some(description, |this, description| {
                    this.child(
                        div()
                            .text_xs()
                            .text_color(cx.theme().muted_foreground)
                            .child(description),
                    )
                }),
        )
        .child(div().flex_none().child(control))
        .into_any_element()
}

/// A filled group of rows separated by hairlines.
pub fn card(
    id: impl Into<ElementId>,
    title: Option<&'static str>,
    rows: Vec<AnyElement>,
) -> GroupBox {
    let mut content = v_flex();
    for (index, row) in rows.into_iter().enumerate() {
        if index > 0 {
            content = content.child(Separator::horizontal());
        }
        content = content.child(row);
    }
    GroupBox::new()
        .id(id)
        .fill()
        .when_some(title, |this, title| {
            this.title(div().text_sm().font_medium().child(title))
        })
        .child(content)
}

/// A segmented control; each option is `(value, key, label)` and its button
/// id is `keyed_id(id, key)`.
pub fn segmented<T: Copy + PartialEq + 'static>(
    id: &'static str,
    options: &[(T, &'static str, &'static str)],
    selected: T,
    on_select: impl Fn(T, &mut Window, &mut App) + 'static,
) -> ButtonGroup {
    let values: Vec<T> = options.iter().map(|(value, _, _)| *value).collect();
    ButtonGroup::new(id)
        .small()
        .outline()
        .children(options.iter().map(|(value, key, label)| {
            Button::new(keyed_id(id, *key))
                .label(*label)
                .selected(*value == selected)
        }))
        .on_click(move |clicked: &Vec<usize>, window, cx| {
            if let Some(value) = clicked.first().and_then(|index| values.get(*index)) {
                on_select(*value, window, cx)
            }
        })
}

/// Colors of a theme preview drawing. They are fixed rather than taken from the
/// active theme because each tile shows what its own theme looks like; the
/// values mirror `themes/ryft.json`.
struct TilePalette {
    background: u32,
    sidebar: u32,
    border: u32,
    line: u32,
    accent: u32,
}

const DARK_TILE: TilePalette = TilePalette {
    background: 0x101116,
    sidebar: 0x13141A,
    border: 0x23252E,
    line: 0x2C2F3A,
    accent: 0x7B61FF,
};

const LIGHT_TILE: TilePalette = TilePalette {
    background: 0xFBFBFD,
    sidebar: 0xF5F5F8,
    border: 0xE4E5EB,
    line: 0xD6D8E0,
    accent: 0x6E56F8,
};

const TILE_WIDTH: Pixels = px(132.);
const TILE_HEIGHT: Pixels = px(84.);

/// `radius` rounds the drawing itself: GPUI clips children to a rectangle,
/// so the frame's rounded corners alone would let the corners show.
fn tile_drawing(palette: &TilePalette, radius: Pixels) -> Div {
    h_flex()
        .w(TILE_WIDTH)
        .h(TILE_HEIGHT)
        .flex_none()
        .items_start()
        .rounded(radius)
        .bg(rgb(palette.background))
        .child(
            div()
                .w(relative(0.3))
                .h_full()
                .rounded_l(radius)
                .bg(rgb(palette.sidebar))
                .border_r_1()
                .border_color(rgb(palette.border)),
        )
        .child(
            v_flex()
                .flex_1()
                .h_full()
                .p_2()
                .gap_1p5()
                .child(div().size(px(8.)).rounded_full().bg(rgb(palette.accent)))
                .children([0.4, 0.6, 0.5].map(|width| {
                    div()
                        .h(px(4.))
                        .w(relative(width))
                        .rounded_full()
                        .bg(rgb(palette.line))
                })),
        )
}

pub fn theme_tiles(
    selected: Appearance,
    on_select: impl Fn(Appearance, &mut Window, &mut App) + 'static,
    cx: &App,
) -> impl IntoElement {
    let on_select = Rc::new(on_select);
    let theme = cx.theme();
    // Every frame has the same border width, so selecting a tile moves
    // neither it nor its label.
    let frame_border = px(2.);
    let radius = theme.radius_lg;
    let inner_radius = (radius - frame_border).max(Pixels::ZERO);
    let half = |palette: &TilePalette, offset: Pixels| {
        div()
            .w(relative(0.5))
            .h_full()
            .overflow_hidden()
            .child(div().ml(offset).child(tile_drawing(palette, inner_radius)))
    };
    let tiles = [
        (Appearance::Dark, "dark", "Dark"),
        (Appearance::Light, "light", "Light"),
        (Appearance::System, "system", "Match System"),
    ];
    h_flex()
        .gap_3()
        .children(tiles.into_iter().map(|(appearance, key, label)| {
            let drawing = match appearance {
                Appearance::Dark => tile_drawing(&DARK_TILE, inner_radius),
                Appearance::Light => tile_drawing(&LIGHT_TILE, inner_radius),
                Appearance::System => h_flex()
                    .w(TILE_WIDTH)
                    .h(TILE_HEIGHT)
                    .child(half(&DARK_TILE, px(0.)))
                    .child(half(&LIGHT_TILE, -TILE_WIDTH / 2.)),
            };
            let is_selected = appearance == selected;
            let on_select = on_select.clone();
            // A Button, so the tiles are tab stops and activate with Enter
            // or Space like any other choice.
            Button::new(keyed_id("theme-tile", key))
                .ghost()
                .selected(is_selected)
                .accessibility_label(label)
                .h_auto()
                .p_1()
                .child(
                    v_flex()
                        .gap_2()
                        .items_center()
                        .child(
                            div()
                                .rounded(radius)
                                .border_2()
                                .border_color(if is_selected {
                                    theme.primary
                                } else {
                                    theme.border
                                })
                                .child(drawing),
                        )
                        .child(
                            div()
                                .text_sm()
                                .when(is_selected, |this| this.font_medium())
                                .child(label),
                        ),
                )
                .on_click(move |_, window, cx| on_select(appearance, window, cx))
        }))
}

pub fn text_size_control(
    selected: f32,
    on_select: impl Fn(f32, &mut Window, &mut App) + 'static,
) -> ButtonGroup {
    segmented(
        "text-size",
        &[
            (12., "12", "Compact"),
            (13., "13", "Default"),
            (15., "15", "Large"),
            (17., "17", "Larger"),
        ],
        selected,
        on_select,
    )
}

/// A large clickable tile with an icon tile (`(icon, lane color)`), a title
/// and a description.
pub fn action_tile(
    id: impl Into<ElementId>,
    (icon, color): (IconName, u8),
    title: &'static str,
    description: SharedString,
    key: Option<Kbd>,
    on_click: impl Fn(&ClickEvent, &mut Window, &mut App) + 'static,
    cx: &App,
) -> AnyElement {
    let theme = cx.theme();
    let hover = theme.list_hover;
    v_flex()
        .id(id)
        .flex_1()
        .min_w_0()
        .gap_2()
        .p_4()
        .rounded(theme.radius_lg)
        .border_1()
        .border_color(theme.border)
        .bg(theme.secondary)
        .hover(move |style| style.bg(hover))
        .cursor_pointer()
        .child(icon_tile(icon, color, px(32.), cx))
        .child(div().text_sm().font_semibold().child(title))
        .child(
            div()
                .text_xs()
                .text_color(theme.muted_foreground)
                .child(description),
        )
        .when_some(key, |this, key| this.child(h_flex().child(key)))
        .on_click(on_click)
        .test_support()
        .into_any_element()
}

pub fn apply_appearance(appearance: Appearance, window: Option<&Window>, cx: &mut App) {
    AppServices::update_settings(cx, |settings| settings.appearance = appearance);
    reapply_theme(window, cx);
}

pub fn apply_text_size(size: f32, window: Option<&Window>, cx: &mut App) {
    AppServices::update_settings(cx, |settings| settings.ui_font_size = size);
    reapply_theme(window, cx);
}

fn reapply_theme(window: Option<&Window>, cx: &mut App) {
    let settings = AppServices::global(cx).settings.clone();
    theme::apply(&settings, window, cx);
    cx.refresh_windows();
}

/// Validates and saves the default branch name for new repositories,
/// returning the error to show when it isn't a valid branch name.
pub fn apply_default_branch(name: &str, cx: &mut App) -> Option<SharedString> {
    let name = name.trim();
    if !ryft_git::branch_name_is_valid(name) {
        return Some("Invalid branch name".into());
    }
    if AppServices::global(cx).settings.default_branch_name != name {
        let name = name.to_string();
        AppServices::update_settings(cx, |settings| settings.default_branch_name = name);
    }
    None
}

pub const HASH_ALGORITHM_OPTIONS: [(HashAlgorithm, &str, &str); 2] = [
    (HashAlgorithm::Sha1, "sha1", "SHA-1"),
    (HashAlgorithm::Sha256, "sha256", "SHA-256"),
];

pub const PULL_MODE_OPTIONS: [(PullMode, &str, &str); 3] = [
    (PullMode::FastForwardIfPossible, "ff", "Merge if needed"),
    (PullMode::FastForwardOnly, "ff-only", "Fast-forward only"),
    (PullMode::Rebase, "rebase", "Rebase"),
];

pub fn pull_mode_explanation(mode: PullMode) -> &'static str {
    match mode {
        PullMode::FastForwardIfPossible => {
            "Fast-forwards when possible, otherwise creates a merge commit."
        }
        PullMode::FastForwardOnly => "Only updates when your branch has no local commits.",
        PullMode::Rebase => "Replays your local commits on top of the remote branch.",
    }
}

/// A centered placeholder for a view with nothing to show.
pub fn empty_state(icon: IconName, title: &'static str, description: &'static str) -> Empty {
    Empty::new().header(
        EmptyHeader::new()
            .media(
                EmptyMedia::new()
                    .with_variant(EmptyMediaVariant::Icon)
                    .child(Icon::new(icon)),
            )
            .title(EmptyTitle::new().child(title))
            .description(EmptyDescription::new().child(description)),
    )
}
