// The JS kernel's end of fill by secret reference (senpi#7945). A browser library in the cell finds the
// session's resolver on this realm under the symbol below and asks it for a reference with the origin the
// browser reports; the host resolves it, adds the value to the session scrub and answers. The value reaches
// only that library: every output of the session is scrubbed of it.
//
// Best-effort, and it trusts the cell: cell code can call the hook itself to read the value, `origin` is
// whatever the cell reports, and the scrub covers only the value's own encodings, so a cell that splits or
// reverses the string can still print it. The protection is against accidental leakage, not a hostile cell.
const SECRET_RESOLVER_HOOK = Symbol.for("omowright/secret-resolver/v1");
// Mirrors RESERVED_SECRET_FILL_TOOL in src/bridge/reserved.rs (this worker file cannot import Rust).
const RESERVED_SECRET_FILL_TOOL = "__secret_fill__";

export function installSecretResolverHook(callTool) {
	if (Object.prototype.hasOwnProperty.call(globalThis, SECRET_RESOLVER_HOOK)) {
		return;
	}
	Object.defineProperty(globalThis, SECRET_RESOLVER_HOOK, {
		value: ({ ref, origin }) => callTool(RESERVED_SECRET_FILL_TOOL, { ref, origin }),
		writable: false,
		enumerable: false,
		// Not configurable: a cell must not be able to replace the resolver with its own.
		configurable: false,
	});
}
