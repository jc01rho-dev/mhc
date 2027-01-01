// Standalone JS eval helpers for computer-use v3 (port of packages/omo-computer-prelude/src/functions.ts).
// Kept separate from the v2 ComputerPreludeAssets facade (prelude.js) so v2 computer.window(id)
// retains its snapshot-handle contract.
// Error receipts carry freshness, not screen contents. Read explicitly for the full observation.
function stopObservation(value) {
	if (!value || typeof value !== "object" || !("generation" in value)) return null;
	const { generation } = value;
	return typeof generation === "number" && Number.isSafeInteger(generation) && generation >= 0
		? { generation }
		: null;
}

class ComputerCellStopped extends Error {
	constructor(stop, receipt) {
		super("Computer cell stopped");
		this.name = "ComputerCellStopped";
		this.code = "COMPUTER_CELL_STOPPED";
		this.stop = stop;
		this.step = stop && typeof stop === "object" && "step" in stop ? stop.step : null;
		this.report = "report" in receipt ? receipt.report : null;
		this.observation = "observation" in receipt ? stopObservation(receipt.observation) : null;
		this.toolCallId = "toolCallId" in receipt ? receipt.toolCallId : null;
		this.reports = "reports" in receipt ? receipt.reports : null;
		this.auditIds = "auditIds" in receipt ? receipt.auditIds : null;
	}
}

function checked(receipt) {
	if (receipt && typeof receipt === "object" && "stop" in receipt && receipt.stop != null) {
		throw new ComputerCellStopped(receipt.stop, receipt);
	}
	return receipt;
}

function createComputerPrelude(tool) {
	function call(method, args, id) {
		const prefix = id === undefined ? [] : [{ method: "window", args: [id] }];
		return tool.computer({ action: "call", chain: [...prefix, { method, args }] }).then(checked);
	}

	function helpers(id) {
		function targeted(method, ...args) {
			return call(method, id === undefined ? ["desktop", ...args] : args, id);
		}
		return {
			screenshot: () => targeted("screenshot"),
			observe: () => targeted("observe"),
			click: (x, y, button = "left") => targeted("click", x, y, button),
			doubleClick: (x, y, button = "left") => targeted("doubleClick", x, y, button),
			type: text => targeted("type", text),
			batch: actions =>
				tool.computer_actions({ action: "batch", target: id ?? "desktop", actions }).then(checked),
		};
	}

	return {
		...helpers(),
		capabilities: () => call("capabilities", []),
		displays: () => call("displays", []),
		window(id) {
			if (typeof id !== "string" || !id.trim()) throw new TypeError("Expected window ID");
			return helpers(id);
		},
		ax: {
			node: ref => call("ax.node", [ref]),
			children: ref => call("ax.children", [ref]),
			drill: ref => call("ax.drill", [ref]),
		},
	};
}
