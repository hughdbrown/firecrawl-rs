//! Handing a finished scrape to interact (`PROMPT.md` §2.7).

use std::sync::Arc;

use fc_browser::{Page, PageSpec, ProfileSpec, RetentionSink, ScrapeTrace};
use fc_core::PrincipalId;
use fc_core::scrape::{Document, ScrapeOptions, ScrapeRequest};
use fc_net::FetchedResponse;
use tokio::time::Instant;

use crate::{ScrapeContext, Scraper, accept_language};

/// What a scrape's source leaves for interact besides its document.
#[derive(Default)]
pub(crate) struct Left {
    /// The still-open page of a browser scrape.
    pub(crate) page: Option<Box<dyn Page>>,
    /// `Set-Cookie` values of an HTTP response.
    pub(crate) set_cookies: Vec<String>,
    /// Requested media are still to be extracted, by this time.
    pub(crate) media: Option<Instant>,
}

impl Left {
    pub(crate) fn page(page: Box<dyn Page>) -> Self {
        Self {
            page: Some(page),
            ..Self::default()
        }
    }

    pub(crate) fn with_media(mut self, deadline: Instant) -> Self {
        self.media = Some(deadline);
        self
    }

    pub(crate) fn response(response: &FetchedResponse) -> Self {
        Self {
            set_cookies: response
                .headers
                .get_all(http::header::SET_COOKIE)
                .iter()
                .filter_map(|v| v.to_str().ok().map(str::to_string))
                .collect(),
            ..Self::default()
        }
    }

    pub(crate) async fn close(self) {
        if let Some(page) = self.page {
            page.close().await;
        }
    }
}

impl Scraper {
    /// Hand finished scrapes that ask for it ([`ScrapeContext::retain`]) to `sink`.
    #[must_use]
    pub fn with_retention(mut self, sink: Arc<dyn RetentionSink>) -> Self {
        self.retention = Some(sink);
        self
    }

    /// The sink this scrape is retained by. A ZDR scrape leaves nothing to continue from.
    pub(crate) fn retention_for(
        &self,
        req: &ScrapeRequest,
        context: &ScrapeContext,
    ) -> Option<&Arc<dyn RetentionSink>> {
        self.retention
            .as_ref()
            .filter(|_| context.retain && !req.options.zero_data_retention)
    }

    /// Give a finished scrape to `sink`.
    pub(crate) async fn retain(
        &self,
        sink: &Arc<dyn RetentionSink>,
        req: &ScrapeRequest,
        principal: &PrincipalId,
        doc: &Document,
        left: Left,
    ) {
        let Some(scrape_id) = doc
            .metadata
            .scrape_id
            .as_deref()
            .and_then(|s| s.parse().ok())
        else {
            return left.close().await;
        };
        let trace = ScrapeTrace {
            scrape_id,
            principal: principal.clone(),
            url: doc.metadata.url.clone(),
            spec: self.page_spec(&req.options, principal, &self.user_agent(&req.options)),
            set_cookies: left.set_cookies,
        };
        sink.retain(trace, left.page).await;
    }

    /// How a browser opens this request's page: its device, location, headers and profile.
    pub(crate) fn page_spec(
        &self,
        o: &ScrapeOptions,
        principal: &PrincipalId,
        user_agent: &str,
    ) -> PageSpec {
        PageSpec {
            user_agent: Some(user_agent.to_string()),
            accept_language: o.location.as_ref().map(accept_language),
            mobile: o.mobile,
            viewport: None,
            location: o.location.clone(),
            headers: o.headers.clone(),
            block_ads: o.block_ads,
            skip_tls_verification: o.skip_tls_verification,
            profile: o.profile.as_ref().map(|p| ProfileSpec {
                dir: fc_browser::profile_path(
                    std::path::Path::new(&self.config.browser.profiles_dir),
                    principal.as_str(),
                    &p.name,
                ),
                save_changes: p.save_changes,
            }),
        }
    }
}
