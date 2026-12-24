//! Translate request authority and hop-specific fields at the proxy boundary.

use axum::{
    extract::Request,
    http::{HeaderMap, HeaderName, HeaderValue, Uri, Version, header},
};
use locald_core::DomainName;

pub(super) fn strip_connection_headers(headers: &mut HeaderMap) {
    // Connection options may span several field lines. Parse the tokens as
    // bytes so one malformed option cannot hide another valid field name.
    let connection_options: Vec<_> = headers
        .get_all(header::CONNECTION)
        .iter()
        .flat_map(|value| value.as_bytes().split(|byte| *byte == b','))
        .filter_map(|token| HeaderName::from_bytes(token.trim_ascii()).ok())
        .collect();
    for name in connection_options {
        headers.remove(name);
    }
    for name in [
        "connection",
        "keep-alive",
        "proxy-connection",
        "transfer-encoding",
        "upgrade",
        "te",
    ] {
        headers.remove(name);
    }
}

fn coalesce_cookie_headers(headers: &mut HeaderMap) {
    // RFC 9113 §8.2.3 permits HTTP/2 senders to split Cookie fields across
    // multiple header lines; HTTP/1.1 expects a single "; "-joined Cookie field.
    let mut cookies = headers.get_all(header::COOKIE).iter();
    let Some(first) = cookies.next() else {
        return;
    };
    let Some(second) = cookies.next() else {
        return;
    };
    let mut joined = Vec::new();
    joined.extend_from_slice(first.as_bytes());
    joined.extend_from_slice(b"; ");
    joined.extend_from_slice(second.as_bytes());
    for cookie in cookies {
        joined.extend_from_slice(b"; ");
        joined.extend_from_slice(cookie.as_bytes());
    }
    if let Ok(value) = HeaderValue::from_bytes(&joined) {
        headers.insert(header::COOKIE, value);
    }
}

pub(super) fn prepare_upstream_request(req: &mut Request, uri: Uri) {
    if req.version() == Version::HTTP_2 {
        // TE: trailers describes the downstream hop.
        req.headers_mut().remove(header::TE);
        coalesce_cookie_headers(req.headers_mut());
    }
    *req.version_mut() = Version::HTTP_11;
    *req.uri_mut() = uri;
}

fn parse_authority(value: &str, default_port: u16) -> Result<(DomainName, u16), String> {
    let (host, port) = match value.split_once(':') {
        Some((host, port)) => {
            if !port.bytes().all(|byte| byte.is_ascii_digit()) {
                return Err("Invalid port in request authority".to_owned());
            }
            let port = port
                .parse::<u16>()
                .map_err(|_| "Invalid port in request authority")?;
            (host, port)
        }
        None => (value, default_port),
    };
    Ok((host.parse::<DomainName>().map_err(|e| e.to_string())?, port))
}

pub(super) fn request_host(req: &mut Request, is_secure: bool) -> Result<DomainName, String> {
    let port = if is_secure { 443 } else { 80 };
    let mut hosts = req.headers().get_all(header::HOST).iter();
    let host = hosts
        .next()
        .map(|value| parse_authority(value.to_str().map_err(|_| "Invalid Host header")?, port))
        .transpose()?;
    if hosts.next().is_some() {
        return Err("Multiple Host headers".to_owned());
    }
    if let Some(authority) = req.uri().authority() {
        let target = parse_authority(authority.as_str(), port)?;
        if host.is_some_and(|host| host != target) {
            return Err("Host header and request authority disagree".to_owned());
        }
        let value = HeaderValue::from_str(authority.as_str()).map_err(|_| "Invalid authority")?;
        req.headers_mut().insert(header::HOST, value);
        Ok(target.0)
    } else {
        host.map(|(domain, _)| domain)
            .ok_or_else(|| "Missing request authority".to_owned())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn authority_and_host_must_identify_one_origin() {
        for (uri, hosts) in [
            ("/", vec![]),
            ("/", vec!["app.localhost", "app.localhost"]),
            ("/", vec!["app.localhost:invalid"]),
            ("https://user@app.localhost/", vec![]),
            ("https://app.localhost/", vec!["other.localhost"]),
            ("https://app.localhost:8443/", vec!["app.localhost"]),
        ] {
            let mut builder = Request::builder().uri(uri);
            for host in hosts {
                builder = builder.header(header::HOST, host);
            }
            let mut req = builder.body(axum::body::Body::empty()).unwrap();
            assert!(request_host(&mut req, true).is_err(), "{uri}");
        }

        let mut req = Request::builder()
            .uri("https://App.Localhost.:443/")
            .header(header::HOST, "app.localhost")
            .body(axum::body::Body::empty())
            .unwrap();
        assert_eq!(
            request_host(&mut req, true).unwrap().as_str(),
            "app.localhost"
        );
        assert_eq!(req.headers()[header::HOST], "App.Localhost.:443");
    }

    #[test]
    fn upstream_request_keeps_the_public_authority_when_retargeted() {
        let mut req = Request::builder()
            .version(Version::HTTP_2)
            .uri("https://app.localhost:8443/watch")
            .header(header::TE, "trailers")
            .body(axum::body::Body::empty())
            .unwrap();
        request_host(&mut req, true).unwrap();
        prepare_upstream_request(&mut req, Uri::from_static("http://localhost:3000/watch"));
        assert_eq!(req.version(), Version::HTTP_11);
        assert_eq!(req.headers()[header::HOST], "app.localhost:8443");
        assert!(!req.headers().contains_key(header::TE));
    }

    #[test]
    fn http2_split_cookie_headers_are_coalesced_for_http11_upstreams() {
        let mut req = Request::builder()
            .version(Version::HTTP_2)
            .uri("https://app.localhost/profile")
            .header(header::COOKIE, "session=abc")
            .header(header::COOKIE, "theme=dark")
            .header(header::COOKIE, "tz=utc")
            .body(axum::body::Body::empty())
            .unwrap();
        prepare_upstream_request(&mut req, Uri::from_static("http://localhost:3000/profile"));
        let cookies: Vec<_> = req.headers().get_all(header::COOKIE).iter().collect();
        assert_eq!(
            cookies,
            vec![&HeaderValue::from_static("session=abc; theme=dark; tz=utc")]
        );
    }

    #[test]
    fn all_connection_options_are_removed_across_field_lines() {
        let mut headers = HeaderMap::new();
        headers.append(
            header::CONNECTION,
            HeaderValue::from_static("keep-alive, X-One"),
        );
        headers.append(header::CONNECTION, HeaderValue::from_static("X-Two"));
        for name in [
            "keep-alive",
            "proxy-connection",
            "upgrade",
            "transfer-encoding",
            "te",
            "x-one",
            "x-two",
            "x-end-to-end",
        ] {
            headers.insert(name, HeaderValue::from_static("value"));
        }
        strip_connection_headers(&mut headers);
        assert_eq!(headers.len(), 1);
        assert!(headers.contains_key("x-end-to-end"));
    }
}
