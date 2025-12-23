use std::cell::RefCell;
use std::rc::Rc;
use tokio::sync::mpsc;
use v8;

use super::state::{AsyncOpResult, FileState, JsRuntimeState};
use super::OpId;

pub fn get_runtime_state(scope: &mut v8::PinScope) -> Rc<RefCell<JsRuntimeState>> {
    scope
        .get_slot::<Rc<RefCell<JsRuntimeState>>>()
        .expect("Internal error: failed to get runtime state from slot")
        .clone()
}

pub fn prepare_async_op<'s>(
    scope: &mut v8::PinScope<'s, '_>,
    state_rc: &Rc<RefCell<JsRuntimeState>>,
) -> (
    OpId,
    mpsc::UnboundedSender<AsyncOpResult>,
    tokio::runtime::Handle,
    v8::Local<'s, v8::Promise>,
) {
    let resolver = v8::PromiseResolver::new(scope).expect("Failed to create PromiseResolver");
    let promise = resolver.get_promise(scope);

    let mut state = state_rc.borrow_mut();
    let op_id = state.next_op_id;
    state.next_op_id += 1;

    let resolver_global = v8::Global::new(scope, resolver);
    state.pending_ops.insert(op_id, resolver_global);

    (op_id, state.tx.clone(), state.rt_handle.clone(), promise)
}

pub fn get_file_state_key<'s>(
    scope: &mut v8::PinScope<'s, '_>,
    state_rc: &Rc<RefCell<JsRuntimeState>>,
) -> Result<v8::Local<'s, v8::Private>, ()> {
    if let Some(key_global) = state_rc.borrow().file_state_key.as_ref() {
        Ok(v8::Local::new(scope, key_global.clone()))
    } else {
        let msg = v8::String::new(scope, "Internal error: file state key not initialized")
            .expect("Failed to create error string");
        scope.throw_exception(v8::Exception::error(scope, msg));
        Err(())
    }
}

pub fn new_v8_string<'s>(scope: &mut v8::PinScope<'s, '_>, text: &str) -> v8::Local<'s, v8::String> {
    v8::String::new(scope, text).unwrap_or_else(|| {
        v8::String::new(scope, "An error occurred, but V8 failed to allocate the error message")
            .expect("V8 out of memory: failed to allocate the fallback error message")
    })
}

pub fn throw_type_error(scope: &mut v8::PinScope, message: &str) {
    let message = new_v8_string(scope, message);
    let exception = v8::Exception::type_error(scope, message);
    scope.throw_exception(exception);
}

pub fn get_file_state_from_handle<'s>(
    scope: &mut v8::PinScope<'s, '_>,
    state_rc: &Rc<RefCell<JsRuntimeState>>,
    file_handle_obj: v8::Local<v8::Object>,
) -> Result<std::sync::Arc<FileState>, ()> {
    let key = match get_file_state_key(scope, state_rc) {
        Ok(key) => key,
        Err(_) => return Err(()),
    };

    let external_val = match file_handle_obj.get_private(scope, key) {
        Some(val) if !val.is_null() && val.is_external() => val,
        _ => {
            throw_type_error(scope, "Invalid or closed file handle");
            return Err(());
        }
    };

    let external = match v8::Local::<v8::External>::try_from(external_val) {
        Ok(ext) => ext,
        Err(_) => {
            throw_type_error(scope, "Internal error: failed to cast to External");
            return Err(());
        }
    };

    let file_state_arc = unsafe { std::sync::Arc::from_raw(external.value() as *const FileState) };
    Ok(file_state_arc)
}