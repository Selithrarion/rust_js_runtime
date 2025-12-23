use std::collections::HashMap;
use std::sync::Mutex;
use std::time::Instant;
use tokio::sync::mpsc;
use v8;

use super::{ModuleId, OpId};
use super::permissions::Permissions;

#[derive(Debug)]
pub enum AsyncOpResult {
    Delay {
        id: OpId,
    },
    ModuleLoad {
        id: OpId,
        path: String,
        source: String,
    },
    Fetch {
        id: OpId,
        text: String,
    },
}

pub struct FileState {
    pub file: Mutex<Option<std::fs::File>>,
}

pub struct JsRuntimeState {
    pub rx: mpsc::UnboundedReceiver<AsyncOpResult>,
    pub tx: mpsc::UnboundedSender<AsyncOpResult>,
    pub pending_ops: HashMap<OpId, v8::Global<v8::PromiseResolver>>,
    pub next_op_id: OpId,
    pub rt_handle: tokio::runtime::Handle,
    pub module_map: HashMap<ModuleId, v8::Global<v8::Module>>,
    pub path_to_id_map: HashMap<String, ModuleId>,
    pub id_to_path_map: HashMap<ModuleId, String>,
    pub context: Option<v8::Global<v8::Context>>,
    pub builtin_modules: HashMap<String, &'static str>,
    pub permissions: Permissions,
    pub active_file_handles: HashMap<*const FileState, v8::Weak<v8::Object>>,
    pub file_state_key: Option<v8::Global<v8::Private>>,
    pub start_time: Instant,
}