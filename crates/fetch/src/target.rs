use url::{Host, Url};

use crate::{ConfigError, FetchError, MAX_URL_BYTES};

/// The lower-case ASCII form of an allowlist entry.
pub(crate) fn allowed_name(entry: &str) -> Result<String, ConfigError> {
    let refused = || ConfigError::Host(entry.to_owned());
    match Host::parse(entry) {
        Ok(Host::Domain(domain)) => {
            let name = without_dot(&domain);
            if name.is_empty() || name.ends_with('.') || name.contains('*') {
                return Err(refused());
            }
            Ok(name.to_owned())
        }
        _ => Err(refused()),
    }
}

fn without_dot(name: &str) -> &str {
    name.strip_suffix('.').unwrap_or(name)
}

pub(crate) fn parse(url: &str) -> Result<Url, FetchError> {
    if url.len() > MAX_URL_BYTES {
        return Err(FetchError::UrlTooLong);
    }
    Url::parse(url).map_err(|_| FetchError::InvalidUrl)
}

/// Checks everything that needs no network and rewrites the URL to the form that is requested.
pub(crate) fn admit(mut url: Url) -> Result<(Url, String), FetchError> {
    if url.as_str().len() > MAX_URL_BYTES {
        return Err(FetchError::UrlTooLong);
    }
    if url.scheme() != "https" {
        return Err(FetchError::Scheme(url.scheme().to_owned()));
    }
    if !url.username().is_empty() || url.password().is_some() {
        return Err(FetchError::UserInfo);
    }
    if let Some(port) = url.port() {
        return Err(FetchError::Port(port));
    }
    let name = match url.host() {
        Some(Host::Domain(domain)) => without_dot(domain).to_owned(),
        Some(_) => return Err(FetchError::IpLiteral),
        None => return Err(FetchError::InvalidUrl),
    };
    url.set_host(Some(&name))
        .map_err(|_| FetchError::InvalidUrl)?;
    url.set_fragment(None);
    Ok((url, name))
}
