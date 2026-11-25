//! Access tokens of one session's URLs: 256 random bits each, alive only as long as the session,
//! one per capability so that a view-only link can't control anything.

use std::fmt::Write as _;

use subtle::ConstantTimeEq;

/// What a token allows.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Scope {
    /// Raw (filtered) CDP.
    Cdp,
    /// Watching the live view.
    View,
    /// Watching and controlling the live view.
    Control,
}

/// The tokens of one session. `Debug` never shows them.
pub struct Tokens {
    cdp: String,
    view: String,
    control: String,
}

impl std::fmt::Debug for Tokens {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Tokens(..)")
    }
}

fn token() -> String {
    rand::random::<[u8; 32]>()
        .iter()
        .fold(String::with_capacity(64), |mut out, byte| {
            let _ = write!(out, "{byte:02x}");
            out
        })
}

impl Tokens {
    /// Fresh tokens.
    #[must_use]
    pub fn generate() -> Self {
        Self {
            cdp: token(),
            view: token(),
            control: token(),
        }
    }

    /// The token for a scope.
    #[must_use]
    pub fn get(&self, scope: Scope) -> &str {
        match scope {
            Scope::Cdp => &self.cdp,
            Scope::View => &self.view,
            Scope::Control => &self.control,
        }
    }

    /// The scope `presented` grants, compared in constant time.
    #[must_use]
    pub fn scope(&self, presented: &str) -> Option<Scope> {
        let mut granted = None;
        for scope in [Scope::Cdp, Scope::View, Scope::Control] {
            if bool::from(self.get(scope).as_bytes().ct_eq(presented.as_bytes())) {
                granted = Some(scope);
            }
        }
        granted
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tokens_are_long_distinct_scoped_and_never_printed() {
        let a = Tokens::generate();
        let b = Tokens::generate();
        for scope in [Scope::Cdp, Scope::View, Scope::Control] {
            assert_eq!(a.get(scope).len(), 64);
            assert_eq!(a.scope(a.get(scope)), Some(scope));
            assert_eq!(b.scope(a.get(scope)), None);
        }
        assert_ne!(a.get(Scope::View), a.get(Scope::Control));
        assert_eq!(a.scope(""), None);
        assert_eq!(a.scope(&a.get(Scope::Cdp)[..63]), None);
        assert_eq!(format!("{a:?}"), "Tokens(..)");
    }
}
