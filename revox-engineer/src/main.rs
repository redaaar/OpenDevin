use anyhow::{anyhow, bail, Context, Result};
use chrono::{DateTime, Utc};
use clap::Parser;
use reqwest::Client;
use serde::{Deserialize, Serialize};
use std::{
    env, fs,
    path::{Component, Path, PathBuf},
    process::Stdio,
    time::Duration,
};
use tokio::{process::Command, time::timeout};
use walkdir::WalkDir;

#[derive(Parser, Debug)]
#[command(name = "revox-engineer", version, about = "Autonomous Rust software engineer")]
struct Args {
    #[arg(long)]
    workspace: PathBuf,
    #[arg(long)]
    task: String,
    #[arg(long, default_value_t = 80)]
    max_iterations: u32,
}

#[derive(Clone)]
struct ModelConfig {
    base_url: String,
    model: String,
    api_key: String,
}

impl ModelConfig {
    fn from_env(prefix: &str, fallback_key: &str) -> Result<Self> {
        let key = env::var(format!("REVOX_{prefix}_API_KEY"))
            .ok()
            .filter(|value| !value.trim().is_empty())
            .unwrap_or_else(|| fallback_key.to_owned());
        if key.trim().is_empty() {
            bail!("Set REVOX_API_KEY or REVOX_{prefix}_API_KEY");
        }
        let model = env::var(format!("REVOX_{prefix}_MODEL"))
            .with_context(|| format!("Set REVOX_{prefix}_MODEL"))?;
        let base_url = env::var(format!("REVOX_{prefix}_BASE_URL"))
            .ok()
            .filter(|value| !value.trim().is_empty())
            .unwrap_or_else(|| "https://api.openai.com/v1".to_owned());
        Ok(Self { base_url: base_url.trim_end_matches('/').to_owned(), model, api_key: key })
    }
}

#[derive(Serialize)]
struct ChatRequest<'a> {
    model: &'a str,
    temperature: f32,
    messages: Vec<ChatMessage<'a>>,
}

#[derive(Serialize)]
struct ChatMessage<'a> {
    role: &'a str,
    content: &'a str,
}

#[derive(Deserialize)]
struct ChatResponse {
    choices: Vec<Choice>,
}
#[derive(Deserialize)]
struct Choice {
    message: ResponseMessage,
}
#[derive(Deserialize)]
struct ResponseMessage {
    content: String,
}

async fn ask_model(client: &Client, cfg: &ModelConfig, system: &str, user: &str) -> Result<String> {
    let body = ChatRequest {
        model: &cfg.model,
        temperature: 0.1,
        messages: vec![
            ChatMessage { role: "system", content: system },
            ChatMessage { role: "user", content: user },
        ],
    };
    let response = client
        .post(format!("{}/chat/completions", cfg.base_url))
        .bearer_auth(&cfg.api_key)
        .json(&body)
        .timeout(Duration::from_secs(180))
        .send()
        .await
        .context("model request failed")?
        .error_for_status()
        .context("model provider returned an error")?
        .json::<ChatResponse>()
        .await
        .context("could not decode OpenAI-compatible response")?;
    response.choices.first().map(|c| c.message.content.clone())
        .ok_or_else(|| anyhow!("model returned no choices"))
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "action", rename_all = "snake_case")]
enum AgentAction {
    WriteFile { path: String, content: String, reason: String },
    RunCheck { check: CheckKind, reason: String },
    Finish { summary: String },
    NeedInput { question: String },
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum CheckKind {
    Fmt,
    Check,
    Test,
    Clippy,
}

#[derive(Debug, Serialize, Deserialize)]
struct Checkpoint {
    task: String,
    created_at: DateTime<Utc>,
    updated_at: DateTime<Utc>,
    iteration: u32,
    plan: String,
    finished: bool,
    history: Vec<HistoryEntry>,
}

#[derive(Debug, Serialize, Deserialize)]
struct HistoryEntry {
    iteration: u32,
    action: String,
    result: String,
    at: DateTime<Utc>,
}

impl Checkpoint {
    fn new(task: String) -> Self {
        let now = Utc::now();
        Self { task, created_at: now, updated_at: now, iteration: 0, plan: String::new(), finished: false, history: Vec::new() }
    }
    fn save(&mut self, path: &Path) -> Result<()> {
        self.updated_at = Utc::now();
        let parent = path.parent().context("checkpoint has no parent")?;
        fs::create_dir_all(parent)?;
        let tmp = path.with_extension("json.tmp");
        fs::write(&tmp, serde_json::to_vec_pretty(self)?)?;
        fs::rename(tmp, path)?;
        Ok(())
    }
}

fn safe_workspace_path(root: &Path, relative: &str) -> Result<PathBuf> {
    let rel = Path::new(relative);
    if rel.as_os_str().is_empty() || rel.is_absolute() {
        bail!("file path must be non-empty and relative");
    }
    let mut candidate = root.to_path_buf();
    for component in rel.components() {
        match component {
            Component::Normal(part) if part != ".git" && part != ".revox" => {
                candidate.push(part);
                match fs::symlink_metadata(&candidate) {
                    Ok(metadata) if metadata.file_type().is_symlink() => {
                        bail!("symlink paths are not writable: {relative}");
                    }
                    Ok(_) => {}
                    Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                    Err(error) => return Err(error.into()),
                }
            }
            _ => bail!("unsafe path rejected: {relative}"),
        }
    }
    Ok(candidate)
}

fn project_snapshot(root: &Path) -> Result<String> {
    let mut out = String::new();
    let mut count = 0usize;
    for entry in WalkDir::new(root).max_depth(5).follow_links(false).into_iter().filter_map(|e| e.ok()) {
        if !entry.file_type().is_file() { continue; }
        let rel = entry.path().strip_prefix(root).unwrap_or(entry.path());
        let rel_text = rel.to_string_lossy();
        if rel_text.starts_with(".git/") || rel_text.starts_with("target/") || rel_text.starts_with(".revox/") { continue; }
        if count >= 60 { out.push_str("\n[truncated: file limit reached]\n"); break; }
        let Ok(bytes) = fs::read(entry.path()) else { continue };
        if bytes.len() > 20_000 || bytes.contains(&0) { continue; }
        let Ok(text) = String::from_utf8(bytes) else { continue };
        out.push_str(&format!("\n--- FILE: {rel_text} ---\n"));
        let remaining = 80_000usize.saturating_sub(out.len());
        if remaining == 0 { out.push_str("\n[truncated: context limit reached]\n"); break; }
        out.push_str(&text.chars().take(remaining).collect::<String>());
        count += 1;
    }
    Ok(out)
}

async fn run_check(root: &Path, kind: CheckKind) -> Result<String> {
    let (program, args): (&str, &[&str]) = match kind {
        CheckKind::Fmt => ("cargo", &["fmt", "--all", "--", "--check"]),
        CheckKind::Check => ("cargo", &["check", "--workspace", "--all-targets"]),
        CheckKind::Test => ("cargo", &["test", "--workspace"]),
        CheckKind::Clippy => ("cargo", &["clippy", "--workspace", "--all-targets", "--", "-D", "warnings"]),
    };
    let child = Command::new(program)
        .args(args)
        .current_dir(root)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        // Build scripts run during Cargo checks must not inherit model credentials.
        .env_remove("REVOX_API_KEY")
        .env_remove("REVOX_CODER_API_KEY")
        .env_remove("REVOX_PLANNER_API_KEY")
        .output();
    let output = timeout(Duration::from_secs(900), child).await
        .map_err(|_| anyhow!("check timed out after 15 minutes"))??;
    let mut text = String::from_utf8_lossy(&output.stdout).to_string();
    text.push_str(&String::from_utf8_lossy(&output.stderr));
    if text.len() > 12_000 { text.truncate(12_000); text.push_str("\n[output truncated]"); }
    Ok(format!("command: cargo {}\nexit_code: {}\n{}", args.join(" "), output.status.code().unwrap_or(-1), text))
}

fn parse_action(raw: &str) -> Result<AgentAction> {
    let mut cleaned = raw.trim();
    if let Some(rest) = cleaned.strip_prefix("```json") {
        cleaned = rest;
    } else if let Some(rest) = cleaned.strip_prefix("```") {
        cleaned = rest;
    }
    cleaned = cleaned.strip_suffix("```").unwrap_or(cleaned).trim();
    serde_json::from_str(cleaned).context("coder must return one JSON action")
}

const PLANNER_SYSTEM: &str = "You are the engineering planner for REVOX AI Engineer. Produce a practical, ordered implementation plan for a Rust software task. Identify risks and test commands. Do not claim work has been done. Keep the plan concise.";
const CODER_SYSTEM: &str = r#"You are the autonomous Rust coding agent inside REVOX AI Engineer.
Return exactly one JSON object and no Markdown, using one of these schemas:
{"action":"write_file","path":"relative/path","content":"complete file contents","reason":"why"}
{"action":"run_check","check":"fmt|check|test|clippy","reason":"why"}
{"action":"finish","summary":"what is complete and what remains"}
{"action":"need_input","question":"the one essential question"}
Rules:
- Work in small, verifiable steps. Write complete files, not patches.
- Only write paths inside the workspace. Never write .git or .revox.
- Do not invent test results. Run checks and inspect their output.
- Prefer minimal changes and preserve existing architecture.
- Run fmt, check, and tests before finishing when applicable.
- Do not request arbitrary shell access; only the fixed Cargo checks are available.
- If blocked by missing secrets, hardware, external services, or ambiguous requirements, use need_input.
"#;

#[tokio::main]
async fn main() -> Result<()> {
    let args = Args::parse();
    if args.task.trim().is_empty() { bail!("task cannot be empty"); }
    fs::create_dir_all(&args.workspace)?;
    let root = fs::canonicalize(&args.workspace).context("workspace path is invalid")?;
    let state_dir = root.join(".revox");
    fs::create_dir_all(&state_dir)?;
    let checkpoint_path = state_dir.join("checkpoint.json");
    let api_key = env::var("REVOX_API_KEY").unwrap_or_default();
    let coder = ModelConfig::from_env("CODER", &api_key)?;
    let planner = ModelConfig::from_env("PLANNER", &api_key).unwrap_or_else(|_| coder.clone());
    let client = Client::builder().timeout(Duration::from_secs(190)).build()?;

    let mut state = if checkpoint_path.exists() {
        let loaded: Checkpoint = serde_json::from_slice(&fs::read(&checkpoint_path)?)?;
        if loaded.task == args.task { println!("Resuming checkpoint at iteration {}", loaded.iteration); loaded }
        else { println!("New task detected; starting a new checkpoint."); Checkpoint::new(args.task.clone()) }
    } else { Checkpoint::new(args.task.clone()) };

    if state.finished {
        println!("This task is already marked complete. Change the task text to start another task.");
        return Ok(());
    }

    if state.plan.is_empty() {
        let snapshot = project_snapshot(&root)?;
        let user = format!("Task:\n{}\n\nWorkspace files:\n{}", state.task, snapshot);
        state.plan = ask_model(&client, &planner, PLANNER_SYSTEM, &user).await?;
        println!("\nENGINEERING PLAN\n{}\n", state.plan);
        state.save(&checkpoint_path)?;
    }

    for _ in 0..args.max_iterations {
        let snapshot = project_snapshot(&root)?;
        let recent = state.history.iter().rev().take(8).map(|h| format!("Iteration {}: {}\n{}", h.iteration, h.action, h.result)).collect::<Vec<_>>().join("\n\n");
        let user = format!(
            "TASK:\n{}\n\nPLAN:\n{}\n\nITERATION: {}\n\nRECENT ACTIONS:\n{}\n\nCURRENT WORKSPACE:\n{}\n\nChoose exactly one next action as JSON.",
            state.task, state.plan, state.iteration + 1, recent, snapshot
        );
        let raw = ask_model(&client, &coder, CODER_SYSTEM, &user).await?;
        let action = parse_action(&raw)?;
        state.iteration += 1;
        let (label, result) = match action {
            AgentAction::WriteFile { path, content, reason } => {
                let destination = safe_workspace_path(&root, &path)?;
                if let Some(parent) = destination.parent() { fs::create_dir_all(parent)?; }
                fs::write(&destination, content)?;
                (format!("write_file: {path} ({reason})"), "file written successfully".to_owned())
            }
            AgentAction::RunCheck { check, reason } => {
                let label = format!("run_check: {check:?} ({reason})");
                let result = run_check(&root, check).await?;
                (label, result)
            }
            AgentAction::Finish { summary } => {
                state.finished = true;
                ("finish".to_owned(), summary)
            }
            AgentAction::NeedInput { question } => {
                ("need_input".to_owned(), question)
            }
        };
        println!("\n[iteration {}] {}\n{}", state.iteration, label, result);
        state.history.push(HistoryEntry { iteration: state.iteration, action: label.clone(), result: result.clone(), at: Utc::now() });
        state.save(&checkpoint_path)?;
        if label == "need_input" { println!("\nPAUSED: {}", result); break; }
        if state.finished { println!("\nCOMPLETED: {}", result); break; }
    }
    if !state.finished { println!("\nPAUSED after {} iterations. Run the same command to resume.", state.iteration); }
    println!("Checkpoint: {}", checkpoint_path.display());
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rejects_parent_traversal() {
        let root = Path::new("/tmp/workspace");
        assert!(safe_workspace_path(root, "../escape.rs").is_err());
        assert!(safe_workspace_path(root, ".git/config").is_err());
        assert!(safe_workspace_path(root, ".revox/checkpoint.json").is_err());
    }

    #[test]
    fn accepts_relative_source_path() {
        let root = Path::new("/tmp/workspace");
        assert_eq!(safe_workspace_path(root, "src/main.rs").unwrap(), root.join("src/main.rs"));
    }

    #[test]
    fn parses_write_action() {
        let action = parse_action(r#"{"action":"write_file","path":"src/lib.rs","content":"pub fn ok() {}","reason":"add module"}"#).unwrap();
        assert!(matches!(action, AgentAction::WriteFile { .. }));
    }

    #[test]
    fn parses_fenced_json_action() {
        let action = parse_action(r#"```json
{"action":"finish","summary":"done"}
```"#).unwrap();
        assert!(matches!(action, AgentAction::Finish { .. }));
    }

    #[cfg(unix)]
    #[test]
    fn rejects_symlink_escape() {
        use std::os::unix::fs::symlink;
        let workspace = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        symlink(outside.path(), workspace.path().join("outside-link")).unwrap();
        assert!(safe_workspace_path(workspace.path(), "outside-link/owned.txt").is_err());
    }
}
