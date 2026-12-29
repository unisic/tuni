//! The window: a sidebar of projects, a strip of tabs, and the panes inside
//! them.
//!
//! The model of record for projects, tabs and panes lives in `tuni_core`; the
//! model of record for tab *order and selection* is the `AdwTabView`, which
//! already implements the rules kero wrote by hand — a new tab lands next to
//! the selected one, closing one falls to its neighbor, a drag reorders the
//! strip. Every change the view makes is reported back into the model, so the
//! project name, the directory a new shell starts in, and the session file to
//! come all read from one place. Nothing pushes the other way, which is why
//! there is no guard flag here and no way for the two to drift.
//!
//! Panes are the other way around, because no widget implements a niri layout:
//! the model decides, and [`TuniGrid`] renders whatever it says.

use std::cell::{Cell, RefCell};
use std::collections::{HashMap, HashSet, VecDeque};
use std::fmt::Write as _;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::time::Duration;

use adw::prelude::*;
use adw::subclass::prelude::*;
use gtk::gdk;
use gtk::gio;
use gtk::glib;

use tuni_core::panes::{Content, Edge, Layout, Pane};
use tuni_core::session::{History, PaneState, Snapshot};
use tuni_core::settings::{Appearance, HISTORY_LINE_LIMIT, NewTab, Settings};
use tuni_core::theme::{Rgb, Theme};
use tuni_core::workspace::{Group, Id, Project, Tab, Workspace};

use crate::browser::TuniBrowser;
use crate::diff::TuniDiff;
use crate::editor::TuniEditor;
use crate::find::TuniFind;
use crate::grid::{Message, TuniGrid};
use crate::hosts::TuniHosts;
use crate::notify;
use crate::palette;
use crate::panel::TuniPanel;
use crate::preferences;
use crate::remote::TuniRemote;
use crate::switcher::{Card, TuniSwitcher};
use crate::terminal::{Launch, TuniTerminal};

/// Sidebar width, and the range a narrow or a wide window may take it to. The
/// maximum is kero's own default width rather than a fraction of a wide screen:
/// a list of project names does not read better for being 400px of it, and a
/// split view sizes by fraction where kero's sidebar is dragged to a width and
/// remembers it.
const SIDEBAR_FRACTION: f64 = 0.2;
const SIDEBAR_MIN: i32 = 160;
const SIDEBAR_MAX: i32 = 220;

/// The Files and Git panel, on the other side. kero's default is 240; the
/// minimum is what its three pages measure at their narrowest.
const PANEL_FRACTION: f64 = 0.22;
const PANEL_MIN: i32 = 200;
const PANEL_MAX: i32 = 240;

/// Where a drag may take each of them instead. Wider on both ends than the
/// defaults above, which are what a window nobody has dragged should open at:
/// once someone has taken hold of the edge they have said what they want the
/// width to be, and the only widths worth refusing are the ones that leave the
/// sidebar unreadable or the work beside it too narrow to use.
const SIDEBAR_DRAG_MIN: f64 = 140.0;
const SIDEBAR_DRAG_MAX: f64 = 480.0;
const PANEL_DRAG_MIN: f64 = 180.0;
const PANEL_DRAG_MAX: f64 = 620.0;

/// How much of a sidebar's inner edge takes the pointer. Narrow enough to read
/// as an edge rather than a strip, wide enough to hit without aiming.
const GRIP: i32 = 5;

/// How often the panel re-reads the directories and the repository it is
/// showing. kero's own interval, and for the same reason: a watch on every open
/// directory is a descriptor per directory and a debounce to write, where a
/// read of what is already in the page cache costs nothing anyone can measure.
const PANEL_POLL_SECONDS: u32 = 2;

/// How often the session owner writes its shape down between closes: what a
/// crash can cost. A tick that finds nothing moved reads the file and writes
/// nothing.
const SESSION_AUTOSAVE_SECONDS: u32 = 30;

/// How long a host's on-connect snippet waits for the connection, and how often
/// it looks. Long enough for somebody to find a phone and type a code into it,
/// and each look is one `tcgetattr` on the pane's own terminal rather than
/// anything that asks ssh a question.
const CONNECT_INTERVAL: Duration = Duration::from_millis(250);
const CONNECT_TRIES: u32 = 240;

/// What an agent that has finished leaves on its tab and on its project's row.
/// The desktop's own exclamation, which every application here already uses for
/// "this wants you", rather than a mark of tuni's own that would have to be
/// learned.
const DONE_ICON: &str = "emblem-important-symbolic";

/// How many closed tabs a window can put back. Five is what a browser keeps and
/// as far as anybody reaches for from memory; the cost is the reason there is a
/// number at all, since each one holds up to `HISTORY_LINE_LIMIT` lines of
/// scrollback per pane it had.
const CLOSED_TABS: usize = 5;

/// A tab that has been closed, kept whole enough to open again: the same
/// snapshot the session file is made of, the scrollback its terminals were
/// holding, and the project it belonged to.
///
/// The shells are gone by the time this exists - closing a tab hangs them up -
/// so reopening starts new ones in the same layout, in the same directories,
/// with the output the old ones had replayed above the prompt. That is exactly
/// what restoring a session does, which is why it is the same machinery.
pub struct ClosedTab {
    project: Id,
    snapshot: tuni_core::session::TabSnapshot,
    history: History,
}

/// A dropped connection being dialled again, for the panes that were on it.
///
/// Kept per host rather than per pane because the panes on one shared
/// connection drop together, and each of them dialling would be as many
/// logins: one pane leads, and the rest attach to what it brings back.
#[derive(Default)]
pub struct Reconnect {
    /// Tries made so far, which is what the backoff reads.
    attempt: u32,
    /// Panes waiting for a connection to attach to, the next leader among them.
    panes: Vec<Id>,
    /// The next try, while one is scheduled.
    timer: Option<glib::SourceId>,
}

/// How often a reconnect waiting for the network looks again. Each look reads
/// one property the network monitor already keeps, so it asks nothing of
/// anyone, and the try it is waiting to make is not counted until it is made.
const OFFLINE_POLL: Duration = Duration::from_secs(5);

thread_local! {
    /// The tab a drag is carrying between strips: the window and project it
    /// left, and the model's record of it, which no project holds while it is
    /// in the air.
    ///
    /// `AdwTabView` detaches the page the moment the drag starts and attaches
    /// it again wherever it lands: the desktop, another window's strip, a
    /// sidebar row, or back where it came from when the drag is called off.
    /// The detach is the same signal a closed tab sends, so a tab in flight is
    /// parked here instead of being torn down, and the attach at the other end
    /// puts it back into a project. One slot rather than one per window: a
    /// pointer drags one tab at a time, and the attach happens in whichever
    /// window took it.
    /// Where it came from is kept as well as what it is, so the arrival can
    /// tell a move from a drag that was called off and put back.
    static IN_FLIGHT: RefCell<Option<(TuniWindow, Id, Tab)>> = const { RefCell::new(None) };

    /// Set while a whole project changes windows, so the attach of each of its
    /// pages keeps quiet: the toast speaks of a tab, and what moved is the
    /// project, whose row in the other sidebar is announcement enough.
    static MOVING_PROJECT: Cell<bool> = const { Cell::new(false) };

    /// The project a dragged tab was let go of over, and the window whose
    /// sidebar drew that row. Read by the `create-window` that follows every
    /// drop outside a strip, which answers with that project's strip instead
    /// of a new window's.
    static DROPPED_ON: RefCell<Option<(TuniWindow, Id)>> = const { RefCell::new(None) };

    /// Whether the page about to be attached was let go of outside a strip.
    ///
    /// Such a drop names a project rather than a place in one, and libadwaita
    /// attaches it at index 0 because a window it asked to have made would have
    /// nothing else in it. A project that does gets the tab at the end, where a
    /// new tab goes and where the menu's "Move to Project" puts it.
    static DROPPED_OUTSIDE: Cell<bool> = const { Cell::new(false) };

    /// The tab drag [`TuniWindow::watch_tab_drags`] has already hooked. A drag
    /// enters a window again every time it comes back over one, and two hooks
    /// on one drag would make two windows of one tab.
    static HOOKED: glib::WeakRef<gdk::Drag> = glib::WeakRef::new();
}

/// A project row in flight: the project and the window its sidebar is in,
/// which may not be the one it is let go of over. In-process only, as a
/// dragged tab is; there is nothing to say to another application.
#[derive(Clone, glib::Boxed)]
#[boxed_type(name = "TuniDraggedProject")]
struct DraggedProject {
    window: glib::WeakRef<TuniWindow>,
    project: Id,
}

/// What a Find command found to act on. The bar over a terminal belongs to the
/// window and is handed the terminal it is pointing at; a file pane carries its
/// own search inside GtkSourceView.
enum Search {
    Terminal(TuniFind, TuniTerminal),
    Editor(TuniEditor),
}

/// Words a command is also found by, past its name: the one a person reaches
/// for first is not always the one the menu uses, and kero's palette answers
/// to both.
const KEYWORDS: &[(&str, &str)] = &[
    ("win.settings", "settings options configuration"),
    ("win.new-connection", "ssh host remote server"),
    ("win.broadcast", "synchronize input all panes"),
    ("win.split-right", "vertical pane"),
    ("win.split-down", "horizontal pane"),
    ("win.zoom-pane", "maximize fullscreen"),
    ("win.equalize-panes", "balance even resize"),
    ("win.clear-terminal", "reset cls"),
    ("win.reopen-tab", "undo restore"),
    ("win.jump-attention", "notification agent unread done"),
    ("win.toggle-sidebar", "projects hide show"),
    ("win.toggle-panel", "files git info hide show"),
    ("win.find", "search"),
    ("win.keys", "ssh-keygen public copy-id"),
    ("win.check-updates", "upgrade version"),
    ("win.new-worktree-tab", "git branch agent checkout"),
];

/// The settings pages, for the palette to open on the one a word lives on:
/// its title, the page's name in the dialog, its icon, and what is on it.
const SETTINGS_PAGES: &[(&str, &str, &str, &str)] = &[
    (
        "Appearance Preferences",
        "appearance",
        "applications-graphics-symbolic",
        "settings theme dark light colors tab bar unfocused panes dim focus follows mouse padding background opacity blur",
    ),
    (
        "Terminal Preferences",
        "terminal",
        "utilities-terminal-symbolic",
        "settings font family size ligatures line spacing cursor blink copy on select mouse reporting bell scrollback wrap",
    ),
    (
        "Session Preferences",
        "session",
        "document-open-recent-symbolic",
        "settings shell command new tabs directory restore last session working directories output updates discord",
    ),
    (
        "Shortcut Preferences",
        "shortcuts",
        "input-keyboard-symbolic",
        "settings keys keybindings keyboard accelerators hotkeys",
    ),
    (
        "AI Agent Preferences",
        "agents",
        "applications-engineering-symbolic",
        "settings claude codex opencode pi usage plan limits spin mark notification bell",
    ),
];

/// What the palette lists before the projects and terminals: the window's own
/// actions, by the name a person would search for, with the keys that do the
/// same thing so the palette teaches them. The shortcuts repeat `ACCELS` in
/// main.rs, spelled the way a keycap is rather than the way GTK parses one.
const COMMANDS: &[(&str, &str, Option<&str>, &str)] = &[
    (
        "New Tab",
        "tab-new-symbolic",
        Some("Ctrl+Shift+T"),
        "win.new-tab",
    ),
    (
        "Reopen Closed Tab",
        "edit-undo-symbolic",
        Some("Ctrl+Shift+R"),
        "win.reopen-tab",
    ),
    (
        "Go to What Needs You",
        DONE_ICON,
        Some("Ctrl+Shift+J"),
        "win.jump-attention",
    ),
    (
        "New Connection",
        "network-server-symbolic",
        Some("Ctrl+Shift+O"),
        "win.new-connection",
    ),
    (
        "Broadcast Typing to Every Pane",
        "send-to-symbolic",
        Some("Ctrl+Alt+I"),
        "win.broadcast",
    ),
    (
        "New Project",
        "folder-new-symbolic",
        Some("Ctrl+Shift+N"),
        "win.new-project",
    ),
    ("New Window", "window-new-symbolic", None, "win.new-window"),
    (
        "New Tab in Worktree",
        "tuni-git-symbolic",
        None,
        "win.new-worktree-tab",
    ),
    (
        "Split Right",
        "view-right-pane-symbolic",
        Some("Ctrl+Shift+D"),
        "win.split-right",
    ),
    (
        "Split Down",
        "view-bottom-pane-symbolic",
        Some("Ctrl+Shift+E"),
        "win.split-down",
    ),
    (
        "Close Pane",
        "window-close-symbolic",
        Some("Ctrl+Shift+W"),
        "win.close-pane",
    ),
    (
        "Zoom Pane",
        "view-fullscreen-symbolic",
        Some("Ctrl+Shift+Enter"),
        "win.zoom-pane",
    ),
    (
        "Equalize Panes",
        "view-grid-symbolic",
        Some("Ctrl+Alt+="),
        "win.equalize-panes",
    ),
    (
        "Next Tab",
        "go-next-symbolic",
        Some("Ctrl+Page Down"),
        "win.next-tab",
    ),
    (
        "Previous Tab",
        "go-previous-symbolic",
        Some("Ctrl+Page Up"),
        "win.previous-tab",
    ),
    (
        "Rename Tab",
        "document-edit-symbolic",
        None,
        "win.tab-rename",
    ),
    ("Close Tab", "window-close-symbolic", None, "win.tab-close"),
    (
        "Find",
        "edit-find-symbolic",
        Some("Ctrl+Shift+F"),
        "win.find",
    ),
    ("Find Next", "go-down-symbolic", Some("F3"), "win.find-next"),
    (
        "Find Previous",
        "go-up-symbolic",
        Some("Shift+F3"),
        "win.find-previous",
    ),
    (
        "Find and Replace",
        "edit-find-replace-symbolic",
        Some("Ctrl+Shift+H"),
        "win.find-replace",
    ),
    (
        "Use Selection for Find",
        "edit-select-all-symbolic",
        None,
        "win.use-selection-for-find",
    ),
    (
        "Clear Terminal",
        "edit-clear-all-symbolic",
        Some("Ctrl+Shift+K"),
        "win.clear-terminal",
    ),
    (
        "Previous Prompt",
        "go-up-symbolic",
        Some("Ctrl+Shift+Page Up"),
        "win.previous-prompt",
    ),
    (
        "Next Prompt",
        "go-down-symbolic",
        Some("Ctrl+Shift+Page Down"),
        "win.next-prompt",
    ),
    (
        "Save File",
        "media-floppy-symbolic",
        Some("Ctrl+S"),
        "win.save-file",
    ),
    (
        "Toggle Sidebar",
        "sidebar-show-symbolic",
        Some("F9"),
        "win.toggle-sidebar",
    ),
    (
        "Toggle Panel",
        "sidebar-show-right-symbolic",
        Some("Ctrl+Shift+B"),
        "win.toggle-panel",
    ),
    ("Show Files", "folder-symbolic", None, "win.show-files"),
    (
        "Show Git",
        "tuni-git-symbolic",
        Some("Ctrl+Shift+G"),
        "win.show-git",
    ),
    (
        "Show Info",
        "dialog-information-symbolic",
        Some("Ctrl+Shift+I"),
        "win.show-info",
    ),
    (
        "Toggle Mouse Reporting",
        "input-mouse-symbolic",
        Some("Ctrl+Shift+M"),
        "win.toggle-mouse-reporting",
    ),
    ("Snippets", "text-x-generic-symbolic", None, "win.snippets"),
    ("SSH Keys", "dialog-password-symbolic", None, "win.keys"),
    (
        "Preferences",
        "preferences-system-symbolic",
        Some("Ctrl+,"),
        "win.settings",
    ),
    (
        "Check for Updates",
        "software-update-available-symbolic",
        None,
        "win.check-updates",
    ),
    ("About Tuni", "help-about-symbolic", None, "win.about"),
];

mod imp {
    use super::{
        Cell, ClosedTab, HashMap, HashSet, Id, PathBuf, Reconnect, RefCell, Settings, TuniBrowser,
        TuniDiff, TuniEditor, TuniFind, TuniGrid, TuniHosts, TuniPanel, TuniRemote, TuniSwitcher,
        TuniTerminal, VecDeque, Workspace, gio, glib,
    };
    use adw::subclass::prelude::*;
    use gtk::prelude::WidgetExt;

    #[derive(Default)]
    pub struct TuniWindow {
        pub workspace: RefCell<Workspace>,
        /// One terminal per pane, by pane id.
        pub terminals: RefCell<HashMap<Id, TuniTerminal>>,
        /// One editor per pane holding a file, by pane id. A pane is in one map
        /// or the other, never in both.
        pub editors: RefCell<HashMap<Id, TuniEditor>>,
        /// One diff per pane showing what changed in a file, by pane id.
        pub diffs: RefCell<HashMap<Id, TuniDiff>>,
        /// The bar an ssh pane wears above its terminal, by pane id. The
        /// terminal underneath is in `terminals` like any other, since it is
        /// one: only what the grid draws differs.
        pub remotes: RefCell<HashMap<Id, TuniRemote>>,
        /// Text to type into an ssh pane once it has connected, in place of
        /// the host's own on-connect snippet, by pane id. Put there by running
        /// a snippet on several hosts, and taken out when the pane starts or
        /// closes, whichever is first.
        pub due: RefCell<HashMap<Id, String>>,
        /// Dropped connections being dialled again, by host alias. Bounded by
        /// the hosts the window has panes on, and each entry by its panes.
        pub reconnects: RefCell<HashMap<String, Reconnect>>,
        /// One host list per pane showing one, by pane id.
        pub hosts: RefCell<HashMap<Id, TuniHosts>>,
        /// One file browser per pane showing a host's files, by pane id.
        pub browsers: RefCell<HashMap<Id, TuniBrowser>>,
        /// One layout of panes per tab, by tab id.
        pub grids: RefCell<HashMap<Id, TuniGrid>>,
        /// The strip entry each tab was given, by tab id.
        pub pages: RefCell<HashMap<Id, adw::TabPage>>,
        /// One tab strip per project, by project id.
        pub views: RefCell<HashMap<Id, adw::TabView>>,
        pub settings: RefCell<Settings>,
        /// Scrollback waiting for the shell it belongs to, by pane id. Emptied
        /// one pane at a time as the restored shells start.
        pub pending_history: RefCell<HashMap<Id, String>>,
        /// Where the cursor was in each restored file pane, by pane id, until
        /// its editor exists to be told.
        pub pending_cursors: RefCell<HashMap<Id, usize>>,
        /// The size and time each copy of a remote file had on the far end
        /// when it was last fetched or sent, by copy, which is what the next
        /// save checks nobody has changed it since. One entry per remote file
        /// edited in this run.
        pub remote_seen: RefCell<HashMap<PathBuf, (u64, u64)>>,
        /// The copies on their way back, and whether another save landed while
        /// one was, which sends again once it is there. Two sends of one file
        /// at once would race to the rename.
        pub uploading: RefCell<HashMap<PathBuf, bool>>,
        /// The copies saved here and not yet taken by the far end: refused as
        /// changed there, or lost on the way. Opening one again shows the copy
        /// rather than fetching over it, which would throw the edit away
        /// after the dialog said it was kept. Bounded like `remote_seen`.
        pub unsent: RefCell<HashSet<PathBuf>>,
        /// The "Move to Project" part of every tab's context menu, filled in
        /// as the menu opens. One `GMenu` shared by every strip in the window,
        /// because `AdwTabBox` builds its popover from the model once and
        /// keeps it: a list that changes with the projects has to change in
        /// place rather than by handing over another model.
        pub tab_move: RefCell<Option<gio::Menu>>,
        /// The tabs this window has closed, oldest first, capped at
        /// [`CLOSED_TABS`](super::CLOSED_TABS). Per window rather than per
        /// application: the tab goes back where it was, and where it was is a
        /// project in this window.
        pub closed: RefCell<VecDeque<ClosedTab>>,
        /// Set once the window has been allowed to close, so the unsaved-work
        /// question is asked once rather than every time the answer is acted
        /// on.
        pub closing: Cell<bool>,
        /// Whether this window is the one the saved session belongs to. The
        /// window the application opens with is; a second window opened beside
        /// it is not, so closing either one cannot overwrite the other's work
        /// with its own.
        pub session_owner: Cell<bool>,

        pub split: RefCell<Option<adw::OverlaySplitView>>,
        /// One overlay above the split raises every toast, so a copy
        /// confirmation shows no matter which pane did the copying.
        pub toasts: RefCell<Option<adw::ToastOverlay>>,
        pub sidebar: RefCell<Option<gtk::ListBox>>,
        /// The Files and Git panel, and the split it lives in, on the other
        /// side.
        pub panel: RefCell<Option<adw::OverlaySplitView>>,
        pub panel_view: RefCell<Option<TuniPanel>>,
        /// The panel's re-read poll, alive only while the panel is showing.
        pub panel_timer: RefCell<Option<glib::SourceId>>,
        /// Project name labels, by project.
        pub labels: RefCell<HashMap<Id, gtk::Label>>,
        /// The sidebar row of each project whose group is not folded away.
        /// Group headings are rows too, but stand for no project.
        pub rows: RefCell<HashMap<Id, gtk::ListBoxRow>>,
        /// Shared context menu for the sidebar rows, parented once.
        pub row_menu: RefCell<Option<gtk::PopoverMenu>>,
        /// The rules that paint the groups' colors, rewritten with the sidebar
        /// so there is one per group rather than one per color ever picked,
        /// and the text last written, so an unchanged set restyles nothing.
        pub tints: gtk::CssProvider,
        pub tint_css: RefCell<String>,
        /// The sidebar's foot, counting the tabs that want a look, and the
        /// words on it.
        pub attention: RefCell<Option<(gtk::Revealer, adw::ButtonContent)>>,
        /// Stack of tab strips, one page per project.
        pub stack: RefCell<Option<gtk::Stack>>,
        /// Tab strips, or the empty state when there is nothing to show.
        pub content: RefCell<Option<gtk::Stack>>,
        /// The find bar floating over them.
        pub find: RefCell<Option<TuniFind>>,
        /// The tab switcher, floating over them too.
        pub switcher: RefCell<Option<TuniSwitcher>>,
        /// Tabs in the order they were last worked in, most recent first, which
        /// is the order the switcher walks. Every project's tabs are in the one
        /// list; the switcher takes the ones belonging to the project in front.
        pub recent: RefCell<Vec<Id>>,
        pub status: RefCell<Option<adw::StatusPage>>,
        pub status_button: RefCell<Option<gtk::Button>>,
        pub tab_bar: RefCell<Option<adw::TabBar>>,
        pub title: RefCell<Option<adw::WindowTitle>>,

        /// Panes whose coding agent is working, each with the tab and project
        /// it sits in. Keyed by pane rather than counted per tab because two
        /// agents in one tab finish at their own times, and the pane that just
        /// finished has to be the only thing removed.
        pub working: RefCell<HashMap<Id, (Id, Id)>>,
        /// Panes whose agent has finished a turn nobody has looked at yet, the
        /// same way round as `working`. An answer waiting in a tab that is not
        /// on screen is the other half of the question the spinner asks, and
        /// the mark clears the moment the tab is selected.
        pub finished: RefCell<HashMap<Id, (Id, Id)>>,
        /// The spinner on each sidebar row, by project id. Built with the row
        /// and hidden, since a project with nothing thinking is the usual case.
        /// AdwSpinner rather than GtkSpinner: the tab strip draws the first for
        /// a loading page, and the second is a ring of separate spokes, so the
        /// two sat side by side saying the same thing in two different hands.
        pub spinners: RefCell<HashMap<Id, adw::Spinner>>,
        /// The folder image on each sidebar row, which the spinner stands in
        /// for while the project is busy and which becomes an exclamation once
        /// an agent in it has finished. One widget in one slot, so the row is
        /// the same width in all three states and the name never shifts.
        pub icons: RefCell<HashMap<Id, gtk::Image>>,
        /// The same slot, for a project whose icon is an emoji: a themed icon
        /// is drawn by GtkImage and an emoji is text, and no one widget draws
        /// both. Only one of the two is ever visible, and a project that never
        /// picked an emoji leaves this one empty and hidden for good.
        pub emoji: RefCell<HashMap<Id, gtk::Label>>,
        /// The banner that says typing goes to every pane in the tab. One per
        /// window, showing whatever the tab in front is doing.
        pub banner: RefCell<Option<adw::Banner>>,

        /// The tab whose context menu is open, if any.
        pub menu_page: RefCell<Option<adw::TabPage>>,
        /// Set while the sidebar's selection is being written from the model,
        /// so the row-selected handler does not answer its own echo.
        pub selecting: Cell<bool>,
    }

    #[glib::object_subclass]
    impl ObjectSubclass for TuniWindow {
        const NAME: &'static str = "TuniWindow";
        type Type = super::TuniWindow;
        type ParentType = adw::ApplicationWindow;
    }

    impl ObjectImpl for TuniWindow {
        fn constructed(&self) {
            self.parent_constructed();
            crate::debug::born("TuniWindow");
            let obj = self.obj();
            obj.build_ui();
            crate::debug::mark("  build_ui");
            obj.install_actions();
            obj.install_switcher();
            obj.watch_tab_drags();
            obj.watch_appearance();
        }

        fn dispose(&self) {
            // A popover is parented rather than packed, so it has to be taken
            // off its parent by hand or the widget dies with a child left.
            if let Some(menu) = self.row_menu.take() {
                menu.unparent();
            }
        }
    }

    impl Drop for TuniWindow {
        fn drop(&mut self) {
            crate::debug::died("TuniWindow");
        }
    }

    impl WidgetImpl for TuniWindow {}

    impl WindowImpl for TuniWindow {
        fn close_request(&self) -> glib::Propagation {
            // A file with unsaved work in it is the one thing worth stopping a
            // close for; everything else here can be rebuilt from the session.
            if !self.closing.get() && self.obj().ask_about_unsaved() {
                return glib::Propagation::Stop;
            }
            // Written before the shells are hung up: the scrollback is read out
            // of the live terminals, and a terminal that has been shut down has
            // nothing left to read.
            // Marked first, so an autosave tick between here and the window
            // going away cannot write the shape alone over this save.
            self.closing.set(true);
            self.obj().save_session(true);
            self.obj().hang_up();
            // Hang up every shell before the widgets go, so the closing window
            // does not race the reader threads.
            for terminal in self.terminals.borrow().values() {
                terminal.shutdown();
            }
            self.parent_close_request()
        }
    }

    impl ApplicationWindowImpl for TuniWindow {}
    impl AdwApplicationWindowImpl for TuniWindow {}
}

glib::wrapper! {
    pub struct TuniWindow(ObjectSubclass<imp::TuniWindow>)
        @extends adw::ApplicationWindow, gtk::ApplicationWindow, gtk::Window, gtk::Widget,
        @implements gio::ActionGroup, gio::ActionMap, gtk::Accessible, gtk::Buildable,
                    gtk::ConstraintTarget, gtk::Native, gtk::Root, gtk::ShortcutManager;
}

impl TuniWindow {
    #[must_use]
    pub fn new(app: &adw::Application, settings: Settings) -> Self {
        let window = Self::without_content(app, settings);
        window.attach_content();
        window
    }

    /// The window [`Self::new`] builds, with its content not in it yet.
    ///
    /// The content is what waits for the icon theme. Putting it in the window
    /// roots the header bar, whose window buttons look up the application's
    /// icon, and that lookup waits for the theme GTK began loading on a thread
    /// in `adw::init`: with a big theme, some 165 ms on the main thread with
    /// nothing else allowed to happen. Projects and their shells can be opened
    /// on a window without it, so the first window opens them first and
    /// attaches the content after.
    #[must_use]
    pub fn without_content(app: &adw::Application, settings: Settings) -> Self {
        let window: Self = glib::Object::builder()
            .property("application", app)
            .property("default-width", 1100)
            .property("default-height", 700)
            .build();
        // The widgets were built by `constructed`, before there were any
        // settings to build them from, so the ones a widget holds a copy of are
        // handed over here rather than read during construction.
        let imp = window.imp();
        if let Some(bar) = imp.tab_bar.borrow().as_ref() {
            bar.set_autohide(settings.auto_hide_tab_bar);
        }
        imp.settings.replace(settings);
        // `constructed` painted the chrome before there were any settings to
        // paint it from, so it is repainted here rather than at the first theme
        // change the desktop happens to send.
        let opacity = imp.settings.borrow().terminal.background_opacity;
        apply_chrome(&window.theme(), opacity);
        crate::grid::apply_veil(imp.settings.borrow().unfocused_split_opacity);
        // There is no surface to ask about until the window is realized, and
        // the setting was read before there was a window at all. The blurred
        // region is the window's own rectangle, so it is asked for again every
        // time the window is laid out at a new size.
        window.connect_realize(|window| {
            let on = window.imp().settings.borrow().background_blur;
            crate::blur::apply(window, on);
            if let Some(surface) = window.surface() {
                surface.connect_layout(glib::clone!(
                    #[weak]
                    window,
                    move |_, _, _| {
                        let on = window.imp().settings.borrow().background_blur;
                        crate::blur::apply(&window, on);
                    }
                ));
            }
        });
        window.connect_unrealize(crate::blur::forget);
        // Outside COPR and the AUR nothing on the machine notices a release,
        // so the window asks once itself. It is the last thing
        // `new` does and it answers on another thread, so a slow network
        // delays no part of the first frame.
        if window.imp().settings.borrow().check_updates {
            window.check_updates(false);
        }
        if let Some(application) = window.application() {
            let on = window.imp().settings.borrow().remote_control;
            crate::control::sync(&application, on);
        }
        window
    }

    /// Puts the content in the window, and the keyboard on the focused pane: a
    /// shell started before there was content to root it had nowhere to take
    /// the focus.
    pub fn attach_content(&self) {
        // Realizing is what creates the renderer, which on Vulkan opens every
        // installed driver in turn, some 35 ms. The content waits for the icon
        // theme, so realizing first runs the two side by side instead of
        // leaving the renderer to `present`. It waits until here because GTK
        // gives the surface its app id, the thing a desktop matches to the
        // .desktop entry, only to a window that has its application when it is
        // realized, and that property is set after `constructed`.
        WidgetExt::realize(self);
        let toasts = self.imp().toasts.borrow().clone();
        self.set_content(toasts.as_ref());
        self.focus_pane();
    }

    /// Says this window owns the saved session: it is the one restored at
    /// startup, and the only one that writes the session file back.
    pub fn own_session(&self) {
        self.imp().session_owner.set(true);
        if !tuni_core::session::enabled() {
            return;
        }
        // Written at close, and every half minute in between: a window that
        // crashed, or was killed with the session, would otherwise come back
        // as it was at the last clean close, hours of projects behind.
        glib::timeout_add_seconds_local(
            SESSION_AUTOSAVE_SECONDS,
            glib::clone!(
                #[weak(rename_to = this)]
                self,
                #[upgrade_or]
                glib::ControlFlow::Break,
                move || {
                    if this.imp().closing.get() {
                        return glib::ControlFlow::Break;
                    }
                    this.save_session(false);
                    glib::ControlFlow::Continue
                }
            ),
        );
    }

    /// Opens another window on the same application, with the settings this one
    /// is running under.
    ///
    /// It starts on an empty project rather than on a copy of this window's:
    /// two windows showing the same shells is not something a PTY can do, and
    /// the second window is for the work that does not fit beside the first.
    /// Only the window that opened with the session saves one, so whichever
    /// closes last cannot overwrite the other.
    ///
    /// Handed back rather than only shown, because a launch from the desktop
    /// has an activation token to give it before it comes to the front.
    pub(crate) fn open_window(&self) -> Option<Self> {
        let app = self.application().and_downcast::<adw::Application>()?;
        let window = Self::new(&app, self.imp().settings.borrow().clone());
        glib::idle_add_local_once(glib::clone!(
            #[weak]
            window,
            move || {
                window.open_project();
            }
        ));
        Some(window)
    }

    // --- construction ------------------------------------------------------

    fn build_ui(&self) {
        let imp = self.imp();
        crate::debug::mark("   build_ui begin");
        load_css();
        gtk::style_context_add_provider_for_display(
            &WidgetExt::display(self),
            &imp.tints,
            gtk::STYLE_PROVIDER_PRIORITY_APPLICATION,
        );
        crate::editor::apply_font(&imp.settings.borrow().terminal);
        crate::diff::apply_colors(&self.theme());

        let sidebar = gtk::ListBox::new();
        // Several at once, as a browser's tab strip allows: Shift extends,
        // Ctrl adds, and the row menu then acts on all of them. The list's
        // own click handling does that, but only once a click is not an
        // activation: activate-on-single-click, the default, adds every
        // clicked row to the selection and reads no modifier at all.
        sidebar.set_selection_mode(gtk::SelectionMode::Multiple);
        sidebar.set_activate_on_single_click(false);
        sidebar.add_css_class("navigation-sidebar");
        sidebar.connect_row_selected(glib::clone!(
            #[weak(rename_to = this)]
            self,
            move |_, row| {
                if this.imp().selecting.get() {
                    return;
                }
                if let Some(id) = row.and_then(|row| this.project_of_row(row)) {
                    this.select_project(id);
                }
            }
        ));

        let row_menu = gtk::PopoverMenu::from_model(None::<&gio::Menu>);
        row_menu.set_has_arrow(false);
        row_menu.set_halign(gtk::Align::Start);
        row_menu.set_parent(&sidebar);

        // Under the last project, where the row it creates will appear — but
        // outside the scroller, so a list long enough to scroll cannot carry
        // the button out of the window: the scroller below takes its natural
        // height and no more, which leaves the button hugging the last row
        // until there is no room left, and pinned to the bottom edge after.
        let new_project = gtk::Button::builder()
            .child(
                // Start-aligned inside a full-width button, so the button is
                // as wide as the project rows above it and reads as one more.
                &adw::ButtonContent::builder()
                    .icon_name("list-add-symbolic")
                    .label("New Project")
                    .halign(gtk::Align::Start)
                    .build(),
            )
            .tooltip_text("New Project (Ctrl+Shift+N)")
            .action_name("win.new-project")
            .build();
        new_project.add_css_class("flat");
        new_project.set_margin_start(6);
        new_project.set_margin_end(6);
        new_project.set_margin_top(3);
        new_project.set_margin_bottom(3);
        let scroller = gtk::ScrolledWindow::builder()
            .hscrollbar_policy(gtk::PolicyType::Never)
            .propagate_natural_height(true)
            .child(&sidebar)
            .build();
        // At the foot, as kero has it: how many tabs want a look, as a button
        // that goes to the next of them. Slid in rather than shown, so a count
        // appearing in the corner of an eye reads as news and not as a jolt,
        // and nothing at all while nothing does.
        let attention_label = adw::ButtonContent::builder()
            .icon_name(DONE_ICON)
            .halign(gtk::Align::Start)
            .build();
        let attention_button = gtk::Button::builder()
            .child(&attention_label)
            .tooltip_text("Go to It (Ctrl+Shift+J)")
            .action_name("win.jump-attention")
            .build();
        attention_button.add_css_class("flat");
        attention_button.add_css_class("accent");
        attention_button.set_margin_start(6);
        attention_button.set_margin_end(6);
        attention_button.set_margin_bottom(6);
        let attention = gtk::Revealer::builder()
            .transition_type(gtk::RevealerTransitionType::SlideUp)
            .transition_duration(200)
            .reveal_child(false)
            .vexpand(true)
            .valign(gtk::Align::End)
            .child(&attention_button)
            .build();
        imp.attention
            .replace(Some((attention.clone(), attention_label)));

        // The sidebar's empty foot moves the window, as the header above it
        // does: on a tall window it is most of the sidebar, and the nearest
        // thing to grab.
        let foot = gtk::WindowHandle::builder()
            .vexpand(true)
            .child(&attention)
            .build();

        let column = gtk::Box::new(gtk::Orientation::Vertical, 0);
        column.append(&scroller);
        column.append(&new_project);
        column.append(&foot);
        // A folder dropped anywhere on the sidebar opens as a project, the
        // way `tuni <folder>` does; a file in the same drop is passed over.
        column.add_css_class("tuni-sidebar-drop");
        let folders = gtk::DropTarget::new(gdk::FileList::static_type(), gdk::DragAction::COPY);
        folders.connect_drop(glib::clone!(
            #[weak(rename_to = this)]
            self,
            #[upgrade_or]
            false,
            move |_, value, _, _| {
                let Ok(files) = value.get::<gdk::FileList>() else {
                    return false;
                };
                let folders: Vec<PathBuf> = files
                    .files()
                    .iter()
                    .filter_map(gio::File::path)
                    .filter(|path| path.is_dir())
                    .collect();
                for folder in &folders {
                    this.open_project_in(Some(folder));
                }
                !folders.is_empty()
            }
        ));
        column.add_controller(folders);
        // A project row let go of under the last row goes to the foot, loose,
        // as a tab dragged past the end of a strip does: a row of this
        // window's, or one carried over from another window's sidebar.
        let projects = gtk::DropTarget::new(DraggedProject::static_type(), gdk::DragAction::MOVE);
        projects.connect_drop(glib::clone!(
            #[weak(rename_to = this)]
            self,
            #[upgrade_or]
            false,
            move |_, value, _, _| {
                let Ok(dragged) = value.get::<DraggedProject>() else {
                    return false;
                };
                this.take_dropped_project(&dragged, None);
                true
            }
        ));
        column.add_controller(projects);

        let sidebar_header = adw::HeaderBar::builder()
            .show_end_title_buttons(false)
            .title_widget(&adw::WindowTitle::new("Projects", ""))
            .build();
        drop_window_icon(&sidebar_header);
        let sidebar_view = adw::ToolbarView::new();
        sidebar_view.add_top_bar(&sidebar_header);
        sidebar_view.set_content(Some(&column));

        // --- content

        let title = adw::WindowTitle::new("Tuni", "");
        let toggle = gtk::ToggleButton::builder()
            .icon_name("sidebar-show-symbolic")
            .tooltip_text("Toggle Sidebar (F9)")
            .build();
        let header = adw::HeaderBar::builder()
            .show_start_title_buttons(false)
            .title_widget(&title)
            .build();
        drop_window_icon(&header);
        header.pack_start(&toggle);

        let menu = gtk::MenuButton::builder()
            .icon_name("open-menu-symbolic")
            .tooltip_text("Main Menu")
            .primary(true)
            .build();
        // Built as it first opens, F10 included, since GTK calls this before
        // any popup: a popover menu that may never be opened is half a MiB of
        // a window's PSS. The button stays sensitive and announces its popup
        // with no model yet, which is GTK's own rule for a button given this.
        menu.set_create_popup_func(|menu| {
            if menu.menu_model().is_none() {
                menu.set_menu_model(Some(&main_menu()));
            }
        });
        header.pack_end(&menu);

        let show_files = gtk::ToggleButton::builder()
            .icon_name("view-list-symbolic")
            .tooltip_text("Files and Git (Ctrl+Shift+B)")
            .build();
        header.pack_end(&show_files);

        let stack = gtk::Stack::new();
        stack.set_hexpand(true);
        stack.set_vexpand(true);

        // The empty state joins it the first time there is nothing to show:
        // see `empty_state`.
        let content_stack = gtk::Stack::new();
        content_stack.add_named(&stack, Some("tabs"));

        // The find bar floats over whichever pane is showing rather than living
        // inside one: a pane's widgets are rebuilt whenever the layout changes
        // shape, and a bar parented there would go with them. It and the tab
        // switcher join the overlay when first wanted: see `find_bar`.
        let content_overlay = gtk::Overlay::new();
        content_overlay.set_child(Some(&content_stack));

        // Split, so the "+" every tab strip has is also the way to a host: the
        // arrow holds the hosts connected to last and the whole list under
        // them, and the button half still does what a "+" does.
        let recent_hosts = Rc::new(RecentHosts::default());
        let connections = gio::Menu::new();
        connections.append_section(None, &recent_hosts.menu);
        let all_hosts = gio::Menu::new();
        all_hosts.append(Some("New Connection"), Some("win.new-connection"));
        connections.append_section(None, &all_hosts);
        let connections = gtk::PopoverMenu::from_model(Some(&connections));
        connections.connect_show(glib::clone!(
            #[strong]
            recent_hosts,
            move |_| recent_hosts.refill()
        ));
        recent_hosts.refill();
        let new_tab = adw::SplitButton::builder()
            .icon_name("tab-new-symbolic")
            .tooltip_text("New Tab (Ctrl+Shift+T)")
            .dropdown_tooltip("Connect to a Host")
            .action_name("win.new-tab")
            .popover(&connections)
            .build();
        new_tab.add_css_class("flat");
        // Autohide is a setting, and settings arrive after construction; see
        // `TuniWindow::new`.
        let tab_bar = adw::TabBar::builder()
            .autohide(false)
            .expand_tabs(false)
            .end_action_widget(&new_tab)
            .build();
        // A mouse wheel over the strip moves through the tabs, the way a Qt tab
        // bar does everywhere else on a KDE desktop, rather than sliding a strip
        // that usually has nothing to slide. The capture phase, so the wheel
        // gets here before `AdwTabBox`, which would scroll with it. A wheel
        // only: a touchpad reports pixels, and a tab per pixel would race
        // through all of them, so a swipe still slides the strip. Discrete, so
        // a free-spinning wheel reporting fractions of a notch turns one tab
        // per notch, and no wrap at the ends, so a hard spin stops on the last
        // tab instead of cycling.
        let wheel = gtk::EventControllerScroll::new(
            gtk::EventControllerScrollFlags::VERTICAL | gtk::EventControllerScrollFlags::DISCRETE,
        );
        wheel.set_propagation_phase(gtk::PropagationPhase::Capture);
        wheel.connect_scroll(|wheel, _, dy| {
            let view = wheel
                .widget()
                .and_downcast::<adw::TabBar>()
                .and_then(|bar| bar.view());
            let Some(view) = view.filter(|_| wheel.unit() == gdk::ScrollUnit::Wheel) else {
                return glib::Propagation::Proceed;
            };
            for _ in 0..dy.abs() as u32 {
                let moved = if dy > 0.0 {
                    view.select_next_page()
                } else {
                    view.select_previous_page()
                };
                if !moved {
                    break;
                }
            }
            glib::Propagation::Stop
        });
        tab_bar.add_controller(wheel);

        // --- the Files and Git panel, on the far side of the terminals

        // Empty until it first opens: see `build_panel`.
        let panel_view = TuniPanel::new();
        // The tab strip belongs to the terminals, so it stops where they do:
        // stretched over the panel it would name tabs for a column that shows
        // the same three pages whichever tab is in front.
        // Typing into four shells at once is not a thing to discover by the
        // output, so it is said in the one place nothing else writes, under the
        // strip and above the panes, with the way out on it.
        let banner = adw::Banner::builder()
            .title("Typing goes to every pane in this tab")
            .button_label("Stop")
            .revealed(false)
            .build();
        banner.connect_button_clicked(glib::clone!(
            #[weak(rename_to = this)]
            self,
            move |_| this.toggle_broadcast()
        ));

        let terminal_view = adw::ToolbarView::new();
        terminal_view.add_top_bar(&tab_bar);
        terminal_view.add_top_bar(&banner);
        terminal_view.set_content(Some(&content_overlay));

        let panel = adw::OverlaySplitView::builder()
            .sidebar_position(gtk::PackType::End)
            .content(&terminal_view)
            .show_sidebar(false)
            .sidebar_width_fraction(PANEL_FRACTION)
            .min_sidebar_width(f64::from(PANEL_MIN))
            .max_sidebar_width(f64::from(PANEL_MAX))
            .build();
        add_sidebar_grip(&panel, &panel_view, PANEL_DRAG_MIN, PANEL_DRAG_MAX);
        show_files
            .bind_property("active", &panel, "show-sidebar")
            .bidirectional()
            .sync_create()
            .build();
        // Opening it is the moment its contents matter, and until then it is
        // not reading the disk at all — nor waking up to decide not to: the
        // poll lives only for as long as the panel is showing.
        panel.connect_show_sidebar_notify(glib::clone!(
            #[weak(rename_to = this)]
            self,
            move |panel| {
                if panel.shows_sidebar() {
                    this.build_panel();
                }
                this.sync_files();
                let mut timer = this.imp().panel_timer.borrow_mut();
                if panel.shows_sidebar() {
                    if timer.is_none() {
                        *timer = Some(glib::timeout_add_seconds_local(
                            PANEL_POLL_SECONDS,
                            glib::clone!(
                                #[weak]
                                this,
                                #[upgrade_or]
                                glib::ControlFlow::Break,
                                move || {
                                    this.poll_files();
                                    glib::ControlFlow::Continue
                                }
                            ),
                        ));
                    }
                } else if let Some(timer) = timer.take() {
                    timer.remove();
                }
            }
        ));

        let content_view = adw::ToolbarView::new();
        content_view.add_top_bar(&header);
        content_view.set_content(Some(&panel));

        let split = adw::OverlaySplitView::builder()
            .content(&content_view)
            .sidebar_width_fraction(SIDEBAR_FRACTION)
            .min_sidebar_width(f64::from(SIDEBAR_MIN))
            .max_sidebar_width(f64::from(SIDEBAR_MAX))
            .build();
        add_sidebar_grip(&split, &sidebar_view, SIDEBAR_DRAG_MIN, SIDEBAR_DRAG_MAX);
        toggle
            .bind_property("active", &split, "show-sidebar")
            .bidirectional()
            .sync_create()
            .build();
        toggle.set_active(true);

        // A narrow window keeps its terminal full width and shows the sidebar
        // over it instead of beside it.
        let breakpoint = adw::Breakpoint::new(
            adw::BreakpointCondition::parse("max-width: 640sp").expect("breakpoint condition"),
        );
        breakpoint.add_setter(&split, "collapsed", Some(&true.to_value()));
        self.add_breakpoint(breakpoint);

        let toasts = adw::ToastOverlay::new();
        toasts.set_child(Some(&split));
        // Put in by `new`, once the window is realized.
        self.imp().toasts.replace(Some(toasts));

        // What being given the window back is worth: a host list re-reads files
        // the user edits somewhere else, since coming back is when they would
        // expect to see the edit, and the keyboard goes where typing goes. It
        // fires on losing the focus too, hence the first line.
        self.connect_is_active_notify(|window| {
            if !window.is_active() {
                return;
            }
            window.refresh_discord();
            for hosts in window.imp().hosts.borrow().values() {
                hosts.refresh_if_stale();
            }
            // The panel poll skips its tick while the window is inactive, and
            // this is the catch-up that keeps that from showing: the timer is
            // Some exactly while the panel is on screen.
            if window.imp().panel_timer.borrow().is_some() {
                window.poll_files();
            }
            // Coming back to a terminal means typing into it. GTK restores the
            // focus the window had when it left, which after a click on the tab
            // strip or a toolbar button is a widget that does nothing with a
            // keypress, so the pane takes the keyboard back. Unless something
            // is holding it that would rather keep it: a dialog, or a place
            // that takes typing, which is what a gtk::Text or a gtk::TextView
            // is here. The find bar, the palette, the path in the Files panel.
            let typing = gtk::prelude::GtkWindowExt::focus(window)
                .is_some_and(|widget| widget.is::<gtk::Text>() || widget.is::<gtk::TextView>());
            if !typing && window.visible_dialog().is_none() {
                window.focus_pane();
            }
        });

        imp.split.replace(Some(split));
        imp.sidebar.replace(Some(sidebar));
        imp.panel.replace(Some(panel));
        imp.panel_view.replace(Some(panel_view));
        imp.row_menu.replace(Some(row_menu));
        imp.stack.replace(Some(stack));
        imp.content.replace(Some(content_stack));
        imp.tab_bar.replace(Some(tab_bar));
        imp.banner.replace(Some(banner));
        imp.title.replace(Some(title));
    }

    fn install_actions(&self) {
        let uint64 = Some(glib::VariantTy::UINT64);
        // A list of projects: one from a row's menu, several from the menu of
        // a selection, as a browser's tab menu does for several tabs.
        let ids = glib::VariantTy::new("at").ok();
        let string = Some(glib::VariantTy::STRING);
        self.add_action_entries([
            entry("new-tab", None, |window, _| {
                let project = window.imp().workspace.borrow().selected_id().or_else(|| {
                    window
                        .imp()
                        .workspace
                        .borrow()
                        .projects()
                        .first()
                        .map(|p| p.id())
                });
                match project {
                    Some(project) => window.open_tab(project),
                    None => {
                        window.open_project();
                    }
                }
            }),
            entry("close-tab", None, |window, _| {
                if let Some((view, page)) = window.selected_page() {
                    view.close_page(&page);
                }
            }),
            entry("reopen-tab", None, |window, _| window.reopen_tab()),
            entry("new-worktree-tab", None, |window, _| window.ask_worktree()),
            entry("broadcast", None, |window, _| window.toggle_broadcast()),
            entry("close-pane", None, |window, _| window.close_focused_pane()),
            entry("split-right", None, |window, _| window.split(Edge::Right)),
            entry("split-down", None, |window, _| window.split(Edge::Down)),
            entry("split-left", None, |window, _| window.split(Edge::Left)),
            entry("split-up", None, |window, _| window.split(Edge::Up)),
            entry("focus-pane-left", None, |window, _| {
                window.focus_toward(Edge::Left)
            }),
            entry("focus-pane-right", None, |window, _| {
                window.focus_toward(Edge::Right)
            }),
            entry("focus-pane-up", None, |window, _| {
                window.focus_toward(Edge::Up)
            }),
            entry("focus-pane-down", None, |window, _| {
                window.focus_toward(Edge::Down)
            }),
            entry("next-pane", None, |window, _| {
                window.navigate(Layout::focus_next);
            }),
            entry("previous-pane", None, |window, _| {
                window.navigate(Layout::focus_previous);
            }),
            entry("zoom-pane", None, |window, _| window.toggle_zoom()),
            entry("equalize-panes", None, |window, _| {
                window.reshape(Layout::equalize);
            }),
            entry("resize-pane-left", None, |window, _| {
                window.resize(Edge::Left)
            }),
            entry("resize-pane-right", None, |window, _| {
                window.resize(Edge::Right)
            }),
            entry("resize-pane-up", None, |window, _| window.resize(Edge::Up)),
            entry("resize-pane-down", None, |window, _| {
                window.resize(Edge::Down)
            }),
            entry("next-tab", None, |window, _| window.shift_tab(1)),
            entry("previous-tab", None, |window, _| window.shift_tab(-1)),
            entry(
                "select-tab",
                Some(glib::VariantTy::INT32),
                |window, target| {
                    if let Some(index) = target.and_then(glib::Variant::get::<i32>) {
                        window.select_tab_at(index);
                    }
                },
            ),
            entry("new-project", None, |window, _| {
                window.open_project();
            }),
            entry("next-project", None, |window, _| {
                window.imp().workspace.borrow_mut().select_next();
                window.show_selected_project();
            }),
            entry("previous-project", None, |window, _| {
                window.imp().workspace.borrow_mut().select_previous();
                window.show_selected_project();
            }),
            entry(
                "select-project",
                Some(glib::VariantTy::INT32),
                |window, target| {
                    if let Some(number) = target.and_then(glib::Variant::get::<i32>) {
                        let count = window.imp().workspace.borrow().projects().len();
                        if count > 0 {
                            let index = if number >= 9 {
                                count - 1
                            } else {
                                (number as usize).saturating_sub(1).min(count - 1)
                            };
                            window.select_project_at(index);
                        }
                    }
                },
            ),
            entry("close-project", uint64, |window, target| {
                if let Some(id) = project_target(target) {
                    window.close_project(id);
                }
            }),
            entry("close-projects", ids, |window, target| {
                for id in projects_target(target) {
                    window.close_project(id);
                }
            }),
            // Kero's Close All Sessions: every shell in the project ends and
            // the project stays, with its name, icon and directory, for the
            // next tab. Each tab is closed the way its own button closes it,
            // so one holding unsaved edits still asks.
            entry("close-project-tabs", uint64, |window, target| {
                let view = project_target(target)
                    .and_then(|id| window.imp().views.borrow().get(&id).cloned());
                if let Some(view) = view {
                    for position in (0..view.n_pages()).rev() {
                        view.close_page(&view.nth_page(position));
                    }
                }
            }),
            entry("rename-project", uint64, |window, target| {
                if let Some(id) = project_target(target) {
                    window.rename_project(id);
                }
            }),
            entry("automatic-project-title", uint64, |window, target| {
                if let Some(id) = project_target(target) {
                    if let Some(project) = window.imp().workspace.borrow_mut().project_mut(id) {
                        project.custom_name = None;
                    }
                    window.refresh();
                }
            }),
            entry("tear-out-project", ids, |window, target| {
                window.tear_out_projects(&projects_target(target));
            }),
            // The menu's half of dragging a tab onto a sidebar row: the same
            // move, for a drag a tiling compositor swallowed or a hand that
            // would rather read a list than aim at a row.
            entry("tab-move-to-project", uint64, |window, target| {
                if let Some(id) = project_target(target) {
                    window.move_tab_to_project(id);
                }
            }),
            entry("project-icon", uint64, |window, target| {
                if let Some(id) = project_target(target) {
                    window.choose_project_icon(id);
                }
            }),
            entry("automatic-project-icon", uint64, |window, target| {
                if let Some(id) = project_target(target) {
                    window.set_project_icon(id, None);
                }
            }),
            entry("set-project-directory", uint64, |window, target| {
                if let Some(id) = project_target(target) {
                    window.choose_project_directory(id);
                }
            }),
            entry("automatic-project-directory", uint64, |window, target| {
                if let Some(id) = project_target(target)
                    && let Some(project) = window.imp().workspace.borrow_mut().project_mut(id)
                {
                    project.custom_directory = None;
                }
            }),
            // The per-project half of `new-tab-inherit-directory`: one project
            // opens its tabs where a fresh terminal would while the rest go on
            // following the shell.
            entry("project-follow-directory", uint64, |window, target| {
                if let Some(id) = project_target(target)
                    && let Some(project) = window.imp().workspace.borrow_mut().project_mut(id)
                {
                    project.inherit_directory = !project.inherit_directory;
                }
            }),
            // A browser's tab groups, for projects. Each changes the model and
            // draws the sidebar again from it: order, membership and folds are
            // all read back out of the workspace, never off the rows.
            entry("group-project", ids, |window, target| {
                window.group_projects(&projects_target(target), None);
            }),
            entry(
                "group-project-into",
                glib::VariantTy::new("(att)").ok(),
                |window, target| {
                    if let Some((projects, group)) =
                        target.and_then(glib::Variant::get::<(Vec<u64>, u64)>)
                    {
                        let projects: Vec<Id> = projects.into_iter().map(Id::from).collect();
                        window.group_projects(&projects, Some(Id::from(group)));
                    }
                },
            ),
            entry("ungroup-project", ids, |window, target| {
                for id in projects_target(target) {
                    window.imp().workspace.borrow_mut().remove_from_group(id);
                }
                window.redraw_sidebar();
            }),
            entry("rename-group", uint64, |window, target| {
                if let Some(id) = project_target(target) {
                    window.rename_group(id);
                }
            }),
            entry("group-color", uint64, |window, target| {
                if let Some(id) = project_target(target) {
                    window.choose_group_color(id);
                }
            }),
            entry("new-project-in-group", uint64, |window, target| {
                if let Some(group) = project_target(target) {
                    let id = window.open_project();
                    window.imp().workspace.borrow_mut().add_to_group(id, group);
                    window.redraw_sidebar();
                }
            }),
            entry("ungroup", uint64, |window, target| {
                if let Some(id) = project_target(target) {
                    window.imp().workspace.borrow_mut().ungroup(id);
                    window.redraw_sidebar();
                }
            }),
            // Each member the way its own button closes it, so the shells in
            // each are torn down by the one place that knows how.
            entry("close-group", uint64, |window, target| {
                if let Some(group) = project_target(target) {
                    let members: Vec<Id> = window
                        .imp()
                        .workspace
                        .borrow()
                        .projects()
                        .iter()
                        .filter(|project| project.group() == Some(group))
                        .map(Project::id)
                        .collect();
                    for id in members {
                        window.close_project(id);
                    }
                }
            }),
            // The editor has `Ctrl+S` of its own, which a terminal may not:
            // `Ctrl+S` to a shell is flow control, and stopping the output of
            // the pane beside the file being saved is not what was asked for.
            entry("save-file", None, |window, _| {
                if let Some(editor) = window.active_editor() {
                    editor.save();
                }
            }),
            // Searches whatever the focused pane holds: the bar over a terminal,
            // GtkSourceView's own over a file. A diff is a rendering of a
            // command's output rather than something to search through, so it
            // answers to none of these.
            entry("find", None, |window, _| match window.find_target() {
                Some(Search::Terminal(find, terminal)) => find.open(&terminal),
                Some(Search::Editor(editor)) => editor.open_find(),
                None => {}
            }),
            entry("find-next", None, |window, _| window.find_step(true)),
            entry("find-previous", None, |window, _| window.find_step(false)),
            // Only a file can be replaced in: terminal output and diffs are
            // readings of something that already happened.
            entry("find-replace", None, |window, _| {
                if let Some(editor) = window.active_editor() {
                    editor.open_replace();
                }
            }),
            entry("use-selection-for-find", None, |window, _| {
                match window.find_target() {
                    Some(Search::Terminal(find, terminal)) => {
                        if let Some(needle) = terminal.selection() {
                            find.look_up(&terminal, &needle);
                        }
                    }
                    Some(Search::Editor(editor)) => {
                        if let Some(needle) = editor.selection() {
                            editor.find_text(&needle);
                        }
                    }
                    None => {}
                }
            }),
            entry("clear-terminal", None, |window, _| {
                if let Some(terminal) = window.active_terminal() {
                    terminal.clear();
                }
            }),
            // Walking the scrollback by command instead of by screenful. Only a
            // shell that marks its prompts with OSC 133 has anything to walk, so
            // the answer when nothing moved is a toast rather than silence: the
            // key is not broken, the shell is not saying where the prompts are.
            entry("previous-prompt", None, |window, _| {
                window.jump_to_prompt(true);
            }),
            entry("next-prompt", None, |window, _| {
                window.jump_to_prompt(false);
            }),
            // The setting, not a per-window mood: a program takes the mouse in
            // every pane it runs in, so the way out of it is the same knob the
            // preferences show, saved where the preferences save it.
            entry("toggle-mouse-reporting", None, |window, _| {
                let mut settings = window.settings();
                settings.terminal.mouse_reporting = !settings.terminal.mouse_reporting;
                window.apply_settings(settings);
            }),
            entry("new-window", None, |window, _| {
                if let Some(window) = window.open_window() {
                    window.present();
                }
            }),
            entry("palette", None, |window, _| window.show_palette()),
            entry("jump-attention", None, |window, _| window.jump_attention()),
            // Jumps to a pane wherever it is: its project, then its tab, then
            // the pane itself. What the palette's second section runs.
            entry("reveal-pane", uint64, |window, target| {
                if let Some(id) = project_target(target) {
                    window.reveal_pane(id);
                }
            }),
            // Opens a connection in a tab of its own. The target is the name
            // `ssh` is given, which is either a saved alias or an address
            // somebody typed. What the palette and the "+" button's menu run,
            // so it dates the host the way a pick from the host list does.
            entry("connect", string, |window, target| {
                if let Some(alias) = target.and_then(glib::Variant::str) {
                    window.open_pane(Pane::ssh(alias.to_owned()));
                    let alias = alias.to_owned();
                    glib::spawn_future_local(async move {
                        let _ = gio::spawn_blocking(move || tuni_core::ssh::note_use(&alias)).await;
                    });
                }
            }),
            // A host's files beside the ones here, in a pane next to the one
            // being worked in. The target is the host's alias.
            entry("browse-files", string, |window, target| {
                if let Some(alias) = target.and_then(glib::Variant::str) {
                    window.browse_files(alias);
                }
            }),
            // Opens the host list in a tab of its own, whatever a new tab is
            // configured to open.
            entry("new-connection", None, |window, _| {
                window.open_pane(Pane::hosts());
            }),
            // Types a snippet into the pane that has the keyboard. The target is
            // its name, since the palette carries a name and the file behind it
            // may have been edited since the palette was filled.
            entry("run-snippet", string, |window, target| {
                if let Some(name) = target.and_then(glib::Variant::str) {
                    window.run_snippet(name);
                }
            }),
            // Runs a task the checkout declares. The target is the directory
            // the file declaring it is in, and the line, already quoted.
            entry(
                "run-task",
                glib::VariantTy::new("(ss)").ok(),
                |window, target| {
                    if let Some((directory, line)) =
                        target.and_then(glib::Variant::get::<(String, String)>)
                    {
                        window.run_task(Path::new(&directory), &line);
                    }
                },
            ),
            // Picks a coding agent's conversation up again, in a tab of its
            // own in the directory it was had in. The target is that
            // directory and the conversation's id.
            entry(
                "resume-conversation",
                glib::VariantTy::new("(ss)").ok(),
                |window, target| {
                    let Some((directory, id)) =
                        target.and_then(glib::Variant::get::<(String, String)>)
                    else {
                        return;
                    };
                    if let Some(line) = tuni_core::conversations::resume_line(&id) {
                        window.run_line(&line, true, Some(directory));
                    }
                },
            ),
            entry("open-folder", string, |window, target| {
                if let Some(path) = target.and_then(glib::Variant::str) {
                    gtk::FileLauncher::new(Some(&gio::File::for_path(path))).launch(
                        Some(window),
                        gio::Cancellable::NONE,
                        |_| (),
                    );
                }
            }),
            // The editor's command and the directory to open it on.
            entry(
                "open-in-editor",
                glib::VariantTy::new("(ss)").ok(),
                |window, target| {
                    if let Some((command, path)) =
                        target.and_then(glib::Variant::get::<(String, String)>)
                    {
                        window.open_in_editor(&command, Path::new(&path));
                    }
                },
            ),
            entry("open-url", string, |window, target| {
                if let Some(url) = target.and_then(glib::Variant::str) {
                    gtk::UriLauncher::new(url).launch(Some(window), gio::Cancellable::NONE, |_| ());
                }
            }),
            entry("snippets", None, |window, _| {
                crate::snippets::present(window);
            }),
            entry("pick-snippet", None, |window, _| window.pick_snippet()),
            entry("keys", None, |window, _| {
                crate::keys::present(
                    window,
                    glib::clone!(
                        #[weak]
                        window,
                        move |argv: Vec<String>| window.run_locally(&argv)
                    ),
                );
            }),
            entry("settings", None, |window, _| window.show_preferences(None)),
            entry("settings-page", string, |window, target| {
                window.show_preferences(target.and_then(glib::Variant::str));
            }),
            entry("check-updates", None, |window, _| {
                window.check_updates(true);
            }),
            entry("about", None, |window, _| window.show_about()),
            entry("toggle-sidebar", None, |window, _| {
                if let Some(split) = window.imp().split.borrow().as_ref() {
                    split.set_show_sidebar(!split.shows_sidebar());
                }
            }),
            entry("toggle-panel", None, |window, _| {
                let showing = {
                    let panel = window.imp().panel.borrow();
                    let Some(panel) = panel.as_ref() else {
                        return;
                    };
                    panel.set_show_sidebar(!panel.shows_sidebar());
                    panel.shows_sidebar()
                };
                // Closing it hands the keyboard back to the terminal, which is
                // where it was before the panel took it.
                if !showing {
                    window.focus_pane();
                }
            }),
            // One key per page that both opens the panel and puts it on that
            // page: asking for git while the panel is showing the files is
            // asking for the panel to change page, not to close. Asking for the
            // page already showing is the one that closes it, which is how kero
            // spends the same three keys.
            entry("show-files", None, |window, _| {
                window.show_panel(crate::panel::FILES);
            }),
            entry("show-git", None, |window, _| {
                window.show_panel(crate::panel::GIT);
            }),
            entry("show-info", None, |window, _| {
                window.show_panel(crate::panel::INFO);
            }),
            entry("tab-rename", None, |window, _| window.rename_tab()),
            entry("tab-automatic-title", None, |window, _| {
                let Some(page) = window.imp().menu_page.borrow().clone() else {
                    return;
                };
                window.set_tab_name(&page, None);
            }),
            entry("tab-close", None, |window, _| {
                if let (Some(view), Some(page)) = (
                    window.selected_view(),
                    window.imp().menu_page.borrow().clone(),
                ) {
                    view.close_page(&page);
                }
            }),
            entry("tab-close-others", None, |window, _| {
                if let (Some(view), Some(page)) = (
                    window.selected_view(),
                    window.imp().menu_page.borrow().clone(),
                ) {
                    view.close_other_pages(&page);
                }
            }),
            entry("tab-close-right", None, |window, _| {
                if let (Some(view), Some(page)) = (
                    window.selected_view(),
                    window.imp().menu_page.borrow().clone(),
                ) {
                    view.close_pages_after(&page);
                }
            }),
        ]);
    }

    /// Repaint every terminal when the desktop changes its mind about light and
    /// dark, and repaint the chrome to match.
    fn watch_appearance(&self) {
        let style = adw::StyleManager::default();
        let recolor = glib::clone!(
            #[weak(rename_to = this)]
            self,
            move |style: &adw::StyleManager| {
                let opacity = this.imp().settings.borrow().terminal.background_opacity;
                let theme = this.imp().settings.borrow().terminal.theme(style.is_dark());
                for terminal in this.imp().terminals.borrow().values() {
                    terminal.set_theme(&theme);
                }
                for editor in this.imp().editors.borrow().values() {
                    editor.set_dark(style.is_dark());
                }
                for diff in this.imp().diffs.borrow().values() {
                    diff.set_theme(&theme);
                }
                apply_chrome(&theme, opacity);
            }
        );
        style.connect_dark_notify(recolor.clone());
        recolor(&style);
    }

    /// The colors this run's terminals are painted with.
    fn theme(&self) -> Theme {
        self.imp()
            .settings
            .borrow()
            .terminal
            .theme(adw::StyleManager::default().is_dark())
    }

    // --- settings ----------------------------------------------------------

    /// Takes the edited settings: writes them, repaints every terminal, and
    /// tells the desktop which appearance was asked for.
    ///
    /// Everything is applied to the terminals that are already open rather than
    /// only to the next one, which is the difference between a settings window
    /// and a configuration file.
    pub(crate) fn settings(&self) -> Settings {
        self.imp().settings.borrow().clone()
    }

    pub(crate) fn apply_settings(&self, settings: Settings) {
        let imp = self.imp();
        imp.settings.replace(settings.clone());
        apply_appearance(settings.appearance);

        let theme = self.theme();
        for terminal in imp.terminals.borrow().values() {
            terminal.set_config(&settings.terminal);
            terminal.set_agent_spinner(settings.agents.spinner);
            terminal.set_theme(&theme);
        }
        for diff in imp.diffs.borrow().values() {
            diff.set_theme(&theme);
        }
        for editor in imp.editors.borrow().values() {
            editor.set_wrap(settings.wrap_lines);
        }
        if let Some(bar) = imp.tab_bar.borrow().as_ref() {
            bar.set_autohide(settings.auto_hide_tab_bar);
        }
        crate::editor::apply_font(&settings.terminal);
        crate::diff::apply_colors(&theme);
        apply_chrome(&theme, settings.terminal.background_opacity);
        crate::grid::apply_veil(settings.unfocused_split_opacity);
        crate::blur::apply(self, settings.background_blur);

        if let Some(panel) = imp.panel_view.borrow().as_ref() {
            panel.apply_settings(&settings);
        }
        if let Some(application) = self.application() {
            crate::shortcuts::apply(&application, &settings);
            crate::control::sync(&application, settings.remote_control);
        }
        // The tabs and the sidebar draw what the two maps say only when a turn
        // starts or ends, so a switch flipped between turns needs the redraw
        // asked for.
        self.refresh_agents();
        self.refresh_discord();

        // Turning history off should not leave the last session's output on
        // disk waiting for the setting to be turned back on.
        if !settings.restore_history {
            History::forget();
        }
        if let Err(error) = settings.save() {
            eprintln!("cannot save settings: {error}");
        }
    }

    fn show_preferences(&self, page: Option<&str>) {
        preferences::present(self, &self.imp().settings.borrow().clone(), page);
    }

    /// What this is, who wrote it, and where to report it. `AdwAboutDialog`
    /// draws all of that, including the Troubleshooting page the debug info
    /// goes on, so the only work here is telling it the truth.
    fn show_about(&self) {
        let about = adw::AboutDialog::builder()
            .application_name(if tuni_core::launch::development() {
                "Tuni (dev)"
            } else {
                "Tuni"
            })
            // An installed Tuni has its icon in the theme; one run out of the
            // build directory has not, and a missing-icon glyph the size of an
            // about dialog is worse than the terminal the empty window uses.
            .application_icon(
                if gtk::IconTheme::for_display(&WidgetExt::display(self)).has_icon(crate::APP_ID) {
                    crate::APP_ID
                } else {
                    "utilities-terminal-symbolic"
                },
            )
            .developer_name("Unisic")
            .version(env!("CARGO_PKG_VERSION"))
            .comments("Terminals, projects, files, and Git in one window.")
            .website("https://github.com/unisic/tuni")
            .issue_url("https://github.com/unisic/tuni/issues")
            .license_type(gtk::License::Gpl30)
            .debug_info(debug_info())
            .build();
        // An extra link on the Details page, beside the website, rather than
        // `support_url`: libadwaita titles that row "Support Questions", which
        // promises help, not a place to chip in.
        about.add_link("Support Tuni", "https://github.com/sponsors/D3anDark");
        about.add_link(
            "Support Tuni with Stripe",
            "https://buy.stripe.com/fZu5kDaeZ12n7oncbx3cc01",
        );
        about.present(Some(self));
    }

    // --- updates -------------------------------------------------------------

    /// Asks the release page whether a newer Tuni exists, and offers to
    /// install it.
    ///
    /// `manual` is the difference between somebody asking and the window
    /// asking on its own. An automatic check that finds nothing — or cannot
    /// reach the network at all — says nothing, because a terminal that
    /// reports "you are up to date" every morning is a terminal that has
    /// started talking to itself; a check somebody asked for always answers,
    /// including when the answer is that it could not ask.
    pub(crate) fn check_updates(&self, manual: bool) {
        if !manual {
            // Once per process rather than once per window: a second window is
            // not a second reason to ask GitHub the same question.
            thread_local! {
                static ASKED: Cell<bool> = const { Cell::new(false) };
            }
            if ASKED.with(|asked| asked.replace(true)) {
                return;
            }
        }
        glib::spawn_future_local(glib::clone!(
            #[weak(rename_to = this)]
            self,
            async move {
                // curl and a network round trip, so off the main loop like
                // every other thing here that can block.
                let Ok(latest) = gio::spawn_blocking(tuni_core::updates::latest).await else {
                    return;
                };
                let current = env!("CARGO_PKG_VERSION");
                match latest {
                    Some(latest) if tuni_core::updates::is_newer(&latest, current) => {
                        this.offer_update(&latest);
                    }
                    Some(_) if manual => {
                        this.toast(&format!("Tuni {current} is the newest version."));
                    }
                    None if manual => this.toast("Couldn't reach the release page."),
                    _ => {}
                }
            }
        ));
    }

    /// The dialog a newer release raises, and the tab the Update button opens.
    ///
    /// The installer runs in a pane rather than behind the window because it
    /// writes to `/usr` and `sudo` has to ask for a password somewhere; a
    /// terminal is the one program that can offer it a place to ask. A Flatpak
    /// is told rather than offered a button that could not work: the sandbox
    /// cannot install packages on the host, and pretending otherwise would
    /// leave somebody watching a command fail. An AUR build is told too,
    /// because its helper is what updates it.
    fn offer_update(&self, latest: &str) {
        let current = env!("CARGO_PKG_VERSION");
        let sandboxed = tuni_core::updates::in_flatpak();
        let from_aur = !sandboxed && tuni_core::updates::from_aur();
        let body = if sandboxed {
            format!(
                "You are running {current}. This copy is a Flatpak, and a sandboxed app cannot \
                 install packages on the host; rebuild it from the manifest to move to {latest}."
            )
        } else if from_aur {
            format!(
                "You are running {current}. This copy came from the AUR, so the AUR helper that \
                 installed it, such as paru or yay, moves it to {latest} on its next upgrade."
            )
        } else {
            format!(
                "You are running {current}. Updating downloads the package built for this system \
                 and installs it in a tab of its own, where it can ask for your password."
            )
        };
        let heading = format!("Tuni {latest} Is Available");
        let dialog = adw::AlertDialog::new(Some(&heading), Some(&body));
        if sandboxed || from_aur {
            dialog.add_response("close", "Close");
            dialog.set_close_response("close");
        } else {
            dialog.add_response("later", "Not Now");
            dialog.add_response("update", "Update");
            dialog.set_response_appearance("update", adw::ResponseAppearance::Suggested);
            dialog.set_default_response(Some("update"));
            dialog.set_close_response("later");
            dialog.connect_response(
                None,
                glib::clone!(
                    #[weak(rename_to = this)]
                    self,
                    move |_, response| {
                        if response == "update" {
                            this.run_line(&tuni_core::updates::install_command(), true, None);
                        }
                    }
                ),
            );
        }
        dialog.present(Some(self));
    }

    // --- the Info, Files and Git panel --------------------------------------

    /// Points the panel at the project's directory.
    ///
    /// The root is re-derived on every call rather than remembered, so a shell
    /// that `cd`s out of one repository and into another takes the tree and the
    /// repository with it; a pinned project directory is what stops that from
    /// happening.
    ///
    /// Info wants both halves: the shell's own directory, which is where a
    /// command was typed, and the root the tree and the repository are anchored
    /// to, which may be a directory above it.
    fn sync_files(&self) {
        let imp = self.imp();
        if !imp
            .panel
            .borrow()
            .as_ref()
            .is_some_and(adw::OverlaySplitView::shows_sidebar)
        {
            return;
        }
        let Some(panel) = imp.panel_view.borrow().clone() else {
            return;
        };
        let directories = {
            let workspace = imp.workspace.borrow();
            workspace.selected_project().map(|project| {
                let cwd = project
                    .selected_tab()
                    .and_then(Tab::directory)
                    .map(PathBuf::from)
                    .or_else(|| std::env::current_dir().ok())
                    .unwrap_or_default();
                let (root, automatic) = project.panel_root(&cwd);
                (cwd, root, automatic)
            })
        };
        let Some((cwd, root, automatic)) = directories else {
            return;
        };
        // Whatever is focused right now, which is the shell whose children Info
        // is about to list.
        let shell = self
            .active_terminal()
            .and_then(|terminal| terminal.shell_pid());
        panel.sync(
            &root,
            &cwd,
            shell,
            automatic,
            self.focused_host().as_deref(),
        );
    }

    /// The host the pane holding the keyboard is connected to, and nothing for
    /// a pane running on this machine, which is most of them.
    fn focused_host(&self) -> Option<String> {
        let (project, tab) = self.selected_tab()?;
        let pane = self.focused_pane()?;
        match self.pane_content(project, tab, pane)? {
            Content::Ssh { alias } => Some(alias),
            _ => None,
        }
    }

    /// The timer's half of that: the root cannot have moved without something
    /// else having said so, but what is inside it can.
    /// Re-reads the open directories, so a file written by the shell beside
    /// the panel appears without being asked for. Runs on a timer that exists
    /// only while the panel is showing.
    fn poll_files(&self) {
        // A window on another workspace, or minimized, is not being read, so
        // its panel has nobody to be fresh for — the same bargain the Info
        // page's ssh check strikes. The timer stays armed; the tick costs a
        // property read. Coming back polls at once, from the is-active
        // handler, so the panel is not up to two seconds stale on return.
        if !self.is_active() {
            return;
        }
        // Cheap when the root has not moved, and it is what catches a `cd`
        // into a different repository.
        self.sync_files();
        if let Some(panel) = self.imp().panel_view.borrow().as_ref() {
            panel.poll();
        }
    }

    /// Types a snippet into the pane that has the keyboard.
    ///
    /// Typed rather than run: a shell sees the same characters it would have
    /// seen from the keyboard, so nothing here has to know which shell it is,
    /// and whether the last of them is a newline decides whether it runs or
    /// waits on the prompt.
    ///
    /// The pane is the one that had the keyboard when the snippet was picked,
    /// not whichever has it once the blanks are filled in.
    fn run_snippet(&self, name: &str) {
        let Some(snippet) = tuni_core::snippets::Snippets::load().get(name).cloned() else {
            return;
        };
        let Some(terminal) = self.active_terminal() else {
            return;
        };
        crate::snippets::ask(
            self,
            &snippet,
            glib::clone!(
                #[weak]
                terminal,
                move |text| {
                    terminal.send_text(&text);
                    terminal.grab_focus();
                }
            ),
        );
    }

    /// Opens an editor on a directory, as the Info page's editor button does.
    ///
    /// Only an editor from the table: a window's actions can be activated by
    /// anything on the session bus, and a command taken from the target as it
    /// came would run whatever that wrote.
    fn open_in_editor(&self, command: &str, root: &Path) {
        let Some(editor) = tuni_core::editors::installed()
            .into_iter()
            .find(|editor| editor.command == command)
        else {
            return;
        };
        let line = format!(
            "{} {}",
            editor.command,
            glib::shell_quote(root).to_string_lossy()
        );
        if let Err(error) = glib::spawn_command_line_async(line) {
            self.toast(&format!("Couldn't start {}: {error}", editor.name));
        }
    }

    /// Asks a branch's name, then opens a tab on it in a worktree of its own,
    /// off the checkout the shell on screen is in: kero's way of letting two
    /// agents work in one repository without editing each other's files.
    fn ask_worktree(&self) {
        let Some((project, _)) = self.selected_tab() else {
            return;
        };
        let Some(directory) = self.directory_for_new_shell(project) else {
            return;
        };
        let entry = gtk::Entry::builder().activates_default(true).build();
        let dialog = adw::AlertDialog::new(
            Some("New Tab in Worktree"),
            Some("A new branch off the current one, checked out in a folder of its own"),
        );
        dialog.set_extra_child(Some(&entry));
        dialog.add_response("cancel", "Cancel");
        dialog.add_response("create", "Create");
        dialog.set_response_appearance("create", adw::ResponseAppearance::Suggested);
        dialog.set_default_response(Some("create"));
        dialog.set_close_response("cancel");
        // The name is typed straight away, as in the rename dialog.
        dialog.set_focus(Some(&entry));
        dialog.connect_response(
            None,
            glib::clone!(
                #[weak(rename_to = this)]
                self,
                move |_, response| {
                    if response != "create" {
                        return;
                    }
                    let branch = entry.text().to_string();
                    let directory = directory.clone();
                    glib::spawn_future_local(async move {
                        let added = gio::spawn_blocking(move || {
                            tuni_core::git::add_worktree(&directory, &branch)
                        })
                        .await;
                        match added {
                            Ok(Ok(path)) => {
                                let mut pane = Pane::new();
                                pane.directory = path.to_str().map(str::to_owned);
                                this.add_tab(project, Tab::with_pane(pane));
                            }
                            Ok(Err(message)) => this.toast(&message),
                            Err(_) => {}
                        }
                    });
                }
            ),
        );
        dialog.present(Some(self));
    }

    /// Runs a task in a shell of its own beside the pane on screen, started
    /// where the file declaring it is.
    ///
    /// Beside rather than in the pane with the keyboard, which may be busy, or
    /// a connection, or the agent; and a dev server is a thing to keep an eye
    /// on next to the shell being worked in, the way Zentty splits for one.
    fn run_task(&self, directory: &Path, line: &str) {
        let Some((project, tab)) = self.selected_tab() else {
            return;
        };
        let pane = Pane::new();
        let pane_id = pane.id();
        if !self.insert_pane(project, tab, pane, Edge::Right) {
            return;
        }
        self.fill_pane(
            project,
            tab,
            pane_id,
            &Content::Terminal,
            Some(directory.to_path_buf()),
        );
        let Some(terminal) = self.imp().terminals.borrow().get(&pane_id).cloned() else {
            return;
        };
        let line = format!("{line}\n");
        // Behind the shell starting, as in `run_line`.
        glib::idle_add_local_once(move || {
            terminal.send_text(&line);
            terminal.grab_focus();
        });
    }

    /// Puts a command on the prompt of a shell of its own, and leaves it there.
    ///
    /// `ssh-keygen`, `ssh-copy-id` and `ssh-add` each ask something eventually:
    /// a passphrase, a password, whether to overwrite a key. So none of them
    /// runs behind the window. A new pane rather than the one that has the
    /// keyboard, because that one may well be a connection, and these are
    /// commands about this machine. Typed and not run, for the reason a snippet
    /// without a newline is not run: the line is somebody's to read first.
    fn run_locally(&self, argv: &[String]) {
        self.run_line(&tuni_core::ssh::shell_line(argv), false, None);
    }

    /// Opens a pane of its own and puts `line` on its prompt, either run or
    /// left there to be read first. Everything that asks a question a window
    /// cannot answer (a passphrase, a `sudo` password, whether to overwrite
    /// something) goes through here rather than behind the window. The
    /// shell starts in `directory`, else where a new tab's would.
    fn run_line(&self, line: &str, run: bool, directory: Option<String>) {
        let Some(project) = self.imp().workspace.borrow().selected_id() else {
            return;
        };
        let mut pane = Pane::new();
        pane.directory = directory;
        let pane_id = pane.id();
        if !self.add_tab(project, Tab::with_pane(pane)) {
            return;
        }
        let Some(terminal) = self.imp().terminals.borrow().get(&pane_id).cloned() else {
            return;
        };
        let line = if run {
            format!("{line}\n")
        } else {
            line.to_owned()
        };
        // The shell is not there yet: `start_terminal` puts starting it on the
        // idle loop, and this queues behind it.
        glib::idle_add_local_once(move || {
            terminal.send_text(&line);
            terminal.grab_focus();
        });
    }

    fn files_message(&self, message: &crate::files::Message) {
        match message {
            crate::files::Message::Cd(path) => {
                let Some(terminal) = self.active_terminal() else {
                    return;
                };
                terminal.send_text(&format!("cd {}\n", tuni_core::files::shell_quote(path)));
                terminal.grab_focus();
            }
            crate::files::Message::Open(path) => self.open_file(path),
            crate::files::Message::OpenToSide(path) => self.open_file_to_side(path),
        }
    }

    /// Ends the shared connections tuni opened, so a tunnel does not outlive
    /// the window that asked for it. A user who quits a terminal and finds
    /// `localhost:5432` still reaching production has been handed a security
    /// problem by a terminal.
    ///
    /// On this thread and in the way of the close, because a thread detached
    /// here would be killed the moment the process leaves. Each host is a local
    /// socket and one message on it: no network, no authentication, and only
    /// the hosts somebody actually connected to.
    ///
    /// A hard kill still leaves up to `ssh-control-persist` seconds of tunnel.
    /// Nothing running inside this process can help with that, and the next
    /// start sweeps what it left behind.
    fn hang_up(&self) {
        // Only the last window out. `-O exit` ends a master and every session
        // on it, and another window may be sitting in one of them. This one
        // still counts itself, which is what makes one of them the last.
        if self
            .application()
            .is_some_and(|app| app.windows().len() > 1)
        {
            return;
        }
        let destinations = crate::hosts::connected();
        if destinations.is_empty() {
            return;
        }
        let settings = self.imp().settings.borrow().clone();
        let control = tuni_core::ssh::Control::new(
            settings.ssh_control_persist,
            settings.ssh_share_connections,
        );
        for destination in destinations {
            // A master the user's own configuration owns is refused by `stop`
            // itself, and refusing it is the whole point rather than an error
            // anybody can act on at this stage of a close.
            let _ = control.stop(&destination);
        }
    }

    // --- the session ------------------------------------------------------

    /// Writes the window's shape, and the scrollback if that was asked for.
    ///
    /// Runs while the window is closing, so it does the least it can: a
    /// snapshot of the model, one pass over the live terminals, two files.
    /// The autosave in between (`closing` false) writes the shape alone: the
    /// scrollback is the expensive half, and a crash restores the projects
    /// without it rather than the projects of the last clean close with it.
    fn save_session(&self, closing: bool) {
        if !tuni_core::session::enabled() || !self.imp().session_owner.get() {
            return;
        }
        let imp = self.imp();
        let keep_history = closing && imp.settings.borrow().restore_history;
        let terminals = imp.terminals.borrow();
        let editors = imp.editors.borrow();
        let history = RefCell::new(History::default());

        let snapshot = {
            let workspace = imp.workspace.borrow();
            let mut snapshot = Snapshot::of(&workspace, |pane| PaneState {
                history: keep_history
                    .then(|| {
                        let text = terminals.get(&pane)?.history(HISTORY_LINE_LIMIT)?;
                        // Unique within one saved session, which is all a key has
                        // to be: the file is rewritten whole, so nothing older
                        // survives to collide with.
                        let key = format!("pane-{}", pane.raw());
                        history.borrow_mut().insert(key.clone(), text);
                        Some(key)
                    })
                    .flatten(),
                // Where the work was left in a file pane. The text itself is
                // not saved: what is on disk is the file, and a restored window
                // that quietly held edits nothing wrote would be a worse
                // promise than reopening the file as it is.
                cursor: editors.get(&pane).and_then(TuniEditor::cursor),
            });
            snapshot.sidebar = imp
                .split
                .borrow()
                .as_ref()
                .map(adw::OverlaySplitView::shows_sidebar);
            snapshot.panel = imp
                .panel
                .borrow()
                .as_ref()
                .map(adw::OverlaySplitView::shows_sidebar);
            snapshot.panel_page = imp.panel_view.borrow().as_ref().map(TuniPanel::page);
            snapshot.sidebar_width = imp.split.borrow().as_ref().and_then(pinned_width);
            snapshot.panel_width = imp.panel.borrow().as_ref().and_then(pinned_width);
            snapshot
        };

        if let Err(error) = snapshot.save() {
            eprintln!("cannot save session: {error}");
        }
        if closing && let Err(error) = history.borrow().save() {
            eprintln!("cannot save terminal history: {error}");
        }
    }

    /// Rebuilds the last session's window. `false` when there is nothing saved
    /// to rebuild or the setting says not to, which is the caller's cue to open
    /// a first project instead.
    ///
    /// The window is still written down when it closes with the setting off:
    /// the file is what turning it on has to restore, and a session that only
    /// began accumulating once somebody found the switch would restore nothing
    /// the first time.
    pub fn restore_session(&self) -> bool {
        if !self.imp().settings.borrow().restore_session {
            return false;
        }
        let Some(mut snapshot) = Snapshot::load() else {
            return false;
        };
        // Cleared on the snapshot rather than at each pane, so nothing below
        // has to know the setting: a pane with no directory is what a session
        // whose shell never said where it was already looks like.
        if !self.imp().settings.borrow().restore_directory {
            snapshot.forget_directories();
        }
        let restored = snapshot.restore();
        if restored.workspace.is_empty() {
            return false;
        }
        let imp = self.imp();

        if !restored.cursors.is_empty() {
            imp.pending_cursors.replace(restored.cursors.clone());
        }
        if imp.settings.borrow().restore_history && !restored.histories.is_empty() {
            let history = History::load();
            if !history.is_empty() {
                let mut pending = imp.pending_history.borrow_mut();
                for (pane, key) in &restored.histories {
                    if let Some(text) = history.get(key) {
                        pending.insert(*pane, text.to_owned());
                    }
                }
            }
        }

        // Read out before the model is handed over, so nothing below holds a
        // borrow of it while the widgets are being built.
        let selected = restored.workspace.selected_id();
        let plan: Vec<(Id, Vec<Id>, Option<Id>)> = restored
            .workspace
            .projects()
            .iter()
            .map(|project| {
                (
                    project.id(),
                    project.tabs().iter().map(Tab::id).collect(),
                    project.selected_id(),
                )
            })
            .collect();
        imp.workspace.replace(restored.workspace);

        for (project, tabs, chosen) in plan {
            self.attach_project(project);
            for (position, tab) in tabs.iter().enumerate() {
                self.attach_tab(project, *tab, position as i32, false);
            }
            // Inserting pages moved the selection along with them; put it back
            // where the session left it.
            let view = imp.views.borrow().get(&project).cloned();
            let page = chosen.and_then(|tab| imp.pages.borrow().get(&tab).cloned());
            if let (Some(view), Some(page)) = (view, page) {
                view.set_selected_page(&page);
            }
        }

        if let Some(id) = selected {
            imp.workspace.borrow_mut().select(id);
        }
        if let Some(show) = restored.sidebar
            && let Some(split) = imp.split.borrow().as_ref()
        {
            split.set_show_sidebar(show);
        }
        if let Some(show) = restored.panel
            && let Some(panel) = imp.panel.borrow().as_ref()
        {
            panel.set_show_sidebar(show);
        }
        if let Some(page) = restored.panel_page.as_deref()
            && let Some(panel) = imp.panel_view.borrow().as_ref()
        {
            panel.set_page(page);
        }
        // Already in the split's own unit, so it goes back the way it came out.
        // Clamped anyway: the file is text on disk, and a width from a hand
        // edited one is still a width the window has to live with.
        if let Some(width) = restored.sidebar_width
            && let Some(split) = imp.split.borrow().as_ref()
        {
            set_pinned_width(split, width.clamp(SIDEBAR_DRAG_MIN, SIDEBAR_DRAG_MAX));
        }
        if let Some(width) = restored.panel_width
            && let Some(panel) = imp.panel.borrow().as_ref()
        {
            set_pinned_width(panel, width.clamp(PANEL_DRAG_MIN, PANEL_DRAG_MAX));
        }

        self.rebuild_sidebar();
        self.show_selected_project();
        true
    }

    // --- projects ----------------------------------------------------------

    /// Opens a project with one terminal in it, and shows it.
    pub fn open_project(&self) -> Id {
        self.open_project_in(None)
    }

    /// The same, for a project that is about a directory: a launch from a file
    /// manager or a shell that named one.
    ///
    /// The directory is pinned rather than typed into the shell, so every tab
    /// opened in the project afterwards starts there too and the file tree and
    /// the git panel anchor to it. The name comes from the folder for the same
    /// reason the sidebar shows one at all: a row saying "Project 3" next to
    /// three others says nothing, and "Use Automatic Title" gives it back to
    /// the shell for anybody who would rather have that.
    pub fn open_project_in(&self, directory: Option<&Path>) -> Id {
        let id = self.imp().workspace.borrow_mut().open_project();
        if let Some(directory) = directory
            && let Some(project) = self.imp().workspace.borrow_mut().project_mut(id)
        {
            project.custom_directory = Some(directory.to_string_lossy().into_owned());
            project.custom_name = directory
                .file_name()
                .map(|name| name.to_string_lossy().into_owned());
        }
        self.attach_project(id);
        self.rebuild_sidebar();
        self.show_selected_project();
        self.open_tab(id);
        id
    }

    /// Builds the tab strip for a project the model already holds — the half of
    /// opening one that a restored session needs too.
    fn attach_project(&self, id: Id) {
        let imp = self.imp();
        let view = adw::TabView::new();
        view.set_menu_model(Some(&tab_menu(&self.move_section())));
        view.connect_setup_menu(glib::clone!(
            #[weak(rename_to = this)]
            self,
            move |_, page| {
                this.imp().menu_page.replace(page.cloned());
                // As the menu opens rather than when the projects change: the
                // strip's popover holds the model it was built from, so the
                // list is written into the same one every time.
                if page.is_some() {
                    this.fill_move_section(id);
                }
            }
        ));
        // A tab with unsaved work in it asks before it goes; the strip waits
        // for the answer rather than closing and being told afterwards.
        view.connect_close_page(glib::clone!(
            #[weak(rename_to = this)]
            self,
            #[upgrade_or]
            glib::Propagation::Proceed,
            move |view, page| this.confirm_tab_close(view, page)
        ));
        view.connect_page_detached(glib::clone!(
            #[weak(rename_to = this)]
            self,
            move |view, _, position| this.tab_detached(view, id, position)
        ));
        // The other half of a detach that was a drag rather than a close: the
        // page has landed, in this strip or another window's, and the tab it
        // carries goes back into a project.
        view.connect_page_attached(glib::clone!(
            #[weak(rename_to = this)]
            self,
            move |view, page, position| this.tab_attached(view, id, page, position)
        ));
        // A tab dropped outside every strip asks for a window to land in.
        // Answering with one hands the page over live: the widgets, and so the
        // shells inside them, are moved rather than rebuilt. A drop on a
        // sidebar row is answered with that project's strip instead.
        view.connect_create_window(glib::clone!(
            #[weak(rename_to = this)]
            self,
            #[upgrade_or]
            None,
            move |_| this.view_for_dropped_tab()
        ));
        view.connect_page_reordered(glib::clone!(
            #[weak(rename_to = this)]
            self,
            move |_, page, position| {
                if let Some(tab) = this.tab_of(&page.child())
                    && let Some(project) = this.imp().workspace.borrow_mut().project_mut(id)
                {
                    project.move_tab(tab, position.max(0) as usize);
                }
            }
        ));
        view.connect_selected_page_notify(glib::clone!(
            #[weak(rename_to = this)]
            self,
            move |view| this.tab_selected(id, view)
        ));

        imp.views.borrow_mut().insert(id, view.clone());
        if let Some(stack) = imp.stack.borrow().as_ref() {
            stack.add_named(&view, Some(&id.raw().to_string()));
        }
    }

    /// Closes a project and every shell in it. The sidebar falls to the
    /// neighbor that took its place.
    pub fn close_project(&self, id: Id) {
        let imp = self.imp();
        let Some(project) = imp.workspace.borrow_mut().close_project(id) else {
            return;
        };
        for tab in project.tabs() {
            for pane in tab.layout().panes() {
                self.forget_pane(pane.id());
            }
            imp.grids.borrow_mut().remove(&tab.id());
            imp.pages.borrow_mut().remove(&tab.id());
            imp.recent.borrow_mut().retain(|id| *id != tab.id());
        }
        // Bound before the if so the RefMut on views ends first: dropping the
        // view at the end of the block can be the TabView's last reference,
        // and its dispose detaches pages into handlers that read the registry.
        let view = imp.views.borrow_mut().remove(&id);
        if let Some(view) = view
            && let Some(stack) = imp.stack.borrow().as_ref()
        {
            stack.remove(&view);
        }
        self.rebuild_sidebar();
        self.show_selected_project();
    }

    fn select_project_at(&self, index: usize) {
        self.imp().workspace.borrow_mut().select_index(index);
        self.show_selected_project();
    }

    fn select_project(&self, id: Id) {
        self.imp().workspace.borrow_mut().select(id);
        self.show_selected_project();
    }

    /// The project a sidebar row stands for; a group heading stands for none.
    fn project_of_row(&self, row: &gtk::ListBoxRow) -> Option<Id> {
        self.imp()
            .rows
            .borrow()
            .iter()
            .find(|(_, candidate)| *candidate == row)
            .map(|(id, _)| *id)
    }

    /// After a change to the projects' order, groups or folds: the rows are
    /// built again from the model, and the selection, which a fold can move,
    /// is shown.
    fn redraw_sidebar(&self) {
        self.rebuild_sidebar();
        self.show_selected_project();
    }

    /// Brings the selected project's tab strip on screen and points the tab bar
    /// and the sidebar at it.
    fn show_selected_project(&self) {
        let imp = self.imp();
        let selected = imp.workspace.borrow().selected_id();

        let view = selected.and_then(|id| imp.views.borrow().get(&id).cloned());
        if let (Some(stack), Some(id)) = (imp.stack.borrow().as_ref(), selected) {
            stack.set_visible_child_name(&id.raw().to_string());
        }
        if let Some(bar) = imp.tab_bar.borrow().as_ref() {
            // Pointing the strip at another project rebuilds every tab in it,
            // and each rebuilt tab plays an appear animation that libadwaita
            // then forgets: `adw_tab_box_set_view` frees the tabs it is
            // replacing without stopping their animations, so the *next*
            // switch leaves a timer running on freed memory, and the frame
            // after that is a segmentation fault. Two switches inside the
            // animation's fifth of a second are enough, which is one hand on
            // the sidebar. An unmapped widget skips its animations outright
            // rather than starting them, so the strip is hidden across the
            // switch: no frame is drawn in between, and nothing is left
            // running to tick on a tab that has gone.
            bar.set_visible(false);
            bar.set_view(view.as_ref());
            bar.set_visible(true);
        }

        // Writing the sidebar's selection here would otherwise come straight
        // back as a selection change and re-enter this method. A row the hand
        // just selected, with others beside it by Shift, is left as the hand
        // left it; a selection that moved any other way collapses to its one
        // row, as a browser's does.
        if let Some(list) = imp.sidebar.borrow().as_ref() {
            let row = selected.and_then(|id| self.row_for(id));
            if !row.as_ref().is_some_and(|row| row.is_selected()) {
                imp.selecting.set(true);
                list.unselect_all();
                list.select_row(row.as_ref());
                imp.selecting.set(false);
            }
        }

        self.refresh();
        self.sync_files();
        self.sync_banner();
        self.focus_pane();
    }

    // --- tabs --------------------------------------------------------------

    /// Opens a tab in `project`, next to the selected one, with a single
    /// terminal starting where the selected tab's shell is, or with the host
    /// list if that is what `new-tab` says a tab is.
    pub fn open_tab(&self, project: Id) {
        let tab = match self.imp().settings.borrow().new_tab {
            NewTab::Shell => Tab::new(),
            NewTab::Hosts => Tab::with_pane(Pane::hosts()),
        };
        self.add_tab(project, tab);
    }

    /// Puts a tab the caller has built beside the selected one and selects it.
    /// Whether it went in, which is what tells the caller whether the widgets
    /// for its panes now exist.
    fn add_tab(&self, project: Id, tab: Tab) -> bool {
        let imp = self.imp();
        let Some(view) = imp.views.borrow().get(&project).cloned() else {
            return false;
        };

        let tab_id = tab.id();
        let position = view
            .selected_page()
            .map_or_else(|| view.n_pages(), |page| view.page_position(&page) + 1);

        if let Some(project) = imp.workspace.borrow_mut().project_mut(project) {
            project.insert_tab(position.max(0) as usize, tab);
        }

        let Some(page) = self.attach_tab(project, tab_id, position, true) else {
            return false;
        };
        view.set_selected_page(&page);
        self.refresh();
        true
    }

    /// Builds the widgets for a tab the model already holds, and starts a shell
    /// in every pane of it.
    ///
    /// One tab is one page holding one [`TuniGrid`]; a fresh tab has a single
    /// pane in it and a restored one has however many it was saved with, which
    /// is the only difference between opening a tab and restoring one.
    ///
    /// `requested` says whether somebody asked for this tab just now, as
    /// against a window putting back what it had. It decides one thing: a
    /// connection nobody asked for waits to be asked, because dialling one can
    /// want a password.
    fn attach_tab(
        &self,
        project: Id,
        tab: Id,
        position: i32,
        requested: bool,
    ) -> Option<adw::TabPage> {
        let imp = self.imp();
        let view = imp.views.borrow().get(&project).cloned()?;

        // Read before the page is inserted: inserting into an empty strip
        // selects the new tab, and the directory a new shell starts in is the
        // one the *previous* tab's shell was in.
        let fallback = self.directory_for_new_shell(project);
        let (name, panes) = {
            let workspace = imp.workspace.borrow();
            let entry = workspace.project(project)?.tab(tab)?;
            let panes: Vec<(Id, Option<String>, Content)> = entry
                .layout()
                .panes()
                .map(|pane| (pane.id(), pane.directory.clone(), pane.content.clone()))
                .collect();
            (entry.name().to_owned(), panes)
        };

        let grid = self.new_grid(tab);
        let page = view.insert(&grid, position);
        page.set_title(&name);
        page.set_live_thumbnail(true);
        // Whoever raised or cleared the mark, the foot hears of it. Through the
        // window the page is in now rather than the one that built it: a tab
        // dragged to another window takes its mark there.
        page.connect_needs_attention_notify(|page| {
            if let Some(window) = page.child().root().and_downcast::<TuniWindow>() {
                window.refresh_attention();
            }
        });
        imp.pages.borrow_mut().insert(tab, page.clone());

        // Every pane's widget exists before any of them is drawn, so the grid
        // is laid out once rather than once per pane.
        let started: Vec<(TuniTerminal, Id, Content, Option<PathBuf>)> = panes
            .into_iter()
            .filter_map(|(pane, directory, content)| {
                let cwd = directory
                    .map(PathBuf::from)
                    .filter(|path| path.is_dir())
                    .or_else(|| fallback.clone());
                if !matches!(content, Content::Terminal | Content::Ssh { .. }) {
                    self.new_content(tab, pane, &content, cwd, requested);
                    return None;
                }
                let terminal = self.new_terminal(tab, pane);
                if is_remote(&content) {
                    self.new_remote(tab, pane, &terminal);
                }
                Some((terminal, pane, content, cwd))
            })
            .collect();
        self.rebuild_grid(project, tab);
        for (terminal, pane, content, cwd) in started {
            self.start_session(&terminal, pane, &content, cwd, requested);
        }
        Some(page)
    }

    /// Opens a shell beside the focused pane, in the same tab.
    fn split(&self, edge: Edge) {
        let Some((project, tab)) = self.selected_tab() else {
            return;
        };
        let cwd = self.directory_for_new_shell(project);
        let pane = Pane::new();
        let pane_id = pane.id();
        if !self.insert_pane(project, tab, pane, edge) {
            return;
        }

        let terminal = self.new_terminal(tab, pane_id);
        self.rebuild_grid(project, tab);
        self.refresh();
        self.start_terminal(
            &terminal,
            pane_id,
            Launch {
                cwd,
                ..Launch::default()
            },
        );
    }

    /// Puts a pane the caller built into a tab's layout. `false` when the tab
    /// is gone, which is the caller's cue not to build a widget for it.
    fn insert_pane(&self, project: Id, tab: Id, pane: Pane, edge: Edge) -> bool {
        let imp = self.imp();
        let mut workspace = imp.workspace.borrow_mut();
        let Some(entry) = workspace
            .project_mut(project)
            .and_then(|project| project.tab_mut(tab))
        else {
            return false;
        };
        entry.layout_mut().split(pane, edge);
        true
    }

    /// A terminal for one pane, themed and remembered.
    fn new_terminal(&self, tab: Id, pane: Id) -> TuniTerminal {
        let imp = self.imp();
        let terminal = TuniTerminal::new();
        terminal.set_hexpand(true);
        terminal.set_vexpand(true);
        terminal.set_config(&imp.settings.borrow().terminal);
        terminal.set_agent_spinner(imp.settings.borrow().agents.spinner);
        terminal.set_theme(&self.theme());
        // A pane split off a broadcasting tab is part of it: the split is what
        // was asked for, and a pane that quietly stayed out would be one shell
        // in four not running what the other three ran.
        terminal.set_broadcast(self.broadcasting(tab));
        imp.terminals.borrow_mut().insert(pane, terminal.clone());
        self.watch_terminal(&terminal, tab, pane);
        terminal
    }

    /// Whether this tab sends what is typed in one pane to all of them.
    fn broadcasting(&self, tab: Id) -> bool {
        self.imp()
            .workspace
            .borrow()
            .projects()
            .iter()
            .find_map(|project| project.tab(tab))
            .is_some_and(|tab| tab.broadcast)
    }

    /// Turns broadcasting on or off for the tab in front.
    ///
    /// Per tab, and off again the moment the tab is closed with it: there is no
    /// setting for this and nothing remembers it, because a mode that types
    /// into several machines at once is one to leave on for a minute and not to
    /// find still on tomorrow.
    fn toggle_broadcast(&self) {
        let imp = self.imp();
        let Some((project, tab)) = self.selected_tab() else {
            return;
        };
        let on = {
            let mut workspace = imp.workspace.borrow_mut();
            let Some(entry) = workspace
                .project_mut(project)
                .and_then(|project| project.tab_mut(tab))
            else {
                return;
            };
            entry.broadcast = !entry.broadcast;
            entry.broadcast
        };

        self.apply_broadcast(tab, on);
        self.sync_banner();
        if on {
            // The panes are the ones in this tab, and the count is what makes
            // the difference between a mode and a mistake.
            let panes = self.terminal_panes(tab).len();
            self.toast(&format!("Typing goes to {panes} panes"));
        }
    }

    /// Tells every terminal in a tab whether it is broadcasting.
    fn apply_broadcast(&self, tab: Id, on: bool) {
        let terminals = self.imp().terminals.borrow();
        for pane in self.terminal_panes(tab) {
            if let Some(terminal) = terminals.get(&pane) {
                terminal.set_broadcast(on);
            }
        }
    }

    /// The panes of a tab that hold a terminal, in layout order.
    ///
    /// An editor, a diff or the host list is not one of them: broadcasting is
    /// about shells, and a keystroke meant for four prompts has no business
    /// landing in a file somebody is editing.
    fn terminal_panes(&self, tab: Id) -> Vec<Id> {
        let imp = self.imp();
        let terminals = imp.terminals.borrow();
        let workspace = imp.workspace.borrow();
        workspace
            .projects()
            .iter()
            .find_map(|project| project.tab(tab))
            .map(|tab| {
                tab.layout()
                    .panes()
                    .map(Pane::id)
                    .filter(|pane| terminals.contains_key(pane))
                    .collect()
            })
            .unwrap_or_default()
    }

    /// Repeats what one pane was sent into the others in its tab.
    fn broadcast_input(&self, tab: Id, from: Id, bytes: &[u8]) {
        let Some((this, _)) = self.owner(tab) else {
            return;
        };
        let terminals = this.imp().terminals.borrow().clone();
        for pane in this.terminal_panes(tab) {
            if pane == from {
                continue;
            }
            if let Some(terminal) = terminals.get(&pane) {
                terminal.send_bytes(bytes);
            }
        }
    }

    /// Shows the banner while the tab in front is broadcasting.
    fn sync_banner(&self) {
        let on = self
            .selected_tab()
            .is_some_and(|(_, tab)| self.broadcasting(tab));
        if let Some(banner) = self.imp().banner.borrow().as_ref() {
            banner.set_revealed(on);
        }
    }

    /// The bar an ssh pane wears above its terminal, wired to the one thing it
    /// offers.
    fn new_remote(&self, tab: Id, pane: Id, terminal: &TuniTerminal) -> TuniRemote {
        let remote = TuniRemote::new(terminal);
        remote.connect_open(glib::clone!(
            #[weak(rename_to = this)]
            self,
            #[weak]
            terminal,
            move || {
                let Some((this, project)) = this.owner(tab) else {
                    return;
                };
                let content = this.pane_content(project, tab, pane);
                if let Some(content) = content {
                    this.start_session(&terminal, pane, &content, None, true);
                }
            }
        ));
        self.imp().remotes.borrow_mut().insert(pane, remote.clone());
        remote
    }

    /// What a pane holds, read out of the model.
    fn pane_content(&self, project: Id, tab: Id, pane: Id) -> Option<Content> {
        self.imp()
            .workspace
            .borrow()
            .project(project)?
            .tab(tab)?
            .layout()
            .panes()
            .find(|entry| entry.id() == pane)
            .map(|entry| entry.content.clone())
    }

    /// The host list for one pane, wired to the three places a connection it is
    /// asked for can go, and to the one thing it cannot do itself, which is
    /// open the file it only reads.
    fn new_hosts(&self, tab: Id, pane: Id) -> TuniHosts {
        use crate::hosts::Message;

        let hosts = TuniHosts::new();
        hosts.set_hexpand(true);
        hosts.set_vexpand(true);
        hosts.connect_message(glib::clone!(
            #[weak(rename_to = this)]
            self,
            move |message| {
                let Some((this, project)) = this.owner(tab) else {
                    return;
                };
                match message {
                    Message::Connect(alias) => {
                        this.replace_pane(project, tab, pane, Pane::ssh(alias));
                    }
                    Message::LocalShell => this.replace_pane(project, tab, pane, Pane::new()),
                    Message::ConnectToSide(alias) => this.open_pane_to_side(Pane::ssh(alias)),
                    Message::ConnectInTab(alias) => this.open_pane(Pane::ssh(alias)),
                    Message::Browse(alias) => this.browse_files(&alias),
                    Message::OpenFile(path, line) => this.open_file_at(&path, line),
                    Message::RunLocally(argv) => this.run_locally(&argv),
                    Message::RunSnippet(aliases, name) => this.run_snippet_on(aliases, &name),
                }
            }
        ));
        self.imp().hosts.borrow_mut().insert(pane, hosts.clone());
        hosts
    }

    /// A host's files beside the ones here, for one pane. The local side asks
    /// the window for what it cannot do itself, the same way the panel's
    /// Files page does.
    fn new_browser(&self, pane: Id, alias: &str, directory: &Path, dial: bool) -> TuniBrowser {
        let browser = TuniBrowser::new(alias, directory, dial);
        browser.set_hexpand(true);
        browser.set_vexpand(true);
        browser.files().connect_message(glib::clone!(
            #[weak(rename_to = this)]
            self,
            move |message| this.files_message(&message)
        ));
        self.imp()
            .browsers
            .borrow_mut()
            .insert(pane, browser.clone());
        browser
    }

    /// Opens a host's files beside the pane being worked in, with this
    /// machine's side where a new shell would start.
    fn browse_files(&self, alias: &str) {
        let directory = self
            .selected_tab()
            .and_then(|(project, _)| self.directory_for_new_shell(project))
            .map(|path| path.to_string_lossy().into_owned());
        self.open_pane_to_side(Pane::sftp(alias.to_owned(), directory));
    }

    /// Puts something else in a pane that is already on screen: the model, the
    /// widget, and the session that goes with it.
    ///
    /// The tile stays the same tile. That is the whole of what picking a host
    /// in the launcher does, and it is why the list is a pane rather than a
    /// dialog: it is standing in the place the connection is about to be.
    fn replace_pane(&self, project: Id, tab: Id, pane: Id, replacement: Pane) {
        let content = replacement.content.clone();
        {
            let mut workspace = self.imp().workspace.borrow_mut();
            let Some(entry) = workspace
                .project_mut(project)
                .and_then(|project| project.pane_mut(tab, pane))
            else {
                return;
            };
            entry.replace_with(replacement);
        }
        let cwd = self.directory_for_new_shell(project);
        self.forget_pane(pane);
        self.fill_pane(project, tab, pane, &content, cwd);
    }

    /// Builds, draws and starts what a pane holds, for a pane already in the
    /// layout. Every way of opening one that is not a whole tab goes through
    /// here; a tab builds all of its panes before drawing any of them.
    fn fill_pane(&self, project: Id, tab: Id, pane: Id, content: &Content, cwd: Option<PathBuf>) {
        let terminal = match content {
            Content::Terminal | Content::Ssh { .. } => {
                let terminal = self.new_terminal(tab, pane);
                if is_remote(content) {
                    self.new_remote(tab, pane, &terminal);
                }
                Some(terminal)
            }
            _ => {
                self.new_content(tab, pane, content, cwd.clone(), true);
                None
            }
        };
        self.rebuild_grid(project, tab);
        self.refresh();
        self.focus_pane();
        if let Some(terminal) = terminal {
            self.start_session(&terminal, pane, content, cwd, true);
        }
    }

    /// An editor for one pane, opened on a file and remembered.
    fn new_editor(&self, tab: Id, pane: Id, path: &Path) -> TuniEditor {
        let imp = self.imp();
        let editor = TuniEditor::new();
        editor.set_hexpand(true);
        editor.set_vexpand(true);
        editor.set_dark(adw::StyleManager::default().is_dark());
        editor.set_wrap(imp.settings.borrow().wrap_lines);
        editor.open(path);
        if let Some(cursor) = imp.pending_cursors.borrow_mut().remove(&pane) {
            editor.set_cursor(cursor);
        }
        // The tab marks itself while the file is unsaved, so the mark has to
        // arrive as the file becomes dirty rather than at the next redraw.
        editor.connect_changed(glib::clone!(
            #[weak(rename_to = this)]
            self,
            move || this.refresh_names()
        ));
        editor.connect_focused(glib::clone!(
            #[weak(rename_to = this)]
            self,
            move || {
                if let Some((this, project)) = this.owner(tab) {
                    this.pane_focused(project, tab, pane);
                }
            }
        ));
        if tuni_core::sftp::origin(path).is_some() {
            // A copy restored with the session was not fetched in this run,
            // and the time a fetch left on it is the far end's.
            if let Some(seen) = tuni_core::sftp::seen(path) {
                imp.remote_seen
                    .borrow_mut()
                    .entry(path.to_path_buf())
                    .or_insert(seen);
            }
            let local = path.to_path_buf();
            editor.connect_saved(glib::clone!(
                #[weak(rename_to = this)]
                self,
                move || this.send_back(local.clone(), false)
            ));
        }
        imp.editors.borrow_mut().insert(pane, editor.clone());
        editor
    }

    /// Whether a pane in any project already has `path` open, or it holds a
    /// save the far end has not taken yet. Either way, fetching over it would
    /// lose something.
    pub fn is_editing(&self, path: &Path) -> bool {
        self.imp().unsent.borrow().contains(path)
            || self
                .imp()
                .editors
                .borrow()
                .values()
                .any(|editor| editor.path() == path)
    }

    /// Opens a copy of a remote file that has just been fetched, remembering
    /// what the far end had so a save can tell whether it still does.
    pub fn edit_fetched(&self, local: &Path) {
        if let Some(seen) = tuni_core::sftp::seen(local) {
            self.imp()
                .remote_seen
                .borrow_mut()
                .insert(local.to_path_buf(), seen);
        }
        self.open_file(local);
    }

    /// Sends a saved copy back to the host it came from, asking first when the
    /// file there has changed since.
    ///
    /// ponytail: one ssh channel per save, on a shared connection or a fresh
    /// login without one. A session per edited host if saves feel slow.
    fn send_back(&self, local: PathBuf, force: bool) {
        use tuni_core::sftp::{SaveBack, Session};
        let imp = self.imp();
        let Some((alias, remote)) = tuni_core::sftp::origin(&local) else {
            return;
        };
        imp.unsent.borrow_mut().insert(local.clone());
        if let Some(again) = imp.uploading.borrow_mut().get_mut(&local) {
            *again = true;
            return;
        }
        imp.uploading.borrow_mut().insert(local.clone(), false);
        let seen = imp.remote_seen.borrow().get(&local).copied();
        glib::spawn_future_local(glib::clone!(
            #[weak(rename_to = this)]
            self,
            async move {
                let host = alias.clone();
                let (from, to) = (local.clone(), remote.clone());
                let sent = gio::spawn_blocking(move || {
                    let control = crate::hosts::control();
                    let argv = tuni_core::ssh::sftp_command(&tuni_core::ssh::host(&host), &control);
                    let mut session = Session::open(&argv)?;
                    session.send_back(&from, &to, seen, force).ok_or_else(|| {
                        session
                            .failure()
                            .cloned()
                            .unwrap_or_else(|| tuni_core::files::Failure {
                                message: format!("Couldn't send {to} back."),
                                detail: String::from("The connection ended."),
                            })
                    })
                })
                .await;
                let again = this
                    .imp()
                    .uploading
                    .borrow_mut()
                    .remove(&local)
                    .unwrap_or(false);
                let editor = this
                    .imp()
                    .editors
                    .borrow()
                    .values()
                    .find(|editor| editor.path() == local)
                    .cloned();
                match sent {
                    Ok(Ok(SaveBack::Sent(now))) => {
                        this.imp().unsent.borrow_mut().remove(&local);
                        this.imp()
                            .remote_seen
                            .borrow_mut()
                            .insert(local.clone(), now);
                        if again {
                            this.send_back(local, false);
                        }
                    }
                    Ok(Ok(SaveBack::Changed)) => {
                        let name = Path::new(&remote)
                            .file_name()
                            .map(|name| name.to_string_lossy().into_owned())
                            .unwrap_or_else(|| remote.clone());
                        let dialog = adw::AlertDialog::new(
                            Some(&format!("Overwrite “{name}” on {alias}?")),
                            Some(
                                "It has changed there since it was opened here, or is not \
                                 there any more. Overwriting replaces it with what you saved; \
                                 your copy stays saved here either way.",
                            ),
                        );
                        dialog.add_response("cancel", "Cancel");
                        dialog.add_response("overwrite", "Overwrite");
                        dialog.set_response_appearance(
                            "overwrite",
                            adw::ResponseAppearance::Destructive,
                        );
                        dialog.set_default_response(Some("cancel"));
                        dialog.set_close_response("cancel");
                        if dialog.choose_future(Some(&this)).await == "overwrite" {
                            this.send_back(local, true);
                        }
                    }
                    Ok(Err(failure)) => {
                        let said = format!("{} {}", failure.message, failure.detail);
                        match editor {
                            Some(editor) => editor.show_error(&said),
                            None => {
                                let dialog = adw::AlertDialog::new(
                                    Some(&failure.message),
                                    Some(&failure.detail),
                                );
                                dialog.add_response("close", "Close");
                                dialog.present(Some(&this));
                            }
                        }
                    }
                    Err(_) => {}
                }
            }
        ));
    }

    /// A diff for one pane, opened on a file and remembered.
    fn new_diff(&self, tab: Id, pane: Id, path: &Path, staged: bool) -> TuniDiff {
        let imp = self.imp();
        let diff = TuniDiff::new();
        diff.set_hexpand(true);
        diff.set_vexpand(true);
        diff.set_theme(&self.theme());
        diff.open(path, staged);
        diff.connect_focused(glib::clone!(
            #[weak(rename_to = this)]
            self,
            move || {
                if let Some((this, project)) = this.owner(tab) {
                    this.pane_focused(project, tab, pane);
                }
            }
        ));
        // Staging from the diff changes what the panel is showing, and the
        // panel would otherwise not know until its next poll.
        diff.connect_applied(glib::clone!(
            #[weak(rename_to = this)]
            self,
            move || this.refresh_git()
        ));
        imp.diffs.borrow_mut().insert(pane, diff.clone());
        diff
    }

    /// Reads the repository again, and every diff on screen with it.
    fn refresh_git(&self) {
        let imp = self.imp();
        if let Some(git) = imp.panel_view.borrow().as_ref().and_then(TuniPanel::git) {
            git.poll();
        }
        for diff in imp.diffs.borrow().values() {
            diff.reload();
        }
    }

    // --- files in panes ----------------------------------------------------

    /// Opens a file in a tab of its own, next to the selected one.
    pub fn open_file(&self, path: &Path) {
        self.open_pane(Pane::file(path.to_path_buf()));
    }

    /// The same, landing on one line: what "this host is declared here" means
    /// when the file it points into is a hundred blocks long. The pane that
    /// opens takes the focus, so it is the one to ask.
    pub fn open_file_at(&self, path: &Path, line: usize) {
        self.open_file(path);
        if let Some(editor) = self.active_editor() {
            editor.set_line(line);
        }
    }

    /// Opens what changed in a file the same way: the working tree against the
    /// index, or the index against HEAD.
    pub fn open_diff(&self, path: &Path, staged: bool) {
        self.open_pane(Pane::diff(path.to_path_buf(), staged));
    }

    /// Puts a pane in a tab of its own, next to the selected one.
    ///
    /// What the pane holds, already open somewhere in this project, is shown
    /// where it is rather than opened twice — the same rule kero has, and the
    /// reason a second click on a file in the panel goes back to the work in
    /// progress instead of throwing it away.
    fn open_pane(&self, pane: Pane) {
        if self.show_pane(&pane.content) {
            return;
        }
        let Some(project) = self.imp().workspace.borrow().selected_id() else {
            return;
        };
        let imp = self.imp();
        let Some(view) = imp.views.borrow().get(&project).cloned() else {
            return;
        };

        let tab = Tab::with_pane(pane);
        let tab_id = tab.id();
        let position = view
            .selected_page()
            .map_or_else(|| view.n_pages(), |page| view.page_position(&page) + 1);
        if let Some(project) = imp.workspace.borrow_mut().project_mut(project) {
            project.insert_tab(position.max(0) as usize, tab);
        }

        let Some(page) = self.attach_tab(project, tab_id, position, true) else {
            return;
        };
        view.set_selected_page(&page);
        self.refresh();
        self.focus_pane();
    }

    /// Opens a file beside the focused pane, in the tab already on screen.
    pub fn open_file_to_side(&self, path: &Path) {
        self.open_pane_to_side(Pane::file(path.to_path_buf()));
    }

    /// The same for a diff, which is how a file and its changes end up side by
    /// side.
    pub fn open_diff_to_side(&self, path: &Path, staged: bool) {
        self.open_pane_to_side(Pane::diff(path.to_path_buf(), staged));
    }

    fn open_pane_to_side(&self, pane: Pane) {
        let Some((project, tab)) = self.selected_tab() else {
            self.open_pane(pane);
            return;
        };
        if self.show_pane_in(tab, &pane.content) {
            return;
        }
        let pane_id = pane.id();
        let content = pane.content.clone();
        if !self.insert_pane(project, tab, pane, Edge::Right) {
            return;
        }
        let cwd = self.directory_for_new_shell(project);
        self.fill_pane(project, tab, pane_id, &content, cwd);
    }

    /// Builds whatever a pane holds, for a pane already in the layout. Not a
    /// terminal or a connection: those need a directory to start in and
    /// something to start, which only the caller knows.
    ///
    /// `cwd` is where a file browser's local side starts, and `requested`
    /// whether it may dial its host, the same two things a connection is told.
    fn new_content(
        &self,
        tab: Id,
        pane: Id,
        content: &Content,
        cwd: Option<PathBuf>,
        requested: bool,
    ) {
        match content {
            Content::Sftp { alias } => {
                let dial = requested || self.settings().ssh_reconnect_on_restore;
                let directory = cwd.unwrap_or_else(glib::home_dir);
                self.new_browser(pane, alias, &directory, dial);
            }
            Content::Terminal | Content::Ssh { .. } => (),
            Content::File(path) => {
                self.new_editor(tab, pane, path);
            }
            Content::Diff { path, staged } => {
                self.new_diff(tab, pane, path, *staged);
            }
            Content::Hosts => {
                self.new_hosts(tab, pane);
            }
        }
    }

    /// Brings a pane already open in this project back on screen. `false` when
    /// nothing in it is showing that.
    fn show_pane(&self, content: &Content) -> bool {
        if is_remote(content) {
            return false;
        }
        let imp = self.imp();
        let found = {
            let workspace = imp.workspace.borrow();
            let Some(project) = workspace.selected_project() else {
                return false;
            };
            project.tabs().iter().find_map(|tab| {
                tab.layout()
                    .panes()
                    .find(|pane| &pane.content == content)
                    .map(|pane| (tab.id(), pane.id()))
            })
        };
        let Some((tab, pane)) = found else {
            return false;
        };
        if let Some(page) = imp.pages.borrow().get(&tab).cloned()
            && let Some(view) = self.selected_view()
        {
            view.set_selected_page(&page);
        }
        self.focus_pane_at(tab, pane);
        true
    }

    /// The same, for one tab: what splitting to the side checks before it
    /// splits.
    fn show_pane_in(&self, tab: Id, content: &Content) -> bool {
        if is_remote(content) {
            return false;
        }
        let found = {
            let workspace = self.imp().workspace.borrow();
            workspace
                .selected_project()
                .and_then(|project| project.tab(tab))
                .and_then(|tab| {
                    tab.layout()
                        .panes()
                        .find(|pane| &pane.content == content)
                        .map(tuni_core::panes::Pane::id)
                })
        };
        let Some(pane) = found else {
            return false;
        };
        self.focus_pane_at(tab, pane);
        true
    }

    /// Moves the focus to one pane of a tab, in the model and on screen.
    fn focus_pane_at(&self, tab: Id, pane: Id) {
        let imp = self.imp();
        {
            let mut workspace = imp.workspace.borrow_mut();
            let Some(layout) = workspace
                .selected_project_mut()
                .and_then(|project| project.tab_mut(tab))
                .map(Tab::layout_mut)
            else {
                return;
            };
            layout.focus(pane);
        }
        if let Some(grid) = imp.grids.borrow().get(&tab) {
            grid.set_focused(pane);
        }
        self.refresh();
        self.focus_pane();
    }

    /// Starts what a pane holds: a shell straight away, or a connection once
    /// `ssh` has been asked what its command line should be. That question is
    /// a subprocess, so it is not asked on this thread and the pane sits empty
    /// until the answer comes back.
    ///
    /// `requested` is the reconnect rule, which is to dial exactly when doing
    /// so cannot ask anybody anything. Somebody who pressed Connect is there
    /// to answer a prompt. A window putting its panes back is not, so it
    /// dials only where a shared connection is already open and there is
    /// nothing left to authenticate; the rest come back as an offer.
    /// `ssh-reconnect-on-restore` is how somebody whose hosts all answer to an
    /// agent says they would rather have the panes than the question.
    fn start_session(
        &self,
        terminal: &TuniTerminal,
        pane: Id,
        content: &Content,
        cwd: Option<PathBuf>,
        requested: bool,
    ) {
        let Content::Ssh { alias } = content else {
            self.start_terminal(
                terminal,
                pane,
                Launch {
                    cwd,
                    ..Launch::default()
                },
            );
            return;
        };
        let alias = alias.clone();
        let name = alias.clone();
        self.leave_reconnect(pane);
        let due = self.imp().due.borrow_mut().remove(&pane);
        let settings = self.settings();
        let term = settings.ssh_term.clone();
        let dial = requested || settings.ssh_reconnect_on_restore;
        glib::spawn_future_local(glib::clone!(
            #[weak(rename_to = this)]
            self,
            #[weak]
            terminal,
            async move {
                let Ok((painted, dialled)) = gio::spawn_blocking(move || {
                    let meta = tuni_core::ssh::Notes::load().get(&alias);
                    // Looked up whether or not the pane dials, so a pane a
                    // restore left waiting for Connect is in the host's colors
                    // already.
                    let painted = tuni_core::theme::theme(&meta.theme);
                    let control = tuni_core::ssh::Control::new(
                        settings.ssh_control_persist,
                        settings.ssh_share_connections,
                    );
                    let host = tuni_core::ssh::host(&alias);
                    let destination = host.target();
                    if !dial && !control.is_live(&destination) {
                        return (painted, None);
                    }
                    // The snippet is read here because it is a file and this is
                    // the thread that reads files. Nothing is typed unless the
                    // host names one or the pane was opened to run one.
                    let waited = due.or_else(|| greeting(&meta));
                    // Subprocesses of its own — the keyring and `ssh-keygen -F`
                    // — so it belongs on this thread with the rest of them.
                    // Empty unless the host has a saved password, which is the
                    // pane asking in the terminal the way it always has.
                    let askpass = tuni_core::secrets::askpass(&destination);
                    (
                        painted,
                        Some((
                            tuni_core::ssh::command(&host, &control),
                            destination,
                            waited,
                            askpass,
                        )),
                    )
                })
                .await
                else {
                    return;
                };
                terminal.pin_theme(painted);
                let remote = this.imp().remotes.borrow().get(&pane).cloned();
                let Some((argv, destination, waited, askpass)) = dialled else {
                    if let Some(remote) = remote {
                        remote.set_idle(&format!("Not connected to {name}"), "Connect");
                    }
                    return;
                };
                if let Some(body) = waited {
                    this.type_on_connect(&terminal, body);
                }
                // Written down before the pane starts, so a connection is on the
                // list to be hung up from the moment there is one to hang up.
                crate::hosts::opened(destination);
                if let Some(remote) = remote {
                    remote.set_running();
                }
                this.start_terminal(
                    &terminal,
                    pane,
                    Launch {
                        argv,
                        env: std::iter::once(("TERM".to_owned(), term))
                            .chain(askpass)
                            .collect(),
                        ..Launch::default()
                    },
                );
            }
        ));
    }

    /// Types a host's on-connect snippet, once there is a connection to type it
    /// into.
    ///
    /// Waiting is the whole of this. Sent too early the text goes wherever the
    /// login went, and a password prompt is one of the places that could be.
    /// The pane's own terminal is the signal: `ssh` reads a password, a
    /// passphrase or a host-key answer a line at a time, and takes the terminal
    /// raw only once the session is up, master and mux client alike.
    ///
    /// The control socket was the signal before, and it cannot be one. With
    /// sharing on, `%C` names one socket per host, so a second pane dialled
    /// while the first was still logging in sees that socket appear while it is
    /// sitting at its own password prompt. With sharing off there is no socket
    /// at all and the snippet was never typed.
    ///
    /// A connection that is not up within the minute gets nothing typed, which
    /// is the safe way to be wrong.
    fn type_on_connect(&self, terminal: &TuniTerminal, body: String) {
        glib::spawn_future_local(glib::clone!(
            #[weak]
            terminal,
            async move {
                for _ in 0..CONNECT_TRIES {
                    glib::timeout_future(CONNECT_INTERVAL).await;
                    // Into this pane only. `send_text` is what the keyboard
                    // goes through, and in a tab that broadcasts it would type
                    // one host's snippet into every other pane in the tab.
                    if terminal.is_raw() {
                        terminal.send_bytes(body.as_bytes());
                        return;
                    }
                }
            }
        ));
    }

    /// Starts a shell once its widget has been allocated.
    ///
    /// The shell learns its window size from that first allocation, so starting
    /// it any earlier opens it at 80x24 and corrects it under its own feet. The
    /// first window starts its shells before it has been laid out at all, on
    /// purpose; see `build_window`.
    ///
    /// A restored pane replays what it had printed once the shell is up, so the
    /// old output sits above the new prompt rather than racing it.
    fn start_terminal(&self, terminal: &TuniTerminal, pane: Id, launch: Launch) {
        glib::idle_add_local_once(glib::clone!(
            #[weak(rename_to = this)]
            self,
            #[weak]
            terminal,
            move || {
                // Taken out before the start is attempted: a shell that fails
                // to start is a pane that will never replay this, and the
                // entry would otherwise sit in the map for the window's life.
                let history = this.imp().pending_history.borrow_mut().remove(&pane);
                if let Err(error) = terminal.start(&launch) {
                    let dialog = adw::AlertDialog::new(Some("Cannot start shell"), Some(&error));
                    dialog.add_response("close", "Close");
                    dialog.present(Some(&this));
                    return;
                }
                if let Some(text) = history {
                    terminal.restore_history(&text);
                }
                // The keyboard goes where the model says it should, not to
                // whichever shell happened to start last.
                this.focus_pane();
            }
        ));
    }

    /// Where the next shell in `project` should start.
    ///
    /// A project with nothing to inherit — no shell has said where it is and
    /// no directory is pinned — falls back twice over. While the window holds
    /// a single project, the shell lands in the process's own directory,
    /// because `tuni` run from a checkout is expected to open there the way
    /// any terminal does. As soon as a second project exists the fallback is
    /// the home directory for all of them: a fresh project is a fresh start
    /// rather than a continuation of whatever launched the window, and by
    /// then a shell that reports its directory has had every chance to — the
    /// window does not remember which project was first just to keep the
    /// checkout fallback alive for it.
    fn directory_for_new_shell(&self, project: Id) -> Option<PathBuf> {
        let imp = self.imp();
        let inherit = imp.settings.borrow().new_tab_inherits_directory;
        let workspace = imp.workspace.borrow();
        let first = workspace.projects().len() <= 1;
        workspace
            .project(project)
            .and_then(|project| project.directory_for_new_tab(inherit).map(PathBuf::from))
            .filter(|path| path.is_dir())
            .or_else(|| {
                if first {
                    std::env::current_dir().ok()
                } else {
                    Some(glib::home_dir())
                }
            })
    }

    /// The widget one tab's panes live in, listening for what only the pointer
    /// can decide.
    fn new_grid(&self, tab: Id) -> TuniGrid {
        let grid = TuniGrid::new();
        grid.connect_message(glib::clone!(
            #[weak(rename_to = this)]
            self,
            move |message| {
                if let Some((this, project)) = this.owner(tab) {
                    this.grid_message(project, tab, message);
                }
            }
        ));
        self.imp().grids.borrow_mut().insert(tab, grid.clone());
        grid
    }

    fn grid_message(&self, project: Id, tab: Id, message: Message) {
        let imp = self.imp();
        // The pointer moving over a pane. Handing it the keyboard is all this
        // does, and the pane taking the keyboard moves the ring and the model
        // the way a click does. Only in the window being typed into: a pointer
        // crossing a window in the background is on its way somewhere else.
        if let Message::Focus(pane) = message {
            if imp.settings.borrow().focus_follows_mouse && self.is_active() {
                self.give_keyboard(pane);
            }
            return;
        }
        let mut reshaped = false;
        {
            let mut workspace = imp.workspace.borrow_mut();
            let Some(layout) = workspace
                .project_mut(project)
                .and_then(|project| project.tab_mut(tab))
                .map(Tab::layout_mut)
            else {
                return;
            };
            match message {
                Message::Focus(_) => {}
                Message::Move(dragged, edge, target) => {
                    layout.move_pane(dragged, edge, target);
                    reshaped = true;
                }
                Message::Columns(weights) => layout.set_column_weights(&weights),
                Message::Panes(column, weights) => layout.set_pane_weights(column, &weights),
            }
        }
        if reshaped {
            self.rebuild_grid(project, tab);
        }
        self.refresh();
        if reshaped {
            self.focus_pane();
        }
    }

    /// Draws a tab's layout again, and hands the keyboard back to the pane that
    /// had it.
    fn rebuild_grid(&self, project: Id, tab: Id) {
        let imp = self.imp();
        let Some(grid) = imp.grids.borrow().get(&tab).cloned() else {
            return;
        };
        let layout = imp
            .workspace
            .borrow()
            .project(project)
            .and_then(|project| project.tab(tab))
            .map(|tab| tab.layout().clone());
        let Some(layout) = layout else {
            return;
        };
        // A copy of the map rather than a borrow of it: rebuilding moves the
        // keyboard between widgets, and a shell that hangs up while that
        // happens goes straight for these maps.
        grid.rebuild(&layout, &self.pane_widgets());
    }

    /// What every pane holds, by pane id: a terminal, or the editor that took
    /// its place. The grid draws whatever it is given and knows the difference
    /// between the two no better than the layout does.
    fn pane_widgets(&self) -> HashMap<Id, gtk::Widget> {
        let imp = self.imp();
        let mut widgets: HashMap<Id, gtk::Widget> = imp
            .terminals
            .borrow()
            .iter()
            .map(|(id, terminal)| (*id, terminal.clone().upcast()))
            .collect();
        widgets.extend(
            imp.editors
                .borrow()
                .iter()
                .map(|(id, editor)| (*id, editor.clone().upcast())),
        );
        widgets.extend(
            imp.diffs
                .borrow()
                .iter()
                .map(|(id, diff)| (*id, diff.clone().upcast())),
        );
        widgets.extend(
            imp.hosts
                .borrow()
                .iter()
                .map(|(id, hosts)| (*id, hosts.clone().upcast())),
        );
        widgets.extend(
            imp.browsers
                .borrow()
                .iter()
                .map(|(id, browser)| (*id, browser.clone().upcast())),
        );
        // Last, so a connection's bar replaces the bare terminal already
        // entered for it above.
        widgets.extend(
            imp.remotes
                .borrow()
                .iter()
                .map(|(id, remote)| (*id, remote.clone().upcast())),
        );
        widgets
    }

    /// Follows one terminal: its title names the tab and the project, its
    /// working directory is where the next shell starts, its bell marks the tab
    /// when it is not the one on screen, clicking into it moves the focus ring,
    /// and its shell's death closes the pane.
    fn watch_terminal(&self, terminal: &TuniTerminal, tab: Id, pane: Id) {
        terminal.connect_notify_local(
            Some("title"),
            glib::clone!(
                #[weak(rename_to = this)]
                self,
                move |terminal: &TuniTerminal, _| {
                    // The window and the project as they are now, which is not
                    // where this handler was wired if the tab has since been
                    // dragged out into a window of its own.
                    let Some((this, project)) = this.owner(tab) else {
                        return;
                    };
                    let title = terminal.title();
                    if let Some(entry) = this
                        .imp()
                        .workspace
                        .borrow_mut()
                        .project_mut(project)
                        .and_then(|project| project.pane_mut(tab, pane))
                    {
                        entry.title = title;
                    }
                    this.refresh();
                }
            ),
        );

        terminal.connect_notify_local(
            Some("cwd"),
            glib::clone!(
                #[weak(rename_to = this)]
                self,
                move |terminal: &TuniTerminal, _| {
                    let Some((this, project)) = this.owner(tab) else {
                        return;
                    };
                    let cwd = terminal.cwd();
                    if let Some(entry) = this
                        .imp()
                        .workspace
                        .borrow_mut()
                        .project_mut(project)
                        .and_then(|project| project.pane_mut(tab, pane))
                    {
                        // A remote shell's OSC 7 names a directory on the
                        // machine it is running on, and a bare path carries no
                        // host to tell it apart from one here. Taking it would
                        // drag the file tree and everything beside it to a
                        // local directory that happens to have the same name.
                        if is_remote(&entry.content) {
                            return;
                        }
                        entry.directory = cwd;
                    }
                    this.refresh();
                }
            ),
        );

        terminal.connect_notify_local(
            Some("working"),
            glib::clone!(
                #[weak(rename_to = this)]
                self,
                move |terminal: &TuniTerminal, _| {
                    let Some((this, project)) = this.owner(tab) else {
                        return;
                    };
                    let imp = this.imp();
                    if terminal.property::<bool>("working") {
                        imp.working.borrow_mut().insert(pane, (project, tab));
                        imp.finished.borrow_mut().remove(&pane);
                    } else if imp.working.borrow_mut().remove(&pane).is_some() {
                        // Only a pane that was working can finish, and only
                        // into a tab nobody is looking at: an answer that
                        // arrived on screen has already been seen, so marking
                        // it would be a mark to dismiss for nothing. The bell
                        // decides the same way.
                        let watched = imp
                            .pages
                            .borrow()
                            .get(&tab)
                            .is_some_and(adw::TabPage::is_selected);
                        let (agents, rings) = {
                            let settings = imp.settings.borrow();
                            (settings.agents, settings.terminal.bell)
                        };
                        if !watched && agents.mark {
                            imp.finished.borrow_mut().insert(pane, (project, tab));
                        }
                        // A banner carries further than a mark, so it goes out
                        // for a window sitting behind another one too: a mark
                        // on a tab in a window nobody has in front of them is
                        // a mark nobody sees.
                        if agents.notify && (!watched || !this.is_active()) {
                            let where_from =
                                terminal.title().unwrap_or_else(|| "a terminal".to_owned());
                            this.notify_desktop(pane, "Agent finished", &where_from);
                            // A silenced bell is silenced everywhere it would
                            // have been heard, the same as one a command rings.
                            if agents.bell && rings {
                                terminal.error_bell();
                            }
                        }
                    }
                    this.refresh_agents();
                }
            ),
        );

        // The keyboard is GTK's to give; the model is told where it went rather
        // than asked to move it, which is what keeps a click and a shortcut
        // ending in the same place.
        terminal.connect_notify_local(
            Some("has-focus"),
            glib::clone!(
                #[weak(rename_to = this)]
                self,
                move |terminal: &TuniTerminal, _| {
                    let Some((this, project)) = this.owner(tab) else {
                        return;
                    };
                    if terminal.has_focus() {
                        this.pane_focused(project, tab, pane);
                    }
                }
            ),
        );

        terminal.connect_closure(
            "bell",
            false,
            glib::closure_local!(
                #[weak(rename_to = this)]
                self,
                move |terminal: TuniTerminal| {
                    let Some((this, _)) = this.owner(tab) else {
                        return;
                    };
                    if let Some(page) = this.imp().pages.borrow().get(&tab)
                        && !page.is_selected()
                    {
                        page.set_needs_attention(true);
                    }
                    // A bell in the pane being worked in has already been
                    // heard. One from a pane that is out of sight — another
                    // tab, another window on top — is the case the desktop is
                    // for.
                    if !terminal.has_focus() || !this.is_active() {
                        let where_from =
                            terminal.title().unwrap_or_else(|| "a terminal".to_owned());
                        this.notify_desktop(pane, "Bell", &where_from);
                    }
                }
            ),
        );

        // A build or a test run that ended while its tab was somewhere else.
        // Judged the way the bell is judged, and for the same reason: a command
        // whose last line is already on screen has told the person watching it,
        // and a second telling is noise. Walking away is what this is for.
        terminal.connect_closure(
            "command-finished",
            false,
            glib::closure_local!(
                #[weak(rename_to = this)]
                self,
                move |terminal: TuniTerminal, command: String, seconds: u64| {
                    let Some((this, _)) = this.owner(tab) else {
                        return;
                    };
                    if terminal.has_focus() && this.is_active() {
                        return;
                    }
                    if let Some(page) = this.imp().pages.borrow().get(&tab)
                        && !page.is_selected()
                    {
                        page.set_needs_attention(true);
                    }
                    this.notify_desktop(
                        pane,
                        &format!("{command} finished"),
                        &format!("After {}", duration(seconds)),
                    );
                }
            ),
        );

        terminal.connect_closure(
            "broadcast",
            false,
            glib::closure_local!(
                #[weak(rename_to = this)]
                self,
                move |_: TuniTerminal, bytes: glib::Bytes| {
                    this.broadcast_input(tab, pane, &bytes);
                }
            ),
        );

        terminal.connect_closure(
            "desktop-notify",
            false,
            glib::closure_local!(
                #[weak(rename_to = this)]
                self,
                move |_: TuniTerminal, title: String, body: String| {
                    if let Some((this, _)) = this.owner(tab) {
                        this.notify_desktop(pane, &title, &body);
                    }
                }
            ),
        );

        terminal.connect_closure(
            "clipboard-copied",
            false,
            glib::closure_local!(
                #[weak(rename_to = this)]
                self,
                move |_: TuniTerminal, cleared: bool| {
                    let Some((this, _)) = this.owner(tab) else {
                        return;
                    };
                    this.toast(if cleared {
                        "Cleared clipboard"
                    } else {
                        "Copied to clipboard"
                    });
                }
            ),
        );

        terminal.connect_closure(
            "exited",
            false,
            glib::closure_local!(
                #[weak(rename_to = this)]
                self,
                move |_: TuniTerminal, code: i32| {
                    if let Some((this, project)) = this.owner(tab) {
                        this.session_ended(project, tab, pane, code);
                    }
                }
            ),
        );
    }

    /// A pane's session ended.
    ///
    /// A shell that exits closes its pane, because that is what typing `exit`
    /// asks for. A connection that ends does not: a mistyped hostname, a
    /// refused key or a dropped link leaves an explanation on the screen, and
    /// closing the pane throws the explanation away with it.
    fn session_ended(&self, project: Id, tab: Id, pane: Id, code: i32) {
        let Some(Content::Ssh { alias }) = self.pane_content(project, tab, pane) else {
            self.close_pane(project, tab, pane);
            return;
        };
        let Some(remote) = self.imp().remotes.borrow().get(&pane).cloned() else {
            return;
        };
        let Some(terminal) = self.imp().terminals.borrow().get(&pane).cloned() else {
            return;
        };
        // Forty lines is the whole warning with room to spare, and all that is
        // read: what ssh says last is the only part that is about this attempt.
        let text = terminal.text(40).unwrap_or_default();
        let code = u32::try_from(code).ok();
        let settings = self.settings();
        glib::spawn_future_local(glib::clone!(
            #[weak(rename_to = this)]
            self,
            #[weak]
            remote,
            #[weak]
            terminal,
            async move {
                let looked = alias.clone();
                // `ssh -G` for the key, `ssh -O check` for a shared line: both
                // subprocesses, and asked only when the screen calls for them.
                let read = gio::spawn_blocking(move || {
                    let destination = tuni_core::ssh::host(&looked).target();
                    match tuni_core::ssh::changed_key(&text) {
                        Some(key) if key.belongs_to(&tuni_core::ssh::describe(&destination)) => {
                            Err(key)
                        }
                        _ => Ok(tuni_core::ssh::ending(code, &text, || {
                            tuni_core::ssh::Control::new(
                                settings.ssh_control_persist,
                                settings.ssh_share_connections,
                            )
                            .is_live(&destination)
                        })),
                    }
                })
                .await;
                // Closed, or started again, while ssh was being asked, which
                // makes the answer about a session that is no longer on screen.
                let current = this.imp().remotes.borrow().get(&pane) == Some(&remote);
                if !current || terminal.is_running() {
                    return;
                }
                let disconnected = format!("Disconnected from {alias}");
                match read {
                    Ok(Err(key)) => remote.set_offer(
                        &format!("The host key of {alias} has changed"),
                        "Forget Old Key",
                        glib::clone!(
                            #[weak]
                            this,
                            #[weak]
                            remote,
                            move || {
                                this.run_locally(&key.forget());
                                remote.set_idle(&disconnected, "Reconnect");
                            }
                        ),
                    ),
                    Ok(Ok(ending)) if this.retry(&alias, pane, ending) => {}
                    _ => remote.set_idle(&disconnected, "Reconnect"),
                }
            }
        ));
    }

    /// Puts a pane whose connection ended in line for another try, when the
    /// ending and `ssh-reconnect` both say so. False leaves the bar to the
    /// caller.
    ///
    /// A host that cannot be reached is tried again only as part of bringing
    /// back a drop. A first attempt that finds no route is an answer, and
    /// anything else a try ends on, a refused key or a logout, ends the series
    /// for every pane in it.
    fn retry(&self, alias: &str, pane: Id, ending: tuni_core::ssh::Ending) -> bool {
        use tuni_core::ssh::Ending;
        if !self.settings().ssh_reconnect {
            return false;
        }
        let going = self.imp().reconnects.borrow().contains_key(alias);
        match ending {
            Ending::Dropped => {}
            Ending::Unreachable if going => {}
            _ => {
                if going {
                    self.give_up(alias);
                }
                return false;
            }
        }
        let delay = {
            let mut reconnects = self.imp().reconnects.borrow_mut();
            let entry = reconnects.entry(alias.to_owned()).or_default();
            if !entry.panes.contains(&pane) {
                entry.panes.push(pane);
            }
            if entry.timer.is_some() {
                // Another pane on the same connection got here first and the
                // try it scheduled covers this one too.
                None
            } else {
                let Some(delay) = tuni_core::ssh::retry_delay(entry.attempt) else {
                    drop(reconnects);
                    self.give_up(alias);
                    return true;
                };
                entry.timer = Some(self.redial_after(alias, delay));
                Some(delay)
            }
        };
        if let Some(delay) = delay {
            self.reconnect_bar(
                alias,
                &format!(
                    "Lost the connection to {alias}, trying again in {} s",
                    delay.as_secs()
                ),
            );
        } else if let Some(remote) = self.imp().remotes.borrow().get(&pane) {
            remote.set_idle(&format!("Lost the connection to {alias}"), "Reconnect");
        }
        true
    }

    fn redial_after(&self, alias: &str, delay: Duration) -> glib::SourceId {
        let alias = alias.to_owned();
        glib::timeout_add_local_once(
            delay,
            glib::clone!(
                #[weak(rename_to = this)]
                self,
                move || this.redial(&alias)
            ),
        )
    }

    /// The scheduled try: the first pane still waiting dials as if Connect had
    /// been pressed, prompt and all, and the others wait for its connection.
    fn redial(&self, alias: &str) {
        let imp = self.imp();
        // Switched off while a try was scheduled.
        if !self.settings().ssh_reconnect {
            if let Some(entry) = imp.reconnects.borrow_mut().get_mut(alias) {
                entry.timer = None;
            }
            self.give_up(alias);
            return;
        }
        let leader = {
            let mut reconnects = imp.reconnects.borrow_mut();
            let Some(entry) = reconnects.get_mut(alias) else {
                return;
            };
            entry.timer = None;
            if !gio::NetworkMonitor::default().is_network_available() {
                entry.timer = Some(self.redial_after(alias, OFFLINE_POLL));
                drop(reconnects);
                self.reconnect_bar(
                    alias,
                    &format!("Waiting for the network to reconnect to {alias}"),
                );
                return;
            }
            entry.attempt += 1;
            let terminals = imp.terminals.borrow();
            entry.panes.retain(|pane| terminals.contains_key(pane));
            if entry.panes.is_empty() {
                None
            } else {
                Some(entry.panes.remove(0))
            }
        };
        let Some(leader) = leader else {
            imp.reconnects.borrow_mut().remove(alias);
            return;
        };
        let terminal = imp.terminals.borrow().get(&leader).cloned();
        if let Some(terminal) = terminal {
            let content = Content::Ssh {
                alias: alias.to_owned(),
            };
            self.start_session(&terminal, leader, &content, None, true);
        }
        self.reconnect_bar(alias, &format!("Reconnecting to {alias}"));
        self.follow(alias.to_owned());
    }

    /// Waits for the leader's connection, then attaches the panes waiting on
    /// it, and closes the series either way.
    ///
    /// The control socket is what says the leader is through, the same signal
    /// `type_on_connect` watches and for the same reason. A host without one
    /// cannot share, so its panes each dial for themselves straight away, and
    /// the series ends once the leader has lasted the wait without dropping.
    /// A leader still at a prompt by then leaves the others with Reconnect,
    /// which attaches them once somebody has answered it.
    ///
    /// Stamped with the attempt it follows, because a leader that drops again
    /// starts another try, and another `follow`, while this one is still
    /// waiting. The old one would otherwise read the new try's empty timer at
    /// the end of its wait and give the series up in the middle of a login.
    fn follow(&self, alias: String) {
        let Some(attempt) = self
            .imp()
            .reconnects
            .borrow()
            .get(&alias)
            .map(|entry| entry.attempt)
        else {
            return;
        };
        let current = move |this: &Self, alias: &str| {
            this.imp()
                .reconnects
                .borrow()
                .get(alias)
                .is_some_and(|entry| entry.attempt == attempt)
        };
        let settings = self.settings();
        glib::spawn_future_local(glib::clone!(
            #[weak(rename_to = this)]
            self,
            async move {
                let persist = settings.ssh_control_persist;
                let shared = settings.ssh_share_connections;
                let looked = alias.clone();
                let socket = gio::spawn_blocking(move || {
                    let control = tuni_core::ssh::Control::new(persist, shared);
                    let destination = tuni_core::ssh::host(&looked).target();
                    control
                        .socket(&destination)
                        .map(|(path, _)| (destination, path))
                })
                .await
                .ok()
                .flatten();
                if !current(&this, &alias) {
                    return;
                }
                if socket.is_none() {
                    this.attach_waiting(&alias, true);
                }
                for _ in 0..CONNECT_TRIES {
                    glib::timeout_future(CONNECT_INTERVAL).await;
                    if !current(&this, &alias) {
                        return;
                    }
                    let Some((destination, path)) = socket.clone() else {
                        continue;
                    };
                    if !path.exists() {
                        continue;
                    }
                    let live = gio::spawn_blocking(move || {
                        tuni_core::ssh::Control::new(persist, shared).is_live(&destination)
                    })
                    .await
                    .unwrap_or(false);
                    if live && current(&this, &alias) {
                        this.attach_waiting(&alias, false);
                        this.imp().reconnects.borrow_mut().remove(&alias);
                        return;
                    }
                }
                // A leader that dropped again has scheduled the next try, which
                // carries the series on; one that did not is connected or
                // waiting on somebody, and either way the series is done.
                let done = this
                    .imp()
                    .reconnects
                    .borrow()
                    .get(&alias)
                    .is_some_and(|entry| entry.attempt == attempt && entry.timer.is_none());
                if done {
                    this.give_up(&alias);
                }
            }
        ));
    }

    /// Starts every pane waiting on `alias`. Not `requested` when there is a
    /// connection to attach to, so a master gone again by now leaves the pane
    /// offering Connect rather than starting a login.
    fn attach_waiting(&self, alias: &str, requested: bool) {
        let panes = self
            .imp()
            .reconnects
            .borrow_mut()
            .get_mut(alias)
            .map(|entry| std::mem::take(&mut entry.panes))
            .unwrap_or_default();
        let content = Content::Ssh {
            alias: alias.to_owned(),
        };
        for pane in panes {
            let terminal = self.imp().terminals.borrow().get(&pane).cloned();
            if let Some(terminal) = terminal {
                self.start_session(&terminal, pane, &content, None, requested);
            }
        }
    }

    /// Ends a series of tries, leaving each pane still waiting with Reconnect.
    fn give_up(&self, alias: &str) {
        let entry = self.imp().reconnects.borrow_mut().remove(alias);
        let Some(entry) = entry else {
            return;
        };
        if let Some(timer) = entry.timer {
            timer.remove();
        }
        let remotes = self.imp().remotes.borrow();
        for pane in entry.panes {
            if let Some(remote) = remotes.get(&pane) {
                remote.set_idle(&format!("Disconnected from {alias}"), "Reconnect");
            }
        }
    }

    /// Takes a pane out of any series it is waiting in, because it is being
    /// started some other way or is going away. The last pane out of a series
    /// whose next try is still scheduled takes the try with it.
    fn leave_reconnect(&self, pane: Id) {
        self.imp().reconnects.borrow_mut().retain(|_, entry| {
            entry.panes.retain(|waiting| *waiting != pane);
            if entry.panes.is_empty()
                && let Some(timer) = entry.timer.take()
            {
                timer.remove();
                return false;
            }
            true
        });
    }

    fn reconnect_bar(&self, alias: &str, message: &str) {
        let reconnects = self.imp().reconnects.borrow();
        let Some(entry) = reconnects.get(alias) else {
            return;
        };
        let remotes = self.imp().remotes.borrow();
        for pane in &entry.panes {
            if let Some(remote) = remotes.get(pane) {
                remote.set_idle(message, "Reconnect");
            }
        }
    }

    /// A pane took the keyboard: move the ring, and rename the tab, which is
    /// named by whichever pane is being worked in.
    fn pane_focused(&self, project: Id, tab: Id, pane: Id) {
        let imp = self.imp();
        let changed = {
            let mut workspace = imp.workspace.borrow_mut();
            let Some(layout) = workspace
                .project_mut(project)
                .and_then(|project| project.tab_mut(tab))
                .map(Tab::layout_mut)
            else {
                return;
            };
            if layout.focused() == pane {
                return;
            }
            layout.focus(pane);
            layout.focused() == pane
        };
        if !changed {
            return;
        }
        if let Some(grid) = imp.grids.borrow().get(&tab) {
            grid.set_focused(pane);
        }
        self.refresh();
        // The panel follows whichever pane is being worked in, so moving
        // between two shells in different repositories moves the tree.
        self.sync_files();
        // Whatever this pane was asking for attention about is now being
        // looked at, so the banner has done its job.
        if let Some(app) = self.application() {
            notify::withdraw(app.upcast_ref(), pane);
        }
    }

    /// Hands a pane's notification to the desktop.
    fn notify_desktop(&self, pane: Id, title: &str, body: &str) {
        let Some(app) = self.application() else {
            return;
        };
        notify::post(app.upcast_ref(), pane, title, body);
    }

    /// Puts the focused terminal's viewport on the prompt above or below the one
    /// it shows now, and says so when there is none to land on.
    ///
    /// A shell that does not mark its prompts is the common case rather than the
    /// error case - bash, zsh and fish all need a line of configuration for it -
    /// so the toast names the reason instead of reporting a failure.
    fn jump_to_prompt(&self, up: bool) {
        let Some(terminal) = self.active_terminal() else {
            return;
        };
        if !terminal.scroll_to_prompt(up) {
            self.toast("No prompt marked that way. The shell has to send OSC 133.");
        }
    }

    /// Raises a short-lived confirmation over the window's content: three
    /// seconds, the same toast Ghostty shows for the same copy.
    pub(crate) fn toast(&self, message: &str) {
        if let Some(overlay) = self.imp().toasts.borrow().as_ref() {
            let toast = adw::Toast::new(message);
            toast.set_timeout(3);
            overlay.add_toast(toast);
        }
    }

    /// Draws what the agents in this window are doing: a spinner on the tab and
    /// on the project's row while one thinks, an exclamation in both places
    /// once one has finished into a tab nobody is looking at.
    ///
    /// Two depths of the same fact, so that the answer to "where is it" takes no
    /// clicking: the sidebar says which project, the tab strip says which tab.
    /// Both come from the same two maps, so they cannot disagree about what is
    /// running, and neither invents an animation the agent is not already
    /// running — the glyph it spins in its own title is taken off the tab as
    /// this spinner goes on.
    fn refresh_agents(&self) {
        let imp = self.imp();
        // Turned off, a running turn is simply not drawn: the maps stay filled
        // so that the turn still ends into a mark, and so that turning the
        // spinner back on shows what is running now rather than what was
        // running when it was switched.
        let spinner = imp.settings.borrow().agents.spinner;
        let (busy_projects, busy_tabs) = split_ids(&imp.working.borrow());
        let (done_projects, done_tabs) = split_ids(&imp.finished.borrow());

        for (tab, page) in imp.pages.borrow().iter() {
            let busy = spinner && busy_tabs.contains(tab);
            if page.is_loading() != busy {
                page.set_loading(busy);
            }
            // The loading spinner takes the icon's place, so the two states
            // cannot show at once and the finished mark waits its turn.
            let done = !busy && done_tabs.contains(tab);
            page.set_icon(done.then(|| gio::ThemedIcon::new(DONE_ICON)).as_ref());
            // Set, never cleared: the bell raises the same mark, and clearing
            // it here would take down a ring nobody has seen yet. Selecting the
            // tab is what clears both.
            if done {
                page.set_needs_attention(true);
            }
        }

        let icons = imp.icons.borrow();
        let emoji = imp.emoji.borrow();
        let workspace = imp.workspace.borrow();
        for (project, widget) in imp.spinners.borrow().iter() {
            let busy = spinner && busy_projects.contains(project);
            // An AdwSpinner animates whenever it is on screen and stops when it
            // is not, so showing it is the whole of starting it.
            widget.set_visible(busy);
            // What the row would draw with nothing happening in it: the project's
            // own icon if it picked one, the folder otherwise. An emoji is text
            // and goes to the label, a name goes to the image, and the finished
            // mark overrides both because it is the one that has to be seen.
            let chosen = workspace
                .project(*project)
                .and_then(|project| project.icon.clone())
                .filter(|_| !done_projects.contains(project));
            let is_emoji = chosen
                .as_deref()
                .is_some_and(tuni_core::workspace::is_emoji);
            if let Some(label) = emoji.get(project) {
                label.set_visible(!busy && is_emoji);
                label.set_label(if is_emoji {
                    chosen.as_deref().unwrap_or_default()
                } else {
                    ""
                });
            }
            if let Some(icon) = icons.get(project) {
                icon.set_visible(!busy && !is_emoji);
                icon.set_icon_name(Some(match chosen.as_deref() {
                    _ if done_projects.contains(project) => DONE_ICON,
                    Some(name) if !is_emoji => name,
                    _ => "folder-symbolic",
                }));
            }
        }
    }

    /// Forgets one pane's widgets and hangs up its shell.
    ///
    /// Every close path goes through here rather than repeating the three
    /// registry removals, because a registry emptied on only some of them keeps
    /// the widget alive for the life of the window — and a mapped diff polls
    /// its file, so a forgotten one keeps shelling out to git every two
    /// seconds for a pane nobody can see.
    fn forget_pane(&self, pane: Id) {
        let imp = self.imp();
        imp.diffs.borrow_mut().remove(&pane);
        // Bound first so the registry borrow ends before shutdown() runs:
        // an if-let scrutinee's temporary lives to the end of the block, and
        // everything Session's drop does would otherwise run under it.
        let terminal = imp.terminals.borrow_mut().remove(&pane);
        if let Some(terminal) = terminal {
            terminal.shutdown();
            crate::debug::watch(&terminal, "TuniTerminal", pane.raw());
        }
        imp.editors.borrow_mut().remove(&pane);
        imp.remotes.borrow_mut().remove(&pane);
        imp.due.borrow_mut().remove(&pane);
        self.leave_reconnect(pane);
        imp.hosts.borrow_mut().remove(&pane);
        imp.browsers.borrow_mut().remove(&pane);
        // A pane closed mid-turn never sends the notify that would have said it
        // stopped, so both marks are cleared here instead.
        let forgotten = imp.working.borrow_mut().remove(&pane).is_some()
            | imp.finished.borrow_mut().remove(&pane).is_some();
        if forgotten {
            self.refresh_agents();
        }
    }

    /// Closes one pane, and the tab with it when it was the last one.
    fn close_pane(&self, project: Id, tab: Id, pane: Id) {
        let imp = self.imp();
        self.forget_pane(pane);
        // The last pane leaves the layout before the strip closes the tab, so
        // the tab that goes is empty and this is what asks about a worktree.
        let (alive, closed) = {
            let mut workspace = imp.workspace.borrow_mut();
            let Some(layout) = workspace
                .project_mut(project)
                .and_then(|project| project.tab_mut(tab))
                .map(Tab::layout_mut)
            else {
                return;
            };
            let closed = layout.panes().find(|each| each.id() == pane).cloned();
            (layout.remove(pane), closed)
        };

        if !alive {
            let page = imp.pages.borrow().get(&tab).cloned();
            // Bound before the call: close_page synchronously runs the whole
            // close-page → page-detached chain, which empties registries, and
            // the if-let would otherwise hold the views borrow across all of
            // it.
            let view = imp.views.borrow().get(&project).cloned();
            if let (Some(view), Some(page)) = (view, page) {
                view.close_page(&page);
            }
            self.offer_worktree_removal(closed.as_ref());
            return;
        }
        self.rebuild_grid(project, tab);
        self.refresh();
        self.focus_pane();
    }

    fn close_focused_pane(&self) {
        let Some((project, tab)) = self.selected_tab() else {
            return;
        };
        let Some(pane) = self.focused_pane() else {
            return;
        };
        let editor = self.imp().editors.borrow().get(&pane).cloned();
        match editor.filter(TuniEditor::is_dirty) {
            Some(editor) => self.ask_before_discarding(&[editor], move |window, go_ahead| {
                if go_ahead {
                    window.close_pane(project, tab, pane);
                }
            }),
            None => self.close_pane(project, tab, pane),
        }
    }

    // --- unsaved work ------------------------------------------------------

    /// Every file open in the window with edits that are not on disk.
    fn dirty_editors(&self) -> Vec<TuniEditor> {
        self.imp()
            .editors
            .borrow()
            .values()
            .filter(|editor| editor.is_dirty())
            .cloned()
            .collect()
    }

    /// The files with unsaved edits inside one tab.
    fn dirty_editors_in(&self, tab: Id) -> Vec<TuniEditor> {
        let imp = self.imp();
        let workspace = imp.workspace.borrow();
        let Some(entry) = workspace
            .projects()
            .iter()
            .find_map(|project| project.tab(tab))
        else {
            return Vec::new();
        };
        let editors = imp.editors.borrow();
        entry
            .layout()
            .panes()
            .filter_map(|pane| editors.get(&pane.id()))
            .filter(|editor| editor.is_dirty())
            .cloned()
            .collect()
    }

    /// Asks before anything with unsaved work in it goes away, and does what
    /// the answer says. Save writes the files and carries on; Discard carries
    /// on without writing; Cancel does neither.
    /// Asks, then hands the answer on: `true` to go ahead without the edits,
    /// `false` to leave everything as it was. Both are answered, always — what
    /// asked may be holding something open until it hears back.
    fn ask_before_discarding<F>(&self, dirty: &[TuniEditor], answer: F)
    where
        F: Fn(&Self, bool) + 'static,
    {
        let dialog = adw::AlertDialog::new(Some("Save Changes?"), Some(&unsaved_message(dirty)));
        dialog.add_response("cancel", "Cancel");
        dialog.add_response("discard", "Discard");
        dialog.add_response("save", "Save");
        dialog.set_response_appearance("discard", adw::ResponseAppearance::Destructive);
        dialog.set_response_appearance("save", adw::ResponseAppearance::Suggested);
        dialog.set_default_response(Some("save"));
        dialog.set_close_response("cancel");

        let dirty = dirty.to_vec();
        dialog.connect_response(
            None,
            glib::clone!(
                #[weak(rename_to = this)]
                self,
                move |_, response| {
                    let go_ahead = match response {
                        "save" => {
                            for editor in &dirty {
                                editor.save();
                            }
                            // A file that could not be written says so in its
                            // own banner and stays open; going ahead here would
                            // throw away exactly what the question was about.
                            !dirty.iter().any(TuniEditor::is_dirty)
                        }
                        "discard" => true,
                        _ => false,
                    };
                    answer(&this, go_ahead);
                }
            ),
        );
        dialog.present(Some(self));
    }

    /// The window is closing with unsaved work in it. `true` when the close
    /// should stop and wait for the answer.
    fn ask_about_unsaved(&self) -> bool {
        let dirty = self.dirty_editors();
        if dirty.is_empty() {
            return false;
        }
        self.ask_before_discarding(&dirty, |window, go_ahead| {
            if go_ahead {
                window.imp().closing.set(true);
                window.close();
            }
        });
        true
    }

    /// Answers the strip's question about closing a tab: straight through
    /// unless a file in it has edits nothing has written.
    fn confirm_tab_close(&self, view: &adw::TabView, page: &adw::TabPage) -> glib::Propagation {
        let Some(tab) = self.tab_of(&page.child()) else {
            return glib::Propagation::Proceed;
        };
        let dirty = self.dirty_editors_in(tab);
        if dirty.is_empty() {
            return glib::Propagation::Proceed;
        }

        let view = view.clone();
        let page = page.clone();
        // The strip is holding the page open until it is told; every path out
        // of the question has to tell it, including the one that changes
        // nothing — a tab never answered for stays half-closed and refuses to
        // close again.
        self.ask_before_discarding(&dirty, move |_, go_ahead| {
            view.close_page_finish(&page, go_ahead);
        });
        glib::Propagation::Stop
    }

    /// The strip has removed a tab: drop it from the model and hang up every
    /// shell that was in it.
    ///
    /// Unless the page is only passing through. `AdwTabView` detaches a page
    /// the instant a drag picks it up, seconds before anything decides where it
    /// is going, and that detach is this same signal, so a tab torn down here
    /// would be a tab whose shells died the moment somebody took hold of it.
    /// `is-transferring-page` is what tells a drag from a close, and a tab in
    /// flight is parked in [`IN_FLIGHT`] until the attach at the other end says
    /// which project it landed in.
    fn tab_detached(&self, view: &adw::TabView, project: Id, position: i32) {
        let imp = self.imp();
        let removed = {
            let mut workspace = imp.workspace.borrow_mut();
            let Some(entry) = workspace.project_mut(project) else {
                // The project itself is going away; its shells were hung up
                // with it.
                return;
            };
            let Some(id) = entry
                .tabs()
                .get(position.max(0) as usize)
                .map(tuni_core::workspace::Tab::id)
            else {
                return;
            };
            entry.remove_tab(id)
        };
        let Some(tab) = removed else {
            return;
        };

        // Dragged rather than closed: the shells go on running, and the tab
        // waits for the strip that takes the page.
        if view.is_transferring_page() {
            IN_FLIGHT.set(Some((self.clone(), project, tab)));
            self.refresh();
            return;
        }

        self.remember_closed(project, &tab);
        for pane in tab.layout().panes() {
            self.forget_pane(pane.id());
        }
        imp.grids.borrow_mut().remove(&tab.id());
        imp.pages.borrow_mut().remove(&tab.id());
        // The recency list only ever inserted; a session's worth of closed
        // tabs would otherwise pile up as ids the switcher filters out on
        // every walk.
        imp.recent.borrow_mut().retain(|id| *id != tab.id());
        self.refresh();
        self.offer_worktree_removal(tab.layout().panes());
    }

    /// A tab closed in a worktree [`Self::ask_worktree`] made asks whether the
    /// worktree goes with it, as a kero session does; unasked while a tab in
    /// any window is still working in it.
    fn offer_worktree_removal<'a>(&self, panes: impl IntoIterator<Item = &'a Pane>) {
        let Some(worktree) = panes
            .into_iter()
            .filter_map(|pane| pane.directory.as_deref())
            .find_map(|directory| tuni_core::git::worktree_of(Path::new(directory)))
            .map(Path::to_path_buf)
        else {
            return;
        };
        let in_use = self
            .application()
            .into_iter()
            .flat_map(|app| app.windows())
            .filter_map(|window| window.downcast::<TuniWindow>().ok())
            .any(|window| {
                let workspace = window.imp().workspace.borrow();
                workspace
                    .projects()
                    .iter()
                    .flat_map(tuni_core::workspace::Project::tabs)
                    .flat_map(|tab| tab.layout().panes())
                    .filter_map(|pane| pane.directory.as_deref())
                    .any(|directory| Path::new(directory).starts_with(&worktree))
            });
        if in_use {
            return;
        }
        let name = worktree
            .file_name()
            .map(|name| name.to_string_lossy().into_owned())
            .unwrap_or_default();
        let dialog = adw::AlertDialog::new(
            Some(&format!("Remove the Worktree “{name}”?")),
            Some(
                "Its folder goes, and its branch with it once the checkout has every \
                 commit of it. A worktree with changes in it stays.",
            ),
        );
        dialog.add_response("keep", "Keep");
        dialog.add_response("remove", "Remove");
        // Suggested rather than destructive: git refuses whatever would lose
        // work.
        dialog.set_response_appearance("remove", adw::ResponseAppearance::Suggested);
        dialog.set_default_response(Some("remove"));
        dialog.set_close_response("keep");
        dialog.connect_response(
            Some("remove"),
            glib::clone!(
                #[weak(rename_to = this)]
                self,
                move |_, _| {
                    let worktree = worktree.clone();
                    glib::spawn_future_local(async move {
                        let removed =
                            gio::spawn_blocking(move || tuni_core::git::remove_worktree(&worktree))
                                .await;
                        if let Ok(Err(message)) = removed {
                            this.toast(&message);
                        }
                    });
                }
            ),
        );
        dialog.present(Some(self));
    }

    /// A page has arrived in a strip. A tab in flight is the only kind this
    /// answers for: every other attach is a tab this window has just built,
    /// which is already in the model.
    fn tab_attached(&self, view: &adw::TabView, project: Id, page: &adw::TabPage, position: i32) {
        let Some((source, from, tab)) = IN_FLIGHT.take() else {
            return;
        };
        // A drag called off puts the page back where it was taken from, through
        // the same pair of signals a move goes through. Nothing happened, so
        // nothing is said about it.
        let moved = source != *self || from != project;
        source.hand_over(self, project, tab, position.max(0) as usize);
        if moved && !MOVING_PROJECT.get() {
            self.announce_move(project);
        }

        // Not moved here: `adw_tab_view_attach_page` is in the middle of this
        // signal and tells its own page list where the page went once the
        // handlers are done, so a reorder now is one the list model never hears
        // about. An idle later is still before anything is drawn or clicked.
        // The reorder itself carries the model with it, through the same
        // `page-reordered` a tab dragged along the strip goes through.
        if DROPPED_OUTSIDE.replace(false) {
            glib::idle_add_local_once(glib::clone!(
                #[weak]
                view,
                #[weak]
                page,
                move || {
                    view.reorder_last(&page);
                }
            ));
        }
    }

    /// Swells the row a dragged tab is being held over, and lifts the icons of
    /// the rows either side of it, the way the dock magnifies what a pointer is
    /// nearest. `None` puts the sidebar back.
    ///
    /// Only the row under the pointer changes height, and it grows downward
    /// from a top edge that does not move, because the rows above it are
    /// untouched. A neighbour that grew taller would slide that row down out
    /// from under the pointer, and the leave and enter that followed would move
    /// the magnification to the next row and back again for as long as the
    /// pointer stayed still.
    fn magnify_rows(&self, target: Option<i32>) {
        let Some(list) = self.imp().sidebar.borrow().clone() else {
            return;
        };
        let mut index = 0;
        while let Some(row) = list.row_at_index(index) {
            row.remove_css_class("tuni-row-magnify");
            row.remove_css_class("tuni-row-near");
            match target.map(|target| (index - target).abs()) {
                Some(0) => row.add_css_class("tuni-row-magnify"),
                Some(1) => row.add_css_class("tuni-row-near"),
                _ => {}
            }
            index += 1;
        }
    }

    /// Says where a tab just went, in the two places a person is looking.
    ///
    /// The row it landed in lights up and fades, which answers "which project
    /// took it" without a word, and is the only answer a drag needs because the
    /// row is the thing the pointer was over. The toast is for the same move
    /// made from the tab menu, where the sidebar can be shut and the tab simply
    /// vanishes from the strip.
    fn announce_move(&self, project: Id) {
        let name = self
            .imp()
            .workspace
            .borrow()
            .project(project)
            .map(|entry| entry.name().to_owned());
        let Some(name) = name else {
            return;
        };
        self.toast(&format!("Tab moved to {name}"));

        let Some(row) = self.row_for(project) else {
            return;
        };
        row.add_css_class("tuni-row-landed");
        // Taken off again so the next arrival can play it: a class already on
        // the widget restarts nothing. Weak, so a window closed in the meantime
        // is not held open by its own applause.
        glib::timeout_add_local_once(
            Duration::from_millis(700),
            glib::clone!(
                #[weak]
                row,
                move || row.remove_css_class("tuni-row-landed")
            ),
        );
    }

    /// The sidebar row drawn for a project, if its group is not folded away.
    fn row_for(&self, project: Id) -> Option<gtk::ListBoxRow> {
        self.imp().rows.borrow().get(&project).cloned()
    }

    /// Where a tab let go of outside every strip should land: the project whose
    /// sidebar row took the drop, else a window of its own.
    fn view_for_dropped_tab(&self) -> Option<adw::TabView> {
        let dropped = DROPPED_ON
            .take()
            .and_then(|(window, project)| window.imp().views.borrow().get(&project).cloned());
        let view = match dropped {
            Some(view) => Some(view),
            None => self.window_for_torn_out_tab(),
        };
        // The attach that follows put it at the head of a strip that may
        // already have tabs in it. Only when there is one: an answer of nothing
        // sends the page back where it came from, at the index it left.
        DROPPED_OUTSIDE.set(view.is_some());
        view
    }

    /// The section of the tab menu that lists the other projects, made once and
    /// kept: the strip builds its popover from the model the first time it is
    /// asked for and hands out the same one afterwards, so the list has to be
    /// written into a section that is already in it.
    fn move_section(&self) -> gio::Menu {
        self.imp()
            .tab_move
            .borrow_mut()
            .get_or_insert_with(gio::Menu::new)
            .clone()
    }

    /// Writes the other projects into that section, as the menu opens.
    ///
    /// A window with one project in it leaves the section empty, and an empty
    /// section draws nothing, so there is no menu item saying a tab has nowhere
    /// to go.
    fn fill_move_section(&self, project: Id) {
        let section = self.move_section();
        section.remove_all();
        for entry in self.imp().workspace.borrow().projects() {
            if entry.id() == project {
                continue;
            }
            section.append_item(&item(
                entry.name(),
                "win.tab-move-to-project",
                &entry.id().raw().to_variant(),
            ));
        }
    }

    /// Moves the tab the menu was opened on into another project, at the end of
    /// its strip.
    ///
    /// The move itself is the strip's, the same call a drag makes: transferring
    /// the page carries the widgets, and so the shells, without closing a PTY
    /// or replaying a scrollback. The model follows through the detach and the
    /// attach that a transfer is made of.
    fn move_tab_to_project(&self, project: Id) {
        // The menu's tab, and the tab in front when the action was reached some
        // other way - the strip clears its page as the popover closes, and the
        // action is worth having from a keyboard too.
        let menu_page = self.imp().menu_page.borrow().clone();
        let Some((view, page)) = self
            .selected_view()
            .zip(menu_page)
            .or_else(|| self.selected_page())
        else {
            return;
        };
        let Some(other) = self.imp().views.borrow().get(&project).cloned() else {
            return;
        };
        if view == other {
            return;
        }
        view.transfer_page(&page, &other, other.n_pages());
    }

    /// A window for a tab that has just been dragged out of a strip, and the
    /// empty project in it that will hold the tab.
    ///
    /// Empty on purpose: [`Self::open_window`] opens a project with a shell in
    /// it, which is what asking for a new window means, while this one is about
    /// to be given a tab and a second shell nobody asked for would be in it.
    fn window_for_torn_out_tab(&self) -> Option<adw::TabView> {
        let app = self.application().and_downcast::<adw::Application>()?;
        let window = Self::new(&app, self.imp().settings.borrow().clone());
        let project = window.imp().workspace.borrow_mut().open_project();
        window.attach_project(project);
        window.rebuild_sidebar();
        window.show_selected_project();
        let view = window.imp().views.borrow().get(&project).cloned()?;
        window.present();
        Some(view)
    }

    /// Makes a window of a tab let go of over the desktop on Wayland, which
    /// `AdwTabBox` does only on X11.
    ///
    /// libadwaita makes the window when a drag is cancelled for `NoTarget`. A
    /// Wayland compositor has no such reason to give: KWin tells the source the
    /// drop was performed and then cancels it, and GTK 4.22 passes that cancel
    /// on as `Error`, so the tab slid back into its strip. `Error` is also what
    /// an Escape arrives as, and the `drop-performed` before it is what tells
    /// the two apart: KWin sends it for a button let go of over a surface that
    /// refused the drop, or over none, and not for an Escape.
    ///
    /// The drag is libadwaita's own and nothing hands it out, but a drop over
    /// a window carries it, and every tab drag starts over the strip of one.
    /// By the time the cancel reaches the hook libadwaita has put the page back
    /// where it was, and it is moved on from there.
    fn watch_tab_drags(&self) {
        let motion = gtk::DropControllerMotion::new();
        motion.connect_enter(|motion, _, _| {
            let Some(drag) = motion.drop().and_then(|drop| drop.drag()) else {
                return;
            };
            if !drag
                .content()
                .formats()
                .contains_type(adw::TabPage::static_type())
                || HOOKED.with(|hooked| hooked.upgrade().as_ref() == Some(&drag))
            {
                return;
            }
            HOOKED.with(|hooked| hooked.set(Some(&drag)));
            let dropped = std::rc::Rc::new(Cell::new(false));
            drag.connect_drop_performed(glib::clone!(
                #[strong]
                dropped,
                move |_| dropped.set(true)
            ));
            drag.connect_cancel(move |drag, reason| {
                if reason != gdk::DragCancelReason::Error || !dropped.get() {
                    return;
                }
                let page = drag
                    .content()
                    .value(adw::TabPage::static_type())
                    .ok()
                    .and_then(|value| value.get::<adw::TabPage>().ok());
                // Out of the drag's own signal, the way the strip's attach is
                // left to finish before anything reorders it.
                if let Some(page) = page {
                    glib::idle_add_local_once(move || Self::tear_out_tab(&page));
                }
            });
        });
        self.add_controller(motion);
    }

    /// Moves a tab into a window of its own, by the same transfer a drop on the
    /// desktop makes on X11: the widgets, and so the shells, go across live.
    fn tear_out_tab(page: &adw::TabPage) {
        let Some(view) = page
            .child()
            .ancestor(adw::TabView::static_type())
            .and_downcast::<adw::TabView>()
        else {
            return;
        };
        let Some(other) = view
            .root()
            .and_downcast::<Self>()
            .and_then(|window| window.window_for_torn_out_tab())
        else {
            return;
        };
        view.transfer_page(page, &other, 0);
    }

    /// Moves projects into a window of their own, shells and all.
    ///
    /// The tab strip has this for a single tab and gets it from `AdwTabView`,
    /// which knows when a page was dropped on nothing. A `GtkListBox` row knows
    /// no such thing, so the sidebar reads a drag that ended with no target as
    /// the same request, and the row's menu asks for it by name, since a drag
    /// onto the desktop is a gesture a tiling compositor can swallow before it
    /// ever reaches this window. The menu of a selection asks for several.
    ///
    /// The last project in a window may go too, and what stays behind is a
    /// window with a New Project button in it, which is exactly what closing
    /// that project by its own button already leaves.
    fn tear_out_projects(&self, ids: &[Id]) {
        let Some(app) = self.application().and_downcast::<adw::Application>() else {
            return;
        };
        let window = Self::new(&app, self.imp().settings.borrow().clone());
        window.present();
        for id in ids {
            self.move_project_to(*id, &window, None);
        }
    }

    /// Moves a project into another window, set down where `onto` sits in that
    /// window's sidebar, and in its group, or loose at the foot.
    ///
    /// The move itself is the strip's: every page is transferred to a strip in
    /// the other window, which carries the widgets, and so the shells, across
    /// without closing anything. The name, icon and directory go with them.
    fn move_project_to(&self, id: Id, window: &Self, onto: Option<Id>) {
        let imp = self.imp();
        let Some(view) = imp.views.borrow().get(&id).cloned() else {
            return;
        };
        let Some((name, icon, directory, follows, selected)) =
            imp.workspace.borrow().project(id).map(|project| {
                (
                    project.custom_name.clone(),
                    project.icon.clone(),
                    project.custom_directory.clone(),
                    project.inherit_directory,
                    project.selected_id(),
                )
            })
        else {
            return;
        };

        let target = window.imp().workspace.borrow_mut().open_project();
        window.attach_project(target);
        {
            let mut workspace = window.imp().workspace.borrow_mut();
            if let Some(project) = workspace.project_mut(target) {
                project.custom_name = name;
                project.icon = icon;
                project.custom_directory = directory;
                project.inherit_directory = follows;
            }
            workspace.drop_project(target, onto);
        }
        let Some(other) = window.imp().views.borrow().get(&target).cloned() else {
            return;
        };

        // Backwards, because each page goes to the head of the other strip:
        // walking from the end is what leaves them in the order they were in
        // here. Every transfer detaches and attaches, so the same pair of
        // handlers that carries one dragged tab carries these, minus the word
        // about it.
        MOVING_PROJECT.set(true);
        for position in (0..view.n_pages()).rev() {
            let page = view.nth_page(position);
            view.transfer_page(&page, &other, 0);
        }
        MOVING_PROJECT.set(false);
        self.close_project(id);

        // The tab that was in front stays in front. Every page landed selected
        // as it arrived, so without this the window opens on whichever one was
        // transferred last.
        let page = selected.and_then(|tab| window.imp().pages.borrow().get(&tab).cloned());
        if let Some(page) = page {
            other.set_selected_page(&page);
        }
        window.rebuild_sidebar();
        window.show_selected_project();
    }

    /// Gives a tab to another window: the model's tab, and every map entry this
    /// window keeps for the panes in it.
    ///
    /// The page and the widgets under it have already moved - `AdwTabView`
    /// moved them, which is what makes this a move rather than a restore, since
    /// no PTY is closed and no scrollback is replayed. What is left is the
    /// bookkeeping, and the handlers on those widgets, which find their window
    /// through [`Self::owner`] rather than remembering the one they were wired
    /// in.
    ///
    /// `window` is this window when a tab is moved between two projects of the
    /// same one, and then every map here is the map there: the moves are no-ops
    /// and only the workspace really changes hands.
    fn hand_over(&self, window: &Self, project: Id, tab: Tab, position: usize) {
        let imp = self.imp();
        let other = window.imp();
        for pane in tab.layout().panes() {
            let id = pane.id();
            move_entry(&imp.terminals, &other.terminals, id);
            move_entry(&imp.editors, &other.editors, id);
            move_entry(&imp.diffs, &other.diffs, id);
            move_entry(&imp.remotes, &other.remotes, id);
            move_entry(&imp.hosts, &other.hosts, id);
            move_entry(&imp.browsers, &other.browsers, id);
            // An agent still thinking, or one that finished into a tab nobody
            // was watching, is now thinking or finished in the other window.
            for (from, to) in [
                (&imp.working, &other.working),
                (&imp.finished, &other.finished),
            ] {
                // Taken out before it is put back, rather than in the `if let`,
                // because the two maps are one map when the move stays in this
                // window and the borrow would still be held.
                let entry = from.borrow_mut().remove(&id);
                if let Some((_, tab)) = entry {
                    to.borrow_mut().insert(id, (project, tab));
                }
            }
        }
        move_entry(&imp.grids, &other.grids, tab.id());
        move_entry(&imp.pages, &other.pages, tab.id());
        imp.recent.borrow_mut().retain(|id| *id != tab.id());

        let id = tab.id();
        if let Some(entry) = other.workspace.borrow_mut().project_mut(project) {
            entry.insert_tab(position, tab);
            entry.select(Some(id));
        }
        window.refresh_agents();
        window.refresh();
        self.refresh_agents();
        self.refresh();
    }

    /// The window holding `tab` now, and the project in it that holds it.
    ///
    /// Almost always this window, and the first branch is the one that runs. A
    /// tab dragged into a window of its own leaves every handler on its widgets
    /// wired to the window they were built in, so they ask this rather than
    /// assume, and the answer is the window the tab is in at the moment the
    /// handler runs.
    fn owner(&self, tab: Id) -> Option<(Self, Id)> {
        if let Some(project) = self.project_of(tab) {
            return Some((self.clone(), project));
        }
        self.application()?
            .windows()
            .into_iter()
            .filter_map(|window| window.downcast::<Self>().ok())
            .find_map(|window| window.project_of(tab).map(|project| (window, project)))
    }

    // --- remote control ----------------------------------------------------

    /// This window as `dev.unisic.Tuni.Remote`'s `State` describes it.
    pub(crate) fn remote_state(&self) -> tuni_core::control::WindowState {
        let imp = self.imp();
        let working = imp.working.borrow();
        let finished = imp.finished.borrow();
        tuni_core::control::describe(self.id(), &imp.workspace.borrow(), |pane| {
            tuni_core::control::Live {
                working: working.contains_key(&pane),
                finished: finished.contains_key(&pane),
            }
        })
    }

    /// The terminal showing `pane`, when it is this window's and a terminal.
    pub(crate) fn terminal(&self, pane: Id) -> Option<TuniTerminal> {
        self.imp().terminals.borrow().get(&pane).cloned()
    }

    pub(crate) fn holds_project(&self, project: Id) -> bool {
        self.imp().workspace.borrow().index_of(project).is_some()
    }

    pub(crate) fn holds_pane(&self, pane: Id) -> bool {
        self.imp()
            .workspace
            .borrow()
            .projects()
            .iter()
            .flat_map(Project::tabs)
            .any(|tab| tab.layout().pane(pane).is_some())
    }

    /// Closes `tab` as its close button does, so a file with unsaved edits
    /// still asks first. Whether the tab was this window's.
    pub(crate) fn close_tab(&self, tab: Id) -> bool {
        let Some(project) = self.project_of(tab) else {
            return false;
        };
        let imp = self.imp();
        let view = imp.views.borrow().get(&project).cloned();
        let page = imp.pages.borrow().get(&tab).cloned();
        if let (Some(view), Some(page)) = (view, page) {
            view.close_page(&page);
        }
        true
    }

    /// Which of this window's projects holds `tab`.
    fn project_of(&self, tab: Id) -> Option<Id> {
        self.imp()
            .workspace
            .borrow()
            .projects()
            .iter()
            .find(|project| project.tab(tab).is_some())
            .map(tuni_core::workspace::Project::id)
    }

    /// Writes down a tab on its way out, so it can be opened again.
    ///
    /// Read here rather than at the reopen, because by then the shells have been
    /// hung up and their scrollback is gone with them. The cost is one pass over
    /// the tab's terminals, up to `HISTORY_LINE_LIMIT` lines each, held until
    /// [`CLOSED_TABS`] newer closes push it out.
    ///
    /// The scrollback is kept whether or not the session setting asks for one on
    /// disk: that setting is about what a *file* should hold after the window is
    /// gone, and this never reaches a file.
    fn remember_closed(&self, project: Id, tab: &Tab) {
        let imp = self.imp();
        let terminals = imp.terminals.borrow();
        let editors = imp.editors.borrow();
        let history = RefCell::new(History::default());
        let snapshot = tuni_core::session::TabSnapshot::of(tab, |pane| PaneState {
            history: terminals
                .get(&pane)
                .and_then(|terminal| terminal.history(HISTORY_LINE_LIMIT))
                .map(|text| {
                    // Unique within one closed tab, which is all it has to be:
                    // the map goes out of scope with the tab that filled it.
                    let key = format!("pane-{}", pane.raw());
                    history.borrow_mut().insert(key.clone(), text);
                    key
                }),
            cursor: editors.get(&pane).and_then(TuniEditor::cursor),
        });

        let mut closed = imp.closed.borrow_mut();
        closed.push_back(ClosedTab {
            project,
            snapshot,
            history: history.into_inner(),
        });
        while closed.len() > CLOSED_TABS {
            closed.pop_front();
        }
    }

    /// Opens the last tab this window closed, in the project it was closed from,
    /// with its panes in the same shape and their output replayed.
    ///
    /// A tab whose project has since been closed has nowhere to go back to, and
    /// says so rather than opening somewhere it never was.
    fn reopen_tab(&self) {
        let imp = self.imp();
        let Some(closed) = imp.closed.borrow_mut().pop_back() else {
            self.toast("No closed tab to reopen.");
            return;
        };
        if imp.workspace.borrow().project(closed.project).is_none() {
            self.toast("That tab's project is closed.");
            return;
        }
        let Some((tab, histories, cursors)) = closed.snapshot.restore() else {
            return;
        };

        for (pane, key) in &histories {
            if let Some(text) = closed.history.get(key) {
                imp.pending_history
                    .borrow_mut()
                    .insert(*pane, text.to_owned());
            }
        }
        imp.pending_cursors.borrow_mut().extend(cursors);
        self.add_tab(closed.project, tab);
    }

    // --- panes -------------------------------------------------------------

    /// Runs something over the selected tab's layout that changes only which
    /// pane is focused or how big the tiles are — no rebuild needed, since the
    /// tiles are laid out from the weights the widgets already hold.
    fn navigate(&self, change: impl FnOnce(&mut Layout)) {
        let Some((project, tab)) = self.selected_tab() else {
            return;
        };
        let (zoomed, focused) = {
            let imp = self.imp();
            let mut workspace = imp.workspace.borrow_mut();
            let Some(layout) = workspace
                .project_mut(project)
                .and_then(|project| project.tab_mut(tab))
                .map(Tab::layout_mut)
            else {
                return;
            };
            let was_zoomed = layout.is_zoomed();
            change(layout);
            (was_zoomed != layout.is_zoomed(), layout.focused())
        };
        // Navigation lets go of zoom, and that does change what is on screen.
        if zoomed {
            self.rebuild_grid(project, tab);
        } else if let Some(grid) = self.imp().grids.borrow().get(&tab) {
            grid.set_focused(focused);
        }
        self.refresh();
        self.focus_pane();
    }

    fn focus_toward(&self, edge: Edge) {
        self.navigate(|layout| layout.focus_toward(edge));
    }

    /// Runs something that changes the tiles' sizes but not the layout's shape.
    fn reshape(&self, change: impl FnOnce(&mut Layout)) {
        let Some((project, tab)) = self.selected_tab() else {
            return;
        };
        {
            let imp = self.imp();
            let mut workspace = imp.workspace.borrow_mut();
            let Some(layout) = workspace
                .project_mut(project)
                .and_then(|project| project.tab_mut(tab))
                .map(Tab::layout_mut)
            else {
                return;
            };
            change(layout);
        }
        // Weights live in the widgets as well as in the model, so a size change
        // is the one thing that has to be drawn again rather than nudged.
        self.rebuild_grid(project, tab);
        self.focus_pane();
    }

    fn resize(&self, edge: Edge) {
        self.reshape(|layout| layout.resize(edge));
    }

    fn toggle_zoom(&self) {
        let Some((project, tab)) = self.selected_tab() else {
            return;
        };
        {
            let imp = self.imp();
            let mut workspace = imp.workspace.borrow_mut();
            let Some(layout) = workspace
                .project_mut(project)
                .and_then(|project| project.tab_mut(tab))
                .map(Tab::layout_mut)
            else {
                return;
            };
            layout.toggle_zoom();
        }
        self.rebuild_grid(project, tab);
        self.focus_pane();
    }

    /// The strip has changed which tab is on screen.
    fn tab_selected(&self, project: Id, view: &adw::TabView) {
        let imp = self.imp();
        let page = view.selected_page();
        if let Some(page) = &page {
            page.set_needs_attention(false);
        }
        let selected = page
            .as_ref()
            .and_then(|page| self.tab_of(&page.child()))
            .filter(|_| view.n_pages() > 0);

        if let Some(entry) = imp.workspace.borrow_mut().project_mut(project) {
            entry.select(selected);
        }
        if let Some(tab) = selected {
            self.mark_recent(tab);
            // Looking at the tab is what reads the answer, so the mark goes
            // with the same click that clears the bell above.
            let mut finished = imp.finished.borrow_mut();
            let before = finished.len();
            finished.retain(|_, &mut (_, marked)| marked != tab);
            let cleared = finished.len() != before;
            drop(finished);
            if cleared {
                self.refresh_agents();
            }
        }
        self.refresh();
        self.sync_files();
        self.sync_banner();
        self.focus_pane();
    }

    fn shift_tab(&self, offset: i32) {
        let Some(view) = self.selected_view() else {
            return;
        };
        let count = view.n_pages();
        if count == 0 {
            return;
        }
        let current = view
            .selected_page()
            .map_or(0, |page| view.page_position(&page));
        // Wrapping, because a strip is a ring: stopping at the last tab makes
        // the shortcut feel broken rather than safe.
        let next = (current + offset).rem_euclid(count);
        view.set_selected_page(&view.nth_page(next));
    }

    /// Alt+1 through Alt+9, with the ninth meaning the last tab however many
    /// there are — the convention every tabbed terminal follows.
    fn select_tab_at(&self, number: i32) {
        let Some(view) = self.selected_view() else {
            return;
        };
        let count = view.n_pages();
        if count == 0 {
            return;
        }
        let index = if number >= 9 {
            count - 1
        } else {
            (number - 1).clamp(0, count - 1)
        };
        view.set_selected_page(&view.nth_page(index));
    }

    fn set_tab_name(&self, page: &adw::TabPage, name: Option<String>) {
        let Some(tab) = self.tab_of(&page.child()) else {
            return;
        };
        let Some(project) = self.imp().workspace.borrow().selected_id() else {
            return;
        };
        let title = {
            let mut workspace = self.imp().workspace.borrow_mut();
            let Some(entry) = workspace
                .project_mut(project)
                .and_then(|project| project.tab_mut(tab))
            else {
                return;
            };
            entry.custom_name = name;
            entry.name().to_owned()
        };
        page.set_title(&title);
        self.refresh();
    }

    // --- lookups -----------------------------------------------------------

    fn selected_view(&self) -> Option<adw::TabView> {
        let id = self.imp().workspace.borrow().selected_id()?;
        self.imp().views.borrow().get(&id).cloned()
    }

    fn selected_page(&self) -> Option<(adw::TabView, adw::TabPage)> {
        let view = self.selected_view()?;
        let page = view.selected_page()?;
        Some((view, page))
    }

    /// The tab a page's child belongs to. Tab ids are unique across projects,
    /// so the whole map is the right thing to search.
    fn tab_of(&self, child: &gtk::Widget) -> Option<Id> {
        self.imp()
            .grids
            .borrow()
            .iter()
            .find(|(_, grid)| grid.upcast_ref::<gtk::Widget>() == child)
            .map(|(id, _)| *id)
    }

    /// The project and tab on screen.
    fn selected_tab(&self) -> Option<(Id, Id)> {
        let workspace = self.imp().workspace.borrow();
        let project = workspace.selected_project()?;
        Some((project.id(), project.selected_id()?))
    }

    /// The pane holding the keyboard in the tab on screen.
    fn focused_pane(&self) -> Option<Id> {
        let workspace = self.imp().workspace.borrow();
        Some(
            workspace
                .selected_project()?
                .selected_tab()?
                .layout()
                .focused(),
        )
    }

    /// The terminal on screen, for the smoke captures and for focus.
    #[must_use]
    pub fn active_terminal(&self) -> Option<TuniTerminal> {
        let pane = self.focused_pane()?;
        self.imp().terminals.borrow().get(&pane).cloned()
    }

    /// Builds the panel's pages the first time it opens, and hooks the window
    /// to the two of them that ask it for something.
    fn build_panel(&self) {
        let Some(panel) = self.imp().panel_view.borrow().clone() else {
            return;
        };
        if !panel.ensure_built() {
            return;
        }
        if let Some(files) = panel.files() {
            files.connect_message(glib::clone!(
                #[weak(rename_to = this)]
                self,
                move |message| this.files_message(&message)
            ));
        }
        if let Some(git) = panel.git() {
            git.connect_open(glib::clone!(
                #[weak(rename_to = this)]
                self,
                move |path, staged| this.open_diff(&path, staged)
            ));
        }
    }

    /// Opens the panel on a page, or closes it if that page is already the one
    /// showing.
    fn show_panel(&self, page: &str) {
        let imp = self.imp();
        let showing = imp
            .panel
            .borrow()
            .as_ref()
            .is_some_and(adw::OverlaySplitView::shows_sidebar);
        let already = imp
            .panel_view
            .borrow()
            .as_ref()
            .is_some_and(|panel| panel.page() == page);

        if showing && already {
            if let Some(panel) = imp.panel.borrow().as_ref() {
                panel.set_show_sidebar(false);
            }
            self.focus_pane();
            return;
        }

        if let Some(panel) = imp.panel_view.borrow().as_ref() {
            panel.set_page(page);
        }
        if let Some(panel) = imp.panel.borrow().as_ref() {
            panel.set_show_sidebar(true);
        }
        self.sync_files();
    }

    /// What a Find command acts on: the pane with the keyboard decides, and a
    /// diff pane decides on nothing.
    fn find_target(&self) -> Option<Search> {
        if let Some(editor) = self.active_editor() {
            return Some(Search::Editor(editor));
        }
        let terminal = self.active_terminal()?;
        Some(Search::Terminal(self.find_bar(), terminal))
    }

    /// Walks to the next match in the focused pane, or the previous one.
    ///
    /// Over a terminal whose bar is down this opens it first, on the term it
    /// was last searching for — asking for the next match is asking to carry on
    /// with a search, and the bar is where that search lives.
    fn find_step(&self, forward: bool) {
        match self.find_target() {
            Some(Search::Terminal(find, terminal)) => {
                if find.targets(&terminal) {
                    find.step_match(forward);
                } else {
                    find.open(&terminal);
                }
            }
            Some(Search::Editor(editor)) => editor.step_match(forward),
            None => {}
        }
    }

    /// Hands the keyboard to whatever the focused pane holds.
    fn focus_pane(&self) {
        if let Some(pane) = self.focused_pane() {
            self.give_keyboard(pane);
        }
    }

    fn give_keyboard(&self, pane: Id) {
        let imp = self.imp();
        if let Some(editor) = imp.editors.borrow().get(&pane) {
            editor.focus_text();
            return;
        }
        if let Some(terminal) = imp.terminals.borrow().get(&pane) {
            terminal.grab_focus();
        }
    }

    /// The editor in the focused pane, if that is what the pane holds.
    /// Quits without asking about files with unsaved edits. A scripted close
    /// has already made that decision, and there is nobody there to answer the
    /// question.
    pub(crate) fn force_close(&self) {
        self.imp().closing.set(true);
        self.close();
    }

    /// The diff in the focused pane, when the focused pane is one.
    pub(crate) fn active_diff(&self) -> Option<TuniDiff> {
        let pane = self.focused_pane()?;
        self.imp().diffs.borrow().get(&pane).cloned()
    }

    // --- the tab switcher ----------------------------------------------------

    /// The keys the switcher lives on, watched before anything else sees them.
    ///
    /// Not an accelerator, because an accelerator cannot see a modifier being
    /// let go, and letting go of `Ctrl` is the whole gesture: the switcher stays
    /// up across as many `Tab` presses as are held for, and commits on release.
    fn install_switcher(&self) {
        let keys = gtk::EventControllerKey::new();
        // The capture phase, so the pane with the keyboard never sees a `Tab`
        // meant for the switcher.
        keys.set_propagation_phase(gtk::PropagationPhase::Capture);
        keys.connect_key_pressed(glib::clone!(
            #[weak(rename_to = this)]
            self,
            #[upgrade_or]
            glib::Propagation::Proceed,
            move |_, key, _, state| this.switcher_key(key, state)
        ));
        keys.connect_key_released(glib::clone!(
            #[weak(rename_to = this)]
            self,
            move |_, key, _, _| {
                if matches!(key, gdk::Key::Control_L | gdk::Key::Control_R) {
                    this.switcher_commit();
                }
            }
        ));
        self.add_controller(keys);
    }

    fn switcher_key(&self, key: gdk::Key, state: gdk::ModifierType) -> glib::Propagation {
        // Every key in the window comes through here, and only one that opens
        // the switcher makes one.
        let open = self
            .imp()
            .switcher
            .borrow()
            .clone()
            .filter(TuniSwitcher::is_open);
        // Escape is only the switcher's while it is up; the rest of the time it
        // belongs to whatever is in the pane.
        if let Some(switcher) = &open
            && key == gdk::Key::Escape
        {
            switcher.close();
            return glib::Propagation::Stop;
        }
        if !matches!(
            key,
            gdk::Key::Tab | gdk::Key::ISO_Left_Tab | gdk::Key::KP_Tab
        ) {
            return glib::Propagation::Proceed;
        }
        // `Ctrl+Alt+Tab` is the desktop's own, and `Ctrl+Shift+Tab` steps back.
        if !state.contains(gdk::ModifierType::CONTROL_MASK)
            || state.contains(gdk::ModifierType::ALT_MASK)
        {
            return glib::Propagation::Proceed;
        }
        let forward = !state.contains(gdk::ModifierType::SHIFT_MASK);

        if let Some(switcher) = open {
            switcher.step(forward);
            return glib::Propagation::Stop;
        }
        let cards = self.switcher_cards();
        if cards.len() < 2 {
            return glib::Propagation::Proceed;
        }
        let made = self.imp().switcher.borrow().clone();
        let switcher = made.unwrap_or_else(|| {
            let switcher = TuniSwitcher::new();
            if let Some(overlay) = self.overlay() {
                overlay.add_overlay(&switcher);
            }
            self.imp().switcher.replace(Some(switcher.clone()));
            switcher
        });
        // Opening lands on the tab before this one, which is what one press and
        // release is for: the way back to where the work just was.
        let start = if forward { 1 } else { cards.len() - 1 };
        switcher.open(&cards, start);
        glib::Propagation::Stop
    }

    /// Selects whatever the highlight is on and puts the switcher away.
    fn switcher_commit(&self) {
        let Some(switcher) = self.imp().switcher.borrow().clone() else {
            return;
        };
        if !switcher.is_open() {
            return;
        }
        let chosen = switcher.highlighted();
        switcher.close();
        if let Some(tab) = chosen
            && let (Some(view), Some(page)) = (
                self.selected_view(),
                self.imp().pages.borrow().get(&tab).cloned(),
            )
        {
            view.set_selected_page(&page);
        }
    }

    /// The tabs of the project in front, most recently worked in first, with a
    /// picture of what is in each.
    fn switcher_cards(&self) -> Vec<Card> {
        let imp = self.imp();
        let ordered = {
            let workspace = imp.workspace.borrow();
            let Some(project) = workspace.selected_project() else {
                return Vec::new();
            };
            let recent = imp.recent.borrow();
            let mut ordered: Vec<Id> = recent
                .iter()
                .copied()
                .filter(|id| project.tabs().iter().any(|tab| tab.id() == *id))
                .collect();
            // A tab nobody has been in yet is not in the recency list at all, so
            // the strip order fills in behind it.
            let rest: Vec<Id> = project
                .tabs()
                .iter()
                .map(Tab::id)
                .filter(|id| !ordered.contains(id))
                .collect();
            ordered.extend(rest);
            ordered
        };

        ordered
            .into_iter()
            .filter_map(|id| self.switcher_card(id))
            .collect()
    }

    fn switcher_card(&self, tab: Id) -> Option<Card> {
        let imp = self.imp();
        let (title, pane, content) = {
            let workspace = imp.workspace.borrow();
            let entry = workspace
                .projects()
                .iter()
                .find_map(|project| project.tabs().iter().find(|entry| entry.id() == tab))?;
            let pane = entry.layout().focused_pane()?;
            (entry.name().to_owned(), pane.id(), pane.content.clone())
        };

        let (icon, preview) = match &content {
            Content::Terminal => (
                "utilities-terminal-symbolic",
                imp.terminals
                    .borrow()
                    .get(&pane)
                    // A card is a picture of a screen, so it holds a screen's
                    // worth of lines and no more.
                    .map(|terminal| terminal.preview(28))
                    .unwrap_or_default(),
            ),
            Content::Ssh { alias } => (
                "network-server-symbolic",
                imp.terminals
                    .borrow()
                    .get(&pane)
                    .map(|terminal| terminal.preview(28))
                    .unwrap_or_else(|| alias.clone()),
            ),
            Content::Hosts => ("network-server-symbolic", "Connect".to_owned()),
            Content::Sftp { alias } => ("folder-remote-symbolic", format!("{alias} files")),
            Content::File(path) => ("text-x-generic-symbolic", shorten(&path.to_string_lossy())),
            Content::Diff { path, staged } => (
                "media-record-symbolic",
                format!(
                    "{}{}",
                    shorten(&path.to_string_lossy()),
                    if *staged { " (staged)" } else { "" }
                ),
            ),
        };

        Some(Card {
            tab,
            title,
            icon,
            preview,
        })
    }

    /// A `Ctrl+Tab` on the harness's behalf, down the same path a real one
    /// takes: the gesture the switcher lives on is a held modifier, and nothing
    /// scripted can hold a key.
    pub(crate) fn switcher_press(&self, forward: bool) {
        let mut state = gdk::ModifierType::CONTROL_MASK;
        if !forward {
            state |= gdk::ModifierType::SHIFT_MASK;
        }
        let _ = self.switcher_key(gdk::Key::Tab, state);
    }

    /// Releases the modifier on the harness's behalf.
    pub(crate) fn switcher_finish(&self) {
        self.switcher_commit();
    }

    /// The tab the highlight is on, by name, for the harness to check.
    #[must_use]
    pub(crate) fn switcher_highlight(&self) -> String {
        let chosen = self
            .imp()
            .switcher
            .borrow()
            .as_ref()
            .and_then(TuniSwitcher::highlighted);
        let workspace = self.imp().workspace.borrow();
        workspace
            .projects()
            .iter()
            .flat_map(|project| project.tabs())
            .find(|tab| Some(tab.id()) == chosen)
            .map(|tab| tab.name().to_owned())
            .unwrap_or_default()
    }

    /// Remembers that a tab has just been worked in, which is the order the
    /// switcher walks.
    fn mark_recent(&self, tab: Id) {
        let mut recent = self.imp().recent.borrow_mut();
        recent.retain(|id| *id != tab);
        recent.insert(0, tab);
    }

    // --- the command palette -----------------------------------------------

    /// Brings a pane on screen wherever it is: its project, then its tab within
    /// that project, then the pane within that tab.
    pub(crate) fn reveal_pane(&self, pane: Id) {
        let imp = self.imp();
        let found = {
            let workspace = imp.workspace.borrow();
            workspace.projects().iter().find_map(|project| {
                project.tabs().iter().find_map(|tab| {
                    tab.layout()
                        .panes()
                        .any(|candidate| candidate.id() == pane)
                        .then_some((project.id(), tab.id()))
                })
            })
        };
        let Some((project, tab)) = found else {
            return;
        };

        if imp.workspace.borrow().selected_id() != Some(project) {
            // Taken as its own statement: an `if let` holds its scrutinee's
            // temporaries for the whole body, so borrowing here and asking for
            // the mutable borrow inside would panic on the one path that
            // reaches it — revealing a pane that lives in another project.
            let index = imp.workspace.borrow().index_of(project);
            if let Some(index) = index {
                imp.workspace.borrow_mut().select_index(index);
            }
            self.show_selected_project();
        }
        let page = imp.pages.borrow().get(&tab).cloned();
        if let (Some(view), Some(page)) = (self.selected_view(), page) {
            view.set_selected_page(&page);
        }
        self.focus_pane_at(tab, pane);
    }

    fn show_palette(&self) {
        crate::palette::present(
            self,
            self.palette_entries(),
            "Search commands and terminals",
        );
    }

    /// Connects to each host in a tab of its own and types the snippet into
    /// every one once it is in. Its blanks are asked for once, here, and the
    /// same answers go to every host.
    ///
    /// The typing waits on the same signal a host's own on-connect snippet
    /// does, and replaces that snippet for these panes: two snippets typed
    /// back to back would run as one line whenever the first has no newline.
    fn run_snippet_on(&self, aliases: Vec<String>, name: &str) {
        let Some(snippet) = tuni_core::snippets::Snippets::load().get(name).cloned() else {
            return;
        };
        crate::snippets::ask(
            self,
            &snippet,
            glib::clone!(
                #[weak(rename_to = this)]
                self,
                move |text| {
                    for alias in &aliases {
                        let pane = Pane::ssh(alias.clone());
                        this.imp().due.borrow_mut().insert(pane.id(), text.clone());
                        this.open_pane(pane);
                    }
                }
            ),
        );
    }

    /// The palette with the snippets in it and nothing else, for somebody who
    /// knows it is a snippet they want. With none written yet it is the list
    /// they are written in instead, rather than a palette with no rows.
    fn pick_snippet(&self) {
        let entries = snippet_entries();
        if entries.is_empty() {
            crate::snippets::present(self);
        } else {
            crate::palette::present(self, entries, "Search snippets");
        }
    }

    /// What the palette lists: the window's own actions, every host ssh knows
    /// about, the snippets, the projects around this one, and every terminal in
    /// the workspace.
    fn palette_entries(&self) -> Vec<palette::Entry> {
        use palette::Entry;

        let mut entries: Vec<Entry> = COMMANDS
            .iter()
            .map(|(title, icon, shortcut, action)| {
                let mut entry = Entry::command(title, icon, *shortcut, action);
                if let Some((_, words)) = KEYWORDS.iter().find(|(name, _)| name == action) {
                    entry.words = words;
                }
                entry
            })
            .collect();
        for (title, page, icon, words) in SETTINGS_PAGES {
            let mut entry = Entry::command(title, icon, None, "win.settings-page")
                .with_target(page.to_variant());
            entry.words = words;
            entries.push(entry);
        }

        // Reading the configuration is files and no subprocess, and the
        // palette opens on a keystroke rather than on a timer, so this stays
        // on this thread.
        for host in tuni_core::ssh::Hosts::load().all() {
            entries.push(palette::Entry {
                // Widened so that typing the address finds the alias, and so
                // that "ssh" alone lists everything connectable.
                search: format!("{} {}", host.alias, host.address()),
                words: "ssh connect",
                title: host.alias.clone(),
                subtitle: Some(host.address()),
                icon: "network-server-symbolic",
                shortcut: None,
                action: "win.connect",
                target: Some(host.alias.to_variant()),
                terminal: false,
            });
            entries.push(palette::Entry {
                search: format!("{} {}", host.alias, host.address()),
                words: "sftp files browse",
                title: format!("Browse Files on {}", host.alias),
                subtitle: Some(host.address()),
                icon: "folder-remote-symbolic",
                shortcut: None,
                action: "win.browse-files",
                target: Some(host.alias.to_variant()),
                terminal: false,
            });
        }

        entries.extend(snippet_entries());

        // What the checkout under the shell on screen declares, read again on
        // every opening, so a script added a moment ago is there. A handful of
        // small files in the directories up to the repository, on this thread
        // for the reason the hosts are.
        let directory = self
            .selected_tab()
            .and_then(|(project, _)| self.directory_for_new_shell(project));
        for task in directory
            .as_deref()
            .map(tuni_core::tasks::discover)
            .unwrap_or_default()
        {
            let Some(path) = task.directory.to_str() else {
                continue;
            };
            // A task from further up says from where, by the directory's name:
            // a monorepo's package and its top can both have a `build`.
            let subtitle = match task.directory.file_name() {
                Some(name) if Some(&task.directory) != directory.as_ref() => {
                    format!("{} in {}", task.command, name.to_string_lossy())
                }
                _ => task.command.clone(),
            };
            entries.push(palette::Entry {
                search: format!("{} {}", task.name, task.command),
                words: "task run",
                title: task.name,
                subtitle: Some(subtitle),
                icon: "media-playback-start-symbolic",
                shortcut: None,
                action: "win.run-task",
                target: Some((path, task.command.as_str()).to_variant()),
                terminal: false,
            });
        }

        // The checkout on screen, opened somewhere else: the folder, and every
        // editor the Info page offers, on the root its other pages anchor to.
        let root = self
            .imp()
            .workspace
            .borrow()
            .selected_project()
            .zip(directory.as_deref())
            .map(|(project, cwd)| project.panel_root(cwd).0);
        if let Some(root) = root.as_deref().and_then(Path::to_str) {
            let place = shorten(root);
            entries.push(palette::Entry {
                search: format!("Open in Files {place}"),
                words: "folder file manager",
                title: "Open in Files".to_owned(),
                subtitle: Some(place.clone()),
                icon: "folder-open-symbolic",
                shortcut: None,
                action: "win.open-folder",
                target: Some(root.to_variant()),
                terminal: false,
            });
            for editor in tuni_core::editors::installed() {
                entries.push(palette::Entry {
                    search: format!("Open in {} {place}", editor.name),
                    words: "editor",
                    title: format!("Open in {}", editor.name),
                    subtitle: Some(place.clone()),
                    icon: "text-editor-symbolic",
                    shortcut: None,
                    action: "win.open-in-editor",
                    target: Some((editor.command, root).to_variant()),
                    terminal: false,
                });
            }

            // Claude Code files a conversation under the directory it was
            // started in, which is the checkout's top far more often than the
            // shell's own directory. At most two 64 KiB reads for each of ten
            // records, on this thread for the reason the hosts are.
            let now = std::time::SystemTime::now();
            for conversation in tuni_core::conversations::recent(Path::new(root), 5) {
                entries.push(palette::Entry {
                    search: conversation.title.clone(),
                    words: "resume conversation claude agent history",
                    subtitle: Some(format!(
                        "Claude Code, {}",
                        tuni_core::conversations::ago(conversation.modified, now)
                    )),
                    title: conversation.title,
                    icon: "document-open-recent-symbolic",
                    shortcut: None,
                    action: "win.resume-conversation",
                    target: Some((root, conversation.id.as_str()).to_variant()),
                    terminal: false,
                });
            }
        }

        // Whatever a shell in the window is serving, so a dev server is a query
        // away from a browser without opening the Info page on its pane.
        let shells: Vec<u32> = self
            .imp()
            .terminals
            .borrow()
            .values()
            .filter_map(TuniTerminal::shell_pid)
            .collect();
        for port in tuni_core::info::served(&shells) {
            entries.push(palette::Entry {
                search: format!("Open localhost:{} {}", port.port, port.process),
                words: "browser port",
                title: format!("Open localhost:{}", port.port),
                subtitle: Some(port.process.clone()),
                icon: "web-browser-symbolic",
                shortcut: None,
                action: "win.open-url",
                target: Some(port.url().to_variant()),
                terminal: false,
            });
        }

        let workspace = self.imp().workspace.borrow();
        let selected = workspace.selected_id();
        for (index, project) in workspace.projects().iter().enumerate() {
            if Some(project.id()) == selected {
                entries.push(
                    Entry::command(
                        &format!("Close Project: {}", project.name()),
                        "window-close-symbolic",
                        None,
                        "win.close-project",
                    )
                    .with_target(project.id().raw().to_variant()),
                );
                continue;
            }
            entries.push(
                Entry::command(
                    &format!("Switch to Project: {}", project.name()),
                    "folder-symbolic",
                    None,
                    "win.select-project",
                )
                // The action counts projects from one, the way the keys that
                // select them do.
                .with_target((index as i32 + 1).to_variant()),
            );
        }

        for project in workspace.projects() {
            for tab in project.tabs() {
                for pane in tab.layout().panes() {
                    // Only shells: a file pane is reached through the tree
                    // beside it, and it is the terminals that scatter across
                    // projects until nobody can find them.
                    if !matches!(pane.content, Content::Terminal | Content::Ssh { .. }) {
                        continue;
                    }
                    let title = pane
                        .title
                        .clone()
                        .filter(|title| !title.is_empty())
                        .unwrap_or_else(|| tab.name().to_owned());
                    let directory = pane.directory.as_deref().map(shorten);
                    entries.push(palette::Entry {
                        search: format!(
                            "{title} {} {}",
                            project.name(),
                            directory.as_deref().unwrap_or_default()
                        ),
                        title,
                        subtitle: directory,
                        icon: if is_remote(&pane.content) {
                            "network-server-symbolic"
                        } else {
                            "utilities-terminal-symbolic"
                        },
                        shortcut: None,
                        action: "win.reveal-pane",
                        target: Some(pane.id().raw().to_variant()),
                        terminal: true,
                        words: "",
                    });
                }
            }
        }
        entries
    }

    /// The find bar, made the first time a search asks for it.
    ///
    /// Not with the window: the bar and the tab switcher are about a third of
    /// a MiB of a window's PSS, measured, for two widgets a session may never
    /// show.
    #[must_use]
    pub(crate) fn find_bar(&self) -> TuniFind {
        if let Some(find) = self.imp().find.borrow().clone() {
            return find;
        }
        let find = TuniFind::new();
        // Under the switcher if that came first, which is how the two were
        // stacked when both were built with the window. `add_overlay` is this
        // same call with no sibling.
        let switcher = self.imp().switcher.borrow().clone();
        if let Some(overlay) = self.overlay() {
            find.insert_before(&overlay, switcher.as_ref());
        }
        self.imp().find.replace(Some(find.clone()));
        find
    }

    /// What floats over the panes: the find bar and the tab switcher.
    fn overlay(&self) -> Option<gtk::Overlay> {
        self.imp()
            .content
            .borrow()
            .as_ref()?
            .parent()
            .and_downcast()
    }

    pub(crate) fn active_editor(&self) -> Option<TuniEditor> {
        let pane = self.focused_pane()?;
        self.imp().editors.borrow().get(&pane).cloned()
    }

    pub(crate) fn active_hosts(&self) -> Option<TuniHosts> {
        let pane = self.focused_pane()?;
        self.imp().hosts.borrow().get(&pane).cloned()
    }

    /// The remote list of the file browser holding the keyboard, or else the
    /// panel's Remote page, which a capture drives the way it drives the
    /// editor: by its own action group.
    pub(crate) fn active_sftp(&self) -> Option<crate::sftp::TuniSftp> {
        let browser = self
            .focused_pane()
            .and_then(|pane| self.imp().browsers.borrow().get(&pane).cloned());
        match browser {
            Some(browser) => Some(browser.sftp().clone()),
            None => self.imp().panel_view.borrow().as_ref()?.sftp(),
        }
    }

    // --- rendering the model -----------------------------------------------

    /// Puts the page shown in place of the tabs into the content stack, the
    /// first time there are none. Not built with the window, because a window
    /// opens with a tab: the page is half a MiB of PSS that would sit behind
    /// the terminals until the last one closes, if it ever does. `refresh`
    /// fills in its words.
    ///
    /// Asked for from an idle rather than from `refresh` itself, since a new
    /// project is refreshed once before its first tab exists, and that empty
    /// moment is never drawn. The idle runs above the redraw priority, so a
    /// window that really has nothing to show gets the page before the frame
    /// that shows it.
    fn empty_state(&self) {
        let imp = self.imp();
        if imp.status.borrow().is_some() {
            return;
        }
        let Some(content) = imp.content.borrow().clone() else {
            return;
        };
        let status_button = gtk::Button::builder()
            .label("New Terminal")
            .action_name("win.new-tab")
            .halign(gtk::Align::Center)
            .build();
        status_button.add_css_class("pill");
        status_button.add_css_class("suggested-action");
        // The other thing a window is opened for. Without it the empty page
        // knows one way out, and the way to a host is a shortcut to have read
        // about or a menu to have opened.
        let status_connect = gtk::Button::builder()
            .label("New Connection")
            .tooltip_text("New Connection (Ctrl+Shift+O)")
            .action_name("win.new-connection")
            .build();
        status_connect.add_css_class("pill");
        status_button.set_halign(gtk::Align::Fill);
        let status_buttons = gtk::Box::new(gtk::Orientation::Vertical, 12);
        status_buttons.set_halign(gtk::Align::Center);
        status_buttons.append(&status_button);
        status_buttons.append(&status_connect);
        let status = adw::StatusPage::builder()
            .icon_name("utilities-terminal-symbolic")
            .title("No Tabs Open")
            .child(&status_buttons)
            .build();
        content.add_named(&status, Some("empty"));
        imp.status.replace(Some(status));
        imp.status_button.replace(Some(status_button));
    }

    /// Titles, names, and which of the two empty states is showing. Cheap
    /// enough to call on every change.
    fn refresh(&self) {
        let imp = self.imp();
        let (name, subtitle, tabs, projects) = {
            let workspace = imp.workspace.borrow();
            let project = workspace.selected_project();
            (
                project.map(|project| project.name().to_owned()),
                project
                    .and_then(|project| project.selected_tab())
                    .and_then(|tab| tab.directory().map(shorten)),
                project.is_some_and(|project| !project.is_empty()),
                !workspace.is_empty(),
            )
        };

        if let Some(title) = imp.title.borrow().as_ref() {
            let mut text = name.as_deref().unwrap_or("Tuni").to_owned();
            if tuni_core::launch::development() {
                text.push_str(" (dev)");
            }
            title.set_title(&text);
            title.set_subtitle(&subtitle.unwrap_or_default());
        }
        if let Some(content) = imp.content.borrow().as_ref() {
            if tabs {
                content.set_visible_child_name("tabs");
            } else if imp.status.borrow().is_some() {
                content.set_visible_child_name("empty");
            } else {
                glib::idle_add_local_full(
                    glib::Priority::HIGH_IDLE,
                    glib::clone!(
                        #[weak(rename_to = this)]
                        self,
                        #[upgrade_or]
                        glib::ControlFlow::Break,
                        move || {
                            let empty = this
                                .imp()
                                .workspace
                                .borrow()
                                .selected_project()
                                .is_none_or(|project| project.is_empty());
                            if empty {
                                this.empty_state();
                                this.refresh();
                            }
                            glib::ControlFlow::Break
                        }
                    ),
                );
            }
        }
        if let (Some(status), Some(button)) = (
            imp.status.borrow().as_ref(),
            imp.status_button.borrow().as_ref(),
        ) {
            if projects {
                status.set_title("No Tabs Open");
                status.set_description(Some("Every tab in this project is closed."));
                button.set_label("New Terminal");
                button.set_action_name(Some("win.new-tab"));
            } else {
                status.set_title("No Projects");
                status.set_description(Some("A project is a directory and its terminals."));
                button.set_label("New Project");
                button.set_action_name(Some("win.new-project"));
            }
        }

        // A find bar pointing at a terminal that is no longer the one being
        // worked in is searching something nobody is looking at. Everything that
        // moves the focus — another pane, another tab, another project — comes
        // through here.
        let find = imp.find.borrow().clone();
        if let Some(find) = find {
            find.close_unless(self.active_terminal().as_ref());
        }

        self.refresh_names();
        self.refresh_discord();
        self.refresh_attention();
    }

    /// Counts the tabs whose mark is up into the sidebar's foot. A walk over
    /// this window's pages, which is tens of them.
    fn refresh_attention(&self) {
        let imp = self.imp();
        let count = imp
            .pages
            .borrow()
            .values()
            .filter(|page| page.needs_attention())
            .count();
        let Some((revealer, label)) = imp.attention.borrow().clone() else {
            return;
        };
        // Left as it was while sliding away, so the words do not change under
        // a button on its way out.
        if count > 0 {
            label.set_label(&if count == 1 {
                "1 tab needs you".to_owned()
            } else {
                format!("{count} tabs need you")
            });
        }
        revealer.set_reveal_child(count > 0);
    }

    /// Goes to the next tab that wants a look, after the one on screen: a bell,
    /// a long command that ended, an agent that finished. Lands on the pane an
    /// agent finished in, since that is where its answer is, and otherwise on
    /// the pane the tab was left on.
    fn jump_attention(&self) {
        let imp = self.imp();
        let current = self.selected_tab().map(|(_, tab)| tab);
        let target = {
            let pages = imp.pages.borrow();
            let finished = imp.finished.borrow();
            let workspace = imp.workspace.borrow();
            workspace
                .next_tab_after(current, |tab| {
                    pages.get(&tab).is_some_and(adw::TabPage::needs_attention)
                        || finished.values().any(|&(_, marked)| marked == tab)
                })
                .and_then(|tab| {
                    finished
                        .iter()
                        .find(|(_, (_, marked))| *marked == tab)
                        .map(|(&pane, _)| pane)
                        .or_else(|| {
                            workspace.projects().iter().find_map(|project| {
                                project.tab(tab).map(|entry| entry.layout().focused())
                            })
                        })
                })
        };
        match target {
            Some(pane) => self.reveal_pane(pane),
            None => self.toast("Nothing needs you"),
        }
    }

    fn refresh_names(&self) {
        let imp = self.imp();
        let workspace = imp.workspace.borrow();
        for project in workspace.projects() {
            if let Some(label) = imp.labels.borrow().get(&project.id()) {
                label.set_text(project.name());
            }
        }

        // A tab is named by the pane being worked in, so a title arriving in
        // any pane can be the one the strip should show.
        let pages = imp.pages.borrow();
        for project in workspace.projects() {
            for tab in project.tabs() {
                let Some(page) = pages.get(&tab.id()) else {
                    continue;
                };
                // A file with unsaved edits marks its tab, so a tab in the
                // strip behind the one being worked in still says so.
                let dirty = {
                    let editors = imp.editors.borrow();
                    tab.layout()
                        .panes()
                        .filter_map(|pane| editors.get(&pane.id()))
                        .any(TuniEditor::is_dirty)
                };
                if dirty {
                    page.set_title(&format!("• {}", tab.name()));
                } else {
                    page.set_title(tab.name());
                }
                page.set_tooltip(&tab.directory().map(shorten).unwrap_or_default());
            }
        }
    }

    /// Tells Discord what this window is showing, if it is the window being
    /// worked in: one behind another is not what anybody is doing, and its
    /// prompt redrawing would otherwise take the presence back. Turning the
    /// presence off is heard from any window, since the settings can be.
    fn refresh_discord(&self) {
        use tuni_core::discord::{ActivityKind, PresenceStatus};

        let imp = self.imp();
        let show = imp.settings.borrow().discord;
        if !show.presence {
            crate::discord::show(None);
            return;
        }
        if !self.is_active() {
            return;
        }

        let (project, project_directory) = {
            let workspace = imp.workspace.borrow();
            let project = workspace.selected_project();
            (
                project.map(|project| project.name().to_owned()),
                project.and_then(|project| project.custom_directory.as_ref().map(PathBuf::from)),
            )
        };
        let (directory, kind) = if let Some(editor) = self.active_editor() {
            (
                editor.path().parent().map(Path::to_path_buf),
                ActivityKind::Editing {
                    file_name: editor.name(),
                },
            )
        } else if let Some(terminal) = self.active_terminal() {
            (
                terminal.cwd().map(PathBuf::from),
                ActivityKind::Terminal {
                    shell_pid: terminal.shell_pid(),
                },
            )
        } else if self
            .focused_pane()
            .is_some_and(|pane| imp.diffs.borrow().contains_key(&pane))
        {
            (None, ActivityKind::Git)
        } else {
            (None, ActivityKind::Idle)
        };

        crate::discord::show(Some((
            PresenceStatus {
                project,
                directory: directory.or(project_directory),
                kind,
            },
            show,
        )));
    }

    /// Rebuilds the sidebar rows. Cheap at the count of projects a person keeps
    /// open, and it keeps row order and model order the same thing.
    fn rebuild_sidebar(&self) {
        let imp = self.imp();
        let Some(list) = imp.sidebar.borrow().clone() else {
            return;
        };

        imp.selecting.set(true);
        // By row rather than by child: the shared context menu is parented to
        // the list too, and it is not a row the list can remove.
        while let Some(row) = list.row_at_index(0) {
            list.remove(&row);
        }
        imp.labels.borrow_mut().clear();
        imp.rows.borrow_mut().clear();
        imp.spinners.borrow_mut().clear();
        imp.icons.borrow_mut().clear();
        imp.emoji.borrow_mut().clear();

        let (projects, groups) = {
            let workspace = imp.workspace.borrow();
            let projects: Vec<(Id, String, Option<Id>)> = workspace
                .projects()
                .iter()
                .map(|project| (project.id(), project.name().to_owned(), project.group()))
                .collect();
            (projects, workspace.groups().to_vec())
        };

        let mut css = String::new();
        for group in &groups {
            let _ = write!(
                css,
                ".tuni-group-dot.{class} {{ background-color: {hex}; }}\n\
                 row.tuni-member.{class} {{ border-left: 3px solid {hex}; }}\n",
                class = tint_class(&group.color),
                hex = group.color
            );
        }
        if *imp.tint_css.borrow() != css {
            imp.tints.load_from_string(&css);
            *imp.tint_css.borrow_mut() = css;
        }

        let empty = projects.is_empty();
        let mut heading: Option<Id> = None;
        for (id, name, group) in &projects {
            let group = group.and_then(|id| groups.iter().find(|group| group.id() == id));
            // A heading where a band starts. A band a hand-edited session
            // split gets a heading per piece rather than a panic.
            if let Some(group) = group
                && heading != Some(group.id())
            {
                let count = projects
                    .iter()
                    .filter(|(_, _, member)| *member == Some(group.id()))
                    .count();
                list.append(&self.build_header(group, count));
            }
            heading = group.map(Group::id);
            if group.is_some_and(Group::collapsed) {
                continue;
            }
            let (row, label) = self.build_row(*id, name);
            if let Some(group) = group {
                row.add_css_class("tuni-member");
                row.add_css_class(&tint_class(&group.color));
            }
            list.append(&row);
            imp.labels.borrow_mut().insert(*id, label);
            imp.rows.borrow_mut().insert(*id, row);
        }
        imp.selecting.set(false);
        // The rows are new, so whatever was spinning on the old ones has to be
        // said again: a rename must not stop a spinner mid-turn.
        self.refresh_agents();

        // An empty scroller is not free: its minimum height is the scrollbar's,
        // which with no projects left is 48px of nothing between the header and
        // the New Project button. Hide it while there is nothing to scroll.
        if let Some(scroller) = list.ancestor(gtk::ScrolledWindow::static_type()) {
            scroller.set_visible(!empty);
        }
    }

    fn build_row(&self, id: Id, name: &str) -> (gtk::ListBoxRow, gtk::Label) {
        let icon = gtk::Image::from_icon_name("folder-symbolic");
        // Named so the dock effect can lift this icon without lifting the close
        // button's, which is the other image in the row.
        icon.add_css_class("tuni-row-icon");
        let label = gtk::Label::builder()
            .label(name)
            .xalign(0.0)
            .hexpand(true)
            .ellipsize(gtk::pango::EllipsizeMode::End)
            .build();
        let close = gtk::Button::builder()
            .icon_name("window-close-symbolic")
            .tooltip_text("Close Project")
            .valign(gtk::Align::Center)
            .build();
        close.add_css_class("flat");
        close.add_css_class("circular");
        close.add_css_class("tuni-row-close");
        close.set_action_name(Some("win.close-project"));
        close.set_action_target_value(Some(&id.raw().to_variant()));

        // In the folder's place rather than beside the close button: that is
        // where the tab strip puts the same spinner, and a row says one thing
        // about itself at a time. Only one of the two is ever visible.
        let spinner = adw::Spinner::builder()
            .visible(false)
            .valign(gtk::Align::Center)
            // The folder it stands in for is icon-sized, and an AdwSpinner with
            // no size of its own would take whatever the row could give it.
            .width_request(16)
            .height_request(16)
            .build();
        spinner.set_tooltip_text(Some("An agent is working in this project"));

        // The third thing that can stand in that slot, and the only one that is
        // text: a GtkImage draws a themed icon and cannot draw an emoji, and a
        // label given an icon name would print the name. Sized to the icon it
        // replaces so a row with one is the same height as a row without.
        let emoji = gtk::Label::builder()
            .visible(false)
            .width_request(16)
            .build();
        self.imp().spinners.borrow_mut().insert(id, spinner.clone());
        self.imp().icons.borrow_mut().insert(id, icon.clone());
        self.imp().emoji.borrow_mut().insert(id, emoji.clone());

        let content = gtk::Box::new(gtk::Orientation::Horizontal, 8);
        content.append(&icon);
        content.append(&emoji);
        content.append(&spinner);
        content.append(&label);
        content.append(&close);

        let row = gtk::ListBoxRow::builder().child(&content).build();
        // The list would otherwise take the keyboard straight back from the
        // terminal: GtkListBox selects on press, which is when `row-selected`
        // hands the keyboard to the pane, and grabs focus to the row after.
        // Typing into a project just clicked went nowhere until the terminal
        // was clicked too.
        row.set_focus_on_click(false);

        let press = gtk::GestureClick::new();
        press.set_button(gdk::BUTTON_SECONDARY);
        press.connect_pressed(glib::clone!(
            #[weak(rename_to = this)]
            self,
            #[weak]
            row,
            move |_, _, x, y| this.popup_row_menu(id, &row, x, y)
        ));
        row.add_controller(press);

        // Middle click closes the project, the way it closes a tab in every
        // browser and in the tab bar above: the button on the row is a small
        // target, and reaching for it is a pause in something else.
        let middle = gtk::GestureClick::new();
        middle.set_button(gdk::BUTTON_MIDDLE);
        middle.connect_released(glib::clone!(
            #[weak(rename_to = this)]
            self,
            #[weak]
            row,
            move |_, _, x, y| {
                // A press that ends somewhere else is a press taken back.
                if row.contains(x, y) {
                    this.close_project(id);
                }
            }
        ));
        row.add_controller(middle);

        // Dragging a row up or down reorders the sidebar, as it does in kero;
        // dragged onto another window's sidebar, the project moves there.
        let source = gtk::DragSource::builder()
            .actions(gdk::DragAction::MOVE)
            .build();
        // The project and the window it is in, as a type of its own: a pane
        // grid takes u64 pane ids, and a row carried over one must not read
        // as a pane.
        source.connect_prepare(glib::clone!(
            #[weak(rename_to = this)]
            self,
            #[upgrade_or]
            None,
            move |_, _, _| {
                let dragged = DraggedProject {
                    window: this.downgrade(),
                    project: id,
                };
                Some(gdk::ContentProvider::for_value(&dragged.to_value()))
            }
        ));
        // A drag with no icon of its own gets the toolkit's, which is a picture
        // of a document and says nothing about what is being carried. The row
        // itself is the honest answer, at its own size and held at the point it
        // was taken hold of, so what leaves under the pointer is what was
        // pressed and it does not jump.
        let dropped = std::rc::Rc::new(Cell::new(false));
        source.connect_drag_begin(glib::clone!(
            #[weak]
            row,
            #[strong]
            dropped,
            move |source, drag| {
                dropped.set(false);
                drag.connect_drop_performed(glib::clone!(
                    #[strong]
                    dropped,
                    move |_| dropped.set(true)
                ));
                let size = (f64::from(row.width()), f64::from(row.height()));
                let Some((texture, width, height)) = crate::grid::thumbnail(&row, size) else {
                    return;
                };
                let (x, y) = source.point(None).unwrap_or((size.0 / 2.0, size.1 / 2.0));
                source.set_icon(
                    Some(&texture),
                    (x as i32).clamp(0, width),
                    (y as i32).clamp(0, height),
                );
            }
        ));
        // A row let go of anywhere that does not take it — the desktop, another
        // application, the terminals beside the sidebar — asks for the project
        // in a window of its own, which is what dragging a tab off the strip
        // above already means. Deferred, because the answer closes this project
        // and so destroys the row whose controller is running. Wayland says
        // "nothing took it" as a performed drop and then an `Error`, for the
        // reason `watch_tab_drags` gives.
        source.connect_drag_cancel(glib::clone!(
            #[weak(rename_to = this)]
            self,
            #[upgrade_or]
            false,
            move |_, _, reason| {
                let refused = match reason {
                    gdk::DragCancelReason::NoTarget => true,
                    gdk::DragCancelReason::Error => dropped.get(),
                    _ => false,
                };
                if !refused {
                    return false;
                }
                glib::idle_add_local_once(move || this.tear_out_projects(&[id]));
                true
            }
        ));
        row.add_controller(source);

        row.add_controller(self.row_drop_target(move |_| Some(id)));

        // A tab dragged out of the strip and let go of on a row moves into that
        // project. The move is not made here: `AdwTabBox` detached the page when
        // the drag began, and a drop anywhere inside the window that is not a
        // tab strip makes it ask for a window to put the page in. So the row
        // writes down what it was given and the ask is answered with this
        // project's strip.
        let tabs = gtk::DropTarget::new(adw::TabPage::static_type(), gdk::DragAction::MOVE);
        // Lit while the tab is held over it, the way the tiles below light up
        // the half a dropped pane would take: a drop that says nothing until it
        // has happened is one a person has to undo to find out what it did.
        tabs.connect_enter(glib::clone!(
            #[weak(rename_to = this)]
            self,
            #[weak]
            row,
            #[upgrade_or]
            gdk::DragAction::empty(),
            move |_, _, _| {
                row.add_css_class("tuni-row-target");
                this.magnify_rows(Some(row.index()));
                gdk::DragAction::MOVE
            }
        ));
        tabs.connect_leave(glib::clone!(
            #[weak(rename_to = this)]
            self,
            #[weak]
            row,
            move |_| {
                row.remove_css_class("tuni-row-target");
                this.magnify_rows(None);
            }
        ));
        tabs.connect_drop(glib::clone!(
            #[weak(rename_to = this)]
            self,
            #[weak]
            row,
            #[upgrade_or]
            false,
            move |_, _, _, _| {
                // The lit row is handed straight over to the landing pulse, so
                // there is no dark frame between the two.
                row.remove_css_class("tuni-row-target");
                this.magnify_rows(None);
                DROPPED_ON.set(Some((this, id)));
                true
            }
        ));
        row.add_controller(tabs);

        (row, label)
    }

    /// Takes a dragged project row. `onto` names the project the drop lands
    /// on, asked when it lands: the project this row stands for, or a folded
    /// group's first member for its heading.
    fn row_drop_target(
        &self,
        onto: impl Fn(&Workspace) -> Option<Id> + 'static,
    ) -> gtk::DropTarget {
        let target = gtk::DropTarget::new(DraggedProject::static_type(), gdk::DragAction::MOVE);
        target.connect_drop(glib::clone!(
            #[weak(rename_to = this)]
            self,
            #[upgrade_or]
            false,
            move |_, value, _, _| {
                let Ok(dragged) = value.get::<DraggedProject>() else {
                    return false;
                };
                let onto = onto(&this.imp().workspace.borrow());
                this.take_dropped_project(&dragged, onto);
                true
            }
        ));
        target
    }

    /// A project row let go of on this sidebar: set down where `onto` is, or
    /// at the foot. Moved within this window, or brought over from the window
    /// it was dragged out of, shells and all.
    fn take_dropped_project(&self, dragged: &DraggedProject, onto: Option<Id>) {
        let Some(source) = dragged.window.upgrade() else {
            return;
        };
        let id = dragged.project;
        if source == *self {
            self.imp().workspace.borrow_mut().drop_project(id, onto);
            self.redraw_sidebar();
            return;
        }
        // Out of the drop's own signal: the move closes the project in the
        // other window, which destroys the row whose drag is still finishing.
        let this = self.clone();
        glib::idle_add_local_once(move || source.move_project_to(id, &this, onto));
    }

    /// A group's heading: its color, its name, how many rows it is hiding
    /// when folded, and the arrow that folds it. A button inside a row the
    /// list cannot select, as the host list has it: selecting is what shows a
    /// project, and a heading is not one.
    fn build_header(&self, group: &Group, count: usize) -> gtk::ListBoxRow {
        let id = group.id();
        let collapsed = group.collapsed();
        let dot = gtk::Box::builder().valign(gtk::Align::Center).build();
        dot.add_css_class("tuni-group-dot");
        dot.add_css_class(&tint_class(&group.color));
        let label = gtk::Label::builder()
            .label(group_label(group))
            .xalign(0.0)
            .hexpand(true)
            .ellipsize(gtk::pango::EllipsizeMode::End)
            .build();
        label.add_css_class("heading");
        let content = gtk::Box::new(gtk::Orientation::Horizontal, 8);
        content.append(&dot);
        content.append(&label);
        if collapsed {
            let number = gtk::Label::new(Some(&count.to_string()));
            number.add_css_class("dim-label");
            content.append(&number);
        }
        content.append(&gtk::Image::from_icon_name(if collapsed {
            "pan-end-symbolic"
        } else {
            "pan-down-symbolic"
        }));

        let button = gtk::Button::builder()
            .child(&content)
            .focus_on_click(false)
            .build();
        button.add_css_class("flat");
        button.update_state(&[gtk::accessible::State::Expanded(Some(!collapsed))]);
        button.connect_clicked(glib::clone!(
            #[weak(rename_to = this)]
            self,
            move |_| {
                this.imp()
                    .workspace
                    .borrow_mut()
                    .set_collapsed(id, !collapsed);
                this.redraw_sidebar();
            }
        ));

        let row = gtk::ListBoxRow::builder()
            .child(&button)
            .selectable(false)
            .activatable(false)
            .build();
        row.set_can_focus(false);
        row.add_css_class("tuni-group-heading");

        let press = gtk::GestureClick::new();
        press.set_button(gdk::BUTTON_SECONDARY);
        press.connect_pressed(glib::clone!(
            #[weak(rename_to = this)]
            self,
            #[weak]
            row,
            move |_, _, x, y| this.popup_group_menu(id, &row, x, y)
        ));
        row.add_controller(press);

        // A row dropped on the heading joins the group at its head, which is
        // the only way in by hand while the group is folded.
        row.add_controller(self.row_drop_target(move |workspace| {
            workspace
                .projects()
                .iter()
                .find(|project| project.group() == Some(id))
                .map(Project::id)
        }));
        row
    }

    /// The menu of the selection when the row clicked is one of several
    /// selected, as a browser's tab menu is; a click outside it is about that
    /// row alone.
    fn popup_row_menu(&self, id: Id, row: &gtk::ListBoxRow, x: f64, y: f64) {
        let selected = self.selected_projects();
        let model = {
            let workspace = self.imp().workspace.borrow();
            let Some(project) = workspace.project(id) else {
                return;
            };
            let groups: Vec<(Id, String)> = workspace
                .groups()
                .iter()
                .map(|group| (group.id(), group_label(group)))
                .collect();
            if selected.len() > 1 && selected.contains(&id) {
                let members: Vec<Option<Id>> = selected
                    .iter()
                    .filter_map(|id| workspace.project(*id))
                    .map(Project::group)
                    .collect();
                selection_menu(&selected, &groups, &members)
            } else {
                project_menu(project, &groups)
            }
        };
        self.popup_on_row(&model, row, x, y);
    }

    /// The projects whose rows are selected, in sidebar order.
    fn selected_projects(&self) -> Vec<Id> {
        let Some(list) = self.imp().sidebar.borrow().clone() else {
            return Vec::new();
        };
        list.selected_rows()
            .iter()
            .filter_map(|row| self.project_of_row(row))
            .collect()
    }

    /// Puts projects in a group: the one named, else a new one, which is then
    /// asked for its name, as a browser's new group is.
    fn group_projects(&self, ids: &[Id], group: Option<Id>) {
        let Some(first) = ids.first() else {
            return;
        };
        let named = group.is_some();
        let group = {
            let mut workspace = self.imp().workspace.borrow_mut();
            let group = group.or_else(|| workspace.add_to_new_group(*first));
            if let Some(group) = group {
                for id in ids {
                    workspace.add_to_group(*id, group);
                }
            }
            group
        };
        self.redraw_sidebar();
        if let Some(group) = group
            && !named
        {
            self.rename_group(group);
        }
    }

    fn popup_group_menu(&self, id: Id, row: &gtk::ListBoxRow, x: f64, y: f64) {
        if self.imp().workspace.borrow().group(id).is_none() {
            return;
        }
        self.popup_on_row(&group_menu(id), row, x, y);
    }

    /// Opens the sidebar's shared popover on a row, at the point clicked.
    fn popup_on_row(&self, model: &gio::Menu, row: &gtk::ListBoxRow, x: f64, y: f64) {
        let imp = self.imp();
        let Some(menu) = imp.row_menu.borrow().clone() else {
            return;
        };
        menu.set_menu_model(Some(model));
        // The gesture reports the click in the row's coordinates; the popover
        // is parented to the list, which is where it has to point.
        let point = row
            .compute_point(
                imp.sidebar.borrow().as_ref().unwrap(),
                &gtk::graphene::Point::new(x as f32, y as f32),
            )
            .unwrap_or_else(|| gtk::graphene::Point::new(x as f32, y as f32));
        crate::menu::popup_at(&menu, point);
    }

    // --- dialogs -----------------------------------------------------------

    fn rename_project(&self, id: Id) {
        let current = self
            .imp()
            .workspace
            .borrow()
            .project(id)
            .map(|project| project.name().to_owned())
            .unwrap_or_default();

        self.ask_for_name("Rename Project", &current, move |window, name| {
            if let Some(project) = window.imp().workspace.borrow_mut().project_mut(id) {
                project.custom_name = name;
            }
            window.refresh();
        });
    }

    /// An empty answer leaves the group unnamed, which shows as its color.
    fn rename_group(&self, id: Id) {
        let current = self
            .imp()
            .workspace
            .borrow()
            .group(id)
            .map(|group| group.name.clone())
            .unwrap_or_default();

        self.ask_for_name("Rename Group", &current, move |window, name| {
            if let Some(group) = window.imp().workspace.borrow_mut().group_mut(id) {
                group.name = name.unwrap_or_default();
            }
            window.redraw_sidebar();
        });
    }

    /// The desktop's color dialog, started on the group's color.
    fn choose_group_color(&self, id: Id) {
        let current = self
            .imp()
            .workspace
            .borrow()
            .group(id)
            .and_then(|group| gdk::RGBA::parse(&group.color).ok());
        gtk::ColorDialog::builder()
            .title("Group Color")
            .with_alpha(false)
            .build()
            .choose_rgba(
                Some(self),
                current.as_ref(),
                gio::Cancellable::NONE,
                glib::clone!(
                    #[weak(rename_to = this)]
                    self,
                    move |picked| {
                        let Ok(rgba) = picked else { return };
                        let channel = |value: f32| (value.clamp(0.0, 1.0) * 255.0).round() as u8;
                        if let Some(group) = this.imp().workspace.borrow_mut().group_mut(id) {
                            group.color = format!(
                                "#{:02x}{:02x}{:02x}",
                                channel(rgba.red()),
                                channel(rgba.green()),
                                channel(rgba.blue())
                            );
                        }
                        this.redraw_sidebar();
                    }
                ),
            );
    }

    fn choose_project_icon(&self, id: Id) {
        let current = self
            .imp()
            .workspace
            .borrow()
            .project(id)
            .and_then(|project| project.icon.clone());

        crate::icon_picker::present(
            self,
            "Project Icon",
            "Use the Folder Icon",
            current,
            glib::clone!(
                #[weak(rename_to = this)]
                self,
                move |icon| this.set_project_icon(id, icon)
            ),
        );
    }

    /// Writes one project's icon down and redraws its row.
    ///
    /// Through `refresh_agents` rather than by setting the image here, because
    /// that is the one place that knows a spinner may be standing in the icon's
    /// slot right now. Picking an icon while an agent works leaves the spinner
    /// where it is and shows the new icon when it stops.
    fn set_project_icon(&self, id: Id, icon: Option<String>) {
        if let Some(project) = self.imp().workspace.borrow_mut().project_mut(id) {
            project.icon = icon;
        }
        self.refresh_agents();
    }

    fn rename_tab(&self) {
        let Some(page) = self.imp().menu_page.borrow().clone() else {
            return;
        };
        let current = page.title().to_string();
        self.ask_for_name("Rename Tab", &current, move |window, name| {
            window.set_tab_name(&page, name);
        });
    }

    /// The rename prompt both menus share. An empty answer means "use the
    /// automatic title" rather than an empty name.
    fn ask_for_name<F>(&self, heading: &str, current: &str, apply: F)
    where
        F: Fn(&Self, Option<String>) + 'static,
    {
        let entry = gtk::Entry::builder()
            .text(current)
            .activates_default(true)
            .build();
        let row = gtk::Box::new(gtk::Orientation::Horizontal, 6);
        entry.set_hexpand(true);
        row.append(&entry);
        row.append(&crate::icon_picker::emoji_button(&entry));
        let dialog = adw::AlertDialog::new(Some(heading), None);
        dialog.set_extra_child(Some(&row));
        dialog.add_response("cancel", "Cancel");
        dialog.add_response("rename", "Rename");
        dialog.set_response_appearance("rename", adw::ResponseAppearance::Suggested);
        dialog.set_default_response(Some("rename"));
        dialog.set_close_response("cancel");
        // Otherwise the keyboard starts on the Rename button, and a name is
        // typed after a click or a Tab that nobody asked for. Focusing an entry
        // selects what is in it, so the first keypress replaces the old name
        // and the arrow keys keep it.
        dialog.set_focus(Some(&entry));
        dialog.connect_response(
            None,
            glib::clone!(
                #[weak(rename_to = this)]
                self,
                move |_, response| {
                    if response != "rename" {
                        return;
                    }
                    let text = entry.text().trim().to_owned();
                    apply(&this, (!text.is_empty()).then_some(text));
                }
            ),
        );
        dialog.present(Some(self));
    }

    fn choose_project_directory(&self, id: Id) {
        let dialog = gtk::FileDialog::builder()
            .title("Set Project Directory")
            .accept_label("Choose")
            .build();
        if let Some(current) = self
            .imp()
            .workspace
            .borrow()
            .project(id)
            .and_then(|project| project.custom_directory.clone())
        {
            dialog.set_initial_folder(Some(&gio::File::for_path(current)));
        }

        dialog.select_folder(
            Some(self),
            gio::Cancellable::NONE,
            glib::clone!(
                #[weak(rename_to = this)]
                self,
                move |result| {
                    let Some(path) = result.ok().and_then(|folder| folder.path()) else {
                        return;
                    };
                    if let Some(project) = this.imp().workspace.borrow_mut().project_mut(id) {
                        project.custom_directory = Some(path.to_string_lossy().into_owned());
                    }
                }
            ),
        );
    }
}

/// A palette row per snippet, each running it by name.
fn snippet_entries() -> Vec<palette::Entry> {
    tuni_core::snippets::Snippets::load()
        .all()
        .iter()
        .map(|snippet| palette::Entry {
            search: snippet.name.clone(),
            words: "snippet run",
            title: snippet.name.clone(),
            subtitle: Some(crate::snippets::summary(&snippet.body)),
            icon: "text-x-generic-symbolic",
            shortcut: None,
            action: "win.run-snippet",
            target: Some(snippet.name.to_variant()),
            terminal: false,
        })
        .collect()
}

/// What a host asked to have typed once it answers, if it asked for anything
/// and the snippet it named is still there. One file read: the caller has
/// the host's notes already.
///
/// A snippet with blanks is not typed: nobody is looking at a pane that is
/// still connecting, so there is nobody to fill them in. The editor does not
/// offer one; this is for a snippet that gained a blank after it was picked.
fn greeting(meta: &tuni_core::ssh::Meta) -> Option<String> {
    if meta.on_connect.is_empty() {
        return None;
    }
    tuni_core::snippets::Snippets::load()
        .get(&meta.on_connect)
        .map(|snippet| snippet.body.clone())
        .filter(|body| tuni_core::snippets::blanks(body).is_empty())
}

/// One action, spelled the way `add_action_entries` wants it.
fn entry<F>(
    name: &str,
    parameter: Option<&glib::VariantTy>,
    activate: F,
) -> gio::ActionEntry<TuniWindow>
where
    F: Fn(&TuniWindow, Option<&glib::Variant>) + 'static,
{
    let builder = gio::ActionEntry::builder(name)
        .activate(move |window: &TuniWindow, _, target| activate(window, target));
    match parameter {
        Some(ty) => builder.parameter_type(Some(ty)).build(),
        None => builder.build(),
    }
}

/// Whether a pane holds a connection rather than something local.
///
/// The two places this decides are the ones that answer a request with a pane
/// that is already open. That is right for a file, where opening it twice is
/// two views of one buffer, and wrong for a host: two shells on one machine is
/// an ordinary thing to want, and it is what a second tab is for.
fn is_remote(content: &Content) -> bool {
    matches!(content, Content::Ssh { .. })
}

fn project_target(target: Option<&glib::Variant>) -> Option<Id> {
    target.and_then(glib::Variant::get::<u64>).map(Id::from)
}

fn projects_target(target: Option<&glib::Variant>) -> Vec<Id> {
    target
        .and_then(glib::Variant::get::<Vec<u64>>)
        .unwrap_or_default()
        .into_iter()
        .map(Id::from)
        .collect()
}

/// The context menu on a sidebar row. Built per row because "Use Automatic
/// Title" only belongs there when there is a custom one to drop, and because
/// the directory rule reads as one label per state rather than a checkbox that
/// says what is off.
fn project_menu(project: &Project, groups: &[(Id, String)]) -> gio::Menu {
    let id = project.id();
    let target = id.raw().to_variant();
    let named = project.custom_name.is_some();
    let iconed = project.icon.is_some();
    let pinned = project.custom_directory.is_some();
    let follows = project.inherit_directory;
    let tabs = !project.is_empty();

    let naming = gio::Menu::new();
    naming.append_item(&item("Rename…", "win.rename-project", &target));
    if named {
        naming.append_item(&item(
            "Use Automatic Title",
            "win.automatic-project-title",
            &target,
        ));
    }
    naming.append_item(&item("Change Icon…", "win.project-icon", &target));
    if iconed {
        naming.append_item(&item(
            "Use the Folder Icon",
            "win.automatic-project-icon",
            &target,
        ));
    }

    let directory = gio::Menu::new();
    directory.append_item(&item(
        "Set Project Directory…",
        "win.set-project-directory",
        &target,
    ));
    if pinned {
        directory.append_item(&item(
            "Use Automatic Directory",
            "win.automatic-project-directory",
            &target,
        ));
    }
    directory.append_item(&item(
        if follows {
            "Do Not Follow the Shell's Directory"
        } else {
            "Follow the Shell's Directory"
        },
        "win.project-follow-directory",
        &target,
    ));

    let grouping = grouping_section(&[id], groups, &[project.group()], "Add to Group");

    let moving = gio::Menu::new();
    moving.append_item(&item(
        "Move to a New Window",
        "win.tear-out-project",
        &[id.raw()][..].to_variant(),
    ));

    let closing = gio::Menu::new();
    if tabs {
        closing.append_item(&item("Close All Tabs", "win.close-project-tabs", &target));
    }
    closing.append_item(&item("Close Project", "win.close-project", &target));

    let menu = gio::Menu::new();
    menu.append_section(None, &naming);
    menu.append_section(None, &directory);
    menu.append_section(None, &grouping);
    menu.append_section(None, &moving);
    menu.append_section(None, &closing);
    menu
}

/// The context menu of several selected rows: what a browser offers for
/// several tabs, each item for all of them at once.
fn selection_menu(ids: &[Id], groups: &[(Id, String)], members: &[Option<Id>]) -> gio::Menu {
    let count = ids.len();
    let target = ids
        .iter()
        .map(|id| id.raw())
        .collect::<Vec<_>>()
        .to_variant();

    let moving = gio::Menu::new();
    moving.append_item(&item(
        &format!("Move {count} Projects to a New Window"),
        "win.tear-out-project",
        &target,
    ));

    let closing = gio::Menu::new();
    closing.append_item(&item(
        &format!("Close {count} Projects"),
        "win.close-projects",
        &target,
    ));

    let menu = gio::Menu::new();
    menu.append_section(
        None,
        &grouping_section(
            ids,
            groups,
            members,
            &format!("Add {count} Projects to Group"),
        ),
    );
    menu.append_section(None, &moving);
    menu.append_section(None, &closing);
    menu
}

/// A browser's grouping, for one project or several: a new group, else one
/// of the others, and a way back out. `members` is the group each is in now,
/// so a group they are all in already is not offered, and leaving is, when
/// any is in one.
fn grouping_section(
    ids: &[Id],
    groups: &[(Id, String)],
    members: &[Option<Id>],
    label: &str,
) -> gio::Menu {
    let raw: Vec<u64> = ids.iter().map(|id| id.raw()).collect();
    let into = gio::Menu::new();
    into.append_item(&item("New Group", "win.group-project", &raw.to_variant()));
    for (group, name) in groups {
        if !members.iter().all(|member| *member == Some(*group)) {
            into.append_item(&item(
                name,
                "win.group-project-into",
                &(raw.clone(), group.raw()).to_variant(),
            ));
        }
    }
    let grouping = gio::Menu::new();
    grouping.append_submenu(Some(label), &into);
    if members.iter().any(Option::is_some) {
        grouping.append_item(&item(
            "Remove from Group",
            "win.ungroup-project",
            &raw.to_variant(),
        ));
    }
    grouping
}

/// The context menu on a group's heading.
fn group_menu(id: Id) -> gio::Menu {
    let target = id.raw().to_variant();

    let naming = gio::Menu::new();
    naming.append_item(&item("Rename Group…", "win.rename-group", &target));
    naming.append_item(&item("Color…", "win.group-color", &target));

    let opening = gio::Menu::new();
    opening.append_item(&item(
        "New Project in Group",
        "win.new-project-in-group",
        &target,
    ));

    let closing = gio::Menu::new();
    closing.append_item(&item("Ungroup", "win.ungroup", &target));
    closing.append_item(&item("Close Group", "win.close-group", &target));

    let menu = gio::Menu::new();
    menu.append_section(None, &naming);
    menu.append_section(None, &opening);
    menu.append_section(None, &closing);
    menu
}

/// What a group is called in its heading and in menus: its name, else its
/// color, so an unnamed group is still told from the next one.
fn group_label(group: &Group) -> String {
    if group.name.is_empty() {
        group
            .color_name()
            .map_or_else(|| group.color.clone(), str::to_owned)
    } else {
        group.name.clone()
    }
}

/// The class a group's dot and its members' stripe carry for one `#rrggbb`.
/// The rule behind it is written by `rebuild_sidebar`.
fn tint_class(hex: &str) -> String {
    format!("tuni-tint-{}", hex.trim_start_matches('#'))
}

fn item(label: &str, action: &str, target: &glib::Variant) -> gio::MenuItem {
    let item = gio::MenuItem::new(Some(label), None);
    item.set_action_and_target_value(Some(action), Some(target));
    item
}

/// The hosts connected to last, at the top of the "+" button's menu.
///
/// Read again each time the menu opens, because the host list is what writes
/// down a connection and nothing tells the window it did. Two small files and
/// no subprocess, on the blocking pool. The menu is rebuilt only when the
/// answer differs from what it shows, since a rebuild under an open menu
/// takes the keyboard focus off the item it was on.
#[derive(Default)]
struct RecentHosts {
    menu: gio::Menu,
    asked: Cell<u64>,
    shown: RefCell<Vec<(String, String)>>,
}

impl RecentHosts {
    fn refill(self: &Rc<Self>) {
        let generation = self.asked.get().wrapping_add(1);
        self.asked.set(generation);
        let this = Rc::clone(self);
        glib::spawn_future_local(async move {
            let Ok(recent) = gio::spawn_blocking(|| {
                let hosts = tuni_core::ssh::Hosts::load();
                let notes = tuni_core::ssh::Notes::load();
                notes
                    .recent(hosts.all(), crate::hosts::RECENT)
                    .into_iter()
                    .map(|host| {
                        let meta = notes.get(&host.alias);
                        let name = if meta.label.is_empty() {
                            host.alias.clone()
                        } else {
                            meta.label
                        };
                        (name, host.alias.clone())
                    })
                    .collect::<Vec<_>>()
            })
            .await
            else {
                return;
            };
            if this.asked.get() != generation || *this.shown.borrow() == recent {
                return;
            }
            this.menu.remove_all();
            for (name, alias) in &recent {
                // A menu reads its labels for mnemonics, and `db_primary`
                // would lose its underscore to one.
                this.menu.append_item(&item(
                    &name.replace('_', "__"),
                    "win.connect",
                    &alias.to_variant(),
                ));
            }
            this.shown.replace(recent);
        });
    }
}

/// The header bar's menu — everything reachable by keyboard that a pointer
/// should be able to reach too.
fn main_menu() -> gio::Menu {
    let opening = gio::Menu::new();
    opening.append(Some("New Tab"), Some("win.new-tab"));
    opening.append(Some("New Project"), Some("win.new-project"));
    opening.append(Some("New Window"), Some("win.new-window"));
    opening.append(Some("New Connection"), Some("win.new-connection"));

    let panes = gio::Menu::new();
    panes.append(Some("Split Right"), Some("win.split-right"));
    panes.append(Some("Split Down"), Some("win.split-down"));
    panes.append(Some("Zoom Pane"), Some("win.zoom-pane"));
    panes.append(Some("Even Out Panes"), Some("win.equalize-panes"));

    let panels = gio::Menu::new();
    panels.append(Some("Projects"), Some("win.toggle-sidebar"));
    panels.append(Some("Files"), Some("win.show-files"));
    panels.append(Some("Git"), Some("win.show-git"));
    panels.append(Some("Info"), Some("win.show-info"));

    let searching = gio::Menu::new();
    searching.append(Some("Find"), Some("win.find"));
    searching.append(Some("Find and Replace"), Some("win.find-replace"));
    searching.append(
        Some("Use Selection for Find"),
        Some("win.use-selection-for-find"),
    );
    searching.append(Some("Clear Terminal"), Some("win.clear-terminal"));

    let file = gio::Menu::new();
    file.append(Some("Save File"), Some("win.save-file"));

    let application = gio::Menu::new();
    application.append(Some("Preferences"), Some("win.settings"));
    application.append(Some("Check for Updates"), Some("win.check-updates"));
    application.append(Some("About Tuni"), Some("win.about"));

    let menu = gio::Menu::new();
    menu.append_section(None, &opening);
    menu.append_section(None, &panes);
    menu.append_section(None, &searching);
    menu.append_section(None, &file);
    menu.append_section(None, &panels);
    menu.append_section(None, &application);
    menu
}

/// The context menu on a tab. The strip tells us which tab it belongs to
/// through `setup-menu`, so none of these carry a target.
///
/// `moving` is the one section that is not fixed: it lists the other projects
/// and so is filled in as the menu opens. It is passed in rather than built
/// here because `AdwTabBox` reads this model once and keeps the popover it
/// built from it, which leaves changing the section in place as the only way
/// to change what the menu says.
fn tab_menu(moving: &gio::Menu) -> gio::Menu {
    let naming = gio::Menu::new();
    naming.append(Some("Rename…"), Some("win.tab-rename"));
    naming.append(Some("Use Automatic Title"), Some("win.tab-automatic-title"));

    let typing = gio::Menu::new();
    typing.append(
        Some("Broadcast Typing to Every Pane"),
        Some("win.broadcast"),
    );

    let closing = gio::Menu::new();
    closing.append(Some("Close"), Some("win.tab-close"));
    closing.append(Some("Close Others"), Some("win.tab-close-others"));
    closing.append(Some("Close Tabs to the Right"), Some("win.tab-close-right"));

    let menu = gio::Menu::new();
    menu.append_section(None, &naming);
    menu.append_section(None, &typing);
    menu.append_section(Some("Move to Project"), moving);
    menu.append_section(None, &closing);
    menu
}

/// Hands a split view its sidebar with a drag handle down the inner edge.
///
/// `AdwOverlaySplitView` has no divider to take hold of: the sidebar is a
/// fraction of the window, clamped between a minimum and a maximum width, and
/// that is the whole of it. The handle is the missing divider — a few pixels of
/// the sidebar's inner edge that take the pointer — and dragging it pins the
/// clamp shut at the width it lands on, so the sidebar keeps that width instead
/// of going back to tracking the window.
///
/// `minimum` and `maximum` are read in the split's own width unit, the same as
/// the clamp they are written into.
fn add_sidebar_grip(
    split: &adw::OverlaySplitView,
    content: &impl IsA<gtk::Widget>,
    minimum: f64,
    maximum: f64,
) {
    let content = content.as_ref();
    content.set_hexpand(true);

    let grip = gtk::Box::new(gtk::Orientation::Vertical, 0);
    grip.set_size_request(GRIP, -1);
    grip.add_css_class("tuni-sidebar-grip");
    grip.set_cursor_from_name(Some("col-resize"));

    // The handle belongs on the edge the content is on: after a sidebar packed
    // before the content, before one packed after it. Said in packing order
    // rather than in left and right, so a right-to-left desktop puts it on the
    // other side without being asked.
    let sidebar = gtk::Box::new(gtk::Orientation::Horizontal, 0);
    if split.sidebar_position() == gtk::PackType::Start {
        sidebar.append(content);
        sidebar.append(&grip);
    } else {
        sidebar.append(&grip);
        sidebar.append(content);
    }

    // Where in the handle it was taken hold of, so the pointer keeps the same
    // grip on it however far the drag goes.
    let grabbed = std::rc::Rc::new(Cell::new(0.0_f64));
    let drag = gtk::GestureDrag::new();
    drag.connect_drag_begin(glib::clone!(
        #[strong]
        grabbed,
        move |_, x, _| grabbed.set(x)
    ));
    drag.connect_drag_update(glib::clone!(
        #[strong]
        grabbed,
        #[weak]
        split,
        #[weak]
        grip,
        move |gesture, _, _| {
            // Where the pointer is, rather than how far it has come from where
            // the drag began: the handle travels with the edge it is resizing,
            // so an offset is measured against a start point that has moved out
            // from under it, and a drag on one stalls after a pixel.
            let Some((x, _)) = gesture.point(None) else {
                return;
            };
            // Where the handle starts, which is where the pointer is less the
            // part of the handle it is holding.
            let Some(point) = grip.compute_point(
                &split,
                &gtk::graphene::Point::new((x - grabbed.get()) as f32, 0.0),
            ) else {
                return;
            };
            // That edge is the width, measured from whichever side of the split
            // the sidebar is against.
            let edge = f64::from(point.x());
            let width = if sidebar_on_left(&split) {
                edge + f64::from(grip.width())
            } else {
                f64::from(split.width()) - edge
            };
            pin_sidebar(&split, width, minimum, maximum);
        }
    ));
    grip.add_controller(drag);

    split.set_sidebar(Some(&sidebar));
}

/// Whether a split view's sidebar is the one on the left of the screen, which
/// is what its packing says until a right-to-left desktop says otherwise.
/// Keeps the desktop's window buttons and drops the window icon beside them.
///
/// A KDE session lays its decorations out as `icon:minimize,maximize,close`,
/// and GTK draws that `icon` from the icon theme, which on a Tuni that has
/// never been installed is a missing-icon glyph in the corner of every window.
/// It is not a button either, so the one thing it tells anyone is that
/// something is wrong. The rest of the layout is the desktop's to decide, so
/// only the icon is taken out, and it is taken out again whenever the desktop
/// changes its mind about the layout.
/// What a bug report wants pasted into it. The library versions are the ones
/// running rather than the ones this was built against, and the two variables
/// are the ones that change what gets drawn — a Wayland session and an X11 one
/// do not have the same window to report about.
fn debug_info() -> String {
    let variable = |name: &str| std::env::var(name).unwrap_or_else(|_| "unset".to_owned());
    format!(
        "Tuni {}\nGTK {}.{}.{}\nlibadwaita {}.{}.{}\nXDG_SESSION_TYPE {}\nGSK_RENDERER {}",
        env!("CARGO_PKG_VERSION"),
        gtk::major_version(),
        gtk::minor_version(),
        gtk::micro_version(),
        adw::major_version(),
        adw::minor_version(),
        adw::micro_version(),
        variable("XDG_SESSION_TYPE"),
        variable("GSK_RENDERER"),
    )
}

fn drop_window_icon(header: &adw::HeaderBar) {
    let settings = header.settings();
    let apply = |header: &adw::HeaderBar, settings: &gtk::Settings| {
        let layout = settings.gtk_decoration_layout().unwrap_or_default();
        header.set_decoration_layout(Some(&without_icon(&layout)));
    };
    apply(header, &settings);
    settings.connect_gtk_decoration_layout_notify(glib::clone!(
        #[weak]
        header,
        move |settings| apply(&header, settings)
    ));
}

/// A GTK decoration layout without its `icon` element: two comma-separated
/// lists of elements, split by the colon that says which side each is on.
fn without_icon(layout: &str) -> String {
    let side = |side: &str| {
        side.split(',')
            .filter(|element| element.trim() != "icon")
            .collect::<Vec<_>>()
            .join(",")
    };
    match layout.split_once(':') {
        Some((start, end)) => format!("{}:{}", side(start), side(end)),
        None => side(layout),
    }
}

fn sidebar_on_left(split: &adw::OverlaySplitView) -> bool {
    (split.sidebar_position() == gtk::PackType::Start)
        != (split.direction() == gtk::TextDirection::Rtl)
}

/// Fixes a split view's sidebar at `pixels` wide, whatever the window does
/// next.
///
/// A width that is at least the minimum and at most the maximum can only be the
/// one width when the two ends of the clamp meet, so shutting the clamp is how
/// a fraction of the window becomes a width. The clamp is read in the split's
/// own unit — scalable pixels, so a desktop set to larger text gets a
/// proportionally wider sidebar — where a drag is measured in real ones, which
/// is what the conversion is for.
fn pin_sidebar(split: &adw::OverlaySplitView, pixels: f64, minimum: f64, maximum: f64) {
    let unit = split.sidebar_width_unit();
    let settings = split.settings();
    let width = unit.from_px(pixels, Some(&settings));
    // Never past half the window: a sidebar is beside the work rather than
    // instead of it, and a clamp is obeyed whether or not there is room for it.
    let room = unit
        .from_px(f64::from(split.width()) / 2.0, Some(&settings))
        .max(minimum);
    set_pinned_width(split, width.clamp(minimum, maximum.min(room)));
}

/// The projects and the tabs one of the agent maps names, in that order.
fn split_ids(entries: &HashMap<Id, (Id, Id)>) -> (HashSet<Id>, HashSet<Id>) {
    (
        entries.values().map(|&(project, _)| project).collect(),
        entries.values().map(|&(_, tab)| tab).collect(),
    )
}

/// Shuts a split view's clamp on one width, in the split's own unit.
fn set_pinned_width(split: &adw::OverlaySplitView, width: f64) {
    split.set_min_sidebar_width(width);
    split.set_max_sidebar_width(width);
}

/// The width a sidebar was dragged to, or `None` for one still sizing itself
/// off the window.
///
/// A dragged sidebar is the one whose clamp has been shut, and a shut clamp is
/// the one whose minimum has caught up with its maximum — every default here
/// leaves daylight between the two.
fn pinned_width(split: &adw::OverlaySplitView) -> Option<f64> {
    let width = split.max_sidebar_width();
    (split.min_sidebar_width() >= width).then_some(width)
}

/// Tuni's own styling, as opposed to the theme's. Loaded once.
fn load_css() {
    thread_local! {
        static PROVIDER: gtk::CssProvider = gtk::CssProvider::new();
    }
    let Some(display) = gdk::Display::default() else {
        return;
    };
    PROVIDER.with(|provider| {
        let css = String::from(
            "row .tuni-row-close { opacity: 0; min-width: 20px; min-height: 20px; padding: 0; }\n\
             /* A group's heading is a flat button filling a row of its own, and\n\
                its members wear the group's color down their left edge, as a\n\
                browser's grouped tabs sit under one colored line. */\n\
             row.tuni-group-heading { padding: 0; }\n\
             row.tuni-group-heading > button { padding: 0 8px; }\n\
             .tuni-group-dot { min-width: 10px; min-height: 10px; border-radius: 5px; }\n\
             row.tuni-member { border-top-left-radius: 0; border-bottom-left-radius: 0; }\n\
             row:hover .tuni-row-close, row:selected .tuni-row-close { opacity: 1; }\n\
             /* The ring is only drawn once a tab is split: a lone pane is the\n\
                whole tab, and outlining it says nothing. */\n\
             .tuni-pane.ringed { border-radius: 8px; border: 1px solid alpha(currentColor, 0.14); }\n\
             .tuni-pane.ringed.focused { border-color: alpha(@accent_color, 0.85); }\n\
             .tuni-pane > .tuni-grip { min-height: 6px; opacity: 0; }\n\
             /* Lit only under the pointer, not with the whole pane: lit with\n\
                the pane it reads as stray marks over whatever sits below it.\n\
                A plain strip, because the dotted texture this used to be\n\
                aliased into speckles on fractional scales. */\n\
             .tuni-pane.ringed > .tuni-grip:hover { \
              background-color: alpha(currentColor, 0.25); \
              border-radius: 3px; opacity: 1; }\n\
             /* Invisible until it is pointed at, like the edge of a window:\n\
                the sidebar already has a border there, and a second line\n\
                drawn over it would only say the same thing twice. */\n\
             .tuni-sidebar-grip:hover { background-color: alpha(@accent_color, 0.5); }\n\
             .tuni-drop { background-color: alpha(@accent_color, 0.28); border-radius: 6px; }\n\
             .tuni-sidebar-drop { transition: box-shadow 120ms ease-out; }\n\
             .tuni-sidebar-drop:drop(active) { \
              box-shadow: inset 0 0 0 2px alpha(@accent_color, 0.7); }\n\
             /* A tab held over a project row, and the same row for a moment\n\
                after it has been let go of. The two are one color on purpose:\n\
                what lights up under the pointer is what keeps the tab, and the\n\
                pulse is that light going out rather than a second signal. */\n\
             row.tuni-row-target { \
              background-color: alpha(@accent_color, 0.28); \
              box-shadow: inset 0 0 0 1px alpha(@accent_color, 0.7); \
              transition: background-color 120ms ease-out; }\n\
             @keyframes tuni-row-landed { \
              from { background-color: alpha(@accent_color, 0.45); } \
              to { background-color: alpha(@accent_color, 0); } }\n\
             row.tuni-row-landed { animation: tuni-row-landed 700ms ease-out; }\n\
             /* The dock's magnification, in the one direction a list has: the\n\
                row being dragged over swells and its neighbours' icons lift.\n\
                Declared on the plain row as well so the way back is as smooth\n\
                as the way out; a transition written only into the class would\n\
                snap when the class came off. */\n\
             .navigation-sidebar row { transition: min-height 160ms ease-out; }\n\
             .navigation-sidebar row .tuni-row-icon { \
              transition: -gtk-icon-size 160ms ease-out; }\n\
             row.tuni-row-magnify { min-height: 52px; }\n\
             row.tuni-row-magnify .tuni-row-icon { -gtk-icon-size: 24px; }\n\
             row.tuni-row-near .tuni-row-icon { -gtk-icon-size: 20px; }\n\
             /* An emoji drawn at the size a symbolic icon is drawn at is a\n\
                smudge, and a picker is for looking at what you are picking. */\n\
             .tuni-icon-tile label { font-size: 20px; }\n\
             /* A host's icon sits on a tile rather than loose beside the name:\n\
                a column of logos on the list background reads as decoration,\n\
                and the same logos on a tile read as what the row is. */\n\
             .tuni-host-tile { \
              background-color: alpha(currentColor, 0.10); border-radius: 8px; }\n\
             .tuni-host-tile label { font-size: 17px; }\n\
             /* Punched out of the tile, so a green dot on a green logo is\n\
                still a dot and not a smudge on it. */\n\
             .tuni-host-live { \
              background-color: @window_bg_color; border-radius: 7px; \
              margin: -2px -2px 0 0; }\n\
             .tuni-host-row { min-height: 46px; }\n\
             .tuni-tag { \
              background-color: alpha(currentColor, 0.12); border-radius: 6px; \
              padding: 1px 7px; }\n\
             /* A text view inside a card: the card is the background, and the\n\
                view's own is a second one a shade darker inside it. */\n\
             .tuni-plain-view, .tuni-plain-view > text { background: none; }\n\
             .tuni-switcher { border-radius: 26px; padding: 8px; }\n\
             .tuni-switch-card { padding: 9px 9px 14px 9px; border-radius: 16px; }\n\
             .tuni-switch-card.selected { background-color: alpha(currentColor, 0.20); }\n\
             .tuni-switch-preview { border-radius: 12px; padding: 4px; \
              border: 1px solid alpha(currentColor, 0.16); \
              background-color: alpha(@window_bg_color, 0.7); }\n\
             /* Small enough that a screen's worth of terminal fits the card,\n\
                which is what makes a thumbnail readable as itself. */\n\
             .tuni-switch-preview label { font-size: 5pt; }\n",
        );
        provider.load_from_string(&css);
        gtk::style_context_add_provider_for_display(
            &display,
            provider,
            gtk::STYLE_PROVIDER_PRIORITY_APPLICATION,
        );
    });
}

/// Tell libadwaita which appearance was asked for.
///
/// `System` is [`adw::ColorScheme::Default`] rather than a guess at what the
/// desktop currently wants: the desktop is allowed to change its mind, and
/// `Default` is how an application says it will follow.
pub fn apply_appearance(appearance: Appearance) {
    adw::StyleManager::default().set_color_scheme(match appearance {
        Appearance::System => adw::ColorScheme::Default,
        Appearance::Light => adw::ColorScheme::ForceLight,
        Appearance::Dark => adw::ColorScheme::ForceDark,
    });
}

/// Paint the window chrome from the terminal's theme.
///
/// libadwaita builds its whole stylesheet out of named colors, so overriding
/// those recolors the header bar, dialogs, and popovers at once, and it keeps
/// working as libadwaita adds widgets. One provider, reloaded, so switching
/// themes does not stack stylesheets on the display.
///
/// Each color is written twice, because libadwaita changed how it reads them.
/// Up to 1.7 the stylesheet resolved `@window_bg_color`, which an
/// `@define-color` of that name overrode. From 1.8 it resolves
/// `var(--window-bg-color)` instead, and an `@define-color` no longer feeds it:
/// the override parses, applies to nothing, and the window keeps libadwaita's
/// own gray. That is not a cosmetic loss here, since the window background is
/// where the opacity setting lives — losing it takes translucency with it, and
/// the blur behind an opaque window with it in turn. Writing both spellings
/// covers both, and the one that is not understood is ignored rather than
/// fought over. Neither is redundant either way: the `@define-color` form is
/// still what makes this file's own `alpha(@accent_color, …)` resolve, since
/// that is GTK's mechanism rather than libadwaita's, and GTK kept it.
///
/// The window background is the only color the opacity setting reaches, and it
/// is the only one that may be translucent: the shades libadwaita paints on top
/// of it are shades of the same color, and two translucent layers of one color
/// leave that corner of the window more solid than the rest. Below full opacity
/// they give way to the background instead, which is also the single layer the
/// compositor is asked to blur. What is drawn over the window stays solid: a
/// menu or a dialog is something to read, and reading it through the wallpaper
/// is not a feature.
pub fn apply_chrome(theme: &Theme, opacity: f64) {
    thread_local! {
        static PROVIDER: gtk::CssProvider = gtk::CssProvider::new();
    }

    let accent = theme.accent();
    let over_background = |color: Rgb| {
        if opacity < 1.0 {
            "transparent".to_owned()
        } else {
            color.to_hex()
        }
    };

    let bg = {
        let Rgb { r, g, b } = theme.background;
        format!("rgba({r},{g},{b},{opacity})")
    };
    let clear = over_background(theme.background);
    let fg = theme.foreground.to_hex();
    let header = over_background(theme.surface(0.06));
    let sidebar = over_background(theme.surface(0.03));
    let raised = theme.surface(0.10).to_hex();
    let border = theme.surface(0.20).to_hex();
    let on_accent = accent.contrasting().to_hex();
    let accent = accent.to_hex();
    let solid_bg = theme.background.to_hex();
    let solid_header = theme.surface(0.06).to_hex();
    let solid_sidebar = theme.surface(0.03).to_hex();

    // Named in libadwaita's underscored spelling, which is also the custom
    // property's spelling with the dashes put back.
    let colors = [
        ("window_bg_color", bg.as_str()),
        ("window_fg_color", fg.as_str()),
        ("view_bg_color", clear.as_str()),
        ("view_fg_color", fg.as_str()),
        ("headerbar_bg_color", header.as_str()),
        ("headerbar_fg_color", fg.as_str()),
        ("headerbar_border_color", border.as_str()),
        ("headerbar_backdrop_color", clear.as_str()),
        ("sidebar_bg_color", sidebar.as_str()),
        ("sidebar_fg_color", fg.as_str()),
        ("sidebar_border_color", border.as_str()),
        ("sidebar_backdrop_color", clear.as_str()),
        // The Files panel is a sidebar inside the projects sidebar's content,
        // which libadwaita paints as a secondary sidebar: its own gray unless
        // these say otherwise, and solid where everything else went
        // translucent.
        ("secondary_sidebar_bg_color", sidebar.as_str()),
        ("secondary_sidebar_fg_color", fg.as_str()),
        ("secondary_sidebar_border_color", border.as_str()),
        ("secondary_sidebar_backdrop_color", clear.as_str()),
        ("popover_bg_color", raised.as_str()),
        ("popover_fg_color", fg.as_str()),
        ("dialog_bg_color", raised.as_str()),
        ("dialog_fg_color", fg.as_str()),
        ("card_bg_color", raised.as_str()),
        ("card_fg_color", fg.as_str()),
        ("accent_color", accent.as_str()),
        ("accent_bg_color", accent.as_str()),
        ("accent_fg_color", on_accent.as_str()),
    ];

    let mut css = String::new();
    for (name, value) in colors {
        let _ = writeln!(css, "@define-color {name} {value};");
    }
    // The same list as custom properties. They go on `:root`, which is where
    // libadwaita defines them, so this provider's higher priority is what
    // decides between the two rather than one selector being narrower.
    css.push_str(":root {\n");
    for (name, value) in colors {
        let _ = writeln!(css, "  --{}: {value};", name.replace('_', "-"));
    }
    css.push_str("}\n");
    // A dialog is something to read, and under a translucent window every
    // chrome color it inherits carries the window's alpha — a preferences page
    // over the wallpaper is the tab bar showing through the settings. Inside
    // one, the same colors go solid.
    let _ = write!(
        css,
        "dialog {{\n\
           --window-bg-color: {solid_bg};\n\
           --view-bg-color: {solid_bg};\n\
           --headerbar-bg-color: {solid_header};\n\
           --headerbar-backdrop-color: {solid_header};\n\
           --sidebar-bg-color: {solid_sidebar};\n\
           --sidebar-backdrop-color: {solid_sidebar};\n\
           --secondary-sidebar-bg-color: {solid_sidebar};\n\
           --secondary-sidebar-backdrop-color: {solid_sidebar};\n\
         }}\n"
    );

    let Some(display) = gdk::Display::default() else {
        return;
    };
    PROVIDER.with(|provider| {
        provider.load_from_string(&css);
        gtk::style_context_add_provider_for_display(
            &display,
            provider,
            gtk::STYLE_PROVIDER_PRIORITY_APPLICATION,
        );
    });
}

/// What the question about unsaved work says. One file is named; several are
/// counted, since a list of them would be a dialog rather than a sentence.
fn unsaved_message(dirty: &[TuniEditor]) -> String {
    match dirty {
        [editor] => format!(
            "“{}” has changes that have not been written to disk.",
            editor.name()
        ),
        editors => format!(
            "{} files have changes that have not been written to disk.",
            editors.len()
        ),
    }
}

/// Moves one entry between two windows' maps of the same kind, if it is there
/// to move. What handing a tab over does to every widget in it.
///
/// One map both times is a tab moved between projects of the same window: the
/// entry is already where it belongs, and taking it out would only be a borrow
/// held while the same cell is asked for again.
fn move_entry<T: Clone>(from: &RefCell<HashMap<Id, T>>, to: &RefCell<HashMap<Id, T>>, key: Id) {
    if std::ptr::eq(from, to) {
        return;
    }
    if let Some(value) = from.borrow_mut().remove(&key) {
        to.borrow_mut().insert(key, value);
    }
}

/// How long something took, in the units somebody would say it in. Seconds
/// under a minute, because a command is the one thing here measured in them.
fn duration(seconds: u64) -> String {
    match seconds {
        ..60 => format!("{seconds}s"),
        60..3600 => format!("{}m {}s", seconds / 60, seconds % 60),
        _ => format!("{}h {}m", seconds / 3600, seconds % 3600 / 60),
    }
}

/// A path as a person would write it: `/home/me/src` is `~/src`.
pub(crate) fn shorten(path: &str) -> String {
    let home = std::env::var("HOME").unwrap_or_default();
    match path.strip_prefix(&home) {
        Some(rest) if !home.is_empty() && (rest.is_empty() || rest.starts_with('/')) => {
            format!("~{rest}")
        }
        _ => path.to_owned(),
    }
}
