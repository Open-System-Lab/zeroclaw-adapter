//! zeroclaw — a Paperclip adapter engine in Rust.
//!
//! Paperclip hands a run to a child process (env + wake context). This binary:
//!   1. reads the issue it was dispatched for,
//!   2. drives a chat-completions loop against the 9router gateway with three
//!      tools (comment / set status / finish),
//!   3. applies the tool calls through the Paperclip API with the run's token.
//!
//! Every input arrives through the environment: the JS shim in `adapter/`
//! builds it from the adapter execution context.

use anyhow::{anyhow, bail, Context, Result};
use serde_json::{json, Value};

const MAX_STEPS_DEFAULT: usize = 8;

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
}

fn env_or(key: &str, default: &str) -> String {
    match std::env::var(key) {
        Ok(v) if !v.trim().is_empty() => v.trim().to_string(),
        _ => default.to_string(),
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

fn load_env_file(path: &std::path::Path) -> Vec<(String, String)> {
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
        for (k, v) in load_env_file(&std::path::Path::new(&home).join(".config/zeroclaw/9router.env")) {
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
}

fn trunc(s: &str, n: usize) -> String {
    s.chars().take(n).collect()
}

fn tools() -> Value {
    json!([
        {
            "type": "function",
            "function": {
                "name": "paperclip_comment",
                "description": "Post a comment on the current Paperclip issue. Use for progress notes and findings.",
                "parameters": {
                    "type": "object",
                    "properties": { "body": { "type": "string", "description": "markdown comment body" } },
                    "required": ["body"]
                }
            }
        },
        {
            "type": "function",
            "function": {
                "name": "paperclip_set_status",
                "description": "Move the issue: in_progress while working, done when the task is finished.",
                "parameters": {
                    "type": "object",
                    "properties": {
                        "status": { "type": "string", "enum": ["in_progress", "done"] },
                        "comment": { "type": "string", "description": "optional comment stored with the transition" }
                    },
                    "required": ["status"]
                }
            }
        },
        {
            "type": "function",
            "function": {
                "name": "finish",
                "description": "End the run. Posts the summary as the final comment and marks the issue done.",
                "parameters": {
                    "type": "object",
                    "properties": { "summary": { "type": "string" } },
                    "required": ["summary"]
                }
            }
        }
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

fn message_content(resp: &Value) -> (String, Vec<Value>) {
    let msg = resp
        .get("choices")
        .and_then(|c| c.get(0))
        .and_then(|c| c.get("message"))
        .cloned()
        .unwrap_or_else(|| json!({}));
    let content = msg.get("content").and_then(|c| c.as_str()).unwrap_or("").to_string();
    let calls = msg.get("tool_calls").and_then(|t| t.as_array()).cloned().unwrap_or_default();
    (content, calls)
}

#[tokio::main]
async fn main() -> Result<()> {
    if std::env::args().any(|a| a == "--version") {
        println!("zeroclaw {}", env!("CARGO_PKG_VERSION"));
        return Ok(());
    }
    let cfg = cfg()?;
    println!(
        "zeroclaw {} | issue {} | model {} | gateway {}",
        env!("CARGO_PKG_VERSION"),
        cfg.issue,
        cfg.model,
        cfg.llm_base
    );

    let issue = cfg.issue_view().await.context("fetching issue")?;
    let ident = issue.get("identifier").and_then(|v| v.as_str()).unwrap_or(&cfg.issue).to_string();
    let desc = issue.get("description").and_then(|v| v.as_str()).unwrap_or(&cfg.body).to_string();
    let title = issue.get("title").and_then(|v| v.as_str()).map(str::to_string).unwrap_or(cfg.title.clone());
    println!("zeroclaw: issue {} — {}", ident, trunc(&title, 80));

    let system = format!(
        "You are zeroclaw, the Rust agent behind a Paperclip adapter. You are working issue {ident} of company {}.\n\
         You run on the 9router gateway model `{}`.\n\
         Tools: paperclip_comment(body), paperclip_set_status(status, comment?), finish(summary).\n\
         Rules: work in small verified steps; comment only durable facts (what you checked, what you ran); never invent output; \
         call finish when the card's acceptance is met or the work is genuinely blocked, stating which.",
        cfg.company, cfg.model
    );
    let user = format!("Title: {title}\n\n{desc}");
    let mut messages: Vec<Value> = vec![json!({"role":"system","content":system}), json!({"role":"user","content":user})];

    let mut done = false;
    for step in 1..=cfg.max_steps {
        let resp = chat(&cfg, &messages).await?;
        let (content, calls) = message_content(&resp);
        if !content.trim().is_empty() {
            println!("zeroclaw: step {} thought: {}", step, trunc(&content, 200));
        }
        if calls.is_empty() {
            let summary = if content.trim().is_empty() { "zeroclaw finished without a summary.".to_string() } else { content };
            cfg.set_status("done", Some(&summary)).await?;
            done = true;
            break;
        }
        messages.push(json!({"role":"assistant","content":content,"tool_calls":calls}));
        for call in &calls {
            let name = call.pointer("/function/name").and_then(|v| v.as_str()).unwrap_or("");
            let raw_args = call.pointer("/function/arguments").and_then(|v| v.as_str()).unwrap_or("{}");
            let args: Value = serde_json::from_str(raw_args).unwrap_or_else(|_| json!({}));
            let id = call.get("id").and_then(|v| v.as_str()).unwrap_or("call").to_string();
            let result = match name {
                "paperclip_comment" => {
                    let b = args.get("body").and_then(|v| v.as_str()).unwrap_or("");
                    cfg.comment(b).await.map(|_| "comment posted".to_string())
                }
                "paperclip_set_status" => {
                    let s = args.get("status").and_then(|v| v.as_str()).unwrap_or("in_progress");
                    let c = args.get("comment").and_then(|v| v.as_str());
                    cfg.set_status(s, c).await.map(|_| format!("status set to {s}"))
                }
                "finish" => {
                    let s = args.get("summary").and_then(|v| v.as_str()).unwrap_or("done");
                    cfg.set_status("done", Some(s)).await.map(|_| "finished".to_string())
                }
                other => Err(anyhow!("unknown tool {other}")),
            };
            let payload = match result {
                Ok(ok) => {
                    if name == "finish" {
                        done = true;
                    }
                    json!({"ok": true, "result": ok})
                }
                Err(e) => json!({"ok": false, "error": e.to_string()}),
            };
            messages.push(json!({"role":"tool","tool_call_id":id,"content":payload.to_string()}));
        }
        if done {
            break;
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
}
