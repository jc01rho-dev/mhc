const AsyncFunction = (async () => {}).constructor;

/** True when the engine accepts `code` as the body of a cell; the code is compiled, never run. */
export function compilesAsJavaScript(code) {
	try {
		// oxlint-disable-next-line eslint/no-new-func -- compile-only probe: the function is never called.
		new AsyncFunction(code);
		return true;
	} catch (error) {
		if (error instanceof SyntaxError) return false;
		throw error;
	}
}
