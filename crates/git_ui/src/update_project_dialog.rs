use std::path::{Path, PathBuf};

use gpui::{
    App, Context, DismissEvent, Entity, EventEmitter, FocusHandle, Focusable, FontWeight,
    SharedString, Task, Window, div, px, rems,
};
use notifications::status_toast::StatusToast;
use project::git_store::Repository;
use ui::{
    Banner, Button, ButtonStyle, Checkbox, Color, Headline, HeadlineSize, Icon, IconName, IconSize,
    Label, LabelSize, Severity, TintColor, ToggleState, Tooltip, prelude::*,
};
use workspace::{ModalView, Workspace};

use crate::push_dialog::read_head_branch_from_git_dir;

gpui::actions!(update_project_dialog, [OpenUpdateProjectDialog]);

#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub enum PullStrategy {
    #[default]
    Merge,
    Rebase,
    FastForwardOnly,
}

impl PullStrategy {
    pub fn label(self) -> &'static str {
        match self {
            Self::Merge => "Merge",
            Self::Rebase => "Rebase",
            Self::FastForwardOnly => "Fast-forward only",
        }
    }

    pub fn title(self) -> &'static str {
        match self {
            Self::Merge => "Merge the incoming changes into the current branch",
            Self::Rebase => "Rebase the current branch on top of the incoming changes",
            Self::FastForwardOnly => "Fast-forward only (abort if branches diverged)",
        }
    }

    pub fn description(self) -> &'static str {
        match self {
            Self::Merge => "git pull --no-rebase — preserves local commits and creates a merge commit if needed",
            Self::Rebase => "git pull --rebase — replays local commits cleanly on top of incoming commits",
            Self::FastForwardOnly => "git pull --ff-only — updates only when local branch has no diverging commits",
        }
    }

    pub fn pull_flag(self) -> &'static str {
        match self {
            Self::Merge => "--no-rebase",
            Self::Rebase => "--rebase",
            Self::FastForwardOnly => "--ff-only",
        }
    }

    pub fn config_hint(self) -> &'static str {
        match self {
            Self::Merge => "pull.rebase = false",
            Self::Rebase => "pull.rebase = true",
            Self::FastForwardOnly => "pull.ff = only",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub enum SaveConfigScope {
    #[default]
    Once,
    Repository,
    Global,
}

impl SaveConfigScope {
    fn label(self) -> &'static str {
        match self {
            Self::Once => "Just this once",
            Self::Repository => "Save for this repo",
            Self::Global => "Save globally",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PullErrorKind {
    Conflicts,
    UnrelatedHistories,
    DirtyWorkingTree,
    Other,
}

/// Returns true when `git pull` failed because local and remote branches diverged
/// and Git requires choosing Merge vs Rebase vs Fast-forward only.
pub fn is_divergent_branches_error(message: &str) -> bool {
    let lower = message.to_ascii_lowercase();
    lower.contains("divergent branches")
        || lower.contains("need to specify how to reconcile")
        || lower.contains("not possible to fast-forward")
        || lower.contains("cannot fast-forward")
        || lower.contains("refusing to merge unrelated histories")
}

pub fn detect_pull_error_kind(message: &str) -> PullErrorKind {
    let lower = message.to_ascii_lowercase();
    if lower.contains("conflict")
        || lower.contains("could not apply")
        || lower.contains("automatic merge failed")
        || lower.contains("fix conflicts")
    {
        PullErrorKind::Conflicts
    } else if lower.contains("refusing to merge unrelated histories") {
        PullErrorKind::UnrelatedHistories
    } else if lower.contains("would be overwritten by merge")
        || lower.contains("please commit or stash them")
        || lower.contains("cannot pull with rebase: you have unstaged changes")
        || lower.contains("cannot pull with rebase: your index contains uncommitted changes")
    {
        PullErrorKind::DirtyWorkingTree
    } else {
        PullErrorKind::Other
    }
}

fn read_configured_pull_strategy(work_dir: &Path) -> Option<PullStrategy> {
    let ff = std::process::Command::new("git")
        .current_dir(work_dir)
        .args(["config", "--get", "pull.ff"])
        .output()
        .ok()
        .filter(|o| o.status.success())
        .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_ascii_lowercase());
    if ff.as_deref() == Some("only") {
        return Some(PullStrategy::FastForwardOnly);
    }

    let rebase = std::process::Command::new("git")
        .current_dir(work_dir)
        .args(["config", "--get", "pull.rebase"])
        .output()
        .ok()
        .filter(|o| o.status.success())
        .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_ascii_lowercase());

    match rebase.as_deref() {
        Some("true") | Some("merges") | Some("interactive") | Some("preserve") => {
            Some(PullStrategy::Rebase)
        }
        Some("false") => Some(PullStrategy::Merge),
        _ => None,
    }
}

fn apply_pull_config(
    work_dir: &Path,
    strategy: PullStrategy,
    scope: SaveConfigScope,
) -> Result<(), String> {
    if scope == SaveConfigScope::Once {
        return Ok(());
    }
    let scope_flag = match scope {
        SaveConfigScope::Repository => None,
        SaveConfigScope::Global => Some("--global"),
        SaveConfigScope::Once => return Ok(()),
    };

    let run_cfg = |args: &[&str]| -> Result<(), String> {
        let mut cmd = std::process::Command::new("git");
        cmd.current_dir(work_dir).arg("config");
        if let Some(flag) = scope_flag {
            cmd.arg(flag);
        }
        cmd.args(args);
        let out = cmd.output().map_err(|e| format!("Failed to run git config: {e}"))?;
        if out.status.success() {
            Ok(())
        } else {
            let err = String::from_utf8_lossy(&out.stderr).trim().to_string();
            Err(if err.is_empty() {
                "git config failed".to_string()
            } else {
                err
            })
        }
    };

    let unset_cfg = |key: &str| {
        let mut cmd = std::process::Command::new("git");
        cmd.current_dir(work_dir).arg("config");
        if let Some(flag) = scope_flag {
            cmd.arg(flag);
        }
        let _ = cmd.args(["--unset-all", key]).output();
    };

    match strategy {
        PullStrategy::Merge => {
            unset_cfg("pull.ff");
            run_cfg(&["pull.rebase", "false"])
        }
        PullStrategy::Rebase => {
            unset_cfg("pull.ff");
            run_cfg(&["pull.rebase", "true"])
        }
        PullStrategy::FastForwardOnly => {
            unset_cfg("pull.rebase");
            run_cfg(&["pull.ff", "only"])
        }
    }
}

pub struct UpdateProjectDialog {
    workspace: gpui::WeakEntity<Workspace>,
    repository: Entity<Repository>,
    work_dir: PathBuf,
    focus_handle: FocusHandle,
    repo_name: SharedString,
    branch_name: SharedString,
    remote_name: SharedString,
    has_upstream: bool,
    divergent_notice: Option<SharedString>,
    strategy: PullStrategy,
    save_scope: SaveConfigScope,
    auto_stash: bool,
    running: bool,
    error_message: Option<SharedString>,
    error_kind: PullErrorKind,
    _init_task: Task<()>,
}

impl EventEmitter<DismissEvent> for UpdateProjectDialog {}
impl ModalView for UpdateProjectDialog {}

impl Focusable for UpdateProjectDialog {
    fn focus_handle(&self, _cx: &App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

impl UpdateProjectDialog {
    /// Opens the PhpStorm-style Update Project dialog (`Git → Update Project…`).
    pub fn open(
        workspace: gpui::WeakEntity<Workspace>,
        repository: Option<Entity<Repository>>,
        window: &mut Window,
        cx: &mut App,
    ) {
        Self::open_internal(workspace, repository, None, None, window, cx);
    }

    /// Opens the dialog automatically when `git pull` fails due to divergent branches.
    pub fn open_for_divergent(
        workspace: gpui::WeakEntity<Workspace>,
        repository: Option<Entity<Repository>>,
        remote_name: Option<String>,
        error_hint: Option<String>,
        window: &mut Window,
        cx: &mut App,
    ) {
        Self::open_internal(workspace, repository, remote_name, error_hint, window, cx);
    }

    fn open_internal(
        workspace: gpui::WeakEntity<Workspace>,
        repository: Option<Entity<Repository>>,
        remote_override: Option<String>,
        divergent_error: Option<String>,
        window: &mut Window,
        cx: &mut App,
    ) {
        let Some(repository) = repository else {
            return;
        };
        let window_handle = window.window_handle();
        cx.defer(move |cx| {
            window_handle
                .update(cx, |_, window, cx| {
                    workspace
                        .update(cx, |workspace, cx| {
                            let weak_workspace = workspace.weak_handle();
                            workspace.toggle_modal(window, cx, move |window, cx| {
                                UpdateProjectDialog::new(
                                    weak_workspace,
                                    repository,
                                    remote_override,
                                    divergent_error,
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
        workspace: gpui::WeakEntity<Workspace>,
        repository: Entity<Repository>,
        remote_override: Option<String>,
        divergent_error: Option<String>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let focus_handle = cx.focus_handle();
        let work_dir = repository.read(cx).work_directory_abs_path.to_path_buf();

        let (repo_name, branch_name, remote_name, has_upstream) = {
            let repo = repository.read(cx);
            let repo_name = repo
                .work_directory_abs_path
                .file_name()
                .map(|n| n.to_string_lossy().to_string())
                .unwrap_or_else(|| repo.work_directory_abs_path.display().to_string());

            if let Some(branch) = repo.branch.as_ref() {
                let has_upstream = branch.upstream.is_some();
                let remote = remote_override
                    .clone()
                    .or_else(|| {
                        branch
                            .upstream
                            .as_ref()
                            .and_then(|u| u.remote_name())
                            .map(ToOwned::to_owned)
                    })
                    .unwrap_or_else(|| "origin".to_string());
                (
                    SharedString::from(repo_name),
                    SharedString::from(branch.name().to_owned()),
                    SharedString::from(remote),
                    has_upstream,
                )
            } else {
                let head = read_head_branch_from_git_dir(&work_dir)
                    .unwrap_or_else(|| "HEAD".to_string());
                (
                    SharedString::from(repo_name),
                    SharedString::from(head),
                    SharedString::from(remote_override.unwrap_or_else(|| "origin".to_string())),
                    false,
                )
            }
        };

        let is_divergent = divergent_error.is_some();
        let initial_error_kind = divergent_error
            .as_deref()
            .map(detect_pull_error_kind)
            .unwrap_or(PullErrorKind::Other);
        let divergent_notice = if is_divergent {
            match initial_error_kind {
                PullErrorKind::UnrelatedHistories => Some(SharedString::from(
                    "Local and remote branches have unrelated histories. Choose Merge or click \"Merge Unrelated Histories\" below.",
                )),
                PullErrorKind::DirtyWorkingTree => Some(SharedString::from(
                    "You have uncommitted local changes that would be overwritten. Click \"Stash, Pull & Pop\" below to update safely.",
                )),
                PullErrorKind::Conflicts => Some(SharedString::from(
                    "Pull stopped due to merge conflicts. Resolve conflicts in the GUI or abort the operation below.",
                )),
                PullErrorKind::Other => Some(SharedString::from(
                    "Your local branch and remote branch have diverged. Choose how to reconcile incoming changes (Merge or Rebase).",
                )),
            }
        } else {
            None
        };

        let default_scope = if is_divergent && initial_error_kind == PullErrorKind::Other {
            SaveConfigScope::Repository
        } else {
            SaveConfigScope::Once
        };

        let show_initial_error = matches!(
            initial_error_kind,
            PullErrorKind::UnrelatedHistories
                | PullErrorKind::DirtyWorkingTree
                | PullErrorKind::Conflicts
        );

        let dir_for_probe = work_dir.clone();
        let init_task = cx.spawn_in(window, async move |this, cx| {
            let configured = cx
                .background_executor()
                .spawn(async move { read_configured_pull_strategy(&dir_for_probe) })
                .await;
            if let Some(strategy) = configured {
                this.update(cx, |this, cx| {
                    // If user hit ff-only divergence, default them to Merge so they can resolve immediately.
                    if is_divergent && strategy == PullStrategy::FastForwardOnly {
                        this.strategy = PullStrategy::Merge;
                    } else {
                        this.strategy = strategy;
                    }
                    cx.notify();
                })
                .ok();
            }
        });

        Self {
            workspace,
            repository,
            work_dir,
            focus_handle,
            repo_name,
            branch_name,
            remote_name,
            has_upstream,
            divergent_notice,
            strategy: PullStrategy::Merge,
            save_scope: default_scope,
            auto_stash: true,
            running: false,
            error_message: if show_initial_error {
                divergent_error.map(SharedString::from)
            } else {
                None
            },
            error_kind: initial_error_kind,
            _init_task: init_task,
        }
    }

    fn discard_local_and_pull(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.running {
            return;
        }
        let prompt = window.prompt(
            gpui::PromptLevel::Warning,
            "Discard uncommitted local changes and pull?",
            Some("This permanently resets tracked modified files (git checkout -- .) before pulling."),
            &["Discard & Pull", "Cancel"],
            cx,
        );
        let work_dir = self.work_dir.clone();
        let repo = self.repository.clone();
        cx.spawn_in(window, async move |this, cx| {
            if prompt.await.ok() != Some(0) {
                return;
            }
            let reset_res = cx
                .background_executor()
                .spawn(async move {
                    let out = std::process::Command::new("git")
                        .current_dir(&work_dir)
                        .args(["checkout", "--", "."])
                        .output()
                        .map_err(|e| format!("Failed to discard local changes: {e}"))?;
                    if out.status.success() {
                        Ok(())
                    } else {
                        let err = String::from_utf8_lossy(&out.stderr).trim().to_string();
                        Err(if err.is_empty() {
                            "Failed to discard local changes.".to_string()
                        } else {
                            err
                        })
                    }
                })
                .await;
            this.update_in(cx, |this, window, cx| {
                repo.update(cx, |repo, cx| repo.refresh(cx));
                match reset_res {
                    Ok(()) => {
                        this.execute_pull(false, false, window, cx);
                    }
                    Err(err) => {
                        this.error_kind = PullErrorKind::Other;
                        this.error_message = Some(err.into());
                        cx.notify();
                    }
                }
            })
            .ok();
        })
        .detach();
    }

    fn execute_pull(
        &mut self,
        allow_unrelated_histories: bool,
        auto_stash: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.running {
            return;
        }
        self.running = true;
        self.error_message = None;
        self.error_kind = PullErrorKind::Other;
        cx.notify();

        let work_dir = self.work_dir.clone();
        let strategy = self.strategy;
        let save_scope = self.save_scope;
        let remote = self.remote_name.to_string();
        let branch = self.branch_name.to_string();
        let has_upstream = self.has_upstream;
        let repo = self.repository.clone();
        let workspace = self.workspace.clone();

        enum PullOutcome {
            Clean(String),
            Conflicts { message: String },
        }

        cx.spawn_in(window, async move |this, cx| {
            let result: Result<PullOutcome, String> = cx
                .background_executor()
                .spawn(async move {
                    apply_pull_config(&work_dir, strategy, save_scope)?;

                    let mut stashed = false;
                    if auto_stash && strategy != PullStrategy::Rebase {
                        let stash_out = std::process::Command::new("git")
                            .current_dir(&work_dir)
                            .args([
                                "stash",
                                "push",
                                "-u",
                                "-m",
                                "PhpWorkbench auto-stash before pull",
                            ])
                            .output()
                            .map_err(|e| format!("Failed to stash local changes: {e}"))?;
                        if !stash_out.status.success() {
                            let err = String::from_utf8_lossy(&stash_out.stderr).trim().to_string();
                            return Err(if err.is_empty() {
                                "Failed to stash local changes.".to_string()
                            } else {
                                err
                            });
                        }
                        let stash_stdout = String::from_utf8_lossy(&stash_out.stdout);
                        stashed = !stash_stdout.contains("No local changes to save");
                    }

                    let mut cmd = std::process::Command::new("git");
                    cmd.current_dir(&work_dir).arg("pull");
                    cmd.arg(strategy.pull_flag());
                    if strategy == PullStrategy::Merge {
                        cmd.arg("--no-edit");
                    }
                    if allow_unrelated_histories {
                        cmd.arg("--allow-unrelated-histories");
                    }
                    if auto_stash && strategy == PullStrategy::Rebase {
                        cmd.arg("--autostash");
                    }
                    if !has_upstream && !remote.is_empty() && !branch.is_empty() && branch != "HEAD" {
                        cmd.arg(&remote).arg(&branch);
                    }

                    let out = cmd
                        .output()
                        .map_err(|e| format!("Failed to run git pull: {e}"))?;

                    if out.status.success() {
                        if stashed {
                            let pop = std::process::Command::new("git")
                                .current_dir(&work_dir)
                                .args(["stash", "pop"])
                                .output();
                            if let Ok(pop_out) = pop {
                                if !pop_out.status.success() {
                                    let stderr = String::from_utf8_lossy(&pop_out.stderr).trim().to_string();
                                    let stdout = String::from_utf8_lossy(&pop_out.stdout).trim().to_string();
                                    let combined = format!("{stdout}\n{stderr}");
                                    if detect_pull_error_kind(&combined) == PullErrorKind::Conflicts {
                                        return Ok(PullOutcome::Conflicts {
                                            message: "Pull succeeded — resolve conflicts from restored local changes.".to_string(),
                                        });
                                    }
                                    return Err(format!(
                                        "Pull succeeded, but restoring stashed changes failed: {}",
                                        combined.trim()
                                    ));
                                }
                            }
                        }
                        let stdout = String::from_utf8_lossy(&out.stdout).trim().to_string();
                        Ok(PullOutcome::Clean(stdout))
                    } else {
                        let stderr = String::from_utf8_lossy(&out.stderr).trim().to_string();
                        let stdout = String::from_utf8_lossy(&out.stdout).trim().to_string();
                        let combined = match (stderr.is_empty(), stdout.is_empty()) {
                            (false, false) => format!("{stdout}\n{stderr}"),
                            (false, true) => stderr,
                            (true, false) => stdout,
                            (true, true) => "git pull failed.".to_string(),
                        };
                        if detect_pull_error_kind(&combined) == PullErrorKind::Conflicts {
                            let msg = if stashed {
                                "Merge conflicts detected (your uncommitted edits remain safely in git stash)."
                            } else {
                                "Merge conflicts detected — resolve conflicted files below."
                            };
                            return Ok(PullOutcome::Conflicts {
                                message: msg.to_string(),
                            });
                        }
                        if stashed {
                            let _ = std::process::Command::new("git")
                                .current_dir(&work_dir)
                                .args(["stash", "pop"])
                                .output();
                        }
                        Err(combined)
                    }
                })
                .await;

            this.update_in(cx, |this, window, cx| {
                this.running = false;
                repo.update(cx, |repo, cx| repo.refresh(cx));
                match result {
                    Ok(PullOutcome::Clean(summary)) => {
                        let msg = if summary.contains("Already up to date") {
                            format!("{} is already up to date", this.branch_name)
                        } else {
                            let saved_note = match save_scope {
                                SaveConfigScope::Once => "",
                                SaveConfigScope::Repository => " (saved for repo)",
                                SaveConfigScope::Global => " (saved globally)",
                            };
                            format!(
                                "Updated {} via {}{}",
                                this.branch_name,
                                strategy.label(),
                                saved_note
                            )
                        };
                        workspace
                            .update(cx, |workspace, cx| {
                                let toast = StatusToast::new(msg, cx, |toast, _| {
                                    toast.icon(
                                        Icon::new(IconName::Check)
                                            .size(IconSize::Small)
                                            .color(Color::Success),
                                    )
                                });
                                workspace.toggle_status_toast(toast, cx);
                            })
                            .ok();
                        cx.emit(DismissEvent);
                    }
                    Ok(PullOutcome::Conflicts { message }) => {
                        let work_dir = this.work_dir.clone();
                        workspace
                            .update(cx, |workspace, cx| {
                                let toast = StatusToast::new(message, cx, |toast, _| {
                                    toast.icon(
                                        Icon::new(IconName::Warning)
                                            .size(IconSize::Small)
                                            .color(Color::Warning),
                                    )
                                });
                                workspace.toggle_status_toast(toast, cx);
                            })
                            .ok();
                        cx.emit(DismissEvent);
                        crate::conflicts_dialog::ConflictsDialog::open(
                            workspace,
                            Some(repo),
                            Some(work_dir),
                            window,
                            cx,
                        );
                    }
                    Err(err) => {
                        this.error_kind = detect_pull_error_kind(&err);
                        this.error_message = Some(SharedString::from(err));
                    }
                }
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    fn abort_in_progress(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.running {
            return;
        }
        self.running = true;
        cx.notify();

        let work_dir = self.work_dir.clone();
        let is_rebase = self.strategy == PullStrategy::Rebase;
        let repo = self.repository.clone();

        cx.spawn_in(window, async move |this, cx| {
            let output = cx
                .background_executor()
                .spawn(async move {
                    let primary = if is_rebase {
                        ["rebase", "--abort"]
                    } else {
                        ["merge", "--abort"]
                    };
                    let out = std::process::Command::new("git")
                        .current_dir(&work_dir)
                        .args(primary)
                        .output();
                    if matches!(&out, Ok(o) if o.status.success()) {
                        return out;
                    }
                    let fallback = if is_rebase {
                        ["merge", "--abort"]
                    } else {
                        ["rebase", "--abort"]
                    };
                    std::process::Command::new("git")
                        .current_dir(&work_dir)
                        .args(fallback)
                        .output()
                })
                .await;

            this.update_in(cx, |this, _window, cx| {
                this.running = false;
                repo.update(cx, |repo, cx| repo.refresh(cx));
                match output {
                    Ok(o) if o.status.success() => {
                        this.error_message = None;
                        this.error_kind = PullErrorKind::Other;
                    }
                    Ok(o) => {
                        let err = String::from_utf8_lossy(&o.stderr).trim().to_string();
                        this.error_message = Some(
                            if err.is_empty() {
                                "Nothing to abort.".to_string()
                            } else {
                                err
                            }
                            .into(),
                        );
                    }
                    Err(e) => {
                        this.error_message = Some(format!("Abort failed: {e}").into());
                    }
                }
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    fn cancel(&mut self, _: &menu::Cancel, _window: &mut Window, cx: &mut Context<Self>) {
        cx.emit(DismissEvent);
    }

    fn confirm(&mut self, _: &menu::Confirm, window: &mut Window, cx: &mut Context<Self>) {
        let auto_stash = self.auto_stash || self.error_kind == PullErrorKind::DirtyWorkingTree;
        self.execute_pull(false, auto_stash, window, cx);
    }

    fn render_strategy_option(
        &self,
        strategy: PullStrategy,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let selected = self.strategy == strategy;
        let colors = cx.theme().colors();

        h_flex()
            .id(("update-strategy", strategy as usize))
            .w_full()
            .items_start()
            .gap_2p5()
            .p_2p5()
            .rounded_md()
            .border_1()
            .cursor_pointer()
            .border_color(if selected {
                colors.border_focused
            } else {
                colors.border_variant
            })
            .bg(if selected {
                colors.element_selected.opacity(0.6)
            } else {
                colors.surface_background
            })
            .hover(|this| this.bg(colors.element_hover))
            .on_click(cx.listener(move |this, _, _window, cx| {
                this.strategy = strategy;
                cx.notify();
            }))
            .child(
                div()
                    .mt(px(2.))
                    .w(px(14.))
                    .h(px(14.))
                    .flex_none()
                    .rounded_full()
                    .border_1()
                    .border_color(if selected {
                        colors.border_focused
                    } else {
                        colors.border
                    })
                    .flex()
                    .items_center()
                    .justify_center()
                    .when(selected, |this| {
                        this.child(
                            div()
                                .w(px(8.))
                                .h(px(8.))
                                .rounded_full()
                                .bg(colors.text_accent),
                        )
                    }),
            )
            .child(
                v_flex()
                    .flex_1()
                    .min_w_0()
                    .gap_0p5()
                    .child(
                        Label::new(strategy.title())
                            .size(LabelSize::Small)
                            .weight(if selected {
                                FontWeight::SEMIBOLD
                            } else {
                                FontWeight::MEDIUM
                            }),
                    )
                    .child(
                        Label::new(strategy.description())
                            .size(LabelSize::XSmall)
                            .color(Color::Muted),
                    ),
            )
    }
}

impl Render for UpdateProjectDialog {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let colors = cx.theme().colors().clone();
        let running = self.running;
        let subtitle = format!(
            "{} — {} ← {}/{}",
            self.repo_name, self.branch_name, self.remote_name, self.branch_name
        );

        v_flex()
            .id("update-project-dialog")
            .key_context("UpdateProjectDialog")
            .track_focus(&self.focus_handle)
            .on_action(cx.listener(Self::cancel))
            .on_action(cx.listener(Self::confirm))
            .w(rems(40.))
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
                            .child(
                                Icon::new(IconName::ArrowDown)
                                    .size(IconSize::Small)
                                    .color(Color::Accent),
                            )
                            .child(
                                Headline::new(match (self.divergent_notice.is_some(), self.error_kind) {
                                    (true, PullErrorKind::DirtyWorkingTree) => {
                                        "Smart Update — Local Changes"
                                    }
                                    (true, PullErrorKind::Conflicts) => "Resolve Pull Conflicts",
                                    (true, _) => "Reconcile Divergent Branches",
                                    (false, _) => "Update Project",
                                })
                                .size(HeadlineSize::Small),
                            ),
                    )
                    .child(
                        Label::new(subtitle)
                            .size(LabelSize::Small)
                            .color(Color::Muted),
                    ),
            )
            .when_some(self.divergent_notice.clone(), |this, notice| {
                this.child(
                    div().px_3().pt_3().child(
                        Banner::new()
                            .severity(Severity::Warning)
                            .child(Label::new(notice).size(LabelSize::Small)),
                    ),
                )
            })
            .child(
                v_flex()
                    .p_3()
                    .gap_2()
                    .child(
                        Label::new("Update type")
                            .size(LabelSize::Small)
                            .weight(FontWeight::SEMIBOLD),
                    )
                    .child(self.render_strategy_option(PullStrategy::Merge, cx))
                    .child(self.render_strategy_option(PullStrategy::Rebase, cx))
                    .child(self.render_strategy_option(PullStrategy::FastForwardOnly, cx))
                    .child(
                        h_flex()
                            .id("update-auto-stash-row")
                            .pt_1()
                            .items_center()
                            .gap_2()
                            .cursor_pointer()
                            .on_click(cx.listener(|this, _, _window, cx| {
                                this.auto_stash = !this.auto_stash;
                                cx.notify();
                            }))
                            .child(
                                Checkbox::new(
                                    "update-auto-stash-cb",
                                    if self.auto_stash {
                                        ToggleState::Selected
                                    } else {
                                        ToggleState::Unselected
                                    },
                                )
                                .on_click(cx.listener(|this, _, _window, cx| {
                                    this.auto_stash = !this.auto_stash;
                                    cx.notify();
                                })),
                            )
                            .child(
                                Label::new(
                                    "Smart Update: auto-stash uncommitted changes, pull, then restore (opens Conflicts dialog if needed)",
                                )
                                .size(LabelSize::XSmall)
                                .color(Color::Default),
                            ),
                    )
                    .child(
                        h_flex()
                            .pt_1()
                            .w_full()
                            .items_center()
                            .gap_2()
                            .child(
                                Label::new("Remember:")
                                    .size(LabelSize::Small)
                                    .color(Color::Muted),
                            )
                            .children(
                                [
                                    SaveConfigScope::Once,
                                    SaveConfigScope::Repository,
                                    SaveConfigScope::Global,
                                ]
                                .into_iter()
                                .map(|scope| {
                                    let active = self.save_scope == scope;
                                    Button::new(("update-scope", scope as usize), scope.label())
                                        .size(ButtonSize::Compact)
                                        .style(if active {
                                            ButtonStyle::Filled
                                        } else {
                                            ButtonStyle::Subtle
                                        })
                                        .on_click(cx.listener(move |this, _, _window, cx| {
                                            this.save_scope = scope;
                                            cx.notify();
                                        }))
                                }),
                            )
                            .child(div().flex_1())
                            .when(self.save_scope != SaveConfigScope::Once, |this| {
                                this.child(
                                    Label::new(self.strategy.config_hint())
                                        .size(LabelSize::XSmall)
                                        .color(Color::Muted),
                                )
                            }),
                    ),
            )
            .when_some(self.error_message.clone(), |this, err| {
                let kind = self.error_kind;
                let is_rebase = self.strategy == PullStrategy::Rebase;
                this.child(
                    v_flex()
                        .px_3()
                        .pb_3()
                        .gap_2()
                        .child(
                            div()
                                .id("update-project-error-log")
                                .w_full()
                                .max_h(rems(8.))
                                .overflow_y_scroll()
                                .p_2()
                                .rounded_md()
                                .bg(colors.editor_background)
                                .border_1()
                                .border_color(colors.border_variant)
                                .child(
                                    Label::new(err)
                                        .size(LabelSize::XSmall)
                                        .color(Color::Error),
                                ),
                        )
                        .when(kind == PullErrorKind::Conflicts, |this| {
                            this.child(
                                h_flex()
                                    .gap_2()
                                    .items_center()
                                    .child(
                                        Button::new("update-resolve-conflicts", "Resolve Conflicts…")
                                            .style(ButtonStyle::Filled)
                                            .size(ButtonSize::Compact)
                                            .on_click(cx.listener(|_this, _, window, cx| {
                                                cx.emit(DismissEvent);
                                                window.dispatch_action(
                                                    Box::new(crate::conflicts_dialog::ResolveConflicts),
                                                    cx,
                                                );
                                            })),
                                    )
                                    .child(
                                        Button::new(
                                            "update-abort-conflicts",
                                            if is_rebase {
                                                "Abort Rebase"
                                            } else {
                                                "Abort Merge"
                                            },
                                        )
                                        .style(ButtonStyle::Tinted(TintColor::Error))
                                        .size(ButtonSize::Compact)
                                        .disabled(running)
                                        .on_click(cx.listener(|this, _, window, cx| {
                                            this.abort_in_progress(window, cx);
                                        })),
                                    ),
                            )
                        })
                        .when(kind == PullErrorKind::UnrelatedHistories, |this| {
                            this.child(
                                h_flex().gap_2().items_center().child(
                                    Button::new(
                                        "update-allow-unrelated",
                                        "Merge Unrelated Histories",
                                    )
                                    .style(ButtonStyle::Filled)
                                    .size(ButtonSize::Compact)
                                    .disabled(running)
                                    .tooltip(Tooltip::text(
                                        "git pull --no-rebase --allow-unrelated-histories --no-edit",
                                    ))
                                    .on_click(cx.listener(|this, _, window, cx| {
                                        this.strategy = PullStrategy::Merge;
                                        this.execute_pull(true, false, window, cx);
                                    })),
                                ),
                            )
                        })
                        .when(kind == PullErrorKind::DirtyWorkingTree, |this| {
                            this.child(
                                h_flex()
                                    .gap_2()
                                    .items_center()
                                    .child(
                                        Button::new(
                                            "update-stash-pull-pop",
                                            "Smart Update (Stash, Pull & Pop)",
                                        )
                                        .style(ButtonStyle::Tinted(TintColor::Accent))
                                        .size(ButtonSize::Compact)
                                        .disabled(running)
                                        .tooltip(Tooltip::text(
                                            "Stash uncommitted changes, pull incoming commits, then restore stash (opens Conflicts dialog on conflicts)",
                                        ))
                                        .on_click(cx.listener(|this, _, window, cx| {
                                            this.auto_stash = true;
                                            this.execute_pull(false, true, window, cx);
                                        })),
                                    )
                                    .child(
                                        Button::new(
                                            "update-discard-and-pull",
                                            "Discard Local Changes & Pull",
                                        )
                                        .style(ButtonStyle::Tinted(TintColor::Error))
                                        .size(ButtonSize::Compact)
                                        .disabled(running)
                                        .tooltip(Tooltip::text(
                                            "Discard uncommitted local modifications (git checkout -- .) and pull remote version",
                                        ))
                                        .on_click(cx.listener(|this, _, window, cx| {
                                            this.discard_local_and_pull(window, cx);
                                        })),
                                    ),
                            )
                        }),
                )
            })
            .child(
                h_flex()
                    .w_full()
                    .justify_end()
                    .gap_2()
                    .p_3()
                    .border_t_1()
                    .border_color(colors.border_variant)
                    .child(
                        Button::new("update-project-cancel", "Cancel")
                            .style(ButtonStyle::Outlined)
                            .on_click(cx.listener(|_this, _, _window, cx| {
                                cx.emit(DismissEvent);
                            })),
                    )
                    .child(
                        Button::new(
                            "update-project-confirm",
                            if self.auto_stash {
                                format!("Smart Update ({})", self.strategy.label())
                            } else {
                                format!("Update ({})", self.strategy.label())
                            },
                        )
                        .style(ButtonStyle::Tinted(TintColor::Accent))
                        .loading(running)
                        .disabled(running)
                        .on_click(cx.listener(|this, _, window, cx| {
                            let auto_stash = this.auto_stash;
                            this.execute_pull(false, auto_stash, window, cx);
                        })),
                    ),
            )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn detects_divergent_branches_git_error() {
        let git_msg = "\
hint: You have divergent branches and need to specify how to reconcile them.\n\
hint: You can do so by running one of the following commands sometime before\n\
hint: your next pull:\n\
hint:   git config pull.rebase false  # merge\n\
hint:   git config pull.rebase true   # rebase\n\
hint:   git config pull.ff only       # fast-forward only\n\
fatal: Need to specify how to reconcile divergent branches.\n";
        assert!(is_divergent_branches_error(git_msg));
        assert!(is_divergent_branches_error(
            "fatal: Not possible to fast-forward, aborting."
        ));
        assert!(is_divergent_branches_error(
            "fatal: refusing to merge unrelated histories"
        ));
        assert!(!is_divergent_branches_error(
            "fatal: Authentication failed for 'https://github.com/org/repo.git'"
        ));
    }

    #[test]
    fn classifies_pull_error_kinds_for_gui_actions() {
        assert_eq!(
            detect_pull_error_kind("CONFLICT (content): Merge conflict in src/app.php\nAutomatic merge failed; fix conflicts"),
            PullErrorKind::Conflicts
        );
        assert_eq!(
            detect_pull_error_kind("fatal: refusing to merge unrelated histories"),
            PullErrorKind::UnrelatedHistories
        );
        assert_eq!(
            detect_pull_error_kind("error: Your local changes to the following files would be overwritten by merge:\nPlease commit or stash them"),
            PullErrorKind::DirtyWorkingTree
        );
        assert_eq!(
            detect_pull_error_kind("fatal: Could not read from remote repository."),
            PullErrorKind::Other
        );
    }

    #[test]
    fn pull_strategy_flags_match_git_cli() {
        assert_eq!(PullStrategy::Merge.pull_flag(), "--no-rebase");
        assert_eq!(PullStrategy::Rebase.pull_flag(), "--rebase");
        assert_eq!(PullStrategy::FastForwardOnly.pull_flag(), "--ff-only");
    }
}
