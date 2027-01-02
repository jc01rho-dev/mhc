#!/usr/bin/env bun
// SPDX-License-Identifier: MIT
//
// mhc mass-ulw baseline: ranked user-facing paths measured against a real mhc binary.
//
// Paths are ordered by how often a normal session hits them times what they cost:
//   1. rpc_cold_start      every `mhc --mode rpc` launch (gateway task workers, headless use)
//   2. rpc_resume          resuming a long session (`--session`, the daily continue path)
//   3. scripted_tool_turn  one prompt turn: model stream -> tool call -> final answer
//   4. rpc_bash_roundtrip  repeated RPC `bash` commands on one live session
//
// Every run records wall time, CPU (user+sys), peak RSS and process exit cost, with a
// warm-up run excluded so one-time fixture setup (caches, downloads) does not skew min-of-N.
// Startup phase breakdown is captured once with MAHO_TIMING=1.
//
// Usage:
//   bun tools/massulw/baseline.mjs --bin /abs/path/mhc [--runs 5] [--label before] \
//       [--out /abs/result.json] [--only rpc_cold_start,rpc_resume]
//
// Host: Linux x86_64 with GNU /usr/bin/time and network access for the built-in MCP
// catalog refresh a normal user also pays for.

import { spawn, execFileSync } from "node:child_process";
import { createHash } from "node:crypto";
import {
  existsSync,
  mkdirSync,
  mkdtempSync,
  readFileSync,
  rmSync,
  statSync,
  writeFileSync,
} from "node:fs";
import { arch, cpus, hostname, loadavg, platform, release, tmpdir, totalmem } from "node:os";
import { join, resolve } from "node:path";

const PATH_ROWS = [
  {
    id: "rpc_cold_start",
    rank: 1,
    description: "spawn `mhc --mode rpc --offline --no-session`, wait for get_state, close stdin",
  },
  {
    id: "rpc_resume",
    rank: 2,
    description: "spawn `mhc --mode rpc --offline --session <240-message fixture>`, wait for get_tree",
  },
  {
    id: "scripted_tool_turn",
    rank: 3,
    description: "one RPC prompt turn against a local scripted model: bash tool call, then final answer",
  },
  {
    id: "rpc_bash_roundtrip",
    rank: 4,
    description: "20 sequential RPC `bash` requests (`printf`) on one live session",
  },
];

function parseArgs(argv) {
  const options = { runs: 5, label: "before", only: null, out: null, bin: null };
  for (let i = 0; i < argv.length; i++) {
    const arg = argv[i];
    if (arg === "--bin") options.bin = argv[++i];
    else if (arg === "--runs") options.runs = Number(argv[++i]);
    else if (arg === "--label") options.label = argv[++i];
    else if (arg === "--out") options.out = argv[++i];
    else if (arg === "--only") options.only = argv[++i].split(",").filter(Boolean);
    else throw new Error(`Unknown argument: ${arg}`);
  }
  if (!options.bin) throw new Error("--bin <path-to-mhc> is required");
  if (!Number.isInteger(options.runs) || options.runs < 1) throw new Error("--runs must be >= 1");
  options.bin = resolve(options.bin);
  if (!existsSync(options.bin)) throw new Error(`mhc binary not found: ${options.bin}`);
  return options;
}

const sleep = (ms) => new Promise((resolveSleep) => setTimeout(resolveSleep, ms));

function percentile(sorted, p) {
  if (sorted.length === 0) return null;
  const index = Math.min(sorted.length - 1, Math.max(0, Math.ceil((p / 100) * sorted.length) - 1));
  return sorted[index];
}

function summarize(values) {
  const clean = values.filter((value) => typeof value === "number" && Number.isFinite(value));
  const sorted = [...clean].sort((a, b) => a - b);
  const rounded = (value) => (value === null ? null : Math.round(value * 100) / 100);
  return {
    min: rounded(sorted[0] ?? null),
    p50: rounded(percentile(sorted, 50)),
    max: rounded(sorted[sorted.length - 1] ?? null),
    n: clean.length,
    values: clean.map(rounded),
  };
}

const launchEnv = (root, agentDir) => ({
  PATH: process.env.PATH ?? "/usr/local/bin:/usr/bin:/bin",
  HOME: root,
  TMPDIR: process.env.TMPDIR ?? "/tmp",
  LANG: "C.UTF-8",
  TERM: "dumb",
  MAHO_CODING_AGENT_DIR: agentDir,
  MAHO_MEMORY_HOME: join(root, "memory"),
  PI_OFFLINE: "1",
  SENPI_OFFLINE: "1",
  PI_TELEMETRY: "0",
});

function writeModels(agentDir, baseUrl) {
  writeFileSync(
    join(agentDir, "models.json"),
    JSON.stringify({
      providers: {
        offline: {
          api: "openai-completions",
          baseUrl,
          apiKey: "fixture",
          models: [
            {
              id: "offline",
              reasoning: false,
              input: ["text"],
              contextWindow: 128000,
              maxTokens: 4096,
            },
          ],
        },
      },
    }),
  );
}

function makeFixture(root, baseUrl) {
  const agentDir = join(root, "agent");
  mkdirSync(join(agentDir, "omo-senpi", "omo-native"), { recursive: true });
  mkdirSync(join(root, "memory"), { recursive: true });
  writeFileSync(join(agentDir, "omo-senpi", "omo-native", "onboarding-completed"), "");
  writeModels(agentDir, baseUrl);
  return agentDir;
}

function sessionRecords(cwd, turns) {
  const stamp = "2026-10-10T00:00:00.000Z";
  const records = [
    {
      type: "session",
      version: 3,
      id: "01a0d11a-4780-7ed0-962e-cf60e634e699",
      timestamp: stamp,
      cwd,
    },
    { type: "model_change", id: "model", parentId: null, timestamp: stamp, provider: "offline", modelId: "offline" },
    { type: "thinking_level_change", id: "thinking", parentId: "model", timestamp: stamp, thinkingLevel: "off" },
  ];
  let parentId = "thinking";
  const answer =
    "The port keeps the renderer deterministic across resize events and records every redraw phase for parity checks. ";
  for (let turn = 0; turn < turns; turn++) {
    const userId = `u${turn}`;
    const assistantId = `a${turn}`;
    records.push({
      type: "message",
      id: userId,
      parentId,
      timestamp: stamp,
      message: { role: "user", content: `Question ${turn}: summarize the current change set.`, timestamp: 0 },
    });
    records.push({
      type: "message",
      id: assistantId,
      parentId: userId,
      timestamp: stamp,
      message: {
        role: "assistant",
        content: [{ type: "text", text: `${answer}${answer} (answer ${turn})` }],
        api: "openai-completions",
        provider: "offline",
        model: "offline",
        usage: {
          input: 0,
          output: 0,
          cacheRead: 0,
          cacheWrite: 0,
          totalTokens: 0,
          cost: { input: 0, output: 0, cacheRead: 0, cacheWrite: 0, total: 0 },
        },
        stopReason: "stop",
        timestamp: 0,
      },
    });
    parentId = assistantId;
  }
  return records;
}

function parseGnuTime(text) {
  const field = (name) => {
    const match = text.match(new RegExp(`${name}:\\s*([0-9.]+)`));
    return match ? Number(match[1]) : null;
  };
  return {
    userSec: field("User time \\(seconds\\)"),
    sysSec: field("System time \\(seconds\\)"),
    maxRssKb: field("Maximum resident set size \\(kbytes\\)"),
  };
}

function parseStartupPhases(stderrText) {
  const lines = stderrText.split("\n");
  const start = lines.findIndex((line) => line.includes("Startup Timings: main"));
  if (start < 0) return null;
  const phases = {};
  for (let i = start + 1; i < lines.length; i++) {
    const line = lines[i];
    if (line.startsWith("---")) break;
    const match = line.match(/^\s{2}([^:]+): (\d+)ms$/);
    if (match) phases[match[1]] = Number(match[2]);
    if (line.includes("TOTAL:")) phases.TOTAL = Number(line.replace(/[^0-9]/g, ""));
  }
  return phases;
}

class RpcChild {
  constructor(binary, args, cwd, env, statsPath) {
    this.statsPath = statsPath;
    this.child = spawn("/usr/bin/time", ["-v", "-o", statsPath, "--", binary, ...args], {
      cwd,
      env,
      detached: true,
      stdio: ["pipe", "pipe", "pipe"],
    });
    this.stdout = "";
    this.stderr = "";
    this.lineBuffer = "";
    this.pending = new Map();
    this.listeners = new Set();
    this.events = [];
    this.exited = new Promise((resolveExit) => {
      this.child.on("exit", (code, signal) => resolveExit({ code, signal }));
    });
    this.child.stdout.on("data", (chunk) => this.onStdout(chunk));
    this.child.stderr.on("data", (chunk) => {
      this.stderr += chunk.toString();
      if (this.stderr.length > 1_000_000) this.stderr = this.stderr.slice(-500_000);
    });
  }

  onStdout(chunk) {
    this.lineBuffer += chunk.toString();
    let index;
    while ((index = this.lineBuffer.indexOf("\n")) >= 0) {
      const line = this.lineBuffer.slice(0, index).trim();
      this.lineBuffer = this.lineBuffer.slice(index + 1);
      if (!line) continue;
      let frame;
      try {
        frame = JSON.parse(line);
      } catch {
        continue;
      }
      if (frame.type === "response" && this.pending.has(frame.id)) {
        const resolveResponse = this.pending.get(frame.id);
        this.pending.delete(frame.id);
        resolveResponse(frame);
        continue;
      }
      this.events.push(frame);
      if (this.events.length > 200) this.events.splice(0, this.events.length - 200);
      for (const listener of [...this.listeners]) listener(frame);
    }
  }

  request(id, type, fields = {}, timeoutMs = 30000) {
    return new Promise((resolveResponse, reject) => {
      const timer = setTimeout(() => {
        this.pending.delete(id);
        reject(new Error(`RPC timeout: ${type} (${timeoutMs}ms)`));
      }, timeoutMs);
      this.pending.set(id, (frame) => {
        clearTimeout(timer);
        resolveResponse(frame);
      });
      this.child.stdin.write(`${JSON.stringify({ id, type, ...fields })}\n`);
    });
  }

  waitFor(predicate, timeoutMs = 30000) {
    return new Promise((resolveEvent, reject) => {
      const timer = setTimeout(() => {
        this.listeners.delete(listener);
        reject(new Error(`event timeout after ${timeoutMs}ms`));
      }, timeoutMs);
      const listener = (frame) => {
        if (!predicate(frame)) return;
        clearTimeout(timer);
        this.listeners.delete(listener);
        resolveEvent(frame);
      };
      this.listeners.add(listener);
    });
  }

  async close() {
    const closedAt = performance.now();
    this.child.stdin.end();
    const exited = await Promise.race([
      this.exited.then(() => true),
      sleep(20000).then(() => false),
    ]);
    const shutdownMs = performance.now() - closedAt;
    if (!exited) {
      try {
        process.kill(-this.child.pid, "SIGKILL");
      } catch {}
      await this.exited;
    }
    return shutdownMs;
  }

  kill() {
    try {
      process.kill(-this.child.pid, "SIGKILL");
    } catch {}
  }

  processStats() {
    if (!existsSync(this.statsPath)) return {};
    return parseGnuTime(readFileSync(this.statsPath, "utf8"));
  }
}

function runRow(id, row) {
  return { id, ...row };
}

async function measureColdStart({ binary, runs, root, agentDir, statsDir }) {
  const rows = [];
  let phases = null;
  for (let i = -1; i < runs; i++) {
    const statsPath = join(statsDir, `cold-${i + 1}.time`);
    const env = launchEnv(root, agentDir);
    if (i === -1) env.MAHO_TIMING = "1";
    const startedAt = performance.now();
    const rpc = new RpcChild(
      binary,
      ["--mode", "rpc", "--offline", "--provider", "offline", "--model", "offline", "--no-session"],
      root,
      env,
      statsPath,
    );
    try {
      const response = await rpc.request("1", "get_state");
      if (response.success !== true) throw new Error(`get_state failed: ${JSON.stringify(response).slice(0, 200)}`);
      const readyMs = performance.now() - startedAt;
      const shutdownMs = await rpc.close();
      if (i === -1) {
        phases = parseStartupPhases(rpc.stderr);
        continue;
      }
      rows.push({ readyMs, shutdownMs, ...rpc.processStats() });
    } catch (error) {
      rpc.kill();
      throw error;
    }
  }
  return runRow("rpc_cold_start", {
    metrics: {
      readyMs: summarize(rows.map((row) => row.readyMs)),
      shutdownMs: summarize(rows.map((row) => row.shutdownMs)),
      cpuSec: summarize(rows.map((row) => (row.userSec ?? 0) + (row.sysSec ?? 0))),
      maxRssKb: summarize(rows.map((row) => row.maxRssKb)),
    },
    startupPhasesMs: phases,
  });
}

async function measureResume({ binary, runs, root, agentDir, statsDir, sessionSource }) {
  const rows = [];
  for (let i = -1; i < runs; i++) {
    const sessionPath = join(root, `resume-${i + 1}.jsonl`);
    writeFileSync(sessionPath, readFileSync(sessionSource));
    const statsPath = join(statsDir, `resume-${i + 1}.time`);
    const startedAt = performance.now();
    const rpc = new RpcChild(
      binary,
      [
        "--mode",
        "rpc",
        "--offline",
        "--provider",
        "offline",
        "--model",
        "offline",
        "--session",
        sessionPath,
      ],
      root,
      launchEnv(root, agentDir),
      statsPath,
    );
    try {
      const state = await rpc.request("1", "get_state");
      if (state.success !== true) throw new Error(`get_state failed: ${JSON.stringify(state).slice(0, 200)}`);
      const tree = await rpc.request("2", "get_tree");
      if (tree.success !== true) throw new Error(`get_tree failed: ${JSON.stringify(tree).slice(0, 200)}`);
      const readyMs = performance.now() - startedAt;
      const shutdownMs = await rpc.close();
      if (i === -1) continue;
      rows.push({ readyMs, shutdownMs, ...rpc.processStats() });
    } catch (error) {
      rpc.kill();
      throw error;
    }
  }
  return runRow("rpc_resume", {
    metrics: {
      readyMs: summarize(rows.map((row) => row.readyMs)),
      shutdownMs: summarize(rows.map((row) => row.shutdownMs)),
      cpuSec: summarize(rows.map((row) => (row.userSec ?? 0) + (row.sysSec ?? 0))),
      maxRssKb: summarize(rows.map((row) => row.maxRssKb)),
    },
    fixture: { messages: 240 },
  });
}

function scriptedSse(delta, finishReason = null) {
  const frame = {
    id: "massulw-script",
    object: "chat.completion.chunk",
    created: 0,
    model: "offline",
    choices: [{ index: 0, delta, finish_reason: finishReason }],
  };
  return `data: ${JSON.stringify(frame)}\n\n`;
}

async function measureScriptedToolTurn({ binary, runs, root, agentDir, statsDir }) {
  let requests = 0;
  let sawToolResult = false;
  const server = Bun.serve({
    hostname: "127.0.0.1",
    port: 0,
    async fetch(request) {
      const body = await request.json().catch(() => ({}));
      requests++;
      const messages = Array.isArray(body.messages) ? body.messages : [];
      const hasToolResult = messages.some((message) => message?.role === "tool");
      if (hasToolResult) sawToolResult = true;
      const hasTools = Array.isArray(body.tools) && body.tools.length > 0;
      if (!hasToolResult && hasTools) {
        return new Response(
          scriptedSse({ role: "assistant" }) +
            scriptedSse({
              tool_calls: [
                {
                  index: 0,
                  id: "call_1",
                  type: "function",
                  function: { name: "bash", arguments: JSON.stringify({ command: "printf TOOL_OK" }) },
                },
              ],
            }) +
            scriptedSse({}, "tool_calls") +
            "data: [DONE]\n\n",
          { headers: { "content-type": "text/event-stream" } },
        );
      }
      return new Response(
        scriptedSse({ role: "assistant" }) +
          scriptedSse({ content: "SCRIPTED_DONE" }) +
          scriptedSse({}, "stop") +
          "data: [DONE]\n\n",
        { headers: { "content-type": "text/event-stream" } },
      );
    },
  });
  try {
    writeModels(agentDir, `http://127.0.0.1:${server.port}/v1`);
    const rows = [];
    for (let i = -1; i < runs; i++) {
      requests = 0;
      sawToolResult = false;
      const statsPath = join(statsDir, `turn-${i + 1}.time`);
      const rpc = new RpcChild(
        binary,
        ["--mode", "rpc", "--offline", "--provider", "offline", "--model", "offline", "--no-session"],
        root,
        launchEnv(root, agentDir),
        statsPath,
      );
      try {
        const state = await rpc.request("1", "get_state");
        if (state.success !== true) throw new Error("get_state failed");
        let assistantText = "";
        const ended = rpc.waitFor((frame) => {
          if (frame.type === "message_end" && frame.message?.role === "assistant") {
            const content = frame.message.content;
            assistantText =
              typeof content === "string"
                ? content
                : Array.isArray(content)
                  ? content.map((part) => part?.text ?? "").join("")
                  : "";
          }
          return frame.type === "agent_end";
        });
        const promptAt = performance.now();
        const promptResponse = await rpc.request("2", "prompt", { message: "Run the check and report." });
        if (promptResponse.success !== true) throw new Error(`prompt failed: ${JSON.stringify(promptResponse).slice(0, 200)}`);
        await ended;
        const turnMs = performance.now() - promptAt;
        if (!assistantText.includes("SCRIPTED_DONE") || !sawToolResult || requests < 2) {
          throw new Error(`scripted turn mismatch: requests=${requests} tool=${sawToolResult} text=${assistantText.slice(0, 80)}`);
        }
        const shutdownMs = await rpc.close();
        if (i === -1) continue;
        rows.push({ turnMs, shutdownMs, requests, ...rpc.processStats() });
      } catch (error) {
        rpc.kill();
        throw error;
      }
    }
    return runRow("scripted_tool_turn", {
      metrics: {
        turnMs: summarize(rows.map((row) => row.turnMs)),
        shutdownMs: summarize(rows.map((row) => row.shutdownMs)),
        cpuSec: summarize(rows.map((row) => (row.userSec ?? 0) + (row.sysSec ?? 0))),
        maxRssKb: summarize(rows.map((row) => row.maxRssKb)),
      },
      turns: rows.length,
      modelRequestsPerTurn: summarize(rows.map((row) => row.requests)),
    });
  } finally {
    server.stop(true);
  }
}

async function measureBashRoundtrip({ binary, runs, root, agentDir, statsDir }) {
  const rows = [];
  const calls = 20;
  for (let i = -1; i < runs; i++) {
    const statsPath = join(statsDir, `bash-${i + 1}.time`);
    const rpc = new RpcChild(
      binary,
      ["--mode", "rpc", "--offline", "--provider", "offline", "--model", "offline", "--no-session"],
      root,
      launchEnv(root, agentDir),
      statsPath,
    );
    try {
      const state = await rpc.request("start", "get_state");
      if (state.success !== true) throw new Error("get_state failed");
      const latencies = [];
      for (let call = 0; call < calls; call++) {
        const at = performance.now();
        const response = await rpc.request(`b${call}`, "bash", {
          command: `printf RPC_OK_${call}`,
          excludeFromContext: true,
        });
        const elapsed = performance.now() - at;
        if (response.success !== true || response.data?.exitCode !== 0 || response.data?.output !== `RPC_OK_${call}`) {
          throw new Error(`bash RPC mismatch: ${JSON.stringify(response).slice(0, 200)}`);
        }
        latencies.push(elapsed);
      }
      const shutdownMs = await rpc.close();
      if (i === -1) continue;
      rows.push({ latencies, shutdownMs, ...rpc.processStats() });
    } catch (error) {
      rpc.kill();
      throw error;
    }
  }
  const all = rows.flatMap((row) => row.latencies);
  const perRunMin = rows.map((row) => Math.min(...row.latencies));
  return runRow("rpc_bash_roundtrip", {
    metrics: {
      callMs: summarize(all),
      perRunMinMs: summarize(perRunMin),
      shutdownMs: summarize(rows.map((row) => row.shutdownMs)),
      cpuSec: summarize(rows.map((row) => (row.userSec ?? 0) + (row.sysSec ?? 0))),
      maxRssKb: summarize(rows.map((row) => row.maxRssKb)),
    },
    callsPerSession: calls,
    sessions: rows.length,
  });
}

function gitValue(args, cwd) {
  try {
    return execFileSync("git", args, { cwd, encoding: "utf8" }).trim();
  } catch {
    return null;
  }
}

const options = parseArgs(process.argv.slice(2));
const scriptDir = import.meta.dir;
const repoRoot = resolve(scriptDir, "..", "..");
const root = mkdtempSync(join(tmpdir(), "mhc-massulw-"));
const statsDir = join(root, "time");
mkdirSync(statsDir, { recursive: true });
const sessionSource = join(root, "session-source.jsonl");
writeFileSync(sessionSource, sessionRecords(root, 120).map((record) => JSON.stringify(record)).join("\n") + "\n");
const agentDir = makeFixture(root, "http://127.0.0.1:1/v1");
const binaryBytes = statSync(options.bin).size;
const binarySha256 = createHash("sha256").update(readFileSync(options.bin)).digest("hex");

const runners = {
  rpc_cold_start: () => measureColdStart({ binary: options.bin, runs: options.runs, root, agentDir, statsDir }),
  rpc_resume: () =>
    measureResume({ binary: options.bin, runs: options.runs, root, agentDir, statsDir, sessionSource }),
  scripted_tool_turn: () =>
    measureScriptedToolTurn({ binary: options.bin, runs: options.runs, root, agentDir, statsDir }),
  rpc_bash_roundtrip: () =>
    measureBashRoundtrip({ binary: options.bin, runs: options.runs, root, agentDir, statsDir }),
};

const result = {
  label: options.label,
  capturedAt: new Date().toISOString(),
  host: {
    hostname: hostname(),
    os: platform(),
    kernel: release(),
    arch: arch(),
    cpuModel: cpus()[0]?.model ?? "unknown",
    cores: cpus().length,
    memoryGiB: Math.round((totalmem() / 1024 ** 3) * 10) / 10,
    loadavg1: Math.round(loadavg()[0] * 100) / 100,
  },
  binary: { path: options.bin, bytes: binaryBytes, sha256: binarySha256 },
  commit: gitValue(["rev-parse", "HEAD"], repoRoot),
  commitSubject: gitValue(["log", "-1", "--format=%s"], repoRoot),
  runs: options.runs,
  paths: [],
};

try {
  for (const row of PATH_ROWS) {
    if (options.only && !options.only.includes(row.id)) continue;
    const measured = await runners[row.id]();
    result.paths.push({ ...measured, rank: row.rank, description: row.description });
    const summary = Object.entries(measured.metrics)
      .map(([name, stats]) => `${name} min=${stats.min}`)
      .join(" ");
    console.log(`${row.id}: ${summary}`);
    if (measured.startupPhasesMs) {
      console.log(`  startup phases: ${JSON.stringify(measured.startupPhasesMs)}`);
    }
  }
} finally {
  rmSync(root, { recursive: true, force: true });
}

const output = JSON.stringify(result, null, 2);
if (options.out) {
  writeFileSync(resolve(options.out), `${output}\n`);
  console.log(`wrote ${resolve(options.out)}`);
}
console.log(output);
