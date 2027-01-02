use super::*;

/// Puts each question on a list and answers it with what the test sends.
#[derive(Default)]
struct Asker {
    asked: Mutex<Vec<FallbackQuestion>>,
    answers: Mutex<Vec<FallbackReply>>,
    /// Answers each question before `ask` returns.
    at_once: Mutex<Option<FallbackAnswer>>,
    /// How often the resolver said it stopped waiting.
    withdrawn: std::sync::atomic::AtomicUsize,
}

impl Asker {
    fn asked(&self) -> Vec<FallbackQuestion> {
        self.asked.lock().clone()
    }

    /// Answers the oldest question still open.
    fn answer(&self, answer: FallbackAnswer) {
        let reply = self.answers.lock().remove(0);
        reply.answer(answer);
    }

    /// Whether the oldest question still open is still waited for.
    fn wanted(&self) -> bool {
        self.answers.lock().first().is_some_and(FallbackReply::wanted)
    }
}

impl AskFallback for Asker {
    fn ask(&self, question: FallbackQuestion, reply: FallbackReply) {
        self.asked.lock().push(question);
        let at_once = *self.at_once.lock();
        match at_once {
            Some(answer) => reply.answer(answer),
            None => self.answers.lock().push(reply),
        }
    }

    fn withdrawn(&self) {
        self.withdrawn.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    }
}

/// `remote` in `ask` mode with `asker`, a fake system resolver behind it, and no probe
/// until `probe_every`.
fn asking(remote: &Remote, doh: bool, probe_every: Duration, proxy: bool) -> (Secure, Arc<Fake>, Arc<Asker>) {
    let fallback = Fake::new(SYSTEM_IP);
    let asker = Arc::new(Asker::default());
    let mut remote = remote.clone();
    if let Some(server) = remote.server.as_mut() {
        server.fallback = Fallback::Ask;
    }
    let secure = Secure::with(
        &remote,
        doh,
        fallback.clone(),
        Fake::new(SYSTEM_IP),
        probe_every,
        Some(asker.clone()),
        ProxyUse {
            in_use: proxy,
            ..ProxyUse::default()
        },
    )
    .unwrap();
    (secure, fallback, asker)
}

/// `ask`, a server that does not answer and one that refuses the connection: the lookup
/// fails at once with `FallbackPending` and nothing goes to the system resolver. The
/// lookups that come in while the question is open, of that name or another, fail the same
/// way and ask nothing new.
#[tokio::test]
async fn ask_fails_at_once_and_asks_once_per_outage() {
    for doh in [true, false] {
        let silent = serve(doh, &["dns.test"], Behaviour::Silent).await;
        let (_closed, closed_port) = closed_port().unwrap();
        for (port, what) in [(silent.port, "silent"), (closed_port, "closed")] {
            let (dns, fallback, asker) = asking(
                &remote(port, &silent.ca, doh, LOOPBACK, Fallback::Off),
                doh,
                PROBE_EVERY,
                false,
            );
            let first = lookup(&dns, "a.test", Purpose::Page).await;
            assert_eq!(first, Err(pending(FallbackReason::Unreachable)), "doh {doh}, {what}");
            let started = Instant::now();
            for host in ["a.test", "b.test"] {
                assert_eq!(
                    lookup(&dns, host, Purpose::Page).await,
                    Err(pending(FallbackReason::Unreachable)),
                    "doh {doh}, {what}, {host}"
                );
            }
            assert!(
                started.elapsed() < Duration::from_millis(400),
                "{:?}",
                started.elapsed()
            );
            assert_eq!(
                asker.asked(),
                [FallbackQuestion {
                    server: "dns.test".to_string(),
                    host: "a.test".to_string(),
                    reason: FallbackReason::Unreachable,
                    proxy: false,
                }],
                "doh {doh}, {what}"
            );
            assert!(fallback.asked().is_empty(), "{:?}", fallback.asked());
        }
    }
}

/// Allowed until the server is back: every name goes to the system resolver, without
/// another question.
#[tokio::test]
async fn until_recovered_lets_every_name_go_to_the_system_resolver() {
    let (_closed, port) = closed_port().unwrap();
    let (ca, _) = certificates(&["dns.test"], true);
    let (dns, fallback, asker) = asking(
        &remote(port, &ca, true, LOOPBACK, Fallback::Off),
        true,
        PROBE_EVERY,
        false,
    );
    assert_eq!(
        lookup(&dns, "a.test", Purpose::Page).await,
        Err(pending(FallbackReason::Unreachable))
    );
    asker.answer(FallbackAnswer::UntilRecovered);
    for host in ["a.test", "b.test"] {
        let answer = lookup(&dns, host, Purpose::Page).await.unwrap();
        assert_eq!(
            (answer.source, ips(&answer)),
            (Source::System, vec![SYSTEM_IP]),
            "{host}"
        );
    }
    assert_eq!(fallback.asked(), ["a.test", "b.test"]);
    assert_eq!(asker.asked().len(), 1);
}

/// Allowed for one name: that name goes to the system resolver, another asks again, and
/// fails with `FallbackPending` while that question is open.
#[tokio::test]
async fn this_name_lets_that_name_through_and_another_asks_again() {
    let (_closed, port) = closed_port().unwrap();
    let (ca, _) = certificates(&["dns.test"], false);
    let (dns, fallback, asker) = asking(
        &remote(port, &ca, false, LOOPBACK, Fallback::Off),
        false,
        PROBE_EVERY,
        false,
    );
    assert_eq!(
        lookup(&dns, "a.test", Purpose::Page).await,
        Err(pending(FallbackReason::Unreachable))
    );
    asker.answer(FallbackAnswer::ThisName);
    assert_eq!(
        lookup(&dns, "a.test", Purpose::Page).await.map(|a| a.source),
        Ok(Source::System)
    );
    assert_eq!(
        lookup(&dns, "b.test", Purpose::Page).await,
        Err(pending(FallbackReason::Unreachable))
    );
    assert_eq!(
        lookup(&dns, "c.test", Purpose::Page).await,
        Err(pending(FallbackReason::Unreachable))
    );
    let hosts: Vec<String> = asker.asked().into_iter().map(|q| q.host).collect();
    assert_eq!(hosts, ["a.test", "b.test"]);
    assert_eq!(fallback.asked(), ["a.test"]);
    // c.test waited behind b.test: it is asked about next.
    asker.answer(FallbackAnswer::ThisName);
    let hosts: Vec<String> = asker.asked().into_iter().map(|q| q.host).collect();
    assert_eq!(hosts, ["a.test", "b.test", "c.test"]);
    assert!(asker.asked().iter().all(|q| q.reason == FallbackReason::Unreachable));
}

/// Denied: the lookups of the outage fail as with `off`, and nothing is asked again.
#[tokio::test]
async fn deny_fails_the_rest_of_the_outage_without_asking_again() {
    let (_closed, port) = closed_port().unwrap();
    let (ca, _) = certificates(&["dns.test"], true);
    let (dns, fallback, asker) = asking(
        &refusing(remote(port, &ca, true, LOOPBACK, Fallback::Off)),
        true,
        PROBE_EVERY,
        false,
    );
    assert_eq!(
        lookup(&dns, "a.test", Purpose::Page).await,
        Err(pending(FallbackReason::Unreachable))
    );
    asker.answer(FallbackAnswer::Deny);
    for host in ["a.test", "b.test"] {
        let failed = lookup(&dns, host, Purpose::Page).await;
        assert!(matches!(failed, Err(ResolveError::Upstream(_))), "{host}: {failed:?}");
    }
    assert_eq!(asker.asked().len(), 1);
    assert!(fallback.asked().is_empty(), "{:?}", fallback.asked());
}

/// Lets `server` answer again and waits until a lookup through `dns` gets its answer.
async fn recover(server: &TestServer, dns: &Secure, probe_every: Duration) {
    server.set(Behaviour::Answer);
    tokio::time::sleep(probe_every).await;
    // This one is the probe; the server's answer to it ends the outage.
    let _ = lookup(dns, "a.test", Purpose::Page).await;
    for _ in 0..50 {
        tokio::time::sleep(Duration::from_millis(20)).await;
        let answer = lookup(dns, "a.test", Purpose::Page).await;
        if answer.is_ok_and(|answer| answer.source != Source::System) {
            return;
        }
    }
    panic!("the server did not come back");
}

/// The server answers again: what the user said is forgotten, a question still open is
/// dropped, and the next outage asks again.
#[tokio::test]
async fn an_answer_from_the_server_forgets_the_consent() {
    let server = serve(false, &["dns.test"], Behaviour::Silent).await;
    let probe_every = Duration::from_millis(600);
    let (dns, fallback, asker) = asking(
        &remote(server.port, &server.ca, false, LOOPBACK, Fallback::Off),
        false,
        probe_every,
        false,
    );
    // Left open: dropped when the server answers.
    assert_eq!(
        lookup(&dns, "a.test", Purpose::Page).await,
        Err(pending(FallbackReason::Unreachable))
    );
    recover(&server, &dns, probe_every).await;
    assert!(!asker.wanted(), "the open question was not dropped");
    // Said once, so the asker can take the question away without waiting for the next.
    assert_eq!(asker.withdrawn.load(std::sync::atomic::Ordering::Relaxed), 1);

    server.set(Behaviour::Silent);
    assert_eq!(
        lookup(&dns, "b.test", Purpose::Page).await,
        Err(pending(FallbackReason::Unreachable))
    );
    assert_eq!(asker.asked().len(), 2);
    asker.answers.lock().remove(0);
    asker.answer(FallbackAnswer::UntilRecovered);
    assert_eq!(
        lookup(&dns, "b.test", Purpose::Page).await.map(|a| a.source),
        Ok(Source::System)
    );
    recover(&server, &dns, probe_every).await;

    server.set(Behaviour::Silent);
    assert_eq!(
        lookup(&dns, "c.test", Purpose::Page).await,
        Err(pending(FallbackReason::Unreachable)),
        "the allow outlived the outage"
    );
    assert_eq!(asker.asked().len(), 3);
    let asked = fallback.asked();
    assert_eq!(asked.first().map(String::as_str), Some("b.test"));
    assert!(!asked.iter().any(|name| name == "c.test"), "{asked:?}");
}

/// A rejected certificate asks, with its own reason; once allowed, the system resolver
/// answers.
#[tokio::test]
async fn a_rejected_certificate_asks_with_ask() {
    for doh in [true, false] {
        let server = serve(doh, &["dns.test"], Behaviour::Answer).await;
        let (stranger, _) = certificates(&["dns.test"], doh);
        let (dns, fallback, asker) = asking(
            &remote(server.port, &stranger, doh, LOOPBACK, Fallback::Off),
            doh,
            PROBE_EVERY,
            false,
        );
        assert_eq!(
            lookup(&dns, "a.test", Purpose::Page).await,
            Err(pending(FallbackReason::CertificateRejected)),
            "doh {doh}"
        );
        let reasons: Vec<FallbackReason> = asker.asked().into_iter().map(|q| q.reason).collect();
        assert_eq!(reasons, [FallbackReason::CertificateRejected], "doh {doh}");
        assert!(fallback.asked().is_empty(), "{:?}", fallback.asked());
        asker.answer(FallbackAnswer::UntilRecovered);
        assert_eq!(
            lookup(&dns, "a.test", Purpose::Page).await.map(|a| a.source),
            Ok(Source::System)
        );
        assert!(server.asked().is_empty());
    }
}

/// The cache does not keep what the system resolver answers once the user allowed it, for
/// either reason and either allow.
#[tokio::test]
async fn an_allowed_fallback_answer_is_not_kept() {
    let server = serve(true, &["dns.test"], Behaviour::Answer).await;
    let (stranger, _) = certificates(&["dns.test"], true);
    let (_closed, closed_port) = closed_port().unwrap();
    for (port, what, reason) in [
        (server.port, "rejected", FallbackReason::CertificateRejected),
        (closed_port, "closed", FallbackReason::Unreachable),
    ] {
        for allow in [FallbackAnswer::UntilRecovered, FallbackAnswer::ThisName] {
            let (dns, fallback, asker) = asking(
                &remote(port, &stranger, true, LOOPBACK, Fallback::Off),
                true,
                PROBE_EVERY,
                false,
            );
            let cache = Cache::new(Arc::new(dns), CacheRules::default());
            assert_eq!(
                lookup(&cache, "a.test", Purpose::Page).await,
                Err(pending(reason)),
                "{what}, {allow:?}"
            );
            asker.answer(allow);
            for _ in 0..2 {
                let answer = lookup(&cache, "a.test", Purpose::Page).await.unwrap();
                assert_eq!(
                    (answer.source, answer.cached),
                    (Source::System, false),
                    "{what}, {allow:?}"
                );
            }
            assert_eq!(fallback.asked(), ["a.test", "a.test"], "{what}, {allow:?}");
        }
    }
}

/// An answer with an error is the answer with `ask` too: nothing is asked.
#[tokio::test]
async fn an_error_answer_asks_nothing() {
    for doh in [true, false] {
        let server = serve(doh, &["dns.test"], Behaviour::Answer).await;
        let (dns, fallback, asker) = asking(
            &remote(server.port, &server.ca, doh, LOOPBACK, Fallback::Off),
            doh,
            PROBE_EVERY,
            false,
        );
        assert_eq!(
            lookup(&dns, "nx.test", Purpose::Page).await,
            Err(ResolveError::NotFound)
        );
        let failed = lookup(&dns, "fail.test", Purpose::Page).await;
        assert!(matches!(failed, Err(ResolveError::Upstream(_))), "{failed:?}");
        assert!(asker.asked().is_empty(), "{:?}", asker.asked());
        assert!(fallback.asked().is_empty());
    }
}

/// `ask` with no one to ask fails as `off` does.
#[tokio::test]
async fn ask_without_an_asker_fails_like_off() {
    let (_closed, port) = closed_port().unwrap();
    let (ca, _) = certificates(&["dns.test"], true);
    let (dns, fallback) = secure(
        &refusing(remote(port, &ca, true, LOOPBACK, Fallback::Ask)),
        true,
        PROBE_EVERY,
    );
    for _ in 0..2 {
        let failed = lookup(&dns, "a.test", Purpose::Page).await;
        assert!(matches!(failed, Err(ResolveError::Upstream(_))), "{failed:?}");
    }
    assert!(fallback.asked().is_empty());
}

/// One family answers with an address and the other gets no answer: the address is the
/// answer. The timeout is per query, so the silent one does not take the other with it.
#[tokio::test]
async fn one_family_answering_is_the_answer() {
    for doh in [true, false] {
        let server = serve(doh, &["dns.test"], Behaviour::Answer).await;
        for retries in [0usize, 1] {
            let mut remote = remote(server.port, &server.ca, doh, LOOPBACK, Fallback::Off);
            remote.retries = retries;
            let (dns, _) = secure(&remote, doh, PROBE_EVERY);
            for (name, ip) in [
                ("v4.test", IpAddr::V4(Ipv4Addr::new(192, 0, 2, 1))),
                ("v6.test", IpAddr::V6(Ipv6Addr::new(0x2001, 0xdb8, 0, 0, 0, 0, 0, 1))),
            ] {
                let got = lookup(&dns, name, Purpose::Page).await;
                let ips: Vec<IpAddr> = got.iter().flat_map(|a| a.addrs.iter().map(|s| s.ip())).collect();
                assert_eq!(ips, [ip], "doh {doh} retries {retries} {name}: {got:?}");
            }
        }
    }
}

/// A server that takes the connection and never finishes the TLS handshake, and one that
/// never takes it off the listen queue: the try ends at `timeout`, not at hickory's 5 s
/// for a connection, and that is an outage that asks. A navigation waits 5 s for its
/// lookup, so a try that took longer would fail it on that instead.
#[tokio::test]
async fn a_server_that_never_finishes_the_handshake_is_an_outage_within_the_timeout() {
    for accepting in [true, false] {
        let listener = std::net::TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let port = listener.local_addr().unwrap().port();
        // Kept open, unaccepted, for the whole test.
        let mut _unaccepted = None;
        if accepting {
            std::thread::spawn(move || {
                let mut held = Vec::new();
                for stream in listener.incoming() {
                    let Ok(stream) = stream else { return };
                    held.push(stream);
                }
            });
        } else {
            _unaccepted = Some(listener);
        }
        let (ca, _) = certificates(&["dns.test"], true);
        let (dns, fallback, asker) = asking(
            &remote(port, &ca, true, LOOPBACK, Fallback::Off),
            true,
            PROBE_EVERY,
            false,
        );
        let started = Instant::now();
        let failed = lookup(&dns, "a.test", Purpose::Page).await;
        assert_eq!(
            failed,
            Err(pending(FallbackReason::Unreachable)),
            "accepting {accepting}"
        );
        assert!(
            started.elapsed() < Duration::from_secs(3),
            "accepting {accepting}: {:?}",
            started.elapsed()
        );
        let hosts: Vec<String> = asker.asked().into_iter().map(|q| q.host).collect();
        assert_eq!(hosts, ["a.test"]);
        assert!(fallback.asked().is_empty());
    }
}

/// A resolver that was replaced, by a settings change say, no longer waits for its
/// answer, and an answer that comes anyway changes nothing.
#[tokio::test]
async fn a_dropped_resolver_no_longer_wants_its_answer() {
    let (_closed, port) = closed_port().unwrap();
    let (ca, _) = certificates(&["dns.test"], true);
    let (dns, fallback, asker) = asking(
        &remote(port, &ca, true, LOOPBACK, Fallback::Off),
        true,
        PROBE_EVERY,
        false,
    );
    assert_eq!(
        lookup(&dns, "a.test", Purpose::Page).await,
        Err(pending(FallbackReason::Unreachable))
    );
    assert!(asker.wanted());
    drop(dns);
    assert!(!asker.wanted(), "the question of a dropped resolver is still wanted");
    // The reply it keeps does not keep the asker.
    assert_eq!(Arc::strong_count(&asker), 1);
    asker.answer(FallbackAnswer::UntilRecovered);
    assert!(fallback.asked().is_empty());
}

/// A resolver that goes with its question out says so once. One with nothing out, as the
/// server answered or the user did, says nothing more.
#[tokio::test]
async fn a_dropped_resolver_takes_its_open_question_back() {
    let withdrawn = |asker: &Asker| asker.withdrawn.load(std::sync::atomic::Ordering::Relaxed);
    let (_closed, port) = closed_port().unwrap();
    let (ca, _) = certificates(&["dns.test"], true);
    let remote_closed = remote(port, &ca, true, LOOPBACK, Fallback::Off);
    for (answers, want) in [(0, 1), (1, 1), (2, 0)] {
        let (dns, _fallback, asker) = asking(&remote_closed, true, PROBE_EVERY, false);
        for host in ["a.test", "b.test"] {
            let waits = lookup(&dns, host, Purpose::Page).await;
            assert_eq!(waits, Err(pending(FallbackReason::Unreachable)), "{host}");
        }
        for _ in 0..answers {
            asker.answer(FallbackAnswer::ThisName);
        }
        assert_eq!(withdrawn(&asker), 0, "{answers} answered");
        drop(dns);
        assert_eq!(withdrawn(&asker), want, "{answers} answered");
    }

    let server = serve(false, &["dns.test"], Behaviour::Silent).await;
    let probe_every = Duration::from_millis(600);
    let remote_back = remote(server.port, &server.ca, false, LOOPBACK, Fallback::Off);
    let (dns, _fallback, asker) = asking(&remote_back, false, probe_every, false);
    let _ = lookup(&dns, "a.test", Purpose::Page).await;
    recover(&server, &dns, probe_every).await;
    assert_eq!(withdrawn(&asker), 1);
    drop(dns);
    assert_eq!(withdrawn(&asker), 1, "taken back twice");
}

/// The answer is taken before `answer` returns: a lookup made right after it goes to the
/// system's resolver, without waiting for a task to run. The engine loads the tabs that
/// waited again right after.
#[tokio::test]
async fn an_answer_is_taken_at_once() {
    let (_closed, port) = closed_port().unwrap();
    let (ca, _) = certificates(&["dns.test"], false);
    let (dns, fallback, asker) = asking(
        &remote(port, &ca, false, LOOPBACK, Fallback::Off),
        false,
        PROBE_EVERY,
        false,
    );
    assert_eq!(
        lookup(&dns, "a.test", Purpose::Page).await,
        Err(pending(FallbackReason::Unreachable))
    );
    asker.answer(FallbackAnswer::ThisName);
    assert_eq!(
        lookup(&dns, "a.test", Purpose::Page).await.map(|a| a.source),
        Ok(Source::System)
    );
    assert_eq!(fallback.asked(), ["a.test"]);
}

/// A question whose reply is dropped unanswered, as when the asker goes away, is a no:
/// nobody is left to ask.
#[tokio::test]
async fn a_reply_dropped_unanswered_is_a_no() {
    let (_closed, port) = closed_port().unwrap();
    let (ca, _) = certificates(&["dns.test"], false);
    let (dns, fallback, asker) = asking(
        &refusing(remote(port, &ca, false, LOOPBACK, Fallback::Off)),
        false,
        PROBE_EVERY,
        false,
    );
    assert_eq!(
        lookup(&dns, "a.test", Purpose::Page).await,
        Err(pending(FallbackReason::Unreachable))
    );
    asker.answers.lock().clear();
    let failed = lookup(&dns, "b.test", Purpose::Page).await;
    assert!(matches!(failed, Err(ResolveError::Upstream(_))), "{failed:?}");
    assert_eq!(asker.asked().len(), 1);
    assert!(fallback.asked().is_empty());
}

/// A lookup whose try found no server, while another lookup heard it since: the outage
/// is over, so it fails with its error and asks nothing.
#[tokio::test]
async fn a_failure_read_after_the_server_answered_asks_nothing() {
    let (_closed, port) = closed_port().unwrap();
    let (ca, _) = certificates(&["dns.test"], false);
    let (dns, fallback, asker) = asking(
        &remote(port, &ca, false, LOOPBACK, Fallback::Off),
        false,
        PROBE_EVERY,
        false,
    );
    let tried = Instant::now();
    *dns.inner.answered.lock() = Some(Instant::now());
    let crate::Host::Name(name) = crate::Host::parse("a.test").unwrap() else {
        panic!("a.test is a name")
    };
    let failed = dns
        .inner
        .fall_back(
            ResolveError::Timeout,
            &name,
            Purpose::Page,
            FallbackReason::Unreachable,
            Some(tried),
        )
        .await;
    assert_eq!(failed, Err(ResolveError::Timeout));
    assert!(asker.asked().is_empty());
    assert!(fallback.asked().is_empty());
}

/// A question answered before `ask` returns: a no fails the lookup as `off` does, an
/// allow lets the system resolver answer it. Neither waits for an answer that came.
#[tokio::test]
async fn an_answer_given_at_once_is_the_lookups_answer() {
    for answer in [
        FallbackAnswer::Deny,
        FallbackAnswer::UntilRecovered,
        FallbackAnswer::ThisName,
    ] {
        let (_closed, port) = closed_port().unwrap();
        let (ca, _) = certificates(&["dns.test"], false);
        let (dns, fallback, asker) = asking(
            &refusing(remote(port, &ca, false, LOOPBACK, Fallback::Off)),
            false,
            PROBE_EVERY,
            false,
        );
        *asker.at_once.lock() = Some(answer);
        let got = lookup(&dns, "a.test", Purpose::Page).await;
        match answer {
            FallbackAnswer::Deny => {
                assert!(matches!(got, Err(ResolveError::Upstream(_))), "{got:?}");
                assert!(fallback.asked().is_empty());
            }
            _ => assert_eq!(got.map(|a| a.source), Ok(Source::System), "{answer:?}"),
        }
        assert_eq!(asker.asked().len(), 1, "{answer:?}");
    }
}

/// A lookup that finds the outage known, while the server answered since the lookup
/// started (a probe): the outage is over, so it fails with its error and asks nothing.
#[tokio::test]
async fn a_known_outage_read_after_the_server_answered_asks_nothing() {
    let (_closed, port) = closed_port().unwrap();
    let (ca, _) = certificates(&["dns.test"], false);
    let (dns, fallback, asker) = asking(
        &remote(port, &ca, false, LOOPBACK, Fallback::Off),
        false,
        PROBE_EVERY,
        false,
    );
    let tried = Instant::now();
    *dns.inner.outage.lock() = Some(Outage {
        error: ResolveError::Timeout,
        last_try: Instant::now(),
    });
    *dns.inner.answered.lock() = Some(Instant::now());
    let crate::Host::Name(name) = crate::Host::parse("a.test").unwrap() else {
        panic!("a.test is a name")
    };
    let failed = dns.inner.resolve_from(tried, &name, Purpose::Page).await;
    assert_eq!(failed, Err(ResolveError::Timeout));
    assert!(asker.asked().is_empty());
    assert!(fallback.asked().is_empty());
}

/// A no after "this name" for another name fails the other names for the rest of the
/// outage; the name allowed before stays allowed.
#[tokio::test]
async fn deny_after_this_name_keeps_the_allowed_name() {
    let (_closed, port) = closed_port().unwrap();
    let (ca, _) = certificates(&["dns.test"], false);
    let (dns, _fallback, asker) = asking(
        &refusing(remote(port, &ca, false, LOOPBACK, Fallback::Off)),
        false,
        PROBE_EVERY,
        false,
    );
    assert_eq!(
        lookup(&dns, "a.test", Purpose::Page).await,
        Err(pending(FallbackReason::Unreachable))
    );
    asker.answer(FallbackAnswer::ThisName);
    assert_eq!(
        lookup(&dns, "b.test", Purpose::Page).await,
        Err(pending(FallbackReason::Unreachable))
    );
    asker.answer(FallbackAnswer::Deny);
    assert_eq!(
        lookup(&dns, "a.test", Purpose::Page).await.map(|a| a.source),
        Ok(Source::System)
    );
    for host in ["b.test", "c.test"] {
        let failed = lookup(&dns, host, Purpose::Page).await;
        assert!(matches!(failed, Err(ResolveError::Upstream(_))), "{host}: {failed:?}");
    }
}

/// A name past the names that wait behind the question fails as with `off`: nothing would
/// ask about it. One already waiting still waits.
#[tokio::test]
async fn a_name_past_the_waiting_ones_fails_at_once() {
    let (_closed, port) = closed_port().unwrap();
    let (ca, _) = certificates(&["dns.test"], false);
    let (dns, _fallback, asker) = asking(
        &refusing(remote(port, &ca, false, LOOPBACK, Fallback::Off)),
        false,
        PROBE_EVERY,
        false,
    );
    assert_eq!(
        lookup(&dns, "a.test", Purpose::Page).await,
        Err(pending(FallbackReason::Unreachable))
    );
    for n in 0..MOST_WAITING {
        let host = format!("n{n}.test");
        assert_eq!(
            lookup(&dns, &host, Purpose::Page).await,
            Err(pending(FallbackReason::Unreachable)),
            "{host}"
        );
    }
    let failed = lookup(&dns, "past.test", Purpose::Page).await;
    assert!(matches!(failed, Err(ResolveError::Upstream(_))), "{failed:?}");
    assert_eq!(
        lookup(&dns, "n0.test", Purpose::Page).await,
        Err(pending(FallbackReason::Unreachable))
    );
    assert_eq!(asker.asked().len(), 1);
}

/// An allow while the server could not be reached does not cover a certificate it shows
/// once it can, and that is rejected: that asks again, with its own reason.
#[tokio::test]
async fn an_allow_while_unreachable_does_not_cover_a_rejected_certificate() {
    // Bound and not listening, so the server can listen on it later.
    let closed = tokio::net::TcpSocket::new_v4().unwrap();
    closed.bind((Ipv4Addr::LOCALHOST, 0).into()).unwrap();
    let port = closed.local_addr().unwrap().port();
    let (stranger, _) = certificates(&["dns.test"], false);
    let (dns, _fallback, asker) = asking(
        &remote(port, &stranger, false, LOOPBACK, Fallback::Off),
        false,
        Duration::ZERO,
        false,
    );
    assert_eq!(
        lookup(&dns, "a.test", Purpose::Page).await,
        Err(pending(FallbackReason::Unreachable))
    );
    asker.answer(FallbackAnswer::UntilRecovered);
    let _server = serve_on(closed.listen(16).unwrap(), false, &["dns.test"], Behaviour::Answer);
    // The probe meets the certificate and ends the outage; the lookups after it try the
    // server again.
    let deadline = Instant::now() + Duration::from_secs(3);
    let mut got = lookup(&dns, "b.test", Purpose::Page).await;
    while got != Err(pending(FallbackReason::CertificateRejected)) && Instant::now() < deadline {
        tokio::time::sleep(Duration::from_millis(20)).await;
        got = lookup(&dns, "b.test", Purpose::Page).await;
    }
    assert_eq!(got, Err(pending(FallbackReason::CertificateRejected)));
    let reasons: Vec<FallbackReason> = asker.asked().into_iter().map(|q| q.reason).collect();
    assert_eq!(
        reasons,
        [FallbackReason::Unreachable, FallbackReason::CertificateRejected]
    );
}

/// The question says whether a proxy is in use.
#[tokio::test]
async fn the_question_says_a_proxy_is_in_use() {
    let (_closed, port) = closed_port().unwrap();
    let (ca, _) = certificates(&["dns.test"], true);
    for proxy in [true, false] {
        let (dns, _, asker) = asking(
            &remote(port, &ca, true, LOOPBACK, Fallback::Off),
            true,
            PROBE_EVERY,
            proxy,
        );
        let _ = lookup(&dns, "a.test", Purpose::Page).await;
        let flags: Vec<bool> = asker.asked().into_iter().map(|q| q.proxy).collect();
        assert_eq!(flags, [proxy]);
    }
}
