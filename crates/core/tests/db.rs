use cts_core::tags::Usage;
use cts_core::{parse_todo_marker, Db, Error, JevSpend, JevTally, NewReading, NewTodo, NoticeKind, ReadingKind, SessionState, Status, TodoPatch};

fn open() -> (tempfile::TempDir, Db) {
    let dir = tempfile::tempdir().unwrap();
    let db = Db::open(&dir.path().join("db.sqlite")).unwrap();
    (dir, db)
}

/// The database file `open` made, to look at it raw.
fn db_path(dir: &tempfile::TempDir) -> std::path::PathBuf {
    dir.path().join("db.sqlite")
}

fn new_todo(title: &str) -> NewTodo {
    NewTodo {
        title: title.into(),
        ..Default::default()
    }
}

#[test]
fn create_and_get_todo() {
    let (_d, db) = open();
    let t = db
        .create_todo(NewTodo {
            title: "fix bug".into(),
            issue_url: Some("https://github.com/o/r/issues/1".into()),
            cwd: Some("/tmp/r".into()),
            memo: Some("memo".into()),
            ..Default::default()
        })
        .unwrap();
    assert_eq!(t.status, Status::Todo);
    assert_eq!(db.get_todo(t.id).unwrap(), Some(t));
}

#[test]
fn list_todos_filters_by_status() {
    let (_d, db) = open();
    let a = db.create_todo(new_todo("a")).unwrap();
    db.create_todo(new_todo("b")).unwrap();
    db.update_todo(a.id, TodoPatch { status: Some(Status::Done), ..Default::default() })
        .unwrap();
    assert_eq!(db.list_todos(None).unwrap().len(), 2);
    let done = db.list_todos(Some(Status::Done)).unwrap();
    assert_eq!(done.len(), 1);
    assert_eq!(done[0].title, "a");
}

#[test]
fn update_todo_changes_only_given_fields() {
    let (_d, db) = open();
    let t = db.create_todo(new_todo("a")).unwrap();
    let u = db
        .update_todo(t.id, TodoPatch { memo: Some("m".into()), ..Default::default() })
        .unwrap();
    assert_eq!(u.title, "a");
    assert_eq!(u.memo.as_deref(), Some("m"));
}

#[test]
fn update_missing_todo_is_error() {
    let (_d, db) = open();
    assert!(matches!(
        db.update_todo(99, TodoPatch::default()),
        Err(Error::TodoNotFound(99))
    ));
}

#[test]
fn record_session_upserts_state() {
    let (_d, db) = open();
    db.record_session("s1", "/w", SessionState::Idle).unwrap();
    db.record_session("s1", "/w", SessionState::Running).unwrap();
    let s = db.get_session("s1").unwrap().unwrap();
    assert_eq!(s.state, SessionState::Running);
    assert_eq!(s.todo_id, None);
    assert_eq!(db.unlinked_sessions().unwrap().len(), 1);
}

#[test]
fn link_session_sets_todo_doing() {
    let (_d, db) = open();
    let t = db.create_todo(new_todo("a")).unwrap();
    db.record_session("s1", "/w", SessionState::Idle).unwrap();
    db.link_session("s1", t.id).unwrap();
    assert_eq!(db.get_todo(t.id).unwrap().unwrap().status, Status::Doing);
    assert_eq!(db.sessions_for_todo(t.id).unwrap().len(), 1);
    assert!(db.unlinked_sessions().unwrap().is_empty());

    db.unlink_session("s1").unwrap();
    assert!(db.sessions_for_todo(t.id).unwrap().is_empty());
}

#[test]
fn link_rejects_unknown_session_or_todo() {
    let (_d, db) = open();
    let t = db.create_todo(new_todo("a")).unwrap();
    assert!(matches!(db.link_session("nope", t.id), Err(Error::SessionNotFound(_))));
    db.record_session("s1", "/w", SessionState::Idle).unwrap();
    assert!(matches!(db.link_session("s1", 99), Err(Error::TodoNotFound(99))));
}

#[test]
fn delete_todo_unlinks_sessions() {
    let (_d, db) = open();
    let t = db.create_todo(new_todo("a")).unwrap();
    db.record_session("s1", "/w", SessionState::Idle).unwrap();
    db.link_session("s1", t.id).unwrap();
    db.delete_todo(t.id).unwrap();
    assert_eq!(db.get_todo(t.id).unwrap(), None);
    assert_eq!(db.get_session("s1").unwrap().unwrap().todo_id, None);
}

#[test]
fn parses_marker() {
    assert_eq!(parse_todo_marker("[todo:12] fix it"), Some(12));
    assert_eq!(parse_todo_marker("please [todo:3]"), Some(3));
    assert_eq!(parse_todo_marker("[todo:] x"), None);
    assert_eq!(parse_todo_marker("[todo:1x]"), None);
    assert_eq!(parse_todo_marker("no marker"), None);
}

#[test]
fn prompt_with_marker_links_unlinked_session() {
    let (_d, db) = open();
    let t = db.create_todo(new_todo("a")).unwrap();
    let linked = db.on_prompt("s1", "/w", &format!("[todo:{}] go", t.id)).unwrap();
    assert_eq!(linked, Some(t.id));
    let s = db.get_session("s1").unwrap().unwrap();
    assert_eq!(s.todo_id, Some(t.id));
    assert_eq!(s.state, SessionState::Running);
}

#[test]
fn prompt_marker_does_not_relink_or_fail_on_missing_todo() {
    let (_d, db) = open();
    let a = db.create_todo(new_todo("a")).unwrap();
    let b = db.create_todo(new_todo("b")).unwrap();
    db.on_prompt("s1", "/w", &format!("[todo:{}]", a.id)).unwrap();
    assert_eq!(db.on_prompt("s1", "/w", &format!("[todo:{}]", b.id)).unwrap(), None);
    assert_eq!(db.get_session("s1").unwrap().unwrap().todo_id, Some(a.id));

    assert_eq!(db.on_prompt("s2", "/w", "[todo:999]").unwrap(), None);
    assert_eq!(db.get_session("s2").unwrap().unwrap().state, SessionState::Running);
}

#[test]
fn marker_check_is_remembered() {
    let (_d, db) = open();
    assert!(!db.marker_checked("cse_1").unwrap());
    db.mark_marker_checked("cse_1").unwrap();
    db.mark_marker_checked("cse_1").unwrap();
    assert!(db.marker_checked("cse_1").unwrap());
}

#[test]
fn link_by_marker_links_recorded_session_without_changing_state() {
    let (_d, db) = open();
    let t = db.create_todo(new_todo("a")).unwrap();
    db.record_session("cse_1", "https://github.com/o/r", SessionState::Idle).unwrap();
    assert_eq!(db.link_by_marker("cse_1", &format!("[todo:{}] x", t.id)).unwrap(), Some(t.id));
    let s = db.get_session("cse_1").unwrap().unwrap();
    assert_eq!((s.todo_id, s.state), (Some(t.id), SessionState::Idle));
}

#[test]
fn open_adds_title_column_to_old_sessions_table() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("db.sqlite");
    let old = rusqlite::Connection::open(&path).unwrap();
    old.execute_batch(
        "CREATE TABLE sessions (session_id TEXT PRIMARY KEY, todo_id INTEGER, cwd TEXT NOT NULL,
         state TEXT NOT NULL, state_at INTEGER NOT NULL);
         INSERT INTO sessions VALUES ('s1', NULL, '/w', 'idle', 0);",
    )
    .unwrap();
    drop(old);
    let db = Db::open(&path).unwrap();
    assert_eq!(db.get_session("s1").unwrap().unwrap().title, None);
    db.set_session_title("s1", "t").unwrap();
    assert_eq!(db.get_session("s1").unwrap().unwrap().title.as_deref(), Some("t"));
}

#[test]
fn first_prompt_becomes_title_without_marker() {
    let (_d, db) = open();
    db.on_prompt("s1", "/w", "[todo:9]  fix the login bug").unwrap();
    db.on_prompt("s1", "/w", "second prompt").unwrap();
    assert_eq!(db.get_session("s1").unwrap().unwrap().title.as_deref(), Some("fix the login bug"));

    let long = "あ".repeat(200);
    db.on_prompt("s2", "/w", &long).unwrap();
    let t = db.get_session("s2").unwrap().unwrap().title.unwrap();
    assert_eq!(t.chars().count(), cts_core::TITLE_MAX_CHARS);
}

#[test]
fn patch_sets_and_clears_issue_url_and_cwd() {
    let (_d, db) = open();
    let t = db.create_todo(new_todo("a")).unwrap();
    let set = TodoPatch { issue_url: Some("https://github.com/o/r/issues/1".into()), cwd: Some("/w".into()), ..Default::default() };
    let u = db.update_todo(t.id, set).unwrap();
    assert_eq!((u.issue_url.as_deref(), u.cwd.as_deref()), (Some("https://github.com/o/r/issues/1"), Some("/w")));
    let clear = TodoPatch { issue_url: Some(String::new()), cwd: Some(String::new()), ..Default::default() };
    let u = db.update_todo(t.id, clear).unwrap();
    assert_eq!((u.issue_url, u.cwd), (None, None));
}

#[test]
fn needs_input_sessions_lists_every_waiting_session_linked_or_not() {
    let (_d, db) = open();
    let t = db.create_todo(new_todo("a")).unwrap();
    db.record_session("linked-wait", "/w", SessionState::NeedsInput).unwrap();
    db.link_session("linked-wait", t.id).unwrap();
    db.record_session("linked-run", "/w", SessionState::Running).unwrap();
    db.link_session("linked-run", t.id).unwrap();
    db.record_session("inbox-wait", "/w", SessionState::NeedsInput).unwrap();
    // A session put away still comes back when it asks.
    db.record_session("hidden-wait", "/w", SessionState::NeedsInput).unwrap();
    db.hide_session("hidden-wait").unwrap();
    let mut ids: Vec<String> = db.needs_input_sessions().unwrap().into_iter().map(|s| s.session_id).collect();
    ids.sort();
    assert_eq!(ids, vec!["hidden-wait", "inbox-wait", "linked-wait"]);
}

#[test]
fn issue_urls_already_imported() {
    let (_d, db) = open();
    db.create_todo(NewTodo { title: "a".into(), issue_url: Some("https://github.com/o/r/issues/1".into()), ..Default::default() }).unwrap();
    db.create_todo(new_todo("b")).unwrap();
    let urls = db.issue_urls().unwrap();
    assert_eq!(urls, vec!["https://github.com/o/r/issues/1".to_string()]);
}

#[test]
fn title_skips_system_reminder_blocks() {
    let (_d, db) = open();
    let prompt = "<system-reminder>\nThe user started this session without a folder.\n</system-reminder>\n[todo:1] README を直す";
    db.on_prompt("s1", "/w", prompt).unwrap();
    assert_eq!(db.get_session("s1").unwrap().unwrap().title.as_deref(), Some("README を直す"));

    // A prompt that is only injected context leaves the title for a later prompt.
    db.on_prompt("s2", "/w", "<system-reminder>\ncontext only\n</system-reminder>").unwrap();
    assert_eq!(db.get_session("s2").unwrap().unwrap().title, None);
    db.on_prompt("s2", "/w", "real prompt").unwrap();
    assert_eq!(db.get_session("s2").unwrap().unwrap().title.as_deref(), Some("real prompt"));
}

#[test]
fn live_cloud_sessions_excludes_local_and_ended() {
    let (_d, db) = open();
    db.record_session("cse_live", "https://github.com/o/r", SessionState::Idle).unwrap();
    db.record_session("cse_gone", "https://github.com/o/r", SessionState::Ended).unwrap();
    db.record_session("local-uuid", "/w", SessionState::Idle).unwrap();
    let ids: Vec<String> = db.live_cloud_sessions().unwrap().into_iter().map(|s| s.session_id).collect();
    assert_eq!(ids, vec!["cse_live"]);
}

#[test]
fn todos_and_sessions_keep_a_repo_list() {
    let (_d, db) = open();
    let t = db
        .create_todo(NewTodo { title: "a".into(), repos: vec!["o/r".into(), "o/s".into()], ..Default::default() })
        .unwrap();
    assert_eq!(t.repos, vec!["o/r", "o/s"]);
    let u = db.update_todo(t.id, TodoPatch { repos: Some(vec!["o/x".into()]), ..Default::default() }).unwrap();
    assert_eq!(u.repos, vec!["o/x"]);
    let u = db.update_todo(t.id, TodoPatch { repos: Some(vec![]), ..Default::default() }).unwrap();
    assert!(u.repos.is_empty());

    db.record_session("cse_1", "https://github.com/o/r", SessionState::Idle).unwrap();
    assert!(db.get_session("cse_1").unwrap().unwrap().repos.is_empty());
    db.set_session_repos("cse_1", &["o/r".into(), "o/s".into()]).unwrap();
    assert_eq!(db.get_session("cse_1").unwrap().unwrap().repos, vec!["o/r", "o/s"]);
}

#[test]
fn open_adds_repos_columns_to_old_tables() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("db.sqlite");
    let old = rusqlite::Connection::open(&path).unwrap();
    old.execute_batch(
        "CREATE TABLE todos (id INTEGER PRIMARY KEY, title TEXT NOT NULL, status TEXT NOT NULL DEFAULT 'todo',
         issue_url TEXT, cwd TEXT, memo TEXT, updated_at INTEGER NOT NULL);
         INSERT INTO todos (title, updated_at) VALUES ('old', 0);
         CREATE TABLE sessions (session_id TEXT PRIMARY KEY, todo_id INTEGER, cwd TEXT NOT NULL,
         state TEXT NOT NULL, state_at INTEGER NOT NULL, title TEXT);",
    )
    .unwrap();
    drop(old);
    let db = Db::open(&path).unwrap();
    assert!(db.get_todo(1).unwrap().unwrap().repos.is_empty());
}

#[test]
fn live_local_sessions_excludes_cloud_and_ended() {
    let (_d, db) = open();
    db.record_session("local-live", "/w", SessionState::Idle).unwrap();
    db.record_session("local-gone", "/w", SessionState::Ended).unwrap();
    db.record_session("cse_1", "https://github.com/o/r", SessionState::Idle).unwrap();
    let ids: Vec<String> = db.live_local_sessions().unwrap().into_iter().map(|s| s.session_id).collect();
    assert_eq!(ids, vec!["local-live"]);
}

#[test]
fn todo_prompt_is_stored_and_cleared() {
    let (_d, db) = open();
    let t = db.create_todo(new_todo("Fix login")).unwrap();
    assert_eq!(t.prompt, None);
    let start = cts_core::launch::start_prompt(t.id, &t.prompt_body(false));
    assert!(start.starts_with("/grilling Fix login") && start.ends_with(&format!(" [todo:{}]", t.id)), "{start}");
    let u = db.update_todo(t.id, TodoPatch { prompt: Some("まず計画を立てて".into()), ..Default::default() }).unwrap();
    assert_eq!(u.prompt.as_deref(), Some("まず計画を立てて"));
    assert!(u.prompt_body(false).starts_with("まず計画を立てて"), "{}", u.prompt_body(false));
    let u = db.update_todo(t.id, TodoPatch { prompt: Some("  ".into()), ..Default::default() }).unwrap();
    assert_eq!(u.prompt, None);
}

#[test]
fn issue_state_change_reports_previous_value() {
    let (_d, db) = open();
    let t = db.create_todo(NewTodo { title: "a".into(), issue_url: Some("https://github.com/o/r/issues/1".into()), ..Default::default() }).unwrap();
    assert_eq!(t.issue_state, None);
    assert_eq!(db.set_issue_state(t.id, "open").unwrap(), None);
    assert_eq!(db.set_issue_state(t.id, "closed").unwrap().as_deref(), Some("open"));
    assert_eq!(db.get_todo(t.id).unwrap().unwrap().issue_state.as_deref(), Some("closed"));
    // Changing the URL forgets the old state.
    let u = db.update_todo(t.id, TodoPatch { issue_url: Some("https://github.com/o/r/issues/2".into()), ..Default::default() }).unwrap();
    assert_eq!(u.issue_state, None);
}

#[test]
fn todo_keeps_one_pr_and_its_state() {
    let (_d, db) = open();
    let t = db.create_todo(new_todo("a")).unwrap();
    let u = db.update_todo(t.id, TodoPatch { pr_url: Some("https://github.com/o/r/pull/5".into()), ..Default::default() }).unwrap();
    assert_eq!(u.pr_url.as_deref(), Some("https://github.com/o/r/pull/5"));
    assert_eq!(db.set_pr_state(t.id, "review_requested").unwrap(), None);
    assert_eq!(db.set_pr_state(t.id, "merged").unwrap().as_deref(), Some("review_requested"));
    let u = db.update_todo(t.id, TodoPatch { pr_url: Some(String::new()), ..Default::default() }).unwrap();
    assert_eq!((u.pr_url, u.pr_state), (None, None));
}

#[test]
fn the_default_prompt_grills_the_title_and_memo() {
    let (_d, db) = open();
    let t = db.create_todo(NewTodo { title: "Fix login".into(), memo: Some("see logs".into()), ..Default::default() }).unwrap();
    assert!(t.prompt_body(false).starts_with("/grilling Fix login\n\nsee logs"), "{}", t.prompt_body(false));
    // A custom prompt wins over the default.
    let c = db.update_todo(t.id, TodoPatch { prompt: Some("自由に".into()), ..Default::default() }).unwrap();
    assert!(c.prompt_body(false).starts_with("自由に"), "{}", c.prompt_body(false));
}

#[test]
fn planning_splits_any_todo_into_subtasks() {
    let (_d, db) = open();
    let t = db.create_todo(NewTodo { title: "ダッシュボード刷新".into(), repos: vec!["o/web".into()], ..Default::default() }).unwrap();
    let body = t.prompt_body(true);
    assert!(body.starts_with("/grilling ダッシュボード刷新"), "{body}");
    assert!(body.contains("create_todo") && body.contains(&format!("parent_id={}", t.id)), "{body}");
    assert!(!body.contains("--add-reviewer"), "planning makes no PR: {body}");
    // Then it stays as the subtasks' orchestrator.
    for tool in ["set_plan", "start_subtask", "reply_to_subtask", "fix_subtask", "escalate", "log_progress"] {
        assert!(body.contains(tool), "{tool}: {body}");
    }
    assert!(body.contains("AskUserQuestion"), "asks where to start them: {body}");
    // A Cloud subtask is told things through the app, as a herdr one is: SendMessage does not reach it.
    assert!(!body.contains("SendMessage") && !body.contains("ListAgents") && !body.contains("送れないので"), "{body}");
    // A custom prompt is planned too.
    let c = db.update_todo(t.id, TodoPatch { prompt: Some("分けて進めたい".into()), ..Default::default() }).unwrap();
    let body = c.prompt_body(true);
    assert!(body.starts_with("分けて進めたい") && body.contains("create_todo"), "{body}");
}

#[test]
fn prompts_ask_through_ask_user_question_and_implementation_asks_whom_to_review() {
    let (_d, db) = open();
    let asks = |body: &str| body.contains("AskUserQuestion");
    let reviewer = |body: &str| body.contains("レビューを誰に頼むか") && body.contains("--add-reviewer");
    let t = db.create_todo(new_todo("fix")).unwrap();
    assert!(asks(&t.prompt_body(false)) && reviewer(&t.prompt_body(false)), "{}", t.prompt_body(false));
    let c = db.update_todo(t.id, TodoPatch { prompt: Some("自由に".into()), ..Default::default() }).unwrap();
    assert!(asks(&c.prompt_body(false)) && reviewer(&c.prompt_body(false)), "a custom prompt too: {}", c.prompt_body(false));
    let p = db.create_todo(NewTodo { title: "横断".into(), repos: vec!["o/a".into(), "o/b".into()], ..Default::default() }).unwrap();
    assert!(asks(&p.prompt_body(true)) && !reviewer(&p.prompt_body(true)), "planning makes no PR: {}", p.prompt_body(true));
}

#[test]
fn input_todos_become_readings() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("db.sqlite");
    let old = rusqlite::Connection::open(&path).unwrap();
    old.execute_batch(
        "CREATE TABLE todos (id INTEGER PRIMARY KEY, title TEXT NOT NULL,
         status TEXT NOT NULL DEFAULT 'todo' CHECK (status IN ('todo', 'doing', 'review', 'pending', 'done')),
         issue_url TEXT, cwd TEXT, memo TEXT, updated_at INTEGER NOT NULL, repos TEXT, prompt TEXT, issue_state TEXT,
         pr_url TEXT, pr_state TEXT, queue_runner TEXT, queue_pos INTEGER, queue_error TEXT, kind TEXT,
         parent_id INTEGER REFERENCES todos(id) ON DELETE SET NULL);
         CREATE TABLE links (id INTEGER PRIMARY KEY, todo_id INTEGER NOT NULL REFERENCES todos(id) ON DELETE CASCADE,
         url TEXT NOT NULL, title TEXT, image TEXT, created_at INTEGER NOT NULL);
         INSERT INTO todos (id, title, status, updated_at, kind) VALUES (3, 'fix it', 'doing', 5, 'implementation');
         INSERT INTO todos (id, title, status, memo, updated_at, kind) VALUES (7, 'Rust の所有権', 'todo', 'ch4', 6, 'input');
         INSERT INTO todos (id, title, status, updated_at, kind) VALUES (9, '読んだ', 'done', 7, 'input');
         INSERT INTO links (todo_id, url, title, created_at) VALUES (7, 'https://doc.rust-lang.org/book/ch04-00.html', 'Ownership', 1);
         INSERT INTO links (todo_id, url, created_at) VALUES (3, 'https://example.com/spec', 2);",
    )
    .unwrap();
    drop(old);
    let db = Db::open(&path).unwrap();
    assert_eq!(db.list_todos(None).unwrap().iter().map(|t| t.id).collect::<Vec<_>>(), [3]);
    // Their pages are articles to read; one with no page has nothing to keep.
    let readings = db.list_readings().unwrap();
    assert_eq!(
        readings.iter().map(|r| (r.kind, r.url.as_str(), r.title.as_str(), r.created_at)).collect::<Vec<_>>(),
        [(ReadingKind::Article, "https://doc.rust-lang.org/book/ch04-00.html", "Ownership", 1)]
    );
    // Opening again moves nothing twice.
    drop(db);
    assert_eq!(Db::open(&path).unwrap().list_readings().unwrap().len(), 1);
}

fn article(url: &str, title: &str) -> NewReading {
    NewReading { kind: ReadingKind::Article, url: url.into(), title: title.into(), ..Default::default() }
}

#[test]
fn readings_are_kept_once_newest_first() {
    let (_d, db) = open();
    let a = db.add_reading(&article("https://a.example/", "A")).unwrap();
    let post = NewReading { kind: ReadingKind::Post, url: "https://x.com/u/status/1".into(), title: "@u: 投稿".into(), text: Some("投稿の本文".into()), ..Default::default() };
    let b = db.add_reading(&post).unwrap();
    assert_eq!((b.kind, b.title.as_str(), b.text.as_deref(), b.tags.clone()), (ReadingKind::Post, "@u: 投稿", Some("投稿の本文"), None), "not sorted yet");
    // Kept again: still the one, as it was.
    assert_eq!(db.add_reading(&article("https://a.example/", "A again")).unwrap(), a);
    assert_eq!(db.list_readings().unwrap().iter().map(|x| x.id).collect::<Vec<_>>(), [b.id, a.id]);
    db.delete_reading(a.id).unwrap();
    assert_eq!(db.list_readings().unwrap().len(), 1);
    assert!(matches!(db.delete_reading(a.id), Err(Error::ReadingNotFound(_))));
}

#[test]
fn a_reading_is_sorted_into_tags_once_and_can_be_retagged() {
    let (_d, db) = open();
    let a = db.add_reading(&article("https://a.example/", "A")).unwrap();
    let b = db.add_reading(&NewReading { text: Some("投稿の本文".into()), ..article("https://b.example/", "B") }).unwrap();
    assert_eq!(db.unsorted_readings().unwrap().iter().map(|x| x.id).collect::<Vec<_>>(), [a.id, b.id], "the oldest first");
    // What its page says fills in only what it lacks.
    db.fill_reading(a.id, Some("説明"), Some("https://a.example/og.png")).unwrap();
    db.fill_reading(b.id, Some("ページの説明"), None).unwrap();
    db.set_reading_tags(a.id, &["フロントエンド".into(), "パフォーマンス".into()]).unwrap();
    db.set_reading_tags(b.id, &[]).unwrap();
    let list = db.list_readings().unwrap();
    let a = list.iter().find(|x| x.id == a.id).unwrap();
    assert_eq!(a.tags, Some(vec!["フロントエンド".to_string(), "パフォーマンス".to_string()]));
    assert_eq!((a.text.as_deref(), a.image.as_deref()), (Some("説明"), Some("https://a.example/og.png")));
    let b = list.iter().find(|x| x.id == b.id).unwrap();
    assert_eq!((b.text.as_deref(), b.tags.clone()), (Some("投稿の本文"), Some(vec![])), "none fits: sorted all the same");
    assert!(db.unsorted_readings().unwrap().is_empty());
    assert!(matches!(db.set_reading_tags(999, &[]), Err(Error::ReadingNotFound(999))));
}

#[test]
fn readings_are_sorted_again_once_a_tag_they_have_is_gone() {
    let (_d, db) = open();
    let a = db.add_reading(&article("https://a.example/", "A")).unwrap();
    let b = db.add_reading(&article("https://b.example/", "B")).unwrap();
    db.set_reading_tags(a.id, &["フロントエンド".into()]).unwrap();
    db.set_reading_tags(b.id, &[]).unwrap();
    assert_eq!(db.unsort_readings_if_tags_gone(&["フロントエンド", "QA"]).unwrap(), 0, "every tag still there: kept");
    assert!(db.unsorted_readings().unwrap().is_empty());
    // A tag gone: every reading is sorted again (one with none fitting too, as one of the new may).
    assert_eq!(db.unsort_readings_if_tags_gone(&["QA"]).unwrap(), 2);
    assert_eq!(db.unsorted_readings().unwrap().len(), 2);
}

#[test]
fn jev_requests_are_tallied_for_today_the_month_and_all_along() {
    let (_d, db) = open();
    assert_eq!(db.jev_spend().unwrap(), JevSpend::default());
    db.add_jev_usage(&Usage { input_tokens: 1200, output_tokens: 21 }).unwrap();
    db.add_jev_usage(&Usage { input_tokens: 800, output_tokens: 10 }).unwrap();
    let tally = JevTally { calls: 2, input_tokens: 2000, output_tokens: 31 };
    assert_eq!(db.jev_spend().unwrap(), JevSpend { today: tally, month: tally, all: tally });
}

#[test]
fn a_db_from_before_jev_was_tallied_tallies_it() {
    let (dir, db) = open();
    drop(db);
    rusqlite::Connection::open(db_path(&dir)).unwrap().execute_batch("DROP TABLE jev_usage; DROP TABLE jev_credit;").unwrap();
    let db = Db::open(&db_path(&dir)).unwrap();
    db.add_jev_usage(&Usage { input_tokens: 5, output_tokens: 1 }).unwrap();
    assert_eq!(db.jev_spend().unwrap().month.calls, 1);
    assert_eq!(db.set_jev_credit(5.0, 0.0).unwrap().base_input_tokens, 5);
}

#[test]
fn databases_are_made_renamed_and_put_away() {
    let (_d, db) = open();
    let front = db.create_database("  Frontend Backlog ").unwrap();
    let back = db.create_database("Backend Backlog").unwrap();
    assert_eq!(front.name, "Frontend Backlog", "trimmed");
    assert_eq!(db.databases().unwrap().iter().map(|d| d.name.as_str()).collect::<Vec<_>>(), ["Frontend Backlog", "Backend Backlog"], "in the order made");
    assert!(matches!(db.create_database("Frontend Backlog"), Err(Error::DatabaseNameTaken(_))));
    assert!(matches!(db.create_database("  "), Err(Error::DatabaseNameEmpty)));
    db.rename_database(back.id, "API Backlog").unwrap();
    assert!(matches!(db.rename_database(back.id, "Frontend Backlog"), Err(Error::DatabaseNameTaken(_))));
    assert_eq!(db.databases().unwrap()[1].name, "API Backlog");
    db.delete_database(front.id).unwrap();
    assert_eq!(db.databases().unwrap().len(), 1);
    assert!(matches!(db.delete_database(front.id), Err(Error::DatabaseNotFound(_))));
    assert!(matches!(db.rename_database(front.id, "x"), Err(Error::DatabaseNotFound(_))));
}

#[test]
fn a_todo_is_in_one_database_at_most() {
    let (_d, db) = open();
    let front = db.create_database("Frontend Backlog").unwrap();
    let back = db.create_database("Backend Backlog").unwrap();
    let a = db.create_todo(new_todo("a")).unwrap();
    let b = db.create_todo(new_todo("b")).unwrap();
    db.set_todo_database(a.id, Some(front.id)).unwrap();
    db.set_todo_database(b.id, Some(front.id)).unwrap();
    db.set_todo_database(b.id, Some(back.id)).unwrap();
    let todos_of = |db: &Db| db.databases().unwrap().into_iter().map(|d| d.todos).collect::<Vec<_>>();
    assert_eq!(todos_of(&db), [vec![a.id], vec![b.id]], "moved, not copied");
    db.set_todo_database(a.id, None).unwrap();
    assert_eq!(todos_of(&db), [vec![], vec![b.id]]);
    assert!(matches!(db.set_todo_database(999, Some(back.id)), Err(Error::TodoNotFound(999))));
    assert!(matches!(db.set_todo_database(a.id, Some(999)), Err(Error::DatabaseNotFound(999))));
    // A todo deleted leaves its database; a database deleted leaves its todos.
    db.delete_todo(b.id).unwrap();
    assert_eq!(todos_of(&db), [Vec::<i64>::new(), vec![]]);
    db.set_todo_database(a.id, Some(back.id)).unwrap();
    db.delete_database(back.id).unwrap();
    assert!(db.get_todo(a.id).unwrap().is_some());
}

#[test]
fn a_db_from_before_databases_has_them() {
    let (dir, db) = open();
    drop(db);
    rusqlite::Connection::open(db_path(&dir)).unwrap().execute_batch("DROP TABLE database_todos; DROP TABLE databases;").unwrap();
    let db = Db::open(&db_path(&dir)).unwrap();
    assert_eq!(db.create_database("Frontend Backlog").unwrap().name, "Frontend Backlog");
}

#[test]
fn jev_credit_left_is_what_the_console_left_less_what_the_app_used_since() {
    let (_d, db) = open();
    assert_eq!(db.jev_credit().unwrap(), None);
    db.add_jev_usage(&Usage { input_tokens: 1_000_000, output_tokens: 0 }).unwrap();
    // Read off the console after that request: it is in the console's Spend already.
    let credit = db.set_jev_credit(5.0, 0.1727).unwrap();
    assert_eq!((credit.credit, credit.spent, credit.base_input_tokens), (5.0, 0.1727, 1_000_000));
    assert_eq!(db.jev_credit().unwrap(), Some(credit));
    let all = |db: &Db| db.jev_spend().unwrap().all.input_tokens;
    assert_eq!(format!("{:.4}", credit.left(all(&db))), "4.8273");
    db.add_jev_usage(&Usage { input_tokens: 2_000_000, output_tokens: 50 }).unwrap();
    assert_eq!(format!("{:.4}", credit.left(all(&db))), "4.7433", "2M input tokens since: $0.084 off");
    // Read again: the app's use so far is in the new Spend.
    assert_eq!(db.set_jev_credit(5.0, 0.26).unwrap().base_input_tokens, 3_000_000);
    db.clear_jev_credit().unwrap();
    assert_eq!(db.jev_credit().unwrap(), None);
}

#[test]
fn a_post_keeps_the_links_in_it() {
    let (_d, db) = open();
    let links = vec!["https://t.co/abc".to_string(), "https://t.co/def".to_string()];
    let post = NewReading { kind: ReadingKind::Post, links: links.clone(), ..article("https://x.com/u/status/1", "@u: hi") };
    assert_eq!(db.add_reading(&post).unwrap().links, links);
    assert_eq!(db.add_reading(&article("https://a.example/", "A")).unwrap().links, Vec::<String>::new());
}

#[test]
fn a_post_kept_before_its_links_were_gets_them_when_kept_again() {
    let (_d, db) = open();
    let bare = NewReading { kind: ReadingKind::Post, ..article("https://x.com/u/status/1", "@u: hi") };
    db.add_reading(&bare).unwrap();
    let links = vec!["https://t.co/abc".to_string()];
    let again = db.add_reading(&NewReading { links: links.clone(), ..bare.clone() }).unwrap();
    assert_eq!(again.links, links, "filled in");
    let other = NewReading { links: vec!["https://t.co/zzz".into()], ..bare };
    assert_eq!(db.add_reading(&other).unwrap().links, links, "the links kept stay");
    assert_eq!(db.list_readings().unwrap().len(), 1);
}

#[test]
fn the_readings_kept_on_a_day_are_found_by_the_local_date() {
    let (_d, db) = open();
    let post = db.add_reading(&NewReading { kind: ReadingKind::Post, ..article("https://x.com/u/status/1", "@u: hi") }).unwrap();
    let a = db.add_reading(&article("https://a.example/", "A")).unwrap();
    let today = db.local_day(0).unwrap();
    assert_eq!(db.readings_on(&today).unwrap().iter().map(|r| r.id).collect::<Vec<_>>(), [post.id, a.id], "every kind, in the order kept");
    assert!(db.readings_on(&db.local_day(-1).unwrap()).unwrap().is_empty());
}

#[test]
fn a_day_s_digest_is_kept_once_made_or_why_not() {
    let (_d, db) = open();
    assert_eq!(db.digest("2026-10-17").unwrap(), None);
    db.set_digest("2026-10-17", Err("claude: busy")).unwrap();
    assert_eq!(db.digest("2026-10-17").unwrap().map(|d| (d.url, d.error)), Some((None, Some("claude: busy".into()))));
    db.set_digest("2026-10-17", Ok("https://claude.ai/artifact/abc")).unwrap();
    db.set_digest("2026-10-18", Ok("https://claude.ai/artifact/def")).unwrap();
    let all = db.digests().unwrap();
    assert_eq!(all.iter().map(|d| (d.day.as_str(), d.url.as_deref(), d.error.as_deref())).collect::<Vec<_>>(), [("2026-10-18", Some("https://claude.ai/artifact/def"), None), ("2026-10-17", Some("https://claude.ai/artifact/abc"), None)], "newest first");
}

#[test]
fn a_day_s_digest_made_in_a_session_takes_the_artifact_it_publishes() {
    let (_d, db) = open();
    db.start_digest("2026-10-18", "sess-1").unwrap();
    let making = db.digest("2026-10-18").unwrap().unwrap();
    assert_eq!((making.session_id.as_deref(), making.url, making.error), (Some("sess-1"), None, None), "being made");
    assert!(!db.digest_made_by("other", "https://claude.ai/artifact/zzz").unwrap(), "another session's artifact is not it");
    assert!(db.digest_made_by("sess-1", "https://claude.ai/artifact/abc").unwrap());
    assert!(!db.digest_made_by("sess-1", "https://claude.ai/artifact/later").unwrap(), "the first one published stays");
    assert_eq!(db.digest("2026-10-18").unwrap().unwrap().url.as_deref(), Some("https://claude.ai/artifact/abc"));
    // Made again: a new session, from scratch.
    db.start_digest("2026-10-18", "sess-2").unwrap();
    assert_eq!(db.digest("2026-10-18").unwrap().unwrap().url, None);
}

#[test]
fn a_digest_s_session_is_off_the_lists() {
    let (dir, db) = open();
    db.register_session("sess-1", "/home", "読みものの日報 2026-10-18", None).unwrap();
    db.start_digest("2026-10-18", "sess-1").unwrap();
    assert!(db.unlinked_sessions().unwrap()[0].hidden);
    // One started before they were put away is, once opened again.
    db.register_session("sess-0", "/home", "読みものの日報 2026-10-17", None).unwrap();
    drop(db);
    rusqlite::Connection::open(db_path(&dir))
        .unwrap()
        .execute("INSERT INTO digests (day, made_at, session_id) VALUES ('2026-10-17', 0, 'sess-0')", [])
        .unwrap();
    let db = Db::open(&db_path(&dir)).unwrap();
    assert!(db.get_session("sess-0").unwrap().unwrap().hidden);
}

#[test]
fn a_digest_of_readings_picked_by_hand_is_kept_as_it_is_made() {
    let (_d, db) = open();
    let picked = |id| db.picked_digests().unwrap().into_iter().find(|p| p.id == id).unwrap();
    let page = db.add_picked_digest(&[3, 1], false, "ページを読んでいます").unwrap();
    let podcast = db.add_picked_digest(&[2], true, "ページを読んでいます").unwrap();
    assert_eq!(db.picked_digests().unwrap().iter().map(|p| p.id).collect::<Vec<_>>(), [podcast, page], "newest first");
    let p = picked(page);
    assert_eq!((p.readings, p.podcast, p.stage.as_deref(), p.url, p.error), (vec![3, 1], false, Some("ページを読んでいます"), None, None), "the readings in the order picked");
    db.set_picked_stage(podcast, "音声を作っています（2/3）").unwrap();
    assert_eq!(picked(podcast).stage.as_deref(), Some("音声を作っています（2/3）"));
    db.fail_picked_digest(podcast, "Gemini の API キーがありません").unwrap();
    assert_eq!((picked(podcast).stage, picked(podcast).error.as_deref()), (None, Some("Gemini の API キーがありません")));
    db.register_session("sess-9", "/home", "読みものの日報（選んだ 2 件）", None).unwrap();
    db.start_picked_digest(page, "sess-9").unwrap();
    assert!(db.get_session("sess-9").unwrap().unwrap().hidden, "its session is off the lists");
    assert_eq!((picked(page).stage, picked(page).session_id.as_deref()), (None, Some("sess-9")), "the session makes the page now");
    assert!(db.digest_made_by("sess-9", "https://claude.ai/artifact/xyz").unwrap(), "what it publishes is the page");
    assert_eq!(picked(page).url.as_deref(), Some("https://claude.ai/artifact/xyz"));
    assert!(!db.digest_made_by("sess-9", "https://claude.ai/artifact/later").unwrap(), "the first one published stays");
}

#[test]
fn a_digest_is_what_its_session_publishes_not_a_file_it_writes() {
    let (_d, db) = open();
    db.start_digest("2026-10-18", "sess-1").unwrap();
    let picked = db.add_picked_digest(&[1], false, "ページを読んでいます").unwrap();
    db.start_picked_digest(picked, "sess-2").unwrap();
    for session in ["sess-1", "sess-2"] {
        assert!(!db.digest_made_by(session, "/private/tmp/scratchpad/20261019-reading-digest.html").unwrap(), "the html skill's file, written before publishing");
        assert!(db.digest_made_by(session, "https://claude.ai/artifact/abc").unwrap());
    }
    assert_eq!(db.digest("2026-10-18").unwrap().unwrap().url.as_deref(), Some("https://claude.ai/artifact/abc"));
    assert_eq!(db.picked_digests().unwrap()[0].url.as_deref(), Some("https://claude.ai/artifact/abc"));
}

#[test]
fn a_picked_digest_made_again_is_the_same_one_from_scratch() {
    let (_d, db) = open();
    let id = db.add_picked_digest(&[2, 1], true, "ページを読んでいます").unwrap();
    db.start_picked_digest(id, "sess-1").unwrap();
    db.fail_picked_digest(id, "止まっていました").unwrap();
    db.restart_picked_digest(id, "ページを読んでいます").unwrap();
    let all = db.picked_digests().unwrap();
    assert_eq!(all.len(), 1, "no second one");
    let p = &all[0];
    assert_eq!((p.readings.clone(), p.podcast, p.stage.as_deref(), p.error.clone(), p.session_id.clone(), p.url.clone()), (vec![2, 1], true, Some("ページを読んでいます"), None, None, None));
}

#[test]
fn picked_digests_left_half_made_are_failed_at_launch() {
    let (_d, db) = open();
    let left = db.add_picked_digest(&[1], true, "台本を書いています").unwrap();
    let made = db.add_picked_digest(&[2], false, "ページを読んでいます").unwrap();
    db.start_picked_digest(made, "sess-1").unwrap();
    db.fail_unfinished_picked_digests("Shosai が途中で終わりました").unwrap();
    let all = db.picked_digests().unwrap();
    let of = |id| all.iter().find(|p| p.id == id).unwrap();
    assert_eq!((of(left).stage.as_deref(), of(left).error.as_deref()), (None, Some("Shosai が途中で終わりました")));
    assert_eq!(of(made).error, None, "a page a session makes is left to it");
}

#[test]
fn the_x_digests_made_before_are_the_days_digests() {
    let (dir, db) = open();
    drop(db);
    rusqlite::Connection::open(db_path(&dir))
        .unwrap()
        .execute_batch(
            "DROP TABLE digests;
             CREATE TABLE x_digests (day TEXT PRIMARY KEY, url TEXT, error TEXT, made_at INTEGER NOT NULL);
             INSERT INTO x_digests VALUES ('2026-10-18', 'https://claude.ai/artifact/abc', NULL, 1);",
        )
        .unwrap();
    let db = Db::open(&db_path(&dir)).unwrap();
    assert_eq!(db.digests().unwrap().iter().map(|d| d.day.as_str()).collect::<Vec<_>>(), ["2026-10-18"]);
    drop(db);
    let left: i64 = rusqlite::Connection::open(db_path(&dir)).unwrap().query_row("SELECT COUNT(*) FROM sqlite_master WHERE name = 'x_digests'", [], |r| r.get(0)).unwrap();
    assert_eq!(left, 0, "the old table goes");
}

#[test]
fn a_reading_read_is_kept_or_let_go() {
    let (_d, db) = open();
    let a = db.add_reading(&article("https://a.example/", "A")).unwrap();
    assert!(!a.kept, "to read, at first");
    db.set_reading_kept(a.id, true).unwrap();
    assert!(db.list_readings().unwrap()[0].kept);
    db.set_reading_kept(a.id, false).unwrap();
    assert!(!db.list_readings().unwrap()[0].kept);
    assert!(matches!(db.set_reading_kept(999, true), Err(Error::ReadingNotFound(999))));
}

#[test]
fn a_db_from_before_readings_were_kept_has_them_all_to_read() {
    let (dir, db) = open();
    db.add_reading(&article("https://a.example/", "A")).unwrap();
    drop(db);
    rusqlite::Connection::open(db_path(&dir)).unwrap().execute_batch("ALTER TABLE readings DROP COLUMN kept;").unwrap();
    let db = Db::open(&db_path(&dir)).unwrap();
    assert!(!db.list_readings().unwrap()[0].kept);
}

#[test]
fn a_book_keeps_its_chapters_and_which_are_read() {
    let (_d, db) = open();
    let root = "https://learning.oreilly.com/library/view/ddia/9781491903063/";
    let ch = |n: u32| format!("{root}ch{n:02}.html");
    let book = NewReading {
        kind: ReadingKind::Book,
        url: root.into(),
        title: "Designing Data-Intensive Applications".into(),
        chapters: vec![("Reliable, Scalable, and Maintainable Applications".into(), ch(1)), ("Data Models and Query Languages".into(), ch(2)), ("Storage and Retrieval".into(), ch(3))],
        ..Default::default()
    };
    let b = db.add_reading(&book).unwrap();
    assert_eq!(b.chapters.iter().map(|c| (c.position, c.title.as_str(), c.read)).collect::<Vec<_>>(), [(1, "Reliable, Scalable, and Maintainable Applications", false), (2, "Data Models and Query Languages", false), (3, "Storage and Retrieval", false)]);
    db.set_chapter_read(b.id, 2, true).unwrap();
    // A chapter's page read to its end marks it, wherever it is linked from.
    assert!(db.mark_chapter_read(&format!("{}#sec1", ch(1))).unwrap());
    assert!(!db.mark_chapter_read("https://example.com/other").unwrap(), "not a chapter");
    let read = |db: &Db| db.list_readings().unwrap()[0].chapters.iter().filter(|c| c.read).map(|c| c.position).collect::<Vec<_>>();
    assert_eq!(read(&db), [1, 2]);
    db.set_chapter_read(b.id, 2, false).unwrap();
    assert_eq!(read(&db), [1]);
    // Kept again from another chapter's page: the marks stay, a chapter added since joins.
    let again = NewReading { chapters: [book.chapters.clone(), vec![("Encoding and Evolution".into(), ch(4))]].concat(), ..book };
    assert_eq!(db.add_reading(&again).unwrap().chapters.len(), 4);
    assert_eq!(read(&db), [1]);
    db.delete_reading(b.id).unwrap();
    assert!(!db.mark_chapter_read(&ch(3)).unwrap(), "its chapters went with it");
}

#[test]
fn inputs_become_readings_and_the_themes_go() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("db.sqlite");
    let old = rusqlite::Connection::open(&path).unwrap();
    old.execute_batch(
        "CREATE TABLE categories (id INTEGER PRIMARY KEY, name TEXT NOT NULL);
         CREATE TABLE themes (id INTEGER PRIMARY KEY AUTOINCREMENT, name TEXT NOT NULL, goal TEXT, doc_url TEXT, updated_at INTEGER NOT NULL, category_id INTEGER);
         CREATE TABLE inputs (id INTEGER PRIMARY KEY, title TEXT NOT NULL, memo TEXT, done INTEGER NOT NULL DEFAULT 0, updated_at INTEGER NOT NULL, theme_id INTEGER);
         CREATE TABLE input_links (id INTEGER PRIMARY KEY, input_id INTEGER NOT NULL, url TEXT NOT NULL, title TEXT, image TEXT, created_at INTEGER NOT NULL);
         CREATE TABLE feynman_points (id INTEGER PRIMARY KEY, subject_kind TEXT NOT NULL, subject_id INTEGER NOT NULL, position INTEGER NOT NULL, text TEXT NOT NULL, created_at INTEGER NOT NULL);
         CREATE TABLE feynman_attempts (id INTEGER PRIMARY KEY, subject_kind TEXT NOT NULL, subject_id INTEGER NOT NULL, explanation TEXT NOT NULL, grade TEXT NOT NULL, score INTEGER NOT NULL, created_at INTEGER NOT NULL);
         INSERT INTO categories (name) VALUES ('Rust');
         INSERT INTO themes (name, updated_at, category_id) VALUES ('所有権', 1, 1);
         INSERT INTO inputs (id, title, updated_at, theme_id) VALUES (1, 'Rust の所有権', 2, 1);
         INSERT INTO inputs (id, title, done, updated_at) VALUES (2, '読んだ', 1, 2);
         INSERT INTO input_links (input_id, url, title, image, created_at) VALUES (1, 'https://doc.rust-lang.org/book/ch04-00.html', 'Ownership', 'https://i.example/o.png', 3);
         INSERT INTO input_links (input_id, url, created_at) VALUES (1, 'https://doc.rust-lang.org/book/ch04-01.html', 4);
         INSERT INTO input_links (input_id, url, created_at) VALUES (2, 'https://a.example/', 5);
         INSERT INTO feynman_attempts (subject_kind, subject_id, explanation, grade, score, created_at) VALUES ('theme', 1, 'x', '{}', 50, 1);",
    )
    .unwrap();
    drop(old);
    let db = Db::open(&path).unwrap();
    let readings = db.list_readings().unwrap();
    assert!(readings.iter().all(|r| r.kind == ReadingKind::Article && r.tags.is_none()), "articles, to be sorted");
    assert_eq!(
        readings.iter().map(|r| (r.url.as_str(), r.title.as_str(), r.image.as_deref())).collect::<Vec<_>>(),
        [
            ("https://a.example/", "読んだ", None),
            ("https://doc.rust-lang.org/book/ch04-01.html", "Rust の所有権", None),
            ("https://doc.rust-lang.org/book/ch04-00.html", "Ownership", Some("https://i.example/o.png")),
        ],
        "each page an article, named as its input when it had no name"
    );
    let left: i64 = rusqlite::Connection::open(&path)
        .unwrap()
        .query_row("SELECT COUNT(*) FROM sqlite_master WHERE name IN ('inputs', 'input_links', 'themes', 'categories', 'feynman_points', 'feynman_attempts')", [], |r| r.get(0))
        .unwrap();
    assert_eq!(left, 0, "the themes, their reviews and the inputs go");
    drop(db);
    assert_eq!(Db::open(&path).unwrap().list_readings().unwrap().len(), 3, "only once");
}

#[test]
fn session_branch_is_stored() {
    let (_d, db) = open();
    db.record_session("cse_1", "https://github.com/o/r", SessionState::Idle).unwrap();
    db.set_session_branch("cse_1", "claude/todo-1-ab").unwrap();
    assert_eq!(db.get_session("cse_1").unwrap().unwrap().branch.as_deref(), Some("claude/todo-1-ab"));
}

#[test]
fn live_sessions_lists_the_not_ended_linked_or_not() {
    let (_d, db) = open();
    let t = db.create_todo(new_todo("a")).unwrap();
    for (id, st) in [("a", SessionState::Running), ("b", SessionState::Ended), ("c", SessionState::Idle)] {
        db.record_session(id, "/w", st).unwrap();
        if id != "c" {
            db.link_session(id, t.id).unwrap();
        }
    }
    let mut ids: Vec<String> = db.live_sessions().unwrap().into_iter().map(|s| s.session_id).collect();
    ids.sort();
    assert_eq!(ids, vec!["a", "c"]);
}

#[test]
fn children_finish_their_parent() {
    let (_d, db) = open();
    let parent = db.create_todo(NewTodo { title: "p".into(), repos: vec!["o/a".into(), "o/b".into()], ..Default::default() }).unwrap();
    assert!(parent.is_orchestrator());
    let a = db.create_todo(NewTodo { title: "a".into(), repos: vec!["o/a".into()], parent_id: Some(parent.id), ..Default::default() }).unwrap();
    let b = db.create_todo(NewTodo { title: "b".into(), repos: vec!["o/b".into()], parent_id: Some(parent.id), ..Default::default() }).unwrap();
    assert_eq!(a.parent_id, Some(parent.id));
    assert_eq!(db.children(parent.id).unwrap().len(), 2);
    db.update_todo(a.id, TodoPatch { status: Some(Status::Done), ..Default::default() }).unwrap();
    assert_ne!(db.get_todo(parent.id).unwrap().unwrap().status, Status::Done);
    db.update_todo(b.id, TodoPatch { status: Some(Status::Done), ..Default::default() }).unwrap();
    assert_eq!(db.get_todo(parent.id).unwrap().unwrap().status, Status::Done);
}

#[test]
fn orchestrator_prompt_plans_child_todos() {
    let (_d, db) = open();
    let p = db.create_todo(NewTodo { title: "横断改修".into(), repos: vec!["o/a".into(), "o/b".into()], ..Default::default() }).unwrap();
    let body = p.prompt_body(true);
    assert!(body.starts_with("/grilling 横断改修"), "{body}");
    assert!(body.contains(&format!("parent_id={}", p.id)) && body.contains("o/a") && body.contains("o/b"), "{body}");
}

#[test]
fn implementation_prompt_asks_the_pr_to_close_the_issue() {
    let (_d, db) = open();
    let url = "https://github.com/o/r/issues/7";
    let t = db.create_todo(NewTodo { title: "fix".into(), issue_url: Some(url.into()), ..Default::default() }).unwrap();
    assert!(t.prompt_body(false).contains(&format!("Closes {url}")), "{}", t.prompt_body(false));
    let c = db.update_todo(t.id, TodoPatch { prompt: Some("自由に".into()), ..Default::default() }).unwrap();
    assert!(c.prompt_body(false).starts_with("自由に") && c.prompt_body(false).contains(&format!("Closes {url}")));
    assert!(!t.prompt_body(true).contains("Closes"), "planning makes no PR: {}", t.prompt_body(true));
}

#[test]
fn migrated_integer_columns_read_back_as_integers() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("db.sqlite");
    let old = rusqlite::Connection::open(&path).unwrap();
    old.execute_batch(
        "CREATE TABLE todos (id INTEGER PRIMARY KEY, title TEXT NOT NULL, status TEXT NOT NULL DEFAULT 'todo',
         issue_url TEXT, cwd TEXT, memo TEXT, updated_at INTEGER NOT NULL);",
    )
    .unwrap();
    drop(old);
    let db = Db::open(&path).unwrap();
    let p = db.create_todo(new_todo("p")).unwrap();
    let c = db.create_todo(NewTodo { title: "c".into(), parent_id: Some(p.id), ..Default::default() }).unwrap();
    assert_eq!(c.parent_id, Some(p.id));
    assert_eq!(db.get_todo(c.id).unwrap().unwrap().parent_id, Some(p.id));
}

#[test]
fn sessions_keep_the_time_they_started() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("db.sqlite");
    let old = rusqlite::Connection::open(&path).unwrap();
    old.execute_batch(
        "CREATE TABLE sessions (session_id TEXT PRIMARY KEY, todo_id INTEGER,
         cwd TEXT NOT NULL, state TEXT NOT NULL, state_at INTEGER NOT NULL);
         INSERT INTO sessions VALUES ('s1', NULL, '/w', 'idle', 5);",
    )
    .unwrap();
    drop(old);
    let db = Db::open(&path).unwrap();
    // Sessions from before start times were kept fall back to their last state change.
    assert_eq!(db.get_session("s1").unwrap().unwrap().started_at, 5);
    db.record_session("s1", "/w", SessionState::Running).unwrap();
    let s1 = db.get_session("s1").unwrap().unwrap();
    assert_eq!(s1.started_at, 5);
    assert!(s1.state_at > 5);
    db.record_session("s2", "/w", SessionState::Idle).unwrap();
    let s2 = db.get_session("s2").unwrap().unwrap();
    assert_eq!(s2.started_at, s2.state_at);
}

#[test]
fn review_status_works_on_databases_made_before_it() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("db.sqlite");
    let old = rusqlite::Connection::open(&path).unwrap();
    old.execute_batch(
        "CREATE TABLE todos (id INTEGER PRIMARY KEY, title TEXT NOT NULL,
         status TEXT NOT NULL DEFAULT 'todo' CHECK (status IN ('todo', 'doing', 'done')),
         issue_url TEXT, cwd TEXT, memo TEXT, updated_at INTEGER NOT NULL);
         INSERT INTO todos (title, status, updated_at) VALUES ('keep me', 'doing', 5);
         CREATE TABLE sessions (session_id TEXT PRIMARY KEY, todo_id INTEGER REFERENCES todos(id) ON DELETE SET NULL,
         cwd TEXT NOT NULL, state TEXT NOT NULL, state_at INTEGER NOT NULL);
         INSERT INTO sessions VALUES ('s1', 1, '/w', 'idle', 0);",
    )
    .unwrap();
    drop(old);
    let db = Db::open(&path).unwrap();
    let t = db.update_todo(1, TodoPatch { status: Some(Status::Review), ..Default::default() }).unwrap();
    assert_eq!((t.title.as_str(), t.status), ("keep me", Status::Review));
    assert_eq!(db.get_session("s1").unwrap().unwrap().todo_id, Some(1));
    assert_eq!(db.list_todos(Some(Status::Review)).unwrap().len(), 1);
}

#[test]
fn set_parent_moves_a_todo_under_another_and_back() {
    let (_d, db) = open();
    let p = db.create_todo(new_todo("p")).unwrap();
    let c = db.create_todo(new_todo("c")).unwrap();
    assert_eq!(db.set_parent(c.id, Some(p.id)).unwrap().parent_id, Some(p.id));
    assert_eq!(db.children(p.id).unwrap().len(), 1);
    assert_eq!(db.set_parent(c.id, None).unwrap().parent_id, None);
    assert!(db.children(p.id).unwrap().is_empty());
}

#[test]
fn set_parent_keeps_one_level() {
    let (_d, db) = open();
    let p = db.create_todo(new_todo("p")).unwrap();
    let c = db.create_todo(NewTodo { title: "c".into(), parent_id: Some(p.id), ..Default::default() }).unwrap();
    let x = db.create_todo(new_todo("x")).unwrap();
    // Under a subtask would make a second level.
    assert!(matches!(db.set_parent(x.id, Some(c.id)), Err(Error::InvalidParent(_))));
    // A todo with subtasks cannot become one.
    assert!(matches!(db.set_parent(p.id, Some(x.id)), Err(Error::InvalidParent(_))));
    assert!(matches!(db.set_parent(x.id, Some(x.id)), Err(Error::InvalidParent(_))));
    assert!(matches!(db.set_parent(x.id, Some(999)), Err(Error::TodoNotFound(999))));
}

#[test]
fn notifications_are_listed_newest_first_until_read() {
    let (_d, db) = open();
    let t = db.create_todo(new_todo("t")).unwrap();
    db.record_session("s1", "/w", SessionState::Idle).unwrap();
    db.set_session_title("s1", "fix it").unwrap();
    db.link_session("s1", t.id).unwrap();
    let s1 = db.get_session("s1").unwrap().unwrap();
    let a = db.add_notification(&s1, NoticeKind::Finished).unwrap();
    let b = db.add_notification(&s1, NoticeKind::NeedsInput).unwrap();
    let list = db.notifications().unwrap();
    assert_eq!(list.iter().map(|n| n.id).collect::<Vec<_>>(), [b, a]);
    assert_eq!((list[1].kind, list[1].title.as_str(), list[1].todo_id, list[1].read), (NoticeKind::Finished, "fix it", Some(t.id), false));
    db.mark_notification_read(a).unwrap();
    assert!(db.notifications().unwrap().iter().find(|n| n.id == a).unwrap().read);
}

#[test]
fn notifications_work_on_databases_made_before_them() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("db.sqlite");
    let old = rusqlite::Connection::open(&path).unwrap();
    old.execute_batch(
        "CREATE TABLE todos (id INTEGER PRIMARY KEY, title TEXT NOT NULL,
         status TEXT NOT NULL DEFAULT 'todo' CHECK (status IN ('todo', 'doing', 'review', 'done')),
         issue_url TEXT, cwd TEXT, memo TEXT, updated_at INTEGER NOT NULL);
         CREATE TABLE sessions (session_id TEXT PRIMARY KEY, todo_id INTEGER REFERENCES todos(id) ON DELETE SET NULL,
         cwd TEXT NOT NULL, state TEXT NOT NULL, state_at INTEGER NOT NULL);
         INSERT INTO sessions VALUES ('s1', NULL, '/w', 'idle', 0);",
    )
    .unwrap();
    drop(old);
    let db = Db::open(&path).unwrap();
    let s1 = db.get_session("s1").unwrap().unwrap();
    db.add_notification(&s1, NoticeKind::Finished).unwrap();
    assert_eq!(db.notifications().unwrap()[0].title, "s1");
}

#[test]
fn todos_can_be_pending() {
    let (_d, db) = open();
    let t = db.create_todo(new_todo("wait for review")).unwrap();
    let t = db.update_todo(t.id, TodoPatch { status: Some(Status::Pending), ..Default::default() }).unwrap();
    assert_eq!(t.status, Status::Pending);
    assert_eq!(db.list_todos(Some(Status::Pending)).unwrap().len(), 1);
}

#[test]
fn pending_works_on_databases_made_before_it() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("db.sqlite");
    let old = rusqlite::Connection::open(&path).unwrap();
    old.execute_batch(
        "CREATE TABLE todos (id INTEGER PRIMARY KEY, title TEXT NOT NULL,
         status TEXT NOT NULL DEFAULT 'todo' CHECK (status IN ('todo', 'doing', 'review', 'done')),
         issue_url TEXT, cwd TEXT, memo TEXT, updated_at INTEGER NOT NULL);
         INSERT INTO todos (title, status, updated_at) VALUES ('keep me', 'review', 5);",
    )
    .unwrap();
    drop(old);
    let db = Db::open(&path).unwrap();
    let t = db.update_todo(1, TodoPatch { status: Some(Status::Pending), ..Default::default() }).unwrap();
    assert_eq!((t.title.as_str(), t.status), ("keep me", Status::Pending));
}

#[test]
fn backlog_works_on_databases_made_before_it() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("db.sqlite");
    let old = rusqlite::Connection::open(&path).unwrap();
    old.execute_batch(
        "CREATE TABLE todos (id INTEGER PRIMARY KEY, title TEXT NOT NULL,
         status TEXT NOT NULL DEFAULT 'todo' CHECK (status IN ('todo', 'doing', 'review', 'pending', 'done')),
         issue_url TEXT, cwd TEXT, memo TEXT, updated_at INTEGER NOT NULL, repos TEXT, prompt TEXT, issue_state TEXT,
         pr_url TEXT, pr_state TEXT, queue_runner TEXT, queue_pos INTEGER, queue_error TEXT, kind TEXT,
         parent_id INTEGER REFERENCES todos(id) ON DELETE SET NULL);
         INSERT INTO todos (title, status, updated_at, parent_id) VALUES ('plan', 'pending', 5, NULL);
         INSERT INTO todos (title, status, updated_at, parent_id) VALUES ('later', 'todo', 6, 1);",
    )
    .unwrap();
    drop(old);
    let db = Db::open(&path).unwrap();
    let t = db.update_todo(2, TodoPatch { status: Some(Status::Backlog), ..Default::default() }).unwrap();
    assert_eq!((t.title.as_str(), t.status, t.parent_id), ("later", Status::Backlog, Some(1)));
    assert_eq!(db.get_todo(1).unwrap().unwrap().status, Status::Pending);
    assert_eq!(db.list_todos(Some(Status::Backlog)).unwrap().len(), 1);
}

#[test]
fn sessions_and_links_come_grouped_by_todo() {
    let (_d, db) = open();
    let a = db.create_todo(new_todo("a")).unwrap();
    let b = db.create_todo(new_todo("b")).unwrap();
    for (id, todo) in [("s1", a.id), ("s2", a.id), ("s3", b.id)] {
        db.record_session(id, "/w", SessionState::Idle).unwrap();
        db.link_session(id, todo).unwrap();
    }
    db.record_session("loose", "/w", SessionState::Idle).unwrap();
    let sessions = db.sessions_by_todo().unwrap();
    for t in [&a, &b] {
        assert_eq!(sessions.get(&t.id).cloned().unwrap_or_default(), db.sessions_for_todo(t.id).unwrap());
    }
    assert_eq!(sessions.values().map(Vec::len).sum::<usize>(), 3);
}

#[test]
fn review_requests_are_noticed_once_per_pr() {
    let (_d, db) = open();
    assert!(!db.has_review_notices().unwrap());
    let url = "https://github.com/o/r/pull/1";
    let id = db.add_review_notice(url, "feat: x", false).unwrap();
    assert!(id.is_some());
    assert_eq!(db.add_review_notice(url, "feat: x", false).unwrap(), None);
    assert!(db.has_review_notices().unwrap());
    let n = &db.notifications().unwrap()[0];
    assert_eq!((n.kind, n.url.as_deref(), n.title.as_str(), n.read), (NoticeKind::ReviewRequested, Some(url), "feat: x", false));
    // Ones already waiting when the feature first runs are kept as read.
    db.add_review_notice("https://github.com/o/r/pull/2", "old", true).unwrap();
    assert!(db.notifications().unwrap()[0].read);
}

#[test]
fn a_review_asked_again_after_the_request_ended_is_noticed_again() {
    let (_d, db) = open();
    let url = "https://github.com/o/r/pull/1";
    assert!(db.add_review_notice(url, "feat: x", false).unwrap().is_some());
    db.end_review_notices(&[url.to_string()]).unwrap();
    assert_eq!(db.add_review_notice(url, "feat: x", false).unwrap(), None, "still asked");
    db.end_review_notices(&[]).unwrap();
    assert!(db.add_review_notice(url, "feat: x", false).unwrap().is_some(), "asked again");
    assert_eq!(db.notifications().unwrap().len(), 2);
}

#[test]
fn review_notices_work_on_databases_made_before_them() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("db.sqlite");
    let old = rusqlite::Connection::open(&path).unwrap();
    old.execute_batch(
        "CREATE TABLE notifications (id INTEGER PRIMARY KEY, session_id TEXT NOT NULL,
         todo_id INTEGER, kind TEXT NOT NULL, title TEXT NOT NULL, created_at INTEGER NOT NULL, read_at INTEGER);
         INSERT INTO notifications VALUES (1, 's1', NULL, 'finished', 'done', 0, NULL);",
    )
    .unwrap();
    drop(old);
    let db = Db::open(&path).unwrap();
    assert_eq!(db.notifications().unwrap()[0].url, None);
    db.add_review_notice("https://github.com/o/r/pull/1", "x", false).unwrap();
    db.end_review_notices(&[]).unwrap();
    assert_eq!(db.notifications().unwrap().len(), 2);
}

#[test]
fn cloud_sessions_of_done_todos_are_the_ones_to_archive() {
    let (_d, db) = open();
    let done = db.create_todo(new_todo("shipped")).unwrap();
    let open_todo = db.create_todo(new_todo("still going")).unwrap();
    for (id, state, todo) in [
        ("cse_idle", SessionState::Idle, done.id),
        ("cse_wait", SessionState::NeedsInput, done.id),
        ("cse_run", SessionState::Running, done.id),
        ("cse_gone", SessionState::Ended, done.id),
        ("cse_open", SessionState::Idle, open_todo.id),
        ("local", SessionState::Idle, done.id),
    ] {
        db.record_session(id, "/w", state).unwrap();
        db.link_session(id, todo).unwrap();
    }
    // After linking, which moves a todo to Doing.
    db.update_todo(done.id, TodoPatch { status: Some(Status::Done), ..Default::default() }).unwrap();
    let mut ids: Vec<String> = db.cloud_sessions_to_archive().unwrap().into_iter().map(|s| s.session_id).collect();
    ids.sort();
    // A running session is left to finish its turn; ended ones are archived already.
    assert_eq!(ids, ["cse_idle", "cse_wait"]);
}

#[test]
fn a_session_done_with_its_turn_is_unread_until_seen() {
    let (_d, db) = open();
    let unread = |db: &Db| db.get_session("s1").unwrap().unwrap().unread;
    db.record_session("s1", "/r", SessionState::Running).unwrap();
    assert!(!unread(&db), "still working");
    db.record_session("s1", "/r", SessionState::Idle).unwrap();
    assert!(unread(&db), "its turn ended");
    let at = db.get_session("s1").unwrap().unwrap().state_at;
    db.mark_session_seen("s1", at).unwrap();
    assert!(!unread(&db), "looked at since");
    assert!(!db.unlinked_sessions().unwrap()[0].unread, "the lists say so too");
    // Seen before it ended (an earlier turn), it is unread again.
    db.mark_session_seen("s1", at - 10).unwrap();
    assert!(unread(&db));
    db.record_session("s1", "/r", SessionState::NeedsInput).unwrap();
    assert!(!unread(&db), "waiting for input is its own state, not unread");
}

#[test]
fn sessions_known_before_unread_existed_are_seen() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("db.sqlite");
    {
        let db = Db::open(&path).unwrap();
        db.record_session("old", "/r", SessionState::Idle).unwrap();
    }
    let old = rusqlite::Connection::open(&path).unwrap();
    old.execute_batch("DROP TABLE session_seen;").unwrap();
    drop(old);
    let db = Db::open(&path).unwrap();
    assert!(!db.get_session("old").unwrap().unwrap().unread, "not a flood of unread on the first start");
    db.record_session("new", "/r", SessionState::Idle).unwrap();
    assert!(db.get_session("new").unwrap().unwrap().unread);
}

#[test]
fn a_session_says_which_agent_runs_it() {
    let (_d, db) = open();
    db.record_session("c1", "/r", SessionState::Running).unwrap();
    assert_eq!(db.get_session("c1").unwrap().unwrap().agent, cts_core::Agent::Claude, "Claude unless told");
    db.set_session_agent("c1", cts_core::Agent::Codex).unwrap();
    assert_eq!(db.get_session("c1").unwrap().unwrap().agent, cts_core::Agent::Codex);
}

#[test]
fn a_codex_prompt_names_and_links_its_session() {
    let (_d, db) = open();
    let t = db.create_todo(new_todo("fix")).unwrap();
    db.record_session("x1", "/r", SessionState::Running).unwrap();
    let linked = db.name_from_prompt("x1", &format!("[todo:{}] fix the login", t.id)).unwrap();
    assert_eq!(linked, Some(t.id));
    let s = db.get_session("x1").unwrap().unwrap();
    assert_eq!((s.todo_id, s.title.as_deref()), (Some(t.id), Some("fix the login")));
}

#[test]
fn agents_work_on_databases_made_before_them() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("db.sqlite");
    let old = rusqlite::Connection::open(&path).unwrap();
    old.execute_batch(
        "CREATE TABLE sessions (session_id TEXT PRIMARY KEY, todo_id INTEGER, cwd TEXT NOT NULL,
         state TEXT NOT NULL CHECK (state IN ('running', 'needs_input', 'idle', 'ended')), state_at INTEGER NOT NULL);
         INSERT INTO sessions VALUES ('s1', NULL, '/r', 'idle', 0);",
    )
    .unwrap();
    drop(old);
    let db = Db::open(&path).unwrap();
    assert_eq!(db.get_session("s1").unwrap().unwrap().agent, cts_core::Agent::Claude);
}

#[test]
fn a_review_session_keeps_its_pr_and_a_session_can_be_hidden() {
    let (_d, db) = open();
    db.record_session("r1", "/r", SessionState::Running).unwrap();
    db.record_review_session("r1", "https://github.com/o/r/pull/1", false).unwrap();
    let s = db.get_session("r1").unwrap().unwrap();
    assert_eq!(s.review_url.as_deref(), Some("https://github.com/o/r/pull/1"));
    assert!(!s.hidden);
    db.hide_session("r1").unwrap();
    assert!(db.get_session("r1").unwrap().unwrap().hidden);
    assert!(db.unlinked_sessions().unwrap()[0].hidden, "the lists say so too");
}

#[test]
fn a_waiting_session_keeps_what_it_asks() {
    let (_d, db) = open();
    db.record_session("q1", "/w", SessionState::NeedsInput).unwrap();
    assert_eq!(db.get_session("q1").unwrap().unwrap().question, None);
    db.set_session_question("q1", Some("どちらにしますか？")).unwrap();
    assert_eq!(db.get_session("q1").unwrap().unwrap().question.as_deref(), Some("どちらにしますか？"));
    db.set_session_question("q1", None).unwrap();
    assert_eq!(db.get_session("q1").unwrap().unwrap().question, None);
}

#[test]
fn a_review_session_knows_whether_it_submits_on_its_own() {
    let (_d, db) = open();
    db.record_session("auto", "/r", SessionState::Running).unwrap();
    db.record_review_session("auto", "https://github.com/o/r/pull/1", true).unwrap();
    db.record_session("ask", "/r", SessionState::Running).unwrap();
    db.record_review_session("ask", "https://github.com/o/r/pull/2", false).unwrap();
    assert!(db.get_session("auto").unwrap().unwrap().review_auto);
    assert!(!db.get_session("ask").unwrap().unwrap().review_auto);
}

#[test]
fn questions_and_review_modes_work_on_databases_made_before_them() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("db.sqlite");
    let old = rusqlite::Connection::open(&path).unwrap();
    old.execute_batch(
        "CREATE TABLE sessions (session_id TEXT PRIMARY KEY, todo_id INTEGER, cwd TEXT NOT NULL,
         state TEXT NOT NULL CHECK (state IN ('running', 'needs_input', 'idle', 'ended')), state_at INTEGER NOT NULL);
         CREATE TABLE review_sessions (session_id TEXT PRIMARY KEY, pr_url TEXT NOT NULL);
         INSERT INTO sessions VALUES ('s1', NULL, '/r', 'needs_input', 0);
         INSERT INTO review_sessions VALUES ('s1', 'https://github.com/o/r/pull/1');",
    )
    .unwrap();
    drop(old);
    let db = Db::open(&path).unwrap();
    let s = db.get_session("s1").unwrap().unwrap();
    assert_eq!((s.question, s.review_auto, s.review_url.as_deref()), (None, false, Some("https://github.com/o/r/pull/1")));
    db.set_session_question("s1", Some("q")).unwrap();
}

#[test]
fn a_todo_keeps_its_prs_ci() {
    let (_d, db) = open();
    let t = db.create_todo(new_todo("ship")).unwrap();
    assert_eq!((t.ci_state.clone(), t.ci_failed.clone()), (None, Vec::<String>::new()));
    let ci = cts_core::github::Ci { state: "failure".into(), failed: vec!["test-api".into(), "lint, fmt".into()] };
    assert_eq!(db.set_ci(t.id, Some(&ci)).unwrap(), None, "nothing before");
    let got = db.get_todo(t.id).unwrap().unwrap();
    assert_eq!((got.ci_state.as_deref(), got.ci_failed.clone()), (Some("failure"), vec!["test-api".to_string(), "lint, fmt".to_string()]));
    assert_eq!(db.set_ci(t.id, None).unwrap().as_deref(), Some("failure"), "the state before comes back");
    let got = db.get_todo(t.id).unwrap().unwrap();
    assert_eq!((got.ci_state, got.ci_failed), (None, Vec::<String>::new()));
}

#[test]
fn ci_works_on_databases_made_before_it() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("db.sqlite");
    let old = rusqlite::Connection::open(&path).unwrap();
    old.execute_batch(
        "CREATE TABLE todos (id INTEGER PRIMARY KEY, title TEXT NOT NULL,
         status TEXT NOT NULL DEFAULT 'todo' CHECK (status IN ('backlog', 'todo', 'doing', 'review', 'pending', 'done')),
         issue_url TEXT, cwd TEXT, memo TEXT, updated_at INTEGER NOT NULL, repos TEXT, prompt TEXT, issue_state TEXT,
         pr_url TEXT, pr_state TEXT, queue_runner TEXT, queue_pos INTEGER, queue_error TEXT, kind TEXT,
         parent_id INTEGER REFERENCES todos(id) ON DELETE SET NULL);
         INSERT INTO todos (title, status, updated_at) VALUES ('old', 'doing', 5);",
    )
    .unwrap();
    drop(old);
    let db = Db::open(&path).unwrap();
    let ci = cts_core::github::Ci { state: "success".into(), failed: vec![] };
    db.set_ci(1, Some(&ci)).unwrap();
    assert_eq!(db.get_todo(1).unwrap().unwrap().ci_state.as_deref(), Some("success"));
}

#[test]
fn a_parent_keeps_its_plan_and_its_subtasks_start_knowing_it() {
    let (_d, db) = open();
    let p = db.create_todo(new_todo("ダッシュボード刷新")).unwrap();
    let c = db.create_todo(NewTodo { title: "グラフ".into(), parent_id: Some(p.id), ..Default::default() }).unwrap();
    assert_eq!(db.session_prompt(&c, false).unwrap(), c.prompt_body(false), "no plan yet");
    db.set_plan(p.id, "既存の chart ライブラリに合わせる").unwrap();
    assert_eq!(db.get_todo(p.id).unwrap().unwrap().plan.as_deref(), Some("既存の chart ライブラリに合わせる"));
    let body = db.session_prompt(&c, false).unwrap();
    assert!(body.starts_with(&c.prompt_body(false)), "{body}");
    assert!(body.contains(&format!("親 todo #{}", p.id)) && body.contains("既存の chart ライブラリに合わせる"), "{body}");
    db.set_plan(p.id, " ").unwrap();
    assert_eq!(db.get_todo(p.id).unwrap().unwrap().plan, None, "blank clears it");
}

#[test]
fn a_parent_keeps_what_happened_newest_first() {
    let (_d, db) = open();
    let p = db.create_todo(new_todo("p")).unwrap();
    db.add_event(p.id, "#2 を Cloud で始めました").unwrap();
    db.add_event(p.id, "#2 の質問に答えました").unwrap();
    let texts: Vec<String> = db.events(p.id).unwrap().into_iter().map(|e| e.text).collect();
    assert_eq!(texts, vec!["#2 の質問に答えました".to_string(), "#2 を Cloud で始めました".to_string()]);
}

#[test]
fn a_subtask_counts_its_fixes_and_can_be_handed_to_the_user() {
    let (_d, db) = open();
    let t = db.create_todo(new_todo("t")).unwrap();
    assert_eq!(t.fix_count, 0);
    assert_eq!(db.count_fix(t.id).unwrap(), 1);
    assert_eq!(db.count_fix(t.id).unwrap(), 2);
    db.escalate(t.id, Some("CI が2回直しても通りません")).unwrap();
    let got = db.get_todo(t.id).unwrap().unwrap();
    assert_eq!((got.fix_count, got.escalation.as_deref()), (2, Some("CI が2回直しても通りません")));
    db.escalate(t.id, None).unwrap();
    assert_eq!(db.get_todo(t.id).unwrap().unwrap().escalation, None);
}

#[test]
fn plans_fixes_and_events_work_on_databases_made_before_them() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("db.sqlite");
    let old = rusqlite::Connection::open(&path).unwrap();
    old.execute_batch(
        "CREATE TABLE todos (id INTEGER PRIMARY KEY, title TEXT NOT NULL,
         status TEXT NOT NULL DEFAULT 'todo' CHECK (status IN ('backlog', 'todo', 'doing', 'review', 'pending', 'done')),
         issue_url TEXT, cwd TEXT, memo TEXT, updated_at INTEGER NOT NULL);
         INSERT INTO todos (title, status, updated_at) VALUES ('old', 'doing', 5);",
    )
    .unwrap();
    drop(old);
    let db = Db::open(&path).unwrap();
    db.set_plan(1, "plan").unwrap();
    assert_eq!(db.count_fix(1).unwrap(), 1);
    db.add_event(1, "x").unwrap();
    assert_eq!(db.get_todo(1).unwrap().unwrap().plan.as_deref(), Some("plan"));
}

#[test]
fn reviews_that_ended_before_failures_were_shown_are_put_away_once() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("db.sqlite");
    let old = rusqlite::Connection::open(&path).unwrap();
    old.execute_batch(
        "CREATE TABLE sessions (session_id TEXT PRIMARY KEY, todo_id INTEGER, cwd TEXT NOT NULL,
         state TEXT NOT NULL CHECK (state IN ('running', 'needs_input', 'idle', 'ended')), state_at INTEGER NOT NULL);
         CREATE TABLE review_sessions (session_id TEXT PRIMARY KEY, pr_url TEXT NOT NULL);
         INSERT INTO sessions VALUES ('old-ended', NULL, '/r', 'ended', 0);
         INSERT INTO sessions VALUES ('old-asking', NULL, '/r', 'needs_input', 0);
         INSERT INTO review_sessions VALUES ('old-ended', 'https://github.com/o/r/pull/1');
         INSERT INTO review_sessions VALUES ('old-asking', 'https://github.com/o/r/pull/2');",
    )
    .unwrap();
    drop(old);
    let db = Db::open(&path).unwrap();
    assert!(db.get_session("old-ended").unwrap().unwrap().hidden, "an old review that ended is not shown as failed");
    assert!(!db.get_session("old-asking").unwrap().unwrap().hidden);
    // Once only: a review ending later is left for あなた待ち.
    db.record_session("new", "/r", SessionState::Ended).unwrap();
    db.record_review_session("new", "https://github.com/o/r/pull/3", true).unwrap();
    drop(db);
    let db = Db::open(&path).unwrap();
    assert!(!db.get_session("new").unwrap().unwrap().hidden);
}

#[test]
fn artifacts_are_kept_once_newest_first_with_their_todo() {
    let (_d, db) = open();
    let t = db.create_todo(new_todo("比較")).unwrap();
    assert!(db.add_artifact(cts_core::NewArtifact { url: "https://claude.ai/artifact/a".into(), title: Some("比較表".into()), kind: cts_core::ArtifactKind::Artifact, session_id: Some("s1".into()), todo_id: Some(t.id) }).unwrap());
    assert!(!db.add_artifact(cts_core::NewArtifact { url: "https://claude.ai/artifact/a".into(), title: None, kind: cts_core::ArtifactKind::Artifact, session_id: Some("s1".into()), todo_id: Some(t.id) }).unwrap(), "once");
    db.add_artifact(cts_core::NewArtifact { url: "/Users/me/report.pdf".into(), title: Some("報告".into()), kind: cts_core::ArtifactKind::File, session_id: None, todo_id: None }).unwrap();
    let all = db.artifacts().unwrap();
    assert_eq!(all.iter().map(|a| a.url.as_str()).collect::<Vec<_>>(), ["/Users/me/report.pdf", "https://claude.ai/artifact/a"]);
    assert_eq!((all[1].title.as_deref(), all[1].todo_id, all[1].kind), (Some("比較表"), Some(t.id), cts_core::ArtifactKind::Artifact));
    db.delete_todo(t.id).unwrap();
    assert_eq!(db.artifacts().unwrap()[1].todo_id, None, "it outlives its todo");
}

#[test]
fn linking_a_session_links_what_it_made_to_the_todo_too() {
    let (_d, db) = open();
    let t = db.create_todo(new_todo("調査")).unwrap();
    let other = db.create_todo(new_todo("別")).unwrap();
    db.record_session("s1", "/w", SessionState::Idle).unwrap();
    let made = |url: &str, todo_id| cts_core::NewArtifact { url: url.into(), title: None, kind: cts_core::ArtifactKind::Artifact, session_id: Some("s1".into()), todo_id };
    db.add_artifact(made("https://claude.ai/artifact/a", None)).unwrap();
    db.add_artifact(made("https://claude.ai/artifact/b", Some(other.id))).unwrap();
    db.link_session("s1", t.id).unwrap();
    let todo_of = |url: &str| db.artifacts().unwrap().into_iter().find(|a| a.url == url).unwrap().todo_id;
    assert_eq!(todo_of("https://claude.ai/artifact/a"), Some(t.id));
    assert_eq!(todo_of("https://claude.ai/artifact/b"), Some(other.id), "one linked already stays");
}

#[test]
fn an_artifact_is_linked_to_a_todo_by_hand_and_taken_off_it() {
    let (_d, db) = open();
    let t = db.create_todo(new_todo("調査")).unwrap();
    db.add_artifact(cts_core::NewArtifact { url: "https://claude.ai/artifact/a".into(), title: None, kind: cts_core::ArtifactKind::Artifact, session_id: None, todo_id: None }).unwrap();
    let id = db.artifacts().unwrap()[0].id;
    db.link_artifact(id, Some(t.id)).unwrap();
    assert_eq!(db.artifacts().unwrap()[0].todo_id, Some(t.id));
    db.link_artifact(id, None).unwrap();
    assert_eq!(db.artifacts().unwrap()[0].todo_id, None);
}

#[test]
fn a_forgotten_artifact_stays_out_even_when_found_again() {
    let (_d, db) = open();
    let found = || cts_core::NewArtifact { url: "/tmp/20261012-test.html".into(), title: None, kind: cts_core::ArtifactKind::File, session_id: Some("s1".into()), todo_id: None };
    db.add_artifact(found()).unwrap();
    let id = db.artifacts().unwrap()[0].id;
    db.forget_artifact(id).unwrap();
    assert!(db.artifacts().unwrap().is_empty());
    assert!(!db.add_artifact(found()).unwrap(), "a later look at the session finds it again");
    assert!(db.artifacts().unwrap().is_empty());
}

#[test]
fn artifacts_are_forgotten_on_databases_made_before_it() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("db.sqlite");
    let old = rusqlite::Connection::open(&path).unwrap();
    old.execute_batch(
        "CREATE TABLE artifacts (id INTEGER PRIMARY KEY, url TEXT NOT NULL UNIQUE, title TEXT, kind TEXT NOT NULL,
         session_id TEXT, todo_id INTEGER, theme_id INTEGER, created_at INTEGER NOT NULL);
         INSERT INTO artifacts (url, kind, created_at) VALUES ('https://claude.ai/artifact/a', 'artifact', 0);",
    )
    .unwrap();
    drop(old);
    let db = Db::open(&path).unwrap();
    let a = &db.artifacts().unwrap()[0];
    assert_eq!(a.url, "https://claude.ai/artifact/a");
    db.forget_artifact(a.id).unwrap();
    assert!(db.artifacts().unwrap().is_empty());
}

#[test]
fn a_handover_is_taken_back_when_its_session_runs_again() {
    let (_d, db) = open();
    let t = db.create_todo(new_todo("サブタスク")).unwrap();
    db.record_session("s1", "/w", SessionState::Idle).unwrap();
    db.link_session("s1", t.id).unwrap();
    db.record_session("other", "/w", SessionState::Idle).unwrap();
    db.escalate(t.id, Some("どちらにしますか")).unwrap();
    assert!(!db.take_back_escalation("other").unwrap(), "a session of no todo leaves it");
    assert!(db.take_back_escalation("s1").unwrap());
    assert_eq!(db.get_todo(t.id).unwrap().unwrap().escalation, None);
    assert!(!db.take_back_escalation("s1").unwrap(), "nothing handed over any more");
}

fn slack_message(ts: &str, via: Option<&str>) -> cts_core::NewSlackMessage {
    cts_core::NewSlackMessage {
        channel: "C1".into(),
        ts: ts.into(),
        thread_ts: Some("100.0".into()),
        channel_name: "dev-web".into(),
        user_name: "鈴木".into(),
        text: "@森 見てもらえますか".into(),
        permalink: format!("https://acme.slack.com/archives/C1/p{ts}"),
        via: via.map(String::from),
        user_image: Some("https://avatars.slack-edge.com/a_72.png".into()),
    }
}

#[test]
fn slack_mentions_are_kept_once_newest_first_and_read_in_the_app() {
    let (_d, db) = open();
    assert!(!db.has_slack_messages().unwrap());
    let kept = db.add_slack_messages(&[slack_message("1700000000.000100", None), slack_message("1700000500.000200", Some("web-team"))], false).unwrap();
    assert_eq!(kept.len(), 2, "both are new");
    assert!(db.has_slack_messages().unwrap());
    let again = db.add_slack_messages(&[slack_message("1700000500.000200", None), slack_message("1700000900.000300", None)], false).unwrap();
    assert_eq!(again.iter().map(|m| m.ts.as_str()).collect::<Vec<_>>(), ["1700000900.000300"], "only the new one comes back");
    let list = db.slack_messages(10).unwrap();
    assert_eq!(list.iter().map(|m| m.ts.as_str()).collect::<Vec<_>>(), ["1700000900.000300", "1700000500.000200", "1700000000.000100"]);
    assert_eq!(list[1].via.as_deref(), Some("web-team"), "the first one found stays");
    assert!(list.iter().all(|m| !m.read));
    db.mark_slack_read("C1", "1700000500.000200").unwrap();
    assert_eq!(db.slack_messages(10).unwrap().iter().filter(|m| !m.read).count(), 2);
    assert_eq!(list[0].user_image.as_deref(), Some("https://avatars.slack-edge.com/a_72.png"));
}

#[test]
fn a_slack_message_kept_without_a_picture_gets_it_when_found_again() {
    let (_d, db) = open();
    let bare = cts_core::NewSlackMessage { user_image: None, ..slack_message("1700000000.000100", None) };
    db.add_slack_messages(&[bare], false).unwrap();
    let again = db.add_slack_messages(&[slack_message("1700000000.000100", None)], false).unwrap();
    assert!(again.is_empty(), "not new, so not notified again");
    let kept = &db.slack_messages(10).unwrap()[0];
    assert_eq!(kept.user_image.as_deref(), Some("https://avatars.slack-edge.com/a_72.png"));
    assert!(!kept.read, "its read mark untouched");
}

#[test]
fn every_unread_slack_message_comes_with_the_newest_read_ones() {
    let (_d, db) = open();
    db.add_slack_messages(&[slack_message("1700000000.000100", None)], false).unwrap();
    db.add_slack_messages(&[slack_message("1700000500.000200", None), slack_message("1700000900.000300", None)], true).unwrap();
    let ts = |limit| db.slack_messages(limit).unwrap().into_iter().map(|m| m.ts).collect::<Vec<_>>();
    assert_eq!(ts(1), ["1700000900.000300", "1700000000.000100"], "the old unread one too, past the read ones asked");
    assert_eq!(ts(0), ["1700000000.000100"]);
}

#[test]
fn the_first_slack_check_keeps_what_it_finds_as_read() {
    let (_d, db) = open();
    db.add_slack_messages(&[slack_message("1700000000.000100", None)], true).unwrap();
    assert!(db.slack_messages(10).unwrap()[0].read);
}

#[test]
fn letting_slack_go_forgets_its_messages() {
    let (_d, db) = open();
    db.add_slack_messages(&[slack_message("1700000000.000100", None)], false).unwrap();
    db.clear_slack().unwrap();
    assert!(db.slack_messages(10).unwrap().is_empty());
    assert!(!db.has_slack_messages().unwrap());
}

#[test]
fn slack_works_on_databases_made_before_it() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("db.sqlite");
    let old = rusqlite::Connection::open(&path).unwrap();
    old.execute_batch("CREATE TABLE inputs (id INTEGER PRIMARY KEY, title TEXT NOT NULL, memo TEXT, done INTEGER NOT NULL DEFAULT 0, updated_at INTEGER NOT NULL);").unwrap();
    drop(old);
    let db = Db::open(&path).unwrap();
    db.add_slack_messages(&[slack_message("1700000000.000100", None)], false).unwrap();
    assert_eq!(db.slack_messages(10).unwrap().len(), 1);
}

#[test]
fn slack_messages_kept_before_pictures_open_without_them() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("db.sqlite");
    let old = rusqlite::Connection::open(&path).unwrap();
    old.execute_batch(
        "CREATE TABLE slack_messages (channel TEXT NOT NULL, ts TEXT NOT NULL, thread_ts TEXT, channel_name TEXT NOT NULL, user_name TEXT NOT NULL,
            text TEXT NOT NULL, permalink TEXT NOT NULL, via TEXT, read INTEGER NOT NULL DEFAULT 0, PRIMARY KEY (channel, ts));
         INSERT INTO slack_messages (channel, ts, channel_name, user_name, text, permalink) VALUES ('C1', '1.0', 'dev', '鈴木', 'hi', 'https://x');",
    )
    .unwrap();
    drop(old);
    let db = Db::open(&path).unwrap();
    assert_eq!(db.slack_messages(10).unwrap()[0].user_image, None);
}

fn reply(ts: &str) -> cts_core::SlackReply {
    cts_core::SlackReply { ts: ts.into(), user_name: "佐藤".into(), text: "再現手順をまとめました".into(), user_image: None }
}

#[test]
fn a_thread_the_user_is_in_counts_its_new_replies_until_seen() {
    let (_d, db) = open();
    assert!(!db.slack_thread_replied("C1", "100.0", &reply("101.0")).unwrap(), "not followed: nothing");
    db.follow_slack_thread("C1", "100.0", "incident", "https://acme.slack.com/archives/C1/p1000").unwrap();
    db.follow_slack_thread("C1", "100.0", "incident", "https://x").unwrap();
    assert!(db.slack_threads().unwrap().is_empty(), "no new reply yet");
    assert!(db.slack_thread_replied("C1", "100.0", &reply("101.0")).unwrap());
    assert!(db.slack_thread_replied("C1", "100.0", &reply("102.0")).unwrap());
    let threads = db.slack_threads().unwrap();
    assert_eq!(threads.len(), 1);
    assert_eq!((threads[0].new_replies, threads[0].latest_ts.as_deref(), threads[0].channel_name.as_str()), (2, Some("102.0"), "incident"));
    assert_eq!(threads[0].permalink, "https://acme.slack.com/archives/C1/p1000", "the first link kept");
    db.mark_slack_thread_seen("C1", "100.0").unwrap();
    let seen = db.slack_threads().unwrap();
    assert_eq!((seen.len(), seen[0].new_replies, seen[0].latest_ts.as_deref()), (1, 0, Some("102.0")), "seen, it stays to be read again");
}

#[test]
fn a_muted_thread_counts_nothing_until_unmuted() {
    let (_d, db) = open();
    db.follow_slack_thread("C1", "100.0", "incident", "https://x").unwrap();
    db.slack_thread_replied("C1", "100.0", &reply("101.0")).unwrap();
    db.mute_slack_thread("C1", "100.0", true).unwrap();
    assert!(db.slack_threads().unwrap().is_empty(), "muting also clears what was new");
    assert!(!db.slack_thread_replied("C1", "100.0", &reply("102.0")).unwrap());
    assert!(db.slack_threads().unwrap().is_empty());
    assert!(db.is_slack_thread_muted("C1", "100.0").unwrap());
    db.mute_slack_thread("C1", "100.0", false).unwrap();
    assert!(db.slack_thread_replied("C1", "100.0", &reply("103.0")).unwrap());
    assert_eq!(db.slack_threads().unwrap()[0].new_replies, 1);
}

#[test]
fn letting_slack_go_forgets_its_threads() {
    let (_d, db) = open();
    db.follow_slack_thread("C1", "100.0", "incident", "https://x").unwrap();
    db.slack_thread_replied("C1", "100.0", &reply("101.0")).unwrap();
    db.clear_slack().unwrap();
    assert!(db.slack_threads().unwrap().is_empty());
    assert!(!db.slack_thread_replied("C1", "100.0", &reply("102.0")).unwrap());
}

#[test]
fn a_slack_message_let_go_leaves_nothing_but_stays_away() {
    let (_d, db) = open();
    db.add_slack_messages(&[slack_message("1700000000.000100", None)], false).unwrap();
    db.forget_slack_message("C1", "1700000000.000100").unwrap();
    assert!(db.slack_messages(10).unwrap().is_empty());
    let again = db.add_slack_messages(&[slack_message("1700000000.000100", None)], false).unwrap();
    assert!(again.is_empty(), "found again, it does not come back");
    assert!(db.slack_messages(10).unwrap().is_empty());
    let text: String = rusqlite::Connection::open(db_path(&_d)).unwrap().query_row("SELECT text || user_name || permalink FROM slack_messages", [], |r| r.get(0)).unwrap();
    assert_eq!(text, "", "its words are gone from the file");
}

#[test]
fn every_read_slack_message_can_be_let_go_at_once() {
    let (_d, db) = open();
    db.add_slack_messages(&[slack_message("1700000000.000100", None)], true).unwrap();
    db.add_slack_messages(&[slack_message("1700000500.000200", None)], false).unwrap();
    db.forget_read_slack_messages().unwrap();
    assert_eq!(db.slack_messages(10).unwrap().iter().map(|m| m.ts.as_str()).collect::<Vec<_>>(), ["1700000500.000200"], "the unread one stays");
}

#[test]
fn old_read_slack_messages_and_quiet_threads_are_pruned() {
    let (_d, db) = open();
    db.add_slack_messages(&[slack_message("1000.0", None), slack_message("3000.0", None)], true).unwrap();
    db.add_slack_messages(&[slack_message("1500.0", None)], false).unwrap();
    db.follow_slack_thread("C1", "1000.0", "dev", "https://x").unwrap();
    db.follow_slack_thread("C1", "1200.0", "dev", "https://x").unwrap();
    db.slack_thread_replied("C1", "1200.0", &reply("1300.0")).unwrap();
    db.prune_slack(2000.0).unwrap();
    assert_eq!(db.slack_messages(10).unwrap().iter().map(|m| m.ts.as_str()).collect::<Vec<_>>(), ["3000.0", "1500.0"], "the old unread one stays");
    assert!(!db.slack_thread_replied("C1", "1000.0", &reply("1100.0")).unwrap(), "the quiet old thread is no longer followed");
    assert_eq!(db.slack_threads().unwrap().len(), 1, "one with new replies stays");
}

#[test]
fn a_followed_slack_thread_can_be_let_go() {
    let (_d, db) = open();
    db.follow_slack_thread("C1", "100.0", "dev", "https://x").unwrap();
    db.slack_thread_replied("C1", "100.0", &reply("101.0")).unwrap();
    db.forget_slack_thread("C1", "100.0").unwrap();
    assert!(db.slack_threads().unwrap().is_empty());
    assert!(!db.slack_thread_replied("C1", "100.0", &reply("102.0")).unwrap());
}

#[test]
fn a_channel_muted_in_the_app_leaves_the_slack_page_until_unmuted() {
    let (_d, db) = open();
    let elsewhere = cts_core::NewSlackMessage { channel: "C2".into(), channel_name: "random".into(), ..slack_message("1700000500.000200", None) };
    db.add_slack_messages(&[slack_message("1700000000.000100", None), elsewhere], false).unwrap();
    for channel in ["C1", "C2"] {
        db.follow_slack_thread(channel, "100.0", "", "").unwrap();
        db.slack_thread_replied(channel, "100.0", &reply("101.0")).unwrap();
    }
    let channels = |db: &Db| (db.slack_messages(10).unwrap().into_iter().map(|m| m.channel).collect::<Vec<_>>(), db.slack_threads().unwrap().into_iter().map(|t| t.channel).collect::<Vec<_>>());
    db.mute_slack_channel("C1", "dev-web", true).unwrap();
    assert_eq!(channels(&db), (vec!["C2".to_string()], vec!["C2".to_string()]));
    assert_eq!(db.slack_muted_channels().unwrap(), vec![cts_core::MutedChannel { channel: "C1".into(), name: "dev-web".into() }]);
    db.mute_slack_channel("C1", "dev-web", false).unwrap();
    assert_eq!(channels(&db).0.len(), 2, "its mentions come back");
    assert_eq!(channels(&db).1.len(), 2);
    assert!(db.slack_muted_channels().unwrap().is_empty());
}

fn bookmark(channel: &str, ts: &str) -> cts_core::SlackBookmark {
    cts_core::SlackBookmark {
        channel: channel.into(),
        ts: ts.into(),
        thread_ts: Some("100.0".into()),
        channel_name: "dev-web".into(),
        user_name: "鈴木".into(),
        user_image: None,
        text: "手順はこちら".into(),
        permalink: format!("https://acme.slack.com/archives/{channel}/p{ts}"),
    }
}

#[test]
fn slack_bookmarks_stay_until_taken_off_whatever_happens_to_the_mentions() {
    let (_d, db) = open();
    db.bookmark_slack(&bookmark("C1", "101.0")).unwrap();
    db.bookmark_slack(&bookmark("C2", "102.0")).unwrap();
    db.bookmark_slack(&bookmark("C1", "101.0")).unwrap();
    let ts = |db: &Db| db.slack_bookmarks().unwrap().into_iter().map(|b| b.ts).collect::<Vec<_>>();
    assert_eq!(ts(&db), ["102.0", "101.0"], "once each, the last bookmarked first");
    db.mute_slack_channel("C1", "dev-web", true).unwrap();
    db.clear_slack().unwrap();
    db.prune_slack(f64::MAX).unwrap();
    assert_eq!(ts(&db).len(), 2, "kept through a mute, a new token and the pruning");
    db.unbookmark_slack("C2", "102.0").unwrap();
    assert_eq!(db.slack_bookmarks().unwrap(), vec![cts_core::SlackBookmark { ..bookmark("C1", "101.0") }]);
}

#[test]
fn watched_herdr_workspaces_outlive_the_app() {
    let (dir, db) = open();
    db.watch_herdr_workspace("implement", "w1").unwrap();
    db.watch_herdr_workspace("implement", "w2").unwrap();
    db.watch_herdr_workspace("review", "w1").unwrap();
    db.set_herdr_watched("implement", &cts_core::herdr::Watched::from([("w2".into(), true)])).unwrap();
    drop(db);
    let db = Db::open(&db_path(&dir)).unwrap();
    let watched = db.herdr_watched().unwrap();
    assert_eq!(watched["implement"], cts_core::herdr::Watched::from([("w2".into(), true)]), "w1 closed, w2's agent seen");
    assert_eq!(watched["review"], cts_core::herdr::Watched::from([("w1".into(), false)]));
}

#[test]
fn a_pr_marked_for_auto_review_keeps_its_settings_until_unmarked() {
    let (_d, db) = open();
    let (a, b) = ("https://github.com/o/r/pull/1", "https://github.com/o/r/pull/2");
    assert_eq!(db.auto_review(a).unwrap(), None);
    db.set_auto_review(a, Some("{\"v\":1}")).unwrap();
    db.set_auto_review(b, Some("{\"v\":2}")).unwrap();
    db.set_auto_review(a, Some("{\"v\":3}")).unwrap();
    assert_eq!(db.auto_review(a).unwrap().as_deref(), Some("{\"v\":3}"), "marking again replaces the settings");
    assert_eq!(db.auto_review_urls().unwrap(), vec![a.to_string(), b.to_string()]);
    db.set_auto_review(a, None).unwrap();
    assert_eq!(db.auto_review(a).unwrap(), None);
    assert_eq!(db.auto_review_urls().unwrap(), vec![b.to_string()]);
}

#[test]
fn a_repo_marked_for_auto_review_keeps_its_settings_until_unmarked() {
    let (_d, db) = open();
    assert_eq!(db.auto_review_repo("o/r").unwrap(), None);
    db.set_auto_review_repo("o/r", Some("{\"v\":1}")).unwrap();
    db.set_auto_review_repo("o/s", Some("{\"v\":2}")).unwrap();
    db.set_auto_review_repo("o/r", Some("{\"v\":3}")).unwrap();
    assert_eq!(db.auto_review_repo("o/r").unwrap().as_deref(), Some("{\"v\":3}"));
    assert_eq!(db.auto_review_repos().unwrap(), vec!["o/r".to_string(), "o/s".to_string()]);
    db.set_auto_review_repo("o/r", None).unwrap();
    assert_eq!(db.auto_review_repos().unwrap(), vec!["o/s".to_string()]);
}

#[test]
fn a_flag_is_off_until_it_is_set() {
    let (_d, db) = open();
    assert!(!db.flag("renovate_auto_approve").unwrap());
    db.set_flag("renovate_auto_approve", true).unwrap();
    db.set_flag("renovate_auto_approve", true).unwrap();
    assert!(db.flag("renovate_auto_approve").unwrap());
    assert!(!db.flag("other").unwrap());
    db.set_flag("renovate_auto_approve", false).unwrap();
    assert!(!db.flag("renovate_auto_approve").unwrap());
}

#[test]
fn a_review_draft_waits_until_it_is_submitted_and_is_never_collected_twice() {
    let (_d, db) = open();
    let pr = "https://github.com/o/r/pull/1";
    assert!(!db.has_review_draft("s1").unwrap());
    db.add_review_draft("s1", pr, "{\"event\":\"COMMENT\"}").unwrap();
    assert!(db.has_review_draft("s1").unwrap());
    assert_eq!(db.review_drafts().unwrap(), vec![("s1".to_string(), pr.to_string(), "{\"event\":\"COMMENT\"}".to_string())]);
    db.mark_review_draft_submitted("s1").unwrap();
    assert!(db.review_drafts().unwrap().is_empty(), "a submitted one is not waiting");
    assert!(db.has_review_draft("s1").unwrap(), "but it is remembered, so the session's last message is not taken again");
    db.add_review_draft("s1", pr, "{}").unwrap();
    assert!(db.review_drafts().unwrap().is_empty(), "taking it again changes nothing");
}

#[test]
fn a_pr_is_reviewed_once_a_review_session_was_started_for_it() {
    let (_d, db) = open();
    let pr = "https://github.com/o/r/pull/1";
    assert!(!db.has_review_session_for(pr).unwrap());
    db.record_review_session("r1", pr, false).unwrap();
    assert!(db.has_review_session_for(pr).unwrap());
    assert!(!db.has_review_session_for("https://github.com/o/r/pull/2").unwrap());
}

#[test]
fn what_the_app_did_about_a_renovate_pr_is_kept_until_the_pr_goes() {
    let (_d, db) = open();
    let (a, b) = ("https://github.com/o/r/pull/1", "https://github.com/o/r/pull/2");
    assert!(db.renovate_pr(a).unwrap().is_none());
    assert!(db.set_renovate_pr(a, "bump x", "diagnosing", "", "h1", Some("cse_1")).unwrap(), "a first record is a change");
    let r = db.renovate_pr(a).unwrap().unwrap();
    assert_eq!((r.title.as_str(), r.state.as_str(), r.head.as_str(), r.session_id.as_deref()), ("bump x", "diagnosing", "h1", Some("cse_1")));
    assert!(db.set_renovate_pr(a, "bump x", "stuck", "原因", "h1", None).unwrap());
    let since = db.renovate_pr(a).unwrap().unwrap().since;
    assert!(!db.set_renovate_pr(a, "bump x", "stuck", "別の原因", "h2", None).unwrap(), "stuck again is no news");
    let again = db.renovate_pr(a).unwrap().unwrap();
    assert_eq!((again.reason.as_str(), again.head.as_str(), again.since), ("別の原因", "h2", since));
    db.set_renovate_pr(b, "bump y", "rebased", "", "h1", None).unwrap();
    assert_eq!(db.renovate_stuck().unwrap().iter().map(|r| r.url.as_str()).collect::<Vec<_>>(), vec![a]);
    db.keep_renovate_prs(&[b.to_string()]).unwrap();
    assert!(db.renovate_pr(a).unwrap().is_none());
    assert!(db.renovate_pr(b).unwrap().is_some());
    db.forget_renovate_pr(b).unwrap();
    assert!(db.renovate_pr(b).unwrap().is_none());
}

#[test]
fn a_list_setting_keeps_its_lines_and_is_empty_until_set() {
    let (_d, db) = open();
    assert!(db.setting_lines("repos").unwrap().is_empty());
    db.set_setting_lines("repos", &["acme/web".into(), "acme/api".into()]).unwrap();
    assert_eq!(db.setting_lines("repos").unwrap(), ["acme/web", "acme/api"]);
    db.set_setting_lines("repos", &["acme/web".into()]).unwrap();
    assert_eq!(db.setting_lines("repos").unwrap(), ["acme/web"]);
    db.set_setting_lines("repos", &[]).unwrap();
    assert!(db.setting_lines("repos").unwrap().is_empty());
}
