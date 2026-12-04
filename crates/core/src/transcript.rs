//! What a session is doing now, read from its messages: the JSONL
//! transcript of a local session, or the events of a cloud one. Both hold
//! `{"type": "assistant", "message": {…}}` entries in the Messages API shape.

use serde_json::Value;

/// Characters kept of what a session asks (a list's one line).
pub const QUESTION_MAX_CHARS: usize = 200;
const ASK_TOOL: &str = "AskUserQuestion";

/// What a session waiting for a reply asks, in one line: the questions of
/// its last AskUserQuestion, or else (when a message came after it) the first
/// line of its last message. Entries oldest first.
pub fn question<'a>(entries: impl IntoIterator<Item = &'a Value>) -> Option<String> {
    let mut asked = None;
    for e in entries.into_iter().filter(|e| e["type"] == "assistant") {
        for block in e["message"]["content"].as_array().into_iter().flatten() {
            match block["type"].as_str() {
                Some("text") => {
                    if let Some(line) = block["text"].as_str().and_then(|t| t.lines().map(str::trim).find(|l| !l.is_empty())) {
                        asked = Some(line.to_string());
                    }
                }
                Some("tool_use") if block["name"] == ASK_TOOL => {
                    let questions: Vec<&str> = block["input"]["questions"].as_array().into_iter().flatten().filter_map(|q| q["question"].as_str()).collect();
                    if !questions.is_empty() {
                        asked = Some(questions.join(" / "));
                    }
                }
                _ => {}
            }
        }
    }
    asked.map(|q| q.chars().take(QUESTION_MAX_CHARS).collect())
}

/// Characters kept of a session's last reply (a card's two lines).
pub const LAST_MAX_CHARS: usize = 280;

/// What a session's card shows of where it is: its last reply (in one line),
/// the model answering, and how full its context is (tokens, as of its last turn).
#[derive(Debug, Clone, Default, PartialEq, Eq, serde::Serialize)]
pub struct Peek {
    pub last: Option<String>,
    pub model: Option<String>,
    pub context_tokens: Option<u64>,
}

/// The peek of a session from its entries, oldest first.
pub fn peek(entries: &[Value]) -> Peek {
    let replies: Vec<&Value> = entries.iter().filter(|e| e["type"] == "assistant").collect();
    let last = replies.iter().rev().find_map(|e| {
        let text: Vec<&str> = e["message"]["content"].as_array().into_iter().flatten().filter(|b| b["type"] == "text").filter_map(|b| b["text"].as_str()).collect();
        let line = text.join(" ").split_whitespace().collect::<Vec<_>>().join(" ");
        (!line.is_empty()).then(|| line.chars().take(LAST_MAX_CHARS).collect())
    });
    let model = replies.iter().rev().find_map(|e| e["message"]["model"].as_str().map(String::from));
    let context_tokens = replies.last().map(|e| &e["message"]["usage"]).filter(|u| u.is_object()).map(|u| {
        ["input_tokens", "cache_read_input_tokens", "cache_creation_input_tokens", "output_tokens"].iter().map(|k| u[k].as_u64().unwrap_or(0)).sum()
    });
    Peek { last, model, context_tokens }
}

/// Characters of one message a digest keeps.
const DIGEST_LINE_CHARS: usize = 300;
/// Characters of a session's latest messages a summary is made from.
pub const SUMMARY_SOURCE_CHARS: usize = 6000;

/// A session's latest messages as lines, newest last, within `max_chars`:
/// what was asked (依頼), what Claude said, and the tools it used (操作).
pub fn digest(entries: &[Value], max_chars: usize) -> String {
    let clip = |t: &str| t.split_whitespace().collect::<Vec<_>>().join(" ").chars().take(DIGEST_LINE_CHARS).collect::<String>();
    let mut lines = Vec::new();
    for e in entries {
        let content = &e["message"]["content"];
        match e["type"].as_str() {
            Some("user") => {
                let asked = content.as_str().map(String::from).unwrap_or_else(|| content.as_array().into_iter().flatten().filter(|b| b["type"] == "text").filter_map(|b| b["text"].as_str()).collect::<Vec<_>>().join(" "));
                if !asked.trim().is_empty() {
                    lines.push(format!("依頼: {}", clip(&asked)));
                }
            }
            Some("assistant") => {
                for b in content.as_array().into_iter().flatten() {
                    match b["type"].as_str() {
                        Some("text") => {
                            if let Some(t) = b["text"].as_str().filter(|t| !t.trim().is_empty()) {
                                lines.push(format!("Claude: {}", clip(t)));
                            }
                        }
                        Some("tool_use") => lines.push(format!("操作: {}", b["name"].as_str().unwrap_or("?"))),
                        _ => {}
                    }
                }
            }
            _ => {}
        }
    }
    let mut kept = Vec::new();
    let mut used = 0;
    for line in lines.iter().rev() {
        let size = line.chars().count() + usize::from(!kept.is_empty());
        if used + size > max_chars {
            break;
        }
        used += size;
        kept.push(line.as_str());
    }
    kept.reverse();
    kept.join("\n")
}

/// The ask for a one-line summary of where a session stands, from its digest.
pub fn summary_prompt(digest: &str) -> String {
    format!(
        "次は、Claude Code のセッションの最近のやり取りです（古い順、最後が最新）。\n\
         このセッションが「いま何をしていて、どこまで進んだか」を、日本語の1文（40字以内）で要約してください。\n\
         - 主語は省き、「〜を実装中。テストは通過」「〜の方針を確認待ち」のように書く\n\
         - 前置き、引用符、絵文字、Markdown は付けない。要約の文だけを返す\n\n\
         <messages>\n{digest}\n</messages>"
    )
}

/// Characters kept of what a session said last: its end, where a question is.
pub const LAST_WORDS_MAX_CHARS: usize = 1000;

/// What a session said last, in one line: the text of its last message
/// (a question asked in words, and the choices it lists), the end kept when
/// it is long. Entries oldest first.
pub fn last_words<'a>(entries: impl IntoIterator<Item = &'a Value>) -> Option<String> {
    let text = entries
        .into_iter()
        .filter(|e| e["type"] == "assistant")
        .filter_map(|e| {
            let texts: Vec<&str> = e["message"]["content"].as_array()?.iter().filter(|b| b["type"] == "text").filter_map(|b| b["text"].as_str()).collect();
            (!texts.is_empty()).then(|| texts.join("\n"))
        })
        .last()?;
    let line = text.lines().map(str::trim).filter(|l| !l.is_empty()).collect::<Vec<_>>().join(" ");
    let n = line.chars().count();
    Some(if n > LAST_WORDS_MAX_CHARS { format!("…{}", line.chars().skip(n - LAST_WORDS_MAX_CHARS).collect::<String>()) } else { line })
}

/// The line before a Cloud review's result, which the app submits to GitHub.
pub const REVIEW_MARKER: &str = "REVIEW_JSON";
const JSON_FENCE: &str = "```json";
/// What GitHub takes as a review's `event`.
const REVIEW_EVENTS: [&str; 3] = ["APPROVE", "REQUEST_CHANGES", "COMMENT"];

fn right() -> String {
    "RIGHT".into()
}

/// A review a Cloud session worked out, to submit with `gh api`.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct ReviewDraft {
    pub event: String,
    pub body: String,
    #[serde(default)]
    pub comments: Vec<DraftComment>,
}

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct DraftComment {
    pub path: String,
    pub line: u64,
    /// RIGHT (the new code) unless it says LEFT.
    #[serde(default = "right")]
    pub side: String,
    pub body: String,
}

impl ReviewDraft {
    /// The body of `POST /repos/{owner}/{repo}/pulls/{n}/reviews`.
    pub fn api_body(&self) -> Value {
        serde_json::to_value(self).expect("a draft serializes")
    }
}

/// The text of the last assistant message among `entries` (oldest first).
fn last_assistant_text<'a>(entries: impl IntoIterator<Item = &'a Value>) -> Option<String> {
    entries
        .into_iter()
        .filter(|e| e["type"] == "assistant")
        .filter_map(|e| {
            let texts: Vec<&str> = e["message"]["content"].as_array()?.iter().filter(|b| b["type"] == "text").filter_map(|b| b["text"].as_str()).collect();
            (!texts.is_empty()).then(|| texts.join("\n"))
        })
        .last()
}

/// The JSON block after the last `marker` line in `text`.
fn json_after<T: serde::de::DeserializeOwned>(text: &str, marker: &str) -> Option<T> {
    let after = &text[text.rfind(marker)? + marker.len()..];
    let block = &after[after.find(JSON_FENCE)? + JSON_FENCE.len()..];
    // A string in the block may hold code fences of its own, so read one JSON value rather than up to the next fence.
    serde_json::Deserializer::from_str(block.trim_start()).into_iter().next()?.ok()
}

/// The review a session handed back: the JSON block after `REVIEW_MARKER` in
/// its last message, when it is complete and its event is one GitHub takes.
/// Entries oldest first.
pub fn review_draft<'a>(entries: impl IntoIterator<Item = &'a Value>) -> Option<ReviewDraft> {
    let draft: ReviewDraft = json_after(&last_assistant_text(entries)?, REVIEW_MARKER)?;
    REVIEW_EVENTS.contains(&draft.event.as_str()).then_some(draft)
}

pub const DIAGNOSIS_MARKER: &str = "DIAGNOSIS_JSON";
const DIAGNOSIS_ACTIONS: [&str; 3] = ["rebase", "fix", "human"];

/// What a session found wrong with a Renovate PR's CI.
#[derive(Debug, Clone, PartialEq, Eq, serde::Deserialize)]
pub struct Diagnosis {
    /// `rebase` (Renovate's own rebase mends it), `fix` (the code needs a change) or `human`.
    pub action: String,
    pub reason: String,
    /// For `fix`: what to change.
    #[serde(default)]
    pub fix: String,
}

/// The diagnosis a session handed back: the JSON block after
/// `DIAGNOSIS_MARKER` in its last message, with an action it knows.
pub fn diagnosis<'a>(entries: impl IntoIterator<Item = &'a Value>) -> Option<Diagnosis> {
    let d: Diagnosis = json_after(&last_assistant_text(entries)?, DIAGNOSIS_MARKER)?;
    DIAGNOSIS_ACTIONS.contains(&d.action.as_str()).then_some(d)
}

const ARTIFACT_PAGES: [&str; 2] = ["https://claude.ai/artifact/", "https://claude.ai/code/artifact/"];
/// How the Artifact tool reports a publish: "Published <file> at <url> (…".
const PUBLISHED: &str = "Published ";
const PUBLISHED_AT: &str = " at ";
/// How it reports one made from an Artifact type, and a later write to one.
const MADE_AT: [&str; 2] = ["Created a new Artifact at ", "Updated the Artifact at "];
/// The Docs connector's ack for a new doc: `"artifactUrl":"<url>"`.
const DOC_BORN: &str = "artifactUrl";
/// An artifact or a doc a session made, as its record tells it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Found {
    pub url: String,
    /// A published artifact's file name, without its extension.
    pub title: Option<String>,
    pub kind: crate::ArtifactKind,
}

/// The tools whose results tell what a session made: the Artifact tool, and
/// the Docs connector's writes (its reads name docs too, made by anyone).
const ARTIFACT_TOOL: &str = "Artifact";
const DOCS_WRITES: [&str; 3] = ["Claude_Docs__create", "Claude_Docs__batch", "Claude_Docs__update"];

fn makes_artifacts(tool: &str) -> bool {
    tool == ARTIFACT_TOOL || DOCS_WRITES.iter().any(|w| tool.ends_with(w))
}

/// The skill that writes explanations as HTML files, called as a tool or
/// typed as /html.
const HTML_SKILL: &str = "html";
const HTML_TYPED: &str = "<command-name>/html</command-name>";

/// A document as the html skill names it, `{yyyymmdd}-{what}.html` (a page
/// of an app, index.html, is not one).
fn html_document(path: &str, content: &str) -> Option<Found> {
    let stem = path.rsplit('/').next()?.strip_suffix(".html")?;
    let (date, rest) = stem.split_at_checked(8)?;
    (date.bytes().all(|b| b.is_ascii_digit()) && rest.len() > 1 && rest.starts_with('-'))
        .then(|| Found { url: path.into(), title: page_title(content).or_else(|| Some(stem.into())), kind: crate::ArtifactKind::File })
}

/// The entities a page's title is likely to hold, as they read.
const TITLE_ENTITIES: [(&str, &str); 5] = [("&lt;", "<"), ("&gt;", ">"), ("&quot;", "\""), ("&#39;", "'"), ("&amp;", "&")];

/// A page's own name, its `<title>`, in one line.
fn page_title(html: &str) -> Option<String> {
    let open = html.find("<title")?;
    let start = open + html[open..].find('>')? + 1;
    let raw = &html[start..start + html[start..].find("</title>")?];
    let title = TITLE_ENTITIES.iter().fold(raw.split_whitespace().collect::<Vec<_>>().join(" "), |t, (e, c)| t.replace(e, c));
    (!title.is_empty()).then_some(title)
}

/// Every artifact a session published and every doc it made, as those
/// tools' results tell (a result whose call is not among the entries is
/// left out), and the documents it wrote once it used the html skill, once
/// each (a new version is the same one), in the order made. What other
/// tools show (a page read, code holding such a line) is not them.
pub fn artifacts(entries: &[Value]) -> Vec<Found> {
    let mut tools = std::collections::HashMap::new();
    let mut found = Vec::new();
    let mut html = false;
    for e in entries {
        html |= e["type"] == "user" && e["message"]["content"].as_str().is_some_and(|t| t.contains(HTML_TYPED));
        for block in e["message"]["content"].as_array().into_iter().flatten() {
            match block["type"].as_str() {
                Some("tool_use") => {
                    let name = block["name"].as_str().unwrap_or_default();
                    if let Some(id) = block["id"].as_str() {
                        tools.insert(id, name);
                    }
                    html |= name == "Skill" && block["input"]["skill"] == HTML_SKILL;
                    if html && name == "Write" {
                        found.extend(block["input"]["file_path"].as_str().and_then(|path| html_document(path, block["input"]["content"].as_str().unwrap_or_default())));
                    }
                }
                Some("tool_result") if block["tool_use_id"].as_str().and_then(|id| tools.get(id)).is_some_and(|t| makes_artifacts(t)) => {
                    found.extend(made_in(&result_text(block)));
                }
                _ => {}
            }
        }
    }
    let mut seen = std::collections::HashSet::new();
    found.into_iter().filter(|f| seen.insert(f.url.clone())).collect()
}

/// A tool result's text: its content, or its text blocks.
fn result_text(block: &Value) -> String {
    match &block["content"] {
        Value::String(s) => s.clone(),
        v => v.as_array().into_iter().flatten().filter_map(|b| b["text"].as_str()).collect::<Vec<_>>().join("\n"),
    }
}

/// What one result of those tools tells made, in its order.
fn made_in(text: &str) -> Vec<Found> {
    let mut found: Vec<(usize, Found)> = Vec::new();
    for (i, _) in text.match_indices(PUBLISHED) {
        let line = until_line_end(&text[i + PUBLISHED.len()..]);
        let Some(j) = line.find(PUBLISHED_AT) else { continue };
        let Some(url) = artifact_at(&line[j + PUBLISHED_AT.len()..]) else { continue };
        // The page's own title while its file is there, else the file's name.
        let path = line[..j].trim();
        let file = path.rsplit('/').next().unwrap_or_default();
        let stem = file.rsplit_once('.').map_or(file, |(stem, _)| stem).trim();
        let title = std::fs::read_to_string(path).ok().and_then(|t| page_title(&t)).or_else(|| (!stem.is_empty()).then(|| stem.to_string()));
        found.push((i, Found { url, title, kind: crate::ArtifactKind::Artifact }));
    }
    for made in MADE_AT {
        for (i, _) in text.match_indices(made) {
            if let Some(url) = artifact_at(&text[i + made.len()..]) {
                found.push((i, Found { url, title: None, kind: crate::ArtifactKind::Artifact }));
            }
        }
    }
    for (i, _) in text.match_indices(DOC_BORN) {
        if let Some(url) = artifact_at(text[i + DOC_BORN.len()..].trim_start_matches(['\\', '"', ':'])) {
            found.push((i, Found { url, title: None, kind: crate::ArtifactKind::Doc }));
        }
    }
    found.sort_by_key(|(i, _)| *i);
    found.into_iter().map(|(_, f)| f).collect()
}

/// Up to the end of the line, also where the line is a JSON string's.
fn until_line_end(s: &str) -> &str {
    &s[..s.find(['\n', '"', '\\']).unwrap_or(s.len())]
}

/// Where a link ends in text: a space, a quote, a bracket, an escape.
const LINK_END: &[char] = &['"', '\'', '`', '(', ')', '<', '>', '[', ']', '\\', ','];

/// The artifact link `s` starts with. Its last part is `[<title>-]<id>`, the
/// title in any letters; the id is letters and digits, so what follows it
/// (a "。") is left out.
fn artifact_at(s: &str) -> Option<String> {
    let page = ARTIFACT_PAGES.iter().find(|p| s.starts_with(**p))?;
    let rest = &s[page.len()..];
    let end = rest.find(|c: char| c.is_whitespace() || LINK_END.contains(&c)).unwrap_or(rest.len());
    let id = rest[..end].trim_end_matches(|c: char| !c.is_ascii_alphanumeric());
    (!id.is_empty()).then(|| format!("{page}{id}"))
}

/// Entries of a JSONL transcript. The first line may be cut off when only
/// the tail of the file was read, and is skipped when it does not parse.
pub fn parse_jsonl(text: &str) -> Vec<Value> {
    text.lines().filter_map(|l| serde_json::from_str(l).ok()).collect()
}

/// Entries of a cloud session's events page, which lists newest first.
pub fn from_events(events: &Value) -> Vec<Value> {
    let mut entries: Vec<Value> = events["data"].as_array().into_iter().flatten().map(|e| e["payload"].clone()).collect();
    entries.reverse();
    entries
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn assistant(content: Value, usage: Value) -> Value {
        json!({"type": "assistant", "message": {"model": "claude-opus-5-5", "content": content, "usage": usage}})
    }

    fn said(text: &str) -> Value {
        assistant(json!([{"type": "text", "text": text}]), json!({}))
    }

    #[test]
    fn a_review_draft_is_the_json_block_after_the_marker_in_the_last_message() {
        let entries = [
            said("REVIEW_JSON\n```json\n{\"event\": \"APPROVE\", \"body\": \"古い\", \"comments\": []}\n```"),
            said("指摘をまとめました。\n\nREVIEW_JSON\n```json\n{\"event\": \"REQUEST_CHANGES\", \"body\": \"直してください\", \"comments\": [{\"path\": \"a.rs\", \"line\": 3, \"body\": \"ここ\"}, {\"path\": \"b.rs\", \"line\": 9, \"side\": \"LEFT\", \"body\": \"そこ\"}]}\n```\n以上です。"),
        ];
        let d = review_draft(&entries).unwrap();
        assert_eq!(d.event, "REQUEST_CHANGES");
        assert_eq!(d.body, "直してください");
        assert_eq!(d.comments.len(), 2);
        assert_eq!(d.comments[0].side, "RIGHT", "the side defaults to the new code");
        assert_eq!(d.comments[1].side, "LEFT");
        assert_eq!(
            d.api_body(),
            json!({"event": "REQUEST_CHANGES", "body": "直してください", "comments": [
                {"path": "a.rs", "line": 3, "side": "RIGHT", "body": "ここ"},
                {"path": "b.rs", "line": 9, "side": "LEFT", "body": "そこ"},
            ]})
        );
    }

    #[test]
    fn a_code_fence_inside_the_body_does_not_end_the_json_block() {
        let text = "REVIEW_JSON\n```json\n{\"event\": \"COMMENT\", \"body\": \"エラー:\\n```\\nTS2305\\n```\\n以上\", \"comments\": []}\n```\n補足";
        let d = review_draft(&[said(text)]).unwrap();
        assert_eq!(d.body, "エラー:\n```\nTS2305\n```\n以上");
    }

    #[test]
    fn a_diagnosis_is_read_from_the_last_message_and_needs_a_known_action() {
        let text = "調べました。\nDIAGNOSIS_JSON\n```json\n{\"action\": \"fix\", \"reason\": \"型が変わった\", \"fix\": \"a.ts の型を直す\"}\n```";
        assert_eq!(diagnosis(&[said(text)]), Some(Diagnosis { action: "fix".into(), reason: "型が変わった".into(), fix: "a.ts の型を直す".into() }));
        let rebase = "DIAGNOSIS_JSON\n```json\n{\"action\": \"rebase\", \"reason\": \"base で直った\"}\n```";
        assert_eq!(diagnosis(&[said(rebase)]).map(|d| (d.action, d.fix)), Some(("rebase".into(), String::new())));
        assert_eq!(diagnosis(&[said("DIAGNOSIS_JSON\n```json\n{\"action\": \"merge\", \"reason\": \"\"}\n```")]), None);
        assert_eq!(diagnosis(&[said("まだ調べています")]), None);
    }

    #[test]
    fn what_is_not_a_complete_review_is_not_a_draft() {
        assert_eq!(review_draft(&[said("まだ読んでいます")]), None);
        assert_eq!(review_draft(&[said("REVIEW_JSON\n```json\n{\"event\": \"MERGE\", \"body\": \"\", \"comments\": []}\n```")]), None, "an event GitHub does not take");
        assert_eq!(review_draft(&[said("REVIEW_JSON\n```json\n{not json}\n```")]), None);
        assert_eq!(review_draft(&[said("REVIEW_JSON\n```json\n{\"event\": \"COMMENT\", \"body\": \"\"")]), None, "a block left open");
        assert_eq!(review_draft(&[said("REVIEW_JSON ```json {\"event\": \"COMMENT\", \"body\": \"x\", \"comments\": []} ```"), said("追記します")]), None, "only the last message counts");
    }

    #[test]
    fn a_peek_is_the_last_reply_its_model_and_the_context_it_fills() {
        let entries = [
            assistant(json!([{"type": "text", "text": "前の返事"}]), json!({"input_tokens": 10, "cache_read_input_tokens": 100, "cache_creation_input_tokens": 5, "output_tokens": 7})),
            json!({"type": "user", "message": {"content": "続けて"}}),
            assistant(
                json!([{"type": "text", "text": "\n  テストが通りました。\nPR を作ります。"}, {"type": "tool_use", "name": "Bash", "input": {}}]),
                json!({"input_tokens": 3, "cache_read_input_tokens": 80_000, "cache_creation_input_tokens": 2_000, "output_tokens": 40}),
            ),
            assistant(json!([{"type": "tool_use", "name": "Bash", "input": {}}]), json!({"input_tokens": 1, "cache_read_input_tokens": 82_100, "cache_creation_input_tokens": 0, "output_tokens": 9})),
        ];
        let p = peek(&entries);
        assert_eq!(p.last.as_deref(), Some("テストが通りました。 PR を作ります。"));
        assert_eq!(p.model.as_deref(), Some("claude-opus-5-5"));
        assert_eq!(p.context_tokens, Some(82_110));
    }

    #[test]
    fn the_digest_keeps_the_latest_asks_replies_and_tools_newest_last_within_its_size() {
        let entries = [
            json!({"type": "user", "message": {"content": "ログを整理して"}}),
            assistant(json!([{"type": "text", "text": "見ます。"}, {"type": "tool_use", "name": "Read", "input": {}}]), json!({})),
            json!({"type": "user", "message": {"content": [{"type": "tool_result", "content": "…"}]}}),
            assistant(json!([{"type": "tool_use", "name": "Bash", "input": {}}, {"type": "text", "text": "テストが通りました。"}]), json!({})),
        ];
        assert_eq!(digest(&entries, 1000), "依頼: ログを整理して\nClaude: 見ます。\n操作: Read\n操作: Bash\nClaude: テストが通りました。");
        assert_eq!(digest(&entries, 30), "操作: Bash\nClaude: テストが通りました。");
    }

    #[test]
    fn nothing_said_yet_peeks_nothing() {
        assert_eq!(peek(&[json!({"type": "user", "message": {"content": "やって"}})]), Peek::default());
    }

    #[test]
    fn jsonl_skips_a_cut_first_line_and_blank_lines() {
        let v = parse_jsonl("e\": 1}\n{\"type\": \"user\"}\n\n{\"type\": \"assistant\"}\n");
        assert_eq!(v, [json!({"type": "user"}), json!({"type": "assistant"})]);
    }

    #[test]
    fn the_question_is_what_ask_user_question_asks() {
        let entries = [
            assistant(json!([{"type": "text", "text": "調べました。"}]), json!({})),
            assistant(
                json!([{"type": "tool_use", "name": "AskUserQuestion", "input": {"questions": [
                    {"question": "どちらの方式にしますか？", "header": "方式", "options": []},
                    {"question": "テストも書きますか？", "header": "テスト", "options": []}
                ]}}]),
                json!({}),
            ),
        ];
        assert_eq!(question(&entries).as_deref(), Some("どちらの方式にしますか？ / テストも書きますか？"));
    }

    #[test]
    fn without_a_question_it_is_the_last_messages_first_line() {
        let entries = [
            assistant(json!([{"type": "tool_use", "name": "AskUserQuestion", "input": {"questions": [{"question": "前の質問"}]}}]), json!({})),
            assistant(json!([{"type": "text", "text": "\n実装しました。PR を作りますか？\n詳細は下に。"}]), json!({})),
        ];
        assert_eq!(question(&entries).as_deref(), Some("実装しました。PR を作りますか？"));
        assert_eq!(question(&[]), None);
    }

    #[test]
    fn a_long_question_is_cut() {
        let long = "あ".repeat(QUESTION_MAX_CHARS + 50);
        let entries = [assistant(json!([{"type": "text", "text": long}]), json!({}))];
        assert_eq!(question(&entries).unwrap().chars().count(), QUESTION_MAX_CHARS);
    }

    #[test]
    fn last_words_are_the_whole_last_message_in_one_line() {
        let entries = [
            assistant(json!([{"type": "text", "text": "前の発言"}]), json!({})),
            assistant(json!([{"type": "text", "text": "調べ終わりました。\n\n1 問目です。\n- 案1: DDL を渡す\n- 案2: 自作する\nどちらにしますか？"}]), json!({})),
            assistant(json!([{"type": "tool_use", "name": "Bash", "input": {}}]), json!({})),
        ];
        assert_eq!(last_words(&entries).as_deref(), Some("調べ終わりました。 1 問目です。 - 案1: DDL を渡す - 案2: 自作する どちらにしますか？"));
        assert_eq!(last_words(&[]), None);
    }

    #[test]
    fn long_last_words_keep_their_end_where_the_question_is() {
        let long = format!("{}どちらにしますか？", "あ".repeat(LAST_WORDS_MAX_CHARS));
        let entries = [assistant(json!([{"type": "text", "text": long}]), json!({}))];
        let said = last_words(&entries).unwrap();
        assert!(said.starts_with('…') && said.ends_with("どちらにしますか？"), "{said}");
        assert_eq!(said.chars().count(), LAST_WORDS_MAX_CHARS + 1);
    }

    /// A tool called (by id) and what it gave back.
    fn tool(id: &str, name: &str, result: Value) -> [Value; 2] {
        [
            assistant(json!([{"type": "tool_use", "id": id, "name": name, "input": {}}]), json!({})),
            json!({"type": "user", "message": {"content": [{"type": "tool_result", "tool_use_id": id, "content": result}]}}),
        ]
    }

    #[test]
    fn every_artifact_and_doc_a_session_made_is_found_once() {
        let doc = json!([{"type": "text", "text": "{\"frame\":{\"artifactUrl\":\"https://claude.ai/code/artifact/00000000-aaaa\"}}"}]);
        let entries: Vec<Value> = [
            vec![json!({"type": "user", "message": {"content": "see https://claude.ai/artifact/abc123 in the docs"}})],
            tool("t1", "Artifact", json!("Published /tmp/work/比較表.html at https://claude.ai/artifact/AbCdEf123456 (Version 1)\n\nLive subscription")).to_vec(),
            tool("t2", "mcp__claude_ai_Claude_Docs__batch", doc).to_vec(),
            tool("t3", "Artifact", json!("Published /tmp/work/比較表.html at https://claude.ai/artifact/AbCdEf123456 (Version 2)")).to_vec(),
        ]
        .concat();
        assert_eq!(
            artifacts(&entries),
            vec![
                Found { url: "https://claude.ai/artifact/AbCdEf123456".into(), title: Some("比較表".into()), kind: crate::ArtifactKind::Artifact },
                Found { url: "https://claude.ai/code/artifact/00000000-aaaa".into(), title: None, kind: crate::ArtifactKind::Doc },
            ],
            "a link merely mentioned is not one, and a new version is the same one"
        );
        assert!(artifacts(&[]).is_empty());
    }

    #[test]
    fn an_artifact_made_from_a_type_is_found_too() {
        let entries: Vec<Value> = [
            tool("t1", "Artifact", json!("Created a new Artifact at https://claude.ai/artifact/Zz9Yy8Xx7W (version 1791448708-1c76) from the Artifact type https://claude.ai/artifact/QKN21svewx (release 1).")),
            tool("t2", "Artifact", json!("Updated the Artifact at https://claude.ai/artifact/Zz9Yy8Xx7W (Version 2, version id 1) with /tmp/a.json")),
            tool("t3", "Artifact", json!("Updated the Artifact at https://claude.ai/artifact/Older9 (Version 5, version id 1) with /tmp/b.json")),
        ]
        .concat();
        assert_eq!(
            artifacts(&entries),
            vec![
                Found { url: "https://claude.ai/artifact/Zz9Yy8Xx7W".into(), title: None, kind: crate::ArtifactKind::Artifact },
                Found { url: "https://claude.ai/artifact/Older9".into(), title: None, kind: crate::ArtifactKind::Artifact },
            ],
            "the type it is made from is not one of them"
        );
    }

    /// A file written (the Write tool) and its ack.
    fn write(id: &str, path: &str) -> [Value; 2] {
        [
            assistant(json!([{"type": "tool_use", "id": id, "name": "Write", "input": {"file_path": path, "content": "<html></html>"}}]), json!({})),
            json!({"type": "user", "message": {"content": [{"type": "tool_result", "tool_use_id": id, "content": format!("File created successfully at: {path}")}]}}),
        ]
    }

    #[test]
    fn the_html_skills_documents_are_files_made() {
        let skill = assistant(json!([{"type": "tool_use", "id": "s1", "name": "Skill", "input": {"skill": "html", "args": "OIDC を説明して"}}]), json!({}));
        let entries: Vec<Value> = [
            write("w0", "/w/20261011-before.html").to_vec(),
            vec![skill],
            write("w1", "/w/20261012-oidc-flow.html").to_vec(),
            write("w2", "/w/app/index.html").to_vec(),
            write("w3", "/w/app/20261012-notes.md").to_vec(),
            write("w4", "/w/20261012-oidc-flow.html").to_vec(),
        ]
        .concat();
        assert_eq!(
            artifacts(&entries),
            vec![Found { url: "/w/20261012-oidc-flow.html".into(), title: Some("20261012-oidc-flow".into()), kind: crate::ArtifactKind::File }],
            "only what follows the skill and is named as it names its documents ({{yyyymmdd}}-….html), once"
        );
        let typed = json!({"type": "user", "message": {"content": "<command-message>html</command-message>\n<command-name>/html</command-name>\n<command-args>CSP</command-args>"}});
        let entries: Vec<Value> = [vec![typed], write("w1", "/w/20261012-csp.html").to_vec()].concat();
        assert_eq!(artifacts(&entries).len(), 1, "the skill typed as /html counts too");
    }

    #[test]
    fn a_page_is_named_by_its_own_title_over_its_file_name() {
        let skill = assistant(json!([{"type": "tool_use", "id": "s1", "name": "Skill", "input": {"skill": "html"}}]), json!({}));
        let page = "<!doctype html><html><head><title>\n  OIDC の流れ &amp; PKCE\n</title></head></html>";
        let written = [
            assistant(json!([{"type": "tool_use", "id": "w1", "name": "Write", "input": {"file_path": "/w/20261012-oidc.html", "content": page}}]), json!({})),
            json!({"type": "user", "message": {"content": [{"type": "tool_result", "tool_use_id": "w1", "content": "File created successfully"}]}}),
        ];
        let entries: Vec<Value> = [vec![skill], written.to_vec()].concat();
        assert_eq!(artifacts(&entries)[0].title.as_deref(), Some("OIDC の流れ & PKCE"));

        // A published file is read for it, while it is there.
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("security-issues.html");
        std::fs::write(&path, "<html><head><title>セキュリティの指摘まとめ</title></head></html>").unwrap();
        let published = |path: &str| tool("p1", "Artifact", json!(format!("Published {path} at https://claude.ai/artifact/Abc1 (Version 1)")));
        assert_eq!(artifacts(&published(path.to_str().unwrap()))[0].title.as_deref(), Some("セキュリティの指摘まとめ"));
        assert_eq!(artifacts(&published("/gone/security-issues.html"))[0].title.as_deref(), Some("security-issues"), "else its file's name");
    }

    #[test]
    fn what_other_tools_show_of_artifacts_is_not_made() {
        let entries: Vec<Value> = [
            tool("t1", "Bash", json!("Published /tmp/a.html at https://claude.ai/artifact/Fake1 (Version 1)")),
            tool("t2", "Read", json!("Created a new Artifact at https://claude.ai/artifact/Fake2 (version 1)")),
            tool("t3", "mcp__claude_ai_Claude_Docs__read", json!([{"type": "text", "text": "{\"artifactUrl\":\"https://claude.ai/code/artifact/someone-else\"}"}])),
        ]
        .concat();
        assert!(artifacts(&entries).is_empty(), "a page read, or code that holds such a line, is not made by the session");
        let orphan = json!({"type": "user", "message": {"content": [{"type": "tool_result", "tool_use_id": "gone", "content": "Published /tmp/a.html at https://claude.ai/artifact/Cut1 (Version 1)"}]}});
        assert!(artifacts(&[orphan]).is_empty(), "a result whose call was cut off is not known to be one");
    }

    #[test]
    fn events_come_back_oldest_first_as_payloads() {
        let events = json!({"data": [
            {"sequence_num": "2", "payload": {"type": "assistant", "message": {"content": [{"type": "text", "text": "late"}]}}},
            {"sequence_num": "1", "payload": {"type": "assistant", "message": {"content": [{"type": "text", "text": "early"}]}}}
        ]});
        let e = from_events(&events);
        assert_eq!(e.len(), 2);
        assert_eq!(question(&e).as_deref(), Some("late"));
    }
}
