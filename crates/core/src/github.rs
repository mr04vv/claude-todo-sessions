//! Batched GitHub status lookups: one GraphQL query for many issues and PRs.

use serde_json::Value;

/// URLs per GraphQL query; GitHub limits how many nodes one query may touch.
pub const BATCH_SIZE: usize = 50;

/// The checks of a PR's last commit, for its CI.
const CI_FIELDS: &str = "commits(last: 1) { nodes { commit { statusCheckRollup { state contexts(first: 50) { nodes { __typename ... on CheckRun { name conclusion } ... on StatusContext { context state } } } } } } }";

/// A PR's CI: "pending", "success" or "failure", and the checks that failed.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct Ci {
    pub state: String,
    pub failed: Vec<String>,
}

/// Check run conclusions and status states that fail a PR's checks.
const FAILED: [&str; 6] = ["FAILURE", "TIMED_OUT", "STARTUP_FAILURE", "ACTION_REQUIRED", "CANCELLED", "ERROR"];

/// The CI of a PR node with CI_FIELDS; None when its last commit has no checks.
pub fn ci_of(pr: &Value) -> Option<Ci> {
    let rollup = &pr["commits"]["nodes"][0]["commit"]["statusCheckRollup"];
    let state = match rollup["state"].as_str()? {
        "SUCCESS" => "success",
        "FAILURE" | "ERROR" => "failure",
        _ => "pending",
    };
    let failed = checks_of(pr).into_iter().filter(|c| c.state == "failure").map(|c| c.name).collect();
    Some(Ci { state: state.into(), failed })
}

/// One check of a PR's last commit: "success", "failure", "pending" or "skipped".
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct Check {
    pub name: String,
    pub state: String,
}

/// The checks of a PR node with CI_FIELDS.
pub fn checks_of(pr: &Value) -> Vec<Check> {
    pr["commits"]["nodes"][0]["commit"]["statusCheckRollup"]["contexts"]["nodes"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|c| {
            let (name, result) = match c["__typename"].as_str()? {
                "CheckRun" => (c["name"].as_str()?, c["conclusion"].as_str()),
                "StatusContext" => (c["context"].as_str()?, c["state"].as_str()),
                _ => return None,
            };
            let state = match result {
                Some(x) if FAILED.contains(&x) => "failure",
                Some("SUCCESS") => "success",
                Some("NEUTRAL" | "SKIPPED" | "STALE") => "skipped",
                _ => "pending",
            };
            Some(Check { name: name.into(), state: state.into() })
        })
        .collect()
}

/// A `gh api graphql` query asking for the state of every URL, one alias each.
pub fn status_query(urls: &[String]) -> String {
    let fields = format!("__typename ... on Issue {{ state }} ... on PullRequest {{ state isDraft reviewDecision reviewRequests {{ totalCount }} {CI_FIELDS} }}");
    let aliases: Vec<String> = urls
        .iter()
        .enumerate()
        .map(|(i, url)| format!("u{i}: resource(url: {}) {{ {fields} }}", serde_json::to_string(url).unwrap_or_default()))
        .collect();
    format!("query {{ {} }}", aliases.join(" "))
}

/// An issue's or PR's state, as `parse_statuses` reads it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ItemStatus {
    pub url: String,
    /// "open"/"closed" for an issue, a review stage (see `launch::pr_state`) for a PR.
    pub state: String,
    /// A PR's CI.
    pub ci: Option<Ci>,
}

/// State per URL from the query's response.
pub fn parse_statuses(response: &Value, urls: &[String]) -> Vec<ItemStatus> {
    urls.iter()
        .enumerate()
        .filter_map(|(i, url)| {
            let node = &response["data"][format!("u{i}")];
            let (state, ci) = match node["__typename"].as_str()? {
                "Issue" => (node["state"].as_str()?.to_lowercase(), None),
                "PullRequest" => (crate::launch::pr_state(node).to_string(), ci_of(node)),
                _ => return None,
            };
            Some(ItemStatus { url: url.clone(), state, ci })
        })
        .collect()
}

/// The user's open PRs, leaving out archived repositories' (they can no longer move).
pub const MY_PRS_QUERY: &str = concat!(
    "query { search(query: \"is:pr is:open author:@me archived:false\", type: ISSUE, first: 50) { nodes { ... on PullRequest { ",
    "number title url isDraft updatedAt state reviewDecision repository { nameWithOwner } ",
    "reviewRequests(first: 30) { totalCount nodes { requestedReviewer { ... on User { login } ... on Team { slug } } } } ",
    "latestReviews(first: 30) { nodes { author { login } state } } ",
    "commits(last: 1) { nodes { commit { statusCheckRollup { state contexts(first: 50) { nodes { __typename ... on CheckRun { name conclusion } ... on StatusContext { context state } } } } } } } ",
    "} } } }"
);

/// An open PR of the user's, for the PR page.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct MyPr {
    pub repo: String,
    pub number: i64,
    pub title: String,
    pub url: String,
    pub is_draft: bool,
    pub updated_at: String,
    /// Its review stage (see `launch::pr_state`).
    pub stage: String,
    pub ci: Option<Ci>,
    pub checks: Vec<Check>,
    /// Whom it asks for a review, and who reviewed it.
    pub reviews: Vec<Review>,
}

/// A user's login or a team's slug, and "requested" while asked, or how
/// they last reviewed ("approved", "changes_requested", "commented", …).
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct Review {
    pub who: String,
    pub state: String,
}

/// The PRs of MY_PRS_QUERY's response.
pub fn parse_my_prs(response: &Value) -> Vec<MyPr> {
    response["data"]["search"]["nodes"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|n| {
            // Asked again after reviewing, one is asked.
            let asked = n["reviewRequests"]["nodes"].as_array().into_iter().flatten().filter_map(|r| r["requestedReviewer"]["login"].as_str().or_else(|| r["requestedReviewer"]["slug"].as_str()).map(|who| (who, "requested".to_string())));
            let reviewed = n["latestReviews"]["nodes"].as_array().into_iter().flatten().filter_map(|r| Some((r["author"]["login"].as_str()?, r["state"].as_str()?.to_lowercase())));
            let mut reviews: Vec<Review> = Vec::new();
            for (who, state) in asked.chain(reviewed) {
                if !reviews.iter().any(|x| x.who == who) {
                    reviews.push(Review { who: who.into(), state });
                }
            }
            Some(MyPr {
                repo: n["repository"]["nameWithOwner"].as_str()?.into(),
                number: n["number"].as_i64()?,
                title: n["title"].as_str()?.into(),
                url: n["url"].as_str()?.into(),
                is_draft: n["isDraft"] == true,
                updated_at: n["updatedAt"].as_str().unwrap_or_default().into(),
                stage: crate::launch::pr_state(n).into(),
                ci: ci_of(n),
                checks: checks_of(n),
                reviews,
            })
        })
        .collect()
}

/// The repository (`owner/name`) and number of the PR at `url`.
pub fn pr_ref(url: &str) -> Option<(String, u64)> {
    let mut parts = url.strip_prefix("https://github.com/")?.split('/');
    let (owner, name, pull, number) = (parts.next()?, parts.next()?, parts.next()?, parts.next()?);
    (pull == "pull").then_some(())?;
    Some((format!("{owner}/{name}"), number.parse().ok()?))
}

/// How a review session's work ended.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ReviewOutcome {
    /// The user's review went in: APPROVED, CHANGES_REQUESTED or COMMENTED.
    Submitted(String),
    /// The PR was merged or closed meanwhile.
    PrClosed,
}

/// Whether a review session's work is over: the PR (`gh pr view --json
/// state,reviews`) got a review from `me` submitted since `since` (ISO
/// 8601, as GitHub writes it; the last one says how), or it is merged or
/// closed. None while it is not.
pub fn review_outcome(view: &Value, me: &str, since: &str) -> Option<ReviewOutcome> {
    let mine = view["reviews"].as_array().into_iter().flatten().filter(|r| r["author"]["login"] == me && r["submittedAt"].as_str().is_some_and(|at| at >= since));
    if let Some(last) = mine.max_by_key(|r| r["submittedAt"].as_str().unwrap_or_default().to_string()) {
        return Some(ReviewOutcome::Submitted(last["state"].as_str().unwrap_or_default().into()));
    }
    (view["state"] != "OPEN").then_some(ReviewOutcome::PrClosed)
}

/// What to do with a Renovate PR asking for the user's review.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RenovateVerdict {
    /// Checks all passed and no dependency jumps a major version.
    Approve,
    /// A dependency jumps a major version: the user's to review.
    Major,
    /// The version changes could not be read (a digest, a table cut short): the user's to review.
    Unknown,
    /// Checks are still running, or none has started.
    Pending,
    /// Names of the checks that failed.
    Failed(Vec<String>),
    /// A draft, or one the user already reviewed at this head.
    Skip,
}

const TRUNCATED_BODY: &str = "truncated";
const CHANGE_ARROW: &str = " → ";
const FAILED_CONCLUSIONS: [&str; 5] = ["FAILURE", "TIMED_OUT", "CANCELLED", "ACTION_REQUIRED", "STARTUP_FAILURE"];
const PASSED_CONCLUSIONS: [&str; 3] = ["SUCCESS", "SKIPPED", "NEUTRAL"];

/// The major version of `1.2.3`, `v3` or `v3.1`; None for anything else (a digest).
fn major_of(version: &str) -> Option<u64> {
    let v = version.strip_prefix('v').unwrap_or(version);
    let lead: String = v.chars().take_while(char::is_ascii_digit).collect();
    let rest = &v[lead.len()..];
    (!lead.is_empty() && (rest.is_empty() || rest.starts_with('.'))).then(|| lead.parse().ok()).flatten()
}

/// Whether the PR body's tables (Renovate writes `` `a` → `b` `` per
/// package) show a major jump: Some(true), a jump of none: Some(false), or
/// None when no change could be read.
fn jumps_major(body: &str) -> Option<bool> {
    if body.contains(TRUNCATED_BODY) {
        return None;
    }
    let mut any = false;
    for line in body.lines().filter(|l| l.starts_with('|')) {
        let parts: Vec<&str> = line.split('`').collect();
        for i in 1..parts.len().saturating_sub(1) {
            if parts[i] != CHANGE_ARROW {
                continue;
            }
            let (Some(from), Some(to)) = (major_of(parts[i - 1]), major_of(parts[i + 1])) else { return None };
            if from != to {
                return Some(true);
            }
            any = true;
        }
    }
    any.then_some(false)
}

/// Decides a Renovate PR from `gh pr view --json body,isDraft,headRefOid,statusCheckRollup,reviews`.
pub fn renovate_verdict(view: &Value, me: &str) -> RenovateVerdict {
    let head = view["headRefOid"].as_str().unwrap_or_default();
    let reviewed = view["reviews"].as_array().into_iter().flatten().any(|r| r["author"]["login"] == me && r["commit"]["oid"] == head);
    if view["isDraft"] == true || reviewed {
        return RenovateVerdict::Skip;
    }
    match jumps_major(view["body"].as_str().unwrap_or_default()) {
        Some(true) => return RenovateVerdict::Major,
        None => return RenovateVerdict::Unknown,
        Some(false) => {}
    }
    let checks = view["statusCheckRollup"].as_array().map(Vec::as_slice).unwrap_or_default();
    let failed: Vec<String> = checks
        .iter()
        .filter(|c| FAILED_CONCLUSIONS.contains(&c["conclusion"].as_str().unwrap_or_default()) || matches!(c["state"].as_str(), Some("FAILURE" | "ERROR")))
        .map(|c| c["name"].as_str().or(c["context"].as_str()).unwrap_or_default().to_string())
        .collect();
    if !failed.is_empty() {
        return RenovateVerdict::Failed(failed);
    }
    let passed = |c: &Value| PASSED_CONCLUSIONS.contains(&c["conclusion"].as_str().unwrap_or_default()) || c["state"] == "SUCCESS";
    if checks.is_empty() || !checks.iter().all(passed) {
        return RenovateVerdict::Pending;
    }
    RenovateVerdict::Approve
}

/// What the app does next with a Renovate PR.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RenovateStep {
    Approve,
    /// Have a session find out why the checks (named) failed.
    Diagnose(Vec<String>),
    /// Nothing the app can do: the user's, for this reason.
    Stuck(String),
    Wait,
}

/// What the app has done about a PR before (`renovate_prs`): `state` is
/// `diagnosing`, `rebased` or `stuck`, at `head`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RenovateRecord {
    pub state: String,
    pub head: String,
}

/// How long a Renovate PR may stay open before it is the user's to look at.
pub const RENOVATE_STALE_SECS: i64 = 3 * 24 * 3600;
const SECS_PER_DAY: i64 = 24 * 3600;

/// The next step for a PR whose `verdict` is given, `head` is its latest
/// commit and `age_secs` how long it has been open.
pub fn renovate_step(verdict: &RenovateVerdict, record: Option<&RenovateRecord>, head: &str, age_secs: i64) -> RenovateStep {
    match verdict {
        RenovateVerdict::Approve => return RenovateStep::Approve,
        RenovateVerdict::Major => return RenovateStep::Stuck("メジャーアップデートを含みます".into()),
        RenovateVerdict::Unknown => return RenovateStep::Stuck("更新内容を読み取れません（ダイジェストか、本文が切れています）".into()),
        _ => {}
    }
    if age_secs >= RENOVATE_STALE_SECS {
        return RenovateStep::Stuck(format!("{}日以上マージされていません", age_secs / SECS_PER_DAY));
    }
    let RenovateVerdict::Failed(names) = verdict else { return RenovateStep::Wait };
    match record {
        Some(r) if r.state == "rebased" && r.head != head => RenovateStep::Stuck(format!("rebase のあとも CI が失敗しています（{}）", names.join("・"))),
        Some(r) if r.head == head => RenovateStep::Wait,
        _ => RenovateStep::Diagnose(names.clone()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;


    fn renovate_view(change: &str, checks: serde_json::Value) -> serde_json::Value {
        let body = format!("This PR contains the following updates:\n\n| Package | Change |\n|---|---|\n| [pkg](https://x) | [{change}](https://d) |\n");
        serde_json::json!({"body": body, "isDraft": false, "headRefOid": "abc", "statusCheckRollup": checks, "reviews": []})
    }
    fn passing() -> serde_json::Value {
        serde_json::json!([{"name": "build", "status": "COMPLETED", "conclusion": "SUCCESS"}, {"name": "optional", "status": "COMPLETED", "conclusion": "SKIPPED"}, {"context": "legacy", "state": "SUCCESS"}])
    }

    #[test]
    fn a_renovate_pr_whose_checks_all_passed_and_is_not_a_major_update_is_approved() {
        assert_eq!(renovate_verdict(&renovate_view("`6.13.0` → `6.14.0`", passing()), "me"), RenovateVerdict::Approve);
        assert_eq!(renovate_verdict(&renovate_view("`v3` → `v3.1.0`", passing()), "me"), RenovateVerdict::Approve);
    }

    #[test]
    fn a_major_update_is_left_to_the_user_whatever_the_checks_say() {
        assert_eq!(renovate_verdict(&renovate_view("`6.13.0` → `7.1.0`", passing()), "me"), RenovateVerdict::Major);
        assert_eq!(renovate_verdict(&renovate_view("`v3` → `v4`", passing()), "me"), RenovateVerdict::Major);
        let mixed = serde_json::json!({"body": "| a | [`1.0.0` → `1.1.0`](u) |\n| b | [`2.0.0` → `3.0.0`](u) |\n", "isDraft": false, "headRefOid": "abc", "statusCheckRollup": passing(), "reviews": []});
        assert_eq!(renovate_verdict(&mixed, "me"), RenovateVerdict::Major, "one major in a group is enough");
    }

    #[test]
    fn what_cannot_be_read_as_a_version_change_is_not_approved() {
        assert_eq!(renovate_verdict(&renovate_view("`1a2b3c4` → `5d6e7f8`", passing()), "me"), RenovateVerdict::Unknown, "a digest");
        let no_table = serde_json::json!({"body": "hello", "isDraft": false, "headRefOid": "abc", "statusCheckRollup": passing(), "reviews": []});
        assert_eq!(renovate_verdict(&no_table, "me"), RenovateVerdict::Unknown);
        let cut = serde_json::json!({"body": "> This PR body was truncated due to platform limits.\n| a | [`1.0.0` → `1.1.0`](u) |\n", "isDraft": false, "headRefOid": "abc", "statusCheckRollup": passing(), "reviews": []});
        assert_eq!(renovate_verdict(&cut, "me"), RenovateVerdict::Unknown, "a table that may be cut short");
    }

    #[test]
    fn the_checks_decide_between_waiting_and_failing() {
        let minor = "`1.0.0` → `1.1.0`";
        let running = serde_json::json!([{"name": "build", "status": "IN_PROGRESS", "conclusion": ""}, {"name": "lint", "status": "COMPLETED", "conclusion": "SUCCESS"}]);
        assert_eq!(renovate_verdict(&renovate_view(minor, running), "me"), RenovateVerdict::Pending);
        let failed = serde_json::json!([{"name": "build", "status": "COMPLETED", "conclusion": "FAILURE"}, {"context": "ci/old", "state": "ERROR"}, {"name": "lint", "status": "COMPLETED", "conclusion": "SUCCESS"}]);
        assert_eq!(renovate_verdict(&renovate_view(minor, failed), "me"), RenovateVerdict::Failed(vec!["build".into(), "ci/old".into()]));
        assert_eq!(renovate_verdict(&renovate_view(minor, serde_json::json!([])), "me"), RenovateVerdict::Pending, "no check has started yet");
    }

    #[test]
    fn a_draft_or_a_head_the_user_already_reviewed_is_not_approved_again() {
        let minor = "`1.0.0` → `1.1.0`";
        let mut draft = renovate_view(minor, passing());
        draft["isDraft"] = true.into();
        assert_eq!(renovate_verdict(&draft, "me"), RenovateVerdict::Skip);
        let mut seen = renovate_view(minor, passing());
        seen["reviews"] = serde_json::json!([{"author": {"login": "me"}, "state": "CHANGES_REQUESTED", "commit": {"oid": "abc"}}]);
        assert_eq!(renovate_verdict(&seen, "me"), RenovateVerdict::Skip);
        seen["reviews"] = serde_json::json!([{"author": {"login": "me"}, "state": "APPROVED", "commit": {"oid": "older"}}, {"author": {"login": "you"}, "state": "APPROVED", "commit": {"oid": "abc"}}]);
        assert_eq!(renovate_verdict(&seen, "me"), RenovateVerdict::Approve, "an older head, or someone else's review, does not count");
    }

    fn recorded(state: &str, head: &str) -> Option<RenovateRecord> {
        Some(RenovateRecord { state: state.into(), head: head.into() })
    }

    #[test]
    fn a_renovate_pr_goes_from_green_to_approved_and_from_red_to_a_diagnosis() {
        let failed = RenovateVerdict::Failed(vec!["build".into()]);
        assert_eq!(renovate_step(&RenovateVerdict::Approve, None, "a", 0), RenovateStep::Approve);
        assert_eq!(renovate_step(&failed, None, "a", 0), RenovateStep::Diagnose(vec!["build".into()]));
        assert_eq!(renovate_step(&failed, recorded("diagnosing", "a").as_ref(), "a", 0), RenovateStep::Wait, "the session is still looking");
        assert_eq!(renovate_step(&failed, recorded("rebased", "a").as_ref(), "a", 0), RenovateStep::Wait, "Renovate has yet to rebase");
        assert_eq!(renovate_step(&failed, recorded("stuck", "a").as_ref(), "a", 0), RenovateStep::Wait, "already the user's");
        assert_eq!(renovate_step(&failed, recorded("stuck", "a").as_ref(), "b", 0), RenovateStep::Diagnose(vec!["build".into()]), "a new commit is new information");
        assert_eq!(renovate_step(&RenovateVerdict::Pending, None, "a", 0), RenovateStep::Wait);
        assert_eq!(renovate_step(&RenovateVerdict::Skip, None, "a", 0), RenovateStep::Wait);
    }

    #[test]
    fn what_a_rebase_did_not_mend_or_the_app_cannot_judge_goes_to_the_user() {
        let failed = RenovateVerdict::Failed(vec!["build".into(), "lint".into()]);
        assert_eq!(renovate_step(&failed, recorded("rebased", "a").as_ref(), "b", 0), RenovateStep::Stuck("rebase のあとも CI が失敗しています（build・lint）".into()));
        assert!(matches!(renovate_step(&RenovateVerdict::Major, None, "a", 0), RenovateStep::Stuck(_)));
        assert!(matches!(renovate_step(&RenovateVerdict::Unknown, None, "a", 0), RenovateStep::Stuck(_)));
    }

    #[test]
    fn a_pr_open_for_days_is_the_users_whatever_its_state() {
        let old = 4 * 24 * 3600;
        assert_eq!(renovate_step(&RenovateVerdict::Pending, None, "a", old), RenovateStep::Stuck("4日以上マージされていません".into()));
        assert_eq!(renovate_step(&RenovateVerdict::Skip, None, "a", old), RenovateStep::Stuck("4日以上マージされていません".into()), "approved, yet not merged");
        assert_eq!(renovate_step(&RenovateVerdict::Approve, None, "a", old), RenovateStep::Approve, "green still gets its approval");
    }

    #[test]
    fn a_pr_url_gives_its_repository_and_number() {
        assert_eq!(pr_ref("https://github.com/acme/web/pull/2139"), Some(("acme/web".to_string(), 2139)));
        assert_eq!(pr_ref("https://github.com/acme/web/pull/2139/files"), Some(("acme/web".to_string(), 2139)));
        assert_eq!(pr_ref("https://github.com/acme/web/issues/3"), None);
        assert_eq!(pr_ref("https://example.com/acme/web/pull/3"), None);
        assert_eq!(pr_ref("https://github.com/acme/web/pull/x"), None);
    }

    #[test]
    fn a_review_is_done_once_the_user_submits_one_or_the_pr_closes() {
        let view = |state: &str, reviews: serde_json::Value| serde_json::json!({"state": state, "reviews": reviews});
        let mine = serde_json::json!([
            {"author": {"login": "me"}, "submittedAt": "2026-10-05T10:00:00Z", "state": "COMMENTED"},
            {"author": {"login": "me"}, "submittedAt": "2026-10-05T10:05:00Z", "state": "CHANGES_REQUESTED"}
        ]);
        assert_eq!(review_outcome(&view("OPEN", mine.clone()), "me", "2026-10-05T09:00:00Z"), Some(ReviewOutcome::Submitted("CHANGES_REQUESTED".into())), "the last one says how it went in");
        assert_eq!(review_outcome(&view("OPEN", mine.clone()), "me", "2026-10-05T11:00:00Z"), None, "a review from before the session is not its");
        assert_eq!(review_outcome(&view("OPEN", serde_json::json!([{"author": {"login": "you"}, "submittedAt": "2026-10-05T10:00:00Z", "state": "APPROVED"}])), "me", "2026-10-05T09:00:00Z"), None);
        assert_eq!(review_outcome(&view("MERGED", serde_json::json!([])), "me", "2026-10-05T09:00:00Z"), Some(ReviewOutcome::PrClosed));
        assert_eq!(review_outcome(&view("CLOSED", serde_json::json!([])), "me", "2026-10-05T09:00:00Z"), Some(ReviewOutcome::PrClosed));
    }

    use serde_json::json;

    #[test]
    fn query_aliases_every_url() {
        let urls = vec!["https://github.com/o/r/issues/1".to_string(), "https://github.com/o/r/pull/2".to_string()];
        let q = status_query(&urls);
        assert!(q.contains(r#"u0: resource(url: "https://github.com/o/r/issues/1")"#), "{q}");
        assert!(q.contains(r#"u1: resource(url: "https://github.com/o/r/pull/2")"#), "{q}");
        assert!(q.contains("... on PullRequest"));
    }

    #[test]
    fn parses_issue_and_pr_states() {
        let urls = vec!["https://github.com/o/r/issues/1".to_string(), "https://github.com/o/r/pull/2".to_string(), "https://github.com/o/r/pull/3".to_string()];
        let resp = json!({"data": {
            "u0": {"__typename": "Issue", "state": "CLOSED"},
            "u1": {"__typename": "PullRequest", "state": "OPEN", "isDraft": false, "reviewDecision": "REVIEW_REQUIRED", "reviewRequests": {"totalCount": 1}},
            "u2": null
        }});
        assert_eq!(
            parse_statuses(&resp, &urls),
            vec![
                ItemStatus { url: "https://github.com/o/r/issues/1".into(), state: "closed".into(), ci: None },
                ItemStatus { url: "https://github.com/o/r/pull/2".into(), state: "review_requested".into(), ci: None },
            ]
        );
    }

    fn rollup(state: &str, contexts: Value) -> Value {
        json!({"commits": {"nodes": [{"commit": {"statusCheckRollup": {"state": state, "contexts": {"nodes": contexts}}}}]}})
    }

    #[test]
    fn ci_is_the_last_commits_checks() {
        assert_eq!(ci_of(&json!({"commits": {"nodes": [{"commit": {"statusCheckRollup": null}}]}})), None, "no checks, no CI");
        assert_eq!(ci_of(&json!({})), None);
        assert_eq!(ci_of(&rollup("SUCCESS", json!([]))), Some(Ci { state: "success".into(), failed: vec![] }));
        assert_eq!(ci_of(&rollup("PENDING", json!([]))), Some(Ci { state: "pending".into(), failed: vec![] }));
        assert_eq!(ci_of(&rollup("EXPECTED", json!([]))).unwrap().state, "pending");
        let failing = rollup(
            "FAILURE",
            json!([
                {"__typename": "CheckRun", "name": "test-api", "conclusion": "FAILURE", "status": "COMPLETED"},
                {"__typename": "CheckRun", "name": "lint", "conclusion": "SUCCESS", "status": "COMPLETED"},
                {"__typename": "CheckRun", "name": "e2e", "conclusion": "TIMED_OUT", "status": "COMPLETED"},
                {"__typename": "CheckRun", "name": "build", "conclusion": null, "status": "IN_PROGRESS"},
                {"__typename": "StatusContext", "context": "ci/circleci", "state": "ERROR"},
                {"__typename": "StatusContext", "context": "netlify", "state": "SUCCESS"}
            ]),
        );
        assert_eq!(ci_of(&failing), Some(Ci { state: "failure".into(), failed: vec!["test-api".into(), "e2e".into(), "ci/circleci".into()] }));
        assert_eq!(ci_of(&rollup("ERROR", json!([]))).unwrap().state, "failure");
    }

    #[test]
    fn statuses_carry_a_prs_ci() {
        let urls = vec!["https://github.com/o/r/pull/2".to_string()];
        let mut node = rollup("FAILURE", json!([{"__typename": "CheckRun", "name": "test", "conclusion": "FAILURE"}]));
        node["__typename"] = json!("PullRequest");
        node["state"] = json!("OPEN");
        node["reviewDecision"] = json!("CHANGES_REQUESTED");
        let got = parse_statuses(&json!({"data": {"u0": node}}), &urls);
        assert_eq!(got, vec![ItemStatus { url: urls[0].clone(), state: "changes_requested".into(), ci: Some(Ci { state: "failure".into(), failed: vec!["test".into()] }) }]);
        assert!(status_query(&urls).contains("statusCheckRollup"));
    }

    #[test]
    fn checks_say_how_each_went() {
        let pr = rollup(
            "PENDING",
            json!([
                {"__typename": "CheckRun", "name": "lint", "conclusion": "SUCCESS", "status": "COMPLETED"},
                {"__typename": "CheckRun", "name": "e2e", "conclusion": "TIMED_OUT", "status": "COMPLETED"},
                {"__typename": "CheckRun", "name": "build", "conclusion": null, "status": "IN_PROGRESS"},
                {"__typename": "CheckRun", "name": "deploy", "conclusion": "SKIPPED", "status": "COMPLETED"},
                {"__typename": "StatusContext", "context": "ci/circleci", "state": "PENDING"},
                {"__typename": "StatusContext", "context": "netlify", "state": "SUCCESS"}
            ]),
        );
        let check = |name: &str, state: &str| Check { name: name.into(), state: state.into() };
        assert_eq!(checks_of(&pr), vec![check("lint", "success"), check("e2e", "failure"), check("build", "pending"), check("deploy", "skipped"), check("ci/circleci", "pending"), check("netlify", "success")]);
        assert_eq!(checks_of(&json!({})), vec![]);
    }

    #[test]
    fn my_prs_have_their_stage_ci_and_reviews() {
        let mut pr = rollup("SUCCESS", json!([{"__typename": "CheckRun", "name": "lint", "conclusion": "SUCCESS", "status": "COMPLETED"}]));
        for (k, v) in [
            ("number", json!(5)), ("title", json!("Fix")), ("url", json!("https://github.com/o/a/pull/5")), ("isDraft", json!(false)),
            ("updatedAt", json!("2026-10-08T10:00:00Z")), ("state", json!("OPEN")), ("reviewDecision", json!("REVIEW_REQUIRED")),
            ("repository", json!({"nameWithOwner": "o/a"})),
            ("reviewRequests", json!({"totalCount": 2, "nodes": [{"requestedReviewer": {"login": "alice"}}, {"requestedReviewer": {"slug": "web"}}]})),
            ("latestReviews", json!({"nodes": [{"author": {"login": "bob"}, "state": "COMMENTED"}, {"author": {"login": "alice"}, "state": "CHANGES_REQUESTED"}]})),
        ] {
            pr[k] = v;
        }
        let resp = json!({"data": {"search": {"nodes": [pr, {}]}}});
        let review = |who: &str, state: &str| Review { who: who.into(), state: state.into() };
        assert_eq!(parse_my_prs(&resp), vec![MyPr {
            repo: "o/a".into(), number: 5, title: "Fix".into(), url: "https://github.com/o/a/pull/5".into(), is_draft: false,
            updated_at: "2026-10-08T10:00:00Z".into(), stage: "review_requested".into(),
            ci: Some(Ci { state: "success".into(), failed: vec![] }),
            checks: vec![Check { name: "lint".into(), state: "success".into() }],
            reviews: vec![review("alice", "requested"), review("web", "requested"), review("bob", "commented")],
        }], "asked again after a review, alice is asked; an empty node is skipped");
        assert!(MY_PRS_QUERY.contains("author:@me") && MY_PRS_QUERY.contains("is:open") && MY_PRS_QUERY.contains("archived:false"));
    }
}
