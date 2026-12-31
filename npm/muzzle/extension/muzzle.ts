// muzzle pi extension (spec §Integrations "pi extension"; D22, D24, D26).
//
// tool_call on bash: ask `muzzle wrap` for the rewrite (D22: matching,
// quoting and the timeout move live in the CLI). On a match, run the wrapped
// command with `--report <tmp>/<id>.json` and drop pi's own timeout, so the
// queue wait can't trip it (D24: it is now `--run-timeout`).
// tool_result: read the report, append `muzzle: waited Ws for N slots, ran
// Rs` and a `muzzle` custom entry with the same numbers (D26).
//
// One copy per pi process: the pi package and `-e <path>` can both load this
// file, and two copies would each wrap the call (the CLI also refuses to wrap
// a command that already runs muzzle, D22). The first copy to load claims
// GUARD on globalThis; later copies register nothing. The claim is released
// on session_shutdown, so /reload and session replacement load it again.
//
// Program status (OSC 7501): pi's bash tool has no terminal, so `muzzle run`
// can't tell the terminal it is queued. Each wrapped call also gets
// `--status <tmp>/<id>.status`, which muzzle keeps holding its current
// report while queued; in interactive mode in a terminal that supports the
// protocol, this extension forwards changes to pi's own output, under a child
// id per call (`muzzle/<n>`) so parallel calls and pi's root record stay apart.
//
// Remote bash: an extension that runs the bash tool on another host (mule's
// --mule workspace) sets REMOTE_BASH on globalThis while it does, and wraps
// with that host's muzzle itself. A local rewrite there names a binary and a
// report path that exist only here, so every call would fail. It is checked
// per call: the remote extension may load after this one. MUZZLE_PI=0 turns
// the extension off outright.
//
// Nothing here may block a call: a missing binary or a failing wrap leaves
// the call as it is. A throwing tool_call handler blocks the tool in pi, so
// every path is caught.
import { execFile } from "node:child_process";
import { accessSync, closeSync, constants, fstatSync, mkdirSync, mkdtempSync, openSync, readFileSync, readSync, rmSync, statSync, writeFileSync } from "node:fs";
import { createRequire } from "node:module";
import { homedir, tmpdir } from "node:os";
import { delimiter, dirname, join, resolve as resolvePath } from "node:path";
import type { ExtensionAPI } from "@earendil-works/pi-coding-agent";

const PLATFORM_PACKAGES: Record<string, string> = {
  "linux-x64": "@mu-crew/muzzle-linux-x64",
  "linux-arm64": "@mu-crew/muzzle-linux-arm64",
  "darwin-arm64": "@mu-crew/muzzle-darwin-arm64",
};

// `muzzle wrap` only reads config and matches the rules; it answers in a few
// ms. A wedged one must not hold the call for long.
const WRAP_TIMEOUT_MS = 5000;

export interface FindOptions {
  /** Resolve a package-relative path, as `require.resolve` does. */
  resolve?: (id: string) => string;
  platform?: string;
  path?: string;
}

function isExecutable(file: string): boolean {
  try {
    if (!statSync(file).isFile()) return false;
    accessSync(file, constants.X_OK);
    return true;
  } catch {
    return false;
  }
}

/**
 * A script, not the binary: bin/muzzle from a global `npm i -g` is a node
 * shim. On a Node without process.execve it runs muzzle as a child, so
 * muzzle isn't the group leader and pi's group SIGKILL leaks the job and its
 * slots (D16).
 */
function isScript(file: string): boolean {
  let fd: number | undefined;
  try {
    fd = openSync(file, "r");
    const head = Buffer.alloc(2);
    return readSync(fd, head, 0, 2, 0) === 2 && head.toString("latin1") === "#!";
  } catch {
    return false;
  } finally {
    if (fd !== undefined) closeSync(fd);
  }
}

/**
 * The binary from this package's platform dependency first, then `muzzle` on
 * PATH; null when neither exists. The platform binary is used directly,
 * not through bin/muzzle, so a wrapped call doesn't pay for a node start
 * and muzzle leads the bash group (D16). PATH entries that are scripts are
 * skipped for the same reason.
 */
export function findMuzzle(opts: FindOptions = {}): string | null {
  const resolve = opts.resolve ?? createRequire(import.meta.url).resolve;
  const pkg = PLATFORM_PACKAGES[opts.platform ?? `${process.platform}-${process.arch}`];
  if (pkg) {
    try {
      const own = resolve(`${pkg}/bin/muzzle`);
      if (isExecutable(own)) return own;
    } catch {
      // not installed for this platform; fall through to PATH
    }
  }
  for (const dir of (opts.path ?? process.env.PATH ?? "").split(delimiter)) {
    if (!dir) continue;
    const candidate = resolvePath(dir, "muzzle");
    if (isExecutable(candidate) && !isScript(candidate)) return candidate;
  }
  return null;
}

/** Terminals known to support OSC 7501, as muzzle's own sink checks. */
const STATUS_TERMINALS = new Set(["rex"]);

/** How often a queued call's status file is checked. muzzle polls every 250 ms. */
const STATUS_POLL_MS = 250;

/** How often the status bar checks whether the local host queue is non-empty. */
const QUEUE_POLL_MS = 2000;

/** Gentler cadence for remote (pi --mule) status polling to keep SSH contention low. */
const REMOTE_QUEUE_POLL_MS = 5000;

/** Bound on `muzzle status --json` when state.json reports waiters. */
const STATUS_QUERY_TIMEOUT_MS = 3000;

/** Delay before running the once-per-session re-config/re-tune advice check. */
const ADVISE_DELAY_MS = 1500;

/** How long a cached advice check stays fresh (unless config mtime changes). */
const ADVISE_TTL_MS = 12 * 60 * 60 * 1000;

/** Bound on `muzzle doctor --json` / `muzzle report --since 7d --json`. */
const ADVISE_QUERY_TIMEOUT_MS = 5000;

/** Unwrapped local bash call duration that counts as a slow unmatched command. */
const UNWRAPPED_SLOW_MS = 30_000;

/** Slow unwrapped bash calls in one session before suggesting a new rule. */
const UNWRAPPED_SLOW_THRESHOLD = 2;

/** Whether this pi should forward program status: interactive, in a supporting terminal. */
export function forwardsStatus(mode: string | undefined, env: NodeJS.ProcessEnv = process.env): boolean {
  return mode === "tui" && STATUS_TERMINALS.has(env.TERM_PROGRAM ?? "");
}

/** muzzle's report with its record moved to this call's child id. */
export function forCall(report: string, slot: number): string | null {
  if (!report.startsWith("\x1b]7501;") || !report.includes(":id=muzzle")) return null;
  return report.replace(/:id=muzzle(?=[:\x1b])/, `:id=muzzle/${slot}`);
}

/** POSIX single quoting, as `muzzle wrap` does it. */
export function shellQuote(s: string): string {
  return `'${s.replace(/'/g, `'\\''`)}'`;
}

/** A file name for a toolCallId. Nested ids carry `/` (`<parent>/<n>`). */
export function reportName(toolCallId: string): string {
  return `${toolCallId.replace(/[^A-Za-z0-9_-]/g, (c) => `%${c.charCodeAt(0).toString(16)}`)}.json`;
}

export interface Report {
  waited_s: number;
  ran_s: number;
  slots: number | null;
  class: string | null;
  rule: string | null;
  exit: number;
  enforced: boolean;
  kept?: boolean;
  /** H4.4: set on grace runs; false means the run ended inside the grace window. */
  promoted?: boolean;
  killed?: unknown;
}

/** H4.4: a grace run that exited unpromoted and unkilled leaves no footer. */
export function silent(r: Report): boolean {
  return r.promoted === false && r.killed == null;
}

/** D26, the same text `muzzle run` prints when `--report` is unset. */
export function resultLine(r: Report): string {
  // D17: a nested run claims nothing; its report has no slots.
  if (r.slots === null) return `muzzle: nested in an outer claim, ran ${Math.round(r.ran_s)}s`;
  return `muzzle: waited ${Math.round(r.waited_s)}s for ${r.slots} slots, ran ${Math.round(r.ran_s)}s`;
}

interface WrapReply {
  command: string | null;
  alreadyWrapped: boolean;
}

function wrap(bin: string, command: string, cwd: string, timeout?: number): Promise<WrapReply> {
  const args = ["wrap", "--json", "--with-grace", "--cwd", cwd];
  if (typeof timeout === "number") args.push("--timeout", String(timeout));
  args.push("--", command);
  return new Promise((resolve, reject) => {
    execFile(bin, args, { timeout: WRAP_TIMEOUT_MS }, (err, stdout, stderr) => {
      if (err) return reject(new Error(stderr.trim() || err.message));
      try {
        const reply = JSON.parse(stdout);
        resolve({
          command: typeof reply.command === "string" ? reply.command : null,
          alreadyWrapped: reply.already_wrapped === true,
        });
      } catch (e) {
        reject(e);
      }
    });
  });
}

/** The process-wide claim; registry-global so separate module copies share it. */
export const GUARD = Symbol.for("@mu-crew/muzzle/extension");

/** Set (to the owner's name) while the bash tool runs on another host; shared with mule. */
export const REMOTE_BASH = Symbol.for("@mu-crew/remote-bash");

/**
 * Optional remote queue-status provider set alongside REMOTE_BASH by an
 * extension whose bash runs on another host (e.g. mule). Returns the remote
 * host's current queue snapshot, or null when empty or unavailable.
 */
export const REMOTE_MUZZLE_STATUS = Symbol.for("@mu-crew/remote-muzzle-status");

export interface QueueStatus {
  held: number;
  budget: number;
  waiting: number;
  slowWaiters: number;
}

export type RemoteStatusProvider = () => Promise<QueueStatus | null>;

/** Default local state.json path, matching muzzle's Store::open_default. */
export function localStatePath(env: NodeJS.ProcessEnv = process.env): string {
  const xdg = env.XDG_STATE_HOME;
  const base = xdg && xdg.startsWith("/") ? xdg : join(homedir(), ".local", "state");
  return join(base, "muzzle", "state.json");
}

/** Fast-path check on raw state.json before spawning `muzzle status --json`. */
export function stateHasWaiters(raw: string): boolean {
  try {
    const data = JSON.parse(raw);
    return Array.isArray(data?.waiters) && data.waiters.length > 0;
  } catch {
    return false;
  }
}

/** Parse `muzzle status --json` into a QueueStatus snapshot. */
export function parseMuzzleStatus(raw: string): QueueStatus | null {
  try {
    const data = JSON.parse(raw);
    if (!data || typeof data !== "object") return null;
    const waiting = Array.isArray(data.waiting) ? data.waiting.length : 0;
    const held = typeof data.held === "number" ? data.held : 0;
    const budget = typeof data.budget === "number" ? data.budget : 0;
    const slowWaiters = typeof data.slow_waiters === "number" ? data.slow_waiters : 0;
    return { held, budget, waiting, slowWaiters };
  } catch {
    return null;
  }
}

/** Footer status bar text when the queue is non-empty, or undefined when empty. */
export function formatQueueStatus(s: QueueStatus | null): string | undefined {
  if (!s || s.waiting <= 0) return undefined;
  if (s.budget > 0) {
    const detail = s.slowWaiters > 0 ? `${s.slowWaiters} slow, ${s.held}/${s.budget}` : `${s.held}/${s.budget}`;
    return `muzzle: ${s.waiting} queued (${detail})`;
  }
  return `muzzle: ${s.waiting} queued`;
}

function queryStatus(bin: string): Promise<QueueStatus | null> {
  return new Promise((resolve) => {
    try {
      execFile(bin, ["status", "--json"], { timeout: STATUS_QUERY_TIMEOUT_MS }, (err, stdout) => {
        if (err) return resolve(null);
        resolve(parseMuzzleStatus(stdout));
      });
    } catch {
      // Synchronous spawn errors (e.g. EBADEXEC/EBADARCH/ENOEXEC) must never
      // reject out of the background timer and crash pi.
      resolve(null);
    }
  });
}

export interface DoctorReport {
  config_exists?: boolean;
  config_error?: string | null;
  config_hash?: string | null;
  rules?: number | null;
  warnings?: unknown[];
}

export interface TuneReport {
  machine?: {
    runs?: number;
    budget?: number;
    blocked_idle_slot_s?: number;
    held_slot_s?: number;
    queue_nonempty?: number;
    unclaimed_load?: { n?: number; p50?: number; p90?: number } | null;
  };
  rules?: Array<{
    rule?: string | null;
    clean?: number;
    oom?: number;
    slots?: number | null;
    suggest?: { slots?: number | null; tag?: string | null } | null;
  }>;
}

export interface AdviseCache {
  checked_ms: number;
  config_hash: string | null;
  banner: string | null;
}

/** Read one record from the tail of runs.jsonl without scanning older runs. */
export function lastRunConfigHash(runsPath: string): string | null {
  let fd: number | undefined;
  try {
    fd = openSync(runsPath, "r");
    let end = fstatSync(fd).size;
    const chunks: Buffer[] = [];
    while (end > 0) {
      const start = Math.max(0, end - 4096);
      const buf = Buffer.alloc(end - start);
      let len = readSync(fd, buf, 0, buf.length, start);
      end = start;
      if (chunks.length === 0) {
        // JSON whitespace after the latest record, including blank lines.
        while (len > 0 && (buf[len - 1] === 32 || (buf[len - 1]! >= 9 && buf[len - 1]! <= 13))) len--;
      }
      if (len === 0) continue;
      const newline = buf.lastIndexOf(10, len - 1);
      chunks.push(buf.subarray(newline + 1, len));
      if (newline >= 0) break;
    }
    const parsed = JSON.parse(Buffer.concat(chunks.reverse()).toString("utf8"));
    return typeof parsed?.cfg === "string" ? parsed.cfg : null;
  } catch {
    return null;
  } finally {
    if (fd !== undefined) closeSync(fd);
  }
}

/** Doctor-only heuristic (run live per session; never cached). */
export function evaluateDoctorAdvice(doctor: DoctorReport | null): string | null {
  if (!doctor) return null;
  if (doctor.config_error) return "muzzle: config error — run `muzzle doctor`";
  if (doctor.rules === 0) return "muzzle: no rules configured — run `muzzle doctor`";
  if (Array.isArray(doctor.warnings) && doctor.warnings.length > 0) {
    const n = doctor.warnings.length;
    return `muzzle: ${n} doctor ${n === 1 ? "warning" : "warnings"} — run \`muzzle doctor\``;
  }
  return null;
}

/** Report-only heuristic (cached by config_hash + TTL). */
export function evaluateReportAdvice(report: TuneReport | null): string | null {
  if (!report) return null;
  const named = (Array.isArray(report.rules) ? report.rules : []).filter(
    (r) => typeof r.rule === "string" && r.rule.length > 0,
  );
  const oomRules = named.filter((r) => (r.oom ?? 0) > 0 || r.suggest?.tag === "oom");
  if (oomRules.length > 0) {
    const n = oomRules.length;
    return `muzzle: ${n} ${n === 1 ? "rule" : "rules"} hit OOM — re-tune with \`muzzle report --since 7d\``;
  }
  const drifted = named.filter(
    (r) =>
      (r.suggest?.tag === "measured" || r.suggest?.tag === "experiment") &&
      typeof r.suggest.slots === "number" &&
      typeof r.slots === "number" &&
      r.suggest.slots !== r.slots,
  );
  const bigDelta = drifted.some((r) => Math.abs(r.suggest!.slots! - r.slots!) >= 2);
  if (drifted.length >= 2 || bigDelta) {
    const n = drifted.length;
    return `muzzle: ${n} ${n === 1 ? "rule has" : "rules have"} weight suggestions — run \`muzzle report --since 7d\``;
  }
  const m = report.machine;
  if (m && (m.runs ?? 0) >= 20) {
    if (
      typeof m.held_slot_s === "number" &&
      m.held_slot_s > 0 &&
      typeof m.blocked_idle_slot_s === "number" &&
      m.blocked_idle_slot_s / m.held_slot_s >= 0.25 &&
      (m.queue_nonempty ?? 0) >= 0.05
    ) {
      return "muzzle: high blocked-idle queue — re-tune with `muzzle report --since 7d`";
    }
    if (
      m.unclaimed_load &&
      (m.unclaimed_load.n ?? 0) >= 20 &&
      typeof m.unclaimed_load.p90 === "number" &&
      typeof m.budget === "number" &&
      m.budget > 0 &&
      m.unclaimed_load.p90 >= m.budget * 0.75
    ) {
      return `muzzle: high unclaimed load (p90 ${m.unclaimed_load.p90.toFixed(1)} cores) — check unmatched heavy commands`;
    }
  }
  return null;
}

/**
 * Pure heuristic: decide whether `doctor --json` + `report --since 7d --json`
 * warrant a re-config or re-tune banner. Returns one concise line or null.
 */
export function evaluateAdvice(doctor: DoctorReport | null, report: TuneReport | null): string | null {
  return evaluateDoctorAdvice(doctor) ?? evaluateReportAdvice(report);
}

function execJson<T>(bin: string, args: string[], timeout: number, allowNonZero = false): Promise<T | null> {
  return new Promise((resolve) => {
    try {
      execFile(bin, args, { timeout }, (err, stdout) => {
        if (err && (!allowNonZero || !stdout)) return resolve(null);
        try {
          resolve(JSON.parse(stdout) as T);
        } catch {
          resolve(null);
        }
      });
    } catch {
      resolve(null);
    }
  });
}

export interface Deps {
  findBinary?: () => string | null;
  tmpRoot?: string;
  /** Where forwarded status goes: pi's terminal. */
  writeTerminal?: (s: string) => void;
  /** Queue status bar poll interval (ms). */
  queuePollMs?: number;
  /** Override local state.json path (for tests). */
  statePath?: () => string;
  /** Delay before once-per-session advice check (ms; 0 disables in tests unless set). */
  adviseDelayMs?: number;
  /** Override advice cache TTL (ms). */
  adviseTtlMs?: number;
  /** Override slow unwrapped bash threshold (ms, for tests). */
  unwrappedSlowMs?: number;
  /** Override wall clock (for tests). */
  now?: () => number;
}

export function createExtension(deps: Deps = {}) {
  const findBinary = deps.findBinary ?? (() => findMuzzle());
  return function (pi: ExtensionAPI) {
    const g = globalThis as Record<symbol, unknown>;
    if (g[GUARD] !== undefined) return;
    const claim = {};
    g[GUARD] = claim;
    let bin: string | null | undefined;
    let missingWarned = false;
    let reportDir: string | undefined;
    const pending = new Map<string, string>();
    // A wrap-failure warning is on the footer; the next good wrap clears it.
    let wrapWarned = false;

    // toolCallId -> the status file, its child slot and the last report sent.
    const watched = new Map<string, { file: string; slot: number; sent: string }>();
    let nextSlot = 0;
    let poller: ReturnType<typeof setInterval> | undefined;
    const writeTerminal = deps.writeTerminal ?? ((s: string) => process.stdout.write(s));
    const send = (s: string) => {
      try {
        writeTerminal(s);
      } catch {
        // a closed terminal; status is a courtesy
      }
    };
    const forward = () => {
      for (const w of watched.values()) {
        let report: string;
        try {
          report = readFileSync(w.file, "utf8");
        } catch {
          continue; // not queued (yet): muzzle writes it only while waiting
        }
        if (report === w.sent) continue;
        const out = forCall(report, w.slot);
        if (out === null) continue;
        w.sent = report;
        send(out);
      }
    };
    const unwatch = (toolCallId: string) => {
      const w = watched.get(toolCallId);
      if (w === undefined) return;
      watched.delete(toolCallId);
      // A killed muzzle never writes its clear. The poller handles the
      // remaining calls without rescanning them on every tool result.
      if (w.sent !== "" && !w.sent.includes("state=clear")) send(`\x1b]7501;state=clear:id=muzzle/${w.slot}\x1b\\`);
      rmSync(w.file, { force: true });
      if (watched.size === 0 && poller !== undefined) {
        clearInterval(poller);
        poller = undefined;
      }
    };

    type StatusUI = {
      setStatus(key: string, text: string | undefined): void;
      setWidget?(key: string, lines: string[] | undefined): void;
    };
    let statusUI: StatusUI | undefined;
    let warningText: string | undefined;
    let queueText: string | undefined;
    let renderedStatus: string | undefined;
    let renderedBanner: string | undefined;

    const setBanner = (text: string | undefined, ui: StatusUI | undefined = statusUI) => {
      if (!ui?.setWidget || text === renderedBanner) return;
      renderedBanner = text;
      try {
        ui.setWidget("muzzle-advise", text ? [text] : undefined);
      } catch {
        // no UI in this mode
      }
    };

    const syncStatus = (ui: StatusUI | undefined = statusUI) => {
      if (!ui) return;
      const desired = warningText ?? queueText;
      if (desired === renderedStatus) return;
      renderedStatus = desired;
      try {
        ui.setStatus("muzzle", desired);
      } catch {
        // no UI in this mode
      }
    };

    const warn = (ctx: { ui: StatusUI }, text: string | undefined) => {
      warningText = text;
      syncStatus(ctx.ui);
    };

    const pollDelayMs = () => deps.queuePollMs ?? (g[REMOTE_BASH] !== undefined ? REMOTE_QUEUE_POLL_MS : QUEUE_POLL_MS);
    const getStatePath = deps.statePath ?? (() => localStatePath());
    const adviseDelayMs = deps.adviseDelayMs ?? ADVISE_DELAY_MS;
    const adviseTtlMs = deps.adviseTtlMs ?? ADVISE_TTL_MS;
    const unwrappedSlowMs = deps.unwrappedSlowMs ?? UNWRAPPED_SLOW_MS;
    const now = deps.now ?? (() => Date.now());
    let queueTimer: ReturnType<typeof setTimeout> | undefined;
    let adviseTimer: ReturnType<typeof setTimeout> | undefined;
    let adviseCheck: Promise<void> | undefined;
    let queueGen = 0;
    const unwrappedStarted = new Map<string, number>();
    let unwrappedSlowCount = 0;

    const stopQueuePoll = () => {
      queueGen++;
      if (queueTimer !== undefined) {
        clearTimeout(queueTimer);
        queueTimer = undefined;
      }
      if (adviseTimer !== undefined) {
        clearTimeout(adviseTimer);
        adviseTimer = undefined;
      }
      queueText = undefined;
      syncStatus();
      setBanner(undefined);
      statusUI = undefined;
      unwrappedStarted.clear();
      unwrappedSlowCount = 0;
    };

    const runAdviseCheck = async (gen: number) => {
      if (gen !== queueGen || process.env.MUZZLE_PI === "0" || g[REMOTE_BASH] !== undefined) return;
      if (bin === undefined) bin = findBinary();
      if (bin === null) return;
      // Always run `doctor --json` live (fast; exits 2 on config_error and 125
      // on state errors while still printing valid JSON).
      const doctor = await execJson<DoctorReport>(bin, ["doctor", "--json"], ADVISE_QUERY_TIMEOUT_MS, true);
      if (gen !== queueGen || g[REMOTE_BASH] !== undefined || doctor === null) return;
      const doctorBanner = evaluateDoctorAdvice(doctor);
      if (doctorBanner) {
        setBanner(doctorBanner);
        return;
      }
      const stateDir = dirname(getStatePath());
      const runsPath = join(stateDir, "runs.jsonl");
      let hasRuns = false;
      try {
        hasRuns = statSync(runsPath).size > 0;
      } catch {
        // no runs.jsonl yet
      }
      if (!hasRuns) return;
      const configHash = typeof doctor.config_hash === "string" ? doctor.config_hash : null;
      // If the user edited config after the latest recorded run, report.slots
      // still reflects the old config — wait until a run lands under the new hash.
      const lastCfg = lastRunConfigHash(runsPath);
      if (configHash && lastCfg && lastCfg !== configHash) return;
      const cachePath = join(stateDir, "pi-advise.json");
      const ts = now();
      try {
        const cached = JSON.parse(readFileSync(cachePath, "utf8")) as AdviseCache;
        const age = typeof cached?.checked_ms === "number" ? ts - cached.checked_ms : -1;
        if (age >= 0 && age < adviseTtlMs && cached.config_hash === configHash) {
          if (gen === queueGen && g[REMOTE_BASH] === undefined && typeof cached.banner === "string") {
            setBanner(cached.banner);
          }
          return;
        }
      } catch {
        // cache miss or corrupt
      }
      const report = await execJson<TuneReport>(bin, ["report", "--since", "7d", "--json"], ADVISE_QUERY_TIMEOUT_MS);
      if (gen !== queueGen || g[REMOTE_BASH] !== undefined || report === null) return;
      const banner = evaluateReportAdvice(report);
      try {
        mkdirSync(stateDir, { recursive: true });
        writeFileSync(cachePath, JSON.stringify({ checked_ms: ts, config_hash: configHash, banner }));
      } catch {
        // cache write is best-effort
      }
      if (gen === queueGen && g[REMOTE_BASH] === undefined && banner) setBanner(banner);
    };

    const readQueueStatus = async (): Promise<QueueStatus | null> => {
      if (process.env.MUZZLE_PI === "0") return null;
      if (g[REMOTE_BASH] !== undefined) {
        const provider = g[REMOTE_MUZZLE_STATUS];
        if (typeof provider !== "function") return null;
        try {
          return await (provider as RemoteStatusProvider)();
        } catch {
          return null;
        }
      }
      let raw: string;
      try {
        raw = readFileSync(getStatePath(), "utf8");
      } catch {
        return null;
      }
      if (!stateHasWaiters(raw)) return null;
      if (bin === undefined) bin = findBinary();
      if (bin === null) return null;
      const snapshot = await queryStatus(bin);
      // Re-check after await: a remote extension may have claimed REMOTE_BASH
      // while the local status query was in flight.
      if (g[REMOTE_BASH] !== undefined) return null;
      return snapshot;
    };

    const scheduleQueuePoll = (gen: number, delayMs: number) => {
      if (gen !== queueGen) return;
      queueTimer = setTimeout(async () => {
        queueTimer = undefined;
        if (gen !== queueGen) return;
        try {
          const snapshot = await readQueueStatus();
          if (gen !== queueGen) return;
          queueText = formatQueueStatus(snapshot);
          syncStatus();
        } catch {
          // Status bar is a courtesy; never crash pi or break the poll loop.
        } finally {
          if (gen === queueGen) scheduleQueuePoll(gen, pollDelayMs());
        }
      }, delayMs);
      queueTimer.unref?.();
    };

    pi.on("session_start", (_event, ctx) => {
      stopQueuePoll();
      if (!ctx.hasUI) return;
      statusUI = ctx.ui;
      // Wait one poll interval before the first tick so sibling extensions
      // (including async session_start handlers before mule) settle first.
      scheduleQueuePoll(queueGen, deps.queuePollMs ?? Math.min(500, QUEUE_POLL_MS));
      if (adviseDelayMs >= 0) {
        const gen = queueGen;
        adviseTimer = setTimeout(() => {
          adviseTimer = undefined;
          const check = runAdviseCheck(gen).catch(() => {});
          adviseCheck = check;
          void check.then(() => {
            if (adviseCheck === check) adviseCheck = undefined;
          });
        }, adviseDelayMs);
        adviseTimer.unref?.();
      }
    });

    pi.on("tool_call", async (event, ctx) => {
      try {
        if (event.toolName !== "bash") return;
        if (process.env.MUZZLE_PI === "0" || g[REMOTE_BASH] !== undefined) return;
        const input = event.input as { command?: unknown; timeout?: unknown };
        if (typeof input.command !== "string") return;
        if (bin === undefined) bin = findBinary();
        if (bin === null) {
          // Looked up once per runtime, so the warning shows once even if the
          // background queue poller already cached bin = null.
          if (!missingWarned) {
            missingWarned = true;
            warn(ctx, "muzzle not found: bash calls run unwrapped");
          }
          return;
        }
        // Belt and braces for the guard: our own rewrite is never rewritten.
        if (input.command.startsWith(`${shellQuote(bin)} run `)) return;
        const timeout = typeof input.timeout === "number" ? input.timeout : undefined;
        const gen = queueGen;
        const { command: wrapped, alreadyWrapped } = await wrap(bin, input.command, ctx.cwd, timeout);
        if (gen !== queueGen) return;
        if (wrapWarned) {
          wrapWarned = false;
          warn(ctx, undefined);
        }
        if (wrapped === null || !wrapped.startsWith("muzzle run ")) {
          // Older binaries don't report already_wrapped. Keep their
          // straightforward manual-wrap check as a fallback.
          if (!alreadyWrapped && !/(?:^|[;&|]\s*|\/)muzzle\s+run\b/.test(input.command)) {
            unwrappedStarted.set(event.toolCallId, now());
          }
          return;
        }
        reportDir ??= mkdtempSync(join(deps.tmpRoot ?? tmpdir(), "muzzle-pi-"));
        const report = join(reportDir, reportName(event.toolCallId));
        rmSync(report, { force: true });
        let status = "";
        if (forwardsStatus(ctx.mode)) {
          const file = `${report.slice(0, -".json".length)}.status`;
          rmSync(file, { force: true });
          watched.set(event.toolCallId, { file, slot: nextSlot++, sent: "" });
          poller ??= setInterval(forward, STATUS_POLL_MS);
          poller.unref?.();
          status = `--status ${shellQuote(file)} `;
        }
        input.command = `${shellQuote(bin)} run --report ${shellQuote(report)} ${status}${wrapped.slice("muzzle run ".length)}`;
        delete input.timeout;
        pending.set(event.toolCallId, report);
      } catch (e) {
        wrapWarned = true;
        warn(ctx, `muzzle wrap failed, calls run unwrapped: ${e instanceof Error ? e.message : String(e)}`);
      }
    });

    pi.on("tool_result", async (event) => {
      unwatch(event.toolCallId);
      if (event.toolName === "bash" && queueText !== undefined && queueTimer !== undefined) {
        clearTimeout(queueTimer);
        queueTimer = undefined;
        scheduleQueuePoll(queueGen, 0);
      }
      const report = pending.get(event.toolCallId);
      if (report === undefined) {
        const startedAt = unwrappedStarted.get(event.toolCallId);
        if (startedAt !== undefined) {
          unwrappedStarted.delete(event.toolCallId);
          if (now() - startedAt >= unwrappedSlowMs) {
            unwrappedSlowCount++;
            if (unwrappedSlowCount >= UNWRAPPED_SLOW_THRESHOLD && renderedBanner === undefined && g[REMOTE_BASH] === undefined) {
              const secs = Math.round(unwrappedSlowMs / 1000);
              setBanner(`muzzle: ${unwrappedSlowCount} slow unwrapped bash calls (>=${secs}s) — consider adding a rule (\`muzzle match\`)`);
            }
          }
        }
        return;
      }
      pending.delete(event.toolCallId);
      let r: Report;
      try {
        r = JSON.parse(readFileSync(report, "utf8"));
      } catch {
        // No report: aborted or killed before muzzle could write it.
        return;
      } finally {
        rmSync(report, { force: true });
      }
      pi.appendEntry("muzzle", { toolCallId: event.toolCallId, ...r });
      if (silent(r)) return;
      const line = resultLine(r);
      const content = [...event.content];
      const last = content[content.length - 1];
      if (last?.type === "text") {
        content[content.length - 1] = { ...last, text: last.text.trimEnd() ? `${last.text.trimEnd()}\n\n${line}` : line };
      } else {
        content.push({ type: "text", text: line });
      }
      // Keep structuredContent: replacing content alone would drop it.
      return { content, structuredContent: event.structuredContent };
    });

    // Pi skips tool_result for calls blocked or aborted before execution.
    // Every call emits tool_execution_end after any tool_result handler.
    pi.on("tool_execution_end", ({ toolCallId }) => {
      unwatch(toolCallId);
      unwrappedStarted.delete(toolCallId);
      const report = pending.get(toolCallId);
      if (report !== undefined) {
        pending.delete(toolCallId);
        rmSync(report, { force: true });
      }
    });

    pi.on("session_shutdown", async () => {
      stopQueuePoll();
      for (const id of [...watched.keys()]) unwatch(id);
      if (g[GUARD] === claim) delete g[GUARD];
      if (reportDir) rmSync(reportDir, { recursive: true, force: true });
      reportDir = undefined;
      pending.clear();
      await adviseCheck;
    });
  };
}

export default createExtension();
