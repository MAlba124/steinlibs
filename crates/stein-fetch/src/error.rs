//! What can go wrong on the way to a response.

use core::fmt;

/// A fetch that did not produce a body.
///
/// One type across every layer, because a caller asking for a URL cares that
/// it failed and roughly why, not which of six crates noticed. The variants
/// are the distinctions a caller can actually act on: retry, try another
/// server, give up, or fix the input.
#[derive(Debug)]
pub enum FetchError {
    /// The URL could not be read.
    Url(stein_url::UrlError),
    /// The DNS reply was malformed.
    Dns(stein_dns::DnsError),
    /// A reply arrived that did not answer the question asked. Either a forged
    /// packet or a very confused server; in both cases the answer is not
    /// usable.
    DnsMismatch,
    /// The answer did not fit in a datagram and no address came with it.
    DnsTruncated,
    /// The server refused or failed. Another server may do better.
    DnsRefused(stein_dns::Rcode),
    /// The name does not exist.
    NoSuchHost,
    /// The name exists but has no address.
    NoAddress,
    /// The kernel refused, or the connection did.
    Io(stein_io::IoError),
    /// The TLS session failed. Carries the reason, because a rejected
    /// certificate and a version mismatch call for very different responses.
    Tls(stein_tls::TlsError),
    /// The peer spoke bad HTTP.
    Http(stein_http::h1::Error),
    /// The response body was not valid for its `Content-Encoding`.
    Encoding(stein_flate::FlateError),
    /// More redirects than the limit allows, which is how a redirect loop ends.
    TooManyRedirects,
    /// A redirect with no usable `Location`.
    BadRedirect,
    /// A redirect to a scheme this cannot fetch.
    BadScheme,
    /// The response was larger than the caller allowed for.
    TooLarge,
    /// Nothing happened in time.
    TimedOut,
    /// The peer closed before the response was complete. Distinct from a clean
    /// end, because a truncated body that looks complete is how a cut
    /// connection becomes silent data loss.
    Truncated,
    /// More work was asked for than the engine was sized to hold.
    Busy,
}

impl fmt::Display for FetchError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Url(e) => write!(f, "the url is not usable: {e}"),
            Self::Dns(e) => write!(f, "the dns reply was malformed: {e:?}"),
            Self::DnsMismatch => write!(f, "a dns reply answered a different question"),
            Self::DnsTruncated => write!(f, "the dns reply did not fit and held no address"),
            Self::DnsRefused(r) => write!(f, "the resolver would not answer: {r:?}"),
            Self::NoSuchHost => write!(f, "no such host"),
            Self::NoAddress => write!(f, "the host has no address"),
            Self::Io(e) => write!(f, "{e}"),
            Self::Tls(e) => write!(f, "{e}"),
            Self::Http(e) => write!(f, "the server spoke bad http: {e:?}"),
            Self::Encoding(e) => write!(f, "the body was not valid for its encoding: {e:?}"),
            Self::TooManyRedirects => write!(f, "too many redirects"),
            Self::BadRedirect => write!(f, "a redirect with no usable location"),
            Self::BadScheme => write!(f, "a redirect to a scheme this cannot fetch"),
            Self::TooLarge => write!(f, "the response is larger than allowed"),
            Self::TimedOut => write!(f, "timed out"),
            Self::Truncated => write!(f, "the peer closed before the response was complete"),
            Self::Busy => write!(f, "no free slot for another fetch"),
        }
    }
}

impl std::error::Error for FetchError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Io(e) => Some(e),
            Self::Tls(e) => Some(e),
            Self::Url(e) => Some(e),
            _ => None,
        }
    }
}

impl From<stein_io::IoError> for FetchError {
    fn from(e: stein_io::IoError) -> FetchError {
        FetchError::Io(e)
    }
}

impl From<stein_tls::TlsError> for FetchError {
    fn from(e: stein_tls::TlsError) -> FetchError {
        FetchError::Tls(e)
    }
}
