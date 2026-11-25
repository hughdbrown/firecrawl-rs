//! Security-profile checks for request options (`PROMPT.md` §1.6).

use fc_core::config::SecurityConfig;
use fc_core::scrape::ScrapeOptions;
use fc_core::{ErrorCode, FcError};

fn forbidden(option: &str, flag: &str) -> FcError {
    FcError::new(
        ErrorCode::ProfileForbidden,
        format!(
            "`{option}` is not allowed by this server's security profile (operator flag `security.{flag}`)"
        ),
    )
    .with_details(serde_json::json!({ "option": option }))
}

/// Reject scrape options the active profile forbids. Never silently ignores an option.
///
/// # Errors
/// `SECURITY_PROFILE_FORBIDDEN` naming the option.
pub fn check_scrape_profile(
    security: &SecurityConfig,
    options: &ScrapeOptions,
) -> Result<(), FcError> {
    if options.skip_tls_verification && !security.skip_tls_allowed() {
        return Err(forbidden(
            "skipTlsVerification",
            "allow_skip_tls_verification",
        ));
    }
    Ok(())
}

/// Reject `ignoreRobotsTxt: true` when the profile forbids it.
///
/// # Errors
/// `SECURITY_PROFILE_FORBIDDEN`.
pub fn check_ignore_robots(
    security: &SecurityConfig,
    ignore_robots_txt: bool,
) -> Result<(), FcError> {
    if ignore_robots_txt && !security.ignore_robots_allowed() {
        return Err(forbidden("ignoreRobotsTxt", "allow_ignore_robots"));
    }
    Ok(())
}

/// Reject interact code execution when the profile forbids it (a sandbox is still required).
///
/// # Errors
/// `SECURITY_PROFILE_FORBIDDEN`.
pub fn check_code_execution(security: &SecurityConfig) -> Result<(), FcError> {
    if security.code_execution_allowed() {
        Ok(())
    } else {
        Err(forbidden("code", "allow_code_execution"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use fc_core::config::SecurityProfile;

    #[test]
    fn local_profile_allows_parity_options_shared_forbids_them() {
        let opts = ScrapeOptions {
            skip_tls_verification: true,
            ..ScrapeOptions::default()
        };
        let local = SecurityConfig::default();
        assert!(check_scrape_profile(&local, &opts).is_ok());
        assert!(check_ignore_robots(&local, true).is_ok());
        let shared = SecurityConfig {
            profile: SecurityProfile::Shared,
            ..SecurityConfig::default()
        };
        let err = check_scrape_profile(&shared, &opts).unwrap_err();
        assert_eq!(err.code, ErrorCode::ProfileForbidden);
        assert!(err.message.contains("skipTlsVerification"));
        assert!(check_ignore_robots(&shared, true).is_err());
        assert!(check_ignore_robots(&shared, false).is_ok());
        assert!(check_code_execution(&local).is_ok());
        assert_eq!(
            check_code_execution(&shared).unwrap_err().code,
            ErrorCode::ProfileForbidden
        );
        let enabled = SecurityConfig {
            allow_skip_tls_verification: Some(true),
            ..shared
        };
        assert!(check_scrape_profile(&enabled, &opts).is_ok());
    }
}
