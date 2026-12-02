//! The blocking HTTP port for service health probes. Only the supplied proxy snapshot is used.

use std::error::Error;
use std::io;
use std::sync::{Arc, Condvar, Mutex, mpsc};
use std::thread;
use std::time::{Duration, Instant};

use reqwest::blocking::Client;
use reqwest::redirect::Policy;
use reqwest::{Proxy, Url};
use winter_workspace_core::{HttpError, HttpGet, Proxies};

/// A request-local client keeps one invocation's proxy settings out of every other invocation.
pub(crate) struct Http;

impl HttpGet for Http {
    fn get(&self, url: &str, timeout: Duration, proxies: &Proxies) -> Result<u16, HttpError> {
        let started = Instant::now();
        get_with_elapsed(url, timeout, proxies, |_| started.elapsed())
    }
}

fn get_with_elapsed(
    url: &str,
    timeout: Duration,
    proxies: &Proxies,
    elapsed: impl FnMut(usize) -> Duration,
) -> Result<u16, HttpError> {
    get_with_initializer(url, timeout, proxies, elapsed, initialize_client)
}

fn initialize_client(selected: Arc<Mutex<Option<String>>>) -> Result<Client, HttpError> {
    Client::builder()
        .no_proxy()
        .pool_max_idle_per_host(0)
        .proxy(Proxy::custom(move |_| {
            selected.lock().expect("route lock").clone()
        }))
        .redirect(Policy::none())
        .build()
        .map_err(classify)
}

fn get_with_initializer(
    url: &str,
    timeout: Duration,
    proxies: &Proxies,
    mut elapsed: impl FnMut(usize) -> Duration,
    initialize: impl FnOnce(Arc<Mutex<Option<String>>>) -> Result<Client, HttpError> + Send + 'static,
) -> Result<u16, HttpError> {
    let mut authority = raw_authority(url).unwrap_or_default();
    let mut url = Url::parse(url).map_err(|error| HttpError::Connect(error.to_string()))?;
    if !is_http(&url) {
        return Err(HttpError::Scheme);
    }
    // One blocking runtime and trust-store load per request. The redirect loop is
    // serial; publish each validated route before send, and prohibit idle connection
    // reuse even when two raw authorities normalize to the same URL.
    let route = Arc::new(Mutex::new(None::<String>));
    let selected = Arc::clone(&route);
    let client = initialize_with_budget(timeout, || elapsed(0), move || initialize(selected))?;
    let mut referer = None;
    for hop in 0..=10 {
        if !is_http(&url) {
            return Err(HttpError::Scheme);
        }
        let address = proxy_address(&url, &authority, proxies);
        if let Some(address) = address {
            // Custom proxy matchers silently ignore malformed proxy addresses.
            Proxy::all(address).map_err(classify)?;
        }
        *route.lock().expect("route lock") = address.map(str::to_owned);
        // hop counts responses already followed, not clock reads. Tests advance
        // scripted time causally after a real redirect, independent of check count.
        let remaining = remaining_budget(timeout, elapsed(hop))?;
        let mut request = client.get(url.clone()).timeout(remaining);
        if let Some(value) = &referer {
            request = request.header(reqwest::header::REFERER, value);
        }
        let response = request.send().map_err(classify)?;
        let status = response.status().as_u16();
        if !matches!(status, 301 | 302 | 303 | 307 | 308) {
            return Ok(status);
        }
        let Some(location) = response
            .headers()
            .get(reqwest::header::LOCATION)
            .and_then(|value| value.to_str().ok())
        else {
            return Ok(status);
        };
        let Ok(next) = url.join(location) else {
            return Ok(status);
        };
        if !is_http(&next) {
            return Err(HttpError::Scheme);
        }
        if hop == 10 {
            return Err(HttpError::TooManyRedirects);
        }
        authority = redirect_authority(&authority, url.scheme(), location);
        referer = redirect_referer(&url, &next);
        url = next;
    }
    unreachable!("the eleventh redirect returns above")
}

fn remaining_budget(timeout: Duration, elapsed: Duration) -> Result<Duration, HttpError> {
    timeout
        .checked_sub(elapsed)
        .filter(|left| !left.is_zero())
        .ok_or(HttpError::Timeout)
}

// Serialize initialization only, never clients or requests. A permanently stuck
// platform verifier disables further initialization until process exit, instead
// of accumulating one abandoned worker on every probe. Slot waits use the budget.
static INITIALIZING: (Mutex<bool>, Condvar) = (Mutex::new(false), Condvar::new());

struct Initialization;

impl Drop for Initialization {
    fn drop(&mut self) {
        *INITIALIZING.0.lock().expect("initializer slot") = false;
        // A notified waiter can exhaust its budget before claiming the free slot.
        // Wake every waiter so that it cannot strand one whose budget is still live.
        INITIALIZING.1.notify_all();
    }
}

fn initialize_with_budget<T: Send + 'static>(
    timeout: Duration,
    elapsed: impl FnMut() -> Duration,
    initialize: impl FnOnce() -> Result<T, HttpError> + Send + 'static,
) -> Result<T, HttpError> {
    initialize_observing_wait(timeout, elapsed, initialize, || {})
}

fn initialize_observing_wait<T: Send + 'static>(
    timeout: Duration,
    mut elapsed: impl FnMut() -> Duration,
    initialize: impl FnOnce() -> Result<T, HttpError> + Send + 'static,
    mut waiting: impl FnMut(),
) -> Result<T, HttpError> {
    let remaining = remaining_budget(timeout, elapsed())?;
    let (mut busy, _) = INITIALIZING
        .1
        .wait_timeout_while(
            INITIALIZING.0.lock().expect("initializer slot"),
            remaining,
            |busy| {
                if *busy {
                    waiting();
                }
                *busy
            },
        )
        .expect("initializer slot");
    if *busy {
        return Err(HttpError::Timeout);
    }
    remaining_budget(timeout, elapsed())?;
    *busy = true;
    drop(busy);
    let slot = Initialization;
    // Platform trust-store initialization is synchronous and cannot be cancelled.
    // Only initialization runs off-thread: it owns its inputs and never sends a
    // request. On timeout, disconnecting the rendezvous drops any eventual client
    // on that worker, without waiting for initialization or sharing it with another call.
    let (ready, result) = mpsc::sync_channel(0);
    let worker = thread::Builder::new()
        .name("http-client-init".into())
        .spawn(move || {
            let _slot = slot;
            let _ = ready.send(initialize());
        })
        .map_err(|error| HttpError::Connect(error.to_string()))?;
    let remaining = remaining_budget(timeout, elapsed())?;
    let result = match result.recv_timeout(remaining) {
        Ok(result) => result,
        Err(mpsc::RecvTimeoutError::Timeout) => return Err(HttpError::Timeout),
        Err(mpsc::RecvTimeoutError::Disconnected) => {
            // The sender only disappears without a result when initialization panics.
            std::panic::resume_unwind(worker.join().expect_err("initializer panicked"));
        }
    };
    remaining_budget(timeout, elapsed())?;
    result
}

/// URL parsing removes explicit default ports. Keep the authority separately, including
/// on absolute and network-path redirects; relative redirects inherit it.
fn clean_url(input: &str) -> String {
    input
        .trim_matches(|c: char| c <= ' ')
        .replace(['\t', '\r', '\n'], "")
        .replace('\\', "/")
}

fn raw_authority(input: &str) -> Option<String> {
    let input = clean_url(input);
    let rest = input
        .strip_prefix("//")
        .or_else(|| {
            input
                .split_once(':')
                .filter(|(scheme, _)| {
                    matches!(scheme.to_ascii_lowercase().as_str(), "http" | "https")
                })
                .map(|(_, rest)| rest)
        })?
        .trim_start_matches('/');
    let authority = rest.split(['/', '?', '#']).next()?.rsplit('@').next()?;
    // Let the URL parser own host canonicalization, but retain the written port:
    // both a default port and zero padding matter to urllib's qualified bypass.
    let parsed = Url::parse(&format!("http://{authority}")).ok()?;
    let host = parsed.host_str()?;
    let port = authority
        .rsplit_once(':')
        .filter(|(_, port)| !port.contains(']'));
    Some(port.map_or_else(|| host.to_owned(), |(_, port)| format!("{host}:{port}")))
}

fn redirect_authority(current: &str, scheme: &str, location: &str) -> String {
    let location = clean_url(location);
    // For special URLs, a same-scheme reference without two slashes is relative
    // (http:next); a different scheme starts a new authority (https:host:443).
    if let Some((next_scheme, rest)) = location.split_once(':')
        && next_scheme.eq_ignore_ascii_case(scheme)
        && !rest.starts_with("//")
    {
        return current.to_owned();
    }
    raw_authority(&location).unwrap_or_else(|| current.to_owned())
}

fn redirect_referer(previous: &Url, next: &Url) -> Option<String> {
    if previous.scheme() == "https" && next.scheme() == "http" {
        return None;
    }
    let mut referer = previous.clone();
    let _ = referer.set_username("");
    let _ = referer.set_password(None);
    referer.set_fragment(None);
    Some(referer.to_string())
}

fn proxy_address<'a>(url: &Url, authority: &str, proxies: &'a Proxies) -> Option<&'a str> {
    if proxies
        .no_proxy
        .as_deref()
        .is_some_and(|list| bypass_proxy(authority, list))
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
fn bypass_proxy(authority: &str, list: &str) -> bool {
    if list == "*" {
        return true;
    }
    let authority = authority.to_ascii_lowercase();
    let host = authority
        .rsplit_once(':')
        .filter(|(_, port)| !port.contains(']'))
        .map_or(authority.as_str(), |(host, _)| host);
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

fn classify(error: reqwest::Error) -> HttpError {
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

    use super::{
        Http, bypass_proxy, classify, classify_tls, find_source, get_with_elapsed, raw_authority,
    };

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
        if expected == "expired-waiter" {
            expired_waiter_passes_on_slot_notification();
            println!("HTTP fixture checked");
            return;
        }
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
        if expected == "initializer-timeout" {
            timed_out_initializer_drops_its_eventual_value();
            let (release, held) = mpsc::channel();
            let (finished, ended) = mpsc::channel();
            let started = Instant::now();
            let result = super::get_with_initializer(
                &url,
                Duration::from_millis(200),
                &proxies,
                |_| started.elapsed(),
                move |route| {
                    // Held until get has returned, not a timed sleep. Even if the
                    // worker starts late, it cannot send a request after timeout.
                    let _ = held.recv();
                    let result = super::initialize_client(route);
                    let _ = finished.send(());
                    result
                },
            );
            assert_eq!(result, Err(HttpError::Timeout));
            for _ in 0..3 {
                let waiting = Instant::now();
                assert_eq!(
                    super::get_with_initializer(
                        &url,
                        Duration::from_millis(20),
                        &proxies,
                        |_| waiting.elapsed(),
                        |_| panic!("a stuck initializer must prevent further workers"),
                    ),
                    Err(HttpError::Timeout),
                );
            }
            release.send(()).expect("release initializer");
            ended
                .recv_timeout(Duration::from_secs(5))
                .expect("initializer ended");
            // A separate call still gets its own client and proxy snapshot.
            assert_eq!(Http.get(&url, timeout, &Proxies::default()), Ok(200));
            println!("HTTP fixture checked");
            return;
        }
        if expected == "typed-tls" {
            let client = reqwest::blocking::Client::builder()
                .no_proxy()
                .timeout(timeout)
                .redirect(reqwest::redirect::Policy::custom(|attempt| {
                    attempt.error(io::Error::other(io::Error::other(
                        rustls::Error::InvalidCertificate(rustls::CertificateError::UnknownIssuer),
                    )))
                }))
                .build()
                .expect("fixture client");
            let error = client.get(&url).send().expect_err("controlled typed cause");
            assert!(
                matches!(classify(error), HttpError::Tls(_)),
                "classify must preserve typed TLS cause"
            );
            println!("HTTP fixture checked");
            return;
        }
        let result = if expected == "chain-budget" {
            // The first hop has ample real I/O time. Only after its response is
            // consumed does the scripted clock exhaust the shared request budget.
            get_with_elapsed(&url, timeout, &proxies, |redirects| {
                if redirects == 0 {
                    Duration::ZERO
                } else {
                    timeout
                }
            })
        } else {
            Http.get(&url, timeout, &proxies)
        };
        match expected.as_str() {
            "200" => assert_eq!(result, Ok(200)),
            "503" => assert_eq!(result, Ok(503)),
            "302" => assert_eq!(result, Ok(302)),
            "timeout" | "chain-budget" | "redirect-timeout" => {
                assert_eq!(result, Err(HttpError::Timeout))
            }
            "connect" => assert!(matches!(result, Err(HttpError::Connect(_))), "{result:?}"),
            "redirects" => assert_eq!(result, Err(HttpError::TooManyRedirects)),
            "scheme" => assert_eq!(result, Err(HttpError::Scheme)),
            other => panic!("unknown fixture expectation: {other}"),
        }
        println!("HTTP fixture checked");
    }

    #[test]
    fn expired_initializer_waiter_does_not_strand_live_waiter() {
        // No client or socket is needed; the guarded child isolates the process-wide
        // slot and contains a broken coordination implementation at invoke's deadline.
        request("http://127.0.0.1/", "expired-waiter", None, false, None);
    }

    fn expired_waiter_passes_on_slot_notification() {
        use std::sync::Arc;
        use std::sync::atomic::{AtomicBool, Ordering};

        let budget = Duration::from_secs(30);
        let observation = Duration::from_secs(2);
        *super::INITIALIZING.0.lock().expect("slot") = true;
        let held = super::Initialization;
        let first = Arc::new(AtomicBool::new(true));
        let (waiting, registered) = mpsc::channel();
        let (finished, results) = mpsc::channel();
        let mut waiters = Vec::new();
        for _ in 0..2 {
            let first = Arc::clone(&first);
            let waiting = waiting.clone();
            let finished = finished.clone();
            waiters.push(thread::spawn(move || {
                let mut reads = 0;
                let mut announced = false;
                let result = super::initialize_observing_wait(
                    budget,
                    || {
                        reads += 1;
                        // Whichever waiter first wakes is the expired one.
                        // No FIFO scheduling assumption or real-clock race decides it.
                        if reads == 2 && first.swap(false, Ordering::SeqCst) {
                            budget
                        } else {
                            Duration::ZERO
                        }
                    },
                    || Ok(7),
                    || {
                        if !announced {
                            waiting.send(()).expect("announce wait");
                            announced = true;
                        }
                    },
                );
                let _ = finished.send(result);
            }));
        }
        for _ in 0..2 {
            registered
                .recv_timeout(observation)
                .expect("waiter registered");
        }
        // Each announcement is under the real slot mutex. Taking it in Drop
        // proves both waiters have atomically entered the real condvar wait.
        drop(held);
        let outcomes = [
            results.recv_timeout(observation),
            results.recv_timeout(observation),
        ];

        // Rescue a stranded waiter before asserting, including under the old bug.
        // Its own wait is bounded too; invoke is the final bound on joins/unwind.
        super::INITIALIZING.1.notify_all();
        for waiter in waiters {
            waiter.join().expect("waiter ended");
        }
        assert!(
            outcomes.contains(&Ok(Err(HttpError::Timeout))),
            "{outcomes:?}"
        );
        assert!(
            outcomes.contains(&Ok(Ok(7))),
            "live waiter stranded with a free slot: {outcomes:?}"
        );
        assert_eq!(
            super::initialize_with_budget(budget, || Duration::ZERO, || Ok(9)),
            Ok(9),
        );
    }

    #[test]
    fn exhausted_budget_skips_initialization_and_overrides_its_result() {
        let timeout = Duration::from_secs(5);
        for (budget, elapsed) in [(Duration::ZERO, Duration::ZERO), (timeout, timeout)] {
            let result: Result<(), HttpError> = super::initialize_with_budget(
                budget,
                || elapsed,
                || panic!("an exhausted budget must not initialize a client"),
            );
            assert_eq!(result, Err(HttpError::Timeout));
            // This production entry must remain pure: the exhausted budget keeps
            // it from reading trust settings or starting the client's runtime.
            assert_eq!(
                get_with_elapsed("http://127.0.0.1/", budget, &Proxies::default(), |_| {
                    elapsed
                }),
                Err(HttpError::Timeout),
            );
        }
        for result in [
            Ok(()),
            Err(HttpError::Connect("controlled builder error".into())),
        ] {
            let mut reads = 0;
            assert_eq!(
                super::initialize_with_budget(
                    timeout,
                    || {
                        reads += 1;
                        if reads < 4 { Duration::ZERO } else { timeout }
                    },
                    move || result,
                ),
                Err(HttpError::Timeout),
            );
        }
        assert_eq!(
            super::initialize_with_budget(timeout, || Duration::ZERO, || Ok(7)),
            Ok(7),
        );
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
    fn stalled_initializer_times_out_without_sending_a_late_request() {
        let target = Collector::start(Answer::Ok).expect("target");
        let proxy = Collector::start(Answer::Status(503)).expect("unused proxy");
        request(
            &target.endpoint(),
            "initializer-timeout",
            Some(&proxy.endpoint()),
            false,
            None,
        );
        // Only the independent direct call reached the target.
        assert_eq!(target.requests().len(), 1);
        assert!(proxy.requests().is_empty());
    }

    fn timed_out_initializer_drops_its_eventual_value() {
        struct Value(Sender<()>);
        impl Drop for Value {
            fn drop(&mut self) {
                let _ = self.0.send(());
            }
        }
        let (release, held) = mpsc::channel();
        let (dropped, observed) = mpsc::channel();
        let started = Instant::now();
        let result = super::initialize_with_budget(
            Duration::from_millis(20),
            || started.elapsed(),
            move || {
                let _ = held.recv();
                Ok(Value(dropped))
            },
        );
        // Release on failure too; a failing assertion must not strand the worker.
        let timed_out = matches!(result, Err(HttpError::Timeout));
        drop(result);
        let _ = release.send(());
        observed
            .recv_timeout(Duration::from_secs(5))
            .expect("late initialized value was cleaned up");
        assert!(timed_out);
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
    fn normalized_equal_redirect_switches_from_proxy_to_direct() {
        let target = Collector::start(Answer::Ok).expect("target");
        let destination = format!("{}/0", target.endpoint());
        let proxy = Redirects::serve(1, destination.clone(), 302, Duration::ZERO, true);
        let initial = destination.replacen("127.0.0.1:", "127.0.0.1:0", 1);
        assert_eq!(
            reqwest::Url::parse(&initial),
            reqwest::Url::parse(&destination)
        );
        let proxies = Proxies {
            by_scheme: vec![("http".into(), proxy.endpoint.clone())],
            no_proxy: Some(raw_authority(&destination).expect("authority")),
        };
        request_with_proxies(&initial, "200", &proxies, None);
        assert_eq!(proxy.requests(), [destination]);
        assert_eq!(target.requests()[0].target, "/0");
    }

    #[test]
    fn follows_scheme_relative_redirect() {
        let target = Collector::start(Answer::Ok).expect("target");
        let redirects = Redirects::start(
            1,
            format!("{}/health", target.endpoint())
                .trim_start_matches("http:")
                .into(),
        );
        request(
            &format!("{}/0", redirects.endpoint),
            "200",
            None,
            false,
            None,
        );
        assert_eq!(redirects.requests(), ["/0"]);
        assert_eq!(target.requests()[0].target, "/health");
    }

    #[test]
    fn redirect_sends_sanitized_referer() {
        let target = Collector::start(Answer::Ok).expect("target");
        let redirects = Redirects::start(1, target.endpoint());
        let url = format!("{}/0#private", redirects.endpoint).replacen(
            "http://",
            "http://user:secret@",
            1,
        );
        request(&url, "200", None, false, None);
        let expected = format!("{}/0", redirects.endpoint);
        assert_eq!(redirects.requests(), ["/0"]);
        let requests = target.requests();
        assert_eq!(requests.len(), 1);
        assert!(
            requests[0]
                .headers
                .iter()
                .any(|(name, value)| name == "referer" && value == &expected)
        );
    }

    #[test]
    fn referer_is_removed_on_tls_downgrade() {
        let previous =
            reqwest::Url::parse("https://user:secret@example.invalid/a#private").expect("URL");
        let next = reqwest::Url::parse("http://example.invalid/b").expect("URL");
        assert_eq!(super::redirect_referer(&previous, &next), None);
        let secure = reqwest::Url::parse("https://example.invalid/b").expect("URL");
        assert_eq!(
            super::redirect_referer(&previous, &secure).as_deref(),
            Some("https://example.invalid/a")
        );
    }

    #[test]
    fn missing_or_invalid_location_returns_redirect_status() {
        let missing = Collector::start(Answer::Status(302)).expect("missing Location");
        request(&missing.endpoint(), "302", None, false, None);
        assert_eq!(missing.requests().len(), 1);
        let invalid = Redirects::start(1, "http://[".into());
        request(&format!("{}/0", invalid.endpoint), "302", None, false, None);
        assert_eq!(invalid.requests(), ["/0"]);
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
    fn redirect_reselects_port_qualified_bypass_and_actual_route() {
        for bypass_destination in [true, false] {
            let target = Collector::start(Answer::Ok).expect("target");
            let proxy = Collector::start(Answer::Status(503)).expect("proxy");
            let redirects = Redirects::start(1, format!("{}/health", target.endpoint()));
            let mut bypass = raw_authority(&redirects.endpoint)
                .expect("authority")
                .to_owned();
            if bypass_destination {
                bypass.push(',');
                bypass.push_str(&raw_authority(&target.endpoint()).expect("authority"));
            }
            let proxies = Proxies {
                by_scheme: vec![("http".into(), proxy.endpoint())],
                no_proxy: Some(bypass),
            };
            request_with_proxies(
                &format!("{}/0", redirects.endpoint),
                if bypass_destination { "200" } else { "503" },
                &proxies,
                None,
            );
            assert_eq!(redirects.requests(), ["/0"]);
            let direct = target.requests();
            let proxied = proxy.requests();
            if bypass_destination {
                assert_eq!(direct.len(), 1);
                assert_eq!(direct[0].target, "/health");
                assert!(proxied.is_empty());
            } else {
                assert!(direct.is_empty());
                assert_eq!(proxied.len(), 1);
                assert!(proxied[0].target.ends_with("/health"));
            }
        }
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
            ("http://127.0.0.1:80/", "127.0.0.1:80", true),
            (
                "http://user:password@EXAMPLE.INVALID:80/",
                "example.invalid:80",
                true,
            ),
            (
                "https://user%40name@EXAMPLE.INVALID:443/",
                "example.invalid:443",
                true,
            ),
            ("http://[::1]:80/", "[::1]:80", true),
            ("http://[::1]:80/", "[::1]", true),
            ("http://[::1]/", "[::1]:80", false),
            ("http://[::1]/", "[::1]", true),
            ("http://127.0.0.1/", "127.0.0.1:80", false),
            (
                "https://sub.example.invalid:443/",
                "example.invalid:443",
                true,
            ),
            ("https://sub.example.invalid/", "example.invalid:443", false),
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
            assert_eq!(
                bypass_proxy(&raw_authority(url).expect("authority"), list),
                expected,
                "{url} / {list}"
            );
        }
    }

    #[test]
    fn redirects_preserve_explicit_default_ports_but_do_not_invent_them() {
        for (current, location, expected) in [
            ("example.invalid", "https://example.invalid:443/next", true),
            ("example.invalid", "//example.invalid:443/next", true),
            ("example.invalid:443", "/next", true),
            ("example.invalid:443", "?url=https://other.invalid/", true),
            ("example.invalid:443", "https://example.invalid/next", false),
            ("example.invalid:443", "//example.invalid/next", false),
        ] {
            let authority = super::redirect_authority(current, "https", location);
            assert_eq!(
                bypass_proxy(&authority, "example.invalid:443"),
                expected,
                "{current} -> {location}"
            );
        }
    }

    #[test]
    fn special_url_authorities_follow_the_parsed_destination_without_dns() {
        let base = reqwest::Url::parse("http://old.invalid:80/start").expect("base");
        for (location, expected) in [
            ("https:new.invalid:443/path", "new.invalid:443"),
            ("https:/new.invalid:443/path", "new.invalid:443"),
            ("http:new.invalid:80/path", "old.invalid:80"),
            ("http:/new.invalid:80/path", "old.invalid:80"),
            (r"http:\\new.invalid:80/path", "new.invalid:80"),
            (r"\\new.invalid:80/path", "new.invalid:80"),
            ("http:///new.invalid:80/path", "new.invalid:80"),
            ("//USER:secret@NEW.INVALID:80/path", "new.invalid:80"),
            ("//[::1]:80/path", "[::1]:80"),
            ("//127.1:80/path", "127.0.0.1:80"),
        ] {
            let next = base.join(location).expect("valid redirect");
            let authority = super::redirect_authority("old.invalid:80", base.scheme(), location);
            assert_eq!(authority, expected, "{location}");
            let authority_url = reqwest::Url::parse(&format!("{}://{authority}/", next.scheme()))
                .expect("authority URL");
            assert_eq!(authority_url.host_str(), next.host_str(), "{location}");
            assert_eq!(
                authority_url.port_or_known_default(),
                next.port_or_known_default(),
                "{location}"
            );
            let proxies = Proxies {
                by_scheme: vec![(next.scheme().into(), "http://proxy.invalid".into())],
                no_proxy: Some("old.invalid:80".into()),
            };
            assert_eq!(
                super::proxy_address(&next, &authority, &proxies).is_none(),
                expected == "old.invalid:80",
                "{location}"
            );
        }
        for url in [
            "http:EXAMPLE.INVALID:80/path",
            r"http:\\EXAMPLE.INVALID:80/path",
        ] {
            assert_eq!(raw_authority(url).as_deref(), Some("example.invalid:80"));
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
            Self::serve(count, destination, status, delay, false)
        }

        fn serve(
            count: usize,
            destination: String,
            status: u16,
            delay: Duration,
            keep_alive: bool,
        ) -> Self {
            assert!(count > 0);
            let listener =
                TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0)).expect("redirect listener");
            listener.set_nonblocking(true).expect("nonblocking accept");
            let endpoint = format!(
                "http://{}",
                listener.local_addr().expect("listener address")
            );
            let (stop, stopping) = mpsc::channel();
            let thread = thread::spawn(move || {
                let mut targets = Vec::new();
                let mut held = Vec::new();
                loop {
                    match listener.accept() {
                        Ok((mut stream, _)) => {
                            let target = read_target(&mut stream);
                            let parsed = reqwest::Url::parse(&target).ok();
                            let path = parsed.as_ref().map_or(target.as_str(), |url| url.path());
                            let step: usize =
                                path.trim_start_matches('/').parse().expect("redirect step");
                            let location = if step + 1 < count {
                                format!("/{}", step + 1)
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
                            let connection = if keep_alive { "keep-alive" } else { "close" };
                            if write!(stream, "HTTP/1.1 {status} Redirect\r\nLocation: {location}\r\nContent-Length: 0\r\nConnection: {connection}\r\n\r\n").is_err() {
                                break;
                            }
                            if keep_alive {
                                // Reuse of this proxy connection would stall the redirected
                                // request, rather than accidentally returning the direct status.
                                held.push(stream);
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
        let redirects = Redirects::start(1, target.endpoint());
        request(
            &format!("{}/0", redirects.endpoint),
            "chain-budget",
            None,
            false,
            None,
        );
        assert_eq!(redirects.requests(), ["/0"]);
        assert!(target.requests().is_empty());
    }

    #[test]
    fn production_clock_times_out_after_redirect_with_peer_still_held() {
        let target = Collector::start(Answer::Hang).expect("held hanging destination");
        let redirects = Redirects::start(1, target.endpoint());
        // A generous five-second real budget, bounded by invoke's ten-second outer
        // deadline. The peer stays held until Http.get ends; no timed server release.
        request(
            &format!("{}/0", redirects.endpoint),
            "redirect-timeout",
            None,
            false,
            None,
        );
        assert_eq!(redirects.requests(), ["/0"]);
        assert_eq!(target.requests().len(), 1);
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
    fn classify_preserves_typed_tls_cause_in_real_reqwest_error() {
        let target = Collector::start(Answer::Ok).expect("owned destination");
        let redirects = Redirects::start(1, target.endpoint());
        request(
            &format!("{}/0", redirects.endpoint),
            "typed-tls",
            None,
            false,
            None,
        );
        assert_eq!(redirects.requests(), ["/0"]);
        assert!(target.requests().is_empty());
    }
}
