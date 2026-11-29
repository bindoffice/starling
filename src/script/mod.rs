use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use sha1::{Digest, Sha1};
use tokio::sync::OwnedSemaphorePermit;

mod javascript;
mod request;
mod response;
mod rhai;

pub use request::ScriptRequest;
use request::request_to_json;
pub use response::ScriptResponse;
use response::response_from_json;

const MAX_SCRIPT_SOURCE_BYTES: u64 = 8 * 1024 * 1024;
const MAX_SCRIPT_VALUE_DEPTH: usize = 32;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ScriptLanguage {
    JavaScript,
    Rhai,
}

impl ScriptLanguage {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::JavaScript => "javascript",
            Self::Rhai => "rhai",
        }
    }

    fn from_path(path: &Path) -> Option<Self> {
        let extension = path.extension()?.to_str()?.to_ascii_lowercase();
        match extension.as_str() {
            "js" | "mjs" | "cjs" => Some(Self::JavaScript),
            "rhai" => Some(Self::Rhai),
            _ => None,
        }
    }
}

pub struct ScriptModule {
    source: String,
    compiled: CompiledScript,
    path: PathBuf,
    digest: String,
    source_len: u64,
    language: ScriptLanguage,
}

enum CompiledScript {
    JavaScript,
    Rhai(::rhai::AST),
}

impl std::fmt::Debug for ScriptModule {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("ScriptModule")
            .field("path", &self.path)
            .field("language", &self.language)
            .field("digest", &self.digest)
            .field("source_len", &self.source_len)
            .finish()
    }
}

impl ScriptModule {
    pub fn path(&self) -> &Path {
        &self.path
    }

    pub fn digest(&self) -> &str {
        &self.digest
    }

    pub fn source_len(&self) -> u64 {
        self.source_len
    }

    pub fn language(&self) -> ScriptLanguage {
        self.language
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ScriptErrorKind {
    Module,
    Compile,
    Runtime,
    Timeout,
    Limit,
    Response,
    Internal,
}

#[derive(Debug, Clone)]
pub struct ScriptError {
    kind: ScriptErrorKind,
    message: String,
}

impl ScriptError {
    fn new(kind: ScriptErrorKind, message: impl Into<String>) -> Self {
        Self {
            kind,
            message: message.into(),
        }
    }

    pub fn kind(&self) -> ScriptErrorKind {
        self.kind
    }

    pub fn message(&self) -> &str {
        &self.message
    }
}

impl std::fmt::Display for ScriptError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(&self.message)
    }
}

impl std::error::Error for ScriptError {}

#[derive(Debug, Clone, Copy)]
pub struct ScriptLimits {
    pub timeout: Duration,
    pub operation_limit: u64,
    pub request_body_max: u64,
    pub response_body_max: u64,
}

#[derive(Debug)]
pub struct ScriptCallStats {
    pub elapsed: Duration,
    pub operations: Option<u64>,
    pub language: ScriptLanguage,
}

pub fn load_module(path: &Path) -> Result<Arc<ScriptModule>, ScriptError> {
    let canonical = fs::canonicalize(path).map_err(|error| {
        ScriptError::new(
            ScriptErrorKind::Module,
            format!("cannot open script module {}: {error}", path.display()),
        )
    })?;
    let metadata = fs::metadata(&canonical).map_err(|error| {
        ScriptError::new(
            ScriptErrorKind::Module,
            format!("cannot stat script module {}: {error}", path.display()),
        )
    })?;
    if !metadata.is_file() {
        return Err(ScriptError::new(
            ScriptErrorKind::Module,
            format!("script module {} is not a regular file", path.display()),
        ));
    }
    if metadata.len() > MAX_SCRIPT_SOURCE_BYTES {
        return Err(ScriptError::new(
            ScriptErrorKind::Limit,
            format!(
                "script module {} exceeds the {MAX_SCRIPT_SOURCE_BYTES}-byte source limit",
                path.display()
            ),
        ));
    }
    let language = ScriptLanguage::from_path(&canonical).ok_or_else(|| {
        ScriptError::new(
            ScriptErrorKind::Module,
            format!(
                "cannot infer script language from {}; use .js, .mjs, .cjs, or .rhai",
                path.display()
            ),
        )
    })?;
    let source = fs::read_to_string(&canonical).map_err(|error| {
        ScriptError::new(
            ScriptErrorKind::Module,
            format!("cannot read script module {}: {error}", path.display()),
        )
    })?;
    let source_len = source.len() as u64;
    let digest = format!("{:x}", Sha1::digest(source.as_bytes()));
    let compiled = compile_source(language, &source, &canonical)?;
    Ok(Arc::new(ScriptModule {
        source,
        compiled,
        path: canonical,
        digest,
        source_len,
        language,
    }))
}

fn compile_source(
    language: ScriptLanguage,
    source: &str,
    path: &Path,
) -> Result<CompiledScript, ScriptError> {
    match language {
        ScriptLanguage::JavaScript => {
            javascript::validate(source).map_err(|error| {
                ScriptError::new(
                    ScriptErrorKind::Compile,
                    format!(
                        "cannot compile JavaScript script {}: {error}",
                        path.display()
                    ),
                )
            })?;
            Ok(CompiledScript::JavaScript)
        }
        ScriptLanguage::Rhai => {
            let engine = ::rhai::Engine::new();
            let ast = engine.compile(source).map_err(|error| {
                ScriptError::new(
                    ScriptErrorKind::Compile,
                    format!("cannot compile Rhai script {}: {error}", path.display()),
                )
            })?;
            Ok(CompiledScript::Rhai(ast))
        }
    }
}

pub(crate) async fn call(
    module: Arc<ScriptModule>,
    handler: String,
    request: ScriptRequest,
    limits: ScriptLimits,
    permit: Option<OwnedSemaphorePermit>,
) -> Result<(ScriptResponse, ScriptCallStats), ScriptError> {
    let timeout = limits.timeout.max(Duration::from_millis(1));
    let task = tokio::task::spawn_blocking(move || {
        let _permit = permit;
        let started = Instant::now();
        let deadline = started.checked_add(timeout).unwrap_or(started);
        let request_json = request_to_json(&request);
        let (result, operations) = match &module.compiled {
            CompiledScript::JavaScript => {
                let result =
                    javascript::execute(&module.source, &handler, request_json, limits, deadline);
                (result, None)
            }
            CompiledScript::Rhai(ast) => {
                let (result, operations) =
                    rhai::execute(ast, &handler, request_json, limits, deadline);
                (result, Some(operations))
            }
        };
        let elapsed = started.elapsed();
        result.map(|value| {
            let response = response_from_json(value, limits.response_body_max)?;
            Ok((
                response,
                ScriptCallStats {
                    elapsed,
                    operations,
                    language: module.language,
                },
            ))
        })?
    });

    match tokio::time::timeout(timeout, task).await {
        Ok(Ok(result)) => result,
        Ok(Err(error)) => Err(ScriptError::new(
            ScriptErrorKind::Internal,
            format!("script worker failed: {error}"),
        )),
        Err(_) => Err(ScriptError::new(
            ScriptErrorKind::Timeout,
            format!("script execution exceeded {}ms", timeout.as_millis()),
        )),
    }
}

fn runtime_error(message: impl Into<String>) -> ScriptError {
    ScriptError::new(ScriptErrorKind::Runtime, message)
}

fn limit_error(message: impl Into<String>) -> ScriptError {
    ScriptError::new(ScriptErrorKind::Limit, message)
}
