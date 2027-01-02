// Single source of truth for the upstream senpi commits this workspace targets.
import { execFileSync } from "node:child_process";
import { resolve } from "node:path";

/**
 * Commit the golden fixtures under tools/golden/cases were generated from. It is a fixture pin, not a
 * parity claim: it may sit behind the PINS.md senpi row, which names the latest upstream commit whose
 * behaviour is ported. tools/check-pins.mjs only requires this commit to be an ancestor of that row.
 * A case that follows a later commit names it in its own "pin" field.
 */
export const SENPI_PIN = "f01af134919f0bbf24b2887000e2142dfd290567";
/** senpi v2026.12.20: the commit crates/maho-ai/data/models.json is generated from (docs/divergences.md CAT-1). */
export const SENPI_CATALOG_PIN = "7c2bffbac4e2d4906386fbcf3dfae1dee6954f98";

/** Returns the absolute SENPI_SRC path, or exits 3 when it is not a checkout at `pin`. */
export function pinnedSenpiRoot(pin = SENPI_PIN) {
	const root = resolve(process.env.SENPI_SRC ?? "/Users/indo/code/senpi");
	let head;
	try {
		head = execFileSync("git", ["-C", root, "rev-parse", "HEAD"], {
			encoding: "utf8",
			stdio: ["ignore", "pipe", "pipe"],
		}).trim();
	} catch (err) {
		console.error(`SENPI_SRC (${root}) is not a git repository: ${err.message}`);
		process.exit(3);
	}
	if (head !== pin) {
		console.error(`SENPI_SRC (${root}) is at ${head}, expected pin ${pin}`);
		process.exit(3);
	}
	return root;
}
