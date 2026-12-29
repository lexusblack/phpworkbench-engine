use crate::focus_follows_mouse::FocusFollowsMouse as _;
use crate::persistence::model::DockData;
use crate::status_bar::HideStatusItem;
use crate::{DraggedDock, Event, FocusFollowsMouse, ModalLayer, Pane, WorkspaceSettings};
use crate::{Workspace, status_bar::StatusItemView};
use anyhow::Context as _;
use client::proto;
use db::kvp::KeyValueStore;

use gpui::{
    Action, Anchor, AnyView, App, Axis, Context, Entity, EntityId, EventEmitter, FocusHandle,
    Focusable, IntoElement, KeyContext, MouseButton, MouseDownEvent, MouseUpEvent, ParentElement,
    Render, SharedString, StyleRefinement, Styled, Subscription, WeakEntity, Window, deferred, div,
    px,
};
use serde::{Deserialize, Serialize};
use settings::{Settings, SettingsStore, TerminalDockPosition};
use std::sync::Arc;
use ui::{
    ContextMenu, CountBadge, Divider, DividerColor, IconButton, PopoverMenu, Tooltip, prelude::*,
    right_click_menu,
};
use util::ResultExt as _;

pub(crate) const RESIZE_HANDLE_SIZE: Pixels = px(6.);

const fn platform_tooltip(macos: &'static str, other: &'static str) -> &'static str {
    if cfg!(target_os = "macos") {
        macos
    } else {
        other
    }
}

/// Parses a Git remote URL (SSH or HTTPS) into a browser Pull/Merge Requests URL.
fn git_remote_pull_requests_url(remote_url: &str) -> Option<String> {
    let trimmed = remote_url.trim().trim_end_matches('/');
    if trimmed.is_empty() {
        return None;
    }

    let (host, path) = if let Some(rest) = trimmed
        .strip_prefix("https://")
        .or_else(|| trimmed.strip_prefix("http://"))
        .or_else(|| trimmed.strip_prefix("ssh://"))
    {
        let rest = rest.split('@').next_back().unwrap_or(rest);
        let (host_port, path) = rest.split_once('/')?;
        let host = host_port.split(':').next().unwrap_or(host_port);
        (host, path)
    } else if let Some((left, path)) = trimmed.split_once(':') {
        let host = left.split('@').next_back().unwrap_or(left);
        (host, path)
    } else {
        return None;
    };

    let clean_path = path.trim_start_matches('/').trim_end_matches(".git");
    if host.is_empty() || clean_path.is_empty() {
        return None;
    }

    if host.eq_ignore_ascii_case("github.com") {
        Some(format!("https://github.com/{clean_path}/pulls"))
    } else if host.eq_ignore_ascii_case("bitbucket.org") {
        Some(format!("https://bitbucket.org/{clean_path}/pull-requests/"))
    } else {
        // GitLab.com and self-hosted GitLab instances (e.g. git.newsystems.pl)
        Some(format!("https://{host}/{clean_path}/-/merge_requests"))
    }
}

fn read_git_origin_url(worktree_root: &std::path::Path) -> Option<String> {
    let git_entry = worktree_root.join(".git");
    let git_dir = if git_entry.is_file() {
        let content = std::fs::read_to_string(&git_entry).ok()?;
        let rel = content.trim().strip_prefix("gitdir:")?.trim();
        let path = std::path::PathBuf::from(rel);
        let resolved = if path.is_absolute() {
            path
        } else {
            worktree_root.join(path)
        };
        // Linked worktrees point to .git/worktrees/<name>; config lives in commondir
        let commondir_file = resolved.join("commondir");
        if let Ok(common) = std::fs::read_to_string(&commondir_file) {
            let common_rel = common.trim();
            let common_path = std::path::PathBuf::from(common_rel);
            if common_path.is_absolute() {
                common_path
            } else {
                resolved.join(common_path)
            }
        } else {
            resolved
        }
    } else {
        git_entry
    };

    let config = std::fs::read_to_string(git_dir.join("config")).ok()?;
    let mut in_origin = false;
    let mut fallback_url: Option<String> = None;
    let mut in_any_remote = false;
    for line in config.lines() {
        let trimmed = line.trim();
        if trimmed.starts_with('[') {
            in_origin = trimmed.eq_ignore_ascii_case("[remote \"origin\"]");
            in_any_remote = trimmed.starts_with("[remote \"");
            continue;
        }
        if let Some(rest) = trimmed.strip_prefix("url") {
            if let Some((_, val)) = rest.split_once('=') {
                let url = val.trim().to_string();
                if !url.is_empty() {
                    if in_origin {
                        return Some(url);
                    }
                    if in_any_remote && fallback_url.is_none() {
                        fallback_url = Some(url);
                    }
                }
            }
        }
    }
    fallback_url
}

fn toggle_workspace_dock_panel(
    workspace: &WeakEntity<Workspace>,
    position: DockPosition,
    persistent_name: &'static str,
    fallback_action: Option<&'static str>,
    window: &mut Window,
    cx: &mut App,
) {
    let Some(ws) = workspace.upgrade() else {
        return;
    };
    let mut handled = false;
    ws.update(cx, |ws, cx| {
        let dock_entity = match position {
            DockPosition::Left => ws.left_dock().clone(),
            DockPosition::Right => ws.right_dock().clone(),
            DockPosition::Bottom => ws.bottom_dock().clone(),
        };
        let panel_ix = {
            let dock = dock_entity.read(cx);
            dock.panel_index_for_persistent_name(persistent_name, cx)
                .or_else(|| {
                    dock.panel_entries
                        .iter()
                        .position(|e| e.panel.panel_key() == persistent_name)
                })
        };
        let is_currently_active = {
            let dock = dock_entity.read(cx);
            dock.is_open() && panel_ix.is_some() && dock.active_panel_index() == panel_ix
        };

        if let Some(ix) = panel_ix {
            handled = true;
            if is_currently_active {
                ws.toggle_dock(position, window, cx);
            } else {
                dock_entity.update(cx, |dock, cx| {
                    dock.activate_panel(ix, window, cx);
                    dock.set_open(true, window, cx);
                    if let Some(active_panel) = dock.active_panel() {
                        let focus_handle = active_panel.activation_focus_handle(cx);
                        window.focus(&focus_handle, cx);
                    }
                });
                ws.dismiss_zoomed_items_to_reveal(Some(position), window, cx);
                cx.notify();
                ws.serialize_workspace(window, cx);
            }
        }
    });

    if !handled {
        if let Some(action_name) = fallback_action {
            dispatch_action_on_workspace(workspace, action_name, window, cx);
        }
    }
}

fn open_right_php_subview(
    workspace: &WeakEntity<Workspace>,
    subview: &'static str,
    window: &mut Window,
    cx: &mut App,
) {
    let Some(ws) = workspace.upgrade() else {
        return;
    };
    ws.update(cx, |ws, cx| {
        let right_dock = ws.right_dock().clone();
        let php_panel_ix = right_dock
            .read(cx)
            .panel_index_for_persistent_name("PHP", cx);
        let is_active = {
            let dock = right_dock.read(cx);
            dock.is_open()
                && dock.active_panel_index() == php_panel_ix
                && php_panel_ix
                    .and_then(|ix| dock.panel_entries.get(ix))
                    .and_then(|entry| entry.panel.active_subview(cx))
                    .as_deref()
                    == Some(subview)
        };
        if is_active {
            ws.toggle_dock(DockPosition::Right, window, cx);
        } else {
            right_dock.update(cx, |dock, cx| {
                if let Some(ix) = php_panel_ix {
                    dock.activate_panel(ix, window, cx);
                }
                if let Some(entry) = php_panel_ix.and_then(|ix| dock.panel_entries.get(ix)) {
                    entry.panel.activate_subview(subview, window, cx);
                }
                dock.set_open(true, window, cx);
                if let Some(active_panel) = dock.active_panel() {
                    let focus_handle = active_panel.activation_focus_handle(cx);
                    window.focus(&focus_handle, cx);
                }
            });
            ws.dismiss_zoomed_items_to_reveal(Some(DockPosition::Right), window, cx);
            cx.notify();
            ws.serialize_workspace(window, cx);
        }
    });
}

fn dispatch_action_on_workspace(
    workspace: &WeakEntity<Workspace>,
    action_name: &'static str,
    window: &mut Window,
    cx: &mut App,
) {
    if let Some(ws) = workspace.upgrade() {
        let pane_focus = ws.read(cx).active_pane().read(cx).focus_handle(cx);
        window.focus(&pane_focus, cx);
    }
    if let Ok(action) = cx.build_action(action_name, None) {
        window.dispatch_action(action, cx);
    }
}

fn open_pull_requests_for_workspace(workspace: &WeakEntity<Workspace>, cx: &mut App) {
    let url = workspace.upgrade().and_then(|ws| {
        let project = ws.read(cx).project().read(cx);
        for wt in project.visible_worktrees(cx) {
            let root = wt.read(cx).abs_path();
            if let Some(remote) = read_git_origin_url(&root) {
                if let Some(pr_url) = git_remote_pull_requests_url(&remote) {
                    return Some(pr_url);
                }
            }
        }
        None
    });

    if let Some(url) = url {
        cx.open_url(&url);
    } else if let Some(ws) = workspace.upgrade() {
        ws.update(cx, |ws, cx| {
            ws.show_toast(
                crate::Toast::new(
                    crate::notifications::NotificationId::unique::<Dock>(),
                    "No Git remote configured for Pull / Merge Requests",
                ),
                cx,
            );
        });
    }
}

pub enum PanelEvent {
    ZoomIn,
    ZoomOut,
    Activate,
    Close,
}

pub use proto::PanelId;

pub trait Panel: Focusable + EventEmitter<PanelEvent> + Render + Sized {
    fn persistent_name() -> &'static str;
    fn panel_key() -> &'static str;
    /// The `Focusable::focus_handle` root identifies the panel's subtree for containment checks
    /// and must be tracked by the panel's root element. This method returns the handle that should
    /// receive focus when the panel is activated, such as a filter, commit, or message editor; it
    /// must be a focus-tree descendant of the root or containment checks such as Zen-mode auto-close
    /// and toggle-focus will misbehave.
    fn activation_focus_handle(&self, cx: &App) -> FocusHandle {
        self.focus_handle(cx)
    }
    fn position(&self, window: &Window, cx: &App) -> DockPosition;
    fn position_is_valid(&self, position: DockPosition) -> bool;
    fn set_position(&mut self, position: DockPosition, window: &mut Window, cx: &mut Context<Self>);
    fn default_size(&self, window: &Window, cx: &App) -> Pixels;
    fn min_size(&self, _window: &Window, _cx: &App) -> Option<Pixels> {
        None
    }
    fn initial_size_state(&self, _window: &Window, _cx: &App) -> PanelSizeState {
        PanelSizeState::default()
    }
    fn size_state_changed(&mut self, _window: &mut Window, _cx: &mut Context<Self>) {}
    fn supports_flexible_size(&self) -> bool {
        false
    }
    fn has_flexible_size(&self, _window: &Window, _cx: &App) -> bool {
        false
    }
    fn set_flexible_size(
        &mut self,
        _flexible: bool,
        _window: &mut Window,
        _cx: &mut Context<Self>,
    ) {
    }
    fn icon(&self, window: &Window, cx: &App) -> Option<ui::IconName>;
    fn icon_tooltip(&self, window: &Window, cx: &App) -> Option<&'static str>;
    fn toggle_action(&self) -> Box<dyn Action>;
    fn icon_label(&self, _window: &Window, _: &App) -> Option<String> {
        None
    }
    fn is_zoomed(&self, _window: &Window, _cx: &App) -> bool {
        false
    }
    fn starts_open(&self, _window: &Window, _cx: &App) -> bool {
        false
    }
    fn set_zoomed(&mut self, _zoomed: bool, _window: &mut Window, _cx: &mut Context<Self>) {}
    fn set_active(&mut self, _active: bool, _window: &mut Window, _cx: &mut Context<Self>) {}
    fn pane(&self) -> Option<Entity<Pane>> {
        None
    }
    fn remote_id() -> Option<proto::PanelId> {
        None
    }
    fn activation_priority(&self) -> u32;
    fn enabled(&self, _cx: &App) -> bool {
        true
    }
    fn is_agent_panel(&self) -> bool {
        false
    }
    /// Returns metadata describing how to hide this panel's button from the
    /// status bar by writing to user settings. Implementors should return
    /// `None` if the panel button cannot be hidden through settings.
    fn hide_button_setting(&self, _: &App) -> Option<HideStatusItem> {
        None
    }
    fn active_subview(&self, _cx: &App) -> Option<String> {
        None
    }
    fn activate_subview(&mut self, _name: &str, _window: &mut Window, _cx: &mut Context<Self>) -> bool {
        false
    }
}

pub trait PanelHandle: Send + Sync {
    fn panel_id(&self) -> EntityId;
    fn persistent_name(&self) -> &'static str;
    fn panel_key(&self) -> &'static str;
    fn position(&self, window: &Window, cx: &App) -> DockPosition;
    fn position_is_valid(&self, position: DockPosition, cx: &App) -> bool;
    fn set_position(&self, position: DockPosition, window: &mut Window, cx: &mut App);
    fn is_zoomed(&self, window: &Window, cx: &App) -> bool;
    fn set_zoomed(&self, zoomed: bool, window: &mut Window, cx: &mut App);
    fn set_active(&self, active: bool, window: &mut Window, cx: &mut App);
    fn remote_id(&self) -> Option<proto::PanelId>;
    fn pane(&self, cx: &App) -> Option<Entity<Pane>>;
    fn default_size(&self, window: &Window, cx: &App) -> Pixels;
    fn min_size(&self, window: &Window, cx: &App) -> Option<Pixels>;
    fn initial_size_state(&self, window: &Window, cx: &App) -> PanelSizeState;
    fn size_state_changed(&self, window: &mut Window, cx: &mut App);
    fn supports_flexible_size(&self, cx: &App) -> bool;
    fn has_flexible_size(&self, window: &Window, cx: &App) -> bool;
    fn set_flexible_size(&self, flexible: bool, window: &mut Window, cx: &mut App);
    fn icon(&self, window: &Window, cx: &App) -> Option<ui::IconName>;
    fn icon_tooltip(&self, window: &Window, cx: &App) -> Option<&'static str>;
    fn toggle_action(&self, window: &Window, cx: &App) -> Box<dyn Action>;
    fn icon_label(&self, window: &Window, cx: &App) -> Option<String>;
    fn panel_focus_handle(&self, cx: &App) -> FocusHandle;
    /// See `Panel::activation_focus_handle`.
    fn activation_focus_handle(&self, cx: &App) -> FocusHandle;
    fn to_any(&self) -> AnyView;
    fn activation_priority(&self, cx: &App) -> u32;
    fn enabled(&self, cx: &App) -> bool;
    fn is_agent_panel(&self, cx: &App) -> bool;
    fn hide_button_setting(&self, cx: &App) -> Option<HideStatusItem>;
    fn active_subview(&self, cx: &App) -> Option<String>;
    fn activate_subview(&self, name: &str, window: &mut Window, cx: &mut App) -> bool;
    fn move_to_next_position(&self, window: &mut Window, cx: &mut App) {
        let current_position = self.position(window, cx);
        let next_position = [
            DockPosition::Left,
            DockPosition::Bottom,
            DockPosition::Right,
        ]
        .into_iter()
        .filter(|position| self.position_is_valid(*position, cx))
        .skip_while(|valid_position| *valid_position != current_position)
        .nth(1)
        .unwrap_or(DockPosition::Left);

        self.set_position(next_position, window, cx);
    }
}

impl<T> PanelHandle for Entity<T>
where
    T: Panel,
{
    fn panel_id(&self) -> EntityId {
        Entity::entity_id(self)
    }

    fn persistent_name(&self) -> &'static str {
        T::persistent_name()
    }

    fn panel_key(&self) -> &'static str {
        T::panel_key()
    }

    fn position(&self, window: &Window, cx: &App) -> DockPosition {
        self.read(cx).position(window, cx)
    }

    fn position_is_valid(&self, position: DockPosition, cx: &App) -> bool {
        self.read(cx).position_is_valid(position)
    }

    fn set_position(&self, position: DockPosition, window: &mut Window, cx: &mut App) {
        self.update(cx, |this, cx| this.set_position(position, window, cx))
    }

    fn is_zoomed(&self, window: &Window, cx: &App) -> bool {
        self.read(cx).is_zoomed(window, cx)
    }

    fn set_zoomed(&self, zoomed: bool, window: &mut Window, cx: &mut App) {
        self.update(cx, |this, cx| this.set_zoomed(zoomed, window, cx))
    }

    fn set_active(&self, active: bool, window: &mut Window, cx: &mut App) {
        self.update(cx, |this, cx| this.set_active(active, window, cx))
    }

    fn pane(&self, cx: &App) -> Option<Entity<Pane>> {
        self.read(cx).pane()
    }

    fn remote_id(&self) -> Option<PanelId> {
        T::remote_id()
    }

    fn default_size(&self, window: &Window, cx: &App) -> Pixels {
        self.read(cx).default_size(window, cx)
    }

    fn min_size(&self, window: &Window, cx: &App) -> Option<Pixels> {
        self.read(cx).min_size(window, cx)
    }

    fn initial_size_state(&self, window: &Window, cx: &App) -> PanelSizeState {
        self.read(cx).initial_size_state(window, cx)
    }

    fn size_state_changed(&self, window: &mut Window, cx: &mut App) {
        self.update(cx, |this, cx| this.size_state_changed(window, cx))
    }

    fn supports_flexible_size(&self, cx: &App) -> bool {
        self.read(cx).supports_flexible_size()
    }

    fn has_flexible_size(&self, window: &Window, cx: &App) -> bool {
        self.read(cx).has_flexible_size(window, cx)
    }

    fn set_flexible_size(&self, flexible: bool, window: &mut Window, cx: &mut App) {
        self.update(cx, |this, cx| this.set_flexible_size(flexible, window, cx))
    }

    fn icon(&self, window: &Window, cx: &App) -> Option<ui::IconName> {
        self.read(cx).icon(window, cx)
    }

    fn icon_tooltip(&self, window: &Window, cx: &App) -> Option<&'static str> {
        self.read(cx).icon_tooltip(window, cx)
    }

    fn toggle_action(&self, _: &Window, cx: &App) -> Box<dyn Action> {
        self.read(cx).toggle_action()
    }

    fn icon_label(&self, window: &Window, cx: &App) -> Option<String> {
        self.read(cx).icon_label(window, cx)
    }

    fn to_any(&self) -> AnyView {
        self.clone().into()
    }

    fn panel_focus_handle(&self, cx: &App) -> FocusHandle {
        self.read(cx).focus_handle(cx)
    }

    fn activation_focus_handle(&self, cx: &App) -> FocusHandle {
        self.read(cx).activation_focus_handle(cx)
    }

    fn activation_priority(&self, cx: &App) -> u32 {
        self.read(cx).activation_priority()
    }

    fn enabled(&self, cx: &App) -> bool {
        self.read(cx).enabled(cx)
    }

    fn is_agent_panel(&self, cx: &App) -> bool {
        self.read(cx).is_agent_panel()
    }

    fn hide_button_setting(&self, cx: &App) -> Option<HideStatusItem> {
        self.read(cx).hide_button_setting(cx)
    }

    fn active_subview(&self, cx: &App) -> Option<String> {
        self.read(cx).active_subview(cx)
    }

    fn activate_subview(&self, name: &str, window: &mut Window, cx: &mut App) -> bool {
        self.update(cx, |this, cx| this.activate_subview(name, window, cx))
    }
}

impl From<&dyn PanelHandle> for AnyView {
    fn from(val: &dyn PanelHandle) -> Self {
        val.to_any()
    }
}

/// A container with a fixed [`DockPosition`] adjacent to a certain widown edge.
/// Can contain multiple panels and show/hide itself with all contents.
pub struct Dock {
    position: DockPosition,
    panel_entries: Vec<PanelEntry>,
    workspace: WeakEntity<Workspace>,
    is_open: bool,
    active_panel_index: Option<usize>,
    focus_handle: FocusHandle,
    focus_follows_mouse: FocusFollowsMouse,
    restoration: DockRestoreState,
    zoom_layer_open: bool,
    modal_layer: Entity<ModalLayer>,
    _subscriptions: [Subscription; 2],
}

enum DockRestoreState {
    Restoring { pending: Option<DockData> },
    Finished,
}

impl DockRestoreState {
    fn pending(&self) -> Option<&DockData> {
        match self {
            Self::Restoring { pending } => pending.as_ref(),
            Self::Finished => None,
        }
    }

    fn discard_pending(&mut self) {
        if let Self::Restoring { pending } = self {
            *pending = None;
        }
    }
}

impl Focusable for Dock {
    fn focus_handle(&self, _: &App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub enum DockPosition {
    Left,
    Bottom,
    Right,
}

impl From<settings::DockPosition> for DockPosition {
    fn from(value: settings::DockPosition) -> Self {
        match value {
            settings::DockPosition::Left => Self::Left,
            settings::DockPosition::Bottom => Self::Bottom,
            settings::DockPosition::Right => Self::Right,
        }
    }
}

impl Into<settings::DockPosition> for DockPosition {
    fn into(self) -> settings::DockPosition {
        match self {
            Self::Left => settings::DockPosition::Left,
            Self::Bottom => settings::DockPosition::Bottom,
            Self::Right => settings::DockPosition::Right,
        }
    }
}

impl From<TerminalDockPosition> for DockPosition {
    fn from(value: TerminalDockPosition) -> Self {
        match value {
            TerminalDockPosition::Left => DockPosition::Left,
            TerminalDockPosition::Bottom => DockPosition::Bottom,
            TerminalDockPosition::Right => DockPosition::Right,
        }
    }
}

impl DockPosition {
    fn label(&self) -> &'static str {
        match self {
            Self::Left => "Left",
            Self::Bottom => "Bottom",
            Self::Right => "Right",
        }
    }

    pub fn axis(&self) -> Axis {
        match self {
            Self::Left | Self::Right => Axis::Horizontal,
            Self::Bottom => Axis::Vertical,
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct PanelSizeState {
    pub size: Option<Pixels>,
    #[serde(default)]
    pub flex: Option<f32>,
}

struct PanelEntry {
    panel: Arc<dyn PanelHandle>,
    size_state: PanelSizeState,
    _subscriptions: [Subscription; 4],
}

pub struct PanelButtons {
    dock: Entity<Dock>,
    _settings_subscription: Subscription,
}

pub(crate) const PANEL_SIZE_STATE_KEY: &str = "dock_panel_size";

fn panel_uses_flexible_width(
    position: DockPosition,
    panel: &dyn PanelHandle,
    window: &Window,
    cx: &App,
) -> bool {
    position.axis() == Axis::Horizontal && panel.has_flexible_size(window, cx)
}

fn resize_panel_entry(
    position: DockPosition,
    entry: &mut PanelEntry,
    size: Option<Pixels>,
    flex: Option<f32>,
    window: &mut Window,
    cx: &mut App,
) -> (&'static str, PanelSizeState) {
    let size = size.map(|size| size.max(RESIZE_HANDLE_SIZE).round());
    let uses_flexible_width = panel_uses_flexible_width(position, entry.panel.as_ref(), window, cx);
    if uses_flexible_width {
        entry.size_state.flex = flex;
    } else {
        entry.size_state.size = size;
    }
    entry.panel.size_state_changed(window, cx);
    (entry.panel.panel_key(), entry.size_state)
}

impl Dock {
    pub fn new(
        position: DockPosition,
        modal_layer: Entity<ModalLayer>,
        window: &mut Window,
        cx: &mut Context<Workspace>,
    ) -> Entity<Self> {
        let focus_handle = cx.focus_handle();
        let workspace = cx.entity();
        let dock = cx.new(|cx| {
            let focus_subscription =
                cx.on_focus(&focus_handle, window, |dock: &mut Dock, window, cx| {
                    if let Some(active_entry) = dock.active_panel_entry() {
                        active_entry
                            .panel
                            .activation_focus_handle(cx)
                            .focus(window, cx)
                    }
                });
            let zoom_subscription = cx.subscribe(&workspace, |dock, workspace, e: &Event, cx| {
                if matches!(e, Event::ZoomChanged) {
                    let is_zoomed = workspace.read(cx).zoomed.is_some();
                    dock.zoom_layer_open = is_zoomed;
                }
            });
            Self {
                position,
                workspace: workspace.downgrade(),
                panel_entries: Default::default(),
                active_panel_index: None,
                is_open: false,
                focus_handle: focus_handle.clone(),
                focus_follows_mouse: WorkspaceSettings::get_global(cx).focus_follows_mouse,
                _subscriptions: [focus_subscription, zoom_subscription],
                restoration: DockRestoreState::Restoring { pending: None },
                zoom_layer_open: false,
                modal_layer,
            }
        });

        cx.on_focus_in(&focus_handle, window, {
            let dock = dock.downgrade();
            move |workspace, window, cx| {
                let Some(dock) = dock.upgrade() else {
                    return;
                };
                let Some(panel) = dock.read(cx).active_panel() else {
                    return;
                };
                if panel.is_zoomed(window, cx) {
                    workspace.zoomed = Some(panel.to_any().downgrade());
                    workspace.zoomed_position = Some(position);
                } else {
                    workspace.zoomed = None;
                    workspace.zoomed_position = None;
                }
                cx.emit(Event::ZoomChanged);
                workspace.dismiss_zoomed_items_to_reveal(Some(position), window, cx);
                workspace.update_active_view_for_followers(window, cx)
            }
        })
        .detach();

        cx.observe_in(&dock, window, move |workspace, dock, window, cx| {
            if dock.read(cx).is_open()
                && let Some(panel) = dock.read(cx).active_panel()
                && panel.is_zoomed(window, cx)
            {
                workspace.zoomed = Some(panel.to_any().downgrade());
                workspace.zoomed_position = Some(position);
                cx.emit(Event::ZoomChanged);
                return;
            }
            if workspace.zoomed_position == Some(position) {
                workspace.zoomed = None;
                workspace.zoomed_position = None;
                cx.emit(Event::ZoomChanged);
            }
        })
        .detach();

        dock
    }

    pub fn position(&self) -> DockPosition {
        self.position
    }

    pub fn is_open(&self) -> bool {
        self.is_open
    }

    fn resizable(&self, cx: &App) -> bool {
        !(self.zoom_layer_open || self.modal_layer.read(cx).has_active_modal())
    }

    pub fn panel<T: Panel>(&self) -> Option<Entity<T>> {
        self.panel_entries
            .iter()
            .find_map(|entry| entry.panel.to_any().downcast().ok())
    }

    pub fn panel_index_for_type<T: Panel>(&self) -> Option<usize> {
        self.panel_entries
            .iter()
            .position(|entry| entry.panel.to_any().downcast::<T>().is_ok())
    }

    pub fn panel_index_for_persistent_name(&self, ui_name: &str, _cx: &App) -> Option<usize> {
        self.panel_entries
            .iter()
            .position(|entry| entry.panel.persistent_name() == ui_name)
    }

    pub fn panel_index_for_proto_id(&self, panel_id: PanelId) -> Option<usize> {
        self.panel_entries
            .iter()
            .position(|entry| entry.panel.remote_id() == Some(panel_id))
    }

    pub fn panel_for_id(&self, panel_id: EntityId) -> Option<&Arc<dyn PanelHandle>> {
        self.panel_entries
            .iter()
            .find(|entry| entry.panel.panel_id() == panel_id)
            .map(|entry| &entry.panel)
    }

    pub fn first_enabled_panel_idx(&mut self, cx: &mut Context<Self>) -> anyhow::Result<usize> {
        self.panel_entries
            .iter()
            .position(|entry| entry.panel.enabled(cx))
            .with_context(|| {
                format!(
                    "Couldn't find any enabled panel for the {} dock.",
                    self.position.label()
                )
            })
    }

    fn active_panel_entry(&self) -> Option<&PanelEntry> {
        self.active_panel_index
            .and_then(|index| self.panel_entries.get(index))
    }

    fn active_panel_entry_mut(&mut self) -> Option<&mut PanelEntry> {
        self.active_panel_index
            .and_then(|index| self.panel_entries.get_mut(index))
    }

    pub fn active_panel_index(&self) -> Option<usize> {
        self.active_panel_index
    }

    pub fn set_open(&mut self, open: bool, window: &mut Window, cx: &mut Context<Self>) {
        if open != self.is_open {
            self.restoration.discard_pending();
        }
        self.set_open_internal(open, window, cx);
    }

    fn set_open_internal(&mut self, open: bool, window: &mut Window, cx: &mut Context<Self>) {
        if open != self.is_open {
            self.is_open = open;
            if let Some(active_panel) = self.active_panel_entry() {
                active_panel.panel.set_active(open, window, cx);
            }

            cx.notify();
        }
    }

    pub fn set_panel_zoomed(
        &mut self,
        panel: &AnyView,
        zoomed: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        for entry in &mut self.panel_entries {
            if entry.panel.panel_id() == panel.entity_id() {
                if zoomed != entry.panel.is_zoomed(window, cx) {
                    entry.panel.set_zoomed(zoomed, window, cx);
                }
            } else if entry.panel.is_zoomed(window, cx) {
                entry.panel.set_zoomed(false, window, cx);
            }
        }

        self.workspace
            .update(cx, |workspace, cx| {
                workspace.serialize_workspace(window, cx);
            })
            .ok();
        cx.notify();
    }

    pub fn zoom_out(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        for entry in &mut self.panel_entries {
            if entry.panel.is_zoomed(window, cx) {
                entry.panel.set_zoomed(false, window, cx);
            }
        }
    }

    pub(crate) fn add_panel<T: Panel>(
        &mut self,
        panel: Entity<T>,
        workspace: WeakEntity<Workspace>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> usize {
        let subscriptions = [
            cx.observe(&panel, |_, _, cx| cx.notify()),
            cx.observe_global_in::<SettingsStore>(window, {
                let workspace = workspace.clone();
                let panel = panel.clone();

                move |this, window, cx| {
                    let new_position = panel.read(cx).position(window, cx);
                    if new_position == this.position {
                        return;
                    }

                    let Ok(new_dock) = workspace.update(cx, |workspace, cx| {
                        if panel.is_zoomed(window, cx) {
                            workspace.zoomed_position = Some(new_position);
                        }
                        match new_position {
                            DockPosition::Left => &workspace.left_dock,
                            DockPosition::Bottom => &workspace.bottom_dock,
                            DockPosition::Right => &workspace.right_dock,
                        }
                        .clone()
                    }) else {
                        return;
                    };

                    let panel_id = Entity::entity_id(&panel);
                    let was_visible = this.is_open()
                        && this
                            .visible_panel()
                            .is_some_and(|active_panel| active_panel.panel_id() == panel_id);
                    let size_state = this
                        .panel_entries
                        .iter()
                        .find(|entry| entry.panel.panel_id() == panel_id)
                        .map(|entry| entry.size_state)
                        .unwrap_or_default();

                    let previous_axis = this.position.axis();
                    let next_axis = new_position.axis();
                    let size_state = if previous_axis == next_axis {
                        size_state
                    } else {
                        PanelSizeState::default()
                    };

                    if !this.remove_panel(&panel, window, cx) {
                        // Panel was already moved from this dock
                        return;
                    }

                    new_dock.update(cx, |new_dock, cx| {
                        let index =
                            new_dock.add_panel(panel.clone(), workspace.clone(), window, cx);
                        if let Some(added_panel) = new_dock.panel_for_id(panel_id).cloned() {
                            new_dock.set_panel_size_state(added_panel.as_ref(), size_state, cx);
                        }
                        if was_visible {
                            new_dock.set_open(true, window, cx);
                            new_dock.activate_panel(index, window, cx);
                        }
                    });

                    workspace
                        .update(cx, |workspace, cx| {
                            workspace.serialize_workspace(window, cx);
                        })
                        .ok();
                }
            }),
            {
                let panel = panel.clone();
                let mut last_default_size = panel.read(cx).default_size(window, cx);

                cx.observe_global_in::<SettingsStore>(window, move |this, window, cx| {
                    let default_size = panel.read(cx).default_size(window, cx);
                    if default_size == last_default_size {
                        return;
                    }
                    last_default_size = default_size;

                    let panel_id = Entity::entity_id(&panel);
                    if let Some(entry) = this
                        .panel_entries
                        .iter_mut()
                        .find(|entry| entry.panel.panel_id() == panel_id)
                    {
                        entry.size_state.size = None;
                        entry.panel.size_state_changed(window, cx);
                        cx.notify();
                    }
                })
            },
            cx.subscribe_in(
                &panel,
                window,
                move |this, panel, event, window, cx| match event {
                    PanelEvent::ZoomIn => {
                        this.set_panel_zoomed(&panel.to_any(), true, window, cx);
                        if !PanelHandle::panel_focus_handle(panel, cx).contains_focused(window, cx)
                        {
                            window.focus(&panel.read(cx).activation_focus_handle(cx), cx);
                        }
                        workspace
                            .update(cx, |workspace, cx| {
                                workspace.zoomed = Some(panel.downgrade().into());
                                workspace.zoomed_position =
                                    Some(panel.read(cx).position(window, cx));
                                cx.emit(Event::ZoomChanged);
                            })
                            .ok();
                    }
                    PanelEvent::ZoomOut => {
                        this.set_panel_zoomed(&panel.to_any(), false, window, cx);
                        workspace
                            .update(cx, |workspace, cx| {
                                if workspace.zoomed_position == Some(this.position) {
                                    workspace.zoomed = None;
                                    workspace.zoomed_position = None;
                                    cx.emit(Event::ZoomChanged);
                                }
                                cx.notify();
                            })
                            .ok();
                    }
                    PanelEvent::Activate => {
                        if let Some(ix) = this
                            .panel_entries
                            .iter()
                            .position(|entry| entry.panel.panel_id() == Entity::entity_id(panel))
                        {
                            this.set_open(true, window, cx);
                            this.activate_panel(ix, window, cx);
                            window.focus(&panel.read(cx).activation_focus_handle(cx), cx);
                        }
                    }
                    PanelEvent::Close => {
                        if this
                            .visible_panel()
                            .is_some_and(|p| p.panel_id() == Entity::entity_id(panel))
                        {
                            this.set_open(false, window, cx);
                        }
                    }
                },
            ),
        ];

        let index = match self
            .panel_entries
            .binary_search_by_key(&panel.read(cx).activation_priority(), |entry| {
                entry.panel.activation_priority(cx)
            }) {
            Ok(ix) => {
                if cfg!(debug_assertions) {
                    panic!(
                        "Panels `{}` and `{}` have the same activation priority. Each panel must have a unique priority so the status bar order is deterministic.",
                        T::panel_key(),
                        self.panel_entries[ix].panel.panel_key()
                    );
                }
                ix
            }
            Err(ix) => ix,
        };
        if let Some(active_index) = self.active_panel_index.as_mut()
            && *active_index >= index
        {
            *active_index += 1;
        }
        let size_state = panel.read(cx).initial_size_state(window, cx);

        self.panel_entries.insert(
            index,
            PanelEntry {
                panel: Arc::new(panel.clone()),
                size_state,
                _subscriptions: subscriptions,
            },
        );

        self.replay_pending_serialized_state(window, cx);

        if panel.read(cx).starts_open(window, cx) {
            self.activate_panel_internal(index, window, cx);
            self.set_open_internal(true, window, cx);
        }

        cx.notify();
        index
    }

    pub(crate) fn restore_serialized_state(
        &mut self,
        serialized: DockData,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        match &mut self.restoration {
            DockRestoreState::Restoring { pending } => {
                *pending = Some(serialized);
                self.replay_pending_serialized_state(window, cx);
            }
            DockRestoreState::Finished => {
                let active_panel_missing = serialized
                    .active_panel
                    .as_deref()
                    .filter(|_| serialized.visible)
                    .is_some_and(|name| self.panel_index_for_persistent_name(name, cx).is_none());
                if !active_panel_missing {
                    self.apply_serialized_state(&serialized, window, cx);
                }
            }
        }
    }

    fn replay_pending_serialized_state(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(serialized) = self.restoration.pending().cloned() else {
            return;
        };
        let waiting_for_active_panel = serialized
            .active_panel
            .as_deref()
            .filter(|_| serialized.visible)
            .is_some_and(|name| self.panel_index_for_persistent_name(name, cx).is_none());
        if waiting_for_active_panel {
            self.set_open_internal(serialized.visible, window, cx);
        } else {
            self.apply_serialized_state(&serialized, window, cx);
            self.restoration.discard_pending();
        }
    }

    fn apply_serialized_state(
        &mut self,
        serialized: &DockData,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if let Some(active_panel) = serialized
            .active_panel
            .as_deref()
            .filter(|_| serialized.visible)
            && let Some(idx) = self.panel_index_for_persistent_name(active_panel, cx)
        {
            self.activate_panel_internal(idx, window, cx);
        }
        if serialized.zoom
            && let Some(panel) = self.active_panel()
        {
            panel.set_zoomed(true, window, cx)
        }
        self.set_open_internal(serialized.visible, window, cx);
    }

    pub(crate) fn finish_restoration(&mut self) {
        self.restoration = DockRestoreState::Finished;
    }

    /// Activates the panel with the given persistent name, if present.
    pub fn activate_panel_by_name(&mut self, name: &str, cx: &App) -> bool {
        if let Some(index) = self.panel_index_for_persistent_name(name, cx) {
            self.active_panel_index = Some(index);
            true
        } else {
            false
        }
    }

    pub fn remove_panel<T: Panel>(
        &mut self,
        panel: &Entity<T>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        if let Some(panel_ix) = self
            .panel_entries
            .iter()
            .position(|entry| entry.panel.panel_id() == Entity::entity_id(panel))
        {
            if let Some(active_panel_index) = self.active_panel_index.as_mut() {
                match panel_ix.cmp(active_panel_index) {
                    std::cmp::Ordering::Less => {
                        *active_panel_index -= 1;
                    }
                    std::cmp::Ordering::Equal => {
                        self.active_panel_index = None;
                        self.set_open(false, window, cx);
                    }
                    std::cmp::Ordering::Greater => {}
                }
            }

            self.panel_entries.remove(panel_ix);
            cx.notify();

            true
        } else {
            false
        }
    }

    pub fn panels_len(&self) -> usize {
        self.panel_entries.len()
    }

    pub fn has_agent_panel(&self, cx: &App) -> bool {
        self.panel_entries
            .iter()
            .any(|entry| entry.panel.is_agent_panel(cx))
    }

    pub fn activate_panel(&mut self, panel_ix: usize, window: &mut Window, cx: &mut Context<Self>) {
        if Some(panel_ix) != self.active_panel_index {
            self.restoration.discard_pending();
        }
        self.activate_panel_internal(panel_ix, window, cx);
    }

    fn activate_panel_internal(
        &mut self,
        panel_ix: usize,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if Some(panel_ix) != self.active_panel_index {
            if let Some(active_panel) = self.active_panel_entry() {
                active_panel.panel.set_active(false, window, cx);
            }

            self.active_panel_index = Some(panel_ix);
            if let Some(active_panel) = self.active_panel_entry() {
                active_panel.panel.set_active(true, window, cx);
            }

            cx.notify();
        }
    }

    pub fn visible_panel(&self) -> Option<&Arc<dyn PanelHandle>> {
        let entry = self.visible_entry()?;
        Some(&entry.panel)
    }

    pub fn active_panel(&self) -> Option<&Arc<dyn PanelHandle>> {
        let panel_entry = self.active_panel_entry()?;
        Some(&panel_entry.panel)
    }

    fn visible_entry(&self) -> Option<&PanelEntry> {
        if self.is_open {
            self.active_panel_entry()
        } else {
            None
        }
    }

    pub fn zoomed_panel(&self, window: &Window, cx: &App) -> Option<Arc<dyn PanelHandle>> {
        let entry = self.visible_entry()?;
        if entry.panel.is_zoomed(window, cx) {
            Some(entry.panel.clone())
        } else {
            None
        }
    }

    pub fn active_panel_size(&self) -> Option<PanelSizeState> {
        if self.is_open {
            self.active_panel_entry().map(|entry| entry.size_state)
        } else {
            None
        }
    }

    pub fn stored_panel_size(
        &self,
        panel: &dyn PanelHandle,
        window: &Window,
        cx: &App,
    ) -> Option<Pixels> {
        self.panel_entries
            .iter()
            .find(|entry| entry.panel.panel_id() == panel.panel_id())
            .map(|entry| {
                entry
                    .size_state
                    .size
                    .unwrap_or_else(|| entry.panel.default_size(window, cx))
            })
    }

    pub fn stored_panel_size_state(&self, panel: &dyn PanelHandle) -> Option<PanelSizeState> {
        self.panel_entries
            .iter()
            .find(|entry| entry.panel.panel_id() == panel.panel_id())
            .map(|entry| entry.size_state)
    }

    pub fn stored_active_panel_size(&self, window: &Window, cx: &App) -> Option<Pixels> {
        if self.is_open {
            self.active_panel_entry().map(|entry| {
                entry
                    .size_state
                    .size
                    .unwrap_or_else(|| entry.panel.default_size(window, cx))
            })
        } else {
            None
        }
    }

    pub fn set_panel_size_state(
        &mut self,
        panel: &dyn PanelHandle,
        size_state: PanelSizeState,
        cx: &mut Context<Self>,
    ) -> bool {
        if let Some(entry) = self
            .panel_entries
            .iter_mut()
            .find(|entry| entry.panel.panel_id() == panel.panel_id())
        {
            entry.size_state = size_state;
            cx.notify();
            true
        } else {
            false
        }
    }

    pub fn toggle_panel_flexible_size(
        &mut self,
        panel: &dyn PanelHandle,
        current_size: Option<Pixels>,
        current_flex: Option<f32>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(entry) = self
            .panel_entries
            .iter_mut()
            .find(|entry| entry.panel.panel_id() == panel.panel_id())
        else {
            return;
        };
        let currently_flexible = entry.panel.has_flexible_size(window, cx);
        if currently_flexible {
            entry.size_state.size = current_size;
        } else {
            entry.size_state.flex = current_flex;
        }
        let panel_key = entry.panel.panel_key();
        let size_state = entry.size_state;
        let workspace = self.workspace.clone();
        entry
            .panel
            .set_flexible_size(!currently_flexible, window, cx);
        entry.panel.size_state_changed(window, cx);
        cx.defer(move |cx| {
            if let Some(workspace) = workspace.upgrade() {
                workspace.update(cx, |workspace, cx| {
                    workspace.persist_panel_size_state(panel_key, size_state, cx);
                });
            }
        });
        cx.notify();
    }

    fn resize_active_panel(
        &mut self,
        size: Option<Pixels>,
        flex: Option<f32>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let position = self.position;
        if let Some(entry) = self.active_panel_entry_mut() {
            let (panel_key, size_state) =
                resize_panel_entry(position, entry, size, flex, window, cx);

            let workspace = self.workspace.clone();
            cx.defer(move |cx| {
                if let Some(workspace) = workspace.upgrade() {
                    workspace.update(cx, |workspace, cx| {
                        workspace.persist_panel_size_state(panel_key, size_state, cx);
                    });
                }
            });
            cx.notify();
        }
    }

    /// Resizes the active panel and, when this dock is included in
    /// `resize_all_panels_in_dock`, all panels using the same sizing mode.
    pub fn resize_panel_sizes(
        &mut self,
        size: Option<Pixels>,
        flex: Option<f32>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.should_resize_all_panels(cx) {
            self.resize_all_panels(size, flex, window, cx);
        } else {
            self.resize_active_panel(size, flex, window, cx);
        }
    }

    /// Resets the active panel and, when this dock is included in
    /// `resize_all_panels_in_dock`, all panels using the same sizing mode.
    pub fn reset_panel_sizes(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.should_resize_all_panels(cx) {
            self.reset_all_panel_sizes(window, cx);
        } else {
            self.reset_active_panel_size(window, cx);
        }
    }

    fn reset_active_panel_size(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let state = PanelSizeState::default();
        self.resize_active_panel(state.size, state.flex, window, cx);
    }

    fn reset_all_panel_sizes(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(active_entry) = self.active_panel_entry() else {
            return;
        };
        let size =
            (!panel_uses_flexible_width(self.position, active_entry.panel.as_ref(), window, cx))
                .then(|| active_entry.panel.default_size(window, cx));
        self.resize_all_panels(size, None, window, cx);
    }

    fn should_resize_all_panels(&self, cx: &App) -> bool {
        WorkspaceSettings::get_global(cx)
            .resize_all_panels_in_dock
            .contains(&self.position)
    }

    fn resize_all_panels(
        &mut self,
        size: Option<Pixels>,
        flex: Option<f32>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(active_panel_index) = self.active_panel_index else {
            return;
        };

        let active_panel_uses_flexible_width = {
            let Some(active_entry) = self.panel_entries.get(active_panel_index) else {
                return;
            };
            panel_uses_flexible_width(self.position, active_entry.panel.as_ref(), window, cx)
        };
        let mut size_states_to_persist = Vec::new();
        for entry in &mut self.panel_entries {
            if panel_uses_flexible_width(self.position, entry.panel.as_ref(), window, cx)
                == active_panel_uses_flexible_width
            {
                size_states_to_persist.push(resize_panel_entry(
                    self.position,
                    entry,
                    size,
                    flex,
                    window,
                    cx,
                ));
            }
        }

        let workspace = self.workspace.clone();
        cx.defer(move |cx| {
            if let Some(workspace) = workspace.upgrade() {
                workspace.update(cx, |workspace, cx| {
                    for (panel_key, size_state) in size_states_to_persist {
                        workspace.persist_panel_size_state(panel_key, size_state, cx);
                    }
                });
            }
        });

        cx.notify();
    }

    pub fn toggle_action(&self) -> Box<dyn Action> {
        match self.position {
            DockPosition::Left => crate::ToggleLeftDock.boxed_clone(),
            DockPosition::Bottom => crate::ToggleBottomDock.boxed_clone(),
            DockPosition::Right => crate::ToggleRightDock.boxed_clone(),
        }
    }

    fn dispatch_context() -> KeyContext {
        let mut dispatch_context = KeyContext::new_with_defaults();
        dispatch_context.add("Dock");

        dispatch_context
    }

    pub fn clamp_panel_size(&mut self, max_size: Pixels, window: &Window, cx: &mut Context<Self>) {
        let max_size = (max_size - RESIZE_HANDLE_SIZE).abs();
        let mut clamped = false;
        for entry in &mut self.panel_entries {
            let uses_flexible_width =
                panel_uses_flexible_width(self.position, entry.panel.as_ref(), window, cx);
            if uses_flexible_width {
                continue;
            }

            let size = entry
                .size_state
                .size
                .unwrap_or_else(|| entry.panel.default_size(window, cx));
            if size > max_size {
                entry.size_state.size = Some(max_size.max(RESIZE_HANDLE_SIZE));
                clamped = true;
            }
        }
        if clamped {
            cx.notify();
        }
    }

    pub(crate) fn load_persisted_size_state(
        workspace: &Workspace,
        panel_key: &'static str,
        cx: &App,
    ) -> Option<PanelSizeState> {
        let workspace_id = workspace
            .database_id()
            .map(|id| i64::from(id).to_string())
            .or(workspace.session_id())?;
        let kvp = KeyValueStore::global(cx);
        let scope = kvp.scoped(PANEL_SIZE_STATE_KEY);
        scope
            .read(&format!("{workspace_id}:{panel_key}"))
            .log_err()
            .flatten()
            .and_then(|json| serde_json::from_str::<PanelSizeState>(&json).log_err())
    }
    fn render_stripe_button<F>(
        &self,
        id: &'static str,
        icon: ui::Icon,
        tooltip_text: &'static str,
        is_active: bool,
        on_click: F,
        cx: &App,
    ) -> impl IntoElement
    where
        F: Fn(&gpui::ClickEvent, &mut Window, &mut App) + 'static,
    {
        let colors = cx.theme().colors();
        div()
            .id(id)
            .relative()
            .w(px(30.0))
            .h(px(30.0))
            .rounded(px(6.0))
            .border_1()
            .border_color(if is_active {
                colors.border_selected
            } else {
                gpui::transparent_black()
            })
            .cursor_pointer()
            .flex()
            .items_center()
            .justify_center()
            .when(is_active, |this| this.bg(colors.element_selected))
            .when(!is_active, |this| {
                this.hover(|style| style.bg(colors.ghost_element_hover))
            })
            .tooltip(Tooltip::text(tooltip_text))
            .on_click(on_click)
            .child(
                icon.size(IconSize::Custom(rems(1.25)))
                    .color(if is_active {
                        Color::Default
                    } else {
                        Color::Muted
                    }),
            )
    }

    pub fn render_left_tool_window_stripe(
        &self,
        _window: &mut Window,
        cx: &App,
    ) -> impl IntoElement {
        let colors = cx.theme().colors();
        let workspace = self.workspace.clone();

        let git_panel_ix = self.panel_index_for_persistent_name("GitPanel", cx);
        let is_git_active = self.is_open && self.active_panel_index == git_panel_ix;

        let project_panel_ix = self.panel_index_for_persistent_name("ProjectPanel", cx);
        let is_project_active = self.is_open && self.active_panel_index == project_panel_ix;

        let outline_panel_ix = self.panel_index_for_persistent_name("OutlinePanel", cx);
        let is_outline_active = self.is_open && self.active_panel_index == outline_panel_ix;

        let bottom_panel_active = |key: &str| {
            self.workspace.upgrade().is_some_and(|ws| {
                let bottom = ws.read(cx).bottom_dock().read(cx);
                bottom.is_open()
                    && bottom.visible_panel().is_some_and(|p| {
                        p.panel_key() == key || p.persistent_name() == key
                    })
            })
        };

        let is_services_active = bottom_panel_active("Services");
        let is_file_transfer_active = bottom_panel_active("FileTransferPanel");
        let is_debug_active = bottom_panel_active("DebugPanel");
        let is_terminal_active = bottom_panel_active("TerminalPanel");
        let is_git_log_active = bottom_panel_active("GitLogPanel");

        let more_menu_ws = workspace.clone();
        let more_button = PopoverMenu::new("left-stripe-more-menu")
            .anchor(Anchor::TopLeft)
            .attach(Anchor::TopRight)
            .trigger_with_tooltip(
                IconButton::new("left-stripe-more", ui::IconName::Ellipsis)
                    .icon_size(IconSize::Custom(rems(1.25)))
                    .icon_color(Color::Muted),
                Tooltip::text("More Tool Windows"),
            )
            .menu(move |window, cx| {
                let ws = more_menu_ws.clone();
                Some(ContextMenu::build(window, cx, move |menu, _, _| {
                    let ws_project = ws.clone();
                    let ws_commit = ws.clone();
                    let ws_structure = ws.clone();
                    let ws_bookmarks = ws.clone();
                    let ws_services = ws.clone();
                    let ws_terminal = ws.clone();
                    let ws_git_log = ws.clone();
                    let ws_problems = ws.clone();
                    let ws_debug = ws.clone();
                    let ws_transfer = ws.clone();
                    let ws_db = ws.clone();
                    let ws_remote = ws.clone();
                    let ws_http = ws.clone();
                    let ws_pr = ws.clone();
                    let ws_search = ws.clone();
                    let ws_settings = ws.clone();

                    menu.entry("Project (⌘1)", None, move |window, cx| {
                        toggle_workspace_dock_panel(
                            &ws_project,
                            DockPosition::Left,
                            "ProjectPanel",
                            Some("project_panel::ToggleFocus"),
                            window,
                            cx,
                        );
                    })
                    .entry("Commit & Changes (⌘0)", None, move |window, cx| {
                        toggle_workspace_dock_panel(
                            &ws_commit,
                            DockPosition::Left,
                            "GitPanel",
                            Some("git_panel::ToggleFocus"),
                            window,
                            cx,
                        );
                    })
                    .entry("Structure (⌘7)", None, move |window, cx| {
                        toggle_workspace_dock_panel(
                            &ws_structure,
                            DockPosition::Left,
                            "OutlinePanel",
                            Some("outline_panel::ToggleFocus"),
                            window,
                            cx,
                        );
                    })
                    .entry("Bookmarks", None, move |window, cx| {
                        dispatch_action_on_workspace(
                            &ws_bookmarks,
                            "editor::ViewBookmarks",
                            window,
                            cx,
                        );
                    })
                    .separator()
                    .entry("Services (⌘8)", None, move |window, cx| {
                        toggle_workspace_dock_panel(
                            &ws_services,
                            DockPosition::Bottom,
                            "Services",
                            Some("services_panel::ToggleServicesPanel"),
                            window,
                            cx,
                        );
                    })
                    .entry("Terminal (⌥F12)", None, move |window, cx| {
                        toggle_workspace_dock_panel(
                            &ws_terminal,
                            DockPosition::Bottom,
                            "TerminalPanel",
                            Some("terminal_panel::ToggleFocus"),
                            window,
                            cx,
                        );
                    })
                    .entry("Git Log & Branches (⌘9)", None, move |window, cx| {
                        toggle_workspace_dock_panel(
                            &ws_git_log,
                            DockPosition::Bottom,
                            "GitLogPanel",
                            Some("git_log_panel::ToggleGitLogPanel"),
                            window,
                            cx,
                        );
                    })
                    .entry("Problems / Diagnostics (⌘6)", None, move |window, cx| {
                        dispatch_action_on_workspace(
                            &ws_problems,
                            "diagnostics::Deploy",
                            window,
                            cx,
                        );
                    })
                    .entry("Run / Debug", None, move |window, cx| {
                        toggle_workspace_dock_panel(
                            &ws_debug,
                            DockPosition::Bottom,
                            "DebugPanel",
                            Some("debug_panel::ToggleFocus"),
                            window,
                            cx,
                        );
                    })
                    .entry("File Transfer", None, move |window, cx| {
                        toggle_workspace_dock_panel(
                            &ws_transfer,
                            DockPosition::Bottom,
                            "FileTransferPanel",
                            Some("php_panel::OpenFileTransferLog"),
                            window,
                            cx,
                        );
                    })
                    .separator()
                    .entry("Database", None, move |window, cx| {
                        open_right_php_subview(&ws_db, "databases", window, cx);
                    })
                    .entry("Remote Host", None, move |window, cx| {
                        open_right_php_subview(&ws_remote, "remote", window, cx);
                    })
                    .entry("HTTP Client", None, move |window, cx| {
                        open_right_php_subview(&ws_http, "http", window, cx);
                    })
                    .separator()
                    .entry("Pull / Merge Requests (Browser)", None, move |_, cx| {
                        open_pull_requests_for_workspace(&ws_pr, cx);
                    })
                    .entry("Find in Files…", None, move |window, cx| {
                        if let Some(ws) = ws_search.upgrade() {
                            let pane_focus = ws.read(cx).active_pane().read(cx).focus_handle(cx);
                            window.focus(&pane_focus, cx);
                        }
                        window.dispatch_action(
                            Box::new(crate::DeploySearch::default()),
                            cx,
                        );
                    })
                    .entry("Settings…", None, move |window, cx| {
                        if let Some(ws) = ws_settings.upgrade() {
                            let pane_focus = ws.read(cx).active_pane().read(cx).focus_handle(cx);
                            window.focus(&pane_focus, cx);
                        }
                        window.dispatch_action(
                            Box::new(zed_actions::OpenSettingsPage {
                                page: "Settings".into(),
                                target: None,
                            }),
                            cx,
                        );
                    })
                }))
            });

        let top_buttons = v_flex()
            .w_full()
            .items_center()
            .gap(px(4.0))
            // 1. Project (file tree — JetBrains expui project@20x20)
            .child(self.render_stripe_button(
                "left-stripe-project",
                Icon::from_path("icons/expui/toolwindows/project@20x20.svg"),
                platform_tooltip("Project (⌘1)", "Project (Alt+1)"),
                is_project_active,
                {
                    let ws = workspace.clone();
                    move |_, window, cx| {
                        toggle_workspace_dock_panel(
                            &ws,
                            DockPosition::Left,
                            "ProjectPanel",
                            Some("project_panel::ToggleFocus"),
                            window,
                            cx,
                        );
                    }
                },
                cx,
            ))
            // 2. Commit / Changes (JetBrains expui commit@20x20)
            .child(self.render_stripe_button(
                "left-stripe-commit",
                Icon::from_path("icons/expui/toolwindows/commit@20x20.svg"),
                platform_tooltip("Commit & Changes (⌘0)", "Commit & Changes (Alt+0)"),
                is_git_active,
                {
                    let ws = workspace.clone();
                    move |_, window, cx| {
                        toggle_workspace_dock_panel(
                            &ws,
                            DockPosition::Left,
                            "GitPanel",
                            Some("git_panel::ToggleFocus"),
                            window,
                            cx,
                        );
                    }
                },
                cx,
            ))
            // 3. Structure (OutlinePanel — JetBrains expui structure@20x20)
            .child(self.render_stripe_button(
                "left-stripe-structure",
                Icon::from_path("icons/expui/toolwindows/structure@20x20.svg"),
                platform_tooltip("Structure (⌘7)", "Structure (Alt+7)"),
                is_outline_active,
                {
                    let ws = workspace.clone();
                    move |_, window, cx| {
                        toggle_workspace_dock_panel(
                            &ws,
                            DockPosition::Left,
                            "OutlinePanel",
                            Some("outline_panel::ToggleFocus"),
                            window,
                            cx,
                        );
                    }
                },
                cx,
            ))
            // 4. Bookmarks (JetBrains expui bookmarks@20x20)
            .child(self.render_stripe_button(
                "left-stripe-bookmarks",
                Icon::from_path("icons/expui/toolwindows/bookmarks@20x20.svg"),
                "Bookmarks",
                false,
                {
                    let ws = workspace.clone();
                    move |_, window, cx| {
                        dispatch_action_on_workspace(&ws, "editor::ViewBookmarks", window, cx);
                    }
                },
                cx,
            ))
            // 5. Pull / Merge Requests (JetBrains expui pullRequests — opens GitHub PRs / GitLab MRs)
            .child(self.render_stripe_button(
                "left-stripe-pull-requests",
                Icon::from_path("icons/expui/toolwindows/pullRequests.svg"),
                "Pull / Merge Requests",
                false,
                {
                    let ws = workspace.clone();
                    move |_, _window, cx| {
                        open_pull_requests_for_workspace(&ws, cx);
                    }
                },
                cx,
            ))
            // 6. More Tool Windows (··· popover menu)
            .child(
                div()
                    .w(px(30.0))
                    .h(px(30.0))
                    .rounded(px(6.0))
                    .flex()
                    .items_center()
                    .justify_center()
                    .child(more_button),
            );

        let bottom_buttons = v_flex()
            .w_full()
            .items_center()
            .gap(px(4.0))
            // 1. Services (Docker / Compose / Run configs — JetBrains expui services@20x20)
            .child(self.render_stripe_button(
                "left-stripe-services",
                Icon::from_path("icons/expui/toolwindows/services@20x20.svg"),
                platform_tooltip("Services (⌘8)", "Services (Alt+8)"),
                is_services_active,
                {
                    let ws = workspace.clone();
                    move |_, window, cx| {
                        toggle_workspace_dock_panel(
                            &ws,
                            DockPosition::Bottom,
                            "Services",
                            Some("services_panel::ToggleServicesPanel"),
                            window,
                            cx,
                        );
                    }
                },
                cx,
            ))
            // 2. File Transfer (matches PhpStorm tool window)
            .child(self.render_stripe_button(
                "left-stripe-file-transfer",
                Icon::new(ui::IconName::ArrowUpDown),
                "File Transfer",
                is_file_transfer_active,
                {
                    let ws = workspace.clone();
                    move |_, window, cx| {
                        toggle_workspace_dock_panel(
                            &ws,
                            DockPosition::Bottom,
                            "FileTransferPanel",
                            Some("php_panel::OpenFileTransferLog"),
                            window,
                            cx,
                        );
                    }
                },
                cx,
            ))
            // 3. Run / Debug (JetBrains expui debug@20x20)
            .child(self.render_stripe_button(
                "left-stripe-debug",
                Icon::from_path("icons/expui/toolwindows/debug@20x20.svg"),
                "Run / Debug Configurations",
                is_debug_active,
                {
                    let ws = workspace.clone();
                    move |_, window, cx| {
                        toggle_workspace_dock_panel(
                            &ws,
                            DockPosition::Bottom,
                            "DebugPanel",
                            Some("debug_panel::ToggleFocus"),
                            window,
                            cx,
                        );
                    }
                },
                cx,
            ))
            // 4. Terminal (JetBrains expui terminal@20x20)
            .child(self.render_stripe_button(
                "left-stripe-terminal",
                Icon::from_path("icons/expui/toolwindows/terminal@20x20.svg"),
                platform_tooltip("Terminal (⌥F12)", "Terminal (Alt+F12)"),
                is_terminal_active,
                {
                    let ws = workspace.clone();
                    move |_, window, cx| {
                        toggle_workspace_dock_panel(
                            &ws,
                            DockPosition::Bottom,
                            "TerminalPanel",
                            Some("terminal_panel::ToggleFocus"),
                            window,
                            cx,
                        );
                    }
                },
                cx,
            ))
            // 5. Problems / Diagnostics (JetBrains expui problems@20x20)
            .child(self.render_stripe_button(
                "left-stripe-problems",
                Icon::from_path("icons/expui/toolwindows/problems@20x20.svg"),
                platform_tooltip("Problems / Diagnostics (⌘6)", "Problems / Diagnostics (Alt+6)"),
                false,
                {
                    let ws = workspace.clone();
                    move |_, window, cx| {
                        dispatch_action_on_workspace(&ws, "diagnostics::Deploy", window, cx);
                    }
                },
                cx,
            ))
            // 6. Git Log / Branches (JetBrains expui vcs@20x20)
            .child(self.render_stripe_button(
                "left-stripe-git-log",
                Icon::from_path("icons/expui/toolwindows/vcs@20x20.svg"),
                platform_tooltip("Git Log & Branches (⌘9)", "Git Log & Branches (Alt+9)"),
                is_git_log_active,
                {
                    let ws = workspace.clone();
                    move |_, window, cx| {
                        toggle_workspace_dock_panel(
                            &ws,
                            DockPosition::Bottom,
                            "GitLogPanel",
                            Some("git_log_panel::ToggleGitLogPanel"),
                            window,
                            cx,
                        );
                    }
                },
                cx,
            ))
            // 7. Settings
            .child(self.render_stripe_button(
                "left-stripe-settings",
                Icon::new(ui::IconName::Settings),
                "Settings",
                false,
                {
                    let ws = workspace.clone();
                    move |_, window, cx| {
                        if let Some(ws) = ws.upgrade() {
                            let pane_focus = ws.read(cx).active_pane().read(cx).focus_handle(cx);
                            window.focus(&pane_focus, cx);
                        }
                        window.dispatch_action(
                            Box::new(zed_actions::OpenSettingsPage {
                                page: "Settings".into(),
                                target: None,
                            }),
                            cx,
                        );
                    }
                },
                cx,
            ));

        v_flex()
            .id("phpstorm-left-stripe")
            .w(px(38.0))
            .h_full()
            .bg(colors.surface_background)
            .justify_between()
            .items_center()
            .py(px(4.0))
            .child(top_buttons)
            .child(bottom_buttons)
    }

    fn render_right_stripe_button<F>(
        &self,
        id: &'static str,
        icon: ui::Icon,
        tooltip_text: &'static str,
        is_active: bool,
        on_click: F,
        cx: &App,
    ) -> impl IntoElement
    where
        F: Fn(&gpui::ClickEvent, &mut Window, &mut App) + 'static,
    {
        let colors = cx.theme().colors();
        div()
            .id(id)
            .relative()
            .w(px(30.0))
            .h(px(30.0))
            .rounded(px(6.0))
            .border_1()
            .border_color(if is_active {
                colors.border_selected
            } else {
                gpui::transparent_black()
            })
            .cursor_pointer()
            .flex()
            .items_center()
            .justify_center()
            .when(is_active, |this| this.bg(colors.element_selected))
            .when(!is_active, |this| {
                this.hover(|style| style.bg(colors.ghost_element_hover))
            })
            .tooltip(Tooltip::text(tooltip_text))
            .on_click(on_click)
            .child(
                icon.size(IconSize::Custom(rems(1.25)))
                    .color(if is_active {
                        Color::Default
                    } else {
                        Color::Muted
                    }),
            )
    }

    pub fn render_right_tool_window_stripe(
        &self,
        _window: &mut Window,
        cx: &App,
    ) -> impl IntoElement {
        let colors = cx.theme().colors();

        let php_panel_ix = self.panel_index_for_persistent_name("PHP", cx);
        let php_entry = php_panel_ix.and_then(|ix| self.panel_entries.get(ix));
        let current_tab = php_entry.and_then(|entry| entry.panel.active_subview(cx));

        let is_database_active = self.is_open
            && self.active_panel_index == php_panel_ix
            && current_tab.as_deref() == Some("databases");
        let is_remote_active = self.is_open
            && self.active_panel_index == php_panel_ix
            && current_tab.as_deref() == Some("remote");
        let is_http_active = self.is_open
            && self.active_panel_index == php_panel_ix
            && current_tab.as_deref() == Some("http");

        let workspace = self.workspace.clone();

        let make_click_handler = |subview: &'static str, is_active: bool| {
            let ws = workspace.clone();
            move |_: &gpui::ClickEvent, window: &mut Window, cx: &mut App| {
                if let Some(ws) = ws.upgrade() {
                    ws.update(cx, |ws, cx| {
                        if is_active {
                            ws.toggle_dock(DockPosition::Right, window, cx);
                        } else {
                            let right_dock = ws.right_dock().clone();
                            right_dock.update(cx, |dock, cx| {
                                if let Some(ix) = php_panel_ix {
                                    dock.activate_panel(ix, window, cx);
                                }
                                if let Some(entry) = php_panel_ix.and_then(|ix| dock.panel_entries.get(ix)) {
                                    entry.panel.activate_subview(subview, window, cx);
                                }
                                dock.set_open(true, window, cx);
                                if let Some(active_panel) = dock.active_panel() {
                                    let focus_handle = active_panel.activation_focus_handle(cx);
                                    window.focus(&focus_handle, cx);
                                }
                            });
                            ws.dismiss_zoomed_items_to_reveal(Some(DockPosition::Right), window, cx);
                            cx.notify();
                            ws.serialize_workspace(window, cx);
                        }
                    });
                }
            }
        };

        let top_buttons = v_flex()
            .w_full()
            .items_center()
            .gap(px(4.0))
            // 1. Database (JetBrains expui toolWindowDataView@20x20 / database_stripe)
            .child(self.render_right_stripe_button(
                "stripe-database",
                Icon::from_path("icons/file_icons/database_stripe.svg"),
                "Database",
                is_database_active,
                make_click_handler("databases", is_database_active),
                cx,
            ))
            // 2. Services / Remote Host (JetBrains expui services@20x20)
            .child(self.render_right_stripe_button(
                "stripe-remote",
                Icon::from_path("icons/expui/toolwindows/services@20x20.svg"),
                "Services (Server / Remote Host)",
                is_remote_active,
                make_click_handler("remote", is_remote_active),
                cx,
            ))
            // 3. HTTP Client (.http / REST)
            .child(self.render_right_stripe_button(
                "stripe-http",
                Icon::new(ui::IconName::ArrowRightLeft),
                "HTTP Client (.http / REST)",
                is_http_active,
                make_click_handler("http", is_http_active),
                cx,
            ));

        v_flex()
            .id("phpstorm-right-stripe")
            .w(px(38.0))
            .h_full()
            .bg(colors.surface_background)
            .items_center()
            .justify_start()
            .py(px(4.0))
            .child(top_buttons)
    }

    fn render_tool_window_header(
        &self,
        entry: &PanelEntry,
        _window: &mut Window,
        cx: &App,
    ) -> impl IntoElement {
        let colors = cx.theme().colors();
        let title: String = match entry.panel.persistent_name() {
            "ProjectPanel" => "Project".to_string(),
            "GitPanel" => "Commit".to_string(),
            "OutlinePanel" => "Structure".to_string(),
            "TerminalPanel" => "Terminal".to_string(),
            "CollabPanel" => "Collaborate".to_string(),
            "PHP" => match entry.panel.active_subview(cx).as_deref() {
                Some("databases") => "Database".to_string(),
                Some("remote") => "Remote Host".to_string(),
                Some("http") => "HTTP Client".to_string(),
                Some("tests") => "Tests".to_string(),
                Some("collections") => "Endpoints".to_string(),
                _ => "Database".to_string(),
            },
            name => name.to_string(),
        };

        let workspace = self.workspace.clone();
        let position = self.position;

        h_flex()
            .id("tool-window-header")
            .w_full()
            .h(px(34.0))
            .px_3()
            .items_center()
            .justify_between()
            .bg(colors.panel_background)
            .border_b_1()
            .border_color(colors.border)
            .child(
                Label::new(title)
                    .size(LabelSize::Small)
                    .weight(gpui::FontWeight::MEDIUM)
                    .color(Color::Default),
            )
            .child(
                h_flex()
                    .items_center()
                    .gap(px(2.0))
                    .when(entry.panel.persistent_name() == "ProjectPanel", |this| {
                        this.child(
                            div()
                                .id("tool-window-search")
                                .size(px(24.0))
                                .rounded(px(6.0))
                                .cursor_pointer()
                                .flex()
                                .items_center()
                                .justify_center()
                                .hover(|s| s.bg(colors.ghost_element_hover))
                                .tooltip(Tooltip::text("Search Files (Cmd+F)"))
                                .on_click(move |_, window: &mut Window, cx: &mut App| {
                                    window.dispatch_action(Box::new(zed_actions::project_panel::ToggleSearch), cx);
                                })
                                .child(
                                    Icon::new(ui::IconName::MagnifyingGlass)
                                        .size(IconSize::Small)
                                        .color(Color::Muted),
                                ),
                        )
                    })
                    .child({
                        let ws = workspace.clone();
                        PopoverMenu::new("tool-window-options-menu")
                            .anchor(Anchor::TopRight)
                            .attach(Anchor::BottomRight)
                            .trigger_with_tooltip(
                                IconButton::new("tool-window-settings", ui::IconName::Settings)
                                    .icon_size(IconSize::Small)
                                    .icon_color(Color::Muted),
                                Tooltip::text("Options Menu"),
                            )
                            .menu(move |window, cx| {
                                let ws_hide = ws.clone();
                                let ws_reset = ws.clone();
                                let ws_settings = ws.clone();
                                Some(ContextMenu::build(window, cx, move |menu, _, _| {
                                    menu.entry("Hide Tool Window", None, move |window, cx| {
                                        if let Some(ws) = ws_hide.upgrade() {
                                            ws.update(cx, |ws, cx| {
                                                ws.toggle_dock(position, window, cx);
                                                ws.focus_active_editor(window, cx);
                                            });
                                        }
                                    })
                                    .entry("Reset Panel Width", None, move |window, cx| {
                                        if let Some(ws) = ws_reset.upgrade() {
                                            let dock = match position {
                                                DockPosition::Left => ws.read(cx).left_dock().clone(),
                                                DockPosition::Right => ws.read(cx).right_dock().clone(),
                                                DockPosition::Bottom => ws.read(cx).bottom_dock().clone(),
                                            };
                                            dock.update(cx, |dock, cx| {
                                                dock.reset_panel_sizes(window, cx);
                                            });
                                        }
                                    })
                                    .separator()
                                    .entry("Settings…", None, move |window, cx| {
                                        if let Some(ws) = ws_settings.upgrade() {
                                            let pane_focus =
                                                ws.read(cx).active_pane().read(cx).focus_handle(cx);
                                            window.focus(&pane_focus, cx);
                                        }
                                        window.dispatch_action(
                                            Box::new(zed_actions::OpenSettingsPage {
                                                page: "Settings".into(),
                                                target: None,
                                            }),
                                            cx,
                                        );
                                    })
                                }))
                            })
                    })
                    .child({
                        let ws = workspace.clone();
                        div()
                            .id("tool-window-hide")
                            .size(px(24.0))
                            .rounded(px(6.0))
                            .cursor_pointer()
                            .flex()
                            .items_center()
                            .justify_center()
                            .hover(|s| s.bg(colors.ghost_element_hover))
                            .tooltip(Tooltip::text("Hide (Shift+Escape)"))
                            .on_click(move |_, window: &mut Window, cx: &mut App| {
                                if let Some(ws) = ws.upgrade() {
                                    ws.update(cx, |ws, cx| {
                                        ws.toggle_dock(position, window, cx);
                                        ws.focus_active_editor(window, cx);
                                    });
                                }
                            })
                            .child(
                                Icon::new(ui::IconName::Dash)
                                    .size(IconSize::Small)
                                    .color(Color::Muted),
                            )
                    }),
            )
    }
}

impl Render for Dock {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let dispatch_context = Self::dispatch_context();
        if let Some(entry) = self.visible_entry() {
            let position = self.position;
            let create_resize_handle = || {
                let handle = div()
                    .id("resize-handle")
                    .on_drag(DraggedDock(position), |dock, _, _, cx| {
                        cx.stop_propagation();
                        cx.new(|_| dock.clone())
                    })
                    .on_mouse_down(
                        MouseButton::Left,
                        cx.listener(|_, _: &MouseDownEvent, _, cx| {
                            cx.stop_propagation();
                        }),
                    )
                    .on_mouse_up(
                        MouseButton::Left,
                        cx.listener(|dock, e: &MouseUpEvent, window, cx| {
                            if e.click_count == 2 {
                                dock.reset_panel_sizes(window, cx);
                                dock.workspace
                                    .update(cx, |workspace, cx| {
                                        workspace.serialize_workspace(window, cx);
                                    })
                                    .ok();
                                cx.stop_propagation();
                            }
                        }),
                    )
                    .occlude();
                match self.position() {
                    DockPosition::Left => deferred(
                        handle
                            .absolute()
                            .right(px(0.))
                            .top(px(0.))
                            .h_full()
                            .w(RESIZE_HANDLE_SIZE)
                            .cursor_col_resize(),
                    ),
                    DockPosition::Bottom => deferred(
                        handle
                            .absolute()
                            .top(px(0.))
                            .left(px(0.))
                            .w_full()
                            .h(RESIZE_HANDLE_SIZE)
                            .cursor_row_resize(),
                    ),
                    DockPosition::Right => deferred(
                        handle
                            .absolute()
                            .left(px(0.))
                            .top(px(0.))
                            .h_full()
                            .w(RESIZE_HANDLE_SIZE)
                            .cursor_col_resize(),
                    ),
                }
            };

            let colors = cx.theme().colors();
            if self.position == DockPosition::Left {
                div()
                    .id("dock-panel")
                    .key_context(dispatch_context)
                    .track_focus(&self.focus_handle(cx))
                    .focus_follows_mouse(self.focus_follows_mouse, cx)
                    .relative()
                    .flex()
                    .bg(colors.surface_background)
                    .overflow_hidden()
                    .w_full()
                    .h_full()
                    .flex_row()
                    .pr(px(6.0))
                    .child(self.render_left_tool_window_stripe(window, cx))
                    .child(
                        v_flex()
                            .flex_1()
                            .min_w_0()
                            .h_full()
                            .rounded(px(10.0))
                            .overflow_hidden()
                            .bg(colors.panel_background)
                            .border_1()
                            .border_color(colors.border_variant.opacity(0.45))
                            .child(self.render_tool_window_header(entry, window, cx))
                            .child(
                                div()
                                    .flex_1()
                                    .min_h_0()
                                    .w_full()
                                    .child(
                                        entry
                                            .panel
                                            .to_any()
                                            .cached(StyleRefinement::default().v_flex().size_full()),
                                    ),
                            ),
                    )
                    .when(self.resizable(cx), |this| {
                        this.child(create_resize_handle())
                    })
            } else if self.position == DockPosition::Right {
                div()
                    .id("dock-panel")
                    .key_context(dispatch_context)
                    .track_focus(&self.focus_handle(cx))
                    .focus_follows_mouse(self.focus_follows_mouse, cx)
                    .relative()
                    .flex()
                    .bg(colors.surface_background)
                    .overflow_hidden()
                    .w_full()
                    .h_full()
                    .flex_row()
                    .pl(px(6.0))
                    .when(self.resizable(cx), |this| {
                        this.child(create_resize_handle())
                    })
                    .child(
                        v_flex()
                            .flex_1()
                            .min_w_0()
                            .h_full()
                            .rounded(px(10.0))
                            .overflow_hidden()
                            .bg(colors.panel_background)
                            .border_1()
                            .border_color(colors.border_variant.opacity(0.45))
                            .child(self.render_tool_window_header(entry, window, cx))
                            .child(
                                div()
                                    .flex_1()
                                    .min_h_0()
                                    .w_full()
                                    .child(
                                        entry
                                            .panel
                                            .to_any()
                                            .cached(StyleRefinement::default().v_flex().size_full()),
                                    ),
                            ),
                    )
                    .child(self.render_right_tool_window_stripe(window, cx))
            } else {
                div()
                    .id("dock-panel")
                    .key_context(dispatch_context)
                    .track_focus(&self.focus_handle(cx))
                    .focus_follows_mouse(self.focus_follows_mouse, cx)
                    .relative()
                    .flex()
                    .bg(colors.surface_background)
                    .overflow_hidden()
                    .h_full()
                    .w_full()
                    .flex_col()
                    .pt(px(6.0))
                    .child(
                        div()
                            .flex_1()
                            .min_h_0()
                            .w_full()
                            .rounded(px(10.0))
                            .overflow_hidden()
                            .bg(colors.panel_background)
                            .border_1()
                            .border_color(colors.border_variant.opacity(0.45))
                            .child(
                                entry
                                    .panel
                                    .to_any()
                                    .cached(StyleRefinement::default().v_flex().size_full()),
                            ),
                    )
                    .when(self.resizable(cx), |this| {
                        this.child(create_resize_handle())
                    })
            }
        } else {
            let dispatch_context = KeyContext::new_with_defaults();
            let colors = cx.theme().colors();
            if self.position == DockPosition::Left {
                div()
                    .id("dock-panel")
                    .key_context(dispatch_context)
                    .track_focus(&self.focus_handle(cx))
                    .flex()
                    .w(px(40.0))
                    .h_full()
                    .flex_row()
                    .pr(px(2.0))
                    .bg(colors.surface_background)
                    .child(self.render_left_tool_window_stripe(window, cx))
            } else if self.position == DockPosition::Right {
                div()
                    .id("dock-panel")
                    .key_context(dispatch_context)
                    .track_focus(&self.focus_handle(cx))
                    .flex()
                    .w(px(40.0))
                    .h_full()
                    .flex_row()
                    .pl(px(2.0))
                    .bg(colors.surface_background)
                    .child(self.render_right_tool_window_stripe(window, cx))
            } else {
                div()
                    .id("dock-panel")
                    .key_context(dispatch_context)
                    .track_focus(&self.focus_handle(cx))
            }
        }
    }
}

impl PanelButtons {
    pub fn new(dock: Entity<Dock>, cx: &mut Context<Self>) -> Self {
        cx.observe(&dock, |_, _, cx| cx.notify()).detach();
        let settings_subscription = cx.observe_global::<SettingsStore>(|_, cx| cx.notify());
        Self {
            dock,
            _settings_subscription: settings_subscription,
        }
    }
}

impl Render for PanelButtons {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let dock = self.dock.read(cx);
        let active_index = dock.active_panel_index;
        let is_open = dock.is_open;
        let dock_position = dock.position;

        let (menu_anchor, menu_attach) = match dock.position {
            DockPosition::Left => (Anchor::BottomLeft, Anchor::TopLeft),
            DockPosition::Bottom | DockPosition::Right => (Anchor::BottomRight, Anchor::TopRight),
        };

        let dock_entity = self.dock.clone();
        let workspace = dock.workspace.clone();
        let mut buttons: Vec<_> = dock
            .panel_entries
            .iter()
            .enumerate()
            .filter_map(|(i, entry)| {
                let icon = entry.panel.icon(window, cx)?;
                let icon_tooltip = entry
                    .panel
                    .icon_tooltip(window, cx)
                    .ok_or_else(|| {
                        anyhow::anyhow!("can't render a panel button without an icon tooltip")
                    })
                    .log_err()?;
                let name = entry.panel.persistent_name();
                let panel = entry.panel.clone();
                let supports_flexible = panel.supports_flexible_size(cx);
                let currently_flexible = panel.has_flexible_size(window, cx);
                let dock_for_menu = dock_entity.clone();
                let workspace_for_menu = workspace.clone();

                let is_active_button = Some(i) == active_index && is_open;
                let (action, tooltip) = if is_active_button {
                    let action = dock.toggle_action();

                    let tooltip: SharedString =
                        format!("Close {} Dock", dock.position.label()).into();

                    (action, tooltip)
                } else {
                    let action = entry.panel.toggle_action(window, cx);

                    (action, icon_tooltip.into())
                };

                let focus_handle = dock.focus_handle(cx);
                let icon_label = entry.panel.icon_label(window, cx);

                Some(
                    right_click_menu(name)
                        .menu(move |window, cx| {
                            const POSITIONS: [DockPosition; 3] = [
                                DockPosition::Left,
                                DockPosition::Right,
                                DockPosition::Bottom,
                            ];

                            let panel_hide = panel.hide_button_setting(cx);
                            ContextMenu::build(window, cx, |mut menu, _, cx| {
                                let mut has_position_entries = false;
                                for position in POSITIONS {
                                    if panel.position_is_valid(position, cx) {
                                        let is_current = position == dock_position;
                                        let panel = panel.clone();
                                        menu = menu.toggleable_entry(
                                            format!("Dock {}", position.label()),
                                            is_current,
                                            IconPosition::Start,
                                            None,
                                            move |window, cx| {
                                                if !is_current {
                                                    panel.set_position(position, window, cx);
                                                }
                                            },
                                        );
                                        has_position_entries = true;
                                    }
                                }
                                if supports_flexible {
                                    if has_position_entries {
                                        menu = menu.separator();
                                    }
                                    let panel_for_flex = panel.clone();
                                    let dock_for_flex = dock_for_menu.clone();
                                    let workspace_for_flex = workspace_for_menu.clone();
                                    menu = menu.toggleable_entry(
                                        "Flex Width",
                                        currently_flexible,
                                        IconPosition::Start,
                                        None,
                                        move |window, cx| {
                                            if !currently_flexible {
                                                if let Some(ws) = workspace_for_flex.upgrade() {
                                                    ws.update(cx, |workspace, cx| {
                                                        workspace.toggle_dock_panel_flexible_size(
                                                            &dock_for_flex,
                                                            panel_for_flex.as_ref(),
                                                            window,
                                                            cx,
                                                        );
                                                    });
                                                }
                                            }
                                        },
                                    );
                                    let panel_for_fixed = panel.clone();
                                    let dock_for_fixed = dock_for_menu.clone();
                                    let workspace_for_fixed = workspace_for_menu.clone();
                                    menu = menu.toggleable_entry(
                                        "Fixed Width",
                                        !currently_flexible,
                                        IconPosition::Start,
                                        None,
                                        move |window, cx| {
                                            if currently_flexible {
                                                if let Some(ws) = workspace_for_fixed.upgrade() {
                                                    ws.update(cx, |workspace, cx| {
                                                        workspace.toggle_dock_panel_flexible_size(
                                                            &dock_for_fixed,
                                                            panel_for_fixed.as_ref(),
                                                            window,
                                                            cx,
                                                        );
                                                    });
                                                }
                                            }
                                        },
                                    );
                                }
                                if let Some(hide) = panel_hide {
                                    menu = crate::status_bar::add_hide_button_entry(
                                        menu.separator(),
                                        hide,
                                    );
                                }
                                menu
                            })
                        })
                        .anchor(menu_anchor)
                        .attach(menu_attach)
                        .trigger(move |is_active, _window, _cx| {
                            // Include active state in element ID to invalidate the cached
                            // tooltip when panel state changes (e.g., via keyboard shortcut)
                            let button = IconButton::new((name, is_active_button as u64), icon)
                                .icon_size(IconSize::default())
                                .toggle_state(is_active_button)
                                .tab_index(0isize)
                                .aria_label(icon_tooltip)
                                .on_click({
                                    let action = action.boxed_clone();
                                    move |_, window, cx| {
                                        window.focus(&focus_handle, cx);
                                        window.dispatch_action(action.boxed_clone(), cx)
                                    }
                                })
                                .when(!is_active, |this| {
                                    this.tooltip(move |_window, cx| {
                                        Tooltip::for_action(tooltip.clone(), &*action, cx)
                                    })
                                });

                            div().relative().child(button).when_some(
                                icon_label
                                    .clone()
                                    .filter(|_| !is_active_button)
                                    .and_then(|label| label.parse::<usize>().ok()),
                                |this, count| this.child(CountBadge::new(count)),
                            )
                        }),
                )
            })
            .collect();

        if dock_position == DockPosition::Right {
            buttons.reverse();
        }

        let has_buttons = !buttons.is_empty();

        h_flex()
            .gap_1()
            .when(
                has_buttons
                    && (dock.position == DockPosition::Bottom
                        || dock.position == DockPosition::Right),
                |this| this.child(Divider::vertical().color(DividerColor::Border)),
            )
            .children(buttons)
            .when(has_buttons && dock.position == DockPosition::Left, |this| {
                this.child(Divider::vertical().color(DividerColor::Border))
            })
    }
}

impl StatusItemView for PanelButtons {
    fn set_active_pane_item(
        &mut self,
        _active_pane_item: Option<&dyn crate::ItemHandle>,
        _window: &mut Window,
        _cx: &mut Context<Self>,
    ) {
        // Nothing to do, panel buttons don't depend on the active center item
    }

    fn hide_setting(&self, _: &App) -> Option<HideStatusItem> {
        // Panel buttons are hidden on a per-panel basis through each panel
        // button's own context menu.
        None
    }
}

#[cfg(any(test, feature = "test-support"))]
pub mod test {
    use super::*;
    use gpui::{App, Context, Window, actions, div};

    pub struct TestPanel {
        pub position: DockPosition,
        pub zoomed: bool,
        pub active: bool,
        pub focus_handle: FocusHandle,
        pub activation_focus_handle: Option<FocusHandle>,
        pub default_size: Pixels,
        pub flexible: bool,
        pub activation_priority: u32,
    }
    actions!(test_only, [ToggleTestPanel]);

    impl EventEmitter<PanelEvent> for TestPanel {}

    impl TestPanel {
        pub fn new(position: DockPosition, activation_priority: u32, cx: &mut App) -> Self {
            Self {
                position,
                zoomed: false,
                active: false,
                focus_handle: cx.focus_handle(),
                activation_focus_handle: None,
                default_size: px(300.),
                flexible: false,
                activation_priority,
            }
        }

        pub fn new_flexible(
            position: DockPosition,
            activation_priority: u32,
            cx: &mut App,
        ) -> Self {
            Self {
                flexible: true,
                ..Self::new(position, activation_priority, cx)
            }
        }

        pub fn new_with_activation_child(
            position: DockPosition,
            activation_priority: u32,
            cx: &mut App,
        ) -> Self {
            Self {
                activation_focus_handle: Some(cx.focus_handle()),
                ..Self::new(position, activation_priority, cx)
            }
        }
    }

    impl Render for TestPanel {
        fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
            div()
                .id("test")
                .track_focus(&self.focus_handle(cx))
                .children(self.activation_focus_handle.iter().map(|focus_handle| {
                    div().id("test-activation-child").track_focus(focus_handle)
                }))
        }
    }

    impl Panel for TestPanel {
        fn activation_focus_handle(&self, cx: &App) -> FocusHandle {
            self.activation_focus_handle
                .clone()
                .unwrap_or_else(|| self.focus_handle(cx))
        }

        fn persistent_name() -> &'static str {
            "TestPanel"
        }

        fn panel_key() -> &'static str {
            "TestPanel"
        }

        fn position(&self, _window: &Window, _: &App) -> super::DockPosition {
            self.position
        }

        fn position_is_valid(&self, _: super::DockPosition) -> bool {
            true
        }

        fn set_position(&mut self, position: DockPosition, _: &mut Window, cx: &mut Context<Self>) {
            self.position = position;
            cx.update_global::<SettingsStore, _>(|_, _| {});
        }

        fn default_size(&self, _window: &Window, _: &App) -> Pixels {
            self.default_size
        }

        fn initial_size_state(&self, _window: &Window, _: &App) -> PanelSizeState {
            PanelSizeState {
                size: None,
                flex: None,
            }
        }

        fn supports_flexible_size(&self) -> bool {
            self.flexible
        }

        fn has_flexible_size(&self, _window: &Window, _: &App) -> bool {
            self.flexible
        }

        fn set_flexible_size(
            &mut self,
            flexible: bool,
            _window: &mut Window,
            _cx: &mut Context<Self>,
        ) {
            self.flexible = flexible;
        }

        fn icon(&self, _window: &Window, _: &App) -> Option<ui::IconName> {
            None
        }

        fn icon_tooltip(&self, _window: &Window, _cx: &App) -> Option<&'static str> {
            None
        }

        fn toggle_action(&self) -> Box<dyn Action> {
            ToggleTestPanel.boxed_clone()
        }

        fn is_zoomed(&self, _window: &Window, _: &App) -> bool {
            self.zoomed
        }

        fn set_zoomed(&mut self, zoomed: bool, _window: &mut Window, _cx: &mut Context<Self>) {
            self.zoomed = zoomed;
        }

        fn set_active(&mut self, active: bool, _window: &mut Window, _cx: &mut Context<Self>) {
            self.active = active;
        }

        fn activation_priority(&self) -> u32 {
            self.activation_priority
        }
    }

    impl Focusable for TestPanel {
        fn focus_handle(&self, _cx: &App) -> FocusHandle {
            self.focus_handle.clone()
        }
    }

    #[test]
    fn test_git_remote_pull_requests_url() {
        assert_eq!(
            git_remote_pull_requests_url("git@github.com:lexusblack/phpworkbench.git").as_deref(),
            Some("https://github.com/lexusblack/phpworkbench/pulls")
        );
        assert_eq!(
            git_remote_pull_requests_url("https://github.com/lexusblack/phpworkbench.git").as_deref(),
            Some("https://github.com/lexusblack/phpworkbench/pulls")
        );
        assert_eq!(
            git_remote_pull_requests_url("git.newsystems.pl:lexusblack/newsystems.git").as_deref(),
            Some("https://git.newsystems.pl/lexusblack/newsystems/-/merge_requests")
        );
        assert_eq!(
            git_remote_pull_requests_url("git@gitlab.com:group/sub/repo.git").as_deref(),
            Some("https://gitlab.com/group/sub/repo/-/merge_requests")
        );
        assert_eq!(
            git_remote_pull_requests_url("git@bitbucket.org:team/app.git").as_deref(),
            Some("https://bitbucket.org/team/app/pull-requests/")
        );
    }
}
