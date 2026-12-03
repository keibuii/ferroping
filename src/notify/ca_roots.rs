//! Which CA certificates the notification client trusts.
//!
//! The client sends alerts over HTTPS, so it needs CA certificates to check
//! the servers it talks to. It uses the operating system's (through
//! `rustls-platform-verifier`), which keeps an internal CA you added working.
//! A minimal host can have none at all: a bare container, or a distribution
//! without the `ca-certificates` package. reqwest then refuses to build the
//! client, and ferroping used to exit at startup.
//!
//! Instead, `build_with_fallback` builds the client a second time with
//! Mozilla's root certificates compiled into the binary (`webpki-root-certs`),
//! and says so, so the caller can log a warning. The bundled list is only as
//! fresh as the release, which is why the system's certificates come first.
//!
//! Rust concepts shown here:
//! - `impl FnOnce() -> T` as a parameter: the fallback builder is made only
//!   if it is needed, and a test can hand in any builder it likes.
//! - Returning a tuple `(Client, CaRoots)` so the caller learns which path
//!   was taken without a second call.

use reqwest::{Certificate, Client, ClientBuilder};

/// Where the client's trusted CA certificates came from.
#[derive(Debug)]
pub enum CaRoots {
    /// The operating system's certificate store.
    System,
    /// The roots compiled into the binary, because the system's could not be
    /// used; `system_error` says why.
    Bundled { system_error: String },
}

/// Mozilla's root certificates, as bundled in the binary.
///
/// A certificate reqwest cannot parse is skipped rather than failing the
/// whole list; a test checks that the list stays long.
pub fn bundled() -> impl Iterator<Item = Certificate> {
    webpki_root_certs::TLS_SERVER_ROOT_CERTS
        .iter()
        .filter_map(|der| Certificate::from_der(der).ok())
}

/// Build `system` (a builder that uses the system's certificates); if that
/// fails, build `fallback` instead (a builder restricted to [`bundled`]).
pub fn build_with_fallback(
    system: ClientBuilder,
    fallback: impl FnOnce() -> ClientBuilder,
) -> Result<(Client, CaRoots), reqwest::Error> {
    match system.build() {
        Ok(client) => Ok((client, CaRoots::System)),
        Err(system_error) => {
            let client = fallback().build()?;
            let system_error = system_error_text(&system_error);
            Ok((client, CaRoots::Bundled { system_error }))
        }
    }
}

/// reqwest's own message is just "builder error"; the reason is in the
/// `source()` chain, so join it all into one line for the log.
fn system_error_text(e: &reqwest::Error) -> String {
    let mut text = e.to_string();
    let mut source = std::error::Error::source(e);
    while let Some(s) = source {
        text.push_str(": ");
        text.push_str(&s.to_string());
        source = s.source();
    }
    text
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::notify::target::{TargetPolicy, client_builder};

    fn policy() -> TargetPolicy {
        TargetPolicy::default()
    }

    #[test]
    fn the_bundled_roots_are_mozillas_list() {
        // Mozilla's list holds well over a hundred roots; a handful would mean
        // the certificates failed to parse.
        assert!(bundled().count() > 100);
    }

    #[test]
    fn a_client_builds_from_the_bundled_roots_alone() {
        crate::install_crypto_provider();
        client_builder(policy())
            .tls_certs_only(bundled())
            .build()
            .unwrap();
    }

    #[test]
    fn the_system_certificates_are_used_when_they_load() {
        crate::install_crypto_provider();
        let (_client, roots) = build_with_fallback(client_builder(policy()), || {
            panic!("the fallback must not be built when the system builder works")
        })
        .unwrap();
        assert!(matches!(roots, CaRoots::System), "{roots:?}");
    }

    #[test]
    fn the_bundled_roots_are_used_when_the_system_builder_fails() {
        crate::install_crypto_provider();
        // A builder reqwest refuses, standing in for a host without CA
        // certificates (which this machine may not be): without
        // `tls_certs_only`, turning off hostname checks is an error.
        let failing = client_builder(policy()).tls_danger_accept_invalid_hostnames(true);
        let (_client, roots) = build_with_fallback(failing, || {
            client_builder(policy()).tls_certs_only(bundled())
        })
        .unwrap();
        let CaRoots::Bundled { system_error } = roots else {
            panic!("expected the bundled roots, got {roots:?}");
        };
        assert!(system_error.contains("hostname"), "{system_error}");
    }

    #[test]
    fn an_error_is_returned_when_both_builders_fail() {
        crate::install_crypto_provider();
        let failing = || client_builder(policy()).tls_danger_accept_invalid_hostnames(true);
        assert!(build_with_fallback(failing(), failing).is_err());
    }
}
