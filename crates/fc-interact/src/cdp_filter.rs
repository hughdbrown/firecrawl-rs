//! The CDP filter: what one session's clients may say to the browser, and what they may hear.
//!
//! A session's page lives in one browser context of a browser that other principals' scrapes and
//! sessions share, and raw DevTools access reaches all of it. Every client connection (external
//! `cdpUrl` clients and sandboxed code alike) therefore goes through this filter, which makes the
//! browser look as if the session's context were the only one:
//!
//! - **Default deny.** Browser-level methods are an explicit list; page-level methods are a list
//!   of domains with explicit refusals.
//! - **Targets and sessions are owned.** Only targets of the session's context are ever visible,
//!   attachable or closable, and only protocol sessions attached through this filter are usable.
//! - **Contexts are forced.** `browserContextId` in a request is always replaced by the session's.
//! - **No local resources.** Navigations are limited to web schemes, downloads are off, and file
//!   inputs can't name paths.
//!
//! It is a pure state machine over protocol messages, so the rules are tested without a browser.
//! The egress gateway remains the network boundary whatever a client sends (ADR 0004).

use std::collections::{BTreeMap, BTreeSet, HashMap};

use fc_browser::CdpAccess;
use serde_json::{Map, Value, json};

/// Domains usable on a page's session. Everything else (`Tracing`, `SystemInfo`, `Memory`, ...)
/// reaches beyond the page.
const PAGE_DOMAINS: &[&str] = &[
    "Accessibility",
    "Animation",
    "Audits",
    "CSS",
    "CacheStorage",
    "Console",
    "DOM",
    "DOMDebugger",
    "DOMSnapshot",
    "DOMStorage",
    "Debugger",
    "Emulation",
    "EventBreakpoints",
    "Fetch",
    "HeapProfiler",
    "IO",
    "IndexedDB",
    "Input",
    "Inspector",
    "LayerTree",
    "Log",
    "Media",
    "Network",
    "Overlay",
    "Page",
    "Performance",
    "PerformanceTimeline",
    "Profiler",
    "Runtime",
    "Schema",
    "ServiceWorker",
    "Storage",
    "WebAudio",
    "WebAuthn",
];

/// Schemes a client may navigate to. `file:`, `chrome:` and `devtools:` would expose the
/// container and the browser itself.
const SCHEMES: &[&str] = &["http", "https", "about", "data", "blob"];

const NOT_ALLOWED: i64 = -32000;
const NO_SESSION: i64 = -32001;

/// Where a message goes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Out {
    Browser(String),
    Client(String),
    /// End this client's connection.
    Close,
}

#[derive(Debug)]
enum Pending {
    /// The initial target discovery.
    Discover,
    /// A filter-initiated attach to this target.
    Attach(String),
    /// A client call, with its own ID and session.
    Client { id: Value, session: Option<String> },
    /// A client's `Target.createTarget`.
    Create { id: Value, session: Option<String> },
}

/// A reply waiting until every listed target is attached.
#[derive(Debug)]
struct Held {
    targets: BTreeSet<String>,
    reply: String,
}

/// Filter state for one client connection.
#[derive(Debug)]
pub struct CdpFilter {
    context: Option<String>,
    max_pages: usize,
    ready: bool,
    waiting: Vec<String>,
    targets: BTreeMap<String, Value>,
    sessions: BTreeMap<String, String>,
    attaching: BTreeSet<String>,
    discover: bool,
    auto_attach: bool,
    held: Vec<Held>,
    pending: HashMap<u64, Pending>,
    next: u64,
}

fn text<'a>(params: &'a Value, name: &str) -> Option<&'a str> {
    params.get(name).and_then(Value::as_str)
}

fn message(id: &Value, session: Option<&str>, body: (&str, Value)) -> String {
    let mut out = Map::new();
    out.insert("id".into(), id.clone());
    out.insert(body.0.into(), body.1);
    if let Some(session) = session {
        out.insert("sessionId".into(), session.into());
    }
    Value::Object(out).to_string()
}

fn result(id: &Value, session: Option<&str>, value: Value) -> String {
    message(id, session, ("result", value))
}

fn error(id: &Value, session: Option<&str>, code: i64, text: &str) -> String {
    message(
        id,
        session,
        ("error", json!({ "code": code, "message": text })),
    )
}

fn event(method: &str, params: &Value) -> String {
    json!({ "method": method, "params": params }).to_string()
}

fn is_page(info: &Value) -> bool {
    text(info, "type") == Some("page")
}

/// Whether a target is web content. A context also lists parts of the browser itself
/// (`browser_ui`, at `chrome:` addresses), which are more powerful than any page.
fn is_web(info: &Value) -> bool {
    matches!(
        text(info, "type"),
        Some("page" | "iframe" | "worker" | "shared_worker" | "service_worker")
    )
}

fn allowed_url(url: &str) -> bool {
    url.is_empty()
        || url
            .trim_start()
            .split_once(':')
            .is_some_and(|(scheme, _)| SCHEMES.iter().any(|s| scheme.eq_ignore_ascii_case(s)))
}

impl CdpFilter {
    /// A filter for one client of the session owning `access`.
    #[must_use]
    pub fn new(access: &CdpAccess, max_pages: usize) -> Self {
        Self {
            context: access.context.clone(),
            max_pages,
            ready: false,
            waiting: Vec::new(),
            targets: BTreeMap::new(),
            sessions: BTreeMap::new(),
            attaching: BTreeSet::new(),
            discover: false,
            auto_attach: false,
            held: Vec::new(),
            pending: HashMap::new(),
            next: 1,
        }
    }

    /// What to send first.
    pub fn start(&mut self) -> Vec<Out> {
        vec![self.call(
            Pending::Discover,
            None,
            "Target.setDiscoverTargets",
            json!({ "discover": true }),
        )]
    }

    fn call(
        &mut self,
        pending: Pending,
        session: Option<&str>,
        method: &str,
        params: Value,
    ) -> Out {
        let id = self.next;
        self.next += 1;
        self.pending.insert(id, pending);
        let mut out = json!({ "id": id, "method": method, "params": params });
        if let Some(session) = session {
            out["sessionId"] = session.into();
        }
        Out::Browser(out.to_string())
    }

    fn owns(&self, info: &Value) -> bool {
        match &self.context {
            Some(context) => text(info, "browserContextId") == Some(context),
            // The whole browser belongs to the session.
            None => true,
        }
    }

    fn pages(&self) -> Vec<String> {
        self.targets
            .iter()
            .filter(|(_, info)| is_page(info))
            .map(|(id, _)| id.clone())
            .collect()
    }

    fn attached(&self, target: &str) -> bool {
        self.sessions.values().any(|t| t == target)
    }

    /// Attach to `target` unless that is done or under way.
    fn attach(&mut self, target: &str) -> Option<Out> {
        if self.attached(target) || !self.attaching.insert(target.to_string()) {
            return None;
        }
        Some(self.call(
            Pending::Attach(target.to_string()),
            None,
            "Target.attachToTarget",
            json!({ "targetId": target, "flatten": true }),
        ))
    }

    fn settle(&mut self, target: &str) -> Vec<Out> {
        self.attaching.remove(target);
        let mut out = Vec::new();
        for mut held in std::mem::take(&mut self.held) {
            held.targets.remove(target);
            if held.targets.is_empty() {
                out.push(Out::Client(held.reply));
            } else {
                self.held.push(held);
            }
        }
        out
    }

    /// A message from the client.
    pub fn from_client(&mut self, raw: &str) -> Vec<Out> {
        if !self.ready {
            // A client that floods before the browser answered is not a real client.
            if self.waiting.len() >= 256 {
                return vec![Out::Close];
            }
            self.waiting.push(raw.to_string());
            return Vec::new();
        }
        let Ok(value) = serde_json::from_str::<Value>(raw) else {
            return vec![Out::Close];
        };
        let Some(id) = value.get("id").filter(|id| id.is_number()).cloned() else {
            return Vec::new();
        };
        let method = text(&value, "method").unwrap_or_default().to_string();
        let params = match value.get("params") {
            Some(Value::Object(map)) => Value::Object(map.clone()),
            _ => json!({}),
        };
        let session = text(&value, "sessionId").map(str::to_string);
        if let Some(session) = &session
            && !self.sessions.contains_key(session)
        {
            return vec![Out::Client(error(
                &id,
                Some(session),
                NO_SESSION,
                "Session with given id not found.",
            ))];
        }
        let outcome = match method.split_once('.').map_or("", |(domain, _)| domain) {
            "Target" => self.target(&id, session.as_deref(), &method, params),
            "Browser" => self.browser(&id, session.as_deref(), &method, params),
            _ if session.is_none() => self.browser_storage(&id, &method, params),
            domain if PAGE_DOMAINS.contains(&domain) => {
                self.page(&id, session.as_deref(), &method, params)
            }
            // Clients enable this one defensively; certificate checks themselves stay on.
            "Security" if matches!(method.as_str(), "Security.enable" | "Security.disable") => Ok(
                vec![Out::Client(result(&id, session.as_deref(), json!({})))],
            ),
            _ => Err("not available in an interact session"),
        };
        outcome.unwrap_or_else(|reason| {
            tracing::debug!(%method, reason, "refused a CDP call");
            vec![Out::Client(error(
                &id,
                session.as_deref(),
                NOT_ALLOWED,
                &format!("{method}: {reason}"),
            ))]
        })
    }

    fn forward(
        &mut self,
        id: &Value,
        session: Option<&str>,
        method: &str,
        params: Value,
    ) -> Vec<Out> {
        let pending = Pending::Client {
            id: id.clone(),
            session: session.map(str::to_string),
        };
        vec![self.call(pending, session, method, params)]
    }

    /// Force the session's own context on `params`.
    fn own_context(&self, mut params: Value) -> Value {
        if let Some(map) = params.as_object_mut() {
            map.remove("browserContextId");
            if let Some(context) = &self.context {
                map.insert("browserContextId".into(), context.clone().into());
            }
        }
        params
    }

    fn target(
        &mut self,
        id: &Value,
        session: Option<&str>,
        method: &str,
        params: Value,
    ) -> Result<Vec<Out>, &'static str> {
        let reply = |value: Value| Ok(vec![Out::Client(result(id, session, value))]);
        let owned = |this: &Self| -> Result<String, &'static str> {
            text(&params, "targetId")
                .filter(|t| this.targets.contains_key(*t))
                .map(str::to_string)
                .ok_or("No target with given id found")
        };
        match method {
            "Target.setDiscoverTargets" => {
                self.discover = params.get("discover").and_then(Value::as_bool) == Some(true);
                let mut out = Vec::new();
                if self.discover {
                    out.extend(self.targets.values().map(|info| {
                        Out::Client(event(
                            "Target.targetCreated",
                            &json!({ "targetInfo": info }),
                        ))
                    }));
                }
                out.push(Out::Client(result(id, session, json!({}))));
                Ok(out)
            }
            // On a page's own session this covers its frames and workers only.
            "Target.setAutoAttach" if session.is_some() => {
                Ok(self.forward(id, session, method, params))
            }
            // At browser level the real command would attach to (and pause) every principal's
            // pages, so it is emulated over the session's own.
            "Target.setAutoAttach" => {
                self.auto_attach = params.get("autoAttach").and_then(Value::as_bool) == Some(true);
                if params.get("flatten").and_then(Value::as_bool) != Some(true) {
                    return Err("only flattened sessions are supported");
                }
                let answer = result(id, session, json!({}));
                let pages = if self.auto_attach {
                    self.pages()
                } else {
                    Vec::new()
                };
                let mut out: Vec<Out> = pages.iter().filter_map(|t| self.attach(t)).collect();
                let targets: BTreeSet<String> = pages
                    .into_iter()
                    .filter(|t| self.attaching.contains(t))
                    .collect();
                if targets.is_empty() {
                    out.push(Out::Client(answer));
                } else {
                    self.held.push(Held {
                        targets,
                        reply: answer,
                    });
                }
                Ok(out)
            }
            "Target.getTargets" => {
                let infos: Vec<&Value> = self.targets.values().collect();
                reply(json!({ "targetInfos": infos }))
            }
            "Target.getTargetInfo" => match text(&params, "targetId") {
                Some(_) => {
                    let target = owned(self)?;
                    reply(json!({ "targetInfo": self.targets.get(&target) }))
                }
                None if session.is_some() => Ok(self.forward(id, session, method, json!({}))),
                None => reply(json!({ "targetInfo": {
                    "targetId": "browser", "type": "browser", "title": "", "url": "",
                    "attached": true, "canAccessOpener": false,
                }})),
            },
            // Never a protocol session on someone else's target.
            "Target.attachToTarget" => {
                let target = owned(self)?;
                Ok(self.forward(
                    id,
                    session,
                    method,
                    json!({ "targetId": target, "flatten": true }),
                ))
            }
            "Target.detachFromTarget" => {
                let held = text(&params, "sessionId")
                    .filter(|s| self.sessions.contains_key(*s))
                    .ok_or("Session with given id not found.")?
                    .to_string();
                Ok(self.forward(id, session, method, json!({ "sessionId": held })))
            }
            "Target.createTarget" => {
                let url = text(&params, "url").unwrap_or("about:blank");
                if !allowed_url(url) {
                    return Err("only web URLs can be opened");
                }
                if self.pages().len() >= self.max_pages {
                    return Err("this session has too many open pages");
                }
                let params = self.own_context(json!({ "url": url }));
                let pending = Pending::Create {
                    id: id.clone(),
                    session: session.map(str::to_string),
                };
                Ok(vec![self.call(pending, None, method, params)])
            }
            "Target.closeTarget" | "Target.activateTarget" => {
                let target = owned(self)?;
                Ok(self.forward(id, session, method, json!({ "targetId": target })))
            }
            // The session's context is presented as the default one.
            "Target.getBrowserContexts" => reply(json!({ "browserContextIds": [] })),
            "Target.createBrowserContext" => {
                Err("an interact session has exactly one browser context")
            }
            _ => Err("not available in an interact session"),
        }
    }

    fn browser(
        &mut self,
        id: &Value,
        session: Option<&str>,
        method: &str,
        params: Value,
    ) -> Result<Vec<Out>, &'static str> {
        match method {
            "Browser.getVersion" => Ok(self.forward(id, None, method, json!({})))
                .map(|out| self.rename_session(out, session)),
            // Downloads are off; clients send this while connecting.
            "Browser.setDownloadBehavior" => Ok(vec![Out::Client(result(id, session, json!({})))]),
            // Ends this connection, not the session.
            "Browser.close" => Ok(vec![
                Out::Client(result(id, session, json!({}))),
                Out::Close,
            ]),
            "Browser.getWindowForTarget" => {
                let target = match text(&params, "targetId") {
                    Some(target) if self.targets.contains_key(target) => {
                        json!({ "targetId": target })
                    }
                    Some(_) => return Err("No target with given id found"),
                    None if session.is_some() => json!({}),
                    None => return Err("No target with given id found"),
                };
                Ok(self.forward(id, session, method, target))
            }
            "Browser.grantPermissions" | "Browser.resetPermissions" | "Browser.setPermission" => {
                let params = self.own_context(params);
                Ok(self.forward(id, session, method, params))
            }
            _ => Err("not available in an interact session"),
        }
    }

    /// A browser-level answer to a call made on a page session keeps the session in its reply.
    fn rename_session(&mut self, out: Vec<Out>, session: Option<&str>) -> Vec<Out> {
        if let Some(Pending::Client { session: slot, .. }) = self.pending.get_mut(&(self.next - 1))
        {
            *slot = session.map(str::to_string);
        }
        out
    }

    fn browser_storage(
        &mut self,
        id: &Value,
        method: &str,
        params: Value,
    ) -> Result<Vec<Out>, &'static str> {
        match method {
            "Storage.getCookies" | "Storage.setCookies" | "Storage.clearCookies" => {
                let params = self.own_context(params);
                Ok(self.forward(id, None, method, params))
            }
            "Schema.getDomains" => Ok(self.forward(id, None, method, json!({}))),
            _ => Err("not available in an interact session"),
        }
    }

    fn page(
        &mut self,
        id: &Value,
        session: Option<&str>,
        method: &str,
        mut params: Value,
    ) -> Result<Vec<Out>, &'static str> {
        match method {
            "Page.setDownloadBehavior" => {
                return Ok(vec![Out::Client(result(id, session, json!({})))]);
            }
            "DOM.setFileInputFiles" => {
                return Err("file inputs can't be set from paths in the browser's container");
            }
            "Input.dispatchDragEvent"
                if params
                    .pointer("/data/files")
                    .and_then(Value::as_array)
                    .is_some_and(|files| !files.is_empty()) =>
            {
                return Err("files can't be dropped from paths in the browser's container");
            }
            "Page.navigate" | "Fetch.continueRequest" | "Network.loadNetworkResource"
                if text(&params, "url").is_some_and(|url| !allowed_url(url)) =>
            {
                return Err("only web URLs can be opened");
            }
            _ => {}
        }
        if params.get("browserContextId").is_some() {
            params = self.own_context(params);
        }
        Ok(self.forward(id, session, method, params))
    }

    /// A message from the browser.
    pub fn from_browser(&mut self, raw: &str) -> Vec<Out> {
        let Ok(mut value) = serde_json::from_str::<Value>(raw) else {
            return Vec::new();
        };
        if let Some(id) = value.get("id").and_then(Value::as_u64) {
            return self.response(id, &mut value);
        }
        let method = text(&value, "method").unwrap_or_default().to_string();
        let outer = text(&value, "sessionId").map(str::to_string);
        if let Some(outer) = &outer
            && !self.sessions.contains_key(outer)
        {
            return Vec::new();
        }
        let params = value.get("params").cloned().unwrap_or_default();
        match method.as_str() {
            "Target.targetCreated" | "Target.targetInfoChanged" => {
                let info = params.get("targetInfo").cloned().unwrap_or_default();
                let Some(target) = text(&info, "targetId").map(str::to_string) else {
                    return Vec::new();
                };
                if !self.owns(&info) || !is_web(&info) {
                    return Vec::new();
                }
                let known = self.targets.insert(target.clone(), info.clone()).is_some();
                let mut out = Vec::new();
                if self.discover {
                    let method = if known {
                        "Target.targetInfoChanged"
                    } else {
                        "Target.targetCreated"
                    };
                    out.push(Out::Client(event(method, &params)));
                }
                if !known && self.auto_attach && is_page(&info) {
                    out.extend(self.attach(&target));
                }
                out
            }
            "Target.targetDestroyed" | "Target.targetCrashed" => {
                let Some(target) = text(&params, "targetId") else {
                    return Vec::new();
                };
                let known = if method == "Target.targetDestroyed" {
                    self.targets.remove(target).is_some()
                } else {
                    self.targets.contains_key(target)
                };
                if known && self.discover {
                    vec![Out::Client(event(&method, &params))]
                } else {
                    Vec::new()
                }
            }
            "Target.attachedToTarget" => {
                let info = params.get("targetInfo").cloned().unwrap_or_default();
                let (Some(session), Some(target)) =
                    (text(&params, "sessionId"), text(&info, "targetId"))
                else {
                    return Vec::new();
                };
                // A child of an owned session (a frame or worker), or an owned target.
                let foreign = text(&info, "browserContextId").is_some() || outer.is_none();
                if (foreign && !self.owns(&info)) || (outer.is_none() && !is_web(&info)) {
                    return Vec::new();
                }
                self.sessions
                    .insert(session.to_string(), target.to_string());
                vec![Out::Client(raw.to_string())]
            }
            "Target.detachedFromTarget" => {
                match text(&params, "sessionId").and_then(|s| self.sessions.remove(s)) {
                    Some(_) => vec![Out::Client(raw.to_string())],
                    None => Vec::new(),
                }
            }
            _ if outer.is_some() && !method.starts_with("Target.") => {
                vec![Out::Client(raw.to_string())]
            }
            // Browser-level events describe other contexts too.
            _ => Vec::new(),
        }
    }

    fn response(&mut self, id: u64, value: &mut Value) -> Vec<Out> {
        match self.pending.remove(&id) {
            None => Vec::new(),
            Some(Pending::Discover) => {
                self.ready = true;
                let waiting = std::mem::take(&mut self.waiting);
                waiting
                    .iter()
                    .flat_map(|raw| self.from_client(raw))
                    .collect()
            }
            Some(Pending::Attach(target)) => self.settle(&target),
            Some(Pending::Client { id, session }) => {
                vec![Out::Client(Self::answer(&id, session.as_deref(), value))]
            }
            Some(Pending::Create { id, session }) => {
                let target = value
                    .pointer("/result/targetId")
                    .and_then(Value::as_str)
                    .map(str::to_string);
                let reply = Self::answer(&id, session.as_deref(), value);
                // Clients expect a page they created to be attached once the call returns.
                match target {
                    Some(target) if self.auto_attach && !self.attached(&target) => {
                        let out = self.attach(&target).into_iter().collect();
                        self.held.push(Held {
                            targets: BTreeSet::from([target]),
                            reply,
                        });
                        out
                    }
                    _ => vec![Out::Client(reply)],
                }
            }
        }
    }

    fn answer(id: &Value, session: Option<&str>, value: &mut Value) -> String {
        match value.get_mut("error") {
            Some(err) => message(id, session, ("error", err.take())),
            None => result(
                id,
                session,
                value.get_mut("result").map_or(json!({}), Value::take),
            ),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const OWN: &str = "CTX-OWN";

    fn access(context: Option<&str>) -> CdpAccess {
        CdpAccess {
            ws_url: "ws://127.0.0.1:1/devtools/browser/x".into(),
            context: context.map(str::to_string),
            target: "T1".into(),
        }
    }

    fn info(target: &str, context: &str) -> Value {
        json!({ "targetId": target, "type": "page", "title": "t", "url": "https://x.test/",
                "attached": false, "browserContextId": context })
    }

    fn created(target: &str, context: &str) -> String {
        event(
            "Target.targetCreated",
            &json!({ "targetInfo": info(target, context) }),
        )
    }

    fn attached(session: &str, target: &str, context: &str) -> String {
        event(
            "Target.attachedToTarget",
            &json!({ "sessionId": session, "targetInfo": info(target, context),
                     "waitingForDebugger": false }),
        )
    }

    fn parse(out: &Out) -> Value {
        match out {
            Out::Browser(s) | Out::Client(s) => serde_json::from_str(s).unwrap(),
            Out::Close => Value::Null,
        }
    }

    fn to_browser(out: &[Out]) -> Vec<Value> {
        out.iter()
            .filter(|o| matches!(o, Out::Browser(_)))
            .map(parse)
            .collect()
    }

    fn to_client(out: &[Out]) -> Vec<Value> {
        out.iter()
            .filter(|o| matches!(o, Out::Client(_)))
            .map(parse)
            .collect()
    }

    /// A filter that knows its own page `T1` and has heard of someone else's `T2`.
    fn ready() -> CdpFilter {
        let mut f = CdpFilter::new(&access(Some(OWN)), 3);
        assert_eq!(
            to_browser(&f.start())[0]["method"],
            "Target.setDiscoverTargets"
        );
        assert!(f.from_browser(&created("T1", OWN)).is_empty());
        assert!(f.from_browser(&created("T2", "CTX-OTHER")).is_empty());
        assert!(f.from_browser(r#"{"id":1,"result":{}}"#).is_empty());
        f
    }

    fn attach_own(f: &mut CdpFilter) {
        let out = f.from_client(
            r#"{"id":1,"method":"Target.setAutoAttach","params":{"autoAttach":true,"waitForDebuggerOnStart":true,"flatten":true}}"#,
        );
        let sent = to_browser(&out);
        assert_eq!(sent.len(), 1);
        assert_eq!(sent[0]["method"], "Target.attachToTarget");
        assert_eq!(sent[0]["params"]["targetId"], "T1");
        assert!(
            to_client(&out).is_empty(),
            "the reply waits for the attachment"
        );
        let seen = f.from_browser(&attached("S1", "T1", OWN));
        assert_eq!(to_client(&seen)[0]["params"]["sessionId"], "S1");
        let id = sent[0]["id"].as_u64().unwrap();
        let done = f.from_browser(&json!({"id": id, "result": {"sessionId": "S1"}}).to_string());
        assert_eq!(to_client(&done), vec![json!({"id": 1, "result": {}})]);
    }

    fn refused(f: &mut CdpFilter, call: &Value) -> String {
        let out = f.from_client(&call.to_string());
        assert!(
            to_browser(&out).is_empty(),
            "{call} must not reach the browser: {out:?}"
        );
        to_client(&out)[0]["error"]["message"]
            .as_str()
            .unwrap_or_else(|| panic!("{call} was not refused: {out:?}"))
            .to_string()
    }

    #[test]
    fn calls_made_before_discovery_wait_for_it() {
        let mut f = CdpFilter::new(&access(Some(OWN)), 3);
        f.start();
        assert!(
            f.from_client(r#"{"id":9,"method":"Target.getTargets"}"#)
                .is_empty()
        );
        f.from_browser(&created("T1", OWN));
        let out = f.from_browser(r#"{"id":1,"result":{}}"#);
        assert_eq!(
            to_client(&out)[0]["result"]["targetInfos"][0]["targetId"],
            "T1"
        );
    }

    #[test]
    fn other_principals_targets_are_invisible_and_untouchable() {
        let mut f = ready();
        let out = f.from_client(r#"{"id":1,"method":"Target.getTargets"}"#);
        let infos = to_client(&out)[0]["result"]["targetInfos"].clone();
        assert_eq!(infos.as_array().unwrap().len(), 1);
        assert_eq!(infos[0]["targetId"], "T1");
        let out = f.from_client(
            r#"{"id":2,"method":"Target.setDiscoverTargets","params":{"discover":true}}"#,
        );
        assert_eq!(to_client(&out).len(), 2, "one event and the reply: {out:?}");
        for method in [
            "Target.attachToTarget",
            "Target.closeTarget",
            "Target.activateTarget",
            "Target.getTargetInfo",
            "Browser.getWindowForTarget",
        ] {
            let message = refused(
                &mut f,
                &json!({"id": 3, "method": method, "params": {"targetId": "T2"}}),
            );
            assert!(message.contains("No target"), "{message}");
        }
        attach_own(&mut f);
        // Nothing about foreign targets is ever heard, even with discovery on.
        for raw in [
            created("T3", "CTX-OTHER"),
            json!({"method": "Target.attachedToTarget", "sessionId": "S1", "params": {
                "sessionId": "S9", "targetInfo": info("T2", "CTX-OTHER")}})
            .to_string(),
            attached("S9", "T2", "CTX-OTHER"),
            event("Target.targetDestroyed", &json!({"targetId": "T2"})),
            event(
                "Target.detachedFromTarget",
                &json!({"sessionId": "S9", "targetId": "T2"}),
            ),
            json!({"method": "Page.loadEventFired", "params": {}, "sessionId": "S9"}).to_string(),
            event("Browser.downloadWillBegin", &json!({"guid": "g"})),
        ] {
            assert!(f.from_browser(&raw).is_empty(), "{raw}");
        }
        let out = f.from_client(
            r#"{"id":4,"method":"Runtime.evaluate","params":{"expression":"1"},"sessionId":"S9"}"#,
        );
        assert!(to_browser(&out).is_empty());
        assert_eq!(to_client(&out)[0]["error"]["code"], NO_SESSION);
    }

    #[test]
    fn the_browser_s_own_interface_is_not_part_of_the_session() {
        let mut f = ready();
        let ui = json!({"targetId": "T9", "type": "browser_ui", "title": "Omnibox Popup",
                        "url": "chrome://omnibox-popup.top-chrome/", "browserContextId": OWN});
        for method in ["Target.targetCreated", "Target.targetInfoChanged"] {
            let raw = event(method, &json!({"targetInfo": ui}));
            assert!(f.from_browser(&raw).is_empty());
        }
        let raw = event(
            "Target.attachedToTarget",
            &json!({"sessionId": "S9", "targetInfo": ui}),
        );
        assert!(f.from_browser(&raw).is_empty());
        let message = refused(
            &mut f,
            &json!({"id": 3, "method": "Target.attachToTarget", "params": {"targetId": "T9"}}),
        );
        assert!(message.contains("No target"), "{message}");
    }

    #[test]
    fn auto_attach_is_emulated_over_own_pages_only() {
        let mut f = ready();
        attach_own(&mut f);
        // Page-level commands now pass, with the client's own ids restored.
        let out = f.from_client(
            r#"{"id":77,"method":"Runtime.evaluate","params":{"expression":"1"},"sessionId":"S1"}"#,
        );
        let sent = &to_browser(&out)[0];
        assert_eq!(sent["sessionId"], "S1");
        let id = sent["id"].as_u64().unwrap();
        let out = f.from_browser(
            &json!({"id": id, "result": {"result": {"value": 1}}, "sessionId": "S1"}).to_string(),
        );
        assert_eq!(
            to_client(&out)[0],
            json!({"id": 77, "result": {"result": {"value": 1}}, "sessionId": "S1"})
        );
        let raw = json!({"method": "Page.loadEventFired", "params": {}, "sessionId": "S1"});
        assert_eq!(to_client(&f.from_browser(&raw.to_string())), vec![raw]);
        // A popup in the own context is attached; another principal's new page is not.
        let out = f.from_browser(&created("T4", OWN));
        assert_eq!(to_browser(&out)[0]["params"]["targetId"], "T4");
        assert!(f.from_browser(&created("T5", "CTX-OTHER")).is_empty());
        // Sessions of the page's own children (frames, workers) are usable, and end.
        let child = json!({"method": "Target.attachedToTarget", "sessionId": "S1", "params": {
            "sessionId": "S1-frame", "targetInfo": {"targetId": "F1", "type": "iframe"}}});
        assert_eq!(f.from_browser(&child.to_string()).len(), 1);
        let out = f.from_client(r#"{"id":5,"method":"Runtime.enable","sessionId":"S1-frame"}"#);
        assert_eq!(to_browser(&out).len(), 1);
        f.from_browser(&event(
            "Target.detachedFromTarget",
            &json!({"sessionId": "S1"}),
        ));
        let out = f.from_client(r#"{"id":6,"method":"Runtime.enable","sessionId":"S1"}"#);
        assert_eq!(to_client(&out)[0]["error"]["code"], NO_SESSION);
    }

    #[test]
    fn a_created_page_is_attached_before_the_call_returns() {
        let mut f = ready();
        attach_own(&mut f);
        let out = f.from_client(
            &json!({"id": 8, "method": "Target.createTarget", "params": {
                "url": "about:blank", "browserContextId": "CTX-OTHER", "newWindow": true,
                "enableBeginFrameControl": true}})
            .to_string(),
        );
        let sent = to_browser(&out)[0].clone();
        assert_eq!(
            sent["params"],
            json!({"url": "about:blank", "browserContextId": OWN}),
            "the context is forced and nothing else is forwarded"
        );
        let attach = to_browser(&f.from_browser(&created("T6", OWN)))[0].clone();
        let reply = json!({"id": sent["id"], "result": {"targetId": "T6"}}).to_string();
        let held = f.from_browser(&reply);
        assert!(held.is_empty(), "held until attached: {held:?}");
        assert_eq!(f.from_browser(&attached("S6", "T6", OWN)).len(), 1);
        let out = f.from_browser(&json!({"id": attach["id"], "result": {}}).to_string());
        assert_eq!(
            to_client(&out),
            vec![json!({"id": 8, "result": {"targetId": "T6"}})]
        );
        // T1, T6 and one more: the session's page limit is 3.
        f.from_browser(&created("T7", OWN));
        let message = refused(
            &mut f,
            &json!({"id": 9, "method": "Target.createTarget", "params": {"url": "about:blank"}}),
        );
        assert!(message.contains("too many"), "{message}");
    }

    #[test]
    fn contexts_are_forced_and_browser_wide_methods_refused() {
        let mut f = ready();
        attach_own(&mut f);
        for (method, session) in [
            ("Storage.getCookies", None),
            ("Storage.setCookies", None),
            ("Storage.clearCookies", None),
            ("Storage.getCookies", Some("S1")),
            ("Browser.grantPermissions", None),
        ] {
            let mut call = json!({"id": 1, "method": method,
                "params": {"browserContextId": "CTX-OTHER", "cookies": []}});
            if let Some(session) = session {
                call["sessionId"] = session.into();
            }
            let out = f.from_client(&call.to_string());
            assert_eq!(
                to_browser(&out)[0]["params"]["browserContextId"],
                OWN,
                "{method}"
            );
        }
        // Even without naming a context, a browser-level cookie call gets the own one.
        let out = f.from_client(r#"{"id":1,"method":"Storage.getCookies"}"#);
        assert_eq!(to_browser(&out)[0]["params"]["browserContextId"], OWN);
        for (method, session) in [
            ("Target.createBrowserContext", None),
            ("Target.disposeBrowserContext", None),
            ("Target.attachToBrowserTarget", None),
            ("Target.exposeDevToolsProtocol", None),
            ("Target.sendMessageToTarget", Some("S1")),
            ("Target.setRemoteLocations", None),
            ("Target.autoAttachRelated", None),
            ("Target.createBrowserContext", Some("S1")),
            ("Browser.crash", None),
            ("Browser.setWindowBounds", None),
            ("Browser.executeBrowserCommand", None),
            ("Browser.getBrowserCommandLine", None),
            ("SystemInfo.getInfo", None),
            ("SystemInfo.getInfo", Some("S1")),
            ("Tracing.start", None),
            ("Tracing.start", Some("S1")),
            ("Memory.prepareForLeakDetection", Some("S1")),
            ("Storage.clearDataForOrigin", None),
            ("Runtime.evaluate", None),
            ("Network.getAllCookies", None),
            ("Security.setIgnoreCertificateErrors", Some("S1")),
            ("Extensions.loadUnpacked", None),
            ("IO.read", None),
            ("", None),
            ("nonsense", Some("S1")),
        ] {
            let mut call = json!({"id": 2, "method": method, "params": {}});
            if let Some(session) = session {
                call["sessionId"] = session.into();
            }
            refused(&mut f, &call);
        }
    }

    #[test]
    fn local_resources_are_out_of_reach() {
        let mut f = ready();
        attach_own(&mut f);
        for url in [
            "file:///etc/passwd",
            "FILE:///etc/passwd",
            " file:///etc/passwd",
            "chrome://version",
            "chrome-devtools://devtools",
            "devtools://x",
            "view-source:https://x.test/",
            "javascript:alert(1)",
            "/etc/passwd",
        ] {
            for method in [
                "Page.navigate",
                "Fetch.continueRequest",
                "Network.loadNetworkResource",
            ] {
                refused(
                    &mut f,
                    &json!({"id": 1, "method": method, "params": {"url": url}, "sessionId": "S1"}),
                );
            }
            refused(
                &mut f,
                &json!({"id": 1, "method": "Target.createTarget", "params": {"url": url}}),
            );
        }
        refused(
            &mut f,
            &json!({"id": 1, "method": "DOM.setFileInputFiles", "sessionId": "S1",
                    "params": {"files": ["/etc/passwd"]}}),
        );
        refused(
            &mut f,
            &json!({"id": 1, "method": "Input.dispatchDragEvent", "sessionId": "S1",
                    "params": {"type": "drop", "x": 1, "y": 1,
                               "data": {"items": [], "files": ["/etc/passwd"],
                                        "dragOperationsMask": 1}}}),
        );
        for url in ["https://x.test/", "about:blank", "data:text/html,hi"] {
            let out = f.from_client(
                &json!({"id": 1, "method": "Page.navigate", "params": {"url": url},
                        "sessionId": "S1"})
                .to_string(),
            );
            assert_eq!(to_browser(&out).len(), 1, "{url}");
        }
        // Answered here, never forwarded: downloads stay off.
        for call in [
            json!({"id": 3, "method": "Browser.setDownloadBehavior",
                   "params": {"behavior": "allow", "downloadPath": "/data"}}),
            json!({"id": 3, "method": "Page.setDownloadBehavior", "sessionId": "S1",
                   "params": {"behavior": "allow", "downloadPath": "/data"}}),
        ] {
            let out = f.from_client(&call.to_string());
            assert!(to_browser(&out).is_empty());
            assert_eq!(to_client(&out)[0]["result"], json!({}));
        }
    }

    #[test]
    fn closing_the_browser_only_ends_the_connection() {
        let mut f = ready();
        let out = f.from_client(r#"{"id":1,"method":"Browser.close"}"#);
        assert!(to_browser(&out).is_empty());
        assert_eq!(out.last(), Some(&Out::Close));
    }

    #[test]
    fn unflattened_sessions_and_garbage_are_refused() {
        let mut f = ready();
        refused(
            &mut f,
            &json!({"id": 1, "method": "Target.setAutoAttach", "params": {"autoAttach": true}}),
        );
        assert_eq!(f.from_client("not json"), vec![Out::Close]);
        assert!(f.from_client(r#"{"method":"Runtime.enable"}"#).is_empty());
        assert!(f.from_browser("not json").is_empty());
        assert!(f.from_browser(r#"{"id":999,"result":{}}"#).is_empty());
        let mut flooded = CdpFilter::new(&access(Some(OWN)), 3);
        for _ in 0..256 {
            assert!(flooded.from_client("{}").is_empty());
        }
        assert_eq!(flooded.from_client("{}"), vec![Out::Close]);
    }

    #[test]
    fn a_dedicated_browser_is_wholly_the_sessions() {
        let mut f = CdpFilter::new(&access(None), 3);
        f.start();
        f.from_browser(&created("T1", "DEFAULT"));
        f.from_browser(r#"{"id":1,"result":{}}"#);
        let out = f.from_client(
            r#"{"id":2,"method":"Storage.getCookies","params":{"browserContextId":"X"}}"#,
        );
        assert_eq!(to_browser(&out)[0]["params"], json!({}));
        let out = f
            .from_client(r#"{"id":3,"method":"Target.attachToTarget","params":{"targetId":"T1"}}"#);
        assert_eq!(to_browser(&out).len(), 1);
        refused(&mut f, &json!({"id": 4, "method": "SystemInfo.getInfo"}));
    }
}
