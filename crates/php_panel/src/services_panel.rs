use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicUsize, Ordering};

use editor::Editor;
use gpui::{
    Action, App, AppContext as _, AsyncWindowContext, ClipboardItem, Context, DismissEvent, Entity,
    EventEmitter, FocusHandle, Focusable, FontWeight, IntoElement, KeyDownEvent, MouseButton,
    MouseDownEvent, Pixels, Point, Render, ScrollHandle, SharedString, Subscription, WeakEntity,
    Window, actions, anchored, deferred,
};
use serde::{Deserialize, Serialize};
use ui::{
    Button, ButtonSize, ButtonStyle, Color, ContextMenu, ContextMenuEntry, Headline, HeadlineSize,
    Icon, IconButton, IconName, IconSize, Label, LabelSize, TintColor, Tooltip, h_flex,
    prelude::*, v_flex,
};
use workspace::{
    ModalView, OpenOptions, Workspace,
    dock::{DockPosition, Panel, PanelEvent},
};

actions!(
    services_panel,
    [
        ToggleServicesPanel,
        RefreshServices,
        AddDockerConnection,
        AddDockerRegistry,
        ImportDockerContexts,
        AddRunConfiguration,
    ]
);

static SERVICE_TASK_COUNTER: AtomicUsize = AtomicUsize::new(1);

// -----------------------------------------------------------------------------
// Persistent Configuration (~/.config/phpworkbench/services.json)
// -----------------------------------------------------------------------------

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct ServicesConfig {
    #[serde(default)]
    pub docker_connections: Vec<DockerConnectionConfig>,
    #[serde(default)]
    pub docker_registries: Vec<DockerRegistryConfig>,
    #[serde(default)]
    pub run_configurations: Vec<RunServiceConfig>,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct DockerConnectionConfig {
    pub id: String,
    pub name: String,
    /// Docker daemon host URI (e.g. `unix:///var/run/docker.sock`,
    /// `unix:///Users/admin/.colima/default/docker.sock`, `tcp://host:2375`,
    /// `ssh://user@host`). Empty means active default context.
    #[serde(default)]
    pub host: String,
    #[serde(default)]
    pub context_name: Option<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct DockerRegistryConfig {
    pub id: String,
    pub name: String,
    pub address: String,
    #[serde(default)]
    pub username: String,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct RunServiceConfig {
    pub id: String,
    pub name: String,
    pub command: String,
    #[serde(default)]
    pub working_dir: String,
}

fn services_config_path() -> Option<PathBuf> {
    let home = std::env::var_os("HOME")
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("USERPROFILE").map(PathBuf::from))?;
    Some(home.join(".config").join("phpworkbench").join("services.json"))
}

fn load_services_config() -> Option<ServicesConfig> {
    let path = services_config_path()?;
    let content = std::fs::read_to_string(path).ok()?;
    serde_json::from_str(&content).ok()
}

fn save_services_config(cfg: &ServicesConfig) {
    let Some(path) = services_config_path() else {
        return;
    };
    if let Some(parent) = path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    if let Ok(json) = serde_json::to_string_pretty(cfg) {
        let _ = std::fs::write(path, json);
    }
}

// -----------------------------------------------------------------------------
// Docker CLI Runtime Models & Helpers
// -----------------------------------------------------------------------------

#[derive(Clone, Debug, Default)]
struct DockerContainer {
    id: String,
    name: String,
    image: String,
    state: String,
    status: String,
    ports: String,
    created: String,
    compose_project: Option<String>,
    compose_service: Option<String>,
}

impl DockerContainer {
    fn is_running(&self) -> bool {
        self.state.eq_ignore_ascii_case("running")
    }

    fn is_paused(&self) -> bool {
        self.state.eq_ignore_ascii_case("paused")
    }
}

#[derive(Clone, Debug, Default)]
struct DockerImage {
    id: String,
    repository: String,
    tag: String,
    size: String,
    created_since: String,
}

impl DockerImage {
    fn display_name(&self) -> String {
        if self.tag.is_empty() || self.tag == "<none>" {
            self.repository.clone()
        } else {
            format!("{}:{}", self.repository, self.tag)
        }
    }
}

#[derive(Clone, Debug, Default)]
struct DockerNetwork {
    id: String,
    name: String,
    driver: String,
    scope: String,
}

#[derive(Clone, Debug, Default)]
struct DockerVolume {
    name: String,
    driver: String,
}

#[derive(Clone, Debug, Default)]
struct DockerRuntimeState {
    connected: bool,
    loading: bool,
    error: Option<String>,
    server_version: Option<String>,
    os_arch: Option<String>,
    containers: Vec<DockerContainer>,
    images: Vec<DockerImage>,
    networks: Vec<DockerNetwork>,
    volumes: Vec<DockerVolume>,
}

#[derive(Clone, Debug)]
struct LocalComposeFile {
    project_name: String,
    file_path: PathBuf,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ContainerDetailTab {
    Log,
    Properties,
    Environment,
    Inspect,
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum SelectedServiceItem {
    DockerConnection { conn_id: String },
    ComposeProject { conn_id: String, project: String },
    Container { conn_id: String, container_id: String },
    Image { conn_id: String, image_id: String },
    Network { conn_id: String, network_id: String },
    Volume { conn_id: String, volume_name: String },
    Registry { registry_id: String },
    RunConfig { config_id: String },
}

#[derive(Clone, Debug)]
enum ServiceTreeRow {
    DockerConn {
        conn: DockerConnectionConfig,
        connected: bool,
        loading: bool,
        has_error: bool,
        expanded: bool,
        running_count: usize,
        total_containers: usize,
    },
    DockerGroup {
        conn_id: String,
        group_key: String,
        label: String,
        count_label: String,
        expanded: bool,
    },
    ComposeNode {
        conn_id: String,
        project: String,
        running: usize,
        total: usize,
        has_local_file: bool,
    },
    ContainerNode {
        conn_id: String,
        container: DockerContainer,
    },
    ImageNode {
        conn_id: String,
        image: DockerImage,
    },
    NetworkNode {
        conn_id: String,
        network: DockerNetwork,
    },
    VolumeNode {
        conn_id: String,
        volume: DockerVolume,
    },
    SectionHeader {
        key: String,
        label: String,
        count: usize,
        expanded: bool,
    },
    RegistryNode {
        registry: DockerRegistryConfig,
    },
    RunConfigNode {
        config: RunServiceConfig,
        running: bool,
    },
}

fn find_docker_binary() -> String {
    let candidates = [
        "/opt/homebrew/bin/docker",
        "/usr/local/bin/docker",
        "/Applications/Docker.app/Contents/Resources/bin/docker",
        "/usr/bin/docker",
    ];
    if let Ok(path_var) = std::env::var("PATH") {
        for dir in std::env::split_paths(&path_var) {
            let candidate = dir.join("docker");
            if candidate.is_file() {
                return candidate.to_string_lossy().to_string();
            }
        }
    }
    if let Some(home) = std::env::var_os("HOME").map(PathBuf::from) {
        for rel in [".orbstack/bin/docker", ".rd/bin/docker", ".docker/bin/docker"] {
            let p = home.join(rel);
            if p.is_file() {
                return p.to_string_lossy().to_string();
            }
        }
    }
    for c in candidates {
        if Path::new(c).is_file() {
            return c.to_string();
        }
    }
    "docker".to_string()
}

fn build_docker_command(conn: &DockerConnectionConfig) -> Command {
    let bin = find_docker_binary();
    let mut cmd = Command::new(bin);
    // Ensure standard Homebrew / Docker helper paths are in PATH so credential
    // helpers and docker-compose plugins work when launched from Finder/Dock.
    let mut path_parts: Vec<String> = Vec::new();
    if let Ok(existing) = std::env::var("PATH") {
        path_parts.push(existing);
    }
    for extra in [
        "/opt/homebrew/bin",
        "/usr/local/bin",
        "/Applications/Docker.app/Contents/Resources/bin",
    ] {
        if !path_parts.iter().any(|p| p.contains(extra)) {
            path_parts.push(extra.to_string());
        }
    }
    cmd.env("PATH", path_parts.join(":"));

    let host = conn.host.trim();
    if !host.is_empty() {
        cmd.env("DOCKER_HOST", host);
    } else if let Some(ctx) = conn.context_name.as_deref().filter(|s| !s.is_empty()) {
        cmd.args(["--context", ctx]);
    }
    cmd
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct DiscoveredDockerContext {
    pub name: String,
    pub endpoint: String,
    pub current: bool,
}

pub(crate) fn parse_docker_contexts_ndjson(raw: &str) -> Vec<DiscoveredDockerContext> {
    let mut out = Vec::new();
    for line in raw.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let Ok(val) = serde_json::from_str::<serde_json::Value>(trimmed) else {
            continue;
        };
        let name = val
            .get("Name")
            .and_then(|v| v.as_str())
            .unwrap_or_default()
            .trim()
            .to_string();
        if name.is_empty() {
            continue;
        }
        let endpoint = val
            .get("DockerEndpoint")
            .and_then(|v| v.as_str())
            .unwrap_or_default()
            .trim()
            .to_string();
        let current = val
            .get("Current")
            .and_then(|v| v.as_bool())
            .unwrap_or(false);
        out.push(DiscoveredDockerContext {
            name,
            endpoint,
            current,
        });
    }
    out
}

fn discover_docker_contexts() -> Vec<DockerConnectionConfig> {
    let mut cmd = Command::new(find_docker_binary());
    cmd.args(["context", "ls", "--format", "{{json .}}"]);
    if let Ok(output) = cmd.output() {
        if output.status.success() {
            let stdout = String::from_utf8_lossy(&output.stdout);
            let parsed = parse_docker_contexts_ndjson(&stdout);
            if !parsed.is_empty() {
                return parsed
                    .into_iter()
                    .map(|ctx| DockerConnectionConfig {
                        id: format!("ctx-{}", ctx.name),
                        name: if ctx.name == "default" {
                            "Docker".to_string()
                        } else {
                            format!("Docker ({})", ctx.name)
                        },
                        host: ctx.endpoint,
                        context_name: Some(ctx.name),
                    })
                    .collect();
            }
        }
    }

    // Fallback: probe common local sockets on macOS/Linux
    let mut fallback = Vec::new();
    if let Some(home) = std::env::var_os("HOME").map(PathBuf::from) {
        let known = [
            ("colima", "Docker (colima)", home.join(".colima/default/docker.sock")),
            ("orbstack", "Docker (OrbStack)", home.join(".orbstack/run/docker.sock")),
            ("rancher", "Docker (Rancher)", home.join(".rd/docker.sock")),
        ];
        for (id, name, sock) in known {
            if sock.exists() {
                fallback.push(DockerConnectionConfig {
                    id: format!("sock-{id}"),
                    name: name.to_string(),
                    host: format!("unix://{}", sock.display()),
                    context_name: None,
                });
            }
        }
    }
    if fallback.is_empty() {
        fallback.push(DockerConnectionConfig {
            id: "docker-default".to_string(),
            name: "Docker".to_string(),
            host: "unix:///var/run/docker.sock".to_string(),
            context_name: Some("default".to_string()),
        });
    }
    fallback
}

fn parse_containers_ndjson(raw: &str) -> Vec<DockerContainer> {
    let mut out = Vec::new();
    for line in raw.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let Ok(v) = serde_json::from_str::<serde_json::Value>(trimmed) else {
            continue;
        };
        let s = |k: &str| {
            v.get(k)
                .and_then(|x| x.as_str())
                .unwrap_or_default()
                .trim()
                .to_string()
        };
        let id = s("ID");
        if id.is_empty() {
            continue;
        }
        let labels_raw = s("Labels");
        let mut compose_project = None;
        let mut compose_service = None;
        for part in labels_raw.split(',') {
            if let Some((k, val)) = part.split_once('=') {
                match k.trim() {
                    "com.docker.compose.project" if !val.trim().is_empty() => {
                        compose_project = Some(val.trim().to_string());
                    }
                    "com.docker.compose.service" if !val.trim().is_empty() => {
                        compose_service = Some(val.trim().to_string());
                    }
                    _ => {}
                }
            }
        }
        let name = s("Names").trim_start_matches('/').to_string();
        out.push(DockerContainer {
            id,
            name,
            image: s("Image"),
            state: s("State"),
            status: s("Status"),
            ports: s("Ports"),
            created: s("RunningFor"),
            compose_project,
            compose_service,
        });
    }
    out.sort_by(|a, b| {
        b.is_running()
            .cmp(&a.is_running())
            .then_with(|| a.name.to_lowercase().cmp(&b.name.to_lowercase()))
    });
    out
}

fn parse_images_ndjson(raw: &str) -> Vec<DockerImage> {
    let mut out = Vec::new();
    for line in raw.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let Ok(v) = serde_json::from_str::<serde_json::Value>(trimmed) else {
            continue;
        };
        let s = |k: &str| {
            v.get(k)
                .and_then(|x| x.as_str())
                .unwrap_or_default()
                .trim()
                .to_string()
        };
        let id = s("ID");
        if id.is_empty() {
            continue;
        }
        out.push(DockerImage {
            id,
            repository: s("Repository"),
            tag: s("Tag"),
            size: s("Size"),
            created_since: s("CreatedSince"),
        });
    }
    out
}

fn parse_networks_ndjson(raw: &str) -> Vec<DockerNetwork> {
    let mut out = Vec::new();
    for line in raw.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let Ok(v) = serde_json::from_str::<serde_json::Value>(trimmed) else {
            continue;
        };
        let s = |k: &str| {
            v.get(k)
                .and_then(|x| x.as_str())
                .unwrap_or_default()
                .trim()
                .to_string()
        };
        let id = s("ID");
        if id.is_empty() {
            continue;
        }
        out.push(DockerNetwork {
            id,
            name: s("Name"),
            driver: s("Driver"),
            scope: s("Scope"),
        });
    }
    out
}

fn parse_volumes_ndjson(raw: &str) -> Vec<DockerVolume> {
    let mut out = Vec::new();
    for line in raw.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let Ok(v) = serde_json::from_str::<serde_json::Value>(trimmed) else {
            continue;
        };
        let s = |k: &str| {
            v.get(k)
                .and_then(|x| x.as_str())
                .unwrap_or_default()
                .trim()
                .to_string()
        };
        let name = s("Name");
        if name.is_empty() {
            continue;
        }
        out.push(DockerVolume {
            name,
            driver: s("Driver"),
        });
    }
    out
}

fn poll_docker_connection(conn: &DockerConnectionConfig) -> DockerRuntimeState {
    let mut state = DockerRuntimeState::default();

    // 1. Check daemon connectivity & version
    let info_out = build_docker_command(conn)
        .args(["version", "--format", "{{.Server.Version}}|{{.Server.Os}}/{{.Server.Arch}}"])
        .output();

    match info_out {
        Ok(out) if out.status.success() => {
            let text = String::from_utf8_lossy(&out.stdout).trim().to_string();
            let mut parts = text.splitn(2, '|');
            state.server_version = parts
                .next()
                .filter(|s| !s.is_empty())
                .map(ToOwned::to_owned);
            state.os_arch = parts
                .next()
                .filter(|s| !s.is_empty())
                .map(ToOwned::to_owned);
            state.connected = true;
        }
        Ok(out) => {
            let err = String::from_utf8_lossy(&out.stderr).trim().to_string();
            let fallback = if conn.host.is_empty() {
                "Cannot connect to the Docker daemon. Is the docker daemon running?".to_string()
            } else {
                format!(
                    "Cannot connect to the Docker daemon at {}. Is the docker daemon running?",
                    conn.host
                )
            };
            state.error = Some(if err.is_empty() { fallback } else { err });
            return state;
        }
        Err(err) => {
            state.error = Some(format!(
                "Docker CLI not available ({err}). Install Docker, Colima, or OrbStack."
            ));
            return state;
        }
    }

    // 2. Containers
    if let Ok(out) = build_docker_command(conn)
        .args(["ps", "-a", "--no-trunc=false", "--format", "{{json .}}"])
        .output()
    {
        if out.status.success() {
            state.containers = parse_containers_ndjson(&String::from_utf8_lossy(&out.stdout));
        }
    }

    // 3. Images
    if let Ok(out) = build_docker_command(conn)
        .args(["images", "--format", "{{json .}}"])
        .output()
    {
        if out.status.success() {
            state.images = parse_images_ndjson(&String::from_utf8_lossy(&out.stdout));
        }
    }

    // 4. Networks
    if let Ok(out) = build_docker_command(conn)
        .args(["network", "ls", "--format", "{{json .}}"])
        .output()
    {
        if out.status.success() {
            state.networks = parse_networks_ndjson(&String::from_utf8_lossy(&out.stdout));
        }
    }

    // 5. Volumes
    if let Ok(out) = build_docker_command(conn)
        .args(["volume", "ls", "--format", "{{json .}}"])
        .output()
    {
        if out.status.success() {
            state.volumes = parse_volumes_ndjson(&String::from_utf8_lossy(&out.stdout));
        }
    }

    state
}

fn detect_local_compose_files(root: &Path) -> Vec<LocalComposeFile> {
    let candidates = [
        "docker-compose.yml",
        "docker-compose.yaml",
        "compose.yml",
        "compose.yaml",
    ];
    let project_name = root
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("project")
        .to_lowercase();
    let mut out = Vec::new();
    for name in candidates {
        let path = root.join(name);
        if path.is_file() {
            out.push(LocalComposeFile {
                project_name: project_name.clone(),
                file_path: path,
            });
            break;
        }
    }
    out
}

fn extract_env_from_inspect_json(inspect_raw: &str) -> Vec<String> {
    let Ok(val) = serde_json::from_str::<serde_json::Value>(inspect_raw) else {
        return Vec::new();
    };
    let obj = val.as_array().and_then(|a| a.first()).unwrap_or(&val);
    obj.get("Config")
        .and_then(|c| c.get("Env"))
        .and_then(|e| e.as_array())
        .map(|arr| {
            arr.iter()
                .filter_map(|item| item.as_str().map(ToOwned::to_owned))
                .collect()
        })
        .unwrap_or_default()
}

// -----------------------------------------------------------------------------
// Add / Edit Service Modal (Docker Connection, Docker Registry, Run Config)
// -----------------------------------------------------------------------------

#[derive(Clone, Debug)]
pub enum ServiceModalKind {
    AddDockerConnection,
    EditDockerConnection(DockerConnectionConfig),
    AddDockerRegistry,
    AddRunConfiguration { default_cwd: String },
}

pub struct AddServiceModal {
    services_panel: WeakEntity<ServicesPanel>,
    kind: ServiceModalKind,
    name_editor: Entity<Editor>,
    primary_editor: Entity<Editor>,
    secondary_editor: Entity<Editor>,
    focus_handle: FocusHandle,
    error: Option<SharedString>,
}

impl EventEmitter<DismissEvent> for AddServiceModal {}
impl ModalView for AddServiceModal {}

impl Focusable for AddServiceModal {
    fn focus_handle(&self, _cx: &App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

impl AddServiceModal {
    pub fn open(
        workspace: WeakEntity<Workspace>,
        services_panel: WeakEntity<ServicesPanel>,
        kind: ServiceModalKind,
        window: &mut Window,
        cx: &mut App,
    ) {
        let window_handle = window.window_handle();
        cx.defer(move |cx| {
            window_handle
                .update(cx, |_, window, cx| {
                    workspace
                        .update(cx, |workspace, cx| {
                            workspace.toggle_modal(window, cx, move |window, cx| {
                                AddServiceModal::new(services_panel, kind, window, cx)
                            });
                        })
                        .ok();
                })
                .ok();
        });
    }

    fn new(
        services_panel: WeakEntity<ServicesPanel>,
        kind: ServiceModalKind,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let focus_handle = cx.focus_handle();
        let (init_name, ph_name, init_primary, ph_primary, init_secondary, ph_secondary) =
            match &kind {
                ServiceModalKind::AddDockerConnection => (
                    "Docker".to_string(),
                    "Connection name (e.g. Docker, Colima, Production SSH)",
                    "unix:///var/run/docker.sock".to_string(),
                    "unix:///Users/.../.colima/default/docker.sock or ssh://user@host or tcp://host:2375",
                    String::new(),
                    "Optional Docker context name",
                ),
                ServiceModalKind::EditDockerConnection(cfg) => (
                    cfg.name.clone(),
                    "Connection name",
                    cfg.host.clone(),
                    "unix:///var/run/docker.sock or ssh://user@host",
                    cfg.context_name.clone().unwrap_or_default(),
                    "Optional Docker context name",
                ),
                ServiceModalKind::AddDockerRegistry => (
                    "Docker Hub".to_string(),
                    "Registry name (e.g. Docker Hub, GitLab Registry, GHCR)",
                    "https://registry.hub.docker.com".to_string(),
                    "https://registry.gitlab.com or ghcr.io",
                    String::new(),
                    "Username (optional)",
                ),
                ServiceModalKind::AddRunConfiguration { default_cwd } => (
                    "Dev Server".to_string(),
                    "Service name (e.g. Laravel Serve, Queue Worker, Vite)",
                    "php artisan serve".to_string(),
                    "Shell command (e.g. php artisan queue:work)",
                    default_cwd.clone(),
                    "Working directory",
                ),
            };

        let make_editor = |init: String, ph: &'static str, window: &mut Window, cx: &mut Context<Self>| {
            cx.new(|cx| {
                let mut ed = Editor::single_line(window, cx);
                if !init.is_empty() {
                    ed.set_text(init, window, cx);
                }
                ed.set_placeholder_text(ph, window, cx);
                ed
            })
        };

        let name_editor = make_editor(init_name, ph_name, window, cx);
        let primary_editor = make_editor(init_primary, ph_primary, window, cx);
        let secondary_editor = make_editor(init_secondary, ph_secondary, window, cx);

        let focus = name_editor.read(cx).focus_handle(cx);
        window.focus(&focus, cx);

        Self {
            services_panel,
            kind,
            name_editor,
            primary_editor,
            secondary_editor,
            focus_handle,
            error: None,
        }
    }

    fn apply_docker_preset(
        &mut self,
        name: &str,
        host: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let name = name.to_string();
        let host = host.to_string();
        self.name_editor.update(cx, |ed, cx| {
            ed.set_text(name, window, cx);
        });
        self.primary_editor.update(cx, |ed, cx| {
            ed.set_text(host, window, cx);
        });
        cx.notify();
    }

    fn submit(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let name = self.name_editor.read(cx).text(cx).trim().to_string();
        let primary = self.primary_editor.read(cx).text(cx).trim().to_string();
        let secondary = self.secondary_editor.read(cx).text(cx).trim().to_string();

        if name.is_empty() {
            self.error = Some("Name cannot be empty.".into());
            cx.notify();
            return;
        }
        if primary.is_empty()
            && !matches!(
                self.kind,
                ServiceModalKind::AddDockerConnection | ServiceModalKind::EditDockerConnection(_)
            )
        {
            self.error = Some("Required field cannot be empty.".into());
            cx.notify();
            return;
        }

        let id_num = SERVICE_TASK_COUNTER.fetch_add(1, Ordering::SeqCst);
        let kind = self.kind.clone();
        if let Some(panel) = self.services_panel.upgrade() {
            panel.update(cx, |panel, cx| match kind {
                ServiceModalKind::AddDockerConnection => {
                    let conn = DockerConnectionConfig {
                        id: format!("docker-custom-{id_num}"),
                        name,
                        host: primary,
                        context_name: (!secondary.is_empty()).then_some(secondary),
                    };
                    panel.add_or_update_docker_connection(conn, true, window, cx);
                }
                ServiceModalKind::EditDockerConnection(old) => {
                    let conn = DockerConnectionConfig {
                        id: old.id,
                        name,
                        host: primary,
                        context_name: (!secondary.is_empty()).then_some(secondary),
                    };
                    panel.add_or_update_docker_connection(conn, true, window, cx);
                }
                ServiceModalKind::AddDockerRegistry => {
                    let reg = DockerRegistryConfig {
                        id: format!("reg-{id_num}"),
                        name,
                        address: primary,
                        username: secondary,
                    };
                    panel.add_docker_registry(reg, cx);
                }
                ServiceModalKind::AddRunConfiguration { .. } => {
                    let cfg = RunServiceConfig {
                        id: format!("run-{id_num}"),
                        name,
                        command: primary,
                        working_dir: secondary,
                    };
                    panel.add_run_configuration(cfg, cx);
                }
            });
        }
        cx.emit(DismissEvent);
    }

    fn cancel(&mut self, _: &menu::Cancel, _window: &mut Window, cx: &mut Context<Self>) {
        cx.emit(DismissEvent);
    }

    fn confirm(&mut self, _: &menu::Confirm, window: &mut Window, cx: &mut Context<Self>) {
        self.submit(window, cx);
    }
}

impl Render for AddServiceModal {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let colors = cx.theme().colors().clone();
        let is_docker_conn = matches!(
            self.kind,
            ServiceModalKind::AddDockerConnection | ServiceModalKind::EditDockerConnection(_)
        );

        let (title, l1, l2, l3, btn) = match &self.kind {
            ServiceModalKind::AddDockerConnection => (
                "Add Docker Connection",
                "Connection name:",
                "Engine API URL / Socket (DOCKER_HOST):",
                "Docker context name (optional):",
                "Connect",
            ),
            ServiceModalKind::EditDockerConnection(_) => (
                "Edit Docker Connection",
                "Connection name:",
                "Engine API URL / Socket (DOCKER_HOST):",
                "Docker context name (optional):",
                "Save & Connect",
            ),
            ServiceModalKind::AddDockerRegistry => (
                "Add Docker Registry",
                "Registry name:",
                "Registry address:",
                "Username (optional):",
                "Add Registry",
            ),
            ServiceModalKind::AddRunConfiguration { .. } => (
                "Add Run Configuration Service",
                "Service name:",
                "Command:",
                "Working directory:",
                "Add Service",
            ),
        };

        let home = std::env::var("HOME").unwrap_or_else(|_| "/Users/admin".to_string());
        let colima_sock = format!("unix://{home}/.colima/default/docker.sock");
        let orb_sock = format!("unix://{home}/.orbstack/run/docker.sock");

        let field = |label: &'static str, editor: Entity<Editor>| {
            v_flex()
                .gap_1()
                .child(Label::new(label).size(LabelSize::Small).color(Color::Muted))
                .child(
                    div()
                        .w_full()
                        .rounded_md()
                        .border_1()
                        .border_color(colors.border_focused)
                        .bg(colors.editor_background)
                        .px_2()
                        .py_1()
                        .child(editor),
                )
        };

        v_flex()
            .id("add-service-modal")
            .key_context("AddServiceModal")
            .track_focus(&self.focus_handle)
            .on_action(cx.listener(Self::cancel))
            .on_action(cx.listener(Self::confirm))
            .w(rems(38.))
            .elevation_3(cx)
            .rounded_lg()
            .border_1()
            .border_color(colors.border)
            .bg(colors.elevated_surface_background)
            .overflow_hidden()
            .child(
                h_flex()
                    .p_3()
                    .gap_2()
                    .items_center()
                    .border_b_1()
                    .border_color(colors.border_variant)
                    .child(
                        Icon::new(IconName::Server)
                            .size(IconSize::Small)
                            .color(Color::Accent),
                    )
                    .child(Headline::new(title).size(HeadlineSize::Small)),
            )
            .child(
                v_flex()
                    .p_3()
                    .gap_2p5()
                    .when(is_docker_conn, |this| {
                        let c_sock = colima_sock.clone();
                        let o_sock = orb_sock.clone();
                        this.child(
                            h_flex()
                                .gap_1p5()
                                .flex_wrap()
                                .items_center()
                                .child(
                                    Label::new("Quick presets:")
                                        .size(LabelSize::XSmall)
                                        .color(Color::Muted),
                                )
                                .child(
                                    Button::new("preset-docker-sock", "Unix Socket")
                                        .size(ButtonSize::Compact)
                                        .style(ButtonStyle::Outlined)
                                        .on_click(cx.listener(|this, _, window, cx| {
                                            this.apply_docker_preset(
                                                "Docker",
                                                "unix:///var/run/docker.sock",
                                                window,
                                                cx,
                                            );
                                        })),
                                )
                                .child(
                                    Button::new("preset-colima", "Colima")
                                        .size(ButtonSize::Compact)
                                        .style(ButtonStyle::Outlined)
                                        .on_click(cx.listener(move |this, _, window, cx| {
                                            this.apply_docker_preset(
                                                "Docker (colima)",
                                                &c_sock,
                                                window,
                                                cx,
                                            );
                                        })),
                                )
                                .child(
                                    Button::new("preset-orbstack", "OrbStack")
                                        .size(ButtonSize::Compact)
                                        .style(ButtonStyle::Outlined)
                                        .on_click(cx.listener(move |this, _, window, cx| {
                                            this.apply_docker_preset(
                                                "Docker (OrbStack)",
                                                &o_sock,
                                                window,
                                                cx,
                                            );
                                        })),
                                )
                                .child(
                                    Button::new("preset-tcp", "TCP 2375")
                                        .size(ButtonSize::Compact)
                                        .style(ButtonStyle::Outlined)
                                        .on_click(cx.listener(|this, _, window, cx| {
                                            this.apply_docker_preset(
                                                "Docker (TCP)",
                                                "tcp://127.0.0.1:2375",
                                                window,
                                                cx,
                                            );
                                        })),
                                ),
                        )
                    })
                    .child(field(l1, self.name_editor.clone()))
                    .child(field(l2, self.primary_editor.clone()))
                    .child(field(l3, self.secondary_editor.clone()))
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
                        Button::new("add-service-cancel", "Cancel")
                            .style(ButtonStyle::Outlined)
                            .on_click(cx.listener(|_, _, _, cx| {
                                cx.emit(DismissEvent);
                            })),
                    )
                    .child(
                        Button::new("add-service-submit", btn)
                            .style(ButtonStyle::Tinted(TintColor::Accent))
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.submit(window, cx);
                            })),
                    ),
            )
    }
}

// -----------------------------------------------------------------------------
// ServicesPanel (PhpStorm-style Bottom Tool Window)
// -----------------------------------------------------------------------------

pub struct ServicesPanel {
    workspace: WeakEntity<Workspace>,
    focus_handle: FocusHandle,
    config: ServicesConfig,
    docker_states: HashMap<String, DockerRuntimeState>,
    local_compose_files: Vec<LocalComposeFile>,
    expanded_keys: HashSet<String>,
    selected: Option<SelectedServiceItem>,
    container_tab: ContainerDetailTab,
    detail_loading: bool,
    detail_logs: String,
    detail_inspect: String,
    detail_env: Vec<String>,
    run_outputs: HashMap<String, String>,
    running_configs: HashSet<String>,
    status_banner: Option<(String, bool)>,
    tree_scroll: ScrollHandle,
    detail_scroll: ScrollHandle,
    context_menu: Option<(Entity<ContextMenu>, Point<Pixels>, Subscription)>,
    initialized: bool,
}

impl EventEmitter<PanelEvent> for ServicesPanel {}

impl Focusable for ServicesPanel {
    fn focus_handle(&self, _cx: &App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

impl Panel for ServicesPanel {
    fn persistent_name() -> &'static str {
        "Services"
    }

    fn panel_key() -> &'static str {
        "ServicesPanel"
    }

    fn position(&self, _: &Window, _: &App) -> DockPosition {
        DockPosition::Bottom
    }

    fn position_is_valid(&self, position: DockPosition) -> bool {
        matches!(
            position,
            DockPosition::Bottom | DockPosition::Left | DockPosition::Right
        )
    }

    fn set_position(&mut self, _: DockPosition, _: &mut Window, _: &mut Context<Self>) {}

    fn default_size(&self, _: &Window, _: &App) -> Pixels {
        px(280.)
    }

    fn icon(&self, _: &Window, _: &App) -> Option<IconName> {
        Some(IconName::Server)
    }

    fn icon_tooltip(&self, _: &Window, _: &App) -> Option<&'static str> {
        Some("Services (⌘8)")
    }

    fn toggle_action(&self) -> Box<dyn Action> {
        Box::new(ToggleServicesPanel)
    }

    fn activation_priority(&self) -> u32 {
        80
    }

    fn starts_open(&self, _window: &Window, _cx: &App) -> bool {
        false
    }
}

impl ServicesPanel {
    pub async fn load(
        workspace: WeakEntity<Workspace>,
        mut cx: AsyncWindowContext,
    ) -> anyhow::Result<Entity<Self>> {
        workspace.update_in(&mut cx, |workspace, _window, cx| {
            let ws_weak = workspace.weak_handle();
            cx.new(|cx| Self::new(ws_weak, cx))
        })
    }

    fn new(workspace: WeakEntity<Workspace>, cx: &mut Context<Self>) -> Self {
        let focus_handle = cx.focus_handle();
        let mut expanded_keys = HashSet::new();
        expanded_keys.insert("registries".to_string());
        expanded_keys.insert("run_configs".to_string());

        let config = load_services_config().unwrap_or_default();
        for conn in &config.docker_connections {
            expanded_keys.insert(format!("conn:{}", conn.id));
            expanded_keys.insert(format!("grp:{}:containers", conn.id));
            expanded_keys.insert(format!("grp:{}:compose", conn.id));
        }
        let selected = config
            .docker_connections
            .first()
            .map(|c| SelectedServiceItem::DockerConnection {
                conn_id: c.id.clone(),
            });

        Self {
            workspace,
            focus_handle,
            config,
            docker_states: HashMap::new(),
            local_compose_files: Vec::new(),
            expanded_keys,
            selected,
            container_tab: ContainerDetailTab::Log,
            detail_loading: false,
            detail_logs: String::new(),
            detail_inspect: String::new(),
            detail_env: Vec::new(),
            run_outputs: HashMap::new(),
            running_configs: HashSet::new(),
            status_banner: None,
            tree_scroll: ScrollHandle::new(),
            detail_scroll: ScrollHandle::new(),
            context_menu: None,
            initialized: false,
        }
    }

    fn workspace_root(&self, cx: &App) -> Option<PathBuf> {
        let ws = self.workspace.upgrade()?;
        ws.read(cx)
            .worktrees(cx)
            .next()
            .map(|wt| wt.read(cx).abs_path().to_path_buf())
    }

    fn ensure_initialized(&mut self, cx: &mut Context<Self>) {
        if self.initialized {
            return;
        }
        self.initialized = true;
        if let Some(root) = self.workspace_root(cx) {
            self.local_compose_files = detect_local_compose_files(&root);
        }
        if self.config.docker_connections.is_empty() {
            self.import_connections_from_contexts(cx);
        } else {
            self.refresh_all_connections(cx);
        }
    }

    pub fn open_add_docker_connection(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        AddServiceModal::open(
            self.workspace.clone(),
            cx.entity().downgrade(),
            ServiceModalKind::AddDockerConnection,
            window,
            cx,
        );
    }

    pub fn open_add_docker_registry(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        AddServiceModal::open(
            self.workspace.clone(),
            cx.entity().downgrade(),
            ServiceModalKind::AddDockerRegistry,
            window,
            cx,
        );
    }

    pub fn open_add_run_configuration(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let default_cwd = self
            .workspace_root(cx)
            .map(|p| p.to_string_lossy().to_string())
            .unwrap_or_default();
        AddServiceModal::open(
            self.workspace.clone(),
            cx.entity().downgrade(),
            ServiceModalKind::AddRunConfiguration { default_cwd },
            window,
            cx,
        );
    }

    pub fn import_connections_from_contexts(&mut self, cx: &mut Context<Self>) {
        self.status_banner = Some(("Discovering Docker contexts…".to_string(), false));
        cx.notify();
        cx.spawn(async move |this, cx| {
            let discovered = cx
                .background_executor()
                .spawn(async move { discover_docker_contexts() })
                .await;

            this.update(cx, |this, cx| {
                let mut added = 0usize;
                for conn in discovered {
                    let exists = this.config.docker_connections.iter().any(|c| {
                        c.id == conn.id
                            || (!c.host.is_empty() && c.host == conn.host)
                            || (c.context_name.is_some() && c.context_name == conn.context_name)
                    });
                    if !exists {
                        this.expanded_keys.insert(format!("conn:{}", conn.id));
                        this.expanded_keys
                            .insert(format!("grp:{}:containers", conn.id));
                        this.expanded_keys
                            .insert(format!("grp:{}:compose", conn.id));
                        if this.selected.is_none() {
                            this.selected = Some(SelectedServiceItem::DockerConnection {
                                conn_id: conn.id.clone(),
                            });
                        }
                        this.config.docker_connections.push(conn);
                        added += 1;
                    }
                }
                save_services_config(&this.config);
                this.status_banner = if added > 0 {
                    Some((format!("Imported {added} Docker connection(s) from contexts"), false))
                } else {
                    Some(("Docker contexts up to date".to_string(), false))
                };
                this.refresh_all_connections(cx);
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    fn add_or_update_docker_connection(
        &mut self,
        conn: DockerConnectionConfig,
        connect_now: bool,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let conn_id = conn.id.clone();
        if let Some(existing) = self
            .config
            .docker_connections
            .iter_mut()
            .find(|c| c.id == conn.id)
        {
            *existing = conn.clone();
        } else {
            self.config.docker_connections.push(conn.clone());
        }
        self.expanded_keys.insert(format!("conn:{conn_id}"));
        self.expanded_keys
            .insert(format!("grp:{conn_id}:containers"));
        self.expanded_keys.insert(format!("grp:{conn_id}:compose"));
        self.selected = Some(SelectedServiceItem::DockerConnection {
            conn_id: conn_id.clone(),
        });
        save_services_config(&self.config);
        if connect_now {
            self.refresh_connection(conn, cx);
        }
        cx.notify();
    }

    fn remove_docker_connection(&mut self, conn_id: &str, cx: &mut Context<Self>) {
        self.config.docker_connections.retain(|c| c.id != conn_id);
        self.docker_states.remove(conn_id);
        if let Some(sel) = &self.selected {
            let matches_conn = match sel {
                SelectedServiceItem::DockerConnection { conn_id: id }
                | SelectedServiceItem::ComposeProject { conn_id: id, .. }
                | SelectedServiceItem::Container { conn_id: id, .. }
                | SelectedServiceItem::Image { conn_id: id, .. }
                | SelectedServiceItem::Network { conn_id: id, .. }
                | SelectedServiceItem::Volume { conn_id: id, .. } => id == conn_id,
                _ => false,
            };
            if matches_conn {
                self.selected = None;
            }
        }
        save_services_config(&self.config);
        cx.notify();
    }

    fn add_docker_registry(&mut self, reg: DockerRegistryConfig, cx: &mut Context<Self>) {
        let id = reg.id.clone();
        self.config.docker_registries.push(reg);
        self.expanded_keys.insert("registries".to_string());
        self.selected = Some(SelectedServiceItem::Registry { registry_id: id });
        save_services_config(&self.config);
        cx.notify();
    }

    fn remove_docker_registry(&mut self, registry_id: &str, cx: &mut Context<Self>) {
        self.config.docker_registries.retain(|r| r.id != registry_id);
        if matches!(&self.selected, Some(SelectedServiceItem::Registry { registry_id: id }) if id == registry_id)
        {
            self.selected = None;
        }
        save_services_config(&self.config);
        cx.notify();
    }

    fn add_run_configuration(&mut self, cfg: RunServiceConfig, cx: &mut Context<Self>) {
        let id = cfg.id.clone();
        self.config.run_configurations.push(cfg);
        self.expanded_keys.insert("run_configs".to_string());
        self.selected = Some(SelectedServiceItem::RunConfig { config_id: id });
        save_services_config(&self.config);
        cx.notify();
    }

    fn remove_run_configuration(&mut self, config_id: &str, cx: &mut Context<Self>) {
        self.config.run_configurations.retain(|c| c.id != config_id);
        self.run_outputs.remove(config_id);
        if matches!(&self.selected, Some(SelectedServiceItem::RunConfig { config_id: id }) if id == config_id)
        {
            self.selected = None;
        }
        save_services_config(&self.config);
        cx.notify();
    }

    fn find_connection(&self, conn_id: &str) -> Option<DockerConnectionConfig> {
        self.config
            .docker_connections
            .iter()
            .find(|c| c.id == conn_id)
            .cloned()
    }

    fn refresh_all_connections(&mut self, cx: &mut Context<Self>) {
        if let Some(root) = self.workspace_root(cx) {
            self.local_compose_files = detect_local_compose_files(&root);
        }
        let conns = self.config.docker_connections.clone();
        for conn in conns {
            self.refresh_connection(conn, cx);
        }
    }

    fn refresh_connection(&mut self, conn: DockerConnectionConfig, cx: &mut Context<Self>) {
        let conn_id = conn.id.clone();
        self.docker_states
            .entry(conn_id.clone())
            .or_default()
            .loading = true;
        cx.notify();

        cx.spawn(async move |this, cx| {
            let state = cx
                .background_executor()
                .spawn(async move { poll_docker_connection(&conn) })
                .await;

            this.update(cx, |this, cx| {
                this.docker_states.insert(conn_id.clone(), state);
                // Refresh selected detail if it belongs to this connection
                if let Some(sel) = this.selected.clone() {
                    match &sel {
                        SelectedServiceItem::Container { conn_id: c, .. }
                        | SelectedServiceItem::ComposeProject { conn_id: c, .. }
                        | SelectedServiceItem::Image { conn_id: c, .. }
                        | SelectedServiceItem::Network { conn_id: c, .. }
                        | SelectedServiceItem::Volume { conn_id: c, .. }
                            if c == &conn_id =>
                        {
                            this.load_detail_for_selection(sel, cx);
                        }
                        _ => {}
                    }
                }
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    fn disconnect_connection(&mut self, conn_id: &str, cx: &mut Context<Self>) {
        self.docker_states.insert(
            conn_id.to_string(),
            DockerRuntimeState {
                connected: false,
                loading: false,
                error: Some("Disconnected".to_string()),
                ..Default::default()
            },
        );
        cx.notify();
    }

    fn select_item(&mut self, item: SelectedServiceItem, cx: &mut Context<Self>) {
        self.selected = Some(item.clone());
        self.load_detail_for_selection(item, cx);
        cx.notify();
    }

    fn load_detail_for_selection(&mut self, item: SelectedServiceItem, cx: &mut Context<Self>) {
        match item {
            SelectedServiceItem::Container {
                conn_id,
                container_id,
            } => {
                let Some(conn) = self.find_connection(&conn_id) else {
                    return;
                };
                self.detail_loading = true;
                cx.notify();
                cx.spawn(async move |this, cx| {
                    let (logs, inspect, env) = cx
                        .background_executor()
                        .spawn(async move {
                            let logs_out = build_docker_command(&conn)
                                .args(["logs", "--tail", "300", &container_id])
                                .output();
                            let logs = match logs_out {
                                Ok(o) => {
                                    let stdout = String::from_utf8_lossy(&o.stdout);
                                    let stderr = String::from_utf8_lossy(&o.stderr);
                                    let mut combined = String::new();
                                    if !stdout.is_empty() {
                                        combined.push_str(&stdout);
                                    }
                                    if !stderr.is_empty() {
                                        if !combined.is_empty() && !combined.ends_with('\n') {
                                            combined.push('\n');
                                        }
                                        combined.push_str(&stderr);
                                    }
                                    if combined.trim().is_empty() {
                                        "(no logs yet)".to_string()
                                    } else {
                                        combined
                                    }
                                }
                                Err(e) => format!("Failed to read logs: {e}"),
                            };

                            let inspect_out = build_docker_command(&conn)
                                .args(["inspect", &container_id])
                                .output();
                            let inspect = match inspect_out {
                                Ok(o) if o.status.success() => {
                                    String::from_utf8_lossy(&o.stdout).to_string()
                                }
                                Ok(o) => String::from_utf8_lossy(&o.stderr).to_string(),
                                Err(e) => format!("Failed to inspect: {e}"),
                            };
                            let env = extract_env_from_inspect_json(&inspect);
                            (logs, inspect, env)
                        })
                        .await;

                    this.update(cx, |this, cx| {
                        this.detail_loading = false;
                        this.detail_logs = logs;
                        this.detail_inspect = inspect;
                        this.detail_env = env;
                        cx.notify();
                    })
                    .ok();
                })
                .detach();
            }
            SelectedServiceItem::ComposeProject { conn_id, project } => {
                let Some(conn) = self.find_connection(&conn_id) else {
                    return;
                };
                let local_file = self
                    .local_compose_files
                    .iter()
                    .find(|f| f.project_name == project)
                    .map(|f| f.file_path.clone());
                self.detail_loading = true;
                cx.notify();
                cx.spawn(async move |this, cx| {
                    let logs = cx
                        .background_executor()
                        .spawn(async move {
                            let mut cmd = build_docker_command(&conn);
                            cmd.arg("compose");
                            if let Some(file) = &local_file {
                                cmd.args(["-f", &file.to_string_lossy()]);
                            } else {
                                cmd.args(["-p", &project]);
                            }
                            cmd.args(["logs", "--no-color", "--tail", "200"]);
                            match cmd.output() {
                                Ok(o) => {
                                    let s = String::from_utf8_lossy(&o.stdout).to_string();
                                    let e = String::from_utf8_lossy(&o.stderr).to_string();
                                    if !s.trim().is_empty() {
                                        s
                                    } else if !e.trim().is_empty() {
                                        e
                                    } else {
                                        "(no compose logs)".to_string()
                                    }
                                }
                                Err(e) => format!("Failed to load compose logs: {e}"),
                            }
                        })
                        .await;
                    this.update(cx, |this, cx| {
                        this.detail_loading = false;
                        this.detail_logs = logs;
                        cx.notify();
                    })
                    .ok();
                })
                .detach();
            }
            SelectedServiceItem::Image { conn_id, image_id } => {
                self.load_docker_inspect(&conn_id, vec!["image".into(), "inspect".into(), image_id], cx);
            }
            SelectedServiceItem::Network {
                conn_id,
                network_id,
            } => {
                self.load_docker_inspect(
                    &conn_id,
                    vec!["network".into(), "inspect".into(), network_id],
                    cx,
                );
            }
            SelectedServiceItem::Volume {
                conn_id,
                volume_name,
            } => {
                self.load_docker_inspect(
                    &conn_id,
                    vec!["volume".into(), "inspect".into(), volume_name],
                    cx,
                );
            }
            _ => {
                self.detail_loading = false;
            }
        }
    }

    fn load_docker_inspect(
        &mut self,
        conn_id: &str,
        args: Vec<String>,
        cx: &mut Context<Self>,
    ) {
        let Some(conn) = self.find_connection(conn_id) else {
            return;
        };
        self.detail_loading = true;
        cx.notify();
        cx.spawn(async move |this, cx| {
            let inspect = cx
                .background_executor()
                .spawn(async move {
                    match build_docker_command(&conn).args(&args).output() {
                        Ok(o) if o.status.success() => {
                            String::from_utf8_lossy(&o.stdout).to_string()
                        }
                        Ok(o) => String::from_utf8_lossy(&o.stderr).to_string(),
                        Err(e) => format!("Failed to inspect: {e}"),
                    }
                })
                .await;
            this.update(cx, |this, cx| {
                this.detail_loading = false;
                this.detail_inspect = inspect;
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    fn run_docker_action(
        &mut self,
        conn_id: String,
        args: Vec<String>,
        success_msg: String,
        action_label: &'static str,
        cx: &mut Context<Self>,
    ) {
        let Some(conn) = self.find_connection(&conn_id) else {
            return;
        };
        self.status_banner = Some((format!("{action_label}…"), false));
        cx.notify();

        let conn_for_refresh = conn.clone();
        cx.spawn(async move |this, cx| {
            let res = cx
                .background_executor()
                .spawn(async move {
                    let out = build_docker_command(&conn)
                        .args(&args)
                        .output()
                        .map_err(|e| format!("{action_label} failed: {e}"))?;
                    if out.status.success() {
                        Ok(())
                    } else {
                        let err = String::from_utf8_lossy(&out.stderr).trim().to_string();
                        Err(if err.is_empty() {
                            format!("{action_label} failed")
                        } else {
                            err
                        })
                    }
                })
                .await;

            this.update(cx, |this, cx| {
                match res {
                    Ok(()) => {
                        this.status_banner = Some((success_msg, false));
                    }
                    Err(err) => {
                        this.status_banner = Some((err, true));
                    }
                }
                this.refresh_connection(conn_for_refresh, cx);
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    fn run_compose_action(
        &mut self,
        conn_id: String,
        project: String,
        subcommand: Vec<String>,
        success_msg: String,
        action_label: &'static str,
        cx: &mut Context<Self>,
    ) {
        let mut args = vec!["compose".to_string()];
        if let Some(local) = self
            .local_compose_files
            .iter()
            .find(|f| f.project_name == project)
        {
            args.push("-f".to_string());
            args.push(local.file_path.to_string_lossy().to_string());
        } else {
            args.push("-p".to_string());
            args.push(project);
        }
        args.extend(subcommand);
        self.run_docker_action(conn_id, args, success_msg, action_label, cx);
    }

    fn spawn_docker_exec_terminal(
        &mut self,
        conn_id: &str,
        container_id: &str,
        container_name: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(conn) = self.find_connection(conn_id) else {
            return;
        };
        let mut args = Vec::new();
        if !conn.host.trim().is_empty() {
            args.push("-H".to_string());
            args.push(conn.host.trim().to_string());
        } else if let Some(ctx) = conn.context_name.as_deref().filter(|s| !s.is_empty()) {
            args.push("--context".to_string());
            args.push(ctx.to_string());
        }
        args.extend([
            "exec".to_string(),
            "-it".to_string(),
            container_id.to_string(),
            "/bin/sh".to_string(),
            "-c".to_string(),
            "if command -v bash >/dev/null 2>&1; then exec bash; else exec sh; fi".to_string(),
        ]);
        let docker_bin = find_docker_binary();
        let count = SERVICE_TASK_COUNTER.fetch_add(1, Ordering::SeqCst);
        let label = format!("Docker: {container_name}");
        let full_label = format!("docker exec -it {container_name}");
        let cwd = self.workspace_root(cx);
        let task = task::SpawnInTerminal {
            id: task::TaskId(format!("docker-exec-{count}")),
            full_label: full_label.clone(),
            label,
            command: Some(docker_bin),
            args,
            command_label: full_label,
            cwd,
            reveal_target: task::RevealTarget::Dock,
            ..Default::default()
        };
        let ws = self.workspace.clone();
        let window_handle = window.window_handle();
        cx.defer(move |cx| {
            window_handle
                .update(cx, |_, window, cx| {
                    ws.update(cx, |workspace, cx| {
                        workspace.spawn_in_terminal(task, window, cx).detach();
                    })
                    .ok();
                })
                .ok();
        });
    }

    fn spawn_terminal_command(
        &mut self,
        label: String,
        command: String,
        args: Vec<String>,
        cwd: Option<PathBuf>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let count = SERVICE_TASK_COUNTER.fetch_add(1, Ordering::SeqCst);
        let full_label = format!("{} {}", command, args.join(" "));
        let task = task::SpawnInTerminal {
            id: task::TaskId(format!("service-cmd-{count}")),
            full_label: full_label.clone(),
            label,
            command: Some(command),
            args,
            command_label: full_label,
            cwd: cwd.or_else(|| self.workspace_root(cx)),
            reveal_target: task::RevealTarget::Dock,
            ..Default::default()
        };
        let ws = self.workspace.clone();
        let window_handle = window.window_handle();
        cx.defer(move |cx| {
            window_handle
                .update(cx, |_, window, cx| {
                    ws.update(cx, |workspace, cx| {
                        workspace.spawn_in_terminal(task, window, cx).detach();
                    })
                    .ok();
                })
                .ok();
        });
    }

    fn run_service_config(&mut self, cfg: RunServiceConfig, cx: &mut Context<Self>) {
        let id = cfg.id.clone();
        let cwd = if cfg.working_dir.trim().is_empty() {
            self.workspace_root(cx)
        } else {
            Some(PathBuf::from(&cfg.working_dir))
        };
        self.running_configs.insert(id.clone());
        self.run_outputs
            .insert(id.clone(), format!("$ {}\nRunning…\n", cfg.command));
        cx.notify();

        let cmd_str = cfg.command.clone();
        cx.spawn(async move |this, cx| {
            let output = cx
                .background_executor()
                .spawn(async move {
                    let mut cmd = Command::new("/bin/sh");
                    cmd.args(["-lc", &cmd_str]);
                    if let Some(dir) = cwd {
                        cmd.current_dir(dir);
                    }
                    match cmd.output() {
                        Ok(o) => {
                            let stdout = String::from_utf8_lossy(&o.stdout);
                            let stderr = String::from_utf8_lossy(&o.stderr);
                            let code = o.status.code().unwrap_or(-1);
                            format!("$ {cmd_str}\n{stdout}{stderr}\n[Process exited with code {code}]\n")
                        }
                        Err(e) => format!("$ {cmd_str}\nFailed to run command: {e}\n"),
                    }
                })
                .await;

            this.update(cx, |this, cx| {
                this.running_configs.remove(&id);
                this.run_outputs.insert(id, output);
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    // -------------------------------------------------------------------------
    // Menus (Add Service '+' dropdown & Tree Right-Click Context Menus)
    // -------------------------------------------------------------------------

    fn deploy_add_service_menu(
        &mut self,
        position: Point<Pixels>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let panel_weak = cx.entity().downgrade();
        let menu = ContextMenu::build(window, cx, move |mut menu, _window, _cx| {
            // Run Configuration...
            {
                let pw = panel_weak.clone();
                menu = menu.item(
                    ContextMenuEntry::new("Run Configuration…")
                        .icon(IconName::PlayFilled)
                        .handler(move |window, cx| {
                            if let Some(p) = pw.upgrade() {
                                p.update(cx, |p, cx| p.open_add_run_configuration(window, cx));
                            }
                        }),
                );
            }
            // Docker Registry...
            {
                let pw = panel_weak.clone();
                menu = menu.item(
                    ContextMenuEntry::new("Docker Registry…")
                        .icon(IconName::Box)
                        .handler(move |window, cx| {
                            if let Some(p) = pw.upgrade() {
                                p.update(cx, |p, cx| p.open_add_docker_registry(window, cx));
                            }
                        }),
                );
            }
            menu = menu.separator();
            // Docker > Connection...
            {
                let pw = panel_weak.clone();
                menu = menu.item(
                    ContextMenuEntry::new("Docker: Connection…")
                        .icon(IconName::Server)
                        .handler(move |window, cx| {
                            if let Some(p) = pw.upgrade() {
                                p.update(cx, |p, cx| p.open_add_docker_connection(window, cx));
                            }
                        }),
                );
            }
            // Docker > Connections From Contexts
            {
                let pw = panel_weak.clone();
                menu = menu.item(
                    ContextMenuEntry::new("Docker: Connections From Contexts")
                        .icon(IconName::RotateCw)
                        .handler(move |_window, cx| {
                            if let Some(p) = pw.upgrade() {
                                p.update(cx, |p, cx| p.import_connections_from_contexts(cx));
                            }
                        }),
                );
            }
            menu
        });

        self.show_context_menu(menu, position, window, cx);
    }

    fn show_context_menu(
        &mut self,
        menu: Entity<ContextMenu>,
        position: Point<Pixels>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        window.focus(&menu.focus_handle(cx), cx);
        let sub = cx.subscribe(&menu, |this, _, _: &DismissEvent, cx| {
            this.context_menu = None;
            cx.notify();
        });
        self.context_menu = Some((menu, position, sub));
        cx.notify();
    }

    fn deploy_docker_conn_menu(
        &mut self,
        conn: DockerConnectionConfig,
        position: Point<Pixels>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let panel_weak = cx.entity().downgrade();
        let is_colima = conn.host.contains("colima")
            || conn.context_name.as_deref() == Some("colima");
        let connected = self
            .docker_states
            .get(&conn.id)
            .map(|s| s.connected)
            .unwrap_or(false);

        let menu = ContextMenu::build(window, cx, move |mut menu, _window, _cx| {
            {
                let c = conn.clone();
                let pw = panel_weak.clone();
                menu = menu.item(
                    ContextMenuEntry::new(if connected { "Refresh" } else { "Connect" })
                        .icon(IconName::RotateCw)
                        .handler(move |_w, cx| {
                            if let Some(p) = pw.upgrade() {
                                p.update(cx, |p, cx| p.refresh_connection(c.clone(), cx));
                            }
                        }),
                );
            }
            if connected {
                let id = conn.id.clone();
                let pw = panel_weak.clone();
                menu = menu.item(
                    ContextMenuEntry::new("Disconnect")
                        .icon(IconName::Stop)
                        .handler(move |_w, cx| {
                            if let Some(p) = pw.upgrade() {
                                p.update(cx, |p, cx| p.disconnect_connection(&id, cx));
                            }
                        }),
                );
            }
            if is_colima && !connected {
                let pw = panel_weak.clone();
                menu = menu.item(
                    ContextMenuEntry::new("Start Colima (Terminal)")
                        .icon(IconName::PlayFilled)
                        .handler(move |window, cx| {
                            if let Some(p) = pw.upgrade() {
                                p.update(cx, |p, cx| {
                                    p.spawn_terminal_command(
                                        "Start Colima".to_string(),
                                        "colima".to_string(),
                                        vec!["start".to_string()],
                                        None,
                                        window,
                                        cx,
                                    );
                                });
                            }
                        }),
                );
            }
            menu = menu.separator();
            {
                let c = conn.clone();
                let pw = panel_weak.clone();
                menu = menu.item(
                    ContextMenuEntry::new("Edit Connection…")
                        .icon(IconName::Pencil)
                        .handler(move |window, cx| {
                            if let Some(p) = pw.upgrade() {
                                p.update(cx, |p, cx| {
                                    AddServiceModal::open(
                                        p.workspace.clone(),
                                        cx.entity().downgrade(),
                                        ServiceModalKind::EditDockerConnection(c.clone()),
                                        window,
                                        cx,
                                    );
                                });
                            }
                        }),
                );
            }
            if connected {
                let id = conn.id.clone();
                let pw = panel_weak.clone();
                menu = menu.item(
                    ContextMenuEntry::new("Prune Stopped Containers")
                        .icon(IconName::Trash)
                        .handler(move |_w, cx| {
                            if let Some(p) = pw.upgrade() {
                                p.update(cx, |p, cx| {
                                    p.run_docker_action(
                                        id.clone(),
                                        vec!["container".into(), "prune".into(), "-f".into()],
                                        "Pruned stopped containers".to_string(),
                                        "Prune Containers",
                                        cx,
                                    );
                                });
                            }
                        }),
                );
            }
            menu = menu.separator();
            {
                let id = conn.id.clone();
                let pw = panel_weak.clone();
                menu = menu.item(
                    ContextMenuEntry::new("Remove Connection")
                        .icon(IconName::Trash)
                        .handler(move |_w, cx| {
                            if let Some(p) = pw.upgrade() {
                                p.update(cx, |p, cx| p.remove_docker_connection(&id, cx));
                            }
                        }),
                );
            }
            menu
        });

        self.show_context_menu(menu, position, window, cx);
    }

    fn deploy_container_menu(
        &mut self,
        conn_id: String,
        container: DockerContainer,
        position: Point<Pixels>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let panel_weak = cx.entity().downgrade();
        let running = container.is_running();
        let paused = container.is_paused();
        let cid = container.id.clone();
        let cname = container.name.clone();

        let menu = ContextMenu::build(window, cx, move |mut menu, _window, _cx| {
            {
                let conn_id = conn_id.clone();
                let cid = cid.clone();
                let cname = cname.clone();
                let pw = panel_weak.clone();
                menu = menu.item(
                    ContextMenuEntry::new("Start")
                        .icon(IconName::PlayFilled)
                        .disabled(running)
                        .handler(move |_w, cx| {
                            if let Some(p) = pw.upgrade() {
                                p.update(cx, |p, cx| {
                                    p.run_docker_action(
                                        conn_id.clone(),
                                        vec!["start".into(), cid.clone()],
                                        format!("Started container '{cname}'"),
                                        "Start Container",
                                        cx,
                                    );
                                });
                            }
                        }),
                );
            }
            {
                let conn_id = conn_id.clone();
                let cid = cid.clone();
                let cname = cname.clone();
                let pw = panel_weak.clone();
                menu = menu.item(
                    ContextMenuEntry::new("Stop")
                        .icon(IconName::Stop)
                        .disabled(!running && !paused)
                        .handler(move |_w, cx| {
                            if let Some(p) = pw.upgrade() {
                                p.update(cx, |p, cx| {
                                    p.run_docker_action(
                                        conn_id.clone(),
                                        vec!["stop".into(), cid.clone()],
                                        format!("Stopped container '{cname}'"),
                                        "Stop Container",
                                        cx,
                                    );
                                });
                            }
                        }),
                );
            }
            {
                let conn_id = conn_id.clone();
                let cid = cid.clone();
                let cname = cname.clone();
                let pw = panel_weak.clone();
                menu = menu.item(
                    ContextMenuEntry::new("Restart")
                        .icon(IconName::RotateCw)
                        .handler(move |_w, cx| {
                            if let Some(p) = pw.upgrade() {
                                p.update(cx, |p, cx| {
                                    p.run_docker_action(
                                        conn_id.clone(),
                                        vec!["restart".into(), cid.clone()],
                                        format!("Restarted container '{cname}'"),
                                        "Restart Container",
                                        cx,
                                    );
                                });
                            }
                        }),
                );
            }
            menu = menu.separator();
            {
                let conn_id = conn_id.clone();
                let cid = cid.clone();
                let cname = cname.clone();
                let pw = panel_weak.clone();
                menu = menu.item(
                    ContextMenuEntry::new("Exec Shell (Terminal)")
                        .icon(IconName::Terminal)
                        .disabled(!running)
                        .handler(move |window, cx| {
                            if let Some(p) = pw.upgrade() {
                                p.update(cx, |p, cx| {
                                    p.spawn_docker_exec_terminal(&conn_id, &cid, &cname, window, cx);
                                });
                            }
                        }),
                );
            }
            {
                let conn_id = conn_id.clone();
                let cid = cid.clone();
                let pw = panel_weak.clone();
                menu = menu.item(
                    ContextMenuEntry::new("View Logs")
                        .icon(IconName::FileGeneric)
                        .handler(move |_w, cx| {
                            if let Some(p) = pw.upgrade() {
                                p.update(cx, |p, cx| {
                                    p.container_tab = ContainerDetailTab::Log;
                                    p.select_item(
                                        SelectedServiceItem::Container {
                                            conn_id: conn_id.clone(),
                                            container_id: cid.clone(),
                                        },
                                        cx,
                                    );
                                });
                            }
                        }),
                );
            }
            {
                let conn_id = conn_id.clone();
                let cid = cid.clone();
                let pw = panel_weak.clone();
                menu = menu.item(
                    ContextMenuEntry::new("Inspect JSON")
                        .icon(IconName::FileCode)
                        .handler(move |_w, cx| {
                            if let Some(p) = pw.upgrade() {
                                p.update(cx, |p, cx| {
                                    p.container_tab = ContainerDetailTab::Inspect;
                                    p.select_item(
                                        SelectedServiceItem::Container {
                                            conn_id: conn_id.clone(),
                                            container_id: cid.clone(),
                                        },
                                        cx,
                                    );
                                });
                            }
                        }),
                );
            }
            menu = menu.separator();
            {
                let conn_id = conn_id.clone();
                let cid = cid.clone();
                let cname = cname.clone();
                let pw = panel_weak.clone();
                menu = menu.item(
                    ContextMenuEntry::new("Remove Container")
                        .icon(IconName::Trash)
                        .handler(move |window, cx| {
                            let prompt = window.prompt(
                                gpui::PromptLevel::Warning,
                                &format!("Remove container '{cname}'?"),
                                Some("Stopped or running container will be removed (`docker rm -f`)."),
                                &["Remove", "Cancel"],
                                cx,
                            );
                            let pw = pw.clone();
                            let conn_id = conn_id.clone();
                            let cid = cid.clone();
                            let cname = cname.clone();
                            window
                                .spawn(cx, async move |cx| {
                                    if prompt.await.ok() != Some(0) {
                                        return;
                                    }
                                    cx.update(|_w, cx| {
                                        if let Some(p) = pw.upgrade() {
                                            p.update(cx, |p, cx| {
                                                p.run_docker_action(
                                                    conn_id,
                                                    vec!["rm".into(), "-f".into(), cid],
                                                    format!("Removed container '{cname}'"),
                                                    "Remove Container",
                                                    cx,
                                                );
                                            });
                                        }
                                    })
                                    .ok();
                                })
                                .detach();
                        }),
                );
            }
            menu
        });

        self.show_context_menu(menu, position, window, cx);
    }

    fn deploy_compose_menu(
        &mut self,
        conn_id: String,
        project: String,
        position: Point<Pixels>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let panel_weak = cx.entity().downgrade();
        let menu = ContextMenu::build(window, cx, move |mut menu, _window, _cx| {
            {
                let cid = conn_id.clone();
                let proj = project.clone();
                let pw = panel_weak.clone();
                menu = menu.item(
                    ContextMenuEntry::new("Up (Detached)")
                        .icon(IconName::PlayFilled)
                        .handler(move |_w, cx| {
                            if let Some(p) = pw.upgrade() {
                                p.update(cx, |p, cx| {
                                    p.run_compose_action(
                                        cid.clone(),
                                        proj.clone(),
                                        vec!["up".into(), "-d".into()],
                                        format!("Started compose stack '{proj}'"),
                                        "Compose Up",
                                        cx,
                                    );
                                });
                            }
                        }),
                );
            }
            {
                let cid = conn_id.clone();
                let proj = project.clone();
                let pw = panel_weak.clone();
                menu = menu.item(
                    ContextMenuEntry::new("Down")
                        .icon(IconName::Stop)
                        .handler(move |_w, cx| {
                            if let Some(p) = pw.upgrade() {
                                p.update(cx, |p, cx| {
                                    p.run_compose_action(
                                        cid.clone(),
                                        proj.clone(),
                                        vec!["down".into()],
                                        format!("Stopped compose stack '{proj}'"),
                                        "Compose Down",
                                        cx,
                                    );
                                });
                            }
                        }),
                );
            }
            {
                let cid = conn_id.clone();
                let proj = project.clone();
                let pw = panel_weak.clone();
                menu = menu.item(
                    ContextMenuEntry::new("Restart")
                        .icon(IconName::RotateCw)
                        .handler(move |_w, cx| {
                            if let Some(p) = pw.upgrade() {
                                p.update(cx, |p, cx| {
                                    p.run_compose_action(
                                        cid.clone(),
                                        proj.clone(),
                                        vec!["restart".into()],
                                        format!("Restarted compose stack '{proj}'"),
                                        "Compose Restart",
                                        cx,
                                    );
                                });
                            }
                        }),
                );
            }
            menu
        });
        self.show_context_menu(menu, position, window, cx);
    }

    // -------------------------------------------------------------------------
    // Tree Row Building & Rendering
    // -------------------------------------------------------------------------

    fn build_tree_rows(&self) -> Vec<ServiceTreeRow> {
        let mut rows = Vec::new();

        for conn in &self.config.docker_connections {
            let state = self.docker_states.get(&conn.id);
            let connected = state.map(|s| s.connected).unwrap_or(false);
            let loading = state.map(|s| s.loading).unwrap_or(false);
            let has_error = state.and_then(|s| s.error.as_ref()).is_some();
            let running_count = state
                .map(|s| s.containers.iter().filter(|c| c.is_running()).count())
                .unwrap_or(0);
            let total_containers = state.map(|s| s.containers.len()).unwrap_or(0);
            let conn_key = format!("conn:{}", conn.id);
            let expanded = self.expanded_keys.contains(&conn_key);

            rows.push(ServiceTreeRow::DockerConn {
                conn: conn.clone(),
                connected,
                loading,
                has_error,
                expanded,
                running_count,
                total_containers,
            });

            if expanded && connected {
                if let Some(state) = state {
                    // Compose stacks (from running containers + detected local compose file)
                    let mut compose_map: BTreeMap<String, (usize, usize, bool)> = BTreeMap::new();
                    for c in &state.containers {
                        if let Some(proj) = &c.compose_project {
                            let entry = compose_map.entry(proj.clone()).or_insert((0, 0, false));
                            entry.1 += 1;
                            if c.is_running() {
                                entry.0 += 1;
                            }
                        }
                    }
                    for local in &self.local_compose_files {
                        let entry = compose_map
                            .entry(local.project_name.clone())
                            .or_insert((0, 0, true));
                        entry.2 = true;
                    }
                    if !compose_map.is_empty() {
                        let grp_key = format!("grp:{}:compose", conn.id);
                        let grp_exp = self.expanded_keys.contains(&grp_key);
                        rows.push(ServiceTreeRow::DockerGroup {
                            conn_id: conn.id.clone(),
                            group_key: grp_key,
                            label: "Compose".to_string(),
                            count_label: format!("{}", compose_map.len()),
                            expanded: grp_exp,
                        });
                        if grp_exp {
                            for (project, (running, total, has_local_file)) in compose_map {
                                rows.push(ServiceTreeRow::ComposeNode {
                                    conn_id: conn.id.clone(),
                                    project,
                                    running,
                                    total,
                                    has_local_file,
                                });
                            }
                        }
                    }

                    // Containers
                    let c_key = format!("grp:{}:containers", conn.id);
                    let c_exp = self.expanded_keys.contains(&c_key);
                    rows.push(ServiceTreeRow::DockerGroup {
                        conn_id: conn.id.clone(),
                        group_key: c_key,
                        label: "Containers".to_string(),
                        count_label: format!("{running_count}/{total_containers}"),
                        expanded: c_exp,
                    });
                    if c_exp {
                        for container in &state.containers {
                            rows.push(ServiceTreeRow::ContainerNode {
                                conn_id: conn.id.clone(),
                                container: container.clone(),
                            });
                        }
                    }

                    // Images
                    let i_key = format!("grp:{}:images", conn.id);
                    let i_exp = self.expanded_keys.contains(&i_key);
                    rows.push(ServiceTreeRow::DockerGroup {
                        conn_id: conn.id.clone(),
                        group_key: i_key,
                        label: "Images".to_string(),
                        count_label: format!("{}", state.images.len()),
                        expanded: i_exp,
                    });
                    if i_exp {
                        for image in &state.images {
                            rows.push(ServiceTreeRow::ImageNode {
                                conn_id: conn.id.clone(),
                                image: image.clone(),
                            });
                        }
                    }

                    // Networks
                    let n_key = format!("grp:{}:networks", conn.id);
                    let n_exp = self.expanded_keys.contains(&n_key);
                    rows.push(ServiceTreeRow::DockerGroup {
                        conn_id: conn.id.clone(),
                        group_key: n_key,
                        label: "Networks".to_string(),
                        count_label: format!("{}", state.networks.len()),
                        expanded: n_exp,
                    });
                    if n_exp {
                        for network in &state.networks {
                            rows.push(ServiceTreeRow::NetworkNode {
                                conn_id: conn.id.clone(),
                                network: network.clone(),
                            });
                        }
                    }

                    // Volumes
                    let v_key = format!("grp:{}:volumes", conn.id);
                    let v_exp = self.expanded_keys.contains(&v_key);
                    rows.push(ServiceTreeRow::DockerGroup {
                        conn_id: conn.id.clone(),
                        group_key: v_key,
                        label: "Volumes".to_string(),
                        count_label: format!("{}", state.volumes.len()),
                        expanded: v_exp,
                    });
                    if v_exp {
                        for volume in &state.volumes {
                            rows.push(ServiceTreeRow::VolumeNode {
                                conn_id: conn.id.clone(),
                                volume: volume.clone(),
                            });
                        }
                    }
                }
            }
        }

        // Docker Registries
        if !self.config.docker_registries.is_empty() {
            let expanded = self.expanded_keys.contains("registries");
            rows.push(ServiceTreeRow::SectionHeader {
                key: "registries".to_string(),
                label: "Docker Registries".to_string(),
                count: self.config.docker_registries.len(),
                expanded,
            });
            if expanded {
                for reg in &self.config.docker_registries {
                    rows.push(ServiceTreeRow::RegistryNode {
                        registry: reg.clone(),
                    });
                }
            }
        }

        // Run Configurations
        if !self.config.run_configurations.is_empty() {
            let expanded = self.expanded_keys.contains("run_configs");
            rows.push(ServiceTreeRow::SectionHeader {
                key: "run_configs".to_string(),
                label: "Run Configurations".to_string(),
                count: self.config.run_configurations.len(),
                expanded,
            });
            if expanded {
                for cfg in &self.config.run_configurations {
                    rows.push(ServiceTreeRow::RunConfigNode {
                        running: self.running_configs.contains(&cfg.id),
                        config: cfg.clone(),
                    });
                }
            }
        }

        rows
    }

    fn render_tree_row(
        &self,
        ix: usize,
        row: ServiceTreeRow,
        cx: &mut Context<Self>,
    ) -> gpui::AnyElement {
        let colors = cx.theme().colors();
        match row {
            ServiceTreeRow::DockerConn {
                conn,
                connected,
                loading,
                has_error,
                expanded,
                running_count,
                total_containers,
            } => {
                let selected = matches!(
                    &self.selected,
                    Some(SelectedServiceItem::DockerConnection { conn_id }) if conn_id == &conn.id
                );
                let conn_id_click = conn.id.clone();
                let conn_menu = conn.clone();
                let key_toggle = format!("conn:{}", conn.id);
                let dot_color = if connected {
                    Color::Created
                } else if has_error {
                    Color::Error
                } else {
                    Color::Muted
                };

                h_flex()
                    .id(("svc-docker-conn", ix))
                    .w_full()
                    .h(px(25.))
                    .px_1p5()
                    .gap_1p5()
                    .items_center()
                    .cursor_pointer()
                    .when(selected, |s| s.bg(colors.element_selected))
                    .hover(|s| s.bg(colors.element_hover))
                    .on_mouse_down(
                        MouseButton::Right,
                        cx.listener(move |this, ev: &MouseDownEvent, window, cx| {
                            cx.stop_propagation();
                            this.deploy_docker_conn_menu(conn_menu.clone(), ev.position, window, cx);
                        }),
                    )
                    .on_click(cx.listener(move |this, _, _, cx| {
                        if this.expanded_keys.contains(&key_toggle) {
                            this.expanded_keys.remove(&key_toggle);
                        } else {
                            this.expanded_keys.insert(key_toggle.clone());
                        }
                        this.select_item(
                            SelectedServiceItem::DockerConnection {
                                conn_id: conn_id_click.clone(),
                            },
                            cx,
                        );
                    }))
                    .child(
                        Icon::new(if expanded {
                            IconName::ChevronDown
                        } else {
                            IconName::ChevronRight
                        })
                        .size(IconSize::XSmall)
                        .color(Color::Muted),
                    )
                    .child(
                        Icon::new(IconName::Server)
                            .size(IconSize::XSmall)
                            .color(dot_color),
                    )
                    .child(
                        div().flex_1().min_w_0().child(
                            Label::new(conn.name)
                                .size(LabelSize::Small)
                                .weight(FontWeight::MEDIUM)
                                .truncate(),
                        ),
                    )
                    .child(
                        Label::new(if loading {
                            "…".to_string()
                        } else if connected {
                            format!("{running_count}/{total_containers}")
                        } else {
                            "offline".to_string()
                        })
                        .size(LabelSize::XSmall)
                        .color(if connected {
                            Color::Created
                        } else {
                            Color::Muted
                        }),
                    )
                    .into_any_element()
            }
            ServiceTreeRow::DockerGroup {
                group_key,
                label,
                count_label,
                expanded,
                ..
            } => {
                let key_click = group_key.clone();
                h_flex()
                    .id(("svc-docker-grp", ix))
                    .w_full()
                    .h(px(23.))
                    .pl(px(18.))
                    .pr_2()
                    .gap_1()
                    .items_center()
                    .cursor_pointer()
                    .hover(|s| s.bg(colors.element_hover))
                    .on_click(cx.listener(move |this, _, _, cx| {
                        if this.expanded_keys.contains(&key_click) {
                            this.expanded_keys.remove(&key_click);
                        } else {
                            this.expanded_keys.insert(key_click.clone());
                        }
                        cx.notify();
                    }))
                    .child(
                        Icon::new(if expanded {
                            IconName::ChevronDown
                        } else {
                            IconName::ChevronRight
                        })
                        .size(IconSize::XSmall)
                        .color(Color::Muted),
                    )
                    .child(Label::new(label).size(LabelSize::Small).color(Color::Muted))
                    .child(
                        Label::new(count_label)
                            .size(LabelSize::XSmall)
                            .color(Color::Muted),
                    )
                    .into_any_element()
            }
            ServiceTreeRow::ComposeNode {
                conn_id,
                project,
                running,
                total,
                has_local_file,
            } => {
                let selected = matches!(
                    &self.selected,
                    Some(SelectedServiceItem::ComposeProject { conn_id: c, project: p })
                        if c == &conn_id && p == &project
                );
                let cid_click = conn_id.clone();
                let proj_click = project.clone();
                let cid_menu = conn_id.clone();
                let proj_menu = project.clone();
                h_flex()
                    .id(("svc-compose", ix))
                    .w_full()
                    .h(px(23.))
                    .pl(px(34.))
                    .pr_2()
                    .gap_1p5()
                    .items_center()
                    .cursor_pointer()
                    .when(selected, |s| s.bg(colors.element_selected))
                    .hover(|s| s.bg(colors.element_hover))
                    .on_mouse_down(
                        MouseButton::Right,
                        cx.listener(move |this, ev: &MouseDownEvent, window, cx| {
                            cx.stop_propagation();
                            this.deploy_compose_menu(
                                cid_menu.clone(),
                                proj_menu.clone(),
                                ev.position,
                                window,
                                cx,
                            );
                        }),
                    )
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.select_item(
                            SelectedServiceItem::ComposeProject {
                                conn_id: cid_click.clone(),
                                project: proj_click.clone(),
                            },
                            cx,
                        );
                    }))
                    .child(
                        Icon::new(IconName::ListTree)
                            .size(IconSize::XSmall)
                            .color(if running > 0 {
                                Color::Created
                            } else {
                                Color::Muted
                            }),
                    )
                    .child(
                        div().flex_1().min_w_0().child(
                            Label::new(project)
                                .size(LabelSize::Small)
                                .truncate(),
                        ),
                    )
                    .child(
                        Label::new(if total > 0 {
                            format!("{running}/{total}")
                        } else if has_local_file {
                            "compose".to_string()
                        } else {
                            String::new()
                        })
                        .size(LabelSize::XSmall)
                        .color(Color::Muted),
                    )
                    .into_any_element()
            }
            ServiceTreeRow::ContainerNode { conn_id, container } => {
                let selected = matches!(
                    &self.selected,
                    Some(SelectedServiceItem::Container { conn_id: c, container_id })
                        if c == &conn_id && container_id == &container.id
                );
                let running = container.is_running();
                let cid_click = conn_id.clone();
                let cont_id_click = container.id.clone();
                let cid_menu = conn_id.clone();
                let cont_menu = container.clone();

                h_flex()
                    .id(("svc-container", ix))
                    .w_full()
                    .h(px(23.))
                    .pl(px(34.))
                    .pr_2()
                    .gap_1p5()
                    .items_center()
                    .cursor_pointer()
                    .when(selected, |s| s.bg(colors.element_selected))
                    .hover(|s| s.bg(colors.element_hover))
                    .on_mouse_down(
                        MouseButton::Right,
                        cx.listener(move |this, ev: &MouseDownEvent, window, cx| {
                            cx.stop_propagation();
                            this.deploy_container_menu(
                                cid_menu.clone(),
                                cont_menu.clone(),
                                ev.position,
                                window,
                                cx,
                            );
                        }),
                    )
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.select_item(
                            SelectedServiceItem::Container {
                                conn_id: cid_click.clone(),
                                container_id: cont_id_click.clone(),
                            },
                            cx,
                        );
                    }))
                    .child(
                        div()
                            .w(px(7.))
                            .h(px(7.))
                            .rounded_full()
                            .flex_none()
                            .bg(if running {
                                gpui::rgb(0x36b37e)
                            } else {
                                gpui::rgb(0x6b7280)
                            }),
                    )
                    .child(
                        div().flex_1().min_w_0().child(
                            Label::new(container.name)
                                .size(LabelSize::Small)
                                .color(if running {
                                    Color::Default
                                } else {
                                    Color::Muted
                                })
                                .truncate(),
                        ),
                    )
                    .into_any_element()
            }
            ServiceTreeRow::ImageNode { conn_id, image } => {
                let selected = matches!(
                    &self.selected,
                    Some(SelectedServiceItem::Image { conn_id: c, image_id })
                        if c == &conn_id && image_id == &image.id
                );
                let label = image.display_name();
                let size = image.size.clone();
                let cid = conn_id.clone();
                let img_id = image.id.clone();
                h_flex()
                    .id(("svc-image", ix))
                    .w_full()
                    .h(px(23.))
                    .pl(px(34.))
                    .pr_2()
                    .gap_1p5()
                    .items_center()
                    .cursor_pointer()
                    .when(selected, |s| s.bg(colors.element_selected))
                    .hover(|s| s.bg(colors.element_hover))
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.select_item(
                            SelectedServiceItem::Image {
                                conn_id: cid.clone(),
                                image_id: img_id.clone(),
                            },
                            cx,
                        );
                    }))
                    .child(
                        Icon::new(IconName::Box)
                            .size(IconSize::XSmall)
                            .color(Color::Muted),
                    )
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .child(Label::new(label).size(LabelSize::Small).truncate()),
                    )
                    .child(Label::new(size).size(LabelSize::XSmall).color(Color::Muted))
                    .into_any_element()
            }
            ServiceTreeRow::NetworkNode { conn_id, network } => {
                let selected = matches!(
                    &self.selected,
                    Some(SelectedServiceItem::Network { conn_id: c, network_id })
                        if c == &conn_id && network_id == &network.id
                );
                let cid = conn_id.clone();
                let nid = network.id.clone();
                h_flex()
                    .id(("svc-network", ix))
                    .w_full()
                    .h(px(23.))
                    .pl(px(34.))
                    .pr_2()
                    .gap_1p5()
                    .items_center()
                    .cursor_pointer()
                    .when(selected, |s| s.bg(colors.element_selected))
                    .hover(|s| s.bg(colors.element_hover))
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.select_item(
                            SelectedServiceItem::Network {
                                conn_id: cid.clone(),
                                network_id: nid.clone(),
                            },
                            cx,
                        );
                    }))
                    .child(
                        Icon::new(IconName::Public)
                            .size(IconSize::XSmall)
                            .color(Color::Muted),
                    )
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .child(Label::new(network.name).size(LabelSize::Small).truncate()),
                    )
                    .child(
                        Label::new(network.driver)
                            .size(LabelSize::XSmall)
                            .color(Color::Muted),
                    )
                    .into_any_element()
            }
            ServiceTreeRow::VolumeNode { conn_id, volume } => {
                let selected = matches!(
                    &self.selected,
                    Some(SelectedServiceItem::Volume { conn_id: c, volume_name })
                        if c == &conn_id && volume_name == &volume.name
                );
                let cid = conn_id.clone();
                let vname = volume.name.clone();
                h_flex()
                    .id(("svc-volume", ix))
                    .w_full()
                    .h(px(23.))
                    .pl(px(34.))
                    .pr_2()
                    .gap_1p5()
                    .items_center()
                    .cursor_pointer()
                    .when(selected, |s| s.bg(colors.element_selected))
                    .hover(|s| s.bg(colors.element_hover))
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.select_item(
                            SelectedServiceItem::Volume {
                                conn_id: cid.clone(),
                                volume_name: vname.clone(),
                            },
                            cx,
                        );
                    }))
                    .child(
                        Icon::new(IconName::DatabaseZap)
                            .size(IconSize::XSmall)
                            .color(Color::Muted),
                    )
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .child(Label::new(volume.name).size(LabelSize::Small).truncate()),
                    )
                    .into_any_element()
            }
            ServiceTreeRow::SectionHeader {
                key,
                label,
                count,
                expanded,
            } => {
                let k = key.clone();
                h_flex()
                    .id(("svc-section", ix))
                    .w_full()
                    .h(px(24.))
                    .px_1p5()
                    .gap_1()
                    .items_center()
                    .cursor_pointer()
                    .hover(|s| s.bg(colors.element_hover))
                    .on_click(cx.listener(move |this, _, _, cx| {
                        if this.expanded_keys.contains(&k) {
                            this.expanded_keys.remove(&k);
                        } else {
                            this.expanded_keys.insert(k.clone());
                        }
                        cx.notify();
                    }))
                    .child(
                        Icon::new(if expanded {
                            IconName::ChevronDown
                        } else {
                            IconName::ChevronRight
                        })
                        .size(IconSize::XSmall)
                        .color(Color::Muted),
                    )
                    .child(
                        Label::new(label)
                            .size(LabelSize::Small)
                            .weight(FontWeight::MEDIUM),
                    )
                    .child(
                        Label::new(format!("{count}"))
                            .size(LabelSize::XSmall)
                            .color(Color::Muted),
                    )
                    .into_any_element()
            }
            ServiceTreeRow::RegistryNode { registry } => {
                let selected = matches!(
                    &self.selected,
                    Some(SelectedServiceItem::Registry { registry_id }) if registry_id == &registry.id
                );
                let id = registry.id.clone();
                h_flex()
                    .id(("svc-registry", ix))
                    .w_full()
                    .h(px(23.))
                    .pl(px(22.))
                    .pr_2()
                    .gap_1p5()
                    .items_center()
                    .cursor_pointer()
                    .when(selected, |s| s.bg(colors.element_selected))
                    .hover(|s| s.bg(colors.element_hover))
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.select_item(
                            SelectedServiceItem::Registry {
                                registry_id: id.clone(),
                            },
                            cx,
                        );
                    }))
                    .child(
                        Icon::new(IconName::Box)
                            .size(IconSize::XSmall)
                            .color(Color::Accent),
                    )
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .child(Label::new(registry.name).size(LabelSize::Small).truncate()),
                    )
                    .into_any_element()
            }
            ServiceTreeRow::RunConfigNode { config, running } => {
                let selected = matches!(
                    &self.selected,
                    Some(SelectedServiceItem::RunConfig { config_id }) if config_id == &config.id
                );
                let id = config.id.clone();
                h_flex()
                    .id(("svc-run-cfg", ix))
                    .w_full()
                    .h(px(23.))
                    .pl(px(22.))
                    .pr_2()
                    .gap_1p5()
                    .items_center()
                    .cursor_pointer()
                    .when(selected, |s| s.bg(colors.element_selected))
                    .hover(|s| s.bg(colors.element_hover))
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.select_item(
                            SelectedServiceItem::RunConfig {
                                config_id: id.clone(),
                            },
                            cx,
                        );
                    }))
                    .child(
                        Icon::new(IconName::PlayFilled)
                            .size(IconSize::XSmall)
                            .color(if running {
                                Color::Created
                            } else {
                                Color::Muted
                            }),
                    )
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .child(Label::new(config.name).size(LabelSize::Small).truncate()),
                    )
                    .into_any_element()
            }
        }
    }

    // -------------------------------------------------------------------------
    // Right-Hand Detail Pane Rendering
    // -------------------------------------------------------------------------

    fn render_detail_pane(&mut self, cx: &mut Context<Self>) -> impl IntoElement {
        let colors = cx.theme().colors().clone();
        let Some(selected) = self.selected.clone() else {
            return v_flex()
                .flex_1()
                .h_full()
                .items_center()
                .justify_center()
                .gap_2()
                .child(
                    Label::new("Select a service or add a Docker / Run Configuration connection")
                        .size(LabelSize::Small)
                        .color(Color::Muted),
                )
                .child(
                    h_flex()
                        .gap_2()
                        .child(
                            Button::new("svc-empty-add-docker", "Add Docker Connection…")
                                .size(ButtonSize::Compact)
                                .style(ButtonStyle::Tinted(TintColor::Accent))
                                .on_click(cx.listener(|this, _, window, cx| {
                                    this.open_add_docker_connection(window, cx);
                                })),
                        )
                        .child(
                            Button::new("svc-empty-import-ctx", "Connections From Contexts")
                                .size(ButtonSize::Compact)
                                .style(ButtonStyle::Outlined)
                                .on_click(cx.listener(|this, _, _, cx| {
                                    this.import_connections_from_contexts(cx);
                                })),
                        ),
                )
                .into_any_element();
        };

        match selected {
            SelectedServiceItem::DockerConnection { conn_id } => {
                let Some(conn) = self.find_connection(&conn_id) else {
                    return div().flex_1().into_any_element();
                };
                let state = self.docker_states.get(&conn_id).cloned().unwrap_or_default();
                let is_colima = conn.host.contains("colima")
                    || conn.context_name.as_deref() == Some("colima");
                let conn_refresh = conn.clone();
                let conn_edit = conn.clone();
                let cid_disc = conn.id.clone();
                let cid_rm = conn.id.clone();

                v_flex()
                    .flex_1()
                    .min_w_0()
                    .h_full()
                    .child(
                        h_flex()
                            .w_full()
                            .h(px(28.))
                            .px_2()
                            .gap_1()
                            .items_center()
                            .border_b_1()
                            .border_color(colors.border_variant)
                            .child(
                                IconButton::new("svc-conn-connect", IconName::PlayFilled)
                                    .icon_size(IconSize::Small)
                                    .icon_color(Color::Created)
                                    .tooltip(Tooltip::text("Connect / Refresh"))
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        this.refresh_connection(conn_refresh.clone(), cx);
                                    })),
                            )
                            .when(state.connected, |this| {
                                this.child(
                                    IconButton::new("svc-conn-stop", IconName::Stop)
                                        .icon_size(IconSize::Small)
                                        .icon_color(Color::Error)
                                        .tooltip(Tooltip::text("Disconnect"))
                                        .on_click(cx.listener(move |this, _, _, cx| {
                                            this.disconnect_connection(&cid_disc, cx);
                                        })),
                                )
                            })
                            .child(
                                IconButton::new("svc-conn-edit", IconName::Pencil)
                                    .icon_size(IconSize::Small)
                                    .tooltip(Tooltip::text("Edit Connection…"))
                                    .on_click(cx.listener(move |this, _, window, cx| {
                                        AddServiceModal::open(
                                            this.workspace.clone(),
                                            cx.entity().downgrade(),
                                            ServiceModalKind::EditDockerConnection(conn_edit.clone()),
                                            window,
                                            cx,
                                        );
                                    })),
                            )
                            .child(
                                IconButton::new("svc-conn-remove", IconName::Trash)
                                    .icon_size(IconSize::Small)
                                    .tooltip(Tooltip::text("Remove Connection"))
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        this.remove_docker_connection(&cid_rm, cx);
                                    })),
                            )
                            .when(is_colima && !state.connected, |this| {
                                this.child(
                                    Button::new("svc-start-colima", "Start Colima")
                                        .size(ButtonSize::Compact)
                                        .style(ButtonStyle::Tinted(TintColor::Accent))
                                        .on_click(cx.listener(|this, _, window, cx| {
                                            this.spawn_terminal_command(
                                                "Start Colima".to_string(),
                                                "colima".to_string(),
                                                vec!["start".to_string()],
                                                None,
                                                window,
                                                cx,
                                            );
                                        })),
                                )
                            }),
                    )
                    .child(
                        v_flex()
                            .flex_1()
                            .p_3()
                            .gap_2()
                            .child(
                                Label::new(format!("{} — {}", conn.name, if conn.host.is_empty() { "default context" } else { &conn.host }))
                                    .size(LabelSize::Small)
                                    .weight(FontWeight::SEMIBOLD),
                            )
                            .when(state.loading, |this| {
                                this.child(
                                    Label::new("Connecting to Docker daemon…")
                                        .size(LabelSize::Small)
                                        .color(Color::Accent),
                                )
                            })
                            .when_some(state.error.clone(), |this, err| {
                                this.child(
                                    div()
                                        .p_2()
                                        .rounded_md()
                                        .border_1()
                                        .border_color(colors.border_variant)
                                        .bg(colors.surface_background)
                                        .child(
                                            Label::new(err)
                                                .size(LabelSize::Small)
                                                .color(Color::Error),
                                        ),
                                )
                            })
                            .when(state.connected, |this| {
                                let running = state.containers.iter().filter(|c| c.is_running()).count();
                                this.child(
                                    Label::new(format!(
                                        "Connected • Docker {} ({})",
                                        state.server_version.as_deref().unwrap_or("unknown"),
                                        state.os_arch.as_deref().unwrap_or("unknown")
                                    ))
                                    .size(LabelSize::Small)
                                    .color(Color::Created),
                                )
                                .child(
                                    Label::new(format!(
                                        "Containers: {} running / {} total  •  Images: {}  •  Networks: {}  •  Volumes: {}",
                                        running,
                                        state.containers.len(),
                                        state.images.len(),
                                        state.networks.len(),
                                        state.volumes.len(),
                                    ))
                                    .size(LabelSize::Small)
                                    .color(Color::Muted),
                                )
                            }),
                    )
                    .into_any_element()
            }
            SelectedServiceItem::Container {
                conn_id,
                container_id,
            } => {
                let container = self
                    .docker_states
                    .get(&conn_id)
                    .and_then(|s| s.containers.iter().find(|c| c.id == container_id))
                    .cloned();
                let Some(container) = container else {
                    return v_flex()
                        .flex_1()
                        .p_3()
                        .child(Label::new("Container not found").size(LabelSize::Small).color(Color::Muted))
                        .into_any_element();
                };

                let running = container.is_running();
                let cname = container.name.clone();
                let cid_start = conn_id.clone();
                let cid_stop = conn_id.clone();
                let cid_restart = conn_id.clone();
                let cid_exec = conn_id.clone();
                let cid_refresh = conn_id.clone();
                let cid_rm = conn_id.clone();
                let cont_start = container.id.clone();
                let cont_stop = container.id.clone();
                let cont_restart = container.id.clone();
                let cont_exec = container.id.clone();
                let cont_refresh = container.id.clone();
                let cont_rm = container.id.clone();
                let cname_start = cname.clone();
                let cname_stop = cname.clone();
                let cname_restart = cname.clone();
                let cname_exec = cname.clone();
                let cname_rm = cname.clone();

                let active_tab = self.container_tab;
                let tab_btn = |id: &'static str, label: &'static str, tab: ContainerDetailTab, cx: &mut Context<Self>| {
                    let is_active = active_tab == tab;
                    div()
                        .id(id)
                        .px_2()
                        .py_0p5()
                        .cursor_pointer()
                        .border_b_2()
                        .border_color(if is_active {
                            colors.border_focused
                        } else {
                            gpui::transparent_black()
                        })
                        .on_click(cx.listener(move |this, _, _, cx| {
                            this.container_tab = tab;
                            cx.notify();
                        }))
                        .child(
                            Label::new(label)
                                .size(LabelSize::XSmall)
                                .color(if is_active {
                                    Color::Default
                                } else {
                                    Color::Muted
                                }),
                        )
                };

                let body: gpui::AnyElement = match self.container_tab {
                    ContainerDetailTab::Log => div()
                        .id("svc-container-logs")
                        .flex_1()
                        .min_h_0()
                        .overflow_y_scroll()
                        .track_scroll(&self.detail_scroll)
                        .p_2()
                        .bg(colors.editor_background)
                        .child(
                            Label::new(if self.detail_loading {
                                "Loading logs…".to_string()
                            } else {
                                self.detail_logs.clone()
                            })
                            .size(LabelSize::XSmall),
                        )
                        .into_any_element(),
                    ContainerDetailTab::Properties => v_flex()
                        .flex_1()
                        .p_3()
                        .gap_1p5()
                        .child(Label::new(format!("Name: {}", container.name)).size(LabelSize::Small))
                        .child(Label::new(format!("Container ID: {}", container.id)).size(LabelSize::Small).color(Color::Muted))
                        .child(Label::new(format!("Image: {}", container.image)).size(LabelSize::Small))
                        .child(Label::new(format!("Status: {} ({})", container.status, container.state)).size(LabelSize::Small))
                        .child(Label::new(format!("Ports: {}", if container.ports.is_empty() { "—" } else { &container.ports })).size(LabelSize::Small))
                        .when_some(container.compose_project.clone(), |this, proj| {
                            this.child(Label::new(format!("Compose Project: {proj}")).size(LabelSize::Small))
                        })
                        .when_some(container.compose_service.clone(), |this, svc| {
                            this.child(Label::new(format!("Compose Service: {svc}")).size(LabelSize::Small))
                        })
                        .into_any_element(),
                    ContainerDetailTab::Environment => v_flex()
                        .id("svc-container-env")
                        .flex_1()
                        .min_h_0()
                        .overflow_y_scroll()
                        .p_2()
                        .gap_0p5()
                        .bg(colors.editor_background)
                        .children(if self.detail_env.is_empty() {
                            vec![Label::new("(no environment variables)").size(LabelSize::XSmall).color(Color::Muted).into_any_element()]
                        } else {
                            self.detail_env
                                .iter()
                                .map(|line| Label::new(line.clone()).size(LabelSize::XSmall).into_any_element())
                                .collect()
                        })
                        .into_any_element(),
                    ContainerDetailTab::Inspect => div()
                        .id("svc-container-inspect")
                        .flex_1()
                        .min_h_0()
                        .overflow_y_scroll()
                        .p_2()
                        .bg(colors.editor_background)
                        .child(Label::new(self.detail_inspect.clone()).size(LabelSize::XSmall))
                        .into_any_element(),
                };

                v_flex()
                    .flex_1()
                    .min_w_0()
                    .h_full()
                    .child(
                        h_flex()
                            .w_full()
                            .h(px(28.))
                            .px_2()
                            .gap_1()
                            .items_center()
                            .justify_between()
                            .border_b_1()
                            .border_color(colors.border_variant)
                            .child(
                                h_flex()
                                    .gap_1()
                                    .items_center()
                                    .child(
                                        IconButton::new("svc-c-start", IconName::PlayFilled)
                                            .icon_size(IconSize::Small)
                                            .icon_color(Color::Created)
                                            .disabled(running)
                                            .tooltip(Tooltip::text("Start Container"))
                                            .on_click(cx.listener(move |this, _, _, cx| {
                                                this.run_docker_action(
                                                    cid_start.clone(),
                                                    vec!["start".into(), cont_start.clone()],
                                                    format!("Started '{cname_start}'"),
                                                    "Start Container",
                                                    cx,
                                                );
                                            })),
                                    )
                                    .child(
                                        IconButton::new("svc-c-stop", IconName::Stop)
                                            .icon_size(IconSize::Small)
                                            .icon_color(Color::Error)
                                            .disabled(!running)
                                            .tooltip(Tooltip::text("Stop Container"))
                                            .on_click(cx.listener(move |this, _, _, cx| {
                                                this.run_docker_action(
                                                    cid_stop.clone(),
                                                    vec!["stop".into(), cont_stop.clone()],
                                                    format!("Stopped '{cname_stop}'"),
                                                    "Stop Container",
                                                    cx,
                                                );
                                            })),
                                    )
                                    .child(
                                        IconButton::new("svc-c-restart", IconName::RotateCw)
                                            .icon_size(IconSize::Small)
                                            .tooltip(Tooltip::text("Restart Container"))
                                            .on_click(cx.listener(move |this, _, _, cx| {
                                                this.run_docker_action(
                                                    cid_restart.clone(),
                                                    vec!["restart".into(), cont_restart.clone()],
                                                    format!("Restarted '{cname_restart}'"),
                                                    "Restart Container",
                                                    cx,
                                                );
                                            })),
                                    )
                                    .child(
                                        IconButton::new("svc-c-exec", IconName::Terminal)
                                            .icon_size(IconSize::Small)
                                            .disabled(!running)
                                            .tooltip(Tooltip::text("Exec Shell in Terminal"))
                                            .on_click(cx.listener(move |this, _, window, cx| {
                                                this.spawn_docker_exec_terminal(
                                                    &cid_exec,
                                                    &cont_exec,
                                                    &cname_exec,
                                                    window,
                                                    cx,
                                                );
                                            })),
                                    )
                                    .child(
                                        IconButton::new("svc-c-refresh-logs", IconName::ArrowCircle)
                                            .icon_size(IconSize::Small)
                                            .tooltip(Tooltip::text("Reload Logs & Inspect"))
                                            .on_click(cx.listener(move |this, _, _, cx| {
                                                this.load_detail_for_selection(
                                                    SelectedServiceItem::Container {
                                                        conn_id: cid_refresh.clone(),
                                                        container_id: cont_refresh.clone(),
                                                    },
                                                    cx,
                                                );
                                            })),
                                    )
                                    .child(
                                        IconButton::new("svc-c-rm", IconName::Trash)
                                            .icon_size(IconSize::Small)
                                            .tooltip(Tooltip::text("Remove Container"))
                                            .on_click(cx.listener(move |this, _, _, cx| {
                                                this.run_docker_action(
                                                    cid_rm.clone(),
                                                    vec!["rm".into(), "-f".into(), cont_rm.clone()],
                                                    format!("Removed '{cname_rm}'"),
                                                    "Remove Container",
                                                    cx,
                                                );
                                            })),
                                    ),
                            )
                            .child(
                                h_flex()
                                    .gap_1()
                                    .items_center()
                                    .child(tab_btn("tab-log", "Log", ContainerDetailTab::Log, cx))
                                    .child(tab_btn("tab-props", "Properties", ContainerDetailTab::Properties, cx))
                                    .child(tab_btn("tab-env", "Environment", ContainerDetailTab::Environment, cx))
                                    .child(tab_btn("tab-inspect", "Inspect", ContainerDetailTab::Inspect, cx)),
                            ),
                    )
                    .child(body)
                    .into_any_element()
            }
            SelectedServiceItem::ComposeProject { conn_id, project } => {
                let cid_up = conn_id.clone();
                let cid_down = conn_id.clone();
                let cid_restart = conn_id.clone();
                let proj_up = project.clone();
                let proj_down = project.clone();
                let proj_restart = project.clone();
                let local_file = self
                    .local_compose_files
                    .iter()
                    .find(|f| f.project_name == project)
                    .map(|f| f.file_path.clone());

                v_flex()
                    .flex_1()
                    .min_w_0()
                    .h_full()
                    .child(
                        h_flex()
                            .w_full()
                            .h(px(28.))
                            .px_2()
                            .gap_1p5()
                            .items_center()
                            .border_b_1()
                            .border_color(colors.border_variant)
                            .child(
                                Button::new("svc-compose-up", "Up -d")
                                    .start_icon(
                                        Icon::new(IconName::PlayFilled)
                                            .size(IconSize::XSmall)
                                            .color(Color::Created),
                                    )
                                    .size(ButtonSize::Compact)
                                    .style(ButtonStyle::Subtle)
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        this.run_compose_action(
                                            cid_up.clone(),
                                            proj_up.clone(),
                                            vec!["up".into(), "-d".into()],
                                            format!("Started compose stack '{proj_up}'"),
                                            "Compose Up",
                                            cx,
                                        );
                                    })),
                            )
                            .child(
                                Button::new("svc-compose-down", "Down")
                                    .start_icon(
                                        Icon::new(IconName::Stop)
                                            .size(IconSize::XSmall)
                                            .color(Color::Error),
                                    )
                                    .size(ButtonSize::Compact)
                                    .style(ButtonStyle::Subtle)
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        this.run_compose_action(
                                            cid_down.clone(),
                                            proj_down.clone(),
                                            vec!["down".into()],
                                            format!("Stopped compose stack '{proj_down}'"),
                                            "Compose Down",
                                            cx,
                                        );
                                    })),
                            )
                            .child(
                                Button::new("svc-compose-restart", "Restart")
                                    .start_icon(Icon::new(IconName::RotateCw).size(IconSize::XSmall))
                                    .size(ButtonSize::Compact)
                                    .style(ButtonStyle::Subtle)
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        this.run_compose_action(
                                            cid_restart.clone(),
                                            proj_restart.clone(),
                                            vec!["restart".into()],
                                            format!("Restarted compose stack '{proj_restart}'"),
                                            "Compose Restart",
                                            cx,
                                        );
                                    })),
                            )
                            .when_some(local_file, |this, file| {
                                this.child(
                                    Button::new("svc-compose-open", "Open Compose File")
                                        .size(ButtonSize::Compact)
                                        .style(ButtonStyle::Outlined)
                                        .on_click(cx.listener(move |this, _, window, cx| {
                                            let ws = this.workspace.clone();
                                            let path = file.clone();
                                            let wh = window.window_handle();
                                            cx.defer(move |cx| {
                                                wh.update(cx, |_, window, cx| {
                                                    ws.update(cx, |ws, cx| {
                                                        ws.open_abs_path(
                                                            path,
                                                            OpenOptions::default(),
                                                            window,
                                                            cx,
                                                        )
                                                        .detach();
                                                    })
                                                    .ok();
                                                })
                                                .ok();
                                            });
                                        })),
                                )
                            }),
                    )
                    .child(
                        div()
                            .id("svc-compose-logs")
                            .flex_1()
                            .min_h_0()
                            .overflow_y_scroll()
                            .p_2()
                            .bg(colors.editor_background)
                            .child(
                                Label::new(if self.detail_loading {
                                    "Loading compose logs…".to_string()
                                } else {
                                    self.detail_logs.clone()
                                })
                                .size(LabelSize::XSmall),
                            ),
                    )
                    .into_any_element()
            }
            SelectedServiceItem::Image { conn_id, image_id } => {
                let image = self
                    .docker_states
                    .get(&conn_id)
                    .and_then(|s| s.images.iter().find(|i| i.id == image_id))
                    .cloned();
                let name = image
                    .as_ref()
                    .map(DockerImage::display_name)
                    .unwrap_or_else(|| image_id.clone());
                let cid_pull = conn_id.clone();
                let cid_rm = conn_id.clone();
                let name_pull = name.clone();
                let img_rm = image_id.clone();
                let name_rm = name.clone();

                v_flex()
                    .flex_1()
                    .min_w_0()
                    .h_full()
                    .child(
                        h_flex()
                            .w_full()
                            .h(px(28.))
                            .px_2()
                            .gap_1p5()
                            .items_center()
                            .border_b_1()
                            .border_color(colors.border_variant)
                            .child(Label::new(name).size(LabelSize::Small).weight(FontWeight::MEDIUM))
                            .child(
                                Button::new("svc-img-pull", "Pull")
                                    .size(ButtonSize::Compact)
                                    .style(ButtonStyle::Outlined)
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        this.run_docker_action(
                                            cid_pull.clone(),
                                            vec!["pull".into(), name_pull.clone()],
                                            format!("Pulled image '{name_pull}'"),
                                            "Pull Image",
                                            cx,
                                        );
                                    })),
                            )
                            .child(
                                Button::new("svc-img-rm", "Remove")
                                    .size(ButtonSize::Compact)
                                    .style(ButtonStyle::Tinted(TintColor::Error))
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        this.run_docker_action(
                                            cid_rm.clone(),
                                            vec!["rmi".into(), "-f".into(), img_rm.clone()],
                                            format!("Removed image '{name_rm}'"),
                                            "Remove Image",
                                            cx,
                                        );
                                    })),
                            ),
                    )
                    .child(
                        div()
                            .id("svc-img-inspect")
                            .flex_1()
                            .min_h_0()
                            .overflow_y_scroll()
                            .p_2()
                            .bg(colors.editor_background)
                            .child(Label::new(self.detail_inspect.clone()).size(LabelSize::XSmall)),
                    )
                    .into_any_element()
            }
            SelectedServiceItem::Network {
                conn_id,
                network_id,
            } => {
                let cid_rm = conn_id.clone();
                let nid_rm = network_id.clone();
                v_flex()
                    .flex_1()
                    .min_w_0()
                    .h_full()
                    .child(
                        h_flex()
                            .w_full()
                            .h(px(28.))
                            .px_2()
                            .gap_2()
                            .items_center()
                            .border_b_1()
                            .border_color(colors.border_variant)
                            .child(Label::new(format!("Network {network_id}")).size(LabelSize::Small))
                            .child(
                                Button::new("svc-net-rm", "Remove")
                                    .size(ButtonSize::Compact)
                                    .style(ButtonStyle::Tinted(TintColor::Error))
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        this.run_docker_action(
                                            cid_rm.clone(),
                                            vec!["network".into(), "rm".into(), nid_rm.clone()],
                                            "Removed network".to_string(),
                                            "Remove Network",
                                            cx,
                                        );
                                    })),
                            ),
                    )
                    .child(
                        div()
                            .id("svc-net-inspect")
                            .flex_1()
                            .min_h_0()
                            .overflow_y_scroll()
                            .p_2()
                            .bg(colors.editor_background)
                            .child(Label::new(self.detail_inspect.clone()).size(LabelSize::XSmall)),
                    )
                    .into_any_element()
            }
            SelectedServiceItem::Volume {
                conn_id,
                volume_name,
            } => {
                let cid_rm = conn_id.clone();
                let vname_rm = volume_name.clone();
                v_flex()
                    .flex_1()
                    .min_w_0()
                    .h_full()
                    .child(
                        h_flex()
                            .w_full()
                            .h(px(28.))
                            .px_2()
                            .gap_2()
                            .items_center()
                            .border_b_1()
                            .border_color(colors.border_variant)
                            .child(Label::new(format!("Volume {volume_name}")).size(LabelSize::Small))
                            .child(
                                Button::new("svc-vol-rm", "Remove")
                                    .size(ButtonSize::Compact)
                                    .style(ButtonStyle::Tinted(TintColor::Error))
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        this.run_docker_action(
                                            cid_rm.clone(),
                                            vec!["volume".into(), "rm".into(), vname_rm.clone()],
                                            format!("Removed volume '{vname_rm}'"),
                                            "Remove Volume",
                                            cx,
                                        );
                                    })),
                            ),
                    )
                    .child(
                        div()
                            .id("svc-vol-inspect")
                            .flex_1()
                            .min_h_0()
                            .overflow_y_scroll()
                            .p_2()
                            .bg(colors.editor_background)
                            .child(Label::new(self.detail_inspect.clone()).size(LabelSize::XSmall)),
                    )
                    .into_any_element()
            }
            SelectedServiceItem::Registry { registry_id } => {
                let Some(reg) = self
                    .config
                    .docker_registries
                    .iter()
                    .find(|r| r.id == registry_id)
                    .cloned()
                else {
                    return div().flex_1().into_any_element();
                };
                let addr_login = reg.address.clone();
                let user_login = reg.username.clone();
                let id_rm = reg.id.clone();

                v_flex()
                    .flex_1()
                    .p_3()
                    .gap_2()
                    .child(Label::new(reg.name).size(LabelSize::Small).weight(FontWeight::SEMIBOLD))
                    .child(Label::new(format!("Address: {}", reg.address)).size(LabelSize::Small).color(Color::Muted))
                    .when(!reg.username.is_empty(), |this| {
                        this.child(Label::new(format!("Username: {}", reg.username)).size(LabelSize::Small).color(Color::Muted))
                    })
                    .child(
                        h_flex()
                            .gap_2()
                            .child(
                                Button::new("svc-reg-login", "Docker Login (Terminal)")
                                    .size(ButtonSize::Compact)
                                    .style(ButtonStyle::Tinted(TintColor::Accent))
                                    .on_click(cx.listener(move |this, _, window, cx| {
                                        let mut args = vec!["login".to_string(), addr_login.clone()];
                                        if !user_login.is_empty() {
                                            args.push("-u".to_string());
                                            args.push(user_login.clone());
                                        }
                                        this.spawn_terminal_command(
                                            format!("Docker Login: {addr_login}"),
                                            find_docker_binary(),
                                            args,
                                            None,
                                            window,
                                            cx,
                                        );
                                    })),
                            )
                            .child(
                                Button::new("svc-reg-rm", "Remove")
                                    .size(ButtonSize::Compact)
                                    .style(ButtonStyle::Outlined)
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        this.remove_docker_registry(&id_rm, cx);
                                    })),
                            ),
                    )
                    .into_any_element()
            }
            SelectedServiceItem::RunConfig { config_id } => {
                let Some(cfg) = self
                    .config
                    .run_configurations
                    .iter()
                    .find(|c| c.id == config_id)
                    .cloned()
                else {
                    return div().flex_1().into_any_element();
                };
                let output = self
                    .run_outputs
                    .get(&cfg.id)
                    .cloned()
                    .unwrap_or_else(|| format!("$ {}\nClick Run or Open in Terminal to execute.", cfg.command));
                let cfg_run = cfg.clone();
                let cfg_term = cfg.clone();
                let id_clear = cfg.id.clone();
                let id_rm = cfg.id.clone();

                v_flex()
                    .flex_1()
                    .min_w_0()
                    .h_full()
                    .child(
                        h_flex()
                            .w_full()
                            .h(px(28.))
                            .px_2()
                            .gap_1p5()
                            .items_center()
                            .border_b_1()
                            .border_color(colors.border_variant)
                            .child(
                                IconButton::new("svc-run-exec", IconName::PlayFilled)
                                    .icon_size(IconSize::Small)
                                    .icon_color(Color::Created)
                                    .tooltip(Tooltip::text("Run Command"))
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        this.run_service_config(cfg_run.clone(), cx);
                                    })),
                            )
                            .child(
                                IconButton::new("svc-run-term", IconName::Terminal)
                                    .icon_size(IconSize::Small)
                                    .tooltip(Tooltip::text("Run in Interactive Terminal"))
                                    .on_click(cx.listener(move |this, _, window, cx| {
                                        let cwd = if cfg_term.working_dir.trim().is_empty() {
                                            None
                                        } else {
                                            Some(PathBuf::from(&cfg_term.working_dir))
                                        };
                                        this.spawn_terminal_command(
                                            cfg_term.name.clone(),
                                            "/bin/sh".to_string(),
                                            vec!["-lc".to_string(), cfg_term.command.clone()],
                                            cwd,
                                            window,
                                            cx,
                                        );
                                    })),
                            )
                            .child(
                                Button::new("svc-run-clear", "Clear")
                                    .size(ButtonSize::Compact)
                                    .style(ButtonStyle::Subtle)
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        this.run_outputs.remove(&id_clear);
                                        cx.notify();
                                    })),
                            )
                            .child(
                                IconButton::new("svc-run-rm", IconName::Trash)
                                    .icon_size(IconSize::Small)
                                    .tooltip(Tooltip::text("Remove Run Configuration"))
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        this.remove_run_configuration(&id_rm, cx);
                                    })),
                            ),
                    )
                    .child(
                        div()
                            .id("svc-run-output")
                            .flex_1()
                            .min_h_0()
                            .overflow_y_scroll()
                            .p_2()
                            .bg(colors.editor_background)
                            .child(Label::new(output).size(LabelSize::XSmall)),
                    )
                    .into_any_element()
            }
        }
    }
}

impl Render for ServicesPanel {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        self.ensure_initialized(cx);
        let colors = cx.theme().colors().clone();
        let rows = self.build_tree_rows();
        let status_banner = self.status_banner.clone();

        v_flex()
            .key_context("ServicesPanel")
            .track_focus(&self.focus_handle)
            .on_action(cx.listener(|this, _: &RefreshServices, _, cx| {
                this.refresh_all_connections(cx);
            }))
            .on_action(cx.listener(|this, _: &AddDockerConnection, window, cx| {
                this.open_add_docker_connection(window, cx);
            }))
            .on_action(cx.listener(|this, _: &AddDockerRegistry, window, cx| {
                this.open_add_docker_registry(window, cx);
            }))
            .on_action(cx.listener(|this, _: &ImportDockerContexts, _, cx| {
                this.import_connections_from_contexts(cx);
            }))
            .on_action(cx.listener(|this, _: &AddRunConfiguration, window, cx| {
                this.open_add_run_configuration(window, cx);
            }))
            .on_key_down(cx.listener(|this, ev: &KeyDownEvent, _, cx| {
                if ev.keystroke.key == "c" && ev.keystroke.modifiers.platform {
                    if !this.detail_logs.is_empty() {
                        cx.write_to_clipboard(ClipboardItem::new_string(this.detail_logs.clone()));
                    }
                }
            }))
            .size_full()
            .min_h_0()
            .bg(colors.panel_background)
            // Panel Header ("Services")
            .child(
                h_flex()
                    .w_full()
                    .h(px(28.))
                    .px_2()
                    .justify_between()
                    .items_center()
                    .bg(colors.tab_bar_background)
                    .border_b_1()
                    .border_color(colors.border)
                    .child(
                        h_flex()
                            .gap_2()
                            .items_center()
                            .child(
                                Label::new("Services")
                                    .size(LabelSize::Small)
                                    .weight(FontWeight::SEMIBOLD),
                            )
                            .when_some(status_banner, |this, (msg, is_err)| {
                                this.child(
                                    Label::new(msg)
                                        .size(LabelSize::XSmall)
                                        .color(if is_err { Color::Error } else { Color::Muted })
                                        .truncate(),
                                )
                            }),
                    )
                    .child(
                        IconButton::new("services-header-refresh", IconName::RotateCw)
                            .icon_size(IconSize::XSmall)
                            .tooltip(Tooltip::text("Refresh All Services"))
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.refresh_all_connections(cx);
                            })),
                    ),
            )
            // Split Body: Left Tree + Right Details
            .child(
                h_flex()
                    .flex_1()
                    .min_h_0()
                    .w_full()
                    // Left Services Tree Pane
                    .child(
                        v_flex()
                            .w(px(260.))
                            .flex_none()
                            .h_full()
                            .min_h_0()
                            .border_r_1()
                            .border_color(colors.border)
                            // Left Toolbar (+, Refresh, Expand All, Collapse All)
                            .child(
                                h_flex()
                                    .w_full()
                                    .h(px(28.))
                                    .px_1p5()
                                    .gap_1()
                                    .items_center()
                                    .border_b_1()
                                    .border_color(colors.border_variant)
                                    .child(
                                        div()
                                            .id("services-add-btn")
                                            .px_1()
                                            .py_0p5()
                                            .rounded_sm()
                                            .cursor_pointer()
                                            .hover(|s| s.bg(colors.element_hover))
                                            .tooltip(Tooltip::text(
                                                "Add Service (Docker Connection, Registry, Run Configuration)",
                                            ))
                                            .on_mouse_down(
                                                MouseButton::Left,
                                                cx.listener(|this, ev: &MouseDownEvent, window, cx| {
                                                    cx.stop_propagation();
                                                    this.deploy_add_service_menu(
                                                        ev.position,
                                                        window,
                                                        cx,
                                                    );
                                                }),
                                            )
                                            .child(
                                                h_flex()
                                                    .gap_0p5()
                                                    .items_center()
                                                    .child(Icon::new(IconName::Plus).size(IconSize::Small))
                                                    .child(
                                                        Icon::new(IconName::ChevronDown)
                                                            .size(IconSize::XSmall)
                                                            .color(Color::Muted),
                                                    ),
                                            ),
                                    )
                                    .child(
                                        IconButton::new("services-tree-refresh", IconName::RotateCw)
                                            .icon_size(IconSize::XSmall)
                                            .tooltip(Tooltip::text("Refresh Services"))
                                            .on_click(cx.listener(|this, _, _, cx| {
                                                this.refresh_all_connections(cx);
                                            })),
                                    )
                                    .child(
                                        IconButton::new("services-tree-expand", IconName::ExpandVertical)
                                            .icon_size(IconSize::XSmall)
                                            .tooltip(Tooltip::text("Expand All"))
                                            .on_click(cx.listener(|this, _, _, cx| {
                                                this.expanded_keys.insert("registries".into());
                                                this.expanded_keys.insert("run_configs".into());
                                                for c in &this.config.docker_connections {
                                                    this.expanded_keys.insert(format!("conn:{}", c.id));
                                                    for g in ["compose", "containers", "images", "networks", "volumes"] {
                                                        this.expanded_keys.insert(format!("grp:{}:{g}", c.id));
                                                    }
                                                }
                                                cx.notify();
                                            })),
                                    )
                                    .child(
                                        IconButton::new("services-tree-collapse", IconName::ListCollapse)
                                            .icon_size(IconSize::XSmall)
                                            .tooltip(Tooltip::text("Collapse All"))
                                            .on_click(cx.listener(|this, _, _, cx| {
                                                this.expanded_keys.clear();
                                                cx.notify();
                                            })),
                                    ),
                            )
                            // Tree Rows
                            .child(
                                v_flex()
                                    .id("services-tree-scroll")
                                    .flex_1()
                                    .min_h_0()
                                    .overflow_y_scroll()
                                    .track_scroll(&self.tree_scroll)
                                    .py_1()
                                    .children(
                                        rows.into_iter()
                                            .enumerate()
                                            .map(|(ix, row)| self.render_tree_row(ix, row, cx)),
                                    ),
                            ),
                    )
                    // Right Detail Pane
                    .child(self.render_detail_pane(cx)),
            )
            // Floating Context Menu Overlay
            .children(self.context_menu.as_ref().map(|(menu, position, _)| {
                deferred(
                    anchored()
                        .position(*position)
                        .snap_to_window_with_margin(px(8.))
                        .child(menu.clone()),
                )
                .with_priority(3)
            }))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_docker_contexts_and_containers_ndjson() {
        let ctx_raw = r#"{"Name":"default","DockerEndpoint":"unix:///var/run/docker.sock","Current":false}
{"Name":"colima","DockerEndpoint":"unix:///Users/admin/.colima/default/docker.sock","Current":true}"#;
        let ctxs = parse_docker_contexts_ndjson(ctx_raw);
        assert_eq!(ctxs.len(), 2);
        assert_eq!(ctxs[1].name, "colima");
        assert!(ctxs[1].current);

        let ps_raw = r#"{"ID":"abc123","Names":"app-php-1","Image":"php:8.3-fpm","State":"running","Status":"Up 2 hours","Ports":"9000/tcp","RunningFor":"2 hours ago","Labels":"com.docker.compose.project=newsystems,com.docker.compose.service=php"}"#;
        let containers = parse_containers_ndjson(ps_raw);
        assert_eq!(containers.len(), 1);
        assert!(containers[0].is_running());
        assert_eq!(containers[0].compose_project.as_deref(), Some("newsystems"));
        assert_eq!(containers[0].compose_service.as_deref(), Some("php"));
    }

    #[test]
    fn extracts_env_from_inspect_json() {
        let raw = r#"[{"Config":{"Env":["APP_ENV=local","DB_HOST=mysql"]}}]"#;
        assert_eq!(
            extract_env_from_inspect_json(raw),
            vec!["APP_ENV=local".to_string(), "DB_HOST=mysql".to_string()]
        );
    }
}
