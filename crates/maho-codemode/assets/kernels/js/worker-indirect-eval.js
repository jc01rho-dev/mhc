import { captureLastExpression, hasTopLevelReturn } from "./last-expression.js";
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
	const explicitReturn = hasTopLevelReturn(persistentCode);
	const body = explicitReturn ? persistentCode : captureLastExpression(persistentCode);
	// Only an expression the kernel returned on the user's behalf is auto-displayed, and only that value is bounded:
	// an explicit `return` is what the cell asked for, and a bare assignment displays nothing (senpi#8077).
	const autoDisplay = !explicitReturn && body !== persistentCode;
	return { source: `(async () => {\n${body}\n})()`, autoDisplay };
}
