//! Running untrusted `node` / `python` / `bash` code (`PROMPT.md` §1.6).

mod container;
pub mod frames;
mod mux;

pub use container::{ContainerSandbox, SandboxLimits};
pub use mux::Multiplexer;
