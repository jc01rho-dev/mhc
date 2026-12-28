import { isAssignmentExpression } from "./assignment-expression.js";
import { compilesAsJavaScript } from "./cell-compiles.js";
import { REGEX_PREFIX_KEYWORDS, isDecimalDigit, isDeclarationContinuation, isExpressionOperator, isIdentifierStart, isLineTerminator, nextSignificantIndex, readIdentifier, skipBlockComment, skipLineComment, skipNumberLiteral, skipQuotedLiteral, skipRegexLiteral, skipTemplateLiteral } from "./js-source-scan.js";

/** Capture only an expression tail in a cell without its own explicit return. */
export function captureLastExpression(code, marker) {
	const statementScan = scanTopLevelStatements(code);
	const objectScan = scanTopLevelStatements(code, true);
	const candidateFor = (scan) => {
		if (scan.bareBlockStart === undefined) return undefined;
		const start = scan.bareBlockStart;
		const end = scan.expressionEnd ?? code.length;
		const candidate = code.slice(start, end).trim().replace(/;+$/u, "");
		if (!compilesAsJavaScript(`return (${candidate}\n);`)) return undefined;
		return { start, end, firstReturn: scan.firstReturn, bareBlockStart: scan.bareBlockStart };
	};
	// Prefer a real object expression as one full candidate: its start, end and return scope all come from
	// the object pass. Otherwise fall back to the statement scan, which keeps blocks, regex and later statements.
	const objectCandidate = candidateFor(objectScan);
	// A return in an earlier statement block is still the cell's return even when the object pass read that block as an object.
	if (objectCandidate !== undefined && statementScan.firstReturn !== undefined && statementScan.firstReturn < objectCandidate.start) return code;
	let candidate = objectCandidate ?? candidateFor(statementScan);
	if (candidate === undefined) {
		const { lastStatementStart, expressionEnd, bareBlockStart, firstReturn } = statementScan;
		if (bareBlockStart !== undefined && lastStatementStart === bareBlockStart) return code;
		candidate = { start: lastStatementStart, end: expressionEnd ?? code.length, firstReturn, bareBlockStart };
	}
	// In a confirmed object expression `return` can be a property name, not a cell return.
	if (candidate.firstReturn !== undefined && (candidate.start !== candidate.bareBlockStart || candidate.firstReturn < candidate.start)) return code;
	const start = candidate.start;
	const tail = code.slice(start).trim();
	if (!tail || isStatementOnly(tail) || isAssignmentExpression(tail)) return code;
	return `${code.slice(0, start)}return ${marker}(), ${tail.replace(/;+$/u, "")};`;
}

// oxlint-disable-next-line eslint/no-misleading-character-class -- ECMAScript identifiers permit ZWNJ and ZWJ as individual continuation characters.
const LABEL_PREFIX_RE = /^[\p{ID_Start}$_][\p{ID_Continue}\u200c\u200d$]*\s*:/u;
// `using x = ...` / `await using x = ...`: no line break may separate the keywords and the binding (senpi#7381).
const USING_DECLARATION_RE = /^(?:await[ \t]+)?using[ \t]+(?!(?:in|of|instanceof)\b)[\p{ID_Start}$_]/u;

function isStatementOnly(source) {
	if (
		/^(?:const|let|var|if|for|while|switch|try|catch|finally|class|function|import|export|throw|return|do|break|continue|debugger)\b/u.test(
			source,
		)
	)
		return true;
	return USING_DECLARATION_RE.test(source) || LABEL_PREFIX_RE.test(source);
}

const CONTROL_PAREN_KEYWORDS = new Set(["catch", "for", "if", "switch", "while", "with"]);
// A `{` right after one of these opens a block statement, never an object literal.
const BLOCK_KEYWORDS = new Set(["catch", "do", "else", "finally", "try"]);
const STATEMENT_CONTINUATION_KEYWORDS = new Set(["catch", "else", "finally"]);
// These tokens cannot begin a new statement after a block.
const NEVER_STARTS_STATEMENT_RE = /[;?,=*%&|^<>]/u;

/**
 * Finds where the cell's last top-level statement starts. A top-level `{` in statement position (statement start, a
 * control statement's body, a function or class declaration's body) is a block statement: its `}` ends the statement,
 * so whatever follows on the same line starts the next one.
 */
function scanTopLevelStatements(code, bareBlockIsObject = false) {
	let start = 0;
	let round = 0;
	let square = 0;
	let curly = 0;
	let canStartRegex = true;
	let lastSignificant = "";
	let lastToken = "";
	let pendingControlParen = false;
	let afterControlParen = false;
	let declarationHead = false;
	let asyncAtStatementStart = false;
	let topBlock = null;
	let bareBlockStart;
	let expressionEnd;
	let pendingStatementEnd = false;
	let pendingDoWhile = false;
	let firstReturn;
	let cellBlockDepth = 0;
	// A function or class body never inherits the cell's return scope, even after a line break.
	let bodyHead = false;
	let nestedStatementStart;
	// Track pending ternary `?`s by nesting depth so an expression colon is not mistaken for a block boundary.
	let expressionColon = false;
	const controlParens = [];
	const pendingQuestions = [];
	const atStatementStart = (index) => nextSignificantIndex(code, start) === index;
	const lineBreak = (afterIndex) => {
		if (round === 0 && square === 0 && (curly === 0 || curly === cellBlockDepth)) {
			if (!canStartRegex) {
				const nextIndex = nextSignificantIndex(code, afterIndex);
				if (nextIndex < code.length && !isStatementContinuation(code, nextIndex, lastSignificant)) {
					if (curly === 0) start = nextIndex;
					else nestedStatementStart = nextIndex;
				}
			}
			// In the object rescan a line break cannot turn a division operator into a regex start.
			if (curly === 0 && !bareBlockIsObject) canStartRegex = true;
		}
	};
	for (let index = 0; index < code.length; index += 1) {
		const char = code[index];
		const next = code[index + 1];
		if (char === "/" && next === "/") {
			index = skipLineComment(code, index) - 1;
			continue;
		}
		if (char === "/" && next === "*") {
			const commentEnd = skipBlockComment(code, index);
			let hasLineTerminator = false;
			for (let scan = index + 2; scan < commentEnd; scan += 1) {
				if (isLineTerminator(code[scan])) {
					hasLineTerminator = true;
					break;
				}
			}
			// A line break inside a block comment still acts as an ASI line terminator.
			if (hasLineTerminator) lineBreak(commentEnd);
			index = commentEnd - 1;
			continue;
		}
		if (isLineTerminator(char)) {
			lineBreak(index + 1);
			continue;
		}
		if (/\s/u.test(char)) continue;
		const previousToken = lastToken;
		const previousControlClose = afterControlParen;
		const previousExpressionColon = expressionColon;
		lastToken = "";
		afterControlParen = false;
		expressionColon = false;
		if (pendingStatementEnd) {
			pendingStatementEnd = false;
			const token = isIdentifierStart(char) ? code.slice(index, readIdentifier(code, index)) : "";
			const continues = STATEMENT_CONTINUATION_KEYWORDS.has(token) || (pendingDoWhile && token === "while");
			if (!continues && !NEVER_STARTS_STATEMENT_RE.test(char)) start = index;
		}
		if (char === "'" || char === '"' || char === "`") {
			index = (char === "`" ? skipTemplateLiteral(code, index) : skipQuotedLiteral(code, index)) - 1;
			canStartRegex = false;
			lastSignificant = char;
			pendingControlParen = false;
			continue;
		}
		if (char === "/" && canStartRegex) {
			index = skipRegexLiteral(code, index) - 1;
			canStartRegex = false;
			lastSignificant = char;
			pendingControlParen = false;
			continue;
		}
		if (isIdentifierStart(char)) {
			const end = readIdentifier(code, index);
			const token = code.slice(index, end);
			const isPropertyName = lastSignificant === ".";
			const atTopLevel = round === 0 && square === 0 && curly === 0;
			if (token === "return" && !isPropertyName && round === 0 && square === 0 && curly === cellBlockDepth) {
				firstReturn ??= index;
			}
			if (round === 0 && square === 0 && curly === cellBlockDepth && !isPropertyName && (token === "function" || token === "class")) {
				bodyHead = true;
			}
			if (atTopLevel && !isPropertyName) {
				if (token === "async") asyncAtStatementStart = atStatementStart(index);
				if (token === "function" || token === "class") {
					declarationHead = atStatementStart(index) || (previousToken === "async" && asyncAtStatementStart);
				}
			}
			canStartRegex = !isPropertyName && REGEX_PREFIX_KEYWORDS.has(token);
			pendingControlParen = !isPropertyName && (CONTROL_PAREN_KEYWORDS.has(token) || (previousToken === "for" && token === "await"));
			lastToken = isPropertyName ? "" : token;
			lastSignificant = code[end - 1];
			index = end - 1;
			continue;
		}
		if (isDecimalDigit(char)) {
			index = skipNumberLiteral(code, index) - 1;
			canStartRegex = false;
			lastSignificant = char;
			pendingControlParen = false;
			continue;
		}
		if (char === "(") {
			round += 1;
			controlParens.push(pendingControlParen);
			pendingControlParen = false;
			canStartRegex = true;
			lastSignificant = char;
			continue;
		}
		if (char === ")") {
			round = Math.max(0, round - 1);
			const closesControl = controlParens.pop() === true;
			canStartRegex = closesControl;
			afterControlParen = closesControl;
			lastSignificant = char;
			continue;
		}
		if (char === "{" && round === 0 && square === 0 && curly === cellBlockDepth) {
			// Only statement blocks inherit the cell's return scope. Once inside a function,
			// arrow, class or object, even a nested control block belongs to that scope.
			// A top-level `{` after a closed `}` cannot continue that object expression; it starts the next one.
			const afterClosedObject = bareBlockIsObject && curly === 0 && lastSignificant === "}";
			if (afterClosedObject) start = index;
			const bare = curly === 0
				? atStatementStart(index)
				: /[{};]/u.test(lastSignificant) ||
					(lastSignificant === ":" && !previousExpressionColon) ||
					(!bodyHead && nestedStatementStart === index);
			const bareObject = bareBlockIsObject && curly === 0 && bare;
			const statement = !bareObject && (bare || previousControlClose || BLOCK_KEYWORDS.has(previousToken));
			bodyHead = false;
			if (statement) cellBlockDepth += 1;
			if (curly === 0) {
				if (bare) bareBlockStart = start;
				topBlock = !bareObject && (declarationHead || statement) ? { doWhile: previousToken === "do" } : null;
				declarationHead = false;
			}
		}
		if (char === "[" || char === "{") {
			if (char === "[") square += 1;
			else curly += 1;
			canStartRegex = true;
			lastSignificant = char;
			pendingControlParen = false;
			continue;
		}
		if (char === "]" || char === "}") {
			if (char === "]") square = Math.max(0, square - 1);
			else {
				curly = Math.max(0, curly - 1);
				cellBlockDepth = Math.min(cellBlockDepth, curly);
			}
			const closesBlock = char === "}" && topBlock !== null && round === 0 && square === 0 && curly === 0;
			if (closesBlock) {
				pendingStatementEnd = true;
				pendingDoWhile = topBlock.doWhile;
				topBlock = null;
			}
			canStartRegex = closesBlock;
			lastSignificant = char;
			pendingControlParen = false;
			continue;
		}
		if (char === ";" && round === 0 && square === 0 && curly === 0) {
			const nextIndex = nextSignificantIndex(code, index + 1);
			// Ignore the terminator in the compile probe even when comments follow it.
			if (nextIndex === code.length) expressionEnd = index;
			else if (!isContinuationKeyword(code, nextIndex)) start = nextIndex;
			canStartRegex = true;
			lastSignificant = char;
			pendingControlParen = false;
			continue;
		}
		if (char === "?") {
			if (next !== "?" && next !== "." && code[index - 1] !== "?") pendingQuestions.push(`${round}:${square}:${curly}`);
		} else if (char === ":") {
			const depth = `${round}:${square}:${curly}`;
			expressionColon = pendingQuestions.at(-1) === depth;
			if (expressionColon) pendingQuestions.pop();
		}
		canStartRegex = isExpressionOperator(char) || char === ",";
		lastSignificant = char;
		pendingControlParen = false;
	}
	return {
		lastStatementStart: start,
		expressionEnd,
		bareBlockStart,
		firstReturn,
	};
}

function isContinuationKeyword(code, index) {
	if (!isIdentifierStart(code[index])) return false;
	return STATEMENT_CONTINUATION_KEYWORDS.has(code.slice(index, readIdentifier(code, index)));
}

function isStatementContinuation(code, index, previousChar) {
	const char = code[index];
	if (char === "(" || char === "[" || char === "`") return previousChar !== "}" && previousChar !== "";
	if (char === "!" || char === "~") return false;
	if (char !== undefined && isDeclarationContinuation(char)) return true;
	return isContinuationKeyword(code, index);
}
