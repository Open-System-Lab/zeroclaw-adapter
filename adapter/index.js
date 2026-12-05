#!/usr/bin/env node
// Paperclip external adapter plugin for zeroclaw.
//
// This file is the Paperclip registration glue: it exports the adapter module
// (type, execute, testEnvironment, models). All agent work happens in the Rust
// engine (../src/main.rs); execute() only spawns it with the run context.

import { spawn, spawnSync } from "node:child_process";
import { existsSync, readFileSync } from "node:fs";
import path from "node:path";
import { fileURLToPath } from "node:url";

const here = path.dirname(fileURLToPath(import.meta.url));
const repoRoot = path.resolve(here, "..");
const BINARY_CANDIDATES = [
  process.env.ZEROCLAW_BIN,
  path.join(repoRoot, "target/release/zeroclaw"),
  path.join(repoRoot, "target/debug/zeroclaw"),
  "/usr/local/bin/zeroclaw",
  "/home/ubuntu/.local/bin/zeroclaw",
].filter(Boolean);

function findBinary() {
  const hit = BINARY_CANDIDATES.find((p) => existsSync(p));
  if (hit) return hit;
  const probe = spawnSync("zeroclaw", ["--version"], { stdio: "ignore" });
  if (probe.error || probe.status !== 0) return null;
  return "zeroclaw";
}

function loadGatewayEnv() {
  const out = {};
  const file = path.join(process.env.HOME ?? "", ".config/zeroclaw/9router.env");
  if (!existsSync(file)) return out;
  for (const line of readFileSync(file, "utf8").split("\n")) {
    const l = line.trim();
    if (!l || l.startsWith("#")) continue;
    const i = l.indexOf("=");
    if (i < 1) continue;
    out[l.slice(0, i).trim()] = l.slice(i + 1).trim().replace(/^"|"$/g, "");
  }
  return out;
}

const MODELS = [
  { id: "cheap", label: "cheap (9router)" },
  { id: "free", label: "free (9router)" },
  { id: "ag/claude-sonnet-5-5", label: "claude-sonnet-5-5 via 9router" },
];

const AGENT_DOC = `# zeroclaw agent configuration

Adapter: zeroclaw — a Rust agent engine talking to the 9router gateway.

Core fields:
- model (text, required): gateway model id, e.g. cheap, free, ag/claude-sonnet-5-5
- baseUrl (text, optional): OpenAI-compatible gateway base URL (default http://127.0.0.1:20129/v1)
- apiKey (text, optional): gateway key; falls back to ~/.config/zeroclaw/9router.env
- timeoutSec (number, optional): run timeout in seconds (default 1800)
- maxSteps (number, optional): tool-loop budget (default 24)
- cwd (text, optional): workspace root; otherwise the run's project workspace env is used

Tools (v0.2): read_file / write_file / patch / shell (allowlisted: git, cargo, rustc,
ls, cat, head, tail, rg, grep, find, wc, sort, diff, jq, mkdir, cp, mv, pwd) plus
paperclip_comment / paperclip_set_status / finish. All file paths must resolve inside
the workspace root; shell runs with no metacharacters (no pipes, redirects, chaining).

Set allowNoWorkspace (toggle) only for comment-only cards with no project bound —
otherwise the engine refuses to start rather than falling back to /home/ubuntu.
`;

function buildEnv(ctx, cfg) {
  const gateway = loadGatewayEnv();
  const env = { ...process.env };
  // Drop stale paperclip runtime values from the parent; set only ours.
  for (const k of Object.keys(env)) if (k.startsWith("ZEROCLAW_")) delete env[k];
  const ctxCtx = ctx.context ?? {};
  env.ZEROCLAW_API_URL = process.env.PAPERCLIP_API_URL ?? "http://127.0.0.1:3100";
  env.ZEROCLAW_RUN_TOKEN = ctx.authToken ?? "";
  env.ZEROCLAW_RUN_ID = ctx.runId ?? "";
  env.ZEROCLAW_COMPANY_ID = ctx.agent?.companyId ?? "";
  env.ZEROCLAW_AGENT_ID = ctx.agent?.id ?? "";
  env.ZEROCLAW_ISSUE_ID = ctxCtx.issueId ?? ctxCtx.taskId ?? "";
  env.ZEROCLAW_TASK_TITLE = ctxCtx.taskTitle ?? "";
  env.ZEROCLAW_TASK_BODY = ctxCtx.taskBody ?? "";
  env.ZEROCLAW_MODEL = String(cfg.model ?? "cheap");
  env.ZEROCLAW_LLM_BASE = String(cfg.baseUrl ?? gateway.ZEROCLAW_BASE_URL ?? "");
  env.ZEROCLAW_LLM_KEY = String(cfg.apiKey ?? gateway.ZEROCLAW_API_KEY ?? "");
  if (cfg.maxSteps !== undefined && cfg.maxSteps !== null) env.ZEROCLAW_MAX_STEPS = String(cfg.maxSteps);
  if (cfg.shellTimeoutSec !== undefined && cfg.shellTimeoutSec !== null) env.ZEROCLAW_SHELL_TIMEOUT = String(cfg.shellTimeoutSec);
  if (cfg.allowNoWorkspace === true) env.ZEROCLAW_ALLOW_NO_WORKSPACE = "1";
  // Mirror progress onto the card so the board chat pane shows movement.
  if (cfg.commentary === true) {
    env.ZEROCLAW_COMMENTARY = "1";
    if (cfg.commentaryEvery) env.ZEROCLAW_COMMENTARY_EVERY = String(cfg.commentaryEvery);
  }
  // Workspace pin: config wins, then Paperclip's workspace env, then context.
  const cwd = resolveWorkspaceCwd(ctx, cfg);
  if (cwd) env.ZEROCLAW_WORKSPACE_CWD = cwd;
  // Paperclip's own env must keep winning for PAPERCLIP_* keys it assigned.
  if (process.env.PAPERCLIP_API_URL) env.PAPERCLIP_API_URL = process.env.PAPERCLIP_API_URL;
  return env;
}

function resolveWorkspaceCwd(ctx, cfg) {
  if (typeof cfg.cwd === "string" && cfg.cwd.trim()) return cfg.cwd.trim();
  const ws = ctx.context?.paperclipWorkspace;
  const fromWs = ws && typeof ws === "object" ? ws.cwd : undefined;
  const ctxCtx = ctx.context ?? {};
  for (const v of [process.env.PAPERCLIP_WORKSPACE_CWD, fromWs, cfg.workspaceDir, ctxCtx.workspaceCwd, ctxCtx.cwd]) {
    if (typeof v === "string" && v.trim()) return v.trim();
  }
  return null;
}

function redact(env) {
  const out = { ...env };
  for (const k of ["ZEROCLAW_LLM_KEY", "ZEROCLAW_RUN_TOKEN", "PAPERCLIP_API_KEY"]) {
    if (out[k]) out[k] = "<redacted>";
  }
  return out;
}

export function createServerAdapter() {
  return {
    type: "zeroclaw",
    models: MODELS,
    supportsLocalAgentJwt: true,
    runtimeToolDelivery: "environment",
    agentConfigurationDoc: AGENT_DOC,
    supportsInstructionsBundle: false,

    async execute(ctx) {
      const cfg = ctx.config ?? {};
      const bin = findBinary();
      if (!bin) {
        return {
          exitCode: 127,
          signal: null,
          timedOut: false,
          errorMessage: "zeroclaw binary not found (build it, or set ZEROCLAW_BIN)",
        };
      }
      const env = buildEnv(ctx, cfg);
      const timeoutSec = Number(cfg.timeoutSec ?? 1800);
      const cwd = env.ZEROCLAW_WORKSPACE_CWD ?? process.cwd();
      const args = [];
      await ctx.onMeta?.({
        adapterType: "zeroclaw",
        command: bin,
        commandArgs: args,
        cwd,
        env: redact(env),
      });
      await ctx.onSpawn?.({ pid: 0, processGroupId: null, startedAt: new Date().toISOString() });

      return await new Promise((resolve) => {
        const child = spawn(bin, args, { cwd, env, stdio: ["ignore", "pipe", "pipe"] });
        let out = "";
        let err = "";
        let timedOut = false;
        const timer = setTimeout(() => {
          timedOut = true;
          child.kill("SIGTERM");
        }, timeoutSec * 1000);
        const abort = () => child.kill("SIGTERM");
        ctx.signal?.addEventListener?.("abort", abort, { once: true });
        child.stdout.on("data", async (d) => {
          out += d;
          await ctx.onLog?.("stdout", d.toString());
        });
        child.stderr.on("data", async (d) => {
          err += d;
          await ctx.onLog?.("stderr", d.toString());
        });
        child.on("error", (e) => {
          clearTimeout(timer);
          resolve({ exitCode: 127, signal: null, timedOut: false, errorMessage: String(e?.message ?? e) });
        });
        child.on("close", (code, signal) => {
          clearTimeout(timer);
          ctx.signal?.removeEventListener?.("abort", abort);
          if (timedOut) {
            resolve({ exitCode: code ?? 143, signal, timedOut: true, errorMessage: `Timed out after ${timeoutSec}s` });
            return;
          }
          if ((code ?? 0) !== 0) {
            resolve({
              exitCode: code ?? 1,
              signal,
              timedOut: false,
              errorMessage: `zeroclaw exited with code ${code ?? -1}`,
              resultJson: { stdout: out.slice(-4000), stderr: err.slice(-4000) },
            });
            return;
          }
          resolve({ exitCode: 0, signal, timedOut: false, resultJson: { stdout: out.slice(-4000) } });
        });
      });
    },

    async testEnvironment(ctx) {
      const checks = [];
      const bin = findBinary();
      if (!bin) {
        return { status: "fail", checks: [{ level: "error", code: "binary_missing", message: "zeroclaw binary not found" }] };
      }
      checks.push({ level: "info", code: "binary_found", message: `zeroclaw binary at ${bin}` });
      const probe = spawnSync(bin, ["--version"], { encoding: "utf8" });
      if (probe.status !== 0) {
        return {
          status: "fail",
          checks: [...checks, { level: "error", code: "binary_broken", message: `zeroclaw --version failed: ${probe.stderr || probe.error}` }],
        };
      }
      checks.push({ level: "info", code: "binary_version", message: probe.stdout.trim() });
      const gateway = loadGatewayEnv();
      const base = ctx.config?.baseUrl ?? gateway.ZEROCLAW_BASE_URL;
      const key = ctx.config?.apiKey ?? gateway.ZEROCLAW_API_KEY;
      if (!base || !key) {
        return {
          status: "fail",
          checks: [...checks, { level: "error", code: "gateway_unconfigured", message: "No gateway base URL/key (config or ~/.config/zeroclaw/9router.env)" }],
        };
      }
      try {
        const r = await fetch(`${String(base).replace(/\/$/, "")}/models`, { headers: { authorization: `Bearer ${key}` } });
        if (!r.ok) {
          return { status: "fail", checks: [...checks, { level: "error", code: "gateway_rejected", message: `gateway /models returned HTTP ${r.status}` }] };
        }
        const j = await r.json();
        const ids = (j.data ?? []).map((m) => m.id);
        const wanted = String(ctx.config?.model ?? "cheap");
        checks.push({ level: "info", code: "gateway_ok", message: `gateway lists ${ids.length} models` });
        if (!ids.includes(wanted)) {
          return { status: "fail", checks: [...checks, { level: "error", code: "model_missing", message: `model "${wanted}" not served by the gateway` }] };
        }
        checks.push({ level: "info", code: "model_ok", message: `model "${wanted}" available` });
      } catch (e) {
        return { status: "fail", checks: [...checks, { level: "error", code: "gateway_unreachable", message: String(e?.message ?? e) }] };
      }
      return { status: "pass", checks };
    },
  };
}
