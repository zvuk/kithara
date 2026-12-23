use std::fmt;

use kithara_net::NetError;
use url::{Host, Url};

/// URL origin for logs. Omits path, userinfo, query, and fragment.
pub struct RedactedUrl<'a>(&'a Url);

impl<'a> RedactedUrl<'a> {
    /// Borrow a URL for redacted display.
    #[must_use]
    pub const fn new(url: &'a Url) -> Self {
        Self(url)
    }
}

impl fmt::Display for RedactedUrl<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}:", self.0.scheme())?;
        if let Some(host) = self.0.host() {
            f.write_str("//")?;
            match host {
                Host::Domain(domain) => f.write_str(domain)?,
                Host::Ipv4(address) => write!(f, "{address}")?,
                Host::Ipv6(address) => write!(f, "[{address}]")?,
            }
            if let Some(port) = self.0.port() {
                write!(f, ":{port}")?;
            }
        }
        Ok(())
    }
}

/// Error text for logs. Omits URL, body, and backend details.
pub struct RedactedNetError<'a>(&'a NetError);

impl<'a> RedactedNetError<'a> {
    /// Borrow a network error for redacted display.
    #[must_use]
    pub const fn new(error: &'a NetError) -> Self {
        Self(error)
    }
}

impl fmt::Display for RedactedNetError<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self.0 {
            NetError::Status { status, .. } => write!(f, "HTTP {status}"),
            NetError::Timeout => f.write_str("timeout"),
            NetError::Decode(_) => f.write_str("decode error"),
            NetError::RetryExhausted {
                max_retries,
                source,
            } => write!(
                f,
                "request failed after {max_retries} retries: {}",
                Self::new(source)
            ),
            NetError::Cancelled => f.write_str("cancelled"),
            NetError::InvalidContentType(_) => f.write_str("invalid content type"),
            _ => f.write_str("network error"),
        }
    }
}

#[cfg(test)]
mod tests {
    use std::num::NonZeroU16;

    use kithara_test_utils::kithara;

    use super::*;

    #[kithara::test]
    fn display_keeps_origin_only() {
        let url = Url::parse(
            "https://api-user:api-password@keys.example:8443/key/PATHTOK/key.bin?token=secret#part",
        )
        .expect("valid URL");
        let display = RedactedUrl::new(&url).to_string();
        assert_eq!(display, "https://keys.example:8443");
        assert!(!display.contains("PATHTOK"));
        assert!(!display.contains(url.path()));
        assert!(!display.contains("key.bin"));
        assert!(!display.contains("api-user"));
        assert!(!display.contains("api-password"));
        assert!(!display.contains("secret"));
        assert!(!display.contains("part"));
        let ipv6 = Url::parse(
            "https://api-user:api-password@[2001:db8::1]:8443/key/PATHTOK/k.bin?tok=secret#part",
        )
        .expect("valid URL");
        let ipv6_display = RedactedUrl::new(&ipv6).to_string();
        assert_eq!(ipv6_display, "https://[2001:db8::1]:8443");
        assert!(!ipv6_display.contains("PATHTOK"));
        assert!(!ipv6_display.contains(ipv6.path()));
        assert!(!ipv6_display.contains("k.bin"));
    }

    #[kithara::test]
    fn network_error_display_omits_url_body_and_backend_details() {
        let url = Url::parse("https://api-user:api-password@keys.example/key?token=secret")
            .expect("valid URL");
        let status = NetError::Status {
            status: NonZeroU16::new(403).expect("non-zero status"),
            url: Some(Box::new(url.clone())),
            body: Some("secret response".to_string()),
            retry_after_secs: None,
        };
        let network = NetError::Network(
            "request failed for https://keys.example/key?token=secret".to_string(),
        );
        let exhausted = NetError::RetryExhausted {
            max_retries: 3,
            source: Box::new(NetError::Status {
                status: NonZeroU16::new(503).expect("non-zero status"),
                url: Some(Box::new(url)),
                body: Some("secret response".to_string()),
                retry_after_secs: None,
            }),
        };
        assert_eq!(RedactedNetError::new(&status).to_string(), "HTTP 403");
        assert_eq!(RedactedNetError::new(&network).to_string(), "network error");
        assert_eq!(
            RedactedNetError::new(&exhausted).to_string(),
            "request failed after 3 retries: HTTP 503"
        );
    }
}
