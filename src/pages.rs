//! The pages and what their buttons do.

use crate::filter::{self, Filter};
use crate::pictures::{self, Picture};
use crate::ui::{folder_input, jobs_panel, opt, page};
use crate::{blocking, App, AppError};
use astrofiler::batch::{self, EditOptions, EditReport, ExportLayout};
use astrofiler::db::{self, FitsFile};
use astrofiler::ingest::{self, IngestOptions, OnConflict, Placement};
use astrofiler::{logging, names, nick, sessions, stats, util};
use axum::body::Body;
use axum::extract::State;
use axum::http::{header, StatusCode};
use axum::response::{IntoResponse, Redirect, Response};
use axum::routing::{get, post};
use axum::Router;
use axum_extra::extract::{Form, Query};
use maud::{html, Markup};
use serde::Deserialize;
use std::path::{Path, PathBuf};

type Page = Result<Markup, AppError>;

const PAGE_ROWS: usize = 200;
const LOG_LINES: usize = 500;
/// How long an SQL condition of the Images page may run.
const SQL_SECONDS: u64 = if cfg!(test) { 1 } else { 10 };

const SQL_HELP: &str = "SQLite condition on the fitsFile table (the part after WHERE), combined with the search.\n\
\n\
Examples:\n\
  fitsFileObject = 'M 31'\n\
  fitsFileObject LIKE 'NGC%'\n\
  fitsFileFilter IN ('Ha', 'OIII')\n\
  CAST(fitsFileExpTime AS REAL) >= 120\n\
  fitsFileDate BETWEEN '2026-09-01' AND '2026-09-30'\n\
  fitsFileDate >= date('now', '-30 days')\n\
  fitsFileHash IS NULL\n\
  fitsFileName LIKE '%/Light/%' AND fitsFileStacked = 0\n\
  fitsFileObject IN (SELECT fitsFileObject FROM fitsFile GROUP BY fitsFileObject HAVING count(*) > 50)\n\
  fitsFileObject IN (SELECT object FROM objectNickname WHERE nickname LIKE '%galaxy%')\n\
\n\
Columns: fitsFileName, fitsFileDate, fitsFileType, fitsFileStacked, fitsFileObject, fitsFileExpTime (text: use CAST(.. AS REAL)), \
fitsFileXBinning, fitsFileYBinning, fitsFileCCDTemp, fitsFileTelescop, fitsFileInstrument, fitsFileGain, fitsFileOffset, \
fitsFileFilter, fitsFileObserver, fitsFileNotes, fitsFileHash, fitsFileSession.\n\
\n\
Not T-SQL: join text with || (not +), IFNULL/COALESCE (not ISNULL), LIMIT (not TOP), substr() (not SUBSTRING), date('now') (not GETDATE()). \
LIKE is case-insensitive; text values use single quotes.";

/// The ids a SQL condition matches, or None when the field is empty. Runs on a
/// connection that cannot write.
fn sql_ids(app: &App, clause: &str) -> anyhow::Result<Option<std::collections::HashSet<String>>> {
    let clause = clause.trim().trim_end_matches(';');
    if clause.is_empty() {
        return Ok(None);
    }
    let conn = app.conn()?;
    conn.pragma_update(None, "query_only", true)?;
    conn.set_limit(rusqlite::limits::Limit::SQLITE_LIMIT_LENGTH, 1_000_000);
    conn.set_limit(rusqlite::limits::Limit::SQLITE_LIMIT_SQL_LENGTH, 10_000);
    conn.set_limit(rusqlite::limits::Limit::SQLITE_LIMIT_COMPOUND_SELECT, 10);
    conn.set_limit(rusqlite::limits::Limit::SQLITE_LIMIT_EXPR_DEPTH, 100);
    // A condition that compares every file with every other would run for
    // minutes, and again on each reload of the table.
    let started = std::time::Instant::now();
    conn.progress_handler(
        10_000,
        Some(move || started.elapsed() > std::time::Duration::from_secs(SQL_SECONDS)),
    );
    // The newline keeps a trailing -- comment from swallowing the bracket.
    let mut stmt = conn.prepare(&format!(
        "SELECT fitsFileId FROM fitsFile WHERE COALESCE(fitsFileSoftDelete,0)=0 AND (\n{clause}\n)"
    ))?;
    let ids = stmt
        .query_map([], |r| r.get::<_, String>(0))?
        .collect::<Result<_, _>>()?;
    Ok(Some(ids))
}

pub fn routes() -> Router<App> {
    Router::new()
        .route("/", get(|| async { Redirect::to("/images") }))
        .route("/images", get(images))
        .route("/images/rows", get(image_rows))
        .route("/images/file", get(image_file))
        .route("/images/picture", get(image_picture))
        .route("/images/edit", post(images_edit))
        .route("/images/export", post(images_export))
        .route("/images/remove", post(images_remove))
        .route("/images/delete", post(images_delete))
        .route("/load", get(load).post(load_start))
        .route("/sync", post(sync))
        .route("/sessions", get(sessions_page))
        .route("/sessions/files", get(session_files))
        .route("/sessions/create", post(sessions_create))
        .route("/sessions/clear", post(sessions_clear))
        .route("/sessions/export", post(sessions_export))
        .route("/batch", get(batch_page))
        .route("/batch/merge", post(batch_merge))
        .route("/batch/run", post(batch_run))
        .route("/batch/clean", post(batch_clean))
        .route("/duplicates", get(duplicates))
        .route("/duplicates/remove", post(duplicates_remove))
        .route("/mappings", get(mappings))
        .route("/mappings/add", post(mappings_add))
        .route("/mappings/remove", post(mappings_remove))
        .route("/stats", get(stats_page))
        .route("/stats/fresh", get(stats_fresh))
        .route("/settings", get(settings).post(settings_save))
        .route("/log", get(log_page))
        .route("/log/lines", get(log_lines))
        .route("/log/clear", post(log_clear))
        .route("/jobs", get(jobs))
        .route("/jobs/cancel", post(jobs_cancel))
        .route("/browse", get(browse))
        .route(
            "/assets/htmx.js",
            get(|| asset(include_str!("../assets/htmx.min.js"), "text/javascript")),
        )
        .route(
            "/assets/app.js",
            get(|| asset(include_str!("../assets/app.js"), "text/javascript")),
        )
        .route(
            "/assets/style.css",
            get(|| asset(include_str!("../assets/style.css"), "text/css")),
        )
}

async fn asset(body: &'static str, kind: &'static str) -> impl IntoResponse {
    ([(header::CONTENT_TYPE, kind)], body)
}

/// A ticked checkbox sends its value; an unticked one sends nothing.
fn ticked(v: &Option<String>) -> bool {
    v.is_some()
}

// ------------------------------------------------------------------ Images

async fn images(State(app): State<App>) -> Markup {
    let fields: Vec<&str> = batch::EDITABLE.iter().map(|e| e.0).collect();
    let body = html! {
        form id="sel" method="post" {
            div class="toolbar" {
                input type="search" id="q" name="q" size="42" oninput="el('page').value=0"
                    placeholder="Search: M 76, M 76 LP, Barbell, 2026-09-27…";
                select id="kind" name="kind" onchange="el('page').value=0" {
                    option value="all" { "All" }
                    option value="light" { "Lights" }
                    option value="calibration" { "Calibration" }
                    option value="stacked" { "Stacked" }
                    option value="pictures" { "Pictures (JPG/PNG)" }
                }
                input type="text" id="sql" name="sql" size="60" class="sql"
                    placeholder="Advanced: SQL condition, e.g. fitsFileObject LIKE 'M%' AND CAST(fitsFileExpTime AS REAL) >= 120"
                    title=(SQL_HELP);
                button type="button" onclick="dlg('sqlhelp')" title="SQL examples" { "?" }
                label { "Group by "
                    select id="group" name="group" onchange="el('page').value=0" {
                        option value="" { "Nothing" }
                        option value="object" selected { "Object" }
                        option value="date" { "Date" }
                    }
                }
                input type="hidden" id="sort" name="sort" value="object";
                input type="hidden" id="desc" name="desc" value="";
                input type="hidden" id="page" name="page" value="0";
            }
            div class="toolbar" {
                span id="selcount" { "0 selected" }
                label { input type="checkbox" id="all" name="all" value="1";
                    " All matching files, not just this page" }
                button type="button" onclick="if(needSelection())dlg('edit')" { "Edit field…" }
                button type="button" onclick="if(needSelection())dlg('export')" { "Export…" }
                button formaction="/images/remove"
                    onclick="return needSelection()&&confirm('Remove the selected files from the catalogue? The files stay on disk.')"
                    { "Remove from catalogue (keep files)" }
                input type="hidden" id="confirm" name="confirm" value="";
                button class="danger apart" formaction="/images/delete"
                    onclick="return confirmDelete()"
                    { "Delete files from disk…" }
            }
            div id="rows" hx-get="/images/rows" hx-include="#q,#sql,#kind,#group,#sort,#desc,#page"
                hx-trigger="load, input changed delay:300ms from:#q, change from:#kind, change from:#group, change from:#sql, reload, refresh[!document.querySelector('input.row:checked')] from:body" {
                    p class="muted" { "Loading the catalogue…" }
                }
            dialog id="sqlhelp" {
                pre class="log" { (SQL_HELP) }
                p { button type="button" onclick="el('sqlhelp').close()" { "Close" } }
            }
            dialog id="edit" {
                h2 { "Edit the selected files" }
                p {
                    select name="field" { @for f in &fields { option { (f) } } }
                    " = "
                    input type="text" name="value" size="30";
                }
                label class="line" { input type="checkbox" name="headers" value="1" checked;
                    " Also rewrite it in the FITS headers" }
                label class="line" { input type="checkbox" name="refile" value="1" checked;
                    " Also rename and re-file the files" }
                p {
                    button formaction="/images/edit" { "Apply" } " "
                    button type="button" onclick="el('edit').close()" { "Cancel" }
                }
            }
            dialog id="export" {
                h2 { "Export the selected files" }
                p { "Copies go to: " (folder_input("export_dest", "dest", "")) }
                label class="line" { input type="checkbox" name="by_object" value="1" checked;
                    " Into <object>/<filter> folders" }
                p {
                    button formaction="/images/export" { "Export" } " "
                    button type="button" onclick="el('export').close()" { "Cancel" }
                }
            }
        }
    };
    page(&app, "/images", false, body)
}

#[derive(Deserialize, Default)]
#[serde(default)]
struct RowsQuery {
    q: String,
    sql: String,
    kind: String,
    sort: String,
    desc: String,
    page: usize,
    /// "", "object" or "date": show groups instead of files.
    group: String,
    /// With `group`: the files of this one group.
    key: Option<String>,
}

/// What a file is grouped under: its object, or the day it was taken.
fn group_key(f: &FitsFile, by: &str) -> String {
    match by {
        "date" => opt(&f.date).chars().take(10).collect(),
        // The panels of a mosaic ("HD 199479(1)") are one group.
        _ => names::mosaic(opt(&f.object)).0,
    }
}

/// The files the search, type filter and SQL condition leave, in display order.
fn matching(
    app: &App,
    files: &[FitsFile],
    names: &std::collections::BTreeMap<String, String>,
    f: &Filter,
    sql: &str,
) -> anyhow::Result<Result<Vec<usize>, String>> {
    let mut idx = filter::apply(files, names, f);
    match sql_ids(app, sql) {
        Ok(Some(ids)) => idx.retain(|&i| ids.contains(&files[i].id)),
        Ok(None) => {}
        Err(e) => return Ok(Err(format!("{e:#}"))),
    }
    Ok(Ok(idx))
}

struct Group {
    key: String,
    files: usize,
    seconds: f64,
    first: String,
    last: String,
    /// Filters when grouped by object, objects when grouped by date.
    others: std::collections::BTreeSet<String>,
    /// Panel numbers, when the group is a mosaic.
    panels: std::collections::BTreeSet<u32>,
}

enum Rows {
    Files {
        files: Vec<FitsFile>,
        shown: usize,
        /// None for the files of one group, which are not paged.
        page: Option<usize>,
    },
    Groups {
        by: String,
        groups: Vec<Group>,
        shown: usize,
        names: std::collections::BTreeMap<String, String>,
    },
}

async fn image_rows(State(app): State<App>, Query(query): Query<RowsQuery>) -> Page {
    if query.kind == "pictures" {
        return picture_rows(app, query).await;
    }
    let a = app.clone();
    let result = blocking(move || {
        let files = db::all_files(&a.conn()?, false)?;
        let f = Filter {
            q: query.q,
            kind: query.kind,
            sort: query.sort,
            desc: !query.desc.is_empty(),
        };
        let names = a.cfg().object_names;
        let idx = match matching(&a, &files, &names, &f, &query.sql)? {
            Ok(idx) => idx,
            Err(e) => return Ok(Err(e)),
        };
        let by = query.group;
        if by.is_empty() {
            let pages = idx.len().div_ceil(PAGE_ROWS).max(1);
            let page = query.page.min(pages - 1);
            let rows = idx
                .iter()
                .skip(page * PAGE_ROWS)
                .take(PAGE_ROWS)
                .map(|&i| files[i].clone())
                .collect();
            return Ok(Ok(Rows::Files {
                files: rows,
                shown: idx.len(),
                page: Some(page),
            }));
        }
        if let Some(key) = query.key {
            let rows: Vec<FitsFile> = idx
                .iter()
                .filter(|&&i| group_key(&files[i], &by) == key)
                .map(|&i| files[i].clone())
                .collect();
            return Ok(Ok(Rows::Files {
                shown: rows.len(),
                files: rows,
                page: None,
            }));
        }
        let mut groups: std::collections::BTreeMap<String, Group> = Default::default();
        for &i in &idx {
            let file = &files[i];
            let key = group_key(file, &by);
            let g = groups.entry(key.clone()).or_insert_with(|| Group {
                key,
                files: 0,
                seconds: 0.0,
                first: String::new(),
                last: String::new(),
                others: Default::default(),
                panels: Default::default(),
            });
            if let (true, Some(n)) = (by != "date", names::mosaic(opt(&file.object)).1) {
                g.panels.insert(n);
            }
            g.files += 1;
            g.seconds += file
                .exptime
                .as_deref()
                .and_then(|e| e.parse::<f64>().ok())
                .filter(|v| v.is_finite() && *v >= 0.0)
                .unwrap_or(0.0);
            let day: String = opt(&file.date).chars().take(10).collect();
            if !day.is_empty() {
                if g.first.is_empty() || day < g.first {
                    g.first = day.clone();
                }
                if day > g.last {
                    g.last = day;
                }
            }
            let other = if by == "date" {
                &file.object
            } else {
                &file.filter
            };
            if let Some(o) = other.as_deref().filter(|o| !o.is_empty()) {
                g.others.insert(o.to_string());
            }
        }
        let mut groups: Vec<Group> = groups.into_values().collect();
        // Newest night first; objects by name.
        if by == "date" {
            groups.reverse();
        }
        Ok(Ok(Rows::Groups {
            by,
            groups,
            shown: idx.len(),
            names,
        }))
    })
    .await?;
    let rows = match result {
        Ok(r) => r,
        Err(e) => return Ok(html! { p class="error" { "SQL: " (e) } }),
    };
    Ok(match rows {
        Rows::Files { files, shown, page } => html! {
            @if let Some(page) = page {
                @let pages = shown.div_ceil(PAGE_ROWS).max(1);
                div class="toolbar" {
                    span { (shown) " files" }
                    @if pages > 1 {
                        button type="button" disabled[page == 0] onclick={"reload(" (page.saturating_sub(1)) ")"} { "‹ Previous" }
                        span { "page " (page + 1) " of " (pages) }
                        button type="button" disabled[page + 1 >= pages] onclick={"reload(" (page + 1) ")"} { "Next ›" }
                    }
                }
                div class="scroll" { (file_table(&app, &files, true)) }
            } @else {
                (file_table(&app, &files, false))
            }
        },
        Rows::Groups {
            by,
            groups,
            shown,
            names,
        } => {
            html! {
                div class="toolbar" {
                    span { (shown) " files in " (groups.len()) " groups" }
                    button type="button" onclick="expandAll(true)" { "Expand all" }
                    button type="button" onclick="expandAll(false)" { "Collapse all" }
                }
                div class="scroll" {
                    table class="groups" {
                        thead { tr {
                            th { input type="checkbox" onclick="toggleAll(this)" title="Select every group"; }
                            th { @if by == "date" { "Date" } @else { "Object" } }
                            th { "Files" } th { "Exposure" }
                            th class="c2" { @if by == "date" { "Objects" } @else { "Dates" } }
                            @if by != "date" { th class="c2" { "Filters" } }
                        } }
                        tbody {
                            @for g in &groups {
                                tr class="group" {
                                    td { input type="checkbox" class="row grp" name="grp" value=(g.key)
                                        data-n=(g.files) onclick="toggleGroupBox(this)"
                                        title="Select every file of this group"; }
                                    td class="link" onclick="toggleGroup(this.parentNode)" title="Show or hide the files" {
                                        span class="arrow" { "▸" } " "
                                        @if g.key.is_empty() { "(none)" } @else { (g.key) }
                                        @if by != "date" {
                                            @if let Some(n) = names::common_name(&g.key, &names) { " " span class="muted" { (n) } }
                                            @if !g.panels.is_empty() {
                                                " " span class="muted" { "· mosaic, " (g.panels.len()) " panels" }
                                            }
                                        }
                                    }
                                    td { (g.files) }
                                    td { (stats::hours(g.seconds)) }
                                    @if by == "date" {
                                        td class="c2" { (g.others.iter().cloned().collect::<Vec<_>>().join(", ")) }
                                    } @else {
                                        td class="c2" { (g.first) @if g.last != g.first { " → " (g.last) } }
                                        td class="c2" { (g.others.iter().cloned().collect::<Vec<_>>().join(", ")) }
                                    }
                                }
                                tr class="members" hidden {
                                    td {}
                                    td colspan="5" hx-get="/images/rows" hx-trigger="expand once"
                                        hx-include="#q,#sql,#kind,#sort,#desc"
                                        hx-vals=(group_vals(&by, &g.key)) { "Loading…" }
                                }
                            }
                        }
                        tfoot { tr class="total" {
                            td {}
                            td { "Total (" (groups.len()) " groups)" }
                            td { (shown) }
                            td { (stats::hours(groups.iter().map(|g| g.seconds).sum())) }
                            td class="c2" colspan="2" {}
                        } }
                    }
                }
            }
        }
    })
}

fn json_quote(s: &str) -> String {
    let mut out = String::from("\"");
    for c in s.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            c if (c as u32) < 0x20 => out.push_str(&format!("\\u{:04x}", c as u32)),
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

/// The extra request values that ask for the files of one group, as JSON.
fn group_vals(by: &str, key: &str) -> String {
    format!(
        "{{\"group\":{},\"key\":{}}}",
        json_quote(by),
        json_quote(key)
    )
}

/// The table of files; `sortable` headers re-sort the whole page.
fn file_table(app: &App, files: &[FitsFile], sortable: bool) -> Markup {
    // `class` says which columns narrow screens leave out (c2, c3).
    let head = |label: &str, key: &str, class: &str| {
        html! {
            @if sortable {
                th class={"sort " (class)} onclick={"setSort('" (key) "')"} { (label) }
            } @else {
                th class=(class) { (label) }
            }
        }
    };
    html! {
        table {
            thead { tr {
                th { @if sortable { input type="checkbox" onclick="toggleAll(this)" title="Select this page"; } }
                (head("Object", "object", "")) (head("Type", "type", "c2")) (head("Date", "date", ""))
                (head("Filter", "filter", "")) (head("Exp (s)", "exposure", ""))
                th class="c3" { "Bin" } th class="c3" { "Temp" }
                (head("Telescope / camera", "telescope", "c2"))
                th class="c2" { "File" } th {}
            } }
            tbody {
                @for f in files {
                    tr {
                        td { input type="checkbox" class="row" name="id" value=(f.id); }
                        td class="link" title="Show only this object" data-q=(opt(&f.object))
                            onclick="setSearch(this.dataset.q)" { (opt(&f.object)) }
                        td class="c2" { @if f.stacked { "STACKED" } @else { (opt(&f.image_type)) } }
                        td { (opt(&f.date).replace('T', " ").chars().take(19).collect::<String>()) }
                        td { (opt(&f.filter)) }
                        td { (opt(&f.exptime)) }
                        td class="c3" { (opt(&f.xbin)) "x" (opt(&f.ybin)) }
                        td class="c3" { (opt(&f.ccd_temp)) }
                        td class="c2" { (opt(&f.telescope)) " / " (opt(&f.instrument)) }
                        td class="c2 file link" title={ (f.name) " (click to copy the path)" }
                            data-path=(app.desktop_path(&f.name))
                            onclick="copyText(this.dataset.path)" { (f.file_name()) }
                        td { a href={ "/images/file?id=" (url_encode(&f.id)) } title="Download, then open with the default app" { "Open" } }
                    }
                }
            }
        }
    }
}

/// Send one catalogued file as a download, so the browser can hand it to the default app.
async fn image_file(
    State(app): State<App>,
    Query(q): Query<FileQuery>,
) -> Result<Response, AppError> {
    let a = app.clone();
    let file = blocking(move || db::file_by_id(&a.conn()?, &q.id)).await?;
    let Some(file) = file else {
        return Ok((StatusCode::NOT_FOUND, "No such file in the catalogue").into_response());
    };
    let path = PathBuf::from(&file.name);
    let Ok(f) = tokio::fs::File::open(&path).await else {
        return Ok((StatusCode::NOT_FOUND, "The file is missing on disk").into_response());
    };
    let Ok(meta) = f.metadata().await else {
        return Ok((StatusCode::NOT_FOUND, "The file is missing on disk").into_response());
    };
    if !meta.is_file() {
        return Ok((StatusCode::NOT_FOUND, "The file is missing on disk").into_response());
    }
    let len = meta.len();
    let name: String = file
        .file_name()
        .chars()
        .map(|c| {
            if c.is_ascii_graphic() && c != '"' && c != '\\' {
                c
            } else {
                '_'
            }
        })
        .collect();
    Ok((
        [
            (header::CONTENT_TYPE, "application/octet-stream".to_string()),
            (header::CONTENT_LENGTH, len.to_string()),
            (
                header::CONTENT_DISPOSITION,
                format!("attachment; filename=\"{name}\""),
            ),
        ],
        Body::from_stream(tokio_util::io::ReaderStream::new(f)),
    )
        .into_response())
}

#[derive(Deserialize, Default)]
#[serde(default)]
struct FileQuery {
    id: String,
}

/// The Pictures view: the bitmaps in the repository folder, with a preview.
async fn picture_rows(app: App, query: RowsQuery) -> Page {
    let repo = app.cfg_saved().repo;
    let (pics, shown, page) = blocking(move || {
        let mut pics = pictures::search(pictures::list(&repo), &query.q);
        pictures::sort(&mut pics, &query.sort, !query.desc.is_empty());
        let shown = pics.len();
        let pages = shown.div_ceil(PAGE_ROWS).max(1);
        let page = query.page.min(pages - 1);
        let pics: Vec<Picture> = pics
            .into_iter()
            .skip(page * PAGE_ROWS)
            .take(PAGE_ROWS)
            .collect();
        Ok((pics, shown, page))
    })
    .await?;
    let pages = shown.div_ceil(PAGE_ROWS).max(1);
    let head = |label: &str, key: &str, class: &str| {
        html! { th class={"sort " (class)} onclick={"setSort('" (key) "')"} { (label) } }
    };
    Ok(html! {
        div class="toolbar" {
            span { (shown) " pictures in the repository folder" }
            @if pages > 1 {
                button type="button" disabled[page == 0] onclick={"reload(" (page.saturating_sub(1)) ")"} { "‹ Previous" }
                span { "page " (page + 1) " of " (pages) }
                button type="button" disabled[page + 1 >= pages] onclick={"reload(" (page + 1) ")"} { "Next ›" }
            }
        }
        div class="pictures" {
            div class="scroll" {
                table {
                    thead { tr {
                        (head("Object", "object", "")) (head("Name", "name", ""))
                        (head("Date", "date", "")) th class="c3" { "Size" }
                        th class="c2" { "Folder" } th {}
                    } }
                    tbody {
                        @for p in &pics {
                            @let src = format!("/images/picture?path={}", url_encode(&p.path.to_string_lossy()));
                            tr class="pick" data-src=(src) data-name=(p.file_name())
                                data-path=(app.desktop_path(&p.path.to_string_lossy()))
                                onclick="showPicture(this)" title="Show the preview" {
                                td { (p.object) }
                                td class="file" { (p.file_name()) }
                                td { (p.date()) }
                                td class="c3" { (pictures::size_text(p.size)) }
                                td class="c2 file" title=(p.folder()) { (p.folder()) }
                                td { a href={ (src) "&download=1" } onclick="event.stopPropagation()"
                                    title="Download, then open with the default app" { "Open" } }
                            }
                        }
                    }
                }
            }
            aside id="preview" class="preview" {
                p class="muted" { "Click a picture to see it here." }
            }
        }
    })
}

#[derive(Deserialize, Default)]
#[serde(default)]
struct PictureQuery {
    path: String,
    download: Option<String>,
}

/// One picture of the repository folder, to show in the page or download.
async fn image_picture(
    State(app): State<App>,
    Query(q): Query<PictureQuery>,
) -> Result<Response, AppError> {
    let repo = app.cfg_saved().repo;
    let path = blocking(move || Ok(pictures::resolve(&repo, &q.path))).await?;
    let Some(path) = path else {
        return Ok((
            StatusCode::NOT_FOUND,
            "No such picture in the repository folder",
        )
            .into_response());
    };
    let Ok(f) = tokio::fs::File::open(&path).await else {
        return Ok((StatusCode::NOT_FOUND, "The file is missing on disk").into_response());
    };
    let len = f.metadata().await.map(|m| m.len()).unwrap_or(0);
    let kind = pictures::content_type(&path).unwrap_or("application/octet-stream");
    let name: String = path
        .file_name()
        .unwrap_or_default()
        .to_string_lossy()
        .chars()
        .map(|c| {
            if c.is_ascii_graphic() && c != '"' && c != '\\' {
                c
            } else {
                '_'
            }
        })
        .collect();
    let disposition = if q.download.is_some() {
        "attachment"
    } else {
        "inline"
    };
    Ok((
        [
            (header::CONTENT_TYPE, kind.to_string()),
            (header::CONTENT_LENGTH, len.to_string()),
            (
                header::CONTENT_DISPOSITION,
                format!("{disposition}; filename=\"{name}\""),
            ),
            (header::CACHE_CONTROL, "private, max-age=300".to_string()),
        ],
        Body::from_stream(tokio_util::io::ReaderStream::new(f)),
    )
        .into_response())
}

/// The Images form: the ticked rows, or everything the search matches.
#[derive(Deserialize, Default)]
#[serde(default)]
struct Selection {
    id: Vec<String>,
    /// Ticked groups (their keys) and what they are grouped by.
    grp: Vec<String>,
    group: String,
    all: Option<String>,
    q: String,
    sql: String,
    kind: String,
    /// "DELETE", typed by the user before files are deleted from disk.
    confirm: String,
    field: String,
    value: String,
    headers: Option<String>,
    refile: Option<String>,
    dest: String,
    by_object: Option<String>,
}

impl Selection {
    /// Returns `Ok(None)` when the SQL condition failed (the error is reported
    /// in the job panel instead of returning an HTTP 500).
    fn ids(&self, app: &App) -> anyhow::Result<Option<Vec<String>>> {
        // Pictures are not in the catalogue: "all matching" must not mean
        // every catalogued file.
        if self.kind == "pictures" {
            return Ok(Some(Vec::new()));
        }
        if !ticked(&self.all) && self.grp.is_empty() {
            return Ok(Some(self.id.clone()));
        }
        let files = db::all_files(&app.conn()?, false)?;
        let f = Filter {
            q: self.q.clone(),
            kind: self.kind.clone(),
            ..Default::default()
        };
        let sql = match sql_ids(app, &self.sql) {
            Ok(s) => s,
            Err(e) => {
                app.jobs.note(true, format!("SQL: {e:#}"));
                return Ok(None);
            }
        };
        // Everything that matches, or the ticked groups plus the ticked files.
        let all = ticked(&self.all);
        let id_set: std::collections::HashSet<&str> = self.id.iter().map(String::as_str).collect();
        let grp_set: std::collections::HashSet<&str> =
            self.grp.iter().map(String::as_str).collect();
        Ok(Some(
            filter::apply(&files, &app.cfg().object_names, &f)
                .into_iter()
                .map(|i| &files[i])
                .filter(|f| sql.as_ref().is_none_or(|s| s.contains(&f.id)))
                .filter(|f| {
                    all || id_set.contains(f.id.as_str())
                        || grp_set.contains(group_key(f, &self.group).as_str())
                })
                .map(|f| f.id.clone())
                .collect(),
        ))
    }
}

/// Status line for a bulk edit; the files that failed go to the log.
fn edit_summary(r: &EditReport) -> String {
    for (f, e) in &r.errors {
        log::warn!("Not changed: {f} ({e})");
    }
    format!(
        "{} updated, {} moved{}",
        r.updated,
        r.moved,
        if r.errors.is_empty() {
            String::new()
        } else {
            format!(", {} errors (see Log)", r.errors.len())
        }
    )
}

async fn images_edit(
    State(app): State<App>,
    Form(sel): Form<Selection>,
) -> Result<Redirect, AppError> {
    let a = app.clone();
    blocking(move || {
        let Some(ids) = sel.ids(&a)? else {
            return Ok(());
        };
        let opts = EditOptions {
            update_headers: ticked(&sel.headers),
            refile: ticked(&sel.refile),
        };
        let (field, value) = (sel.field, sel.value.trim().to_string());
        a.jobs.spawn("Edit files", move |conn, cfg, p| {
            let r = batch::set_field(conn, cfg, &ids, &field, &value, opts, p)?;
            Ok(edit_summary(&r))
        });
        Ok(())
    })
    .await?;
    Ok(Redirect::to("/images"))
}

async fn images_export(
    State(app): State<App>,
    Form(sel): Form<Selection>,
) -> Result<Redirect, AppError> {
    let a = app.clone();
    blocking(move || {
        if sel.dest.trim().is_empty() {
            a.jobs.note(true, "Export: no folder given".into());
            return Ok(());
        }
        let Some(ids) = sel.ids(&a)? else {
            return Ok(());
        };
        let dest = PathBuf::from(sel.dest.trim());
        let layout = if ticked(&sel.by_object) {
            ExportLayout::ByObject
        } else {
            ExportLayout::Flat
        };
        a.jobs.spawn_read("Export", move |conn, _, p| {
            Ok(format!(
                "{} files exported",
                batch::export_files(conn, &ids, &dest, layout, false, p)?
            ))
        });
        Ok(())
    })
    .await?;
    Ok(Redirect::to("/images"))
}

async fn delete(app: App, sel: Selection, from_disk: bool) -> Result<Redirect, AppError> {
    let a = app.clone();
    blocking(move || {
        let Some(ids) = sel.ids(&a)? else {
            return Ok(());
        };
        a.jobs.spawn("Delete", move |conn, _, _| {
            let (n, errs) = batch::delete_files(conn, &ids, from_disk)?;
            for (f, e) in &errs {
                log::warn!("Not deleted: {f} ({e})");
            }
            Ok(format!("{n} removed, {} errors", errs.len()))
        });
        Ok(())
    })
    .await?;
    Ok(Redirect::to("/images"))
}

async fn images_remove(
    State(app): State<App>,
    Form(sel): Form<Selection>,
) -> Result<Redirect, AppError> {
    delete(app, sel, false).await
}

async fn images_delete(
    State(app): State<App>,
    Form(sel): Form<Selection>,
) -> Result<Redirect, AppError> {
    if sel.confirm != "DELETE" {
        app.jobs.note(
            true,
            "Nothing deleted: the deletion was not confirmed".into(),
        );
        return Ok(Redirect::to("/images"));
    }
    delete(app, sel, true).await
}

// -------------------------------------------------------------------- Load

async fn load(State(app): State<App>) -> Page {
    let a = app.clone();
    let cfg = blocking(move || Ok(a.cfg())).await?;
    let body = html! {
        h2 { "Load images" }
        form method="post" action="/load" {
            p { "Folder with FITS / XISF files: "
                (folder_input("load_folder", "folder", &cfg.source.to_string_lossy())) }
            label class="line" { input type="radio" name="placement" value="move" checked;
                " Move into the repository (rename and organise)" }
            label class="line" { input type="radio" name="placement" value="copy";
                " Copy into the repository, keep the originals untouched" }
            label class="line" { input type="radio" name="placement" value="in_place";
                " Catalogue in place (no renaming or moving)" }
            label class="line" style="margin-left: 24px" { input type="checkbox" name="remove_known" value="1";
                " Delete the original when the same file is already in the repository (otherwise it stays in the folder)" }
            label class="line" { input type="checkbox" name="object_from_folder" value="1";
                " Frames that name no target (no OBJECT in the header) take the name of the folder they are in (otherwise they are not loaded)" }
            p { "If a different file already has the same name in the repository:" }
            p {
                @for c in OnConflict::ALL {
                    label { input type="radio" name="on_conflict" value=(c.key())
                        checked[c == cfg.on_conflict]; " " (c.label()) " " }
                }
            }
            p class="muted" { "Identical files are never copied twice, and empty or half-copied leftovers are always replaced." }
            label class="line" { input type="checkbox" name="dry_run" value="1";
                " Dry run: only show what would happen (the plan is written to the log)" }
            p { button { "Start" } }
        }
        h2 { "Sync repository" }
        p { "Catalogue files already in the repository (" (cfg.repo.display()) ") without moving them." }
        form method="post" action="/sync" { button { "Sync repository" } }
    };
    Ok(page(&app, "/load", false, body))
}

#[derive(Deserialize, Default)]
#[serde(default)]
struct LoadForm {
    folder: String,
    placement: String,
    on_conflict: String,
    remove_known: Option<String>,
    object_from_folder: Option<String>,
    dry_run: Option<String>,
}

async fn load_start(State(app): State<App>, Form(f): Form<LoadForm>) -> Result<Redirect, AppError> {
    let a = app.clone();
    let dry_run = ticked(&f.dry_run);
    let ok = blocking(move || {
        let src = PathBuf::from(f.folder.trim());
        if f.folder.trim().is_empty() || !src.is_dir() {
            a.jobs
                .note(true, format!("Load: {} is not a folder", src.display()));
            return Ok(false);
        }
        let placement = match f.placement.as_str() {
            "copy" => Placement::Copy,
            "in_place" => Placement::InPlace,
            _ => Placement::Move,
        };
        let cfg = a.cfg();
        let opts = IngestOptions {
            placement,
            dry_run: ticked(&f.dry_run),
            on_conflict: OnConflict::parse(&f.on_conflict).unwrap_or(cfg.on_conflict),
            quick: false,
            object_from_folder: ticked(&f.object_from_folder),
        };
        if placement == Placement::Move {
            if let Some(why) = filed_already(&cfg, &src) {
                a.jobs.note(true, format!("Load: {why}"));
                return Ok(false);
            }
        }
        let remove_known = ticked(&f.remove_known) && placement == Placement::Move && !opts.dry_run;
        a.jobs.submit(
            if opts.dry_run { "Dry run" } else { "Load" },
            !opts.dry_run,
            Box::new(move |conn, cfg, p| run_load(conn, cfg, p, &src, opts, remove_known)),
        );
        Ok(true)
    })
    .await?;
    // A dry run leaves everything in place: stay on this page, where the job
    // panel shows its summary (and the dry run tick is cleared). A real load
    // goes to the Images page, where the newly filed frames are.
    Ok(Redirect::to(if !ok || dry_run {
        "/load"
    } else {
        "/images"
    }))
}

/// Why nothing is moved (or deleted) out of `src`: it is one of the
/// repository's organised folders, lies in one, or holds the repository.
fn filed_already(cfg: &astrofiler::config::Config, src: &Path) -> Option<String> {
    let real = |p: &Path| p.canonicalize().unwrap_or_else(|_| p.to_path_buf());
    let path = real(src);
    if let Some(dir) = ingest::MANAGED_DIRS
        .iter()
        .find(|d| path.starts_with(real(&cfg.repo.join(d))))
    {
        return Some(format!(
            "{} is in the repository's {dir} folder: files there are already filed and are not moved or deleted",
            src.display()
        ));
    }
    if real(&cfg.repo).starts_with(&path) {
        return Some(format!(
            "{} holds the repository: files in it are already filed and are not moved or deleted",
            src.display()
        ));
    }
    None
}

/// File a folder into the repository and say what happened: the Load page's
/// Start button and the nightly load.
pub fn run_load(
    conn: &mut rusqlite::Connection,
    cfg: &astrofiler::config::Config,
    p: &astrofiler::progress::JobState,
    src: &Path,
    opts: IngestOptions,
    remove_known: bool,
) -> anyhow::Result<String> {
    if opts.placement == Placement::Move {
        if let Some(why) = filed_already(cfg, src) {
            anyhow::bail!(why);
        }
    }
    let r = ingest::ingest_folder(conn, cfg, src, opts, p)?;
    if opts.dry_run {
        for (a, b) in &r.placed {
            log::info!("plan: {} -> {}", a.display(), b.display());
        }
    }
    for (a, e) in &r.errors {
        log::warn!("{}: {e}", a.display());
    }
    for (a, b) in &r.conflicts {
        log::warn!(
            "{}: skipped, a different file already exists at {}",
            a.display(),
            b.display()
        );
    }
    let mut summary = r.summary();
    // Moving a file that is already filed leaves the original in
    // place; delete it only if the repository copy is really there.
    let mut removed = 0;
    for (input, existing) in &r.duplicates {
        let (src, kept) = (Path::new(input), Path::new(existing));
        let same = match (src.metadata(), kept.metadata()) {
            (Ok(a), Ok(b)) => a.is_file() && b.is_file() && a.len() == b.len(),
            _ => false,
        };
        if remove_known && same && !paths_same(src, kept) {
            match std::fs::remove_file(src) {
                Ok(()) => removed += 1,
                Err(e) => log::warn!("{}: not deleted ({e})", src.display()),
            }
        } else {
            log::info!("{}: already in the repository as {existing}", src.display());
        }
    }
    if removed > 0 {
        summary.push_str(&format!(", {removed} originals deleted"));
    }
    // Deleting the originals may have emptied the folder.
    if opts.placement == Placement::Move && !opts.dry_run {
        let more = batch::prune_source(cfg, src);
        if more > 0 {
            let also = if r.folders_removed > 0 { "more " } else { "" };
            summary.push_str(&format!(", {more} {also}empty folders removed"));
        }
    }
    Ok(summary)
}

fn paths_same(a: &Path, b: &Path) -> bool {
    matches!((a.canonicalize(), b.canonicalize()), (Ok(x), Ok(y)) if x == y)
}

async fn sync(State(app): State<App>) -> Redirect {
    app.jobs.spawn("Sync repository", |conn, cfg, p| {
        Ok(ingest::ingest_folder(conn, cfg, &cfg.repo, IngestOptions::IN_PLACE, p)?.summary())
    });
    Redirect::to("/images")
}

// ---------------------------------------------------------------- Sessions

async fn sessions_page(State(app): State<App>) -> Page {
    let a = app.clone();
    let list = blocking(move || db::all_sessions(&a.conn()?)).await?;
    let body = html! {
        div class="toolbar" {
            form method="post" action="/sessions/create" {
                button title="Group unassigned files by object, night and filter" { "Create sessions" }
            }
            form method="post" action="/sessions/clear" {
                button onclick="return confirm('Remove all sessions? Files are kept; you can re-create sessions any time.')"
                    { "Clear all sessions" }
            }
            span class="muted" { (list.len()) " sessions" }
        }
        div class="columns" {
            div class="scroll" {
                table {
                    thead { tr {
                        th { "Object" } th { "Date" } th { "Filter" } th { "Exp" } th { "Files" }
                        th { "Temp" } th { "Telescope / camera" }
                    } }
                    tbody {
                        @for s in &list {
                            tr class="pick" hx-get="/sessions/files" hx-vals={"{\"id\":" (json_quote(&s.id)) "}"}
                                hx-target="#session-files" {
                                td { @if s.is_calibration() { em { (opt(&s.object)) } } @else { (opt(&s.object)) } }
                                td { (opt(&s.date)) }
                                td { (opt(&s.filter)) }
                                td { (opt(&s.exposure)) }
                                td { (s.file_count) }
                                td { (opt(&s.ccd_temp)) }
                                td { (opt(&s.telescope)) " / " (opt(&s.imager)) }
                            }
                        }
                    }
                }
            }
            div id="session-files" { p class="muted" { "Click a session to see its files." } }
        }
    };
    Ok(page(&app, "/sessions", true, body))
}

#[derive(Deserialize)]
struct SessionId {
    id: String,
}

async fn session_files(State(app): State<App>, Query(q): Query<SessionId>) -> Page {
    let a = app.clone();
    let id = q.id.clone();
    let files = blocking(move || sessions::session_files(&a.conn()?, &id)).await?;
    Ok(html! {
        form method="post" action="/sessions/export" class="toolbar" {
            input type="hidden" name="id" value=(q.id);
            span { (files.len()) " files. Export to: " }
            (folder_input("session_dest", "dest", ""))
            button { "Export session" }
        }
        div class="scroll" {
            table {
                thead { tr { th { "Date" } th { "File" } } }
                tbody {
                    @for f in &files {
                        tr { td { (opt(&f.date)) } td title=(f.name) { (f.file_name()) } }
                    }
                }
            }
        }
    })
}

async fn sessions_create(State(app): State<App>) -> Redirect {
    app.jobs.spawn("Create sessions", |conn, _, p| {
        let r = sessions::create_all(conn, p)?;
        Ok(format!(
            "{} sessions created ({} light, {} calibration)",
            r.total(),
            r.light,
            r.total() - r.light
        ))
    });
    Redirect::to("/sessions")
}

async fn sessions_clear(State(app): State<App>) -> Redirect {
    app.jobs.spawn("Clear sessions", |conn, _, _| {
        Ok(format!("{} sessions removed", sessions::clear_all(conn)?))
    });
    Redirect::to("/sessions")
}

#[derive(Deserialize)]
struct SessionExport {
    id: String,
    dest: String,
}

async fn sessions_export(State(app): State<App>, Form(f): Form<SessionExport>) -> Redirect {
    if f.dest.trim().is_empty() {
        app.jobs
            .note(true, "Export session: no folder given".into());
        return Redirect::to("/sessions");
    }
    app.jobs.spawn_read("Export session", move |conn, _, p| {
        let ids: Vec<String> = sessions::session_files(conn, &f.id)?
            .into_iter()
            .map(|f| f.id)
            .collect();
        Ok(format!(
            "{} files exported",
            batch::export_files(
                conn,
                &ids,
                Path::new(f.dest.trim()),
                ExportLayout::ByObject,
                false,
                p
            )?
        ))
    });
    Redirect::to("/sessions")
}

// ------------------------------------------------------------------- Batch

async fn batch_page(State(app): State<App>) -> Page {
    let a = app.clone();
    let objects = blocking(move || {
        let mut v: Vec<String> = db::all_files(&a.conn()?, false)?
            .into_iter()
            .filter_map(|f| f.object)
            .collect();
        v.sort();
        v.dedup();
        Ok(v)
    })
    .await?;
    let run = |action: &str, label: &str, hint: &str, confirm: Option<&str>| {
        html! {
            button name="action" value=(action) title=(hint)
                onclick=[confirm.map(|c| format!("return confirm('{c}')"))] { (label) }
        }
    };
    let body = html! {
        h2 { "Merge objects" }
        p { "Rename an object everywhere, e.g. \"Andromeda\" to \"M 31\"." }
        form method="post" action="/batch/merge" {
            p {
                "From " select name="from" { @for o in &objects { option { (o) } } }
                " to " input type="text" name="to" size="30" required;
            }
            label class="line" { input type="checkbox" name="headers" value="1" checked;
                " Also rewrite OBJECT in the FITS headers" }
            label class="line" { input type="checkbox" name="refile" value="1" checked;
                " Also rename and re-file the files" }
            p { button { "Merge" } }
        }
        h2 { "Repository maintenance" }
        form method="post" action="/batch/run" class="toolbar" {
            (run("verify", "Verify files", "Check every catalogued file still exists", None))
            (run("verify_hash", "Verify checksums", "Re-hash every file (slower)", None))
            (run("forget", "Forget missing files", "Remove catalogue entries whose file is gone", None))
            (run("empty_dirs", "Remove empty folders", "Under the repository", None))
            (run("regenerate", "Regenerate catalogue", "Rebuild the catalogue by rescanning the repository",
                Some("Rebuild the whole catalogue from the files in the repository? Sessions are removed.")))
        }
        h2 { "Folder layout" }
        p { "Files filed by an older version may sit in folders without the object's name, in Seestar serial-number folders, or under a renamed stacked result." }
        form method="post" action="/batch/run" class="toolbar" {
            (run("layout_check", "Check folders", "Count the files under an older layout", None))
            (run("layout_migrate", "Move them to the current layout", "", None))
        }
        h2 { "Clean up telescope previews" }
        p { "Delete JPG/PNG previews and empty Thumbnail folders under a folder (e.g. an old backup). FITS and JSON files are kept." }
        form method="post" action="/batch/clean" class="toolbar" {
            (folder_input("clean_dir", "dir", ""))
            button name="mode" value="preview" { "Preview" }
            button class="danger" name="mode" value="delete"
                onclick="return confirm('Delete the preview images under this folder?')" { "Delete previews" }
        }
    };
    Ok(page(&app, "/batch", false, body))
}

#[derive(Deserialize, Default)]
#[serde(default)]
struct MergeForm {
    from: String,
    to: String,
    headers: Option<String>,
    refile: Option<String>,
}

async fn batch_merge(State(app): State<App>, Form(f): Form<MergeForm>) -> Redirect {
    let (from, to) = (f.from, f.to.trim().to_string());
    if from.is_empty() || to.is_empty() {
        app.jobs
            .note(true, "Merge objects: both names are needed".into());
        return Redirect::to("/batch");
    }
    let opts = EditOptions {
        update_headers: ticked(&f.headers),
        refile: ticked(&f.refile),
    };
    app.jobs.spawn("Merge objects", move |conn, cfg, p| {
        let before = db::files_where(conn, "fitsFileObject=?1", &[&from])?;
        let r = batch::merge_objects(conn, cfg, &from, &to, opts, p)?;
        // Say where the files went: the old folder is gone once it is empty.
        let dups: std::collections::HashSet<String> = batch::duplicate_groups(conn)?
            .into_iter()
            .flatten()
            .map(|f| f.id)
            .collect();
        let mut folders = std::collections::BTreeSet::new();
        let mut copies = 0;
        for old in &before {
            let Some(new) = db::file_by_id(conn, &old.id)? else {
                continue;
            };
            if new.name != old.name {
                log::info!("moved: {} -> {}", old.name, new.name);
                if let Some(dir) = Path::new(&new.name).parent() {
                    folders.insert(dir.display().to_string());
                }
            }
            copies += usize::from(dups.contains(&new.id));
        }
        let mut summary = edit_summary(&r);
        match folders.len() {
            0 => {}
            1 => summary.push_str(&format!(" to {}", folders.first().unwrap())),
            n => summary.push_str(&format!(" to {n} folders (see Log)")),
        }
        if copies > 0 {
            summary.push_str(&format!(
                "; {copies} are copies of files already catalogued (kept, see Duplicates)"
            ));
        }
        Ok(summary)
    });
    Redirect::to("/batch")
}

#[derive(Deserialize)]
struct RunForm {
    action: String,
}

async fn batch_run(State(app): State<App>, Form(f): Form<RunForm>) -> Redirect {
    let jobs = &app.jobs;
    match f.action.as_str() {
        "verify" => jobs.spawn_read("Verify", |conn, _, p| {
            let r = batch::verify(conn, false, p)?;
            for f in &r.missing {
                log::warn!("missing: {}", f.name);
            }
            Ok(format!(
                "{} checked, {} missing",
                r.checked,
                r.missing.len()
            ))
        }),
        "verify_hash" => jobs.spawn_read("Verify checksums", |conn, _, p| {
            let r = batch::verify(conn, true, p)?;
            for f in &r.missing {
                log::warn!("missing: {}", f.name);
            }
            for f in &r.mismatched {
                log::warn!("changed: {}", f.name);
            }
            Ok(format!(
                "{} checked, {} missing, {} changed",
                r.checked,
                r.missing.len(),
                r.mismatched.len()
            ))
        }),
        "forget" => jobs.spawn("Forget missing", |conn, _, p| {
            Ok(format!(
                "{} entries removed",
                batch::remove_missing(conn, p)?
            ))
        }),
        // Queued with the writers: a load's new folder is empty until its file arrives.
        "empty_dirs" => jobs.spawn("Remove empty folders", |_, cfg, _| {
            Ok(format!(
                "{} empty folders removed",
                batch::remove_empty_dirs(&cfg.repo)
            ))
        }),
        "regenerate" => jobs.spawn("Regenerate", |conn, cfg, p| {
            Ok(batch::regenerate(conn, cfg, p)?.summary())
        }),
        "layout_check" => jobs.spawn_read("Check folders", |conn, cfg, _| {
            Ok(format!(
                "{} files are filed under an older folder layout",
                batch::layout_plan(conn, cfg)?.len()
            ))
        }),
        "layout_migrate" => jobs.spawn("Update folders", |conn, cfg, p| {
            let r = batch::migrate_layout(conn, cfg, false, p)?;
            for (f, e) in &r.errors {
                log::warn!("Not moved: {} ({e})", f.display());
            }
            Ok(format!(
                "{} files moved to the current layout{}",
                r.moved.len(),
                if r.errors.is_empty() {
                    String::new()
                } else {
                    format!(", {} not moved (see Log)", r.errors.len())
                }
            ))
        }),
        other => jobs.note(true, format!("Unknown action {other}")),
    }
    Redirect::to("/batch")
}

#[derive(Deserialize)]
struct CleanForm {
    dir: String,
    mode: String,
}

async fn batch_clean(
    State(app): State<App>,
    Form(f): Form<CleanForm>,
) -> Result<Redirect, AppError> {
    let a = app.clone();
    blocking(move || {
        let dir = PathBuf::from(f.dir.trim());
        if f.dir.trim().is_empty() || !dir.is_dir() {
            a.jobs.note(
                true,
                format!("Clean previews: {} is not a folder", dir.display()),
            );
            return Ok(());
        }
        let dry_run = f.mode != "delete";
        // It deletes every JPG and PNG, and the picker's root (or a folder
        // holding it) is often a whole share. Require a strict subfolder of root.
        let real = |p: &Path| p.canonicalize().unwrap_or_else(|_| p.to_path_buf());
        let root = real(&a.root);
        let target = real(&dir);
        if !dry_run && (!target.starts_with(&root) || target == root) {
            a.jobs.note(
                true,
                format!(
                    "Clean previews: choose a folder inside {}",
                    a.root.display()
                ),
            );
            return Ok(());
        }
        a.jobs.submit(
            "Clean previews",
            !dry_run,
            Box::new(move |_, _, _| {
                let (files, bytes) = batch::clean_previews(&dir, dry_run)?;
                Ok(if dry_run {
                    format!(
                        "{} preview files ({}) would be deleted",
                        files.len(),
                        util::human_size(bytes)
                    )
                } else {
                    format!(
                        "{} files deleted, {} freed",
                        files.len(),
                        util::human_size(bytes)
                    )
                })
            }),
        );
        Ok(())
    })
    .await?;
    Ok(Redirect::to("/batch"))
}

// -------------------------------------------------------------- Duplicates

async fn duplicates(State(app): State<App>) -> Page {
    let a = app.clone();
    let groups = blocking(move || batch::duplicate_groups(&a.conn()?)).await?;
    let extra: usize = groups.iter().map(|g| g.len() - 1).sum();
    let body = html! {
        div class="toolbar" {
            span { (groups.len()) " groups of identical files (same SHA-256)" }
            @if !groups.is_empty() {
                form method="post" action="/duplicates/remove" {
                    button class="danger"
                        onclick={"return confirm('Delete " (extra) " duplicate files from disk, keeping one copy of each?')"}
                        { "Delete duplicates, keep one of each" }
                }
            }
        }
        @for g in &groups {
            details {
                summary { (g.len()) " × " (g[0].file_name()) }
                @for (i, f) in g.iter().enumerate() {
                    div { @if i == 0 { "keep " } @else { span class="failed" { "delete " } } (f.name) }
                }
            }
        }
    };
    Ok(page(&app, "/duplicates", true, body))
}

async fn duplicates_remove(State(app): State<App>) -> Redirect {
    app.jobs.spawn("Remove duplicates", |conn, _, _| {
        let (n, b) = batch::remove_duplicates(conn)?;
        let mut summary = format!("{n} files removed, {} freed", util::human_size(b));
        // Copies that turned out to differ from the kept file are left alone.
        let left: usize = batch::duplicate_groups(conn)?
            .iter()
            .map(|g| g.len() - 1)
            .sum();
        if left > 0 {
            summary.push_str(&format!(", {left} not removed (see Log)"));
        }
        Ok(summary)
    });
    Redirect::to("/duplicates")
}

// ---------------------------------------------------------------- Mappings

async fn mappings(State(app): State<App>) -> Page {
    let a = app.clone();
    let list = blocking(move || db::mappings(&a.conn()?)).await?;
    let body = html! {
        p { "Header values are rewritten on import. Leave \"current value\" empty to fill in a missing or Unknown value." }
        form method="post" action="/mappings/add" class="toolbar" {
            select name="card" {
                @for c in ["TELESCOP", "INSTRUME", "OBSERVER", "OBJECT", "FILTER", "NOTES"] { option { (c) } }
            }
            input type="text" name="current" placeholder="current value";
            "→"
            input type="text" name="replace" placeholder="replacement" required;
            button { "Add" }
        }
        div class="scroll" { table style="width: auto" {
            tbody {
                @for m in &list {
                    tr {
                        td { (m.card) }
                        td { (m.current.as_deref().unwrap_or("(missing / Unknown)")) }
                        td { "→ " (opt(&m.replace)) }
                        td { form method="post" action="/mappings/remove" {
                            input type="hidden" name="id" value=(m.id);
                            button title="Remove" { "✖" }
                        } }
                    }
                }
            }
        } }
    };
    Ok(page(&app, "/mappings", false, body))
}

#[derive(Deserialize)]
struct MappingForm {
    card: String,
    current: String,
    replace: String,
}

async fn mappings_add(
    State(app): State<App>,
    Form(f): Form<MappingForm>,
) -> Result<Redirect, AppError> {
    if !f.replace.trim().is_empty() {
        let a = app.clone();
        blocking(move || db::add_mapping(&a.conn()?, &f.card, &f.current, f.replace.trim()))
            .await?;
    }
    Ok(Redirect::to("/mappings"))
}

#[derive(Deserialize)]
struct MappingId {
    id: i64,
}

async fn mappings_remove(
    State(app): State<App>,
    Form(f): Form<MappingId>,
) -> Result<Redirect, AppError> {
    let a = app.clone();
    blocking(move || db::remove_mapping(&a.conn()?, f.id)).await?;
    Ok(Redirect::to("/mappings"))
}

// -------------------------------------------------------------- Statistics

fn bars(title: &str, rows: Vec<(String, f64)>, as_hours: bool) -> Markup {
    let max = rows.iter().map(|r| r.1).fold(0.0, f64::max).max(1e-9);
    html! {
        h2 { (title) }
        div class="bars" {
            @for (label, v) in &rows {
                span class="name" title=(label) { (label) }
                div { div class="bar" style={"width: " (format!("{:.1}", v / max * 100.0)) "%"} {} }
                span { @if as_hours { (stats::hours(*v)) } @else { (format!("{v:.0}")) } }
            }
        }
    }
}

/// Names shown as one on the Statistics page, until the user sets their own.
const STATS_NAMES: &str = "\
DWARFIII = DWARF 3
TELE = DWARF 3
Duo-Band = Duo-Band / LP
LP = Duo-Band / LP
Astro = Astro / IRCUT
IRCUT = Astro / IRCUT
";

/// When the nightly load runs: "HH:MM" in a file beside the catalogue, no
/// file when it is off.
fn nightly_path(app: &App) -> PathBuf {
    app.db_path.with_file_name("nightly.txt")
}

fn parse_time(text: &str) -> Option<(u32, u32)> {
    let (h, m) = text.trim().split_once(':')?;
    let (h, m) = (h.parse().ok()?, m.parse().ok()?);
    (h < 24 && m < 60).then_some((h, m))
}

/// Hour and minute of the nightly load, None when it is off.
pub fn nightly_time(app: &App) -> Option<(u32, u32)> {
    parse_time(&std::fs::read_to_string(nightly_path(app)).ok()?)
}

fn stats_names_path(app: &App) -> PathBuf {
    app.db_path.with_file_name("stats-names.txt")
}

fn stats_names_text(app: &App) -> String {
    std::fs::read_to_string(stats_names_path(app)).unwrap_or_else(|_| STATS_NAMES.into())
}

/// "name as catalogued = name to show" pairs for the Statistics page.
fn stats_names(app: &App) -> Vec<(String, String)> {
    stats_names_text(app)
        .lines()
        .filter_map(|l| l.split_once('='))
        .map(|(a, b)| (names::key(a), b.trim().to_string()))
        .filter(|(a, b)| !a.is_empty() && !b.is_empty())
        .collect()
}

/// Add up the rows whose names are the same thing, largest first. Names are
/// compared without case, spaces, dashes or underscores.
fn merge_names(rows: Vec<(String, f64)>, same: &[(String, String)]) -> Vec<(String, f64)> {
    let mut out: Vec<(String, f64)> = Vec::new();
    for (name, v) in rows {
        let key = names::key(&name);
        let name = same
            .iter()
            .find(|(a, _)| *a == key)
            .map_or(name, |(_, b)| b.clone());
        match out
            .iter_mut()
            .find(|(n, _)| names::key(n) == names::key(&name))
        {
            Some(row) => row.1 += v,
            None => out.push((name, v)),
        }
    }
    out.sort_by(|a, b| b.1.total_cmp(&a.1));
    out
}

fn write_atomic(path: &Path, data: &[u8]) -> std::io::Result<()> {
    use std::io::Write;
    use std::sync::atomic::{AtomicU64, Ordering};
    static SEQ: AtomicU64 = AtomicU64::new(0);
    let seq = SEQ.fetch_add(1, Ordering::Relaxed);
    let name = path.file_name().and_then(|n| n.to_str()).unwrap_or("tmp");
    let tmp = path.with_file_name(format!(".{name}.tmp.{}.{seq}", std::process::id()));
    let mut f = std::fs::File::create(&tmp)?;
    if let Err(e) = f.write_all(data).and_then(|()| f.sync_all()) {
        let _ = std::fs::remove_file(&tmp);
        return Err(e);
    }
    drop(f);
    if let Err(e) = std::fs::rename(&tmp, path) {
        let _ = std::fs::remove_file(&tmp);
        return Err(e);
    }
    Ok(())
}

/// The last statistics shown, kept so the page appears at once.
fn stats_saved_path(app: &App) -> PathBuf {
    app.db_path.with_file_name("stats.html")
}

/// The statistics as last calculated, with a note that they are being
/// recalculated; the fresh ones replace them when ready.
async fn stats_page(State(app): State<App>) -> Markup {
    let saved = tokio::fs::read_to_string(stats_saved_path(&app)).await.ok();
    let body = html! {
        // The page frame's own hx-select and hx-target would be inherited.
        div id="stats" hx-get="/stats/fresh" hx-trigger="load" hx-target="this" hx-select="#stats"
            hx-swap="outerHTML" {
            p class="muted" {
                span class="spinner" {}
                @if saved.is_some() { " Recalculating; these are the numbers from last time." }
                @else { " Calculating…" }
            }
            @if let Some(old) = &saved { (maud::PreEscaped(old)) }
        }
    };
    page(&app, "/stats", true, body)
}

async fn stats_fresh(State(app): State<App>) -> Page {
    let a = app.clone();
    let body = blocking(move || {
        let s = stats::compute(&a.conn()?)?;
        let cfg = a.cfg();
        // The panels of a mosaic are one object here.
        let mut objects: Vec<(String, usize, f64)> = Vec::new();
        for (o, n, e) in &s.by_object {
            let o = names::mosaic(o).0;
            match objects.iter_mut().find(|(name, _, _)| *name == o) {
                Some(row) => {
                    row.1 += n;
                    row.2 += e;
                }
                None => objects.push((o, *n, *e)),
            }
        }
        objects.sort_by(|a, b| b.2.total_cmp(&a.2));
        let by_object: Vec<(String, f64)> = objects
            .iter()
            .map(|(o, n, e)| {
                let label = match names::common_name(o, &cfg.object_names) {
                    Some(name) => format!("{o} {name} ({n})"),
                    None => format!("{o} ({n})"),
                };
                (label, *e)
            })
            .collect();
        // Names that mean the same thing are added up; the files keep theirs.
        let same = stats_names(&a);
        let count = |v: &[(String, usize)]| {
            let rows: Vec<(String, f64)> = v.iter().map(|(t, n)| (t.clone(), *n as f64)).collect();
            merge_names(rows, &same)
        };
        let body = html! {
            div class="grid" {
                strong { "Files" }
                span { (s.total_files) " (" (s.light_files) " lights, " (s.calibration_files) " calibration)" }
                strong { "Size on disk" } span { (util::human_size(s.total_bytes)) }
                strong { "Sessions" } span { (s.sessions) }
                strong { "Date range" } span { (opt(&s.first_date)) " → " (opt(&s.last_date)) }
                strong { "Total integration" } span { (stats::hours(s.by_object.iter().map(|o| o.2).sum())) }
            }
            div class="columns" {
                div { (bars("Integration by object", by_object, true)) }
                div {
                    (bars("Integration by filter", merge_names(s.by_filter.clone(), &same), true))
                    (bars("Frames by telescope", count(&s.by_telescope), false))
                    (bars("Frames by camera", count(&s.by_instrument), false))
                }
            }
        };
        if let Err(e) = write_atomic(&stats_saved_path(&a), body.0.as_bytes()) {
            log::warn!("Statistics not saved: {e}");
        }
        Ok(body)
    })
    .await?;
    Ok(html! { div id="stats" { (body) } })
}

// ---------------------------------------------------------------- Settings

async fn settings(State(app): State<App>) -> Page {
    let a = app.clone();
    let (c, nicknames, nightly, stats_names) = blocking(move || {
        let c = a.cfg_saved();
        let nicknames: String = a
            .conn()
            .map(|conn| nick::load(&conn))
            .unwrap_or_default()
            .iter()
            .map(|(o, n)| format!("{o} = {n}\n"))
            .collect();
        let nightly = nightly_time(&a);
        let stats_names = stats_names_text(&a);
        Ok((c, nicknames, nightly, stats_names))
    })
    .await?;
    let object_names: String = c
        .object_names
        .iter()
        .map(|(o, n)| format!("{o} = {n}\n"))
        .collect();
    let at = nightly.unwrap_or((2, 0));
    let body = html! {
        form method="post" action="/settings" {
            div class="grid" {
                label title="Where organised files are kept" { "Repository" }
                div { (folder_input("cfg_repo", "repo", &c.repo.to_string_lossy())) }
                label title="Default folder for Load" { "Incoming folder" }
                div { (folder_input("cfg_source", "source", &c.source.to_string_lossy())) }
                label title="Files that are still being copied are waited for" { "Nightly load" }
                label { input type="checkbox" name="nightly" value="1" checked[nightly.is_some()];
                    " Move the incoming folder into the repository every night at "
                    input type="time" name="nightly_time" value=(format!("{:02}:{:02}", at.0, at.1)); }
                label { "Save fixed headers" }
                label { input type="checkbox" name="save_modified_headers" value="1"
                    checked[c.save_modified_headers];
                    " Write normalised headers into the filed FITS files" }
                label { "Name conflicts" }
                select name="on_conflict" {
                    @for v in OnConflict::ALL {
                        option value=(v.key()) selected[v == c.on_conflict] { (v.label()) }
                    }
                }
                label { "Object names" }
                div {
                    p class="muted" { "Well-known objects get their common name in the folder name, e.g. Light/M_76_Barbell_Nebula. Add names here, or change a built-in one, one per line as \"M 76 = Barbell Nebula\". Leave the name empty to use just the catalogue number." }
                    textarea name="object_names" rows="8" cols="50" { (object_names) }
                }
                label { "Nicknames" }
                div {
                    p class="muted" { "Names you gave objects yourself. They are picked up from the folder you load and the pictures in it (\"C 7 Spiral Galaxy\"), for objects that have no name above or built in, and are kept in the catalogue. Correct them here; to stop using one, add the object with an empty name (\"C 7 =\") to the object names above." }
                    textarea name="nicknames" rows="8" cols="50" { (nicknames) }
                    // What the page showed: a load may learn more before it is saved.
                    input type="hidden" name="nicknames_shown" value=(nicknames);
                    p class="muted" { "After saving, use Batch > Folder layout to rename existing folders." }
                }
                label { "Statistics names" }
                div {
                    p class="muted" { "Telescope, camera and filter names that are the same thing are added up on the Statistics page, one per line as \"DWARFIII = DWARF 3\". Only the page changes: the files and the catalogue keep their names." }
                    textarea name="stats_names" rows="8" cols="50" { (stats_names) }
                }
            }
            p { button { "Save settings" } }
        }
        p class="muted" { "Config file: " (c.path.display()) br; "Database: " (app.db_path.display()) }
    };
    Ok(page(&app, "/settings", false, body))
}

#[derive(Deserialize, Default)]
#[serde(default)]
struct SettingsForm {
    repo: String,
    source: String,
    save_modified_headers: Option<String>,
    on_conflict: String,
    nightly: Option<String>,
    nightly_time: String,
    object_names: String,
    nicknames: String,
    nicknames_shown: Vec<String>,
    stats_names: String,
}

async fn settings_save(
    State(app): State<App>,
    Form(f): Form<SettingsForm>,
) -> Result<Redirect, AppError> {
    let a = app.clone();
    blocking(move || {
        let mut c = a.cfg_saved();
        c.repo = PathBuf::from(f.repo.trim());
        c.source = PathBuf::from(f.source.trim());
        if c.repo.as_os_str().is_empty() {
            a.jobs.note(
                true,
                "Settings not saved: repository folder is required".into(),
            );
            return Ok(());
        }
        c.save_modified_headers = ticked(&f.save_modified_headers);
        c.on_conflict = OnConflict::parse(&f.on_conflict).unwrap_or(c.on_conflict);
        let pairs = |text: &str| -> Vec<(String, String)> {
            text.lines()
                .filter_map(|l| l.split_once('='))
                .map(|(o, n)| (o.trim().to_string(), n.trim().to_string()))
                .filter(|(o, _)| !o.is_empty())
                .collect()
        };
        c.object_names = pairs(&f.object_names).into_iter().collect();
        let nicknames: Vec<_> = pairs(&f.nicknames)
            .into_iter()
            .filter(|(_, n)| !n.is_empty())
            .collect();
        let nightly = ticked(&f.nightly).then(|| parse_time(&f.nightly_time));
        if nightly == Some(None) {
            a.jobs.note(
                true,
                "Settings not saved: the nightly load needs a time".into(),
            );
            return Ok(());
        }
        // Nicknames left as the page showed them are not written back: a load
        // may have learned more since.
        let lines = |s: &str| s.replace('\r', "").trim().to_string();
        let edited = f
            .nicknames_shown
            .first()
            .is_none_or(|shown| lines(shown) != lines(&f.nicknames));
        if let Err(e) = c.save() {
            a.jobs.note(true, format!("Could not save settings: {e:#}"));
            return Ok(());
        }
        // The file is written, so the program follows it whatever fails below.
        *a.cfg.write().unwrap() = c;
        let mut errs = Vec::new();
        if edited {
            if let Err(e) = a
                .conn()
                .and_then(|mut conn| Ok(nick::replace(&mut conn, &nicknames)?))
            {
                errs.push(format!("{e:#}"));
            }
        }
        let text = f.stats_names.replace("\r\n", "\n");
        if let Err(e) = write_atomic(&stats_names_path(&a), text.as_bytes()) {
            errs.push(format!("{e}"));
        }
        match nightly {
            Some(Some((h, m))) => {
                if let Err(e) =
                    write_atomic(&nightly_path(&a), format!("{h:02}:{m:02}\n").as_bytes())
                {
                    errs.push(format!("{e}"));
                }
            }
            _ => match std::fs::remove_file(nightly_path(&a)) {
                Ok(()) => {}
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                Err(e) => errs.push(format!("{e}")),
            },
        }
        if errs.is_empty() {
            a.jobs.note(false, "Settings saved".into());
        } else {
            a.jobs
                .note(true, format!("Settings saved, except: {}", errs.join("; ")));
        }
        Ok(())
    })
    .await?;
    Ok(Redirect::to("/settings"))
}

// --------------------------------------------------------------------- Log

fn log_text() -> String {
    let lines = logging::recent();
    lines[lines.len().saturating_sub(LOG_LINES)..].join("\n")
}

async fn log_page(State(app): State<App>) -> Markup {
    let body = html! {
        div class="toolbar" {
            form method="post" action="/log/clear" { button { "Clear" } }
            span class="muted" { "The latest " (LOG_LINES) " lines, newest last." }
        }
        pre class="log" hx-get="/log/lines" hx-trigger="every 2s" { (log_text()) }
    };
    page(&app, "/log", false, body)
}

async fn log_lines() -> Markup {
    html! { (log_text()) }
}

async fn log_clear() -> Redirect {
    logging::clear();
    Redirect::to("/log")
}

// -------------------------------------------------------------------- Jobs

#[derive(Deserialize, Default)]
#[serde(default)]
struct JobsQuery {
    gen: Option<u64>,
}

async fn jobs(State(app): State<App>, Query(q): Query<JobsQuery>) -> Response {
    let snapshot = app.jobs.snapshot();
    if q.gen == Some(snapshot.generation)
        && snapshot.running.is_empty()
        && snapshot.queued.is_empty()
    {
        return StatusCode::NO_CONTENT.into_response();
    }
    let panel = jobs_panel(&snapshot);
    if q.gen.is_some_and(|g| g != snapshot.generation) {
        ([("HX-Trigger", "refresh")], panel).into_response()
    } else {
        panel.into_response()
    }
}

#[derive(Deserialize)]
struct JobName {
    name: String,
}

async fn jobs_cancel(
    State(app): State<App>,
    headers: axum::http::HeaderMap,
    Form(f): Form<JobName>,
) -> Redirect {
    app.jobs.cancel(&f.name);
    // Back to the page the button was on (same-origin relative paths only).
    let back = headers
        .get(header::REFERER)
        .and_then(|v| v.to_str().ok())
        .and_then(|r| r.split_once("://"))
        .and_then(|(_, rest)| rest.find('/').map(|i| &rest[i..]))
        .filter(|p| p.starts_with('/') && !p.starts_with("//") && !p.starts_with("/\\"))
        .map(str::to_string)
        .unwrap_or_else(|| "/images".into());
    Redirect::to(&back)
}

// ----------------------------------------------------------- Folder picker

#[derive(Deserialize, Default)]
#[serde(default)]
struct BrowseQuery {
    target: String,
    path: String,
}

fn url_encode(s: &str) -> String {
    s.bytes()
        .map(|b| match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' | b'/' => {
                (b as char).to_string()
            }
            _ => format!("%{b:02X}"),
        })
        .collect()
}

/// The folders inside one folder, never above the picker's root.
async fn browse(State(app): State<App>, Query(q): Query<BrowseQuery>) -> Page {
    let target: String = q
        .target
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || *c == '_')
        .collect();
    let a = app.clone();
    let (root, dir, subdirs) = blocking(move || {
        let root = a.root.canonicalize().unwrap_or_else(|_| a.root.clone());
        let dir = Path::new(q.path.trim())
            .canonicalize()
            .ok()
            .filter(|p| p.is_dir() && p.starts_with(&root))
            .unwrap_or_else(|| root.clone());
        let mut subdirs: Vec<String> = std::fs::read_dir(&dir)?
            .filter_map(|e| e.ok())
            .filter(|e| e.path().is_dir())
            .map(|e| e.file_name().to_string_lossy().into_owned())
            // Hidden folders and the NAS's own (@eaDir, #recycle).
            .filter(|n| !n.starts_with(['.', '@', '#']))
            .collect();
        subdirs.sort_by_key(|n| n.to_lowercase());
        Ok((root, dir, subdirs))
    })
    .await?;
    let link = |p: &Path| {
        format!(
            "/browse?target={target}&path={}",
            url_encode(&p.to_string_lossy())
        )
    };
    Ok(html! {
        p { strong { (dir.display()) } }
        div class="dirs" {
            @if dir != root {
                @if let Some(up) = dir.parent() {
                    button type="button" hx-get=(link(up)) hx-target="#browse-body" { "↑ Up" }
                }
            }
            @for name in &subdirs {
                button type="button" hx-get=(link(&dir.join(name))) hx-target="#browse-body" { (name) }
            }
            @if subdirs.is_empty() { p class="muted" { "No folders in here." } }
        }
        button type="button" data-target=(target) data-path=(dir.to_string_lossy())
            onclick="pick(this.dataset.target, this.dataset.path)" { "Choose this folder" }
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn statistics_add_up_names_that_are_the_same() {
        let same: Vec<(String, String)> = STATS_NAMES
            .lines()
            .filter_map(|l| l.split_once('='))
            .map(|(a, b)| (names::key(a), b.trim().to_string()))
            .collect();
        let rows = vec![
            ("DWARFIII".to_string(), 291.0),
            ("Seestar S50".to_string(), 500.0),
            ("DWARF 3".to_string(), 731.0),
            ("Dwarf_3".to_string(), 1.0),
        ];
        assert_eq!(
            merge_names(rows, &same),
            vec![
                ("DWARF 3".to_string(), 1023.0),
                ("Seestar S50".to_string(), 500.0)
            ]
        );
        let filters = vec![("LP".to_string(), 10.0), ("Duo-Band".to_string(), 5.0)];
        assert_eq!(
            merge_names(filters, &same),
            vec![("Duo-Band / LP".to_string(), 15.0)]
        );
    }
}
