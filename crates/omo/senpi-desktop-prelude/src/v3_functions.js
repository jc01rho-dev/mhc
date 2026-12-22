// Standalone JS eval helpers for computer-use v3 (port of packages/omo-computer-prelude/src/functions.ts).
// Kept separate from the v2 ComputerPreludeAssets facade (prelude.js) so v2 computer.window(id)
// retains its snapshot-handle contract.
function createComputerPrelude(tool) {
	function call(method, args, id) {
		const prefix = id === undefined ? [] : [{ method: "window", args: [id] }];
		return tool.computer({ action: "call", chain: [...prefix, { method, args }] });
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
				tool.computer_actions({ action: "batch", target: id ?? "desktop", actions }),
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
