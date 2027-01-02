//! Port of senpi `core/extensions/eval-bindings.ts` (senpi#9082): standalone eval kernel globals an extension
//! registers without publishing a tool. A binding lasts for the extension runtime and has no tool schema,
//! search entry or `executeTool` route.

use crate::{
    ExtensionFailure, ExtensionFuture, JsonValue, RegisteredTool, ToolDefinition,
    kernel_prelude::is_kernel_global_reserved,
};
use maho_ai::utils::abort::{AbortController, AbortSignal, ListenerId};
use std::{collections::BTreeMap, sync::Arc};

pub type EvalBindingSignal = AbortSignal;

/// Host-issued identity of one cell. Never take these fields from kernel arguments.
#[derive(Clone, Debug)]
pub struct EvalBindingScope {
    pub session_id: String,
    pub generation: u64,
    pub cell_id: String,
    pub turn_index: u64,
    pub scope_id: String,
    pub signal: EvalBindingSignal,
}

/// Bootstrap metadata: what a kernel needs to define the global, without the host callback.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct EvalBindingInfo {
    /// The single global installed by both bootstraps.
    pub name: String,
    pub documentation: String,
    pub javascript: String,
    pub python: String,
}

/// Answers one call with JSON, or with an image as `{"type":"image","data":...,"mimeType":...}`.
pub type EvalBindingDispatch =
    Arc<dyn Fn(JsonValue, EvalBindingScope) -> ExtensionFuture<'static, JsonValue> + Send + Sync>;

#[derive(Clone)]
pub struct EvalBinding {
    pub info: EvalBindingInfo,
    pub dispatch: EvalBindingDispatch,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum EvalBindingErrorCode {
    Invalid,
    Reserved,
    Duplicate,
    ToolCollision,
    Unknown,
    WrongSession,
}
impl EvalBindingErrorCode {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Invalid => "invalid",
            Self::Reserved => "reserved",
            Self::Duplicate => "duplicate",
            Self::ToolCollision => "tool_collision",
            Self::Unknown => "unknown",
            Self::WrongSession => "wrong_session",
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct EvalBindingError {
    pub binding_name: String,
    pub code: EvalBindingErrorCode,
}
impl EvalBindingError {
    pub(crate) fn new(binding_name: &str, code: EvalBindingErrorCode) -> Self {
        Self {
            binding_name: binding_name.into(),
            code,
        }
    }
}
impl std::fmt::Display for EvalBindingError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "Eval binding \"{}\": {}",
            self.binding_name,
            self.code.as_str()
        )
    }
}
impl std::error::Error for EvalBindingError {}
impl From<EvalBindingError> for ExtensionFailure {
    fn from(error: EvalBindingError) -> Self {
        Self::classified(
            error.to_string(),
            Some("EvalBindingError".into()),
            Some(error.code.as_str().into()),
        )
    }
}

/// Upstream checks `name in globalThis` in its own JavaScript host; this is that set for the kernel's Bun
/// runtime, identifiers only. The JavaScript bootstrap skips a global that already exists.
const JAVASCRIPT_GLOBALS: &[&str] = &[
    "AbortController",
    "AbortSignal",
    "AggregateError",
    "Array",
    "ArrayBuffer",
    "AsyncDisposableStack",
    "Atomics",
    "BigInt",
    "BigInt64Array",
    "BigUint64Array",
    "Blob",
    "Boolean",
    "BroadcastChannel",
    "Buffer",
    "BuildError",
    "BuildMessage",
    "Bun",
    "ByteLengthQueuingStrategy",
    "CloseEvent",
    "CompressionStream",
    "CountQueuingStrategy",
    "Crypto",
    "CryptoKey",
    "CustomEvent",
    "DOMException",
    "DataView",
    "Date",
    "DecompressionStream",
    "DisposableStack",
    "Error",
    "ErrorEvent",
    "EvalError",
    "Event",
    "EventTarget",
    "File",
    "FinalizationRegistry",
    "Float16Array",
    "Float32Array",
    "Float64Array",
    "FormData",
    "Function",
    "HTMLRewriter",
    "Headers",
    "Infinity",
    "Int16Array",
    "Int32Array",
    "Int8Array",
    "Intl",
    "Iterator",
    "JSON",
    "Map",
    "Math",
    "MessageChannel",
    "MessageEvent",
    "MessagePort",
    "NaN",
    "Number",
    "Object",
    "Performance",
    "PerformanceEntry",
    "PerformanceMark",
    "PerformanceMeasure",
    "PerformanceObserver",
    "PerformanceObserverEntryList",
    "PerformanceResourceTiming",
    "PerformanceServerTiming",
    "PerformanceTiming",
    "Promise",
    "Proxy",
    "RangeError",
    "ReadableByteStreamController",
    "ReadableStream",
    "ReadableStreamBYOBReader",
    "ReadableStreamBYOBRequest",
    "ReadableStreamDefaultController",
    "ReadableStreamDefaultReader",
    "ReferenceError",
    "Reflect",
    "RegExp",
    "Request",
    "ResolveError",
    "ResolveMessage",
    "Response",
    "Set",
    "ShadowRealm",
    "SharedArrayBuffer",
    "String",
    "SubtleCrypto",
    "SuppressedError",
    "Symbol",
    "SyntaxError",
    "Temporal",
    "TextDecoder",
    "TextDecoderStream",
    "TextEncoder",
    "TextEncoderStream",
    "TransformStream",
    "TransformStreamDefaultController",
    "TypeError",
    "URIError",
    "URL",
    "URLPattern",
    "URLSearchParams",
    "Uint16Array",
    "Uint32Array",
    "Uint8Array",
    "Uint8ClampedArray",
    "WeakMap",
    "WeakRef",
    "WeakSet",
    "WebAssembly",
    "WebSocket",
    "Worker",
    "WritableStream",
    "WritableStreamDefaultController",
    "WritableStreamDefaultWriter",
    "addEventListener",
    "alert",
    "atob",
    "btoa",
    "clearImmediate",
    "clearInterval",
    "clearTimeout",
    "confirm",
    "console",
    "constructor",
    "crypto",
    "decodeURI",
    "decodeURIComponent",
    "dispatchEvent",
    "encodeURI",
    "encodeURIComponent",
    "escape",
    "eval",
    "fetch",
    "global",
    "globalThis",
    "hasOwnProperty",
    "isFinite",
    "isNaN",
    "isPrototypeOf",
    "navigator",
    "onerror",
    "onmessage",
    "parseFloat",
    "parseInt",
    "performance",
    "postMessage",
    "process",
    "prompt",
    "propertyIsEnumerable",
    "queueMicrotask",
    "removeEventListener",
    "reportError",
    "self",
    "setImmediate",
    "setInterval",
    "setTimeout",
    "structuredClone",
    "toLocaleString",
    "toString",
    "undefined",
    "unescape",
    "valueOf",
];

/// Standalone names must work as bare identifiers in both languages.
const ADDITIONAL_GLOBALS: &[&str] = &[
    "wait",
    "handle",
    "packages",
    "require",
    "createRequire",
    "globalThis",
    "eval",
    "console",
    "process",
    "Bun",
    "tool_search",
];
const KEYWORDS: &[&str] = &[
    "and",
    "as",
    "assert",
    "async",
    "await",
    "break",
    "case",
    "catch",
    "class",
    "const",
    "continue",
    "debugger",
    "def",
    "default",
    "del",
    "delete",
    "do",
    "elif",
    "else",
    "enum",
    "except",
    "export",
    "extends",
    "false",
    "False",
    "finally",
    "for",
    "from",
    "function",
    "global",
    "if",
    "implements",
    "import",
    "in",
    "instanceof",
    "interface",
    "is",
    "lambda",
    "let",
    "new",
    "None",
    "nonlocal",
    "not",
    "null",
    "or",
    "package",
    "pass",
    "private",
    "protected",
    "public",
    "raise",
    "return",
    "static",
    "super",
    "switch",
    "this",
    "throw",
    "true",
    "True",
    "try",
    "typeof",
    "var",
    "void",
    "while",
    "with",
    "yield",
];

fn is_identifier(name: &str) -> bool {
    let mut bytes = name.bytes();
    bytes
        .next()
        .is_some_and(|first| first.is_ascii_alphabetic() || first == b'_')
        && bytes.all(|byte| byte.is_ascii_alphanumeric() || byte == b'_')
}

/// One extension the runner keeps, with the bindings it committed.
pub struct EvalBindingOwner<'a> {
    pub path: &'a str,
    pub tools: &'a [RegisteredTool],
    pub bindings: Vec<EvalBinding>,
}

/// One registry per extension runtime. Only successful factories enter the catalog.
#[derive(Clone, Default)]
pub(crate) struct EvalBindingRegistry {
    bindings: Vec<EvalBinding>,
    retired: AbortController,
}

impl EvalBindingRegistry {
    fn has(&self, name: &str) -> bool {
        contains(&self.bindings, name)
    }

    /// Checks a binding a loading extension registers against its own registrations and the committed ones.
    pub(crate) fn check_staged<'a>(
        &self,
        binding: &EvalBinding,
        staged: &[EvalBinding],
        tools: impl Iterator<Item = &'a RegisteredTool>,
    ) -> Result<(), EvalBindingError> {
        let EvalBindingInfo {
            name,
            documentation,
            javascript,
            python,
        } = &binding.info;
        let refuse = |code| Err(EvalBindingError::new(name, code));
        if !is_identifier(name)
            || [documentation, javascript, python]
                .iter()
                .any(|value| value.trim().is_empty())
        {
            return refuse(EvalBindingErrorCode::Invalid);
        }
        if is_kernel_global_reserved(name)
            || [JAVASCRIPT_GLOBALS, ADDITIONAL_GLOBALS, KEYWORDS]
                .iter()
                .any(|names| names.contains(&name.as_str()))
        {
            return refuse(EvalBindingErrorCode::Reserved);
        }
        if maho_tools::index::ALL_TOOL_NAMES.contains(&name.as_str()) {
            return refuse(EvalBindingErrorCode::ToolCollision);
        }
        if contains(staged, name) {
            return refuse(EvalBindingErrorCode::Duplicate);
        }
        self.check_name(name, tools)
    }

    fn check_name<'a>(
        &self,
        name: &str,
        mut tools: impl Iterator<Item = &'a RegisteredTool>,
    ) -> Result<(), EvalBindingError> {
        if self.has(name) {
            return Err(EvalBindingError::new(name, EvalBindingErrorCode::Duplicate));
        }
        if tools.any(|tool| claimed_names(&tool.definition).any(|claimed| claimed == name)) {
            return Err(EvalBindingError::new(
                name,
                EvalBindingErrorCode::ToolCollision,
            ));
        }
        Ok(())
    }

    /// Checks a tool, and the kernel globals it declares, against its extension's `own` bindings and the
    /// committed ones.
    pub(crate) fn check_tool(
        &self,
        own: &[EvalBinding],
        definition: &ToolDefinition,
    ) -> Result<(), EvalBindingError> {
        match claimed_names(definition).find(|name| self.has(name) || contains(own, name)) {
            Some(name) => Err(EvalBindingError::new(
                name,
                EvalBindingErrorCode::ToolCollision,
            )),
            None => Ok(()),
        }
    }

    /// Rechecks after an async factory: a peer may have committed while it awaited.
    pub(crate) fn validate<'a>(
        &self,
        bindings: &[EvalBinding],
        own_tools: &(impl Iterator<Item = &'a RegisteredTool> + Clone),
        peer_tools: &(impl Iterator<Item = &'a RegisteredTool> + Clone),
    ) -> Result<(), EvalBindingError> {
        for binding in bindings {
            self.check_name(
                &binding.info.name,
                peer_tools.clone().chain(own_tools.clone()),
            )?;
        }
        for tool in own_tools.clone() {
            self.check_tool(bindings, &tool.definition)?;
        }
        Ok(())
    }

    pub(crate) fn publish(&mut self, bindings: Vec<EvalBinding>) {
        self.bindings.extend(bindings);
    }

    /// Keeps the bindings of the extensions the runner kept: it may exclude a loaded extension (e.g. after
    /// trust resolution). An owner whose bindings no longer validate loses them and is returned.
    pub(crate) fn bind<'a>(
        &mut self,
        owners: Vec<EvalBindingOwner<'a>>,
        live_tools: &'a BTreeMap<String, Vec<RegisteredTool>>,
    ) -> Vec<(String, EvalBindingError)> {
        self.bindings.clear();
        let mut refused = Vec::new();
        let mut peer_tools: Vec<&RegisteredTool> = Vec::new();
        for owner in owners {
            let tools = live_tools
                .get(owner.path)
                .map_or(owner.tools, Vec::as_slice);
            let outcome =
                self.validate(&owner.bindings, &tools.iter(), &peer_tools.iter().copied());
            match outcome {
                Ok(()) => self.publish(owner.bindings),
                Err(error) => refused.push((owner.path.to_owned(), error)),
            }
            peer_tools.extend(tools);
        }
        refused
    }

    pub(crate) fn list(&self) -> Vec<EvalBindingInfo> {
        self.bindings
            .iter()
            .map(|binding| binding.info.clone())
            .collect()
    }

    /// The call to run for `name`, detached from the registry so it runs without the registry's lock.
    pub(crate) fn call(&self, name: &str) -> Result<EvalBindingCall, EvalBindingError> {
        let binding = self
            .bindings
            .iter()
            .find(|binding| binding.info.name == name)
            .ok_or_else(|| EvalBindingError::new(name, EvalBindingErrorCode::Unknown))?;
        Ok(EvalBindingCall {
            dispatch: Arc::clone(&binding.dispatch),
            retired: self.retired.signal(),
        })
    }

    /// Aborts every call in flight. Abort listeners run here, so the caller must hold no runtime lock.
    pub(crate) fn retire(self) {
        self.retired.abort(None);
    }
}

fn contains(bindings: &[EvalBinding], name: &str) -> bool {
    bindings.iter().any(|binding| binding.info.name == name)
}

fn claimed_names(definition: &ToolDefinition) -> impl Iterator<Item = &str> {
    std::iter::once(definition.name.as_str()).chain(
        definition
            .kernel_prelude
            .iter()
            .flat_map(|prelude| prelude.exports.iter().map(String::as_str)),
    )
}

pub(crate) struct EvalBindingCall {
    dispatch: EvalBindingDispatch,
    retired: AbortSignal,
}
impl EvalBindingCall {
    pub(crate) async fn run(
        self,
        input: JsonValue,
        scope: EvalBindingScope,
    ) -> Result<JsonValue, ExtensionFailure> {
        let call = AbortController::new();
        let signal = call.signal();
        let _retirement = RetirementLink::new(self.retired.clone(), call.clone());
        let source = scope.signal.clone();
        source.add_abort_listener(move |reason| call.abort(Some(reason.clone())));
        let aborted = || {
            [&self.retired, &source]
                .into_iter()
                .find_map(AbortSignal::reason)
                .map_or(Ok(()), |reason| {
                    Err(ExtensionFailure::from_abort_reason(reason))
                })
        };
        aborted()?;
        let result = (self.dispatch)(input, EvalBindingScope { signal, ..scope }).await?;
        aborted()?;
        Ok(result)
    }
}

/// Aborts one call when its runtime retires. It ends with the call, so a long-lived runtime does not keep a
/// listener per call; a callback that retains its signal still follows the cell's own signal.
struct RetirementLink {
    retired: AbortSignal,
    listener: ListenerId,
}
impl RetirementLink {
    fn new(retired: AbortSignal, call: AbortController) -> Self {
        let listener = retired.add_abort_listener(move |reason| call.abort(Some(reason.clone())));
        Self { retired, listener }
    }
}
impl Drop for RetirementLink {
    fn drop(&mut self) {
        self.retired.remove_abort_listener(self.listener);
    }
}
