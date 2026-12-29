use std::path::PathBuf;
use std::process::Command;

use editor::Editor;
use gpui::{
    App, AppContext as _, Context, DismissEvent, Entity, EventEmitter, FocusHandle, Focusable,
    IntoElement, Render, SharedString, WeakEntity, Window,
};
use ui::{
    Button, ButtonSize, ButtonStyle, Checkbox, Color, Headline, HeadlineSize, Icon, IconName,
    IconSize, Label, LabelSize, TintColor, ToggleState, h_flex, prelude::*, v_flex,
};
use workspace::{ModalView, Workspace};

use crate::{DatabaseColumn, PhpPanel, databases_config_path, resolve_helper_tool};

pub(crate) fn sql_quote_ident(driver: &str, name: &str) -> String {
    let trimmed = name.trim();
    let is_mysql =
        driver.eq_ignore_ascii_case("mysql") || driver.eq_ignore_ascii_case("mariadb");
    let quote_one = |seg: &str| {
        if is_mysql {
            format!("`{}`", seg.replace('`', "``"))
        } else {
            format!("\"{}\"", seg.replace('"', "\"\""))
        }
    };
    if trimmed.contains('.') {
        trimmed
            .split('.')
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(quote_one)
            .collect::<Vec<_>>()
            .join(".")
    } else {
        quote_one(trimmed)
    }
}

pub(crate) fn sql_quote_column_list(driver: &str, raw: &str) -> String {
    raw.split(',')
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(|s| sql_quote_ident(driver, s))
        .collect::<Vec<_>>()
        .join(", ")
}

pub(crate) fn build_rename_table_sql(driver: &str, old_table: &str, new_table: &str) -> String {
    let old_q = sql_quote_ident(driver, old_table);
    let new_q = sql_quote_ident(driver, new_table);
    if driver.eq_ignore_ascii_case("mysql") || driver.eq_ignore_ascii_case("mariadb") {
        format!("RENAME TABLE {old_q} TO {new_q};")
    } else {
        format!("ALTER TABLE {old_q} RENAME TO {new_q};")
    }
}

pub(crate) fn build_drop_table_sql(driver: &str, table: &str) -> String {
    format!("DROP TABLE {};", sql_quote_ident(driver, table))
}

pub(crate) fn build_truncate_table_sql(driver: &str, table: &str) -> String {
    let q = sql_quote_ident(driver, table);
    if driver.eq_ignore_ascii_case("sqlite") {
        format!("DELETE FROM {q};")
    } else {
        format!("TRUNCATE TABLE {q};")
    }
}

pub(crate) fn build_drop_schema_sql(driver: &str, schema: &str) -> String {
    format!("DROP SCHEMA {};", sql_quote_ident(driver, schema))
}

pub(crate) fn parse_simple_csv_line(line: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut cur = String::new();
    let mut in_quotes = false;
    let mut chars = line.chars().peekable();
    while let Some(c) = chars.next() {
        if in_quotes {
            if c == '"' {
                if chars.peek() == Some(&'"') {
                    cur.push('"');
                    chars.next();
                } else {
                    in_quotes = false;
                }
            } else {
                cur.push(c);
            }
        } else if c == '"' {
            in_quotes = true;
        } else if c == ',' {
            out.push(cur.trim().to_string());
            cur.clear();
        } else {
            cur.push(c);
        }
    }
    out.push(cur.trim().to_string());
    out
}

#[derive(Clone, Debug)]
pub enum DbModalKind {
    NewColumn {
        connection: String,
        driver: String,
        table: String,
    },
    NewIndex {
        connection: String,
        driver: String,
        table: String,
        columns: Vec<DatabaseColumn>,
    },
    NewPrimaryKey {
        connection: String,
        driver: String,
        table: String,
        columns: Vec<DatabaseColumn>,
    },
    NewForeignKey {
        connection: String,
        driver: String,
        table: String,
        columns: Vec<DatabaseColumn>,
    },
    RenameTable {
        connection: String,
        driver: String,
        table: String,
    },
    NewTable {
        connection: String,
        driver: String,
        schema: String,
    },
    NewView {
        connection: String,
        driver: String,
        schema: String,
    },
    NewSchema {
        connection: String,
        driver: String,
    },
    ModifyTable {
        connection: String,
        driver: String,
        table: String,
        columns: Vec<DatabaseColumn>,
    },
}

impl DbModalKind {
    fn connection_name(&self) -> &str {
        match self {
            Self::NewColumn { connection, .. }
            | Self::NewIndex { connection, .. }
            | Self::NewPrimaryKey { connection, .. }
            | Self::NewForeignKey { connection, .. }
            | Self::RenameTable { connection, .. }
            | Self::NewTable { connection, .. }
            | Self::NewView { connection, .. }
            | Self::NewSchema { connection, .. }
            | Self::ModifyTable { connection, .. } => connection,
        }
    }

    fn driver(&self) -> &str {
        match self {
            Self::NewColumn { driver, .. }
            | Self::NewIndex { driver, .. }
            | Self::NewPrimaryKey { driver, .. }
            | Self::NewForeignKey { driver, .. }
            | Self::RenameTable { driver, .. }
            | Self::NewTable { driver, .. }
            | Self::NewView { driver, .. }
            | Self::NewSchema { driver, .. }
            | Self::ModifyTable { driver, .. } => driver,
        }
    }
}

pub struct DbActionModal {
    panel: WeakEntity<PhpPanel>,
    root: PathBuf,
    kind: DbModalKind,
    field1: Entity<Editor>,
    field2: Entity<Editor>,
    field3: Entity<Editor>,
    field4: Entity<Editor>,
    sql_editor: Entity<Editor>,
    toggle_flag: bool,
    focus_handle: FocusHandle,
    busy: bool,
    error: Option<SharedString>,
}

impl EventEmitter<DismissEvent> for DbActionModal {}
impl ModalView for DbActionModal {}

impl Focusable for DbActionModal {
    fn focus_handle(&self, _cx: &App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

impl DbActionModal {
    pub fn open(
        workspace: WeakEntity<Workspace>,
        panel: WeakEntity<PhpPanel>,
        root: PathBuf,
        kind: DbModalKind,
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
                                DbActionModal::new(panel, root, kind, window, cx)
                            });
                        })
                        .ok();
                })
                .ok();
        });
    }

    fn new(
        panel: WeakEntity<PhpPanel>,
        root: PathBuf,
        kind: DbModalKind,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let focus_handle = cx.focus_handle();
        let make_single =
            |init: String, ph: &'static str, window: &mut Window, cx: &mut Context<Self>| {
                cx.new(|cx| {
                    let mut ed = Editor::single_line(window, cx);
                    if !init.is_empty() {
                        ed.set_text(init, window, cx);
                    }
                    ed.set_placeholder_text(ph, window, cx);
                    ed
                })
            };

        let make_multi =
            |init: String, ph: &'static str, window: &mut Window, cx: &mut Context<Self>| {
                cx.new(|cx| {
                    let mut ed = Editor::multi_line(window, cx);
                    if !init.is_empty() {
                        ed.set_text(init, window, cx);
                    }
                    ed.set_placeholder_text(ph, window, cx);
                    ed
                })
            };

        let first_col = |cols: &[DatabaseColumn]| {
            cols.first()
                .map(|c| c.name.clone())
                .unwrap_or_else(|| "id".to_string())
        };

        let (f1, f2, f3, f4, sql_init, toggle_default) = match &kind {
            DbModalKind::NewColumn { .. } => (
                make_single(String::new(), "column_name", window, cx),
                make_single("VARCHAR(255)".to_string(), "VARCHAR(255) / INT / TEXT", window, cx),
                make_single(String::new(), "Default value (optional, e.g. 0 or 'active')", window, cx),
                make_single(String::new(), "", window, cx),
                String::new(),
                true, // nullable by default
            ),
            DbModalKind::NewIndex { table, columns, .. } => {
                let col = first_col(columns);
                (
                    make_single(format!("idx_{table}_{col}"), "idx_table_column", window, cx),
                    make_single(col, "col1, col2", window, cx),
                    make_single(String::new(), "", window, cx),
                    make_single(String::new(), "", window, cx),
                    String::new(),
                    false, // unique = false
                )
            }
            DbModalKind::NewPrimaryKey { columns, .. } => (
                make_single(first_col(columns), "id (or col1, col2)", window, cx),
                make_single(String::new(), "", window, cx),
                make_single(String::new(), "", window, cx),
                make_single(String::new(), "", window, cx),
                String::new(),
                false,
            ),
            DbModalKind::NewForeignKey { table, columns, .. } => {
                let col = first_col(columns);
                (
                    make_single(format!("fk_{table}_{col}"), "fk_constraint_name", window, cx),
                    make_single(col, "local_column", window, cx),
                    make_single(String::new(), "referenced_table", window, cx),
                    make_single("id".to_string(), "referenced_column (e.g. id)", window, cx),
                    String::new(),
                    true, // ON DELETE CASCADE toggle
                )
            }
            DbModalKind::RenameTable { table, .. } => (
                make_single(table.clone(), "new_table_name", window, cx),
                make_single(String::new(), "", window, cx),
                make_single(String::new(), "", window, cx),
                make_single(String::new(), "", window, cx),
                String::new(),
                false,
            ),
            DbModalKind::NewTable { driver, .. } => {
                let tmpl = if driver.eq_ignore_ascii_case("postgres") {
                    "id BIGSERIAL PRIMARY KEY,\n  name VARCHAR(255) NOT NULL,\n  created_at TIMESTAMP DEFAULT CURRENT_TIMESTAMP".to_string()
                } else if driver.eq_ignore_ascii_case("sqlite") {
                    "id INTEGER PRIMARY KEY AUTOINCREMENT,\n  name TEXT NOT NULL,\n  created_at DATETIME DEFAULT CURRENT_TIMESTAMP".to_string()
                } else {
                    "`id` BIGINT UNSIGNED NOT NULL AUTO_INCREMENT PRIMARY KEY,\n  `name` VARCHAR(255) NOT NULL,\n  `created_at` TIMESTAMP NULL DEFAULT CURRENT_TIMESTAMP".to_string()
                };
                (
                    make_single("new_table".to_string(), "table_name", window, cx),
                    make_single(String::new(), "", window, cx),
                    make_single(String::new(), "", window, cx),
                    make_single(String::new(), "", window, cx),
                    tmpl,
                    false,
                )
            }
            DbModalKind::NewView { .. } => (
                make_single("v_new_view".to_string(), "view_name", window, cx),
                make_single(String::new(), "", window, cx),
                make_single(String::new(), "", window, cx),
                make_single(String::new(), "", window, cx),
                "SELECT 1 AS id".to_string(),
                false,
            ),
            DbModalKind::NewSchema { .. } => (
                make_single(String::new(), "schema_name", window, cx),
                make_single(String::new(), "", window, cx),
                make_single(String::new(), "", window, cx),
                make_single(String::new(), "", window, cx),
                String::new(),
                false,
            ),
            DbModalKind::ModifyTable { driver, table, .. } => {
                let q = sql_quote_ident(driver, table);
                let col_q = sql_quote_ident(driver, "new_column");
                let tmpl = format!("ALTER TABLE {q} ADD COLUMN {col_q} VARCHAR(255) NULL;");
                (
                    make_single(String::new(), "", window, cx),
                    make_single(String::new(), "", window, cx),
                    make_single(String::new(), "", window, cx),
                    make_single(String::new(), "", window, cx),
                    tmpl,
                    false,
                )
            }
        };

        let sql_editor = make_multi(sql_init, "SQL statement…", window, cx);
        let focus_target = if matches!(kind, DbModalKind::ModifyTable { .. }) {
            sql_editor.read(cx).focus_handle(cx)
        } else {
            f1.read(cx).focus_handle(cx)
        };
        window.focus(&focus_target, cx);

        Self {
            panel,
            root,
            kind,
            field1: f1,
            field2: f2,
            field3: f3,
            field4: f4,
            sql_editor,
            toggle_flag: toggle_default,
            focus_handle,
            busy: false,
            error: None,
        }
    }

    fn compute_sql(&self, cx: &App) -> Result<String, String> {
        let driver = self.kind.driver();
        let v1 = self.field1.read(cx).text(cx).trim().to_string();
        let v2 = self.field2.read(cx).text(cx).trim().to_string();
        let v3 = self.field3.read(cx).text(cx).trim().to_string();
        let v4 = self.field4.read(cx).text(cx).trim().to_string();
        let body = self.sql_editor.read(cx).text(cx).trim().to_string();

        match &self.kind {
            DbModalKind::NewColumn { table, .. } => {
                if v1.is_empty() {
                    return Err("Column name is required.".to_string());
                }
                let col_type = if v2.is_empty() { "VARCHAR(255)" } else { &v2 };
                let null_sql = if self.toggle_flag { "NULL" } else { "NOT NULL" };
                let default_sql = if v3.is_empty() {
                    String::new()
                } else {
                    format!(" DEFAULT {v3}")
                };
                Ok(format!(
                    "ALTER TABLE {} ADD COLUMN {} {} {}{};",
                    sql_quote_ident(driver, table),
                    sql_quote_ident(driver, &v1),
                    col_type,
                    null_sql,
                    default_sql
                ))
            }
            DbModalKind::NewIndex { table, .. } => {
                if v1.is_empty() || v2.is_empty() {
                    return Err("Index name and column(s) are required.".to_string());
                }
                let unique = if self.toggle_flag { "UNIQUE " } else { "" };
                Ok(format!(
                    "CREATE {unique}INDEX {} ON {} ({});",
                    sql_quote_ident(driver, &v1),
                    sql_quote_ident(driver, table),
                    sql_quote_column_list(driver, &v2)
                ))
            }
            DbModalKind::NewPrimaryKey { table, .. } => {
                if v1.is_empty() {
                    return Err("Column name(s) for Primary Key are required.".to_string());
                }
                Ok(format!(
                    "ALTER TABLE {} ADD PRIMARY KEY ({});",
                    sql_quote_ident(driver, table),
                    sql_quote_column_list(driver, &v1)
                ))
            }
            DbModalKind::NewForeignKey { table, .. } => {
                if v1.is_empty() || v2.is_empty() || v3.is_empty() || v4.is_empty() {
                    return Err("All Foreign Key fields are required.".to_string());
                }
                let cascade = if self.toggle_flag {
                    " ON DELETE CASCADE"
                } else {
                    ""
                };
                Ok(format!(
                    "ALTER TABLE {} ADD CONSTRAINT {} FOREIGN KEY ({}) REFERENCES {} ({}){cascade};",
                    sql_quote_ident(driver, table),
                    sql_quote_ident(driver, &v1),
                    sql_quote_ident(driver, &v2),
                    sql_quote_ident(driver, &v3),
                    sql_quote_ident(driver, &v4)
                ))
            }
            DbModalKind::RenameTable { table, .. } => {
                if v1.is_empty() {
                    return Err("New table name is required.".to_string());
                }
                if v1 == *table {
                    return Err("New table name must differ from current name.".to_string());
                }
                Ok(build_rename_table_sql(driver, table, &v1))
            }
            DbModalKind::NewTable { .. } => {
                if v1.is_empty() {
                    return Err("Table name is required.".to_string());
                }
                if body.is_empty() {
                    return Err("Column definitions cannot be empty.".to_string());
                }
                Ok(format!(
                    "CREATE TABLE {} (\n{}\n);",
                    sql_quote_ident(driver, &v1),
                    body
                ))
            }
            DbModalKind::NewView { .. } => {
                if v1.is_empty() || body.is_empty() {
                    return Err("View name and SELECT query are required.".to_string());
                }
                Ok(format!(
                    "CREATE VIEW {} AS\n{};",
                    sql_quote_ident(driver, &v1),
                    body.trim_end_matches(';')
                ))
            }
            DbModalKind::NewSchema { .. } => {
                if v1.is_empty() {
                    return Err("Schema / database name is required.".to_string());
                }
                Ok(format!("CREATE SCHEMA {};", sql_quote_ident(driver, &v1)))
            }
            DbModalKind::ModifyTable { .. } => {
                if body.is_empty() {
                    return Err("SQL statement cannot be empty.".to_string());
                }
                Ok(body)
            }
        }
    }

    fn execute(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.busy {
            return;
        }
        let sql = match self.compute_sql(cx) {
            Ok(sql) => sql,
            Err(err) => {
                self.error = Some(err.into());
                cx.notify();
                return;
            }
        };

        self.busy = true;
        self.error = None;
        cx.notify();

        let root = self.root.clone();
        let conn = self.kind.connection_name().to_string();
        let refresh_schemas = matches!(self.kind, DbModalKind::NewSchema { .. });
        let panel = self.panel.clone();
        let sql_for_run = sql.clone();

        cx.spawn_in(window, async move |this, cx| {
            let result = cx
                .background_executor()
                .spawn(async move {
                    let tool = resolve_helper_tool("php-db");
                    let config_path = databases_config_path(&root);
                    let out = Command::new(tool)
                        .current_dir(&root)
                        .arg("--config")
                        .arg(&config_path)
                        .args(["query", &conn, &sql_for_run, "--allow-write"])
                        .output()
                        .map_err(|e| format!("Failed to run php-db: {e}"))?;
                    if out.status.success() {
                        Ok((conn, root))
                    } else {
                        let stderr = String::from_utf8_lossy(&out.stderr).trim().to_string();
                        let stdout = String::from_utf8_lossy(&out.stdout).trim().to_string();
                        Err(if !stderr.is_empty() {
                            stderr
                        } else if !stdout.is_empty() {
                            stdout
                        } else {
                            "SQL statement failed".to_string()
                        })
                    }
                })
                .await;

            this.update_in(cx, |this, _window, cx| {
                this.busy = false;
                match result {
                    Ok((conn, root)) => {
                        if let Some(panel) = panel.upgrade() {
                            panel.update(cx, |panel, cx| {
                                panel.on_ddl_executed(
                                    conn,
                                    root,
                                    format!("Executed: {}", sql.lines().next().unwrap_or("SQL")),
                                    refresh_schemas,
                                    cx,
                                );
                            });
                        }
                        cx.emit(DismissEvent);
                    }
                    Err(err) => {
                        this.error = Some(err.into());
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
        if !matches!(
            self.kind,
            DbModalKind::NewTable { .. }
                | DbModalKind::NewView { .. }
                | DbModalKind::ModifyTable { .. }
        ) {
            self.execute(window, cx);
        }
    }
}

impl Render for DbActionModal {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let colors = cx.theme().colors().clone();
        let busy = self.busy;
        let preview_sql = self
            .compute_sql(cx)
            .unwrap_or_else(|_| "-- Fill in the fields above to preview SQL".to_string());

        let (title, subtitle, submit_label) = match &self.kind {
            DbModalKind::NewColumn { table, .. } => (
                "New Column".to_string(),
                format!("Add column to table '{table}'"),
                "Execute",
            ),
            DbModalKind::NewIndex { table, .. } => (
                "New Index".to_string(),
                format!("Create index on table '{table}'"),
                "Execute",
            ),
            DbModalKind::NewPrimaryKey { table, .. } => (
                "New Primary Key".to_string(),
                format!("Add primary key to table '{table}'"),
                "Execute",
            ),
            DbModalKind::NewForeignKey { table, .. } => (
                "New Foreign Key".to_string(),
                format!("Add foreign key constraint on '{table}'"),
                "Execute",
            ),
            DbModalKind::RenameTable { table, .. } => (
                "Rename Table".to_string(),
                format!("Rename table '{table}'"),
                "Rename",
            ),
            DbModalKind::NewTable { schema, .. } => (
                "Create New Table".to_string(),
                format!("Create table in '{schema}'"),
                "Create Table",
            ),
            DbModalKind::NewView { schema, .. } => (
                "Create New View".to_string(),
                format!("Create view in '{schema}'"),
                "Create View",
            ),
            DbModalKind::NewSchema { connection, .. } => (
                "Create New Schema".to_string(),
                format!("Create schema / database on '{connection}'"),
                "Create Schema",
            ),
            DbModalKind::ModifyTable { table, .. } => (
                format!("Modify Table '{table}'"),
                "Inspect columns and run ALTER TABLE statement".to_string(),
                "Execute",
            ),
        };

        let input_box = |label: &'static str, ed: Entity<Editor>| {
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
                        .child(ed),
                )
        };

        let mut form = v_flex().p_3().gap_2p5();
        match &self.kind {
            DbModalKind::NewColumn { .. } => {
                form = form
                    .child(input_box("Column name:", self.field1.clone()))
                    .child(input_box("Data type:", self.field2.clone()))
                    .child(
                        h_flex()
                            .gap_1()
                            .flex_wrap()
                            .children(
                                ["VARCHAR(255)", "INT", "BIGINT", "TEXT", "TINYINT(1)", "DATETIME"]
                                    .into_iter()
                                    .enumerate()
                                    .map(|(ix, ty)| {
                                        Button::new(("col-type-preset", ix), ty)
                                            .size(ButtonSize::Compact)
                                            .style(ButtonStyle::Outlined)
                                            .on_click(cx.listener(move |this, _, window, cx| {
                                                this.field2.update(cx, |ed, cx| {
                                                    ed.set_text(ty.to_string(), window, cx);
                                                });
                                                cx.notify();
                                            }))
                                    }),
                            ),
                    )
                    .child(input_box("Default (optional):", self.field3.clone()))
                    .child(
                        h_flex()
                            .gap_2()
                            .items_center()
                            .child(
                                Checkbox::new(
                                    "db-col-nullable",
                                    if self.toggle_flag {
                                        ToggleState::Selected
                                    } else {
                                        ToggleState::Unselected
                                    },
                                )
                                .on_click(cx.listener(|this, _, _, cx| {
                                    this.toggle_flag = !this.toggle_flag;
                                    cx.notify();
                                })),
                            )
                            .child(Label::new("Nullable (NULL)").size(LabelSize::Small)),
                    );
            }
            DbModalKind::NewIndex { .. } => {
                form = form
                    .child(input_box("Index name:", self.field1.clone()))
                    .child(input_box("Column(s) (comma-separated):", self.field2.clone()))
                    .child(
                        h_flex()
                            .gap_2()
                            .items_center()
                            .child(
                                Checkbox::new(
                                    "db-idx-unique",
                                    if self.toggle_flag {
                                        ToggleState::Selected
                                    } else {
                                        ToggleState::Unselected
                                    },
                                )
                                .on_click(cx.listener(|this, _, _, cx| {
                                    this.toggle_flag = !this.toggle_flag;
                                    cx.notify();
                                })),
                            )
                            .child(Label::new("UNIQUE index").size(LabelSize::Small)),
                    );
            }
            DbModalKind::NewPrimaryKey { .. } => {
                form = form.child(input_box(
                    "Primary key column(s) (comma-separated):",
                    self.field1.clone(),
                ));
            }
            DbModalKind::NewForeignKey { .. } => {
                form = form
                    .child(input_box("Constraint name:", self.field1.clone()))
                    .child(input_box("Local column:", self.field2.clone()))
                    .child(input_box("Referenced table:", self.field3.clone()))
                    .child(input_box("Referenced column:", self.field4.clone()))
                    .child(
                        h_flex()
                            .gap_2()
                            .items_center()
                            .child(
                                Checkbox::new(
                                    "db-fk-cascade",
                                    if self.toggle_flag {
                                        ToggleState::Selected
                                    } else {
                                        ToggleState::Unselected
                                    },
                                )
                                .on_click(cx.listener(|this, _, _, cx| {
                                    this.toggle_flag = !this.toggle_flag;
                                    cx.notify();
                                })),
                            )
                            .child(Label::new("ON DELETE CASCADE").size(LabelSize::Small)),
                    );
            }
            DbModalKind::RenameTable { .. } => {
                form = form.child(input_box("New table name:", self.field1.clone()));
            }
            DbModalKind::NewSchema { .. } => {
                form = form.child(input_box("Schema / database name:", self.field1.clone()));
            }
            DbModalKind::NewTable { .. } => {
                form = form
                    .child(input_box("Table name:", self.field1.clone()))
                    .child(
                        v_flex()
                            .gap_1()
                            .child(
                                Label::new("Columns & constraints:")
                                    .size(LabelSize::Small)
                                    .color(Color::Muted),
                            )
                            .child(
                                div()
                                    .w_full()
                                    .h(px(120.))
                                    .rounded_md()
                                    .border_1()
                                    .border_color(colors.border_focused)
                                    .bg(colors.editor_background)
                                    .p_2()
                                    .child(self.sql_editor.clone()),
                            ),
                    );
            }
            DbModalKind::NewView { .. } => {
                form = form
                    .child(input_box("View name:", self.field1.clone()))
                    .child(
                        v_flex()
                            .gap_1()
                            .child(
                                Label::new("SELECT query:")
                                    .size(LabelSize::Small)
                                    .color(Color::Muted),
                            )
                            .child(
                                div()
                                    .w_full()
                                    .h(px(110.))
                                    .rounded_md()
                                    .border_1()
                                    .border_color(colors.border_focused)
                                    .bg(colors.editor_background)
                                    .p_2()
                                    .child(self.sql_editor.clone()),
                            ),
                    );
            }
            DbModalKind::ModifyTable {
                driver,
                table,
                columns,
                ..
            } => {
                let q = sql_quote_ident(driver, table);
                let col_summary = if columns.is_empty() {
                    "(click Refresh on table to load columns)".to_string()
                } else {
                    columns
                        .iter()
                        .map(|c| {
                            if c.column_type.is_empty() {
                                c.name.clone()
                            } else {
                                format!("{}: {}", c.name, c.column_type)
                            }
                        })
                        .collect::<Vec<_>>()
                        .join(", ")
                };
                let first_col = columns
                    .first()
                    .map(|c| sql_quote_ident(driver, &c.name))
                    .unwrap_or_else(|| sql_quote_ident(driver, "col"));
                let templates = [
                    (
                        "+ Add Column",
                        format!(
                            "ALTER TABLE {q} ADD COLUMN {} VARCHAR(255) NULL;",
                            sql_quote_ident(driver, "new_col")
                        ),
                    ),
                    (
                        "Modify Column",
                        format!("ALTER TABLE {q} MODIFY COLUMN {first_col} VARCHAR(255) NOT NULL;"),
                    ),
                    (
                        "Drop Column",
                        format!("ALTER TABLE {q} DROP COLUMN {first_col};"),
                    ),
                    (
                        "+ Add Index",
                        format!(
                            "CREATE INDEX {} ON {q} ({first_col});",
                            sql_quote_ident(driver, &format!("idx_{table}"))
                        ),
                    ),
                ];

                form = form
                    .child(
                        v_flex()
                            .gap_0p5()
                            .child(
                                Label::new("Current columns:")
                                    .size(LabelSize::XSmall)
                                    .color(Color::Muted),
                            )
                            .child(
                                div()
                                    .p_2()
                                    .rounded_md()
                                    .bg(colors.surface_background)
                                    .border_1()
                                    .border_color(colors.border_variant)
                                    .child(Label::new(col_summary).size(LabelSize::XSmall)),
                            ),
                    )
                    .child(
                        h_flex()
                            .gap_1()
                            .flex_wrap()
                            .children(templates.into_iter().enumerate().map(|(ix, (lbl, tmpl))| {
                                Button::new(("mod-tmpl", ix), lbl)
                                    .size(ButtonSize::Compact)
                                    .style(ButtonStyle::Outlined)
                                    .on_click(cx.listener(move |this, _, window, cx| {
                                        this.sql_editor.update(cx, |ed, cx| {
                                            ed.set_text(tmpl.clone(), window, cx);
                                        });
                                        cx.notify();
                                    }))
                            })),
                    )
                    .child(
                        div()
                            .w_full()
                            .h(px(110.))
                            .rounded_md()
                            .border_1()
                            .border_color(colors.border_focused)
                            .bg(colors.editor_background)
                            .p_2()
                            .child(self.sql_editor.clone()),
                    );
            }
        }

        // Live SQL Preview (except ModifyTable which is already a direct SQL editor)
        if !matches!(self.kind, DbModalKind::ModifyTable { .. }) {
            form = form.child(
                v_flex()
                    .gap_0p5()
                    .child(
                        Label::new("SQL Preview:")
                            .size(LabelSize::XSmall)
                            .color(Color::Muted),
                    )
                    .child(
                        div()
                            .w_full()
                            .p_2()
                            .rounded_md()
                            .bg(colors.surface_background)
                            .border_1()
                            .border_color(colors.border_variant)
                            .child(
                                Label::new(preview_sql)
                                    .size(LabelSize::XSmall)
                                    .color(Color::Accent),
                            ),
                    ),
            );
        }

        if let Some(err) = self.error.clone() {
            form = form.child(Label::new(err).size(LabelSize::Small).color(Color::Error));
        }

        v_flex()
            .id("db-action-modal")
            .key_context("DbActionModal")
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
                v_flex()
                    .gap_0p5()
                    .p_3()
                    .border_b_1()
                    .border_color(colors.border_variant)
                    .child(
                        h_flex()
                            .gap_2()
                            .items_center()
                            .child(
                                Icon::new(IconName::DatabaseZap)
                                    .size(IconSize::Small)
                                    .color(Color::Accent),
                            )
                            .child(
                                Headline::new(title)
                                    .size(HeadlineSize::Small),
                            ),
                    )
                    .child(
                        Label::new(subtitle)
                            .size(LabelSize::Small)
                            .color(Color::Muted),
                    ),
            )
            .child(form)
            .child(
                h_flex()
                    .w_full()
                    .justify_end()
                    .gap_2()
                    .p_3()
                    .border_t_1()
                    .border_color(colors.border_variant)
                    .child(
                        Button::new("db-modal-cancel", "Cancel")
                            .style(ButtonStyle::Outlined)
                            .on_click(cx.listener(|_, _, _, cx| {
                                cx.emit(DismissEvent);
                            })),
                    )
                    .child(
                        Button::new("db-modal-exec", submit_label)
                            .style(ButtonStyle::Tinted(TintColor::Accent))
                            .loading(busy)
                            .disabled(busy)
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.execute(window, cx);
                            })),
                    ),
            )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn quotes_identifiers_and_builds_ddl_per_driver() {
        assert_eq!(sql_quote_ident("mysql", "account"), "`account`");
        assert_eq!(sql_quote_ident("postgres", "account"), "\"account\"");
        assert_eq!(
            build_rename_table_sql("mysql", "account", "accounts"),
            "RENAME TABLE `account` TO `accounts`;"
        );
        assert_eq!(
            build_rename_table_sql("postgres", "account", "accounts"),
            "ALTER TABLE \"account\" RENAME TO \"accounts\";"
        );
        assert_eq!(
            build_drop_table_sql("mysql", "account"),
            "DROP TABLE `account`;"
        );
        assert_eq!(
            build_truncate_table_sql("sqlite", "account"),
            "DELETE FROM \"account\";"
        );
        assert_eq!(
            build_truncate_table_sql("mysql", "account"),
            "TRUNCATE TABLE `account`;"
        );
        assert_eq!(
            parse_simple_csv_line(r#"1,"Alice, ""Admin""",active"#),
            vec!["1", "Alice, \"Admin\"", "active"]
        );
    }
}
