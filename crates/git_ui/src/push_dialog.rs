use std::path::{Path, PathBuf};

use askpass::AskPassDelegate;
use editor::Editor;
use git::repository::{CommitSummary, PushOptions, UpstreamTracking};
use gpui::{
    App, Context, DismissEvent, Entity, EventEmitter, FocusHandle, Focusable, FontWeight,
    SharedString, Subscription, Task, Window, div, px, rems,
};
use git_ui_core::askpass_modal::AskPassModal;
use project::git_store::Repository;
use time::OffsetDateTime;
use ui::{
    Banner, Button, ButtonStyle, Color, Headline, HeadlineSize, Icon, IconName, IconSize, Label,
    LabelSize, Severity, TintColor, Tooltip, prelude::*,
};
use workspace::{ModalView, Workspace};

use crate::phpstorm::{OutgoingCommitRow, PushDialogState, push_target_label};

gpui::actions!(push_dialog, [OpenPushDialog]);

/// Synchronously reads the current local branch name from `<work_dir>/.git/HEAD`.
///
/// Works immediately after `git init` + first commit, before `git_store::Repository`'s
/// asynchronous watcher has refreshed `repository.branch`. Supports both regular
/// `.git` directories and worktree/submodule `.git` pointer files (`gitdir: ...`).
pub(crate) fn read_head_branch_from_git_dir(work_dir: &Path) -> Option<String> {
    let dot_git = work_dir.join(".git");
    let head_path = if dot_git.is_dir() {
        dot_git.join("HEAD")
    } else if dot_git.is_file() {
        let pointer = std::fs::read_to_string(&dot_git).ok()?;
        let raw_dir = pointer
            .lines()
            .next()?
            .trim()
            .strip_prefix("gitdir:")?
            .trim();
        let resolved = if Path::new(raw_dir).is_absolute() {
            PathBuf::from(raw_dir)
        } else {
            work_dir.join(raw_dir)
        };
        resolved.join("HEAD")
    } else {
        return None;
    };

    let head = std::fs::read_to_string(head_path).ok()?;
    let trimmed = head.trim();
    trimmed
        .strip_prefix("ref: refs/heads/")
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToOwned::to_owned)
}

#[derive(Clone, Debug, Default)]
struct GitPushProbe {
    branch: Option<String>,
    remotes: Vec<String>,
    upstream_remote: Option<String>,
    upstream_branch: Option<String>,
    fallback_commits: Vec<CommitSummary>,
}

fn git_non_interactive_command(work_dir: &Path) -> std::process::Command {
    let mut cmd = std::process::Command::new("git");
    cmd.current_dir(work_dir);
    cmd.env("GIT_TERMINAL_PROMPT", "0");
    if std::env::var_os("GIT_SSH_COMMAND").is_none() {
        cmd.env("GIT_SSH_COMMAND", "ssh -o BatchMode=yes -o ConnectTimeout=5");
    }
    cmd
}

fn probe_git_push_context(work_dir: &Path) -> GitPushProbe {
    let mut probe = GitPushProbe::default();

    // 1. Resolve current branch (fast `.git/HEAD` read, fallback to `git symbolic-ref`).
    probe.branch = read_head_branch_from_git_dir(work_dir).or_else(|| {
        let out = git_non_interactive_command(work_dir)
            .args(["symbolic-ref", "--short", "HEAD"])
            .output()
            .ok()?;
        if out.status.success() {
            let name = String::from_utf8_lossy(&out.stdout).trim().to_string();
            (!name.is_empty()).then_some(name)
        } else {
            None
        }
    });

    // 2. Discover configured remotes (`origin` first).
    if let Ok(out) = git_non_interactive_command(work_dir)
        .args(["remote"])
        .output()
    {
        if out.status.success() {
            let mut remotes: Vec<String> = String::from_utf8_lossy(&out.stdout)
                .lines()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(ToOwned::to_owned)
                .collect();
            remotes.sort_by(|a, b| {
                if a == "origin" {
                    std::cmp::Ordering::Less
                } else if b == "origin" {
                    std::cmp::Ordering::Greater
                } else {
                    a.cmp(b)
                }
            });
            probe.remotes = remotes;
        }
    }

    // 3. Check configured upstream tracking branch (`@{u}`).
    if let Ok(out) = git_non_interactive_command(work_dir)
        .args(["rev-parse", "--abbrev-ref", "--symbolic-full-name", "@{u}"])
        .output()
    {
        if out.status.success() {
            let upstream = String::from_utf8_lossy(&out.stdout).trim().to_string();
            if let Some((remote, branch)) = upstream.split_once('/') {
                if !remote.is_empty() && !branch.is_empty() {
                    probe.upstream_remote = Some(remote.to_string());
                    probe.upstream_branch = Some(branch.to_string());
                }
            }
        }
    }

    // 4. Non-interactive fetch only if the target remote actually exists.
    let fetch_remote = probe
        .upstream_remote
        .clone()
        .or_else(|| probe.remotes.first().cloned());
    if let Some(remote) = fetch_remote.clone() {
        let _ = git_non_interactive_command(work_dir)
            .args(["fetch", &remote, "--prune"])
            .output();

        // If the branch has no upstream yet, auto-link it when the remote already has
        // a matching branch or (for master/main) a default remote branch like origin/main.
        if probe.upstream_remote.is_none() && probe.branch.is_some() {
            if let Some(linked) =
                crate::manage_remotes_dialog::configure_remote_upstream_for_current_branch(
                    work_dir, &remote,
                )
            {
                if let Some((r, b)) = linked.split_once('/') {
                    probe.upstream_remote = Some(r.to_string());
                    probe.upstream_branch = Some(b.to_string());
                }
            }
        }
    }

    // 5. Fallback outgoing commit log (handles unborn/just-committed repos before git_store refreshes).
    // For a brand new branch without upstream, prefer `HEAD --not --remotes` so we show only
    // new outgoing commits (like PhpStorm) instead of the entire repository history.
    if probe.branch.is_some() {
        let log_args: Vec<&str> =
            if probe.upstream_remote.is_some() && probe.upstream_branch.is_some() {
                vec![
                    "log",
                    "@{u}..HEAD",
                    "-n",
                    "100",
                    "--format=%H%x1f%s%x1f%ct%x1f%an%x1f%P",
                ]
            } else {
                vec![
                    "log",
                    "HEAD",
                    "--not",
                    "--remotes",
                    "-n",
                    "100",
                    "--format=%H%x1f%s%x1f%ct%x1f%an%x1f%P",
                ]
            };
        if let Ok(out) = git_non_interactive_command(work_dir).args(&log_args).output() {
            if out.status.success() {
                probe.fallback_commits =
                    parse_git_log_commits(&String::from_utf8_lossy(&out.stdout));
            }
        }
    }

    probe
}

fn parse_git_log_commits(stdout: &str) -> Vec<CommitSummary> {
    stdout
        .lines()
        .filter_map(|line| {
            let mut parts = line.split('\x1f');
            let sha = parts.next()?.trim();
            if sha.is_empty() {
                return None;
            }
            let subject = parts.next().unwrap_or_default().trim();
            let timestamp = parts
                .next()
                .and_then(|s| s.trim().parse::<i64>().ok())
                .unwrap_or(0);
            let author = parts.next().unwrap_or_default().trim();
            let parents = parts.next().unwrap_or_default().trim();
            Some(CommitSummary {
                sha: SharedString::from(sha.to_string()),
                subject: SharedString::from(subject.to_string()),
                commit_timestamp: timestamp,
                author_name: SharedString::from(author.to_string()),
                has_parent: !parents.is_empty(),
            })
        })
        .collect()
}

pub struct PushDialog {
    workspace: gpui::WeakEntity<Workspace>,
    repository: Entity<Repository>,
    focus_handle: FocusHandle,
    state: PushDialogState,
    commits: Vec<CommitSummary>,
    loading: bool,
    load_error: Option<SharedString>,
    repo_name: SharedString,
    branch_name: SharedString,
    remote_name: SharedString,
    remote_branch_name: SharedString,
    has_upstream: bool,
    has_branch: bool,
    has_remote: bool,
    remotes: Vec<String>,
    define_remote_open: bool,
    define_remote_error: Option<SharedString>,
    remote_name_editor: Entity<Editor>,
    remote_url_editor: Entity<Editor>,
    editing_target_branch: bool,
    target_branch_editor: Entity<Editor>,
    target_branch_user_edited: bool,
    _repo_subscription: Subscription,
    _load_task: Task<()>,
}

impl EventEmitter<DismissEvent> for PushDialog {}
impl ModalView for PushDialog {}

impl Focusable for PushDialog {
    fn focus_handle(&self, _cx: &App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

impl PushDialog {
    /// Opens the Push dialog.
    ///
    /// The open is deferred because callers run inside a `GitPanel` (and thus
    /// workspace) update; updating the workspace entity synchronously here
    /// would double-lease it.
    pub fn open(
        workspace: gpui::WeakEntity<Workspace>,
        repository: Option<Entity<Repository>>,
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
                                PushDialog::new(weak_workspace, repository, window, cx)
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
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let focus_handle = cx.focus_handle();
        let work_dir = repository.read(cx).work_directory_abs_path.to_path_buf();

        let (repo_name, branch_name, remote_name, remote_branch_name, has_upstream, has_branch) = {
            let repository = repository.read(cx);
            let repo_name = repository
                .work_directory_abs_path
                .file_name()
                .map(|name| name.to_string_lossy().to_string())
                .unwrap_or_else(|| repository.work_directory_abs_path.display().to_string());

            if let Some(branch) = repository.branch.as_ref() {
                let has_upstream = matches!(
                    branch.upstream.as_ref().map(|upstream| &upstream.tracking),
                    Some(UpstreamTracking::Tracked(_))
                );
                let remote_name = branch
                    .upstream
                    .as_ref()
                    .and_then(|upstream| upstream.remote_name())
                    .unwrap_or("origin")
                    .to_string();
                let remote_branch_name = branch
                    .upstream
                    .as_ref()
                    .and_then(|upstream| upstream.branch_name())
                    .unwrap_or_else(|| branch.name())
                    .to_string();
                (
                    SharedString::from(repo_name),
                    SharedString::from(branch.name().to_owned()),
                    SharedString::from(remote_name),
                    SharedString::from(remote_branch_name),
                    has_upstream,
                    true,
                )
            } else if let Some(head_branch) = read_head_branch_from_git_dir(&work_dir) {
                (
                    SharedString::from(repo_name),
                    SharedString::from(head_branch.clone()),
                    SharedString::from("origin"),
                    SharedString::from(head_branch),
                    false,
                    true,
                )
            } else {
                (
                    SharedString::from(repo_name),
                    SharedString::from("(detached HEAD)"),
                    SharedString::from("origin"),
                    SharedString::from("(detached HEAD)"),
                    false,
                    false,
                )
            }
        };

        let remote_name_editor = cx.new(|cx| {
            let mut editor = Editor::single_line(window, cx);
            editor.set_text("origin", window, cx);
            editor.set_placeholder_text("origin", window, cx);
            editor
        });
        let remote_url_editor = cx.new(|cx| {
            let mut editor = Editor::single_line(window, cx);
            editor.set_placeholder_text("git@github.com:user/repo.git or https://…", window, cx);
            editor
        });
        let initial_target_branch = remote_branch_name.to_string();
        let target_branch_editor = cx.new(|cx| {
            let mut editor = Editor::single_line(window, cx);
            editor.set_text(initial_target_branch, window, cx);
            editor.set_placeholder_text("remote branch", window, cx);
            editor
        });

        let repo_subscription = cx.observe(&repository, |this, repo, cx| {
            let repo = repo.read(cx);
            if let Some(branch) = repo.branch.as_ref() {
                let name = branch.name().to_owned();
                if !this.has_branch || this.branch_name.as_ref() == "(detached HEAD)" {
                    this.branch_name = SharedString::from(name.clone());
                    this.has_branch = true;
                    if !this.target_branch_user_edited {
                        this.remote_branch_name = SharedString::from(
                            branch
                                .upstream
                                .as_ref()
                                .and_then(|u| u.branch_name())
                                .unwrap_or(&name)
                                .to_string(),
                        );
                    }
                    if let Some(remote) = branch.upstream.as_ref().and_then(|u| u.remote_name()) {
                        this.remote_name = SharedString::from(remote.to_string());
                    }
                    this.has_upstream = matches!(
                        branch.upstream.as_ref().map(|u| &u.tracking),
                        Some(UpstreamTracking::Tracked(_))
                    );
                    cx.notify();
                }
            }
        });

        let receiver = repository.update(cx, |repository, _| repository.upstream_commits(100));
        let load_task = cx.spawn_in(window, async move |this, cx| {
            let probe = cx
                .background_executor()
                .spawn(async move { probe_git_push_context(&work_dir) })
                .await;

            let result = receiver.await;
            this.update_in(cx, |this, window, cx| {
                this.loading = false;

                if let Some(branch) = probe.branch {
                    this.branch_name = SharedString::from(branch.clone());
                    this.has_branch = true;
                    if !this.target_branch_user_edited {
                        let target_branch = probe.upstream_branch.clone().unwrap_or(branch);
                        this.remote_branch_name = SharedString::from(target_branch.clone());
                        this.target_branch_editor.update(cx, |ed, cx| {
                            ed.set_text(target_branch, window, cx);
                        });
                    }
                }

                this.remotes = probe.remotes;
                this.has_remote = !this.remotes.is_empty();
                if !this.has_remote {
                    this.define_remote_open = true;
                } else {
                    if let Some(up_remote) = probe.upstream_remote {
                        this.remote_name = SharedString::from(up_remote);
                        this.has_upstream = true;
                    } else if !this.remotes.iter().any(|r| r == this.remote_name.as_ref()) {
                        if let Some(first) = this.remotes.first() {
                            this.remote_name = SharedString::from(first.clone());
                        }
                    }
                }

                match result {
                    Ok(Ok(commits)) if !commits.is_empty() => {
                        this.commits = commits;
                        this.load_error = None;
                    }
                    _ if !probe.fallback_commits.is_empty() => {
                        this.commits = probe.fallback_commits;
                        this.load_error = None;
                    }
                    Ok(Ok(commits)) => {
                        this.commits = commits;
                        this.load_error = None;
                    }
                    Ok(Err(error)) => {
                        if this.has_branch && !this.has_upstream {
                            this.commits = Vec::new();
                            this.load_error = None;
                        } else {
                            this.load_error = Some(format!("{error:#}").into());
                        }
                    }
                    Err(error) => this.load_error = Some(format!("{error}").into()),
                }
                cx.notify();
            })
            .ok();
        });

        Self {
            workspace,
            repository,
            focus_handle,
            state: PushDialogState::Idle,
            commits: Vec::new(),
            loading: true,
            load_error: None,
            repo_name,
            branch_name,
            remote_name,
            remote_branch_name,
            has_upstream,
            has_branch,
            has_remote: true,
            remotes: Vec::new(),
            define_remote_open: false,
            define_remote_error: None,
            remote_name_editor,
            remote_url_editor,
            editing_target_branch: false,
            target_branch_editor,
            target_branch_user_edited: false,
            _repo_subscription: repo_subscription,
            _load_task: load_task,
        }
    }

    fn save_defined_remote(&mut self, push_after: bool, window: &mut Window, cx: &mut Context<Self>) {
        let name = self.remote_name_editor.read(cx).text(cx).trim().to_string();
        let url = self.remote_url_editor.read(cx).text(cx).trim().to_string();
        if name.is_empty() {
            self.define_remote_error = Some("Remote name is required (e.g. origin).".into());
            cx.notify();
            return;
        }
        if url.is_empty() {
            self.define_remote_error = Some("Remote URL is required.".into());
            cx.notify();
            return;
        }
        self.define_remote_error = None;
        let work_dir = self.repository.read(cx).work_directory_abs_path.to_path_buf();
        let already_exists = self.remotes.iter().any(|r| r == &name);
        let name_for_cmd = name.clone();
        let url_for_cmd = url.clone();
        let repo = self.repository.clone();

        cx.spawn_in(window, async move |this, cx| {
            let output = cx
                .background_executor()
                .spawn(async move {
                    let args: Vec<&str> = if already_exists {
                        vec!["remote", "set-url", &name_for_cmd, &url_for_cmd]
                    } else {
                        vec!["remote", "add", &name_for_cmd, &url_for_cmd]
                    };
                    let out = git_non_interactive_command(&work_dir).args(args).output();
                    if let Ok(ref res) = out {
                        if res.status.success() {
                            crate::manage_remotes_dialog::configure_remote_upstream_for_current_branch(
                                &work_dir,
                                &name_for_cmd,
                            );
                        }
                    }
                    out
                })
                .await;

            this.update_in(cx, |this, window, cx| {
                match output {
                    Ok(out) if out.status.success() => {
                        if !this.remotes.iter().any(|r| r == &name) {
                            this.remotes.push(name.clone());
                        }
                        this.remote_name = SharedString::from(name);
                        this.has_remote = true;
                        this.define_remote_open = false;
                        this.define_remote_error = None;
                        repo.update(cx, |repo, cx| repo.refresh(cx));
                        if push_after && this.has_branch {
                            this.push(window, cx);
                        } else {
                            this.reload_commits(window, cx);
                        }
                    }
                    Ok(out) => {
                        let err = String::from_utf8_lossy(&out.stderr).trim().to_string();
                        this.define_remote_error = Some(
                            if err.is_empty() {
                                "Failed to configure remote.".to_string()
                            } else {
                                err
                            }
                            .into(),
                        );
                    }
                    Err(err) => {
                        this.define_remote_error = Some(format!("Failed to run git remote: {err}").into());
                    }
                }
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    fn apply_target_branch_edit(&mut self, cx: &mut Context<Self>) {
        let edited = self.target_branch_editor.read(cx).text(cx).trim().to_string();
        if !edited.is_empty() {
            self.remote_branch_name = SharedString::from(edited);
            self.target_branch_user_edited = true;
        }
        self.editing_target_branch = false;
        cx.notify();
    }

    fn askpass_delegate(
        &self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> AskPassDelegate {
        let workspace = self.workspace.clone();
        let operation: SharedString = format!("git push {}", self.remote_name).into();
        let window = window.window_handle();
        AskPassDelegate::new_with_cancellation(
            &mut cx.to_async(),
            move |prompt, tx, cancellation, cx| {
                window
                    .update(cx, |_, window, cx| {
                        workspace
                            .update(cx, |workspace, cx| {
                                workspace.toggle_modal(window, cx, |window, cx| {
                                    AskPassModal::new(
                                        operation.clone(),
                                        prompt.into(),
                                        tx,
                                        cancellation,
                                        window,
                                        cx,
                                    )
                                });
                            })
                            .ok();
                    })
                    .ok();
            },
        )
    }

    fn push(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.editing_target_branch {
            self.apply_target_branch_edit(cx);
        }
        if !self.has_remote {
            self.define_remote_open = true;
            cx.notify();
            return;
        }
        if !self.has_branch || !self.state.begin_push() {
            return;
        }
        cx.notify();

        let askpass = self.askpass_delegate(window, cx);
        let options = (!self.has_upstream).then_some(PushOptions::SetUpstream);
        let branch_name = self.branch_name.clone();
        let remote_branch_name = self.remote_branch_name.clone();
        let remote_name = self.remote_name.clone();
        let repository = self.repository.clone();
        let repo_for_refresh = repository.clone();
        let needs_upstream = !self.has_upstream;
        let work_dir = repository.read(cx).work_directory_abs_path.to_path_buf();
        let upstream_remote = remote_name.to_string();
        let upstream_branch = remote_branch_name.to_string();
        let local_branch = branch_name.to_string();

        let receiver = repository.update(cx, move |repository, cx| {
            repository.push(
                branch_name,
                remote_branch_name,
                remote_name,
                options,
                askpass,
                cx,
            )
        });

        cx.spawn_in(window, async move |this, cx| {
            let result = receiver.await;
            if matches!(result, Ok(Ok(_))) && needs_upstream {
                let _ = cx
                    .background_executor()
                    .spawn(async move {
                        let _ = git_non_interactive_command(&work_dir)
                            .args([
                                "branch",
                                "--set-upstream-to",
                                &format!("{upstream_remote}/{upstream_branch}"),
                                &local_branch,
                            ])
                            .output();
                    })
                    .await;
            }
            this.update_in(cx, |this, _window, cx| {
                match result {
                    Ok(Ok(_)) => {
                        this.state.succeed();
                        repo_for_refresh.update(cx, |repo, cx| repo.refresh(cx));
                        cx.emit(DismissEvent);
                    }
                    Ok(Err(error)) => {
                        this.state.fail(format!("{error:#}"));
                    }
                    Err(error) => {
                        this.state.fail(format!("{error}"));
                    }
                }
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    fn force_push(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.editing_target_branch {
            self.apply_target_branch_edit(cx);
        }
        if !self.has_remote {
            self.define_remote_open = true;
            cx.notify();
            return;
        }
        if !self.has_branch || !self.state.begin_push() {
            return;
        }
        cx.notify();

        let askpass = self.askpass_delegate(window, cx);
        let options = Some(PushOptions::Force);
        let branch_name = self.branch_name.clone();
        let remote_branch_name = self.remote_branch_name.clone();
        let remote_name = self.remote_name.clone();
        let repository = self.repository.clone();
        let repo_for_refresh = repository.clone();
        let needs_upstream = !self.has_upstream;
        let work_dir = repository.read(cx).work_directory_abs_path.to_path_buf();
        let upstream_remote = remote_name.to_string();
        let upstream_branch = remote_branch_name.to_string();
        let local_branch = branch_name.to_string();

        let receiver = repository.update(cx, move |repository, cx| {
            repository.push(
                branch_name,
                remote_branch_name,
                remote_name,
                options,
                askpass,
                cx,
            )
        });

        cx.spawn_in(window, async move |this, cx| {
            let result = receiver.await;
            if matches!(result, Ok(Ok(_))) && needs_upstream {
                let _ = cx
                    .background_executor()
                    .spawn(async move {
                        let _ = git_non_interactive_command(&work_dir)
                            .args([
                                "branch",
                                "--set-upstream-to",
                                &format!("{upstream_remote}/{upstream_branch}"),
                                &local_branch,
                            ])
                            .output();
                    })
                    .await;
            }
            this.update_in(cx, |this, _window, cx| {
                match result {
                    Ok(Ok(_)) => {
                        this.state.succeed();
                        repo_for_refresh.update(cx, |repo, cx| repo.refresh(cx));
                        cx.emit(DismissEvent);
                    }
                    Ok(Err(error)) => {
                        this.state.fail(format!("{error:#}"));
                    }
                    Err(error) => {
                        this.state.fail(format!("{error}"));
                    }
                }
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    fn update_merge(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if !self.has_branch || !self.state.begin_push() {
            return;
        }
        cx.notify();

        let remote = self.remote_name.to_string();
        let branch = self.remote_branch_name.to_string();
        let work_dir = self.repository.read(cx).work_directory_abs_path.to_path_buf();
        let repo = self.repository.clone();

        cx.spawn_in(window, async move |this, cx| {
            let output = cx
                .background_executor()
                .spawn(async move {
                    let branch_ref = if branch.starts_with("refs/") {
                        branch
                    } else {
                        format!("refs/heads/{branch}")
                    };
                    std::process::Command::new("git")
                        .current_dir(&work_dir)
                        .args([
                            "pull",
                            &remote,
                            &branch_ref,
                            "--no-rebase",
                            "--allow-unrelated-histories",
                            "--no-edit",
                        ])
                        .output()
                })
                .await;

            this.update_in(cx, |this, window, cx| {
                match output {
                    Ok(out) if out.status.success() => {
                        this.state = PushDialogState::Idle;
                        repo.update(cx, |repo, cx| repo.refresh(cx));
                        this.reload_commits(window, cx);
                    }
                    Ok(out) => {
                        let err = String::from_utf8_lossy(&out.stderr).trim().to_string();
                        let stdout = String::from_utf8_lossy(&out.stdout).trim().to_string();
                        let combined = if err.is_empty() {
                            stdout
                        } else if stdout.is_empty() {
                            err
                        } else {
                            format!("{stdout}\n{err}")
                        };
                        let kind = crate::update_project_dialog::detect_pull_error_kind(&combined);
                        if kind == crate::update_project_dialog::PullErrorKind::Conflicts {
                            let work_dir = repo.read(cx).work_directory_abs_path.to_path_buf();
                            repo.update(cx, |repo, cx| repo.refresh(cx));
                            cx.emit(DismissEvent);
                            crate::conflicts_dialog::ConflictsDialog::open(
                                this.workspace.clone(),
                                Some(repo.clone()),
                                Some(work_dir),
                                window,
                                cx,
                            );
                        } else {
                            this.state.fail(format!("Update (Merge) failed: {combined}"));
                        }
                    }
                    Err(e) => {
                        this.state.fail(format!("Update failed: {e}"));
                    }
                }
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    fn update_rebase(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if !self.has_branch || !self.state.begin_push() {
            return;
        }
        cx.notify();

        let remote = self.remote_name.to_string();
        let branch = self.remote_branch_name.to_string();
        let work_dir = self.repository.read(cx).work_directory_abs_path.to_path_buf();
        let repo = self.repository.clone();

        cx.spawn_in(window, async move |this, cx| {
            let output = cx
                .background_executor()
                .spawn(async move {
                    let branch_ref = if branch.starts_with("refs/") {
                        branch
                    } else {
                        format!("refs/heads/{branch}")
                    };
                    std::process::Command::new("git")
                        .current_dir(&work_dir)
                        .args(["pull", &remote, &branch_ref, "--rebase"])
                        .output()
                })
                .await;

            this.update_in(cx, |this, window, cx| {
                match output {
                    Ok(out) if out.status.success() => {
                        this.state = PushDialogState::Idle;
                        repo.update(cx, |repo, cx| repo.refresh(cx));
                        this.reload_commits(window, cx);
                    }
                    Ok(out) => {
                        let err = String::from_utf8_lossy(&out.stderr).trim().to_string();
                        let stdout = String::from_utf8_lossy(&out.stdout).trim().to_string();
                        let combined = if err.is_empty() {
                            stdout
                        } else if stdout.is_empty() {
                            err
                        } else {
                            format!("{stdout}\n{err}")
                        };
                        let kind = crate::update_project_dialog::detect_pull_error_kind(&combined);
                        if kind == crate::update_project_dialog::PullErrorKind::Conflicts {
                            let work_dir = repo.read(cx).work_directory_abs_path.to_path_buf();
                            repo.update(cx, |repo, cx| repo.refresh(cx));
                            cx.emit(DismissEvent);
                            crate::conflicts_dialog::ConflictsDialog::open(
                                this.workspace.clone(),
                                Some(repo.clone()),
                                Some(work_dir),
                                window,
                                cx,
                            );
                        } else {
                            this.state.fail(format!("Update (Rebase) failed: {combined}"));
                        }
                    }
                    Err(e) => {
                        this.state.fail(format!("Update failed: {e}"));
                    }
                }
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    fn reload_commits(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.loading = true;
        self.load_error = None;
        let work_dir = self.repository.read(cx).work_directory_abs_path.to_path_buf();
        let receiver = self
            .repository
            .update(cx, |repository, _| repository.upstream_commits(100));
        let load_task = cx.spawn_in(window, async move |this, cx| {
            let probe = cx
                .background_executor()
                .spawn(async move { probe_git_push_context(&work_dir) })
                .await;
            let result = receiver.await;
            this.update_in(cx, |this, _window, cx| {
                this.loading = false;
                match result {
                    Ok(Ok(commits)) if !commits.is_empty() => this.commits = commits,
                    _ if !probe.fallback_commits.is_empty() => {
                        this.commits = probe.fallback_commits;
                    }
                    Ok(Ok(commits)) => this.commits = commits,
                    Ok(Err(error)) => this.load_error = Some(format!("{error:#}").into()),
                    Err(error) => this.load_error = Some(format!("{error}").into()),
                }
                cx.notify();
            })
            .ok();
        });
        self._load_task = load_task;
    }

    fn cancel(&mut self, _: &menu::Cancel, _window: &mut Window, cx: &mut Context<Self>) {
        cx.emit(DismissEvent);
    }

    fn confirm(&mut self, _: &menu::Confirm, window: &mut Window, cx: &mut Context<Self>) {
        if self.define_remote_open {
            self.save_defined_remote(true, window, cx);
        } else if self.editing_target_branch {
            self.apply_target_branch_edit(cx);
        } else {
            self.push(window, cx);
        }
    }

    fn render_commit_row(&self, commit: &CommitSummary, cx: &App) -> impl IntoElement {
        let short_sha: String = commit.sha.chars().take(7).collect();
        let row = OutgoingCommitRow {
            short_sha,
            summary: commit.subject.to_string(),
            author: commit.author_name.to_string(),
            relative_date: relative_time(commit.commit_timestamp),
        };

        h_flex()
            .w_full()
            .min_w_0()
            .gap_2()
            .px_2()
            .py_1()
            .rounded_md()
            .hover(|this| this.bg(cx.theme().colors().element_hover))
            .child(
                Label::new(row.short_sha)
                    .size(LabelSize::Small)
                    .color(Color::Muted),
            )
            .child(
                Label::new(row.summary)
                    .size(LabelSize::Small)
                    .truncate()
                    .flex_1(),
            )
            .child(
                Label::new(row.author)
                    .size(LabelSize::Small)
                    .color(Color::Muted),
            )
            .child(
                Label::new(row.relative_date)
                    .size(LabelSize::Small)
                    .color(Color::Muted),
            )
    }
}

fn relative_time(timestamp: i64) -> String {
    let commit_time =
        OffsetDateTime::from_unix_timestamp(timestamp).unwrap_or_else(|_| OffsetDateTime::now_utc());
    let local_offset = time::UtcOffset::current_local_offset().unwrap_or(time::UtcOffset::UTC);
    time_format::format_localized_timestamp(
        commit_time,
        OffsetDateTime::now_utc(),
        local_offset,
        time_format::TimestampFormat::Relative,
    )
}

impl Render for PushDialog {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let pushing = self.state.is_pushing();
        let can_push = self.has_branch && self.has_remote && !pushing;
        let target = if self.has_remote {
            push_target_label(
                &self.repo_name,
                &self.remote_name,
                &self.remote_branch_name,
                self.has_upstream,
            )
        } else {
            format!("{} ({}) — no remote configured", self.repo_name, self.branch_name)
        };

        v_flex()
            .id("push-dialog")
            .key_context("PushDialog")
            .track_focus(&self.focus_handle)
            .on_action(cx.listener(Self::cancel))
            .on_action(cx.listener(Self::confirm))
            .w(rems(40.))
            .elevation_3(cx)
            .rounded_lg()
            .border_1()
            .border_color(cx.theme().colors().border)
            .bg(cx.theme().colors().elevated_surface_background)
            .overflow_hidden()
            .child(
                v_flex()
                    .gap_1()
                    .p_3()
                    .border_b_1()
                    .border_color(cx.theme().colors().border_variant)
                    .child(
                        h_flex()
                            .w_full()
                            .items_center()
                            .gap_2()
                            .child(
                                Icon::new(IconName::ExpandUp)
                                    .size(IconSize::Small)
                                    .color(Color::Accent),
                            )
                            .child(Headline::new("Push").size(HeadlineSize::Small))
                            .child(div().flex_1())
                            .when(self.has_branch && self.has_remote, |this| {
                                this.child(
                                    Button::new(
                                        "push-edit-target-branch",
                                        if self.editing_target_branch {
                                            "Done"
                                        } else {
                                            "Edit Target"
                                        },
                                    )
                                    .size(ButtonSize::Compact)
                                    .style(ButtonStyle::Subtle)
                                    .tooltip(Tooltip::text(
                                        "Change target remote branch (e.g. master → origin/main)",
                                    ))
                                    .on_click(cx.listener(|this, _, window, cx| {
                                        if this.editing_target_branch {
                                            this.apply_target_branch_edit(cx);
                                        } else {
                                            this.editing_target_branch = true;
                                            let cur = this.remote_branch_name.to_string();
                                            this.target_branch_editor.update(cx, |ed, cx| {
                                                ed.set_text(cur, window, cx);
                                            });
                                            let fh = this.target_branch_editor.read(cx).focus_handle(cx);
                                            window.focus(&fh, cx);
                                            cx.notify();
                                        }
                                    })),
                                )
                            })
                            .child(
                                Button::new("push-define-remote-toggle", "Define remote")
                                    .size(ButtonSize::Compact)
                                    .style(ButtonStyle::Subtle)
                                    .on_click(cx.listener(|this, _, window, cx| {
                                        this.define_remote_open = !this.define_remote_open;
                                        this.define_remote_error = None;
                                        if this.define_remote_open {
                                            let fh = this.remote_url_editor.read(cx).focus_handle(cx);
                                            window.focus(&fh, cx);
                                        }
                                        cx.notify();
                                    })),
                            ),
                    )
                    .child(
                        Label::new(target)
                            .size(LabelSize::Small)
                            .color(Color::Muted),
                    )
                    .when(self.editing_target_branch, |this| {
                        this.child(
                            h_flex()
                                .pt_1()
                                .gap_2()
                                .items_center()
                                .child(
                                    Label::new(format!("{} → {} /", self.branch_name, self.remote_name))
                                        .size(LabelSize::Small)
                                        .color(Color::Muted),
                                )
                                .child(
                                    div()
                                        .flex_1()
                                        .rounded_md()
                                        .border_1()
                                        .border_color(cx.theme().colors().border_focused)
                                        .bg(cx.theme().colors().editor_background)
                                        .px_2()
                                        .py_0p5()
                                        .child(self.target_branch_editor.clone()),
                                )
                                .child(
                                    Button::new("push-apply-target-btn", "Apply")
                                        .size(ButtonSize::Compact)
                                        .style(ButtonStyle::Filled)
                                        .on_click(cx.listener(|this, _, _window, cx| {
                                            this.apply_target_branch_edit(cx);
                                        })),
                                ),
                        )
                    }),
            )
            .when(self.define_remote_open, |this| {
                this.child(
                    v_flex()
                        .p_3()
                        .gap_2()
                        .bg(cx.theme().colors().surface_background)
                        .border_b_1()
                        .border_color(cx.theme().colors().border_variant)
                        .child(
                            Label::new("Define Remote")
                                .size(LabelSize::Small)
                                .weight(FontWeight::SEMIBOLD),
                        )
                        .when_some(self.define_remote_error.clone(), |this, err| {
                            this.child(
                                Label::new(err)
                                    .size(LabelSize::Small)
                                    .color(Color::Error),
                            )
                        })
                        .child(
                            h_flex()
                                .gap_2()
                                .items_center()
                                .child(
                                    div().w(px(54.)).child(
                                        Label::new("Name:")
                                            .size(LabelSize::Small)
                                            .color(Color::Muted),
                                    ),
                                )
                                .child(
                                    div()
                                        .w(px(120.))
                                        .rounded_md()
                                        .border_1()
                                        .border_color(cx.theme().colors().border)
                                        .bg(cx.theme().colors().editor_background)
                                        .px_2()
                                        .py_0p5()
                                        .child(self.remote_name_editor.clone()),
                                ),
                        )
                        .child(
                            h_flex()
                                .gap_2()
                                .items_center()
                                .child(
                                    div().w(px(54.)).child(
                                        Label::new("URL:")
                                            .size(LabelSize::Small)
                                            .color(Color::Muted),
                                    ),
                                )
                                .child(
                                    div()
                                        .flex_1()
                                        .rounded_md()
                                        .border_1()
                                        .border_color(cx.theme().colors().border)
                                        .bg(cx.theme().colors().editor_background)
                                        .px_2()
                                        .py_0p5()
                                        .child(self.remote_url_editor.clone()),
                                ),
                        )
                        .child(
                            h_flex()
                                .justify_end()
                                .gap_2()
                                .child(
                                    Button::new("push-save-remote-only", "Save Remote")
                                        .size(ButtonSize::Compact)
                                        .style(ButtonStyle::Outlined)
                                        .on_click(cx.listener(|this, _, window, cx| {
                                            this.save_defined_remote(false, window, cx);
                                        })),
                                )
                                .child(
                                    Button::new("push-save-remote-and-push", "Save & Push")
                                        .size(ButtonSize::Compact)
                                        .style(ButtonStyle::Filled)
                                        .on_click(cx.listener(|this, _, window, cx| {
                                            this.save_defined_remote(true, window, cx);
                                        })),
                                ),
                        ),
                )
            })
            .when(!self.has_upstream && self.has_branch && self.has_remote, |this| {
                this.child(
                    div().px_3().pt_2().child(
                        Banner::new().severity(Severity::Info).child(Label::new(format!(
                            "no upstream configured — push will set {}/{}",
                            self.remote_name, self.remote_branch_name
                        ))),
                    ),
                )
            })
            .child(
                v_flex()
                    .id("push-dialog-commits")
                    .max_h(rems(18.))
                    .overflow_y_scroll()
                    .p_2()
                    .gap_0p5()
                    .when(self.loading, |this| {
                        this.child(div().p_2().child(
                            Label::new("Loading outgoing commits…")
                                .size(LabelSize::Small)
                                .color(Color::Muted),
                        ))
                    })
                    .when_some(self.load_error.clone(), |this, error| {
                        this.child(div().p_2().child(
                            Label::new(error)
                                .size(LabelSize::Small)
                                .color(Color::Error),
                        ))
                    })
                    .when(!self.loading && self.load_error.is_none(), |this| {
                        if self.commits.is_empty() {
                            this.child(div().p_2().child(
                                Label::new("No commits to push.")
                                    .size(LabelSize::Small)
                                    .color(Color::Muted),
                            ))
                        } else {
                            this.children(
                                self.commits
                                    .iter()
                                    .map(|commit| self.render_commit_row(commit, cx)),
                            )
                        }
                    }),
            )
            .when_some(self.state.error().map(ToOwned::to_owned), |this, error| {
                let is_rejected = (error.contains("[rejected]")
                    || error.contains("fetch first")
                    || error.contains("non-fast-forward")
                    || error.contains("Updates were rejected"))
                    && !error.contains("matches more than one");

                this.child(
                    v_flex()
                        .px_3()
                        .pb_2()
                        .gap_1p5()
                        .child(
                            Label::new(error.clone())
                                .size(LabelSize::Small)
                                .color(Color::Error),
                        )
                        .when(is_rejected, |this| {
                            this.child(
                                h_flex()
                                    .items_center()
                                    .gap_2()
                                    .pt_1()
                                    .child(
                                        Label::new("Resolve:")
                                            .size(LabelSize::Small)
                                            .weight(FontWeight::SEMIBOLD)
                                            .color(Color::Default),
                                    )
                                    .child(
                                        Button::new("push-update-merge-btn", "Update (Merge)")
                                            .style(ButtonStyle::Filled)
                                            .size(ButtonSize::Compact)
                                            .tooltip(Tooltip::text("git pull --no-rebase"))
                                            .on_click(cx.listener(|this, _, window, cx| {
                                                this.update_merge(window, cx);
                                            })),
                                    )
                                    .child(
                                        Button::new("push-update-rebase-btn", "Update (Rebase)")
                                            .style(ButtonStyle::Filled)
                                            .size(ButtonSize::Compact)
                                            .tooltip(Tooltip::text("git pull --rebase"))
                                            .on_click(cx.listener(|this, _, window, cx| {
                                                this.update_rebase(window, cx);
                                            })),
                                    )
                                    .child(
                                        Button::new("push-force-push-error-btn", "Force Push")
                                            .style(ButtonStyle::Tinted(TintColor::Error))
                                            .size(ButtonSize::Compact)
                                            .tooltip(Tooltip::text("git push --force-with-lease"))
                                            .on_click(cx.listener(|this, _, window, cx| {
                                                this.force_push(window, cx);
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
                    .border_color(cx.theme().colors().border_variant)
                    .child(
                        Button::new("push-dialog-cancel", "Cancel")
                            .style(ButtonStyle::Outlined)
                            .on_click(cx.listener(|this, _, _window, cx| {
                                let _ = this;
                                cx.emit(DismissEvent);
                            })),
                    )
                    .child(
                        Button::new("push-dialog-force-push", "Force Push")
                            .style(ButtonStyle::Subtle)
                            .loading(pushing)
                            .disabled(!can_push)
                            .tooltip(Tooltip::text("git push --force-with-lease"))
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.force_push(window, cx);
                            })),
                    )
                    .child(
                        Button::new("push-dialog-push", "Push")
                            .style(ButtonStyle::Filled)
                            .loading(pushing)
                            .disabled(!can_push)
                            .tooltip(Tooltip::text("git push"))
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.push(window, cx);
                            })),
                    ),
            )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_head_branch_from_regular_git_dir_and_worktree_file() {
        let dir = std::env::temp_dir().join(format!(
            "phpworkbench-push-head-test-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join(".git")).unwrap();
        std::fs::write(dir.join(".git/HEAD"), "ref: refs/heads/master\n").unwrap();
        assert_eq!(
            read_head_branch_from_git_dir(&dir).as_deref(),
            Some("master")
        );

        // Detached HEAD returns None
        std::fs::write(
            dir.join(".git/HEAD"),
            "7d6771d000000000000000000000000000000000\n",
        )
        .unwrap();
        assert_eq!(read_head_branch_from_git_dir(&dir), None);

        // Worktree `.git` pointer file
        let wt = dir.join("wt");
        let real_git = dir.join("real-git");
        std::fs::create_dir_all(&wt).unwrap();
        std::fs::create_dir_all(&real_git).unwrap();
        std::fs::write(wt.join(".git"), format!("gitdir: {}\n", real_git.display())).unwrap();
        std::fs::write(real_git.join("HEAD"), "ref: refs/heads/feature/push\n").unwrap();
        assert_eq!(
            read_head_branch_from_git_dir(&wt).as_deref(),
            Some("feature/push")
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn parses_git_log_fallback_commits() {
        let raw = "7d6771dabc\x1fFirst commit\x1f1700000000\x1fadmin\x1f\n\
                   8e7882ef01\x1fSecond commit\x1f1700000120\x1fadmin\x1f7d6771dabc\n";
        let commits = parse_git_log_commits(raw);
        assert_eq!(commits.len(), 2);
        assert_eq!(commits[0].sha.as_ref(), "7d6771dabc");
        assert_eq!(commits[0].subject.as_ref(), "First commit");
        assert!(!commits[0].has_parent);
        assert_eq!(commits[1].sha.as_ref(), "8e7882ef01");
        assert!(commits[1].has_parent);
    }
}
