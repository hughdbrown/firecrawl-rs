//! Sessions end to end over a scripted browser, sandbox and clock (`PROMPT.md` §2.7, M12).
//!
//! The continuation mode never shows in a response (§2.7), so it is asserted where it is
//! observable: which page was opened, what was loaded into it, and where it went.
#![allow(
    clippy::unwrap_used,
    clippy::panic,
    reason = "integration-test helpers fail the test on setup errors"
)]

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use fc_browser::{BrowserState, FakeBackend, FakePage, PageSpec, ProfileSpec, ScrapeTrace};
use fc_core::config::Config;
use fc_core::sandbox::{
    CodeLanguage, CodeOutput, CodeRun, SandboxDialer, SandboxService, SandboxStream,
};
use fc_core::scrape::Location;
use fc_core::{ErrorCode, FcError, FcResult, JobId, PrincipalId};
use fc_interact::testing::{FakeSandbox, Script, TestClock};
use fc_interact::{
    InteractParts, InteractService, NewSession, Scope, ScrapeCall, Work, check_session_fields,
};
use fc_llm::testing::ScriptedLlm;
use fc_llm::{LlmRuntime, ZdrApprovals};
use fc_store::{Store, StoredScrape};
use serde_json::{Value, json};
use url::Url;

type Log = Arc<Mutex<Vec<String>>>;

#[derive(Debug)]
struct NoEgress;

#[async_trait::async_trait]
impl SandboxDialer for NoEgress {
    async fn dial(&self, _: SandboxService) -> FcResult<Box<dyn SandboxStream>> {
        Err(FcError::internal("no egress in this test"))
    }
}

struct Rig {
    service: InteractService,
    store: Store,
    clock: Arc<TestClock>,
    backend: Arc<FakeBackend>,
    sandbox: FakeSandbox,
}

/// A service over `pages` (handed out in order, one per opened page).
async fn rig_on(
    store: Store,
    pages: Vec<FakePage>,
    tweak: impl FnOnce(&mut Config),
    llm: Option<LlmRuntime>,
) -> Rig {
    rig_parts(store, pages, tweak, llm, true).await
}

async fn rig_parts(
    store: Store,
    pages: Vec<FakePage>,
    tweak: impl FnOnce(&mut Config),
    llm: Option<LlmRuntime>,
    serves_urls: bool,
) -> Rig {
    let mut config = Config::default();
    tweak(&mut config);
    let clock = Arc::new(TestClock::default());
    let backend = Arc::new(FakeBackend::new(pages));
    let sandbox = FakeSandbox::default();
    let service = InteractService::new(InteractParts {
        config: Arc::new(config),
        store: store.clone(),
        clock: clock.clone(),
        browser: backend.clone(),
        sandbox: Arc::new(sandbox.clone()),
        egress: Arc::new(NoEgress),
        llm,
        replay_secret: "test secret".into(),
        serves_urls,
    })
    .unwrap();
    Rig {
        service,
        store,
        clock,
        backend,
        sandbox,
    }
}

async fn rig(pages: Vec<FakePage>) -> Rig {
    rig_on(Store::in_memory().await.unwrap(), pages, |_| {}, None).await
}

fn alice() -> PrincipalId {
    PrincipalId::new("alice")
}

fn bob() -> PrincipalId {
    PrincipalId::new("bob")
}

/// A page and the handles that show what happened to it.
fn page() -> (FakePage, Log, Arc<Mutex<Vec<BrowserState>>>) {
    let page = FakePage::with_html("<p>hi</p>");
    let (log, imported) = (page.log.clone(), page.imported.clone());
    (page, log, imported)
}

fn entries(log: &Log) -> Vec<String> {
    log.lock().unwrap().clone()
}

fn spec() -> PageSpec {
    PageSpec {
        user_agent: Some("scrape-ua".into()),
        location: Some(Location {
            country: "DE".into(),
            languages: vec!["de".into()],
        }),
        headers: BTreeMap::from([("x-token".into(), "1".into())]),
        block_ads: true,
        ..PageSpec::default()
    }
}

fn trace(scrape: JobId, who: &PrincipalId) -> ScrapeTrace {
    ScrapeTrace {
        scrape_id: scrape,
        principal: who.clone(),
        url: "https://shop.test/cart".into(),
        spec: spec(),
        set_cookies: Vec::new(),
    }
}

fn state(url: &str) -> BrowserState {
    BrowserState {
        url: url.into(),
        cookies: vec![json!({"name": "sid", "value": "42", "domain": "shop.test"})],
        origin: "https://shop.test".into(),
        local_storage: BTreeMap::from([("cart".into(), "3".into())]),
        session_storage: BTreeMap::new(),
    }
}

fn stored(zdr: bool, clock: &TestClock) -> StoredScrape {
    use fc_core::Clock as _;
    StoredScrape {
        document: (!zdr).then(|| json!({})),
        zero_data_retention: zdr,
        created_at: clock.now_utc(),
        expires_at: clock.now_utc() + Duration::from_secs(3600),
    }
}

fn code(text: &str) -> Work {
    Work::Code(CodeRun {
        language: CodeLanguage::Node,
        code: text.into(),
        timeout: Duration::from_secs(30),
    })
}

fn call(work: Work) -> ScrapeCall {
    ScrapeCall {
        work,
        zero_data_retention: false,
        record_session: false,
        has_profile: false,
        url: None,
    }
}

fn standalone() -> NewSession {
    NewSession {
        ttl: Duration::from_secs(300),
        activity_ttl: Duration::from_secs(120),
        stream_web_view: true,
        zero_data_retention: false,
        spec: PageSpec::default(),
    }
}

impl Rig {
    async fn interact(
        &self,
        who: &PrincipalId,
        scrape: JobId,
        zdr_scrape: bool,
        call: ScrapeCall,
    ) -> FcResult<(Arc<fc_interact::Session>, fc_interact::WorkOutput)> {
        self.service
            .interact(
                who,
                scrape,
                &stored(zdr_scrape, &self.clock),
                call,
                async |_: &Url| Ok(()),
            )
            .await
    }

    fn opened(&self) -> Vec<PageSpec> {
        self.backend.opened.lock().unwrap().clone()
    }
}

fn code_of(result: FcResult<impl std::fmt::Debug>) -> ErrorCode {
    result.unwrap_err().code
}

// ----- §2.7, one test per row ---------------------------------------------------------------

#[tokio::test]
async fn a_browser_scrape_is_resumed_exactly_within_the_warm_ttl() {
    let r = rig(Vec::new()).await;
    let (scraped, log, _) = page();
    let scrape = JobId::new();
    r.service
        .retention()
        .retain(trace(scrape, &alice()), Some(Box::new(scraped)))
        .await;
    assert_eq!(r.service.counts(), (0, 1), "kept warm");
    r.clock.advance(Duration::from_secs(599));
    r.service.sweep().await;
    let (session, out) = r
        .interact(&alice(), scrape, false, call(code("1")))
        .await
        .unwrap();
    assert!(out.success);
    assert_eq!(session.scrape_id, Some(scrape));
    assert!(
        r.opened().is_empty(),
        "the scrape's own page is the session"
    );
    assert!(
        !entries(&log)
            .iter()
            .any(|e| e.starts_with("navigate") || e == "close" || e == "import_state"),
        "{:?}",
        entries(&log)
    );
    assert_eq!(r.service.counts(), (1, 0));
    // Later calls reuse the session and its sandbox.
    let (again, _) = r
        .interact(&alice(), scrape, false, call(code("2")))
        .await
        .unwrap();
    assert_eq!(again.id, session.id);
    assert_eq!(r.sandbox.counts().0, 1);
    assert_eq!(r.sandbox.runs().len(), 2);
}

#[tokio::test]
async fn after_the_warm_ttl_the_state_is_restored_and_the_page_re_navigated() {
    let (restored, restored_log, imported) = page();
    let r = rig(vec![restored]).await;
    let (mut scraped, log, _) = page();
    scraped.state = state("https://shop.test/checkout");
    let scrape = JobId::new();
    r.service
        .retention()
        .retain(trace(scrape, &alice()), Some(Box::new(scraped)))
        .await;
    r.clock.advance(Duration::from_secs(600));
    r.service.sweep().await;
    assert_eq!(r.service.counts(), (0, 0), "the warm context is gone");
    assert_eq!(entries(&log).last().map(String::as_str), Some("close"));

    r.interact(&alice(), scrape, false, call(code("1")))
        .await
        .unwrap();
    assert_eq!(r.opened(), [spec()], "a new context like the scrape's");
    assert_eq!(
        *imported.lock().unwrap(),
        [state("https://shop.test/checkout")],
        "cookies and storage are restored"
    );
    let steps = entries(&restored_log);
    let at = |what: &str| steps.iter().position(|e| e.starts_with(what)).unwrap();
    assert!(
        at("import_state") < at("navigate:https://shop.test/checkout"),
        "{steps:?}"
    );
}

#[tokio::test]
async fn warm_contexts_are_evicted_first_under_pool_pressure() {
    let (fresh, _, _) = page();
    let (restored, _, imported) = page();
    let r = rig(vec![fresh, restored]).await;
    let (mut scraped, log, _) = page();
    scraped.state = state("https://shop.test/cart");
    let scrape = JobId::new();
    r.service
        .retention()
        .retain(trace(scrape, &alice()), Some(Box::new(scraped)))
        .await;
    // The pool is full: a scrape that needs a page takes the warm context's.
    *r.backend.free.lock().unwrap() = Some(0);
    let other = r
        .service
        .backend()
        .open(&PageSpec::default())
        .await
        .unwrap();
    assert_eq!(r.service.counts(), (0, 0));
    assert_eq!(entries(&log).last().map(String::as_str), Some("close"));
    other.close().await;
    // The evicted context falls back to the serialized row.
    *r.backend.free.lock().unwrap() = Some(4);
    r.interact(&alice(), scrape, false, call(code("1")))
        .await
        .unwrap();
    assert_eq!(*imported.lock().unwrap(), [state("https://shop.test/cart")]);
}

#[tokio::test]
async fn a_warm_context_gives_up_its_profile_to_whoever_needs_it() {
    let r = rig(vec![page().0]).await;
    let (scraped, log, _) = page();
    let profile = |name: &str| PageSpec {
        profile: Some(ProfileSpec {
            dir: format!("/profiles/alice/{name}").into(),
            save_changes: true,
        }),
        ..PageSpec::default()
    };
    let mut kept = trace(JobId::new(), &alice());
    kept.spec = profile("work");
    r.service
        .retention()
        .retain(kept, Some(Box::new(scraped)))
        .await;
    let other = r.service.backend().open(&profile("other")).await;
    assert!(other.is_ok());
    assert_eq!(r.service.counts().1, 1, "another profile is no reason");
    let _ = r.service.backend().open(&profile("work")).await;
    assert_eq!(r.service.counts().1, 0);
    assert_eq!(
        entries(&log).last().map(String::as_str),
        Some("close"),
        "closing saves it"
    );
}

#[tokio::test]
async fn warm_contexts_are_bounded_in_total_and_per_principal() {
    let r = rig_on(
        Store::in_memory().await.unwrap(),
        Vec::new(),
        |c| {
            c.interact.max_warm_contexts = 2;
            c.interact.max_warm_per_principal = 1;
        },
        None,
    )
    .await;
    let mut logs = Vec::new();
    for who in [alice(), alice(), bob(), PrincipalId::new("carol")] {
        let (scraped, log, _) = page();
        logs.push(log);
        r.service
            .retention()
            .retain(trace(JobId::new(), &who), Some(Box::new(scraped)))
            .await;
    }
    assert_eq!(r.service.counts(), (0, 2));
    let closed: Vec<bool> = logs
        .iter()
        .map(|log| entries(log).contains(&"close".to_string()))
        .collect();
    assert_eq!(
        closed,
        [true, true, false, false],
        "alice's first for her own limit, her second for the total"
    );
}

#[tokio::test]
async fn an_http_scrape_starts_a_fresh_navigation_seeded_with_its_state() {
    let (fresh, log, imported) = page();
    let r = rig(vec![fresh]).await;
    let scrape = JobId::new();
    let mut scraped = trace(scrape, &alice());
    scraped.url = "https://shop.test/final".into();
    scraped.set_cookies = vec!["sid=42; Path=/; HttpOnly".into()];
    r.service.retention().retain(scraped, None).await;
    assert_eq!(
        r.service.counts(),
        (0, 0),
        "there is no context to keep warm"
    );

    r.interact(&alice(), scrape, false, call(code("1")))
        .await
        .unwrap();
    assert_eq!(
        r.opened(),
        [spec()],
        "headers, location and device carry over"
    );
    let loaded = imported.lock().unwrap().clone();
    assert_eq!(
        loaded[0].cookies,
        [
            json!({"name": "sid", "value": "42", "url": "https://shop.test/final",
                "path": "/", "httpOnly": true})
        ]
    );
    assert!(
        entries(&log).contains(&"navigate:https://shop.test/final".to_string()),
        "the final redirect target is opened"
    );
}

#[tokio::test]
async fn a_cache_hit_scrape_starts_a_fresh_navigation_from_its_url_and_options() {
    let (fresh, log, imported) = page();
    let r = rig(vec![fresh]).await;
    let scrape = JobId::new();
    r.service
        .retention()
        .retain(trace(scrape, &alice()), None)
        .await;
    r.interact(&alice(), scrape, false, call(code("1")))
        .await
        .unwrap();
    assert_eq!(r.opened(), [spec()]);
    assert!(imported.lock().unwrap()[0].cookies.is_empty());
    assert!(entries(&log).contains(&"navigate:https://shop.test/cart".to_string()));
}

#[tokio::test]
async fn a_zdr_scrape_gives_409_and_then_url_opens_a_fresh_zdr_session() {
    let (fresh, log, imported) = page();
    let r = rig(vec![fresh]).await;
    let scrape = JobId::new();
    // Even if something were kept for it, a ZDR scrape has nothing to continue from.
    let (leftover, _, _) = page();
    r.service
        .retention()
        .retain(trace(scrape, &alice()), Some(Box::new(leftover)))
        .await;

    let refused = r
        .interact(&alice(), scrape, true, call(code("1")))
        .await
        .unwrap_err();
    assert_eq!(refused.code, ErrorCode::Conflict);
    assert!(
        refused
            .message
            .starts_with("Replay context is unavailable for this scrape job."),
        "{}",
        refused.message
    );
    assert!(r.opened().is_empty() && r.sandbox.runs().is_empty());

    let with_url = ScrapeCall {
        url: Some(Url::parse("https://shop.test/pricing").unwrap()),
        ..call(code("1"))
    };
    let (session, _) = r.interact(&alice(), scrape, true, with_url).await.unwrap();
    assert!(session.zero_data_retention);
    assert!(imported.lock().unwrap().is_empty(), "nothing is replayed");
    assert!(entries(&log).contains(&"navigate:https://shop.test/pricing".to_string()));
    // A later call that omits everything stays in the same ZDR session.
    let (later, _) = r
        .interact(&alice(), scrape, true, call(code("2")))
        .await
        .unwrap();
    assert_eq!(later.id, session.id);
    assert!(later.zero_data_retention);
}

#[tokio::test]
async fn a_start_url_is_vetted_before_anything_is_opened() {
    let r = rig(Vec::new()).await;
    let with_url = ScrapeCall {
        url: Some(Url::parse("http://10.0.0.1/").unwrap()),
        ..call(code("1"))
    };
    let refused = r
        .service
        .interact(
            &alice(),
            JobId::new(),
            &stored(true, &r.clock),
            with_url,
            async |_: &Url| Err(FcError::new(ErrorCode::UrlBlocked, "blocked")),
        )
        .await;
    assert_eq!(code_of(refused), ErrorCode::UrlBlocked);
    assert!(r.opened().is_empty());
}

#[tokio::test]
async fn replay_state_ends_with_its_job_and_belongs_to_its_principal() {
    let r = rig(Vec::new()).await;
    let scrape = JobId::new();
    r.service
        .retention()
        .retain(trace(scrape, &alice()), None)
        .await;
    // Someone else's scrape ID continues nothing.
    assert_eq!(
        code_of(r.interact(&bob(), scrape, false, call(code("1"))).await),
        ErrorCode::Conflict
    );
    // Past the job's retention there is no replay state either.
    r.clock.advance(Duration::from_secs(25 * 3600));
    assert_eq!(
        code_of(r.interact(&alice(), scrape, false, call(code("1"))).await),
        ErrorCode::Conflict
    );
    assert!(r.opened().is_empty());
}

// ----- ZDR session mode ----------------------------------------------------------------------

#[tokio::test]
async fn zdr_is_set_by_the_first_call_and_kept_by_later_ones() {
    let (fresh, _, _) = page();
    let r = rig(vec![fresh]).await;
    let scrape = JobId::new();
    r.service
        .retention()
        .retain(trace(scrape, &alice()), None)
        .await;
    let zdr = ScrapeCall {
        zero_data_retention: true,
        ..call(code("1"))
    };
    let (session, _) = r.interact(&alice(), scrape, false, zdr).await.unwrap();
    assert!(session.zero_data_retention);
    let (later, _) = r
        .interact(&alice(), scrape, false, call(code("2")))
        .await
        .unwrap();
    assert!(later.zero_data_retention && later.id == session.id);
    // Kept later calls obey the mode too.
    let recorded = ScrapeCall {
        record_session: true,
        ..call(code("3"))
    };
    let refused = r
        .interact(&alice(), scrape, false, recorded)
        .await
        .unwrap_err();
    assert_eq!(refused.code, ErrorCode::BadRequest);
    assert!(refused.message.contains("recordSession"));
    let record = r
        .store
        .interact_session(session.id, &alice())
        .await
        .unwrap()
        .unwrap();
    assert!(record.zero_data_retention);
}

#[tokio::test]
async fn zdr_rejects_profile_and_record_session_with_400() {
    let r = rig(Vec::new()).await;
    for (record_session, has_profile, field) in
        [(true, false, "recordSession"), (false, true, "profile")]
    {
        let refused = r
            .interact(
                &alice(),
                JobId::new(),
                false,
                ScrapeCall {
                    zero_data_retention: true,
                    record_session,
                    has_profile,
                    ..call(code("1"))
                },
            )
            .await
            .unwrap_err();
        assert_eq!(refused.code, ErrorCode::BadRequest, "{field}");
        assert!(refused.message.contains(field), "{}", refused.message);
        let standalone = check_session_fields(true, record_session, has_profile).unwrap_err();
        assert_eq!(standalone.code, ErrorCode::BadRequest);
        assert!(standalone.message.contains(field));
    }
    // A scrape made with a profile can't be continued in ZDR mode either.
    let scrape = JobId::new();
    let mut profiled = trace(scrape, &alice());
    profiled.spec.profile = Some(ProfileSpec {
        dir: "/profiles/alice/p".into(),
        save_changes: true,
    });
    r.service.retention().retain(profiled, None).await;
    let refused = r
        .interact(
            &alice(),
            scrape,
            false,
            ScrapeCall {
                zero_data_retention: true,
                ..call(code("1"))
            },
        )
        .await
        .unwrap_err();
    assert_eq!(refused.code, ErrorCode::BadRequest);
    assert!(refused.message.contains("profile"));
    assert!(r.opened().is_empty());
}

#[tokio::test]
async fn a_live_session_cannot_be_switched_to_zdr() {
    let (fresh, _, _) = page();
    let r = rig(vec![fresh]).await;
    let scrape = JobId::new();
    r.service
        .retention()
        .retain(trace(scrape, &alice()), None)
        .await;
    let (session, _) = r
        .interact(&alice(), scrape, false, call(code("1")))
        .await
        .unwrap();
    assert!(!session.zero_data_retention);
    let refused = r
        .interact(
            &alice(),
            scrape,
            false,
            ScrapeCall {
                zero_data_retention: true,
                ..call(code("2"))
            },
        )
        .await
        .unwrap_err();
    assert_eq!(refused.code, ErrorCode::Conflict);
    assert!(refused.message.contains("zeroDataRetention: true"));
    assert_eq!(r.sandbox.runs().len(), 1, "the refused call ran nothing");
}

#[tokio::test]
async fn record_session_is_rejected_by_name_outside_zdr_too() {
    let r = rig(Vec::new()).await;
    let refused = r
        .interact(
            &alice(),
            JobId::new(),
            false,
            ScrapeCall {
                record_session: true,
                ..call(code("1"))
            },
        )
        .await
        .unwrap_err();
    assert_eq!(refused.code, ErrorCode::FeatureNotImplemented);
    assert!(refused.message.contains("recordSession"));
    let standalone = check_session_fields(false, true, false).unwrap_err();
    assert_eq!(standalone.code, ErrorCode::FeatureNotImplemented);
    assert!(standalone.message.contains("recordSession"));
    assert!(check_session_fields(false, false, true).is_ok());
    // A scrape-bound call can't bring a profile of its own.
    let refused = r
        .interact(
            &alice(),
            JobId::new(),
            false,
            ScrapeCall {
                has_profile: true,
                ..call(code("1"))
            },
        )
        .await
        .unwrap_err();
    assert_eq!(refused.code, ErrorCode::BadRequest);
}

// ----- sessions ------------------------------------------------------------------------------

#[tokio::test]
async fn sessions_expire_by_ttl_and_by_inactivity() {
    let (first, first_log, _) = page();
    let (second, _, _) = page();
    let r = rig(vec![first, second]).await;
    let idle = r.service.create(&alice(), &standalone()).await.unwrap();
    let busy = r.service.create(&alice(), &standalone()).await.unwrap();
    for _ in 0..2 {
        r.clock.advance(Duration::from_secs(100));
        r.service
            .execute(&alice(), &busy.id.to_string(), code("1"))
            .await
            .unwrap();
    }
    r.service.sweep().await;
    // 200 s without use: the idle one is gone, the used one is not.
    assert_eq!(r.service.counts().0, 1);
    assert!(idle.closed().is_cancelled() && !busy.closed().is_cancelled());
    assert_eq!(
        entries(&first_log).last().map(String::as_str),
        Some("close")
    );
    assert_eq!(
        code_of(
            r.service
                .execute(&alice(), &idle.id.to_string(), code("1"))
                .await
        ),
        ErrorCode::Gone
    );
    // Use does not extend the total lifetime.
    r.clock.advance(Duration::from_secs(100));
    assert_eq!(
        code_of(
            r.service
                .execute(&alice(), &busy.id.to_string(), code("1"))
                .await
        ),
        ErrorCode::Gone,
        "expiry is enforced on the request path too"
    );
    let listed = r.service.list(&alice(), Some(false)).await.unwrap();
    assert_eq!(listed.len(), 2);
    assert!(listed.iter().all(|e| e.urls.is_none()));
}

#[tokio::test]
async fn sessions_and_their_urls_belong_to_their_principal() {
    let (fresh, _, _) = page();
    let r = rig(vec![fresh]).await;
    let session = r.service.create(&alice(), &standalone()).await.unwrap();
    let id = session.id.to_string();
    let unknown = JobId::new().to_string();
    // Foreign and unknown IDs are the same 404, for every operation.
    for other in [&id, &unknown, &"not-an-id".to_string()] {
        let who = if *other == id { bob() } else { alice() };
        let executed = r.service.execute(&who, other, code("1")).await.unwrap_err();
        let deleted = r.service.delete(&who, other).await.unwrap_err();
        for refused in [executed, deleted] {
            assert_eq!(refused.code, ErrorCode::NotFound);
            assert_eq!(refused.message, "Browser session not found.");
        }
    }
    assert!(r.service.list(&bob(), None).await.unwrap().is_empty());
    assert_eq!(
        code_of(r.service.stop_scrape(&bob(), JobId::new()).await),
        ErrorCode::NotFound
    );

    let urls = r.service.urls(&session).unwrap();
    let token = |url: &str| url.split_once("token=").unwrap().1.to_string();
    let (cdp, view, control) = (
        token(&urls.cdp),
        token(urls.live.as_deref().unwrap()),
        token(urls.control.as_deref().unwrap()),
    );
    assert!(
        urls.cdp
            .starts_with(&format!("ws://127.0.0.1:3002/v2/interact/{id}/cdp?"))
    );
    assert!(
        urls.live
            .unwrap()
            .starts_with(&format!("http://127.0.0.1:3002/v2/interact/{id}/live?"))
    );
    // A URL's token is its authorization, and each allows one thing.
    for (presented, scope) in [
        (&cdp, Scope::Cdp),
        (&view, Scope::View),
        (&control, Scope::Control),
    ] {
        let (found, granted) = r.service.authorize(&id, presented, None).await.unwrap();
        assert_eq!((found.id, granted), (session.id, scope));
        assert!(
            r.service
                .authorize(&id, presented, Some(&alice()))
                .await
                .is_ok()
        );
        // A caller who also presents someone else's API key is refused.
        for refused in [
            r.service.authorize(&id, presented, Some(&bob())).await,
            r.service.authorize(&unknown, presented, None).await,
            r.service.authorize(&id, "wrong", None).await,
        ] {
            assert_eq!(code_of(refused), ErrorCode::NotFound);
        }
    }
    // Tokens die with the session.
    r.service.delete(&alice(), &id).await.unwrap();
    assert_eq!(
        code_of(r.service.authorize(&id, &cdp, None).await),
        ErrorCode::NotFound
    );
}

#[tokio::test]
async fn a_session_without_a_web_view_has_no_live_urls() {
    let (fresh, _, _) = page();
    let r = rig(vec![fresh]).await;
    let quiet = NewSession {
        stream_web_view: false,
        ..standalone()
    };
    let session = r.service.create(&alice(), &quiet).await.unwrap();
    let urls = r.service.urls(&session).unwrap();
    assert_eq!((urls.live, urls.control), (None, None));
    let listed = r.service.list(&alice(), Some(true)).await.unwrap();
    assert!(!listed[0].record.stream_web_view);
    assert_eq!(listed[0].urls.as_ref().unwrap().cdp, urls.cdp);
}

#[tokio::test]
async fn session_limits_answer_429_and_free_their_slot() {
    let pages = (0..3).map(|_| page().0).collect();
    let r = rig_on(
        Store::in_memory().await.unwrap(),
        pages,
        |c| {
            c.interact.max_sessions = 2;
            c.interact.max_sessions_per_principal = 1;
        },
        None,
    )
    .await;
    let first = r.service.create(&alice(), &standalone()).await.unwrap();
    let refused = r.service.create(&alice(), &standalone()).await.unwrap_err();
    assert_eq!(refused.code, ErrorCode::ConcurrencyLimited);
    assert_eq!(
        refused.message,
        "You have reached the maximum number of active browser sessions."
    );
    r.service.create(&bob(), &standalone()).await.unwrap();
    assert_eq!(
        code_of(
            r.service
                .create(&PrincipalId::new("carol"), &standalone())
                .await
        ),
        ErrorCode::ConcurrencyLimited,
        "the total"
    );
    r.service
        .delete(&alice(), &first.id.to_string())
        .await
        .unwrap();
    r.service.create(&alice(), &standalone()).await.unwrap();
    assert_eq!(r.opened().len(), 3, "refused sessions open nothing");
}

#[tokio::test]
async fn only_one_session_saves_to_a_profile() {
    let pages = (0..3).map(|_| page().0).collect();
    let r = rig(pages).await;
    let with = |save_changes| NewSession {
        spec: PageSpec {
            profile: Some(ProfileSpec {
                dir: "/profiles/alice/work".into(),
                save_changes,
            }),
            ..PageSpec::default()
        },
        ..standalone()
    };
    let writer = r.service.create(&alice(), &with(true)).await.unwrap();
    let refused = r.service.create(&alice(), &with(true)).await.unwrap_err();
    assert_eq!(refused.code, ErrorCode::Conflict);
    assert!(refused.message.contains("saveChanges: false"));
    // Scrapes that would save to it wait their turn the same way; readers don't.
    assert_eq!(
        code_of(r.service.backend().open(&with(true).spec).await),
        ErrorCode::Conflict
    );
    r.service.create(&alice(), &with(false)).await.unwrap();
    r.service
        .delete(&alice(), &writer.id.to_string())
        .await
        .unwrap();
    r.service.create(&alice(), &with(true)).await.unwrap();
}

#[tokio::test]
async fn deleting_reports_duration_and_usage_and_can_be_repeated() {
    let pages = (0..2).map(|_| page().0).collect();
    let r = rig(pages).await;
    let plain = r.service.create(&alice(), &standalone()).await.unwrap();
    let zdr = r
        .service
        .create(
            &alice(),
            &NewSession {
                zero_data_retention: true,
                ..standalone()
            },
        )
        .await
        .unwrap();
    r.clock.advance(Duration::from_secs(90));
    let ended = r
        .service
        .delete(&alice(), &plain.id.to_string())
        .await
        .unwrap();
    assert_eq!(ended.duration, Duration::from_secs(90));
    assert_eq!(ended.credits, 3, "2 a minute, by the second");
    let ended = r
        .service
        .delete(&alice(), &zdr.id.to_string())
        .await
        .unwrap();
    assert_eq!(ended.credits, 6, "ZDR adds 2 a minute");
    // Deleting again succeeds, and nothing is counted twice.
    let again = r
        .service
        .delete(&alice(), &plain.id.to_string())
        .await
        .unwrap();
    assert_eq!(
        (again.duration, again.credits),
        (Duration::from_secs(90), 0)
    );
    let listed = r.service.list(&alice(), None).await.unwrap();
    assert!(listed.iter().all(|e| !e.record.active && e.urls.is_none()));
    assert!(
        r.service
            .list(&alice(), Some(true))
            .await
            .unwrap()
            .is_empty()
    );
}

#[tokio::test]
async fn a_short_session_is_counted_as_one_minute() {
    let (fresh, _, _) = page();
    let r = rig(vec![fresh]).await;
    let session = r.service.create(&alice(), &standalone()).await.unwrap();
    r.clock.advance(Duration::from_secs(5));
    let ended = r
        .service
        .delete(&alice(), &session.id.to_string())
        .await
        .unwrap();
    assert_eq!(ended.credits, 2);
}

#[tokio::test]
async fn stopping_a_scrape_session_ends_it_and_the_scrape_can_be_continued_again() {
    let (first, first_log, _) = page();
    let (second, _, imported) = page();
    let r = rig(vec![first, second]).await;
    let scrape = JobId::new();
    r.service
        .retention()
        .retain(trace(scrape, &alice()), None)
        .await;
    assert_eq!(
        code_of(r.service.stop_scrape(&alice(), scrape).await),
        ErrorCode::NotFound,
        "there is no session yet"
    );
    let (session, _) = r
        .interact(&alice(), scrape, false, call(code("1")))
        .await
        .unwrap();
    r.service.stop_scrape(&alice(), scrape).await.unwrap();
    assert!(session.closed().is_cancelled());
    assert_eq!(
        entries(&first_log).last().map(String::as_str),
        Some("close")
    );
    assert!(
        !entries(&first_log).contains(&"export_state".to_string()),
        "a stopped session's progress is dropped"
    );
    assert_eq!(
        code_of(r.service.stop_scrape(&alice(), scrape).await),
        ErrorCode::NotFound
    );
    let (next, _) = r
        .interact(&alice(), scrape, false, call(code("2")))
        .await
        .unwrap();
    assert_ne!(next.id, session.id);
    assert_eq!(imported.lock().unwrap().len(), 1);
    // One that ended by itself can still be stopped, once.
    r.clock.advance(Duration::from_secs(301));
    r.service.sweep().await;
    r.service.stop_scrape(&alice(), scrape).await.unwrap();
    assert_eq!(
        code_of(r.service.stop_scrape(&alice(), scrape).await),
        ErrorCode::NotFound
    );
}

#[tokio::test]
async fn a_process_without_a_listener_hands_out_no_urls() {
    let r = rig_parts(
        Store::in_memory().await.unwrap(),
        vec![page().0],
        |_| {},
        None,
        false,
    )
    .await;
    let session = r.service.create(&alice(), &standalone()).await.unwrap();
    assert_eq!(r.service.urls(&session), None);
    assert_eq!(r.service.list(&alice(), None).await.unwrap()[0].urls, None);
}

#[tokio::test]
async fn an_expired_scrape_session_leaves_its_progress_with_the_scrape() {
    let (mut first, _, _) = page();
    first.state = state("https://shop.test/account");
    let (second, second_log, imported) = page();
    let r = rig(vec![first, second]).await;
    let scrape = JobId::new();
    r.service
        .retention()
        .retain(trace(scrape, &alice()), None)
        .await;
    r.interact(&alice(), scrape, false, call(code("login()")))
        .await
        .unwrap();
    r.clock.advance(Duration::from_secs(301));
    r.service.sweep().await;
    assert_eq!(r.service.counts().0, 0);
    // The next session starts where that one ended, not where the scrape did.
    r.interact(&alice(), scrape, false, call(code("1")))
        .await
        .unwrap();
    assert_eq!(
        imported.lock().unwrap().last(),
        Some(&state("https://shop.test/account"))
    );
    assert!(entries(&second_log).contains(&"navigate:https://shop.test/account".to_string()));
}

#[tokio::test]
async fn shutdown_ends_sessions_serializes_warm_contexts_and_refuses_new_ones() {
    let (fresh, session_log, _) = page();
    let r = rig(vec![fresh]).await;
    let (warm, warm_log, _) = page();
    r.service
        .retention()
        .retain(trace(JobId::new(), &alice()), Some(Box::new(warm)))
        .await;
    let session = r.service.create(&alice(), &standalone()).await.unwrap();
    r.service.shutdown().await;
    assert_eq!(r.service.counts(), (0, 0));
    for log in [&session_log, &warm_log] {
        assert_eq!(entries(log).last().map(String::as_str), Some("close"));
    }
    assert!(entries(&warm_log).contains(&"export_state".to_string()));
    let record = r
        .store
        .interact_session(session.id, &alice())
        .await
        .unwrap()
        .unwrap();
    assert!(!record.active);
    assert_eq!(
        code_of(r.service.create(&alice(), &standalone()).await),
        ErrorCode::ServiceUnavailable
    );
    // A scrape finishing during shutdown is not kept warm.
    let (late, late_log, _) = page();
    r.service
        .retention()
        .retain(trace(JobId::new(), &alice()), Some(Box::new(late)))
        .await;
    assert_eq!(entries(&late_log).last().map(String::as_str), Some("close"));
}

// ----- several processes on one database -----------------------------------------------------

#[tokio::test]
async fn a_process_never_ends_or_drives_another_live_process_s_sessions() {
    let store = Store::in_memory().await.unwrap();
    let (fresh, _, _) = page();
    let serve = rig_on(store.clone(), vec![fresh, page().0], |_| {}, None).await;
    let mcp = rig_on(store, Vec::new(), |_| {}, None).await;
    let long = NewSession {
        ttl: Duration::from_secs(3600),
        activity_ttl: Duration::from_secs(3600),
        ..standalone()
    };
    let session = serve.service.create(&alice(), &long).await.unwrap();
    let id = session.id.to_string();

    // Both keep going for a while: the other's heartbeat settles nothing.
    for _ in 0..12 {
        for r in [&serve, &mcp] {
            r.clock.advance(Duration::from_secs(10));
            r.service.heartbeat().await;
        }
    }
    let seen = mcp.service.list(&alice(), Some(true)).await.unwrap();
    assert_eq!(seen.len(), 1, "it is listed as active");
    assert_eq!(seen[0].urls, None, "but only its own process has its URLs");
    let scrape = JobId::new();
    serve
        .service
        .retention()
        .retain(trace(scrape, &alice()), None)
        .await;
    serve
        .interact(&alice(), scrape, false, call(code("1")))
        .await
        .unwrap();
    for refused in [
        mcp.service.execute(&alice(), &id, code("1")).await.err(),
        mcp.service.delete(&alice(), &id).await.err(),
        mcp.service.stop_scrape(&alice(), scrape).await.err(),
    ] {
        let refused = refused.unwrap();
        assert_eq!(refused.code, ErrorCode::Conflict);
        assert!(refused.message.contains("another ferrocrawl process"));
    }
    assert!(!session.closed().is_cancelled());
    serve
        .service
        .execute(&alice(), &id, code("1"))
        .await
        .unwrap();

    // `serve` is killed: once it has been silent long enough, its session is settled.
    mcp.clock.advance(Duration::from_secs(61));
    mcp.service.heartbeat().await;
    assert!(
        mcp.service
            .list(&alice(), Some(true))
            .await
            .unwrap()
            .is_empty()
    );
    assert_eq!(
        code_of(mcp.service.execute(&alice(), &id, code("1")).await),
        ErrorCode::Gone
    );
}

// ----- code ----------------------------------------------------------------------------------

#[tokio::test]
async fn code_needs_the_security_profile_and_a_sandbox_before_a_session_is_opened() {
    let forbidden = rig_on(
        Store::in_memory().await.unwrap(),
        Vec::new(),
        |c| c.security.allow_code_execution = Some(false),
        None,
    )
    .await;
    let scrape = JobId::new();
    forbidden
        .service
        .retention()
        .retain(trace(scrape, &alice()), None)
        .await;
    let refused = forbidden
        .interact(&alice(), scrape, false, call(code("1")))
        .await
        .unwrap_err();
    assert_eq!(refused.code, ErrorCode::ProfileForbidden);
    assert!(refused.message.contains("allow_code_execution"));
    assert!(forbidden.opened().is_empty());

    let mut r = rig(vec![page().0]).await;
    r.sandbox = r.sandbox.unavailable("no container runtime");
    let session = r.service.create(&alice(), &standalone()).await.unwrap();
    let refused = r
        .service
        .execute(&alice(), &session.id.to_string(), code("1"))
        .await
        .unwrap_err();
    assert_eq!(refused.code, ErrorCode::SandboxUnavailable);
    assert_eq!(refused.code.http_status(), 503);
    assert!(refused.message.contains("no container runtime"));
    assert_eq!(r.sandbox.counts().0, 0);
}

#[tokio::test]
async fn code_output_is_reported_in_the_contract_s_terms() {
    let mut r = rig(vec![page().0]).await;
    r.sandbox = r.sandbox.script([
        Script::Output(CodeOutput {
            stdout: "log\n".into(),
            result: Some("42".into()),
            exit_code: Some(0),
            ..CodeOutput::default()
        }),
        Script::Output(CodeOutput {
            stderr: "Error: boom\n".into(),
            exit_code: Some(1),
            error: Some("boom".into()),
            ..CodeOutput::default()
        }),
        Script::Output(CodeOutput {
            killed: true,
            error: Some("Execution timed out after 1 seconds".into()),
            ..CodeOutput::default()
        }),
    ]);
    let session = r.service.create(&alice(), &standalone()).await.unwrap();
    let id = session.id.to_string();
    let run = |text: &'static str| {
        let (service, id) = (r.service.clone(), id.clone());
        async move { service.execute(&alice(), &id, code(text)).await.unwrap() }
    };
    let ok = run("42").await;
    assert_eq!(
        (
            ok.success,
            ok.stdout.as_str(),
            ok.result.as_str(),
            ok.exit_code
        ),
        (true, "log\n", "42", Some(0))
    );
    assert_eq!((ok.output, ok.killed, ok.error), (None, false, None));
    let failed = run("throw").await;
    assert_eq!(
        (failed.success, failed.exit_code, failed.error.as_deref()),
        (false, Some(1), Some("boom"))
    );
    let killed = run("while(1);").await;
    assert_eq!(
        (killed.success, killed.killed, killed.exit_code),
        (false, true, None)
    );
    assert_eq!(r.sandbox.runs()[0].code, "42");
    assert_eq!(
        r.store.interact_executions(session.id).await.unwrap(),
        [
            ("code".to_string(), Some("completed".to_string())),
            ("code".to_string(), Some("completed".to_string())),
            ("code".to_string(), Some("killed".to_string())),
        ],
        "every run is marked before it starts and settled after"
    );
}

#[tokio::test]
async fn code_whose_sandbox_died_is_never_run_again() {
    let mut r = rig(vec![page().0]).await;
    r.sandbox = r.sandbox.script([Script::Die]).stdout("after");
    let session = r.service.create(&alice(), &standalone()).await.unwrap();
    let id = session.id.to_string();
    let lost = r
        .service
        .execute(&alice(), &id, code("submit()"))
        .await
        .unwrap_err();
    assert_eq!(lost.code, ErrorCode::ActionOutcomeUnknown);
    assert_eq!(r.sandbox.runs().len(), 1, "it is not retried");
    assert_eq!(
        r.store.interact_executions(session.id).await.unwrap(),
        [("code".to_string(), Some("unknown".to_string()))]
    );
    // The session survives with a new sandbox; only the caller decides to run it again.
    let next = r
        .service
        .execute(&alice(), &id, code("check()"))
        .await
        .unwrap();
    assert_eq!(next.stdout, "after");
    assert_eq!(r.sandbox.counts(), (2, 1));
}

#[tokio::test]
async fn a_sandbox_that_fails_to_start_is_tried_once_more_before_anything_ran() {
    let mut r = rig(vec![page().0]).await;
    r.sandbox = r.sandbox.failing_starts(1);
    let session = r.service.create(&alice(), &standalone()).await.unwrap();
    let id = session.id.to_string();
    r.service.execute(&alice(), &id, code("1")).await.unwrap();
    assert_eq!(r.sandbox.runs().len(), 1);

    let mut twice = rig(vec![page().0]).await;
    twice.sandbox = twice.sandbox.failing_starts(2);
    let session = twice.service.create(&alice(), &standalone()).await.unwrap();
    let refused = twice
        .service
        .execute(&alice(), &session.id.to_string(), code("1"))
        .await
        .unwrap_err();
    assert_eq!(refused.code, ErrorCode::SandboxUnavailable);
    assert!(
        twice
            .store
            .interact_executions(session.id)
            .await
            .unwrap()
            .is_empty(),
        "nothing ran, so nothing is marked"
    );
}

#[tokio::test]
async fn deleting_a_session_stops_its_running_code_and_its_sandbox() {
    let mut r = rig(vec![page().0]).await;
    r.sandbox = r.sandbox.script([Script::Hang]);
    let session = r.service.create(&alice(), &standalone()).await.unwrap();
    let id = session.id.to_string();
    let running = {
        let (service, id) = (r.service.clone(), id.clone());
        tokio::spawn(async move { service.execute(&alice(), &id, code("forever()")).await })
    };
    while r.sandbox.runs().is_empty() {
        tokio::task::yield_now().await;
    }
    r.service.delete(&alice(), &id).await.unwrap();
    assert_eq!(code_of(running.await.unwrap()), ErrorCode::Gone);
    assert_eq!(r.sandbox.counts(), (1, 1));
    assert_eq!(
        r.store.interact_executions(session.id).await.unwrap(),
        [("code".to_string(), Some("unknown".to_string()))]
    );
}

// ----- prompts -------------------------------------------------------------------------------

fn model(llm: &ScriptedLlm, zdr_approved: bool) -> Option<LlmRuntime> {
    let mut config = Config::default();
    config.llm.model = "m".into();
    config.llm.zdr_safe = zdr_approved;
    let approvals = ZdrApprovals::load(&config.llm, &fc_llm::ApprovalLedger::default()).approvals;
    Some(LlmRuntime::with_client(
        &config,
        approvals,
        Arc::new(llm.clone()),
    ))
}

fn prompt(task: &str) -> Work {
    Work::Prompt {
        task: task.into(),
        timeout: Duration::from_secs(30),
    }
}

fn snapshot() -> Value {
    json!({
        "url": "https://shop.test/cart", "title": "Cart", "text": "Total: 12 EUR",
        "elements": [{"selector": "#pay", "fingerprint": "button|Pay", "kind": "button",
                      "name": "Pay"}]
    })
}

#[tokio::test]
async fn a_prompt_drives_the_page_with_the_injected_model() {
    let (fresh, log, _) = page();
    fresh.eval_queue.lock().unwrap().extend([
        Ok(snapshot()),
        Ok(json!("button|Pay")),
        Ok(snapshot()),
    ]);
    let llm = ScriptedLlm::new()
        .reply(r#"{"action":"click","element":0}"#)
        .reply(r#"{"action":"done","answer":"Paid 12 EUR"}"#);
    let r = rig_on(
        Store::in_memory().await.unwrap(),
        vec![fresh],
        |_| {},
        model(&llm, false),
    )
    .await;
    let session = r.service.create(&alice(), &standalone()).await.unwrap();
    let id = session.id.to_string();
    let out = r
        .service
        .execute(&alice(), &id, prompt("pay for the cart"))
        .await
        .unwrap();
    assert!(out.success);
    assert_eq!(out.output.as_deref(), Some("Paid 12 EUR"));
    assert!(out.result.contains("[0] button \"Pay\""), "{}", out.result);
    assert_eq!((out.exit_code, out.killed), (Some(0), false));
    assert!(entries(&log).contains(&"click:#pay".to_string()));
    assert!(r.sandbox.runs().is_empty(), "a prompt needs no sandbox");
    assert_eq!(
        r.store.interact_executions(session.id).await.unwrap(),
        [("prompt".to_string(), Some("completed".to_string()))]
    );
    // Sessions that used a prompt are counted at the prompt rate.
    r.clock.advance(Duration::from_secs(60));
    assert_eq!(r.service.delete(&alice(), &id).await.unwrap().credits, 7);
}

#[tokio::test]
async fn a_prompt_needs_a_model_and_under_zdr_an_approved_one() {
    let r = rig(vec![page().0]).await;
    let session = r.service.create(&alice(), &standalone()).await.unwrap();
    let refused = r
        .service
        .execute(&alice(), &session.id.to_string(), prompt("x"))
        .await
        .unwrap_err();
    assert_eq!(refused.code, ErrorCode::ServiceUnavailable);
    assert!(
        refused.message.contains("llm.enabled"),
        "{}",
        refused.message
    );

    let llm = ScriptedLlm::new();
    let r = rig_on(
        Store::in_memory().await.unwrap(),
        vec![page().0],
        |_| {},
        model(&llm, false),
    )
    .await;
    let zdr = NewSession {
        zero_data_retention: true,
        ..standalone()
    };
    let session = r.service.create(&alice(), &zdr).await.unwrap();
    let refused = r
        .service
        .execute(&alice(), &session.id.to_string(), prompt("x"))
        .await
        .unwrap_err();
    assert_eq!(refused.code, ErrorCode::BadRequest);
    assert!(refused.message.contains("zdr_safe"), "{}", refused.message);
    assert!(llm.requests().is_empty(), "nothing reached the model");

    let (fresh, _, _) = page();
    fresh.eval_queue.lock().unwrap().push_back(Ok(snapshot()));
    let llm = ScriptedLlm::new().reply(r#"{"action":"done","answer":"ok"}"#);
    let r = rig_on(
        Store::in_memory().await.unwrap(),
        vec![fresh],
        |_| {},
        model(&llm, true),
    )
    .await;
    let session = r.service.create(&alice(), &zdr).await.unwrap();
    let out = r
        .service
        .execute(&alice(), &session.id.to_string(), prompt("x"))
        .await
        .unwrap();
    assert_eq!(out.output.as_deref(), Some("ok"));
}
