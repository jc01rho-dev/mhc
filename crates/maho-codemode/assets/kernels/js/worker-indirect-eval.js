import { captureLastExpression } from "./last-expression.js";
import { persistTopLevelDeclarations } from "./persist-declarations.js";

export function indirectEval(source, filename) {
	const withPragma = filename ? `${source}\n//# sourceURL=${filename}` : source;
	// oxlint-disable-next-line eslint/no-eval -- The persistent kernel evaluates user cells in global scope to retain their bindings.
	const geval = globalThis.eval;
	return geval(withPragma);
}

export async function awaitMaybePromise(value) {
	if (!value || typeof value !== "object" || typeof value.then !== "function") return value;
	return await value;
}

export function wrapUserCode(code) {
	const persistentCode = persistTopLevelDeclarations(code);
	let marker = "__senpiAutoDisplay";
	while (persistentCode.includes(marker)) marker += "_";
	const body = captureLastExpression(persistentCode, marker);
	// Only executing the generated return opts into the display limit. An earlier
	// explicit return bypasses it even in a block the scanner didn't recognize.
	const wrapped = {
		source: `(${marker}) => (async () => {\n${body}\n})()`,
		autoDisplay: false,
		markAutoDisplay: () => { wrapped.autoDisplay = true; },
	};
	return wrapped;
}
