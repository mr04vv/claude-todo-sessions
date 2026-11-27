//! Reading herdr's CLI output: which named sessions run, and which pane
//! hosts a given Claude Code session; and the subtasks' herdr session.

use std::os::unix::process::CommandExt;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use serde_json::Value;

/// Names of running sessions from `herdr session list` (a text table with
/// name, status, directory and socket columns).
pub fn running_sessions(table: &str) -> Vec<String> {
    table
        .lines()
        .filter_map(|line| {
            let mut cols = line.split_whitespace();
            let name = cols.next()?;
            (cols.next() == Some("running")).then(|| name.to_string())
        })
        .collect()
}

/// herdr's unnamed session, which `herdr` without `--session` talks to.
pub const DEFAULT_SESSION: &str = "default";

/// The running session new workspaces go to: the one picked, else the
/// default one, else the first running one; never a subtasks' session. None
/// when herdr is not running.
pub fn pick_session(running: &[String], picked: Option<&str>) -> Option<String> {
    let usable = |name: &str| !name.ends_with(SUBTASKS_SUFFIX) && running.iter().any(|r| r == name);
    picked
        .filter(|p| usable(p))
        .or_else(|| usable(DEFAULT_SESSION).then_some(DEFAULT_SESSION))
        .map(Into::into)
        .or_else(|| running.iter().find(|r| usable(r)).cloned())
}

/// What a subtasks' session's name ends with.
const SUBTASKS_SUFFIX: &str = "-sub";
/// How long a herdr session started here may take to answer, and how often it is asked.
const SESSION_START_WAIT: Duration = Duration::from_secs(10);
const SESSION_START_POLL: Duration = Duration::from_millis(200);
/// What `herdr pane run` says while the pane's shell has not shown its prompt.
const SHELL_NOT_READY: &str = "wait for the shell prompt";

/// The herdr session a parent's subtasks run in, beside the parent's own
/// `session` (`<session>-sub`): the app attaches each herdr session once, so
/// the parent's pane and a subtask's show side by side.
pub fn subtasks_session(session: &str) -> String {
    if session.ends_with(SUBTASKS_SUFFIX) {
        session.to_string()
    } else {
        format!("{session}{SUBTASKS_SUFFIX}")
    }
}

/// Starts herdr session `name` headless unless it answers already, and waits
/// until it does. `herdr` makes the command that runs the herdr CLI.
pub fn ensure_session(name: &str, herdr: impl Fn() -> Command) -> Result<(), String> {
    let answers = || herdr().args(["--session", name, "workspace", "list"]).output().is_ok_and(|o| o.status.success());
    if answers() {
        return Ok(());
    }
    let mut server = herdr();
    server.args(["--session", name, "server"]).stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null()).process_group(0);
    let mut child = server.spawn().map_err(|e| format!("herdr のセッション {name} を起動できません: {e}"))?;
    // Waited for when it ends, so it leaves no zombie behind.
    std::thread::spawn(move || child.wait());
    let until = Instant::now() + SESSION_START_WAIT;
    while Instant::now() < until {
        if answers() {
            return Ok(());
        }
        std::thread::sleep(SESSION_START_POLL);
    }
    Err(format!("herdr のセッション {name} が起動しません"))
}

/// Opens a workspace in herdr session `session` (None: the one herdr talks
/// to from here, as in its own panes) at `cwd`, and runs `command` in it.
/// `run` runs the herdr CLI with its arguments and gives back what it
/// printed. Without `focus` herdr's view stays where it is.
pub fn start_workspace(run: impl Fn(&[&str]) -> Result<String, String>, session: Option<&str>, cwd: &str, label: &str, command: &str, focus: bool) -> Result<String, String> {
    let with_session = |args: &[&str]| -> Vec<String> { session.map(|s| vec!["--session".to_string(), s.to_string()]).unwrap_or_default().into_iter().chain(args.iter().map(|a| a.to_string())).collect() };
    let create = with_session(&["workspace", "create", "--cwd", cwd, "--label", label, if focus { "--focus" } else { "--no-focus" }]);
    let created = run(&create.iter().map(String::as_str).collect::<Vec<_>>())?;
    let v: Value = serde_json::from_str(&created).map_err(|e| format!("herdr output: {e}"))?;
    let pane = crate::launch::herdr_pane_id(&v).ok_or("herdr output has no pane id")?;
    let run_args = with_session(&["pane", "run", &pane, command]);
    let run_args: Vec<&str> = run_args.iter().map(String::as_str).collect();
    // A long command sent before the shell shows its prompt is refused (the terminal is still in canonical mode).
    let deadline = Instant::now() + SESSION_START_WAIT;
    while let Err(e) = run(&run_args) {
        if !e.contains(SHELL_NOT_READY) || Instant::now() >= deadline {
            return Err(e);
        }
        std::thread::sleep(SESSION_START_POLL);
    }
    Ok(workspace_of_pane(&pane).to_string())
}

/// The workspace a pane id (`w4W:p1`) belongs to.
fn workspace_of_pane(pane: &str) -> &str {
    pane.split(':').next().unwrap_or(pane)
}

/// Workspaces opened here, by id, with whether an agent has run in them yet.
pub type Watched = std::collections::HashMap<String, bool>;

/// From `herdr pane list` JSON: the watched workspaces whose agent has gone
/// (it ran, and no pane there runs one now), to close; those herdr no longer
/// has are dropped, and so are the ones returned.
pub fn finished_workspaces(watched: &mut Watched, panes: &Value) -> Vec<String> {
    let panes = panes["result"]["panes"].as_array().map(Vec::as_slice).unwrap_or_default();
    let mut finished = vec![];
    watched.retain(|workspace, ran| {
        let here: Vec<&Value> = panes.iter().filter(|p| p["workspace_id"] == workspace.as_str()).collect();
        if here.is_empty() {
            return false;
        }
        if here.iter().any(|p| p.get("agent").is_some()) {
            *ran = true;
        } else if *ran {
            finished.push(workspace.clone());
            return false;
        }
        true
    });
    finished
}

/// Pane id of the agent whose Claude session id matches, from
/// `herdr agent list` JSON.
pub fn find_pane(agents: &Value, session_id: &str) -> Option<String> {
    agents["result"]["agents"]
        .as_array()?
        .iter()
        .find(|a| a["agent_session"]["value"] == session_id)?["pane_id"]
        .as_str()
        .map(Into::into)
}

/// The one pane running `agent` at `cwd` whose native session id Herdr does
/// not know. None when there is no match or several (which must not be
/// guessed between).
pub fn find_unidentified_pane(agents: &Value, agent: crate::Agent, cwd: &str) -> Option<String> {
    let label = if agent == crate::Agent::Codex { "codex" } else { "claude" };
    let panes: Vec<&str> = agents["result"]["agents"]
        .as_array()?
        .iter()
        .filter(|a| a["agent"] == label && a["agent_session"]["value"].as_str().is_none())
        .filter(|a| a["foreground_cwd"] == cwd || a["cwd"] == cwd)
        .filter_map(|a| a["pane_id"].as_str())
        .collect();
    (panes.len() == 1).then(|| panes[0].to_string())
}

/// The pane layout of the tab herdr shows, from `herdr api snapshot` JSON:
/// `{area, panes: [{pane_id, rect}], ...}`.
pub fn focused_layout(snapshot: &Value) -> Option<Value> {
    let snapshot = &snapshot["result"]["snapshot"];
    let tab = &snapshot["focused_tab_id"];
    snapshot["layouts"].as_array()?.iter().find(|l| &l["tab_id"] == tab).cloned()
}

/// Workspace id of the agent whose Claude (or Codex) session id matches,
/// from `herdr agent list` JSON, for closing it.
pub fn find_workspace(agents: &Value, session_id: &str) -> Option<String> {
    agents["result"]["agents"]
        .as_array()?
        .iter()
        .find(|a| a["agent_session"]["value"] == session_id)?["workspace_id"]
        .as_str()
        .map(Into::into)
}

/// Live state of every Claude agent herdr hosts, from `herdr agent list`:
/// (session id, cwd, state). herdr watches the terminal, so this is current
/// even for sessions without our hooks. Unknown statuses are skipped.
/// A Claude agent herdr hosts, as `herdr agent list` reports it.
pub struct AgentState {
    pub session_id: String,
    pub agent: crate::Agent,
    pub cwd: String,
    pub state: crate::SessionState,
    /// herdr's "done": the turn ended and the pane has not been looked at since.
    pub unseen: bool,
    /// The pane its herdr session shows.
    pub focused: bool,
}

#[derive(Clone)]
pub struct UnidentifiedAgentState {
    pub agent: crate::Agent,
    pub cwd: String,
    pub state: crate::SessionState,
}

/// Agents Herdr recognizes but cannot attach a native session id to.
pub fn unidentified_agent_states(agents: &Value) -> Vec<UnidentifiedAgentState> {
    use crate::SessionState::*;
    agents["result"]["agents"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|a| a["agent_session"]["value"].as_str().is_none())
        .filter_map(|a| {
            let agent = match a["agent"].as_str()? {
                "claude" => crate::Agent::Claude,
                "codex" => crate::Agent::Codex,
                _ => return None,
            };
            let state = match a["agent_status"].as_str()? {
                "working" => Running,
                "idle" | "done" => Idle,
                "blocked" | "waiting" => NeedsInput,
                _ => return None,
            };
            Some(UnidentifiedAgentState { agent, cwd: a["cwd"].as_str().unwrap_or_default().to_string(), state })
        })
        .collect()
}

/// One-to-one matches between unidentified Herdr agents and DB sessions by
/// agent kind and cwd. Ambiguous pairs are deliberately left unmatched.
pub fn match_unidentified_sessions(agents: &[UnidentifiedAgentState], sessions: &[crate::Session]) -> Vec<(String, crate::SessionState)> {
    agents
        .iter()
        .filter_map(|agent| {
            let same_agents = agents.iter().filter(|a| a.agent == agent.agent && a.cwd == agent.cwd).count();
            let matches: Vec<&crate::Session> = sessions.iter().filter(|s| s.agent == agent.agent && s.cwd == agent.cwd).collect();
            (same_agents == 1 && matches.len() == 1).then(|| (matches[0].session_id.clone(), agent.state))
        })
        .collect()
}

pub fn agent_states(agents: &Value) -> Vec<AgentState> {
    use crate::SessionState::*;
    agents["result"]["agents"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|a| a["agent"] == "claude" || a["agent"] == "codex")
        .filter_map(|a| {
            let id = a["agent_session"]["value"].as_str()?;
            let status = a["agent_status"].as_str()?;
            let state = match status {
                "working" => Running,
                "idle" | "done" => Idle,
                "blocked" | "waiting" => NeedsInput,
                _ => return None,
            };
            let agent = if a["agent"] == "codex" { crate::Agent::Codex } else { crate::Agent::Claude };
            Some(AgentState { session_id: id.to_string(), agent, cwd: a["cwd"].as_str().unwrap_or_default().to_string(), state, unseen: status == "done", focused: a["focused"] == true })
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn picks_the_chosen_running_session_else_default_else_first() {
        let running: Vec<String> = ["implement", "review"].map(String::from).to_vec();
        assert_eq!(pick_session(&running, Some("review")).as_deref(), Some("review"));
        // A pick that is no longer running falls back.
        assert_eq!(pick_session(&running, Some("gone")).as_deref(), Some("implement"));
        let with_default: Vec<String> = ["implement", "default"].map(String::from).to_vec();
        assert_eq!(pick_session(&with_default, None).as_deref(), Some("default"));
        assert_eq!(pick_session(&[], Some("review")), None);
    }

    #[test]
    fn the_layout_of_the_focused_tab_is_the_one_shown() {
        let snapshot = serde_json::json!({"result": {"snapshot": {
            "focused_tab_id": "w2:t1",
            "layouts": [
                {"tab_id": "w1:t1", "area": {"width": 10}},
                {"tab_id": "w2:t1", "area": {"width": 145}},
            ],
        }}});
        assert_eq!(focused_layout(&snapshot).unwrap()["area"]["width"], 145);
        assert_eq!(focused_layout(&serde_json::json!({"result": {"snapshot": {"focused_tab_id": "gone", "layouts": []}}})), None);
    }

    #[test]
    fn subtasks_get_a_session_of_their_own_beside_their_parents() {
        assert_eq!(subtasks_session("implement"), "implement-sub");
        assert_eq!(subtasks_session("implement-sub"), "implement-sub", "already the subtasks'");
    }

    #[test]
    fn new_work_never_falls_back_to_a_subtasks_session() {
        let running: Vec<String> = ["implement-sub", "implement"].map(String::from).to_vec();
        assert_eq!(pick_session(&running, None).as_deref(), Some("implement"));
        assert_eq!(pick_session(&["implement-sub".to_string()], None), None);
        assert_eq!(pick_session(&running, Some("implement-sub")).as_deref(), Some("implement"), "not even when picked");
    }
    use serde_json::json;

    #[test]
    fn maps_herdr_agent_statuses() {
        use crate::SessionState::*;
        let agents = json!({"result": {"agents": [
            {"agent": "claude", "agent_session": {"value": "a"}, "agent_status": "working", "cwd": "/w/a"},
            {"agent": "claude", "agent_session": {"value": "b"}, "agent_status": "idle", "cwd": "/w/b"},
            {"agent": "claude", "agent_session": {"value": "c"}, "agent_status": "blocked", "cwd": "/w/c"},
            {"agent": "claude", "agent_session": {"value": "d"}, "agent_status": "waiting", "cwd": "/w/d"},
            {"agent": "claude", "agent_session": {"value": "e"}, "agent_status": "unknown", "cwd": "/w/e"},
            {"agent": "claude", "agent_session": {"value": "g"}, "agent_status": "done", "cwd": "/w/g", "focused": true},
            {"agent": "codex", "agent_session": {"value": "f"}, "agent_status": "working", "cwd": "/w/f"},
            {"agent": "claude", "agent_status": "working"}
        ]}});
        let got: Vec<(String, crate::SessionState, bool)> = agent_states(&agents).into_iter().map(|a| (a.session_id, a.state, a.unseen)).collect();
        // "done" is a finished turn not looked at yet, "idle" one looked at; Codex's agents too.
        assert_eq!(
            got,
            vec![
                ("a".into(), Running, false),
                ("b".into(), Idle, false),
                ("c".into(), NeedsInput, false),
                ("d".into(), NeedsInput, false),
                ("g".into(), Idle, true),
                ("f".into(), Running, false)
            ]
        );
        let agents_of: Vec<crate::Agent> = agent_states(&agents).into_iter().map(|a| a.agent).collect();
        assert_eq!(agents_of[5], crate::Agent::Codex);
        assert_eq!(agents_of[0], crate::Agent::Claude);
        let focused: Vec<String> = agent_states(&agents).into_iter().filter(|a| a.focused).map(|a| a.session_id).collect();
        assert_eq!(focused, vec!["g".to_string()], "the pane herdr shows");
    }

    #[test]
    fn running_sessions_from_table() {
        let table = "name                 status   directory   socket\n\
                     default              stopped  /a          /a/herdr.sock\n\
                     implement            running  /b          /b/herdr.sock\n\
                     review               running  /c          /c/herdr.sock\n";
        assert_eq!(running_sessions(table), vec!["implement", "review"]);
        assert!(running_sessions("").is_empty());
    }

    #[test]
    fn finds_pane_by_agent_session() {
        let agents = json!({"result": {"agents": [
            {"pane_id": "w1:p1", "agent_session": {"agent": "claude", "value": "aaa"}},
            {"pane_id": "w3:p1", "agent_session": {"agent": "claude", "value": "bbb"}},
            {"pane_id": "w4:p1"}
        ]}});
        assert_eq!(find_pane(&agents, "bbb").as_deref(), Some("w3:p1"));
        assert_eq!(find_pane(&agents, "zzz"), None);
        assert_eq!(find_pane(&json!({}), "aaa"), None);
    }

    #[test]
    fn finds_workspace_by_agent_session() {
        let agents = json!({"result": {"agents": [
            {"pane_id": "w1:p1", "workspace_id": "w1", "agent_session": {"agent": "claude", "value": "aaa"}},
            {"pane_id": "w3:p1", "agent_session": {"agent": "claude", "value": "bbb"}}
        ]}});
        assert_eq!(find_workspace(&agents, "aaa").as_deref(), Some("w1"));
        assert_eq!(find_workspace(&agents, "bbb"), None, "no workspace said");
        assert_eq!(find_workspace(&agents, "zzz"), None);
    }

    #[test]
    fn finds_one_unidentified_codex_pane_by_cwd() {
        let agents = json!({"result": {"agents": [
            {"agent": "codex", "cwd": "/other", "pane_id": "w1:p1"},
            {"agent": "codex", "cwd": "/repo", "pane_id": "w2:p1"},
            {"agent": "claude", "cwd": "/repo", "pane_id": "w3:p1"},
            {"agent": "codex", "cwd": "/repo", "pane_id": "w4:p1", "agent_session": {"value": "known"}}
        ]}});

        assert_eq!(find_unidentified_pane(&agents, crate::Agent::Codex, "/repo").as_deref(), Some("w2:p1"));
    }

    #[test]
    fn does_not_guess_between_unidentified_panes_in_the_same_cwd() {
        let agents = json!({"result": {"agents": [
            {"agent": "codex", "cwd": "/repo", "pane_id": "w1:p1"},
            {"agent": "codex", "foreground_cwd": "/repo", "cwd": "/elsewhere", "pane_id": "w2:p1"}
        ]}});

        assert_eq!(find_unidentified_pane(&agents, crate::Agent::Codex, "/repo"), None);
    }

    #[test]
    fn matches_one_unidentified_agent_to_one_live_session() {
        let agents = json!({"result": {"agents": [
            {"agent": "codex", "agent_status": "working", "cwd": "/repo", "pane_id": "w1:p1"}
        ]}});
        let unknown = unidentified_agent_states(&agents);
        let session = crate::Session {
            session_id: "s1".into(), title: None, todo_id: None, cwd: "/repo".into(), state: crate::SessionState::Idle,
            state_at: 0, repos: vec![], branch: None, started_at: 0, unread: false, agent: crate::Agent::Codex,
            review_url: None, hidden: false, question: None, review_auto: false, desktop: false, routine: false,
        };

        assert_eq!(match_unidentified_sessions(&unknown, &[session]), [("s1".into(), crate::SessionState::Running)]);
    }

    #[test]
    fn does_not_match_ambiguous_unidentified_sessions() {
        let agents = json!({"result": {"agents": [
            {"agent": "codex", "agent_status": "idle", "cwd": "/repo", "pane_id": "w1:p1"},
            {"agent": "codex", "agent_status": "idle", "cwd": "/repo", "pane_id": "w2:p1"}
        ]}});
        let unknown = unidentified_agent_states(&agents);
        assert!(match_unidentified_sessions(&unknown, &[]).is_empty());
    }
}

#[cfg(test)]
mod start_tests {
    use super::*;
    use serde_json::json;
    use std::cell::RefCell;

    #[test]
    fn a_workspace_opens_behind_and_runs_the_command_in_its_pane() {
        let calls = RefCell::new(Vec::<Vec<String>>::new());
        let run = |args: &[&str]| {
            calls.borrow_mut().push(args.iter().map(|a| a.to_string()).collect());
            Ok(if args.contains(&"create") { r#"{"result": {"root_pane": {"pane_id": "w9:p1"}}}"#.to_string() } else { String::new() })
        };
        start_workspace(run, Some("implement"), "/w", "label", "claude go", false).unwrap();
        let calls = calls.into_inner();
        assert_eq!(calls[0], ["--session", "implement", "workspace", "create", "--cwd", "/w", "--label", "label", "--no-focus"]);
        assert_eq!(calls[1], ["--session", "implement", "pane", "run", "w9:p1", "claude go"]);
    }

    #[test]
    fn without_a_session_named_herdr_takes_the_one_it_runs_in() {
        let calls = RefCell::new(Vec::<Vec<String>>::new());
        let run = |args: &[&str]| {
            calls.borrow_mut().push(args.iter().map(|a| a.to_string()).collect());
            Ok(r#"{"result": {"root_pane": {"pane_id": "w1:p1"}}}"#.to_string())
        };
        start_workspace(run, None, "/w", "l", "c", true).unwrap();
        assert_eq!(calls.into_inner()[0], ["workspace", "create", "--cwd", "/w", "--label", "l", "--focus"]);
    }

    #[test]
    fn a_workspace_closes_once_its_agent_has_gone() {
        let with = json!({"result": {"panes": [{"workspace_id": "w1", "agent": "claude"}, {"workspace_id": "w2"}]}});
        let without = json!({"result": {"panes": [{"workspace_id": "w1"}, {"workspace_id": "w2"}]}});
        let mut watched = Watched::from([("w1".into(), false), ("w2".into(), false), ("w3".into(), false)]);
        assert!(finished_workspaces(&mut watched, &with).is_empty(), "w2 has not started its agent yet; w3 is gone");
        assert_eq!(watched, Watched::from([("w1".into(), true), ("w2".into(), false)]));
        assert_eq!(finished_workspaces(&mut watched, &without), ["w1"]);
        assert_eq!(watched, Watched::from([("w2".into(), false)]));
    }

    #[test]
    fn a_command_sent_before_the_shell_prompt_is_sent_again() {
        let sends = RefCell::new(0);
        let run = |args: &[&str]| {
            if args.contains(&"create") {
                return Ok(r#"{"result": {"root_pane": {"pane_id": "w9:p1"}}}"#.to_string());
            }
            *sends.borrow_mut() += 1;
            if *sends.borrow() < 3 { Err("herdr: pane_send_failed: wait for the shell prompt and retry".into()) } else { Ok(String::new()) }
        };
        assert_eq!(start_workspace(run, None, "/w", "l", "c", false).unwrap(), "w9");
        assert_eq!(sends.into_inner(), 3);
    }

    #[test]
    fn another_send_error_is_not_retried() {
        let sends = RefCell::new(0);
        let run = |args: &[&str]| {
            if args.contains(&"create") {
                return Ok(r#"{"result": {"root_pane": {"pane_id": "w9:p1"}}}"#.to_string());
            }
            *sends.borrow_mut() += 1;
            Err("herdr: pane_not_found".into())
        };
        assert!(start_workspace(run, None, "/w", "l", "c", false).is_err());
        assert_eq!(sends.into_inner(), 1);
    }

    #[test]
    fn a_workspace_opened_reports_its_id() {
        let run = |args: &[&str]| Ok(if args.contains(&"create") { r#"{"result": {"root_pane": {"pane_id": "w9:p1"}}}"#.to_string() } else { String::new() });
        assert_eq!(start_workspace(run, None, "/w", "l", "c", false).unwrap(), "w9");
    }
}
