//! Unified recent-activity and conflicted-copy window (Task 5.4).
//!
//! Mirrors `ui/conflict_resolver.py` (v0.4.0): a single [`libadwaita::Window`]
//! with an [`libadwaita::ViewStack`] + [`libadwaita::ViewSwitcher`] whose tabs
//! are:
//!
//! - **Recent**: the live synchronization log. Each line is parsed with
//!   [`crate::ui::activity::parse_activity_line`] and rendered as a row with a
//!   level icon, so an entry such as "Synchronized with conflicts" has context.
//! - **Conflicts**: every `* (Nextcloud conflicted copy <date>).*` file found
//!   in the synchronized folder, one row per file with *Keep Local* and
//!   *Keep Remote* for all its copies, and *Open in Files* for each copy.
//!
//! The window never runs `nextcloudcmd`; it only scans the folder and performs
//! local file operations via [`crate::core::conflict_files`].
//!
//! # Log consumer
//!
//! The Python window subscribes to the real logger
//! (`logger.subscribe` + `logger.recent_lines`). The Rust log module
//! (`src/core/log.rs`) is being written by another subagent in parallel, so
//! this module defines a minimal local trait — [`RecentLog`] — as the single
//! integration point: the window reads recent lines through
//! `recent_lines(max)` and, because a getter is all we have for now, re-polls
//! it on a short timer to keep the Recent tab live. When the real logger
//! lands at merge time, the polling closure can be swapped for a push-style
//! subscription without touching the rest of the window.
//!
//! # Deviations from `conflict_resolver.py` (motivated)
//!
//! - **`RecentLog` trait + polling instead of `subscribe`**: see above. The
//!   poll redraws only when the joined line content actually changed.
//! - **`ToastOverlay` wraps the content**: the Python `_toast` looks up
//!   `get_ancestor(Adw.ToastOverlay)`, which is always `None` in a standalone
//!   `Adw.Window`, so its toasts never displayed. Here the toolbar sits inside
//!   a [`libadwaita::ToastOverlay`] and the toasts always show.
//! - **The window scans with the folder's [`ExclusionMatcher`]**: consistent
//!   with the rewrite's `find_conflicts` (the Python resolver passed no
//!   exclusions).
//! - **i18n**: user-visible strings go through [`t`] (Task 6.1); strings the
//!   catalog does not carry fall back to English. The pure activity parsing
//!   lives in [`crate::ui::activity`] and is imported here.

use std::cell::Cell;
use std::cell::RefCell;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::rc::Rc;

use gio::prelude::*;
use libadwaita::prelude::*;

use crate::core::conflict_files::{
    delete_for_good, describe_modified, discarded, find_conflicts, group_by_file, is_version, keep,
    survivor, system_trash, ConflictFile, Side,
};
use crate::core::exclusions::ExclusionMatcher;
use crate::ui::activity::{parse_activity_line, ActivityEntry};
use crate::util::i18n::t;

/// Translated window title, mirroring the Python
/// `_("Sync Activity and Conflicts")`.
pub fn window_title() -> &'static str {
    t("Sync Activity and Conflicts")
}
/// How many recent log lines are kept by the log consumer.
pub const RECENT_MAX_LINES: usize = 200;
/// How many recent lines are actually shown in the Recent tab.
pub const RECENT_VISIBLE_LINES: usize = 50;
/// Seconds between Recent-tab refreshes while polling the log getter.
pub const RECENT_POLL_SECONDS: u32 = 2;

/// Minimal consumer for the application log (see module docs: the real
/// integration with `src/core/log.rs` lands at merge time).
pub trait RecentLog {
    /// Return up to `max` most recent formatted log lines, oldest first.
    fn recent_lines(&self, max: usize) -> Vec<String>;
}

/// The application [`LogBuffer`](crate::core::log::LogBuffer) already exposes
/// the exact surface the Recent tab needs.
impl RecentLog for crate::core::log::LogBuffer {
    fn recent_lines(&self, max: usize) -> Vec<String> {
        crate::core::log::LogBuffer::recent_lines(self, max)
    }
}

/// The unified Sync Activity and Conflicts window.
pub struct ConflictResolverWindow {
    window: libadwaita::Window,
    // The widgets are kept alive by the window itself, but holding them here
    // also keeps the row handlers' captures trivially safe.
    _recent_list: gtk4::ListBox,
    _conflict_list: gtk4::ListBox,
    _deletion_list: gtk4::ListBox,
    _toast_overlay: libadwaita::ToastOverlay,
}

impl ConflictResolverWindow {
    /// Build the window (already wired, not yet shown). `local_root` is the
    /// synchronized folder to scan for conflicted copies, `matcher` the
    /// exclusion rules that apply to its files, and `scheduler` the folder
    /// scheduler driving the deletion-review tab (issue #118).
    pub fn new(
        application: &libadwaita::Application,
        local_root: impl AsRef<Path>,
        matcher: ExclusionMatcher,
        log: Rc<dyn RecentLog>,
        scheduler: Option<crate::core::scheduler::Scheduler>,
        on_close: Option<Rc<dyn Fn()>>,
    ) -> Self {
        let window = libadwaita::Window::builder()
            .title(window_title())
            .default_width(820)
            .default_height(600)
            .build();
        window.set_application(Some(application));

        let toast_overlay = libadwaita::ToastOverlay::new();
        let toolbar = libadwaita::ToolbarView::new();
        let header = gtk4::HeaderBar::new();
        toolbar.add_top_bar(&header);

        let switcher = libadwaita::ViewSwitcher::new();
        switcher.set_policy(libadwaita::ViewSwitcherPolicy::Wide);
        header.set_title_widget(Some(&switcher));

        let stack = libadwaita::ViewStack::new();

        // ---- Recent page ----------------------------------------------------
        let recent_box = gtk4::Box::builder()
            .orientation(gtk4::Orientation::Vertical)
            .spacing(8)
            .build();
        recent_box.set_margin_top(4);
        recent_box.set_margin_bottom(4);
        let recent_list = gtk4::ListBox::builder()
            .css_classes(["boxed-list"])
            .selection_mode(gtk4::SelectionMode::None)
            .build();
        let recent_scroller = gtk4::ScrolledWindow::builder().vexpand(true).build();
        recent_scroller.set_child(Some(&recent_list));
        recent_box.append(&clamp(&recent_scroller));
        let recent_page = stack.add_named(&recent_box, Some("recent"));
        recent_page.set_title(Some(t("Recent")));
        recent_page.set_icon_name(Some("io.github.gnacho.nextsync.tab-recent"));

        // ---- Conflicts page -------------------------------------------------
        let conflicts_box = gtk4::Box::builder()
            .orientation(gtk4::Orientation::Vertical)
            .spacing(8)
            .build();
        conflicts_box.set_margin_top(4);
        conflicts_box.set_margin_bottom(4);
        let empty_state = libadwaita::StatusPage::builder()
            .icon_name("io.github.gnacho.nextsync.activity-ok")
            .title(t("No Conflicts"))
            .description(t(
                "No Nextcloud conflicted copies were found in this folder.",
            ))
            .vexpand(true)
            .build();
        empty_state.set_visible(false);
        let conflict_list = gtk4::ListBox::builder()
            .css_classes(["boxed-list"])
            .selection_mode(gtk4::SelectionMode::None)
            .build();
        let conflict_scroller = gtk4::ScrolledWindow::builder().vexpand(true).build();
        conflict_scroller.set_child(Some(&conflict_list));
        // Bulk actions over the whole list (issue #77); kept hidden until a
        // scan finds conflicts.
        let bulk_bar = gtk4::Box::builder()
            .orientation(gtk4::Orientation::Horizontal)
            .spacing(8)
            .halign(gtk4::Align::End)
            .build();
        bulk_bar.set_visible(false);
        conflicts_box.append(&empty_state);
        conflicts_box.append(&clamp(&bulk_bar));
        conflicts_box.append(&clamp(&conflict_scroller));
        let conflicts_page = stack.add_named(&conflicts_box, Some("conflicts"));
        conflicts_page.set_title(Some(t("Conflicts")));
        conflicts_page.set_icon_name(Some("io.github.gnacho.nextsync.tab-conflicts"));

        // ---- Deletions page -------------------------------------------------
        let deletions_box = gtk4::Box::builder()
            .orientation(gtk4::Orientation::Vertical)
            .spacing(8)
            .build();
        deletions_box.set_margin_top(4);
        deletions_box.set_margin_bottom(4);
        let deletions_empty = libadwaita::StatusPage::builder()
            .icon_name("io.github.gnacho.nextsync.tab-deletions")
            .title(t("No deleted files to resolve"))
            .description(t(
                "The deletion guard has not flagged any files in this folder.",
            ))
            .vexpand(true)
            .build();
        let deletion_list = gtk4::ListBox::builder()
            .css_classes(["boxed-list"])
            .selection_mode(gtk4::SelectionMode::None)
            .build();
        let deletion_scroller = gtk4::ScrolledWindow::builder().vexpand(true).build();
        deletion_scroller.set_child(Some(&deletion_list));
        let deletion_clamp = clamp(&deletion_scroller);
        deletion_clamp.set_visible(false);
        let deletion_actions = gtk4::Box::builder()
            .orientation(gtk4::Orientation::Horizontal)
            .spacing(8)
            .halign(gtk4::Align::End)
            .build();
        deletion_actions.set_visible(false);
        let deletion_actions_clamp = clamp(&deletion_actions);
        deletions_box.append(&deletions_empty);
        deletions_box.append(&deletion_actions_clamp);
        deletions_box.append(&deletion_clamp);
        let deletions_page = stack.add_named(&deletions_box, Some("deletions"));
        deletions_page.set_title(Some(t("Deletions")));
        deletions_page.set_icon_name(Some("io.github.gnacho.nextsync.tab-deletions"));

        switcher.set_stack(Some(&stack));
        toolbar.set_content(Some(&stack));
        toast_overlay.set_child(Some(&toolbar));
        window.set_content(Some(&toast_overlay));

        // ---- Header actions -------------------------------------------------
        let refresh = gtk4::Button::builder()
            .label(t("Refresh"))
            .icon_name("view-refresh-symbolic")
            .build();
        header.pack_end(&refresh);

        // ---- Shared conflict reload target ----------------------------------
        let target = ReloadTarget {
            list: conflict_list.clone(),
            empty_state: empty_state.clone(),
            bulk_bar: bulk_bar.clone(),
            parent: window.upcast_ref::<gtk4::Widget>().clone(),
            local_root: local_root.as_ref().to_path_buf(),
            matcher: matcher.clone(),
            toast_overlay: toast_overlay.clone(),
            trash: Rc::new(system_trash),
        };
        wire_bulk_buttons(&bulk_bar, &target);
        let target_for_refresh = target.clone();
        refresh.connect_clicked(move |_| target_for_refresh.reload());
        target.reload();

        // ---- Deletion review tab --------------------------------------------
        let deletion_target = scheduler.map(|scheduler| {
            wire_deletion_actions(
                &deletion_actions,
                &deletions_empty,
                &deletion_list,
                &deletion_clamp,
                &deletion_actions_clamp,
                scheduler,
            )
        });
        if let Some(deletion_target) = &deletion_target {
            reload_deletions(deletion_target);
        }

        // ---- Live Recent via the log getter ---------------------------------
        let last_rendered: Rc<RefCell<String>> = Rc::new(RefCell::new(String::new()));
        let poll_list = recent_list.clone();
        let poll_log = log.clone();
        let poll_last = last_rendered.clone();
        reload_recent_if_changed(&poll_list, poll_log.as_ref(), &poll_last);

        let poll_shared: Rc<RefCell<Option<glib::SourceId>>> = Rc::new(RefCell::new(None));
        let poll_source = glib::timeout_add_seconds_local(RECENT_POLL_SECONDS, move || {
            reload_recent_if_changed(&poll_list, poll_log.as_ref(), &poll_last);
            glib::ControlFlow::Continue
        });
        *poll_shared.borrow_mut() = Some(poll_source);

        let on_close_shared = on_close.clone();
        let poll_shared_for_close = poll_shared.clone();
        window.connect_close_request(move |_| {
            // Stop the Recent poll and release its captures.
            if let Some(source) = poll_shared_for_close.borrow_mut().take() {
                source.remove();
            }
            if let Some(on_close) = &on_close_shared {
                on_close();
            }
            glib::Propagation::Proceed
        });

        Self {
            window,
            _recent_list: recent_list,
            _conflict_list: conflict_list,
            _deletion_list: deletion_list,
            _toast_overlay: toast_overlay,
        }
    }

    /// The underlying window, for presentation.
    pub fn window(&self) -> &libadwaita::Window {
        &self.window
    }

    /// Present the window.
    pub fn present(&self) {
        self.window.present();
    }
}

/// The widgets and inputs a conflict action needs to refresh the list after
/// mutating a file. Cloned into every row handler; no reference cycles (rows
/// are dropped when the list is rebuilt).
#[derive(Clone)]
struct ReloadTarget {
    list: gtk4::ListBox,
    empty_state: libadwaita::StatusPage,
    /// The bulk action bar, shown only while conflicts exist (issue #77).
    bulk_bar: gtk4::Box,
    /// The resolver window, parent of the bulk confirmation dialog.
    parent: gtk4::Widget,
    local_root: PathBuf,
    matcher: ExclusionMatcher,
    toast_overlay: libadwaita::ToastOverlay,
    trash: Trash,
}

/// How a discarded version is thrown away. Tests make it fail.
type Trash = Rc<dyn Fn(&Path) -> std::io::Result<()>>;

impl ReloadTarget {
    /// Rescan the folder and rebuild the Conflicts list.
    fn reload(&self) {
        reload_conflicts(self);
    }

    /// Show a toast on the window's overlay.
    fn toast(&self, message: impl AsRef<str>) {
        self.toast_overlay
            .add_toast(crate::ui::plain_toast(message.as_ref()));
    }
}

/// Wrap a widget in a `Clamp` so the boxed lists keep a uniform, centered
/// background instead of stretching white across a wide window (issue #118).
/// The cap is wide enough to use most of a 1440 px window and still keeps the
/// rows readable (issue #250).
fn clamp(child: &impl IsA<gtk4::Widget>) -> libadwaita::Clamp {
    let clamp = libadwaita::Clamp::builder()
        .maximum_size(1100)
        .tightening_threshold(600)
        .build();
    clamp.set_child(Some(child));
    clamp
}

/// The widgets driving the deletion-review tab (issue #118): the folder
/// scheduler plus the list, empty state and actions, cloned into the action
/// handlers.
#[derive(Clone)]
struct DeletionTarget {
    scheduler: crate::core::scheduler::Scheduler,
    list: gtk4::ListBox,
    empty_state: libadwaita::StatusPage,
    list_clamp: libadwaita::Clamp,
    actions_clamp: libadwaita::Clamp,
    approve_button: gtk4::Button,
    restore_button: gtk4::Button,
}

/// Wire the Approve/Restore actions of the deletion tab and return the target.
fn wire_deletion_actions(
    actions: &gtk4::Box,
    empty_state: &libadwaita::StatusPage,
    list: &gtk4::ListBox,
    list_clamp: &libadwaita::Clamp,
    actions_clamp: &libadwaita::Clamp,
    scheduler: crate::core::scheduler::Scheduler,
) -> DeletionTarget {
    let approve = gtk4::Button::builder()
        .label(t("Delete these files on the server too"))
        .css_classes(["suggested-action"])
        .build();
    let restore = gtk4::Button::builder()
        .label(t("Rescan the folder from the server"))
        .build();
    actions.append(&restore);
    actions.append(&approve);

    let target = DeletionTarget {
        scheduler,
        list: list.clone(),
        empty_state: empty_state.clone(),
        list_clamp: list_clamp.clone(),
        actions_clamp: actions_clamp.clone(),
        approve_button: approve.clone(),
        restore_button: restore.clone(),
    };

    let target_for_approve = target.clone();
    approve.connect_clicked(move |_| {
        target_for_approve.scheduler.approve_delete_once();
        reload_deletions(&target_for_approve);
    });
    let target_for_restore = target.clone();
    restore.connect_clicked(move |_| {
        target_for_restore.scheduler.restore_from_server();
        reload_deletions(&target_for_restore);
    });

    target
}

/// Rebuild the deletion-review tab from the folder's current deletion alert.
fn reload_deletions(target: &DeletionTarget) {
    // Issue #153: `GtkListBox` must be emptied with `remove_all()` (or
    // `remove(&child)`); unparenting children leaves them in the box's
    // internal children list, producing stale rows that crash GTK later
    // (SIGSEGV in widget-tree code during a rebuild, e.g. mid-sync).
    target.list.remove_all();
    let Some(alert) = target.scheduler.delete_alert() else {
        target.empty_state.set_visible(true);
        target.list_clamp.set_visible(false);
        target.actions_clamp.set_visible(false);
        return;
    };
    target.empty_state.set_visible(false);
    for path in &alert.missing_paths {
        let row = crate::ui::path_row(path);
        target.list.append(&row);
    }
    target.list_clamp.set_visible(true);
    target.approve_button.set_visible(alert.can_approve_once);
    target.restore_button.set_visible(true);
    target.actions_clamp.set_visible(true);
}

/// Wire the two bulk buttons: confirm with the real count, then resolve
/// every conflict in one pass and reload.
fn wire_bulk_buttons(bulk_bar: &gtk4::Box, target: &ReloadTarget) {
    let mut side_buttons = [
        (Side::Local, t("Keep Local for All")),
        (Side::Remote, t("Keep Remote for All")),
    ];
    for (side, label) in side_buttons.iter_mut() {
        let button = gtk4::Button::builder().label(*label).build();
        let target_for_bulk = target.clone();
        let side = *side;
        button.connect_clicked(move |_| confirm_bulk_resolve(&target_for_bulk, side));
        bulk_bar.append(&button);
    }
}

/// Ask for confirmation with the conflict count, then resolve them all.
fn confirm_bulk_resolve(target: &ReloadTarget, side: Side) {
    let conflicts = find_conflicts(&target.local_root, &target.matcher);
    if conflicts.is_empty() {
        return;
    }
    let count = conflicts.len();
    let (question, action, done) = match side {
        Side::Local => (
            t("Keep the local version of all {count} conflicted copy(ies)? The server versions go to the trash. If a file has several copies, only the newest one is kept."),
            t("Keep Local for All"),
            t("Kept the local version of {count} file(s)"),
        ),
        Side::Remote => (
            t("Keep the server version of all {count} conflicted copy(ies)? The conflicted copies, which hold your changes, go to the trash."),
            t("Keep Remote for All"),
            t("Kept the server version of {count} file(s)"),
        ),
    };
    let dialog = libadwaita::AlertDialog::new(
        Some(t("Resolve All Conflicts")),
        Some(question.replacen("{count}", &count.to_string(), 1).as_str()),
    );
    dialog.add_response("cancel", t("Cancel"));
    dialog.add_response("resolve", action);
    dialog.set_response_appearance("resolve", libadwaita::ResponseAppearance::Destructive);
    let target_for_apply = target.clone();
    dialog.connect_response(None, move |dialog, response| {
        if response != "resolve" {
            return;
        }
        dialog.close();
        let conflicts = find_conflicts(&target_for_apply.local_root, &target_for_apply.matcher);
        let (resolved, unresolved) = resolve(side, &conflicts, &*target_for_apply.trash);
        target_for_apply.toast(done.replacen("{count}", &resolved.to_string(), 1));
        if let Some(message) = unresolved {
            target_for_apply.toast(message);
        }
        target_for_apply.reload();
    });
    dialog.present(Some(&target.parent));
}

/// Resolve `conflicts` to `side`: how many files were resolved and, when some
/// were not, what to tell the person.
fn resolve(
    side: Side,
    conflicts: &[ConflictFile],
    trash: &dyn Fn(&Path) -> std::io::Result<()>,
) -> (usize, Option<String>) {
    let trash_failed = Cell::new(false);
    let watched = |path: &Path| trash(path).inspect_err(|_| trash_failed.set(true));
    let (resolved, failed) = keep(side, conflicts, &watched);
    let message = (failed > 0).then(|| {
        let message = if trash_failed.get() {
            t("Some files could not be moved to the trash. Nothing was deleted.")
        } else {
            t("Some conflicts could not be resolved. No file was permanently deleted.")
        };
        message.to_string()
    });
    (resolved, message)
}

/// Rebuild the Conflicts list from a fresh scan.
fn reload_conflicts(target: &ReloadTarget) {
    let (list, empty_state, bulk_bar, local_root, matcher) = (
        &target.list,
        &target.empty_state,
        &target.bulk_bar,
        &target.local_root,
        &target.matcher,
    );
    // Issue #153: use `remove_all()` (see `reload_deletions`); unparenting
    // leaves stale children in the ListBox's internal list and can crash GTK.
    list.remove_all();
    let conflicts = find_conflicts(local_root, matcher);
    if conflicts.is_empty() {
        empty_state.set_visible(true);
        bulk_bar.set_visible(false);
        return;
    }
    empty_state.set_visible(false);
    bulk_bar.set_visible(true);
    for copies in group_by_file(&conflicts) {
        list.append(&build_conflict_row(&copies, target));
    }
}

/// One row per conflicted file: warning icon, caption and the resolution
/// buttons stacked under the text, so long file names wrap or ellipsize and the
/// buttons stay on screen at any window width (issue #33). `copies` are all the
/// copies of the file, newest first.
fn build_conflict_row(copies: &[ConflictFile], target: &ReloadTarget) -> gtk4::ListBoxRow {
    let newest = &copies[0];
    let several = copies.len() > 1;
    let row = gtk4::ListBoxRow::new();
    let content = gtk4::Box::builder()
        .orientation(gtk4::Orientation::Vertical)
        .spacing(8)
        .build();
    content.set_margin_top(8);
    content.set_margin_bottom(8);
    content.set_margin_start(12);
    content.set_margin_end(12);

    let header = gtk4::Box::builder()
        .orientation(gtk4::Orientation::Horizontal)
        .spacing(10)
        .build();

    let icon = gtk4::Image::builder()
        .icon_name("io.github.gnacho.nextsync.conflict-warning")
        .pixel_size(24)
        .valign(gtk4::Align::Start)
        .build();
    header.append(&icon);

    let text = gtk4::Box::builder()
        .orientation(gtk4::Orientation::Vertical)
        .spacing(2)
        .hexpand(true)
        .build();
    let title = gtk4::Label::builder()
        .label(if several {
            &newest.original_name
        } else {
            newest.name()
        })
        .xalign(0.0)
        .wrap(true)
        .build();
    title.set_ellipsize(gtk4::pango::EllipsizeMode::End);
    let caption = if several {
        t("{count} conflicted copies. Keep Local uses the newest one.")
            .replace("{count}", &copies.len().to_string())
    } else {
        t("Original: {name} · {modified} · {size} bytes")
            .replace("{name}", &newest.original_name)
            .replace("{modified}", &describe_modified(newest.modified))
            .replace("{size}", &newest.size.to_string())
    };
    let subtitle = dim_label(&caption);
    text.append(&title);
    text.append(&subtitle);
    header.append(&text);
    content.append(&header);

    if several {
        for copy in copies {
            let line = gtk4::Box::builder()
                .orientation(gtk4::Orientation::Horizontal)
                .spacing(6)
                .build();
            let label = dim_label(
                &t("{name} · {modified} · {size} bytes")
                    .replace("{name}", copy.name())
                    .replace("{modified}", &describe_modified(copy.modified))
                    .replace("{size}", &copy.size.to_string()),
            );
            label.set_hexpand(true);
            label.set_ellipsize(gtk4::pango::EllipsizeMode::Middle);
            label.set_tooltip_text(Some(copy.name()));
            line.append(&label);
            line.append(&open_button(copy));
            content.append(&line);
        }
    }

    let actions = gtk4::Box::builder()
        .orientation(gtk4::Orientation::Horizontal)
        .spacing(6)
        .halign(gtk4::Align::End)
        .build();

    let keep_local_button = gtk4::Button::builder().label(t("Keep Local")).build();
    keep_local_button.set_tooltip_text(Some(if several {
        t("Keep your newest version. The server version and the older copies go to the trash.")
    } else {
        t("Keep your version, from the conflicted copy. The server version goes to the trash.")
    }));
    let keep_remote_button = gtk4::Button::builder()
        .label(t("Keep Remote"))
        .css_classes(["suggested-action"])
        .build();
    keep_remote_button.set_tooltip_text(Some(if several {
        t("Keep the server version. All the conflicted copies, with your changes, go to the trash.")
    } else {
        t("Keep the server version. The conflicted copy, with your changes, goes to the trash.")
    }));
    for (side, button) in [
        (Side::Local, keep_local_button),
        (Side::Remote, keep_remote_button),
    ] {
        let shown = copies.to_vec();
        let target = target.clone();
        button.connect_clicked(move |_| resolve_file(side, &shown, &target));
        actions.append(&button);
    }
    if !several {
        actions.append(&open_button(newest));
    }

    content.append(&actions);
    row.set_child(Some(&content));
    row
}

fn dim_label(text: &str) -> gtk4::Label {
    let label = gtk4::Label::builder()
        .label(text)
        .xalign(0.0)
        .css_classes(["dim-label"])
        .wrap(true)
        .build();
    label.set_ellipsize(gtk4::pango::EllipsizeMode::End);
    label
}

fn open_button(copy: &ConflictFile) -> gtk4::Button {
    let path = copy.path.clone();
    let button = gtk4::Button::builder().icon_name("folder-symbolic").build();
    button.set_tooltip_text(Some(t("Open in Files")));
    button.connect_clicked(move |button| {
        let window = crate::ui::open::window_of(button);
        crate::ui::open::open_path(window.as_ref(), &path);
    });
    button
}

/// The copies of the file `shown` stands for, as they are on disk now. `None`
/// when they are no longer the ones on screen.
fn still_shown(shown: &[ConflictFile], target: &ReloadTarget) -> Option<Vec<ConflictFile>> {
    let mut found = find_conflicts(&target.local_root, &target.matcher);
    found.retain(|conflict| conflict.original_path == shown[0].original_path);
    let now = group_by_file(&found).pop()?;
    let paths = |copies: &[ConflictFile]| -> Vec<PathBuf> {
        copies.iter().map(|copy| copy.path.clone()).collect()
    };
    (paths(&now) == paths(shown)).then_some(now)
}

/// A button of one row: resolve every copy of its file.
fn resolve_file(side: Side, shown: &[ConflictFile], target: &ReloadTarget) {
    let Some(copies) = still_shown(shown, target) else {
        target.toast(t("These files changed. Check the list and try again."));
        target.reload();
        return;
    };
    let trash_failed = Cell::new(false);
    let watched = |path: &Path| (target.trash)(path).inspect_err(|_| trash_failed.set(true));
    let (_, failed) = keep(side, &copies, &watched);
    target.reload();
    if failed == 0 {
        target.toast(kept_message(side, &copies[0].original_name));
    } else if trash_failed.get() {
        offer_deletion(side, &copies[0], target);
    } else {
        target.toast(t(
            "Some conflicts could not be resolved. No file was permanently deleted.",
        ));
    }
}

fn kept_message(side: Side, name: &str) -> String {
    match side {
        Side::Local => t("Kept local version of {name}"),
        Side::Remote => t("Kept remote version of {name}"),
    }
    .replace("{name}", name)
}

/// A file as it was when the person was asked.
/// Inode and change time tell apart a file swapped in with the same size and
/// modification time.
type Snapshot = (PathBuf, u64, u64, i64, i64);

fn snapshot(path: PathBuf) -> Option<Snapshot> {
    let metadata = std::fs::symlink_metadata(&path).ok()?;
    Some((
        path,
        metadata.len(),
        metadata.ino(),
        metadata.ctime(),
        metadata.ctime_nsec(),
    ))
}

/// What keeping `side` would delete.
fn doomed(side: Side, copies: &[ConflictFile]) -> Vec<Snapshot> {
    discarded(side, copies)
        .into_iter()
        .filter_map(snapshot)
        .collect()
}

/// The version that keeping `side` would leave, when there is one.
fn surviving(side: Side, copies: &[ConflictFile]) -> Option<Snapshot> {
    survivor(side, copies)
        .filter(|path| is_version(path))
        .and_then(|path| snapshot(path.to_path_buf()))
}

/// The trash is not available (issue #424): ask before deleting what keeping
/// `side` throws away. Cancel is the default and what Escape does.
/// `newest` is the newest copy the person pressed the button on.
fn offer_deletion(side: Side, newest: &ConflictFile, target: &ReloadTarget) {
    let original = newest.original_path.as_path();
    let mut found = find_conflicts(&target.local_root, &target.matcher);
    found.retain(|conflict| conflict.original_path == original);
    let Some(copies) = group_by_file(&found).pop() else {
        return;
    };
    if side == Side::Local && copies[0].path != newest.path {
        target.toast(t("These files changed. Check the list and try again."));
        return;
    }
    let Some(stays) = surviving(side, &copies) else {
        target.toast(match side {
            Side::Local => t("These files changed. Check the list and try again.").to_string(),
            Side::Remote => {
                t("The server version of {name} is not in this folder. Nothing was deleted permanently.")
                    .replace("{name}", &newest.original_name)
            }
        });
        return;
    };
    let asked = doomed(side, &copies);
    if asked.is_empty() {
        target.toast(t(
            "Some conflicts could not be resolved. No file was permanently deleted.",
        ));
        return;
    }
    let question = match side {
        Side::Local => t("The trash cannot be used for {name}. To keep your version, these {count} file(s) must be deleted permanently. This cannot be undone."),
        Side::Remote => t("The trash cannot be used for {name}. To keep the server version, these {count} conflicted copy(ies), which hold your changes, must be deleted permanently. This cannot be undone."),
    };
    let mut body = question
        .replace("{count}", &asked.len().to_string())
        .replace("{name}", &copies[0].original_name);
    body.push('\n');
    for (path, ..) in &asked {
        let name = path
            .strip_prefix(&target.local_root)
            .unwrap_or(path)
            .display()
            .to_string();
        body.push('\n');
        if path == original {
            body.push_str(&t("{name} (server version)").replace("{name}", &name));
        } else {
            body.push_str(&name);
        }
    }

    let dialog = libadwaita::AlertDialog::new(Some(t("Delete Permanently?")), Some(&body));
    dialog.add_response("cancel", t("Cancel"));
    dialog.add_response("delete", t("Delete Permanently"));
    dialog.set_response_appearance("delete", libadwaita::ResponseAppearance::Destructive);
    dialog.set_default_response(Some("cancel"));
    dialog.set_close_response("cancel");
    let target_for_answer = target.clone();
    dialog.connect_response(None, move |_, response| {
        if response == "delete" {
            delete_and_keep(side, &copies, &asked, &stays, &target_for_answer);
        }
    });
    dialog.present(Some(&target.parent));
    // A narrow dialog stacks the buttons with Delete on top and focuses that
    // one, so Enter would delete.
    if let Some(cancel) = button_labelled(dialog.upcast_ref(), t("Cancel")) {
        dialog.set_focus(Some(&cancel));
    }
}

fn button_labelled(widget: &gtk4::Widget, label: &str) -> Option<gtk4::Button> {
    if let Some(button) = widget.downcast_ref::<gtk4::Button>() {
        if button.label().as_deref() == Some(label) {
            return Some(button.clone());
        }
    }
    std::iter::successors(widget.first_child(), |child| child.next_sibling())
        .find_map(|child| button_labelled(&child, label))
}

/// The confirmed deletion. Nothing happens unless the files to delete and the
/// one that stays are still the ones the person was asked about.
fn delete_and_keep(
    side: Side,
    shown: &[ConflictFile],
    asked: &[Snapshot],
    stays: &Snapshot,
    target: &ReloadTarget,
) {
    let unchanged = |now: &Vec<ConflictFile>| {
        doomed(side, now) == asked && surviving(side, now).as_ref() == Some(stays)
    };
    let Some(copies) = still_shown(shown, target).filter(unchanged) else {
        target.toast(t("These files changed. Check the list and try again."));
        target.reload();
        return;
    };
    let delete = |path: &Path| {
        if !asked.iter().any(|(confirmed, ..)| confirmed == path) {
            return (target.trash)(path);
        }
        delete_for_good(path, &stays.0, &copies[0].original_path, &*target.trash)
    };
    let (_, failed) = keep(side, &copies, &delete);
    target.reload();
    if failed == 0 {
        target.toast(kept_message(side, &copies[0].original_name));
    } else {
        target.toast(t("Some files could not be deleted. Check the list."));
    }
}

/// Render the Recent list only when the underlying log content changed.
fn reload_recent_if_changed(
    list: &gtk4::ListBox,
    log: &dyn RecentLog,
    last_rendered: &RefCell<String>,
) {
    let lines = log.recent_lines(RECENT_MAX_LINES);
    let joined = lines.join("\n");
    if *last_rendered.borrow() == joined {
        return;
    }
    *last_rendered.borrow_mut() = joined;
    rebuild_recent(list, &lines);
}

/// Rebuild the Recent list from the parsed log lines.
fn rebuild_recent(list: &gtk4::ListBox, lines: &[String]) {
    // Issue #153: use `remove_all()` (see `reload_deletions`); unparenting
    // leaves stale children in the ListBox's internal list and can crash GTK.
    list.remove_all();
    let start = lines.len().saturating_sub(RECENT_VISIBLE_LINES);
    for line in lines.iter().skip(start) {
        list.append(&recent_row(&parse_activity_line(line)));
    }
}

/// One Recent row: level icon + message using the available width.
fn recent_row(entry: &ActivityEntry) -> gtk4::ListBoxRow {
    let row = gtk4::ListBoxRow::builder()
        .activatable(false)
        .selectable(false)
        .build();
    let content = gtk4::Box::builder()
        .orientation(gtk4::Orientation::Horizontal)
        .spacing(10)
        .build();
    content.set_margin_top(7);
    content.set_margin_bottom(7);
    content.set_margin_start(12);
    content.set_margin_end(12);
    let icon = gtk4::Image::builder()
        .icon_name(&entry.icon_name)
        .pixel_size(16)
        .valign(gtk4::Align::Start)
        .build();
    content.append(&icon);
    let label = gtk4::Label::builder()
        .label(&entry.message)
        .xalign(0.0)
        .hexpand(true)
        .wrap(true)
        .build();
    label.set_ellipsize(gtk4::pango::EllipsizeMode::End);
    label.set_tooltip_text(Some(&entry.message));
    content.append(&label);
    row.set_child(Some(&content));
    row
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ui::test_helpers::pump_until;
    use crate::util::i18n::{reset_locale, set_locale, Locale};

    #[test]
    fn a_failing_trash_is_named_as_the_reason() {
        set_locale(Locale::English);
        let dir = tempfile::tempdir().expect("tempdir");
        let copy = "a (Nextcloud conflicted copy 2026-08-11 09-30-00).txt";
        std::fs::write(dir.path().join(copy), "mine").expect("write");
        std::fs::write(dir.path().join("a.txt"), "server").expect("write");
        let found = find_conflicts(
            dir.path(),
            &ExclusionMatcher::new(Vec::<String>::new(), true),
        );
        let broken = |_: &Path| Err(std::io::ErrorKind::Unsupported.into());
        let (resolved, message) = resolve(Side::Local, &found, &broken);
        assert_eq!(resolved, 0);
        assert_eq!(
            message.as_deref(),
            Some("Some files could not be moved to the trash. Nothing was deleted.")
        );
        reset_locale();
    }

    const NEWEST_FIRST: [&str; 3] = ["newest", "middle", "oldest"];

    /// `notes.txt`, holding the server version, and `copies` conflicted copies.
    fn conflicted(copies: usize) -> tempfile::TempDir {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("notes.txt"), "server").unwrap();
        for (age, content) in NEWEST_FIRST.iter().take(copies).enumerate() {
            let path = dir.path().join(copy_name(age));
            std::fs::write(&path, content).unwrap();
            let modified = std::time::UNIX_EPOCH
                + std::time::Duration::from_secs(1_700_000_000 - 1000 * age as u64);
            std::fs::File::options()
                .write(true)
                .open(&path)
                .unwrap()
                .set_modified(modified)
                .unwrap();
        }
        dir
    }

    fn copy_name(age: usize) -> String {
        format!("notes (Nextcloud conflicted copy 2026-08-1{}).txt", 9 - age)
    }

    /// Every file in `dir`, by content.
    fn contents(dir: &Path) -> Vec<String> {
        let mut found: Vec<_> = std::fs::read_dir(dir)
            .unwrap()
            .map(|entry| std::fs::read_to_string(entry.unwrap().path()).unwrap())
            .collect();
        found.sort();
        found
    }

    fn sorted(names: &[&str]) -> Vec<String> {
        let mut names: Vec<_> = names.iter().map(ToString::to_string).collect();
        names.sort();
        names
    }

    fn trash_into(bin: &Path) -> Trash {
        let bin = bin.to_path_buf();
        Rc::new(move |path: &Path| std::fs::rename(path, bin.join(path.file_name().unwrap())))
    }

    fn no_trash() -> Trash {
        Rc::new(|_: &Path| Err(std::io::ErrorKind::Unsupported.into()))
    }

    /// The Conflicts list of `root`, in a window of its own.
    fn conflicts_window(root: &Path, trash: Trash) -> (libadwaita::Window, ReloadTarget) {
        let window = libadwaita::Window::new();
        let list = gtk4::ListBox::new();
        let toast_overlay = libadwaita::ToastOverlay::new();
        toast_overlay.set_child(Some(&list));
        window.set_content(Some(&toast_overlay));
        let target = ReloadTarget {
            list,
            empty_state: libadwaita::StatusPage::new(),
            bulk_bar: gtk4::Box::new(gtk4::Orientation::Horizontal, 0),
            parent: window.clone().upcast(),
            local_root: root.to_path_buf(),
            matcher: ExclusionMatcher::defaults(),
            toast_overlay,
            trash,
        };
        window.present();
        target.reload();
        (window, target)
    }

    fn row_count(target: &ReloadTarget) -> usize {
        std::iter::successors(target.list.first_child(), |row| row.next_sibling()).count()
    }

    fn buttons(widget: &gtk4::Widget, out: &mut Vec<gtk4::Button>) {
        if let Ok(button) = widget.clone().downcast::<gtk4::Button>() {
            out.push(button);
        }
        let mut child = widget.first_child();
        while let Some(widget) = child {
            buttons(&widget, out);
            child = widget.next_sibling();
        }
    }

    /// Press the button `label` of the first row.
    fn press(target: &ReloadTarget, label: &str) {
        let mut found = Vec::new();
        buttons(
            target.list.first_child().expect("a row").upcast_ref(),
            &mut found,
        );
        found
            .iter()
            .find(|button| button.label().as_deref() == Some(label))
            .expect(label)
            .emit_clicked();
    }

    fn asked(window: &libadwaita::Window) -> Option<libadwaita::AlertDialog> {
        window.visible_dialog()?.downcast().ok()
    }

    fn answer(dialog: &libadwaita::AlertDialog, response: &str) {
        dialog.emit_by_name::<()>("response", &[&response]);
        dialog.force_close();
    }

    /// Issue #480.
    #[test]
    fn a_row_stands_for_every_copy_of_its_file() {
        crate::ui::test_helpers::gtk_smoke(|| {
            set_locale(Locale::English);
            for copies in 1..=3 {
                for (label, kept) in [("Keep Local", "newest"), ("Keep Remote", "server")] {
                    let dir = conflicted(copies);
                    let bin = tempfile::tempdir().unwrap();
                    let (window, target) = conflicts_window(dir.path(), trash_into(bin.path()));
                    assert_eq!(row_count(&target), 1, "{copies} copies");

                    press(&target, label);

                    assert_eq!(contents(dir.path()), [kept], "{copies} copies, {label}");
                    // Everything else went to the trash, so nothing was lost.
                    let mut all = contents(bin.path());
                    all.push(kept.to_string());
                    all.sort();
                    let mut before = NEWEST_FIRST[..copies].to_vec();
                    before.push("server");
                    assert_eq!(all, sorted(&before), "{copies} copies, {label}");
                    assert_eq!(row_count(&target), 0);
                    window.close();
                }
            }
            reset_locale();
        });
    }

    /// Issue #480: the tooltips keep naming the server version, so a partial
    /// result must not replace it.
    #[test]
    fn keep_local_leaves_the_server_version_when_an_older_copy_stays() {
        crate::ui::test_helpers::gtk_smoke(|| {
            set_locale(Locale::English);
            let dir = conflicted(3);
            let bin = tempfile::tempdir().unwrap();
            let moved = trash_into(bin.path());
            let stuck = dir.path().join(copy_name(2));
            let trash: Trash = Rc::new(move |path: &Path| {
                if path == stuck {
                    return Err(std::io::ErrorKind::PermissionDenied.into());
                }
                moved(path)
            });
            let (window, target) = conflicts_window(dir.path(), trash);

            press(&target, "Keep Local");

            assert_eq!(
                std::fs::read_to_string(dir.path().join("notes.txt")).unwrap(),
                "server"
            );
            assert_eq!(
                contents(dir.path()),
                sorted(&["server", "newest", "oldest"])
            );
            window.close();
            reset_locale();
        });
    }

    /// Issue #424.
    #[test]
    fn without_a_trash_deleting_for_good_is_asked_first() {
        crate::ui::test_helpers::gtk_smoke(|| {
            set_locale(Locale::English);
            for copies in [1, 3] {
                for (label, kept) in [("Keep Local", "newest"), ("Keep Remote", "server")] {
                    let dir = conflicted(copies);
                    let (window, target) = conflicts_window(dir.path(), no_trash());
                    let before = contents(dir.path());

                    press(&target, label);

                    let dialog = asked(&window).expect("a confirmation");
                    assert_eq!(contents(dir.path()), before, "nothing before the answer");
                    assert_eq!(dialog.default_response().as_deref(), Some("cancel"));
                    assert_eq!(dialog.close_response(), "cancel");
                    assert_eq!(
                        dialog.response_appearance("delete"),
                        libadwaita::ResponseAppearance::Destructive
                    );
                    let body = dialog.body().to_string();
                    let local = label == "Keep Local";
                    assert_eq!(body.contains("notes.txt (server version)"), local, "{body}");
                    assert!(body.contains("notes.txt"), "{body}");
                    for age in 0..copies {
                        let discarded = !local || age > 0;
                        assert_eq!(body.contains(&copy_name(age)), discarded, "{body}");
                    }
                    assert!(body.contains(&format!("these {copies} ")), "{body}");

                    // Enter presses the focused button.
                    pump_until(|| gtk4::prelude::RootExt::focus(&window).is_some());
                    let focused = gtk4::prelude::RootExt::focus(&window)
                        .and_then(|widget| widget.downcast::<gtk4::Button>().ok())
                        .expect("a focused button");
                    assert_eq!(focused.label().as_deref(), Some("Cancel"));
                    focused.emit_clicked();
                    assert_eq!(contents(dir.path()), before, "Enter");

                    press(&target, label);
                    let dialog = asked(&window).expect("asked again");
                    // Escape.
                    assert!(dialog.close());
                    assert_eq!(contents(dir.path()), before, "cancelled");
                    assert_eq!(row_count(&target), 1);

                    press(&target, label);
                    answer(&asked(&window).expect("asked again"), "delete");
                    assert_eq!(contents(dir.path()), [kept], "{copies} copies, {label}");
                    assert_eq!(row_count(&target), 0);
                    window.close();
                }
            }
            reset_locale();
        });
    }

    #[test]
    fn a_row_does_not_act_on_a_copy_it_never_showed() {
        crate::ui::test_helpers::gtk_smoke(|| {
            set_locale(Locale::English);
            for label in ["Keep Local", "Keep Remote"] {
                let dir = conflicted(1);
                let bin = tempfile::tempdir().unwrap();
                let (window, target) = conflicts_window(dir.path(), trash_into(bin.path()));
                std::fs::write(dir.path().join(copy_name(1)), "unseen").unwrap();
                let before = contents(dir.path());

                let mut shown = Vec::new();
                buttons(target.list.first_child().unwrap().upcast_ref(), &mut shown);
                shown
                    .iter()
                    .find(|button| button.label().as_deref() == Some(label))
                    .unwrap()
                    .emit_clicked();

                assert_eq!(contents(dir.path()), before, "{label}");
                window.close();
            }
            reset_locale();
        });
    }

    /// Issue #424: what was confirmed is what gets deleted.
    #[test]
    fn a_file_that_changes_while_asking_is_not_deleted() {
        crate::ui::test_helpers::gtk_smoke(|| {
            set_locale(Locale::English);
            for (label, changed) in [
                ("Keep Local", "notes.txt".to_string()),
                ("Keep Local", copy_name(1)),
                ("Keep Remote", copy_name(0)),
                ("Keep Remote", "notes.txt".to_string()),
                (
                    "Keep Remote",
                    "notes (Nextcloud conflicted copy 2026-08-20).txt".to_string(),
                ),
            ] {
                let dir = conflicted(2);
                let (window, target) = conflicts_window(dir.path(), no_trash());
                press(&target, label);
                let dialog = asked(&window).expect("a confirmation");
                std::fs::write(dir.path().join(&changed), "edited meanwhile").unwrap();
                let before = contents(dir.path());

                answer(&dialog, "delete");

                assert_eq!(contents(dir.path()), before, "{label}, {changed}");
                window.close();
            }
            reset_locale();
        });
    }

    /// Put something that is not a version of the file where `path` was.
    fn spoil(path: &Path, how: &str) {
        std::fs::remove_file(path).unwrap();
        match how {
            "a symlink" => std::os::unix::fs::symlink("/dev/null", path).unwrap(),
            "a folder" => std::fs::create_dir(path).unwrap(),
            _ => {}
        }
    }

    /// The names and contents of the regular files in `dir`.
    fn files(dir: &Path) -> Vec<(std::ffi::OsString, String)> {
        let mut found: Vec<_> = std::fs::read_dir(dir)
            .unwrap()
            .map(Result::unwrap)
            .filter(|entry| entry.file_type().unwrap().is_file())
            .map(|entry| {
                let content = std::fs::read_to_string(entry.path()).unwrap();
                (entry.file_name(), content)
            })
            .collect();
        found.sort();
        found
    }

    const NOT_A_VERSION: [&str; 3] = ["missing", "a symlink", "a folder"];

    /// Issue #424: while the engine downloads it, or after someone removed it,
    /// there is no server version and the copies are all that is left.
    #[test]
    fn nothing_is_deleted_for_good_without_the_server_version() {
        crate::ui::test_helpers::gtk_smoke(|| {
            set_locale(Locale::English);
            for copies in 1..=3 {
                for how in NOT_A_VERSION {
                    for asking in [false, true] {
                        let case = format!("{copies} copies, {how}, while asking: {asking}");
                        let dir = conflicted(copies);
                        let (window, target) = conflicts_window(dir.path(), no_trash());
                        if !asking {
                            spoil(&dir.path().join("notes.txt"), how);
                        }
                        press(&target, "Keep Remote");
                        let dialog = asked(&window);
                        assert_eq!(dialog.is_some(), asking, "{case}");
                        if !asking {
                            let shown = crate::ui::test_helpers::label_texts(
                                target.toast_overlay.upcast_ref(),
                            );
                            let said = "The server version of notes.txt is not in this folder. \
                                        Nothing was deleted permanently.";
                            assert!(shown.iter().any(|text| text == said), "{case}: {shown:?}");
                        }
                        if asking {
                            spoil(&dir.path().join("notes.txt"), how);
                        }
                        let before = files(dir.path());
                        if let Some(dialog) = dialog {
                            answer(&dialog, "delete");
                        }
                        assert_eq!(files(dir.path()), before, "{case}");
                        assert_eq!(before.len(), copies, "{case}");
                        assert_eq!(row_count(&target), 1, "{case}");
                        window.close();
                    }
                }
            }
            reset_locale();
        });
    }

    /// Issue #424: the same for the copy that keeping the local side leaves.
    #[test]
    fn nothing_is_deleted_for_good_without_the_copy_to_keep() {
        crate::ui::test_helpers::gtk_smoke(|| {
            set_locale(Locale::English);
            for copies in 1..=3 {
                for how in NOT_A_VERSION {
                    let dir = conflicted(copies);
                    let (window, target) = conflicts_window(dir.path(), no_trash());
                    press(&target, "Keep Local");
                    let dialog = asked(&window).expect("a confirmation");
                    spoil(&dir.path().join(copy_name(0)), how);
                    let before = files(dir.path());

                    answer(&dialog, "delete");

                    assert_eq!(files(dir.path()), before, "{copies} copies, {how}");
                    assert_eq!(before.len(), copies, "{copies} copies, {how}");
                    window.close();
                }
            }
            reset_locale();
        });
    }

    /// Issue #424: an older copy must not be kept in place of the one shown as
    /// the newest.
    #[test]
    fn losing_the_newest_copy_as_the_trash_fails_asks_nothing() {
        crate::ui::test_helpers::gtk_smoke(|| {
            set_locale(Locale::English);
            let dir = conflicted(3);
            let newest = dir.path().join(copy_name(0));
            let trash: Trash = Rc::new(move |_: &Path| {
                let _ = std::fs::remove_file(&newest);
                Err(std::io::ErrorKind::Unsupported.into())
            });
            let (window, target) = conflicts_window(dir.path(), trash);

            press(&target, "Keep Local");

            assert!(asked(&window).is_none());
            assert_eq!(
                contents(dir.path()),
                sorted(&["server", "middle", "oldest"])
            );
            window.close();
            reset_locale();
        });
    }

    /// Issue #424: same name, size and time, but not the file that was named.
    #[test]
    fn a_file_swapped_for_one_that_looks_the_same_is_not_deleted() {
        crate::ui::test_helpers::gtk_smoke(|| {
            set_locale(Locale::English);
            for (label, swapped) in [
                ("Keep Local", "notes.txt".to_string()),
                ("Keep Remote", copy_name(0)),
            ] {
                let dir = conflicted(2);
                let (window, target) = conflicts_window(dir.path(), no_trash());
                press(&target, label);
                let dialog = asked(&window).expect("a confirmation");
                let path = dir.path().join(&swapped);
                let old = std::fs::metadata(&path).unwrap();
                let other = dir.path().join("other");
                std::fs::write(&other, "x".repeat(old.len() as usize)).unwrap();
                std::fs::File::options()
                    .write(true)
                    .open(&other)
                    .unwrap()
                    .set_modified(old.modified().unwrap())
                    .unwrap();
                std::fs::rename(&other, &path).unwrap();
                let before = contents(dir.path());

                answer(&dialog, "delete");

                assert_eq!(contents(dir.path()), before, "{label}");
                window.close();
            }
            reset_locale();
        });
    }

    /// Issue #424: a file nobody was asked about is not written over.
    #[test]
    fn a_working_file_that_appears_while_deleting_is_left_alone() {
        crate::ui::test_helpers::gtk_smoke(|| {
            set_locale(Locale::English);
            let dir = conflicted(2);
            let working = dir.path().join("notes.txt");
            std::fs::remove_file(&working).unwrap();
            let confirmed = Rc::new(Cell::new(false));
            let trash: Trash = {
                let (confirmed, working) = (confirmed.clone(), working.clone());
                Rc::new(move |_: &Path| {
                    if confirmed.get() && !working.exists() {
                        std::fs::write(&working, "arrived").unwrap();
                    }
                    Err(std::io::ErrorKind::Unsupported.into())
                })
            };
            let (window, target) = conflicts_window(dir.path(), trash);
            press(&target, "Keep Local");
            let dialog = asked(&window).expect("a confirmation");
            confirmed.set(true);

            answer(&dialog, "delete");

            assert_eq!(std::fs::read_to_string(&working).unwrap(), "arrived");
            assert_eq!(contents(dir.path()), sorted(&["arrived", "newest"]));
            window.close();
            reset_locale();
        });
    }

    /// Issue #424: a question that names no file is not asked.
    #[test]
    fn a_working_file_that_vanishes_as_the_trash_fails_asks_nothing() {
        crate::ui::test_helpers::gtk_smoke(|| {
            set_locale(Locale::English);
            let dir = conflicted(1);
            let trash: Trash = Rc::new(|path: &Path| {
                std::fs::remove_file(path).unwrap();
                Err(std::io::ErrorKind::NotFound.into())
            });
            let (window, target) = conflicts_window(dir.path(), trash);

            press(&target, "Keep Local");

            assert!(asked(&window).is_none());
            let shown = crate::ui::test_helpers::label_texts(target.toast_overlay.upcast_ref());
            assert!(
                shown.iter().any(|text| text
                    == "Some conflicts could not be resolved. No file was permanently deleted."),
                "{shown:?}"
            );
            assert_eq!(row_count(&target), 1);
            assert_eq!(contents(dir.path()), ["newest"]);
            window.close();
            reset_locale();
        });
    }

    /// Issue #424: only a failing trash leads to the question.
    #[test]
    fn a_failure_that_is_not_the_trash_asks_nothing() {
        crate::ui::test_helpers::gtk_smoke(|| {
            set_locale(Locale::English);
            let dir = conflicted(2);
            std::fs::remove_file(dir.path().join("notes.txt")).unwrap();
            std::fs::create_dir(dir.path().join("notes.txt")).unwrap();
            let (window, target) = conflicts_window(dir.path(), no_trash());

            press(&target, "Keep Local");

            assert!(asked(&window).is_none());
            assert_eq!(row_count(&target), 1);
            window.close();
            reset_locale();
        });
    }

    struct FakeLog(Vec<String>);

    impl RecentLog for FakeLog {
        fn recent_lines(&self, max: usize) -> Vec<String> {
            self.0.iter().rev().take(max).rev().cloned().collect()
        }
    }

    fn find_by_tooltip(widget: &gtk4::Widget, tooltip: &str) -> Option<gtk4::Button> {
        if let Ok(button) = widget.clone().downcast::<gtk4::Button>() {
            if button.tooltip_text().as_deref() == Some(tooltip) {
                return Some(button);
            }
        }
        let mut child = widget.first_child();
        while let Some(widget) = child {
            if let Some(button) = find_by_tooltip(&widget, tooltip) {
                return Some(button);
            }
            child = widget.next_sibling();
        }
        None
    }

    /// Issue #468.
    #[test]
    fn open_in_files_passes_the_resolver_window() {
        crate::ui::test_helpers::gtk_smoke(|| {
            set_locale(Locale::English);
            let app = libadwaita::Application::builder()
                .application_id("io.github.gnacho.nextsync")
                .build();
            let dir = tempfile::tempdir().unwrap();
            let copy = dir
                .path()
                .join("notes (conflicted copy 2026-01-01 120000).txt");
            std::fs::write(&copy, "x").unwrap();
            let window = ConflictResolverWindow::new(
                &app,
                dir.path(),
                ExclusionMatcher::defaults(),
                Rc::new(FakeLog(Vec::new())),
                None,
                None,
            );
            let button = find_by_tooltip(window.window().upcast_ref(), "Open in Files")
                .expect("the copy is listed");
            crate::ui::open::recorded::take();

            button.emit_clicked();

            let opened = crate::ui::open::recorded::take();
            assert_eq!(
                opened,
                vec![(
                    gio::File::for_path(&copy).uri().to_string(),
                    Some(window.window().clone().upcast())
                )]
            );
            window.window().close();
            reset_locale();
        });
    }

    #[test]
    fn window_constants_are_stable() {
        set_locale(Locale::English);
        assert_eq!(window_title(), "Sync Activity and Conflicts");
        assert_eq!(RECENT_MAX_LINES, 200);
        assert_eq!(RECENT_VISIBLE_LINES, 50);
        reset_locale();
    }

    #[test]
    fn window_title_translates_to_spanish() {
        set_locale(Locale::Spanish);
        assert_eq!(window_title(), "Actividad y conflictos de sincronización");
        reset_locale();
    }

    #[test]
    fn window_construction_and_recent_rendering_smoke() {
        crate::ui::test_helpers::gtk_smoke(|| {
            set_locale(Locale::English);
            let app = libadwaita::Application::builder()
                .application_id("io.github.gnacho.nextsync")
                .build();
            let dir = tempfile::tempdir().unwrap();
            let matcher = ExclusionMatcher::defaults();
            let log = Rc::new(FakeLog(vec![
                "2026-08-07 14:12:41 INFO    Synchronization completed successfully.".to_string(),
            ]));
            let window = ConflictResolverWindow::new(&app, dir.path(), matcher, log, None, None);
            assert_eq!(
                window.window().title().unwrap_or_default().to_string(),
                window_title()
            );
            // The Recent tab already rendered the fake log line.
            assert!(window._recent_list.first_child().is_some());
            // No conflicted copies were found in the empty temp folder.
            assert!(!window._conflict_list.first_child().is_some());
            reset_locale();
        });
    }

    /// Issue #153: rebuilding the Recent list must drop the previous rows
    /// (via `remove_all`, not `unparent`) so no stale children linger.
    #[test]
    fn rebuild_recent_replaces_the_rows_cleanly() {
        crate::ui::test_helpers::gtk_smoke(|| {
            let list = gtk4::ListBox::new();
            rebuild_recent(
                &list,
                &[
                    "2026-08-07 14:12:41 INFO    A.".to_string(),
                    "2026-08-07 14:13:41 INFO    B.".to_string(),
                    "2026-08-07 14:14:41 INFO    C.".to_string(),
                    "2026-08-07 14:15:41 INFO    D.".to_string(),
                ],
            );
            assert!(list.first_child().is_some(), "the list should be populated");
            // Rebuild with a single line: the previous rows must be gone.
            rebuild_recent(&list, &["2026-08-07 15:00:00 INFO    E.".to_string()]);
            let mut count = 0;
            let mut child = list.first_child();
            while let Some(row) = child {
                count += 1;
                child = row.next_sibling();
            }
            assert_eq!(count, 1, "only the new row must remain");
        });
    }
}
