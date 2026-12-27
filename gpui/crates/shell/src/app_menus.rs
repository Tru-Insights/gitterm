//! Iced menu/shortcut inventory installed by the shell's `install_app_menus`.
//! Bind first: GPUI derives native menu accelerators from its keymap.
//! Chat find/copy actions are adapted to the existing NativeChat implementation;
//! the shell does not install NativeChat's superseded local key registrations.
//!
//! `IcedMain` means the main key handler is reachable (no consuming modal or
//! Usage view); `IcedChat` means a chat page owns focus and forwards host keys.
//! `IcedAgentTab` tracks the active tab kind even when a bottom terminal has focus;
//! `IcedChatFindAllowed` includes Iced's visible-chat and native-input focus guards.
//! `IcedUsage`, `IcedTaskSwitcher`, `IcedPark`, `IcedDiff`, `IcedTaskContext`,
//! `IcedTaskSwitcherInput`, `IcedTerminalSearch`, `IcedEditable`, `IcedChatFind`,
//! `IcedComposer`, `IcedSlash`, `IcedReview` and `IcedHelp` are
//! state contexts to be supplied by the host. `IcedStt` gates dictation builds.
//! A host must consume modal keys and resolve Escape in Iced's priority order
//! before allowing terminal input. These predicates do not implement that policy.
//!
//! Native items are enabled in Iced's builder; GPUI additionally validates action
//! availability, so the installer must register their handlers to keep them enabled.

use crate::workspace_bar::{Machine, Outcome};
use gitterm_core::settings::{ChatWidth, SelectionColor};
use gpui::{Action, App, Global, KeyBinding, Menu, MenuItem, SystemMenuType, actions};

actions!(
    gitterm_iced,
    [
        About,
        UseV6State,
        OpenNotificationSettings,
        Hide,
        HideOthers,
        ShowAll,
        Quit,
        Minimize,
        Maximize,
        Fullscreen,
        IncreaseTerminalFont,
        DecreaseTerminalFont,
        ClearTerminal,
        IncreaseUiFont,
        DecreaseUiFont,
        IncreaseChatFont,
        DecreaseChatFont,
        ToggleTheme,
        ToggleTerminalLogMirroring,
        OpenPlansViewer,
        TaskSwitcherOpen,
        TaskSwitcherClose,
        TaskSwitcherNext,
        TaskSwitcherPrevious,
        TaskSwitcherActivateFirst,
        ToggleSidebar,
        ConsoleToggle,
        RunRepoCommand,
        WorkspaceClose,
        UsageViewToggle,
        ChatsOverviewOpen,
        ToggleHelp,
        Escape,
        ParkSubmit,
        AgentFindOpen,
        ToggleSearch,
        SearchNext,
        SttToggle,
        AttentionJumpNext,
        OpenFolder,
        TaskContextBack,
        TaskOverview,
        EditFile,
        Copy,
        CopyMarkdown,
        Cut,
        Paste,
        SelectAll,
        Undo,
        Redo,
        SubmitPrompt,
        Newline,
        CycleMode,
        FindNext,
        FindPrevious,
        CloseFind,
        SlashNext,
        SlashPrevious,
        FillSlash,
        SubmitSlash,
        CloseSlash,
        SubmitReview,
        CloseReview
    ]
);

macro_rules! indexed_action {
    ($name:ident) => {
        #[derive(Clone, PartialEq, Debug, Action)]
        #[action(namespace = gitterm_iced, no_json)]
        pub struct $name {
            /// Zero-based index, resolved against Iced's visible order by the host.
            pub index: usize,
        }
    };
}
indexed_action!(WorkspaceSelect);
indexed_action!(TabSelect);
indexed_action!(LaunchAgentPreset);
indexed_action!(TaskChildLaunchPreset);

/// Preview chrome keeps owner actions visible without invoking their effects.
#[derive(Clone, PartialEq, Debug, Action)]
#[action(namespace = gitterm_iced, no_json)]
pub struct PreviewUnavailable {
    pub label: String,
}

/// The Iced key handler computes a FileSelectByIndex target from current state.
#[derive(Clone, PartialEq, Debug)]
pub enum FileSelection {
    Next,
    Previous,
    First,
    Last,
}

#[derive(Clone, PartialEq, Debug, Action)]
#[action(namespace = gitterm_iced, no_json)]
pub struct FileSelectByIndex {
    pub selection: FileSelection,
}

#[derive(Clone, PartialEq, Debug, Action)]
#[action(namespace = gitterm_iced, no_json)]
pub struct SetChatWidth {
    pub width: ChatWidth,
}

#[derive(Clone, PartialEq, Debug, Action)]
#[action(namespace = gitterm_iced, no_json)]
pub struct SetSelectionColor {
    pub color: SelectionColor,
}

#[derive(Clone, PartialEq, Debug, Action)]
#[action(namespace = gitterm_iced, no_json)]
pub struct MachineCommand {
    pub outcome: Outcome,
}

#[derive(PartialEq, Eq)]
pub(crate) struct MachinesMenu(Vec<(String, Option<Outcome>)>);

impl Global for MachinesMenu {}

impl MachinesMenu {
    fn new(machines: &[Machine]) -> Self {
        let mut items = Vec::new();
        for machine in machines {
            let header = machine.status.as_ref().map_or_else(
                || machine.name.clone(),
                |status| format!("{} — {}", machine.name, status.label),
            );
            items.push((header, None));
            items.push((
                format!("Show {} chats", machine.name),
                Some(Outcome::ShowMachineChats(machine.key.clone())),
            ));
            if let Some(reconnect) = machine.reconnect() {
                items.push(("Reconnect…".into(), Some(reconnect)));
            }
            if machine.is_local() || (machine.key.starts_with("agent:") && machine.serves_phones) {
                items.push((
                    "Pair a phone…".into(),
                    Some(Outcome::PairPhone(machine.key.clone())),
                ));
            }
        }
        Self(items)
    }

    pub(crate) fn install(cx: &mut App) {
        let initial = Self::new(&[Machine::local()]);
        cx.set_menus(menus_with_machines(&initial));
        cx.set_global(initial);
    }

    pub(crate) fn update(machines: &[Machine], cx: &mut App) {
        let next = Self::new(machines);
        if cx
            .try_global::<Self>()
            .is_some_and(|current| *current != next)
        {
            cx.set_menus(menus_with_machines(&next));
            cx.set_global(next);
        }
    }

    fn menu(&self) -> Menu {
        Menu::new("Machines").items(self.0.iter().map(|(label, outcome)| match outcome {
            Some(outcome) => MenuItem::action(
                label.clone(),
                MachineCommand {
                    outcome: outcome.clone(),
                },
            ),
            None => MenuItem::action(label.clone(), gpui::NoAction).disabled(true),
        }))
    }
}

#[cfg(test)]
pub fn menus() -> Vec<Menu> {
    menus_with_machines(&MachinesMenu::new(&[Machine::local()]))
}

/// The inherited macOS menu bar with the Machines menu.
fn menus_with_machines(machines: &MachinesMenu) -> Vec<Menu> {
    vec![
        Menu::new("GitTerm V6").items([
            MenuItem::action("About GitTerm V6", About),
            MenuItem::action("Use V6 state…", UseV6State),
            MenuItem::action("Notifications…", OpenNotificationSettings),
            MenuItem::separator(),
            MenuItem::os_submenu("Services", SystemMenuType::Services),
            MenuItem::separator(),
            MenuItem::action("Hide GitTerm V6", Hide),
            MenuItem::action("Hide Others", HideOthers),
            MenuItem::action("Show All", ShowAll),
            MenuItem::separator(),
            MenuItem::action("Quit GitTerm V6", Quit),
        ]),
        Menu::new("View").items([
            MenuItem::submenu(Menu::new("Terminal Font").items([
                MenuItem::action("Increase", IncreaseTerminalFont),
                MenuItem::action("Decrease", DecreaseTerminalFont),
                MenuItem::action("Clear Terminal", ClearTerminal),
            ])),
            MenuItem::submenu(Menu::new("Sidebar Font").items([
                MenuItem::action("Increase", IncreaseUiFont),
                MenuItem::action("Decrease", DecreaseUiFont),
            ])),
            MenuItem::action("Increase Chat Text", IncreaseChatFont),
            MenuItem::action("Decrease Chat Text", DecreaseChatFont),
            MenuItem::submenu(
                Menu::new("Chat width").items(
                    ChatWidth::ALL
                        .map(|width| MenuItem::action(width.to_string(), SetChatWidth { width })),
                ),
            ),
            MenuItem::submenu(
                Menu::new("Highlight Color").items(
                    SelectionColor::ALL.map(|color| {
                        MenuItem::action(color.to_string(), SetSelectionColor { color })
                    }),
                ),
            ),
            MenuItem::separator(),
            MenuItem::action("Toggle Light/Dark Theme", ToggleTheme),
            MenuItem::action("Toggle Terminal Log Mirroring", ToggleTerminalLogMirroring),
            MenuItem::separator(),
            MenuItem::action("Plans Viewer", OpenPlansViewer),
        ]),
        machines.menu(),
        Menu::new("Window").items([
            MenuItem::action("Minimize", Minimize),
            MenuItem::action("Zoom", Maximize),
            MenuItem::separator(),
            MenuItem::action("Toggle Full Screen", Fullscreen),
        ]),
    ]
}

macro_rules! shortcuts {
    ($(($key:literal, $action:ident $( { $field:ident: $value:expr } )?, $context:expr)),* $(,)?) => {
        /// Canonical macOS chords, Iced command names, and GPUI focus predicates.
        /// Contexts preserve page-local commands rather than making them app-wide.
        pub fn iced_shortcuts() -> &'static [(&'static str, &'static str, Option<&'static str>)] {
            &[$(($key, stringify!($action), $context)),*]
        }

        pub fn key_bindings() -> Vec<KeyBinding> {
            vec![$(KeyBinding::new($key, $action $( { $field: $value } )?, $context)),*]
        }
    };
}

shortcuts![
    // Native predefined accelerators (muda's macOS defaults).
    ("cmd-h", Hide, None),
    ("cmd-alt-h", HideOthers, None),
    ("cmd-q", Quit, None),
    ("cmd-m", Minimize, None),
    ("cmd-ctrl-f", Fullscreen, None),
    // Native View accelerators. The main handler also routes +/- by active tab.
    (
        "cmd-=",
        IncreaseTerminalFont,
        Some("GitTermShell && IcedMain && !IcedAgentTab")
    ),
    (
        "cmd--",
        DecreaseTerminalFont,
        Some("GitTermShell && IcedMain && !IcedAgentTab")
    ),
    (
        "cmd-=",
        IncreaseChatFont,
        Some("GitTermShell && ((IcedMain && IcedAgentTab) || IcedChat)")
    ),
    (
        "cmd--",
        DecreaseChatFont,
        Some("GitTermShell && ((IcedMain && IcedAgentTab) || IcedChat)")
    ),
    ("cmd-shift-=", IncreaseUiFont, None),
    ("cmd-shift--", DecreaseUiFont, None),
    ("cmd-k", ClearTerminal, Some("GitTermShell && IcedMain")),
    ("cmd-shift-t", ToggleTheme, None),
    ("cmd-shift-l", ToggleTerminalLogMirroring, None),
    ("cmd-shift-p", OpenPlansViewer, None),
    (
        "ctrl-space",
        SttToggle,
        Some("GitTermShell && IcedStt && (IcedMain || IcedChat)")
    ),
    (
        "cmd-t",
        TaskSwitcherOpen,
        Some("GitTermShell && (IcedMain || IcedChat)")
    ),
    (
        "cmd-t",
        TaskSwitcherClose,
        Some("GitTermShell && IcedTaskSwitcher")
    ),
    (
        "down",
        TaskSwitcherNext,
        Some("GitTermShell && IcedTaskSwitcher")
    ),
    (
        "up",
        TaskSwitcherPrevious,
        Some("GitTermShell && IcedTaskSwitcher")
    ),
    (
        "enter",
        TaskSwitcherActivateFirst,
        Some("GitTermShell && IcedTaskSwitcherInput")
    ),
    ("cmd-b", ToggleSidebar, Some("GitTermShell && IcedMain")),
    ("cmd-j", ConsoleToggle, Some("GitTermShell && IcedMain")),
    (
        "cmd-shift-r",
        RunRepoCommand,
        Some("GitTermShell && IcedMain")
    ),
    (
        "cmd-shift-w",
        WorkspaceClose,
        Some("GitTermShell && IcedMain")
    ),
    (
        "cmd-shift-u",
        UsageViewToggle,
        Some("GitTermShell && (IcedMain || IcedChat || IcedUsage)")
    ),
    (
        "cmd-shift-o",
        ChatsOverviewOpen,
        Some("GitTermShell && (IcedMain || IcedChat || IcedUsage)")
    ),
    (
        "alt-/",
        ToggleHelp,
        Some("GitTermShell && (IcedMain || IcedHelp)")
    ),
    (
        "ctrl-`",
        AttentionJumpNext,
        Some("GitTermShell && IcedMain")
    ),
    ("alt-shift-t", OpenFolder, Some("GitTermShell && IcedMain")),
    (
        "cmd-up",
        TaskContextBack,
        Some("GitTermShell && IcedMain && IcedTaskContext")
    ),
    (
        "cmd-0",
        TaskOverview,
        Some("GitTermShell && IcedMain && IcedTaskContext")
    ),
    ("escape", Escape, Some("GitTermShell")),
    ("enter", ParkSubmit, Some("GitTermShell > IcedPark > Input")),
    (
        "cmd-f",
        ToggleSearch,
        Some("GitTermShell && IcedMain && !IcedAgentTab")
    ),
    (
        "cmd-f",
        AgentFindOpen,
        Some("GitTermShell && (IcedMain || IcedChat) && IcedChatFindAllowed")
    ),
    (
        "cmd-g",
        SearchNext,
        Some("GitTermShell && IcedMain && IcedTerminalSearch")
    ),
    (
        "j",
        FileSelectByIndex {
            selection: FileSelection::Next
        },
        Some("GitTermShell && IcedMain && IcedDiff")
    ),
    (
        "k",
        FileSelectByIndex {
            selection: FileSelection::Previous
        },
        Some("GitTermShell && IcedMain && IcedDiff")
    ),
    (
        "g",
        FileSelectByIndex {
            selection: FileSelection::First
        },
        Some("GitTermShell && IcedMain && IcedDiff")
    ),
    (
        "shift-g",
        FileSelectByIndex {
            selection: FileSelection::Last
        },
        Some("GitTermShell && IcedMain && IcedDiff")
    ),
    ("e", EditFile, Some("GitTermShell && IcedMain && IcedDiff")),
    (
        "ctrl-1",
        WorkspaceSelect { index: 0 },
        Some("GitTermShell && (IcedMain || IcedChat || IcedUsage)")
    ),
    (
        "cmd-1",
        TabSelect { index: 0 },
        Some("GitTermShell && (IcedMain || IcedChat)")
    ),
    (
        "alt-shift-1",
        LaunchAgentPreset { index: 0 },
        Some("GitTermShell && IcedMain && !IcedTaskContext")
    ),
    (
        "alt-shift-1",
        TaskChildLaunchPreset { index: 0 },
        Some("GitTermShell && IcedMain && IcedTaskContext")
    ),
    (
        "ctrl-2",
        WorkspaceSelect { index: 1 },
        Some("GitTermShell && (IcedMain || IcedChat || IcedUsage)")
    ),
    (
        "cmd-2",
        TabSelect { index: 1 },
        Some("GitTermShell && (IcedMain || IcedChat)")
    ),
    (
        "alt-shift-2",
        LaunchAgentPreset { index: 1 },
        Some("GitTermShell && IcedMain && !IcedTaskContext")
    ),
    (
        "alt-shift-2",
        TaskChildLaunchPreset { index: 1 },
        Some("GitTermShell && IcedMain && IcedTaskContext")
    ),
    (
        "ctrl-3",
        WorkspaceSelect { index: 2 },
        Some("GitTermShell && (IcedMain || IcedChat || IcedUsage)")
    ),
    (
        "cmd-3",
        TabSelect { index: 2 },
        Some("GitTermShell && (IcedMain || IcedChat)")
    ),
    (
        "alt-shift-3",
        LaunchAgentPreset { index: 2 },
        Some("GitTermShell && IcedMain && !IcedTaskContext")
    ),
    (
        "alt-shift-3",
        TaskChildLaunchPreset { index: 2 },
        Some("GitTermShell && IcedMain && IcedTaskContext")
    ),
    (
        "ctrl-4",
        WorkspaceSelect { index: 3 },
        Some("GitTermShell && (IcedMain || IcedChat || IcedUsage)")
    ),
    (
        "cmd-4",
        TabSelect { index: 3 },
        Some("GitTermShell && (IcedMain || IcedChat)")
    ),
    (
        "alt-shift-4",
        LaunchAgentPreset { index: 3 },
        Some("GitTermShell && IcedMain && !IcedTaskContext")
    ),
    (
        "alt-shift-4",
        TaskChildLaunchPreset { index: 3 },
        Some("GitTermShell && IcedMain && IcedTaskContext")
    ),
    (
        "ctrl-5",
        WorkspaceSelect { index: 4 },
        Some("GitTermShell && (IcedMain || IcedChat || IcedUsage)")
    ),
    (
        "cmd-5",
        TabSelect { index: 4 },
        Some("GitTermShell && (IcedMain || IcedChat)")
    ),
    (
        "alt-shift-5",
        LaunchAgentPreset { index: 4 },
        Some("GitTermShell && IcedMain && !IcedTaskContext")
    ),
    (
        "alt-shift-5",
        TaskChildLaunchPreset { index: 4 },
        Some("GitTermShell && IcedMain && IcedTaskContext")
    ),
    (
        "ctrl-6",
        WorkspaceSelect { index: 5 },
        Some("GitTermShell && (IcedMain || IcedChat || IcedUsage)")
    ),
    (
        "cmd-6",
        TabSelect { index: 5 },
        Some("GitTermShell && (IcedMain || IcedChat)")
    ),
    (
        "alt-shift-6",
        LaunchAgentPreset { index: 5 },
        Some("GitTermShell && IcedMain && !IcedTaskContext")
    ),
    (
        "alt-shift-6",
        TaskChildLaunchPreset { index: 5 },
        Some("GitTermShell && IcedMain && IcedTaskContext")
    ),
    (
        "ctrl-7",
        WorkspaceSelect { index: 6 },
        Some("GitTermShell && (IcedMain || IcedChat || IcedUsage)")
    ),
    (
        "cmd-7",
        TabSelect { index: 6 },
        Some("GitTermShell && (IcedMain || IcedChat)")
    ),
    (
        "alt-shift-7",
        LaunchAgentPreset { index: 6 },
        Some("GitTermShell && IcedMain && !IcedTaskContext")
    ),
    (
        "alt-shift-7",
        TaskChildLaunchPreset { index: 6 },
        Some("GitTermShell && IcedMain && IcedTaskContext")
    ),
    (
        "ctrl-8",
        WorkspaceSelect { index: 7 },
        Some("GitTermShell && (IcedMain || IcedChat || IcedUsage)")
    ),
    (
        "cmd-8",
        TabSelect { index: 7 },
        Some("GitTermShell && (IcedMain || IcedChat)")
    ),
    (
        "alt-shift-8",
        LaunchAgentPreset { index: 7 },
        Some("GitTermShell && IcedMain && !IcedTaskContext")
    ),
    (
        "alt-shift-8",
        TaskChildLaunchPreset { index: 7 },
        Some("GitTermShell && IcedMain && IcedTaskContext")
    ),
    (
        "ctrl-9",
        WorkspaceSelect { index: 8 },
        Some("GitTermShell && (IcedMain || IcedChat || IcedUsage)")
    ),
    (
        "cmd-9",
        TabSelect { index: 8 },
        Some("GitTermShell && (IcedMain || IcedChat)")
    ),
    (
        "alt-shift-9",
        LaunchAgentPreset { index: 8 },
        Some("GitTermShell && IcedMain && !IcedTaskContext")
    ),
    (
        "alt-shift-9",
        TaskChildLaunchPreset { index: 8 },
        Some("GitTermShell && IcedMain && IcedTaskContext")
    ),
    // Page-local keys from agent_chat.html; never install these globally.
    // Composer adapters match at the Input leaf so they outrank component defaults.
    ("cmd-c", Copy, Some("NativeChat")),
    (
        "cmd-shift-c",
        CopyMarkdown,
        Some("NativeChat && !IcedEditable")
    ),
    ("cmd-x", Cut, Some("NativeChat")),
    ("cmd-v", Paste, Some("NativeChat")),
    ("cmd-a", SelectAll, Some("NativeChat")),
    ("cmd-z", Undo, Some("NativeChat")),
    ("cmd-shift-z", Redo, Some("NativeChat")),
    (
        "enter",
        SubmitPrompt,
        Some("(NativeChat && IcedComposer && !IcedSlash) > Input")
    ),
    (
        "shift-enter",
        Newline,
        Some("(NativeChat && IcedComposer) > Input")
    ),
    (
        "shift-tab",
        CycleMode,
        Some("(NativeChat && IcedComposer) > Input")
    ),
    ("enter", FindNext, Some("NativeChat && IcedChatFind")),
    (
        "shift-enter",
        FindPrevious,
        Some("NativeChat && IcedChatFind")
    ),
    (
        "escape",
        CloseFind,
        Some("(GitTermShell && IcedChatFind) > NativeChat")
    ),
    ("down", SlashNext, Some("(NativeChat && IcedSlash) > Input")),
    (
        "up",
        SlashPrevious,
        Some("(NativeChat && IcedSlash) > Input")
    ),
    ("tab", FillSlash, Some("(NativeChat && IcedSlash) > Input")),
    (
        "enter",
        SubmitSlash,
        Some("(NativeChat && IcedSlash) > Input")
    ),
    (
        "escape",
        CloseSlash,
        Some("(NativeChat && IcedSlash) > Input")
    ),
    ("escape", CloseReview, Some("NativeChat && IcedReview")),
    ("cmd-enter", SubmitReview, Some("NativeChat && IcedReview")),
    ("ctrl-enter", SubmitReview, Some("NativeChat && IcedReview")),
];

/// Iced's menu bar is muda's NSMenu: AppKit resolves its key equivalents
/// before winit sees the key, and Iced's menu poll (`CheckMenu`) dispatches
/// with no modal check. So every item of `menus()` and its accelerator still
/// runs behind any Iced modal; every other key reaches Iced's `KeyPressed`,
/// which a modal consumes except for its own keys.
pub const NATIVE_MENU_ACTIONS: &[&str] = &[
    "About",
    "OpenNotificationSettings",
    "UseV6State",
    "Hide",
    "HideOthers",
    "ShowAll",
    "Quit",
    "Minimize",
    "Maximize",
    "Fullscreen",
    "IncreaseTerminalFont",
    "DecreaseTerminalFont",
    "ClearTerminal",
    "IncreaseUiFont",
    "DecreaseUiFont",
    "IncreaseChatFont",
    "DecreaseChatFont",
    "SetChatWidth",
    "SetSelectionColor",
    "ToggleTheme",
    "ToggleTerminalLogMirroring",
    "OpenPlansViewer",
];

/// A shell surface that consumes background commands while it is open.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Modal {
    BrowserEvidence,
    TaskSwitcher,
    Usage,
    /// A `gpui_component` dialog: the shortcuts help or a confirmation.
    Dialog,
    Task,
    SessionPicker,
}

impl Modal {
    pub const ALL: [Modal; 6] = [
        Modal::BrowserEvidence,
        Modal::TaskSwitcher,
        Modal::Usage,
        Modal::Dialog,
        Modal::Task,
        Modal::SessionPicker,
    ];

    /// The keys Iced's `KeyPressed` hands to this modal (Escape for all).
    fn own(self) -> &'static [&'static str] {
        match self {
            // Escape, ⌘T, ↑/↓, and the query field's Enter.
            Modal::TaskSwitcher => &[
                "TaskSwitcherOpen",
                "TaskSwitcherClose",
                "TaskSwitcherNext",
                "TaskSwitcherPrevious",
                "TaskSwitcherActivateFirst",
            ],
            // Escape, ⌘⇧U, ⌘⇧O and Ctrl+1-9.
            Modal::Usage => &["UsageViewToggle", "ChatsOverviewOpen", "WorkspaceSelect"],
            // Escape or ⌥/ closes the help.
            Modal::Dialog => &["ToggleHelp"],
            _ => &[],
        }
    }

    /// Whether the action named `name` (namespaced or not) still runs
    /// while this modal is open.
    pub fn allows(self, name: &str) -> bool {
        let name = name.strip_prefix("gitterm_iced::").unwrap_or(name);
        name == "Escape" || NATIVE_MENU_ACTIONS.contains(&name) || self.own().contains(&name)
    }
}

/// A surface Iced's `KeyPressed` handler catches only Escape for (Park also
/// Enter); every other key and command reaches the window behind, so these
/// are not guarded and `menu_context` keeps `IcedMain` behind them.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Sheet {
    Park,
    NewWork,
    Settings,
    Phone,
    Plans,
}

impl Sheet {
    pub const ALL: [Sheet; 5] = [
        Sheet::Park,
        Sheet::NewWork,
        Sheet::Settings,
        Sheet::Phone,
        Sheet::Plans,
    ];
}

/// Actions without a host adapter remain unregistered, so GPUI's native menu
/// validation disables their menu items.
pub const MISSING_HOST_ACTIONS: &[&str] = &[];

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::{BTreeMap, BTreeSet};

    const CHAT: &str = include_str!("../../../../assets/agent_chat.html");

    // The last Iced builder and dispatch (src/main.rs before stage 2(c)),
    // frozen: GPUI's menus and bindings keep this inventory.
    const ICED_MENUS: [&[&str]; 3] = [
        &[
            "AboutGitTermV6",
            "---",
            "Services",
            "---",
            "HideGitTermV6",
            "HideOthers",
            "ShowAll",
            "---",
            "QuitGitTermV6",
        ],
        &[
            "TerminalFont",
            "  Increase",
            "  Decrease",
            "  ClearTerminal",
            "SidebarFont",
            "  Increase",
            "  Decrease",
            "IncreaseChatText",
            "DecreaseChatText",
            "Chatwidth",
            "  Narrow",
            "  Medium",
            "  Wide",
            "  Full",
            // Added in GPUI; Iced had one fixed highlight.
            "HighlightColor",
            "  Blue",
            "  Purple",
            "  Teal",
            "  Amber",
            "  Pink",
            "  Subtle",
            "---",
            "ToggleLight/DarkTheme",
            "ToggleTerminalLogMirroring",
            "---",
            "PlansViewer",
        ],
        &["Minimize", "Zoom", "---", "ToggleFullScreen"],
    ];
    const ICED_SHORTCUTS: &[(&str, &str)] = &[
        ("alt-/", "ToggleHelp"),
        ("alt-shift-1", "LaunchAgentPreset"),
        ("alt-shift-1", "TaskChildLaunchPreset"),
        ("alt-shift-2", "LaunchAgentPreset"),
        ("alt-shift-2", "TaskChildLaunchPreset"),
        ("alt-shift-3", "LaunchAgentPreset"),
        ("alt-shift-3", "TaskChildLaunchPreset"),
        ("alt-shift-4", "LaunchAgentPreset"),
        ("alt-shift-4", "TaskChildLaunchPreset"),
        ("alt-shift-5", "LaunchAgentPreset"),
        ("alt-shift-5", "TaskChildLaunchPreset"),
        ("alt-shift-6", "LaunchAgentPreset"),
        ("alt-shift-6", "TaskChildLaunchPreset"),
        ("alt-shift-7", "LaunchAgentPreset"),
        ("alt-shift-7", "TaskChildLaunchPreset"),
        ("alt-shift-8", "LaunchAgentPreset"),
        ("alt-shift-8", "TaskChildLaunchPreset"),
        ("alt-shift-9", "LaunchAgentPreset"),
        ("alt-shift-9", "TaskChildLaunchPreset"),
        ("alt-shift-t", "OpenFolder"),
        ("cmd--", "DecreaseChatFont"),
        ("cmd--", "DecreaseTerminalFont"),
        ("cmd-0", "TaskOverview"),
        ("cmd-1", "TabSelect"),
        ("cmd-2", "TabSelect"),
        ("cmd-3", "TabSelect"),
        ("cmd-4", "TabSelect"),
        ("cmd-5", "TabSelect"),
        ("cmd-6", "TabSelect"),
        ("cmd-7", "TabSelect"),
        ("cmd-8", "TabSelect"),
        ("cmd-9", "TabSelect"),
        ("cmd-=", "IncreaseChatFont"),
        ("cmd-=", "IncreaseTerminalFont"),
        ("cmd-a", "SelectAll"),
        ("cmd-alt-h", "HideOthers"),
        ("cmd-b", "ToggleSidebar"),
        ("cmd-c", "Copy"),
        ("cmd-ctrl-f", "Fullscreen"),
        ("cmd-enter", "SubmitReview"),
        ("cmd-f", "AgentFindOpen"),
        ("cmd-f", "ToggleSearch"),
        ("cmd-g", "SearchNext"),
        ("cmd-h", "Hide"),
        ("cmd-j", "ConsoleToggle"),
        ("cmd-k", "ClearTerminal"),
        ("cmd-m", "Minimize"),
        ("cmd-q", "Quit"),
        ("cmd-shift--", "DecreaseUiFont"),
        ("cmd-shift-=", "IncreaseUiFont"),
        ("cmd-shift-c", "CopyMarkdown"),
        ("cmd-shift-l", "ToggleTerminalLogMirroring"),
        ("cmd-shift-o", "ChatsOverviewOpen"),
        ("cmd-shift-p", "OpenPlansViewer"),
        ("cmd-shift-r", "RunRepoCommand"),
        ("cmd-shift-t", "ToggleTheme"),
        ("cmd-shift-u", "UsageViewToggle"),
        ("cmd-shift-w", "WorkspaceClose"),
        ("cmd-shift-z", "Redo"),
        ("cmd-t", "TaskSwitcherClose"),
        ("cmd-t", "TaskSwitcherOpen"),
        ("cmd-up", "TaskContextBack"),
        ("cmd-v", "Paste"),
        ("cmd-x", "Cut"),
        ("cmd-z", "Undo"),
        ("ctrl-1", "WorkspaceSelect"),
        ("ctrl-2", "WorkspaceSelect"),
        ("ctrl-3", "WorkspaceSelect"),
        ("ctrl-4", "WorkspaceSelect"),
        ("ctrl-5", "WorkspaceSelect"),
        ("ctrl-6", "WorkspaceSelect"),
        ("ctrl-7", "WorkspaceSelect"),
        ("ctrl-8", "WorkspaceSelect"),
        ("ctrl-9", "WorkspaceSelect"),
        ("ctrl-`", "AttentionJumpNext"),
        ("ctrl-enter", "SubmitReview"),
        ("ctrl-space", "SttToggle"),
        ("down", "SlashNext"),
        ("down", "TaskSwitcherNext"),
        ("e", "EditFile"),
        ("enter", "FindNext"),
        ("enter", "ParkSubmit"),
        ("enter", "SubmitPrompt"),
        ("enter", "SubmitSlash"),
        ("enter", "TaskSwitcherActivateFirst"),
        ("escape", "CloseFind"),
        ("escape", "CloseReview"),
        ("escape", "CloseSlash"),
        ("escape", "Escape"),
        ("g", "FileSelectByIndex"),
        ("j", "FileSelectByIndex"),
        ("k", "FileSelectByIndex"),
        ("shift-enter", "FindPrevious"),
        ("shift-enter", "Newline"),
        ("shift-g", "FileSelectByIndex"),
        ("shift-tab", "CycleMode"),
        ("tab", "FillSlash"),
        ("up", "SlashPrevious"),
        ("up", "TaskSwitcherPrevious"),
    ];
    // Iced's native menu poll: item variable to the event it sent.
    const ICED_MENU_EVENTS: &[(&str, &str)] = &[
        ("increase_chat_font", "IncreaseChatFont"),
        ("decrease_chat_font", "DecreaseChatFont"),
        ("toggle_theme", "ToggleTheme"),
        (
            "toggle_terminal_log_mirroring",
            "ToggleTerminalLogMirroring",
        ),
        ("open_plans_viewer", "OpenPlansViewer"),
        ("increase_terminal_font", "IncreaseTerminalFont"),
        ("decrease_terminal_font", "DecreaseTerminalFont"),
        ("clear_terminal", "ClearTerminal"),
        ("increase_ui_font", "IncreaseUiFont"),
        ("decrease_ui_font", "DecreaseUiFont"),
    ];

    fn iced_menu_event(variable: &str) -> &'static str {
        ICED_MENU_EVENTS
            .iter()
            .find(|(v, _)| *v == variable)
            .unwrap_or_else(|| panic!("No frozen Iced menu event for {variable}"))
            .1
    }

    fn section<'a>(source: &'a str, start: &str, end: &str) -> &'a str {
        source
            .split_once(start)
            .unwrap()
            .1
            .split_once(end)
            .unwrap()
            .0
    }

    fn packed(source: &str) -> String {
        source.split_whitespace().collect()
    }

    fn actual_menu(menu: &Menu) -> Vec<String> {
        assert!(!menu.disabled);
        let mut result = vec![];
        for item in &menu.items {
            assert!(!item.is_disabled());
            assert!(!item.is_checked());
            match item {
                MenuItem::Separator => result.push("---".into()),
                MenuItem::Submenu(menu) => {
                    result.push(packed(&menu.name));
                    result.extend(actual_menu(menu).into_iter().map(|s| format!("  {s}")));
                }
                MenuItem::SystemMenu(menu) => {
                    assert!(menu.menu_type == SystemMenuType::Services);
                    result.push(packed(&menu.name));
                }
                MenuItem::Action { name, .. } => result.push(packed(name)),
            }
        }
        result
    }

    #[test]
    fn menu_titles_order_separators_and_enabled_state_equal_iced_builder() {
        let menus = menus();
        assert_eq!(
            menus.iter().map(|m| m.name.as_ref()).collect::<Vec<_>>(),
            ["GitTerm V6", "View", "Machines", "Window"]
        );
        assert!(
            matches!(&menus[0].items[1], MenuItem::Action { name, action, .. }
            if name.as_ref() == "Use V6 state…" && action.as_any().is::<UseV6State>())
        );
        assert!(
            matches!(&menus[0].items[2], MenuItem::Action { name, action, disabled, .. }
            if name.as_ref() == "Notifications…" && action.as_any().is::<OpenNotificationSettings>() && !disabled)
        );
        for (menu, expected) in [&menus[0], &menus[1], &menus[3]]
            .into_iter()
            .zip(ICED_MENUS)
        {
            // Retain the inherited Iced order, separators and enabled states.
            let inherited: Vec<_> = actual_menu(menu)
                .into_iter()
                .filter(|name| !matches!(name.as_str(), "UseV6state…" | "Notifications…"))
                .collect();
            assert_eq!(inherited, expected);
        }
    }

    #[test]
    fn machines_menu_preserves_action_order_and_capabilities() {
        let local = Machine::local();
        let mini = |name: &str, status: &str, connected, serves_phones| Machine {
            key: format!("agent:{}", name.to_lowercase()),
            name: name.into(),
            status: Some(crate::workspace_bar::News {
                label: status.into(),
                color: 0,
            }),
            connected,
            serves_phones,
        };
        let check = |menu: Menu, expected: Vec<(&str, Option<Outcome>)>| {
            assert_eq!(menu.items.len(), expected.len());
            for (item, (title, outcome)) in menu.items.iter().zip(expected) {
                let MenuItem::Action {
                    name,
                    action,
                    disabled,
                    ..
                } = item
                else {
                    panic!("expected machine heading or command");
                };
                assert_eq!(name.as_ref(), title);
                assert_eq!(*disabled, outcome.is_none());
                if let Some(outcome) = outcome {
                    assert!(action.partial_eq(&MachineCommand { outcome }));
                }
            }
        };
        let local_items = vec![
            ("this Mac", None),
            (
                "Show this Mac chats",
                Some(Outcome::ShowMachineChats("local".into())),
            ),
            ("Pair a phone…", Some(Outcome::PairPhone("local".into()))),
        ];
        check(
            MachinesMenu::new(std::slice::from_ref(&local)).menu(),
            local_items.clone(),
        );
        let menu = MachinesMenu::new(&[
            local,
            mini("First", "connected", true, true),
            mini("Second", "unreachable", false, false),
            mini("Third", "connected", true, false),
        ]);
        let mut all_items = local_items;
        all_items.extend([
            ("First — connected", None),
            (
                "Show First chats",
                Some(Outcome::ShowMachineChats("agent:first".into())),
            ),
            (
                "Pair a phone…",
                Some(Outcome::PairPhone("agent:first".into())),
            ),
            ("Second — unreachable", None),
            (
                "Show Second chats",
                Some(Outcome::ShowMachineChats("agent:second".into())),
            ),
            (
                "Reconnect…",
                Some(Outcome::Reconnect("agent:second".into())),
            ),
            ("Third — connected", None),
            (
                "Show Third chats",
                Some(Outcome::ShowMachineChats("agent:third".into())),
            ),
        ]);
        check(menu.menu(), all_items);
    }

    // Page-local editing, composer, slash-menu, find and review bindings:
    // the chat page condition each one comes from.
    const PAGE_SHORTCUTS: &[(&str, &str, &str)] = &[
        ("cmd-c", "if (k === 'c') return 'copy'", "Copy"),
        ("cmd-x", "if (k === 'x') return 'cut'", "Cut"),
        ("cmd-a", "if (k === 'a') return 'selectAll'", "SelectAll"),
        ("cmd-z", "e.shiftKey ? 'redo' : 'undo'", "Undo"),
        ("cmd-shift-z", "e.shiftKey ? 'redo' : 'undo'", "Redo"),
        ("cmd-v", "k.toLowerCase() === 'v'", "Paste"),
        (
            "cmd-shift-c",
            "event.key.toLowerCase() === 'c'",
            "CopyMarkdown",
        ),
        (
            "enter",
            "e.key === 'Enter' && !e.shiftKey && !e.isComposing",
            "SubmitPrompt",
        ),
        (
            "shift-enter",
            "e.key === 'Enter' && !e.shiftKey && !e.isComposing",
            "Newline",
        ),
        (
            "shift-tab",
            "e.key === 'Tab' && e.shiftKey && !e.isComposing",
            "CycleMode",
        ),
        ("enter", "stepFind(e.shiftKey ? -1 : 1)", "FindNext"),
        (
            "shift-enter",
            "stepFind(e.shiftKey ? -1 : 1)",
            "FindPrevious",
        ),
        ("escape", "if (e.key === 'Escape') closeFind()", "CloseFind"),
        (
            "down",
            "e.key === 'ArrowDown' || e.key === 'ArrowUp'",
            "SlashNext",
        ),
        (
            "up",
            "e.key === 'ArrowDown' || e.key === 'ArrowUp'",
            "SlashPrevious",
        ),
        ("tab", "e.key === 'Tab' && !e.shiftKey", "FillSlash"),
        (
            "enter",
            "if (!c.argumentHint) submitPrompt()",
            "SubmitSlash",
        ),
        (
            "escape",
            "slashMenuEl.classList.remove('visible')",
            "CloseSlash",
        ),
        (
            "escape",
            "if (e.key === 'Escape') { closeReview(); promptEl.focus(); }",
            "CloseReview",
        ),
        (
            "cmd-enter",
            "e.key === 'Enter' && (e.metaKey || e.ctrlKey)",
            "SubmitReview",
        ),
        (
            "ctrl-enter",
            "e.key === 'Enter' && (e.metaKey || e.ctrlKey)",
            "SubmitReview",
        ),
    ];

    #[test]
    fn page_shortcut_conditions_are_in_the_chat_page() {
        for (key, condition, command) in PAGE_SHORTCUTS {
            assert!(
                CHAT.contains(condition),
                "Chat page condition changed: {condition}"
            );
            assert!(
                ICED_SHORTCUTS.contains(&(*key, *command)),
                "{key} {command}"
            );
        }
    }

    #[test]
    fn shortcut_table_equals_iced_source_inventory_without_extra_bindings() {
        let mut actual = iced_shortcuts()
            .iter()
            .map(|(k, a, _)| (k.to_string(), a.to_string()))
            .collect::<Vec<_>>();
        actual.sort();
        let frozen: Vec<_> = ICED_SHORTCUTS
            .iter()
            .map(|(k, a)| (k.to_string(), a.to_string()))
            .collect();
        assert_eq!(actual, frozen);
        assert!(
            !actual
                .iter()
                .any(|(_, a)| a == "NewTerminal" || a == "SearchPrev")
        );
        for absent in ["cmd-o", "cmd-w", "alt-shift-c", "alt-shift-x"] {
            assert!(!actual.iter().any(|(key, _)| key == absent));
        }
    }

    #[test]
    fn bindings_match_table_actions_contexts_and_index_payloads() {
        let bindings = key_bindings();
        assert_eq!(bindings.len(), iced_shortcuts().len());
        let mut unique = BTreeSet::new();
        for (binding, &(key, action, context)) in bindings.iter().zip(iced_shortcuts()) {
            assert_eq!(binding.action().name(), format!("gitterm_iced::{action}"));
            let expected = KeyBinding::new(key, Escape, context);
            assert_eq!(binding.keystrokes(), expected.keystrokes());
            assert_eq!(binding.predicate(), expected.predicate());
            assert!(
                unique.insert((key, context)),
                "Ambiguous binding: {key} {context:?}"
            );
            if let Some(digit) = key.chars().last().and_then(|c| c.to_digit(10)) {
                let index = digit.saturating_sub(1) as usize;
                let expected: Option<Box<dyn Action>> = match action {
                    "WorkspaceSelect" => Some(Box::new(WorkspaceSelect { index })),
                    "TabSelect" => Some(Box::new(TabSelect { index })),
                    "LaunchAgentPreset" => Some(Box::new(LaunchAgentPreset { index })),
                    "TaskChildLaunchPreset" => Some(Box::new(TaskChildLaunchPreset { index })),
                    _ => None,
                };
                if let Some(expected) = expected {
                    assert!(binding.action().partial_eq(expected.as_ref()));
                }
            }
        }
        // Plain navigation must remain focus-scoped; native OS/View accelerators
        // alone can be context-free. A menu declaration isn't a host handler.
        let globals: BTreeMap<_, _> = iced_shortcuts()
            .iter()
            .filter(|(_, _, c)| c.is_none())
            .map(|(k, a, _)| (*k, *a))
            .collect();
        assert_eq!(globals.len(), 10);
        for (key, _, context) in iced_shortcuts() {
            if !key.contains('-') || key.starts_with("alt-shift-") {
                assert!(context.is_some());
            }
        }
        for action in MISSING_HOST_ACTIONS {
            assert!(
                iced_shortcuts().iter().any(|(_, a, _)| a == action) || *action == "SetChatWidth",
                "Missing definition for host TODO {action}"
            );
        }
    }

    // The chat page's key handlers, which stay with assets/agent_chat.html:
    // a changed branch means the page part of the inventory needs a re-audit.
    #[test]
    fn page_dispatch_changes_require_a_shortcut_reaudit() {
        fn fingerprint(source: &str) -> u64 {
            packed(source)
                .bytes()
                .fold(0xcbf29ce484222325, |hash, byte| {
                    (hash ^ u64::from(byte)).wrapping_mul(0x100000001b3)
                })
        }
        assert_eq!(
            fingerprint(section(
                CHAT,
                "promptEl.addEventListener('keydown'",
                "function autoGrow()"
            )),
            0x20af18bc65fb59b3,
            "Re-audit the page shortcut inventory after changing its dispatch source"
        );
        assert_eq!(
            fingerprint(section(CHAT, "function slashKey(", "// ----")),
            0xe97e44b342556d1f,
            "Re-audit the page shortcut inventory after changing its dispatch source"
        );
        assert_eq!(
            fingerprint(section(
                CHAT,
                "function editingCommand(",
                "refreshComposer();"
            )),
            0xe11baea9bbbd717b,
            "Re-audit the page shortcut inventory after changing its dispatch source"
        );
    }

    #[test]
    fn menu_commands_and_payloads_match_iced_dispatch() {
        let menus = menus();
        let view = &menus[1];
        for (variable, item) in [
            ("increase_chat_font", &view.items[2]),
            ("decrease_chat_font", &view.items[3]),
            ("toggle_theme", &view.items[7]),
            ("toggle_terminal_log_mirroring", &view.items[8]),
            ("open_plans_viewer", &view.items[10]),
        ] {
            let MenuItem::Action { action, .. } = item else {
                panic!("Expected action")
            };
            assert_eq!(
                action.name(),
                format!("gitterm_iced::{}", iced_menu_event(variable))
            );
        }
        for (index, variables) in [
            (
                0,
                vec![
                    "increase_terminal_font",
                    "decrease_terminal_font",
                    "clear_terminal",
                ],
            ),
            (1, vec!["increase_ui_font", "decrease_ui_font"]),
        ] {
            let MenuItem::Submenu(menu) = &view.items[index] else {
                panic!("Expected submenu")
            };
            for (item, variable) in menu.items.iter().zip(variables) {
                let MenuItem::Action { action, .. } = item else {
                    panic!("Expected action")
                };
                assert_eq!(
                    action.name(),
                    format!("gitterm_iced::{}", iced_menu_event(variable))
                );
            }
        }
        let MenuItem::Submenu(widths) = &view.items[4] else {
            panic!("Expected width submenu")
        };
        for (item, width) in widths.items.iter().zip(ChatWidth::ALL) {
            let MenuItem::Action { action, .. } = item else {
                panic!("Expected width action")
            };
            assert!(action.partial_eq(&SetChatWidth { width }));
        }
        let MenuItem::Submenu(colors) = &view.items[5] else {
            panic!("Expected highlight submenu")
        };
        for (item, color) in colors.items.iter().zip(SelectionColor::ALL) {
            let MenuItem::Action { action, .. } = item else {
                panic!("Expected highlight action")
            };
            assert!(action.partial_eq(&SetSelectionColor { color }));
        }
        for (key, selection) in [
            ("j", FileSelection::Next),
            ("k", FileSelection::Previous),
            ("g", FileSelection::First),
            ("shift-g", FileSelection::Last),
        ] {
            let bindings = key_bindings();
            let index = iced_shortcuts()
                .iter()
                .position(|(k, action, _)| *k == key && *action == "FileSelectByIndex")
                .unwrap();
            assert!(
                bindings[index]
                    .action()
                    .partial_eq(&FileSelectByIndex { selection })
            );
        }
    }
}
