// The main-thread Bun.WebView service for one eval kernel, run by the bun relay process that hosts the kernel's
// worker thread (see src/kernels/js/worker_host.rs). Port of senpi packages/senpi-codemode/src/kernels/js/webview-host.ts
// (KernelWebViewClients) and packages/coding-agent/src/core/webview/{webview-wire,webview-readiness,webview-client,
// webview-service,native-webview,bun-chrome,windows-chrome-tree}.ts and core/session-log.ts. The kernel worker's end is
// worker-webview.js / worker-webview-client.js;
// keep the message shapes in sync with them.
//
// mhc runs every kernel in its own bun process, so that process's main thread plays the part of the senpi host main
// thread: the RPC session-worker broker (webview-broker.ts) has no counterpart, and connectWebViewService only knows
// the main-thread route.

import { execFile } from "node:child_process";
import { randomUUID } from "node:crypto";
import { appendFileSync, existsSync, mkdirSync } from "node:fs";
import { dirname, join } from "node:path";
import { isMainThread, MessageChannel } from "node:worker_threads";

// ---- webview-wire.ts ----

export const WEBVIEW_METHODS = [
	"navigate",
	"evaluate",
	"screenshot",
	"click",
	"type",
	"press",
	"scroll",
	"scrollTo",
	"resize",
	"goBack",
	"goForward",
	"reload",
	"cdp",
];

function isRecord(value) {
	return typeof value === "object" && value !== null;
}

/** Parses one message from a kernel worker; anything else is dropped at this boundary. */
export function parseClientMessage(value) {
	if (!isRecord(value)) return undefined;
	const { kind, id, viewId } = value;
	if (kind === "close-all") return typeof id === "number" ? { kind, id } : undefined;
	if (typeof viewId !== "string") return undefined;
	if (kind === "close") return value.ownerStopped === true ? { kind, viewId, ownerStopped: true } : { kind, viewId };
	if (kind === "listen") return typeof value.event === "string" ? { kind, viewId, event: value.event } : undefined;
	if (typeof id !== "number") return undefined;
	if (kind === "create") {
		const options = isRecord(value.options) ? value.options : {};
		return { kind, id, viewId, options, captureConsole: value.captureConsole === true };
	}
	if (kind === "call" && WEBVIEW_METHODS.includes(value.method) && Array.isArray(value.args)) {
		return { kind, id, viewId, method: value.method, args: value.args };
	}
	return undefined;
}

export function wireError(error) {
	if (!(error instanceof Error)) return { name: "Error", message: String(error) };
	const code = Reflect.get(error, "code");
	return { name: error.name, message: error.message, ...(typeof code === "string" ? { code } : {}) };
}

// ---- webview-readiness.ts ----

// Healthy first navigations on windows-latest measured p95 3.4 s and at most 18 s (the first Chrome
// of a cold runner); two bounded launches fit inside the eval cell's 60 s default budget.
export const DEFAULT_READINESS = { attachBoundMs: 20_000, launchAttempts: 2 };

export const READINESS_URL = "about:blank";

/** Appends one line per launch outcome to the file `SENPI_WEBVIEW_READINESS_LOG` names (CI diagnostics). */
export function readinessLogFromEnvironment() {
	const path = process.env.SENPI_WEBVIEW_READINESS_LOG;
	if (!path) return undefined;
	return (event) => {
		const outcome =
			event.type === "ready"
				? `ready launch=${event.launch} attachMs=${event.attachMs}`
				: `stalled phase=${event.phase} launch=${event.launch} (Chrome retired)`;
		appendFileSync(path, `${new Date().toISOString()} pid=${process.pid} webview ${outcome}\n`);
	};
}

/** Appends one line per failed Chrome retirement to the same CI diagnostics file (senpi#2993). */
export function retireFailureLogFromEnvironment() {
	const path = process.env.SENPI_WEBVIEW_READINESS_LOG;
	if (!path) return undefined;
	return (message) => {
		appendFileSync(path, `${new Date().toISOString()} pid=${process.pid} webview retire-failed ${JSON.stringify(message)}\n`);
	};
}

export class WebViewNotReadyError extends Error {
	code = "ERR_WEBVIEW_NOT_READY";
	phase = "cdp-target-attach";

	constructor(launches, policy) {
		super(
			`WebView never became ready: phase cdp-target-attach (the new view did not finish its first navigation within ${policy.attachBoundMs} ms) on ${launches} launch(es); each stalled launch was retired`,
		);
		this.name = "WebViewNotReadyError";
	}
}

export function timedDeadline(boundMs) {
	let timer;
	const reached = new Promise((resolve) => {
		timer = setTimeout(resolve, boundMs);
	});
	return { reached, cancel: () => clearTimeout(timer) };
}

/** Resolves the readiness navigation's duration once it settled, undefined when the deadline came first. */
export async function attachedWithin(view, deadline) {
	const startedAt = performance.now();
	const bound = deadline.reached.then(() => undefined);
	// Bun throws synchronously for some invalid states; the async wrapper turns that into a rejection.
	const navigation = (async () => await view.navigate(READINESS_URL))().then(() => Math.round(performance.now() - startedAt));
	try {
		return await Promise.race([navigation, bound]);
	} finally {
		deadline.cancel();
		// A stalled navigation is abandoned; closing its view rejects it with nobody left waiting.
		navigation.catch(() => {});
	}
}

// ---- native-webview.ts ----

/** `Bun.WebView` when this thread may construct Chrome-backed views: Bun runtime, process main thread. */
export function mainThreadWebViewClass() {
	if (!isMainThread) return undefined;
	const bun = Reflect.get(globalThis, "Bun");
	if (typeof bun !== "object" || bun === null) return undefined;
	const webView = Reflect.get(bun, "WebView");
	return typeof webView === "function" && typeof Reflect.get(webView, "closeAll") === "function" ? webView : undefined;
}

// ---- bun-chrome.ts ----

// Bun launches its Chrome with exactly this default flag run (see `Bun.WebView` backend docs);
// together with the parent pid it tells Bun's browser apart from any other Chrome we spawned.
const BUN_CHROME_FLAGS = "--remote-debugging-pipe --headless --no-first-run --no-default-browser-check";
const BROWSER_IMAGE = /chrom|msedge|brave/iu;
const EXIT_DEADLINE_MS = 5_000;
const EXIT_POLL_MS = 25;
const TOOL_MAX_BUFFER = 16 * 1024 * 1024;
// The first PowerShell start on a machine took over 8 s (senpi#9474).
const WINDOWS_LISTING_MS = 15_000;
const WINDOWS_TOOL_MS = 5_000;
// Images whose loss takes the machine (or the CI runner) down with it; Chrome never runs as one of them.
const PROTECTED_IMAGES = new Set([
	"system",
	"smss.exe",
	"csrss.exe",
	"wininit.exe",
	"winlogon.exe",
	"services.exe",
	"lsass.exe",
	"lsaiso.exe",
	"svchost.exe",
]);
// The variables that move the agent folder, in the order maho-core reads them, then the unbranded one.
const AGENT_DIR_VARIABLES = [
	"MAHO_CODING_AGENT_DIR",
	"SENPI_CODING_AGENT_DIR",
	"PI_CODING_AGENT_DIR",
	"OMO_CODING_AGENT_DIR",
	"CODING_AGENT_DIR",
];

/**
 * `getAgentDir` for the layout the relay runs in: the first configured agent folder, else `~/.omo/agent`
 * (or the relocated home's `agent` folder), matching maho-core's resolve_agent_dir for the standalone build.
 */
function agentDirFromEnvironment(env = process.env) {
	let configured;
	for (const name of AGENT_DIR_VARIABLES) {
		if (Object.hasOwn(env, name) && typeof env[name] === "string" && env[name].length > 0) {
			configured = env[name];
			break;
		}
	}
	const home = env.HOME || env.USERPROFILE;
	if (typeof configured === "string" && configured.length > 0) {
		if (configured === "~" || configured.startsWith("~/") || configured.startsWith("~\\")) {
			return home ? join(home, configured.slice(2)) : undefined;
		}
		return configured;
	}
	const relocated = env.MAHO_HOME || env.OMO_HOME;
	if (relocated) return join(relocated, "agent");
	return home ? join(home, ".omo", "agent") : undefined;
}

/** Appends a `warn` line to `<agentDir>/logs/session.log` (senpi core/session-log.ts, the one line this host writes). */
function logSessionWarning(event, data) {
	const agentDir = agentDirFromEnvironment();
	if (!agentDir) return;
	const line = JSON.stringify({ ts: new Date().toISOString(), level: "warn", event, ...data });
	try {
		const file = join(agentDir, "logs", "session.log");
		mkdirSync(dirname(file), { recursive: true });
		appendFileSync(file, `${line}\n`);
	} catch {
		// A session log that cannot be written must not hide the error the caller is reporting.
	}
}

// ---- windows-chrome-tree.ts ----

/** A Windows program by its full path, because PATH may lack its directory (senpi#9446); its bare name when that file does not exist. */
function windowsSystemTool(name) {
	const directory = name === "powershell.exe" ? join("System32", "WindowsPowerShell", "v1.0") : "System32";
	for (const root of [process.env.SystemRoot, process.env.SYSTEMROOT, process.env.windir]) {
		if (root && existsSync(join(root, directory, name))) return join(root, directory, name);
	}
	return name;
}

/** What a Windows program printed; rejects with its time limit, exit code or start error, never with an empty answer. */
function runWindowsTool(name, args, timeoutMs) {
	return new Promise((resolve, reject) => {
		const options = { timeout: timeoutMs, maxBuffer: TOOL_MAX_BUFFER, windowsHide: true };
		execFile(windowsSystemTool(name), [...args], options, (error, stdout, stderr) => {
			if (!error) resolve(String(stdout ?? ""));
			else if (error.killed) reject(new Error(`${name} was stopped at its ${timeoutMs} ms limit`));
			// execFile's own message for an exit code repeats the whole command.
			else if (typeof error.code !== "number") reject(new Error(`${name} could not run: ${error.code ?? error.message}`));
			else {
				const detail = String(stderr ?? "").trim().split(/\r?\n/u)[0].slice(0, 200);
				reject(new Error(`${name} exited with code ${error.code}${detail && `: ${detail}`}`));
			}
		});
	});
}

// [wmisearcher], not Get-CimInstance: that cmdlet's module took 22 to 37 s to load on Windows arm64 (senpi#9446).
// CreationDate is local time plus its UTC offset in minutes; ManagementDateTimeConverter was off by the time zone.
const CHROME_PROCESS_COLUMNS = "ProcessId, ParentProcessId, CreationDate, Name, CommandLine";
const CHROME_PRINT_ROW = `$flag = if ($_['CommandLine'] -like '*--remote-debugging-pipe*') { 1 } else { 0 }
"{0} {1} {2} {3} {4}" -f $_['ProcessId'], $_['ParentProcessId'], $created, $flag, $_['Name']`;

function windowsProcessQueryArgs(columns, printRow) {
	const script = `([wmisearcher]'SELECT ${columns} FROM Win32_Process').Get() |
Where-Object { $_['ProcessId'] -ne $PID } | ForEach-Object {
$created = if ($d = $_['CreationDate']) { [DateTime]::SpecifyKind([DateTime]::ParseExact($d.Substring(0, 21), 'yyyyMMddHHmmss.ffffff', [Globalization.CultureInfo]::InvariantCulture).AddMinutes(-[int]$d.Substring(21)), 'Utc').ToFileTimeUtc() } else { 0 }
${printRow} }`;
	return ["-NoProfile", "-NonInteractive", "-Command", script];
}

/** Every process on this Windows host; rejects with the reason when there is no list, so it is never taken for "none". */
async function listWindowsProcesses(timeoutMs) {
	const rows = parseWindowsProcessRows(
		await runWindowsTool("powershell.exe", windowsProcessQueryArgs(CHROME_PROCESS_COLUMNS, CHROME_PRINT_ROW), timeoutMs),
	);
	if (rows.length === 0) throw new Error("powershell.exe listed no process");
	return rows;
}

/**
 * One `pid parentPid createdFileTime flag name<TAB>commandLine` line per process. The image name comes after the
 * numbers because it can contain spaces, and the command line (printed only for a flagged process) after a tab. A
 * process without a readable creation time prints 0, so it never counts as the child of a process that has one.
 */
export function parseWindowsProcessRows(stdout) {
	const rows = [];
	for (const line of stdout.split(/\r?\n/u)) {
		const tab = line.indexOf("\t");
		const fields = tab < 0 ? line : line.slice(0, tab);
		const [pidText, parentText, createdText, flagText, ...nameParts] = fields.trim().split(/\s+/u);
		const pid = Number(pidText);
		const parentPid = Number(parentText);
		if (!Number.isInteger(pid) || pid <= 0 || !Number.isInteger(parentPid) || !/^\d+$/u.test(createdText ?? "")) continue;
		rows.push({
			pid,
			parentPid,
			createdAt: BigInt(createdText ?? "0"),
			bunChromeFlag: flagText === "1",
			name: nameParts.join(" "),
		});
	}
	return rows;
}

/**
 * Bun's Chrome browsers (direct children of `ownerPid` with a browser image and the flag, started after it) and
 * every process that genuinely descends from them. A process only counts as a child when it started after the parent
 * it names, because Windows never rewrites ParentProcessId and reuses pids quickly (senpi#2353).
 */
export function bunChromeTree(rows, ownerPid) {
	const byPid = new Map(rows.map((row) => [row.pid, row]));
	const startedAfter = (child, parentPid) => {
		const parent = byPid.get(parentPid);
		return parent !== undefined && parent.createdAt > 0n && child.createdAt >= parent.createdAt;
	};
	const tree = new Set();
	for (const row of rows) {
		if (row.parentPid === ownerPid && row.bunChromeFlag && BROWSER_IMAGE.test(row.name) && startedAfter(row, ownerPid)) tree.add(row.pid);
	}
	let grew = true;
	while (grew) {
		grew = false;
		for (const row of rows) {
			if (tree.has(row.pid) || !tree.has(row.parentPid) || !startedAfter(row, row.parentPid)) continue;
			tree.add(row.pid);
			grew = true;
		}
	}
	return [...tree];
}

/**
 * The tree to end. If the walk adopted anything that must never be killed - a protected OS image, or an ancestor
 * of this very process (killing one would end the caller) - the walk is not trusted: nothing is killed and every
 * such process is reported.
 */
export function bunChromeKillPlan(rows, ownerPid) {
	const byPid = new Map(rows.map((row) => [row.pid, row]));
	const ancestors = new Set();
	for (let current = byPid.get(ownerPid); current !== undefined && !ancestors.has(current.parentPid); ) {
		const parent = byPid.get(current.parentPid);
		if (parent === undefined || parent.createdAt > current.createdAt) break;
		ancestors.add(parent.pid);
		current = parent;
	}
	const kill = [];
	const skipped = [];
	for (const pid of bunChromeTree(rows, ownerPid)) {
		const name = byPid.get(pid)?.name ?? "";
		if (PROTECTED_IMAGES.has(name.toLowerCase())) skipped.push({ pid, name, reason: "protected_image" });
		else if (ancestors.has(pid) || pid === ownerPid) skipped.push({ pid, name, reason: "ancestor_of_this_process" });
		else kill.push(pid);
	}
	return skipped.length > 0 ? { kill: [], skipped } : { kill, skipped };
}

async function windowsBunChromeKillPlan() {
	return bunChromeKillPlan(await listWindowsProcesses(WINDOWS_LISTING_MS), process.pid);
}

// A refused kill is written to the CI readiness log, so a wrong adoption shows up as a line instead of a dead runner.
function logSkippedKills(plan) {
	if (plan.skipped.length === 0) return;
	const log = process.env.SENPI_WEBVIEW_READINESS_LOG;
	if (log === undefined || log.length === 0) return;
	try {
		mkdirSync(dirname(log), { recursive: true });
		for (const skip of plan.skipped) {
			appendFileSync(log, `${new Date().toISOString()} pid=${process.pid} chrome-retire skipped ${skip.name} (${skip.pid}): ${skip.reason}\n`);
		}
	} catch {
		// A readiness log that cannot be written must not break the retirement.
	}
}

async function windowsListedPids() {
	const stdout = await runWindowsTool("tasklist.exe", ["/FO", "CSV", "/NH"], WINDOWS_TOOL_MS);
	const pids = new Set(positivePids(stdout.split(/\r?\n/u).map((line) => line.split('","')[1] ?? "")));
	if (pids.size === 0) throw new Error("tasklist.exe listed no process");
	return pids;
}

/**
 * Windows reports a terminated process as gone to `process.kill(pid, 0)` while the process object still exists
 * (Bun holds its child's handle until it reaps it), so the wait is on the process list. Resolves whether every pid
 * left the list before the bound; rejects when the list cannot be read (senpi#9446).
 */
async function waitForWindowsRemoval(pids) {
	const deadline = Date.now() + EXIT_DEADLINE_MS;
	for (;;) {
		const listed = await windowsListedPids();
		const gone = !pids.some((pid) => listed.has(pid));
		if (gone || Date.now() >= deadline) return gone;
		await new Promise((resolve) => setTimeout(resolve, EXIT_POLL_MS));
	}
}

// Windows has no WebKit backend, so `closeAll()` can only end Chrome, but it returns while the browser and its
// helpers still run, and a Chrome launched meanwhile finds the profile locked ("Chrome process closed the pipe").
// So the tree is listed first, ended as a whole, and awaited. Resolves true once it is gone; a plan that refused to
// kill (it adopted a protected process) never counts as gone. Rejects when Windows could not be asked.
async function killWindowsBunChromeTree(closeAll) {
	const plan = await windowsBunChromeKillPlan();
	closeAll();
	logSkippedKills(plan);
	if (plan.kill.length === 0) return plan.skipped.length === 0;
	const running = plan.kill.filter(alive);
	let refusal;
	if (running.length > 0) {
		const args = ["/F", ...running.flatMap((pid) => ["/PID", String(pid)])];
		// It also fails when one of them ended meanwhile, so the list below decides.
		await runWindowsTool("taskkill.exe", args, WINDOWS_TOOL_MS).catch((error) => {
			refusal = error;
		});
	}
	const gone = await waitForWindowsRemoval(plan.kill);
	if (!gone && refusal !== undefined) throw refusal;
	return gone && plan.skipped.length === 0;
}

function run(file, args) {
	return new Promise((resolve) => {
		execFile(file, [...args], { maxBuffer: 16 * 1024 * 1024, windowsHide: true }, (_error, stdout) => resolve(String(stdout ?? "")));
	});
}

function positivePids(texts) {
	return texts.map(Number).filter((pid) => Number.isInteger(pid) && pid > 0);
}

async function bunChromePids() {
	const pids = [];
	for (const line of (await run("ps", ["-axo", "pid=,ppid=,command="])).split("\n")) {
		const [pidText = "", ppidText, ...command] = line.trim().split(/\s+/u);
		if (Number(ppidText) === process.pid && command.join(" ").includes(BUN_CHROME_FLAGS)) pids.push(pidText);
	}
	return positivePids(pids);
}

function alive(pid) {
	try {
		process.kill(pid, 0);
		return true;
	} catch (error) {
		return error instanceof Error && Reflect.get(error, "code") === "EPERM";
	}
}

async function waitForExit(pids) {
	const deadline = Date.now() + EXIT_DEADLINE_MS;
	let remaining = pids.filter(alive);
	while (remaining.length > 0 && Date.now() < deadline) {
		await new Promise((resolve) => setTimeout(resolve, EXIT_POLL_MS));
		remaining = remaining.filter(alive);
	}
}

// A zombie keeps no command line, so a dead browser child is recognized by its name alone.
async function deadBrowserChildren() {
	if (process.platform === "win32") return [];
	const pids = [];
	for (const line of (await run("ps", ["-axo", "pid=,ppid=,stat=,comm="])).split("\n")) {
		const [pidText = "", ppidText, stat = "", ...command] = line.trim().split(/\s+/u);
		if (Number(ppidText) === process.pid && stat.startsWith("Z") && BROWSER_IMAGE.test(command.join(" "))) pids.push(pidText);
	}
	return positivePids(pids);
}

/**
 * Resolves once no killed-but-unreaped Chrome child is left (bounded). A Chrome that died (crash,
 * kill) stays a zombie until Bun reaps it, and Chrome's profile lock still names that pid, so a
 * Chrome Bun launches in that window exits at once ("Chrome process closed the pipe").
 */
export async function settleDeadBunChrome() {
	await waitForExit(await deadBrowserChildren());
}

/**
 * Ends the Chrome Bun spawned once no proxied view needs it; the next Chrome-backed view respawns it.
 * `WebView.closeAll()` would do this, but on macOS it also kills the shared WebKit host that native
 * worker views (the macOS default backend) run on, so there only Bun's own Chrome child is killed.
 * On Windows the whole tree is listed, killed and its removal awaited. Resolves once those processes
 * are gone (bounded), so a released kernel leaves no Chrome behind. When Windows cannot be asked which
 * processes those are, Chrome is closed without a check and the reason goes to the session log
 * (senpi#9446). It is not thrown: a view that failed to launch is retired before its own error is
 * thrown on, and a rejection here would take that error's place.
 */
export async function retireBunChrome(webViewClass) {
	if (process.platform === "win32") {
		let closed = false;
		const closeAll = () => {
			if (closed) return;
			closed = true;
			try {
				webViewClass.closeAll();
			} catch {
				// A close that failed must not take the error the caller is reporting.
			}
		};
		try {
			await killWindowsBunChromeTree(closeAll);
		} catch (error) {
			closeAll();
			logSessionWarning("webview_chrome_retire_failed", {
				reason: error instanceof Error ? error.message : String(error),
			});
		}
		return;
	}
	const pids = await bunChromePids();
	if (process.platform === "darwin") {
		for (const pid of pids) {
			try {
				process.kill(pid, "SIGKILL");
			} catch {
				// Already gone between the listing and the kill.
			}
		}
	} else {
		webViewClass.closeAll();
	}
	await waitForExit(pids);
}

// ---- webview-client.ts ----

function stateOf(view) {
	return { url: view.url, title: view.title, loading: view.loading };
}

export function closeQuietly(view) {
	try {
		view.close();
	} catch {
		// A view whose browser already died has nothing left to close.
	}
}

/**
 * One kernel's capability: the views it created and the only port that can reach them. Nothing is
 * addressable across clients, so one client cannot see, drive, or close another's views.
 */
export class WebViewServiceClient {
	id;
	owner;
	#port;
	#host;
	#views = new Map();
	#launches = new Set();
	#released = false;

	constructor(id, owner, port, host) {
		this.id = id;
		this.owner = owner;
		this.#port = port;
		this.#host = host;
		port.on("message", (message) => void this.#handle(parseClientMessage(message)));
		port.on("close", () => this.#host.onClientClosed(this));
		port.unref?.();
	}

	get viewCount() {
		return this.#views.size;
	}

	/** Resolves once every launch this client started has been adopted or has retired its Chrome. */
	async settled() {
		await Promise.allSettled([...this.#launches]);
	}

	release() {
		if (this.#released) return;
		this.#released = true;
		for (const view of this.#views.values()) closeQuietly(view);
		this.#views.clear();
		this.#port.close();
	}

	async #handle(message) {
		if (!message || this.#released) return;
		switch (message.kind) {
			case "create":
				await this.#reply(message.id, async () => {
					const view = await this.#create(message.viewId, message.options, message.captureConsole);
					return { value: undefined, view };
				});
				return;
			case "call":
				await this.#reply(message.id, async () => {
					const view = this.#view(message.viewId);
					const method = Reflect.get(view, message.method);
					if (typeof method !== "function") throw new TypeError(`WebView.${message.method} is not available`);
					const value = await Reflect.apply(method, view, [...message.args]);
					return { value, view };
				});
				return;
			case "close": {
				const view = this.#views.get(message.viewId);
				this.#views.delete(message.viewId);
				if (view) closeQuietly(view);
				if (message.ownerStopped === true) this.#host.retireChromeIfIdle();
				return;
			}
			case "listen": {
				const view = this.#views.get(message.viewId);
				view?.addEventListener(message.event, (event) => {
					this.#emit(message.viewId, { type: "dom", name: message.event, data: Reflect.get(event, "data") });
				});
				return;
			}
			case "close-all":
				for (const view of this.#views.values()) closeQuietly(view);
				this.#views.clear();
				this.#post({ kind: "reply", id: message.id, ok: true, value: undefined });
				return;
		}
	}

	async #create(viewId, options, captureConsole) {
		if (this.#views.has(viewId)) throw new Error(`WebView ${viewId} already exists`);
		const onConsole = captureConsole ? (...args) => this.#emit(viewId, { type: "console", args }) : undefined;
		const launch = this.#host.createView(
			options,
			onConsole,
			(view) => this.#adopt(viewId, view),
			() => !this.#released,
		);
		this.#launches.add(launch);
		try {
			return await launch;
		} finally {
			this.#launches.delete(launch);
		}
	}

	#adopt(viewId, view) {
		if (this.#released) return false;
		view.onNavigated = (url, title) => this.#emit(viewId, { type: "navigated", url, title });
		view.onNavigationFailed = (error) => this.#emit(viewId, { type: "navigation-failed", error: wireError(error) });
		this.#views.set(viewId, view);
		return true;
	}

	#view(viewId) {
		const view = this.#views.get(viewId);
		if (view) return view;
		const error = new Error(`Unknown WebView ${viewId}: it was closed or belongs to another kernel`);
		Reflect.set(error, "code", "ERR_INVALID_STATE");
		throw error;
	}

	async #reply(id, work) {
		try {
			const { value, view } = await work();
			this.#post({ kind: "reply", id, ok: true, value, state: stateOf(view) });
		} catch (error) {
			this.#post({ kind: "reply", id, ok: false, error: wireError(error) });
		}
	}

	#emit(viewId, event) {
		this.#post({ kind: "event", viewId, event });
	}

	#post(message) {
		if (this.#released) return;
		try {
			this.#port.postMessage(message);
		} catch (error) {
			if (message.kind !== "reply" || !message.ok) return;
			this.#port.postMessage({ kind: "reply", id: message.id, ok: false, error: wireError(error) });
		}
	}
}

// ---- webview-service.ts ----

// Right after Chrome dies, Windows refuses to relaunch it for about a second (Bun reports
// ERR_DLOPEN_FAILED "Failed to spawn Chrome"); a missing Chrome fails the same way, so the
// retry is bounded and the last error is surfaced.
const RELAUNCH_ATTEMPTS = 8;
const RELAUNCH_RETRY_MS = 250;

function isChromeRelaunchWindow(error) {
	return error instanceof Error && Reflect.get(error, "code") === "ERR_DLOPEN_FAILED";
}

/**
 * Serves Chrome-backed `Bun.WebView`s on the process main thread (Bun allows that backend nowhere
 * else) for the kernel worker thread. Every grant is its own client: a private MessagePort plus the
 * views created through it, released as a unit by the owner that asked.
 *
 * options: readiness (Partial<{attachBoundMs, launchAttempts}>), onReadiness(event), attachDeadline(launch),
 * retireChrome(webViewClass), onRetireFailure(message) - the same seams the upstream tests drive.
 */
export class WebViewService {
	#webViewClass;
	#readiness;
	#onReadiness;
	#attachDeadline;
	#retireChrome;
	#onRetireFailure;
	#clients = new Map();
	// senpi#5936: one drop per client, so a release after the port-close drop awaits that same drop.
	#drops = new WeakMap();
	#retiring = Promise.resolve();
	#chromeInUse = false;
	// Views being constructed and not yet adopted by their client: Chrome must outlive them.
	#launching = 0;

	constructor(webViewClass, options = {}) {
		this.#webViewClass = webViewClass;
		this.#readiness = { ...DEFAULT_READINESS, ...options.readiness };
		this.#onReadiness = options.onReadiness ?? (() => {});
		const boundMs = this.#readiness.attachBoundMs;
		this.#attachDeadline = options.attachDeadline ?? (() => timedDeadline(boundMs));
		this.#retireChrome = options.retireChrome ?? retireBunChrome;
		this.#onRetireFailure = options.onRetireFailure;
	}

	get viewCount() {
		let count = 0;
		for (const client of this.#clients.values()) count += client.viewCount;
		return count;
	}

	connect(owner) {
		const clientId = randomUUID();
		const channel = new MessageChannel();
		const client = new WebViewServiceClient(clientId, owner, channel.port1, {
			createView: (options, onConsole, adopt, wanted) => this.#createView(options, onConsole, adopt, wanted),
			// A failed retirement was already reported by the chain; this path has no caller to hand it to.
			onClientClosed: (closed) => void this.#drop(closed).catch(() => {}),
			// An explicit close keeps Chrome warm for the next view; a stopped cell's close ends it once it is idle.
			retireChromeIfIdle: () => void this.#retireIfIdle().catch(() => {}),
		});
		this.#clients.set(clientId, client);
		return { clientId, port: channel.port2 };
	}

	/**
	 * Only the owner that connected a client can release it. Resolves after the client's in-flight
	 * launches settled and any Chrome retirement in flight ended, including one a closed port already started.
	 */
	async release(clientId, owner) {
		const client = this.#clients.get(clientId);
		if (client?.owner === owner) await this.#drop(client);
		await this.#retiring;
	}

	async releaseOwner(owner) {
		const owned = [...this.#clients.values()].filter((client) => client.owner === owner);
		await Promise.all(owned.map((client) => this.#drop(client)));
		await this.#retiring;
	}

	/**
	 * Launches a view, waits until it is ready, and hands it to `adopt` in the same turn, so no
	 * retirement can slip between the launch and the client's bookkeeping. A launch that fails, never
	 * becomes ready, or whose client was released while it was in flight, retires the Chrome it started
	 * unless another view still needs it; a launch that never became ready is retried on a fresh
	 * Chrome before the create fails naming the phase it stalled in.
	 */
	async #createView(options, onConsole, adopt, wanted) {
		const viewOptions = onConsole ? { ...options, console: onConsole } : options;
		for (let launch = 1; ; launch++) {
			this.#launching++;
			let view;
			try {
				view = await this.#launchReady(viewOptions, launch);
			} catch (error) {
				this.#launching--;
				await this.#retireIfIdle();
				throw error;
			}
			this.#launching--;
			if (view) {
				if (adopt(view)) return view;
				closeQuietly(view);
				await this.#retireIfIdle();
				throw new Error("WebView client released");
			}
			await this.#retireIfIdle();
			if (!wanted()) throw new Error("WebView client released");
			if (launch >= this.#readiness.launchAttempts) throw new WebViewNotReadyError(launch, this.#readiness);
		}
	}

	async #launchReady(viewOptions, launch) {
		const view = await this.#launch(viewOptions);
		let attachMs;
		try {
			attachMs = await attachedWithin(view, this.#attachDeadline(launch));
		} catch (error) {
			closeQuietly(view);
			throw error;
		}
		if (attachMs !== undefined) {
			this.#onReadiness({ type: "ready", launch, attachMs });
			return view;
		}
		closeQuietly(view);
		this.#onReadiness({ type: "stalled", phase: "cdp-target-attach", launch });
		return undefined;
	}

	async #launch(viewOptions) {
		// No retirement is scheduled while a launch is pending, so the one awaited here is the last.
		await this.#retiring;
		await settleDeadBunChrome();
		this.#chromeInUse = true;
		for (let attempt = 1; ; attempt++) {
			try {
				return new this.#webViewClass(viewOptions);
			} catch (error) {
				if (!isChromeRelaunchWindow(error) || attempt >= RELAUNCH_ATTEMPTS) throw error;
				await new Promise((resolve) => setTimeout(resolve, RELAUNCH_RETRY_MS));
			}
		}
	}

	#drop(client) {
		let dropped = this.#drops.get(client);
		if (!dropped) {
			dropped = this.#retireClient(client);
			this.#drops.set(client, dropped);
		}
		return dropped;
	}

	async #retireClient(client) {
		client.release();
		try {
			await client.settled();
			await this.#retireIfIdle();
		} finally {
			this.#clients.delete(client.id);
		}
	}

	/** Retires Chrome once no view uses it and no launch is pending; resolves when retirement ends. */
	#retireIfIdle() {
		if (!this.#chromeInUse || this.#busy()) return this.#retiring;
		this.#chromeInUse = false;
		const retirement = this.#retiring.then(() => (this.#busy() ? undefined : this.#retireChrome(this.#webViewClass)));
		// senpi#2993: the chain every later launch and retirement awaits must not keep a failure, or one
		// failed retirement would fail every launch after it. The caller of this one still gets the error.
		this.#retiring = retirement.catch((error) => this.#reportRetireFailure(error));
		return retirement;
	}

	#reportRetireFailure(error) {
		const message = error instanceof Error ? error.message : String(error);
		try {
			if (this.#onRetireFailure) {
				this.#onRetireFailure(message);
				return;
			}
		} catch {
			// The diagnostics log can be the thing that failed; fall through to the process warning.
		}
		process.emitWarning(`WebView Chrome retirement failed: ${message}`, { code: "SENPI_WEBVIEW_RETIRE_FAILED" });
	}

	#busy() {
		return this.viewCount > 0 || this.#launching > 0;
	}
}

const SERVICE_KEY = Symbol.for("senpi.webview.service");

/** The process-wide service, created on first use; undefined off the main thread or without `Bun.WebView`. */
export function mainThreadWebViewService() {
	const existing = Reflect.get(globalThis, SERVICE_KEY);
	if (existing instanceof WebViewService) return existing;
	const webViewClass = mainThreadWebViewClass();
	if (!webViewClass) return undefined;
	const onReadiness = readinessLogFromEnvironment();
	const onRetireFailure = retireFailureLogFromEnvironment();
	const service = new WebViewService(webViewClass, {
		...(onReadiness ? { onReadiness } : {}),
		...(onRetireFailure ? { onRetireFailure } : {}),
	});
	Reflect.set(globalThis, SERVICE_KEY, service);
	return service;
}

// ---- webview-broker.ts (main-thread route only) ----

/** Connects a kernel to this process's main-thread WebView service; rejects when the runtime has none. */
export async function connectWebViewService() {
	if (!isMainThread) throw new Error("no route from this worker thread to the main-thread WebView service");
	const service = mainThreadWebViewService();
	if (!service) throw new Error("Bun.WebView is not available in this runtime");
	const owner = {};
	const grant = service.connect(owner);
	return { ...grant, release: () => service.release(grant.clientId, owner) };
}

// ---- senpi-codemode kernels/js/webview-host.ts ----

function bridgeError(error) {
	return { message: error.message, name: error.name, stack: error.stack };
}

/**
 * The WebView clients one worker generation asked for. Chrome-backed `Bun.WebView`s only run on the
 * process main thread, so the worker gets a private port to the main-thread service; retiring the
 * generation (reset, close, crash, timeout) releases every view created through those ports.
 */
export class KernelWebViewClients {
	#post;
	#connect;
	#connections = new Set();
	#retired = false;

	constructor(post, connect = connectWebViewService) {
		this.#post = post;
		this.#connect = connect;
	}

	consume(message) {
		if (message?.type !== "webview-connect") return false;
		void this.#grant(message.requestId);
		return true;
	}

	async release() {
		this.#retired = true;
		const connections = [...this.#connections];
		this.#connections.clear();
		await Promise.allSettled(connections.map((connection) => connection.release()));
	}

	async #grant(requestId) {
		let connection;
		try {
			connection = await this.#connect();
		} catch (error) {
			const cause = error instanceof Error ? error : new Error(String(error));
			if (!this.#retired) this.#post({ type: "webview-port", requestId, ok: false, error: bridgeError(cause) }, []);
			return;
		}
		if (this.#retired) {
			await connection.release();
			return;
		}
		this.#connections.add(connection);
		this.#post({ type: "webview-port", requestId, ok: true, port: connection.port }, [connection.port]);
	}
}
