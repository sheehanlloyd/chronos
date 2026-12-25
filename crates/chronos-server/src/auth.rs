//! Who may talk to the server.
//!
//! Binding to loopback keeps other machines out, but not other web pages:
//! any site open in the user's browser can send requests to
//! `http://127.0.0.1:<port>`. Three checks close that door.
//!
//! 1. **Session token.** A random token is created for every launch and
//!    printed as part of the URL to open. Every `/api/*` request must send
//!    it in the `X-Chronos-Token` header (the WebSocket handshake, which
//!    cannot carry custom headers from a browser, may use `?token=`). A page
//!    on another site cannot read the token, and cannot attach the header
//!    without a CORS preflight that this server never approves.
//! 2. **Host.** The `Host` header must name this server by loopback address
//!    and port. A DNS-rebinding page reaches us under its own host name and
//!    is turned away.
//! 3. **Origin.** When a request carries an `Origin` header it must be this
//!    server's own origin.
//!
//! The token is never put in a cookie, so the browser never attaches it on
//! its own.

use axum::http::{header, HeaderMap, HeaderName};

use crate::types::{CommandError, ErrorCode};

/// Request header that carries the session token.
pub const TOKEN_HEADER: &str = "x-chronos-token";

/// Number of random bytes in a token (hex-encoded to twice this length).
const TOKEN_BYTES: usize = 32;

/// The access policy of one server launch.
#[derive(Debug)]
pub(crate) struct Access {
    token: String,
    port: u16,
}

impl Access {
    /// Create the policy for a server bound to `port`, with a fresh token
    /// from the operating system's random source.
    pub(crate) fn new(port: u16) -> Result<Self, String> {
        let mut bytes = [0u8; TOKEN_BYTES];
        getrandom::fill(&mut bytes).map_err(|e| e.to_string())?;
        let token = bytes.iter().map(|b| format!("{b:02x}")).collect();
        Ok(Self { token, port })
    }

    #[cfg(test)]
    fn with_token(port: u16, token: &str) -> Self {
        Self {
            token: token.to_owned(),
            port,
        }
    }

    pub(crate) fn token(&self) -> &str {
        &self.token
    }

    /// The host names (with port) this server answers to.
    fn hosts(&self) -> [String; 2] {
        [
            format!("127.0.0.1:{}", self.port),
            format!("localhost:{}", self.port),
        ]
    }

    /// `Host` must be `127.0.0.1:<port>` or `localhost:<port>`. The port may
    /// be left off only when the server is on port 80, where browsers omit
    /// it.
    pub(crate) fn check_host(&self, headers: &HeaderMap) -> Result<(), CommandError> {
        let denied = || {
            CommandError::new(
                ErrorCode::Forbidden,
                "this server only answers to its own loopback address",
            )
        };
        let host = header_str(headers, &header::HOST)
            .ok_or_else(denied)?
            .to_ascii_lowercase();
        let known = self.hosts().contains(&host)
            || (self.port == 80 && (host == "127.0.0.1" || host == "localhost"));
        if known {
            Ok(())
        } else {
            Err(denied())
        }
    }

    /// When present, `Origin` must be the origin the request itself was
    /// addressed to (`http://` + `Host`). Call after [`Access::check_host`].
    pub(crate) fn check_origin(&self, headers: &HeaderMap) -> Result<(), CommandError> {
        let Some(origin) = headers.get(header::ORIGIN) else {
            return Ok(());
        };
        let denied = || {
            CommandError::new(
                ErrorCode::Forbidden,
                "requests from other origins are not allowed",
            )
        };
        let origin = origin.to_str().map_err(|_| denied())?.to_ascii_lowercase();
        let host = header_str(headers, &header::HOST)
            .ok_or_else(denied)?
            .to_ascii_lowercase();
        if origin == format!("http://{host}") {
            Ok(())
        } else {
            Err(denied())
        }
    }

    /// The token must be in the `X-Chronos-Token` header or, when `query` is
    /// given (the WebSocket route only), in its `token` parameter.
    pub(crate) fn check_token(
        &self,
        headers: &HeaderMap,
        query: Option<&str>,
    ) -> Result<(), CommandError> {
        let from_header = header_str(headers, &HeaderName::from_static(TOKEN_HEADER));
        let from_query =
            query.and_then(|q| q.split('&').find_map(|pair| pair.strip_prefix("token=")));
        match from_header.or(from_query) {
            Some(given) if constant_time_eq(given.as_bytes(), self.token.as_bytes()) => Ok(()),
            Some(_) => Err(CommandError::new(
                ErrorCode::Unauthorized,
                "wrong session token; open the URL printed when chronos started",
            )),
            None => Err(CommandError::new(
                ErrorCode::Unauthorized,
                "missing session token; open the URL printed when chronos started",
            )),
        }
    }

    /// Content-Security-Policy for every response: same-origin assets only,
    /// plus the WebSocket back to this server.
    pub(crate) fn content_security_policy(&self) -> String {
        let [ip, name] = self.hosts();
        format!(
            "default-src 'self'; img-src 'self' data:; \
             connect-src 'self' ws://{ip} ws://{name}; \
             frame-ancestors 'none'; base-uri 'none'; form-action 'none'"
        )
    }
}

fn header_str<'a>(headers: &'a HeaderMap, name: &HeaderName) -> Option<&'a str> {
    headers.get(name).and_then(|v| v.to_str().ok())
}

/// Compare two byte strings without stopping at the first difference, so the
/// time taken does not reveal how much of a guess was right. (The length is
/// not secret: every token has the same length.)
fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for (x, y) in a.iter().zip(b) {
        diff |= x ^ y;
    }
    std::hint::black_box(diff) == 0
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::http::HeaderValue;

    fn headers(pairs: &[(&str, &str)]) -> HeaderMap {
        let mut map = HeaderMap::new();
        for (name, value) in pairs {
            map.insert(
                HeaderName::from_bytes(name.as_bytes()).unwrap(),
                HeaderValue::from_str(value).unwrap(),
            );
        }
        map
    }

    fn access() -> Access {
        Access::with_token(4000, "s3cret")
    }

    #[test]
    fn tokens_are_long_random_and_different_every_time() {
        let a = Access::new(1).unwrap();
        let b = Access::new(1).unwrap();
        assert_eq!(a.token().len(), 2 * TOKEN_BYTES);
        assert!(a.token().bytes().all(|c| c.is_ascii_hexdigit()));
        assert_ne!(a.token(), b.token());
    }

    #[test]
    fn host_must_be_this_servers_loopback_name_and_port() {
        let a = access();
        for good in ["127.0.0.1:4000", "localhost:4000", "LOCALHOST:4000"] {
            assert!(a.check_host(&headers(&[("host", good)])).is_ok(), "{good}");
        }
        for bad in [
            "127.0.0.1",
            "127.0.0.1:4001",
            "localhost",
            "evil.example:4000",
            "127.0.0.1.evil.example:4000",
            "127.0.0.1:4000.evil.example",
            "[::1]:4000",
            "0.0.0.0:4000",
            "",
        ] {
            let err = a.check_host(&headers(&[("host", bad)])).unwrap_err();
            assert_eq!(err.code, ErrorCode::Forbidden, "{bad}");
        }
        assert!(a.check_host(&HeaderMap::new()).is_err());
        // Port 80 is the one case where a browser leaves the port off.
        let on_80 = Access::with_token(80, "t");
        assert!(on_80.check_host(&headers(&[("host", "localhost")])).is_ok());
        assert!(on_80
            .check_host(&headers(&[("host", "evil.example")]))
            .is_err());
    }

    #[test]
    fn origin_when_present_must_be_our_own() {
        let a = access();
        let host = ("host", "127.0.0.1:4000");
        assert!(a.check_origin(&headers(&[host])).is_ok());
        assert!(a
            .check_origin(&headers(&[host, ("origin", "http://127.0.0.1:4000")]))
            .is_ok());
        for bad in [
            "http://evil.example",
            "https://127.0.0.1:4000",
            "http://127.0.0.1:4001",
            "http://localhost:4000", // a different origin than the Host used
            "http://127.0.0.1:4000.evil.example",
            "null",
            "",
        ] {
            let err = a
                .check_origin(&headers(&[host, ("origin", bad)]))
                .unwrap_err();
            assert_eq!(err.code, ErrorCode::Forbidden, "{bad}");
        }
    }

    #[test]
    fn token_is_required_and_compared_exactly() {
        let a = access();
        assert!(a
            .check_token(&headers(&[(TOKEN_HEADER, "s3cret")]), None)
            .is_ok());
        for bad in ["", "s3cre", "s3cret ", "S3CRET", "s3cretx", "xxxxxx"] {
            let err = a
                .check_token(&headers(&[(TOKEN_HEADER, bad)]), None)
                .unwrap_err();
            assert_eq!(err.code, ErrorCode::Unauthorized, "{bad:?}");
        }
        let err = a.check_token(&HeaderMap::new(), None).unwrap_err();
        assert_eq!(err.code, ErrorCode::Unauthorized);
    }

    #[test]
    fn query_token_counts_only_where_the_caller_allows_it() {
        let a = access();
        let none = HeaderMap::new();
        assert!(a.check_token(&none, Some("token=s3cret")).is_ok());
        assert!(a.check_token(&none, Some("x=1&token=s3cret")).is_ok());
        assert!(a.check_token(&none, Some("token=wrong")).is_err());
        assert!(a.check_token(&none, Some("nottoken=s3cret")).is_err());
        assert!(a.check_token(&none, Some("")).is_err());
        // Without a query to look at (every route but the WebSocket) a
        // token in the URL is simply not seen.
        assert!(a.check_token(&none, None).is_err());
    }

    #[test]
    fn constant_time_eq_agrees_with_plain_equality() {
        assert!(constant_time_eq(b"", b""));
        assert!(constant_time_eq(b"abc", b"abc"));
        assert!(!constant_time_eq(b"abc", b"abd"));
        assert!(!constant_time_eq(b"abc", b"ab"));
        assert!(!constant_time_eq(b"ab", b"abc"));
    }
}
