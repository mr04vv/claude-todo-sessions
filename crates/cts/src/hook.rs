use std::io::Read;
use std::process::{Command, Stdio};

use cts_core::{Db, SessionState};
use serde::Deserialize;

#[derive(Deserialize)]
struct Input {
    session_id: String,
    cwd: String,
    prompt: Option<String>,
    /// Set only when the hook fires inside a subagent.
    agent_id: Option<String>,
}

const HERDR_REPORT_SOURCE: &str = "claude-todo-sessions";

struct HerdrSessionReport {
    program: String,
    args: Vec<String>,
}

fn herdr_session_report(
    session_id: &str,
    env: impl Fn(&str) -> Option<String>,
) -> Option<HerdrSessionReport> {
    if env("HERDR_ENV").as_deref() != Some("1") {
        return None;
    }
    let pane = env("HERDR_PANE_ID")?;
    let program = env("HERDR_BIN_PATH")?;
    Some(HerdrSessionReport {
        program,
        args: [
            "pane",
            "report-agent-session",
            &pane,
            "--source",
            HERDR_REPORT_SOURCE,
            "--agent",
            "codex",
            "--agent-session-id",
            session_id,
        ]
        .map(str::to_string)
        .to_vec(),
    })
}

fn report_codex_session_to_herdr(session_id: &str) {
    let Some(report) = herdr_session_report(session_id, |key| std::env::var(key).ok()) else {
        return;
    };
    let result = Command::new(&report.program)
        .args(&report.args)
        .stdin(Stdio::null())
        .output();
    match result {
        Err(e) => crate::report_error(&format!("herdr session report: {e}")),
        Ok(out) if !out.status.success() => crate::report_error(&format!(
            "herdr session report ({}): {}",
            out.status,
            String::from_utf8_lossy(&out.stderr).trim()
        )),
        Ok(_) => {}
    }
}

pub fn run(event: &str, agent: cts_core::Agent) -> Result<(), String> {
    let mut raw = String::new();
    std::io::stdin()
        .read_to_string(&mut raw)
        .map_err(|e| e.to_string())?;
    let input: Input = serde_json::from_str(&raw).map_err(|e| format!("hook input: {e}"))?;
    let in_herdr = std::env::var("HERDR_ENV").as_deref() == Ok("1");
    if agent == cts_core::Agent::Codex && in_herdr && input.agent_id.is_none() {
        report_codex_session_to_herdr(&input.session_id);
    }
    let db = crate::open_db()?;
    if let Some(context) = handle_scoped(&db, event, agent, &input, in_herdr)? {
        print!("{context}");
    }
    Ok(())
}

/// Codex is part of this app only when it runs in Herdr. Hooks installed in
/// the ChatGPT app must neither create sessions nor keep old accidental rows
/// on the lists.
fn handle_scoped(
    db: &Db,
    event: &str,
    agent: cts_core::Agent,
    i: &Input,
    in_herdr: bool,
) -> Result<Option<String>, String> {
    if agent == cts_core::Agent::Codex && !in_herdr {
        if db
            .get_session(&i.session_id)
            .map_err(|e| e.to_string())?
            .is_some()
        {
            db.hide_session(&i.session_id).map_err(|e| e.to_string())?;
        }
        return Ok(None);
    }
    handle(db, event, agent, i)
}

/// Returns text to add to the session context (SessionStart only).
fn handle(
    db: &Db,
    event: &str,
    agent: cts_core::Agent,
    i: &Input,
) -> Result<Option<String>, String> {
    let state = match event {
        "session-start" => SessionState::Idle,
        "user-prompt-submit" => {
            let prompt = i.prompt.as_deref().unwrap_or_default();
            db.on_prompt(&i.session_id, &i.cwd, prompt)
                .map_err(|e| e.to_string())?;
            return Ok(None);
        }
        "notification" => SessionState::NeedsInput,
        // A subagent (a background Explore, say) finishing a tool says nothing
        // of the main thread, which may still be waiting on a question.
        "post-tool-use" if i.agent_id.is_some() => return Ok(None),
        // Approving a permission prompt fires no UserPromptSubmit, so a
        // finished tool call is what moves needs_input back to running.
        "post-tool-use" => SessionState::Running,
        "stop" => SessionState::Idle,
        "session-end" => SessionState::Ended,
        other => return Err(format!("unknown hook event: {other}")),
    };
    db.record_session(&i.session_id, &i.cwd, state)
        .map_err(|e| e.to_string())?;
    if event == "session-start" && agent != cts_core::Agent::Claude {
        db.set_session_agent(&i.session_id, agent)
            .map_err(|e| e.to_string())?;
    }
    Ok((event == "session-start").then(|| {
        format!(
            "claude-todo-sessions: this session's session_id is {}. Pass it as session_id when calling the link_session tool.",
            i.session_id
        )
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn input(prompt: Option<&str>) -> Input {
        Input {
            session_id: "s1".into(),
            cwd: "/w".into(),
            prompt: prompt.map(Into::into),
            agent_id: None,
        }
    }

    #[test]
    fn events_map_to_states_and_only_session_start_prints() {
        let dir = tempfile::tempdir().unwrap();
        let db = Db::open(&dir.path().join("db.sqlite")).unwrap();
        let ctx = handle(&db, "session-start", cts_core::Agent::Claude, &input(None))
            .unwrap()
            .unwrap();
        assert!(ctx.contains("s1"));
        for (event, want) in [
            ("user-prompt-submit", SessionState::Running),
            ("notification", SessionState::NeedsInput),
            ("post-tool-use", SessionState::Running),
            ("stop", SessionState::Idle),
            ("session-end", SessionState::Ended),
        ] {
            assert_eq!(
                handle(&db, event, cts_core::Agent::Claude, &input(Some("hi"))).unwrap(),
                None
            );
            assert_eq!(
                db.get_session("s1").unwrap().unwrap().state,
                want,
                "{event}"
            );
        }
        assert!(handle(&db, "bogus", cts_core::Agent::Claude, &input(None)).is_err());
    }

    #[test]
    fn a_subagents_finished_tool_leaves_the_question_waiting() {
        let dir = tempfile::tempdir().unwrap();
        let db = Db::open(&dir.path().join("db.sqlite")).unwrap();
        handle(&db, "notification", cts_core::Agent::Claude, &input(None)).unwrap();
        let subagent = Input {
            agent_id: Some("a1".into()),
            ..input(None)
        };
        handle(&db, "post-tool-use", cts_core::Agent::Claude, &subagent).unwrap();
        assert_eq!(
            db.get_session("s1").unwrap().unwrap().state,
            SessionState::NeedsInput
        );
    }

    #[test]
    fn a_codex_session_start_records_the_agent() {
        let dir = tempfile::tempdir().unwrap();
        let db = Db::open(&dir.path().join("db.sqlite")).unwrap();
        handle(&db, "session-start", cts_core::Agent::Codex, &input(None)).unwrap();

        assert_eq!(
            db.get_session("s1").unwrap().unwrap().agent,
            cts_core::Agent::Codex
        );
    }

    #[test]
    fn a_codex_session_outside_herdr_is_hidden_and_ignored() {
        let dir = tempfile::tempdir().unwrap();
        let db = Db::open(&dir.path().join("db.sqlite")).unwrap();
        assert_eq!(
            handle_scoped(
                &db,
                "session-start",
                cts_core::Agent::Codex,
                &input(None),
                false
            )
            .unwrap(),
            None
        );
        assert!(db.get_session("s1").unwrap().is_none());

        // An entry made by an older plugin is taken off the lists on its next hook.
        handle(&db, "session-start", cts_core::Agent::Codex, &input(None)).unwrap();

        assert_eq!(
            handle_scoped(
                &db,
                "post-tool-use",
                cts_core::Agent::Codex,
                &input(None),
                false
            )
            .unwrap(),
            None
        );
        let session = db.get_session("s1").unwrap().unwrap();
        assert!(session.hidden);
        assert_eq!(session.state, SessionState::Idle);
    }

    #[test]
    fn a_codex_session_start_reports_its_id_to_the_current_herdr_pane() {
        let report = herdr_session_report("s1", |key| match key {
            "HERDR_ENV" => Some("1".into()),
            "HERDR_PANE_ID" => Some("w1:p1".into()),
            "HERDR_BIN_PATH" => Some("/opt/herdr".into()),
            _ => None,
        })
        .unwrap();

        assert_eq!(report.program, "/opt/herdr");
        assert_eq!(
            report.args,
            [
                "pane",
                "report-agent-session",
                "w1:p1",
                "--source",
                "claude-todo-sessions",
                "--agent",
                "codex",
                "--agent-session-id",
                "s1",
            ]
        );
    }

    #[test]
    fn a_session_outside_herdr_is_not_reported() {
        assert!(herdr_session_report("s1", |_| None).is_none());
    }
}
