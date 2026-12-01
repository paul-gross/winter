//! The blocking HTTP port for service health probes. Only the supplied proxy snapshot is used.

use std::error::Error;
use std::io;
use std::time::Duration;

use reqwest::blocking::Client;
use reqwest::redirect::Policy;
use reqwest::{Proxy, Url};
use winter_workspace_core::{HttpError, HttpGet, Proxies};

/// A request-local client keeps one invocation's proxy settings out of every other invocation.
pub(crate) struct Http;

impl HttpGet for Http {
    fn get(&self, url: &str, timeout: Duration, proxies: &Proxies) -> Result<u16, HttpError> {
        let url = Url::parse(url).map_err(|error| HttpError::Connect(error.to_string()))?;
        if !is_http(&url) {
            return Err(HttpError::Scheme);
        }
        validate_proxy(&url, proxies).map_err(classify)?;
        let redirect_proxies = proxies.clone();
        let request_proxies = proxies.clone();
        let builder = Client::builder()
            .no_proxy()
            .timeout(timeout)
            .proxy(Proxy::custom(move |url| {
                proxy_address(url, &request_proxies).map(str::to_owned)
            }))
            .redirect(Policy::custom(move |attempt| {
                if !is_http(attempt.url()) {
                    attempt.error(RedirectFailure::Scheme)
                } else if attempt.previous().len() > 10 {
                    attempt.error(RedirectFailure::Limit)
                } else if let Err(error) = validate_proxy(attempt.url(), &redirect_proxies) {
                    attempt.error(RedirectFailure::Proxy(error))
                } else {
                    attempt.follow()
                }
            }));
        let client = builder.build().map_err(classify)?;
        client
            .get(url)
            .send()
            .map(|response| response.status().as_u16())
            .map_err(classify)
    }
}

/// Validate only the proxy this hop uses. Reqwest's custom matcher silently skips invalid
/// addresses, so validation must precede both the initial request and each followed redirect.
fn validate_proxy(url: &Url, proxies: &Proxies) -> Result<(), reqwest::Error> {
    if let Some(address) = proxy_address(url, proxies) {
        Proxy::all(address)?;
    }
    Ok(())
}

fn proxy_address<'a>(url: &Url, proxies: &'a Proxies) -> Option<&'a str> {
    if proxies
        .no_proxy
        .as_deref()
        .is_some_and(|list| bypass_proxy(url, list))
    {
        return None;
    }
    proxies
        .by_scheme
        .iter()
        .find(|(scheme, _)| scheme == url.scheme())
        .map(|(_, address)| address.as_str())
}

/// urllib's bypass rules apply to hostnames and numeric hosts alike, and allow a
/// port-qualified entry. Unlike reqwest's NoProxy, they do not interpret CIDR ranges.
fn bypass_proxy(url: &Url, list: &str) -> bool {
    if list == "*" {
        return true;
    }
    let host = url.host_str().unwrap_or_default().to_ascii_lowercase();
    let authority = url
        .port()
        .map_or_else(|| host.clone(), |port| format!("{host}:{port}"));
    list.split(',').any(|entry| {
        let entry = entry.trim().trim_start_matches('.').to_ascii_lowercase();
        !entry.is_empty()
            && (host == entry
                || authority == entry
                || host.ends_with(&format!(".{entry}"))
                || authority.ends_with(&format!(".{entry}")))
    })
}

fn is_http(url: &Url) -> bool {
    matches!(url.scheme(), "http" | "https")
}

/// Typed policy failures survive reqwest's redirect error wrapper.
#[derive(Debug, thiserror::Error)]
enum RedirectFailure {
    #[error("redirect target is not HTTP or HTTPS")]
    Scheme,
    #[error("more than ten redirects")]
    Limit,
    #[error("redirect proxy failed: {0}")]
    Proxy(#[source] reqwest::Error),
}

fn classify(error: reqwest::Error) -> HttpError {
    if let Some(failure) = find_source::<RedirectFailure>(&error) {
        return match failure {
            RedirectFailure::Scheme => HttpError::Scheme,
            RedirectFailure::Limit => HttpError::TooManyRedirects,
            RedirectFailure::Proxy(error) => HttpError::Connect(error.to_string()),
        };
    }
    if error.is_timeout() {
        return HttpError::Timeout;
    }
    if let Some(tls) = classify_tls(&error) {
        return tls;
    }
    // is_connect() includes TLS failures. Only a typed TLS cause proves that classification;
    // a handshake EOF without such a cause remains a connection failure.
    HttpError::Connect(error.to_string())
}

fn classify_tls(error: &(dyn Error + 'static)) -> Option<HttpError> {
    find_source::<rustls::Error>(error).map(|tls| HttpError::Tls(tls.to_string()))
}

/// io::Error's source skips its wrapped error itself, so inspect that payload as well.
fn find_source<'a, T: Error + 'static>(error: &'a (dyn Error + 'static)) -> Option<&'a T> {
    if let Some(found) = error.downcast_ref::<T>() {
        return Some(found);
    }
    if let Some(inner) = error
        .downcast_ref::<io::Error>()
        .and_then(io::Error::get_ref)
        && let Some(found) = find_source::<T>(inner)
    {
        return Some(found);
    }
    error.source().and_then(find_source::<T>)
}

#[cfg(test)]
mod tests {
    use std::io::{self, Read, Write};
    use std::net::{TcpListener, TcpStream};
    use std::sync::mpsc::{self, Sender};
    use std::thread::{self, JoinHandle};
    use std::time::{Duration, Instant};

    use winter_workspace_core::{HttpError, HttpGet, Proxies};
    use winter_workspace_test_support::{
        Answer, Collector, Exit, RefusedEndpoint, TempTree, invoke,
    };

    use super::{Http, RedirectFailure, bypass_proxy, classify_tls, find_source};

    const FIXTURE: &str = "http::tests::fixture_http_get";

    /// The real client is built only in this pinned child, never in the test runner.
    fn request(
        url: &str,
        expected: &str,
        proxy: Option<&str>,
        bypass: bool,
        ambient: Option<&str>,
    ) {
        let proxies = Proxies {
            by_scheme: proxy
                .map(|address| vec![("http".into(), address.into())])
                .unwrap_or_default(),
            no_proxy: bypass.then(|| "127.0.0.1".into()),
        };
        request_with_proxies(url, expected, &proxies, ambient);
    }

    fn request_with_proxies(url: &str, expected: &str, proxies: &Proxies, ambient: Option<&str>) {
        let tree = TempTree::new().expect("isolated HTTP tree");
        let certificate = tree.root().join("tmp/trust-root.pem");
        std::fs::write(&certificate, include_str!("../tests/data/trust-root.pem"))
            .expect("fixture trust root");
        let executable = std::env::current_exe().expect("own test executable");
        let mut call = tree.invocation(&executable);
        call.args = [FIXTURE, "--exact", "--ignored", "--nocapture"]
            .into_iter()
            .map(Into::into)
            .collect();
        call.timeout = Duration::from_secs(10);
        call.env.set("WINTER_TEST_FIXTURE", FIXTURE);
        call.env.set(
            "WINTER_TEST_TMPDIR",
            tree.root().join("tmp").to_str().expect("UTF-8 tree"),
        );
        call.env.set(
            "SSL_CERT_FILE",
            certificate.to_str().expect("UTF-8 certificate path"),
        );
        call.env.set("WINTER_TEST_HTTP_URL", url);
        call.env.set("WINTER_TEST_HTTP_EXPECTED", expected);
        for (scheme, address) in &proxies.by_scheme {
            call.env.set(
                &format!("WINTER_TEST_{}_PROXY", scheme.to_uppercase()),
                address,
            );
        }
        if let Some(bypass) = &proxies.no_proxy {
            call.env.set("WINTER_TEST_HTTP_NO_PROXY", bypass);
        }
        if let Some(ambient) = ambient {
            call.env.set("HTTP_PROXY", ambient);
        }
        let ended = invoke(call).expect("HTTP fixture ends before the outer deadline");
        assert_eq!(
            ended.exit,
            Exit::Code(0),
            "stdout: {}\nstderr: {}",
            String::from_utf8_lossy(&ended.stdout),
            String::from_utf8_lossy(&ended.stderr)
        );
        assert!(String::from_utf8_lossy(&ended.stdout).contains("HTTP fixture checked"));
        assert!(
            ended.stderr.is_empty(),
            "{}",
            String::from_utf8_lossy(&ended.stderr)
        );
    }

    #[test]
    #[ignore = "real HTTP client: run only in a guarded child with a pinned environment"]
    fn fixture_http_get() {
        if std::env::var("WINTER_TEST_FIXTURE").as_deref() != Ok(FIXTURE) {
            return;
        }
        let url = std::env::var("WINTER_TEST_HTTP_URL").expect("fixture URL");
        let expected = std::env::var("WINTER_TEST_HTTP_EXPECTED").expect("fixture expectation");
        let proxies = Proxies {
            by_scheme: ["http", "https"]
                .into_iter()
                .filter_map(|scheme| {
                    std::env::var(format!("WINTER_TEST_{}_PROXY", scheme.to_uppercase()))
                        .ok()
                        .map(|address| (scheme.into(), address))
                })
                .collect(),
            no_proxy: std::env::var("WINTER_TEST_HTTP_NO_PROXY").ok(),
        };
        let timeout = if expected == "timeout" {
            Duration::from_millis(200)
        } else {
            Duration::from_secs(5)
        };
        let result = Http.get(&url, timeout, &proxies);
        match expected.as_str() {
            "200" => assert_eq!(result, Ok(200)),
            "503" => assert_eq!(result, Ok(503)),
            "timeout" => assert_eq!(result, Err(HttpError::Timeout)),
            "connect" => assert!(matches!(result, Err(HttpError::Connect(_))), "{result:?}"),
            "redirects" => assert_eq!(result, Err(HttpError::TooManyRedirects)),
            "scheme" => assert_eq!(result, Err(HttpError::Scheme)),
            other => panic!("unknown fixture expectation: {other}"),
        }
        println!("HTTP fixture checked");
    }

    #[test]
    fn returns_status_including_unsuccessful_status() {
        for (answer, expected) in [(Answer::Ok, "200"), (Answer::Status(503), "503")] {
            let collector = Collector::start(answer).expect("collector");
            request(
                &format!("{}/health?ready=1", collector.endpoint()),
                expected,
                None,
                false,
                None,
            );
            let requests = collector.requests();
            assert_eq!(requests.len(), 1);
            assert_eq!(requests[0].method, "GET");
            assert_eq!(requests[0].target, "/health?ready=1");
        }
    }

    #[test]
    fn hanging_peer_times_out_while_peer_is_still_held() {
        let collector = Collector::start(Answer::Hang).expect("hanging collector");
        request(&collector.endpoint(), "timeout", None, false, None);
        assert_eq!(collector.requests().len(), 1);
    }

    #[test]
    fn held_refused_endpoint_is_a_connect_failure() {
        let refused = RefusedEndpoint::hold().expect("reserved refused socket");
        request(&refused.endpoint(), "connect", None, false, None);
        drop(refused);
    }

    #[test]
    fn unsupported_scheme_is_refused_before_building_a_client() {
        // Deliberately not a child: this branch must neither build a client nor read trust/proxy state.
        assert_eq!(
            Http.get(
                "ftp://127.0.0.1/resource",
                Duration::from_secs(1),
                &Proxies::default()
            ),
            Err(HttpError::Scheme)
        );
    }

    #[test]
    fn explicit_proxy_receives_absolute_target() {
        let target = Collector::start(Answer::Status(503)).expect("target");
        let proxy = Collector::start(Answer::Ok).expect("proxy");
        let url = format!("{}/health?ready=1", target.endpoint());
        request(&url, "200", Some(&proxy.endpoint()), false, None);
        let requests = proxy.requests();
        assert_eq!(requests.len(), 1);
        assert_eq!(requests[0].method, "GET");
        assert_eq!(requests[0].target, url);
        assert!(target.requests().is_empty());
    }

    #[test]
    fn no_proxy_bypasses_explicit_proxy() {
        let target = Collector::start(Answer::Ok).expect("target");
        let proxy = Collector::start(Answer::Status(503)).expect("proxy");
        request(
            &format!("{}/health", target.endpoint()),
            "200",
            Some(&proxy.endpoint()),
            true,
            None,
        );
        let requests = target.requests();
        assert_eq!(requests.len(), 1);
        assert_eq!(requests[0].target, "/health");
        assert!(proxy.requests().is_empty());
    }

    #[test]
    fn empty_explicit_snapshot_ignores_ambient_http_proxy() {
        let target = Collector::start(Answer::Ok).expect("target");
        let ambient = RefusedEndpoint::hold().expect("held ambient proxy");
        request(
            &format!("{}/health", target.endpoint()),
            "200",
            None,
            false,
            Some(&ambient.endpoint()),
        );
        let requests = target.requests();
        assert_eq!(requests.len(), 1);
        assert_eq!(requests[0].target, "/health");
        drop(ambient);
    }

    #[test]
    fn unused_invalid_https_proxy_does_not_break_http() {
        let target = Collector::start(Answer::Ok).expect("target");
        let proxies = Proxies {
            by_scheme: vec![("https".into(), "http://[".into())],
            no_proxy: None,
        };
        request_with_proxies(&target.endpoint(), "200", &proxies, None);
        assert_eq!(target.requests().len(), 1);
    }

    #[test]
    fn wildcard_and_host_port_bypass_proxy_for_ip_targets() {
        for wildcard in [true, false] {
            let target = Collector::start(Answer::Ok).expect("target");
            let proxy = Collector::start(Answer::Status(503)).expect("proxy");
            let endpoint = target.endpoint();
            let bypass = if wildcard {
                "*".into()
            } else {
                endpoint
                    .strip_prefix("http://")
                    .expect("HTTP endpoint")
                    .to_owned()
            };
            let proxies = Proxies {
                by_scheme: vec![("http".into(), proxy.endpoint())],
                no_proxy: Some(bypass),
            };
            request_with_proxies(&endpoint, "200", &proxies, None);
            assert_eq!(target.requests().len(), 1);
            assert!(proxy.requests().is_empty());
        }
    }

    #[test]
    fn bypassed_invalid_proxy_is_not_parsed() {
        let target = Collector::start(Answer::Ok).expect("target");
        let proxies = Proxies {
            by_scheme: vec![("http".into(), "http://[".into())],
            no_proxy: Some("*".into()),
        };
        request_with_proxies(&target.endpoint(), "200", &proxies, None);
        assert_eq!(target.requests().len(), 1);
    }

    #[test]
    fn https_redirect_validates_its_newly_selected_proxy() {
        let target = Collector::start(Answer::Ok).expect("owned HTTPS destination");
        let redirects = Redirects::start(1, target.endpoint().replacen("http:", "https:", 1));
        let proxies = Proxies {
            by_scheme: vec![("https".into(), "http://[".into())],
            no_proxy: None,
        };
        request_with_proxies(
            &format!("{}/0", redirects.endpoint),
            "connect",
            &proxies,
            None,
        );
        assert_eq!(redirects.requests(), ["/0"]);
        assert_eq!(target.connections(), 0);
        assert!(target.requests().is_empty());
    }

    #[test]
    fn https_redirect_selects_https_proxy_for_the_new_hop() {
        let target = Collector::start(Answer::Ok).expect("owned HTTPS destination");
        let proxy = Collector::start(Answer::Status(503)).expect("HTTPS tunnel proxy");
        let redirects = Redirects::start(1, target.endpoint().replacen("http:", "https:", 1));
        let proxies = Proxies {
            by_scheme: vec![("https".into(), proxy.endpoint())],
            no_proxy: None,
        };
        request_with_proxies(
            &format!("{}/0", redirects.endpoint),
            "connect",
            &proxies,
            None,
        );
        assert_eq!(redirects.requests(), ["/0"]);
        let requests = proxy.requests();
        assert_eq!(requests.len(), 1);
        assert_eq!(requests[0].method, "CONNECT");
        assert_eq!(
            requests[0].target,
            target
                .endpoint()
                .strip_prefix("http://")
                .expect("HTTP endpoint")
        );
        assert_eq!(target.connections(), 0);
        assert!(target.requests().is_empty());
    }

    #[test]
    fn bypass_uses_urllib_host_suffix_and_port_rules_without_resolving_names() {
        for (url, list, expected) in [
            ("http://127.0.0.1:1234/", "*", true),
            ("http://127.0.0.1:1234/", "127.0.0.1:1234", true),
            ("http://127.0.0.1:1234/", "127.0.0.1:5678", false),
            ("http://127.0.0.1:1234/", "127.0.0.0/8", false),
            (
                "https://sub.example.invalid:1234/",
                " .EXAMPLE.INVALID ",
                true,
            ),
            (
                "https://sub.example.invalid:1234/",
                "example.invalid:1234",
                true,
            ),
            (
                "https://sub.example.invalid:1234/",
                "example.invalid:5678",
                false,
            ),
            ("https://notexample.invalid/", "example.invalid", false),
            ("https://example.invalid/", "", false),
            (
                "https://example.invalid/",
                "other.invalid,example.invalid",
                true,
            ),
        ] {
            let url = reqwest::Url::parse(url).expect("literal URL");
            assert_eq!(bypass_proxy(&url, list), expected, "{url} / {list}");
        }
    }

    /// An owned redirect listener, with interruptible accept and bounded request reads.
    /// Its guard joins even during unwind; invoke has already stopped its client at that point.
    struct Redirects {
        endpoint: String,
        stop: Sender<()>,
        thread: Option<JoinHandle<Vec<String>>>,
    }

    impl Redirects {
        fn start(count: usize, destination: String) -> Self {
            Self::with_response(count, destination, 302, Duration::ZERO)
        }

        fn with_response(count: usize, destination: String, status: u16, delay: Duration) -> Self {
            assert!(count > 0);
            let listener =
                TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0)).expect("redirect listener");
            listener.set_nonblocking(true).expect("nonblocking accept");
            let endpoint = format!(
                "http://{}",
                listener.local_addr().expect("listener address")
            );
            let base = endpoint.clone();
            let (stop, stopping) = mpsc::channel();
            let thread = thread::spawn(move || {
                let mut targets = Vec::new();
                loop {
                    match listener.accept() {
                        Ok((mut stream, _)) => {
                            let target = read_target(&mut stream);
                            let step: usize = target
                                .trim_start_matches('/')
                                .parse()
                                .expect("redirect step");
                            let location = if step + 1 < count {
                                format!("{base}/{}", step + 1)
                            } else {
                                destination.clone()
                            };
                            targets.push(target);
                            if stopping.recv_timeout(delay) != Err(mpsc::RecvTimeoutError::Timeout)
                            {
                                break;
                            }
                            stream
                                .set_write_timeout(Some(Duration::from_secs(1)))
                                .expect("write deadline");
                            // The timeout fixture may have closed its client during the delay.
                            if write!(stream, "HTTP/1.1 {status} Redirect\r\nLocation: {location}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n").is_err() {
                                break;
                            }
                        }
                        Err(error) if error.kind() == io::ErrorKind::WouldBlock => {}
                        Err(error) => panic!("redirect accept: {error}"),
                    }
                    match stopping.recv_timeout(Duration::from_millis(1)) {
                        Err(mpsc::RecvTimeoutError::Timeout) => {}
                        _ => break,
                    }
                }
                targets
            });
            Self {
                endpoint,
                stop,
                thread: Some(thread),
            }
        }

        fn requests(mut self) -> Vec<String> {
            let _ = self.stop.send(());
            self.thread
                .take()
                .expect("listener thread")
                .join()
                .expect("redirect listener succeeded")
        }
    }

    impl Drop for Redirects {
        fn drop(&mut self) {
            let _ = self.stop.send(());
            if let Some(thread) = self.thread.take() {
                let _ = thread.join();
            }
        }
    }

    fn read_target(stream: &mut TcpStream) -> String {
        stream
            .set_read_timeout(Some(Duration::from_millis(200)))
            .expect("read timeout");
        let deadline = Instant::now() + Duration::from_secs(2);
        let mut head = Vec::new();
        while !head.ends_with(b"\r\n\r\n") {
            assert!(Instant::now() < deadline, "redirect request deadline");
            assert!(head.len() < 8192, "bounded redirect request head");
            let mut byte = [0];
            match stream.read(&mut byte) {
                Ok(1) => head.push(byte[0]),
                Ok(_) => panic!("request ended before headers"),
                Err(error)
                    if matches!(
                        error.kind(),
                        io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut
                    ) => {}
                Err(error) => panic!("redirect request: {error}"),
            }
        }
        String::from_utf8(head)
            .expect("ASCII request")
            .split_whitespace()
            .nth(1)
            .expect("request target")
            .to_owned()
    }

    #[test]
    fn follows_redirect_to_collector_and_allows_exactly_ten_redirects() {
        for count in [1, 10] {
            let target = Collector::start(Answer::Ok).expect("redirect destination");
            let redirects = Redirects::start(count, format!("{}/health", target.endpoint()));
            request(
                &format!("{}/0", redirects.endpoint),
                "200",
                None,
                false,
                None,
            );
            assert_eq!(
                redirects.requests(),
                (0..count)
                    .map(|step| format!("/{step}"))
                    .collect::<Vec<_>>()
            );
            let requests = target.requests();
            assert_eq!(requests.len(), 1);
            assert_eq!(requests[0].target, "/health");
        }
    }

    #[test]
    fn eleventh_redirect_is_refused_before_reaching_destination() {
        let target = Collector::start(Answer::Ok).expect("redirect destination");
        let redirects = Redirects::start(11, target.endpoint());
        request(
            &format!("{}/0", redirects.endpoint),
            "redirects",
            None,
            false,
            None,
        );
        assert_eq!(redirects.requests().len(), 11);
        assert!(target.requests().is_empty());
    }

    #[test]
    fn follows_each_supported_redirect_status() {
        for status in [301, 302, 303, 307, 308] {
            let target = Collector::start(Answer::Ok).expect("redirect destination");
            let redirects = Redirects::with_response(
                1,
                format!("{}/health", target.endpoint()),
                status,
                Duration::ZERO,
            );
            request(
                &format!("{}/0", redirects.endpoint),
                "200",
                None,
                false,
                None,
            );
            assert_eq!(redirects.requests(), ["/0"]);
            let requests = target.requests();
            assert_eq!(requests.len(), 1);
            assert_eq!(requests[0].method, "GET");
            assert_eq!(requests[0].target, "/health");
        }
    }

    #[test]
    fn timeout_budget_covers_the_whole_redirect_chain() {
        let target = Collector::start(Answer::Ok).expect("redirect destination");
        // Each response takes less than 200 ms, but the chain takes more. A client
        // incorrectly resetting its budget per hop reaches the destination and fails.
        let redirects =
            Redirects::with_response(5, target.endpoint(), 302, Duration::from_millis(80));
        request(
            &format!("{}/0", redirects.endpoint),
            "timeout",
            None,
            false,
            None,
        );
        let requests = redirects.requests();
        assert!(
            requests.len() >= 2,
            "must traverse multiple delayed redirects: {requests:?}"
        );
        assert!(
            requests.len() < 5,
            "whole-chain timeout must interrupt the chain"
        );
        assert!(target.requests().is_empty());
    }

    #[test]
    fn unsupported_redirect_scheme_is_refused() {
        let target = Collector::start(Answer::Ok).expect("owned unsupported destination");
        let redirects = Redirects::start(1, target.endpoint().replacen("http:", "ftp:", 1));
        request(
            &format!("{}/0", redirects.endpoint),
            "scheme",
            None,
            false,
            None,
        );
        assert_eq!(redirects.requests(), ["/0"]);
        assert!(target.requests().is_empty());
    }

    #[test]
    fn typed_tls_cause_is_found_directly_and_through_io_payloads() {
        let tls = rustls::Error::InvalidCertificate(rustls::CertificateError::UnknownIssuer);
        assert!(matches!(
            find_source::<rustls::Error>(&tls),
            Some(rustls::Error::InvalidCertificate(
                rustls::CertificateError::UnknownIssuer
            ))
        ));
        assert!(matches!(classify_tls(&tls), Some(HttpError::Tls(_))));
        let wrapped = io::Error::other(io::Error::other(tls));
        assert!(matches!(
            find_source::<rustls::Error>(&wrapped),
            Some(rustls::Error::InvalidCertificate(
                rustls::CertificateError::UnknownIssuer
            ))
        ));
        assert!(matches!(classify_tls(&wrapped), Some(HttpError::Tls(_))));
    }

    #[test]
    fn tls_words_in_plain_io_error_do_not_prove_a_tls_failure() {
        let plain = io::Error::other("TLS certificate handshake failed");
        assert!(find_source::<rustls::Error>(&plain).is_none());
        assert_eq!(classify_tls(&plain), None);
        assert_eq!(
            classify_tls(&io::Error::from(io::ErrorKind::ConnectionRefused)),
            None
        );
    }

    #[test]
    fn redirect_markers_survive_nested_io_payloads() {
        let scheme = io::Error::other(io::Error::other(RedirectFailure::Scheme));
        assert!(matches!(
            find_source::<RedirectFailure>(&scheme),
            Some(RedirectFailure::Scheme)
        ));
        let limit = io::Error::other(io::Error::other(RedirectFailure::Limit));
        assert!(matches!(
            find_source::<RedirectFailure>(&limit),
            Some(RedirectFailure::Limit)
        ));
        assert!(find_source::<rustls::Error>(&limit).is_none());
        let plain = io::Error::other("more than ten redirects");
        assert!(find_source::<RedirectFailure>(&plain).is_none());
    }
}
