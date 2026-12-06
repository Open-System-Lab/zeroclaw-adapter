//! zeroclaw — a Paperclip adapter engine in Rust.
//!
//! Paperclip hands a run to this binary with the run context in env. The engine:
//!   1. reads the issue it was dispatched for,
//!   2. loops over chat completions against the 9router gateway with tools,
//!   3. applies them: Paperclip API calls, plus file/shell work pinned to the
//!      run's workspace cwd,
//!   4. posts the final summary and closes the card.
//!
//! Safety floor: every filesystem path must resolve inside ZEROCLAW_WORKSPACE_CWD,
//! and shell commands must name an allowlisted binary with no shell metacharacters.

use anyhow::{anyhow, bail, Context, Result};
use serde_json::{json, Value};
use std::path::{Path, PathBuf};

const MAX_STEPS_DEFAULT: usize = 24;
/// Empty replies are usually upstream noise, not a decision to stop: allow a few
/// with backoff before giving up on the run.
const EMPTY_REPLIES_MAX: usize = 6;
const SHELL_TIMEOUT_SEC: u64 = 600;
const TOOL_OUTPUT_LIMIT: usize = 6000;
const SHELL_ALLOWLIST: &[&str] = &[
    "git", "cargo", "rustc", "ls", "cat", "head", "tail", "rg", "grep", "find", "wc", "sort",
    "diff", "jq", "mkdir", "cp", "mv", "pwd", "pkg-config", "pkgconf", "cmake", "make", "tar",
    // `gh` lets a card open/merge its own PR instead of stopping at "branch pushed,
    // PR creation blocked by tooling" (that is how OPE-26 ended). `rclone` and
    // `python3` are for the P4 WebDAV test server and local fixtures. `npm`/`npx`/
    // `node` are for the Skykeep desktop cards, whose acceptance is `npm ci` +
    // `npm run build` — without them a card can only claim the build passes.
    "gh", "rclone", "python3", "npm", "npx", "node",
];
/// Commands whose positional arguments are filesystem paths; they get the
/// workspace-containment check (write_file/patch/read_file already resolve).
const FILE_ARGS: &[&str] = &["cat", "head", "tail", "ls", "rg", "grep", "find", "wc", "diff", "cp", "mv", "mkdir", "tar"];

struct Cfg {
    api: String,
    token: String,
    run_id: String,
    company: String,
    issue: String,
    model: String,
    llm_base: String,
    llm_key: String,
    max_steps: usize,
    title: String,
    body: String,
    cwd: Option<PathBuf>,
    allow_no_workspace: bool,
    shell_timeout: u64,
    /// Post a short progress comment every N steps so the board shows movement —
    /// the UI chat pane renders comments and zeroclaw sends no chat text otherwise.
    commentary: bool,
    commentary_every: usize,
}

fn env_or(key: &str, default: &str) -> String {
    match std::env::var(key) {
        Ok(v) if !v.trim().is_empty() => v.trim().to_string(),
        _ => default.to_string(),
    }
}

fn env_bool(key: &str, default: bool) -> bool {
    match std::env::var(key) {
        Ok(v) => matches!(v.trim().to_ascii_lowercase().as_str(), "1" | "true" | "yes" | "on"),
        Err(_) => default,
    }
}

/// 9router answers chat completions as JSON, but some upstreams emit SSE or
/// newline-delimited JSON. Take the whole body, else the last parseable line.
fn parse_lenient(body: &str) -> Option<Value> {
    if let Ok(v) = serde_json::from_str::<Value>(body) {
        return Some(v);
    }
    body.lines()
        .rev()
        .filter_map(|l| {
            let l = l.trim();
            let l = l.strip_prefix("data:").map(str::trim).unwrap_or(l);
            if l.is_empty() || l == "[DONE]" {
                return None;
            }
            serde_json::from_str::<Value>(l).ok()
        })
        .next()
}

fn load_env_file(path: &Path) -> Vec<(String, String)> {
    let Ok(text) = std::fs::read_to_string(path) else {
        return Vec::new();
    };
    text.lines()
        .filter_map(|l| {
            let l = l.trim();
            if l.is_empty() || l.starts_with('#') {
                return None;
            }
            let (k, v) = l.split_once('=')?;
            Some((k.trim().to_string(), v.trim().trim_matches('"').to_string()))
        })
        .collect()
}

fn cfg() -> Result<Cfg> {
    let mut llm_base = env_or("ZEROCLAW_LLM_BASE", "");
    let mut llm_key = env_or("ZEROCLAW_LLM_KEY", "");
    if llm_base.is_empty() || llm_key.is_empty() {
        let home = std::env::var("HOME").unwrap_or_default();
        for (k, v) in load_env_file(&Path::new(&home).join(".config/zeroclaw/9router.env")) {
            match k.as_str() {
                "ZEROCLAW_BASE_URL" if llm_base.is_empty() => llm_base = v,
                "ZEROCLAW_API_KEY" if llm_key.is_empty() => llm_key = v,
                _ => {}
            }
        }
    }
    let issue = env_or("ZEROCLAW_ISSUE_ID", "");
    if issue.is_empty() {
        bail!("ZEROCLAW_ISSUE_ID is required (the shim passes context.issueId / taskId)");
    }
    let cwd_raw = env_or("ZEROCLAW_WORKSPACE_CWD", "");
    let allow_no_workspace = env_or("ZEROCLAW_ALLOW_NO_WORKSPACE", "") == "1";
    let cwd = if cwd_raw.is_empty() {
        None
    } else {
        let p = PathBuf::from(&cwd_raw);
        if !p.is_dir() {
            bail!("workspace cwd does not exist: {cwd_raw}");
        }
        Some(p.canonicalize().context("canonicalizing workspace cwd")?)
    };
    Ok(Cfg {
        api: env_or("ZEROCLAW_API_URL", "http://127.0.0.1:3100"),
        token: env_or("ZEROCLAW_RUN_TOKEN", ""),
        run_id: env_or("ZEROCLAW_RUN_ID", ""),
        company: env_or("ZEROCLAW_COMPANY_ID", ""),
        issue,
        model: env_or("ZEROCLAW_MODEL", "cheap"),
        llm_base: llm_base.trim_end_matches('/').to_string(),
        llm_key,
        max_steps: env_or("ZEROCLAW_MAX_STEPS", "").parse().unwrap_or(MAX_STEPS_DEFAULT),
        title: env_or("ZEROCLAW_TASK_TITLE", ""),
        body: env_or("ZEROCLAW_TASK_BODY", ""),
        cwd,
        allow_no_workspace,
        shell_timeout: env_or("ZEROCLAW_SHELL_TIMEOUT", "")
            .parse()
            .unwrap_or(SHELL_TIMEOUT_SEC),
        commentary: env_or("ZEROCLAW_COMMENTARY", "1").trim() != "0",
        commentary_every: env_or("ZEROCLAW_COMMENTARY_EVERY", "4").parse().unwrap_or(4),
    })
}

fn client() -> reqwest::Client {
    reqwest::Client::builder()
        .timeout(std::time::Duration::from_secs(600))
        .build()
        .expect("http client")
}

impl Cfg {
    fn req(&self, b: reqwest::RequestBuilder) -> reqwest::RequestBuilder {
        let b = if self.token.is_empty() {
            b
        } else {
            b.bearer_auth(&self.token)
        };
        if self.run_id.is_empty() {
            b
        } else {
            b.header("X-Paperclip-Run-Id", &self.run_id)
        }
    }

    async fn issue_view(&self) -> Result<Value> {
        let url = format!("{}/api/issues/{}?companyId={}", self.api, self.issue, self.company);
        let r = self.req(client().get(url)).send().await?;
        let s = r.text().await?;
        parse_lenient(&s).ok_or_else(|| anyhow!("issue fetch returned non-JSON: {}", trunc(&s, 300)))
    }

    async fn comment(&self, body: &str) -> Result<()> {
        let url = format!("{}/api/issues/{}/comments?companyId={}", self.api, self.issue, self.company);
        let r = self.req(client().post(url)).json(&json!({ "body": body })).send().await?;
        let code = r.status();
        let s = r.text().await.unwrap_or_default();
        if !code.is_success() {
            bail!("comment failed {}: {}", code, trunc(&s, 300));
        }
        println!("zeroclaw: comment posted ({} chars)", body.chars().count());
        Ok(())
    }

    async fn set_status(&self, status: &str, comment: Option<&str>) -> Result<()> {
        let url = format!("{}/api/issues/{}", self.api, self.issue);
        let mut body = json!({ "status": status });
        if let Some(c) = comment {
            body["comment"] = json!(c);
        }
        let r = self.req(client().patch(url)).json(&body).send().await?;
        let code = r.status();
        let s = r.text().await.unwrap_or_default();
        if !code.is_success() {
            bail!("status {} failed {}: {}", status, code, trunc(&s, 300));
        }
        println!("zeroclaw: status -> {}", status);
        Ok(())
    }

    fn cwd(&self) -> Result<&Path> {
        self.cwd.as_deref().ok_or_else(|| {
            anyhow!(
                "No workspace bound. Bind the card to a project workspace, or set \
                 ZEROCLAW_ALLOW_NO_WORKSPACE=1 for comment-only work."
            )
        })
    }

    /// When the run carries no workspace, locate the managed checkout for the
    /// issue's project: `~/.paperclip/instances/default/projects/<co>/<proj>/<repoName>`,
    /// or the origin-mismatch variant `…-<sha256(repoUrl)[..12]>`.
    async fn workspace_fallback(&self, issue: &Value) -> Result<PathBuf> {
        let pid = issue.get("projectId").and_then(|v| v.as_str()).unwrap_or("");
        if pid.is_empty() {
            bail!("no workspace bound and the issue has no projectId to resolve one from");
        }
        let url = format!("{}/api/projects/{}/workspaces", self.api, pid);
        let r = self.req(client().get(url)).send().await?;
        let s = r.text().await?;
        let ws: Value = parse_lenient(&s).ok_or_else(|| anyhow!("workspace list non-JSON: {}", trunc(&s, 200)))?;
        let primary = ws
            .as_array()
            .and_then(|a| a.iter().find(|w| w.get("isPrimary").and_then(|v| v.as_bool()).unwrap_or(false)))
            .and_then(|w| w.get("repoUrl").and_then(|v| v.as_str()))
            .ok_or_else(|| anyhow!("project {pid} has no primary git workspace"))?;
        let home = std::env::var("HOME").unwrap_or_default();
        let root = Path::new(&home)
            .join(".paperclip/instances/default/projects")
            .join(&self.company)
            .join(pid);
        let repo_name = primary.trim_end_matches(".git").rsplit('/').next().unwrap_or("repo").to_string();
        let hash = sha256_hex(primary);
        for cand in [root.join(&repo_name), root.join(format!("{repo_name}-{}", &hash[..12]))] {
            if cand.join(".git").is_dir() {
                println!("zeroclaw: workspace fallback -> {}", cand.display());
                return Ok(cand.canonicalize()?);
            }
        }
        bail!(
            "no checkout materialized for project {pid} (looked in {} for {repo_name}); \
             the workspace has not been prepared yet",
            root.display()
        )
    }

    /// Resolve a model-supplied path inside the workspace. `..` escapes and
    /// absolute paths outside the workspace are rejected.
    fn resolve(&self, rel: &str) -> Result<PathBuf> {
        let root = self.cwd()?;
        let candidate = if Path::new(rel).is_absolute() {
            PathBuf::from(rel)
        } else {
            root.join(rel)
        };
        let parent = candidate.parent().unwrap_or(root);
        let canon_parent = if parent.exists() {
            parent.canonicalize()?
        } else {
            // allow creating nested files: canonicalize nearest existing ancestor
            let mut p = parent.to_path_buf();
            let mut rel_tail: Vec<std::ffi::OsString> = Vec::new();
            while !p.exists() {
                match (p.file_name(), p.parent()) {
                    (Some(name), Some(up)) => {
                        rel_tail.push(name.to_os_string());
                        p = up.to_path_buf();
                    }
                    _ => break,
                }
            }
            let mut base = p.canonicalize()?;
            for seg in rel_tail.iter().rev() {
                base.push(seg);
            }
            base
        };
        if !canon_parent.starts_with(root) {
            bail!("path escapes the workspace: {rel}");
        }
        Ok(canon_parent.join(candidate.file_name().unwrap_or_default()))
    }

    async fn shell(&self, command: &str) -> Result<String> {
        if command.contains([';', '|', '&', '`', '$', '>', '<', '\n']) {
            bail!("shell metacharacters are not allowed; run one plain command");
        }
        let argv = split_args(command)?;
        if argv.is_empty() {
            bail!("empty command");
        }
        // Leading `KEY=VALUE` tokens are env prefixes (`CARGO_TARGET_DIR=… cargo build`),
        // not a command — models write them constantly; treat them as env, not a rejection.
        let mut idx = 0;
        let mut envs: Vec<(String, String)> = Vec::new();
        while idx < argv.len() {
            let tok = &argv[idx];
            match tok.split_once('=') {
                Some((k, v)) if !k.is_empty() && k.chars().all(|c| c.is_ascii_alphanumeric() || c == '_') => {
                    envs.push((k.to_string(), v.to_string()));
                    idx += 1;
                }
                _ => break,
            }
        }
        if idx >= argv.len() {
            bail!("env prefix without a command");
        }
        let (bin, args) = (&argv[idx], &argv[idx + 1..]);
        let bin_name = Path::new(bin).file_name().and_then(|s| s.to_str()).unwrap_or("");
        if !SHELL_ALLOWLIST.contains(&bin_name) {
            bail!(
                "command '{bin_name}' is not allowlisted (allowed: {})",
                SHELL_ALLOWLIST.join(", ")
            );
        }
        // A read command may not reach outside the workspace by absolute path: this
        // is how a card `cat`s ~/.config/osdrive/google.json and leaks the refresh token.
        if FILE_ARGS.contains(&bin_name) {
            let root = self.cwd()?.to_string_lossy().to_string();
            for a in args {
                if a == "--" || a.starts_with('-') {
                    continue;
                }
                let outside = a.starts_with('/') && !a.starts_with(&root);
                if outside || a.split('/').any(|seg| seg == "..") {
                    bail!("path arg '{a}' leaves the workspace; only files under {root} may be read");
                }
            }
        }
        println!("zeroclaw: $ {}", command);
        let home = std::env::var("HOME").unwrap_or_default();
        let base_path = std::env::var("PATH").unwrap_or_else(|_| "/usr/local/bin:/usr/bin:/bin".into());
        let path = format!("{home}/.cargo/bin:{base_path}:/usr/local/bin:/usr/bin:/bin");
        let mut cmd = tokio::process::Command::new(bin);
        cmd.args(args).current_dir(self.cwd()?).env("GIT_PAGER", "cat").env("PATH", path);
        for (k, v) in &envs {
            cmd.env(k, v);
        }
        let started = std::time::Instant::now();
        // Stream the command's output as it happens: a card that sits on
        // `cargo build` for 10 minutes must not look frozen on the board.
        cmd.stdout(std::process::Stdio::piped()).stderr(std::process::Stdio::piped());
        let mut child = cmd.spawn().map_err(|e| anyhow!("spawn {bin_name}: {e}"))?;
        let mut out_buf = String::new();
        let mut err_buf = String::new();
        let mut so = child.stdout.take();
        let mut se = child.stderr.take();
        let so_task = tokio::spawn(async move {
            use tokio::io::AsyncBufReadExt;
            let mut lines = String::new();
            if let Some(pipe) = so.as_mut() {
                let mut reader = tokio::io::BufReader::new(pipe);
                let mut line = String::new();
                while let Ok(n) = reader.read_line(&mut line).await {
                    if n == 0 {
                        break;
                    }
                    print!("zeroclaw: | {}", line.trim_end());
                    let _ = std::io::Write::flush(&mut std::io::stdout());
                    lines.push_str(&line);
                    line.clear();
                }
            }
            lines
        });
        let se_task = tokio::spawn(async move {
            use tokio::io::AsyncBufReadExt;
            let mut lines = String::new();
            if let Some(pipe) = se.as_mut() {
                let mut reader = tokio::io::BufReader::new(pipe);
                let mut line = String::new();
                while let Ok(n) = reader.read_line(&mut line).await {
                    if n == 0 {
                        break;
                    }
                    print!("zeroclaw: | {}", line.trim_end());
                    let _ = std::io::Write::flush(&mut std::io::stdout());
                    lines.push_str(&line);
                    line.clear();
                }
            }
            lines
        });
        let status = tokio::time::timeout(std::time::Duration::from_secs(self.shell_timeout), child.wait()).await;
        let code = match status {
            Err(_) => {
                let _ = child.kill().await;
                bail!("command timed out after {}s", self.shell_timeout);
            }
            Ok(Err(e)) => return Err(anyhow!("wait {bin_name}: {e}")),
            Ok(Ok(st)) => st.code().unwrap_or(-1),
        };
        out_buf.push_str(&so_task.await.unwrap_or_default());
        err_buf.push_str(&se_task.await.unwrap_or_default());
        let elapsed = started.elapsed().as_secs();
        let mut text = out_buf;
        if !err_buf.trim().is_empty() {
            text.push_str("\n[stderr]\n");
            text.push_str(&err_buf);
        }
        text.push_str(&format!("\n[exit {code} in {elapsed}s]"));
        Ok(trim_output(&text))
    }
}

fn split_args(s: &str) -> Result<Vec<String>> {
    let mut out = Vec::new();
    let mut cur = String::new();
    let mut quote: Option<char> = None;
    for ch in s.chars() {
        match (quote, ch) {
            (Some(q), c) if c == q => quote = None,
            (Some(_), c) => cur.push(c),
            (None, '"' | '\'') => quote = Some(ch),
            (None, c) if c.is_whitespace() => {
                if !cur.is_empty() {
                    out.push(std::mem::take(&mut cur));
                }
            }
            (None, c) => cur.push(c),
        }
    }
    if quote.is_some() {
        bail!("unbalanced quote");
    }
    if !cur.is_empty() {
        out.push(cur);
    }
    Ok(out)
}

fn sha256_hex(s: &str) -> String {
    use sha2::Digest;
    let mut h = sha2::Sha256::new();
    h.update(s.as_bytes());
    h.finalize().iter().map(|b| format!("{b:02x}")).collect()
}

fn trunc(s: &str, n: usize) -> String {
    s.chars().take(n).collect()
}

const SECRET_KEYS: &[&str] = &[
    "refresh_token",
    "access_token",
    "client_secret",
    "api_key",
    "apikey",
    "password",
];

/// Strip credential values from anything that could reach a model, a log, or a card
/// comment: `cat` of a token file, `git diff` of a config, an error echo.
fn redact_secrets(s: &str, extra: &[String]) -> String {
    let mut out = s.to_string();
    for key in SECRET_KEYS {
        // "key": "value" — advance past each replacement, otherwise the needle is
        // still present in the output and the loop never terminates.
        let needle = format!("\"{key}\":");
        let mut from = 0usize;
        let mut guard = 0usize;
        while from < out.len() {
            let Some(rel) = out[from..].find(&needle) else { break };
            let after = from + rel + needle.len();
            let Some(open_rel) = out[after..].find('"') else { break };
            let vs = after + open_rel;
            let Some(close_rel) = out[vs + 1..].find('"') else { break };
            let ve = vs + 1 + close_rel;
            out = format!("{}\"REDACTED\"{}", &out[..vs], &out[ve + 1..]);
            from = vs + 1 + "REDACTED".len();
            if { guard += 1; guard > 10_000 } {
                break;
            }
        }
    }
    for e in extra {
        if e.len() >= 8 {
            out = out.replace(e, "REDACTED");
        }
    }
    out
}

/// Linker and compiler errors put the real message at the END, so keep both ends.
fn trim_output(s: &str) -> String {
    let total = s.chars().count();
    if total <= TOOL_OUTPUT_LIMIT {
        return s.to_string();
    }
    let head: String = s.chars().take(TOOL_OUTPUT_LIMIT - 2000).collect();
    let tail: String = s.chars().skip(total - 1800).collect();
    format!("{head}\n…[truncated {} chars]…\n{tail}", total - TOOL_OUTPUT_LIMIT + 200)
}

fn tools() -> Value {
    json!([
        {"type":"function","function":{"name":"read_file","description":"Read a file inside the workspace.","parameters":{"type":"object","properties":{"path":{"type":"string"},"offset":{"type":"number"},"limit":{"type":"number"}},"required":["path"]}}},
        {"type":"function","function":{"name":"write_file","description":"Write a whole file inside the workspace (creates parent dirs).","parameters":{"type":"object","properties":{"path":{"type":"string"},"content":{"type":"string"}},"required":["path","content"]}}},
        {"type":"function","function":{"name":"patch","description":"Replace one exact substring in a file; old must occur exactly once.","parameters":{"type":"object","properties":{"path":{"type":"string"},"old":{"type":"string"},"new":{"type":"string"}},"required":["path","old","new"]}}},
        {"type":"function","function":{"name":"shell","description":format!("Run one allowlisted command in the workspace ({}) and return its output. No pipes, redirects, or chaining.", SHELL_ALLOWLIST.join(", ")),"parameters":{"type":"object","properties":{"command":{"type":"string"}},"required":["command"]}}},
        {"type":"function","function":{"name":"paperclip_comment","description":"Post a comment on the current Paperclip issue. Use for progress notes and findings.","parameters":{"type":"object","properties":{"body":{"type":"string","description":"markdown comment body"}},"required":["body"]}}},
        {"type":"function","function":{"name":"paperclip_set_status","description":"Move the issue: in_progress while working, done when the task is finished.","parameters":{"type":"object","properties":{"status":{"type":"string","enum":["in_progress","done"]},"comment":{"type":"string","description":"optional comment stored with the transition"}},"required":["status"]}}},
        {"type":"function","function":{"name":"finish","description":"End the run. Posts the summary as the final comment and marks the issue done.","parameters":{"type":"object","properties":{"summary":{"type":"string"}},"required":["summary"]}}}
    ])
}

async fn chat(cfg: &Cfg, messages: &[Value]) -> Result<Value> {
    let url = format!("{}/chat/completions", cfg.llm_base);
    let body = json!({
        "model": cfg.model,
        "messages": messages,
        "tools": tools(),
        "tool_choice": "auto",
        "stream": false,
        "max_tokens": 4000,
    });
    let mut last_err = String::new();
    for attempt in 1..=3 {
        let r = client()
            .post(&url)
            .bearer_auth(&cfg.llm_key)
            .json(&body)
            .send()
            .await;
        match r {
            Ok(resp) => {
                let code = resp.status();
                let text = resp.text().await.unwrap_or_default();
                if !code.is_success() {
                    last_err = format!("{} {}", code, trunc(&text, 300));
                } else if let Some(v) = parse_lenient(&text) {
                    return Ok(v);
                } else {
                    last_err = format!("unparseable body: {}", trunc(&text, 300));
                }
            }
            Err(e) => last_err = e.to_string(),
        }
        println!("zeroclaw: llm attempt {} failed: {}", attempt, last_err);
        tokio::time::sleep(std::time::Duration::from_secs(2 * attempt as u64)).await;
    }
    bail!("gateway call failed after 3 attempts: {}", last_err)
}

fn message_content(resp: &Value) -> (String, Vec<Value>, String) {
    let msg = resp
        .get("choices")
        .and_then(|c| c.get(0))
        .and_then(|c| c.get("message"))
        .cloned()
        .unwrap_or_else(|| json!({}));
    let mut content = msg.get("content").and_then(|c| c.as_str()).unwrap_or("").to_string();
    // Some upstreams (opencode-go "cheap") put the text in a reasoning field and
    // leave `content` null — which looks exactly like an empty reply.
    if content.trim().is_empty() {
        for key in ["reasoning_content", "reasoning", "text"] {
            if let Some(v) = msg.get(key).and_then(|v| v.as_str()).filter(|s| !s.trim().is_empty()) {
                content = v.to_string();
                break;
            }
        }
    }
    let calls = msg.get("tool_calls").and_then(|t| t.as_array()).cloned().unwrap_or_default();
    let finish = resp
        .get("choices")
        .and_then(|c| c.get(0))
        .and_then(|c| c.get("finish_reason"))
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_string();
    (content, calls, finish)
}

async fn run_tool(cfg: &Cfg, name: &str, args: &Value) -> Result<String> {
    match name {
        "read_file" => {
            let p = cfg.resolve(args.get("path").and_then(|v| v.as_str()).unwrap_or(""))?;
            let text = std::fs::read_to_string(&p).with_context(|| format!("reading {}", p.display()))?;
            let offset = args.get("offset").and_then(|v| v.as_u64()).unwrap_or(0) as usize;
            let limit = args.get("limit").and_then(|v| v.as_u64()).unwrap_or(400) as usize;
            let out: Vec<String> = text.lines().skip(offset).take(limit).map(str::to_string).collect();
            Ok(trunc(&out.join("\n"), TOOL_OUTPUT_LIMIT))
        }
        "write_file" => {
            let p = cfg.resolve(args.get("path").and_then(|v| v.as_str()).unwrap_or(""))?;
            let content = args.get("content").and_then(|v| v.as_str()).unwrap_or("");
            if let Some(parent) = p.parent() {
                std::fs::create_dir_all(parent)?;
            }
            std::fs::write(&p, content).with_context(|| format!("writing {}", p.display()))?;
            Ok(format!("wrote {} bytes to {}", content.len(), p.display()))
        }
        "patch" => {
            let p = cfg.resolve(args.get("path").and_then(|v| v.as_str()).unwrap_or(""))?;
            let old = args.get("old").and_then(|v| v.as_str()).unwrap_or("");
            let new = args.get("new").and_then(|v| v.as_str()).unwrap_or("");
            let text = std::fs::read_to_string(&p).with_context(|| format!("reading {}", p.display()))?;
            let hits = text.matches(old).count();
            if old.is_empty() || hits != 1 {
                bail!("old string must occur exactly once (found {hits})");
            }
            std::fs::write(&p, text.replacen(old, new, 1))?;
            Ok(format!("patched {}", p.display()))
        }
        "shell" => cfg.shell(args.get("command").and_then(|v| v.as_str()).unwrap_or("")).await,
        "paperclip_comment" => {
            let b = args.get("body").and_then(|v| v.as_str()).unwrap_or("");
            cfg.comment(b).await.map(|_| "comment posted".to_string())
        }
        "paperclip_set_status" => {
            let s = args.get("status").and_then(|v| v.as_str()).unwrap_or("in_progress");
            let c = args.get("comment").and_then(|v| v.as_str());
            cfg.set_status(s, c).await.map(|_| format!("status set to {s}"))
        }
        other => Err(anyhow!("unknown tool {other}")),
    }
}

#[tokio::main]
async fn main() -> Result<()> {
    // `zeroclaw` is a Paperclip adapter engine, not an interactive tool: run it by
    // hand and it must still explain itself instead of dying on a missing env var.
    let args: Vec<String> = std::env::args().skip(1).collect();
    if args.iter().any(|a| a == "--version" || a == "-V") {
        println!("zeroclaw {}", env!("CARGO_PKG_VERSION"));
        return Ok(());
    }
    // Only an explicit flag asks for help: with no args the shim still runs the card
    // (all context arrives via env), so treating "no args" as help would exit 0
    // without doing any work.
    if args.iter().any(|a| a == "--help" || a == "-h") {
        println!(
            "zeroclaw {} — Paperclip adapter engine (chat loop over the 9router gateway)\n\
             \n\
             usage: zeroclaw            run one card (the Paperclip shim sets the env)\n\
             \n\
             env (set by adapter/index.js):\n\
             \x20 ZEROCLAW_ISSUE_ID      card id — required to run\n\
             \x20 ZEROCLAW_RUN_ID         run id\n\
             \x20 ZEROCLAW_TASK_TITLE/BODY  card title and description\n\
             \x20 ZEROCLAW_BASE_URL/KEY   gateway (else ~/.config/zeroclaw/9router.env)\n\
             \x20 ZEROCLAW_MODEL          default cheap\n\
             \x20 ZEROCLAW_MAX_STEPS      default {}\n\
             \x20 ZEROCLAW_SHELL_TIMEOUT  seconds, default 600\n\
             \x20 ZEROCLAW_COMMENTARY     post progress comments (1=on, 0=off)\n\
             \n\
             flags: --version, --help\n\
             Running it by hand needs ZEROCLAW_ISSUE_ID; there is no interactive mode.",
            env!("CARGO_PKG_VERSION"),
            MAX_STEPS_DEFAULT
        );
        return Ok(());
    }
    let mut cfg = cfg()?;
    let cwd_label = cfg.cwd.as_deref().map(|p| p.display().to_string()).unwrap_or_else(|| "(unbound)".into());
    println!(
        "zeroclaw {} | issue {} | model {} | cwd {} | gateway {} | commentary {}",
        env!("CARGO_PKG_VERSION"),
        cfg.issue,
        cfg.model,
        cwd_label,
        cfg.llm_base,
        if cfg.commentary { format!("on/{}", cfg.commentary_every) } else { "off".to_string() }
    );

    let issue = cfg.issue_view().await.context("fetching issue")?;
    if cfg.cwd.is_none() {
        match cfg.workspace_fallback(&issue).await {
            Ok(p) => cfg.cwd = Some(p),
            Err(e) if cfg.allow_no_workspace => {
                println!("zeroclaw: no workspace ({e}); running comment-only");
            }
            Err(e) => return Err(e),
        }
    }
    let ident = issue.get("identifier").and_then(|v| v.as_str()).unwrap_or(&cfg.issue).to_string();
    let desc = issue.get("description").and_then(|v| v.as_str()).unwrap_or(&cfg.body).to_string();
    let title = issue.get("title").and_then(|v| v.as_str()).map(str::to_string).unwrap_or(cfg.title.clone());
    println!("zeroclaw: issue {} — {}", ident, trunc(&title, 80));

    let system = format!(
        "You are zeroclaw, the Rust agent behind a Paperclip adapter. You are working issue {ident} of company {}.\n\
         You run on the 9router gateway model `{}`. Workspace root (the only place you may read or write): {}\n\
         Tools: read_file(path, offset?, limit?), write_file(path, content), patch(path, old, new), shell(command), \
         paperclip_comment(body), paperclip_set_status(status, comment?), finish(summary).\n\
         Rules: read before you write; keep diffs minimal; verify with a real command (cargo build/test, git status) before claiming success; \
         never invent command output; do not commit or push unless the card asks; \
         never print credential files (use `jq keys` to inspect structure, never `cat`); \
         call finish when the acceptance is met or you are genuinely blocked, naming which and why.",
        cfg.company,
        cfg.model,
        cwd_label
    );
    let user = format!("Title: {title}\n\n{desc}");
    let mut messages: Vec<Value> = vec![json!({"role":"system","content":system}), json!({"role":"user","content":user})];

    let mut done = false;
    let mut empty_replies = 0usize;
    let mut stalled_text = 0usize;
    let mut tool_count = 0usize;
    let mut commentary_fired = false;
    let mut wrap_up_nudged = false;
    let wrap_up_at = cfg.max_steps.saturating_sub(12).max(1);
    for step in 1..=cfg.max_steps {
        // Land the work before the budget dies: a run that writes code but runs out
        // of steps before commit/push destroys its own deliverable.
        if !wrap_up_nudged && step >= wrap_up_at {
            wrap_up_nudged = true;
            println!("zeroclaw: step {} wrap-up nudge", step);
            messages.push(json!({"role":"user","content":"You are 12 steps from the end of this run's budget. Stop exploring: commit what works (`git add -A`, `git commit`), push the branch, post the evidence comment, and call finish(summary). Anything not committed is lost."}));
        }
        let resp = match chat(&cfg, &messages).await {
            Ok(r) => r,
            Err(e) => {
                // Leave the reason on the card: a bare adapter_failed + "blocked"
                // forces a human to dig through run logs to learn why.
                let extra = [cfg.llm_key.clone(), cfg.token.clone()];
                let msg = format!("zeroclaw: gateway call failed at step {step}; stopping without closing the card.\n\n```\n{}\n```", trunc(&redact_secrets(&e.to_string(), &extra), 800));
                cfg.comment(&msg).await.ok();
                return Err(e);
            }
        };
        let (content, calls, finish) = message_content(&resp);
        if !content.trim().is_empty() {
            println!("zeroclaw: step {} thought: {}", step, trunc(&content, 300));
        }
        if calls.is_empty() && content.trim().is_empty() {
            // An empty assistant message is a stall, not a completion: never close
            // the card on it (that is how a failed build got recorded as done).
            // Back off between nudges — upstreams like `cheap` go quiet in bursts.
            empty_replies += 1;
            println!("zeroclaw: step {} empty reply ({}/{}) finish_reason={:?} raw_len={}", step, empty_replies, EMPTY_REPLIES_MAX, finish, resp.to_string().len());
            if empty_replies > EMPTY_REPLIES_MAX {
                cfg.comment("zeroclaw: the model kept returning empty replies; stopping without closing the card.")
                    .await
                    .ok();
                bail!("empty model replies");
            }
            tokio::time::sleep(std::time::Duration::from_secs(3 * empty_replies as u64)).await;
            messages.push(json!({"role":"assistant","content":"(empty)"}));
            messages.push(json!({"role":"user","content":"Your last reply was empty. Call a tool (read_file/write_file/patch/shell/paperclip_comment) or call finish with a summary. Do not answer with nothing."}));
            continue;
        }
        empty_replies = 0;
        if calls.is_empty() {
            // Text without a tool call is not a completion either: only `finish`
            // closes a card. Narration like "next: branch …" used to mark a card
            // done with zero work; nudge and keep the run alive.
            stalled_text += 1;
            println!("zeroclaw: step {} narrated without a tool call ({}/4)", step, stalled_text);
            if stalled_text > 4 {
                cfg.comment("zeroclaw: four replies narrated work without calling a tool or finish; stopping without closing the card.")
                    .await
                    .ok();
                bail!("model narrated without acting");
            }
            messages.push(json!({"role":"assistant","content":content}));
            messages.push(json!({"role":"user","content":"You described work but called no tool. Do it now with a tool call (read_file/write_file/patch/shell). Only call finish(summary) when the card's acceptance is actually met with evidence."}));
            continue;
        }
        stalled_text = 0;
        messages.push(json!({"role":"assistant","content":content,"tool_calls":calls}));
        let mut batch: Vec<String> = Vec::new();
        let batch_len = calls.len();
        for call in &calls {
            let name = call.pointer("/function/name").and_then(|v| v.as_str()).unwrap_or("");
            let raw_args = call.pointer("/function/arguments").and_then(|v| v.as_str()).unwrap_or("{}");
            let args: Value = serde_json::from_str(raw_args).unwrap_or_else(|_| json!({}));
            let id = call.get("id").and_then(|v| v.as_str()).unwrap_or("call").to_string();
            let payload = if name == "finish" {
                let s = args.get("summary").and_then(|v| v.as_str()).unwrap_or("done");
                match cfg.set_status("done", Some(s)).await {
                    Ok(()) => {
                        done = true;
                        json!({"ok": true, "result": "finished"})
                    }
                    Err(e) => json!({"ok": false, "error": e.to_string()}),
                }
            } else {
                match run_tool(&cfg, name, &args).await {
                    Ok(v) => {
                        let extra = [cfg.llm_key.clone(), cfg.token.clone()];
                        let shown = redact_secrets(&v, &extra);
                        println!("zeroclaw: [{}] {}", name, trunc(&shown.replace('\n', " "), 160));
                        json!({"ok": true, "result": shown})
                    }
                    Err(e) => json!({"ok": false, "error": redact_secrets(&e.to_string(), &[cfg.llm_key.clone(), cfg.token.clone()])}),
                }
            };
            messages.push(json!({"role":"tool","tool_call_id":id,"content":payload.to_string()}));
            let brief = payload
                .pointer("/result")
                .or_else(|| payload.pointer("/error"))
                .and_then(|v| v.as_str())
                .unwrap_or("");
            batch.push(format!("{}: {}", name, trunc(&brief.replace('\n', " "), 70)));
        }
        if done {
            break;
        }
        // Mirror progress to the card: the first batch always, then every N tool
        // calls. The UI chat pane renders comments and zeroclaw sends no chat text,
        // so without this a run looks idle no matter how much it is doing.
        tool_count += batch_len;
        if cfg.commentary && !batch.is_empty() && (!commentary_fired || tool_count % cfg.commentary_every == 0) {
            commentary_fired = true;
            let line = format!("progress · step {step} ({} tool calls) — {}", tool_count, batch.join(" | "));
            cfg.comment(&line).await.ok();
        }
    }

    if !done {
        let note = format!("zeroclaw stopped after {} steps without finishing; the card needs a human look.", cfg.max_steps);
        cfg.comment(&note).await.ok();
        bail!("max steps reached without finish");
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lenient_parses_plain_and_sse() {
        assert!(parse_lenient(r#"{"a":1}"#).is_some());
        let sse = "data: {\"a\":1}\n\ndata: {\"b\":2}\n\ndata: [DONE]\n";
        assert_eq!(parse_lenient(sse).unwrap()["b"], 2);
        let nd = "{\"x\":1}\n{\"y\":2}\n";
        assert_eq!(parse_lenient(nd).unwrap()["y"], 2);
        assert!(parse_lenient("not json").is_none());
    }

    #[test]
    fn redacts_credential_values() {
        let src = r#"{"refresh_token":"1//abc123DEF456","client_secret":"GOCSPX-xyz987","note":"keep"}"#;
        let out = redact_secrets(src, &[]);
        assert!(!out.contains("abc123DEF456"));
        assert!(!out.contains("GOCSPX-xyz987"));
        assert!(out.contains("REDACTED"));
        assert!(out.contains("keep"));
        let out2 = redact_secrets("token sk-f3e123456789abcd", &["sk-f3e123456789abcd".into()]);
        assert!(!out2.contains("sk-f3e123456789abcd"));
    }

    #[test]
    fn split_args_handles_quotes() {
        assert_eq!(
            split_args("git commit -m \"a b\"").unwrap(),
            vec!["git", "commit", "-m", "a b"]
        );
        assert!(split_args("git commit -m \"unbalanced").is_err());
    }

    #[test]
    fn resolve_blocks_escapes() {
        let dir = std::env::temp_dir().join(format!("zc-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let cfg = Cfg {
            api: String::new(),
            token: String::new(),
            run_id: String::new(),
            company: String::new(),
            issue: String::new(),
            model: String::new(),
            llm_base: String::new(),
            llm_key: String::new(),
            max_steps: 1,
            title: String::new(),
            body: String::new(),
            cwd: Some(dir.canonicalize().unwrap()),
            allow_no_workspace: false,
            shell_timeout: 60,
            commentary: false,
            commentary_every: 4,
        };
        assert!(cfg.resolve("ok.txt").is_ok());
        assert!(cfg.resolve("../escape.txt").is_err());
        assert!(cfg.resolve("/etc/passwd").is_err());
        std::fs::remove_dir_all(cfg.cwd.clone().unwrap()).ok();
    }
}
