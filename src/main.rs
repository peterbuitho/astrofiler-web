//! AstroFiler web interface: the AstroFiler catalogue and file management,
//! served to a browser from the machine that holds the files.

mod filter;
mod jobs;
mod nightly;
mod pages;
mod pictures;
mod ui;

use anyhow::{Context, Result};
use astrofiler::config::Config;
use astrofiler::{db, logging};
use axum::extract::{Request, State};
use axum::http::{header, Method, StatusCode};
use axum::middleware::{self, Next};
use axum::response::{IntoResponse, Response};
use base64::Engine;
use jobs::Jobs;
use std::path::PathBuf;
use std::sync::{Arc, RwLock};

pub struct AppState {
    pub cfg: Arc<RwLock<Config>>,
    pub db_path: PathBuf,
    pub jobs: Jobs,
    /// Folder the folder picker starts in and can't leave.
    pub root: PathBuf,
    /// The same folder as the desktop sees it (e.g. the mounted share), so
    /// copied paths open there.
    pub desktop_root: Option<String>,
    pub password: Option<String>,
}

pub type App = Arc<AppState>;

impl AppState {
    pub fn new(cfg: Config) -> App {
        let db_path = cfg.database_path();
        let cfg = Arc::new(RwLock::new(cfg));
        let env = |k: &str| std::env::var(k).ok().filter(|v| !v.is_empty());
        Arc::new(AppState {
            jobs: Jobs::new(cfg.clone(), db_path.clone()),
            cfg,
            db_path,
            root: env("ASTROFILER_WEB_ROOT").map_or_else(|| PathBuf::from("/"), PathBuf::from),
            desktop_root: env("ASTROFILER_WEB_DESKTOP_ROOT"),
            password: env("ASTROFILER_WEB_PASSWORD"),
        })
    }

    /// The settings, with the nicknames from the catalogue among the object
    /// names.
    pub fn cfg(&self) -> Config {
        let mut cfg = self.cfg_saved();
        let flags = rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY;
        if let Ok(conn) = rusqlite::Connection::open_with_flags(&self.db_path, flags) {
            astrofiler::nick::merge(&mut cfg, astrofiler::nick::load(&conn));
        }
        cfg
    }

    /// The settings as they are in the settings file.
    pub fn cfg_saved(&self) -> Config {
        self.cfg.read().unwrap().clone()
    }

    pub fn conn(&self) -> Result<rusqlite::Connection> {
        db::open(&self.db_path)
    }

    /// A path of this machine as the desktop sees it.
    pub fn desktop_path(&self, path: &str) -> String {
        let root = self.root.to_string_lossy();
        match (
            &self.desktop_root,
            path.strip_prefix(root.trim_end_matches('/')),
        ) {
            (Some(d), Some(rest)) if rest.is_empty() || rest.starts_with('/') => {
                format!("{}{rest}", d.trim_end_matches('/'))
            }
            _ => path.to_string(),
        }
    }
}

/// Any error becomes a plain "500" page with its text.
pub struct AppError(anyhow::Error);

impl IntoResponse for AppError {
    fn into_response(self) -> Response {
        log::error!("request failed: {:#}", self.0);
        (StatusCode::INTERNAL_SERVER_ERROR, format!("{:#}", self.0)).into_response()
    }
}

impl<E: Into<anyhow::Error>> From<E> for AppError {
    fn from(e: E) -> Self {
        AppError(e.into())
    }
}

/// Run catalogue or file work off the async threads.
pub async fn blocking<T, F>(f: F) -> Result<T, AppError>
where
    F: FnOnce() -> Result<T> + Send + 'static,
    T: Send + 'static,
{
    Ok(tokio::task::spawn_blocking(f).await??)
}

fn with_security_headers(mut res: Response) -> Response {
    let h = res.headers_mut();
    h.insert(
        header::X_FRAME_OPTIONS,
        header::HeaderValue::from_static("DENY"),
    );
    h.insert(
        header::CONTENT_SECURITY_POLICY,
        header::HeaderValue::from_static("frame-ancestors 'none'"),
    );
    h.insert(
        header::X_CONTENT_TYPE_OPTIONS,
        header::HeaderValue::from_static("nosniff"),
    );
    h.insert(
        header::REFERRER_POLICY,
        header::HeaderValue::from_static("same-origin"),
    );
    res
}

fn url_authority(url: &str) -> Option<(&str, &str)> {
    let (scheme, rest) = url.split_once("://")?;
    let end = rest.find(['/', '?', '#']).unwrap_or(rest.len());
    Some((scheme, &rest[..end]))
}

fn strip_default_port<'a>(scheme: &str, authority: &'a str) -> &'a str {
    if scheme.eq_ignore_ascii_case("http") {
        authority.strip_suffix(":80").unwrap_or(authority)
    } else if scheme.eq_ignore_ascii_case("https") {
        authority.strip_suffix(":443").unwrap_or(authority)
    } else {
        authority
    }
}

fn same_origin_host(url: &str, host: &str) -> bool {
    let Some((scheme, authority)) = url_authority(url) else {
        return false;
    };
    strip_default_port(scheme, authority).eq_ignore_ascii_case(strip_default_port(scheme, host))
}

/// A form posted by a page of another site. The browser would send it with
/// the password, and the pages can delete files.
fn cross_site(req: &Request) -> bool {
    if req.method() != Method::POST {
        return false;
    }
    let h = |k: header::HeaderName| req.headers().get(k).and_then(|v| v.to_str().ok());
    let sfs = req
        .headers()
        .get("sec-fetch-site")
        .and_then(|v| v.to_str().ok());
    if sfs.is_some_and(|v| v.eq_ignore_ascii_case("cross-site")) {
        return true;
    }
    let host = h(header::HOST);
    if let Some(origin) = h(header::ORIGIN) {
        return host.is_none_or(|host| !same_origin_host(origin, host));
    }
    if let (Some(referer), Some(host)) = (h(header::REFERER), host) {
        return !same_origin_host(referer, host);
    }
    false
}

/// Whether the address the browser used is one a home network gives this
/// machine: an IP address, a plain name ("nas") or a ".local" one. Another
/// site's own name can be pointed at this machine, and then passes for it.
fn home_name(host: &str) -> bool {
    if let Some(after_open) = host.strip_prefix('[') {
        let Some((inner, rest)) = after_open.split_once(']') else {
            return false;
        };
        let port_ok = rest.is_empty()
            || rest
                .strip_prefix(':')
                .is_some_and(|p| !p.is_empty() && p.bytes().all(|b| b.is_ascii_digit()));
        if !port_ok {
            return false;
        }
        let ip = match inner.split_once('%') {
            Some((_, "")) => return false,
            Some((ip, _)) => ip,
            None => inner,
        };
        return ip.parse::<std::net::Ipv6Addr>().is_ok();
    }
    let name = host.rsplit_once(':').map_or(host, |(name, port)| {
        if !port.is_empty() && port.bytes().all(|b| b.is_ascii_digit()) {
            name
        } else {
            host
        }
    });
    name.parse::<std::net::Ipv4Addr>().is_ok()
        || (!name.is_empty() && !name.contains('.'))
        || name.to_ascii_lowercase().ends_with(".local")
}

fn eq_ct(a: &[u8], b: &[u8]) -> bool {
    let mut diff = u8::from(a.len() != b.len());
    for i in 0..a.len().max(b.len()) {
        let x = *a.get(i).unwrap_or(&0);
        let y = *b.get(i).unwrap_or(&0);
        diff |= x ^ y;
    }
    std::hint::black_box(diff) == 0
}

/// HTTP basic auth with any user name, when a password is set.
async fn auth(State(app): State<App>, req: Request, next: Next) -> Response {
    if cross_site(&req) {
        return with_security_headers(
            (StatusCode::FORBIDDEN, "Request from another site refused").into_response(),
        );
    }
    let Some(password) = &app.password else {
        let host = req.headers().get(header::HOST);
        if host.is_some_and(|h| !h.to_str().is_ok_and(home_name)) {
            let why = "Set ASTROFILER_WEB_PASSWORD to use AstroFiler under this address";
            return with_security_headers((StatusCode::FORBIDDEN, why).into_response());
        }
        return with_security_headers(next.run(req).await);
    };
    let given = req
        .headers()
        .get(header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.split_once(' '))
        .filter(|(scheme, _)| scheme.eq_ignore_ascii_case("basic"))
        .and_then(|(_, creds)| {
            base64::engine::general_purpose::STANDARD
                .decode(creds.trim())
                .ok()
        })
        .and_then(|v| String::from_utf8(v).ok())
        .and_then(|v| v.split_once(':').map(|(_, p)| p.to_string()));
    if given
        .as_deref()
        .is_some_and(|g| eq_ct(g.as_bytes(), password.as_bytes()))
    {
        return with_security_headers(next.run(req).await);
    }
    with_security_headers(
        (
            StatusCode::UNAUTHORIZED,
            [(header::WWW_AUTHENTICATE, "Basic realm=\"AstroFiler\"")],
            "Password required",
        )
            .into_response(),
    )
}

pub fn router(app: App) -> axum::Router {
    pages::routes()
        .layer(middleware::from_fn_with_state(app.clone(), auth))
        .with_state(app)
}

/// The settings, created on first start from `$ASTROFILER_WEB_REPO` and
/// `$ASTROFILER_WEB_INBOX` when there is no config file yet.
fn load_config() -> Result<Config> {
    let mut cfg = Config::load()?;
    if !cfg.path.exists() {
        let env = |k: &str| std::env::var(k).ok().filter(|v| !v.is_empty());
        if let Some(repo) = env("ASTROFILER_WEB_REPO") {
            cfg.repo = PathBuf::from(repo);
            if let Some(inbox) = env("ASTROFILER_WEB_INBOX") {
                cfg.source = PathBuf::from(inbox);
            }
            cfg.save()?;
        }
    }
    Ok(cfg)
}

async fn shutdown() {
    let mut term = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
        .expect("signal handler");
    tokio::select! {
        _ = tokio::signal::ctrl_c() => {}
        _ = term.recv() => {}
    }
}

fn main() -> Result<()> {
    logging::init(std::env::var("ASTROFILER_WEB_VERBOSE").is_ok(), true);
    // File work reads that many files at once, by default one per core. On a
    // NAS that leaves nothing for the web pages, so cap it (RAYON_NUM_THREADS
    // sets it by hand). Set before spawning the multi-threaded Tokio runtime.
    if std::env::var_os("RAYON_NUM_THREADS").is_none() {
        let cores = std::thread::available_parallelism().map_or(2, |n| n.get());
        std::env::set_var(
            "RAYON_NUM_THREADS",
            cores.saturating_sub(1).clamp(1, 4).to_string(),
        );
    }
    tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()?
        .block_on(serve())
}

async fn serve() -> Result<()> {
    let cfg = load_config()?;
    let app = AppState::new(cfg);
    if let Some(dir) = app.db_path.parent() {
        std::fs::create_dir_all(dir).ok();
    }
    app.conn()
        .with_context(|| format!("opening the catalogue {}", app.db_path.display()))?;
    let addr = std::env::var("ASTROFILER_WEB_LISTEN").unwrap_or_else(|_| "0.0.0.0:8080".into());
    let listener = tokio::net::TcpListener::bind(&addr)
        .await
        .with_context(|| format!("listening on {addr}"))?;
    // Printed as well as logged: the log only shows warnings on stderr.
    let started = format!(
        "AstroFiler web {} on http://{addr}, repository {}, catalogue {}",
        env!("CARGO_PKG_VERSION"),
        app.cfg().repo.display(),
        app.db_path.display()
    );
    println!("{started}");
    log::info!("{started}");
    // The first Images page reads the whole catalogue; read it now, so it
    // comes from memory instead of a cold disk.
    let warm = app.clone();
    tokio::task::spawn_blocking(move || warm.conn().and_then(|c| db::all_files(&c, false)));
    nightly::start(app.clone());
    let jobs = app.jobs.clone();
    axum::serve(listener, router(app))
        .with_graceful_shutdown(shutdown())
        .await?;
    // A task cut off half-way leaves the catalogue disagreeing with the disk.
    jobs.shutdown();
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use astrofiler::fits::{self, Header, ImageShape, OutType, Value};
    use axum::body::Body;
    use axum::http::Request as HttpRequest;
    use tower::ServiceExt;

    fn frame(dir: &std::path::Path, name: &str, object: &str, date: &str) {
        let mut h = Header::default();
        h.set("IMAGETYP", Value::Str("Light".into()));
        h.set("OBJECT", Value::Str(object.into()));
        h.set("DATE-OBS", Value::Str(date.into()));
        h.set("EXPTIME", Value::Float(30.0));
        h.set("TELESCOP", Value::Str("RedCat 51".into()));
        h.set("INSTRUME", Value::Str("ASI2600".into()));
        let shape = ImageShape {
            width: 16,
            height: 8,
            planes: 1,
        };
        let data: Vec<f32> = (0..shape.len()).map(|i| (i + name.len()) as f32).collect();
        std::fs::create_dir_all(dir).unwrap();
        fits::write_image(&dir.join(name), &h, shape, &data, OutType::U16).unwrap();
    }

    fn test_app(tmp: &std::path::Path, password: Option<&str>) -> App {
        let cfg = Config {
            repo: tmp.join("astro/repo"),
            source: tmp.join("astro/inbox"),
            database: Some(tmp.join("t.db")),
            path: tmp.join("astrofiler.ini"),
            ..Default::default()
        };
        let db_path = tmp.join("t.db");
        let cfg = Arc::new(RwLock::new(cfg));
        Arc::new(AppState {
            jobs: Jobs::new(cfg.clone(), db_path.clone()),
            cfg,
            db_path,
            root: tmp.join("astro"),
            desktop_root: Some("/mnt/nas/Astro".into()),
            password: password.map(String::from),
        })
    }

    async fn send(app: &App, req: HttpRequest<Body>) -> (StatusCode, String) {
        let res = router(app.clone()).oneshot(req).await.unwrap();
        let status = res.status();
        let body = axum::body::to_bytes(res.into_body(), usize::MAX)
            .await
            .unwrap();
        (status, String::from_utf8_lossy(&body).into_owned())
    }

    async fn get(app: &App, uri: &str) -> (StatusCode, String) {
        send(app, HttpRequest::get(uri).body(Body::empty()).unwrap()).await
    }

    async fn post(app: &App, uri: &str, form: &str) -> StatusCode {
        let req = HttpRequest::post(uri)
            .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
            .body(Body::from(form.to_string()))
            .unwrap();
        send(app, req).await.0
    }

    /// The Location a POSTed form redirects to.
    async fn location(app: &App, uri: &str, form: &str) -> String {
        let req = HttpRequest::post(uri)
            .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
            .body(Body::from(form.to_string()))
            .unwrap();
        let res = router(app.clone()).oneshot(req).await.unwrap();
        assert_eq!(res.status(), StatusCode::SEE_OTHER);
        res.headers()
            .get(header::LOCATION)
            .unwrap()
            .to_str()
            .unwrap()
            .to_string()
    }

    async fn wait_idle(app: &App) {
        for _ in 0..500 {
            if app.jobs.idle() {
                return;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        panic!("tasks did not finish");
    }

    #[tokio::test]
    async fn load_search_and_delete() {
        let tmp = tempfile::tempdir().unwrap();
        let app = test_app(tmp.path(), None);
        let inbox = tmp.path().join("astro/inbox");
        frame(&inbox, "a.fits", "M 31", "2026-09-01T21:00:00");
        frame(&inbox, "b.fits", "M 31", "2026-09-01T21:01:00");
        frame(&inbox, "c.fits", "M 76", "2026-09-02T21:00:00");

        let form = format!("folder={}&placement=move&on_conflict=skip", inbox.display());
        assert_eq!(post(&app, "/load", &form).await, StatusCode::SEE_OTHER);
        wait_idle(&app).await;
        let files = db::all_files(&app.conn().unwrap(), false).unwrap();
        assert_eq!(files.len(), 3);
        assert!(files.iter().all(|f| f.hash.is_some()));

        // The same frame again: it stays in the folder unless asked to go.
        let again = tmp.path().join("astro/again");
        frame(&again, "a.fits", "M 31", "2026-09-01T21:00:00");
        let form = |extra: &str| {
            format!(
                "folder={}&placement=move&on_conflict=skip{extra}",
                again.display()
            )
        };
        assert_eq!(post(&app, "/load", &form("")).await, StatusCode::SEE_OTHER);
        wait_idle(&app).await;
        assert!(again.join("a.fits").exists());
        // The folder stays while something is in it.
        assert!(again.is_dir());
        assert_eq!(
            post(&app, "/load", &form("&remove_known=1")).await,
            StatusCode::SEE_OTHER
        );
        wait_idle(&app).await;
        assert!(!again.join("a.fits").exists());
        // Nothing left in it: the folder goes too.
        assert!(!again.exists());
        assert_eq!(db::all_files(&app.conn().unwrap(), false).unwrap().len(), 3);

        let (status, rows) = get(&app, "/images/rows?q=m31").await;
        assert_eq!(status, StatusCode::OK);
        assert!(rows.contains("2 files"), "{rows}");
        // Paths are shown as the desktop sees them.
        assert!(
            rows.contains("data-path=\"/mnt/nas/Astro/repo/Light/M_31_Andromeda_Galaxy/"),
            "{rows}"
        );

        // The advanced SQL condition narrows the search; a bad one is reported.
        let (_, rows) = get(&app, "/images/rows?sql=fitsFileObject%20%3D%20%27M%2076%27").await;
        assert!(rows.contains("1 files"), "{rows}");
        let (_, rows) = get(&app, "/images/rows?sql=nonsense%20%3D%20").await;
        assert!(rows.contains("SQL:"), "{rows}");
        let (_, rows) = get(&app, "/images/rows?sql=1%3D1%3B%20DROP%20TABLE%20fitsFile").await;
        assert!(rows.contains("SQL:"), "{rows}");
        assert_eq!(db::all_files(&app.conn().unwrap(), false).unwrap().len(), 3);
        // Grouped: one row per object, its files fetched when it is opened.
        // What narrow screens need: columns they can leave out, help without hover.
        let (_, plain) = get(&app, "/images/rows").await;
        assert!(plain.contains("class=\"c3\"") && plain.contains("class=\"c2 file link\""));
        let (_, images) = get(&app, "/images").await;
        assert!(images.contains("id=\"sqlhelp\""));
        let (_, rows) = get(&app, "/images/rows?group=object").await;
        assert!(rows.contains("3 files in 2 groups"), "{rows}");
        assert!(rows.contains("Total (2 groups)"), "{rows}");
        assert!(!rows.contains("name=\"id\""), "{rows}");
        let (_, rows) = get(&app, "/images/rows?group=object&key=M%2031").await;
        assert_eq!(rows.matches("name=\"id\"").count(), 2, "{rows}");
        let (_, rows) = get(&app, "/images/rows?group=date&key=2026-09-02").await;
        assert_eq!(rows.matches("name=\"id\"").count(), 1, "{rows}");

        // Removing from the catalogue leaves the file on disk.
        let m76 = db::all_files(&app.conn().unwrap(), false)
            .unwrap()
            .into_iter()
            .find(|f| f.object.as_deref() == Some("M 76"))
            .unwrap();
        let body = format!("id={}", m76.id);
        assert_eq!(
            post(&app, "/images/remove", &body).await,
            StatusCode::SEE_OTHER
        );
        wait_idle(&app).await;
        assert_eq!(db::all_files(&app.conn().unwrap(), false).unwrap().len(), 2);
        assert!(std::path::Path::new(&m76.name).exists());

        // Everything the search matches, without ticking rows.
        // Not without the typed confirmation.
        post(&app, "/images/delete", "all=1&q=m31&kind=all").await;
        wait_idle(&app).await;
        assert_eq!(db::all_files(&app.conn().unwrap(), false).unwrap().len(), 2);
        assert_eq!(
            post(
                &app,
                "/images/delete",
                "grp=M%2031&group=object&kind=all&confirm=DELETE"
            )
            .await,
            StatusCode::SEE_OTHER
        );
        wait_idle(&app).await;
        let left = db::all_files(&app.conn().unwrap(), false).unwrap();
        assert!(left.is_empty());
        // Only the file that was removed from the catalogue is still there.
        let on_disk = astrofiler::ingest::collect_files(&tmp.path().join("astro/repo"), &[]);
        assert_eq!(on_disk.len(), 1, "{on_disk:?}");
    }

    #[tokio::test]
    async fn pictures_are_listed_shown_and_never_select_catalogued_files() {
        let tmp = tempfile::tempdir().unwrap();
        let app = test_app(tmp.path(), None);
        let inbox = tmp.path().join("astro/inbox");
        frame(&inbox, "a.fits", "M 31", "2026-09-01T21:00:00");
        let form = format!("folder={}&placement=move&on_conflict=skip", inbox.display());
        post(&app, "/load", &form).await;
        wait_idle(&app).await;
        let repo = tmp.path().join("astro/repo");
        let pic = repo.join("Stacked/M_31/M 31 final.jpg");
        std::fs::create_dir_all(pic.parent().unwrap()).unwrap();
        std::fs::write(&pic, b"\xff\xd8jpeg").unwrap();
        std::fs::write(tmp.path().join("astro/secret.png"), b"png").unwrap();

        let (_, rows) = get(&app, "/images/rows?kind=pictures&q=m31").await;
        assert!(rows.contains("1 pictures"), "{rows}");
        assert!(
            rows.contains("M 31 final.jpg") && rows.contains("id=\"preview\""),
            "{rows}"
        );
        // The FITS frame is not a picture, and the pictures are not in the FITS list.
        assert!(
            !rows.contains("a.fits") && !rows.contains("name=\"id\""),
            "{rows}"
        );
        let (_, rows) = get(&app, "/images/rows").await;
        assert!(
            rows.contains("1 files") && !rows.contains("final.jpg"),
            "{rows}"
        );

        let uri = |p: &std::path::Path| {
            format!(
                "/images/picture?path={}",
                p.to_string_lossy().replace(' ', "%20")
            )
        };
        let res = router(app.clone())
            .oneshot(HttpRequest::get(uri(&pic)).body(Body::empty()).unwrap())
            .await
            .unwrap();
        assert_eq!(res.status(), StatusCode::OK);
        assert_eq!(res.headers()[header::CONTENT_TYPE], "image/jpeg");
        assert!(res.headers()[header::CONTENT_DISPOSITION]
            .to_str()
            .unwrap()
            .starts_with("inline"));
        // Nothing outside the repository folder, and no FITS files.
        let outside = tmp.path().join("astro/secret.png");
        assert_eq!(get(&app, &uri(&outside)).await.0, StatusCode::NOT_FOUND);
        let fits = db::all_files(&app.conn().unwrap(), false).unwrap()[0]
            .name
            .clone();
        assert_eq!(
            get(&app, &uri(std::path::Path::new(&fits))).await.0,
            StatusCode::NOT_FOUND
        );

        // "All matching" while pictures are shown deletes no catalogued file.
        post(&app, "/images/delete", "all=1&kind=pictures&confirm=DELETE").await;
        wait_idle(&app).await;
        assert_eq!(db::all_files(&app.conn().unwrap(), false).unwrap().len(), 1);
        assert!(std::path::Path::new(&fits).exists() && pic.exists());
    }

    #[tokio::test]
    async fn a_dry_run_stays_on_the_load_page() {
        let tmp = tempfile::tempdir().unwrap();
        let app = test_app(tmp.path(), None);
        let inbox = tmp.path().join("astro/inbox");
        frame(&inbox, "a.fits", "M 31", "2026-09-01T21:00:00");
        let form = |extra: &str| {
            format!(
                "folder={}&placement=move&on_conflict=skip{extra}",
                inbox.display()
            )
        };

        // A dry run stays on the Load page and leaves everything in place.
        assert_eq!(location(&app, "/load", &form("&dry_run=1")).await, "/load");
        wait_idle(&app).await;
        assert!(inbox.join("a.fits").exists());
        assert!(db::all_files(&app.conn().unwrap(), false)
            .unwrap()
            .is_empty());

        // A real load goes to the Images page, where the frames now are.
        assert_eq!(location(&app, "/load", &form("")).await, "/images");
        wait_idle(&app).await;
        assert!(!inbox.join("a.fits").exists());
        assert_eq!(db::all_files(&app.conn().unwrap(), false).unwrap().len(), 1);
    }

    #[tokio::test]
    async fn frames_without_a_target_are_named_after_their_folder_when_asked() {
        let tmp = tempfile::tempdir().unwrap();
        let app = test_app(tmp.path(), None);
        let folder = tmp.path().join("astro/inbox/M 66 group Leo Triplet");
        frame(&folder.join("sub"), "a.fits", "X", "2026-03-20T22:04:21");
        let path = folder.join("sub/a.fits");
        let mut h = fits::read_primary_header(&path).unwrap();
        h.remove("OBJECT");
        fits::rewrite_primary_header(&path, &h).unwrap();
        let form = format!(
            "folder={}&placement=move&on_conflict=skip",
            folder.display()
        );
        assert_eq!(post(&app, "/load", &form).await, StatusCode::SEE_OTHER);
        wait_idle(&app).await;
        assert!(db::all_files(&app.conn().unwrap(), false)
            .unwrap()
            .is_empty());
        assert!(path.exists());
        let form = format!("{form}&object_from_folder=1");
        assert_eq!(post(&app, "/load", &form).await, StatusCode::SEE_OTHER);
        wait_idle(&app).await;
        let files = db::all_files(&app.conn().unwrap(), false).unwrap();
        assert_eq!(files.len(), 1);
        assert_eq!(files[0].object.as_deref(), Some("M 66"));
        assert!(!folder.exists());
    }

    #[tokio::test]
    async fn nothing_is_moved_or_deleted_out_of_the_repository_folders() {
        let tmp = tempfile::tempdir().unwrap();
        let app = test_app(tmp.path(), None);
        let inbox = tmp.path().join("astro/inbox");
        frame(&inbox, "a.fits", "M 31", "2026-09-01T21:00:00");
        let form = format!("folder={}&placement=move&on_conflict=skip", inbox.display());
        assert_eq!(post(&app, "/load", &form).await, StatusCode::SEE_OTHER);
        wait_idle(&app).await;
        let files = db::all_files(&app.conn().unwrap(), false).unwrap();
        let filed = std::path::PathBuf::from(&files[0].name);
        assert!(filed.is_file(), "{}", filed.display());
        for dir in [app.cfg().repo.join("Light"), filed.parent().unwrap().into()] {
            let form = format!(
                "folder={}&placement=move&on_conflict=skip&remove_known=1",
                dir.display()
            );
            assert_eq!(post(&app, "/load", &form).await, StatusCode::SEE_OTHER);
            wait_idle(&app).await;
            assert!(filed.is_file());
            let notes = app.jobs.snapshot().notes;
            assert!(
                notes[0].0 && notes[0].1.contains("Light folder"),
                "{notes:?}"
            );
        }
        assert_eq!(db::all_files(&app.conn().unwrap(), false).unwrap().len(), 1);
    }

    #[tokio::test]
    async fn nightly_load_moves_the_incoming_folder() {
        let tmp = tempfile::tempdir().unwrap();
        let app = test_app(tmp.path(), None);
        // Off until it is switched on in the settings.
        assert_eq!(pages::nightly_time(&app), None);
        let cfg = app.cfg_saved();
        let form = format!(
            "repo={}&source={}&on_conflict=skip&nightly=1&nightly_time=03%3A30",
            cfg.repo.display(),
            cfg.source.display()
        );
        assert_eq!(post(&app, "/settings", &form).await, StatusCode::SEE_OTHER);
        assert_eq!(pages::nightly_time(&app), Some((3, 30)));
        let (_, page) = get(&app, "/settings").await;
        assert!(page.contains("value=\"03:30\""), "{page}");

        // An empty folder is nothing to do; one being written to has to wait.
        let inbox = tmp.path().join("astro/inbox");
        std::fs::create_dir_all(&inbox).unwrap();
        assert!(nightly::run(&app));
        assert!(app.jobs.idle());
        frame(
            &inbox.join("night 1"),
            "a.fits",
            "M 31",
            "2026-09-01T21:00:00",
        );
        assert!(!nightly::run(&app));
        assert!(app.jobs.idle());
        // Half an hour later it is filed.
        let old = std::time::SystemTime::now() - std::time::Duration::from_secs(1800);
        let file = std::fs::File::options()
            .write(true)
            .open(inbox.join("night 1/a.fits"))
            .unwrap();
        file.set_modified(old).unwrap();
        drop(file);
        assert!(nightly::run(&app));
        wait_idle(&app).await;
        let files = db::all_files(&app.conn().unwrap(), false).unwrap();
        assert_eq!(files.len(), 1);
        assert!(files[0].name.contains("/repo/Light/"), "{}", files[0].name);
        assert!(!inbox.join("night 1").exists());
        let notes = app.jobs.snapshot().notes;
        assert!(notes[0].1.starts_with("Nightly load: "), "{notes:?}");

        let form = form.replace("&nightly=1", "");
        assert_eq!(post(&app, "/settings", &form).await, StatusCode::SEE_OTHER);
        assert_eq!(pages::nightly_time(&app), None);
    }

    #[tokio::test]
    async fn folder_picker_stays_inside_its_root() {
        let tmp = tempfile::tempdir().unwrap();
        let app = test_app(tmp.path(), None);
        std::fs::create_dir_all(tmp.path().join("astro/inbox/night 1")).unwrap();
        let root = tmp.path().join("astro").canonicalize().unwrap();
        let (_, body) = get(&app, "/browse?target=x&path=/etc").await;
        assert!(
            body.contains(&format!("<strong>{}</strong>", root.display())),
            "{body}"
        );
        assert!(!body.contains("Up"), "{body}");
        let (_, body) = get(
            &app,
            &format!("/browse?target=x&path={}/inbox", root.display()),
        )
        .await;
        assert!(body.contains("night%201"), "{body}");
    }

    #[tokio::test]
    async fn password_is_required_when_set() {
        let tmp = tempfile::tempdir().unwrap();
        let app = test_app(tmp.path(), Some("secret"));
        assert_eq!(get(&app, "/images").await.0, StatusCode::UNAUTHORIZED);
        let auth = format!(
            "Basic {}",
            base64::engine::general_purpose::STANDARD.encode("me:secret")
        );
        let req = HttpRequest::get("/images")
            .header(header::AUTHORIZATION, auth)
            .body(Body::empty())
            .unwrap();
        assert_eq!(send(&app, req).await.0, StatusCode::OK);
    }

    #[tokio::test]
    async fn merge_into_an_object_that_has_the_same_frames() {
        let tmp = tempfile::tempdir().unwrap();
        let app = test_app(tmp.path(), None);
        let inbox = tmp.path().join("astro/inbox");
        frame(&inbox.join("0"), "a.fits", "NGC 281", "2026-09-01T21:00:00");
        frame(&inbox.join("1"), "a.fits", "NGC281", "2026-09-01T21:00:00");
        let form = format!("folder={}&placement=move&on_conflict=skip", inbox.display());
        post(&app, "/load", &form).await;
        wait_idle(&app).await;

        post(
            &app,
            "/batch/merge",
            "from=NGC281&to=NGC%20281&headers=1&refile=1",
        )
        .await;
        wait_idle(&app).await;
        // Both frames are kept; the summary says where the moved one went.
        let files = db::all_files(&app.conn().unwrap(), false).unwrap();
        assert_eq!(files.len(), 2);
        assert!(files.iter().all(|f| std::path::Path::new(&f.name).exists()));
        let (_, jobs) = get(&app, "/jobs").await;
        assert!(jobs.contains("NGC_281_Pacman_Nebula"), "{jobs}");
        assert!(jobs.contains("1 are copies"), "{jobs}");
    }

    #[tokio::test]
    async fn move_files_catalogued_in_place_into_the_layout() {
        let tmp = tempfile::tempdir().unwrap();
        let app = test_app(tmp.path(), None);
        // A folder inside the repository, catalogued where it is by a sync.
        let old = tmp.path().join("astro/repo/C 7 Spiral Galaxy/C 7_sub");
        frame(&old, "a.fits", "C 7", "2026-01-20T01:00:00");
        frame(&old, "b.fits", "C 7", "2026-01-20T01:01:00");
        frame(&old, "c.fits", "C 7", "2026-01-20T01:02:00");
        assert_eq!(post(&app, "/sync", "").await, StatusCode::SEE_OTHER);
        wait_idle(&app).await;
        assert_eq!(db::all_files(&app.conn().unwrap(), false).unwrap().len(), 3);
        // A processed picture, and what the telescope leaves behind.
        let folder = tmp.path().join("astro/repo/C 7 Spiral Galaxy");
        std::fs::write(folder.join("C 7.png"), b"picture").unwrap();
        std::fs::write(folder.join("Stacked_778_C 7_thn.jpg"), b"thumb").unwrap();
        std::fs::write(old.join("Light_C 7_20.0s.jpg"), b"sub preview").unwrap();
        for n in ["a", "b", "c"] {
            std::fs::write(old.join(format!("{n}.jpg")), b"sub preview").unwrap();
        }

        let form = format!(
            "folder={}&placement=move&on_conflict=skip",
            tmp.path().join("astro/repo/C 7 Spiral Galaxy").display()
        );
        assert_eq!(post(&app, "/load", &form).await, StatusCode::SEE_OTHER);
        wait_idle(&app).await;
        let files = db::all_files(&app.conn().unwrap(), false).unwrap();
        assert_eq!(files.len(), 3);
        for f in &files {
            // The folder's nickname is kept in the object's folder name.
            assert!(
                f.name.contains("/repo/Light/C_7_Spiral_Galaxy/"),
                "{}",
                f.name
            );
            assert!(std::path::Path::new(&f.name).exists(), "{}", f.name);
        }
        assert!(!old.join("a.fits").exists());
        // The picture went to the object's folder; the telescope's stayed.
        let object_dir = tmp.path().join("astro/repo/Light").join("C_7");
        let moved = std::fs::read_dir(tmp.path().join("astro/repo/Light"))
            .unwrap()
            .flatten()
            .any(|d| d.path().join("C 7.png").exists());
        assert!(moved, "{}", object_dir.display());
        assert!(!folder.join("C 7.png").exists());
        assert!(folder.join("Stacked_778_C 7_thn.jpg").exists());
        assert!(old.join("Light_C 7_20.0s.jpg").exists());
        assert!(old.join("a.jpg").exists());
        let names = app.cfg().object_names;
        assert_eq!(names.get("C 7").map(String::as_str), Some("Spiral Galaxy"));
    }

    #[tokio::test]
    async fn statistics_show_the_last_numbers_while_recalculating() {
        let tmp = tempfile::tempdir().unwrap();
        let app = test_app(tmp.path(), None);
        let inbox = tmp.path().join("inbox");
        frame(&inbox, "a.fits", "M 31", "2026-01-20T01:00:00");
        let form = format!("folder={}&placement=move&on_conflict=skip", inbox.display());
        assert_eq!(post(&app, "/load", &form).await, StatusCode::SEE_OTHER);
        wait_idle(&app).await;
        let (_, first) = get(&app, "/stats").await;
        assert!(first.contains("Calculating") && !first.contains("Integration by object"));
        let (_, fresh) = get(&app, "/stats/fresh").await;
        assert!(
            fresh.contains("M 31") && !fresh.contains("hx-get"),
            "{fresh}"
        );
        let (_, again) = get(&app, "/stats").await;
        assert!(
            again.contains("Recalculating") && again.contains("M 31"),
            "{again}"
        );
    }

    #[tokio::test]
    async fn mosaic_panels_are_one_group_with_a_folder_each() {
        let tmp = tempfile::tempdir().unwrap();
        let app = test_app(tmp.path(), None);
        let inbox = tmp.path().join("inbox");
        frame(&inbox, "a.fits", "HD 199479(1)", "2026-09-09T22:00:00");
        frame(&inbox, "b.fits", "HD 199479(2)", "2026-09-09T23:00:00");
        let form = format!("folder={}&placement=move&on_conflict=skip", inbox.display());
        assert_eq!(post(&app, "/load", &form).await, StatusCode::SEE_OTHER);
        wait_idle(&app).await;
        let files = db::all_files(&app.conn().unwrap(), false).unwrap();
        for (f, n) in files.iter().zip([1, 2]) {
            let dir = format!("/Light/HD_199479/RedCat_51/ASI2600/Panel_{n}/20260909/");
            assert!(f.name.contains(&dir), "{}", f.name);
        }
        let (_, rows) = get(&app, "/images/rows?group=object").await;
        assert!(rows.contains("2 files in 1 groups"), "{rows}");
        assert!(rows.contains("mosaic, 2 panels"), "{rows}");
        // The group opens to both panels; searching one panel finds just it.
        let (_, rows) = get(&app, "/images/rows?group=object&key=HD%20199479").await;
        assert!(rows.contains("HD 199479(1)") && rows.contains("HD 199479(2)"));
        let (_, rows) = get(&app, "/images/rows?q=HD%20199479(2)").await;
        assert!(rows.contains("1 files"), "{rows}");
        let (_, stats) = get(&app, "/stats/fresh").await;
        assert!(stats.contains("HD 199479 (2)"), "{stats}");
    }

    #[tokio::test]
    async fn nickname_from_a_picture_renames_the_folder() {
        let tmp = tempfile::tempdir().unwrap();
        let app = test_app(tmp.path(), None);
        let inbox = tmp.path().join("inbox");
        frame(&inbox, "a.fits", "C 36", "2026-01-20T01:00:00");
        let form = format!("folder={}&placement=move&on_conflict=skip", inbox.display());
        assert_eq!(post(&app, "/load", &form).await, StatusCode::SEE_OTHER);
        wait_idle(&app).await;
        let dir = tmp.path().join("astro/repo/Light/C_36");
        assert!(dir.is_dir());
        std::fs::write(dir.join("C 36 Koi Fish Galaxy.png"), b"picture").unwrap();

        let status = post(&app, "/batch/run", "action=layout_migrate").await;
        assert_eq!(status, StatusCode::SEE_OTHER);
        wait_idle(&app).await;
        let new = tmp.path().join("astro/repo/Light/C_36_Koi_Fish_Galaxy");
        let files = db::all_files(&app.conn().unwrap(), false).unwrap();
        assert!(
            files[0].name.starts_with(&*new.to_string_lossy()),
            "{}",
            files[0].name
        );
        assert!(new.join("C 36 Koi Fish Galaxy.png").exists());
        assert!(!dir.exists());

        // A nickname removed on the Settings page is not used any more.
        let form = format!(
            "repo={}&on_conflict=skip&nicknames=",
            tmp.path().join("astro/repo").display()
        );
        assert_eq!(post(&app, "/settings", &form).await, StatusCode::SEE_OTHER);
        assert!(app.cfg().object_names.is_empty());
    }

    #[tokio::test]
    async fn forms_from_another_site_are_refused() {
        let tmp = tempfile::tempdir().unwrap();
        let app = test_app(tmp.path(), None);
        let post_from = |origin: &str| {
            HttpRequest::post("/jobs/cancel")
                .header(header::HOST, "nas:8080")
                .header(header::ORIGIN, origin)
                .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
                .body(Body::from("name=x"))
                .unwrap()
        };
        let status = send(&app, post_from("http://evil.example")).await.0;
        assert_eq!(status, StatusCode::FORBIDDEN);
        let status = send(&app, post_from("http://nas:8080")).await.0;
        assert_eq!(status, StatusCode::SEE_OTHER);
    }

    #[tokio::test]
    async fn an_sql_condition_that_never_ends_is_stopped() {
        let tmp = tempfile::tempdir().unwrap();
        let app = test_app(tmp.path(), None);
        let inbox = tmp.path().join("inbox");
        frame(&inbox, "a.fits", "M 31", "2026-01-20T01:00:00");
        let form = format!("folder={}&placement=move&on_conflict=skip", inbox.display());
        post(&app, "/load", &form).await;
        wait_idle(&app).await;
        let endless = "fitsFileId IN (WITH RECURSIVE r(x) AS \
            (SELECT 1 UNION ALL SELECT x%2B1 FROM r) SELECT x FROM r)";
        let uri = format!("/images/rows?sql={}", endless.replace(' ', "%20"));
        let (_, rows) = get(&app, &uri).await;
        assert!(rows.contains("SQL: interrupted"), "{rows}");
    }

    #[tokio::test]
    async fn another_sites_name_needs_the_password() {
        let tmp = tempfile::tempdir().unwrap();
        let get_as = |host: &str| {
            HttpRequest::get("/log")
                .header(header::HOST, host)
                .body(Body::empty())
                .unwrap()
        };
        let open = test_app(tmp.path(), None);
        for host in ["192.168.1.20:8080", "nas:8080", "nas.local", "[fe80::1]"] {
            let status = send(&open, get_as(host)).await.0;
            assert_eq!(status, StatusCode::OK, "{host}");
        }
        let status = send(&open, get_as("evil.example:8080")).await.0;
        assert_eq!(status, StatusCode::FORBIDDEN);
        // The other site has no password to send, so the name doesn't matter.
        let locked = test_app(tmp.path(), Some("secret"));
        let status = send(&locked, get_as("evil.example:8080")).await.0;
        assert_eq!(status, StatusCode::UNAUTHORIZED);
    }

    #[tokio::test]
    async fn previews_are_not_deleted_from_the_whole_picker_root() {
        let tmp = tempfile::tempdir().unwrap();
        let app = test_app(tmp.path(), None);
        let root = tmp.path().join("astro");
        std::fs::create_dir_all(root.join("backup")).unwrap();
        std::fs::write(root.join("holiday.jpg"), b"photo").unwrap();
        std::fs::write(root.join("backup/preview.jpg"), b"preview").unwrap();
        let clean = |dir: &std::path::Path| format!("dir={}&mode=delete", dir.display());
        post(&app, "/batch/clean", &clean(&root)).await;
        wait_idle(&app).await;
        assert!(root.join("holiday.jpg").exists());
        assert!(root.join("backup/preview.jpg").exists());
        // Nor from a folder that holds the root.
        post(&app, "/batch/clean", &clean(tmp.path())).await;
        wait_idle(&app).await;
        assert!(root.join("holiday.jpg").exists());
        // Nor from a sibling directory outside the root, or a symlink escaping it.
        let sibling = tmp.path().join("family");
        std::fs::create_dir_all(&sibling).unwrap();
        std::fs::write(sibling.join("photo.jpg"), b"photo").unwrap();
        post(&app, "/batch/clean", &clean(&sibling)).await;
        wait_idle(&app).await;
        assert!(sibling.join("photo.jpg").exists());
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(&sibling, root.join("link")).unwrap();
            post(&app, "/batch/clean", &clean(&root.join("link"))).await;
            wait_idle(&app).await;
            assert!(sibling.join("photo.jpg").exists());
        }
        post(&app, "/batch/clean", &clean(&root.join("backup"))).await;
        wait_idle(&app).await;
        assert!(!root.join("backup/preview.jpg").exists());
        assert!(root.join("holiday.jpg").exists());
    }

    #[tokio::test]
    async fn duplicates_that_differ_are_kept_and_said_so() {
        let tmp = tempfile::tempdir().unwrap();
        let app = test_app(tmp.path(), None);
        let inbox = tmp.path().join("astro/inbox");
        frame(&inbox, "a.fits", "M 31", "2026-09-01T21:00:00");
        frame(&inbox, "bb.fits", "M 31", "2026-09-01T21:01:00");
        let form = format!("folder={}&placement=move&on_conflict=skip", inbox.display());
        post(&app, "/load", &form).await;
        wait_idle(&app).await;
        // A stale checksum makes two different files look the same.
        let conn = app.conn().unwrap();
        conn.execute("UPDATE fitsFile SET fitsFileHash='stale'", [])
            .unwrap();
        post(&app, "/duplicates/remove", "").await;
        wait_idle(&app).await;
        let files = db::all_files(&conn, false).unwrap();
        assert_eq!(files.len(), 2);
        assert!(files.iter().all(|f| std::path::Path::new(&f.name).exists()));
        let note = &app.jobs.snapshot().notes[0].1;
        assert!(note.contains("0 files removed"), "{note}");
        assert!(note.contains("1 not removed (see Log)"), "{note}");
    }

    #[tokio::test]
    async fn settings_are_saved_whole_and_keep_new_nicknames() {
        let tmp = tempfile::tempdir().unwrap();
        let app = test_app(tmp.path(), None);
        let old = app.cfg_saved().repo;
        // A nightly load without a time: nothing is saved, not even the file.
        let form = format!(
            "repo={}&on_conflict=skip&nightly=1&nightly_time=",
            tmp.path().join("other").display()
        );
        assert_eq!(post(&app, "/settings", &form).await, StatusCode::SEE_OTHER);
        assert_eq!(app.cfg_saved().repo, old);
        assert!(!tmp.path().join("astrofiler.ini").exists());

        // A nickname learned after the page was opened survives the save;
        // one taken out of the list does not.
        let nicks = || astrofiler::nick::load(&app.conn().unwrap());
        let learned = [("C 7".to_string(), "Spiral Galaxy".to_string())];
        astrofiler::nick::replace(&mut app.conn().unwrap(), &learned).unwrap();
        let form = format!("repo={}&on_conflict=skip&nicknames=", old.display());
        let unedited = format!("{form}&nicknames_shown=");
        post(&app, "/settings", &unedited).await;
        assert_eq!(nicks().len(), 1);
        let removed = format!("{form}&nicknames_shown=C%207%20%3D%20Spiral%20Galaxy");
        post(&app, "/settings", &removed).await;
        assert!(nicks().is_empty());
    }

    #[tokio::test]
    async fn a_settings_file_that_cannot_be_written_is_not_called_saved() {
        let tmp = tempfile::tempdir().unwrap();
        let app = test_app(tmp.path(), None);
        let old = app.cfg_saved().repo;
        // A folder where the settings file should be: it can't be written.
        std::fs::create_dir(tmp.path().join("astrofiler.ini")).unwrap();
        let form = format!(
            "repo={}&on_conflict=skip",
            tmp.path().join("other").display()
        );
        post(&app, "/settings", &form).await;
        let note = &app.jobs.snapshot().notes[0];
        assert!(
            note.0 && note.1.starts_with("Could not save settings"),
            "{note:?}"
        );
        assert_eq!(app.cfg_saved().repo, old);
    }

    #[tokio::test]
    async fn security_headers_and_auth_edge_cases() {
        let tmp = tempfile::tempdir().unwrap();
        let app = test_app(tmp.path(), None);
        let res = router(app.clone())
            .oneshot(HttpRequest::get("/log").body(Body::empty()).unwrap())
            .await
            .unwrap();
        assert_eq!(res.status(), StatusCode::OK);
        assert_eq!(res.headers().get("x-frame-options").unwrap(), "DENY");
        assert_eq!(
            res.headers().get("content-security-policy").unwrap(),
            "frame-ancestors 'none'"
        );
        assert_eq!(
            res.headers().get("x-content-type-options").unwrap(),
            "nosniff"
        );
        assert_eq!(res.headers().get("referrer-policy").unwrap(), "same-origin");

        // Sec-Fetch-Site: cross-site is refused on POST even without Origin.
        let req = HttpRequest::post("/jobs/cancel")
            .header("sec-fetch-site", "cross-site")
            .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
            .body(Body::from("name=x"))
            .unwrap();
        assert_eq!(send(&app, req).await.0, StatusCode::FORBIDDEN);

        // home_name validates bracketed IPv6 and matches .local case-insensitively.
        assert_eq!(
            send(
                &app,
                HttpRequest::get("/log")
                    .header(header::HOST, "NAS.LOCAL")
                    .body(Body::empty())
                    .unwrap()
            )
            .await
            .0,
            StatusCode::OK
        );
        assert_eq!(
            send(
                &app,
                HttpRequest::get("/log")
                    .header(header::HOST, "[evil.example]")
                    .body(Body::empty())
                    .unwrap()
            )
            .await
            .0,
            StatusCode::FORBIDDEN
        );

        // Basic auth accepts lowercase scheme.
        let locked = test_app(tmp.path(), Some("secret"));
        let auth = format!(
            "basic {}",
            base64::engine::general_purpose::STANDARD.encode("me:secret")
        );
        let req = HttpRequest::get("/log")
            .header(header::AUTHORIZATION, auth)
            .body(Body::empty())
            .unwrap();
        assert_eq!(send(&locked, req).await.0, StatusCode::OK);
    }

    #[tokio::test]
    async fn jobs_cancel_refuses_open_redirect_and_idle_poll_returns_no_content() {
        let tmp = tempfile::tempdir().unwrap();
        let app = test_app(tmp.path(), None);
        let cancel_from = |referer: &str| {
            HttpRequest::post("/jobs/cancel")
                .header(header::HOST, "nas:8080")
                .header(header::REFERER, referer)
                .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
                .body(Body::from("name=x"))
                .unwrap()
        };
        let res = router(app.clone())
            .oneshot(cancel_from("http://nas:8080//evil.example/phish"))
            .await
            .unwrap();
        assert_eq!(res.status(), StatusCode::SEE_OTHER);
        assert_eq!(res.headers().get(header::LOCATION).unwrap(), "/images");

        let res = router(app.clone())
            .oneshot(cancel_from("http://nas:8080/batch"))
            .await
            .unwrap();
        assert_eq!(res.status(), StatusCode::SEE_OTHER);
        assert_eq!(res.headers().get(header::LOCATION).unwrap(), "/batch");

        // Idle poll with matching generation returns 204 so open details stay open.
        let gen_id = app.jobs.snapshot().generation;
        assert_eq!(
            get(&app, &format!("/jobs?gen={gen_id}")).await.0,
            StatusCode::NO_CONTENT
        );
        assert_eq!(get(&app, "/jobs").await.0, StatusCode::OK);
    }

    #[tokio::test]
    async fn sql_condition_rejects_oversized_blob_and_empty_repo_is_rejected() {
        let tmp = tempfile::tempdir().unwrap();
        let app = test_app(tmp.path(), None);
        let inbox = tmp.path().join("inbox");
        frame(&inbox, "a.fits", "M 31", "2026-01-20T01:00:00");
        let form = format!("folder={}&placement=move&on_conflict=skip", inbox.display());
        post(&app, "/load", &form).await;
        wait_idle(&app).await;

        let (_, rows) = get(
            &app,
            "/images/rows?sql=length(zeroblob(1000000000))%20%3E%200",
        )
        .await;
        assert!(rows.contains("SQL:"), "{rows}");

        // Empty repository path in settings is refused before saving.
        let old = app.cfg_saved().repo;
        post(&app, "/settings", "repo=%20%20&on_conflict=skip").await;
        assert_eq!(app.cfg_saved().repo, old);
        let note = &app.jobs.snapshot().notes[0];
        assert!(note.0 && note.1.contains("repository"), "{note:?}");
    }
}
