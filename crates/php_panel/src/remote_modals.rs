//! PhpStorm-style modals and path helpers for Remote Host context menu actions:
//! - `RemoteRenameModal`: rename remote files/folders via `php-deploy rename`
//! - `RemoteChmodModal`: edit octal & rwx permissions via `php-deploy chmod`
//! - Path mapping helpers for `Copy Absolute Path`, `Edit Local File`, `Paste`, and `Rename`

use std::path::{Path, PathBuf};

use editor::Editor;
use gpui::{
    App, Context, DismissEvent, Entity, EventEmitter, FocusHandle, Focusable, FontWeight,
    SharedString, WeakEntity, Window, div, px, rems,
};
use ui::{
    Button, ButtonStyle, Checkbox, Color, Headline, HeadlineSize, Icon, IconName, IconSize, Label,
    LabelSize, ToggleState, Tooltip, prelude::*,
};
use util::ResultExt as _;
use workspace::{ModalView, Toast, Workspace, notifications::NotificationId};

use crate::{
    DeployNotification, PhpPanel, remote_parent_path, resolve_helper_tool,
    set_deploy_transfer_finished, set_deploy_transfer_started,
};

/// Build the destination relative path when renaming `old_path` to `new_name`.
pub(crate) fn compute_renamed_path(old_path: &str, new_name: &str) -> Result<String, String> {
    let trimmed = new_name.trim().trim_matches('/');
    if trimmed.is_empty() {
        return Err("New name cannot be empty.".to_string());
    }
    if trimmed.contains('/') || trimmed.contains('\\') || trimmed == "." || trimmed == ".." {
        return Err("Enter a file or folder name without path separators.".to_string());
    }
    let clean_old = old_path.trim_matches('/');
    let parent = match clean_old.rsplit_once('/') {
        Some((p, _)) if !p.is_empty() => p,
        _ => "",
    };
    let next = if parent.is_empty() {
        trimmed.to_string()
    } else {
        format!("{parent}/{trimmed}")
    };
    if next == clean_old {
        return Err("New name is identical to the current name.".to_string());
    }
    Ok(next)
}

/// Build the destination relative path when pasting `src_path` into `dest_dir`.
/// When copying into the same directory (`!is_cut && dest == src`), appends `_copy` before the extension.
pub(crate) fn compute_paste_destination(src_path: &str, dest_dir: &str, is_cut: bool) -> String {
    let clean_src = src_path.trim_matches('/');
    let clean_dir = dest_dir.trim_matches('/');
    let file_name = clean_src
        .rsplit('/')
        .next()
        .unwrap_or(clean_src);

    let join = |dir: &str, name: &str| {
        if dir.is_empty() || dir == "." {
            name.to_string()
        } else {
            format!("{dir}/{name}")
        }
    };

    let candidate = join(clean_dir, file_name);
    if !is_cut && candidate == clean_src {
        let copy_name = if let Some((stem, ext)) = file_name.rsplit_once('.') {
            if !stem.is_empty() {
                format!("{stem}_copy.{ext}")
            } else {
                format!("{file_name}_copy")
            }
        } else {
            format!("{file_name}_copy")
        };
        join(clean_dir, &copy_name)
    } else {
        candidate
    }
}

/// Combine `remote_root` and `rel_path` into a normalized absolute remote path (e.g. `/djak.newsystems.pl/backend/a.php`).
pub(crate) fn format_remote_absolute_path(remote_root: Option<&str>, rel_path: &str) -> String {
    let rel = rel_path.trim_matches('/');
    let root = remote_root.unwrap_or("").trim_matches('/');
    if root.is_empty() {
        if rel.is_empty() {
            "/".to_string()
        } else {
            format!("/{rel}")
        }
    } else if rel.is_empty() || rel == "." {
        format!("/{root}")
    } else if rel == root || rel.starts_with(&format!("{root}/")) {
        format!("/{rel}")
    } else {
        format!("/{root}/{rel}")
    }
}

/// Map a remote tree path to its local project path, respecting both `remote_root` and `local_root`.
pub(crate) fn resolve_local_counterpart_path(
    project_root: &Path,
    local_root: Option<&str>,
    remote_root: Option<&str>,
    remote_path: &str,
) -> (String, PathBuf) {
    let trimmed_path = remote_path.trim_matches('/');
    let rel = if let Some(r_root) = remote_root {
        let trimmed_root = r_root.trim_matches('/');
        if !trimmed_root.is_empty() {
            if let Some(stripped) = trimmed_path.strip_prefix(trimmed_root) {
                stripped.trim_start_matches('/').to_string()
            } else {
                trimmed_path.to_string()
            }
        } else {
            trimmed_path.to_string()
        }
    } else {
        trimmed_path.to_string()
    };

    let base = match local_root.map(str::trim).filter(|s| !s.is_empty() && *s != ".") {
        Some(lr) => {
            let lr_path = Path::new(lr);
            if lr_path.is_absolute() {
                lr_path.to_path_buf()
            } else {
                project_root.join(lr_path)
            }
        }
        None => project_root.to_path_buf(),
    };

    let full = base.join(&rel);
    (rel, full)
}

/// Parse a 3-digit or 4-digit octal permission string into 9 rwx bits (Owner R/W/X, Group R/W/X, Other R/W/X).
pub(crate) fn octal_to_bits(mode: &str) -> Option<[bool; 9]> {
    let trimmed = mode.trim();
    let three = match trimmed.len() {
        3 => trimmed,
        4 => &trimmed[1..],
        _ => return None,
    };
    let bytes = three.as_bytes();
    if !bytes.iter().all(|b| (b'0'..=b'7').contains(b)) {
        return None;
    }
    let mut bits = [false; 9];
    for (group_ix, &ch) in bytes.iter().enumerate() {
        let digit = ch - b'0';
        bits[group_ix * 3] = (digit & 4) != 0;
        bits[group_ix * 3 + 1] = (digit & 2) != 0;
        bits[group_ix * 3 + 2] = (digit & 1) != 0;
    }
    Some(bits)
}

/// Convert 9 rwx bits back into a 3-digit octal string (e.g. `"755"`).
pub(crate) fn bits_to_octal(bits: &[bool; 9]) -> String {
    let mut out = String::with_capacity(3);
    for group_ix in 0..3 {
        let mut digit = 0u8;
        if bits[group_ix * 3] {
            digit |= 4;
        }
        if bits[group_ix * 3 + 1] {
            digit |= 2;
        }
        if bits[group_ix * 3 + 2] {
            digit |= 1;
        }
        out.push((b'0' + digit) as char);
    }
    out
}

pub struct RemoteRenameModal {
    workspace: WeakEntity<Workspace>,
    panel: WeakEntity<PhpPanel>,
    server_name: String,
    old_path: String,
    root: PathBuf,
    name_editor: Entity<Editor>,
    focus_handle: FocusHandle,
    busy: bool,
    error: Option<SharedString>,
}

impl EventEmitter<DismissEvent> for RemoteRenameModal {}
impl ModalView for RemoteRenameModal {}

impl Focusable for RemoteRenameModal {
    fn focus_handle(&self, _cx: &App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

impl RemoteRenameModal {
    pub fn open(
        workspace: WeakEntity<Workspace>,
        panel: WeakEntity<PhpPanel>,
        server_name: String,
        old_path: String,
        root: PathBuf,
        window: &mut Window,
        cx: &mut App,
    ) {
        let window_handle = window.window_handle();
        cx.defer(move |cx| {
            window_handle
                .update(cx, |_, window, cx| {
                    workspace
                        .update(cx, |workspace, cx| {
                            let ws = workspace.weak_handle();
                            workspace.toggle_modal(window, cx, move |window, cx| {
                                RemoteRenameModal::new(
                                    ws,
                                    panel,
                                    server_name,
                                    old_path,
                                    root,
                                    window,
                                    cx,
                                )
                            });
                        })
                        .ok();
                })
                .ok();
        });
    }

    fn new(
        workspace: WeakEntity<Workspace>,
        panel: WeakEntity<PhpPanel>,
        server_name: String,
        old_path: String,
        root: PathBuf,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let focus_handle = cx.focus_handle();
        let current_name = old_path
            .trim_matches('/')
            .rsplit('/')
            .next()
            .unwrap_or(&old_path)
            .to_string();
        let name_editor = cx.new(|cx| {
            let mut ed = Editor::single_line(window, cx);
            ed.set_text(current_name, window, cx);
            ed.set_placeholder_text("New name", window, cx);
            ed
        });
        let ed_focus = name_editor.read(cx).focus_handle(cx);
        window.focus(&ed_focus, cx);

        Self {
            workspace,
            panel,
            server_name,
            old_path,
            root,
            name_editor,
            focus_handle,
            busy: false,
            error: None,
        }
    }

    fn submit(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.busy {
            return;
        }
        let entered = self.name_editor.read(cx).text(cx);
        let new_path = match compute_renamed_path(&self.old_path, &entered) {
            Ok(p) => p,
            Err(msg) => {
                self.error = Some(msg.into());
                cx.notify();
                return;
            }
        };

        self.busy = true;
        self.error = None;
        let server = self.server_name.clone();
        let old_path = self.old_path.clone();
        let new_path_clone = new_path.clone();
        let root = self.root.clone();
        let panel = self.panel.clone();
        let workspace = self.workspace.clone();

        set_deploy_transfer_started(format!("Renaming {old_path} → {new_path} on {server}…"), cx);
        cx.notify();

        let task = cx.background_spawn(async move {
            let output = std::process::Command::new(resolve_helper_tool("php-deploy"))
                .current_dir(&root)
                .arg("rename")
                .arg("--server")
                .arg(&server)
                .arg("--path")
                .arg(&old_path)
                .arg("--to")
                .arg(&new_path_clone)
                .output()
                .map_err(|e| e.to_string())?;
            if output.status.success() {
                Ok(())
            } else {
                let err = String::from_utf8_lossy(&output.stderr);
                let out = String::from_utf8_lossy(&output.stdout);
                let msg = err
                    .lines()
                    .chain(out.lines())
                    .find(|l| !l.trim().is_empty())
                    .map(|l| l.trim().to_string())
                    .unwrap_or_else(|| "rename failed".to_string());
                Err(msg)
            }
        });

        cx.spawn_in(window, async move |this, cx| {
            let res = task.await;
            this.update_in(cx, |this, _window, cx| {
                this.busy = false;
                match res {
                    Ok(()) => {
                        let msg = format!("Renamed to {new_path}");
                        set_deploy_transfer_finished(true, msg.clone(), cx);
                        let parent = remote_parent_path(&this.old_path);
                        let server = this.server_name.clone();
                        let root = this.root.clone();
                        if let Some(panel) = panel.upgrade() {
                            panel.update(cx, |panel, cx| {
                                panel.saved_message = Some(msg.clone());
                                panel.load_remote_dir(server, parent, root, cx);
                                cx.notify();
                            });
                        }
                        if let Some(ws) = workspace.upgrade() {
                            ws.update(cx, |ws, cx| {
                                ws.show_toast(
                                    Toast::new(
                                        NotificationId::unique::<DeployNotification>(),
                                        msg,
                                    )
                                    .autohide(),
                                    cx,
                                );
                            });
                        }
                        cx.emit(DismissEvent);
                    }
                    Err(err) => {
                        set_deploy_transfer_finished(false, format!("Rename failed: {err}"), cx);
                        this.error = Some(err.into());
                        cx.notify();
                    }
                }
            })
            .log_err();
        })
        .detach();
    }

    fn cancel(&mut self, _: &menu::Cancel, _window: &mut Window, cx: &mut Context<Self>) {
        cx.emit(DismissEvent);
    }

    fn confirm(&mut self, _: &menu::Confirm, window: &mut Window, cx: &mut Context<Self>) {
        self.submit(window, cx);
    }
}

impl Render for RemoteRenameModal {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let colors = cx.theme().colors().clone();
        let busy = self.busy;
        v_flex()
            .id("remote-rename-modal")
            .key_context("RemoteRenameModal")
            .track_focus(&self.focus_handle)
            .on_action(cx.listener(Self::cancel))
            .on_action(cx.listener(Self::confirm))
            .w(rems(30.))
            .elevation_3(cx)
            .rounded_lg()
            .border_1()
            .border_color(colors.border)
            .bg(colors.elevated_surface_background)
            .overflow_hidden()
            .child(
                v_flex()
                    .gap_1()
                    .p_3()
                    .border_b_1()
                    .border_color(colors.border_variant)
                    .child(
                        h_flex()
                            .gap_2()
                            .items_center()
                            .child(Icon::new(IconName::Pencil).size(IconSize::Small).color(Color::Accent))
                            .child(Headline::new("Rename Remote Entry").size(HeadlineSize::Small)),
                    )
                    .child(
                        Label::new(format!("{}: {}", self.server_name, self.old_path))
                            .size(LabelSize::Small)
                            .color(Color::Muted)
                            .truncate(),
                    ),
            )
            .child(
                v_flex()
                    .p_3()
                    .gap_2()
                    .child(Label::new("New name:").size(LabelSize::Small).color(Color::Muted))
                    .child(
                        div()
                            .w_full()
                            .rounded_md()
                            .border_1()
                            .border_color(colors.border_focused)
                            .bg(colors.editor_background)
                            .px_2()
                            .py_1()
                            .child(self.name_editor.clone()),
                    )
                    .when_some(self.error.clone(), |this, err| {
                        this.child(Label::new(err).size(LabelSize::Small).color(Color::Error))
                    }),
            )
            .child(
                h_flex()
                    .w_full()
                    .justify_end()
                    .gap_2()
                    .p_3()
                    .border_t_1()
                    .border_color(colors.border_variant)
                    .child(
                        Button::new("remote-rename-cancel", "Cancel")
                            .style(ButtonStyle::Outlined)
                            .on_click(cx.listener(|_this, _, _window, cx| {
                                cx.emit(DismissEvent);
                            })),
                    )
                    .child(
                        Button::new("remote-rename-ok", "Rename")
                            .style(ButtonStyle::Filled)
                            .loading(busy)
                            .disabled(busy)
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.submit(window, cx);
                            })),
                    ),
            )
    }
}

pub struct RemoteChmodModal {
    workspace: WeakEntity<Workspace>,
    panel: WeakEntity<PhpPanel>,
    server_name: String,
    remote_path: String,
    root: PathBuf,
    bits: [bool; 9],
    mode_editor: Entity<Editor>,
    focus_handle: FocusHandle,
    busy: bool,
    error: Option<SharedString>,
}

impl EventEmitter<DismissEvent> for RemoteChmodModal {}
impl ModalView for RemoteChmodModal {}

impl Focusable for RemoteChmodModal {
    fn focus_handle(&self, _cx: &App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

impl RemoteChmodModal {
    pub fn open(
        workspace: WeakEntity<Workspace>,
        panel: WeakEntity<PhpPanel>,
        server_name: String,
        remote_path: String,
        is_dir: bool,
        root: PathBuf,
        window: &mut Window,
        cx: &mut App,
    ) {
        let window_handle = window.window_handle();
        cx.defer(move |cx| {
            window_handle
                .update(cx, |_, window, cx| {
                    workspace
                        .update(cx, |workspace, cx| {
                            let ws = workspace.weak_handle();
                            workspace.toggle_modal(window, cx, move |window, cx| {
                                RemoteChmodModal::new(
                                    ws,
                                    panel,
                                    server_name,
                                    remote_path,
                                    is_dir,
                                    root,
                                    window,
                                    cx,
                                )
                            });
                        })
                        .ok();
                })
                .ok();
        });
    }

    fn new(
        workspace: WeakEntity<Workspace>,
        panel: WeakEntity<PhpPanel>,
        server_name: String,
        remote_path: String,
        is_dir: bool,
        root: PathBuf,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let focus_handle = cx.focus_handle();
        let default_mode = if is_dir { "755" } else { "644" };
        let bits = octal_to_bits(default_mode).unwrap_or([true, true, false, true, false, false, true, false, false]);
        let mode_editor = cx.new(|cx| {
            let mut ed = Editor::single_line(window, cx);
            ed.set_text(default_mode, window, cx);
            ed.set_placeholder_text("644", window, cx);
            ed
        });
        let ed_focus = mode_editor.read(cx).focus_handle(cx);
        window.focus(&ed_focus, cx);

        Self {
            workspace,
            panel,
            server_name,
            remote_path,
            root,
            bits,
            mode_editor,
            focus_handle,
            busy: false,
            error: None,
        }
    }

    fn set_mode_str(&mut self, mode: &str, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(bits) = octal_to_bits(mode) {
            self.bits = bits;
        }
        let val = mode.to_string();
        self.mode_editor.update(cx, |ed, cx| {
            ed.set_text(val, window, cx);
        });
        self.error = None;
        cx.notify();
    }

    fn toggle_bit(&mut self, ix: usize, window: &mut Window, cx: &mut Context<Self>) {
        self.bits[ix] = !self.bits[ix];
        let octal = bits_to_octal(&self.bits);
        self.mode_editor.update(cx, |ed, cx| {
            ed.set_text(octal, window, cx);
        });
        self.error = None;
        cx.notify();
    }

    fn submit(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.busy {
            return;
        }
        let raw_mode = self.mode_editor.read(cx).text(cx).trim().to_string();
        if !(3..=4).contains(&raw_mode.len())
            || !raw_mode.bytes().all(|b| (b'0'..=b'7').contains(&b))
        {
            self.error = Some("Enter a valid 3 or 4 digit octal mode (e.g. 644, 755, 775).".into());
            cx.notify();
            return;
        }

        self.busy = true;
        self.error = None;
        let server = self.server_name.clone();
        let path = self.remote_path.clone();
        let mode = raw_mode.clone();
        let root = self.root.clone();
        let panel = self.panel.clone();
        let workspace = self.workspace.clone();

        set_deploy_transfer_started(format!("Setting permissions {mode} on {path}…"), cx);
        cx.notify();

        let task = cx.background_spawn(async move {
            let output = std::process::Command::new(resolve_helper_tool("php-deploy"))
                .current_dir(&root)
                .arg("chmod")
                .arg("--server")
                .arg(&server)
                .arg("--path")
                .arg(&path)
                .arg("--mode")
                .arg(&mode)
                .output()
                .map_err(|e| e.to_string())?;
            if output.status.success() {
                Ok(())
            } else {
                let err = String::from_utf8_lossy(&output.stderr);
                let out = String::from_utf8_lossy(&output.stdout);
                let msg = err
                    .lines()
                    .chain(out.lines())
                    .find(|l| !l.trim().is_empty())
                    .map(|l| l.trim().to_string())
                    .unwrap_or_else(|| "chmod failed".to_string());
                Err(msg)
            }
        });

        cx.spawn_in(window, async move |this, cx| {
            let res = task.await;
            this.update_in(cx, |this, _window, cx| {
                this.busy = false;
                match res {
                    Ok(()) => {
                        let msg = format!("Permissions {raw_mode} applied to {}", this.remote_path);
                        set_deploy_transfer_finished(true, msg.clone(), cx);
                        if let Some(panel) = panel.upgrade() {
                            panel.update(cx, |panel, cx| {
                                panel.saved_message = Some(msg.clone());
                                cx.notify();
                            });
                        }
                        if let Some(ws) = workspace.upgrade() {
                            ws.update(cx, |ws, cx| {
                                ws.show_toast(
                                    Toast::new(
                                        NotificationId::unique::<DeployNotification>(),
                                        msg,
                                    )
                                    .autohide(),
                                    cx,
                                );
                            });
                        }
                        cx.emit(DismissEvent);
                    }
                    Err(err) => {
                        set_deploy_transfer_finished(false, format!("chmod failed: {err}"), cx);
                        this.error = Some(err.into());
                        cx.notify();
                    }
                }
            })
            .log_err();
        })
        .detach();
    }

    fn cancel(&mut self, _: &menu::Cancel, _window: &mut Window, cx: &mut Context<Self>) {
        cx.emit(DismissEvent);
    }

    fn confirm(&mut self, _: &menu::Confirm, window: &mut Window, cx: &mut Context<Self>) {
        self.submit(window, cx);
    }
}

impl Render for RemoteChmodModal {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let colors = cx.theme().colors().clone();
        let busy = self.busy;
        let current_text = self.mode_editor.read(cx).text(cx);
        let live_bits = octal_to_bits(&current_text).unwrap_or(self.bits);

        let group_row = |label: &'static str, base_ix: usize, cx: &mut Context<Self>| {
            let r = live_bits[base_ix];
            let w = live_bits[base_ix + 1];
            let x = live_bits[base_ix + 2];
            h_flex()
                .w_full()
                .items_center()
                .gap_4()
                .child(div().w(px(64.)).child(Label::new(label).size(LabelSize::Small).weight(FontWeight::MEDIUM)))
                .child(
                    h_flex()
                        .gap_1p5()
                        .items_center()
                        .child(
                            Checkbox::new(("chmod-r", base_ix), if r { ToggleState::Selected } else { ToggleState::Unselected })
                                .on_click(cx.listener(move |this, _, window, cx| {
                                    this.bits = live_bits;
                                    this.toggle_bit(base_ix, window, cx);
                                })),
                        )
                        .child(Label::new("Read").size(LabelSize::Small)),
                )
                .child(
                    h_flex()
                        .gap_1p5()
                        .items_center()
                        .child(
                            Checkbox::new(("chmod-w", base_ix), if w { ToggleState::Selected } else { ToggleState::Unselected })
                                .on_click(cx.listener(move |this, _, window, cx| {
                                    this.bits = live_bits;
                                    this.toggle_bit(base_ix + 1, window, cx);
                                })),
                        )
                        .child(Label::new("Write").size(LabelSize::Small)),
                )
                .child(
                    h_flex()
                        .gap_1p5()
                        .items_center()
                        .child(
                            Checkbox::new(("chmod-x", base_ix), if x { ToggleState::Selected } else { ToggleState::Unselected })
                                .on_click(cx.listener(move |this, _, window, cx| {
                                    this.bits = live_bits;
                                    this.toggle_bit(base_ix + 2, window, cx);
                                })),
                        )
                        .child(Label::new("Execute").size(LabelSize::Small)),
                )
        };

        v_flex()
            .id("remote-chmod-modal")
            .key_context("RemoteChmodModal")
            .track_focus(&self.focus_handle)
            .on_action(cx.listener(Self::cancel))
            .on_action(cx.listener(Self::confirm))
            .w(rems(32.))
            .elevation_3(cx)
            .rounded_lg()
            .border_1()
            .border_color(colors.border)
            .bg(colors.elevated_surface_background)
            .overflow_hidden()
            .child(
                v_flex()
                    .gap_1()
                    .p_3()
                    .border_b_1()
                    .border_color(colors.border_variant)
                    .child(
                        h_flex()
                            .gap_2()
                            .items_center()
                            .child(Icon::new(IconName::Lock).size(IconSize::Small).color(Color::Accent))
                            .child(Headline::new("Change Permissions").size(HeadlineSize::Small)),
                    )
                    .child(
                        Label::new(format!("{}: {}", self.server_name, self.remote_path))
                            .size(LabelSize::Small)
                            .color(Color::Muted)
                            .truncate(),
                    ),
            )
            .child(
                v_flex()
                    .p_3()
                    .gap_2p5()
                    .child(group_row("Owner", 0, cx))
                    .child(group_row("Group", 3, cx))
                    .child(group_row("Other", 6, cx))
                    .child(
                        h_flex()
                            .pt_1()
                            .gap_2()
                            .items_center()
                            .child(Label::new("Octal:").size(LabelSize::Small).color(Color::Muted))
                            .child(
                                div()
                                    .w(px(76.))
                                    .rounded_md()
                                    .border_1()
                                    .border_color(colors.border_focused)
                                    .bg(colors.editor_background)
                                    .px_2()
                                    .py_0p5()
                                    .child(self.mode_editor.clone()),
                            )
                            .children(["644", "755", "775", "600", "777"].into_iter().enumerate().map(|(ix, preset)| {
                                Button::new(("chmod-preset", ix), preset)
                                    .size(ButtonSize::Compact)
                                    .style(if current_text.trim() == preset {
                                        ButtonStyle::Filled
                                    } else {
                                        ButtonStyle::Subtle
                                    })
                                    .on_click(cx.listener(move |this, _, window, cx| {
                                        this.set_mode_str(preset, window, cx);
                                    }))
                            })),
                    )
                    .when_some(self.error.clone(), |this, err| {
                        this.child(Label::new(err).size(LabelSize::Small).color(Color::Error))
                    }),
            )
            .child(
                h_flex()
                    .w_full()
                    .justify_end()
                    .gap_2()
                    .p_3()
                    .border_t_1()
                    .border_color(colors.border_variant)
                    .child(
                        Button::new("remote-chmod-cancel", "Cancel")
                            .style(ButtonStyle::Outlined)
                            .on_click(cx.listener(|_this, _, _window, cx| {
                                cx.emit(DismissEvent);
                            })),
                    )
                    .child(
                        Button::new("remote-chmod-ok", "Apply")
                            .style(ButtonStyle::Filled)
                            .loading(busy)
                            .disabled(busy)
                            .tooltip(Tooltip::text("Apply permissions via php-deploy chmod"))
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.submit(window, cx);
                            })),
                    ),
            )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn computes_renamed_remote_paths() {
        assert_eq!(
            compute_renamed_path("backend/views/show_new.php", "show_v2.php").unwrap(),
            "backend/views/show_v2.php"
        );
        assert_eq!(
            compute_renamed_path("index.php", "home.php").unwrap(),
            "home.php"
        );
        assert!(compute_renamed_path("index.php", "index.php").is_err());
        assert!(compute_renamed_path("index.php", "../bad.php").is_err());
        assert!(compute_renamed_path("index.php", "   ").is_err());
    }

    #[test]
    fn computes_paste_destination_with_same_dir_copy_suffix() {
        assert_eq!(
            compute_paste_destination("views/show_new.php", "views", false),
            "views/show_new_copy.php"
        );
        assert_eq!(
            compute_paste_destination("views/show_new.php", "other", false),
            "other/show_new.php"
        );
        assert_eq!(
            compute_paste_destination("views/show_new.php", "other", true),
            "other/show_new.php"
        );
    }

    #[test]
    fn formats_remote_absolute_path_and_local_counterpart() {
        assert_eq!(
            format_remote_absolute_path(
                Some("/djak.newsystems.pl"),
                "backend/modules/settlement/views/user/show_new.php"
            ),
            "/djak.newsystems.pl/backend/modules/settlement/views/user/show_new.php"
        );
        let (rel, local) = resolve_local_counterpart_path(
            Path::new("/work/app"),
            Some("src"),
            Some("/djak.newsystems.pl"),
            "backend/show_new.php",
        );
        assert_eq!(rel, "backend/show_new.php");
        assert_eq!(local, PathBuf::from("/work/app/src/backend/show_new.php"));
    }

    #[test]
    fn round_trips_octal_permissions_and_bits() {
        let bits = octal_to_bits("755").unwrap();
        assert_eq!(bits, [true, true, true, true, false, true, true, false, true]);
        assert_eq!(bits_to_octal(&bits), "755");
        assert_eq!(bits_to_octal(&octal_to_bits("644").unwrap()), "644");
        assert!(octal_to_bits("999").is_none());
    }
}
