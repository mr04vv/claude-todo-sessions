#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod ask;
mod banner;
mod cef_browser;
mod digest;
mod logins;
mod power;
mod readings;
mod slack;
mod terminal;
mod translate;
mod x_video;

use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::process::Command;
use std::sync::atomic::{AtomicBool, AtomicI64, Ordering};
use std::sync::Mutex;
use std::time::Duration;

use cts_core::launch::StartOptions;
use cts_core::{launch, Db, NewReading, NewTodo, NoticeKind, Session, SessionState, Status, Todo, TodoPatch};
use serde::{Deserialize, Serialize};
use tauri::menu::{Menu, MenuItem, PredefinedMenuItem};
use tauri::{AppHandle, Emitter, Manager, State, WindowEvent};

const DB_ENV: &str = "CTS_DB";
const DATA_DIR: &str = "Library/Application Support/claude-todo-sessions";
const DB_FILE: &str = "db.sqlite";
const DESKTOP_SESSIONS_DIR: &str = "Library/Application Support/Claude/claude-code-sessions";
/// How often the notifications look at the DB.
const WATCH_INTERVAL: Duration = Duration::from_secs(3);
/// herdr's agent states are read every this many watch ticks (they are cheap).
const HERDR_EVERY_TICKS: u32 = 3;
/// A session just started in herdr can reach the DB before `agent list` sees it.
const HERDR_ATTACH_RETRIES: usize = 6;
const HERDR_ATTACH_RETRY_INTERVAL: Duration = Duration::from_millis(200);
/// `claude agents --json` runs every this many watch ticks: it starts Node
/// (about 0.4 s), and hooks and herdr already report most state changes.
const AGENTS_EVERY_TICKS: u32 = 10;
/// A local session missing from `claude agents` is ended only after this long
/// without a state change, so one just started by a hook is not cut off.
const DISCOVER_GRACE_SECS: i64 = 60;
/// Codex's herdr pane can go unseen for a while (an id-less pane), so a missing
/// one is ended only after this long; a closed pane would otherwise wait forever.
const CODEX_MISSING_GRACE_SECS: i64 = 30 * 60;
/// Where the CLIs live when the app is launched from Finder with a bare PATH.
const EXTRA_PATH: &[&str] = &[".local/bin", ".cargo/bin"];
const SYSTEM_PATHS: &[&str] = &["/opt/homebrew/bin", "/usr/local/bin", "/run/current-system/sw/bin"];
/// The app menu's ⌘W, which closes a browser tab rather than the window.
const MENU_CLOSE_TAB: &str = "close-tab";
const GH_ISSUE_LIMIT: &str = "100";
/// How often linked issues are checked for open/closed.
const ISSUE_SYNC_INTERVAL: Duration = Duration::from_secs(60);
/// The setting naming folders (under $HOME, a line each) whose direct children are checkouts, besides the ghq root.
const REPO_ROOTS_SETTING: &str = "repo_roots";
/// Folder (under $HOME) a quick claude without one starts in: Claude Code
/// never keeps its trust of $HOME itself, so it would ask at every start there.
const QUICK_DIR: &str = "src";
const QUICK_REPO_ALIAS_MIN_CHARS: usize = 4;
const QUICK_REPO_FUZZY_MIN_CHARS: usize = 6;
/// Terminal app hosting herdr, brought forward when a session is focused there.
const TERMINAL_APP: &str = "Ghostty";

struct AppState {
    db: Mutex<Db>,
    /// Result of the last cloud sync, shown in the header.
    sync_status: Mutex<String>,
    /// `owner/repo` per working directory, from `git remote get-url origin`.
    origin_cache: Mutex<HashMap<String, Option<String>>>,
    /// Wakes the GitHub sync: Some(todo id) or None for everything.
    github_wake: Mutex<std::sync::mpsc::Sender<Option<i64>>>,
    /// Wakes the cloud session sync.
    cloud_wake: Mutex<std::sync::mpsc::Sender<()>>,
    /// herdr session the user picked for new workspaces, if any.
    herdr_session: Mutex<Option<String>>,
    /// Local sessions run in the in-app terminal pane rather than herdr.
    in_app_terminal: AtomicBool,
    /// A split view (作業・学習) is shown: a page taking the keyboard says so,
    /// for the side that has the typing.
    focus_mode: AtomicBool,
    /// 学習 is shown: macOS notifications wait (the in-app list still gets them).
    studying: AtomicBool,
    /// Logins kept per host (logins.rs), as read from the Keychain this run (None: none kept).
    logins: Mutex<HashMap<String, Option<logins::Login>>>,
    /// A login a page just sent, asked about before it is kept: its host and the login.
    pending_login: Mutex<Option<(String, logins::Login)>>,
    /// Sites whose logins are never asked about (LOGIN_NEVER_FILE).
    login_never: Mutex<HashMap<String, bool>>,
    /// The app's keys for the pages, as JSON (see `set_page_keys`).
    page_keys: Mutex<String>,
    /// Tabs whose page should focus its text box once it loads, and since when.
    focus_input: Mutex<HashMap<String, std::time::Instant>>,
    /// Pages asked of the browser window while its page was still starting (it takes them once up).
    browser_queue: Mutex<Vec<String>>,
    /// Held while a browser tab is shown or created.
    browser_lock: Mutex<()>,
    /// CLI session ids archived in Desktop. Reading every Desktop record is
    /// slow, so the watch loop refreshes this and the board only reads it.
    archived: Mutex<HashSet<String>>,
    /// Web pages macOS asked the app to open (a Raycast quicklink, `open -a
    /// Shosai <url>`), until the page takes them (take_opened).
    opened: Mutex<Vec<String>>,
    /// CLI session ids made in Desktop, and those of its routines' runs, kept the same way.
    desktop: Mutex<HashSet<String>>,
    routines: Mutex<HashSet<String>>,
    /// Each site's zoom set with the keys (1.0 is none), kept across restarts (ZOOMS_FILE).
    zooms: Mutex<HashMap<String, f64>>,
    /// Each site's answer to its ask for the microphone or camera, kept (SITE_PERMISSIONS_FILE).
    site_permissions: Mutex<HashMap<String, bool>>,
}

fn home() -> PathBuf {
    std::env::var_os("HOME").map(PathBuf::from).unwrap_or_default()
}

fn db_path() -> PathBuf {
    std::env::var_os(DB_ENV)
        .map(PathBuf::from)
        .unwrap_or_else(|| home().join(DATA_DIR).join(DB_FILE))
}

fn open_db() -> Result<Db, String> {
    let path = db_path();
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir).map_err(|e| format!("create {}: {e}", dir.display()))?;
    }
    Db::open(&path).map_err(|e| e.to_string())
}

fn err<E: ToString>(e: E) -> String {
    e.to_string()
}

/// A command with PATH extended to the usual CLI locations.
fn cli(program: &str) -> Command {
    let mut path: Vec<String> = EXTRA_PATH.iter().map(|p| home().join(p).to_string_lossy().into()).collect();
    path.push(format!("/etc/profiles/per-user/{}/bin", std::env::var("USER").unwrap_or_default()));
    path.extend(SYSTEM_PATHS.iter().map(|s| s.to_string()));
    path.push(std::env::var("PATH").unwrap_or_default());
    let mut cmd = Command::new(program);
    cmd.env("PATH", path.join(":"));
    cmd
}

#[derive(Serialize)]
struct TodoView {
    #[serde(flatten)]
    todo: Todo,
    sessions: Vec<Session>,
    /// `owner/repo` list for grouping; several means the todo spans repos.
    repos: Vec<String>,
    /// True when `repos` came from the issue URL or folder, not the todo's own list.
    repos_derived: bool,
    /// The exact first prompt a new session would get.
    prompt_preview: String,
    is_orchestrator: bool,
}

#[derive(Serialize)]
struct SessionView {
    #[serde(flatten)]
    session: Session,
    repos: Vec<String>,
}

#[derive(Serialize)]
struct Board {
    todos: Vec<TodoView>,
    /// The Slack messages for the user (#27), and whether Slack is connected.
    slack: slack::SlackView,
    /// What there is to read (学習), the newest first.
    readings: Vec<cts_core::Reading>,
    /// How sorting the readings into tags stands, and the tags.
    reading_sort: readings::SortingView,
    /// What the requests to Jev (tags, X's posts) took today and this month.
    jev_spend: readings::SpendView,
    /// The lists the user made to keep todos in, in the order made.
    databases: Vec<cts_core::Database>,
    /// The days' readings summed up (日報), and the day being summed up.
    digests: digest::DigestView,
    inbox: Vec<SessionView>,
    /// What sessions made besides PRs, newest first.
    artifacts: Vec<cts_core::Artifact>,
    sync_status: String,
}

fn git_origin(cwd: &str) -> Option<String> {
    let out = cli("git").args(["-C", cwd, "remote", "get-url", "origin"]).output().ok()?;
    out.status.success().then(|| String::from_utf8_lossy(&out.stdout).trim().to_string())
}

/// `owner/repo` for a working directory: from its path when laid out like
/// ghq, otherwise from the git remote (cached, since the board polls).
fn repo_of_cwd(state: &AppState, cwd: &str) -> Option<String> {
    if cwd.is_empty() {
        return None;
    }
    if let Some(key) = launch::repo_key(cwd) {
        return Some(key);
    }
    let mut cache = state.origin_cache.lock().ok()?;
    cache
        .entry(cwd.to_string())
        .or_insert_with(|| git_origin(cwd).as_deref().and_then(launch::repo_key))
        .clone()
}

/// The todo's own list, else the repo of its issue URL, else of its folder.
fn repos_of_todo(state: &AppState, todo: &Todo) -> Vec<String> {
    if !todo.repos.is_empty() {
        return todo.repos.clone();
    }
    todo.issue_url
        .as_deref()
        .and_then(launch::repo_key)
        .or_else(|| todo.cwd.as_deref().and_then(|c| repo_of_cwd(state, c)))
        .into_iter()
        .collect()
}

fn repos_of_session(state: &AppState, session: &Session) -> Vec<String> {
    if !session.repos.is_empty() {
        return session.repos.clone();
    }
    repo_of_cwd(state, &session.cwd).into_iter().collect()
}

#[derive(Deserialize)]
struct TodoInput {
    title: String,
    issue_url: Option<String>,
    cwd: Option<String>,
    memo: Option<String>,
    #[serde(default)]
    repos: Vec<String>,
    parent_id: Option<i64>,
}

#[derive(Deserialize)]
struct TodoUpdate {
    title: Option<String>,
    status: Option<Status>,
    memo: Option<String>,
    cwd: Option<String>,
    issue_url: Option<String>,
    repos: Option<Vec<String>>,
    prompt: Option<String>,
    pr_url: Option<String>,
}

#[tauri::command(async)]
fn board(state: State<AppState>, slack_state: State<slack::Slack>, sorting: State<readings::Sorting>, digesting: State<digest::Digesting>) -> Result<Board, String> {
    let (todos, readings, inbox, artifacts, slack, jev_spend, databases, digests) = {
        let db = state.db.lock().map_err(err)?;
        let mut sessions = db.sessions_by_todo().map_err(err)?;
        let (desktop, routines) = (state.desktop.lock().map_err(err)?.clone(), state.routines.lock().map_err(err)?.clone());
        let mark = |s: Session| Session { desktop: desktop.contains(&s.session_id), routine: routines.contains(&s.session_id), ..s };
        for list in sessions.values_mut() {
            *list = std::mem::take(list).into_iter().map(mark).collect();
        }
        let todos = db
            .list_todos(None)
            .map_err(err)?
            .into_iter()
            .map(|todo| (sessions.remove(&todo.id).unwrap_or_default(), todo))
            .collect::<Vec<_>>();
        let archived = state.archived.lock().map_err(err)?.clone();
        // The latest ended ones too, for 作業's 終了したセッション (newest first, as listed).
        let mut ended_left = ENDED_IN_BOARD;
        let inbox: Vec<Session> = db
            .unlinked_sessions()
            .map_err(err)?
            .into_iter()
            .filter(|s| !archived.contains(&s.session_id))
            .map(mark)
            // A review that ended without being put away stopped before submitting: it waits on the user.
            .filter(|s| {
                let past = s.state == SessionState::Ended && !(s.review_url.is_some() && !s.hidden);
                let keep = !past || (!s.hidden && !s.routine && ended_left > 0);
                if past && keep {
                    ended_left -= 1;
                }
                keep
            })
            .collect();
        (todos, db.list_readings().map_err(err)?, inbox, db.artifacts().map_err(err)?, slack::view(&slack_state, &db)?, readings::spend_view(db.jev_spend().map_err(err)?, db.jev_credit().map_err(err)?), db.databases().map_err(err)?, digest::view(&digesting, &db)?)
    };
    // Repo lookup may run git, so the DB lock is released first.
    let todos = todos
        .into_iter()
        .map(|(sessions, todo)| TodoView {
            repos: repos_of_todo(&state, &todo),
            repos_derived: todo.repos.is_empty(),
            prompt_preview: launch::start_prompt(todo.id, &todo.prompt_body(false)),
            is_orchestrator: todo.is_orchestrator(),
            sessions,
            todo,
        })
        .collect();
    let inbox = inbox
        .into_iter()
        .map(|session| SessionView { repos: repos_of_session(&state, &session), session })
        .collect();
    let sync_status = state.sync_status.lock().map_err(err)?.clone();
    Ok(Board { todos, slack, readings, reading_sort: readings::view(&sorting)?, jev_spend, databases, digests, inbox, artifacts, sync_status })
}

#[tauri::command(async)]
fn create_todo(state: State<AppState>, input: TodoInput) -> Result<Todo, String> {
    let blank = |s: Option<String>| s.filter(|v| !v.trim().is_empty());
    let db = state.db.lock().map_err(err)?;
    db.create_todo(NewTodo {
        title: input.title,
        issue_url: blank(input.issue_url),
        cwd: blank(input.cwd),
        memo: blank(input.memo),
        repos: input.repos,
        parent_id: input.parent_id,
    })
    .map_err(err)
}

#[tauri::command(async)]
fn update_todo(state: State<AppState>, id: i64, update: TodoUpdate) -> Result<Todo, String> {
    let patch = TodoPatch {
        title: update.title,
        status: update.status,
        memo: update.memo,
        cwd: update.cwd,
        issue_url: update.issue_url,
        repos: update.repos,
        prompt: update.prompt,
        pr_url: update.pr_url,
    };
    state.db.lock().map_err(err)?.update_todo(id, patch).map_err(err)
}

#[tauri::command(async)]
fn delete_todo(state: State<AppState>, id: i64) -> Result<(), String> {
    state.db.lock().map_err(err)?.delete_todo(id).map_err(err)
}

#[tauri::command(async)]
fn create_database(state: State<AppState>, name: String) -> Result<cts_core::Database, String> {
    state.db.lock().map_err(err)?.create_database(&name).map_err(err)
}

#[tauri::command(async)]
fn rename_database(state: State<AppState>, id: i64, name: String) -> Result<(), String> {
    state.db.lock().map_err(err)?.rename_database(id, &name).map_err(err)
}

#[tauri::command(async)]
fn delete_database(state: State<AppState>, id: i64) -> Result<(), String> {
    state.db.lock().map_err(err)?.delete_database(id).map_err(err)
}

/// Puts the todo in a database (out of the one it was in), or with none in none.
#[tauri::command(async)]
fn set_todo_database(state: State<AppState>, todo_id: i64, database_id: Option<i64>) -> Result<(), String> {
    state.db.lock().map_err(err)?.set_todo_database(todo_id, database_id).map_err(err)
}

#[tauri::command(async)]
fn link_session(state: State<AppState>, session_id: String, todo_id: i64) -> Result<(), String> {
    state.db.lock().map_err(err)?.link_session(&session_id, todo_id).map_err(err)
}

#[tauri::command(async)]
fn unlink_session(state: State<AppState>, session_id: String) -> Result<(), String> {
    state.db.lock().map_err(err)?.unlink_session(&session_id).map_err(err)
}

fn open_url(url: &str) -> Result<(), String> {
    let status = cli("open").arg(url).status().map_err(err)?;
    status.success().then_some(()).ok_or_else(|| format!("open {url} failed: {status}"))
}

/// The locale pbcopy/pbpaste need to take and give UTF-8.
const UTF8_LOCALE: &str = "en_US.UTF-8";

/// pbcopy/pbpaste with a UTF-8 locale: opened from the Finder the app has no
/// LANG, and they then use a legacy encoding that garbles or drops Japanese.
fn pasteboard_cli(program: &str) -> Command {
    let mut cmd = cli(program);
    cmd.env("LANG", UTF8_LOCALE);
    cmd
}

/// Puts `text` on the clipboard, through pbcopy: the WebView's clipboard API
/// is not sure to be let in.
#[tauri::command(async)]
fn copy_text(text: String) -> Result<(), String> {
    use std::io::Write;
    let mut pbcopy = pasteboard_cli("pbcopy").stdin(std::process::Stdio::piped()).spawn().map_err(err)?;
    pbcopy.stdin.take().ok_or("pbcopy: 入力を渡せません")?.write_all(text.as_bytes()).map_err(err)?;
    let status = pbcopy.wait().map_err(err)?;
    status.success().then_some(()).ok_or_else(|| format!("pbcopy failed: {status}"))
}

/// How many times the clipboard has changed, to tell whether something was copied since.
#[tauri::command]
fn clipboard_change_count() -> isize {
    objc2_app_kit::NSPasteboard::generalPasteboard().changeCount()
}

/// The clipboard's text, through pbpaste.
#[tauri::command(async)]
fn read_clipboard() -> Result<String, String> {
    let out = pasteboard_cli("pbpaste").output().map_err(err)?;
    out.status.success().then(|| String::from_utf8_lossy(&out.stdout).into_owned()).ok_or_else(|| format!("pbpaste failed: {}", out.status))
}

/// Focuses the herdr pane running this session, if any, and brings the
/// terminal forward. Returns false when herdr does not host it.
fn focus_in_herdr(session_id: &str) -> bool {
    if focus_herdr_pane(session_id).is_none() {
        return false;
    }
    // ponytail: assumes herdr runs in Ghostty; make the terminal app a setting if it varies.
    let _ = cli("open").args(["-a", TERMINAL_APP]).status();
    true
}

/// The herdr session hosting the session, with what `herdr agent list` says there.
fn herdr_agents_with(session_id: &str) -> Option<(String, serde_json::Value)> {
    let table = cli("herdr").args(["session", "list"]).output().ok()?;
    cts_core::herdr::running_sessions(&String::from_utf8_lossy(&table.stdout)).into_iter().find_map(|name| {
        let out = cli("herdr").args(["--session", &name, "agent", "list"]).output().ok()?;
        let agents = serde_json::from_slice::<serde_json::Value>(&out.stdout).ok()?;
        cts_core::herdr::find_pane(&agents, session_id).is_some().then_some((name, agents))
    })
}

/// The herdr session and pane running the session, if herdr hosts it.
fn herdr_pane(session_id: &str) -> Option<(String, String)> {
    let (name, agents) = herdr_agents_with(session_id)?;
    cts_core::herdr::find_pane(&agents, session_id).map(|pane| (name, pane))
}

/// A Codex pane whose session id Herdr has not learned, matched only when
/// its agent kind and cwd identify one pane across every running session.
fn unidentified_herdr_pane(agent: cts_core::Agent, cwd: &str) -> Option<(String, String)> {
    let table = cli("herdr").args(["session", "list"]).output().ok()?;
    let mut found = None;
    for name in cts_core::herdr::running_sessions(&String::from_utf8_lossy(&table.stdout)) {
        let out = cli("herdr").args(["--session", &name, "agent", "list"]).output().ok()?;
        let agents = serde_json::from_slice::<serde_json::Value>(&out.stdout).ok()?;
        let Some(pane) = cts_core::herdr::find_unidentified_pane(&agents, agent, cwd) else { continue };
        if found.is_some() {
            return None;
        }
        found = Some((name, pane));
    }
    found
}

/// The folder the session's herdr pane is in: a Codex session's recorded cwd
/// follows its turns into other folders, the pane stays where it started.
fn pane_cwd(session: &Session) -> String {
    if session.agent != cts_core::Agent::Codex {
        return session.cwd.clone();
    }
    cts_core::codex::rollout_path(&home().join(cts_core::codex::SESSIONS_DIR), &session.session_id)
        .and_then(|p| std::fs::read_to_string(p).ok())
        .and_then(|t| cts_core::codex::start_cwd(&t))
        .unwrap_or_else(|| session.cwd.clone())
}

fn herdr_pane_for_session(state: &AppState, session_id: &str) -> Option<(String, String)> {
    herdr_pane(session_id).or_else(|| {
        let session = state.db.lock().ok()?.get_session(session_id).ok()??;
        unidentified_herdr_pane(session.agent, &pane_cwd(&session))
    })
}

/// Closes the herdr workspace the session runs in (its record stays, so
/// `claude --resume` brings it back). False when herdr does not host it.
fn close_herdr_workspace(session_id: &str) -> Result<bool, String> {
    let Some((name, agents)) = herdr_agents_with(session_id) else { return Ok(false) };
    let workspace = cts_core::herdr::find_workspace(&agents, session_id).ok_or("herdr がワークスペースを教えてくれませんでした")?;
    herdr(&["--session", &name, "workspace", "close", &workspace]).map(|_| true)
}

/// Focuses the herdr pane running the session, inside herdr only, and
/// returns the herdr session it is in.
fn focus_herdr_pane(session_id: &str) -> Option<String> {
    let (name, pane) = herdr_pane(session_id)?;
    cli("herdr").args(["--session", &name, "agent", "focus", &pane]).status().is_ok_and(|s| s.success()).then_some(name)
}

fn focus_herdr_pane_for_session(state: &AppState, session_id: &str) -> Option<String> {
    let (name, pane) = herdr_pane_for_session(state, session_id)?;
    cli("herdr").args(["--session", &name, "agent", "focus", &pane]).status().is_ok_and(|s| s.success()).then_some(name)
}

/// Finds a value that may appear shortly after another process reports it.
fn retry_find<T>(interval: Duration, attempts: usize, mut find: impl FnMut() -> Option<T>) -> Option<T> {
    for attempt in 0..attempts {
        if let Some(found) = find() {
            return Some(found);
        }
        if attempt + 1 < attempts {
            std::thread::sleep(interval);
        }
    }
    None
}

/// What happened under a (parent) todo, newest first: its 経過.
#[tauri::command(async)]
fn todo_events(state: State<AppState>, todo_id: i64) -> Result<Vec<cts_core::TodoEvent>, String> {
    state.db.lock().map_err(err)?.events(todo_id).map_err(err)
}

/// Keeps a parent's plan (its subtasks start knowing it).
#[tauri::command(async)]
fn set_plan(state: State<AppState>, todo_id: i64, plan: String) -> Result<(), String> {
    state.db.lock().map_err(err)?.set_plan(todo_id, &plan).map_err(err)
}

/// What `fix_in_session` did: sent the prompt to the session, or (a Cloud
/// one, which cannot be sent anything from here) left it to the page.
#[derive(Serialize)]
struct FixSent {
    sent: bool,
    prompt: String,
}

/// Sends the todo's session what to fix in its PR (the CI's failed checks,
/// the changes asked for): into its herdr pane while it runs there, else
/// resumed with it in a new herdr workspace that is not shown. Neither moves
/// the keyboard.
#[tauri::command(async)]
fn fix_in_session(state: State<AppState>, session_id: String, todo_id: i64) -> Result<FixSent, String> {
    let todo = todo_or_err(&*state.db.lock().map_err(err)?, todo_id)?;
    let pr = todo.pr_url.as_deref().ok_or("この todo には PR がありません")?;
    let ci = (todo.ci_state.as_deref() == Some("failure")).then_some(todo.ci_failed.as_slice());
    let prompt = launch::fix_prompt(pr, ci, todo.pr_state.as_deref() == Some("changes_requested"));
    if launch::is_cloud_session(&session_id) {
        return Ok(FixSent { sent: false, prompt });
    }
    if let Some((name, pane)) = herdr_pane(&session_id) {
        herdr(&["--session", &name, "agent", "prompt", &pane, &prompt])?;
    } else {
        let TerminalRun { cwd, title, command, .. } = resume_run(&state, &session_id)?;
        let command = format!("{command} {}", launch::shell_quote(&prompt));
        start_in_herdr(&state, &cwd, &title, &command, false, todo.parent_id.is_some())?;
    }
    Ok(FixSent { sent: true, prompt })
}

/// Opens a session in `target`: "herdr" focuses its pane, "desktop" opens
/// Claude Desktop, and none tries herdr first for local sessions.
/// Opens a new herdr workspace running Claude or Codex, outside any todo:
/// a quick session at home, or a PR review in its repository's folder.
#[tauri::command(async)]
fn quick_claude(state: State<AppState>, prompt: Option<String>, cwd: Option<String>, title: Option<String>, agent: Option<cts_core::Agent>, options: Option<StartOptions>) -> Result<(), String> {
    let cwd = quick_agent_cwd(prompt.as_deref(), cwd, agent);
    let TerminalRun { cwd, title: label, command, .. } = quick_agent_run(prompt.as_deref(), cwd, title, agent, &options.unwrap_or_default());
    // Started behind: neither herdr's view nor the terminal app comes forward (opening it does).
    start_in_herdr(&state, &cwd, &label, &command, false, false)
}

/// A plain `claude` (at home unless `cwd` is given), with the prompt if one
/// is given. Its session id is picked here so the in-app terminal can find
/// its tab again.
/// A quick run with Codex instead of Claude when asked (a PR review), with
/// the model and effort picked: Codex picks its own session id, which herdr reports.
fn quick_agent_run(prompt: Option<&str>, cwd: Option<String>, title: Option<String>, agent: Option<cts_core::Agent>, opts: &StartOptions) -> TerminalRun {
    let mut run = quick_run(prompt, cwd, title);
    let codex = agent == Some(cts_core::Agent::Codex);
    let flags: String = (if codex { opts.codex_args() } else { opts.claude_args() }).iter().map(|a| format!(" {}", launch::shell_quote(a))).collect();
    let first = prompt.map(str::trim).filter(|p| !p.is_empty()).map(|p| format!(" {}", launch::shell_quote(p))).unwrap_or_default();
    if codex {
        run.command = format!("codex{flags}{first}");
        run.session = None;
    } else if let Some(session) = &run.session {
        run.command = format!("claude --session-id {session}{flags}{first}");
    }
    run
}

fn quick_repos() -> Vec<LocalRepo> {
    let Some(root) = ghq_root() else { return Vec::new() };
    let mut repos = Vec::new();
    for owner in std::fs::read_dir(root.join("github.com")).into_iter().flatten().flatten() {
        let owner_name = owner.file_name().to_string_lossy().to_string();
        for path in git_dirs(&owner.path()) {
            let Some(name) = path.file_name().and_then(|n| n.to_str()) else { continue };
            repos.push(LocalRepo { key: format!("{owner_name}/{name}"), path: path.to_string_lossy().into_owned() });
        }
    }
    repos.sort_by(|a, b| a.key.to_lowercase().cmp(&b.key.to_lowercase()));
    repos
}

fn prompt_contains_repo(prompt: &str, repo: &str) -> bool {
    let prompt = prompt.to_lowercase();
    let repo = repo.to_lowercase();
    prompt.match_indices(&repo).any(|(at, found)| {
        let before = prompt[..at].chars().next_back();
        let after = prompt[at + found.len()..].chars().next();
        let part = |c: Option<char>| c.is_some_and(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_'));
        !part(before) && !part(after)
    })
}

fn one_edit_apart(a: &str, b: &str) -> bool {
    let (a, b) = (a.as_bytes(), b.as_bytes());
    if a.len().abs_diff(b.len()) > 1 {
        return false;
    }
    let (mut ai, mut bi, mut edits) = (0, 0, 0);
    while ai < a.len() && bi < b.len() {
        if a[ai] == b[bi] {
            ai += 1;
            bi += 1;
            continue;
        }
        edits += 1;
        if edits > 1 {
            return false;
        }
        match a.len().cmp(&b.len()) {
            std::cmp::Ordering::Greater => ai += 1,
            std::cmp::Ordering::Less => bi += 1,
            std::cmp::Ordering::Equal => {
                ai += 1;
                bi += 1;
            }
        }
    }
    edits + usize::from(ai < a.len() || bi < b.len()) == 1
}

fn repo_named_in_prompt(prompt: &str, repos: &[LocalRepo]) -> Option<String> {
    let words: Vec<String> = prompt
        .split(|c: char| !c.is_ascii_alphanumeric() && !matches!(c, '-' | '_'))
        .filter(|word| !word.is_empty())
        .map(str::to_lowercase)
        .collect();
    let matches: Vec<&LocalRepo> = repos
        .iter()
        .filter(|repo| {
            let name = repo.key.rsplit('/').next().unwrap_or(&repo.key);
            let alias = name.rsplit(['-', '_']).next().filter(|alias| alias.chars().count() >= QUICK_REPO_ALIAS_MIN_CHARS);
            let fuzzy = (name.len() >= QUICK_REPO_FUZZY_MIN_CHARS).then(|| name.to_lowercase()).is_some_and(|name| words.iter().any(|word| one_edit_apart(word, &name)));
            prompt_contains_repo(prompt, &repo.key)
                || prompt_contains_repo(prompt, name)
                || alias.is_some_and(|alias| prompt_contains_repo(prompt, alias))
                || fuzzy
        })
        .collect();
    (matches.len() == 1).then(|| matches[0].path.clone())
}

fn quick_agent_cwd(prompt: Option<&str>, cwd: Option<String>, agent: Option<cts_core::Agent>) -> Option<String> {
    if cwd.is_some() || agent != Some(cts_core::Agent::Codex) {
        return cwd;
    }
    let prompt = prompt.map(str::trim).filter(|p| !p.is_empty())?;
    let repos = quick_repos();
    if let Some(path) = repo_named_in_prompt(prompt, &repos) {
        return Some(path);
    }
    None
}

/// Where a quick run starts: `cwd` when it is a folder, else QUICK_DIR under
/// `home`, else `home` itself.
fn quick_cwd(cwd: Option<String>, home: &std::path::Path) -> String {
    let quick = home.join(QUICK_DIR);
    let fallback = if quick.is_dir() { quick } else { home.to_path_buf() };
    cwd.filter(|c| std::path::Path::new(c).is_dir()).unwrap_or_else(|| fallback.to_string_lossy().to_string())
}

fn quick_run(prompt: Option<&str>, cwd: Option<String>, title: Option<String>) -> TerminalRun {
    let prompt = prompt.map(str::trim).filter(|p| !p.is_empty());
    let session = uuid::Uuid::new_v4().to_string();
    let first = prompt.map(|p| format!(" {}", launch::shell_quote(p))).unwrap_or_default();
    TerminalRun {
        cwd: quick_cwd(cwd, &home()),
        title: title.or_else(|| prompt.map(|p| p.chars().take(24).collect())).unwrap_or_else(|| "claude".into()),
        command: format!("claude --session-id {session}{first}"),
        session: Some(session),
        herdr: None,
    }
}

/// The in-app terminal's versions of starting a todo's session, a quick
/// unlinked session and reopening a session (see `terminal.rs`).
#[tauri::command(async)]
fn terminal_start(state: State<AppState>, todo_id: i64, options: Option<StartOptions>) -> Result<TerminalRun, String> {
    Ok(via_herdr(&state, prepare_terminal(&state, todo_id, &options.unwrap_or_default(), None)?, false, is_subtask(&state, Some(todo_id))))
}

#[tauri::command(async)]
fn terminal_quick(state: State<AppState>, prompt: Option<String>, cwd: Option<String>, title: Option<String>, agent: Option<cts_core::Agent>, options: Option<StartOptions>) -> Result<TerminalRun, String> {
    let cwd = quick_agent_cwd(prompt.as_deref(), cwd, agent);
    Ok(via_herdr(&state, quick_agent_run(prompt.as_deref(), cwd, title, agent, &options.unwrap_or_default()), false, false))
}

/// The in-app terminal's sessions run in herdr when one runs (so they go on
/// with the app closed): `run` goes to a new workspace there (herdr shows it
/// with `show`: opening, not starting), and the tab attaches that herdr session
/// (one tab for it, as `terminal_resume`'s); a `subtask`'s goes to the
/// subtasks' herdr session. Without herdr, or when it fails, `run` runs in
/// the tab itself.
fn via_herdr(state: &AppState, run: TerminalRun, show: bool, subtask: bool) -> TerminalRun {
    let Some(name) = herdr_target(state) else { return run };
    if let Err(e) = start_in_herdr(state, &run.cwd, &run.title, &run.command, show, subtask) {
        eprintln!("herdr: {e}; running in the tab instead");
        return run;
    }
    herdr_attach_run(if subtask { cts_core::herdr::subtasks_session(&name) } else { name })
}

/// What the in-app terminal runs to show herdr session `name`.
fn herdr_attach_run(name: String) -> TerminalRun {
    TerminalRun {
        cwd: home().to_string_lossy().into(),
        title: format!("herdr: {name}"),
        command: format!("herdr session attach {}", launch::shell_quote(&name)),
        session: None,
        herdr: Some(name),
    }
}

/// What the in-app terminal runs to show a session: a session running in
/// herdr gets its pane focused and the herdr session attached in the app;
/// with `desktop`, one still running in Claude Desktop opens there (None);
/// any other is resumed with `claude --resume`, but for `attach_only` (only
/// looking at it: a session running outside herdr is not started twice), None.
#[tauri::command(async)]
fn terminal_resume(state: State<AppState>, session_id: String, desktop: bool, attach_only: Option<bool>) -> Result<Option<TerminalRun>, String> {
    let attempts = if attach_only == Some(true) { HERDR_ATTACH_RETRIES } else { 1 };
    if let Some(name) = retry_find(HERDR_ATTACH_RETRY_INTERVAL, attempts, || focus_herdr_pane_for_session(&state, &session_id)) {
        return Ok(Some(herdr_attach_run(name)));
    }
    if attach_only == Some(true) {
        return Ok(None);
    }
    // One still going in Desktop stays there; a finished one resumes here.
    let running = state.db.lock().map_err(err)?.get_session(&session_id).map_err(err)?.is_some_and(|s| s.state != SessionState::Ended);
    if desktop && running {
        if let Some(local) = cts_core::desktop::find_local_id(&home().join(DESKTOP_SESSIONS_DIR), &session_id) {
            return open_url(&launch::jump_url(&session_id, Some(&local))).map(|_| None);
        }
    }
    resume_run(&state, &session_id).map(|run| Some(via_herdr(&state, run, true, of_subtask(&state, &session_id))))
}

#[tauri::command]
fn set_in_app_terminal(state: State<AppState>, on: bool) {
    state.in_app_terminal.store(on, Ordering::Relaxed);
}

/// `claude --resume` in the folder the session ran in, where its transcript is.
fn resume_run(state: &AppState, session_id: &str) -> Result<TerminalRun, String> {
    let session = state.db.lock().map_err(err)?.get_session(session_id).map_err(err)?.ok_or("session not found")?;
    if !std::path::Path::new(&session.cwd).is_dir() {
        return Err(format!("作業フォルダ {} がもうないので再開できません", session.cwd));
    }
    let program = if session.agent == cts_core::Agent::Codex { "codex resume" } else { "claude --resume" };
    Ok(TerminalRun {
        title: session.title.clone().unwrap_or_else(|| session_id.chars().take(8).collect()),
        command: format!("{program} {session_id}"),
        cwd: session.cwd,
        session: Some(session_id.to_string()),
        herdr: None,
    })
}

/// When the window's focus changes: another app came in front, or a browser
/// tab or the page took the keyboard.
const WINDOW_FOCUS_EVENT: &str = "window-focus";

/// The app's keys for the pages (keymap.ts, as JSON), which their script reads.
fn page_keys_script(keys: &str) -> String {
    format!("window.__todoSessionsKeys = {keys};")
}

/// Sets the keys the pages take (keymap.ts's, as JSON), on every page now.
#[tauri::command]
fn set_page_keys(app: AppHandle, state: State<AppState>, keys: String) -> Result<(), String> {
    serde_json::from_str::<HashMap<String, String>>(&keys).map_err(err)?;
    *state.page_keys.lock().map_err(err)? = keys.clone();
    cef_browser::eval_all(&app, &page_keys_script(&keys));
    Ok(())
}

/// The space shown (manage, work, study or browser): the pages learn whether
/// a split view is up, and 学習 holds the notifications.
#[tauri::command]
fn set_space(app: AppHandle, state: State<AppState>, space: String) {
    let split = space == "work" || space == "study";
    state.focus_mode.store(split, Ordering::Relaxed);
    state.studying.store(space == "study", Ordering::Relaxed);
    cef_browser::eval_all(&app, &focus_mode_script(split));
}

/// Whether the app is in front. With the page not having the keyboard, a
/// browser tab then has it. (The window's own focus follows the webviews, so
/// it cannot tell a browser tab from another app.)
#[tauri::command]
fn window_focused() -> bool {
    objc2_app_kit::NSRunningApplication::currentApplication().isActive()
}

/// Takes a session off the lists (⌘⇧A on a Local one, which cannot be archived from here).
#[tauri::command]
fn hide_session(state: State<AppState>, session_id: String) -> Result<(), String> {
    state.db.lock().map_err(err)?.hide_session(&session_id).map_err(err)
}

/// The session was looked at now (opened from the app, or its page or tab shown).
#[tauri::command]
fn mark_session_seen(state: State<AppState>, session_id: String) -> Result<(), String> {
    let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_err(err)?.as_secs() as i64;
    state.db.lock().map_err(err)?.mark_session_seen(&session_id, now).map_err(err)
}

/// Archives cloud sessions, as archiving them on claude.ai does.
#[tauri::command(async)]
fn archive_sessions(ids: Vec<String>) -> Result<(), String> {
    let db = open_db()?;
    let errors = cts_core::cloud::archive_sessions(&db, &ids)?;
    if errors.is_empty() { Ok(()) } else { Err(errors.join("; ")) }
}

/// Asks the background syncs to run now: GitHub for one todo or all, and
/// the cloud sessions when refreshing everything.
#[tauri::command]
fn sync_now(state: State<AppState>, todo_id: Option<i64>) {
    if let Ok(tx) = state.github_wake.lock() {
        let _ = tx.send(todo_id);
    }
    if todo_id.is_none() {
        if let Ok(tx) = state.cloud_wake.lock() {
            let _ = tx.send(());
        }
    }
}

fn is_web_url(url: &str) -> bool {
    url.starts_with("https://") || url.starts_with("http://")
}

/// Web pages macOS asks the app to open: kept for the page, which may not be
/// up yet (the app launched for them), and the window brought forward.
fn open_asked(app: &AppHandle, urls: Vec<tauri::Url>) {
    let pages: Vec<String> = urls.into_iter().map(String::from).filter(|u| is_web_url(u)).collect();
    if pages.is_empty() {
        return;
    }
    if let Ok(mut opened) = app.state::<AppState>().opened.lock() {
        opened.extend(pages);
    }
    show_window(app);
    let _ = app.emit(OPENED_EVENT, ());
}

/// The web pages macOS asked the app to open since the page last took them.
#[tauri::command]
fn take_opened(state: State<AppState>) -> Result<Vec<String>, String> {
    Ok(std::mem::take(&mut *state.opened.lock().map_err(err)?))
}

/// Opens a page in the default browser; a Slack permalink in the Slack app.
#[tauri::command(async)]
fn open_link(slack: State<slack::Slack>, url: String) -> Result<(), String> {
    if !is_web_url(&url) {
        return Err(format!("開けない URL です: {url}"));
    }
    open_url(&slack::app_link(&slack, &url).unwrap_or(url))
}

/// Opens a Slack permalink a page links to in the Slack app, not in the
/// pane; false for any other address. Called on the main thread, so the
/// opening is not waited for.
fn open_in_slack(app: &AppHandle, url: &str) -> bool {
    let Some(link) = slack::app_link(&app.state::<slack::Slack>(), url) else { return false };
    std::thread::spawn(move || {
        if let Err(e) = open_url(&link) {
            eprintln!("{e}");
        }
    });
    true
}

#[tauri::command(async)]
fn open_session(state: State<AppState>, session_id: String, target: Option<String>) -> Result<(), String> {
    if target.as_deref() == Some("herdr") {
        if launch::is_cloud_session(&session_id) {
            return Err("Cloud のセッションは herdr では開けません".into());
        }
        return if focus_in_herdr(&session_id) { Ok(()) } else { resume_in_herdr(&state, &session_id) };
    }
    jump_to_session(&session_id, target.as_deref() == Some("desktop"))
}

/// Shows a session where it runs: its herdr pane, else Desktop (which
/// resumes a finished or archived one). `desktop` skips the herdr lookup.
/// Asks the page to open a cloud session as it is set to: its web page in
/// the browser pane, or Claude Desktop.
const OPEN_CLOUD_EVENT: &str = "open-cloud";
/// Asks the page to open a local session in the in-app terminal (see `terminal_resume`).
const OPEN_LOCAL_EVENT: &str = "open-local";

#[derive(Clone, Serialize)]
struct OpenCloud {
    session_id: String,
}

/// Opens a session from a notification: a cloud one as the
/// page is set to open them, a local one where it runs (see `jump_to_session`).
/// With the in-app terminal chosen, the page opens local sessions too.
fn open_from_outside(app: &AppHandle, session_id: &str) -> Result<(), String> {
    let cloud = launch::is_cloud_session(session_id);
    if !cloud && !app.state::<AppState>().in_app_terminal.load(Ordering::Relaxed) {
        return jump_to_session(session_id, false);
    }
    show_window(app);
    let event = if cloud { OPEN_CLOUD_EVENT } else { OPEN_LOCAL_EVENT };
    app.emit(event, OpenCloud { session_id: session_id.into() }).map_err(err)
}

fn jump_to_session(session_id: &str, desktop: bool) -> Result<(), String> {
    if !desktop && !launch::is_cloud_session(session_id) && focus_in_herdr(session_id) {
        return Ok(());
    }
    let local = cts_core::desktop::find_local_id(&home().join(DESKTOP_SESSIONS_DIR), session_id);
    open_url(&launch::jump_url(session_id, local.as_deref()))
}

/// Reopens a session that no longer runs anywhere: `claude --resume` in a new
/// herdr workspace at the folder it ran in, which is where its transcript lives.
fn resume_in_herdr(state: &AppState, session_id: &str) -> Result<(), String> {
    let TerminalRun { cwd, title, command, .. } = resume_run(state, session_id)?;
    start_in_herdr(state, &cwd, &title, &command, true, of_subtask(state, session_id))?;
    cli("open").args(["-a", TERMINAL_APP]).status().map(|_| ()).map_err(err)
}

fn todo_or_err(db: &Db, id: i64) -> Result<Todo, String> {
    db.get_todo(id).map_err(err)?.ok_or_else(|| format!("todo {id} not found"))
}

/// A terminal session needs some folder; a todo without one starts at home.
fn terminal_cwd(todo: &Todo) -> String {
    todo.cwd.clone().unwrap_or_else(|| home().to_string_lossy().into())
}

/// Where a review runs: on Cloud, or in herdr on the Mac.
#[derive(Deserialize, Clone, Copy, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
enum ReviewRunner {
    Cloud,
    Herdr,
}

/// Reviews the PR at `url` in a session linked to no todo, started behind
/// (nothing comes forward): on Cloud, or in a herdr workspace not shown
/// in the repository's folder `cwd`. With `auto`
/// it submits on its own. Returns its session id (Codex picks its own, which
/// herdr reports: `discover_sessions` knows it by its prompt).
#[tauri::command(async)]
fn start_review(state: State<AppState>, url: String, repo: String, title: String, agent: cts_core::Agent, auto: bool, runner: ReviewRunner, cwd: Option<String>, options: Option<StartOptions>) -> Result<Option<String>, String> {
    run_review(&state, ReviewRequest { url, repo, title, agent, auto, runner, cwd, options }, false)
}

/// Everything `start_review` takes; a PR marked for auto review keeps it as
/// JSON (`auto_reviews.settings`) to start the next review from.
#[derive(Deserialize)]
struct ReviewRequest {
    url: String,
    repo: String,
    title: String,
    agent: cts_core::Agent,
    auto: bool,
    runner: ReviewRunner,
    cwd: Option<String>,
    options: Option<StartOptions>,
}

/// Asked again for a review the user already did: the new commits are what to look at.
const REREVIEW_NOTE: &str = "このPRは以前にもレビューしています。前回のレビュー以降に追加されたコミットと、前回の指摘が直っているかを中心に見てください。";

fn run_review(state: &AppState, req: ReviewRequest, rereview: bool) -> Result<Option<String>, String> {
    let ReviewRequest { url, repo, title, agent, auto, runner, cwd, options } = req;
    let mut prompt = launch::review_prompt(&url, agent, auto, runner == ReviewRunner::Cloud);
    if rereview {
        prompt = format!("{prompt}\n\n{REREVIEW_NOTE}");
    }
    let mut opts = options.unwrap_or_default();
    // A review runs in auto mode, whatever the repository's settings say
    // (on Cloud as a control request ahead of its prompt, cloud::apply_options).
    if agent == cts_core::Agent::Claude {
        opts.permission_mode = Some(launch::PermissionMode::Auto);
    }
    if runner == ReviewRunner::Cloud {
        if agent == cts_core::Agent::Codex {
            return Err("Codex のレビューは herdr でだけ動きます".into());
        }
        let db = open_db()?;
        let id = cts_core::cloud::create_review_session(&db, &repo, &title, &prompt, &opts)?;
        // Its PR, for putting it away once the review is in (clean_reviews).
        db.record_review_session(&id, &url, auto).map_err(err)?;
        return Ok(Some(id));
    }
    let TerminalRun { cwd, title: label, command, session, .. } = quick_agent_run(Some(&prompt), cwd, Some(title.clone()), Some(agent), &opts);
    if let Some(id) = &session {
        let db = state.db.lock().map_err(err)?;
        db.record_session(id, &cwd, SessionState::Idle).map_err(err)?;
        db.set_session_title(id, &title).map_err(err)?;
        db.record_review_session(id, &url, auto).map_err(err)?;
    }
    start_in_herdr(state, &cwd, &label, &command, false, false)?;
    Ok(session)
}

/// Marks the PR to be reviewed on its own whenever the user is asked again,
/// with `settings` (the `start_review` request as JSON); None unmarks it.
/// With `start_now` a request already asking is reviewed at once, not only the next.
#[tauri::command(async)]
fn set_auto_review(app: AppHandle, state: State<AppState>, url: String, settings: Option<String>, start_now: bool) -> Result<(), String> {
    if let Some(settings) = &settings {
        serde_json::from_str::<ReviewRequest>(settings).map_err(|e| format!("auto review settings: {e}"))?;
    }
    state.db.lock().map_err(err)?.set_auto_review(&url, settings.as_deref()).map_err(err)?;
    if start_now && settings.is_some() {
        start_asking_reviews(&app, |p| p.url == url)?;
    }
    Ok(())
}

/// Starts the reviews of the PRs that already ask the user (and `which`
/// picks), as marking them for auto review means: not only the next request.
fn start_asking_reviews(app: &AppHandle, which: impl Fn(&PrView) -> bool) -> Result<(), String> {
    let db = open_db()?;
    for p in review_requests()?.iter().filter(|p| which(p)) {
        if let Err(e) = start_auto_review(app, &db, &p.repo, &p.url, &p.title) {
            eprintln!("auto review {}: {e}", p.url);
        }
    }
    Ok(())
}

/// The flag that has the app tend Renovate's PRs: approve them once their
/// checks pass, look into the ones that fail, and tell the user what stalls.
const RENOVATE_APPROVE_FLAG: &str = "renovate_auto_approve";
/// How often the PRs are looked at (a `gh pr list` per repository).
const RENOVATE_APPROVE_INTERVAL_SECS: i64 = 300;
const RENOVATE_AUTHORS: [&str; 4] = ["renovate", "app/renovate", "renovate[bot]", "app/renovate[bot]"];
const RENOVATE_APPROVE_BODY: &str = "CI が通っていて、メジャーアップデートを含まないため、自動でアプルーブしました（Shosai）。";
const RENOVATE_VIEW_FIELDS: &str = "number,url,title,body,isDraft,headRefOid,statusCheckRollup,reviews,createdAt";
/// The setting naming the repositories (`owner/name`, a line each) whose Renovate PRs are seen through to the merge, whoever they ask to review.
const RENOVATE_REPOS_SETTING: &str = "renovate_repos";
const RENOVATE_LIST_LIMIT: &str = "50";
/// Renovate rebases a PR when it carries this label (its `rebaseLabel`, by default).
const RENOVATE_REBASE_LABEL: &str = "rebase";
const RENOVATE_DIAGNOSIS_TITLE: &str = "Renovate 診断: ";
/// Diagnoses running at once, so many red PRs do not start as many sessions.
const RENOVATE_DIAGNOSES_AT_ONCE: usize = 3;
/// A diagnosis that has not answered by then is given up on.
const RENOVATE_DIAGNOSIS_WAIT_SECS: i64 = 3600;

#[tauri::command(async)]
fn renovate_auto_approve(state: State<AppState>) -> Result<bool, String> {
    state.db.lock().map_err(err)?.flag(RENOVATE_APPROVE_FLAG).map_err(err)
}

#[tauri::command(async)]
fn set_renovate_auto_approve(state: State<AppState>, on: bool) -> Result<(), String> {
    state.db.lock().map_err(err)?.set_flag(RENOVATE_APPROVE_FLAG, on).map_err(err)
}

#[tauri::command(async)]
fn renovate_repos(state: State<AppState>) -> Result<Vec<String>, String> {
    state.db.lock().map_err(err)?.setting_lines(RENOVATE_REPOS_SETTING).map_err(err)
}

#[tauri::command(async)]
fn set_renovate_repos(state: State<AppState>, repos: Vec<String>) -> Result<(), String> {
    state.db.lock().map_err(err)?.set_setting_lines(RENOVATE_REPOS_SETTING, &repos).map_err(err)
}

/// The Renovate PRs only the user can move on, and why.
#[tauri::command(async)]
fn renovate_stuck(state: State<AppState>) -> Result<Vec<cts_core::RenovatePr>, String> {
    state.db.lock().map_err(err)?.renovate_stuck().map_err(err)
}

/// The open Renovate PRs (as `gh pr view` shows them) of the RENOVATE_REPOS_SETTING repositories, and
/// of the others that ask the user for a review; false when a repository
/// could not be listed (so what is missing is not taken for merged).
fn renovate_views(db: &Db, prs: &[PrView]) -> (Vec<serde_json::Value>, bool) {
    let Ok(repos) = db.setting_lines(RENOVATE_REPOS_SETTING) else { return (Vec::new(), false) };
    let parse = |json: Result<String, String>| json.and_then(|j| serde_json::from_str::<serde_json::Value>(&j).map_err(|e| format!("gh output: {e}")));
    let mut views = Vec::new();
    let mut complete = true;
    for repo in &repos {
        let listed = parse(gh(&["pr", "list", "--repo", repo, "--author", "app/renovate", "--state", "open", "--limit", RENOVATE_LIST_LIMIT, "--json", RENOVATE_VIEW_FIELDS]));
        match listed {
            Ok(serde_json::Value::Array(list)) => views.extend(list),
            Ok(_) => complete = false,
            Err(e) => {
                eprintln!("{e}");
                complete = false;
            }
        }
    }
    for p in prs.iter().filter(|p| RENOVATE_AUTHORS.contains(&p.author.as_str()) && !repos.contains(&p.repo)) {
        match parse(gh(&["pr", "view", &p.url, "--json", RENOVATE_VIEW_FIELDS])) {
            Ok(v) => views.push(v),
            Err(e) => {
                eprintln!("{e}");
                complete = false;
            }
        }
    }
    (views, complete)
}

/// Sees each Renovate PR a step on, when the flag is on: approves the green
/// ones that jump no major version (again after each new commit, as a push
/// drops an approval), has a session look into the red ones, and marks the
/// ones only the user can move on (`cts_core::github::renovate_step`).
/// Looked at every RENOVATE_APPROVE_INTERVAL_SECS.
fn tend_renovate_prs(app: &AppHandle, db: &Db, prs: &[PrView]) {
    static LAST: AtomicI64 = AtomicI64::new(0);
    if !db.flag(RENOVATE_APPROVE_FLAG).unwrap_or(false) {
        return;
    }
    let now = cts_core::now();
    if now - LAST.load(Ordering::Relaxed) < RENOVATE_APPROVE_INTERVAL_SECS {
        return;
    }
    LAST.store(now, Ordering::Relaxed);
    let Some(me) = github_login() else { return };
    let mut stuck = collect_renovate_diagnoses(db);
    let (views, complete) = renovate_views(db, prs);
    for v in &views {
        let (Some(url), Some(head)) = (v["url"].as_str(), v["headRefOid"].as_str()) else { continue };
        let Some((repo, number)) = cts_core::github::pr_ref(url) else { continue };
        let title = v["title"].as_str().unwrap_or_default();
        let age = now - v["createdAt"].as_str().and_then(launch::iso_to_epoch).unwrap_or(now);
        let record = db.renovate_pr(url).ok().flatten().map(|r| cts_core::github::RenovateRecord { state: r.state, head: r.head });
        let verdict = cts_core::github::renovate_verdict(v, &me);
        let label = format!("{repo}#{number} {title}");
        match cts_core::github::renovate_step(&verdict, record.as_ref(), head, age) {
            cts_core::github::RenovateStep::Wait => {}
            cts_core::github::RenovateStep::Approve => {
                let payload = serde_json::json!({"event": "APPROVE", "body": RENOVATE_APPROVE_BODY}).to_string();
                match post_review(url, &payload) {
                    Ok(()) => {
                        let _ = db.forget_renovate_pr(url).map_err(|e| eprintln!("{e}"));
                        let url = url.to_string();
                        post_banner(app, "Renovate を自動アプルーブ", label, None, move |app| open_pr_page(app, url));
                    }
                    Err(e) => eprintln!("{e}"),
                }
            }
            cts_core::github::RenovateStep::Diagnose(failed) => {
                let running = db.renovate_prs().map(|rs| rs.iter().filter(|r| r.state == "diagnosing").count()).unwrap_or(usize::MAX);
                if running >= RENOVATE_DIAGNOSES_AT_ONCE {
                    continue;
                }
                if let Err(e) = start_renovate_diagnosis(db, &repo, url, title, head, &failed) {
                    eprintln!("renovate diagnosis {url}: {e}");
                }
            }
            cts_core::github::RenovateStep::Stuck(reason) => stuck.extend(mark_renovate_stuck(db, url, title, head, &reason)),
        }
    }
    if complete {
        let open: Vec<String> = views.iter().filter_map(|v| v["url"].as_str().map(Into::into)).collect();
        let _ = db.keep_renovate_prs(&open).map_err(|e| eprintln!("{e}"));
    }
    notify_renovate_stuck(app, stuck);
}

fn open_pr_page(app: &AppHandle, url: String) -> Result<(), String> {
    show_window(app);
    app.emit(OPEN_URL_EVENT, OpenUrl { url }).map_err(err)
}

/// Marks the PR as the user's; Some(url, line) the first time, for the notice.
fn mark_renovate_stuck(db: &Db, url: &str, title: &str, head: &str, reason: &str) -> Option<(String, String)> {
    match db.set_renovate_pr(url, title, "stuck", reason, head, None) {
        Ok(true) => {
            let (repo, number) = cts_core::github::pr_ref(url)?;
            Some((url.to_string(), format!("{repo}#{number} {reason}")))
        }
        Ok(false) => None,
        Err(e) => {
            eprintln!("{e}");
            None
        }
    }
}

/// One notice for the PRs that just became the user's (a lot may at once, at the first look).
fn notify_renovate_stuck(app: &AppHandle, news: Vec<(String, String)>) {
    match news.len() {
        0 => {}
        1 => {
            let (url, label) = news.into_iter().next().expect("one");
            post_banner(app, "Renovate が止まっています", label, None, move |app| open_pr_page(app, url));
        }
        n => post_banner(app, "Renovate が止まっています", format!("{n} 件の PR があなたの確認を待っています"), None, |app| {
            show_window(app);
            Ok(())
        }),
    }
}

/// Starts the Cloud session that finds why the PR's checks fail.
fn start_renovate_diagnosis(db: &Db, repo: &str, url: &str, title: &str, head: &str, failed: &[String]) -> Result<(), String> {
    let prompt = launch::renovate_diagnosis_prompt(url, failed);
    let opts = StartOptions { permission_mode: Some(launch::PermissionMode::Auto), ..Default::default() };
    let id = cts_core::cloud::create_review_session(db, repo, &format!("{RENOVATE_DIAGNOSIS_TITLE}{title}"), &prompt, &opts)?;
    db.set_renovate_pr(url, title, "diagnosing", "", head, Some(&id)).map_err(err)?;
    Ok(())
}

/// Acts on what each finished diagnosis found: a `rebase` is asked of Renovate
/// (its label); a `fix` and a `human` are the user's, with the reason and the
/// proposed fix. One that never answered is given up on.
fn collect_renovate_diagnoses(db: &Db) -> Vec<(String, String)> {
    let now = cts_core::now();
    let mut stuck = Vec::new();
    for r in db.renovate_prs().unwrap_or_default().into_iter().filter(|r| r.state == "diagnosing") {
        let Some(id) = r.session_id.as_deref() else { continue };
        let Ok(Some(session)) = db.get_session(id) else { continue };
        if !matches!(session.state, SessionState::Idle | SessionState::Ended) {
            continue;
        }
        let found = cts_core::cloud::recent_entries(id).ok().and_then(|entries| cts_core::transcript::diagnosis(&entries));
        let Some(d) = found else {
            if session.state == SessionState::Ended || now - r.since > RENOVATE_DIAGNOSIS_WAIT_SECS {
                stuck.extend(mark_renovate_stuck(db, &r.url, &r.title, &r.head, "CI が失敗していますが、診断の結果が返りませんでした"));
                let _ = put_review_away(db, id).map_err(|e| eprintln!("{e}"));
            }
            continue;
        };
        if d.action == "rebase" {
            match ask_renovate_rebase(&r.url) {
                Ok(()) => {
                    let _ = db.set_renovate_pr(&r.url, &r.title, "rebased", &d.reason, &r.head, None).map_err(|e| eprintln!("{e}"));
                }
                Err(e) => stuck.extend(mark_renovate_stuck(db, &r.url, &r.title, &r.head, &format!("rebase を頼めませんでした: {e}"))),
            }
        } else {
            let fix = if d.fix.is_empty() { String::new() } else { format!(" 修正案: {}", d.fix) };
            stuck.extend(mark_renovate_stuck(db, &r.url, &r.title, &r.head, &format!("{}{fix}", d.reason)));
        }
        let _ = put_review_away(db, id).map_err(|e| eprintln!("{e}"));
    }
    stuck
}

/// Labels the PR so Renovate rebases it (the API makes the label if the repository has none).
fn ask_renovate_rebase(url: &str) -> Result<(), String> {
    let (repo, number) = cts_core::github::pr_ref(url).ok_or_else(|| format!("PR の URL ではありません: {url}"))?;
    gh(&["api", &format!("repos/{repo}/issues/{number}/labels"), "--method", "POST", "-f", &format!("labels[]={RENOVATE_REBASE_LABEL}")]).map(|_| ())
}

/// The PRs marked for auto review.
#[tauri::command(async)]
fn auto_review_urls(state: State<AppState>) -> Result<Vec<String>, String> {
    state.db.lock().map_err(err)?.auto_review_urls().map_err(err)
}

/// Marks the repository (`owner/name`) so each review asked of the user in it
/// starts on its own, with `settings` (a `ReviewRequest` as JSON whose `url`
/// and `title` are replaced by each PR's); None unmarks it.
#[tauri::command(async)]
fn set_auto_review_repo(app: AppHandle, state: State<AppState>, repo: String, settings: Option<String>, start_now: bool) -> Result<(), String> {
    if let Some(settings) = &settings {
        serde_json::from_str::<ReviewRequest>(settings).map_err(|e| format!("auto review settings: {e}"))?;
    }
    state.db.lock().map_err(err)?.set_auto_review_repo(&repo, settings.as_deref()).map_err(err)?;
    if start_now && settings.is_some() {
        start_asking_reviews(&app, |p| p.repo == repo)?;
    }
    Ok(())
}

/// The repositories marked for auto review.
#[tauri::command(async)]
fn auto_review_repos(state: State<AppState>) -> Result<Vec<String>, String> {
    state.db.lock().map_err(err)?.auto_review_repos().map_err(err)
}

/// Stops a review: a Cloud one is archived, a herdr one's workspace closed,
/// and it leaves the lists.
#[tauri::command(async)]
fn stop_review(state: State<AppState>, session_id: String) -> Result<(), String> {
    put_review_away(&*state.db.lock().map_err(err)?, &session_id)
}

/// A review session done with (submitted or stopped): archived on Cloud, its
/// herdr workspace closed, and off the lists.
fn put_review_away(db: &Db, session_id: &str) -> Result<(), String> {
    if launch::is_cloud_session(session_id) {
        let errors = cts_core::cloud::archive_sessions(db, &[session_id.to_string()])?;
        if !errors.is_empty() {
            return Err(errors.join("; "));
        }
    } else {
        close_herdr_workspace(session_id)?;
    }
    db.hide_session(session_id).map_err(err)
}

fn herdr(args: &[&str]) -> Result<String, String> {
    let out = cli("herdr").args(args).output().map_err(|e| format!("herdr: {e}"))?;
    if !out.status.success() {
        return Err(format!("herdr {}: {}", args.join(" "), String::from_utf8_lossy(&out.stderr)));
    }
    Ok(String::from_utf8_lossy(&out.stdout).into())
}

fn running_herdr_sessions() -> Vec<String> {
    cli("herdr")
        .args(["session", "list"])
        .output()
        .map(|out| cts_core::herdr::running_sessions(&String::from_utf8_lossy(&out.stdout)))
        .unwrap_or_default()
}

/// The herdr session new workspaces go to (see `herdr::pick_session`).
fn herdr_target(state: &AppState) -> Option<String> {
    let picked = state.herdr_session.lock().ok()?.clone();
    cts_core::herdr::pick_session(&running_herdr_sessions(), picked.as_deref())
}

/// Opens a workspace in the picked herdr session and runs `command` in it;
/// a `subtask`'s in the subtasks' herdr session beside it (started when it
/// does not run), so 作業 shows a parent's pane and a subtask's side by side.
/// Without `--session` herdr talks to its default session, which may not run.
fn start_in_herdr(state: &AppState, cwd: &str, label: &str, command: &str, focus: bool, subtask: bool) -> Result<(), String> {
    let session = herdr_target(state).ok_or("herdr のセッションが動いていません")?;
    let session = if subtask {
        let sub = cts_core::herdr::subtasks_session(&session);
        cts_core::herdr::ensure_session(&sub, || cli("herdr"))?;
        sub
    } else {
        session
    };
    let workspace = cts_core::herdr::start_workspace(herdr, Some(&session), cwd, label, command, focus)?;
    // Its own connection: a caller may hold the app's. Not an Err: the
    // command runs already, and callers fall back to starting it elsewhere.
    if let Err(e) = open_db().and_then(|db| db.watch_herdr_workspace(&session, &workspace).map_err(err)) {
        eprintln!("{e}");
    }
    Ok(())
}

/// Closes the workspaces opened here whose agent has exited (closing the
/// session in its pane), so they do not stay behind as bare shells.
fn close_finished_workspaces(db: &Db) {
    let watched = match db.herdr_watched() {
        Ok(w) => w,
        Err(e) => return eprintln!("{e}"),
    };
    for (session, mut workspaces) in watched {
        let panes = match herdr(&["--session", &session, "pane", "list"]).and_then(|out| serde_json::from_str(&out).map_err(|e| format!("herdr pane list: {e}"))) {
            Ok(panes) => panes,
            Err(e) => {
                eprintln!("{e}");
                continue;
            }
        };
        for workspace in cts_core::herdr::finished_workspaces(&mut workspaces, &panes) {
            if let Err(e) = herdr(&["--session", &session, "workspace", "close", &workspace]) {
                eprintln!("{e}");
            }
        }
        if let Err(e) = db.set_herdr_watched(&session, &workspaces) {
            eprintln!("{e}");
        }
    }
}

/// Whether the todo is a subtask, whose sessions run in the subtasks' herdr session.
fn is_subtask(state: &AppState, todo_id: Option<i64>) -> bool {
    let Some(id) = todo_id else { return false };
    state.db.lock().ok().and_then(|db| db.get_todo(id).ok().flatten()).is_some_and(|t| t.parent_id.is_some())
}

/// Whether the session is a subtask's.
fn of_subtask(state: &AppState, session_id: &str) -> bool {
    let todo = state.db.lock().ok().and_then(|db| db.get_session(session_id).ok().flatten()).and_then(|s| s.todo_id);
    is_subtask(state, todo)
}

#[derive(Serialize)]
struct HerdrSessions {
    running: Vec<String>,
    picked: Option<String>,
    /// Where a new workspace would go now.
    target: Option<String>,
}

#[tauri::command(async)]
fn herdr_sessions(state: State<AppState>) -> Result<HerdrSessions, String> {
    let running = running_herdr_sessions();
    let picked = state.herdr_session.lock().map_err(err)?.clone();
    let target = cts_core::herdr::pick_session(&running, picked.as_deref());
    Ok(HerdrSessions { running, picked, target })
}

/// Picks the herdr session for new workspaces; None goes back to the default rule.
#[tauri::command(async)]
fn set_herdr_session(state: State<AppState>, name: Option<String>) -> Result<(), String> {
    *state.herdr_session.lock().map_err(err)? = name.filter(|n| !n.is_empty());
    Ok(())
}

/// A command for a terminal, where to run it and what to call its tab.
#[derive(Serialize)]
struct TerminalRun {
    cwd: String,
    title: String,
    command: String,
    /// The Claude session it runs, when known.
    session: Option<String>,
    /// The herdr session it attaches to, for a session running in herdr.
    herdr: Option<String>,
}

/// Registers a session for the todo (so it is linked before it starts) and
/// returns the `claude --session-id` command that runs it, with `body` (else
/// the todo's own) as its first prompt.
fn prepare_terminal(state: &AppState, todo_id: i64, opts: &StartOptions, body: Option<String>) -> Result<TerminalRun, String> {
    if opts.agent == cts_core::Agent::Codex {
        // Codex picks its own session id: herdr finds the session, and its first prompt's marker links it.
        let db = state.db.lock().map_err(err)?;
        let todo = todo_or_err(&db, todo_id)?;
        let body = match body {
            Some(b) => b,
            None => db.session_prompt(&todo, false).map_err(err)?,
        };
        let command = launch::session_command(opts.agent, None, opts, &launch::start_prompt(todo.id, &launch::codex_body(&body)));
        return Ok(TerminalRun { cwd: terminal_cwd(&todo), title: todo.title, command, session: None, herdr: None });
    }
    let db = state.db.lock().map_err(err)?;
    let todo = todo_or_err(&db, todo_id)?;
    let cwd = terminal_cwd(&todo);
    let body = match body {
        Some(b) => b,
        None => db.session_prompt(&todo, opts.plan).map_err(err)?,
    };
    // Registered up front so the session is linked before it starts.
    let session_id = uuid::Uuid::new_v4().to_string();
    db.register_session(&session_id, &cwd, &todo.title, Some(todo.id)).map_err(err)?;
    let command = launch::session_command(opts.agent, Some(&session_id), opts, &launch::start_prompt(todo.id, &body));
    Ok(TerminalRun { cwd, title: todo.title, command, session: Some(session_id), herdr: None })
}

/// Starts `claude --session-id` for the todo in herdr (an error if herdr is
/// down), linked before it starts. `focus` brings the new workspace forward.
/// Returns the session's id.
fn launch_terminal(state: &AppState, todo_id: i64, focus: bool, opts: &StartOptions, body: Option<String>) -> Result<String, String> {
    let TerminalRun { cwd, title, command, session, .. } = prepare_terminal(state, todo_id, opts, body)?;
    start_in_herdr(state, &cwd, &title, &command, focus, is_subtask(state, Some(todo_id)))?;
    Ok(session.unwrap_or_default())
}

/// Creates a cloud session for the todo and returns its `cse_…` id, with
/// `body` (else the todo's own) as its first prompt.
fn launch_cloud(state: &AppState, todo_id: i64, opts: &StartOptions, body: Option<String>) -> Result<String, String> {
    let todo = todo_or_err(&*state.db.lock().map_err(err)?, todo_id)?;
    if opts.plan {
        // Planning creates subtasks through the Mac's MCP server, which Cloud sessions cannot reach.
        return Err("計画させるときは herdr で始めます（計画は Mac の Claude がサブタスクを作ります）".into());
    }
    // Without a GitHub repository the session runs with no checkout, which is fine for a question.
    let repos = launch::github_repos(&repos_of_todo(state, &todo));
    let db = state.db.lock().map_err(err)?;
    let body = match body {
        Some(b) => b,
        None => db.session_prompt(&todo, false).map_err(err)?,
    };
    cts_core::cloud::create_session(&db, todo.id, &repos, &todo.title, &body, opts)
}

#[tauri::command(async)]
fn start_terminal(state: State<AppState>, todo_id: i64, options: Option<StartOptions>) -> Result<(), String> {
    // Started behind: neither herdr's view nor the terminal app comes forward (opening it does).
    launch_terminal(&state, todo_id, false, &options.unwrap_or_default(), None).map(|_| ())
}

/// Starts a cloud session and returns its id; nothing comes forward (the
/// page makes its tab behind).
#[tauri::command(async)]
fn start_cloud(state: State<AppState>, todo_id: i64, options: Option<StartOptions>) -> Result<String, String> {
    launch_cloud(&state, todo_id, &options.unwrap_or_default(), None)
}

#[derive(Deserialize)]
struct GhRepo {
    #[serde(rename = "nameWithOwner")]
    name_with_owner: String,
}

#[derive(Deserialize)]
struct GhIssue {
    number: i64,
    title: String,
    url: String,
    repository: GhRepo,
    #[serde(rename = "updatedAt")]
    updated_at: String,
}

#[derive(Serialize)]
struct IssueView {
    number: i64,
    title: String,
    url: String,
    repo: String,
    updated_at: String,
    /// Checkout found under the ghq root, if any.
    cwd: Option<String>,
}

fn ghq_root() -> Option<PathBuf> {
    let out = cli("ghq").arg("root").output().ok()?;
    out.status.success().then(|| PathBuf::from(String::from_utf8_lossy(&out.stdout).trim()))
}

/// Open issues assigned to the user that are not todos yet.
#[tauri::command(async)]
fn gh_issues(state: State<AppState>) -> Result<Vec<IssueView>, String> {
    let out = gh(&["search", "issues", "--assignee", "@me", "--state", "open", "--limit", GH_ISSUE_LIMIT,
                   "--json", "number,title,url,repository,updatedAt"])?;
    let issues: Vec<GhIssue> = serde_json::from_str(&out).map_err(|e| format!("gh output: {e}"))?;
    let known: HashSet<String> = state.db.lock().map_err(err)?.issue_urls().map_err(err)?.into_iter().collect();
    let root = ghq_root();
    Ok(issues
        .into_iter()
        .filter(|i| !known.contains(&i.url))
        .map(|i| IssueView {
            cwd: root.as_deref().and_then(|r| launch::ghq_cwd(r, &i.url)).map(|p| p.to_string_lossy().into()),
            number: i.number,
            title: i.title,
            url: i.url,
            repo: i.repository.name_with_owner,
            updated_at: i.updated_at,
        })
        .collect())
}

#[derive(Deserialize)]
struct IssueImport {
    title: String,
    url: String,
    cwd: Option<String>,
}

#[tauri::command(async)]
fn import_issues(state: State<AppState>, issues: Vec<IssueImport>) -> Result<usize, String> {
    let db = state.db.lock().map_err(err)?;
    for i in &issues {
        db.create_todo(NewTodo {
            title: i.title.clone(),
            issue_url: Some(i.url.clone()),
            cwd: i.cwd.clone(),
            memo: None,
            repos: Vec::new(),
            parent_id: None,
        })
        .map_err(err)?;
    }
    Ok(issues.len())
}

#[derive(Serialize)]
struct LocalRepo {
    /// `owner/repo`
    key: String,
    path: String,
}

fn git_dirs(root: &std::path::Path) -> Vec<PathBuf> {
    std::fs::read_dir(root)
        .into_iter()
        .flatten()
        .flatten()
        .map(|e| e.path())
        .filter(|p| p.join(".git").exists())
        .collect()
}

/// Checkouts on this machine: `<ghq root>/github.com/<owner>/<repo>` and the
/// children of the REPO_ROOTS_SETTING folders, keyed by `owner/repo`.
#[tauri::command(async)]
fn local_repos(state: State<AppState>) -> Result<Vec<LocalRepo>, String> {
    let mut dirs = Vec::new();
    if let Some(ghq) = ghq_root() {
        for owner in std::fs::read_dir(ghq.join("github.com")).into_iter().flatten().flatten() {
            dirs.extend(git_dirs(&owner.path()));
        }
    }
    for root in state.db.lock().map_err(err)?.setting_lines(REPO_ROOTS_SETTING).map_err(err)? {
        dirs.extend(git_dirs(&home().join(root)));
    }
    let mut repos: Vec<LocalRepo> = Vec::new();
    for dir in dirs {
        let path = dir.to_string_lossy().to_string();
        let Some(key) = repo_of_cwd(&state, &path) else { continue };
        // ghq checkouts come first, so they win over a second clone elsewhere.
        if !repos.iter().any(|r| r.key == key) {
            repos.push(LocalRepo { key, path });
        }
    }
    repos.sort_by(|a, b| a.key.to_lowercase().cmp(&b.key.to_lowercase()));
    Ok(repos)
}

/// How long one `gh` may take. A request the network dropped (while the Mac
/// slept) never ends, and held the GitHub sync for good.
const GH_TIMEOUT: Duration = Duration::from_secs(60);
/// How often a command run with a timeout is checked on.
const COMMAND_POLL: Duration = Duration::from_millis(100);

/// Runs `cmd` for its output, killing it after `timeout`.
fn output_within(cmd: &mut Command, timeout: Duration) -> std::io::Result<std::process::Output> {
    fn drain(pipe: Option<impl std::io::Read + Send + 'static>) -> std::thread::JoinHandle<Vec<u8>> {
        std::thread::spawn(move || {
            let mut buf = Vec::new();
            if let Some(mut pipe) = pipe {
                let _ = pipe.read_to_end(&mut buf);
            }
            buf
        })
    }
    let mut child = cmd.stdout(std::process::Stdio::piped()).stderr(std::process::Stdio::piped()).spawn()?;
    let (stdout, stderr) = (drain(child.stdout.take()), drain(child.stderr.take()));
    let started = std::time::Instant::now();
    let status = loop {
        if let Some(status) = child.try_wait()? {
            break status;
        }
        if started.elapsed() > timeout {
            let _ = child.kill();
            let _ = child.wait();
            return Err(std::io::Error::new(std::io::ErrorKind::TimedOut, format!("{} 秒たっても終わりません", timeout.as_secs())));
        }
        std::thread::sleep(COMMAND_POLL);
    };
    Ok(std::process::Output { status, stdout: stdout.join().unwrap_or_default(), stderr: stderr.join().unwrap_or_default() })
}

fn gh(args: &[&str]) -> Result<String, String> {
    let what = args.iter().take(2).cloned().collect::<Vec<_>>().join(" ");
    let out = output_within(cli("gh").args(args), GH_TIMEOUT).map_err(|e| format!("gh {what}: {e}"))?;
    if !out.status.success() {
        return Err(format!("gh {what}: {}", String::from_utf8_lossy(&out.stderr).trim()));
    }
    Ok(String::from_utf8_lossy(&out.stdout).trim().to_string())
}

/// Opens a GitHub issue for the todo in its first repository and links it.
#[tauri::command(async)]
fn create_issue(state: State<AppState>, todo_id: i64) -> Result<Todo, String> {
    let todo = todo_or_err(&*state.db.lock().map_err(err)?, todo_id)?;
    let repo = launch::github_repos(&repos_of_todo(&state, &todo))
        .into_iter()
        .next()
        .ok_or("issue を作るリポジトリがありません。リポジトリ欄で owner/repo を選んでください")?;
    let body = todo.memo.clone().unwrap_or_default();
    let out = gh(&["issue", "create", "-R", &repo, "--title", &todo.title, "--body", &body])?;
    let url = out.lines().last().unwrap_or_default().to_string();
    if !url.starts_with("https://") {
        return Err(format!("gh issue create の出力から URL が取れません: {out}"));
    }
    let db = state.db.lock().map_err(err)?;
    db.update_todo(todo_id, TodoPatch { issue_url: Some(url), ..Default::default() }).map_err(err)?;
    db.set_issue_state(todo_id, "open").map_err(err)?;
    todo_or_err(&db, todo_id)
}

#[tauri::command(async)]
fn close_issue(state: State<AppState>, todo_id: i64) -> Result<(), String> {
    let todo = todo_or_err(&*state.db.lock().map_err(err)?, todo_id)?;
    let url = todo.issue_url.ok_or("issue が紐づいていません")?;
    gh(&["issue", "close", &url])?;
    state.db.lock().map_err(err)?.set_issue_state(todo_id, "closed").map_err(err)?;
    Ok(())
}

fn mark_done(db: &Db, todo: &Todo) {
    if todo.status != Status::Done {
        if let Err(e) = db.update_todo(todo.id, TodoPatch { status: Some(Status::Done), ..Default::default() }) {
            eprintln!("{e}");
        }
    }
}

/// Bytes read from the end of a transcript to find its latest gitBranch.
const TRANSCRIPT_TAIL_BYTES: u64 = 256 * 1024;
/// How many ended sessions of no todo the board carries (作業's 終了したセッション).
const ENDED_IN_BOARD: usize = 50;
/// Bytes read to find what a session made: a whole turn, its tools' output
/// however long (the html skill's call comes well before the file it writes).
const ARTIFACT_TAIL_BYTES: u64 = 4 * 1024 * 1024;

/// The last `bytes` of a local session's transcript, `~/.claude/projects/*/<id>.jsonl`.
fn transcript_tail(session_id: &str, bytes: u64) -> Option<String> {
    use std::io::{Read, Seek, SeekFrom};
    let projects = home().join(".claude/projects");
    let file = std::fs::read_dir(projects)
        .ok()?
        .flatten()
        .map(|d| d.path().join(format!("{session_id}.jsonl")))
        .find(|p| p.exists())?;
    let mut f = std::fs::File::open(file).ok()?;
    let len = f.metadata().ok()?.len();
    f.seek(SeekFrom::Start(len.saturating_sub(bytes))).ok()?;
    let mut buf = Vec::new();
    f.read_to_end(&mut buf).ok()?;
    Some(String::from_utf8_lossy(&buf).into())
}

/// Latest non-default branch a local session worked on, from its transcript.
fn transcript_branch(session_id: &str) -> Option<String> {
    launch::last_git_branch(&transcript_tail(session_id, TRANSCRIPT_TAIL_BYTES)?)
}

/// Keeps the claude.ai artifacts and docs a session made, with its todo.
fn keep_artifacts(session: &Session) {
    let entries = if launch::is_cloud_session(&session.session_id) {
        match cts_core::cloud::recent_entries(&session.session_id) {
            Ok(e) => e,
            Err(e) => return eprintln!("{e}"),
        }
    } else {
        cts_core::transcript::parse_jsonl(&transcript_tail(&session.session_id, ARTIFACT_TAIL_BYTES).unwrap_or_default())
    };
    let found = cts_core::transcript::artifacts(&entries);
    if found.is_empty() {
        return;
    }
    let db = match open_db() {
        Ok(db) => db,
        Err(e) => return eprintln!("{e}"),
    };
    for f in found {
        // A day's digest's session: what it publishes is the digest.
        if let Err(e) = db.digest_made_by(&session.session_id, &f.url) {
            eprintln!("{e}");
        }
        let a = cts_core::NewArtifact { url: f.url, title: f.title, kind: f.kind, session_id: Some(session.session_id.clone()), todo_id: session.todo_id };
        if let Err(e) = db.add_artifact(a) {
            eprintln!("{e}");
        }
    }
}

/// Puts an artifact under a todo (none: under none).
#[tauri::command(async)]
fn link_artifact(state: State<AppState>, id: i64, todo_id: Option<i64>) -> Result<(), String> {
    state.db.lock().map_err(err)?.link_artifact(id, todo_id).map_err(err)
}

/// Takes an artifact off the list (it is not found again).
#[tauri::command(async)]
fn forget_artifact(state: State<AppState>, id: i64) -> Result<(), String> {
    state.db.lock().map_err(err)?.forget_artifact(id).map_err(err)
}

/// Opens a file an artifact is (one a session registered), with its app.
#[tauri::command(async)]
fn open_path(path: String) -> Result<(), String> {
    if !std::path::Path::new(&path).exists() {
        return Err(format!("{path} がもうありません"));
    }
    cli("open").arg(&path).status().map_err(err)?.success().then_some(()).ok_or_else(|| format!("{path} を開けませんでした"))
}

/// A session's latest messages (session_entries); Codex's rollouts are not read.
fn entries_of(session: &Session) -> Option<Vec<serde_json::Value>> {
    (session.agent != cts_core::Agent::Codex).then(|| session_entries(&session.session_id)).flatten()
}

/// What a session waiting for a reply asks.
fn session_question(session: &Session) -> Option<String> {
    cts_core::transcript::question(&entries_of(session)?)
}

/// What 作業's cards show of each session (Claude's, not Codex's): its last
/// reply, model and context, from its transcript (local) or events (cloud).
/// One that cannot be read is left out.
#[tauri::command]
async fn session_peeks(ids: Vec<String>) -> Result<std::collections::HashMap<String, cts_core::transcript::Peek>, String> {
    tauri::async_runtime::spawn_blocking(move || ids.into_iter().filter_map(|id| Some((id.clone(), cts_core::transcript::peek(&session_entries(&id)?)))).collect())
        .await
        .map_err(err)
}

/// A Claude session's latest entries: its transcript's tail (local) or its events (cloud).
fn session_entries(id: &str) -> Option<Vec<serde_json::Value>> {
    if launch::is_cloud_session(id) {
        cts_core::cloud::recent_entries(id).map_err(|e| eprintln!("{e}")).ok()
    } else {
        Some(cts_core::transcript::parse_jsonl(&transcript_tail(id, TRANSCRIPT_TAIL_BYTES)?))
    }
}

/// The model that picks the model a session starts with (自動).
const PICK_MODEL: &str = "haiku";

/// 自動: the model and effort for todo `todo_id`'s session, from what it is to do.
#[tauri::command]
async fn pick_model(state: State<'_, AppState>, todo_id: i64, plan: bool, prompt: Option<String>) -> Result<cts_core::pick::Pick, String> {
    let todo = state.db.lock().map_err(err)?.get_todo(todo_id).map_err(err)?.ok_or_else(|| format!("todo #{todo_id} がありません"))?;
    let first = prompt.or(todo.prompt).unwrap_or_default();
    tauri::async_runtime::spawn_blocking(move || {
        let models = claude_models();
        let ask = cts_core::pick::prompt(&todo.title, todo.memo.as_deref().unwrap_or_default(), &first, plan, &models);
        let answer = ask::claude(&ask, Some(&cts_core::pick::schema(&models)), Some(PICK_MODEL), None)?;
        cts_core::pick::parse(&answer, &models).ok_or_else(|| format!("モデルを選べませんでした: {answer}"))
    })
    .await
    .map_err(err)?
}

/// The model that sums up where a session stands (one line, often).
const SUMMARY_MODEL: &str = "haiku";

/// Where a session stands, in one line Claude writes from its latest
/// messages (作業's cards); none when they cannot be read or say nothing yet.
#[tauri::command]
async fn session_summary(id: String) -> Result<Option<String>, String> {
    tauri::async_runtime::spawn_blocking(move || {
        let Some(entries) = session_entries(&id) else { return Ok(None) };
        let digest = cts_core::transcript::digest(&entries, cts_core::transcript::SUMMARY_SOURCE_CHARS);
        if digest.is_empty() {
            return Ok(None);
        }
        let answer = ask::claude(&cts_core::transcript::summary_prompt(&digest), None, Some(SUMMARY_MODEL), None)?;
        Ok(answer.as_str().map(|t| t.trim().to_string()).filter(|t| !t.is_empty()))
    })
    .await
    .map_err(err)?
}

#[tauri::command]
async fn usage() -> Result<Vec<cts_core::usage::Limit>, String> {
    tauri::async_runtime::spawn_blocking(cts_core::cloud::usage).await.map_err(err)?
}

#[tauri::command(async)]
fn set_parent(state: State<AppState>, todo_id: i64, parent_id: Option<i64>) -> Result<Todo, String> {
    state.db.lock().map_err(err)?.set_parent(todo_id, parent_id).map_err(err)
}

const GH_PR_LIMIT: &str = "50";
const GH_PR_FIELDS: &str = "number,title,url,repository,author,updatedAt,isDraft,body";

#[derive(Deserialize)]
struct GhAuthor {
    login: String,
}

#[derive(Deserialize)]
struct GhPr {
    number: i64,
    title: String,
    url: String,
    repository: GhRepo,
    author: GhAuthor,
    #[serde(rename = "updatedAt")]
    updated_at: String,
    #[serde(rename = "isDraft")]
    is_draft: bool,
    #[serde(default)]
    body: String,
}

#[derive(Serialize)]
struct PrView {
    number: i64,
    title: String,
    url: String,
    repo: String,
    author: String,
    updated_at: String,
    is_draft: bool,
    body: String,
}

#[derive(Serialize)]
struct PrLists {
    /// Open PRs asking the user for a review.
    review: Vec<PrView>,
    /// Open PRs the user opened: their stage, CI and reviews.
    mine: Vec<cts_core::github::MyPr>,
}

/// Open PRs, leaving out archived repositories' (they can no longer move).
/// The open PRs asking for the user's review: asked of them (again, too,
/// after they reviewed), or of a team of theirs while they have not reviewed
/// it (a team's request stays after its member's review is in).
fn review_requests() -> Result<Vec<PrView>, String> {
    let mut prs = search_prs(&["user-review-requested:@me"])?;
    for p in search_prs(&["review-requested:@me", "-reviewed-by:@me"])? {
        if !prs.iter().any(|q| q.url == p.url) {
            prs.push(p);
        }
    }
    Ok(prs)
}

fn search_prs(query: &[&str]) -> Result<Vec<PrView>, String> {
    let mut args = vec!["search", "prs", "--state", "open", "--archived=false", "--limit", GH_PR_LIMIT, "--json", GH_PR_FIELDS, "--"];
    args.extend_from_slice(query);
    let json = gh(&args)?;
    let prs: Vec<GhPr> = serde_json::from_str(&json).map_err(|e| format!("gh output: {e}"))?;
    Ok(prs
        .into_iter()
        .map(|p| PrView {
            number: p.number,
            title: p.title,
            url: p.url,
            repo: p.repository.name_with_owner,
            author: p.author.login,
            updated_at: p.updated_at,
            is_draft: p.is_draft,
            body: p.body,
        })
        .collect())
}

fn my_prs() -> Result<Vec<cts_core::github::MyPr>, String> {
    let json = gh(&["api", "graphql", "-f", &format!("query={}", cts_core::github::MY_PRS_QUERY)])?;
    let resp: serde_json::Value = serde_json::from_str(&json).map_err(|e| format!("gh output: {e}"))?;
    Ok(cts_core::github::parse_my_prs(&resp))
}

/// The models Codex offers (its own cache), for picking one to start it with.
#[tauri::command(async)]
fn codex_models() -> Vec<cts_core::codex::Model> {
    std::fs::read_to_string(home().join(cts_core::codex::MODELS_CACHE))
        .ok()
        .and_then(|t| serde_json::from_str(&t).ok())
        .map(|v| cts_core::codex::models(&v))
        .unwrap_or_default()
}

/// The newest Claude model of each family, as Claude Code last fetched them
/// (its config read each time, so a new one shows once Claude Code has seen it).
#[tauri::command(async)]
fn claude_models() -> Vec<cts_core::models::Model> {
    let config = std::fs::read_to_string(home().join(cts_core::models::CONFIG)).ok().and_then(|t| serde_json::from_str(&t).ok()).unwrap_or_default();
    cts_core::models::latest(&config)
}

/// The Claude session herdr session `name` shows (its focused pane), for the
/// title over an in-app terminal attached to it.
#[tauri::command(async)]
fn herdr_focused(name: String) -> Option<String> {
    let out = cli("herdr").args(["--session", &name, "agent", "list"]).output().ok()?;
    let agents: serde_json::Value = serde_json::from_slice(&out.stdout).ok()?;
    cts_core::herdr::agent_states(&agents).into_iter().find(|a| a.focused).map(|a| a.session_id)
}

/// The pane layout of the tab herdr session `name` shows, to put a drag's
/// copy back with the wrapped lines joined at the pane's width.
#[tauri::command(async)]
fn herdr_layout(name: String) -> Option<serde_json::Value> {
    let out = cli("herdr").args(["--session", &name, "api", "snapshot"]).output().ok()?;
    cts_core::herdr::focused_layout(&serde_json::from_slice(&out.stdout).ok()?)
}

#[tauri::command]
async fn gh_prs() -> Result<PrLists, String> {
    tauri::async_runtime::spawn_blocking(|| Ok(PrLists { review: review_requests()?, mine: my_prs()? }))
        .await
        .map_err(err)?
}

/// Tells the page what a tab shows as it loads: `{tab, url, loading}`.
const BROWSER_URL_EVENT: &str = "browser-url";
/// `{tab, url}` when a tab's address changes without a page load.
const BROWSER_ADDRESS_EVENT: &str = "browser-address";

#[derive(Clone, Serialize)]
struct TabAddress {
    tab: String,
    url: String,
}

/// `{tab, title}` when a tab's page title changes.
const BROWSER_TITLE_EVENT: &str = "browser-title";
/// `{url, tab, behind}` for a link a page opens in a new window, which becomes a new tab.
const BROWSER_NEW_TAB_EVENT: &str = "browser-new-tab";
/// `{url}` for a page of the app's own (a PR from a notification), opened in its tab if it has one.
const OPEN_URL_EVENT: &str = "open-url";
/// When macOS has asked the app to open web pages: the page takes them (take_opened).
const OPENED_EVENT: &str = "opened";

#[derive(Clone, Serialize)]
struct OpenUrl {
    url: String,
}

#[derive(Clone, Serialize)]
struct TabUrl {
    tab: String,
    url: String,
    /// True from the start of a load until it finishes.
    loading: bool,
}

#[derive(Clone, Serialize)]
struct TabTitle {
    tab: String,
    title: String,
}

#[derive(Clone, Serialize)]
struct NewTab {
    url: String,
    /// The tab whose page opened it, which it goes next to.
    tab: String,
    /// Opened behind (⌘-click), as a browser does.
    behind: bool,
}

/// Focuses the page's text box (see `focusInput` in browser_page.js).
const FOCUS_INPUT_SCRIPT: &str = "window.__todoSessionsFocusInput?.()";
/// How long after asking a page still gets its text box focused when it loads.
const FOCUS_INPUT_WITHIN: Duration = Duration::from_secs(15);
/// `{tab}` when a page asks for the address bar (⌘L).
const BROWSER_FOCUS_URL_EVENT: &str = "browser-focus-url";
/// When a page asks for a new tab (⌘T).
const BROWSER_OPEN_NEW_TAB_EVENT: &str = "browser-open-new-tab";
/// `{tab, delta}` (-1 or 1) when a page asks for the previous or next tab (⌘⇧[ ⌘⇧]).
const BROWSER_SWITCH_TAB_EVENT: &str = "browser-switch-tab";
/// When ⌘W in the app menu asks to close the shown tab.
const BROWSER_CLOSE_TAB_EVENT: &str = "browser-close-tab";
/// When a page's ⌘⇧E asks to hide (or show) 作業's right side.
const WORK_RIGHT_EVENT: &str = "work-right";
/// `{tab}` when a page's ⌃h hands the typing back to the app's side (the
/// main page already has the keyboard by then), or to the focus mode's left.
const FOCUS_APP_EVENT: &str = "focus-app";
/// `{tab}` when a page takes the keyboard in the focus mode (which side has it).
const PAGE_FOCUSED_EVENT: &str = "page-focused";
/// `{tab, text}` when a page's ⌃l asks for the focus mode's right side, with
/// the text selected in it (to paste there), if any.
const FOCUS_PANE_EVENT: &str = "focus-pane";
/// A page's keys whose action gives a page or terminal the keyboard
/// (switching and closing tabs, ⌃l to the focus mode's right), not the app.
const KEYS_HANDED_ON: [&str; 4] = ["tab-prev", "tab-next", "close-tab", "focus-pane"];
/// When a page's ⌘N asks for a new todo.
const OPEN_NEW_TODO_EVENT: &str = "open-new-todo";
/// `{tab, links}` when a page's ⌘⇧L asks to pick one of the links it shows.
const PAGE_LINKS_EVENT: &str = "page-links";

/// `{host, user}` when a page sent a login not kept yet: asked whether to keep it.
const LOGIN_CAPTURED_EVENT: &str = "login-captured";

#[derive(Clone, Serialize)]
struct LoginAsk {
    host: String,
    user: String,
}

/// The login kept for `host`, read from the Keychain once a run.
fn kept_login(state: &AppState, host: &str) -> Option<logins::Login> {
    let mut cache = state.logins.lock().ok()?;
    cache.entry(host.to_string()).or_insert_with(|| logins::load(host)).clone()
}

/// The answers to LOGIN_CAPTURED_EVENT.
#[derive(Deserialize, Clone, Copy, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
enum LoginAnswer {
    /// Kept in the Keychain, filled in from then on.
    Keep,
    /// Not this time.
    Skip,
    /// Not kept, and the site is not asked about again (until set so).
    Never,
}

/// Sites whose logins are never asked about (LoginAnswer::Never), next to the DB.
const LOGIN_NEVER_FILE: &str = "login-never.json";

/// The answer to LOGIN_CAPTURED_EVENT for the login the page sent.
#[tauri::command(async)]
fn answer_login(state: State<'_, AppState>, answer: LoginAnswer) -> Result<(), String> {
    let Some((site, login)) = state.pending_login.lock().map_err(err)?.take() else { return Ok(()) };
    match answer {
        LoginAnswer::Skip => {}
        LoginAnswer::Never => {
            let mut never = state.login_never.lock().map_err(err)?;
            never.insert(site, true);
            save_kept(LOGIN_NEVER_FILE, &never);
        }
        LoginAnswer::Keep => {
            logins::save(&site, &login)?;
            state.logins.lock().map_err(err)?.insert(site, Some(login));
        }
    }
    Ok(())
}

/// A login kept, as the settings list it (its password is never shown).
#[derive(Serialize)]
struct SavedLogin {
    site: String,
    user: String,
}

#[tauri::command(async)]
fn saved_logins(state: State<'_, AppState>) -> Vec<SavedLogin> {
    logins::sites().into_iter().filter_map(|site| kept_login(&state, &site).map(|l| SavedLogin { user: l.user, site })).collect()
}

/// The sites whose logins are never asked about.
#[tauri::command(async)]
fn never_asked_logins(state: State<'_, AppState>) -> Result<Vec<String>, String> {
    let mut sites: Vec<String> = state.login_never.lock().map_err(err)?.keys().cloned().collect();
    sites.sort();
    Ok(sites)
}

/// Asks about the site's logins again.
#[tauri::command(async)]
fn ask_login_again(state: State<'_, AppState>, site: String) -> Result<(), String> {
    let mut never = state.login_never.lock().map_err(err)?;
    never.remove(&site);
    save_kept(LOGIN_NEVER_FILE, &never);
    Ok(())
}

/// Takes the login kept for `host` out (the Keychain's item too).
#[tauri::command(async)]
fn forget_login(state: State<'_, AppState>, host: String) -> Result<(), String> {
    logins::delete(&host)?;
    state.logins.lock().map_err(err)?.insert(host, None);
    Ok(())
}

#[derive(Clone, Serialize)]
struct TabDelta {
    tab: String,
    delta: i32,
}

#[derive(Clone, Serialize)]
struct TabText {
    tab: String,
    text: Option<String>,
}

/// `{space}` when a page's ⌘1–⌘4 asks for a space.
const SPACE_EVENT: &str = "space";

#[derive(Clone, Serialize)]
struct SpaceAsk {
    space: String,
}

/// Tells every page whether a split view is shown (a page taking the keyboard then says so).
fn focus_mode_script(on: bool) -> String {
    format!("window.__todoSessionsFocusMode = {on}")
}
/// When a page's ⌘K asks for the app's commands.
const OPEN_PALETTE_EVENT: &str = "open-palette";
/// When a page's ⌘⇧K asks for the list of sessions.
const OPEN_SESSIONS_EVENT: &str = "open-sessions";
/// `{tab}` when a cloud session's page asks to archive it (⌘⇧A).
const BROWSER_ARCHIVE_EVENT: &str = "browser-archive";

#[derive(Clone, Serialize)]
struct TabOnly {
    tab: String,
}

/// A link a page shows: its address, and its text if it has some.
#[derive(Clone, Serialize, Deserialize)]
struct PageLink {
    url: String,
    text: Option<String>,
}

#[derive(Clone, Serialize)]
struct PageLinks {
    tab: String,
    links: Vec<PageLink>,
}

/// `{tab, zoom}` when a tab's zoom changes (1.0 is none).
const BROWSER_ZOOM_EVENT: &str = "browser-zoom";
/// The zooms ⌘= and ⌘- step through, as Chrome's.
const ZOOM_STEPS: [f64; 13] = [0.5, 0.67, 0.75, 0.8, 0.9, 1.0, 1.1, 1.25, 1.5, 1.75, 2.0, 2.5, 3.0];
const NO_ZOOM: f64 = 1.0;

#[derive(Clone, Serialize)]
struct TabZoom {
    tab: String,
    zoom: f64,
}

/// The zoom after "in", "out" or "reset" from `zoom`.
fn next_zoom(zoom: f64, action: &str) -> Option<f64> {
    let (first, last) = (ZOOM_STEPS[0], ZOOM_STEPS[ZOOM_STEPS.len() - 1]);
    match action {
        "in" => Some(ZOOM_STEPS.into_iter().find(|&z| z > zoom).unwrap_or(last)),
        "out" => Some(ZOOM_STEPS.into_iter().rev().find(|&z| z < zoom).unwrap_or(first)),
        "reset" => Some(NO_ZOOM),
        _ => None,
    }
}

/// Zooms tab `tab` "in", "out" or "reset".
fn zoom_tab(app: &AppHandle, tab: &str, action: &str) -> Result<(), String> {
    let current = cef_browser::zoom(app, tab).ok_or("このタブは開いていません")?;
    let zoom = next_zoom(current, action).ok_or_else(|| format!("unknown zoom {action}"))?;
    cef_browser::set_zoom(app, tab, zoom)?;
    if let Some(host) = cef_browser::url(app, tab).as_deref().and_then(host_of) {
        let state = app.state::<AppState>();
        let mut zooms = state.zooms.lock().map_err(err)?;
        if (zoom - NO_ZOOM).abs() < f64::EPSILON {
            zooms.remove(&host);
        } else {
            zooms.insert(host, zoom);
        }
        save_kept(ZOOMS_FILE, &zooms);
    }
    let (win, id) = cef_browser::split(tab);
    app.emit_to(win, BROWSER_ZOOM_EVENT, TabZoom { tab: id.to_string(), zoom }).map_err(err)
}

/// "in", "out" or "reset" the zoom of a tab.
#[tauri::command(async)]
fn browser_zoom(app: AppHandle, webview: tauri::Webview, tab: String, action: String) -> Result<(), String> {
    zoom_tab(&app, &tab_key(&webview, &tab)?, &action)
}

/// How far below the main webview's top the page starts. The main webview
/// runs under the title bar and the page's viewport begins below it
/// (`viewport` is the page's innerHeight), while a tab is placed from the
/// window's top, so the page's coordinates are shifted by this.
fn page_top(webview: &tauri::Webview, viewport: f64) -> f64 {
    let scale = webview.window().scale_factor().unwrap_or(1.0);
    webview.bounds().map(|b| (b.size.to_logical::<f64>(scale).height - viewport).max(0.0)).unwrap_or(0.0)
}

/// Where a tab goes, from the placeholder's rectangle in its window's page.
fn browser_rect(webview: &tauri::Webview, x: f64, y: f64, width: f64, height: f64, viewport: f64) -> cef_browser::PageRect {
    cef_browser::PageRect { x, y: y + page_top(webview, viewport), width, height }
}

/// The key of tab `tab` in the window of the page that names it.
fn tab_key(webview: &tauri::Webview, tab: &str) -> Result<String, String> {
    Ok(cef_browser::key(webview.label(), tab_id(tab)?))
}

/// A tab's id; tab ids come from the page, so only plain ones pass.
fn tab_id(tab: &str) -> Result<&str, String> {
    if tab.is_empty() || !tab.chars().all(|c| c.is_ascii_alphanumeric()) {
        return Err(format!("bad tab id {tab:?}"));
    }
    Ok(tab)
}

/// What a page asked of the app: one of browser_page.js's `todo-sessions://` URLs,
/// which carry this run's token (`todo-sessions://<action>/<token>?...`); one
/// without it comes from the page's own scripts and is dropped.
fn page_message(app: &AppHandle, tab: &str, url: &tauri::Url) {
    if url.path().trim_start_matches('/') != cef_browser::page_token() {
        return;
    }
    // A login the page sent: asked about (by host and user only) unless it is the one kept.
    if url.host_str() == Some("login-captured") {
        let param = |name: &str| url.query_pairs().find(|(k, _)| k == name).map(|(_, v)| v.into_owned()).unwrap_or_default();
        let host = cef_browser::url(app, tab).and_then(|u| site_of(&u));
        if let Some(host) = host {
            let login = logins::Login { user: param("u"), password: param("p") };
            let state = app.state::<AppState>();
            let never = state.login_never.lock().is_ok_and(|n| n.contains_key(&host));
            if !never && !login.user.is_empty() && !login.password.is_empty() && kept_login(&state, &host).as_ref() != Some(&login) {
                let user = login.user.clone();
                if let Ok(mut pending) = state.pending_login.lock() {
                    *pending = Some((host.clone(), login));
                }
                let _ = app.emit(LOGIN_CAPTURED_EVENT, LoginAsk { host, user });
            }
        }
        return;
    }
    // The page keeps the keyboard for these too.
    if let Some(action) = url.host_str().and_then(|h| h.strip_prefix("zoom-")) {
        if let Err(e) = zoom_tab(app, tab, action) {
            eprintln!("zoom: {e}");
        }
        return;
    }
    // Translating where it is (translate.rs): the page keeps the keyboard.
    let param = |name: &str| url.query_pairs().find(|(k, _)| k == name).map(|(_, v)| v.into_owned()).unwrap_or_default();
    match url.host_str() {
        // A ctrl-click on a link: the default browser.
        Some("open-outside") => {
            let link = param("u");
            if let Err(e) = if is_web_url(&link) { open_url(&link) } else { Err(format!("開けない URL です: {link}")) } {
                eprintln!("{e}");
            }
            return;
        }
        // ⌘⇧G: the page (or its selection) for ChatGPT to explain, in its window's right.
        Some("ask-chatgpt") => {
            let (win, id) = cef_browser::split(tab);
            let ask = AskPage { tab: id.to_string(), url: param("u"), title: param("t"), text: param("x"), selected: param("s") == "1" };
            let _ = app.emit_to(win, ASK_CHATGPT_EVENT, ask);
            return;
        }
        Some("translate") => return translate::on_blocks(app, tab, &param("b")),
        Some("translate-selection") => return translate::on_selection(app, tab, param("i").parse().unwrap_or(0), param("t")),
        Some("translated") => return translate::on_translated(app, tab, param("on") == "1"),
        // The video in the middle of X's view (x_video.rs), or none, or one coming.
        Some("x-video") => {
            let num = |name: &str| param(name).parse().unwrap_or(0.0);
            let spot = x_video::Spot { x: num("x"), y: num("y"), width: num("w"), height: num("h"), viewport_width: num("vw"), top: num("t") };
            return x_video::show(app, tab, param("i"), spot);
        }
        Some("x-video-hide") => return x_video::hide(tab),
        Some("x-video-ahead") => return x_video::prefetch(app, param("i")),
        // A post on X's home timeline, to fold away if not about engineering.
        Some("x-post") => return readings::on_post(app, tab, param("i"), param("t")),
        // Kept to read (⌘⇧D, a link ⌥-clicked, X's bookmark button): the page keeps the keyboard.
        Some("bookmark") => {
            let reading = NewReading {
                kind: serde_json::from_value(serde_json::Value::String(param("k"))).unwrap_or_default(),
                url: param("u"),
                title: param("t"),
                text: Some(param("x")).filter(|x| !x.is_empty()),
                chapters: serde_json::from_str(&param("c")).unwrap_or_default(),
                links: serde_json::from_str(&param("l")).unwrap_or_default(),
            };
            if let Err(e) = readings::add(app, reading, param("s") == "1") {
                eprintln!("bookmark: {e}");
            }
            return;
        }
        // A book's chapter read to its end.
        Some("chapter-read") => {
            if let Err(e) = app.state::<AppState>().db.lock().map_err(err).and_then(|db| db.mark_chapter_read(&param("u")).map_err(err)) {
                eprintln!("chapter-read: {e}");
            }
            return;
        }
        _ => {}
    }
    // Only telling: the page keeps the keyboard.
    if url.host_str() == Some("page-focused") {
        let (win, id) = cef_browser::split(tab);
        let _ = app.emit_to(win, PAGE_FOCUSED_EVENT, TabOnly { tab: id.to_string() });
        return;
    }
    // Keys typed next belong in the app (its address bar, a dialog),
    // but for the ones handing the keyboard on to a page or terminal
    // themselves: passing through the app would mark its side for a moment.
    let hands_on = matches!(url.host_str(), Some(h) if KEYS_HANDED_ON.contains(&h));
    // Asks about the page's own tabs go to its window; the app's (a space, ⌘K, a todo) to the main one.
    let (win, id) = cef_browser::split(tab);
    let app_wide = matches!(url.host_str(), Some("new-todo" | "palette" | "sessions" | "space"));
    let to = if app_wide { MAIN_WINDOW } else { win };
    if app_wide {
        show_window(app);
    }
    if let Some(page) = app.get_webview(to).filter(|_| !hands_on) {
        let _ = page.set_focus();
    }
    let tab = id.to_string();
    let _ = match url.host_str() {
        Some("new-tab") => app.emit_to(to, BROWSER_OPEN_NEW_TAB_EVENT, ()),
        Some("new-todo") => app.emit_to(to, OPEN_NEW_TODO_EVENT, ()),
        Some("tab-prev") => app.emit_to(to, BROWSER_SWITCH_TAB_EVENT, TabDelta { tab, delta: -1 }),
        Some("tab-next") => app.emit_to(to, BROWSER_SWITCH_TAB_EVENT, TabDelta { tab, delta: 1 }),
        Some("archive") => app.emit_to(to, BROWSER_ARCHIVE_EVENT, TabOnly { tab }),
        Some("palette") => app.emit_to(to, OPEN_PALETTE_EVENT, ()),
        Some("sessions") => app.emit_to(to, OPEN_SESSIONS_EVENT, ()),
        Some("focus-app") => app.emit_to(to, FOCUS_APP_EVENT, TabOnly { tab }),
        Some("focus-pane") => {
            let text = url.query_pairs().find(|(k, _)| k == "text").map(|(_, v)| v.into_owned());
            app.emit_to(to, FOCUS_PANE_EVENT, TabText { tab, text })
        }
        Some("space") => app.emit_to(to, SPACE_EVENT, SpaceAsk { space: url.query_pairs().find(|(k, _)| k == "s").map(|(_, v)| v.into_owned()).unwrap_or_default() }),
        Some("close-tab") => app.emit_to(to, BROWSER_CLOSE_TAB_EVENT, TabOnly { tab }),
        Some("work-right") => app.emit_to(to, WORK_RIGHT_EVENT, ()),
        // The page's word on its links: only web pages are offered.
        Some("page-links") => {
            let links = serde_json::from_str::<Vec<PageLink>>(&param("l")).unwrap_or_default().into_iter().filter(|l| is_web_url(&l.url)).collect();
            app.emit_to(to, PAGE_LINKS_EVENT, PageLinks { tab, links })
        }
        _ => app.emit_to(to, BROWSER_FOCUS_URL_EVENT, TabOnly { tab }),
    };
}

/// What a page (or one of its frames) is given as it loads: the app's keys,
/// and whether the focus mode is on.
fn page_setup_scripts(app: &AppHandle) -> Vec<String> {
    let state = app.state::<AppState>();
    let mut scripts = Vec::new();
    if state.focus_mode.load(Ordering::Relaxed) {
        scripts.push(focus_mode_script(true));
    }
    if let Ok(keys) = state.page_keys.lock() {
        scripts.push(page_keys_script(&keys));
    }
    scripts
}

/// A tab's page began or finished loading.
fn tab_load(app: &AppHandle, tab: &str, url: String, loading: bool) {
    // A page leaving takes X's video player (x_video.rs) with it.
    if loading {
        x_video::hide(tab);
    }
    // The page begins without the keys and the focus mode, which are set by eval. At the
    // start of a load as well as its end: a page slow to finish (a session's, just opened)
    // would leave the app's keys (⌃h ⌃l) dead until then.
    let state = app.state::<AppState>();
    for script in page_setup_scripts(app) {
        let _ = cef_browser::eval(app, tab, &script);
    }
    // A page asked to take the typing (see `browser_focus`) once it has loaded.
    if !loading {
        keep_site_zoom(app, tab, &url);
        translate::on_load(app, tab, &url);
        // A site with a kept login has it filled in (and sent) by the page's script.
        if let Some(host) = site_of(&url) {
            if let Some(login) = kept_login(&state, &host) {
                let args = serde_json::to_string(&(host, &login.user, &login.password)).unwrap_or_default();
                let _ = cef_browser::eval(app, tab, &format!("window.__todoSessionsFill?.(...{args})"));
            }
        }
        let asked = state.focus_input.lock().ok().and_then(|mut m| m.remove(tab));
        if asked.is_some_and(|at| at.elapsed() < FOCUS_INPUT_WITHIN) {
            let _ = cef_browser::eval(app, tab, FOCUS_INPUT_SCRIPT);
        }
    }
    let (win, id) = cef_browser::split(tab);
    let _ = app.emit_to(win, BROWSER_URL_EVENT, TabUrl { tab: id.to_string(), url, loading });
}

/// A tab's page changed its title.
fn tab_title_changed(app: &AppHandle, tab: &str, title: String) {
    let (win, id) = cef_browser::split(tab);
    let _ = app.emit_to(win, BROWSER_TITLE_EVENT, TabTitle { tab: id.to_string(), title });
}

/// A tab's address changed, with or without a load (history pushState).
fn tab_address_changed(app: &AppHandle, tab: &str, url: String) {
    let (win, id) = cef_browser::split(tab);
    let _ = app.emit_to(win, BROWSER_ADDRESS_EVENT, TabAddress { tab: id.to_string(), url });
}

/// A page asks for a new window; true lets it open as one. A sized window is
/// a popup (sign-in pages rely on those); a plain "open in new window" link
/// becomes a tab instead, next to `tab`, `behind` it for a ⌘-click.
fn tab_new_window(app: &AppHandle, tab: &str, url: String, sized: bool, behind: bool) -> bool {
    if !sized && !open_in_slack(app, &url) {
        let (win, id) = cef_browser::split(tab);
        let _ = app.emit_to(win, BROWSER_NEW_TAB_EVENT, NewTab { url, tab: id.to_string(), behind });
    }
    sized
}

/// Kept across restarts, beside the database: the sites' zooms and their answers about the microphone and camera.
const ZOOMS_FILE: &str = "zooms.json";
const SITE_PERMISSIONS_FILE: &str = "site-permissions.json";

fn kept_path(file: &str) -> PathBuf {
    db_path().parent().map(|d| d.join(file)).unwrap_or_else(|| PathBuf::from(file))
}

/// A kept map (none yet, or unreadable: empty, said once).
fn load_kept<V: serde::de::DeserializeOwned>(file: &str) -> HashMap<String, V> {
    let path = kept_path(file);
    match std::fs::read(&path) {
        Ok(bytes) => serde_json::from_slice(&bytes).unwrap_or_else(|e| {
            eprintln!("{}: {e}", path.display());
            HashMap::new()
        }),
        Err(_) => HashMap::new(),
    }
}

fn save_kept<V: Serialize>(file: &str, map: &HashMap<String, V>) {
    let path = kept_path(file);
    if let Err(e) = serde_json::to_vec_pretty(map).map_err(err).and_then(|b| std::fs::write(&path, b).map_err(err)) {
        eprintln!("{}: {e}", path.display());
    }
}

fn host_of(url: &str) -> Option<String> {
    url.parse::<tauri::Url>().ok().and_then(|u| u.host_str().map(String::from))
}

/// A page's site as its login is kept: its host, and its port when it has one
/// (as the page's `URL.host` says it).
fn site_of(url: &str) -> Option<String> {
    let u = url.parse::<tauri::Url>().ok()?;
    let host = u.host_str()?;
    Some(u.port().map_or_else(|| host.to_string(), |p| format!("{host}:{p}")))
}

/// A site's page takes the zoom kept for the site (Chromium keeps zoom per
/// site while it runs, not across restarts).
fn keep_site_zoom(app: &AppHandle, tab: &str, url: &str) {
    let Some(host) = host_of(url) else { return };
    let kept = app.state::<AppState>().zooms.lock().ok().and_then(|z| z.get(&host).copied()).unwrap_or(NO_ZOOM);
    if cef_browser::zoom(app, tab).is_some_and(|now| (now - kept).abs() > f64::EPSILON) && cef_browser::set_zoom(app, tab, kept).is_ok() {
        let (win, id) = cef_browser::split(tab);
        let _ = app.emit_to(win, BROWSER_ZOOM_EVENT, TabZoom { tab: id.to_string(), zoom: kept });
    }
}

/// Where a download goes: the Downloads folder, under a name not taken there.
fn download_path(name: &str) -> PathBuf {
    let dir = home().join("Downloads");
    // A name from the page: only its last part, so it stays in the folder.
    let name = std::path::Path::new(name).file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_else(|| "download".into());
    dir.join(cts_core::files::unique_name(&name, |n| dir.join(n).exists()))
}

/// `{path, name}` when a page's download has finished.
const BROWSER_DOWNLOADED_EVENT: &str = "browser-downloaded";

#[derive(Clone, Serialize)]
struct Downloaded {
    path: String,
    name: String,
}

fn download_finished(app: &AppHandle, path: String) {
    let name = std::path::Path::new(&path).file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
    let _ = app.emit(BROWSER_DOWNLOADED_EVENT, Downloaded { path, name });
}

/// Shows a downloaded file in the Finder.
#[tauri::command(async)]
fn reveal_in_finder(path: String) -> Result<(), String> {
    let status = cli("open").args(["-R", &path]).status().map_err(err)?;
    status.success().then_some(()).ok_or_else(|| format!("open -R failed: {status}"))
}

/// `{id, tab, kind, message, default}` when a page shows an alert, confirm or prompt.
const PAGE_DIALOG_EVENT: &str = "page-dialog";

#[derive(Clone, Serialize)]
struct PageDialog {
    id: u64,
    tab: String,
    kind: &'static str,
    message: String,
    default: String,
}

fn page_dialog(app: &AppHandle, tab: &str, id: u64, kind: &'static str, message: String, default: String) {
    let (win, tab) = cef_browser::split(tab);
    let _ = app.emit_to(win, PAGE_DIALOG_EVENT, PageDialog { id, tab: tab.to_string(), kind, message, default });
}

/// The user's answer to a page's dialog: OK (with what was typed for a prompt) or cancel.
#[tauri::command(async)]
fn answer_page_dialog(app: AppHandle, id: u64, ok: bool, text: Option<String>) -> Result<(), String> {
    cef_browser::answer_dialog(&app, id, ok, text)
}

/// `{id, site, camera}` when a site asks for the microphone (or the camera) and was not answered before.
const SITE_PERMISSION_EVENT: &str = "site-permission";
/// Chromium's bit for the camera in what a site asks for.
const VIDEO_CAPTURE: u32 = 2;

#[derive(Clone, Serialize)]
struct SitePermissionAsk {
    id: u64,
    site: String,
    camera: bool,
}

/// The answer kept for a site's ask for the microphone or camera.
fn site_permission(app: &AppHandle, site: &str) -> Option<bool> {
    app.state::<AppState>().site_permissions.lock().ok()?.get(site).copied()
}

fn ask_site_permission(app: &AppHandle, id: u64, site: String, asked: u32) {
    let _ = app.emit(SITE_PERMISSION_EVENT, SitePermissionAsk { id, site, camera: asked & VIDEO_CAPTURE != 0 });
}

/// The user's answer to SITE_PERMISSION_EVENT, kept for the site.
#[tauri::command(async)]
fn answer_site_permission(app: AppHandle, state: State<'_, AppState>, id: u64, site: String, allow: bool) -> Result<(), String> {
    let mut kept = state.site_permissions.lock().map_err(err)?;
    kept.insert(site, allow);
    save_kept(SITE_PERMISSIONS_FILE, &kept);
    drop(kept);
    cef_browser::answer_media(&app, id, allow)
}

/// The sites' kept answers about the microphone and camera, for the settings.
#[tauri::command(async)]
fn site_permissions(state: State<'_, AppState>) -> Result<HashMap<String, bool>, String> {
    Ok(state.site_permissions.lock().map_err(err)?.clone())
}

/// Takes a site's kept answer out: it is asked again next time.
#[tauri::command(async)]
fn forget_site_permission(state: State<'_, AppState>, site: String) -> Result<(), String> {
    let mut kept = state.site_permissions.lock().map_err(err)?;
    kept.remove(&site);
    save_kept(SITE_PERMISSIONS_FILE, &kept);
    Ok(())
}

/// Shows tab `tab` with `url` in the browser pane: a Chromium view laid over
/// the main window at the given rectangle (logical pixels), created on first
/// use, with the other tabs hidden behind it (but `keep`, shown beside it in
/// the focus mode). An open tab goes to `url` only with `go`. GitHub refuses
/// to be framed, so the pane cannot be an iframe. True when the tab was made
/// now: its page has nothing to take the keys yet (the app's come with the
/// page; see `tab_load`).
#[tauri::command(async)]
#[allow(clippy::too_many_arguments)]
fn browser_open(state: State<'_, AppState>, app: AppHandle, webview: tauri::Webview, tab: String, url: String, x: f64, y: f64, width: f64, height: f64, viewport: f64, go: bool, keep: Option<String>) -> Result<bool, String> {
    // A file on the Mac too: an artifact a session wrote.
    if !is_web_url(&url) && !url.starts_with("file://") {
        return Err(format!("開けない URL です: {url}"));
    }
    let tab = tab_key(&webview, &tab)?;
    let parsed: tauri::Url = url.parse().map_err(err)?;
    // Two opens of a new tab at once (a re-render) would both create it.
    let _one_at_a_time = state.browser_lock.lock().map_err(err)?;
    let keep = keep.map(|k| tab_key(&webview, &k)).transpose()?;
    let shown: Vec<String> = std::iter::once(tab.clone()).chain(keep).collect();
    cef_browser::set_hidden(&app, webview.label(), None, &shown, true)?;
    let rect = browser_rect(&webview, x, y, width, height, viewport);
    if cef_browser::exists(&app, &tab) {
        // Showing the tab again keeps the page the user moved on to; only
        // `go` (the app sending it somewhere) moves it.
        if go && cef_browser::url(&app, &tab).and_then(|u| u.parse::<tauri::Url>().ok()).as_ref() != Some(&parsed) {
            cef_browser::navigate(&app, &tab, parsed.as_str())?;
        }
        cef_browser::set_rect(&app, &tab, rect)?;
        cef_browser::set_hidden(&app, webview.label(), Some(&tab), &[], false)?;
        return Ok(false);
    }
    cef_browser::create(&app, &tab, parsed.as_str(), rect)?;
    Ok(true)
}

/// Follows tab `tab`'s placeholder when the layout changes.
#[tauri::command(async)]
fn browser_bounds(app: AppHandle, webview: tauri::Webview, tab: String, x: f64, y: f64, width: f64, height: f64, viewport: f64) -> Result<(), String> {
    let tab = tab_key(&webview, &tab)?;
    if !cef_browser::exists(&app, &tab) {
        return Ok(());
    }
    cef_browser::set_rect(&app, &tab, browser_rect(&webview, x, y, width, height, viewport))
}

/// Hides tab `tab`, or every tab; they keep their pages for the next open.
#[tauri::command(async)]
fn browser_hide(app: AppHandle, webview: tauri::Webview, tab: Option<String>) -> Result<(), String> {
    let only = tab.as_deref().map(|t| tab_key(&webview, t)).transpose()?;
    cef_browser::set_hidden(&app, webview.label(), only.as_deref(), &[], true)
}

/// The browser's own window (its tabs, pins and address bar), apart from the main one.
const BROWSER_WINDOW: &str = "browser";
const BROWSER_WINDOW_SIZE: (f64, f64) = (1280.0, 860.0);
/// `url` to open as a tab in the browser window.
const BROWSER_WINDOW_OPEN_EVENT: &str = "browser-window-open";

/// Brings the browser window forward (made the first time; closing it only
/// hides it, its tabs kept), with `url` opened as a tab there.
#[tauri::command(async)]
fn browser_window_open(app: AppHandle, state: State<'_, AppState>, url: Option<String>) -> Result<(), String> {
    // A page, a file, or the window's own asks: a pinned page (`pin:<id>`), a new tab page.
    if let Some(url) = &url {
        if !is_web_url(url) && !url.starts_with("file://") && !url.starts_with("pin:") && url != "new-tab" {
            return Err(format!("開けない URL です: {url}"));
        }
    }
    let window = match app.get_webview_window(BROWSER_WINDOW) {
        Some(w) => {
            if let Some(url) = url {
                app.emit_to(BROWSER_WINDOW, BROWSER_WINDOW_OPEN_EVENT, url).map_err(err)?;
            }
            w
        }
        None => {
            // Its page is not up to listen yet: it takes these once it is.
            state.browser_queue.lock().map_err(err)?.extend(url);
            let (width, height) = BROWSER_WINDOW_SIZE;
            tauri::WebviewWindowBuilder::new(&app, BROWSER_WINDOW, tauri::WebviewUrl::App("index.html".into()))
                .title("Shosai ブラウザ")
                .inner_size(width, height)
                .build()
                .map_err(err)?
        }
    };
    window.show().map_err(err)?;
    window.set_focus().map_err(err)?;
    // The window in front is not enough: its page takes the keys (a tab asked for takes them from it as it comes).
    match app.get_webview(BROWSER_WINDOW) {
        Some(page) => page.set_focus().map_err(err),
        None => Ok(()),
    }
}

/// From the browser's window: the main window comes forward, at `space` (⌘1–⌘6) if one is named.
#[tauri::command]
fn main_window_show(app: AppHandle, space: Option<String>) -> Result<(), String> {
    show_window(&app);
    match space {
        Some(space) => app.emit_to(MAIN_WINDOW, SPACE_EVENT, SpaceAsk { space }).map_err(err),
        None => Ok(()),
    }
}

/// `{tab, url, title, text, selected}`: a page (or what is selected in it) for ChatGPT to explain.
const ASK_CHATGPT_EVENT: &str = "ask-chatgpt";

#[derive(Clone, Serialize)]
struct AskPage {
    tab: String,
    url: String,
    title: String,
    text: String,
    selected: bool,
}

/// ⌘⇧G from the app's side: the tab's page sends itself (or its selection) to be explained.
#[tauri::command(async)]
fn browser_ask(app: AppHandle, webview: tauri::Webview, tab: String) -> Result<(), String> {
    cef_browser::eval(&app, &tab_key(&webview, &tab)?, "window.__todoSessionsAskChatgpt?.(String(getSelection() ?? '').trim())")
}

/// Types `text` into ChatGPT's prompt box in tab `tab`, and sends it.
#[tauri::command(async)]
fn browser_ask_type(app: AppHandle, webview: tauri::Webview, tab: String, text: String) -> Result<(), String> {
    cef_browser::eval(&app, &tab_key(&webview, &tab)?, &format!("window.__todoSessionsAsk?.({})", serde_json::to_string(&text).map_err(err)?))
}

/// The pages asked of the browser window before its page was up.
#[tauri::command]
fn browser_window_take(state: State<'_, AppState>) -> Result<Vec<String>, String> {
    Ok(std::mem::take(&mut *state.browser_queue.lock().map_err(err)?))
}

#[tauri::command(async)]
fn browser_close(app: AppHandle, webview: tauri::Webview, tab: String) -> Result<(), String> {
    cef_browser::close(&app, &tab_key(&webview, &tab)?)
}

/// Gives a tab's page the keyboard, as leaving the address bar with Esc does;
/// with `input`, its text box too (ChatGPT's prompt), now or once it loads,
/// and `text` typed into it.
#[tauri::command(async)]
fn browser_focus(app: AppHandle, webview: tauri::Webview, state: State<AppState>, tab: String, input: Option<bool>, text: Option<String>) -> Result<(), String> {
    let id = tab_key(&webview, &tab)?;
    if !cef_browser::exists(&app, &id) {
        return Ok(());
    }
    cef_browser::focus(&app, &id)?;
    if input == Some(true) {
        state.focus_input.lock().map_err(err)?.insert(id.clone(), std::time::Instant::now());
        match text {
            Some(text) => cef_browser::eval(&app, &id, &format!("window.__todoSessionsFocusInput?.({})", serde_json::to_string(&text).map_err(err)?)),
            None => cef_browser::eval(&app, &id, FOCUS_INPUT_SCRIPT),
        }?;
    }
    Ok(())
}

/// A tab's address right now, which a page moving without a load (history
/// pushState) changes without any event.
#[tauri::command(async)]
fn browser_url(app: AppHandle, webview: tauri::Webview, tab: String) -> Result<Option<String>, String> {
    Ok(cef_browser::url(&app, &tab_key(&webview, &tab)?))
}

/// "back", "forward" or "reload" in a tab.
#[tauri::command(async)]
fn browser_go(app: AppHandle, webview: tauri::Webview, tab: String, action: String) -> Result<(), String> {
    cef_browser::go(&app, &tab_key(&webview, &tab)?, &action)
}

/// ⌘⇧D (⌘⇧S, `study`: and read in 学習) from the app's side: the tab's page
/// keeps itself to read, as its own ⌘⇧D does (a book's page with its table of contents).
#[tauri::command(async)]
fn browser_bookmark(app: AppHandle, webview: tauri::Webview, tab: String, study: bool) -> Result<(), String> {
    cef_browser::eval(&app, &tab_key(&webview, &tab)?, &format!("window.__todoSessionsBookmark?.({study})"))
}

/// A PR opened from the branch any of the todo's sessions works on, however
/// the session was started. Only PRs opened after the session started count:
/// a session run on someone's existing branch must not adopt their PR.
fn pr_from_session_branches(db: &Db, todo: &Todo) -> Option<String> {
    let mut todo_repos = launch::github_repos(&todo.repos);
    todo_repos.extend(todo.issue_url.as_deref().and_then(launch::repo_key));
    for s in db.sessions_for_todo(todo.id).ok()? {
        let branch = s.branch.clone().or_else(|| (!launch::is_cloud_session(&s.session_id)).then(|| transcript_branch(&s.session_id)).flatten());
        let Some(branch) = branch else { continue };
        let mut repos = launch::github_repos(&s.repos);
        repos.extend(launch::repo_key(&s.cwd));
        repos.extend(todo_repos.iter().cloned());
        repos.dedup();
        for repo in repos {
            let found = gh(&["pr", "list", "-R", &repo, "--head", &branch, "--state", "all", "--limit", "5", "--json", "url,createdAt"])
                .ok()
                .and_then(|j| serde_json::from_str::<serde_json::Value>(&j).ok())
                .and_then(|v| launch::pr_created_after(&v, s.started_at));
            if found.is_some() {
                return found;
            }
        }
    }
    None
}

/// Links a PR opened from the todo's branch, then records the PR's review
/// stage; a PR that becomes merged marks its todo done.
/// Links a PR to a todo that has none: one opened from a `claude/todo-<id>-`
/// branch, or from the branch any of its sessions works on.
fn discover_pr(db: &Db, todo: &Todo, branch_prs: &mut HashMap<String, serde_json::Value>) {
    if todo.pr_url.is_some() {
        return;
    }
    let mut repos = launch::github_repos(&todo.repos);
    repos.extend(todo.issue_url.as_deref().and_then(launch::repo_key));
    let mut found = None;
    for repo in repos {
        let prs = branch_prs.entry(repo.clone()).or_insert_with(|| {
            gh(&["pr", "list", "-R", &repo, "--state", "all", "--limit", "100", "--json", "url,headRefName"])
                .ok()
                .and_then(|j| serde_json::from_str(&j).ok())
                .unwrap_or_default()
        });
        found = launch::pr_for_todo(prs, todo.id);
        if found.is_some() {
            break;
        }
    }
    if let Some(url) = found.or_else(|| pr_from_session_branches(db, todo)) {
        let _ = db.update_todo(todo.id, TodoPatch { pr_url: Some(url), ..Default::default() });
    }
}

/// Records the state of every linked issue and PR with batched GraphQL
/// queries. A closed issue or a merged PR marks its todo done.
/// The todos each issue / PR URL belongs to, with whether it is their PR.
fn todos_by_url(todos: &[Todo]) -> HashMap<String, Vec<(i64, bool)>> {
    let mut by_url: HashMap<String, Vec<(i64, bool)>> = HashMap::new();
    for t in todos {
        if let Some(u) = t.issue_url.clone().filter(|u| u.contains("/issues/")) {
            by_url.entry(u).or_default().push((t.id, false));
        }
        if let Some(u) = t.pr_url.clone() {
            by_url.entry(u).or_default().push((t.id, true));
        }
    }
    by_url
}

/// The issue to close as the todo's PR merges: its own, unless known to be
/// closed or closed already in this sync (`closed`, for todos sharing it).
fn issue_to_close<'a>(todo: &'a Todo, closed: &HashSet<String>) -> Option<&'a str> {
    todo.issue_url
        .as_deref()
        .filter(|u| u.contains("/issues/") && todo.issue_state.as_deref() != Some("closed") && !closed.contains(*u))
}

fn refresh_states(db: &Db, todos: &[Todo]) {
    let by_url = todos_by_url(todos);
    // Issues closed in this sync: a todo sharing one only records it.
    let mut closed: HashSet<String> = HashSet::new();
    let urls: Vec<String> = by_url.keys().cloned().collect();
    for chunk in urls.chunks(cts_core::github::BATCH_SIZE) {
        let query = cts_core::github::status_query(chunk);
        let Ok(json) = gh(&["api", "graphql", "-f", &format!("query={query}")]) else { continue };
        let Ok(resp) = serde_json::from_str::<serde_json::Value>(&json) else { continue };
        for cts_core::github::ItemStatus { url, state: now, ci } in cts_core::github::parse_statuses(&resp, chunk) {
            for &(id, is_pr) in by_url.get(&url).into_iter().flatten() {
                let Some(todo) = todos.iter().find(|t| t.id == id) else { continue };
                if is_pr {
                    match db.set_ci(id, ci.as_ref()) {
                        // A subtask's CI failing just now goes to its orchestrator.
                        Ok(before) if ci.as_ref().is_some_and(|c| c.state == "failure") && before.as_deref() != Some("failure") => {
                            relay_to_orchestrator(db, todo, launch::SubtaskEvent::CiFailed(ci.as_ref().map(|c| c.failed.clone()).unwrap_or_default()));
                        }
                        Ok(_) => {}
                        Err(e) => eprintln!("{e}"),
                    }
                }
                let before = if is_pr { db.set_pr_state(id, &now) } else { db.set_issue_state(id, &now) };
                let finished = if is_pr { now == "merged" } else { now == "closed" };
                let just_finished = match &before {
                    Ok(b) => finished && b.as_deref() != Some(now.as_str()) && (b.is_some() || is_pr),
                    Err(e) => {
                        eprintln!("{e}");
                        false
                    }
                };
                // A PR under review moves its todo to Review; one sent back for changes returns it to Doing.
                if is_pr && todo.status != Status::Done && matches!(before, Ok(ref b) if b.as_deref() != Some(now.as_str())) {
                    let next = match now.as_str() {
                        "review_requested" | "approved" => Some(Status::Review),
                        "changes_requested" => Some(Status::Doing),
                        _ => None,
                    };
                    if let Some(next) = next.filter(|n| *n != todo.status) {
                        let _ = db.update_todo(todo.id, TodoPatch { status: Some(next), ..Default::default() });
                    }
                    if now == "changes_requested" {
                        relay_to_orchestrator(db, todo, launch::SubtaskEvent::ChangesRequested);
                    }
                }
                if just_finished {
                    mark_done(db, todo);
                    // Backstop for a PR that did not say "Closes …": close its todo's issue too.
                    if is_pr {
                        if let Some(issue) = issue_to_close(todo, &closed) {
                            if gh(&["issue", "close", issue, "--comment", &format!("{url} のマージで完了しました。")]).is_ok() {
                                closed.insert(issue.to_string());
                                let _ = db.set_issue_state(todo.id, "closed");
                            }
                        } else if todo.issue_url.as_ref().is_some_and(|u| closed.contains(u)) {
                            let _ = db.set_issue_state(todo.id, "closed");
                        }
                    }
                }
            }
        }
    }
}

/// The PR a review session reviews: the one the app recorded, else the one its
/// first prompt names (Claude's `/review <url>`, Codex's `PR <url> をレビュー…`).
fn review_pr(s: &cts_core::Session) -> Option<String> {
    if let Some(url) = &s.review_url {
        return Some(url.clone());
    }
    let title = s.title.as_deref()?;
    let rest = title.strip_prefix("/review ").or_else(|| title.strip_prefix("PR ").filter(|r| r.contains("をレビュー")))?;
    let url = rest.split_whitespace().next()?;
    (url.starts_with("https://github.com/") && url.contains("/pull/")).then(|| url.to_string())
}

/// `secs` since the epoch as GitHub writes times (UTC, ISO 8601).
fn iso_utc(secs: i64) -> String {
    // Days to a civil date (Howard Hinnant's algorithm).
    let (days, rem) = (secs.div_euclid(86_400), secs.rem_euclid(86_400));
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = yoe + era * 400 + i64::from(month <= 2);
    format!("{year:04}-{month:02}-{day:02}T{:02}:{:02}:{:02}Z", rem / 3600, rem % 3600 / 60, rem % 60)
}

/// The user's GitHub login, asked until it is known (not once a run, which
/// kept a failure, offline at launch, until the app quit).
fn github_login() -> Option<String> {
    static LOGIN: std::sync::OnceLock<String> = std::sync::OnceLock::new();
    if let Some(login) = LOGIN.get() {
        return Some(login.clone());
    }
    let login = gh(&["api", "user", "--jq", ".login"]).ok().filter(|l| !l.is_empty())?;
    Some(LOGIN.get_or_init(|| login).clone())
}

/// Submits the review a Cloud session handed back (`payload`, a ReviewDraft
/// as JSON) to the PR at `url` with the Mac's `gh`, as the user.
fn post_review(url: &str, payload: &str) -> Result<(), String> {
    let (repo, number) = cts_core::github::pr_ref(url).ok_or_else(|| format!("PR の URL ではありません: {url}"))?;
    let file = std::env::temp_dir().join(format!("shosai-review-{}.json", uuid::Uuid::new_v4()));
    std::fs::write(&file, payload).map_err(err)?;
    let path = file.to_string_lossy().into_owned();
    let posted = gh(&["api", &format!("repos/{repo}/pulls/{number}/reviews"), "--method", "POST", "--input", &path]);
    let _ = std::fs::remove_file(&file);
    posted.map(|_| ())
}

/// Takes the review each finished Cloud review session handed back, once;
/// the ones that submit on their own go in at once. One that fails to go in
/// stays for the user to submit.
fn collect_review_drafts(db: &Db) {
    let Ok(sessions) = db.unlinked_sessions() else { return };
    for s in sessions.iter().filter(|s| matches!(s.state, SessionState::Idle | SessionState::Ended) && !s.hidden && launch::is_cloud_session(&s.session_id)) {
        let Some(url) = review_pr(s) else { continue };
        if db.has_review_draft(&s.session_id).unwrap_or(true) {
            continue;
        }
        let Ok(entries) = cts_core::cloud::recent_entries(&s.session_id) else { continue };
        let Some(draft) = cts_core::transcript::review_draft(&entries) else { continue };
        let payload = draft.api_body().to_string();
        if let Err(e) = db.add_review_draft(&s.session_id, &url, &payload) {
            eprintln!("{e}");
            continue;
        }
        if s.review_auto {
            match post_review(&url, &payload) {
                Ok(()) => {
                    let _ = db.mark_review_draft_submitted(&s.session_id).map_err(|e| eprintln!("{e}"));
                }
                Err(e) => eprintln!("{e}"),
            }
        }
    }
}

/// A review a Cloud session handed back, waiting for the user to submit it.
#[derive(Serialize)]
struct ReviewDraftView {
    session_id: String,
    url: String,
    event: String,
    body: String,
    comments: Vec<cts_core::transcript::DraftComment>,
}

#[tauri::command(async)]
fn review_drafts(state: State<AppState>) -> Result<Vec<ReviewDraftView>, String> {
    let rows = state.db.lock().map_err(err)?.review_drafts().map_err(err)?;
    Ok(rows
        .into_iter()
        .filter_map(|(session_id, url, payload)| {
            let d: cts_core::transcript::ReviewDraft = serde_json::from_str(&payload).ok()?;
            Some(ReviewDraftView { session_id, url, event: d.event, body: d.body, comments: d.comments })
        })
        .collect())
}

/// Submits the session's review to GitHub, then puts the session away.
#[tauri::command(async)]
fn submit_review_draft(app: AppHandle, state: State<AppState>, session_id: String) -> Result<(), String> {
    let (url, payload) = {
        let db = state.db.lock().map_err(err)?;
        db.review_drafts().map_err(err)?.into_iter().find(|(id, ..)| *id == session_id).map(|(_, url, payload)| (url, payload)).ok_or("提出待ちのレビューがありません")?
    };
    post_review(&url, &payload)?;
    let db = state.db.lock().map_err(err)?;
    db.mark_review_draft_submitted(&session_id).map_err(err)?;
    clean_reviews(&app, &db);
    Ok(())
}

/// Tells the page a review went in: `{url, title, verdict}` (APPROVED,
/// CHANGES_REQUESTED or COMMENTED).
const REVIEW_SUBMITTED_EVENT: &str = "review-submitted";

#[derive(Clone, Serialize)]
struct ReviewSubmitted {
    url: String,
    title: String,
    verdict: String,
}

/// Review sessions whose work is over (the user's review is in, or the PR is
/// merged or closed) and whose turn has ended, or that ended: put away
/// (`put_review_away`), the page told of a review that went in. One that
/// stopped without it stays, for あなた待ち.
fn clean_reviews(app: &AppHandle, db: &Db) {
    let Some(me) = github_login() else { return };
    let Ok(sessions) = db.unlinked_sessions() else { return };
    for s in sessions.iter().filter(|s| matches!(s.state, SessionState::Idle | SessionState::Ended) && !s.hidden) {
        let Some(url) = review_pr(s) else { continue };
        let Ok(json) = gh(&["pr", "view", &url, "--json", "state,reviews"]) else { continue };
        let Ok(view) = serde_json::from_str::<serde_json::Value>(&json) else { continue };
        let Some(outcome) = cts_core::github::review_outcome(&view, &me, &iso_utc(s.started_at)) else { continue };
        if let Err(e) = put_review_away(db, &s.session_id) {
            eprintln!("{e}");
            continue;
        }
        if let cts_core::github::ReviewOutcome::Submitted(verdict) = outcome {
            let title = s.title.clone().unwrap_or_default();
            let _ = app.emit(REVIEW_SUBMITTED_EVENT, ReviewSubmitted { url, title, verdict });
        }
    }
}

/// One GitHub sync: all todos, or just `only`.
fn sync_github(app: &AppHandle, db: &Db, only: Option<i64>) {
    let todos: Vec<Todo> = db
        .list_todos(None)
        .unwrap_or_default()
        .into_iter()
        .filter(|t| only.is_none_or(|id| t.id == id))
        .collect();
    let mut branch_prs = HashMap::new();
    // A PR is found from a session's branch (or the claude/todo-<id>- one a
    // session pushes), so a todo that never had a session has none to find;
    // skipping those saves a `gh pr list` per repository each minute.
    let with_sessions = db.sessions_by_todo().unwrap_or_default();
    for t in todos.iter().filter(|t| t.status != Status::Done && with_sessions.contains_key(&t.id)) {
        discover_pr(db, t, &mut branch_prs);
    }
    let todos: Vec<Todo> = todos.iter().filter_map(|t| db.get_todo(t.id).ok().flatten()).collect();
    refresh_states(db, &todos);
    if only.is_none() {
        collect_review_drafts(db);
        clean_reviews(app, db);
    }
}

/// Syncs GitHub every ISSUE_SYNC_INTERVAL, and at once when woken: `Some(id)`
/// for one todo (its drawer opened, its session finished a turn), `None` for
/// all (window focused, the sync button).
fn issue_sync_loop(app: AppHandle, wake: std::sync::mpsc::Receiver<Option<i64>>) {
    let db = match open_db() {
        Ok(db) => db,
        Err(e) => return eprintln!("issue sync stopped: {e}"),
    };
    let mut next_full = std::time::Instant::now();
    let mut seeded = false;
    loop {
        let wait = next_full.saturating_duration_since(std::time::Instant::now());
        match wake.recv_timeout(wait) {
            Ok(Some(id)) => sync_github(&app, &db, Some(id)),
            Ok(None) | Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {
                sync_github(&app, &db, None);
                if let Err(e) = notify_review_requests(&app, &db, &mut seeded) {
                    eprintln!("review requests: {e}");
                }
                next_full = std::time::Instant::now() + ISSUE_SYNC_INTERVAL;
            }
            Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => return,
        }
    }
}

/// The app's main window's label (its webview's too).
const MAIN_WINDOW: &str = "main";

fn show_window(app: &AppHandle) {
    if let Some(w) = app.get_window(MAIN_WINDOW) {
        let _ = w.show();
        let _ = w.set_focus();
    }
}

/// The app menu, as macOS's default one but without Close Window, whose ⌘W
/// would take the key before the page: closing a tab is the app's shortcut.
fn app_menu(app: &AppHandle) -> tauri::Result<Menu<tauri::Wry>> {
    use tauri::menu::Submenu;
    let sep = || PredefinedMenuItem::separator(app);
    let name = Submenu::with_items(app, "Shosai", true, &[
        &PredefinedMenuItem::about(app, None, None)?,
        &sep()?,
        &PredefinedMenuItem::hide(app, None)?,
        &PredefinedMenuItem::hide_others(app, None)?,
        &PredefinedMenuItem::show_all(app, None)?,
        &sep()?,
        &PredefinedMenuItem::quit(app, None)?,
    ])?;
    let file = Submenu::with_items(app, "ファイル", true, &[
        // Its key is the user's (keymap.ts), taken by the page, so the item has none.
        &MenuItem::with_id(app, MENU_CLOSE_TAB, "タブを閉じる", true, None::<&str>)?,
    ])?;
    let edit = Submenu::with_items(app, "編集", true, &[
        &PredefinedMenuItem::undo(app, None)?,
        &PredefinedMenuItem::redo(app, None)?,
        &sep()?,
        &PredefinedMenuItem::cut(app, None)?,
        &PredefinedMenuItem::copy(app, None)?,
        &PredefinedMenuItem::paste(app, None)?,
        &PredefinedMenuItem::select_all(app, None)?,
    ])?;
    let window = Submenu::with_items(app, "ウインドウ", true, &[&PredefinedMenuItem::minimize(app, None)?, &PredefinedMenuItem::maximize(app, None)?])?;
    Menu::with_items(app, &[&name, &file, &edit, &window])
}

/// Records that the session waits for a reply, posts it, and opens the
/// session when it is clicked.
fn notify_needs_input(app: &AppHandle, db: &Db, session: Session) {
    let id = db.add_notification(&session, NoticeKind::NeedsInput).map_err(|e| eprintln!("{e}")).ok();
    let label = session.title.clone().unwrap_or_else(|| session.session_id.clone());
    post_banner(app, "返事待ち", label, id, move |app| open_from_outside(app, &session.session_id));
}

/// Posts a macOS notification; clicking it reads notice `id` and runs `open`.
fn post_banner(app: &AppHandle, headline: &'static str, label: String, id: Option<i64>, open: impl FnOnce(&AppHandle) -> Result<(), String> + Send + 'static) {
    // 学習 holds them; the in-app list has them, and the page tells of them after.
    if app.state::<AppState>().studying.load(Ordering::Relaxed) {
        return;
    }
    let app = app.clone();
    banner::post(headline, &label, move || {
        if let (Some(id), Ok(db)) = (id, open_db()) {
            let _ = db.mark_notification_read(id).map_err(|e| eprintln!("{e}"));
        }
        if let Err(e) = open(&app) {
            eprintln!("{e}");
        }
    });
}

/// Notifies each PR newly asking for the user's review, and one asking
/// again once it had stopped (the user reviewed it). The first check, before
/// any was ever recorded, only records the ones already waiting.
fn notify_review_requests(app: &AppHandle, db: &Db, seeded: &mut bool) -> Result<(), String> {
    let prs = review_requests()?;
    let quiet = !*seeded && !db.has_review_notices().map_err(err)?;
    *seeded = true;
    db.end_review_notices(&prs.iter().map(|p| p.url.clone()).collect::<Vec<_>>()).map_err(err)?;
    tend_renovate_prs(app, db, &prs);
    for p in prs {
        let title = format!("{}#{} {}", p.repo, p.number, p.title);
        let Some(id) = db.add_review_notice(&p.url, &title, quiet).map_err(err)? else { continue };
        if !quiet {
            let url = p.url;
            if let Err(e) = start_auto_review(app, db, &p.repo, &url, &p.title) {
                eprintln!("auto review {url}: {e}");
            }
            post_banner(app, "レビュー依頼", title, Some(id), move |app| {
                show_window(app);
                app.emit(OPEN_URL_EVENT, OpenUrl { url }).map_err(err)
            });
        }
    }
    Ok(())
}

/// The title of a review's session (the page's `REVIEW_TITLE_PREFIX`).
const REVIEW_TITLE_PREFIX: &str = "レビュー: ";

/// Starts the review of a PR asking the user for one, when the PR or its
/// repository is marked for auto review (the PR's own settings first),
/// unless one of its reviews is still going (the user has yet to answer it,
/// or it has yet to put itself away).
fn start_auto_review(app: &AppHandle, db: &Db, repo: &str, url: &str, title: &str) -> Result<(), String> {
    let Some(settings) = db.auto_review(url).map_err(err)?.or(db.auto_review_repo(repo).map_err(err)?) else { return Ok(()) };
    let going = db.unlinked_sessions().map_err(err)?.iter().any(|s| !s.hidden && review_pr(s).as_deref() == Some(url));
    if going {
        return Ok(());
    }
    let mut req: ReviewRequest = serde_json::from_str(&settings).map_err(|e| format!("auto review settings: {e}"))?;
    req.url = url.into();
    req.title = format!("{REVIEW_TITLE_PREFIX}{title}");
    let rereview = db.has_review_session_for(url).map_err(err)?;
    run_review(&app.state::<AppState>(), req, rereview)?;
    Ok(())
}

/// Records every session `claude agents` reports, so sessions started before
/// the hooks were installed still reach the inbox, and ends local sessions
/// that are no longer reported.
fn infer_missing_session_ended(session: &Session, now: i64) -> bool {
    let grace = if session.agent == cts_core::Agent::Codex { CODEX_MISSING_GRACE_SECS } else { DISCOVER_GRACE_SECS };
    now - session.state_at > grace
}

fn discover_sessions(db: &Db, with_agents: bool) -> Result<(), String> {
    // Without `claude agents` only herdr's states are read, and nothing is ended.
    let live = if with_agents {
        let out = cli("claude").args(["agents", "--json"]).output().map_err(|e| format!("claude agents: {e}"))?;
        if !out.status.success() {
            return Err(format!("claude agents: {}", String::from_utf8_lossy(&out.stderr).trim()));
        }
        let json: serde_json::Value = serde_json::from_slice(&out.stdout).map_err(|e| format!("claude agents output: {e}"))?;
        cts_core::agents::parse_agents(&json)
    } else {
        Vec::new()
    };
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0);
    // The app's own one-shot asks (a card's summary, the model picked) are not sessions.
    let asks = ask::ask_dir().to_string_lossy().into_owned();
    for s in live.iter().filter(|s| s.cwd != asks) {
        let known = db.get_session(&s.session_id).map_err(err)?;
        // Hooks report state faster and more precisely; only fill in what they missed.
        let stale = known.as_ref().is_none_or(|k| k.state != s.state && now - k.state_at > DISCOVER_GRACE_SECS);
        if stale {
            let cwd = known.as_ref().map(|k| k.cwd.clone()).filter(|c| !c.is_empty()).unwrap_or_else(|| s.cwd.clone());
            db.record_session(&s.session_id, &cwd, s.state).map_err(err)?;
        }
        if let (Some(name), true) = (&s.name, known.as_ref().is_none_or(|k| k.title.is_none())) {
            db.set_session_title(&s.session_id, name).map_err(err)?;
        }
    }
    // herdr watches the terminal itself, so its state is current and wins for
    // the sessions it hosts, hooks or not.
    let mut in_herdr: HashSet<String> = HashSet::new();
    let mut unidentified = Vec::new();
    if let Ok(table) = cli("herdr").args(["session", "list"]).output() {
        for name in cts_core::herdr::running_sessions(&String::from_utf8_lossy(&table.stdout)) {
            let Ok(out) = cli("herdr").args(["--session", &name, "agent", "list"]).output() else { continue };
            let Ok(agents) = serde_json::from_slice::<serde_json::Value>(&out.stdout) else { continue };
            unidentified.extend(cts_core::herdr::unidentified_agent_states(&agents));
            for cts_core::herdr::AgentState { session_id: id, agent, cwd, state, unseen, .. } in cts_core::herdr::agent_states(&agents) {
                let known = db.get_session(&id).map_err(err)?;
                let unread = known.as_ref().is_some_and(|k| k.unread);
                let new = known.is_none();
                if known.as_ref().is_none_or(|k| k.state != state) {
                    let cwd = known.map(|k| k.cwd).filter(|c| !c.is_empty()).unwrap_or(cwd);
                    db.record_session(&id, &cwd, state).map_err(err)?;
                }
                // Codex has no hooks: its rollout's first prompt names it and links it ([todo:N]).
                if agent == cts_core::Agent::Codex {
                    if new {
                        db.set_session_agent(&id, agent).map_err(err)?;
                    }
                    if !db.marker_checked(&id).map_err(err)? {
                        let rollout = cts_core::codex::rollout_path(&home().join(cts_core::codex::SESSIONS_DIR), &id);
                        if let Some(prompt) = rollout.and_then(|p| std::fs::read_to_string(p).ok()).and_then(|t| cts_core::codex::first_prompt(&t)) {
                            db.name_from_prompt(&id, &prompt).map_err(err)?;
                            // A review Codex runs is known by its prompt (it picks its own session id).
                            if let Some((url, auto)) = launch::review_of_prompt(&prompt) {
                                db.record_review_session(&id, &url, auto).map_err(err)?;
                            }
                            db.mark_marker_checked(&id).map_err(err)?;
                        }
                    }
                }
                // herdr knows when its pane was looked at: "idle", not "done".
                if unread && state == SessionState::Idle && !unseen {
                    db.mark_session_seen(&id, now).map_err(err)?;
                }
                in_herdr.insert(id);
            }
        }
    }
    let known_live = db.live_local_sessions().map_err(err)?;
    let at_pane: Vec<Session> = known_live.iter().cloned().map(|s| Session { cwd: pane_cwd(&s), ..s }).collect();
    for (id, state) in cts_core::herdr::match_unidentified_sessions(&unidentified, &at_pane) {
        if known_live.iter().find(|s| s.session_id == id).is_some_and(|s| s.state != state) {
            let cwd = known_live.iter().find(|s| s.session_id == id).map(|s| s.cwd.as_str()).unwrap_or_default();
            db.record_session(&id, cwd, state).map_err(err)?;
        }
        in_herdr.insert(id);
    }
    if !with_agents {
        return Ok(());
    }
    let listed: HashSet<&str> = live.iter().map(|s| s.session_id.as_str()).chain(in_herdr.iter().map(String::as_str)).collect();
    for k in known_live {
        // Codex's Herdr detection can briefly omit an id-less pane, which must
        // not turn a live session into ended (hence its longer grace).
        if !listed.contains(k.session_id.as_str()) && infer_missing_session_ended(&k, now) {
            db.record_session(&k.session_id, &k.cwd, SessionState::Ended).map_err(err)?;
        }
    }
    Ok(())
}

/// A todo just Done: the herdr workspaces of its sessions done with their
/// turn (or ended) close; one working or waiting for a reply stays. Its
/// record stays too (`claude --resume` brings it back), and Claude Desktop's
/// sessions are not touched.
fn close_done_workspaces(todo_id: i64) {
    let sessions = match open_db().and_then(|db| db.sessions_for_todo(todo_id).map_err(err)) {
        Ok(s) => s,
        Err(e) => return eprintln!("{e}"),
    };
    for s in sessions.iter().filter(|s| !launch::is_cloud_session(&s.session_id) && matches!(s.state, SessionState::Idle | SessionState::Ended)) {
        if let Err(e) = close_herdr_workspace(&s.session_id) {
            eprintln!("{e}");
        }
    }
}

/// Tells a subtask's orchestrator (its parent's session running in herdr)
/// what happened, into its pane, and keeps it in the parent's 経過. False
/// when the subtask has no orchestrator to tell.
/// A PR's failed CI or changes asked for that cannot reach an orchestrator the
/// lists count as its own (a parent's live session outside herdr) is handed
/// to the user instead.
fn relay_to_orchestrator(db: &Db, subtask: &Todo, event: launch::SubtaskEvent) -> bool {
    let Some(parent) = subtask.parent_id else { return false };
    let Ok(sessions) = db.sessions_for_todo(parent) else { return false };
    let live: Vec<&Session> = sessions.iter().filter(|s| s.state != SessionState::Ended && !launch::is_cloud_session(&s.session_id)).collect();
    let message = event.message(subtask.id, &subtask.title);
    let Some((name, pane)) = live.iter().find_map(|s| herdr_pane(&s.session_id)) else {
        if !live.is_empty() && matches!(event, launch::SubtaskEvent::CiFailed(_) | launch::SubtaskEvent::ChangesRequested) {
            let why = format!("指揮役（herdr の外で動いています）に届かなかったので回します：{}", event.message(subtask.id, &subtask.title).split_once(' ').map_or("", |(_, m)| m));
            if let Err(e) = db.escalate(subtask.id, Some(&why)) {
                eprintln!("{e}");
            }
        }
        return false;
    };
    if let Err(e) = herdr(&["--session", &name, "agent", "prompt", &pane, &message]) {
        eprintln!("{e}");
        return false;
    }
    if let Err(e) = db.add_event(parent, &message) {
        eprintln!("{e}");
    }
    true
}

/// Tells a subtask's orchestrator that its turn ended, with what it said
/// last: a subtask cannot message its orchestrator, and one may ask in words
/// (no AskUserQuestion), which leaves it waiting without anyone told.
fn relay_turn(session: &Session) {
    let db = match open_db() {
        Ok(db) => db,
        Err(e) => return eprintln!("{e}"),
    };
    if let Some(subtask) = session.todo_id.and_then(|id| db.get_todo(id).ok().flatten()).filter(|t| t.parent_id.is_some()) {
        let said = entries_of(session).and_then(|e| cts_core::transcript::last_words(&e));
        relay_to_orchestrator(&db, &subtask, launch::SubtaskEvent::TurnEnded(said));
    }
}

/// Notifies that an orchestrator handed a todo to the user; clicking it opens the todo.
fn notify_escalation(app: &AppHandle, todo: &Todo, why: &str) {
    let id = todo.id;
    post_banner(app, "あなたに回されました", format!("#{id} {}：{why}", todo.title), None, move |app| {
        show_window(app);
        app.emit(OPEN_TODO_EVENT, OpenTodo { id }).map_err(err)
    });
}

/// Asks the page to open a todo's sheet: `{id}`.
const OPEN_TODO_EVENT: &str = "open-todo";

#[derive(Clone, Serialize)]
struct OpenTodo {
    id: i64,
}

/// The todo's handover is dealt with: it no longer waits on the user.
#[tauri::command(async)]
fn clear_escalation(state: State<AppState>, todo_id: i64) -> Result<(), String> {
    state.db.lock().map_err(err)?.escalate(todo_id, None).map_err(err)
}

/// Finds sessions, notifies once per session that starts waiting for a
/// reply (or tells its orchestrator), and tidies up after todos as they get Done.
fn watch_loop(app: AppHandle) {
    let db = match open_db() {
        Ok(db) => db,
        Err(e) => return eprintln!("watch loop stopped: {e}"),
    };
    let mut known: HashSet<String> = HashSet::new();
    let mut last_state: HashMap<String, SessionState> = HashMap::new();
    let mut first = true;
    let mut tick: u32 = 0;
    // Todos Done already (seeded on the first tick), to tell the ones done just now.
    let mut done: Option<HashSet<i64>> = None;
    // Handovers notified already (seeded on the first tick), by todo.
    let mut escalated: Option<HashMap<i64, String>> = None;
    let mut records = cts_core::desktop::RecordCache::default();
    let desktop_dir = home().join(DESKTOP_SESSIONS_DIR);
    loop {
        let with_agents = tick % AGENTS_EVERY_TICKS == 0;
        if with_agents || tick % HERDR_EVERY_TICKS == 0 {
            if let Err(e) = discover_sessions(&db, with_agents) {
                eprintln!("{e}");
            }
            close_finished_workspaces(&db);
        }
        tick = tick.wrapping_add(1);
        if let Ok(todos) = db.list_todos(None) {
            let ids: HashSet<i64> = todos.iter().filter(|t| t.status == Status::Done).map(|t| t.id).collect();
            if let Some(before) = &done {
                for t in todos.iter().filter(|t| ids.contains(&t.id) && !before.contains(&t.id)) {
                    relay_to_orchestrator(&db, t, launch::SubtaskEvent::Done);
                    let id = t.id;
                    std::thread::spawn(move || close_done_workspaces(id));
                }
            }
            done = Some(ids);
            let now: HashMap<i64, String> = todos.iter().filter_map(|t| t.escalation.clone().map(|why| (t.id, why))).collect();
            if let Some(before) = &escalated {
                for t in todos.iter().filter(|t| now.get(&t.id).is_some_and(|why| before.get(&t.id) != Some(why))) {
                    notify_escalation(&app, t, &now[&t.id]);
                }
            }
            escalated = Some(now);
        }
        if let Ok(mut waiting) = db.needs_input_sessions() {
            // Sessions archived in Claude Desktop stay out of the inbox and notifications.
            let archived = records.archived_cli_ids(&desktop_dir);
            if let Ok(mut shared) = app.state::<AppState>().archived.lock() {
                shared.clone_from(&archived);
            }
            if let Ok(mut shared) = app.state::<AppState>().desktop.lock() {
                *shared = records.cli_ids();
            }
            if let Ok(mut shared) = app.state::<AppState>().routines.lock() {
                *shared = records.routine_cli_ids();
            }
            waiting.retain(|s| !archived.contains(&s.session_id));
            let now: HashSet<String> = waiting.iter().map(|s| s.session_id.clone()).collect();
            // What each session asks, read once as it starts waiting (the lists show it).
            for s in waiting.iter().filter(|s| !known.contains(&s.session_id)) {
                if let Err(e) = db.set_session_question(&s.session_id, session_question(s).as_deref()) {
                    eprintln!("{e}");
                }
            }
            // Sessions already waiting at startup were notified by an earlier run, or never will be.
            // A subtask's question goes to its orchestrator first, not to the user.
            if !first {
                for s in waiting.iter().filter(|s| !known.contains(&s.session_id)) {
                    let subtask = s.todo_id.and_then(|id| db.get_todo(id).ok().flatten());
                    let question = db.get_session(&s.session_id).ok().flatten().and_then(|s| s.question);
                    // On Cloud, waiting is a question with choices, which a message does not answer.
                    let event = if launch::is_cloud_session(&s.session_id) { launch::SubtaskEvent::CloudAsks(question) } else { launch::SubtaskEvent::Asks(question) };
                    if subtask.is_some_and(|t| relay_to_orchestrator(&db, &t, event)) {
                        continue;
                    }
                    notify_needs_input(&app, &db, s.clone());
                }
            }
            // A session that stops running has finished its turn: it is marked
            // 新着 (not notified), what it made goes in the artifacts, and a
            // linked one often just opened a PR.
            // At launch, what the live ones made while the app was closed.
            if let Ok(live) = db.live_sessions() {
                if first {
                    let all = live.clone();
                    std::thread::spawn(move || all.iter().for_each(keep_artifacts));
                }
                for s in live.iter().filter(|s| !archived.contains(&s.session_id)) {
                    let before = last_state.insert(s.session_id.clone(), s.state);
                    // Running again, it was answered (by the user, or by the
                    // orchestrator after them): what was handed over is taken back.
                    if !first && before.is_some_and(|b| b != SessionState::Running) && s.state == SessionState::Running {
                        if let Err(e) = db.take_back_escalation(&s.session_id) {
                            eprintln!("{e}");
                        }
                    }
                    if !first && before == Some(SessionState::Running) && s.state == SessionState::Idle {
                        let session = s.clone();
                        std::thread::spawn(move || {
                            keep_artifacts(&session);
                            relay_turn(&session);
                        });
                        // Look for the PR now.
                        if let (Some(todo_id), Ok(tx)) = (s.todo_id, app.state::<AppState>().github_wake.lock()) {
                            let _ = tx.send(Some(todo_id));
                        }
                    }
                }
            }
            known = now;
            first = false;
        }
        std::thread::sleep(WATCH_INTERVAL);
    }
}

fn sync_loop(wake: std::sync::mpsc::Receiver<()>, status: impl Fn(String)) {
    let db = match open_db() {
        Ok(db) => db,
        Err(e) => return status(format!("cloud sync 停止: {e}")),
    };
    loop {
        let mut msg = match cts_core::cloud::sync(&db) {
            Ok(r) if r.errors.is_empty() => format!("cloud: {} 件記録 / {} 件紐づけ", r.recorded, r.linked),
            Ok(r) => format!("cloud: {} 件失敗 ({})", r.errors.len(), r.errors.join("; ")),
            Err(e) => format!("cloud sync 失敗: {e}"),
        };
        // Done todos' cloud sessions leave the lists on their own.
        match cts_core::cloud::archive_done(&db) {
            Ok(errors) if errors.is_empty() => {}
            Ok(errors) => msg.push_str(&format!(" / アーカイブ {} 件失敗 ({})", errors.len(), errors.join("; "))),
            Err(e) => msg.push_str(&format!(" / アーカイブ失敗: {e}")),
        }
        status(msg);
        // Sleep until the interval passes (shorter while a Cloud session works,
        // asks or starts) or someone asks for a sync now. Looked at again each
        // SYNC_BUSY, so a session made meanwhile (here or by the plugin) is
        // followed from the next one.
        let slept = std::time::Instant::now();
        loop {
            let sessions = db.live_cloud_sessions().unwrap_or_default();
            if slept.elapsed() >= cts_core::cloud::sync_interval(&sessions, cts_core::now()) {
                break;
            }
            match wake.recv_timeout(cts_core::cloud::SYNC_BUSY) {
                Ok(()) => break,
                Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {}
                Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => return,
            }
        }
    }
}

/// Set in what a Claude Code session runs, with the variables below.
const CLAUDE_SESSION_MARK: &str = "CLAUDECODE";
const CLAUDE_SESSION_PREFIX: &str = "CLAUDE_CODE_";
const CLAUDE_SESSION_VARS: [&str; 2] = ["CLAUDE_PID", "CLAUDE_EFFORT"];

/// The variables of the Claude Code session the app was opened from (`open`
/// in its shell, as the swap command run there does). A `claude` the app
/// starts with them takes itself for that session's child, and its
/// transcript is not where the app looks for it (a note is never found).
fn inherited_session_vars(names: &[String]) -> Vec<String> {
    if !names.iter().any(|n| n == CLAUDE_SESSION_MARK) {
        return Vec::new();
    }
    names
        .iter()
        .filter(|n| *n == CLAUDE_SESSION_MARK || n.starts_with(CLAUDE_SESSION_PREFIX) || CLAUDE_SESSION_VARS.contains(&n.as_str()))
        .cloned()
        .collect()
}

fn main() {
    // Before any thread starts, so the programs the app runs are as when it is opened from the Dock.
    let names: Vec<String> = std::env::vars_os().filter_map(|(k, _)| k.into_string().ok()).collect();
    for name in inherited_session_vars(&names) {
        std::env::remove_var(name);
    }
    let db = open_db().expect("open database");
    let (github_tx, github_rx) = std::sync::mpsc::channel();
    let (cloud_tx, cloud_rx) = std::sync::mpsc::channel();
    let (slack_tx, slack_rx) = std::sync::mpsc::channel();
    // The in-app browser (Chromium) starts before Tauri makes the NSApplication.
    if !cef_browser::init() {
        eprintln!("cef: not started (the browser pane needs the .app made by scripts/bundle-cef.sh)");
    }
    tauri::Builder::default()
        .manage(terminal::Terminals::default())
        .manage(translate::Kept::load())
        .manage(slack::Slack::new(slack_tx))
        .manage(readings::Sorting::load())
        .manage(readings::PostVerdicts::default())
        .manage(digest::Digesting::default())
        .manage(AppState {
            db: Mutex::new(db),
            sync_status: Mutex::new("cloud: 同期待ち".into()),
            origin_cache: Mutex::new(HashMap::new()),
            herdr_session: Mutex::new(None),
            in_app_terminal: AtomicBool::new(false),
            focus_input: Mutex::new(HashMap::new()),
            browser_queue: Mutex::new(Vec::new()),
            focus_mode: AtomicBool::new(false),
            studying: AtomicBool::new(false),
            logins: Mutex::new(HashMap::new()),
            pending_login: Mutex::new(None),
            login_never: Mutex::new(load_kept(LOGIN_NEVER_FILE)),
            page_keys: Mutex::new("{}".into()),
            archived: Mutex::new(HashSet::new()),
            opened: Mutex::new(Vec::new()),
            desktop: Mutex::new(HashSet::new()),
            routines: Mutex::new(HashSet::new()),
            zooms: Mutex::new(load_kept(ZOOMS_FILE)),
            site_permissions: Mutex::new(load_kept(SITE_PERMISSIONS_FILE)),
            browser_lock: Mutex::new(()),
            github_wake: Mutex::new(github_tx),
            cloud_wake: Mutex::new(cloud_tx),
        })
        .setup(|app| {
            cef_browser::start_pump(app.handle());
            banner::init();
            let (asleep, awake) = (app.handle().clone(), app.handle().clone());
            power::watch(move || slack::before_sleep(&asleep), move || slack::after_wake(&awake));
            let handle = app.handle().clone();
            std::thread::spawn(move || {
                sync_loop(cloud_rx, |msg| {
                    if let Ok(mut s) = handle.state::<AppState>().sync_status.lock() {
                        *s = msg;
                    }
                })
            });
            let handle = app.handle().clone();
            std::thread::spawn(move || watch_loop(handle));
            let handle = app.handle().clone();
            std::thread::spawn(move || issue_sync_loop(handle, github_rx));
            // The secrets kept through /usr/bin/security move to items for Shosai alone (logins.rs).
            std::thread::spawn(|| {
                for failed in logins::migrate_logins().into_iter().chain(slack::migrate()) {
                    eprintln!("keychain: {failed}");
                }
            });
            let handle = app.handle().clone();
            std::thread::spawn(move || slack::run(handle, slack_rx));
            let handle = app.handle().clone();
            std::thread::spawn(move || slack::socket_run(handle));
            let handle = app.handle().clone();
            std::thread::spawn(move || slack::warm(handle));
            // What was kept while the app was closed (or before a key) is sorted now.
            let handle = app.handle().clone();
            std::thread::spawn(move || readings::sort_all(&handle));
            // The day before's readings, summed up every morning (日報).
            let handle = app.handle().clone();
            std::thread::spawn(move || digest::digest_loop(handle));
            Ok(())
        })
        .menu(app_menu)
        .on_menu_event(|app, event| {
            // To the window in front only: each closes a tab of its own.
            if event.id() == MENU_CLOSE_TAB {
                if let Some((label, _)) = app.webview_windows().into_iter().find(|(_, w)| w.is_focused().unwrap_or(false)) {
                    let _ = app.emit_to(label.as_str(), BROWSER_CLOSE_TAB_EVENT, TabOnly { tab: String::new() });
                }
            }
        })
        .on_window_event(|window, event| match event {
            // The app goes on behind (its loops, the notifications); the Dock
            // icon brings the window back, and ⌘Q ends it.
            WindowEvent::CloseRequested { api, .. } => {
                api.prevent_close();
                let _ = window.hide();
            }
            // A cue for the page to look again at who has the typing (see `window_focused`).
            WindowEvent::Focused(_) => {
                let _ = window.emit(WINDOW_FOCUS_EVENT, ());
            }
            _ => {}
        })
        .invoke_handler(tauri::generate_handler![
            board,
            slack::slack_connect,
            slack::slack_account,
            slack::slack_disconnect,
            slack::slack_set_app_token,
            slack::slack_forget_app_token,
            slack::slack_set_config_token,
            slack::slack_forget_config_token,
            slack::slack_read,
            slack::slack_thread,
            slack::slack_reply,
            slack::slack_react,
            slack::slack_file,
            slack::slack_directory,
            slack::slack_emoji,
            slack::slack_channels,
            slack::slack_post,
            slack::slack_forget,
            slack::slack_forget_read,
            slack::slack_forget_thread,
            slack::slack_thread_seen,
            slack::slack_mute_thread,
            slack::slack_mute_channel,
            slack::slack_muted_channels,
            slack::slack_bookmark,
            slack::slack_unbookmark,
            create_todo,
            update_todo,
            delete_todo,
            create_database,
            rename_database,
            delete_database,
            set_todo_database,
            open_link,
            link_session,
            unlink_session,
            take_opened,
            copy_text,
            clipboard_change_count,
            read_clipboard,
            open_session,
            sync_now,
            quick_claude,
            fix_in_session,
            clear_escalation,
            set_plan,
            todo_events,
            open_path,
            forget_artifact,
            link_artifact,
            translate::browser_translate,
            start_terminal,
            start_cloud,
            gh_issues,
            import_issues,
            local_repos,
            create_issue,
            close_issue,
            set_parent,
            usage,
            gh_prs,
            browser_open,
            browser_window_open,
            browser_window_take,
            main_window_show,
            browser_ask,
            browser_ask_type,
            session_peeks,
            session_summary,
            pick_model,
            browser_bounds,
            browser_hide,
            browser_close,
            browser_focus,
            browser_url,
            herdr_sessions,
            terminal_start,
            archive_sessions,
            window_focused,
            set_space,
            set_page_keys,
            start_review,
            set_auto_review,
            auto_review_urls,
            renovate_auto_approve,
            set_renovate_auto_approve,
            renovate_stuck,
            renovate_repos,
            set_renovate_repos,
            review_drafts,
            submit_review_draft,
            set_auto_review_repo,
            auto_review_repos,
            stop_review,
            terminal_quick,
            terminal_resume,
            set_in_app_terminal,
            mark_session_seen,
            hide_session,
            answer_login,
            forget_login,
            saved_logins,
            never_asked_logins,
            ask_login_again,
            reveal_in_finder,
            answer_page_dialog,
            answer_site_permission,
            site_permissions,
            forget_site_permission,
            herdr_focused,
            herdr_layout,
            codex_models,
            claude_models,
            readings::add_reading,
            readings::delete_reading,
            readings::set_reading_tags,
            readings::set_chapter_read,
            readings::set_reading_kept,
            digest::make_digest,
            digest::make_picked_digest,
            digest::retry_picked_digest,
            digest::set_gemini_key,
            readings::set_typesafe_key,
            readings::set_jev_credit,
            readings::clear_jev_credit,
            browser_bookmark,
            terminal::term_open,
            terminal::term_write,
            terminal::term_resize,
            terminal::term_close,
            terminal::term_focus,
            terminal::ghostty_config,
            terminal::user_font,
            terminal::ghostty_keybinds,
            set_herdr_session,
            browser_go,
            browser_zoom
        ])
        .build(tauri::generate_context!())
        .expect("build tauri app")
        .run(|app, event| {
            match event {
                tauri::RunEvent::Exit => cef_browser::shutdown(app),
                // The Dock icon brings back the window a close hid.
                tauri::RunEvent::Reopen { .. } => show_window(app),
                tauri::RunEvent::Opened { urls } => open_asked(app, urls),
                _ => {}
            }
        });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pbcopy_and_pbpaste_get_a_utf8_locale() {
        // Launched from the Finder the app has no LANG, and pbcopy/pbpaste then
        // read and write a legacy encoding: Japanese came back garbled or empty.
        let cmd = pasteboard_cli("pbpaste");
        let lang = cmd.get_envs().find(|(k, _)| *k == "LANG").and_then(|(_, v)| v);
        assert_eq!(lang, Some(std::ffi::OsStr::new(UTF8_LOCALE)));
    }

    #[test]
    fn a_command_that_hangs_is_killed_after_the_timeout() {
        let started = std::time::Instant::now();
        assert!(output_within(Command::new("sleep").arg("10"), Duration::from_millis(200)).is_err());
        assert!(started.elapsed() < Duration::from_secs(2), "{:?}", started.elapsed());
        let out = output_within(Command::new("echo").arg("hi"), Duration::from_secs(5)).unwrap();
        assert_eq!(out.stdout, b"hi\n");
    }

    #[test]
    fn a_quick_claude_without_a_folder_starts_in_the_quick_folder() {
        let home = std::env::temp_dir().join(format!("shosai-quick-{}", std::process::id()));
        let quick = home.join(QUICK_DIR);
        std::fs::create_dir_all(&quick).unwrap();
        assert_eq!(quick_cwd(None, &home), quick.to_string_lossy());
        assert_eq!(quick_cwd(Some("/no/such/folder".into()), &home), quick.to_string_lossy(), "nor in a folder that is gone");
        assert_eq!(quick_cwd(Some(home.to_string_lossy().into()), &home), home.to_string_lossy(), "but in one it is given");
        std::fs::remove_dir(&quick).unwrap();
        assert_eq!(quick_cwd(None, &home), home.to_string_lossy(), "home when it is gone");
        std::fs::remove_dir(&home).unwrap();
    }

    #[test]
    fn a_repo_named_in_a_quick_prompt_is_picked_without_asking() {
        let repos = vec![
            LocalRepo { key: "mr04vv/claude-todo-sessions".into(), path: "/src/claude-todo-sessions".into() },
            LocalRepo { key: "acme/billing-api".into(), path: "/src/billing-api".into() },
        ];

        assert_eq!(repo_named_in_prompt("billing-apiのリポジトリに移動して", &repos).as_deref(), Some("/src/billing-api"));
        assert_eq!(repo_named_in_prompt("この設計について相談したい", &repos), None);
    }

    #[test]
    fn a_one_character_typo_in_a_repo_name_is_still_picked() {
        let repos = vec![
            LocalRepo { key: "EdV4H/dotfiles".into(), path: "/src/dotfiles".into() },
            LocalRepo { key: "mr04vv/kondate-calendar".into(), path: "/src/kondate-calendar".into() },
        ];

        assert_eq!(repo_named_in_prompt("dotflesでhammerspoonの設定を調整して", &repos).as_deref(), Some("/src/dotfiles"));
    }

    #[test]
    fn an_ambiguous_repo_name_is_left_unresolved() {
        let repos = vec![
            LocalRepo { key: "acme/billing".into(), path: "/src/billing".into() },
            LocalRepo { key: "example/billing".into(), path: "/work/billing".into() },
        ];

        assert_eq!(repo_named_in_prompt("billingを直して", &repos), None);
    }

    #[test]
    fn finding_a_just_started_herdr_agent_is_retried() {
        let mut calls = 0;
        let found = retry_find(Duration::ZERO, 3, || {
            calls += 1;
            (calls == 3).then_some("implement".to_string())
        });
        assert_eq!(found.as_deref(), Some("implement"));
        assert_eq!(calls, 3);
    }

    #[test]
    fn a_missing_codex_is_inferred_to_have_ended_only_after_a_long_while() {
        let session = |agent| Session {
            session_id: "s".into(), title: None, todo_id: None, cwd: "/repo".into(), state: SessionState::Idle, state_at: 0,
            repos: vec![], branch: None, started_at: 0, unread: false, agent, review_url: None, hidden: false, question: None,
            review_auto: false, desktop: false, routine: false,
        };

        assert!(!infer_missing_session_ended(&session(cts_core::Agent::Codex), DISCOVER_GRACE_SECS + 1));
        assert!(!infer_missing_session_ended(&session(cts_core::Agent::Codex), CODEX_MISSING_GRACE_SECS));
        assert!(infer_missing_session_ended(&session(cts_core::Agent::Codex), CODEX_MISSING_GRACE_SECS + 1));
        assert!(infer_missing_session_ended(&session(cts_core::Agent::Claude), DISCOVER_GRACE_SECS + 1));
    }

    #[test]
    fn a_login_is_kept_for_its_site_with_its_port() {
        assert_eq!(site_of("http://localhost:3000/login").as_deref(), Some("localhost:3000"));
        assert_eq!(site_of("https://github.com/login?x=1").as_deref(), Some("github.com"));
        assert_eq!(site_of("not a url"), None);
    }

    #[test]
    fn zooms_by_chromes_steps() {
        assert_eq!(next_zoom(1.0, "in"), Some(1.1));
        assert_eq!(next_zoom(1.0, "out"), Some(0.9));
        assert_eq!(next_zoom(1.25, "reset"), Some(1.0));
        assert_eq!(next_zoom(3.0, "in"), Some(3.0), "stays at the largest");
        assert_eq!(next_zoom(0.5, "out"), Some(0.5), "stays at the smallest");
        assert_eq!(next_zoom(1.05, "in"), Some(1.1), "off a step: the next one up");
        assert_eq!(next_zoom(1.05, "out"), Some(1.0), "off a step: the next one down");
        assert_eq!(next_zoom(1.0, "sideways"), None);
    }

    #[test]
    fn a_review_session_names_its_pr_by_record_or_title() {
        let session = |title: Option<&str>, url: Option<&str>| cts_core::Session {
            session_id: "s".into(), title: title.map(Into::into), todo_id: None, cwd: "/".into(), state: SessionState::Idle, state_at: 0,
            repos: vec![], branch: None, started_at: 0, unread: false, agent: cts_core::Agent::Claude, review_url: url.map(Into::into), hidden: false, question: None, review_auto: false, desktop: false, routine: false,
        };
        let pr = "https://github.com/o/r/pull/12";
        assert_eq!(review_pr(&session(Some("レビュー: x"), Some(pr))).as_deref(), Some(pr));
        assert_eq!(review_pr(&session(Some(&format!("/review {pr} レビューは日本語で")), None)).as_deref(), Some(pr));
        assert_eq!(review_pr(&session(Some(&format!("PR {pr} をレビューしてください。")), None)).as_deref(), Some(pr));
        assert_eq!(review_pr(&session(Some(&format!("{pr} を見て")), None)), None, "not a review");
        assert_eq!(review_pr(&session(None, None)), None);
    }

    #[test]
    fn writes_times_as_github_does() {
        assert_eq!(iso_utc(0), "1970-01-01T00:00:00Z");
        assert_eq!(iso_utc(1_791_159_530), "2026-10-05T00:18:50Z");
    }

    #[test]
    fn an_issue_shared_by_todos_is_closed_once() {
        let db = Db::open(std::path::Path::new(":memory:")).unwrap();
        let issue = "https://github.com/o/r/issues/2";
        for title in ["a", "b"] {
            db.create_todo(NewTodo { title: title.into(), issue_url: Some(issue.into()), ..Default::default() }).unwrap();
        }
        let todos = db.list_todos(None).unwrap();
        let mut closed = HashSet::new();
        assert_eq!(issue_to_close(&todos[0], &closed), Some(issue));
        closed.insert(issue.to_string());
        assert_eq!(issue_to_close(&todos[1], &closed), None, "closed already in this sync");
        let done = db.set_issue_state(todos[1].id, "closed").map(|_| db.get_todo(todos[1].id).unwrap().unwrap()).unwrap();
        assert_eq!(issue_to_close(&done, &HashSet::new()), None, "known to be closed");
    }

    #[test]
    fn every_todo_with_the_same_url_is_synced() {
        let db = Db::open(std::path::Path::new(":memory:")).unwrap();
        let pr = "https://github.com/o/r/pull/1";
        let issue = "https://github.com/o/r/issues/2";
        let mut ids = Vec::new();
        for title in ["a", "b"] {
            let t = db.create_todo(NewTodo { title: title.into(), issue_url: Some(issue.into()), ..Default::default() }).unwrap();
            db.update_todo(t.id, TodoPatch { pr_url: Some(pr.into()), ..Default::default() }).unwrap();
            ids.push(t.id);
        }
        let todos = db.list_todos(None).unwrap();
        let by_url = todos_by_url(&todos);
        let mut got = by_url[pr].clone();
        got.sort();
        assert_eq!(got, ids.iter().map(|&id| (id, true)).collect::<Vec<_>>(), "both todos have the PR");
        let mut got = by_url[issue].clone();
        got.sort();
        assert_eq!(got, ids.iter().map(|&id| (id, false)).collect::<Vec<_>>(), "both todos have the issue");
        assert_eq!(by_url.len(), 2, "each URL is asked about once");
    }

    #[test]
    fn drops_the_variables_of_the_claude_code_session_it_was_opened_from() {
        let names = ["PATH", "CLAUDECODE", "CLAUDE_CODE_SESSION_ID", "CLAUDE_CODE_CHILD_SESSION", "CLAUDE_PID", "CLAUDE_EFFORT", "HOME"].map(String::from);
        assert_eq!(inherited_session_vars(&names), ["CLAUDECODE", "CLAUDE_CODE_SESSION_ID", "CLAUDE_CODE_CHILD_SESSION", "CLAUDE_PID", "CLAUDE_EFFORT"]);
    }

    #[test]
    fn keeps_claude_code_settings_when_not_opened_from_a_session() {
        let names = ["PATH", "CLAUDE_CODE_USE_BEDROCK"].map(String::from);
        assert!(inherited_session_vars(&names).is_empty());
    }
}
