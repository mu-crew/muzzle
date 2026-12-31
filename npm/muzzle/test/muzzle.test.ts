// Extension tests (spec §Testing "Extension tests"). They drive the real
// muzzle binary: `MUZZLE_BIN`, or target/debug/muzzle from `cargo build`.
// Each test gets a private XDG config and state.
import assert from "node:assert/strict";
import { execFileSync, spawn, spawnSync } from "node:child_process";
import { chmodSync, copyFileSync, existsSync, mkdirSync, mkdtempSync, readdirSync, readFileSync, rmSync, symlinkSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { dirname, join, relative, resolve } from "node:path";
import { afterEach, beforeEach, test } from "node:test";
import { fileURLToPath } from "node:url";

import {
  createExtension,
  evaluateAdvice,
  findMuzzle,
  forCall,
  formatQueueStatus,
  forwardsStatus,
  GUARD,
  localStatePath,
  lastRunConfigHash,
  parseMuzzleStatus,
  REMOTE_BASH,
  REMOTE_MUZZLE_STATUS,
  reportName,
  resultLine,
  stateHasWaiters,
} from "../extension/muzzle.ts";

const here = dirname(fileURLToPath(import.meta.url));
const BIN = process.env.MUZZLE_BIN ?? resolve(here, "../../../target/debug/muzzle");
assert.ok(existsSync(BIN), `no muzzle binary at ${BIN}; run cargo build or set MUZZLE_BIN`);

const CONFIG = `
[[rule]]
name = "gate"
match = 'fake-gate'
slots = 1
`;

let home: string;
const shutdowns = new Set<() => Promise<void>>();
beforeEach(() => {
  home = mkdtempSync(join(tmpdir(), "muzzle-ext-test-"));
  mkdirSync(join(home, "config/muzzle"), { recursive: true });
  writeFileSync(join(home, "config/muzzle/config.toml"), CONFIG);
  process.env.XDG_CONFIG_HOME = join(home, "config");
  process.env.XDG_STATE_HOME = join(home, "state");
  // A test run under muzzle must not read as nested.
  delete process.env.MUZZLE_HOLD;
  delete process.env.MUZZLE_CLASS;
  delete process.env.MUZZLE_PI;
  // Each test loads a fresh copy; the process-wide claim would refuse it.
  delete (globalThis as any)[GUARD];
  delete (globalThis as any)[REMOTE_BASH];
  delete (globalThis as any)[REMOTE_MUZZLE_STATUS];
});

afterEach(async () => {
  try {
    await Promise.all([...shutdowns].map((shutdown) => shutdown()));
  } finally {
    shutdowns.clear();
    rmSync(home, { recursive: true, force: true });
  }
});

type Handler = (event: any, ctx: any) => any;

/** Just enough of ExtensionAPI and ExtensionContext for this extension. */
function load(
  findBinary: () => string | null = () => BIN,
  handlers: Record<string, Handler[]> = {},
  opts: {
    mode?: string;
    hasUI?: boolean;
    terminal?: string[];
    queuePollMs?: number;
    statePath?: () => string;
    adviseDelayMs?: number;
    adviseTtlMs?: number;
    unwrappedSlowMs?: number;
    now?: () => number;
  } = {},
) {
  const entries: { type: string; data: any }[] = [];
  const status: (string | undefined)[] = [];
  const widgets: (string[] | undefined)[] = [];
  const pi = {
    on(name: string, h: Handler) {
      (handlers[name] ??= []).push(h);
    },
    appendEntry(type: string, data: any) {
      entries.push({ type, data });
    },
  };
  createExtension({
    findBinary,
    tmpRoot: home,
    writeTerminal: (s) => opts.terminal?.push(s),
    queuePollMs: opts.queuePollMs,
    statePath: opts.statePath,
    adviseDelayMs: opts.adviseDelayMs ?? -1,
    adviseTtlMs: opts.adviseTtlMs,
    unwrappedSlowMs: opts.unwrappedSlowMs,
    now: opts.now,
  })(pi as any);
  const ctx = {
    cwd: home,
    mode: opts.mode,
    hasUI: opts.hasUI ?? false,
    ui: {
      setStatus: (_k: string, t: string | undefined) => status.push(t),
      setWidget: (_k: string, lines: string[] | undefined) => widgets.push(lines),
    },
  };
  const shutdown = async () => { await emit("session_shutdown", {}); };
  const emit = async (name: string, event: any) => {
    if (name === "session_shutdown") shutdowns.delete(shutdown);
    let out;
    for (const h of handlers[name] ?? []) out = await h(event, ctx);
    return out;
  };
  shutdowns.add(shutdown);
  return { emit, entries, status, widgets, handlers };
}

function call(id: string, input: Record<string, unknown>) {
  return { type: "tool_call", toolName: "bash", toolCallId: id, input };
}

/** Run a bash tool input the way pi does: `bash -c <command>`. */
function runBash(command: string) {
  return execFileSync("bash", ["-c", command], { encoding: "utf8", stdio: ["ignore", "pipe", "pipe"] });
}

function result(id: string, input: Record<string, unknown>, text: string) {
  return {
    type: "tool_result",
    toolName: "bash",
    toolCallId: id,
    input,
    content: [{ type: "text", text }],
    structuredContent: { output: text, exit_code: 0 },
    isError: false,
    details: undefined,
  };
}

test("a matching call is rewritten through muzzle wrap, with a report per toolCallId", async () => {
  const { emit } = load();
  const input: Record<string, unknown> = { command: `echo fake-gate "it's" $HOME` };
  await emit("tool_call", call("call_1", input));
  const cmd = input.command as string;
  assert.ok(cmd.startsWith(`'${BIN}' run --report '`), cmd);
  assert.ok(cmd.includes(`/${reportName("call_1")}' --rule=gate --slots 1 -- bash -c `), cmd);
  // The original string survives the quoting: run it.
  assert.match(runBash(cmd), /^fake-gate it's \/\S*\n$/);
});

test("a non-matching call is left alone", async () => {
  const { emit } = load();
  const input = { command: "ls -la", timeout: 30 };
  await emit("tool_call", call("c", input));
  assert.deepEqual(input, { command: "ls -la", timeout: 30 });
});

test("a remote bash (another extension holds REMOTE_BASH) is left alone, so it can wrap on its host", async () => {
  // The marker is read at call time: the remote extension may load after this one.
  const { emit, status } = load();
  (globalThis as any)[Symbol.for("@mu-crew/remote-bash")] = "mule";
  const input = { command: "fake-gate", timeout: 30 };
  await emit("tool_call", call("c", input));
  assert.deepEqual(input, { command: "fake-gate", timeout: 30 });
  assert.deepEqual(status, []);
  // Released (the remote session ended): wrapping resumes.
  delete (globalThis as any)[Symbol.for("@mu-crew/remote-bash")];
  await emit("tool_call", call("d", input));
  assert.ok((input.command as string).startsWith(`'${BIN}' run `), input.command);
});

test("MUZZLE_PI=0 turns the extension off; other values leave it on", async () => {
  const { emit, status } = load();
  process.env.MUZZLE_PI = "0";
  const input = { command: "fake-gate", timeout: 30 };
  await emit("tool_call", call("c", input));
  assert.deepEqual(input, { command: "fake-gate", timeout: 30 });
  assert.deepEqual(status, []);
  process.env.MUZZLE_PI = "1";
  delete (globalThis as any)[GUARD];
  const on = load();
  await on.emit("tool_call", call("d", input));
  assert.ok((input.command as string).startsWith(`'${BIN}' run `), input.command);
});

test("other tools are left alone", async () => {
  const { emit } = load();
  const input = { command: "fake-gate" };
  await emit("tool_call", { type: "tool_call", toolName: "read", toolCallId: "c", input });
  assert.deepEqual(input, { command: "fake-gate" });
});

test("the timeout moves to --run-timeout and leaves the input (D24)", async () => {
  const { emit } = load();
  const input: Record<string, unknown> = { command: "fake-gate", timeout: 120 };
  await emit("tool_call", call("c", input));
  assert.ok(!("timeout" in input), JSON.stringify(input));
  assert.match(input.command as string, / --run-timeout 120 -- bash -c 'fake-gate'$/);
});

test("without a timeout there is no --run-timeout", async () => {
  const { emit } = load();
  const input: Record<string, unknown> = { command: "fake-gate" };
  await emit("tool_call", call("c", input));
  assert.doesNotMatch(input.command as string, /--run-timeout/);
});

test("the result gets the D26 line and a muzzle custom entry, and the report is deleted", async () => {
  const { emit, entries } = load();
  const input: Record<string, unknown> = { command: "echo fake-gate" };
  await emit("tool_call", call("call/1", input));
  const out = runBash(input.command as string);
  const reports = readdirSync(home).filter((d) => d.startsWith("muzzle-pi-"));
  assert.equal(reports.length, 1);
  const dir = join(home, reports[0]);
  assert.deepEqual(readdirSync(dir), [reportName("call/1")]);

  const r = await emit("tool_result", result("call/1", input, out));
  const text: string = r.content[0].text;
  assert.match(text, /^fake-gate\n\nmuzzle: waited \d+s for 1 slots, ran \d+s$/);
  assert.deepEqual(r.structuredContent, { output: out, exit_code: 0 }, "structuredContent is kept");
  assert.equal(entries.length, 1);
  assert.equal(entries[0].type, "muzzle");
  const e = entries[0].data;
  assert.equal(e.toolCallId, "call/1");
  assert.equal(e.slots, 1);
  assert.equal(e.rule, "gate");
  assert.equal(e.exit, 0);
  assert.equal(typeof e.waited_s, "number");
  assert.equal(typeof e.ran_s, "number");
  assert.ok(text.endsWith(resultLine(e)), "line and entry carry the same numbers");
  assert.deepEqual(readdirSync(dir), [], "report file deleted");

  // A second result for the same id is not touched again.
  assert.equal(await emit("tool_result", result("call/1", input, out)), undefined);
});

test("parallel calls keep their own reports", async () => {
  const { emit, entries } = load();
  // f-ts-parallel: the two runs exit differently, so a report fed to the
  // wrong call shows up in the entry it lands in.
  const a: Record<string, unknown> = { command: "echo fake-gate a; exit 3" };
  const b: Record<string, unknown> = { command: "echo fake-gate b; exit 5" };
  await emit("tool_call", call("a", a));
  await emit("tool_call", call("b", b));
  const sh = (c: string) => spawnSync("bash", ["-c", c], { encoding: "utf8" });
  const runB = sh(b.command as string);
  const runA = sh(a.command as string);
  assert.deepEqual([runA.status, runB.status], [3, 5], runA.stderr + runB.stderr);
  await emit("tool_result", result("b", b, runB.stdout));
  await emit("tool_result", result("a", a, runA.stdout));
  assert.deepEqual(
    entries.map((e) => [e.data.toolCallId, e.data.exit]),
    [
      ["b", 5],
      ["a", 3],
    ],
  );
});

test("a result with no report (aborted before muzzle wrote it) is left alone", async () => {
  const { emit, entries } = load();
  const input: Record<string, unknown> = { command: "fake-gate" };
  await emit("tool_call", call("c", input));
  assert.equal(await emit("tool_result", result("c", input, "Command aborted")), undefined);
  assert.equal(entries.length, 0);
});

test("a result for an unwrapped call is left alone", async () => {
  const { emit, entries } = load();
  const input = { command: "ls" };
  await emit("tool_call", call("c", input));
  assert.equal(await emit("tool_result", result("c", input, "x")), undefined);
  assert.equal(entries.length, 0);
});

test("muzzle missing: one footer warning, every call untouched", async () => {
  let lookups = 0;
  const { emit, status } = load(() => {
    lookups++;
    return null;
  });
  for (const id of ["a", "b", "c"]) {
    const input = { command: "fake-gate", timeout: 5 };
    await emit("tool_call", call(id, input));
    assert.deepEqual(input, { command: "fake-gate", timeout: 5 });
  }
  assert.equal(lookups, 1);
  assert.equal(status.length, 1);
  assert.match(status[0] ?? "", /muzzle not found/);
});

test("a failing wrap never blocks: the call runs as it is", async () => {
  // Bad config makes `muzzle wrap` exit 2.
  writeFileSync(join(home, "config/muzzle/config.toml"), "nonsense = [");
  const { emit, status } = load();
  const input = { command: "fake-gate", timeout: 5 };
  await assert.doesNotReject(emit("tool_call", call("c", input)));
  assert.deepEqual(input, { command: "fake-gate", timeout: 5 });
  assert.match(status.at(-1) ?? "", /muzzle wrap failed/);
});

test("a good wrap after a failed one clears the footer warning", async () => {
  writeFileSync(join(home, "config/muzzle/config.toml"), "nonsense = [");
  const { emit, status } = load();
  await emit("tool_call", call("a", { command: "fake-gate" }));
  assert.match(status.at(-1) ?? "", /muzzle wrap failed/);
  // Config fixed mid-session: the next wrap succeeds.
  writeFileSync(join(home, "config/muzzle/config.toml"), CONFIG);
  const input: Record<string, unknown> = { command: "fake-gate" };
  await emit("tool_call", call("b", input));
  assert.match(input.command as string, / run --report /);
  assert.equal(status.at(-1), undefined, JSON.stringify(status));
  // Nothing more to clear: later calls leave the footer alone.
  const n = status.length;
  await emit("tool_call", call("c", { command: "fake-gate" }));
  assert.equal(status.length, n);
});

test("a wrap that answers garbage never blocks", async () => {
  const fake = join(home, "garbage-muzzle");
  writeFileSync(fake, "#!/bin/sh\necho not-json\n");
  chmodSync(fake, 0o755);
  const { emit } = load(() => fake);
  const input = { command: "fake-gate" };
  await assert.doesNotReject(emit("tool_call", call("c", input)));
  assert.deepEqual(input, { command: "fake-gate" });
});

test("findMuzzle: the package's own platform binary first, then PATH", () => {
  const own = join(home, "own/muzzle");
  const onPath = join(home, "path");
  mkdirSync(dirname(own), { recursive: true });
  mkdirSync(onPath);
  writeFileSync(own, "#!/bin/sh\n");
  writeFileSync(join(onPath, "muzzle"), "\x7fELF");
  for (const f of [own, join(onPath, "muzzle")]) chmodSync(f, 0o755);
  const seen: string[] = [];
  const resolveOwn = (id: string) => {
    seen.push(id);
    return own;
  };
  const missing = () => {
    throw new Error("MODULE_NOT_FOUND");
  };
  assert.equal(findMuzzle({ resolve: resolveOwn, platform: "linux-x64", path: onPath }), own);
  assert.deepEqual(seen, ["@mu-crew/muzzle-linux-x64/bin/muzzle"]);
  assert.equal(findMuzzle({ resolve: missing, platform: "linux-x64", path: onPath }), join(onPath, "muzzle"));
  assert.equal(findMuzzle({ resolve: resolveOwn, platform: "sunos-x64", path: onPath }), join(onPath, "muzzle"));
  assert.equal(findMuzzle({ resolve: missing, platform: "linux-x64", path: join(home, "none") }), null);
  // A script shim (bin/muzzle from `npm i -g`) is skipped for the next hit.
  const shimDir = join(home, "shim");
  mkdirSync(shimDir);
  writeFileSync(join(shimDir, "muzzle"), "#!/usr/bin/env node\n");
  chmodSync(join(shimDir, "muzzle"), 0o755);
  const both = `${shimDir}:${onPath}`;
  assert.equal(findMuzzle({ resolve: missing, platform: "linux-x64", path: both }), join(onPath, "muzzle"));
  assert.equal(findMuzzle({ resolve: missing, platform: "linux-x64", path: shimDir }), null);
  // Not executable is not found.
  chmodSync(join(onPath, "muzzle"), 0o644);
  assert.equal(findMuzzle({ resolve: missing, platform: "linux-x64", path: onPath }), null);
});

test("reportName keeps nested ids inside the report dir", () => {
  assert.equal(reportName("toolu_01AbC-x_y"), "toolu_01AbC-x_y.json");
  assert.ok(!reportName("p/1").includes("/"));
  assert.ok(!reportName("../x").includes("/"));
  assert.notEqual(reportName("a/b"), reportName("a_b"));
});

test("a nested run (inside an outer muzzle run, D17) gets a line without slots", async () => {
  const { emit, entries } = load();
  const input: Record<string, unknown> = { command: "echo fake-gate" };
  await emit("tool_call", call("n", input));
  const out = execFileSync(BIN, ["run", "--slots", "1", "--", "bash", "-c", input.command as string], {
    encoding: "utf8",
    stdio: ["ignore", "pipe", "ignore"],
  });
  const r = await emit("tool_result", result("n", input, out));
  assert.match(r.content[0].text, /\n\nmuzzle: nested in an outer claim, ran \d+s$/);
  assert.equal(entries[0].data.slots, null);
});

test("two copies in one pi register once, and a wrapped call gets one result line", async () => {
  const first = load();
  // The second copy shares pi (the same handler table): the pi package plus -e.
  const second = load(() => BIN, first.handlers);
  assert.deepEqual(
    Object.fromEntries(Object.entries(first.handlers).map(([k, v]) => [k, v.length])),
    { session_start: 1, tool_call: 1, tool_result: 1, tool_execution_end: 1, session_shutdown: 1 },
  );
  const input: Record<string, unknown> = { command: "echo fake-gate" };
  await second.emit("tool_call", call("c", input));
  assert.equal((input.command as string).split(" run --report ").length, 2, input.command as string);
  const r = await second.emit("tool_result", result("c", input, runBash(input.command as string)));
  assert.equal(r.content[0].text.match(/^muzzle: /gm)?.length, 1, r.content[0].text);
  await second.emit("tool_execution_end", { toolCallId: "c", toolName: "bash", isError: false });
  assert.equal(first.entries.length + second.entries.length, 1);
});

test("session_shutdown releases the claim, so a reload registers again", async () => {
  const first = load();
  await first.emit("session_shutdown", { type: "session_shutdown", reason: "reload" });
  assert.equal(load().handlers.tool_call?.length, 1);
});

test("a command already starting with this extension's own rewrite is not rewritten again", async () => {
  // A wrap that matches everything, so only the extension's own check stops a second rewrite.
  const fake = join(home, "always-muzzle");
  writeFileSync(fake, `#!/bin/sh\necho '{"command":"muzzle run --slots 1 -- bash -c x"}'\n`);
  chmodSync(fake, 0o755);
  const { emit } = load(() => fake);
  const input: Record<string, unknown> = { command: "echo fake-gate" };
  await emit("tool_call", call("a", input));
  const once = input.command as string;
  await emit("tool_call", call("b", input));
  assert.equal(input.command, once);
});

const sleep = (ms: number) => new Promise((r) => setTimeout(r, ms));

function alive(pid: number): boolean {
  try {
    process.kill(pid, 0);
    return true;
  } catch {
    return false;
  }
}

function held(): number {
  return JSON.parse(execFileSync(BIN, ["status", "--json"], { encoding: "utf8" })).held;
}

async function until(what: string, ok: () => boolean) {
  for (let i = 0; i < 100; i++) {
    if (ok()) return;
    await sleep(50);
  }
  assert.fail(`timed out waiting for ${what}`);
}

/** An `npm i -g` layout under home: the shim finds its platform package by require.resolve. */
function installShim(): string {
  const platform = `${process.platform}-${process.arch}`;
  const modules = join(home, "lib/node_modules/@mu-crew");
  const shim = join(modules, "muzzle/bin/muzzle");
  mkdirSync(dirname(shim), { recursive: true });
  copyFileSync(resolve(here, "../bin/muzzle"), shim);
  chmodSync(shim, 0o755);
  mkdirSync(join(modules, `muzzle-${platform}/bin`), { recursive: true });
  symlinkSync(BIN, join(modules, `muzzle-${platform}/bin/muzzle`));
  return shim;
}

test("bin/muzzle: an execve that throws is reported on stderr, then spawn still runs muzzle", () => {
  const shim = installShim();
  // Defined on every Node, so the branch runs even where execve is missing.
  const stub = join(home, "stub-execve.cjs");
  writeFileSync(
    stub,
    `process.execve = () => { const e = new Error("stubbed"); e.code = "EACCES"; throw e; };\n`,
  );
  const out = spawnSync(process.execPath, ["--require", stub, shim, "run", "--slots", "1", "--", "sh", "-c", "echo ran-$((6*7))"], {
    encoding: "utf8",
  });
  assert.equal(out.status, 0, out.stderr);
  assert.match(out.stdout, /ran-42/);
  const lines = out.stderr.split("\n").filter((l) => l.includes("execve failed"));
  assert.deepEqual(lines, ["muzzle: execve failed (EACCES), falling back to spawn: a group kill may leak the job"]);
});

test(
  "bin/muzzle execs the binary, so a group SIGKILL leaves no job and no slots (D16)",
  { skip: typeof (process as any).execve !== "function" && "this Node has no process.execve" },
  async () => {
    const shim = installShim();

    const jobPid = join(home, "job.pid");
    // detached: a new session and group, as pi runs a bash call.
    const group = spawn(
      "bash",
      ["-c", `'${shim}' run --slots 1 -- bash -c 'echo $$ > ${jobPid}; exec sleep 30'`],
      { detached: true, stdio: "ignore" },
    );
    try {
      await until("the job to start", () => existsSync(jobPid) && readFileSync(jobPid, "utf8").endsWith("\n"));
      const job = Number(readFileSync(jobPid, "utf8"));
      assert.equal(held(), 1);
      process.kill(-group.pid!, "SIGKILL");
      await until("the job to die", () => !alive(job));
      await until("the slots to free", () => held() === 0);
    } finally {
      // On failure the job leaked into a group of its own: kill both.
      const job = existsSync(jobPid) ? Number(readFileSync(jobPid, "utf8")) : 0;
      for (const pgid of [group.pid!, job]) {
        try {
          if (pgid) process.kill(-pgid, "SIGKILL");
        } catch {
          // already gone
        }
      }
    }
  },
);

test("program status is forwarded only in the TUI of a supporting terminal", () => {
  assert.equal(forwardsStatus("tui", { TERM_PROGRAM: "rex" }), true);
  assert.equal(forwardsStatus("tui", { TERM_PROGRAM: "ghostty" }), false);
  assert.equal(forwardsStatus("tui", {}), false);
  assert.equal(forwardsStatus("rpc", { TERM_PROGRAM: "rex" }), false);
  assert.equal(forwardsStatus(undefined, { TERM_PROGRAM: "rex" }), false);
});

test("forCall moves muzzle's record to the call's child id", () => {
  assert.equal(
    forCall("\x1b]7501;state=working:id=muzzle:app=muzzle:msg=eA==\x1b\\", 3),
    "\x1b]7501;state=working:id=muzzle/3:app=muzzle:msg=eA==\x1b\\",
  );
  assert.equal(forCall("\x1b]7501;state=clear:id=muzzle\x1b\\", 0), "\x1b]7501;state=clear:id=muzzle/0\x1b\\");
  assert.equal(forCall("garbage", 0), null);
});

test("outside a supporting terminal the wrapped call carries no --status", async () => {
  delete process.env.TERM_PROGRAM;
  const { emit } = load(undefined, {}, { mode: "tui" });
  const input: Record<string, unknown> = { command: "fake-gate" };
  await emit("tool_call", call("c", input));
  assert.doesNotMatch(input.command as string, /--status/);
});

test("a queued call's status reaches pi's terminal under its own id, and is cleared at the result", async () => {
  process.env.TERM_PROGRAM = "rex";
  try {
    const terminal: string[] = [];
    const { emit } = load(undefined, {}, { mode: "tui", terminal });
    // --slots 64 is capped to the whole budget, so the call behind it queues.
    const hog = spawn(BIN, ["run", "--slots", "64", "--", "sleep", "30"], { detached: true, stdio: "ignore" });
    try {
      await until("the hog to hold", () => held() > 0);
      const input: Record<string, unknown> = { command: "echo fake-gate" };
      await emit("tool_call", call("q", input));
      assert.match(input.command as string, / --status '[^']+\.status' /);
      const run = spawn("bash", ["-c", input.command as string], { stdio: "ignore" });
      await until("a forwarded working record", () => terminal.some((s) => s.includes("state=working:id=muzzle/0:")));
      process.kill(-hog.pid!, "SIGKILL");
      await new Promise((r) => run.on("exit", r));
      await emit("tool_result", result("q", input, "fake-gate"));
      assert.equal(terminal.at(-1), "\x1b]7501;state=clear:id=muzzle/0\x1b\\");
      assert.equal(terminal.filter((s) => s.includes("state=clear")).length, 1, JSON.stringify(terminal));
    } finally {
      try {
        process.kill(-hog.pid!, "SIGKILL");
      } catch {
        // already gone
      }
    }
  } finally {
    delete process.env.TERM_PROGRAM;
  }
});

test("tool results clear their own status and leave other calls to the poller", async (t) => {
  t.mock.timers.enable({ apis: ["setInterval"] });
  const originalTerm = process.env.TERM_PROGRAM;
  process.env.TERM_PROGRAM = "rex";
  const terminal: string[] = [];
  const { emit } = load(undefined, {}, { mode: "tui", terminal });
  try {
    const watch = async (id: string) => {
      const input = { command: "fake-gate" };
      await emit("tool_call", call(id, input));
      const file = / --status '([^']+)' /.exec(input.command)?.[1];
      assert.ok(file);
      return { input, file };
    };
    const working = "\x1b]7501;state=working:id=muzzle:app=muzzle:msg=eA==\x1b\\";
    const first = await watch("first");
    const last = await watch("last");
    writeFileSync(first.file, working);
    t.mock.timers.tick(250);
    assert.match(terminal.at(-1) ?? "", /state=working:id=muzzle\/0:/);

    writeFileSync(last.file, working);
    await emit("tool_result", result("first", first.input, ""));
    assert.equal(existsSync(first.file), false);
    assert.equal(existsSync(last.file), true);
    assert.deepEqual(terminal.slice(1), ["\x1b]7501;state=clear:id=muzzle/0\x1b\\"]);

    t.mock.timers.tick(250);
    assert.match(terminal.at(-1) ?? "", /state=working:id=muzzle\/1:/);
    await emit("tool_result", result("last", last.input, ""));
    assert.equal(existsSync(last.file), false);
    assert.equal(terminal.at(-1), "\x1b]7501;state=clear:id=muzzle/1\x1b\\");
    t.mock.timers.tick(250);
    assert.equal(terminal.length, 4);
  } finally {
    await emit("session_shutdown", {});
    if (originalTerm === undefined) delete process.env.TERM_PROGRAM;
    else process.env.TERM_PROGRAM = originalTerm;
  }
});

// H4.4: grace replies and the footer rule, with a fake `muzzle wrap`.
function fakeWrap(argsLog: string, reply: string): string {
  const fake = join(home, `fake-${Math.random().toString(36).slice(2)}`);
  writeFileSync(fake, `#!/bin/sh\necho "$@" > '${argsLog}'\necho '${reply}'\n`);
  chmodSync(fake, 0o755);
  return fake;
}

async function graceRun(report: Record<string, unknown>, reply = `{"command":"muzzle run --slots 1 -- bash -c x","grace":true}`) {
  const log = join(home, "args.log");
  const { emit, entries } = load(() => fakeWrap(log, reply));
  const input: Record<string, unknown> = { command: "x", timeout: 30 };
  await emit("tool_call", call("g", input));
  const cmd = input.command as string;
  const path = /--report '([^']+)'/.exec(cmd)?.[1];
  if (path) writeFileSync(path, JSON.stringify({ waited_s: 0, ran_s: 1, slots: 1, class: null, rule: null, exit: 0, enforced: true, ...report }));
  const r = await emit("tool_result", result("g", input, "out"));
  return { cmd, input, r, entries, args: readFileSync(log, "utf8") };
}

test("wrap is asked for --with-grace", async () => {
  const { args } = await graceRun({ promoted: false });
  assert.match(args, /wrap --json --with-grace --cwd /);
});

test("a grace: true reply is wrapped, with --report and the timeout moved", async () => {
  const { cmd, input } = await graceRun({ promoted: false });
  assert.match(cmd, /^'[^']+' run --report '[^']+\.json' --slots 1 -- bash -c x$/);
  assert.equal(input.timeout, undefined);
});

test("an unpromoted, unkilled exit leaves no footer", async () => {
  const { r } = await graceRun({ promoted: false });
  assert.equal(r, undefined);
});

test("a promoted run keeps the footer", async () => {
  const { r } = await graceRun({ promoted: true });
  assert.match(r.content.at(-1).text, /^out\n\nmuzzle: waited/);
});

test("killed before promotion keeps the footer", async () => {
  const { r } = await graceRun({ promoted: false, killed: "run-timeout" });
  assert.match(r.content.at(-1).text, /muzzle: waited/);
});

test("a report without promoted keeps the footer", async () => {
  const { r } = await graceRun({});
  assert.match(r.content.at(-1).text, /muzzle: waited/);
});

test("queue status helpers: format, parse, fast-path, state path", () => {
  assert.equal(formatQueueStatus(null), undefined);
  assert.equal(formatQueueStatus({ held: 4, budget: 16, waiting: 0, slowWaiters: 0 }), undefined);
  assert.equal(formatQueueStatus({ held: 12, budget: 16, waiting: 2, slowWaiters: 0 }), "muzzle: 2 queued (12/16)");
  assert.equal(formatQueueStatus({ held: 16, budget: 16, waiting: 3, slowWaiters: 1 }), "muzzle: 3 queued (1 slow, 16/16)");
  assert.equal(formatQueueStatus({ held: 0, budget: 0, waiting: 1, slowWaiters: 0 }), "muzzle: 1 queued");

  assert.deepEqual(
    parseMuzzleStatus(JSON.stringify({ held: 8, budget: 16, waiting: [{ pid: 1 }, { pid: 2 }], slow_waiters: 1 })),
    { held: 8, budget: 16, waiting: 2, slowWaiters: 1 },
  );
  assert.equal(parseMuzzleStatus("not json"), null);

  assert.equal(stateHasWaiters(JSON.stringify({ waiters: [] })), false);
  assert.equal(stateHasWaiters(JSON.stringify({ waiters: [{ ticket: 1 }] })), true);
  assert.equal(stateHasWaiters("{"), false);

  assert.equal(localStatePath({ XDG_STATE_HOME: "/tmp/custom-state" }), "/tmp/custom-state/muzzle/state.json");
  assert.match(localStatePath({ XDG_STATE_HOME: "relative/ignored" }), /\/\.local\/state\/muzzle\/state\.json$/);
});

test("status bar shows local queue while non-empty and clears when drained", async () => {
  const budget: number = JSON.parse(execFileSync(BIN, ["status", "--json"], { encoding: "utf8" })).budget;
  const { emit, status } = load(() => BIN, {}, { hasUI: true, queuePollMs: 40 });
  const hog = spawn(BIN, ["run", "--slots", String(budget), "--", "sleep", "30"], { stdio: "ignore", detached: true });
  let waiter: ReturnType<typeof spawn> | undefined;
  try {
    await until("hog to hold", () => JSON.parse(execFileSync(BIN, ["status", "--json"], { encoding: "utf8" })).held > 0);
    await emit("session_start", {});
    // No waiters yet: status bar stays untouched.
    await new Promise((r) => setTimeout(r, 120));
    assert.deepEqual(status, []);

    waiter = spawn(BIN, ["run", "--slots", "1", "--", "true"], { stdio: "ignore", detached: true });
    await until("queue status shown", () => status.some((s) => typeof s === "string" && s.startsWith("muzzle: 1 queued (")));
    assert.match(status.at(-1)!, new RegExp(`^muzzle: 1 queued \\(${budget}/${budget}\\)$`));

    process.kill(-hog.pid!, "SIGKILL");
    await new Promise((r) => waiter!.on("exit", r));
    await until("queue status cleared", () => status.at(-1) === undefined);
    await emit("session_shutdown", {});
  } finally {
    try { process.kill(-hog.pid!, "SIGKILL"); } catch { /* gone */ }
    if (waiter?.pid) try { process.kill(-waiter.pid, "SIGKILL"); } catch { /* gone */ }
  }
});

test("status bar stays silent in non-UI modes without polling state.json", async () => {
  let reads = 0;
  const { emit, status } = load(() => BIN, {}, {
    hasUI: false,
    queuePollMs: 20,
    statePath: () => {
      reads++;
      return join(home, "state/muzzle/state.json");
    },
  });
  await emit("session_start", {});
  await new Promise((r) => setTimeout(r, 80));
  assert.equal(reads, 0);
  assert.deepEqual(status, []);
  await emit("session_shutdown", {});
});

test("queue poll running first with missing binary still emits missing-binary warning on bash tool_call", async () => {
  mkdirSync(join(home, "state/muzzle"), { recursive: true });
  writeFileSync(join(home, "state/muzzle/state.json"), JSON.stringify({ v: 1, waiters: [{ ticket: 1 }] }));
  let lookups = 0;
  const { emit, status } = load(() => {
    lookups++;
    return null;
  }, {}, { hasUI: true, queuePollMs: 20 });
  await emit("session_start", {});
  await until("poll looked up binary", () => lookups > 0);
  assert.deepEqual(status, []);
  const input = { command: "fake-gate" };
  await emit("tool_call", call("c1", input));
  assert.equal(input.command, "fake-gate");
  assert.deepEqual(status, ["muzzle not found: bash calls run unwrapped"]);
  await emit("session_shutdown", {});
});

test("unspawnable muzzle binary in status poll does not crash pi or stop polling", async () => {
  mkdirSync(join(home, "state/muzzle"), { recursive: true });
  writeFileSync(join(home, "state/muzzle/state.json"), JSON.stringify({ v: 1, waiters: [{ ticket: 1 }] }));
  const bad = join(home, "bad-muzzle");
  // Non-empty non-executable binary format triggers synchronous ENOEXEC/EBADEXEC on spawn.
  writeFileSync(bad, "\x00\x00\x00\x00");
  chmodSync(bad, 0o755);
  let reads = 0;
  const { emit, status } = load(() => bad, {}, {
    hasUI: true,
    queuePollMs: 25,
    statePath: () => {
      reads++;
      return join(home, "state/muzzle/state.json");
    },
  });
  await emit("session_start", {});
  await until("poller survived and ticked again", () => reads >= 2);
  assert.deepEqual(status, []);
  await emit("session_shutdown", {});
});

test("non-bash tool_result does not bypass the queue poll interval", async () => {
  let calls = 0;
  (globalThis as any)[REMOTE_BASH] = "mule";
  (globalThis as any)[REMOTE_MUZZLE_STATUS] = async () => {
    calls++;
    return { held: 8, budget: 16, waiting: 1, slowWaiters: 0 };
  };
  const { emit, status } = load(() => null, {}, { hasUI: true, queuePollMs: 250 });
  await emit("session_start", {});
  await until("initial remote queue shown", () => status.at(-1) === "muzzle: 1 queued (8/16)");
  const before = calls;
  await emit("tool_result", {
    type: "tool_result",
    toolName: "read",
    toolCallId: "r1",
    input: { path: "a" },
    content: [{ type: "text", text: "ok" }],
    isError: false,
    details: undefined,
  });
  await new Promise((r) => setTimeout(r, 80));
  assert.equal(calls, before);
  await emit("session_shutdown", {});
});

test("remote bash without REMOTE_MUZZLE_STATUS never leaks local queue", async () => {
  const budget: number = JSON.parse(execFileSync(BIN, ["status", "--json"], { encoding: "utf8" })).budget;
  (globalThis as any)[REMOTE_BASH] = "other-remote";
  const { emit, status } = load(() => BIN, {}, { hasUI: true, queuePollMs: 30 });
  const hog = spawn(BIN, ["run", "--slots", String(budget), "--", "sleep", "30"], { stdio: "ignore", detached: true });
  let waiter: ReturnType<typeof spawn> | undefined;
  try {
    await until("hog to hold", () => JSON.parse(execFileSync(BIN, ["status", "--json"], { encoding: "utf8" })).held > 0);
    waiter = spawn(BIN, ["run", "--slots", "1", "--", "true"], { stdio: "ignore", detached: true });
    await until("local waiter queued", () => JSON.parse(execFileSync(BIN, ["status", "--json"], { encoding: "utf8" })).waiting.length === 1);
    await emit("session_start", {});
    await new Promise((r) => setTimeout(r, 120));
    assert.deepEqual(status, []);
    await emit("session_shutdown", {});
  } finally {
    try { process.kill(-hog.pid!, "SIGKILL"); } catch { /* gone */ }
    if (waiter?.pid) try { process.kill(-waiter.pid, "SIGKILL"); } catch { /* gone */ }
  }
});

test("remote bash with REMOTE_MUZZLE_STATUS shows remote queue even without local muzzle", async () => {
  let remote: { held: number; budget: number; waiting: number; slowWaiters: number } | null = {
    held: 16,
    budget: 16,
    waiting: 2,
    slowWaiters: 1,
  };
  (globalThis as any)[REMOTE_BASH] = "mule";
  (globalThis as any)[REMOTE_MUZZLE_STATUS] = async () => remote;
  const { emit, status } = load(() => null, {}, { hasUI: true, queuePollMs: 30 });
  await emit("session_start", {});
  await until("remote queue shown", () => status.at(-1) === "muzzle: 2 queued (1 slow, 16/16)");
  remote = { held: 4, budget: 16, waiting: 0, slowWaiters: 0 };
  await until("remote queue cleared", () => status.at(-1) === undefined);
  await emit("session_shutdown", {});
});

test("evaluateAdvice heuristics: config errors, warnings, OOM, weight drift, anonymous rows, machine drift", () => {
  assert.equal(evaluateAdvice({ config_exists: true, config_error: null, rules: 5, warnings: [] }, { rules: [] }), null);
  assert.match(evaluateAdvice({ config_error: "bad toml" }, null)!, /config error/);
  // Missing config with built-in default rules (rules: 3) does not say "no rules configured".
  assert.equal(evaluateAdvice({ config_exists: false, config_error: null, rules: 3, warnings: [] }, null), null);
  assert.match(evaluateAdvice({ config_exists: true, rules: 0 }, null)!, /no rules configured/);
  assert.match(evaluateAdvice({ config_exists: true, rules: 3, warnings: ["stale hook"] }, null)!, /1 doctor warning/);
  // OOM detected even when capped at current slots or another suggestion won.
  assert.match(
    evaluateAdvice(
      { config_exists: true, rules: 3, warnings: [] },
      { rules: [{ rule: "gate", oom: 1, slots: 8, suggest: { slots: 8, tag: "oom" } }] },
    )!,
    /1 rule hit OOM/,
  );
  // Anonymous (rule: null) rows are ignored.
  assert.equal(
    evaluateAdvice(
      { config_exists: true, rules: 3, warnings: [] },
      { rules: [{ rule: null, oom: 0, slots: 2, suggest: { slots: 6, tag: "measured" } }] },
    ),
    null,
  );
  // Single 1-slot drift is ignored as minor noise.
  assert.equal(
    evaluateAdvice(
      { config_exists: true, rules: 3, warnings: [] },
      { rules: [{ rule: "lint", slots: 2, suggest: { slots: 1, tag: "measured" } }] },
    ),
    null,
  );
  // Single >=2-slot drift or >=2 drifted rules triggers re-tune banner.
  assert.match(
    evaluateAdvice(
      { config_exists: true, rules: 3, warnings: [] },
      { rules: [{ rule: "cargo-test", slots: 2, suggest: { slots: 5, tag: "measured" } }] },
    )!,
    /1 rule has weight suggestions/,
  );
  assert.match(
    evaluateAdvice(
      { config_exists: true, rules: 3, warnings: [] },
      {
        rules: [
          { rule: "a", slots: 2, suggest: { slots: 1, tag: "measured" } },
          { rule: "b", slots: 3, suggest: { slots: 4, tag: "experiment" } },
        ],
      },
    )!,
    /2 rules have weight suggestions/,
  );
  // Machine-level blocked-idle and unclaimed load.
  assert.match(
    evaluateAdvice(
      { config_exists: true, rules: 3, warnings: [] },
      { machine: { runs: 25, held_slot_s: 100, blocked_idle_slot_s: 30, queue_nonempty: 0.1 }, rules: [] },
    )!,
    /blocked-idle/,
  );
  assert.match(
    evaluateAdvice(
      { config_exists: true, rules: 3, warnings: [] },
      { machine: { runs: 25, budget: 16, unclaimed_load: { n: 25, p50: 8, p90: 13 } }, rules: [] },
    )!,
    /unclaimed load/,
  );
});

test("real muzzle binary: broken config (exit 2) shows config error banner; missing config does not say no rules configured", async () => {
  // Broken config.toml -> real doctor --json exits 2 with valid JSON.
  writeFileSync(join(home, "config/muzzle/config.toml"), "bogus = [\n");
  const broken = load(() => BIN, {}, { hasUI: true, queuePollMs: 5000, adviseDelayMs: 10 });
  await broken.emit("session_start", {});
  await until("config error banner shown", () => broken.widgets.some((w) => w?.[0]?.includes("config error")));
  await broken.emit("session_shutdown", {});

  // Missing config.toml -> real doctor --json returns config_exists: false, rules: 3.
  rmSync(join(home, "config/muzzle/config.toml"), { force: true });
  const missing = load(() => BIN, {}, { hasUI: true, queuePollMs: 5000, adviseDelayMs: 10 });
  await missing.emit("session_start", {});
  await new Promise((r) => setTimeout(r, 150));
  assert.ok(!missing.widgets.some((w) => w?.[0]?.includes("no rules configured")), JSON.stringify(missing.widgets));
  await missing.emit("session_shutdown", {});
});

test("re-tune banner caches report by config_hash + TTL, handles future checked_ms, suppresses stale config edits, and skips remote", async () => {
  mkdirSync(join(home, "state/muzzle"), { recursive: true });
  writeFileSync(join(home, "state/muzzle/runs.jsonl"), '{"rule":"a","cfg":"hash1"}\n');
  const callsLog = join(home, "advise-calls.log");
  const hashFile = join(home, "fake-hash");
  writeFileSync(hashFile, "hash1");
  const fake = join(home, "fake-advise-muzzle");
  writeFileSync(
    fake,
    `#!/bin/sh
echo "$1" >> ${JSON.stringify(callsLog)}
h=$(cat ${JSON.stringify(hashFile)})
if [ "$1" = "doctor" ]; then
  echo "{\\"config_exists\\":true,\\"config_error\\":null,\\"config_hash\\":\\"$h\\",\\"rules\\":5,\\"warnings\\":[]}"
  exit 0
fi
if [ "$1" = "report" ]; then
  echo '{"machine":{"runs":10},"rules":[{"rule":"a","slots":2,"suggest":{"slots":5,"tag":"measured"}}]}'
  exit 0
fi
exit 1
`,
  );
  chmodSync(fake, 0o755);
  const reportCalls = () => readFileSync(callsLog, "utf8").trim().split("\n").filter((l) => l === "report").length;

  let clock = 1_000_000;
  const first = load(() => fake, {}, { hasUI: true, queuePollMs: 5000, adviseDelayMs: 10, adviseTtlMs: 60_000, now: () => clock });
  await first.emit("session_start", {});
  await until("banner displayed", () => first.widgets.some((w) => w?.[0]?.includes("weight suggestions")));
  assert.equal(reportCalls(), 1);
  await first.emit("session_shutdown", {});

  // Second session within TTL reuses cached report: zero extra `report` calls.
  clock += 10_000;
  const second = load(() => fake, {}, { hasUI: true, queuePollMs: 5000, adviseDelayMs: 10, adviseTtlMs: 60_000, now: () => clock });
  await second.emit("session_start", {});
  await until("cached banner displayed", () => second.widgets.some((w) => w?.[0]?.includes("weight suggestions")));
  assert.equal(reportCalls(), 1);
  await second.emit("session_shutdown", {});

  // Local session past TTL re-runs `report`.
  clock += 70_000;
  const expired = load(() => fake, {}, { hasUI: true, queuePollMs: 5000, adviseDelayMs: 10, adviseTtlMs: 60_000, now: () => clock });
  await expired.emit("session_start", {});
  await until("expired cache re-ran report", () => reportCalls() === 2 && expired.widgets.some((w) => w?.[0]?.includes("weight suggestions")));
  await expired.emit("session_shutdown", {});

  // Backwards clock (future checked_ms) invalidates cache instead of pinning it.
  clock -= 50_000;
  const skewed = load(() => fake, {}, { hasUI: true, queuePollMs: 5000, adviseDelayMs: 10, adviseTtlMs: 60_000, now: () => clock });
  await skewed.emit("session_start", {});
  await until("future checked_ms re-ran report", () => reportCalls() === 3);
  await skewed.emit("session_shutdown", {});

  // Config edited (new config_hash) before any new run lands -> suppresses stale banner without calling report.
  writeFileSync(hashFile, "hash2");
  writeFileSync(join(home, "state/muzzle/runs.jsonl"), JSON.stringify({ rule: "a", cfg: "hash1", agent: "x".repeat(5000) }) + "\n");
  clock += 100_000;
  const edited = load(() => fake, {}, { hasUI: true, queuePollMs: 5000, adviseDelayMs: 10, adviseTtlMs: 60_000, now: () => clock });
  await edited.emit("session_start", {});
  await new Promise((r) => setTimeout(r, 60));
  assert.equal(reportCalls(), 3);
  assert.deepEqual(edited.widgets, []);
  await edited.emit("session_shutdown", {});

  // Remote session (REMOTE_BASH set) skips local advice completely.
  (globalThis as any)[REMOTE_BASH] = "mule";
  const remote = load(() => fake, {}, { hasUI: true, queuePollMs: 5000, adviseDelayMs: 10, adviseTtlMs: 60_000, now: () => clock });
  await remote.emit("session_start", {});
  await new Promise((r) => setTimeout(r, 60));
  assert.equal(reportCalls(), 3);
  assert.deepEqual(remote.widgets, []);
  await remote.emit("session_shutdown", {});
});

test("in-extension heuristic ignores fast calls and manual muzzle run, banners after 2 slow unwrapped calls", async () => {
  let clock = 10_000;
  const { emit, widgets } = load(() => BIN, {}, { hasUI: true, queuePollMs: 5000, unwrappedSlowMs: 30_000, now: () => clock });
  await emit("session_start", {});

  // Two fast unwrapped calls -> no banner.
  for (const id of ["f1", "f2"]) {
    const inp = { command: "ls -la" };
    await emit("tool_call", call(id, inp));
    clock += 100;
    await emit("tool_result", result(id, inp, "ok"));
  }
  assert.deepEqual(widgets, []);

  // Two slow manually-wrapped `muzzle run` calls -> not counted as unwrapped.
  for (const [id, command] of [
    ["m1", "muzzle run -- sleep 1"],
    ["m2", "env FOO=1 muzzle run -- sleep 1"],
    ["m3", "FOO=1 muzzle run -- sleep 1"],
    ["m4", "timeout 60 muzzle run -- sleep 1"],
  ]) {
    const inp = { command };
    await emit("tool_call", call(id, inp));
    clock += 35_000;
    await emit("tool_result", result(id, inp, "ok"));
  }
  assert.deepEqual(widgets, []);

  // Two slow unmatched calls -> banner appears.
  const input1 = { command: "ls -la" };
  await emit("tool_call", call("u1", input1));
  clock += 35_000;
  await emit("tool_result", result("u1", input1, "ok"));
  assert.deepEqual(widgets, []);

  const input2 = { command: "ls -la" };
  await emit("tool_call", call("u2", input2));
  clock += 35_000;
  await emit("tool_result", result("u2", input2, "ok"));
  assert.equal(widgets.length, 1);
  assert.match(widgets[0]![0], /2 slow unwrapped bash calls \(>=30s\)/);
  await emit("session_shutdown", {});
});

test("a muzzle found on relative PATH runs from the tool's cwd", async () => {
  const dir = join(home, "relative-bin");
  mkdirSync(dir);
  symlinkSync(BIN, join(dir, "muzzle"));
  const { emit } = load(() => findMuzzle({
    platform: "no-platform-package",
    path: relative(process.cwd(), dir),
  }));
  const input = { command: "echo fake-gate" };
  await emit("tool_call", call("relative", input));
  assert.match(input.command, /^'\//);
  assert.equal(execFileSync("bash", ["-c", input.command], { cwd: home, encoding: "utf8" }), "fake-gate\n");
});

test("a finalized call without tool_result drops its report and status watcher", async (t) => {
  t.mock.timers.enable({ apis: ["setInterval"] });
  const stopPolling = t.mock.method(globalThis, "clearInterval");
  const originalTerm = process.env.TERM_PROGRAM;
  process.env.TERM_PROGRAM = "rex";
  const terminal: string[] = [];
  const { emit, entries } = load(undefined, {}, { mode: "tui", terminal });
  try {
    const input = { command: "echo fake-gate" };
    await emit("tool_call", call("blocked", input));
    const report = / --report '([^']+)' /.exec(input.command)?.[1];
    const status = / --status '([^']+)' /.exec(input.command)?.[1];
    assert.ok(report && status);
    const working = "\x1b]7501;state=working:id=muzzle:app=muzzle:msg=eA==\x1b\\";
    writeFileSync(status, working);
    t.mock.timers.tick(250);
    assert.match(terminal.at(-1) ?? "", /state=working:id=muzzle\/0:/);
    writeFileSync(report, '{"slots":1,"ran_s":1,"waited_s":0}');
    await emit("tool_execution_end", { toolCallId: "blocked", toolName: "bash", isError: true });
    assert.equal(existsSync(report), false);
    assert.equal(existsSync(status), false);
    assert.equal(stopPolling.mock.callCount(), 1);
    assert.match(terminal.at(-1) ?? "", /state=clear:id=muzzle\/0/);
    writeFileSync(status, working);
    writeFileSync(report, '{"slots":1,"ran_s":1,"waited_s":0}');
    t.mock.timers.tick(250);
    assert.equal(terminal.filter((line) => line.includes("state=working")).length, 1);
    assert.equal(await emit("tool_result", result("blocked", input, "")), undefined);
    assert.deepEqual(entries, []);
  } finally {
    await emit("session_shutdown", {});
    if (originalTerm === undefined) delete process.env.TERM_PROGRAM;
    else process.env.TERM_PROGRAM = originalTerm;
  }
});

test("the tail reader finds the latest run hash across multiple read blocks", () => {
  const path = join(home, "runs.jsonl");
  const long = JSON.stringify({ cfg: "new", agent: "agent☃".repeat(1500) });
  writeFileSync(path, '{"cfg":"old"}\n' + long + "\n \n");
  assert.equal(lastRunConfigHash(path), "new");
  writeFileSync(path, long);
  assert.equal(lastRunConfigHash(path), "new");
});
