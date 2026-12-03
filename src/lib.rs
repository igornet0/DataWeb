//! DataWeb: Servo-backed browser automation exposed to DataCode as a native
//! module (`web.browser`).
//!
//! The VM never sees Rust pointers: pages, elements and bound methods are
//! `PluginOpaque` handles (`web_page` / `web_element` / `web_method`) whose
//! integer ids are resolved in this module's thread-local registry.

mod engine;
mod error;
mod options;

use std::ffi::{CStr, CString};
use std::sync::OnceLock;

use datacode_sdk::abi::{AbiModuleDescriptor, AbiValue, VmContext};
use datacode_sdk::{check_permission, dc_trampoline_ctx, ModuleBuilder};

use engine::{ELEMENT_TAG, METHOD_TAG, PAGE_TAG};
use error::WebError;

/// Module ABI entry point (see `datacode_sdk::define_module_entry!` docs).
#[no_mangle]
pub extern "C" fn datacode_module_entry() -> *const AbiModuleDescriptor {
    static DESC: OnceLock<usize> = OnceLock::new();
    let ptr = *DESC.get_or_init(|| {
        ModuleBuilder::new("dataweb", 1, datacode_sdk::abi::DATACODE_ABI_VERSION.minor)
            .function("browser.open", dc_trampoline_ctx!(browser_open))
            .function("native_plugin_call", dc_trampoline_ctx!(native_plugin_call))
            .function("cleanup", dc_trampoline_ctx!(cleanup))
            .opaque_type(PAGE_TAG, "web_page")
            .opaque_type(ELEMENT_TAG, "web_element")
            .opaque_type(METHOD_TAG, "web_method")
            .native_plugin_call("native_plugin_call")
            .cleanup("cleanup")
            .build() as usize
    });
    ptr as *const AbiModuleDescriptor
}

// --- return buffers -------------------------------------------------------
//
// `AbiValue::Str` / `Json` / `Array` are borrowed by the VM until the native
// returns and `abi_to_value` runs. The buffers must therefore outlive the
// native call, but they must not register a TLS destructor: DataCode closes
// native libraries after a run (`dlclose`), and a destructor whose code lives
// in this module would crash the thread when it eventually runs.
//
// So the buffer holder is a leaked `Box` referenced through a raw pointer.
// It is reused and cleared on every call; only one small allocation per thread
// is ever leaked.

#[derive(Default)]
struct ReturnBuffers {
    string: Option<CString>,
    json: Option<CString>,
    array: Vec<AbiValue>,
}

thread_local! {
    static RETURN_BUFFERS: std::cell::Cell<*mut ReturnBuffers> =
        const { std::cell::Cell::new(std::ptr::null_mut()) };
}

fn with_return_buffers<T>(f: impl FnOnce(&mut ReturnBuffers) -> T) -> T {
    RETURN_BUFFERS.with(|cell| {
        let mut ptr = cell.get();
        if ptr.is_null() {
            ptr = Box::into_raw(Box::new(ReturnBuffers::default()));
            cell.set(ptr);
        }
        // SAFETY: the pointer comes from `Box::into_raw` above (or a previous
        // call on this thread) and is never freed, so it stays valid.
        f(unsafe { &mut *ptr })
    })
}

fn abi_string(value: String) -> AbiValue {
    let c = CString::new(value.replace('\0', "")).unwrap_or_default();
    with_return_buffers(|buf| {
        let ptr = c.as_ptr();
        buf.string = Some(c);
        AbiValue::Str(ptr)
    })
}

fn abi_json(value: &serde_json::Value) -> AbiValue {
    let text = serde_json::to_string(value).unwrap_or_else(|_| "null".to_string());
    let c = CString::new(text.replace('\0', "")).unwrap_or_default();
    with_return_buffers(|buf| {
        let ptr = c.as_ptr();
        buf.json = Some(c);
        AbiValue::Json(ptr)
    })
}

fn abi_opaque_array(tag: u8, ids: Vec<u64>) -> AbiValue {
    with_return_buffers(|buf| {
        buf.array.clear();
        buf.array
            .extend(ids.into_iter().map(|id| AbiValue::PluginOpaque { tag, id }));
        AbiValue::Array(buf.array.as_mut_ptr(), buf.array.len())
    })
}

// --- argument helpers -----------------------------------------------------

fn arg_str(args: &[AbiValue], idx: usize) -> Option<String> {
    match args.get(idx) {
        Some(AbiValue::Str(p)) if !p.is_null() => {
            Some(unsafe { CStr::from_ptr(*p) }.to_string_lossy().into_owned())
        }
        _ => None,
    }
}

fn optional_string(args: &[AbiValue], idx: usize) -> Option<String> {
    arg_str(args, idx)
}

fn require_string(args: &[AbiValue], idx: usize, name: &str) -> Result<String, WebError> {
    match args.get(idx) {
        Some(AbiValue::Str(p)) if !p.is_null() => {
            Ok(unsafe { CStr::from_ptr(*p) }.to_string_lossy().into_owned())
        }
        Some(AbiValue::Null) | None => Err(WebError::type_err(format!(
            "expected string {name} at argument {}",
            idx + 1
        ))),
        Some(_) => Err(WebError::type_err(format!(
            "expected string {name} at argument {}",
            idx + 1
        ))),
    }
}

fn optional_f64(args: &[AbiValue], idx: usize) -> Option<f64> {
    match args.get(idx) {
        Some(AbiValue::Float(f)) => Some(*f),
        Some(AbiValue::Int(i)) => Some(*i as f64),
        _ => None,
    }
}

// --- VM bridge helpers ----------------------------------------------------

fn raise(ctx: *mut VmContext, err: WebError) -> AbiValue {
    if !ctx.is_null() {
        let c = CString::new(err.message.clone())
            .unwrap_or_else(|_| CString::new("dataweb error").expect("empty CString"));
        unsafe { ((*ctx).throw_error)(err.code(), c.as_ptr()) };
    }
    AbiValue::Null
}

fn ensure_browser_permission(ctx: *mut VmContext) -> Result<(), WebError> {
    if check_permission(ctx, "net.browser") {
        Ok(())
    } else {
        Err(WebError::denied("net.browser"))
    }
}

/// Resolve a write path through the host sandbox (`websocket` session folders).
fn resolve_write_path(ctx: *mut VmContext, path: &str) -> Option<String> {
    if ctx.is_null() {
        return Some(path.to_string());
    }
    let c = CString::new(path).ok()?;
    let ptr = unsafe { ((*ctx).resolve_write_path)(c.as_ptr()) };
    if ptr.is_null() {
        None
    } else {
        Some(unsafe { CStr::from_ptr(ptr) }.to_string_lossy().into_owned())
    }
}

// --- exports --------------------------------------------------------------

fn browser_open(ctx: *mut VmContext, args: &[AbiValue]) -> AbiValue {
    if let Err(e) = ensure_browser_permission(ctx) {
        return raise(ctx, e);
    }
    let url = match require_string(args, 0, "url") {
        Ok(url) => url,
        Err(e) => return raise(ctx, e),
    };
    let opts = match options::parse(ctx, args.get(1..).unwrap_or(&[])) {
        Ok(opts) => opts,
        Err(e) => return raise(ctx, e),
    };
    match engine::engine_open(&url, &opts) {
        Ok(id) => AbiValue::PluginOpaque {
            tag: PAGE_TAG,
            id,
        },
        Err(e) => raise(ctx, e),
    }
}

fn cleanup(_ctx: *mut VmContext, _args: &[AbiValue]) -> AbiValue {
    engine::cleanup();
    AbiValue::Null
}

/// Tag-routed hook: `page.method`, `page.cookies`, `element.attr`, bound-call.
fn native_plugin_call(ctx: *mut VmContext, args: &[AbiValue]) -> AbiValue {
    let Some(AbiValue::PluginOpaque { tag, id }) = args.first().copied() else {
        return raise(ctx, WebError::type_err("expected web page or element receiver"));
    };
    match tag {
        PAGE_TAG => page_member(ctx, id, args),
        ELEMENT_TAG => element_member(ctx, id, args),
        METHOD_TAG => call_bound(ctx, id, args),
        _ => raise(
            ctx,
            WebError::type_err(format!("unknown dataweb opaque tag {}", tag)),
        ),
    }
}

const PAGE_METHODS: &[&str] = &[
    "goto",
    "close",
    "click",
    "type",
    "fill",
    "clear",
    "select",
    "text",
    "html",
    "screenshot",
    "wait",
    "wait_for",
    "wait_for_navigation",
    "find",
    "find_all",
    "set_cookie",
    "delete_cookie",
];

const ELEMENT_METHODS: &[&str] = &["click", "text", "html", "type", "fill", "clear", "attr"];

fn page_member(ctx: *mut VmContext, page_id: u64, args: &[AbiValue]) -> AbiValue {
    let Some(name) = arg_str(args, 1) else {
        return raise(ctx, WebError::type_err("expected page member name"));
    };
    if let Err(e) = ensure_browser_permission(ctx) {
        return raise(ctx, e);
    }
    if name == "cookies" {
        return match engine::engine_cookies(page_id) {
            Ok(value) => abi_json(&value),
            Err(e) => raise(ctx, e),
        };
    }
    if name == "__html__" {
        return match engine::engine_page_html(page_id, None) {
            Ok(html) => abi_string(html),
            Err(e) => raise(ctx, e),
        };
    }
    if PAGE_METHODS.contains(&name.as_str()) {
        let id = engine::engine_bind(PAGE_TAG, page_id, &name);
        return AbiValue::PluginOpaque {
            tag: METHOD_TAG,
            id,
        };
    }
    raise(
        ctx,
        WebError::key(format!("WebPage has no property '{}'", name)),
    )
}

fn element_member(ctx: *mut VmContext, element_id: u64, args: &[AbiValue]) -> AbiValue {
    let Some(name) = arg_str(args, 1) else {
        return raise(ctx, WebError::type_err("expected element member name"));
    };
    if let Err(e) = ensure_browser_permission(ctx) {
        return raise(ctx, e);
    }
    if name == "attributes" {
        return match engine::engine_element_attributes(element_id) {
            Ok(value) => abi_json(&value),
            Err(e) => raise(ctx, e),
        };
    }
    if name == "__html__" {
        return match engine::engine_element_html(element_id) {
            Ok(html) => abi_string(html),
            Err(e) => raise(ctx, e),
        };
    }
    if ELEMENT_METHODS.contains(&name.as_str()) {
        let id = engine::engine_bind(ELEMENT_TAG, element_id, &name);
        return AbiValue::PluginOpaque {
            tag: METHOD_TAG,
            id,
        };
    }
    raise(
        ctx,
        WebError::key(format!("WebElement has no property '{}'", name)),
    )
}

fn call_bound(ctx: *mut VmContext, method_id: u64, args: &[AbiValue]) -> AbiValue {
    let Some(bound) = engine::engine_method(method_id) else {
        return raise(ctx, WebError::runtime("web method handle is no longer valid"));
    };
    if let Err(e) = ensure_browser_permission(ctx) {
        return raise(ctx, e);
    }
    let mut rest = args.get(1..).unwrap_or(&[]);
    // `recv.method(...)` compiles to `[recv, args..., recv, method]`; the VM
    // strips the duplicated receiver for native/class methods, and bound
    // plugin methods receive it as their first argument. Drop it here.
    if let Some(AbiValue::PluginOpaque { tag, id }) = rest.first() {
        if *tag == bound.receiver_tag && *id == bound.receiver_id {
            rest = &rest[1..];
        }
    }
    match bound.receiver_tag {
        PAGE_TAG => dispatch_page_method(ctx, bound.receiver_id, &bound.method, rest),
        ELEMENT_TAG => dispatch_element_method(ctx, bound.receiver_id, &bound.method, rest),
        _ => raise(ctx, WebError::runtime("unknown web receiver")),
    }
}

macro_rules! try_raise {
    ($ctx:expr, $expr:expr) => {
        match $expr {
            Ok(value) => value,
            Err(e) => return raise($ctx, e),
        }
    };
}

fn dispatch_page_method(
    ctx: *mut VmContext,
    page_id: u64,
    method: &str,
    args: &[AbiValue],
) -> AbiValue {
    match method {
        "goto" => {
            let url = try_raise!(ctx, require_string(args, 0, "url"));
            try_raise!(ctx, engine::engine_goto(page_id, &url));
            AbiValue::Null
        }
        "close" => {
            try_raise!(ctx, engine::engine_close_page(page_id));
            AbiValue::Null
        }
        "click" => {
            let sel = try_raise!(ctx, require_string(args, 0, "selector"));
            try_raise!(ctx, engine::engine_page_click(page_id, &sel));
            AbiValue::Null
        }
        "type" => {
            let sel = try_raise!(ctx, require_string(args, 0, "selector"));
            let text = try_raise!(ctx, require_string(args, 1, "text"));
            try_raise!(ctx, engine::engine_page_type(page_id, &sel, &text));
            AbiValue::Null
        }
        "fill" => {
            let sel = try_raise!(ctx, require_string(args, 0, "selector"));
            let text = try_raise!(ctx, require_string(args, 1, "text"));
            try_raise!(ctx, engine::engine_page_fill(page_id, &sel, &text));
            AbiValue::Null
        }
        "clear" => {
            let sel = try_raise!(ctx, require_string(args, 0, "selector"));
            try_raise!(ctx, engine::engine_page_clear(page_id, &sel));
            AbiValue::Null
        }
        "select" => {
            let sel = try_raise!(ctx, require_string(args, 0, "selector"));
            let value = try_raise!(ctx, require_string(args, 1, "value"));
            try_raise!(ctx, engine::engine_page_select(page_id, &sel, &value));
            AbiValue::Null
        }
        "text" => {
            let sel = optional_string(args, 0);
            let text = try_raise!(ctx, engine::engine_page_text(page_id, sel.as_deref()));
            abi_string(text)
        }
        "html" => {
            let sel = optional_string(args, 0);
            let html = try_raise!(ctx, engine::engine_page_html(page_id, sel.as_deref()));
            abi_string(html)
        }
        "screenshot" => {
            let path = try_raise!(ctx, require_string(args, 0, "path"));
            let Some(resolved) = resolve_write_path(ctx, &path) else {
                return raise(
                    ctx,
                    WebError::io(format!("cannot write screenshot to '{}'", path)),
                );
            };
            let sel = optional_string(args, 1);
            try_raise!(
                ctx,
                engine::engine_screenshot(page_id, &resolved, sel.as_deref())
            );
            AbiValue::Null
        }
        "wait" => {
            let secs = optional_f64(args, 0).unwrap_or(0.0);
            try_raise!(ctx, engine::engine_page_wait(secs));
            AbiValue::Null
        }
        "wait_for" => {
            let sel = try_raise!(ctx, require_string(args, 0, "selector"));
            let timeout = optional_f64(args, 1);
            try_raise!(ctx, engine::engine_page_wait_for(page_id, &sel, timeout));
            AbiValue::Null
        }
        "wait_for_navigation" => {
            let timeout = optional_f64(args, 0);
            try_raise!(
                ctx,
                engine::engine_page_wait_for_navigation(page_id, timeout)
            );
            AbiValue::Null
        }
        "find" => {
            let sel = try_raise!(ctx, require_string(args, 0, "selector"));
            match engine::engine_find(page_id, &sel) {
                Ok(id) => AbiValue::PluginOpaque {
                    tag: ELEMENT_TAG,
                    id,
                },
                Err(e) => raise(ctx, e),
            }
        }
        "find_all" => {
            let sel = try_raise!(ctx, require_string(args, 0, "selector"));
            match engine::engine_find_all(page_id, &sel) {
                Ok(ids) => abi_opaque_array(ELEMENT_TAG, ids),
                Err(e) => raise(ctx, e),
            }
        }
        "set_cookie" => {
            let name = try_raise!(ctx, require_string(args, 0, "name"));
            let value = try_raise!(ctx, require_string(args, 1, "value"));
            try_raise!(ctx, engine::engine_set_cookie(page_id, &name, &value));
            AbiValue::Null
        }
        "delete_cookie" => {
            let name = try_raise!(ctx, require_string(args, 0, "name"));
            try_raise!(ctx, engine::engine_delete_cookie(page_id, &name));
            AbiValue::Null
        }
        other => raise(
            ctx,
            WebError::key(format!("WebPage has no property '{}'", other)),
        ),
    }
}

fn dispatch_element_method(
    ctx: *mut VmContext,
    element_id: u64,
    method: &str,
    args: &[AbiValue],
) -> AbiValue {    match method {
        "click" => {
            try_raise!(ctx, engine::engine_element_click(element_id));
            AbiValue::Null
        }
        "text" => {
            let text = try_raise!(ctx, engine::engine_element_text(element_id));
            abi_string(text)
        }
        "html" => {
            let html = try_raise!(ctx, engine::engine_element_html(element_id));
            abi_string(html)
        }
        "type" => {
            let text = try_raise!(ctx, require_string(args, 0, "text"));
            try_raise!(ctx, engine::engine_element_type(element_id, &text));
            AbiValue::Null
        }
        "fill" => {
            let text = try_raise!(ctx, require_string(args, 0, "text"));
            try_raise!(ctx, engine::engine_element_fill(element_id, &text));
            AbiValue::Null
        }
        "clear" => {
            try_raise!(ctx, engine::engine_element_clear(element_id));
            AbiValue::Null
        }
        "attr" => {
            let name = try_raise!(ctx, require_string(args, 0, "name"));
            let value = try_raise!(ctx, engine::engine_element_attr(element_id, &name));
            abi_string(value)
        }
        other => raise(
            ctx,
            WebError::key(format!("WebElement has no property '{}'", other)),
        ),
    }
}

#[cfg(test)]
mod tests {
    use super::engine;
    use crate::options;

    #[test]
    fn rejects_file_and_unknown_schemes() {
        assert!(engine::validate_url("file:///etc/passwd").is_err());
        assert!(engine::validate_url("javascript:alert(1)").is_err());
        assert!(engine::validate_url("").is_err());
    }

    #[test]
    fn accepts_http_and_https() {
        assert!(engine::validate_url("http://127.0.0.1:8080/").is_ok());
        assert!(engine::validate_url("https://example.com/path?q=1").is_ok());
    }

    #[test]
    fn options_default_without_args() {
        let opts = options::parse(std::ptr::null_mut(), &[]).expect("default options");
        assert!(!opts.headless);
        assert!(!opts.stealth);
        assert!(opts.profile.is_none());
    }

    #[test]
    fn options_positional_headless_and_stealth() {
        use datacode_sdk::AbiValue;
        let args = [AbiValue::Bool(true), AbiValue::Null, AbiValue::Null, AbiValue::Bool(true)];
        let opts = options::parse(std::ptr::null_mut(), &args).expect("positional options");
        assert!(opts.headless);
        assert!(opts.stealth);
    }

    #[test]
    fn options_positional_profile_and_user_agent() {
        use datacode_sdk::AbiValue;
        use std::ffi::CString;
        let ua = CString::new("DataWebTest/1.0").unwrap();
        let profile = CString::new("./profile-test").unwrap();
        let args = [
            AbiValue::Bool(true),
            AbiValue::Str(ua.as_ptr()),
            AbiValue::Null,
            AbiValue::Bool(false),
            AbiValue::Null,
            AbiValue::Str(profile.as_ptr()),
        ];
        let opts = options::parse(std::ptr::null_mut(), &args).expect("positional profile");
        assert!(opts.headless);
        assert!(!opts.stealth);
        assert_eq!(opts.user_agent.as_deref(), Some("DataWebTest/1.0"));
        assert_eq!(opts.profile.as_deref(), Some("./profile-test"));
    }

    #[test]
    fn options_reject_non_bool_headless() {
        use datacode_sdk::AbiValue;
        assert!(options::parse(std::ptr::null_mut(), &[AbiValue::Int(1)]).is_err());
    }

    #[test]
    fn module_descriptor_is_stable() {
        let a = super::datacode_module_entry();
        let b = super::datacode_module_entry();
        assert_eq!(a, b);
        assert!(!a.is_null());
    }
}
