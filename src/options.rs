//! `browser.open` option parsing (same shapes as the historical DataCode API).
//!
//! Accepted forms:
//! - `browser.open(url, { stealth: true, profile: "..." })`
//! - `browser.open(url, options={ stealth: true, profile: "..." })`
//! - `browser.open(url, stealth=true)` (named kwargs arrive as an object)
//! - positional: headless, user_agent, headers, stealth, options, profile

use datacode_abi::{AbiValue, VmContext};
use serde_json::Value as Json;

use crate::error::WebError;

#[derive(Debug, Clone, Default)]
pub struct BrowserOptions {
    pub headless: bool,
    pub stealth: bool,
    pub user_agent: Option<String>,
    pub profile: Option<String>,
    pub locale: Option<String>,
    pub timezone: Option<String>,
    pub viewport: Option<(u32, u32)>,
}

impl BrowserOptions {
    fn merge(&mut self, other: BrowserOptions) {
        self.stealth |= other.stealth;
        if other.headless {
            self.headless = true;
        }
        if other.user_agent.is_some() {
            self.user_agent = other.user_agent;
        }
        if other.profile.is_some() {
            self.profile = other.profile;
        }
        if other.locale.is_some() {
            self.locale = other.locale;
        }
        if other.timezone.is_some() {
            self.timezone = other.timezone;
        }
        if other.viewport.is_some() {
            self.viewport = other.viewport;
        }
    }
}

fn str_arg(args: &[AbiValue], idx: usize) -> Option<String> {
    match args.get(idx) {
        Some(AbiValue::Str(p)) if !p.is_null() => {
            Some(unsafe { std::ffi::CStr::from_ptr(*p) }.to_string_lossy().into_owned())
        }
        _ => None,
    }
}

fn json_arg(ctx: *mut VmContext, args: &[AbiValue], idx: usize) -> Option<Json> {
    let arg = args.get(idx)?;
    if !matches!(arg, AbiValue::Object(_)) {
        return None;
    }
    if ctx.is_null() {
        return None;
    }
    let ctx_ref = unsafe { &*ctx };
    let ptr = (ctx_ref.to_json)(arg as *const AbiValue);
    if ptr.is_null() {
        return None;
    }
    let text = unsafe { std::ffi::CStr::from_ptr(ptr) }.to_string_lossy().into_owned();
    serde_json::from_str(&text).ok()
}

fn from_json(value: &Json) -> BrowserOptions {
    let mut opts = BrowserOptions::default();
    let Some(obj) = value.as_object() else {
        return opts;
    };
    if let Some(inner) = obj.get("options") {
        if !inner.is_null() {
            opts.merge(from_json(inner));
        }
    }
    if let Some(v) = obj.get("headless").and_then(Json::as_bool) {
        opts.headless = v;
    }
    if let Some(v) = obj.get("stealth").and_then(Json::as_bool) {
        opts.stealth = v;
    }
    if let Some(v) = obj.get("user_agent") {
        if !v.is_null() {
            opts.user_agent = Some(json_to_string(v));
        }
    }
    if let Some(v) = obj.get("profile") {
        if !v.is_null() {
            opts.profile = Some(json_to_string(v));
        }
    }
    if let Some(v) = obj.get("locale") {
        if !v.is_null() {
            opts.locale = Some(json_to_string(v));
        }
    }
    if let Some(v) = obj.get("timezone") {
        if !v.is_null() {
            opts.timezone = Some(json_to_string(v));
        }
    }
    if let Some(v) = obj.get("viewport") {
        opts.viewport = parse_viewport(v);
    }
    opts
}

fn json_to_string(v: &Json) -> String {
    match v {
        Json::String(s) => s.clone(),
        Json::Number(n) => n.to_string(),
        Json::Bool(b) => b.to_string(),
        other => other.to_string(),
    }
}

fn parse_viewport(v: &Json) -> Option<(u32, u32)> {
    if let Some(arr) = v.as_array() {
        let w = arr.first()?.as_f64()? as u32;
        let h = arr.get(1)?.as_f64()? as u32;
        return Some((w, h));
    }
    let obj = v.as_object()?;
    let w = obj.get("width")?.as_f64()? as u32;
    let h = obj.get("height")?.as_f64()? as u32;
    Some((w, h))
}

fn looks_like_options(v: &Json) -> bool {
    let Some(obj) = v.as_object() else {
        return false;
    };
    [
        "stealth",
        "profile",
        "options",
        "headless",
        "user_agent",
        "headers",
        "locale",
        "timezone",
        "viewport",
    ]
    .iter()
    .any(|k| obj.contains_key(*k))
}

/// Parse options from the arguments that follow `url`.
pub fn parse(ctx: *mut VmContext, args: &[AbiValue]) -> Result<BrowserOptions, WebError> {
    if args.is_empty() {
        return Ok(BrowserOptions::default());
    }

    // Single options bag.
    if args.len() == 1 {
        if let Some(json) = json_arg(ctx, args, 0) {
            return Ok(from_json(&json));
        }
    }

    // Any options-like object wins (named kwargs land here).
    for idx in 0..args.len() {
        if let Some(json) = json_arg(ctx, args, idx) {
            if looks_like_options(&json) {
                let mut opts = from_json(&json);
                if let Some(AbiValue::Bool(b)) = args.first() {
                    if !json
                        .as_object()
                        .map(|o| o.contains_key("headless"))
                        .unwrap_or(false)
                    {
                        opts.headless = *b;
                    }
                }
                return Ok(opts);
            }
        }
    }

    let mut opts = BrowserOptions::default();
    if let Some(AbiValue::Bool(b)) = args.first() {
        opts.headless = *b;
    } else if let Some(AbiValue::Object(_)) = args.first() {
        if let Some(json) = json_arg(ctx, args, 0) {
            return Ok(from_json(&json));
        }
    } else if args.first().is_some() && !matches!(args.first(), Some(AbiValue::Null)) {
        return Err(WebError::type_err(
            "headless must be a bool or options object",
        ));
    }

    if let Some(ua) = str_arg(args, 1) {
        opts.user_agent = Some(ua);
    }
    if let Some(AbiValue::Bool(b)) = args.get(3) {
        opts.stealth = *b;
    } else if args.get(3).is_some() && !matches!(args.get(3), Some(AbiValue::Null)) {
        return Err(WebError::type_err("stealth must be a bool"));
    }
    if let Some(json) = json_arg(ctx, args, 4) {
        opts.merge(from_json(&json));
    }
    if let Some(profile) = str_arg(args, 5) {
        opts.profile = Some(profile);
    }
    Ok(opts)
}
