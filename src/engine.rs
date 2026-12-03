//! Servo-backed browser engine for DataWeb.
//!
//! One `RemoteContentSession` (a `rust-browser --content-process` child) is
//! started lazily per thread. Pages are tabs in that process; page/element
//! handles are integer ids kept in this module's own registry, so the VM never
//! sees Rust pointers.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use browser_core::TabId;
use browser_ipc::{ContentToBrowser, CookieInfo, RemoteContentSession};
use serde_json::{json, Value as Json};
use url::Url;

use crate::error::WebError;
use crate::options::BrowserOptions;

pub const PAGE_TAG: u8 = 32;
pub const ELEMENT_TAG: u8 = 33;
pub const METHOD_TAG: u8 = 34;

const DEFAULT_TIMEOUT: Duration = Duration::from_secs(30);
const EVAL_TIMEOUT: Duration = Duration::from_secs(30);

struct PageState {
    tab: TabId,
    url: String,
    closed: bool,
}

#[derive(Clone)]
struct ElementState {
    page_id: u64,
    selector: String,
    index: usize,
}

#[derive(Clone)]
pub struct BoundMethod {
    pub receiver_tag: u8,
    pub receiver_id: u64,
    pub method: String,
}

pub(crate) struct Engine {
    session: Option<RemoteContentSession>,
    pages: HashMap<u64, PageState>,
    elements: HashMap<u64, ElementState>,
    methods: HashMap<u64, BoundMethod>,
    /// `(receiver_tag, receiver_id, method)` → bound id, so repeated
    /// `page.goto` accesses reuse one handle instead of growing the registry.
    method_cache: HashMap<(u8, u64, String), u64>,
    next_id: u64,
    temp_dir: Option<PathBuf>,
}

thread_local! {
    /// Raw pointer to a leaked `Engine`. Deliberately **not** a `Box`/`RefCell`
    /// of `Engine`: a typed thread-local registers a destructor, and DataCode
    /// unloads native libraries after a run (`dlclose`), which would leave that
    /// destructor pointing into unmapped code and crash the thread at exit.
    /// `cleanup()` empties the engine, so only a small struct is retained.
    static ENGINE: std::cell::Cell<*mut Engine> = const { std::cell::Cell::new(std::ptr::null_mut()) };
}

impl Engine {
    fn new() -> Self {
        Self {
            session: None,
            pages: HashMap::new(),
            elements: HashMap::new(),
            methods: HashMap::new(),
            method_cache: HashMap::new(),
            next_id: 1,
            temp_dir: None,
        }
    }

    fn alloc_id(&mut self) -> u64 {
        let id = self.next_id;
        self.next_id = self.next_id.wrapping_add(1).max(1);
        id
    }

    fn session(&mut self) -> Result<&mut RemoteContentSession, WebError> {
        self.session
            .as_mut()
            .ok_or_else(|| WebError::runtime("browser session is not running"))
    }

    fn page_tab(&self, page_id: u64) -> Result<TabId, WebError> {
        let page = self
            .pages
            .get(&page_id)
            .ok_or_else(|| WebError::runtime("browser page is closed"))?;
        if page.closed {
            return Err(WebError::runtime("browser page is closed"));
        }
        Ok(page.tab)
    }

    fn element_state(&self, element_id: u64) -> Result<ElementState, WebError> {
        self.elements
            .get(&element_id)
            .cloned()
            .ok_or_else(|| WebError::runtime("web element is no longer available"))
    }

    fn ensure_session(&mut self, opts: &BrowserOptions) -> Result<(), WebError> {
        if self.session.is_some() {
            return Ok(());
        }
        let exe = resolve_browser_exe()?;
        let (content_dir, socket_dir, temp_dir) = match &opts.profile {
            Some(profile) => {
                let dir = PathBuf::from(profile);
                let sockets = dir.join("sockets");
                std::fs::create_dir_all(&sockets)
                    .map_err(|e| WebError::io(format!("profile '{}': {}", dir.display(), e)))?;
                (dir, sockets, None)
            }
            None => {
                let base = std::env::temp_dir().join(format!(
                    "dataweb-{}-{}",
                    std::process::id(),
                    self.next_id
                ));
                let content = base.join("content");
                let sockets = base.join("sockets");
                std::fs::create_dir_all(&content)
                    .map_err(|e| WebError::io(format!("temp content dir: {}", e)))?;
                std::fs::create_dir_all(&sockets)
                    .map_err(|e| WebError::io(format!("temp socket dir: {}", e)))?;
                (content, sockets, Some(base))
            }
        };

        let session =
            RemoteContentSession::start_with_options(content_dir, socket_dir, exe, None, Vec::new())
                .map_err(browser_err)?;
        self.session = Some(session);
        self.temp_dir = temp_dir;
        if let Some((w, h)) = opts.viewport {
            let _ = self.session().and_then(|s| s.resize(w, h, 1.0).map_err(browser_err));
        }
        Ok(())
    }

    fn eval(&mut self, tab: TabId, body: &str) -> Result<Json, WebError> {
        let script = wrap_js(body);
        let session = self.session()?;
        let rid = session
            .evaluate_script(tab, script)
            .map_err(browser_err)?;
        match wait_reply(session, rid, EVAL_TIMEOUT)? {
            ContentToBrowser::ScriptResult { result, .. } => {
                result.map_err(|e| WebError::runtime(format!("script error: {}", e)))
            }
            ContentToBrowser::Error { message, .. } => Err(WebError::io(message)),
            other => Err(WebError::runtime(format!(
                "unexpected browser reply: {:?}",
                other
            ))),
        }
    }

    fn wait_ready(&mut self, tab: TabId, timeout: Duration) -> Result<(), WebError> {
        let deadline = Instant::now() + timeout;
        // Require `complete` twice in a row: right after `navigate()` the *old*
        // document can still report `complete` for one poll.
        let mut complete_streak = 0u8;
        loop {
            if let Ok(value) = self.eval(tab, "return document.readyState;") {
                if value.as_str() == Some("complete") {
                    complete_streak += 1;
                    if complete_streak >= 2 {
                        return Ok(());
                    }
                } else {
                    complete_streak = 0;
                }
            }
            if Instant::now() >= deadline {
                return Ok(());
            }
            std::thread::sleep(Duration::from_millis(50));
        }
    }

    /// Wait for `NavigationFinished` on `tab`, then for `document.readyState`.
    ///
    /// `navigate()` only queues the request, so evaluating immediately can run
    /// against the previous document (which may already report `complete`).
    fn wait_navigation(&mut self, tab: TabId, timeout: Duration) -> Result<bool, WebError> {
        let deadline = Instant::now() + timeout;
        loop {
            let events = {
                let session = self.session()?;
                session.poll().map_err(browser_err)?
            };
            let mut finished = false;
            for event in events {
                match event {
                    ContentToBrowser::NavigationFinished { tab_id, .. } if tab_id == tab => {
                        finished = true;
                    }
                    ContentToBrowser::TabCrashed {
                        tab_id, reason, ..
                    } if tab_id == tab => {
                        return Err(WebError::io(format!("browser tab crashed: {}", reason)));
                    }
                    _ => {}
                }
            }
            if finished {
                return Ok(true);
            }
            if Instant::now() >= deadline {
                return Ok(false);
            }
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    fn current_url(&mut self, tab: TabId) -> Result<Url, WebError> {
        let value = self.eval(tab, "return location.href;")?;
        let href = value
            .as_str()
            .ok_or_else(|| WebError::io("page did not report a URL"))?;
        Url::parse(href).map_err(|e| WebError::io(format!("invalid page URL '{}': {}", href, e)))
    }

    /// Navigate and verify the tab actually reached `url`.
    ///
    /// Servo can drop the very first `navigate()` on a fresh tab (the content
    /// process is still attaching), and its `NavigationFinished` event is
    /// indistinguishable from the initial `about:blank` one. Retry until
    /// `location.href` matches, preserving the old non-fatal timeout semantics.
    fn navigate_checked(&mut self, tab: TabId, url: &Url) -> Result<(), WebError> {
        let deadline = Instant::now() + DEFAULT_TIMEOUT;
        loop {
            self.session()?
                .navigate(tab, url.clone())
                .map_err(browser_err)?;
            let _ = self.wait_navigation(tab, Duration::from_secs(3))?;
            self.wait_ready(tab, Duration::from_secs(3))?;
            if self.current_url(tab).map(|u| u == *url).unwrap_or(false) {
                return Ok(());
            }
            if Instant::now() >= deadline {
                return Ok(());
            }
            std::thread::sleep(Duration::from_millis(50));
        }
    }

    pub fn open(&mut self, url: &str, opts: &BrowserOptions) -> Result<u64, WebError> {
        let parsed = validate_url(url)?;
        self.ensure_session(opts)?;
        let tab = TabId::new();
        let session = self.session()?;
        session.create_tab(tab, None).map_err(browser_err)?;
        // A fresh tab starts on `about:blank`; its `NavigationFinished` event is
        // easy to mistake for the requested one. Let the content process attach
        // and finish that first load before asking it to navigate, otherwise the
        // first `navigate()` can be dropped while the tab is still starting.
        self.wait_ready(tab, Duration::from_secs(5))?;
        self.navigate_checked(tab, &parsed)?;
        let id = self.alloc_id();
        self.pages.insert(
            id,
            PageState {
                tab,
                url: parsed.to_string(),
                closed: false,
            },
        );
        Ok(id)
    }

    pub fn goto(&mut self, page_id: u64, url: &str) -> Result<(), WebError> {
        let parsed = validate_url(url)?;
        let tab = self.page_tab(page_id)?;
        self.navigate_checked(tab, &parsed)?;
        if let Some(page) = self.pages.get_mut(&page_id) {
            page.url = parsed.to_string();
        }
        Ok(())
    }

    pub fn close_page(&mut self, page_id: u64) -> Result<(), WebError> {
        if let Some(page) = self.pages.remove(&page_id) {
            if !page.closed {
                if let Some(session) = self.session.as_mut() {
                    let _ = session.close_tab(page.tab);
                }
            }
        }
        let stale: HashSet<u64> = self
            .elements
            .iter()
            .filter(|(_, e)| e.page_id == page_id)
            .map(|(id, _)| *id)
            .collect();
        for id in &stale {
            self.elements.remove(id);
        }
        self.methods.retain(|_, m| {
            !(m.receiver_tag == PAGE_TAG && m.receiver_id == page_id)
                && !(m.receiver_tag == ELEMENT_TAG && stale.contains(&m.receiver_id))
        });
        self.method_cache.retain(|(tag, id, _), _| {
            !(*tag == PAGE_TAG && *id == page_id) && !(*tag == ELEMENT_TAG && stale.contains(id))
        });
        Ok(())
    }

    pub fn page_text(&mut self, page_id: u64, selector: Option<&str>) -> Result<String, WebError> {
        let tab = self.page_tab(page_id)?;
        let body = match selector {
            Some(sel) => format!(
                "const el = __q({sel}); if (!el) throw new Error('element not found'); return el.innerText;",
                sel = js_str(sel)
            ),
            None => "return document.body ? document.body.innerText : '';".to_string(),
        };
        let value = self.eval(tab, &body)?;
        Ok(value.as_str().unwrap_or_default().to_string())
    }

    pub fn page_html(&mut self, page_id: u64, selector: Option<&str>) -> Result<String, WebError> {
        let tab = self.page_tab(page_id)?;
        let body = match selector {
            Some(sel) => format!(
                "const el = __q({sel}); if (!el) throw new Error('element not found'); return el.outerHTML;",
                sel = js_str(sel)
            ),
            None => {
                "return document.documentElement ? document.documentElement.outerHTML : '';"
                    .to_string()
            }
        };
        let value = self.eval(tab, &body)?;
        Ok(value.as_str().unwrap_or_default().to_string())
    }

    pub fn page_click(&mut self, page_id: u64, selector: &str) -> Result<(), WebError> {
        let tab = self.page_tab(page_id)?;
        self.eval(
            tab,
            &format!(
                "const el = __q({sel}); if (!el) throw new Error('element not found'); el.click(); return null;",
                sel = js_str(selector)
            ),
        )?;
        Ok(())
    }

    pub fn page_type(&mut self, page_id: u64, selector: &str, text: &str) -> Result<(), WebError> {
        let tab = self.page_tab(page_id)?;
        self.eval(
            tab,
            &format!(
                "const el = __q({sel}); if (!el) throw new Error('element not found'); el.focus(); \
                 const t = {text}; if ('value' in el) {{ el.value = (el.value || '') + t; }} \
                 else {{ el.textContent = (el.textContent || '') + t; }} \
                 el.dispatchEvent(new Event('input', {{bubbles:true}})); return null;",
                sel = js_str(selector),
                text = js_str(text)
            ),
        )?;
        Ok(())
    }

    pub fn page_fill(&mut self, page_id: u64, selector: &str, text: &str) -> Result<(), WebError> {
        let tab = self.page_tab(page_id)?;
        self.eval(
            tab,
            &format!(
                "const el = __q({sel}); if (!el) throw new Error('element not found'); el.focus(); \
                 const t = {text}; if ('value' in el) {{ el.value = t; }} else {{ el.textContent = t; }} \
                 el.dispatchEvent(new Event('input', {{bubbles:true}})); \
                 el.dispatchEvent(new Event('change', {{bubbles:true}})); return null;",
                sel = js_str(selector),
                text = js_str(text)
            ),
        )?;
        Ok(())
    }

    pub fn page_clear(&mut self, page_id: u64, selector: &str) -> Result<(), WebError> {
        let tab = self.page_tab(page_id)?;
        self.eval(
            tab,
            &format!(
                "const el = __q({sel}); if (!el) throw new Error('element not found'); \
                 if ('value' in el) {{ el.value = ''; }} else {{ el.textContent = ''; }} \
                 el.dispatchEvent(new Event('input', {{bubbles:true}})); return null;",
                sel = js_str(selector)
            ),
        )?;
        Ok(())
    }

    pub fn page_select(&mut self, page_id: u64, selector: &str, value: &str) -> Result<(), WebError> {
        let tab = self.page_tab(page_id)?;
        self.eval(
            tab,
            &format!(
                "const el = __q({sel}); if (!el) throw new Error('element not found'); \
                 el.value = {value}; \
                 el.dispatchEvent(new Event('input', {{bubbles:true}})); \
                 el.dispatchEvent(new Event('change', {{bubbles:true}})); return null;",
                sel = js_str(selector),
                value = js_str(value)
            ),
        )?;
        Ok(())
    }

    pub fn page_wait(&mut self, secs: f64) -> Result<(), WebError> {
        if secs.is_finite() && secs > 0.0 {
            std::thread::sleep(Duration::from_secs_f64(secs.min(3600.0)));
        }
        Ok(())
    }

    pub fn page_wait_for(
        &mut self,
        page_id: u64,
        selector: &str,
        timeout: Option<f64>,
    ) -> Result<(), WebError> {
        let tab = self.page_tab(page_id)?;
        let timeout = timeout.unwrap_or(DEFAULT_TIMEOUT.as_secs_f64());
        let deadline = Instant::now() + Duration::from_secs_f64(timeout.max(0.0));
        loop {
            let found = self
                .eval(
                    tab,
                    &format!("return __q({}) !== null;", js_str(selector)),
                )
                .and_then(|v| Ok(v.as_bool().unwrap_or(false)))
                .unwrap_or(false);
            if found {
                return Ok(());
            }
            if Instant::now() >= deadline {
                return Err(WebError::io(format!(
                    "wait_for timed out waiting for '{}'",
                    selector
                )));
            }
            std::thread::sleep(Duration::from_millis(100));
        }
    }

    pub fn page_wait_for_navigation(
        &mut self,
        page_id: u64,
        timeout: Option<f64>,
    ) -> Result<(), WebError> {
        let tab = self.page_tab(page_id)?;
        let timeout = timeout.unwrap_or(DEFAULT_TIMEOUT.as_secs_f64()).max(0.0);
        // A click may already have queued the navigation before this call, so
        // first give the event loop a short window, then fall back to readyState
        // (events consumed by an earlier script reply must not cost the full timeout).
        let short = timeout.min(2.0);
        if !self.wait_navigation(tab, Duration::from_secs_f64(short))? {
            self.wait_ready(tab, Duration::from_secs_f64(timeout))?;
        }
        Ok(())
    }

    pub fn find(&mut self, page_id: u64, selector: &str) -> Result<u64, WebError> {
        let tab = self.page_tab(page_id)?;
        let count = json_count(
            &self.eval(
                tab,
                &format!("return __qa({}).length;", js_str(selector)),
            )?,
        );
        if count == 0 {
            return Err(WebError::value(format!(
                "element not found '{}'",
                selector
            )));
        }
        let id = self.alloc_id();
        self.elements.insert(
            id,
            ElementState {
                page_id,
                selector: selector.to_string(),
                index: 0,
            },
        );
        Ok(id)
    }

    pub fn find_all(&mut self, page_id: u64, selector: &str) -> Result<Vec<u64>, WebError> {
        let tab = self.page_tab(page_id)?;
        let count = json_count(
            &self.eval(
                tab,
                &format!("return __qa({}).length;", js_str(selector)),
            )?,
        );
        let mut ids = Vec::with_capacity(count as usize);
        for index in 0..count as usize {
            let id = self.alloc_id();
            self.elements.insert(
                id,
                ElementState {
                    page_id,
                    selector: selector.to_string(),
                    index,
                },
            );
            ids.push(id);
        }
        Ok(ids)
    }

    pub fn element_text(&mut self, element_id: u64) -> Result<String, WebError> {
        let el = self.element_state(element_id)?;
        let tab = self.page_tab(el.page_id)?;
        let value = self.eval(tab, &element_body(&el, "return el.innerText;"))?;
        Ok(value.as_str().unwrap_or_default().to_string())
    }

    pub fn element_html(&mut self, element_id: u64) -> Result<String, WebError> {
        let el = self.element_state(element_id)?;
        let tab = self.page_tab(el.page_id)?;
        let value = self.eval(tab, &element_body(&el, "return el.outerHTML;"))?;
        Ok(value.as_str().unwrap_or_default().to_string())
    }

    pub fn element_click(&mut self, element_id: u64) -> Result<(), WebError> {
        let el = self.element_state(element_id)?;
        let tab = self.page_tab(el.page_id)?;
        self.eval(tab, &element_body(&el, "el.click(); return null;"))?;
        Ok(())
    }

    pub fn element_type(&mut self, element_id: u64, text: &str) -> Result<(), WebError> {
        let el = self.element_state(element_id)?;
        let tab = self.page_tab(el.page_id)?;
        let body = element_body(
            &el,
            &format!(
                "el.focus(); const t = {text}; if ('value' in el) {{ el.value = (el.value || '') + t; }} \
                 else {{ el.textContent = (el.textContent || '') + t; }} \
                 el.dispatchEvent(new Event('input', {{bubbles:true}})); return null;",
                text = js_str(text)
            ),
        );
        self.eval(tab, &body)?;
        Ok(())
    }

    pub fn element_fill(&mut self, element_id: u64, text: &str) -> Result<(), WebError> {
        let el = self.element_state(element_id)?;
        let tab = self.page_tab(el.page_id)?;
        let body = element_body(
            &el,
            &format!(
                "el.focus(); const t = {text}; if ('value' in el) {{ el.value = t; }} else {{ el.textContent = t; }} \
                 el.dispatchEvent(new Event('input', {{bubbles:true}})); \
                 el.dispatchEvent(new Event('change', {{bubbles:true}})); return null;",
                text = js_str(text)
            ),
        );
        self.eval(tab, &body)?;
        Ok(())
    }

    pub fn element_clear(&mut self, element_id: u64) -> Result<(), WebError> {
        let el = self.element_state(element_id)?;
        let tab = self.page_tab(el.page_id)?;
        let body = element_body(
            &el,
            "el.focus(); if ('value' in el) { el.value = ''; } else { el.textContent = ''; } \
             el.dispatchEvent(new Event('input', {bubbles:true})); return null;",
        );
        self.eval(tab, &body)?;
        Ok(())
    }

    pub fn element_attr(&mut self, element_id: u64, name: &str) -> Result<String, WebError> {
        let el = self.element_state(element_id)?;
        let tab = self.page_tab(el.page_id)?;
        let body = element_body(
            &el,
            &format!(
                "return el.getAttribute({name}) || '';",
                name = js_str(name)
            ),
        );
        let value = self.eval(tab, &body)?;
        Ok(value.as_str().unwrap_or_default().to_string())
    }

    pub fn element_attributes(&mut self, element_id: u64) -> Result<Json, WebError> {
        let el = self.element_state(element_id)?;
        let tab = self.page_tab(el.page_id)?;
        let body = element_body(
            &el,
            "const out = {}; for (const a of el.attributes) out[a.name] = a.value; return out;",
        );
        self.eval(tab, &body)
    }

    pub fn cookies(&mut self, page_id: u64) -> Result<Json, WebError> {
        let tab = self.page_tab(page_id)?;
        let url = self.current_url(tab)?;
        let session = self.session()?;
        let rid = session.get_cookies(url).map_err(browser_err)?;
        match wait_reply(session, rid, DEFAULT_TIMEOUT)? {
            ContentToBrowser::Cookies { cookies } => Ok(Json::Array(
                cookies
                    .into_iter()
                    .map(|c| {
                        json!({
                            "name": c.name,
                            "value": c.value,
                            "domain": c.domain.unwrap_or_default(),
                            "path": c.path.unwrap_or_default(),
                        })
                    })
                    .collect(),
            )),
            ContentToBrowser::Error { message, .. } => Err(WebError::io(message)),
            other => Err(WebError::runtime(format!(
                "unexpected cookie reply: {:?}",
                other
            ))),
        }
    }

    pub fn set_cookie(&mut self, page_id: u64, name: &str, value: &str) -> Result<(), WebError> {
        let tab = self.page_tab(page_id)?;
        let url = self.current_url(tab)?;
        let cookie = CookieInfo {
            name: name.to_string(),
            value: value.to_string(),
            domain: None,
            path: Some("/".to_string()),
            secure: url.scheme() == "https",
            http_only: false,
            same_site: None,
            expires_unix: None,
        };
        self.session()?
            .set_cookies(url, vec![cookie])
            .map_err(browser_err)?;
        Ok(())
    }

    pub fn delete_cookie(&mut self, page_id: u64, name: &str) -> Result<(), WebError> {
        let tab = self.page_tab(page_id)?;
        let url = self.current_url(tab)?;
        let cookie = CookieInfo {
            name: name.to_string(),
            value: String::new(),
            domain: None,
            path: Some("/".to_string()),
            secure: url.scheme() == "https",
            http_only: false,
            same_site: None,
            expires_unix: Some(1),
        };
        self.session()?
            .set_cookies(url, vec![cookie])
            .map_err(browser_err)?;
        Ok(())
    }

    pub fn screenshot(
        &mut self,
        page_id: u64,
        resolved_path: &str,
        selector: Option<&str>,
    ) -> Result<(), WebError> {
        let tab = self.page_tab(page_id)?;
        if let Some(selector) = selector {
            let _ = self.eval(
                tab,
                &format!(
                    "const el = __q({sel}); if (el) el.scrollIntoView({{block:'center'}}); return null;",
                    sel = js_str(selector)
                ),
            );
        }
        let session = self.session()?;
        let rid = session.capture_screenshot(tab).map_err(browser_err)?;
        let encoded = match wait_reply(session, rid, DEFAULT_TIMEOUT)? {
            ContentToBrowser::Screenshot { result, .. } => {
                result.map_err(|e| WebError::io(format!("screenshot failed: {}", e)))?
            }
            ContentToBrowser::Error { message, .. } => return Err(WebError::io(message)),
            other => {
                return Err(WebError::runtime(format!(
                    "unexpected screenshot reply: {:?}",
                    other
                )))
            }
        };
        use base64::Engine;
        let bytes = base64::engine::general_purpose::STANDARD
            .decode(encoded)
            .map_err(|e| WebError::io(format!("screenshot decode failed: {}", e)))?;
        std::fs::write(resolved_path, bytes)
            .map_err(|e| WebError::io(format!("failed to write screenshot '{}': {}", resolved_path, e)))
    }

    pub fn bind(&mut self, receiver_tag: u8, receiver_id: u64, method: &str) -> u64 {
        let key = (receiver_tag, receiver_id, method.to_string());
        if let Some(existing) = self.method_cache.get(&key) {
            return *existing;
        }
        let id = self.alloc_id();
        self.methods.insert(
            id,
            BoundMethod {
                receiver_tag,
                receiver_id,
                method: method.to_string(),
            },
        );
        self.method_cache.insert(key, id);
        id
    }

    /// Look up a bound method without consuming it, so `f = page.goto; f(url)`
    /// keeps working across calls.
    pub fn method(&self, id: u64) -> Option<BoundMethod> {
        self.methods.get(&id).cloned()
    }

    pub fn cleanup(&mut self) {
        if let Some(mut session) = self.session.take() {
            let tabs: Vec<TabId> = self.pages.values().map(|p| p.tab).collect();
            for tab in tabs {
                let _ = session.close_tab(tab);
            }
            session.shutdown();
        }
        self.pages.clear();
        self.elements.clear();
        self.methods.clear();
        self.method_cache.clear();
        if let Some(dir) = self.temp_dir.take() {
            let _ = std::fs::remove_dir_all(dir);
        }
    }
}

fn element_body(el: &ElementState, tail: &str) -> String {
    format!(
        "const el = __qa({sel})[{index}]; if (!el) throw new Error('element not found'); {tail}",
        sel = js_str(&el.selector),
        index = el.index,
        tail = tail
    )
}

fn browser_err(err: browser_core::BrowserError) -> WebError {
    WebError::io(err.to_string())
}

fn wait_reply(
    session: &mut RemoteContentSession,
    rid: u64,
    timeout: Duration,
) -> Result<ContentToBrowser, WebError> {
    let deadline = Instant::now() + timeout;
    loop {
        session.poll().map_err(browser_err)?;
        if let Some(reply) = session.take_reply(rid) {
            return Ok(reply);
        }
        if Instant::now() >= deadline {
            session.forget_reply(rid);
            return Err(WebError::io("timed out waiting for the browser"));
        }
        std::thread::sleep(Duration::from_millis(5));
    }
}

/// Validate the URL scheme. `file:` and other schemes are denied, matching the
/// historical `web.browser` behaviour.
pub fn validate_url(url: &str) -> Result<Url, WebError> {
    let trimmed = url.trim();
    if trimmed.is_empty() {
        return Err(WebError::value("URL must not be empty"));
    }
    let lower = trimmed.to_ascii_lowercase();
    if lower.starts_with("file:") {
        return Err(WebError::value(
            "file: URLs are not allowed; use http:// or https://",
        ));
    }
    if !(lower.starts_with("http://") || lower.starts_with("https://")) {
        return Err(WebError::value(format!(
            "invalid URL scheme (expected http/https): {}",
            trimmed
        )));
    }
    Url::parse(trimmed).map_err(|e| WebError::value(format!("invalid URL '{}': {}", trimmed, e)))
}

/// Resolve the `rust-browser` executable.
///
/// Order: `DATAWEB_BROWSER_BIN`, next to the current executable, `PATH`,
/// `~/.datacode/dataweb/rust-browser`.
fn resolve_browser_exe() -> Result<PathBuf, WebError> {
    if let Some(path) = std::env::var_os("DATAWEB_BROWSER_BIN") {
        let path = PathBuf::from(path);
        if path.is_file() {
            return Ok(path);
        }
        return Err(WebError::io(format!(
            "DATAWEB_BROWSER_BIN does not exist: {}",
            path.display()
        )));
    }
    let names = if cfg!(windows) {
        vec!["rust-browser.exe"]
    } else {
        vec!["rust-browser"]
    };
    if let Ok(exe) = std::env::current_exe() {
        if let Some(dir) = exe.parent() {
            for name in &names {
                let candidate = dir.join(name);
                if candidate.is_file() {
                    return Ok(candidate);
                }
            }
        }
    }
    if let Some(path_var) = std::env::var_os("PATH") {
        for dir in std::env::split_paths(&path_var) {
            for name in &names {
                let candidate = dir.join(name);
                if candidate.is_file() {
                    return Ok(candidate);
                }
            }
        }
    }
    if let Some(home) = std::env::var_os("HOME") {
        for name in &names {
            let candidate = Path::new(&home)
                .join(".datacode")
                .join("dataweb")
                .join(name);
            if candidate.is_file() {
                return Ok(candidate);
            }
        }
    }
    Err(WebError::io(
        "rust-browser binary not found; set DATAWEB_BROWSER_BIN or install it next to datacode",
    ))
}

/// Escape a Rust string as a JavaScript string literal.
fn js_str(value: &str) -> String {
    serde_json::to_string(value).unwrap_or_else(|_| "\"\"".to_string())
}

/// Wrap a script body with the selector helpers. The whole thing is an IIFE so
/// repeated evaluations never redeclare globals.
/// JS numbers arrive from Servo as JSON floats (`1.0`), so `as_u64` alone is
/// not enough for counts (`Array.length`).
fn json_count(value: &Json) -> u64 {
    value
        .as_u64()
        .or_else(|| {
            value
                .as_f64()
                .filter(|f| f.is_finite() && *f >= 0.0)
                .map(|f| f as u64)
        })
        .unwrap_or(0)
}

fn wrap_js(body: &str) -> String {
    format!(
        r#"(() => {{
const __q = (sel) => {{
  if (sel.startsWith('xpath=') || sel.startsWith('//') || sel.startsWith('(//')) {{
    const expr = sel.startsWith('xpath=') ? sel.slice(6) : sel;
    const r = document.evaluate(expr, document, null, XPathResult.FIRST_ORDERED_NODE_TYPE, null);
    return r.singleNodeValue;
  }}
  return document.querySelector(sel);
}};
const __qa = (sel) => {{
  if (sel.startsWith('xpath=') || sel.startsWith('//') || sel.startsWith('(//')) {{
    const expr = sel.startsWith('xpath=') ? sel.slice(6) : sel;
    const r = document.evaluate(expr, document, null, XPathResult.ORDERED_NODE_SNAPSHOT_TYPE, null);
    const out = [];
    for (let i = 0; i < r.snapshotLength; i++) out.push(r.snapshotItem(i));
    return out;
  }}
  return Array.from(document.querySelectorAll(sel));
}};
{body}
}})()"#,
        body = body
    )
}

// --- thread-local entry points used by the ABI layer ---

pub fn with_engine<T>(f: impl FnOnce(&mut Engine) -> T) -> T {
    ENGINE.with(|cell| {
        let mut ptr = cell.get();
        if ptr.is_null() {
            ptr = Box::into_raw(Box::new(Engine::new()));
            cell.set(ptr);
        }
        // SAFETY: the pointer comes from `Box::into_raw` just above (or from a
        // previous call on this thread) and is never freed, so it stays valid
        // for the lifetime of the thread.
        f(unsafe { &mut *ptr })
    })
}

pub fn engine_open(url: &str, opts: &BrowserOptions) -> Result<u64, WebError> {
    with_engine(|engine| engine.open(url, opts))
}

pub fn engine_goto(page_id: u64, url: &str) -> Result<(), WebError> {
    with_engine(|engine| engine.goto(page_id, url))
}

pub fn engine_close_page(page_id: u64) -> Result<(), WebError> {
    with_engine(|engine| engine.close_page(page_id))
}

pub fn engine_page_text(page_id: u64, selector: Option<&str>) -> Result<String, WebError> {
    with_engine(|engine| engine.page_text(page_id, selector))
}

pub fn engine_page_html(page_id: u64, selector: Option<&str>) -> Result<String, WebError> {
    with_engine(|engine| engine.page_html(page_id, selector))
}

pub fn engine_page_click(page_id: u64, selector: &str) -> Result<(), WebError> {
    with_engine(|engine| engine.page_click(page_id, selector))
}

pub fn engine_page_type(page_id: u64, selector: &str, text: &str) -> Result<(), WebError> {
    with_engine(|engine| engine.page_type(page_id, selector, text))
}

pub fn engine_page_fill(page_id: u64, selector: &str, text: &str) -> Result<(), WebError> {
    with_engine(|engine| engine.page_fill(page_id, selector, text))
}

pub fn engine_page_clear(page_id: u64, selector: &str) -> Result<(), WebError> {
    with_engine(|engine| engine.page_clear(page_id, selector))
}

pub fn engine_page_select(page_id: u64, selector: &str, value: &str) -> Result<(), WebError> {
    with_engine(|engine| engine.page_select(page_id, selector, value))
}

pub fn engine_page_wait(secs: f64) -> Result<(), WebError> {
    with_engine(|engine| engine.page_wait(secs))
}

pub fn engine_page_wait_for(
    page_id: u64,
    selector: &str,
    timeout: Option<f64>,
) -> Result<(), WebError> {
    with_engine(|engine| engine.page_wait_for(page_id, selector, timeout))
}

pub fn engine_page_wait_for_navigation(
    page_id: u64,
    timeout: Option<f64>,
) -> Result<(), WebError> {
    with_engine(|engine| engine.page_wait_for_navigation(page_id, timeout))
}

pub fn engine_find(page_id: u64, selector: &str) -> Result<u64, WebError> {
    with_engine(|engine| engine.find(page_id, selector))
}

pub fn engine_find_all(page_id: u64, selector: &str) -> Result<Vec<u64>, WebError> {
    with_engine(|engine| engine.find_all(page_id, selector))
}

pub fn engine_element_text(element_id: u64) -> Result<String, WebError> {
    with_engine(|engine| engine.element_text(element_id))
}

pub fn engine_element_html(element_id: u64) -> Result<String, WebError> {
    with_engine(|engine| engine.element_html(element_id))
}

pub fn engine_element_click(element_id: u64) -> Result<(), WebError> {
    with_engine(|engine| engine.element_click(element_id))
}

pub fn engine_element_type(element_id: u64, text: &str) -> Result<(), WebError> {
    with_engine(|engine| engine.element_type(element_id, text))
}

pub fn engine_element_fill(element_id: u64, text: &str) -> Result<(), WebError> {
    with_engine(|engine| engine.element_fill(element_id, text))
}

pub fn engine_element_clear(element_id: u64) -> Result<(), WebError> {
    with_engine(|engine| engine.element_clear(element_id))
}

pub fn engine_element_attr(element_id: u64, name: &str) -> Result<String, WebError> {
    with_engine(|engine| engine.element_attr(element_id, name))
}

pub fn engine_element_attributes(element_id: u64) -> Result<Json, WebError> {
    with_engine(|engine| engine.element_attributes(element_id))
}

pub fn engine_cookies(page_id: u64) -> Result<Json, WebError> {
    with_engine(|engine| engine.cookies(page_id))
}

pub fn engine_set_cookie(page_id: u64, name: &str, value: &str) -> Result<(), WebError> {
    with_engine(|engine| engine.set_cookie(page_id, name, value))
}

pub fn engine_delete_cookie(page_id: u64, name: &str) -> Result<(), WebError> {
    with_engine(|engine| engine.delete_cookie(page_id, name))
}

pub fn engine_screenshot(
    page_id: u64,
    resolved_path: &str,
    selector: Option<&str>,
) -> Result<(), WebError> {
    with_engine(|engine| engine.screenshot(page_id, resolved_path, selector))
}

pub fn engine_bind(receiver_tag: u8, receiver_id: u64, method: &str) -> u64 {
    with_engine(|engine| engine.bind(receiver_tag, receiver_id, method))
}

pub fn engine_method(id: u64) -> Option<BoundMethod> {
    with_engine(|engine| engine.method(id))
}

/// Idempotent teardown of every open page and the content process.
pub fn cleanup() {
    with_engine(|engine| engine.cleanup());
}
