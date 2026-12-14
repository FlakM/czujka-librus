//! AI backend that shells out to the `opencode` CLI instead of calling the
//! OpenAI HTTP API directly.
//!
//! Each analysis runs `opencode run --standalone --format json` with a custom
//! agent (see `agents/librus-summary.md`) that denies every tool, so the school
//! text the model reads can never turn into a shell command. The system prompt
//! travels in the message itself, which keeps this module independent of the
//! agent file's contents.

use std::env;
use std::process::Stdio;
use std::sync::Arc;
use std::time::Duration;

use anyhow::{anyhow, bail, Context, Result};
use serde_json::Value;
use tokio::process::Command;
use tokio::sync::Mutex;

use crate::models::{Analysis, AnnouncementItem, GradeItem, HomeworkItem, MessageItem};
use crate::openai::{
    announcements_prompt, grades_prompt, homework_prompt, messages_prompt, parse_analysis,
    SYSTEM_PROMPT,
};

pub const DEFAULT_MODEL: &str = "opencode-go/deepseek-v4.1-flash#high";
pub const DEFAULT_AGENT: &str = "librus-summary";

#[derive(Clone)]
pub struct OpenCodeClient {
    binary: String,
    model: String,
    agent: String,
    timeout: Duration,
    /// opencode keeps one SQLite session database per data directory, so
    /// concurrent runs of the four analyses would contend on it. One call at a
    /// time costs a few seconds and removes the flakiness.
    run_lock: Arc<Mutex<()>>,
}

impl OpenCodeClient {
    pub fn from_env() -> Result<Self> {
        let timeout = env::var("OPENCODE_TIMEOUT_SECS")
            .ok()
            .and_then(|raw| raw.trim().parse::<u64>().ok())
            .filter(|secs| *secs > 0)
            .unwrap_or(240);

        Ok(Self {
            binary: env::var("OPENCODE_BIN").unwrap_or_else(|_| "opencode".to_string()),
            model: env::var("OPENCODE_MODEL").unwrap_or_else(|_| DEFAULT_MODEL.to_string()),
            agent: env::var("OPENCODE_AGENT").unwrap_or_else(|_| DEFAULT_AGENT.to_string()),
            timeout: Duration::from_secs(timeout),
            run_lock: Arc::new(Mutex::new(())),
        })
    }

    pub fn description(&self) -> String {
        format!("opencode ({})", self.model)
    }

    pub async fn summarize_messages(&self, items: &[MessageItem]) -> Result<Analysis> {
        self.chat_json(&messages_prompt(items)).await
    }

    pub async fn summarize_announcements(&self, items: &[AnnouncementItem]) -> Result<Analysis> {
        self.chat_json(&announcements_prompt(items)).await
    }

    pub async fn summarize_grades(&self, items: &[GradeItem]) -> Result<Analysis> {
        self.chat_json(&grades_prompt(items)).await
    }

    pub async fn summarize_homework(&self, items: &[HomeworkItem]) -> Result<Analysis> {
        self.chat_json(&homework_prompt(items)).await
    }

    async fn chat_json(&self, user: &str) -> Result<Analysis> {
        let _guard = self.run_lock.lock().await;

        let prompt = format!("{SYSTEM_PROMPT}\n\n{user}");
        let mut command = Command::new(&self.binary);
        command
            .arg("run")
            .arg("--standalone")
            .arg("--format")
            .arg("json")
            // Keep scripted runs out of the interactive session list.
            .arg("--archived")
            .arg("--agent")
            .arg(&self.agent)
            .arg("--model")
            .arg(&self.model)
            .arg(&prompt)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);

        if let Ok(cwd) = env::var("OPENCODE_CWD") {
            if !cwd.trim().is_empty() {
                command.current_dir(cwd);
            }
        }

        let output = tokio::time::timeout(self.timeout, command.output())
            .await
            .map_err(|_| {
                anyhow!(
                    "opencode run timed out after {}s",
                    self.timeout.as_secs()
                )
            })?
            .with_context(|| format!("failed to run {}", self.binary))?;

        let run = parse_events(&String::from_utf8_lossy(&output.stdout));
        // Sessions are archived, but they still occupy the session database;
        // a timer every ten minutes would grow it forever.
        self.delete_session(run.session_id.as_deref()).await;

        if !output.status.success() {
            let stderr = String::from_utf8_lossy(&output.stderr);
            let detail = run
                .error
                .as_deref()
                .map(str::trim)
                .filter(|error| !error.is_empty())
                .or_else(|| Some(stderr.trim()).filter(|error| !error.is_empty()))
                .unwrap_or("no output");
            bail!("opencode run failed ({}): {}", output.status, detail);
        }

        if let Some(error) = run.error.as_deref().filter(|error| !error.trim().is_empty()) {
            bail!("opencode run reported an error: {}", error.trim());
        }

        let json = extract_json_object(&run.text)?;
        parse_analysis(json).context("opencode response rejected")
    }

    async fn delete_session(&self, session_id: Option<&str>) {
        let Some(session_id) = session_id else {
            return;
        };
        let mut command = Command::new(&self.binary);
        command
            .args(["session", "delete", session_id, "--standalone"])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .kill_on_drop(true);
        // Cleanup is best effort: a leftover session must not fail an analysis.
        let _ = tokio::time::timeout(Duration::from_secs(60), command.status()).await;
    }
}

#[derive(Default)]
struct Run {
    session_id: Option<String>,
    text: String,
    error: Option<String>,
}

/// `opencode run --format json` streams one JSON event per line. Assistant
/// output arrives as `text` parts; errors as an `error` event.
fn parse_events(stdout: &str) -> Run {
    let mut run = Run::default();

    for line in stdout.lines() {
        let line = line.trim();
        if line.is_empty() {
            continue;
        }
        let Ok(event) = serde_json::from_str::<Value>(line) else {
            continue;
        };

        if let Some(session_id) = event.get("sessionID").and_then(Value::as_str) {
            run.session_id
                .get_or_insert_with(|| session_id.to_string());
        }

        match event.get("type").and_then(Value::as_str) {
            Some("text") => {
                if let Some(text) = event.pointer("/part/text").and_then(Value::as_str) {
                    run.text.push_str(text);
                }
            }
            Some("error") => {
                let message = event
                    .pointer("/error/message")
                    .and_then(Value::as_str)
                    .unwrap_or("unknown opencode error");
                run.error.get_or_insert_with(|| message.to_string());
            }
            _ => {}
        }
    }

    run
}

/// Pull the JSON object out of the assistant text, tolerating a Markdown fence
/// or a sentence of commentary around it.
fn extract_json_object(text: &str) -> Result<&str> {
    let trimmed = text.trim();
    let body = trimmed
        .strip_prefix("```json")
        .or_else(|| trimmed.strip_prefix("```JSON"))
        .or_else(|| trimmed.strip_prefix("```"))
        .unwrap_or(trimmed);
    let body = body.strip_suffix("```").unwrap_or(body).trim();

    let start = body
        .find('{')
        .ok_or_else(|| anyhow!("opencode returned no JSON object: {}", truncate(text)))?;
    let end = body
        .rfind('}')
        .ok_or_else(|| anyhow!("opencode returned no JSON object: {}", truncate(text)))?;
    if end < start {
        bail!("opencode returned malformed JSON: {}", truncate(text));
    }
    Ok(&body[start..=end])
}

fn truncate(text: &str) -> String {
    let text = text.trim();
    if text.chars().count() <= 300 {
        return text.to_string();
    }
    format!("{}…", text.chars().take(299).collect::<String>())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    #[test]
    fn parses_jsonl_events_into_text_and_session() {
        let stdout = r#"{"type":"step_start","sessionID":"ses_abc"}
{"type":"text","sessionID":"ses_abc","part":{"type":"text","text":"```json\n{\"urgency\":\"NORMALNE\",\"summary\":\"ok\",\"keyPoints\":[\"punkt\"],\"subject\":\"temat\",\"tasks\":[]}\n```"}}
{"type":"step_finish","sessionID":"ses_abc"}"#;

        let run = parse_events(stdout);
        assert_eq!(run.session_id.as_deref(), Some("ses_abc"));
        assert!(run.error.is_none());

        let json = extract_json_object(&run.text).unwrap();
        let analysis = parse_analysis(json).unwrap();
        assert_eq!(analysis.urgency, "NORMALNE");
        assert_eq!(analysis.key_points, vec!["punkt".to_string()]);
    }

    #[test]
    fn extracts_json_wrapped_in_commentary() {
        let text = "Oto wynik:\n{\"a\":1}\nMam nadzieję, że pomogłem.";
        assert_eq!(extract_json_object(text).unwrap(), "{\"a\":1}");
    }

    fn fake_binary(dir: &std::path::Path, body: &str) -> std::path::PathBuf {
        std::fs::create_dir_all(dir).unwrap();
        let path = dir.join("fake-opencode");
        std::fs::write(&path, format!("#!/bin/sh\n{body}\n")).unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
        path
    }

    fn test_client(binary: std::path::PathBuf) -> OpenCodeClient {
        OpenCodeClient {
            binary: binary.display().to_string(),
            model: DEFAULT_MODEL.to_string(),
            agent: DEFAULT_AGENT.to_string(),
            timeout: Duration::from_secs(60),
            run_lock: Arc::new(Mutex::new(())),
        }
    }

    #[tokio::test]
    async fn runs_the_cli_and_parses_its_analysis() {
        let dir = std::env::temp_dir().join(format!(
            "librus-opencode-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let binary = fake_binary(
            &dir,
            r#"cat <<'EOF'
{"type":"text","sessionID":"ses_test","part":{"type":"text","text":"{\"urgency\":\"PILNE\",\"summary\":\"Wpłata 30 zł\",\"keyPoints\":[\"💸 **15.02** — wpłata 30 zł\"],\"subject\":\"Wpłata 30 zł\",\"tasks\":[{\"title\":\"Wpłacić 30 zł\",\"due\":\"2026-02-15\"}]}"}}
EOF"#,
        );

        let client = test_client(binary);
        let analysis = client
            .summarize_messages(&[MessageItem {
                id: "1".into(),
                title: "Wpłata".into(),
                user: "Wychowawca".into(),
                date: "2026-02-10".into(),
                body: "Wpłata 30 zł do 15.02".into(),
            }])
            .await
            .unwrap();

        assert_eq!(analysis.urgency, "PILNE");
        assert_eq!(analysis.tasks.len(), 1);
        assert_eq!(analysis.tasks[0].due.as_deref(), Some("2026-02-15"));

        std::fs::remove_dir_all(&dir).ok();
    }

    #[tokio::test]
    async fn surfaces_cli_errors() {
        let dir = std::env::temp_dir().join(format!(
            "librus-opencode-err-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let binary = fake_binary(
            &dir,
            r#"echo '{"type":"error","sessionID":"ses_err","error":{"type":"unknown","message":"Invalid credential"}}'
exit 1"#,
        );

        let client = test_client(binary);
        let error = client
            .summarize_grades(&[])
            .await
            .unwrap_err()
            .to_string();

        assert!(error.contains("Invalid credential"), "unexpected: {error}");

        std::fs::remove_dir_all(&dir).ok();
    }
}
