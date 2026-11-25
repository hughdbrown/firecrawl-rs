//! Headless Chromium for ferrocrawl: pages, actions, screenshots and emulation.
//!
//! Chromium only ever runs behind the enforced egress boundary ([`isolation`], ADR 0004).
//! Where no isolation mechanism exists, [`UnavailableBackend`] makes every browser-backed
//! request fail with `BROWSER_EGRESS_UNAVAILABLE`; there is no unisolated fallback.

mod auto;
pub mod cdp;
mod chromium;
mod geo;
pub mod instance;
pub mod isolation;
mod page;
mod render;
mod retain;

pub use auto::AutoBackend;
pub use chromium::{ChromiumBackend, ChromiumPage};
pub use isolation::{
    BrowserImage, ContainerIsolation, IsolationSettings, browser_image, detect_runtime,
    egress_unavailable, profile_path,
};
pub use page::{
    BrowserBackend, BrowserState, CdpAccess, FakeBackend, FakePage, Navigation, Page, PageSpec,
    ProfileSpec, UnavailableBackend,
};
pub use render::{ActionOutputs, RenderRequest, Rendered, render, render_open};
pub use retain::{RetentionSink, ScrapeTrace};
