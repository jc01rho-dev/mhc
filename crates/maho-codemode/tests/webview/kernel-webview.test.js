// Ports senpi test/js-kernel-webview.test.ts, js-kernel-webview-lifecycle.test.ts and
// js-kernel-webview-resilience.test.ts onto the relay process that hosts an mhc kernel worker.
import { afterAll, afterEach, beforeAll, describe, expect, it } from "bun:test";
import { connectWebViewService, KernelWebViewClients, mainThreadWebViewService, WebViewService } from "../../assets/kernels/js/webview-host.js";
import { releaseCell, runInCell } from "../../assets/kernels/js/cell-run-context.js";
import { createKernelWebView, markKernelProcessMode } from "../../assets/kernels/js/worker-webview.js";
import { alive, bunChromeChildren, bunWebViewAvailable, RelayKernel, serveFixturePage } from "./fixtures.js";

const BUDGET = 60_000;
let page;
const kernels = [];

function openKernel() {
	const kernel = new RelayKernel();
	kernels.push(kernel);
	return kernel;
}

const openView = () =>
	[
		`globalThis.view = new Bun.WebView({ backend: "chrome", width: 320, height: 240 });`,
		`await view.navigate(${JSON.stringify(page.url)});`,
		`return await view.evaluate("document.getElementById('greeting').textContent");`,
	].join("\n");

function request(port, message) {
	return new Promise((resolve) => {
		const onMessage = (reply) => {
			if (reply.kind !== "reply" || reply.id !== message.id) return;
			port.off("message", onMessage);
			resolve(reply);
		};
		port.on("message", onMessage);
		port.postMessage(message);
	});
}

describe("KernelWebViewClients grant/release loop", () => {
	function fakeConnection() {
		const released = Promise.withResolvers();
		return { connection: { clientId: crypto.randomUUID(), port: { tag: "port" }, release: async () => released.resolve() }, released: released.promise };
	}

	it("grants a port for webview-connect and passes it in the transfer list", async () => {
		const { connection } = fakeConnection();
		const posted = Promise.withResolvers();
		const clients = new KernelWebViewClients((message, transfer) => posted.resolve({ message, transfer }), async () => connection);
		expect(clients.consume({ type: "result", cellId: "c" })).toBe(false);
		expect(clients.consume({ type: "webview-connect", requestId: "r1" })).toBe(true);
		const { message, transfer } = await posted.promise;
		expect(message).toEqual({ type: "webview-port", requestId: "r1", ok: true, port: connection.port });
		expect(transfer).toEqual([connection.port]);
	});

	it("releases every granted connection when the generation retires", async () => {
		const { connection, released } = fakeConnection();
		const posted = Promise.withResolvers();
		const clients = new KernelWebViewClients(() => posted.resolve(), async () => connection);
		clients.consume({ type: "webview-connect", requestId: "r1" });
		await posted.promise;
		await clients.release();
		await released;
	});

	it("releases a connection granted after retirement instead of handing it to the dead worker", async () => {
		const { connection, released } = fakeConnection();
		const connecting = Promise.withResolvers();
		const posts = [];
		const clients = new KernelWebViewClients((message) => posts.push(message), () => connecting.promise);
		clients.consume({ type: "webview-connect", requestId: "late" });
		await clients.release();
		connecting.resolve(connection);
		await released;
		expect(posts).toEqual([]);
	});

	it("answers a failed connect with the error, and stays silent once retired", async () => {
		const posted = Promise.withResolvers();
		const clients = new KernelWebViewClients((message) => posted.resolve(message), async () => {
			throw new Error("Bun.WebView is not available in this runtime");
		});
		clients.consume({ type: "webview-connect", requestId: "r1" });
		expect(await posted.promise).toMatchObject({ type: "webview-port", requestId: "r1", ok: false, error: { message: "Bun.WebView is not available in this runtime" } });
		const retired = [];
		const quiet = new KernelWebViewClients((message) => retired.push(message), async () => {
			throw new Error("gone");
		});
		await quiet.release();
		quiet.consume({ type: "webview-connect", requestId: "r2" });
		await quiet.release();
		expect(retired).toEqual([]);
	});
});

describe("a stopped owner's views and Bun's Chrome", () => {
	class FakeView extends EventTarget {
		url = "about:blank";
		title = "";
		loading = false;
		onNavigated = null;
		onNavigationFailed = null;
		async navigate() {}
		close() {}
	}
	const FakeViewClass = Object.assign(
		class extends FakeView {
			constructor() {
				super();
			}
		},
		{ closeAll: () => {} },
	);

	function serviceCountingRetirements() {
		let retirements = 0;
		const service = new WebViewService(FakeViewClass, {
			attachDeadline: () => ({ reached: new Promise(() => {}), cancel: () => {} }),
			retireChrome: async () => {
				retirements += 1;
			},
		});
		return { service, retirements: () => retirements };
	}

	function createView(port, viewId) {
		return request(port, { kind: "create", id: 1, viewId, options: { backend: "chrome" }, captureConsole: false });
	}

	/** Posts the close, then answers once the service handled it: the port delivers in order. */
	async function close(port, viewId, ownerStopped) {
		port.postMessage(ownerStopped ? { kind: "close", viewId, ownerStopped: true } : { kind: "close", viewId });
		const after = await request(port, { kind: "call", id: 2, viewId, method: "navigate", args: ["about:blank"] });
		expect(after.ok).toBe(false);
	}

	it("keeps Chrome warm after an explicit close, and ends it once a stopped owner's close leaves it idle", async () => {
		const { service, retirements } = serviceCountingRetirements();
		const { port } = service.connect({});
		expect(await createView(port, "explicit")).toMatchObject({ ok: true });
		await close(port, "explicit", false);
		expect(retirements()).toBe(0);

		expect(await createView(port, "stopped")).toMatchObject({ ok: true });
		await close(port, "stopped", true);

		expect(service.viewCount).toBe(0);
		expect(retirements()).toBe(1);
		port.close();
	});

	it("leaves Chrome up while another kernel's view is open, and ends it after that one's owner stops too", async () => {
		const { service, retirements } = serviceCountingRetirements();
		const stopped = service.connect({});
		const other = service.connect({});
		expect(await createView(stopped.port, "a")).toMatchObject({ ok: true });
		expect(await createView(other.port, "b")).toMatchObject({ ok: true });

		await close(stopped.port, "a", true);

		expect(retirements()).toBe(0);
		expect(
			await request(other.port, { kind: "call", id: 3, viewId: "b", method: "navigate", args: ["about:blank"] }),
		).toMatchObject({ ok: true });
		await close(other.port, "b", true);
		expect(retirements()).toBe(1);
		stopped.port.close();
		other.port.close();
	});
});

describe("a cell's views through the kernel WebView bridge", () => {
	class FakeView extends EventTarget {
		url = "about:blank";
		title = "";
		loading = false;
		onNavigated = null;
		onNavigationFailed = null;
		async navigate() {}
		close() {}
	}
	const FakeViewClass = Object.assign(class extends FakeView {}, { closeAll: () => {} });

	function recordingPort() {
		const listeners = new Map();
		const posted = [];
		const reply = (id) => ({ kind: "reply", id, ok: true, value: undefined, state: { url: "about:blank", title: "", loading: false } });
		return {
			posted,
			on(event, handler) {
				listeners.set(event, handler);
			},
			postMessage(message) {
				posted.push(message);
				if (message.kind === "create" || message.kind === "call") listeners.get("message")?.(reply(message.id));
			},
		};
	}
	const tick = () => new Promise((resolve) => setImmediate(resolve));

	it("marks a stopped cell's close as ownerStopped and leaves an explicit close warm", async () => {
		const port = recordingPort();
		const WebView = createKernelWebView(FakeViewClass, async () => port);
		const explicit = { cellId: "explicit", interruption: null };
		const view = runInCell(explicit, () => new WebView({ backend: "chrome" }));
		await view.navigate("about:blank");
		view.close();
		await tick();
		expect(port.posted.filter((message) => message.kind === "close")).toHaveLength(1);
		expect(port.posted.find((message) => message.kind === "close").ownerStopped).toBeUndefined();
		releaseCell(explicit);
		await tick();
		expect(port.posted.filter((message) => message.kind === "close")).toHaveLength(1);

		const stopped = { cellId: "stopped", interruption: null };
		const stoppedView = runInCell(stopped, () => new WebView({ backend: "chrome" }));
		await stoppedView.navigate("about:blank");
		releaseCell(stopped);
		await tick();
		const closes = port.posted.filter((message) => message.kind === "close");
		expect(closes).toHaveLength(2);
		expect(closes[1].ownerStopped).toBe(true);
	});

	it("starts no Chrome for a view stopped before its port connects", async () => {
		const port = recordingPort();
		let connect;
		const WebView = createKernelWebView(
			FakeViewClass,
			() =>
				new Promise((resolve) => {
					connect = resolve;
				}),
		);
		const cell = { cellId: "early", interruption: null };
		const view = runInCell(cell, () => new WebView({ backend: "chrome" }));
		view.close();
		connect(port);
		await tick();
		expect(port.posted).toEqual([]);
	});

	describe("a process kernel's native views", () => {
		it("tracks open views, keeps Chrome on explicit close and ends it after a stopped cell's last view", () => {
			const closed = [];
			let closeAllCalls = 0;
			class NativeView extends EventTarget {
				url = "about:blank";
				title = "";
				loading = false;
				close() {
					closed.push(this);
				}
				static closeAll() {
					closeAllCalls += 1;
				}
			}
			markKernelProcessMode();
			try {
				const WebView = createKernelWebView(NativeView, async () => {
					throw new Error("no port in process mode");
				});
				const explicit = { cellId: "explicit", interruption: null };
				const view = runInCell(explicit, () => new WebView({}));
				expect(view).toBeInstanceOf(NativeView);
				view.close();
				expect(closed).toEqual([view]);
				expect(closeAllCalls).toBe(0);
				releaseCell(explicit);
				expect(closed).toEqual([view]);
				expect(closeAllCalls).toBe(0);

				const stopped = { cellId: "stopped", interruption: null };
				const stoppedView = runInCell(stopped, () => new WebView({}));
				releaseCell(stopped);
				expect(closed).toContain(stoppedView);
				expect(closeAllCalls).toBe(1);
			} finally {
				delete globalThis[Symbol.for("senpi.kernel.processMode")];
			}
		});

		it("still ends Chrome when a stopped view's close throws", () => {
			let closeAllCalls = 0;
			class ThrowingView extends EventTarget {
				url = "about:blank";
				title = "";
				loading = false;
				close() {
					throw new Error("view already closed");
				}
				static closeAll() {
					closeAllCalls += 1;
				}
			}
			markKernelProcessMode();
			try {
				const WebView = createKernelWebView(ThrowingView, async () => {
					throw new Error("no port in process mode");
				});
				const cell = { cellId: "throwing", interruption: null };
				runInCell(cell, () => new WebView({}));
				expect(releaseCell(cell)).toEqual([]);
				expect(closeAllCalls).toBe(1);
			} finally {
				delete globalThis[Symbol.for("senpi.kernel.processMode")];
			}
		});
	});
});

describe.skipIf(!bunWebViewAvailable)("Bun.WebView from an eval cell", () => {
	beforeAll(async () => {
		page = await serveFixturePage();
	});

	afterEach(async () => {
		await Promise.allSettled(kernels.splice(0).map((kernel) => kernel.close()));
	}, BUDGET);

	afterAll(async () => {
		await page?.stop();
		page = undefined;
	});

	it(
		"drives a chrome-backed view: navigate, evaluate, click, screenshot",
		async () => {
			const value = await openKernel().value(
				[
					`const view = new Bun.WebView({ backend: "chrome", width: 640, height: 480 });`,
					`await view.navigate(${JSON.stringify(page.url)});`,
					`const greeting = await view.evaluate("document.getElementById('greeting').textContent");`,
					`await view.click("#go");`,
					`const title = await view.evaluate("document.title");`,
					`const shot = await view.screenshot();`,
					`const bytes = new Uint8Array(await shot.arrayBuffer());`,
					`const result = { greeting, title, url: view.url, isBlob: shot instanceof Blob, type: shot.type, png: bytes[0] === 0x89 && bytes[1] === 0x50 };`,
					`view.close();`,
					`return result;`,
				].join("\n"),
			);
			expect(value).toMatchObject({ greeting: "hello from the fixture", title: "clicked", url: page.url, isBlob: true, type: "image/png", png: true });
		},
		BUDGET,
	);

	it(
		"serves the default backend from the main-thread service on every platform",
		async () => {
			const value = await openKernel().value(
				[
					`await using view = new Bun.WebView({ width: 320, height: 240 });`,
					`await view.navigate(${JSON.stringify(page.url)});`,
					`const greeting = await view.evaluate("document.getElementById('greeting').textContent");`,
					`return { greeting, proxied: Object.getPrototypeOf(view) === Bun.WebView.prototype, isWebView: view instanceof Bun.WebView };`,
				].join("\n"),
			);
			expect(value).toEqual({ greeting: "hello from the fixture", proxied: true, isWebView: true });
		},
		BUDGET,
	);

	it(
		"walks a chrome-backed view's history with goBack() and goForward()",
		async () => {
			const first = `data:text/html,${encodeURIComponent("<title>first</title>")}`;
			const second = `data:text/html,${encodeURIComponent("<title>second</title>")}`;
			const value = await openKernel().value(
				[
					`await using view = new Bun.WebView({ backend: "chrome", width: 320, height: 240 });`,
					`await view.navigate(${JSON.stringify(first)});`,
					`await view.navigate(${JSON.stringify(second)});`,
					`const settled = async (move) => {`,
					`  const navigated = new Promise((resolve, reject) => { view.onNavigated = resolve; view.onNavigationFailed = reject; });`,
					`  await Promise.all([navigated, move()]);`,
					`};`,
					`await settled(() => view.goBack());`,
					`await settled(() => view.goForward());`,
					`return view.url;`,
				].join("\n"),
			);
			expect(value).toBe(second);
		},
		BUDGET,
	);

	it(
		"keeps one kernel's views out of another kernel's reach",
		async () => {
			const owner = openKernel();
			const other = openKernel();
			expect(await owner.value(openView())).toBe("hello from the fixture");
			expect(await other.value(openView())).toBe("hello from the fixture");
			await other.value("Bun.WebView.closeAll(); return true;");
			expect(await owner.value(`return await view.evaluate("document.title")`)).toBe("kernel-webview");
		},
		BUDGET,
	);

	it(
		"closes the views a kernel left open when its worker exits, leaving no Chrome",
		async () => {
			const kernel = openKernel();
			expect(await kernel.value(openView())).toBe("hello from the fixture");
			const chrome = await bunChromeChildren(kernel.pid);
			expect(chrome.length).toBeGreaterThan(0);
			kernels.splice(kernels.indexOf(kernel), 1);
			expect(await kernel.close()).toBe(0);
			expect(chrome.filter(alive)).toEqual([]);
		},
		BUDGET,
	);

	it(
		"rejects instead of hanging when Chrome dies, and serves a new view afterwards",
		async () => {
			const kernel = openKernel();
			expect(await kernel.value(openView())).toBe("hello from the fixture");
			const [chrome] = await bunChromeChildren(kernel.pid);
			process.kill(chrome, "SIGKILL");
			const afterCrash = await kernel.value(`try { await view.evaluate("1 + 1"); return "resolved"; } catch (error) { return "rejected: " + error.message; }`);
			expect(afterCrash).toMatch(/^rejected: /u);
			expect(await kernel.value(`view.close();\n${openView()}`)).toBe("hello from the fixture");
		},
		BUDGET,
	);
});

describe.skipIf(!bunWebViewAvailable)("the main-thread WebView service", () => {
	beforeAll(async () => {
		page = await serveFixturePage();
	});

	afterAll(async () => {
		await page?.stop();
		page = undefined;
	});

	it(
		"answers a raw port that names another client's view as unknown, and leaves that view alive",
		async () => {
			const owner = await connectWebViewService();
			const intruder = await connectWebViewService();
			try {
				const viewId = "owner-view";
				const created = await request(owner.port, { kind: "create", id: 1, viewId, options: { backend: "chrome" }, captureConsole: false });
				expect(created.ok).toBe(true);
				const drive = await request(intruder.port, { kind: "call", id: 1, viewId, method: "navigate", args: [page.url] });
				expect(drive).toMatchObject({ ok: false, error: { message: expect.stringContaining("Unknown WebView") } });
				intruder.port.postMessage({ kind: "close", viewId });
				await intruder.release();
				const still = await request(owner.port, { kind: "call", id: 2, viewId, method: "navigate", args: [page.url] });
				expect(still.ok).toBe(true);
			} finally {
				await owner.release();
				await intruder.release();
				owner.port.close();
				intruder.port.close();
			}
			expect(mainThreadWebViewService().viewCount).toBe(0);
			expect(await bunChromeChildren()).toEqual([]);
		},
		BUDGET,
	);
});
