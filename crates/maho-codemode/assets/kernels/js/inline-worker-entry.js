import "./power-throttling-startup.js";
import { parentPort, workerData } from "node:worker_threads";
import { createWorkerCore } from "./worker-core.js";

if (!parentPort) throw new Error("JS kernel inline fallback worker missing parentPort");

// Bound before any cell runs, so a cell-level process.exit guard (omo js-kernel-guard) cannot block
// the worker's own shutdown.
const exit = process.exit.bind(process);

const transport = {
	send(message) {
		parentPort.postMessage(message);
	},
	onMessage(handler) {
		parentPort.on("message", handler);
		return () => parentPort.off("message", handler);
	},
	close() {
		parentPort.close();
		setTimeout(() => exit(0), 0);
	},
	// The listener stays attached, so nothing the host sends is lost; only the port's hold on the loop goes.
	release() {
		parentPort.unref();
		return () => {
			parentPort.ref();
		};
	},
};

createWorkerCore(transport, {
	cwd: workerData.cwd,
	parallelPoolWidth: workerData.parallelPoolWidth,
});
