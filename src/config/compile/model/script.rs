use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use tokio::sync::Semaphore;

use crate::script::ScriptModule;

const DEFAULT_SCRIPT_TIMEOUT: Duration = Duration::from_millis(100);
const DEFAULT_SCRIPT_OPERATION_LIMIT: u64 = 1_000_000;
const DEFAULT_SCRIPT_REQUEST_BODY_MAX: u64 = 1024 * 1024;
const DEFAULT_SCRIPT_RESPONSE_BODY_MAX: u64 = 8 * 1024 * 1024;
const DEFAULT_SCRIPT_MAX_INSTANCES: usize = 16;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ScriptPhase {
    Content,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ScriptIsolation {
    InProcess,
    Process,
}

#[derive(Clone)]
pub struct ScriptPlugin {
    pub path: PathBuf,
    pub module: Arc<ScriptModule>,
}

impl std::fmt::Debug for ScriptPlugin {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("ScriptPlugin")
            .field("path", &self.path)
            .field("module", &self.module)
            .finish()
    }
}

#[derive(Clone)]
pub struct ScriptConfig {
    pub engine: bool,
    pub plugin: Option<ScriptPlugin>,
    pub handler: String,
    pub phase: ScriptPhase,
    pub timeout: Duration,
    pub operation_limit: u64,
    pub request_body_max: u64,
    pub response_body_max: u64,
    pub max_instances: usize,
    pub isolation: ScriptIsolation,
    pub instance_limiter: Arc<Semaphore>,
}

impl std::fmt::Debug for ScriptConfig {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("ScriptConfig")
            .field("engine", &self.engine)
            .field("plugin", &self.plugin)
            .field("handler", &self.handler)
            .field("phase", &self.phase)
            .field("timeout", &self.timeout)
            .field("operation_limit", &self.operation_limit)
            .field("request_body_max", &self.request_body_max)
            .field("response_body_max", &self.response_body_max)
            .field("max_instances", &self.max_instances)
            .field("isolation", &self.isolation)
            .finish_non_exhaustive()
    }
}

impl Default for ScriptConfig {
    fn default() -> Self {
        Self {
            engine: false,
            plugin: None,
            handler: "handle".into(),
            phase: ScriptPhase::Content,
            timeout: DEFAULT_SCRIPT_TIMEOUT,
            operation_limit: DEFAULT_SCRIPT_OPERATION_LIMIT,
            request_body_max: DEFAULT_SCRIPT_REQUEST_BODY_MAX,
            response_body_max: DEFAULT_SCRIPT_RESPONSE_BODY_MAX,
            max_instances: DEFAULT_SCRIPT_MAX_INSTANCES,
            isolation: ScriptIsolation::InProcess,
            instance_limiter: Arc::new(Semaphore::new(DEFAULT_SCRIPT_MAX_INSTANCES)),
        }
    }
}

impl ScriptConfig {
    pub fn has_plugin(&self) -> bool {
        self.plugin.is_some()
    }

    pub(in crate::config::compile) fn install_plugin(
        &mut self,
        path: PathBuf,
        module: Arc<ScriptModule>,
    ) {
        self.plugin = Some(ScriptPlugin { path, module });
        self.instance_limiter = Arc::new(Semaphore::new(self.max_instances));
    }

    pub(in crate::config::compile) fn set_max_instances(&mut self, max_instances: usize) {
        self.max_instances = max_instances;
        self.instance_limiter = Arc::new(Semaphore::new(max_instances));
    }
}
