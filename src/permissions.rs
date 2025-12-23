use std::cell::RefCell;
use std::rc::Rc;
use v8;

use super::state::JsRuntimeState;
use super::helpers;

#[derive(Debug, Clone, Default)]
pub struct Permissions {
    pub allow_read: bool,
    pub allow_net: bool,
}

pub fn check_permission(
    scope: &mut v8::PinScope,
    state_rc: &Rc<RefCell<JsRuntimeState>>,
    is_net: bool,
) -> Result<(), ()> {
    let state = state_rc.borrow();
    let (has_perm, perm_name) = if is_net {
        (state.permissions.allow_net, "net")
    } else {
        (state.permissions.allow_read, "read")
    };
    if !has_perm {
        let message = format!("Permission denied: needs --allow-{}", perm_name);
        helpers::throw_type_error(scope, &message);
        return Err(());
    }
    Ok(())
}