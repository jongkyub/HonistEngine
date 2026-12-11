//! Web addresses the engine trusts: its own public origin, which the wallet proof's message names,
//! and an app's webhook URL. Both are `https://`, or `http://` to a loopback host, which never
//! leaves the machine.

use std::fmt;

use url::{Host, Url};

const HTTPS: &str = "https";
const HTTP: &str = "http";
/// The one host name that names the loopback interface by name.
const LOCALHOST: &str = "localhost";

/// Whether `url` is `https://`, or `http://` to a loopback host: 127.0.0.0/8, `[::1]`, or
/// `localhost`.
pub fn https_or_loopback(url: &Url) -> bool {
    match url.scheme() {
        HTTPS => url.host().is_some(),
        HTTP => match url.host() {
            Some(Host::Ipv4(ip)) => ip.is_loopback(),
            Some(Host::Ipv6(ip)) => ip.is_loopback(),
            Some(Host::Domain(name)) => name.eq_ignore_ascii_case(LOCALHOST),
            None => false,
        },
        _ => false,
    }
}

/// The scheme, host, and port the engine's public pages are served at, such as
/// `https://pay.example.com`. It has no user name, password, path, query, or fragment.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PublicOrigin(
    /// `scheme://host[:port]`, the port only when it is not the scheme's default.
    String,
);

#[derive(Debug, thiserror::Error, PartialEq, Eq)]
pub enum OriginError {
    #[error("the public origin is not a URL")]
    NotAUrl,
    #[error("the public origin must be https://, or http:// to a loopback host")]
    NotHttps,
    #[error("the public origin must be a scheme, a host, and a port, with nothing else")]
    NotAnOrigin,
}

impl PublicOrigin {
    pub fn parse(text: &str) -> Result<Self, OriginError> {
        let url = Url::parse(text).map_err(|_| OriginError::NotAUrl)?;
        if !https_or_loopback(&url) {
            return Err(OriginError::NotHttps);
        }
        let bare = url.username().is_empty()
            && url.password().is_none()
            && url.path() == "/"
            && url.query().is_none()
            && url.fragment().is_none();
        let host = url
            .host_str()
            .filter(|_| bare)
            .ok_or(OriginError::NotAnOrigin)?;
        let authority = match url.port() {
            Some(port) => format!("{host}:{port}"),
            None => host.to_owned(),
        };
        Ok(Self(format!("{}://{authority}", url.scheme())))
    }

    /// The address of `path` under this origin. `path` starts with `/`.
    pub fn join(&self, path: &str) -> String {
        format!("{}{path}", self.0)
    }
}

impl fmt::Display for PublicOrigin {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}
