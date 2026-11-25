//! Interactive browser sessions (`PROMPT.md` §2.7, M12): continuation of scrapes, standalone
//! sessions, the CDP proxy and live view, sandboxed code and prompt mode.
//!
//! | Need | Use |
//! |---|---|
//! | Sessions, from creation to expiry | [`InteractService`] |
//! | What a client may say to the browser | [`cdp_filter::CdpFilter`] |
//! | Code execution | [`sandbox::ContainerSandbox`] |
//! | Prompt mode | [`prompt::run`] |
//! | Tests in other crates | [`testing`] |

pub mod cdp_filter;
pub mod cdp_proxy;
pub mod live;
pub mod prompt;
pub mod replay;
pub mod sandbox;
mod service;
mod session;
pub mod snapshot;
pub mod testing;
pub mod tokens;

pub use service::{
    Ended, InteractParts, InteractService, NewSession, ScrapeCall, SessionEntry, SessionUrls, Work,
    WorkOutput, check_session_fields,
};
pub use session::Session;
pub use tokens::Scope;
