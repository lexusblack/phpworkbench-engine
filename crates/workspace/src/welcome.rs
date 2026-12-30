use crate::{
    NewFile, Open, OpenMode, PathList, RecentWorkspace, SerializedWorkspaceLocation,
    ToggleWorkspaceSidebar, Workspace, WorkspaceSettings,
    item::{Item, ItemEvent},
    persistence::WorkspaceDb,
};
use agent_settings::AgentSettings;
use collections::HashMap;
use git::Clone as GitClone;
use gpui::{
    Action, Anchor, App, Context, Entity, EventEmitter, FocusHandle, Focusable, FontWeight,
    InteractiveElement, KeyDownEvent, ParentElement, Render, Styled, Task, TaskExt, Window,
    actions, px,
};
use gpui::{WeakEntity, linear_color_stop, linear_gradient};
use menu::{SelectNext, SelectPrevious};
use std::path::{Path, PathBuf};

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use settings::{
    BaseKeymapContent, DefaultOpenBehavior, Settings, ThemeAppearanceMode, ThemeName,
    ThemeSelection, update_settings_file,
};
use theme::Appearance;
use theme_settings::ThemeSettings;
use ui::{
    ButtonLike, ContextMenu, Divider, DividerColor, KeyBinding, PopoverMenu, Tooltip, Vector,
    VectorName, prelude::*,
};
use ui_input::InputField;
use util::{ResultExt, paths::PathExt};
use zed_actions::{
    Extensions, OpenKeymap, OpenOnboarding, OpenRemote, OpenSettings, assistant::ToggleFocus,
    command_palette,
};

#[derive(PartialEq, Clone, Debug, Deserialize, Serialize, JsonSchema, Action)]
#[action(namespace = welcome)]
#[serde(transparent)]
pub struct OpenRecentProject {
    pub index: usize,
}

actions!(
    zed,
    [
        /// Show the Zed welcome screen
        ShowWelcome
    ]
);

#[derive(IntoElement)]
struct SectionHeader {
    title: SharedString,
}

impl SectionHeader {
    fn new(title: impl Into<SharedString>) -> Self {
        Self {
            title: title.into(),
        }
    }
}

impl RenderOnce for SectionHeader {
    fn render(self, _window: &mut Window, cx: &mut App) -> impl IntoElement {
        h_flex()
            .px_1()
            .mb_2()
            .gap_2()
            .child(
                Label::new(self.title.to_ascii_uppercase())
                    .buffer_font(cx)
                    .color(Color::Muted)
                    .size(LabelSize::XSmall),
            )
            .child(Divider::horizontal().color(DividerColor::BorderVariant))
    }
}

#[derive(IntoElement)]
struct SectionButton {
    label: SharedString,
    icon: IconName,
    action: Box<dyn Action>,
    tab_index: usize,
    focus_handle: FocusHandle,
}

impl SectionButton {
    fn new(
        label: impl Into<SharedString>,
        icon: IconName,
        action: &dyn Action,
        tab_index: usize,
        focus_handle: FocusHandle,
    ) -> Self {
        Self {
            label: label.into(),
            icon,
            action: action.boxed_clone(),
            tab_index,
            focus_handle,
        }
    }
}

impl RenderOnce for SectionButton {
    fn render(self, _window: &mut Window, cx: &mut App) -> impl IntoElement {
        let id = format!("onb-button-{}-{}", self.label, self.tab_index);
        let action_ref: &dyn Action = &*self.action;

        ButtonLike::new(id)
            .tab_index(self.tab_index as isize)
            .full_width()
            .size(ButtonSize::Medium)
            .child(
                h_flex()
                    .w_full()
                    .justify_between()
                    .child(
                        h_flex()
                            .gap_2()
                            .child(
                                Icon::new(self.icon)
                                    .color(Color::Muted)
                                    .size(IconSize::Small),
                            )
                            .child(Label::new(self.label)),
                    )
                    .child(
                        KeyBinding::for_action_in(action_ref, &self.focus_handle, cx)
                            .size(rems_from_px(12_f32)),
                    ),
            )
            .on_click(move |_, window, cx| {
                self.focus_handle.dispatch_action(&*self.action, window, cx)
            })
    }
}

enum SectionVisibility {
    Always,
}

impl SectionVisibility {
    fn is_visible(&self) -> bool {
        match self {
            SectionVisibility::Always => true,
        }
    }
}

struct SectionEntry {
    icon: IconName,
    title: &'static str,
    action: &'static dyn Action,
    visibility_guard: SectionVisibility,
}

impl SectionEntry {
    fn render(&self, button_index: usize, focus: &FocusHandle) -> Option<impl IntoElement> {
        self.visibility_guard.is_visible().then(|| {
            SectionButton::new(
                self.title,
                self.icon,
                self.action,
                button_index,
                focus.clone(),
            )
        })
    }
}

const CONTENT: (Section<4>, Section<3>) = (
    Section {
        title: "Get Started",
        entries: [
            SectionEntry {
                icon: IconName::Plus,
                title: "New File",
                action: &NewFile,
                visibility_guard: SectionVisibility::Always,
            },
            SectionEntry {
                icon: IconName::FolderOpen,
                title: "Open Project",
                action: &Open::DEFAULT,
                visibility_guard: SectionVisibility::Always,
            },
            SectionEntry {
                icon: IconName::CloudDownload,
                title: "Clone Repository",
                action: &GitClone,
                visibility_guard: SectionVisibility::Always,
            },
            SectionEntry {
                icon: IconName::ListCollapse,
                title: "Open Command Palette",
                action: &command_palette::Toggle,
                visibility_guard: SectionVisibility::Always,
            },
        ],
    },
    Section {
        title: "Configure",
        entries: [
            SectionEntry {
                icon: IconName::Settings,
                title: "Open Settings",
                action: &OpenSettings,
                visibility_guard: SectionVisibility::Always,
            },
            SectionEntry {
                icon: IconName::Keyboard,
                title: "Customize Keymaps",
                action: &OpenKeymap,
                visibility_guard: SectionVisibility::Always,
            },
            SectionEntry {
                icon: IconName::Blocks,
                title: "Explore Extensions",
                action: &Extensions {
                    category_filter: None,
                    id: None,
                },
                visibility_guard: SectionVisibility::Always,
            },
        ],
    },
);

struct Section<const COLS: usize> {
    title: &'static str,
    entries: [SectionEntry; COLS],
}

impl<const COLS: usize> Section<COLS> {
    fn render(self, index_offset: usize, focus: &FocusHandle) -> impl IntoElement {
        v_flex()
            .min_w_full()
            .child(SectionHeader::new(self.title))
            .children(
                self.entries
                    .iter()
                    .enumerate()
                    .filter_map(|(index, entry)| entry.render(index_offset + index, focus)),
            )
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum WelcomeNavTab {
    Projects,
    Customize,
    Plugins,
}

/// Reads the current Git branch (or short detached SHA) directly from `<dir>/.git/HEAD`,
/// supporting both standard repositories and linked Git worktrees.
fn read_project_git_branch(project_dir: &Path) -> Option<String> {
    let git_entry = project_dir.join(".git");
    let git_dir = if git_entry.is_file() {
        let content = std::fs::read_to_string(&git_entry).ok()?;
        let rel = content.trim().strip_prefix("gitdir:")?.trim();
        let path = PathBuf::from(rel);
        if path.is_absolute() {
            path
        } else {
            project_dir.join(path)
        }
    } else if git_entry.is_dir() {
        git_entry
    } else {
        return None;
    };

    let head = std::fs::read_to_string(git_dir.join("HEAD")).ok()?;
    let trimmed = head.trim();
    if let Some(ref_path) = trimmed.strip_prefix("ref:") {
        let ref_path = ref_path.trim();
        let branch = ref_path.strip_prefix("refs/heads/").unwrap_or(ref_path);
        if !branch.is_empty() {
            return Some(branch.to_string());
        }
    } else if trimmed.len() >= 7 {
        return Some(trimmed[..7].to_string());
    }
    None
}

/// OpenIDEA / JetBrains RecentProject 9-color avatar gradient palette.
fn recent_project_avatar_colors(name: &str) -> (gpui::Rgba, gpui::Rgba) {
    const PALETTE: [(u32, u32); 9] = [
        (0xe08855, 0xe9806f), // warm orange
        (0xb08b14, 0xbb7f19), // ochre gold
        (0xa1a359, 0x87aa59), // olive
        (0x3b92b8, 0x6183ec), // ocean blue
        (0x3574f0, 0x7a64f0), // workbench blue
        (0xc84d8f, 0xa956cf), // magenta
        (0x955ae0, 0xa84de0), // violet
        (0x24a394, 0x279ccd), // teal
        (0x5fad65, 0x3d968b), // emerald
    ];
    let hash = name
        .bytes()
        .fold(5381u32, |acc, b| acc.wrapping_mul(33).wrapping_add(b as u32));
    let (start, end) = PALETTE[(hash as usize) % PALETTE.len()];
    (gpui::rgb(start), gpui::rgb(end))
}

fn project_initials(name: &str) -> String {
    let mut initials = String::new();
    for part in name.split(|c: char| !c.is_alphanumeric()) {
        if let Some(ch) = part.chars().next() {
            initials.push(ch.to_ascii_uppercase());
            if initials.len() == 2 {
                break;
            }
        }
    }
    if initials.len() == 1 {
        // Use first two letters of single-word names if uppercase second letter exists (e.g., GearRent -> GR)
        let mut chars = name.chars().skip(1);
        if let Some(upper) = chars.find(|c| c.is_ascii_uppercase()) {
            initials.push(upper);
        }
    }
    if initials.is_empty() {
        "P".to_string()
    } else {
        initials
    }
}

pub struct WelcomePage {
    workspace: WeakEntity<Workspace>,
    focus_handle: FocusHandle,
    fallback_to_recent_projects: bool,
    recent_workspaces: Option<Vec<RecentWorkspace>>,
    project_branches: HashMap<PathBuf, String>,
    search_input: Entity<InputField>,
    active_nav_tab: WelcomeNavTab,
    selected_project_index: usize,
}

impl WelcomePage {
    pub fn new(
        workspace: WeakEntity<Workspace>,
        fallback_to_recent_projects: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let focus_handle = cx.focus_handle();
        cx.on_focus(&focus_handle, window, |_, _, cx| cx.notify())
            .detach();

        let search_input = cx.new(|cx| {
            InputField::new(window, cx, "Search projects").start_icon(IconName::MagnifyingGlass)
        });
        cx.observe(&search_input, |this, _, cx| {
            this.selected_project_index = 0;
            cx.notify();
        })
        .detach();

        let mut page = WelcomePage {
            workspace,
            focus_handle,
            fallback_to_recent_projects,
            recent_workspaces: None,
            project_branches: HashMap::default(),
            search_input,
            active_nav_tab: WelcomeNavTab::Projects,
            selected_project_index: 0,
        };

        if fallback_to_recent_projects {
            page.load_recent_projects(window, cx);
        }

        page
    }

    fn load_recent_projects(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let fs = self
            .workspace
            .upgrade()
            .map(|ws| ws.read(cx).app_state().fs.clone());
        let db = WorkspaceDb::global(cx);
        cx.spawn_in(window, async move |this: WeakEntity<Self>, cx| {
            let Some(fs) = fs else { return };
            let workspaces = db
                .recent_project_workspaces(fs.as_ref())
                .await
                .log_err()
                .unwrap_or_default();

            let paths_to_probe: Vec<PathBuf> = workspaces
                .iter()
                .filter(|ws| matches!(ws.location, SerializedWorkspaceLocation::Local))
                .filter_map(|ws| ws.identity_paths.ordered_paths().next().map(|p| p.to_path_buf()))
                .collect();

            let branches = cx
                .background_executor()
                .spawn(async move {
                    let mut map = HashMap::default();
                    for path in paths_to_probe {
                        if let Some(branch) = read_project_git_branch(&path) {
                            map.insert(path, branch);
                        }
                    }
                    map
                })
                .await;

            this.update(cx, |this, cx| {
                this.recent_workspaces = Some(workspaces);
                this.project_branches = branches;
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    fn open_project_with_mode(
        &mut self,
        index: usize,
        force_new_window: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if let Some(recent_workspaces) = &self.recent_workspaces {
            if let Some(workspace) = recent_workspaces.get(index) {
                let is_local = matches!(workspace.location, SerializedWorkspaceLocation::Local);

                if is_local {
                    let paths = if !workspace.paths.paths().is_empty() {
                        workspace.paths.paths().to_vec()
                    } else {
                        workspace.identity_paths.paths().to_vec()
                    };
                    let open_mode = if force_new_window {
                        OpenMode::NewWindow
                    } else {
                        match WorkspaceSettings::get_global(cx).default_open_behavior {
                            DefaultOpenBehavior::ExistingWindow | DefaultOpenBehavior::Ask => {
                                OpenMode::Activate
                            }
                            DefaultOpenBehavior::NewWindow => OpenMode::NewWindow,
                        }
                    };
                    self.workspace
                        .update(cx, |workspace, cx| {
                            workspace
                                .open_workspace_for_paths(open_mode, paths, window, cx)
                                .detach_and_log_err(cx);
                        })
                        .log_err();
                } else {
                    use zed_actions::OpenRecent;
                    window.dispatch_action(OpenRecent::default().boxed_clone(), cx);
                }
            }
        }
    }

    fn remove_recent_project(
        &mut self,
        index: usize,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(ws_id) = self
            .recent_workspaces
            .as_ref()
            .and_then(|list| list.get(index))
            .map(|w| w.workspace_id)
        else {
            return;
        };
        let db = WorkspaceDb::global(cx);
        cx.spawn_in(window, async move |this, cx| {
            db.delete_workspace_by_id(ws_id).await.log_err();
            this.update_in(cx, |this, window, cx| {
                if let Some(list) = this.recent_workspaces.as_mut() {
                    list.retain(|w| w.workspace_id != ws_id);
                }
                if this.selected_project_index > 0 {
                    this.selected_project_index = this.selected_project_index.saturating_sub(1);
                }
                let _ = window;
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    fn select_next(&mut self, _: &SelectNext, window: &mut Window, cx: &mut Context<Self>) {
        if self.fallback_to_recent_projects && self.active_nav_tab == WelcomeNavTab::Projects {
            let count = self.filtered_recent_indices(cx).len();
            if count > 0 {
                self.selected_project_index = (self.selected_project_index + 1) % count;
                cx.notify();
            }
            return;
        }
        window.focus_next(cx);
        cx.notify();
    }

    fn select_previous(&mut self, _: &SelectPrevious, window: &mut Window, cx: &mut Context<Self>) {
        if self.fallback_to_recent_projects && self.active_nav_tab == WelcomeNavTab::Projects {
            let count = self.filtered_recent_indices(cx).len();
            if count > 0 {
                self.selected_project_index = if self.selected_project_index == 0 {
                    count - 1
                } else {
                    self.selected_project_index - 1
                };
                cx.notify();
            }
            return;
        }
        window.focus_prev(cx);
        cx.notify();
    }

    fn open_recent_project(
        &mut self,
        action: &OpenRecentProject,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.open_project_with_mode(action.index, false, window, cx);
    }

    fn filtered_recent_indices(&self, cx: &App) -> Vec<usize> {
        let query = self.search_input.read(cx).text(cx).trim().to_lowercase();
        let Some(list) = self.recent_workspaces.as_ref() else {
            return Vec::new();
        };
        list.iter()
            .enumerate()
            .filter(|(_, ws)| {
                if query.is_empty() {
                    return true;
                }
                let name = project_name(&ws.identity_paths).to_lowercase();
                let path = ws
                    .identity_paths
                    .ordered_paths()
                    .map(|p| p.compact().to_string_lossy().to_lowercase())
                    .collect::<Vec<_>>()
                    .join(" ");
                let branch = ws
                    .identity_paths
                    .ordered_paths()
                    .next()
                    .and_then(|p| self.project_branches.get(p))
                    .map(|b| b.to_lowercase())
                    .unwrap_or_default();
                name.contains(&query) || path.contains(&query) || branch.contains(&query)
            })
            .map(|(ix, _)| ix)
            .collect()
    }

    fn render_agent_card(&self, tab_index: usize, cx: &mut Context<Self>) -> impl IntoElement {
        let focus = self.focus_handle.clone();
        let color = cx.theme().colors();

        let description = "Run multiple threads at once, mix and match any ACP-compatible agent, and keep work conflict-free with worktrees.";

        v_flex()
            .w_full()
            .p_2()
            .rounded_md()
            .border_1()
            .border_color(color.border_variant)
            .bg(linear_gradient(
                360.,
                linear_color_stop(color.panel_background, 1.0),
                linear_color_stop(color.editor_background, 0.45),
            ))
            .child(
                h_flex()
                    .gap_1p5()
                    .child(
                        Icon::new(IconName::ZedAssistant)
                            .color(Color::Muted)
                            .size(IconSize::Small),
                    )
                    .child(Label::new("Collaborate with Agents")),
            )
            .child(
                Label::new(description)
                    .size(LabelSize::Small)
                    .color(Color::Muted)
                    .mb_2(),
            )
            .child(
                Button::new("open-agent", "Open Agent Panel")
                    .full_width()
                    .tab_index(tab_index as isize)
                    .style(ButtonStyle::Outlined)
                    .key_binding(
                        KeyBinding::for_action_in(&ToggleFocus, &self.focus_handle, cx)
                            .size(rems_from_px(12_f32)),
                    )
                    .on_click(move |_, window, cx| {
                        focus.dispatch_action(&ToggleWorkspaceSidebar, window, cx);
                        focus.dispatch_action(&ToggleFocus, window, cx);
                    }),
            )
    }

    fn render_recent_project_section(
        &self,
        recent_projects: Vec<impl IntoElement>,
    ) -> impl IntoElement {
        v_flex()
            .w_full()
            .child(SectionHeader::new("Recent Projects"))
            .children(recent_projects)
    }

    fn render_recent_project(
        &self,
        project_index: usize,
        tab_index: usize,
        location: &SerializedWorkspaceLocation,
        paths: &PathList,
    ) -> impl IntoElement {
        let name = project_name(paths);

        let (icon, title) = match location {
            SerializedWorkspaceLocation::Local => (IconName::Folder, name),
            SerializedWorkspaceLocation::Remote(_) => (IconName::Server, name),
        };

        SectionButton::new(
            title,
            icon,
            &OpenRecentProject {
                index: project_index,
            },
            tab_index,
            self.focus_handle.clone(),
        )
    }

    fn render_home_project_item(
        &self,
        original_index: usize,
        visible_pos: usize,
        workspace: &RecentWorkspace,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let colors = cx.theme().colors();
        let name = project_name(&workspace.identity_paths);
        let first_path = workspace.identity_paths.ordered_paths().next().cloned();
        let path_str = workspace
            .identity_paths
            .ordered_paths()
            .map(|p| p.compact().to_string_lossy().to_string())
            .collect::<Vec<_>>()
            .join(", ");
        let branch = first_path
            .as_ref()
            .and_then(|p| self.project_branches.get(p))
            .cloned();
        let is_selected = self.selected_project_index == visible_pos;

        let display_initials = project_initials(&name);
        let (grad_start, grad_end) = recent_project_avatar_colors(&name);

        let selected_bg = colors.element_selected;
        let hover_bg = colors.element_hover;
        let page_weak = cx.entity().downgrade();
        let menu_id = format!("welcome-proj-menu-{original_index}");
        let trigger_id = format!("welcome-proj-more-{original_index}");

        let more_menu = PopoverMenu::new(menu_id)
            .anchor(Anchor::TopRight)
            .attach(Anchor::BottomRight)
            .trigger_with_tooltip(
                IconButton::new(trigger_id, IconName::Ellipsis)
                    .icon_size(IconSize::Small)
                    .icon_color(Color::Muted),
                Tooltip::text("Project Actions"),
            )
            .menu(move |window, cx| {
                let pw = page_weak.clone();
                Some(ContextMenu::build(window, cx, move |menu, _, _| {
                    let pw_open = pw.clone();
                    let pw_new = pw.clone();
                    let pw_remove = pw.clone();
                    menu.entry("Open", None, move |window, cx| {
                        if let Some(p) = pw_open.upgrade() {
                            p.update(cx, |p, cx| {
                                p.open_project_with_mode(original_index, false, window, cx);
                            });
                        }
                    })
                    .entry("Open in New Window", None, move |window, cx| {
                        if let Some(p) = pw_new.upgrade() {
                            p.update(cx, |p, cx| {
                                p.open_project_with_mode(original_index, true, window, cx);
                            });
                        }
                    })
                    .separator()
                    .entry("Remove from Recent Projects", None, move |window, cx| {
                        if let Some(p) = pw_remove.upgrade() {
                            p.update(cx, |p, cx| {
                                p.remove_recent_project(original_index, window, cx);
                            });
                        }
                    })
                }))
            });

        h_flex()
            .id(format!("home-proj-{original_index}"))
            .w_full()
            .px_3p5()
            .py_2p5()
            .gap_3()
            .items_center()
            .rounded(px(8.))
            .cursor_pointer()
            .when(is_selected, |s| s.bg(selected_bg))
            .when(!is_selected, |s| s.hover(move |h| h.bg(hover_bg)))
            .child(
                h_flex()
                    .w(px(34.))
                    .h(px(34.))
                    .rounded(px(7.))
                    .bg(linear_gradient(
                        135.,
                        linear_color_stop(grad_start, 0.0),
                        linear_color_stop(grad_end, 1.0),
                    ))
                    .justify_center()
                    .items_center()
                    .flex_shrink_0()
                    .child(
                        Label::new(display_initials)
                            .size(LabelSize::Small)
                            .color(Color::Custom(gpui::rgb(0xffffff).into()))
                            .weight(FontWeight::BOLD),
                    ),
            )
            .child(
                v_flex()
                    .flex_1()
                    .min_w_0()
                    .gap(px(2.))
                    .overflow_hidden()
                    .child(
                        Label::new(name)
                            .size(LabelSize::Default)
                            .weight(FontWeight::MEDIUM)
                            .color(Color::Default)
                            .truncate(),
                    )
                    .child(
                        Label::new(path_str)
                            .size(LabelSize::XSmall)
                            .color(Color::Muted)
                            .truncate(),
                    )
                    .when_some(branch, |this, branch_name| {
                        this.child(
                            h_flex()
                                .gap_1()
                                .items_center()
                                .child(
                                    Icon::new(IconName::GitBranch)
                                        .size(IconSize::XSmall)
                                        .color(Color::Muted),
                                )
                                .child(
                                    Label::new(branch_name)
                                        .size(LabelSize::XSmall)
                                        .color(Color::Muted)
                                        .truncate(),
                                ),
                        )
                    }),
            )
            .child(
                div()
                    .flex_none()
                    .on_mouse_down(gpui::MouseButton::Left, |_, _, cx| cx.stop_propagation())
                    .child(more_menu),
            )
            .on_click(cx.listener(move |this, _, window, cx| {
                this.selected_project_index = visible_pos;
                this.open_project_with_mode(original_index, false, window, cx);
            }))
    }

    fn apply_theme_mode(&self, dark: bool, cx: &mut App) {
        let Some(ws) = self.workspace.upgrade() else {
            return;
        };
        let fs = ws.read(cx).app_state().fs.clone();
        update_settings_file(fs, cx, move |settings, _| {
            settings.theme.theme = Some(ThemeSelection::Dynamic {
                mode: if dark {
                    ThemeAppearanceMode::Dark
                } else {
                    ThemeAppearanceMode::Light
                },
                light: ThemeName("PhpStorm Islands Light".into()),
                dark: ThemeName("PhpStorm Dark".into()),
            });
        });
    }

    fn apply_font_size(&self, size_px: f32, cx: &mut App) {
        let Some(ws) = self.workspace.upgrade() else {
            return;
        };
        let fs = ws.read(cx).app_state().fs.clone();
        update_settings_file(fs, cx, move |settings, _| {
            settings.theme.ui_font_size = Some(settings::FontSize(size_px));
            settings.theme.buffer_font_size = Some(settings::FontSize(size_px));
        });
    }

    fn apply_base_keymap(&self, keymap: BaseKeymapContent, cx: &mut App) {
        let Some(ws) = self.workspace.upgrade() else {
            return;
        };
        let fs = ws.read(cx).app_state().fs.clone();
        update_settings_file(fs, cx, move |settings, _| {
            settings.base_keymap = Some(keymap);
        });
    }

    fn render_customize_tab(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let colors = cx.theme().colors();
        let is_dark = cx.theme().appearance() == Appearance::Dark;
        let current_font = f32::from(ThemeSettings::get_global(cx).ui_font_size(cx)).round() as i32;
        let border_selected = colors.border_selected;
        let border_variant = colors.border_variant;
        let selected_bg = colors.element_selected;
        let panel_bg = colors.panel_background;

        v_flex()
            .id("welcome-customize-tab")
            .size_full()
            .p_6()
            .gap_6()
            .overflow_y_scroll()
            .child(
                v_flex()
                    .gap_1()
                    .child(
                        Label::new("Customize")
                            .size(LabelSize::Large)
                            .weight(FontWeight::SEMIBOLD),
                    )
                    .child(
                        Label::new("Personalize theme, font density, and keymap for PhpWorkbench.")
                            .size(LabelSize::Small)
                            .color(Color::Muted),
                    ),
            )
            // Color Theme cards
            .child(
                v_flex()
                    .gap_2p5()
                    .child(
                        Label::new("Color Theme")
                            .size(LabelSize::Small)
                            .weight(FontWeight::MEDIUM),
                    )
                    .child(
                        h_flex()
                            .gap_3()
                            .child(
                                v_flex()
                                    .id("welcome-theme-dark")
                                    .w(px(210.))
                                    .p_3()
                                    .gap_2()
                                    .rounded(px(8.))
                                    .cursor_pointer()
                                    .bg(if is_dark { selected_bg } else { panel_bg })
                                    .border_1()
                                    .border_color(if is_dark {
                                        border_selected
                                    } else {
                                        border_variant
                                    })
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.apply_theme_mode(true, cx);
                                    }))
                                    .child(
                                        h_flex()
                                            .w_full()
                                            .h(px(44.))
                                            .p_1p5()
                                            .gap_1()
                                            .rounded(px(6.))
                                            .bg(gpui::rgb(0x26282c))
                                            .child(
                                                div()
                                                    .w(px(46.))
                                                    .h_full()
                                                    .rounded(px(4.))
                                                    .bg(gpui::rgb(0x191a1c)),
                                            )
                                            .child(
                                                div()
                                                    .flex_1()
                                                    .h_full()
                                                    .rounded(px(4.))
                                                    .bg(gpui::rgb(0x191a1c))
                                                    .p_1()
                                                    .child(
                                                        div()
                                                            .w(px(42.))
                                                            .h(px(6.))
                                                            .rounded(px(3.))
                                                            .bg(gpui::rgb(0x3871e1)),
                                                    ),
                                            ),
                                    )
                                    .child(
                                        h_flex()
                                            .justify_between()
                                            .child(
                                                Label::new("Islands Dark")
                                                    .size(LabelSize::Small)
                                                    .weight(FontWeight::MEDIUM),
                                            )
                                            .when(is_dark, |this| {
                                                this.child(
                                                    Icon::new(IconName::Check)
                                                        .size(IconSize::XSmall)
                                                        .color(Color::Accent),
                                                )
                                            }),
                                    ),
                            )
                            .child(
                                v_flex()
                                    .id("welcome-theme-light")
                                    .w(px(210.))
                                    .p_3()
                                    .gap_2()
                                    .rounded(px(8.))
                                    .cursor_pointer()
                                    .bg(if !is_dark { selected_bg } else { panel_bg })
                                    .border_1()
                                    .border_color(if !is_dark {
                                        border_selected
                                    } else {
                                        border_variant
                                    })
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.apply_theme_mode(false, cx);
                                    }))
                                    .child(
                                        h_flex()
                                            .w_full()
                                            .h(px(44.))
                                            .p_1p5()
                                            .gap_1()
                                            .rounded(px(6.))
                                            .bg(gpui::rgb(0xe9eaee))
                                            .child(
                                                div()
                                                    .w(px(46.))
                                                    .h_full()
                                                    .rounded(px(4.))
                                                    .bg(gpui::rgb(0xffffff)),
                                            )
                                            .child(
                                                div()
                                                    .flex_1()
                                                    .h_full()
                                                    .rounded(px(4.))
                                                    .bg(gpui::rgb(0xffffff))
                                                    .p_1()
                                                    .child(
                                                        div()
                                                            .w(px(42.))
                                                            .h(px(6.))
                                                            .rounded(px(3.))
                                                            .bg(gpui::rgb(0x3871e1)),
                                                    ),
                                            ),
                                    )
                                    .child(
                                        h_flex()
                                            .justify_between()
                                            .child(
                                                Label::new("Islands Light")
                                                    .size(LabelSize::Small)
                                                    .weight(FontWeight::MEDIUM),
                                            )
                                            .when(!is_dark, |this| {
                                                this.child(
                                                    Icon::new(IconName::Check)
                                                        .size(IconSize::XSmall)
                                                        .color(Color::Accent),
                                                )
                                            }),
                                    ),
                            ),
                    ),
            )
            // Font size quick switcher
            .child(
                v_flex()
                    .gap_2()
                    .child(
                        Label::new("UI & Editor Font Size")
                            .size(LabelSize::Small)
                            .weight(FontWeight::MEDIUM),
                    )
                    .child(
                        h_flex().gap_1p5().children([12, 13, 14, 15, 16].into_iter().map(|sz| {
                            let active = current_font == sz;
                            Button::new(format!("welcome-font-{sz}"), format!("{sz}px"))
                                .size(ButtonSize::Compact)
                                .style(if active {
                                    ButtonStyle::Tinted(ui::TintColor::Accent)
                                } else {
                                    ButtonStyle::Outlined
                                })
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    this.apply_font_size(sz as f32, cx);
                                }))
                        })),
                    ),
            )
            // Keymap quick switcher
            .child(
                v_flex()
                    .gap_2()
                    .child(
                        Label::new("Keymap")
                            .size(LabelSize::Small)
                            .weight(FontWeight::MEDIUM),
                    )
                    .child(
                        h_flex()
                            .gap_1p5()
                            .child(
                                Button::new("welcome-km-jetbrains", "JetBrains (PhpStorm)")
                                    .size(ButtonSize::Compact)
                                    .style(ButtonStyle::Outlined)
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.apply_base_keymap(BaseKeymapContent::JetBrains, cx);
                                    })),
                            )
                            .child(
                                Button::new("welcome-km-vscode", "VS Code")
                                    .size(ButtonSize::Compact)
                                    .style(ButtonStyle::Outlined)
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.apply_base_keymap(BaseKeymapContent::VSCode, cx);
                                    })),
                            )
                            .child(
                                Button::new("welcome-km-zed", "Zed")
                                    .size(ButtonSize::Compact)
                                    .style(ButtonStyle::Outlined)
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.apply_base_keymap(BaseKeymapContent::Zed, cx);
                                    })),
                            ),
                    ),
            )
            // All settings
            .child(
                h_flex()
                    .pt_2()
                    .gap_2()
                    .child(
                        Button::new("welcome-all-settings", "All Settings…")
                            .start_icon(Icon::new(IconName::Settings).size(IconSize::Small))
                            .style(ButtonStyle::Tinted(ui::TintColor::Accent))
                            .on_click(cx.listener(|_, _, window, cx| {
                                window.dispatch_action(Box::new(OpenSettings), cx);
                            })),
                    )
                    .child(
                        Button::new("welcome-open-keymap", "Customize Keymap…")
                            .start_icon(Icon::new(IconName::Keyboard).size(IconSize::Small))
                            .style(ButtonStyle::Outlined)
                            .on_click(cx.listener(|_, _, window, cx| {
                                window.dispatch_action(Box::new(OpenKeymap), cx);
                            })),
                    ),
            )
    }

    fn render_plugins_tab(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let colors = cx.theme().colors();
        let built_ins = [
            (
                "PHP & Intelephense LSP",
                "Smart PHP completion, go-to-definition, diagnostics, and inspections.",
                IconName::Code,
            ),
            (
                "Database Tools & SQL",
                "MySQL, MariaDB, PostgreSQL, SQLite, SSH tunnels, data grid & DDL.",
                IconName::DatabaseZap,
            ),
            (
                "Deployment (FTP / SFTP / SSH)",
                "Auto-upload on save, remote host browser, diff & directory sync.",
                IconName::Server,
            ),
            (
                "HTTP, WebSocket & Pusher Client",
                ".http runner, native WSS TLS WebSockets, Pusher / Laravel Reverb.",
                IconName::ArrowRightLeft,
            ),
            (
                "Git Log, Worktrees & 3-Way Merge",
                "Branch graph, search & filters, 3-way merge revisions, Bezier diffs.",
                IconName::GitBranch,
            ),
            (
                "Services & Docker",
                "Manage Docker containers, Compose stacks, images, logs, and shells.",
                IconName::Blocks,
            ),
        ];

        v_flex()
            .id("welcome-plugins-tab")
            .size_full()
            .p_6()
            .gap_5()
            .overflow_y_scroll()
            .child(
                h_flex()
                    .w_full()
                    .justify_between()
                    .items_center()
                    .child(
                        v_flex()
                            .gap_0p5()
                            .child(
                                Label::new("Plugins & Extensions")
                                    .size(LabelSize::Large)
                                    .weight(FontWeight::SEMIBOLD),
                            )
                            .child(
                                Label::new("Bundled PhpWorkbench modules and community extensions.")
                                    .size(LabelSize::Small)
                                    .color(Color::Muted),
                            ),
                    )
                    .child(
                        Button::new("welcome-open-extensions", "Browse Marketplace…")
                            .start_icon(Icon::new(IconName::Blocks).size(IconSize::Small))
                            .style(ButtonStyle::Tinted(ui::TintColor::Accent))
                            .on_click(cx.listener(|_, _, window, cx| {
                                window.dispatch_action(
                                    Box::new(Extensions {
                                        category_filter: None,
                                        id: None,
                                    }),
                                    cx,
                                );
                            })),
                    ),
            )
            .child(
                v_flex().gap_2().children(built_ins.into_iter().enumerate().map(
                    |(ix, (title, desc, icon))| {
                        h_flex()
                            .id(format!("welcome-builtin-plugin-{ix}"))
                            .w_full()
                            .p_3()
                            .gap_3()
                            .rounded(px(8.))
                            .bg(colors.panel_background)
                            .border_1()
                            .border_color(colors.border)
                            .items_center()
                            .justify_between()
                            .child(
                                h_flex()
                                    .gap_3()
                                    .items_center()
                                    .flex_1()
                                    .min_w_0()
                                    .child(
                                        Icon::new(icon)
                                            .size(IconSize::Medium)
                                            .color(Color::Accent),
                                    )
                                    .child(
                                        v_flex()
                                            .min_w_0()
                                            .child(
                                                Label::new(title)
                                                    .size(LabelSize::Small)
                                                    .weight(FontWeight::MEDIUM),
                                            )
                                            .child(
                                                Label::new(desc)
                                                    .size(LabelSize::XSmall)
                                                    .color(Color::Muted)
                                                    .truncate(),
                                            ),
                                    ),
                            )
                            .child(
                                div()
                                    .px_2()
                                    .py_0p5()
                                    .rounded(px(4.))
                                    .bg(colors.element_selected)
                                    .child(
                                        Label::new("Enabled")
                                            .size(LabelSize::XSmall)
                                            .color(Color::Accent),
                                    ),
                            )
                    },
                )),
            )
    }
}

impl Render for WelcomePage {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        if self.fallback_to_recent_projects {
            let (
                frame_bg,
                editor_bg,
                border_color,
                border_variant,
                selected_bg,
                ghost_hover,
            ) = {
                let c = cx.theme().colors();
                (
                    c.surface_background,
                    c.editor_background,
                    c.border,
                    c.border_variant,
                    c.element_selected,
                    c.ghost_element_hover,
                )
            };

            let active_nav = self.active_nav_tab;
            let filtered_indices = self.filtered_recent_indices(cx);
            if !filtered_indices.is_empty()
                && self.selected_project_index >= filtered_indices.len()
            {
                self.selected_project_index = 0;
            }
            let has_search_query = !self.search_input.read(cx).text(cx).trim().is_empty();

            let recent_items = if let Some(list) = self.recent_workspaces.clone() {
                filtered_indices
                    .iter()
                    .enumerate()
                    .filter_map(|(visible_pos, &orig_idx)| {
                        list.get(orig_idx).map(|ws| {
                            self.render_home_project_item(orig_idx, visible_pos, ws, cx)
                                .into_any_element()
                        })
                    })
                    .collect::<Vec<_>>()
            } else {
                Vec::new()
            };

            let render_nav_item =
                |id: &'static str, label: &'static str, tab: WelcomeNavTab, cx: &mut Context<Self>| {
                    let is_active = active_nav == tab;
                    h_flex()
                        .id(id)
                        .w_full()
                        .h(px(32.))
                        .px_3()
                        .rounded(px(6.))
                        .items_center()
                        .cursor_pointer()
                        .when(is_active, |this| this.bg(selected_bg))
                        .when(!is_active, |this| {
                            this.hover(move |s| s.bg(ghost_hover))
                        })
                        .on_click(cx.listener(move |this, _, _, cx| {
                            this.active_nav_tab = tab;
                            cx.notify();
                        }))
                        .child(
                            Label::new(label)
                                .size(LabelSize::Small)
                                .weight(if is_active {
                                    FontWeight::MEDIUM
                                } else {
                                    FontWeight::NORMAL
                                })
                                .color(if is_active {
                                    Color::Default
                                } else {
                                    Color::Muted
                                }),
                        )
                };

            let page_weak_more = cx.entity().downgrade();
            let toolbar_more_menu = PopoverMenu::new("welcome-toolbar-more-menu")
                .anchor(Anchor::TopRight)
                .attach(Anchor::BottomRight)
                .trigger_with_tooltip(
                    IconButton::new("welcome-toolbar-more-btn", IconName::Ellipsis)
                        .icon_size(IconSize::Small)
                        .icon_color(Color::Muted),
                    Tooltip::text("More Actions"),
                )
                .menu(move |window, cx| {
                    let pw = page_weak_more.clone();
                    Some(ContextMenu::build(window, cx, move |menu, _, _| {
                        menu.entry("New PHP File", None, move |window, cx| {
                            window.dispatch_action(Box::new(NewFile), cx);
                        })
                        .entry("New HTTP Request", None, move |window, cx| {
                            window.dispatch_action(Box::new(NewFile), cx);
                        })
                        .separator()
                        .entry("Refresh Recent Projects", None, move |window, cx| {
                            if let Some(p) = pw.upgrade() {
                                p.update(cx, |p, cx| p.load_recent_projects(window, cx));
                            }
                        })
                        .entry("Settings…", None, move |window, cx| {
                            window.dispatch_action(Box::new(OpenSettings), cx);
                        })
                    }))
                });

            let right_content = match self.active_nav_tab {
                WelcomeNavTab::Projects => v_flex()
                    .size_full()
                    .bg(editor_bg)
                    .child(
                        // Top PhpStorm / OpenIDEA Projects Toolbar
                        h_flex()
                            .w_full()
                            .h(px(54.))
                            .px_5()
                            .gap_3()
                            .items_center()
                            .justify_between()
                            .border_b_1()
                            .border_color(border_color)
                            .child(
                                h_flex()
                                    .flex_1()
                                    .max_w(px(360.))
                                    .gap_1()
                                    .items_center()
                                    .child(div().flex_1().min_w_0().child(self.search_input.clone()))
                                    .when(has_search_query, |this| {
                                        this.child(
                                            IconButton::new(
                                                "welcome-search-clear",
                                                IconName::Close,
                                            )
                                            .icon_size(IconSize::XSmall)
                                            .tooltip(Tooltip::text("Clear search"))
                                            .on_click(cx.listener(|this, _, window, cx| {
                                                this.search_input.update(cx, |input, cx| {
                                                    input.clear(window, cx);
                                                });
                                                this.selected_project_index = 0;
                                                cx.notify();
                                            })),
                                        )
                                    }),
                            )
                            .child(
                                h_flex()
                                    .flex_none()
                                    .gap_1p5()
                                    .items_center()
                                    .child(
                                        Button::new("welcome-new-project", "New Project")
                                            .size(ButtonSize::Compact)
                                            .style(ButtonStyle::Outlined)
                                            .start_icon(
                                                Icon::new(IconName::Plus).size(IconSize::XSmall),
                                            )
                                            .on_click(cx.listener(|_, _, window, cx| {
                                                window.dispatch_action(Box::new(NewFile), cx);
                                            })),
                                    )
                                    .child(
                                        Button::new("welcome-open-project", "Open")
                                            .size(ButtonSize::Compact)
                                            .style(ButtonStyle::Outlined)
                                            .start_icon(
                                                Icon::new(IconName::FolderOpen)
                                                    .size(IconSize::XSmall),
                                            )
                                            .tooltip(Tooltip::text("Open Project (⌘O)"))
                                            .on_click(cx.listener(|_, _, window, cx| {
                                                window.dispatch_action(Box::new(Open::DEFAULT), cx);
                                            })),
                                    )
                                    .child(
                                        Button::new("welcome-clone-repo", "Clone Repository")
                                            .size(ButtonSize::Compact)
                                            .style(ButtonStyle::Outlined)
                                            .start_icon(
                                                Icon::new(IconName::CloudDownload)
                                                    .size(IconSize::XSmall),
                                            )
                                            .on_click(cx.listener(|_, _, window, cx| {
                                                window.dispatch_action(Box::new(GitClone), cx);
                                            })),
                                    )
                                    .child(
                                        Button::new("welcome-remote-dev", "Remote Development")
                                            .size(ButtonSize::Compact)
                                            .style(ButtonStyle::Outlined)
                                            .start_icon(
                                                Icon::new(IconName::Server).size(IconSize::XSmall),
                                            )
                                            .on_click(cx.listener(|_, _, window, cx| {
                                                window.dispatch_action(
                                                    Box::new(OpenRemote::default()),
                                                    cx,
                                                );
                                            })),
                                    )
                                    .child(toolbar_more_menu),
                            ),
                    )
                    .child(
                        if recent_items.is_empty() {
                            v_flex()
                                .flex_1()
                                .size_full()
                                .items_center()
                                .justify_center()
                                .gap_3()
                                .child(
                                    Icon::new(IconName::FolderOpen)
                                        .size(IconSize::XLarge)
                                        .color(Color::Muted),
                                )
                                .child(
                                    Label::new(if has_search_query {
                                        "No projects match your search"
                                    } else {
                                        "No recent projects yet"
                                    })
                                    .size(LabelSize::Default)
                                    .color(Color::Muted),
                                )
                                .child(
                                    h_flex()
                                        .gap_2()
                                        .when(has_search_query, |this| {
                                            this.child(
                                                Button::new("welcome-empty-clear", "Clear Search")
                                                    .style(ButtonStyle::Outlined)
                                                    .on_click(cx.listener(|this, _, window, cx| {
                                                        this.search_input.update(cx, |input, cx| {
                                                            input.clear(window, cx);
                                                        });
                                                        cx.notify();
                                                    })),
                                            )
                                        })
                                        .child(
                                            Button::new("welcome-empty-open", "Open Project…")
                                                .style(ButtonStyle::Tinted(ui::TintColor::Accent))
                                                .on_click(cx.listener(|_, _, window, cx| {
                                                    window.dispatch_action(
                                                        Box::new(Open::DEFAULT),
                                                        cx,
                                                    );
                                                })),
                                        ),
                                )
                                .into_any_element()
                        } else {
                            v_flex()
                                .id("home-recent-projects-list")
                                .flex_1()
                                .min_h_0()
                                .px_4()
                                .py_3()
                                .gap_1()
                                .overflow_y_scroll()
                                .children(recent_items)
                                .into_any_element()
                        },
                    )
                    .into_any_element(),
                WelcomeNavTab::Customize => self.render_customize_tab(cx).into_any_element(),
                WelcomeNavTab::Plugins => self.render_plugins_tab(cx).into_any_element(),
            };

            return h_flex()
                .key_context("Welcome")
                .track_focus(&self.focus_handle(cx))
                .on_action(cx.listener(Self::select_previous))
                .on_action(cx.listener(Self::select_next))
                .on_action(cx.listener(Self::open_recent_project))
                .on_key_down(cx.listener(|this, event: &KeyDownEvent, window, cx| {
                    if this.active_nav_tab == WelcomeNavTab::Projects
                        && event.keystroke.key == "enter"
                    {
                        let indices = this.filtered_recent_indices(cx);
                        if let Some(&orig_idx) = indices.get(this.selected_project_index) {
                            cx.stop_propagation();
                            this.open_project_with_mode(orig_idx, false, window, cx);
                        }
                    }
                }))
                .size_full()
                .bg(editor_bg)
                .child(
                    // Left Navigation Rail (PhpStorm / OpenIDEA Welcome Sidebar)
                    v_flex()
                        .w(px(232.))
                        .flex_none()
                        .h_full()
                        .justify_between()
                        .bg(frame_bg)
                        .border_r_1()
                        .border_color(border_variant.opacity(0.6))
                        .child(
                            v_flex()
                                .w_full()
                                // Brand header
                                .child(
                                    h_flex()
                                        .px_4()
                                        .pt_5()
                                        .pb_3()
                                        .gap_3()
                                        .items_center()
                                        .child(
                                            h_flex()
                                                .w(px(34.))
                                                .h(px(34.))
                                                .rounded(px(8.))
                                                .bg(linear_gradient(
                                                    135.,
                                                    linear_color_stop(gpui::rgb(0x3871e1), 0.0),
                                                    linear_color_stop(gpui::rgb(0x7a64f0), 1.0),
                                                ))
                                                .justify_center()
                                                .items_center()
                                                .flex_shrink_0()
                                                .child(
                                                    Label::new("PW")
                                                        .size(LabelSize::Small)
                                                        .weight(FontWeight::BOLD)
                                                        .color(Color::Custom(
                                                            gpui::rgb(0xffffff).into(),
                                                        )),
                                                ),
                                        )
                                        .child(
                                            v_flex()
                                                .min_w_0()
                                                .child(
                                                    Label::new("PhpWorkbench")
                                                        .size(LabelSize::Default)
                                                        .weight(FontWeight::SEMIBOLD),
                                                )
                                                .child(
                                                    Label::new("Islands Edition")
                                                        .size(LabelSize::XSmall)
                                                        .color(Color::Muted),
                                                ),
                                        ),
                                )
                                .child(
                                    div().px_4().pb_4().child(
                                        Label::new("Native PHP, SQL, Deployment & Git IDE")
                                            .size(LabelSize::XSmall)
                                            .color(Color::Muted),
                                    ),
                                )
                                // Left Navigation Tabs: Projects / Customize / Plugins
                                .child(
                                    v_flex()
                                        .px_2p5()
                                        .gap_1()
                                        .child(render_nav_item(
                                            "welcome-nav-projects",
                                            "Projects",
                                            WelcomeNavTab::Projects,
                                            cx,
                                        ))
                                        .child(render_nav_item(
                                            "welcome-nav-customize",
                                            "Customize",
                                            WelcomeNavTab::Customize,
                                            cx,
                                        ))
                                        .child(render_nav_item(
                                            "welcome-nav-plugins",
                                            "Plugins",
                                            WelcomeNavTab::Plugins,
                                            cx,
                                        )),
                                ),
                        )
                        // Bottom settings gear icon (matches OpenIDEA bottom-left corner)
                        .child(
                            h_flex()
                                .px_3()
                                .py_3()
                                .justify_between()
                                .items_center()
                                .child(
                                    IconButton::new("welcome-bottom-settings", IconName::Settings)
                                        .icon_size(IconSize::Small)
                                        .icon_color(Color::Muted)
                                        .tooltip(Tooltip::text("Settings (⌘,)"))
                                        .on_click(cx.listener(|_, _, window, cx| {
                                            window.dispatch_action(Box::new(OpenSettings), cx);
                                        })),
                                ),
                        ),
                )
                .child(div().flex_1().min_w_0().h_full().child(right_content))
                .into_any_element();
        }

        let (first_section, second_section) = CONTENT;
        let first_section_entries = first_section.entries.len();
        let mut next_tab_index = first_section_entries + second_section.entries.len();

        let ai_enabled = AgentSettings::get_global(cx).enabled(cx);

        let recent_projects = self
            .recent_workspaces
            .as_ref()
            .into_iter()
            .flatten()
            .take(5)
            .enumerate()
            .map(|(index, workspace)| {
                self.render_recent_project(
                    index,
                    first_section_entries + index,
                    &workspace.location,
                    &workspace.identity_paths,
                )
            })
            .collect::<Vec<_>>();

        let showing_recent_projects =
            self.fallback_to_recent_projects && !recent_projects.is_empty();
        let second_section = if showing_recent_projects {
            self.render_recent_project_section(recent_projects)
                .into_any_element()
        } else {
            second_section
                .render(first_section_entries, &self.focus_handle)
                .into_any_element()
        };

        let welcome_label = if self.fallback_to_recent_projects {
            "Welcome back to PhpWorkbench"
        } else {
            "Welcome to PhpWorkbench"
        };

        h_flex()
            .key_context("Welcome")
            .track_focus(&self.focus_handle(cx))
            .on_action(cx.listener(Self::select_previous))
            .on_action(cx.listener(Self::select_next))
            .on_action(cx.listener(Self::open_recent_project))
            .size_full()
            .bg(cx.theme().colors().editor_background)
            .justify_center()
            .child(
                v_flex()
                    .id("welcome-content")
                    .p_8()
                    .max_w_128()
                    .size_full()
                    .gap_6()
                    .justify_center()
                    .overflow_y_scroll()
                    .child(
                        h_flex()
                            .w_full()
                            .justify_center()
                            .mb_4()
                            .gap_4()
                            .child(Vector::square(VectorName::ZedLogo, rems_from_px(45_f32)))
                            .child(
                                v_flex().child(Headline::new(welcome_label)).child(
                                    Label::new("The editor for what's next")
                                        .size(LabelSize::Small)
                                        .color(Color::Muted)
                                        .italic(),
                                ),
                            ),
                    )
                    .child(first_section.render(Default::default(), &self.focus_handle))
                    .child(second_section)
                    .when(ai_enabled && !showing_recent_projects, |this| {
                        let agent_tab_index = next_tab_index;
                        next_tab_index += 1;
                        this.child(self.render_agent_card(agent_tab_index, cx))
                    })
                    .when(!self.fallback_to_recent_projects, |this| {
                        this.child(
                            v_flex().gap_4().child(Divider::horizontal()).child(
                                Button::new("welcome-exit", "Return to Onboarding")
                                    .tab_index(next_tab_index as isize)
                                    .full_width()
                                    .label_size(LabelSize::XSmall)
                                    .on_click(|_, window, cx| {
                                        window.dispatch_action(OpenOnboarding.boxed_clone(), cx);
                                    }),
                            ),
                        )
                    }),
            )
            .into_any_element()
    }
}

impl EventEmitter<ItemEvent> for WelcomePage {}

impl Focusable for WelcomePage {
    fn focus_handle(&self, _: &App) -> gpui::FocusHandle {
        self.focus_handle.clone()
    }
}

impl Item for WelcomePage {
    type Event = ItemEvent;

    fn tab_content_text(&self, _detail: usize, _cx: &App) -> SharedString {
        if self.fallback_to_recent_projects {
            "Welcome to PhpWorkbench".into()
        } else {
            "Welcome".into()
        }
    }

    fn telemetry_event_text(&self) -> Option<&'static str> {
        Some("New Welcome Page Opened")
    }

    fn show_toolbar(&self) -> bool {
        false
    }

    fn to_item_events(event: &Self::Event, f: &mut dyn FnMut(crate::item::ItemEvent)) {
        f(*event)
    }
}

impl crate::SerializableItem for WelcomePage {
    fn serialized_item_kind() -> &'static str {
        "WelcomePage"
    }

    fn cleanup(
        workspace_id: crate::WorkspaceId,
        alive_items: Vec<crate::ItemId>,
        _window: &mut Window,
        cx: &mut App,
    ) -> Task<gpui::Result<()>> {
        crate::delete_unloaded_items(
            alive_items,
            workspace_id,
            "welcome_pages",
            &persistence::WelcomePagesDb::global(cx),
            cx,
        )
    }

    fn deserialize(
        _project: Entity<project::Project>,
        workspace: gpui::WeakEntity<Workspace>,
        workspace_id: crate::WorkspaceId,
        item_id: crate::ItemId,
        window: &mut Window,
        cx: &mut App,
    ) -> Task<gpui::Result<Entity<Self>>> {
        if persistence::WelcomePagesDb::global(cx)
            .get_welcome_page(item_id, workspace_id)
            .ok()
            .is_some_and(|is_open| is_open)
        {
            Task::ready(Ok(
                cx.new(|cx| WelcomePage::new(workspace, false, window, cx))
            ))
        } else {
            Task::ready(Err(anyhow::anyhow!("No welcome page to deserialize")))
        }
    }

    fn serialize(
        &mut self,
        workspace: &mut Workspace,
        item_id: crate::ItemId,
        _closing: bool,
        cx: &mut Context<Self>,
    ) -> Option<Task<gpui::Result<()>>> {
        let workspace_id = workspace.database_id()?;
        let db = persistence::WelcomePagesDb::global(cx);
        Some(cx.background_spawn(
            async move { db.save_welcome_page(item_id, workspace_id, true).await },
        ))
    }

    fn should_serialize(&self, event: &Self::Event) -> bool {
        event == &ItemEvent::UpdateTab
    }
}

mod persistence {
    use crate::WorkspaceDb;
    use db::{
        query,
        sqlez::{domain::Domain, thread_safe_connection::ThreadSafeConnection},
        sqlez_macros::sql,
    };

    pub struct WelcomePagesDb(ThreadSafeConnection);

    impl Domain for WelcomePagesDb {
        const NAME: &str = stringify!(WelcomePagesDb);

        const MIGRATIONS: &[&str] = (&[sql!(
                    CREATE TABLE welcome_pages (
                        workspace_id INTEGER,
                        item_id INTEGER UNIQUE,
                        is_open INTEGER DEFAULT FALSE,

                        PRIMARY KEY(workspace_id, item_id),
                        FOREIGN KEY(workspace_id) REFERENCES workspaces(workspace_id)
                        ON DELETE CASCADE
                    ) STRICT;
        )]);
    }

    db::static_connection!(WelcomePagesDb, [WorkspaceDb]);

    impl WelcomePagesDb {
        query! {
            pub async fn save_welcome_page(
                item_id: crate::ItemId,
                workspace_id: crate::WorkspaceId,
                is_open: bool
            ) -> Result<()> {
                INSERT OR REPLACE INTO welcome_pages(item_id, workspace_id, is_open)
                VALUES (?, ?, ?)
            }
        }

        query! {
            pub fn get_welcome_page(
                item_id: crate::ItemId,
                workspace_id: crate::WorkspaceId
            ) -> Result<bool> {
                SELECT is_open
                FROM welcome_pages
                WHERE item_id = ? AND workspace_id = ?
            }
        }
    }
}

fn project_name(paths: &PathList) -> String {
    let joined = paths
        .paths()
        .iter()
        .filter_map(|p| p.file_name().map(|n| n.to_string_lossy().to_string()))
        .collect::<Vec<_>>()
        .join(", ");
    if joined.is_empty() {
        "Untitled".to_string()
    } else {
        joined
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_project_name_empty() {
        let paths = PathList::new::<&str>(&[]);
        assert_eq!(project_name(&paths), "Untitled");
    }

    #[test]
    fn test_project_name_single() {
        let paths = PathList::new(&["/home/user/my-project"]);
        assert_eq!(project_name(&paths), "my-project");
    }

    #[test]
    fn test_project_name_multiple() {
        // PathList sorts lexicographically, so filenames appear in alpha order
        let paths = PathList::new(&["/home/user/zed", "/home/user/api"]);
        assert_eq!(project_name(&paths), "api, zed");
    }

    #[test]
    fn test_project_name_root_path_filtered() {
        // A bare root "/" has no file_name(), falls back to "Untitled"
        let paths = PathList::new(&["/"]);
        assert_eq!(project_name(&paths), "Untitled");
    }

    #[test]
    fn test_project_initials() {
        assert_eq!(project_initials("newsystems"), "N");
        assert_eq!(project_initials("GearRent"), "GR");
        assert_eq!(project_initials("cross-rental"), "CR");
        assert_eq!(project_initials("adb_panel"), "AP");
        assert_eq!(project_initials(""), "P");
    }

    #[test]
    fn test_recent_project_avatar_colors_deterministic() {
        let a = recent_project_avatar_colors("newsystems");
        let b = recent_project_avatar_colors("newsystems");
        assert_eq!(a, b);
    }

    #[test]
    fn test_read_project_git_branch_normal_detached_and_worktree() {
        let base = std::env::temp_dir().join(format!(
            "phpworkbench-welcome-git-test-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&base);
        std::fs::create_dir_all(base.join("repo/.git")).unwrap();
        std::fs::write(base.join("repo/.git/HEAD"), "ref: refs/heads/Branch_5_0\n").unwrap();
        assert_eq!(
            read_project_git_branch(&base.join("repo")),
            Some("Branch_5_0".to_string())
        );

        std::fs::write(
            base.join("repo/.git/HEAD"),
            "7a6cc10e9b3f82d1a00000000000000000000000\n",
        )
        .unwrap();
        assert_eq!(
            read_project_git_branch(&base.join("repo")),
            Some("7a6cc10".to_string())
        );

        // Linked worktree pointer file
        std::fs::create_dir_all(base.join("wt-meta")).unwrap();
        std::fs::write(base.join("wt-meta/HEAD"), "ref: refs/heads/php83\n").unwrap();
        std::fs::create_dir_all(base.join("worktree")).unwrap();
        std::fs::write(
            base.join("worktree/.git"),
            format!("gitdir: {}\n", base.join("wt-meta").display()),
        )
        .unwrap();
        assert_eq!(
            read_project_git_branch(&base.join("worktree")),
            Some("php83".to_string())
        );

        let _ = std::fs::remove_dir_all(&base);
    }
}
