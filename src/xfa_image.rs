//! Optional [ImageProvider] implementations for XFA `<image href>` sources.
//!
//! The writer's default provider only embeds the template's inline bytes: it
//! never reads a file and never opens a socket.  An embedder that owns the
//! document store (a native host with a cache) or a JS runtime (wasm) can pass
//! one of these providers to [crate::xfa_pages::write_xfa_pages_with_provider]:
//!
//! * [CallbackImageProvider] hands the raw `href` string to a host closure.
//!   This is the wasm path: the closure forwards the reference to JavaScript
//!   without this crate depending on `wasm-bindgen`.
//! * [ReqwestImageProvider] is a native-only, opt-in `http`/`https` fetch,
//!   compiled only with the `image-http-reqwest` feature.
//!
//! Both providers keep the writer's invariants: inline content always wins
//! (the callback is never called for it), only `Href` sources reach the host,
//! and an unsupported absolute scheme (`file:`, `ftp:`, `data:`, ...) is an
//! error instead of something the host is tricked into resolving.

#[cfg(all(feature = "image-http-reqwest", not(target_arch = "wasm32")))]
use std::io::Read;
use std::sync::Arc;

use torcular_xfa::layout::XfaImageSource;

use crate::xfa_pages::ImageProvider;

/// Absolute scheme of an `href`, or `None` for a relative reference.
///
/// Follows RFC 3986 §3.1: `ALPHA *( ALPHA / DIGIT / "+" / "-" / "." ) ":"`.
/// XFA image references are usually plain names (`patient.png`) that the host
/// resolves against its own base, which is why a missing scheme is not an
/// error here.
pub fn href_scheme(href: &str) -> Option<&str> {
    let (scheme, _) = href.split_once(':')?;
    let mut chars = scheme.chars();
    let first = chars.next()?;
    if !first.is_ascii_alphabetic() {
        return None;
    }
    if !chars.all(|c| c.is_ascii_alphanumeric() || matches!(c, '+' | '-' | '.')) {
        return None;
    }
    // A single letter is a Windows drive letter ("C:\pic.jpg"), not a scheme.
    if scheme.len() == 1 {
        return None;
    }
    Some(scheme)
}

/// Scheme comparison is case-insensitive (RFC 3986 §3.1).
fn is_http_scheme(scheme: &str) -> bool {
    scheme.eq_ignore_ascii_case("http") || scheme.eq_ignore_ascii_case("https")
}

/// Rejects explicit non-`http(s)` schemes before a host callback sees them.
fn guard_href(href: &str) -> Result<(), String> {
    match href_scheme(href) {
        None => Ok(()),
        Some(scheme) if is_http_scheme(scheme) => Ok(()),
        Some(scheme) => Err(format!(
            "image href {href:?} uses the {scheme:?} scheme; only http/https or a relative \
             reference is allowed; image skipped"
        )),
    }
}

/// Resolves href sources through a host callback `&str -> bytes`.
///
/// Used by wasm builds to forward the reference to JavaScript, and by native
/// hosts that resolve names against their own store.  The callback runs for
/// every href (relative references included); inline content never reaches it.
#[derive(Clone, Copy, Debug, Default)]
pub struct CallbackImageProvider<F> {
    callback: F,
}

impl<F> CallbackImageProvider<F> {
    pub fn new(callback: F) -> Self {
        Self { callback }
    }
}

impl<F> ImageProvider for CallbackImageProvider<F>
where
    F: Fn(&str) -> Result<Vec<u8>, String>,
{
    fn resolve(&self, source: &XfaImageSource) -> Result<Arc<Vec<u8>>, String> {
        match source {
            // Inline template bytes always win; the host is never consulted.
            XfaImageSource::Inline(data) => Ok(Arc::clone(data)),
            XfaImageSource::Href(href) => {
                guard_href(href)?;
                (self.callback)(href).map(Arc::new)
            }
        }
    }
}

/// Native `http`/`https` image fetch, compiled only with the
/// `image-http-reqwest` feature (off by default: no reqwest code is built and
/// no network client is linked).
///
/// Security limits are part of the type rather than the caller's discipline:
/// only absolute `http`/`https` URLs are accepted, redirects are followed only
/// while they stay on those schemes (a `file:` or `ftp:` hop fails the
/// request), the body is capped at [Self::max_bytes], and the whole request has
/// a timeout.
#[cfg(all(feature = "image-http-reqwest", not(target_arch = "wasm32")))]
pub struct ReqwestImageProvider {
    client: reqwest::blocking::Client,
    max_bytes: u64,
}

#[cfg(all(feature = "image-http-reqwest", not(target_arch = "wasm32")))]
impl ReqwestImageProvider {
    /// Default per-request timeout.
    pub const DEFAULT_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(10);
    /// Default body cap (16 MiB).
    pub const DEFAULT_MAX_BYTES: u64 = 16 * 1024 * 1024;

    /// Builds a provider with [Self::DEFAULT_TIMEOUT] and
    /// [Self::DEFAULT_MAX_BYTES].
    pub fn new() -> Result<Self, String> {
        Self::with_limits(Self::DEFAULT_TIMEOUT, Self::DEFAULT_MAX_BYTES)
    }

    /// Builds a provider with an explicit timeout and body cap.
    pub fn with_limits(timeout: std::time::Duration, max_bytes: u64) -> Result<Self, String> {
        let client = reqwest::blocking::Client::builder()
            .timeout(timeout)
            // Follow http(s) hops only; anything else fails with a message that
            // names the scheme instead of silently loading a local file.
            .redirect(reqwest::redirect::Policy::custom(|attempt| {
                let scheme = attempt.url().scheme().to_string();
                if !is_http_scheme(&scheme) {
                    let message = format!("redirect to non-http(s) scheme {scheme:?} refused");
                    attempt.error(message)
                } else if attempt.previous().len() >= 5 {
                    attempt.stop()
                } else {
                    attempt.follow()
                }
            }))
            .build()
            .map_err(|error| format!("cannot build image HTTP client: {error}"))?;
        Ok(Self { client, max_bytes })
    }

    pub fn max_bytes(&self) -> u64 {
        self.max_bytes
    }
}

#[cfg(all(feature = "image-http-reqwest", not(target_arch = "wasm32")))]
impl ImageProvider for ReqwestImageProvider {
    fn resolve(&self, source: &XfaImageSource) -> Result<Arc<Vec<u8>>, String> {
        let href = match source {
            XfaImageSource::Inline(data) => return Ok(Arc::clone(data)),
            XfaImageSource::Href(href) => href,
        };
        let Some(scheme) = href_scheme(href) else {
            return Err(format!(
                "image href {href:?} is a relative reference; the HTTP provider needs an \
                 absolute http(s) URL; image skipped"
            ));
        };
        if !is_http_scheme(scheme) {
            return Err(format!(
                "image href {href:?} uses the {scheme:?} scheme; only http/https is allowed; \
                 image skipped"
            ));
        }
        let response =
            self.client.get(href).send().map_err(|error| {
                format!("image href {href:?} fetch failed: {error}; image skipped")
            })?;
        let status = response.status();
        if !status.is_success() {
            return Err(format!(
                "image href {href:?} returned HTTP {status}; image skipped"
            ));
        }
        if let Some(length) = response.content_length() {
            if length > self.max_bytes {
                return Err(format!(
                    "image href {href:?} is {length} bytes, over the {} byte limit; image skipped",
                    self.max_bytes
                ));
            }
        }
        // Read one byte past the cap so a lying Content-Length is still caught.
        let mut data = Vec::new();
        let mut reader = response.take(self.max_bytes + 1);
        reader.read_to_end(&mut data).map_err(|error| {
            format!("image href {href:?} body read failed: {error}; image skipped")
        })?;
        if data.len() as u64 > self.max_bytes {
            return Err(format!(
                "image href {href:?} exceeds the {} byte limit; image skipped",
                self.max_bytes
            ));
        }
        Ok(Arc::new(data))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    fn href(value: &str) -> XfaImageSource {
        XfaImageSource::Href(value.to_string())
    }

    #[test]
    fn href_scheme_follows_rfc3986() {
        assert_eq!(href_scheme("http://example.test/a.jpg"), Some("http"));
        assert_eq!(href_scheme("HTTPS://example.test/a.jpg"), Some("HTTPS"));
        assert_eq!(href_scheme("file:///etc/passwd"), Some("file"));
        // Relative references: the host resolves them against its own base.
        assert_eq!(href_scheme("patient.png"), None);
        assert_eq!(href_scheme("../images/a.jpg"), None);
        assert_eq!(href_scheme("a/b:c"), None);
        // A Windows drive letter is not a scheme.
        assert_eq!(href_scheme("C:\\pic.jpg"), None);
        // Single letters are treated as drives, not schemes.
        assert_eq!(href_scheme("x:y"), None);
        assert_eq!(href_scheme("://broken"), None);
    }

    #[test]
    fn inline_bytes_never_reach_the_callback() {
        let calls = Arc::new(AtomicUsize::new(0));
        let seen = Arc::clone(&calls);
        let provider = CallbackImageProvider::new(move |_: &str| {
            seen.fetch_add(1, Ordering::SeqCst);
            Err("callback must not run for inline content".to_string())
        });
        let data = Arc::new(vec![0xFF, 0xD8, 0xFF, 0xE0]);
        let resolved = provider
            .resolve(&XfaImageSource::Inline(Arc::clone(&data)))
            .expect("inline resolves without the host");
        assert_eq!(resolved.as_slice(), &[0xFF, 0xD8, 0xFF, 0xE0]);
        assert_eq!(calls.load(Ordering::SeqCst), 0);
    }

    #[test]
    fn callback_receives_relative_and_http_hrefs_verbatim() {
        let provider = CallbackImageProvider::new(|href: &str| Ok(href.as_bytes().to_vec()));
        for value in [
            "patient.png",
            "../images/a.jpg",
            "http://example.test/a.jpg",
            "HTTPS://example.test/a.jpg",
        ] {
            let resolved = provider.resolve(&href(value)).expect("href resolves");
            assert_eq!(resolved.as_slice(), value.as_bytes(), "{value}");
        }
    }

    #[test]
    fn callback_is_not_asked_to_resolve_unsupported_schemes() {
        let provider = CallbackImageProvider::new(|_: &str| -> Result<Vec<u8>, String> {
            panic!("callback ran for an unsupported scheme")
        });
        for value in [
            "file:///etc/passwd",
            "ftp://example.test/a.jpg",
            "data:image/jpeg;base64,AAAA",
            "jar:file:/x.zip!/a.jpg",
        ] {
            let error = provider.resolve(&href(value)).expect_err("scheme rejected");
            assert!(error.contains("scheme"), "{value}: {error}");
            assert!(error.contains("image skipped"), "{value}: {error}");
        }
    }

    #[test]
    fn callback_errors_are_forwarded() {
        let provider =
            CallbackImageProvider::new(|_: &str| Err("host has no such image".to_string()));
        let error = provider.resolve(&href("missing.png")).expect_err("error");
        assert_eq!(error, "host has no such image");
    }

    #[cfg(all(feature = "image-http-reqwest", not(target_arch = "wasm32")))]
    #[test]
    fn reqwest_provider_rejects_relative_and_non_http_before_any_request() {
        let provider = ReqwestImageProvider::new().expect("client");
        assert_eq!(
            provider.max_bytes(),
            ReqwestImageProvider::DEFAULT_MAX_BYTES
        );
        let error = provider
            .resolve(&href("patient.png"))
            .expect_err("relative");
        assert!(error.contains("absolute http(s) URL"), "{error}");
        for value in ["file:///etc/passwd", "ftp://example.test/a.jpg"] {
            let error = provider.resolve(&href(value)).expect_err("scheme");
            assert!(error.contains("only http/https"), "{value}: {error}");
        }
        // Inline still wins: the HTTP provider never bypasses the template.
        let inline = Arc::new(vec![1, 2, 3]);
        let resolved = provider
            .resolve(&XfaImageSource::Inline(Arc::clone(&inline)))
            .expect("inline");
        assert_eq!(resolved.as_slice(), &[1, 2, 3]);
    }
}
