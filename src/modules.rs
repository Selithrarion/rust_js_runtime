use std::cell::RefCell;
use std::path::PathBuf;
use std::rc::Rc;
use url::Url;
use v8;

use super::helpers::{self, get_runtime_state};
use super::permissions;
use super::state::{AsyncOpResult, JsRuntimeState};

pub fn resolve_specifier(base: &str, specifier: &str) -> Result<String, anyhow::Error> {
    if let Ok(url) = Url::parse(specifier) {
        return Ok(url.to_string());
    }
    if let Ok(base_url) = Url::parse(base) {
        if let Ok(joined_url) = base_url.join(specifier) {
            return Ok(joined_url.to_string());
        }
    }
    let mut base_path = PathBuf::from(base);
    base_path.pop();
    let resolved_path = base_path.join(specifier);
    let canonical_path = std::fs::canonicalize(resolved_path)?;
    Url::from_file_path(canonical_path)
        .map(|url| url.to_string())
        .map_err(|()| anyhow::anyhow!("Failed to convert path to URL"))
}

pub async fn load_source(path: &str) -> Result<String, anyhow::Error> {
    if let Ok(url) = Url::parse(path) {
        if url.scheme() == "file" {
            let file_path = url
                .to_file_path()
                .map_err(|_| anyhow::anyhow!("Invalid file URL"))?;
            return Ok(tokio::fs::read_to_string(file_path).await?);
        }
        if url.scheme() == "http" || url.scheme() == "https" {
            return Ok(reqwest::get(url).await?.text().await?);
        }
    }
    Err(anyhow::anyhow!("Invalid module path: {}", path))
}

pub fn host_import_module_dynamically_callback<'s>(
    scope: &mut v8::PinScope<'s, '_>,
    _host_defined_options: v8::Local<'s, v8::Data>,
    base: v8::Local<'s, v8::Value>,
    specifier: v8::Local<'s, v8::String>,
    _import_assertions: v8::Local<'s, v8::FixedArray>,
) -> Option<v8::Local<'s, v8::Promise>> {
    let specifier_str = specifier.to_rust_string_lossy(scope);
    let state_rc = get_runtime_state(scope);

    let referrer_path = base.to_rust_string_lossy(scope);

    println!(
        "[CALLBACK] host_import_module_dynamically_callback: specifier='{}', referrer='{}'",
        specifier_str, referrer_path
    );

    let is_net = specifier_str.starts_with("http");
    if permissions::check_permission(scope, &state_rc, is_net).is_err() {
        let resolver = v8::PromiseResolver::new(scope)
            .expect("Failed to create PromiseResolver for permission error");
        let promise = resolver.get_promise(scope);
        let message = helpers::new_v8_string(scope, "Permission denied");
        let error = v8::Exception::type_error(scope, message);
        resolver.reject(scope, error);
        return Some(promise);
    }

    let resolver = v8::PromiseResolver::new(scope)
        .expect("Failed to create PromiseResolver for dynamic import");
    let promise = resolver.get_promise(scope);

    let resolved_path = match resolve_specifier(&referrer_path, &specifier_str) {
        Ok(path) => path,
        Err(e) => {
            println!("[CALLBACK] Error resolving module: {}", e.to_string());
            let message = helpers::new_v8_string(scope, &e.to_string());
            let error = v8::Exception::error(scope, message);
            resolver.reject(scope, error);
            return Some(promise);
        }
    };

    if let Some(id) = state_rc.borrow().path_to_id_map.get(&resolved_path) {
        if let Some(module_global) = state_rc.borrow().module_map.get(id) {
            println!("[CALLBACK] Module found in cache: {}", resolved_path);
            let module = v8::Local::new(scope, module_global.clone());
            let namespace = module.get_module_namespace();
            let _ = resolver.resolve(scope, namespace);
            return Some(promise);
        }
    }

    let resolver_global = v8::Global::new(scope, resolver);
    let (op_id, tx, rt_handle) = {
        let mut state = state_rc.borrow_mut();
        let id = state.next_op_id;
        state.next_op_id += 1;
        state.pending_ops.insert(id, resolver_global);
        (id, state.tx.clone(), state.rt_handle.clone())
    };

    println!(
        "[CALLBACK] Added op #{} to pending_ops. Total pending: {}",
        op_id,
        state_rc.borrow().pending_ops.len()
    );
    println!(
        "[CALLBACK] Module not in cache. Spawning load task for: {}",
        resolved_path
    );
    rt_handle.spawn(async move {
        match load_source(&resolved_path).await {
            Ok(source) => tx.send(AsyncOpResult::ModuleLoad {
                id: op_id,
                path: resolved_path,
                source,
            }),
            Err(e) => tx.send(AsyncOpResult::Fetch {
                id: op_id,
                text: e.to_string(),
            }),
        }
        .unwrap_or_else(|e| println!("[ERROR] Failed to send async op result: {}", e));
    });

    Some(promise)
}

pub extern "C" fn host_initialize_import_meta_object_callback(
    context: v8::Local<v8::Context>,
    module: v8::Local<v8::Module>,
    meta: v8::Local<v8::Object>,
) {
    v8::callback_scope!(unsafe let scope, context);
    let state_rc = get_runtime_state(scope);
    let module_id = module.get_identity_hash().get();
    let path = state_rc
        .borrow()
        .id_to_path_map
        .get(&module_id)
        .cloned()
        .unwrap_or_default();
    let url_key = helpers::new_v8_string(scope, "url");
    let url_val = helpers::new_v8_string(scope, &path);
    meta.create_data_property(scope, url_key.into(), url_val.into())
        .expect("Failed to set import.meta.url");

    if let Ok(url) = Url::parse(&path) {
        if url.scheme() == "file" {
            if let Ok(file_path) = url.to_file_path() {
                if let Some(file_path_str) = file_path.to_str() {
                    let filename_key = helpers::new_v8_string(scope, "filename");
                    let filename_val = helpers::new_v8_string(scope, file_path_str);
                    meta.create_data_property(scope, filename_key.into(), filename_val.into())
                        .expect("Failed to set import.meta.filename");
                }
            }
        }
    }
}

pub fn create_script_origin<'s>(
    scope: &mut v8::PinScope<'s, '_>,
    path: &str,
    is_module: bool,
) -> v8::ScriptOrigin<'s> {
    let name = helpers::new_v8_string(scope, path);
    let source_map_url = v8::undefined(scope);
    v8::ScriptOrigin::new(
        scope,
        name.into(),
        0,
        0,
        false,
        0,
        Some(source_map_url.into()),
        false,
        false,
        is_module,
        None,
    )
}

pub fn compile_and_run_module<'s>(
    scope: &mut v8::PinScope<'s, '_>,
    state_rc: Rc<RefCell<JsRuntimeState>>,
    path: &str,
    source: &str,
) -> Option<v8::Global<v8::Module>> {
    println!("[COMPILE] Starting compilation for: {}", path);

    let origin = create_script_origin(scope, path, true);
    let mut source = v8::script_compiler::Source::new(
        helpers::new_v8_string(scope, source),
        Some(&origin),
    );
    let module = v8::script_compiler::compile_module(scope, &mut source)?;

    let module_id = module.get_identity_hash().get();
    {
        let mut state = state_rc.borrow_mut();
        state.id_to_path_map.insert(module_id, path.to_string());
        state.path_to_id_map.insert(path.to_string(), module_id);
    }

    let result = module.instantiate_module(scope, module_resolve_cb);

    if result.is_none() {
        println!("[COMPILE] Instantiation failed for {}", path);
        return None;
    }

    let _result = module.evaluate(scope)?;

    let module_global = v8::Global::new(scope, module);
    state_rc
        .borrow_mut()
        .module_map
        .insert(module_id, module_global.clone());
    Some(module_global)
}

pub fn module_resolve_cb<'a>(
    context: v8::Local<'a, v8::Context>,
    specifier: v8::Local<'a, v8::String>,
    _import_attributes: v8::Local<'a, v8::FixedArray>,
    referrer: v8::Local<'a, v8::Module>,
) -> Option<v8::Local<'a, v8::Module>> {
    v8::callback_scope!(unsafe scope, context);
    let specifier_str = specifier.to_rust_string_lossy(scope);

    if specifier_str.starts_with("node:") {
        println!(
            "[RESOLVE_CB] Attempting to load built-in module: {}",
            specifier_str
        );
        let state_rc = get_runtime_state(scope);

        if let Some(id) = state_rc.borrow().path_to_id_map.get(&specifier_str) {
            if let Some(module_global) = state_rc.borrow().module_map.get(id) {
                println!("[RESOLVE_CB] Found built-in module in cache");
                return Some(v8::Local::new(scope, module_global.clone()));
            }
        }

        let source_code_to_compile = {
            let state = state_rc.borrow();
            state.builtin_modules.get(&specifier_str).cloned()
        };

        if let Some(source_code) = source_code_to_compile {
            println!(
                "[RESOLVE_CB] Compiling built-in module '{}'.",
                specifier_str
            );
            return compile_and_run_module(scope, state_rc.clone(), &specifier_str, source_code)
                .map(|module_global| v8::Local::new(scope, module_global));
        } else {
            println!(
                "[RESOLVE_CB] Unknown built-in module: {}. Rejecting.",
                specifier_str
            );
            helpers::throw_type_error(scope, &format!("Unknown built-in module: {}", specifier_str));
            return None;
        }
    }

    println!(
        "[RESOLVE_CB] Received request for specifier: {:?}",
        specifier.to_rust_string_lossy(scope)
    );
    let state_rc = get_runtime_state(scope);

    let referrer_id = referrer.get_identity_hash().get();

    let referrer_path = match state_rc.borrow().id_to_path_map.get(&referrer_id).cloned() {
        Some(path) => path,
        None => {
            println!(
                "[RESOLVE_CB] Could not find path for referrer with id: {}",
                referrer_id
            );
            helpers::throw_type_error(scope, &format!("Module resolution error: could not find referrer path for id {}", referrer_id));
            return None;
        }
    };

    let resolved_path = match resolve_specifier(&referrer_path, &specifier_str) {
        Ok(path) => path,
        Err(e) => {
            println!(
                "[RESOLVE_CB] Failed to resolve specifier '{}': {}",
                specifier_str, e
            );
            helpers::throw_type_error(scope, &format!("Module resolution error: {}", e));
            return None;
        }
    };
    println!(
        "[RESOLVE_CB] Specifier '{}' resolved to path: {:?}",
        specifier_str, resolved_path
    );

    let is_net = resolved_path.starts_with("http");
    if permissions::check_permission(scope, &state_rc, is_net).is_err() {
        // check_permission already throws, so we just need to stop.
        return None;
    }

    {
        let state = state_rc.borrow();
        if let Some(id) = state.path_to_id_map.get(&resolved_path) {
            println!("[RESOLVE_CB] Module found in cache with id: {:?}", id);
            if let Some(module_global) = state.module_map.get(id) {
                println!("[RESOLVE_CB] Returning cached module");
                return Some(v8::Local::new(scope, module_global.clone()));
            }
        }
    }

    println!(
        "[RESOLVE_CB] Module not in cache. Loading synchronously: {}",
        resolved_path
    );
    let source_code = match Url::parse(&resolved_path)
        .map_err(|e| e.to_string())
        .and_then(|url| {
            url.to_file_path()
                .map_err(|()| "URL is not a local file path".to_string())
        })
        .and_then(|path| std::fs::read_to_string(path).map_err(|e| e.to_string()))
    {
        Ok(code) => code,
        Err(e) => {
            println!(
                "[RESOLVE_CB] Failed to read source code for '{}': {}",
                resolved_path, e
            );
            helpers::throw_type_error(scope, &format!("Failed to read module source: {}", e));
            return None;
        }
    };

    match compile_and_run_module(scope, state_rc.clone(), &resolved_path, &source_code) {
        Some(module_global) => {
            println!(
                "[RESOLVE_CB] Successfully compiled and instantiated '{}'.",
                resolved_path
            );
            Some(v8::Local::new(scope, module_global))
        }
        None => {
            println!(
                "[RESOLVE_CB] Failed to compile or instantiate '{}'.",
                resolved_path
            );
            // The error would have been thrown during compilation/instantiation.
            None
        }
    }
}