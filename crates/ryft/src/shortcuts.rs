//! The keyboard shortcuts listed on the Settings window's Shortcuts page.
//! Keystrokes come from the live keymap, so the list can't drift from the
//! bindings in `init_actions`.

use gpui_kit::Action;

use crate::{diff_view, graph_view};

pub struct ShortcutSection {
    pub title: &'static str,
    /// The key context the bindings are registered in.
    pub context: Option<&'static str>,
    pub entries: Vec<(&'static str, Box<dyn Action>)>,
}

pub fn sections() -> Vec<ShortcutSection> {
    vec![
        ShortcutSection {
            title: "General",
            context: None,
            entries: vec![
                ("Settings", Box::new(crate::OpenSettings)),
                ("Keyboard Shortcuts", Box::new(crate::ShowShortcuts)),
                ("Quit", Box::new(crate::Quit)),
            ],
        },
        ShortcutSection {
            title: "Workspace",
            context: Some("Workspace"),
            entries: vec![
                ("Command Palette", Box::new(crate::CommandPalette)),
                ("Switch Repository", Box::new(crate::SwitchRepository)),
                ("Switch Profile", Box::new(crate::SwitchProfile)),
                ("Open Repository", Box::new(crate::OpenRepository)),
                ("Clone Repository", Box::new(crate::CloneRepository)),
                ("New Repository", Box::new(crate::InitRepository)),
                ("Toggle Sidebar", Box::new(crate::ToggleSidebar)),
                ("Search Commits", Box::new(crate::FocusSearch)),
                ("New Tab", Box::new(crate::NewTab)),
                ("Close Tab", Box::new(crate::CloseTab)),
                ("Next Tab", Box::new(crate::NextTab)),
                ("Previous Tab", Box::new(crate::PreviousTab)),
            ],
        },
        ShortcutSection {
            title: "Repository",
            context: Some("Workspace"),
            entries: vec![
                ("Undo", Box::new(crate::UndoOperation)),
                ("Redo", Box::new(crate::RedoOperation)),
                ("Fetch", Box::new(crate::Fetch)),
                ("Pull", Box::new(crate::Pull)),
                ("Push", Box::new(crate::Push)),
                ("New Branch", Box::new(crate::NewBranch)),
                ("Stash Changes", Box::new(crate::StashChanges)),
                ("Stage All", Box::new(crate::StageAll)),
                ("Refresh", Box::new(crate::Refresh)),
            ],
        },
        ShortcutSection {
            title: "Commit graph",
            context: Some("GraphView"),
            entries: vec![
                ("Previous Commit", Box::new(graph_view::SelectPrevious)),
                ("Next Commit", Box::new(graph_view::SelectNext)),
                ("First Commit", Box::new(graph_view::SelectFirst)),
                ("Last Commit", Box::new(graph_view::SelectLast)),
                ("Show Details", Box::new(graph_view::FocusDetails)),
            ],
        },
        ShortcutSection {
            title: "Diff",
            context: Some("DiffView"),
            entries: vec![
                ("Back to Graph", Box::new(diff_view::CloseDiff)),
                ("Next File", Box::new(diff_view::NextFile)),
                ("Previous File", Box::new(diff_view::PreviousFile)),
                ("Next Change", Box::new(diff_view::NextChange)),
                ("Previous Change", Box::new(diff_view::PreviousChange)),
            ],
        },
    ]
}
