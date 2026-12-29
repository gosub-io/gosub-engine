use super::*;

#[tokio::test]
async fn doh_and_dot_answer() {
    for doh in [true, false] {
        let server = serve(doh, &["dns.test"], Behaviour::Answer).await;
        let (dns, fallback) = secure(
            &remote(server.port, &server.ca, doh, LOOPBACK, Fallback::Silent),
            doh,
            PROBE_EVERY,
        );
        let answer = lookup(&dns, "a.test", Purpose::Page).await.unwrap();
        assert_eq!(
            ips(&answer),
            ["2001:db8::1".parse::<IpAddr>().unwrap(), "192.0.2.1".parse().unwrap()],
            "doh {doh}"
        );
        assert_eq!(answer.source, if doh { Source::Doh } else { Source::Dot });
        assert!(answer.valid_until.is_some());
        assert!(server.asked().iter().any(|name| name == "a.test"));
        assert!(fallback.asked().is_empty(), "{:?}", fallback.asked());
    }
}

/// Every query is padded to a multiple of 128 bytes (RFC 8467 section 4.1), so its size
/// tells the name's length only to the nearest block. The edge name is 128 bytes with an
/// empty padding option, and one byte more needs the next block; the long one is over 128
/// bytes unpadded. The alias is asked twice, for itself and for its target.
#[tokio::test]
async fn doh_and_dot_queries_are_padded_to_a_multiple_of_128_bytes() {
    let edge = format!("{}.{}.test", "x".repeat(63), "y".repeat(26));
    let over = format!("{}.{}.test", "x".repeat(63), "y".repeat(27));
    let long = format!("{0}.{0}.{0}.test", "z".repeat(63));
    for doh in [true, false] {
        let server = serve(doh, &["dns.test"], Behaviour::Answer).await;
        let (dns, _) = secure(
            &remote(server.port, &server.ca, doh, LOOPBACK, Fallback::Off),
            doh,
            PROBE_EVERY,
        );
        let names = [
            ("a.test", 128),
            (edge.as_str(), 128),
            (over.as_str(), 256),
            (long.as_str(), 256),
        ];
        for (name, size) in names {
            let _ = lookup(&dns, name, Purpose::Page).await;
            let asked: Vec<Asked> = server.asked.lock().iter().filter(|a| a.name == name).cloned().collect();
            assert_eq!(asked.len(), 2, "doh {doh} {name}: {asked:?}");
            assert!(
                asked.iter().all(|a| a.padded && a.size == size),
                "doh {doh} {name}: {asked:?}"
            );
        }
        lookup(&dns, "alias.test", Purpose::Page).await.unwrap();
        let asked = server.asked.lock().clone();
        assert!(asked.iter().any(|a| a.name == "alias.test"), "doh {doh}");
        assert!(
            asked.iter().all(|a| a.padded && a.size % 128 == 0),
            "doh {doh}: {asked:?}"
        );
    }
}

/// A server that answers with the alias only is asked for its target over the same
/// connection. A target that then gets no answer is a timeout, not an outage: the server
/// answered the alias.
#[tokio::test]
async fn an_alias_without_its_addresses_is_followed() {
    for doh in [true, false] {
        let server = serve(doh, &["dns.test"], Behaviour::Answer).await;
        let (dns, fallback) = secure(
            &remote(server.port, &server.ca, doh, LOOPBACK, Fallback::Silent),
            doh,
            PROBE_EVERY,
        );
        let answer = lookup(&dns, "alias.test", Purpose::Page).await.unwrap();
        assert_eq!(
            ips(&answer),
            ["2001:db8::1".parse::<IpAddr>().unwrap(), "192.0.2.1".parse().unwrap()],
            "doh {doh}"
        );
        assert_eq!(answer.source, if doh { Source::Doh } else { Source::Dot });

        assert_eq!(
            lookup(&dns, "toslow.test", Purpose::Page).await,
            Err(ResolveError::Timeout)
        );
        assert!(dns.inner.outage.lock().is_none(), "doh {doh}");
        assert!(fallback.asked().is_empty(), "{:?}", fallback.asked());
    }
}

/// An answer is never an outage, whatever it says: a filtering server may block a name
/// that way.
#[tokio::test]
async fn an_error_answer_does_not_fall_back() {
    for doh in [true, false] {
        let server = serve(doh, &["dns.test"], Behaviour::Answer).await;
        let (dns, fallback) = secure(
            &remote(server.port, &server.ca, doh, LOOPBACK, Fallback::Silent),
            doh,
            PROBE_EVERY,
        );
        assert_eq!(
            lookup(&dns, "nx.test", Purpose::Page).await,
            Err(ResolveError::NotFound)
        );
        let failed = lookup(&dns, "fail.test", Purpose::Page).await;
        assert!(
            matches!(&failed, Err(ResolveError::Upstream(e)) if e.contains("Server Failure")),
            "doh {doh}: {failed:?}"
        );
        assert!(fallback.asked().is_empty(), "{:?}", fallback.asked());
        // Not an outage either: the next lookup asks the server again.
        lookup(&dns, "a.test", Purpose::Page).await.unwrap();
    }
}

/// A certificate the trust store does not accept, or one for another name: it fails, and
/// never falls back. The certificate is checked against the server's name, not the
/// address it is reached at.
#[tokio::test]
async fn a_rejected_certificate_does_not_fall_back() {
    for doh in [true, false] {
        let server = serve(doh, &["dns.test"], Behaviour::Answer).await;
        let (stranger, _) = certificates(&["dns.test"], doh);
        let for_the_ip = serve(doh, &["127.0.0.1"], Behaviour::Answer).await;
        for (port, ca) in [(server.port, &stranger), (for_the_ip.port, &for_the_ip.ca)] {
            let (dns, fallback) = secure(&remote(port, ca, doh, LOOPBACK, Fallback::Silent), doh, PROBE_EVERY);
            let failed = lookup(&dns, "a.test", Purpose::Page).await;
            assert!(
                matches!(&failed, Err(ResolveError::Upstream(e)) if e.starts_with("the certificate of dns.test was rejected")),
                "doh {doh}: {failed:?}"
            );
            assert!(fallback.asked().is_empty(), "{:?}", fallback.asked());
        }
        assert!(server.asked().is_empty() && for_the_ip.asked().is_empty());
    }
}

/// A server that takes the query and never answers, and a port nothing listens on: with
/// `silent` the system resolver answers, with `off` the lookup fails.
#[tokio::test]
async fn an_unreachable_server_falls_back_only_with_silent() {
    for doh in [true, false] {
        let silent = serve(doh, &["dns.test"], Behaviour::Silent).await;
        let (_closed, closed_port) = closed_port().unwrap();
        for (port, what) in [(silent.port, "silent"), (closed_port, "closed")] {
            let (dns, fallback) = secure(
                &remote(port, &silent.ca, doh, LOOPBACK, Fallback::Silent),
                doh,
                PROBE_EVERY,
            );
            let answer = lookup(&dns, "a.test", Purpose::Page).await.unwrap();
            assert_eq!(answer.source, Source::System, "doh {doh}, {what}");
            assert_eq!(ips(&answer), [SYSTEM_IP]);
            assert_eq!(fallback.asked(), ["a.test"]);

            let (dns, fallback) = secure(
                &remote(port, &silent.ca, doh, LOOPBACK, Fallback::Off),
                doh,
                PROBE_EVERY,
            );
            let failed = lookup(&dns, "a.test", Purpose::Page).await;
            assert!(
                matches!(failed, Err(ResolveError::Timeout | ResolveError::Upstream(_))),
                "doh {doh}, {what}: {failed:?}"
            );
            assert!(fallback.asked().is_empty());
        }
    }
}

/// A DoH error status is an answer from the server, not an outage. Its body is the
/// server's text: kept, cut short.
#[tokio::test]
async fn a_doh_error_status_does_not_fall_back() {
    let server = serve(true, &["dns.test"], Behaviour::Unavailable).await;
    let (dns, fallback) = secure(
        &remote(server.port, &server.ca, true, LOOPBACK, Fallback::Silent),
        true,
        PROBE_EVERY,
    );
    let failed = lookup(&dns, "a.test", Purpose::Page).await;
    let want = format!("the DoH server answered 503 Service Unavailable: {}", "x".repeat(200));
    assert_eq!(failed, Err(ResolveError::Upstream(want)));
    assert!(fallback.asked().is_empty());
}

/// Two addresses, a rejected certificate at one and no answer at the other: hickory makes a
/// timeout of that, but it is a certificate failure, not an outage.
#[tokio::test]
async fn a_rejected_certificate_next_to_a_silent_server_is_still_a_certificate_failure() {
    for doh in [true, false] {
        let Some((v4, v6)) = both_loopbacks().await else { return };
        let bad = serve_on(v4, doh, &["dns.test"], Behaviour::Answer);
        let silent = serve_on(v6, doh, &["dns.test"], Behaviour::Silent);
        // Only the silent one's CA is trusted.
        let (dns, fallback) = secure(
            &remote(bad.port, &silent.ca, doh, BOTH_LOOPBACKS, Fallback::Silent),
            doh,
            PROBE_EVERY,
        );
        let failed = lookup(&dns, "a.test", Purpose::Page).await;
        assert!(
            matches!(&failed, Err(ResolveError::Upstream(e)) if e.starts_with("the certificate of dns.test was rejected")),
            "doh {doh}: {failed:?}"
        );
        assert!(fallback.asked().is_empty(), "{:?}", fallback.asked());
    }
}

/// During an outage a lookup does not wait for the server; after `probe_every` one lookup
/// tries it again, and its answer ends the outage.
#[tokio::test]
async fn an_outage_does_not_wait_and_ends_at_the_first_answer() {
    let server = serve(false, &["dns.test"], Behaviour::Silent).await;
    let probe_every = Duration::from_millis(800);
    let (dns, _) = secure(
        &remote(server.port, &server.ca, false, LOOPBACK, Fallback::Off),
        false,
        probe_every,
    );
    let first = lookup(&dns, "a.test", Purpose::Page).await;
    assert_eq!(first, Err(ResolveError::Timeout));
    let asked = server.asked().len();

    let started = Instant::now();
    assert_eq!(lookup(&dns, "a.test", Purpose::Page).await, Err(ResolveError::Timeout));
    // Asking the server would take the 500ms timeout.
    assert!(
        started.elapsed() < Duration::from_millis(400),
        "{:?}",
        started.elapsed()
    );
    assert_eq!(server.asked().len(), asked, "asked during the outage");

    server.set(Behaviour::Answer);
    tokio::time::sleep(probe_every).await;
    // This one goes to the fallback, and tries the server on the side.
    assert_eq!(lookup(&dns, "a.test", Purpose::Page).await, Err(ResolveError::Timeout));
    let mut answer = Err(ResolveError::Timeout);
    for _ in 0..50 {
        tokio::time::sleep(Duration::from_millis(20)).await;
        answer = lookup(&dns, "a.test", Purpose::Page).await;
        if answer.is_ok() {
            break;
        }
    }
    assert_eq!(answer.map(|a| a.source), Ok(Source::Dot));
}

/// No bootstrap address, and the server's name does not resolve when the resolver is
/// built: it is built anyway, the lookup is an outage, and it works once the name
/// resolves.
#[tokio::test]
async fn a_server_name_that_does_not_resolve_yet_is_an_outage() {
    let server = serve(true, &["dns.test"], Behaviour::Answer).await;
    let bootstrap = Fake::new(IpAddr::V4(Ipv4Addr::LOCALHOST));
    bootstrap.fail.store(true, Ordering::SeqCst);
    let (dns, _) = secure_over(
        &remote(server.port, &server.ca, true, &[], Fallback::Silent),
        true,
        bootstrap.clone(),
        Duration::ZERO,
    );
    assert!(bootstrap.asked().is_empty(), "looked up at build time");
    let answer = lookup(&dns, "a.test", Purpose::Page).await.unwrap();
    assert_eq!(answer.source, Source::System);
    assert_eq!(bootstrap.asked(), ["dns.test"]);

    bootstrap.fail.store(false, Ordering::SeqCst);
    let mut answer = lookup(&dns, "a.test", Purpose::Page).await.unwrap();
    for _ in 0..50 {
        if answer.source == Source::Doh {
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
        answer = lookup(&dns, "a.test", Purpose::Page).await.unwrap();
    }
    assert_eq!(answer.source, Source::Doh);
    assert!(server.asked().iter().any(|name| name == "a.test"));
}

/// The hosts file answers during an outage too.
#[tokio::test]
async fn the_hosts_file_answers_during_an_outage() {
    let server = serve(false, &["dns.test"], Behaviour::Silent).await;
    let mut remote = remote(server.port, &server.ca, false, LOOPBACK, Fallback::Off);
    remote.hosts = Some(b"192.0.2.50 h.test\n".to_vec());
    let (dns, _) = secure(&remote, false, PROBE_EVERY);
    assert_eq!(lookup(&dns, "a.test", Purpose::Page).await, Err(ResolveError::Timeout));
    let answer = lookup(&dns, "h.test", Purpose::Page).await.unwrap();
    assert_eq!(
        (answer.source, ips(&answer)),
        (Source::Hosts, vec!["192.0.2.50".parse().unwrap()])
    );
}

/// Without a bootstrap address the server's name is looked up again after an outage, and
/// after every probe that finds none: the address it had may be what stopped working.
#[tokio::test]
async fn the_server_name_is_looked_up_again_after_an_outage() {
    let server = serve(false, &["dns.test"], Behaviour::Answer).await;
    // Nothing answers DNS there.
    let bootstrap = Fake::new(IpAddr::V4(Ipv4Addr::new(192, 0, 2, 1)));
    let (dns, _) = secure_over(
        &remote(server.port, &server.ca, false, &[], Fallback::Off),
        false,
        bootstrap.clone(),
        Duration::ZERO,
    );
    assert!(lookup(&dns, "a.test", Purpose::Page).await.is_err());
    // A probe that still gets nowhere.
    for _ in 0..100 {
        if bootstrap.asked().len() >= 2 {
            break;
        }
        let _ = lookup(&dns, "a.test", Purpose::Page).await;
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    tokio::time::sleep(Duration::from_millis(700)).await;
    *bootstrap.ips.lock() = vec![IpAddr::V4(Ipv4Addr::LOCALHOST)];
    let mut answer = lookup(&dns, "a.test", Purpose::Page).await;
    for _ in 0..100 {
        if answer.is_ok() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
        answer = lookup(&dns, "a.test", Purpose::Page).await;
    }
    assert_eq!(answer.map(|a| a.source), Ok(Source::Dot));
    assert!(bootstrap.asked().len() >= 3, "{:?}", bootstrap.asked());
}

/// Without a bootstrap address the server's name is looked up again after its certificate was
/// rejected: a captive portal gave its own address for it, and is gone.
#[tokio::test]
async fn the_server_name_is_looked_up_again_after_a_rejected_certificate() {
    for doh in [true, false] {
        let Some((v4, v6)) = both_loopbacks().await else { return };
        let _portal = serve_on(v4, doh, &["portal.test"], Behaviour::Answer);
        let server = serve_on(v6, doh, &["dns.test"], Behaviour::Answer);
        let bootstrap = Fake::new(IpAddr::V4(Ipv4Addr::LOCALHOST));
        let (dns, fallback) = secure_over(
            &remote(server.port, &server.ca, doh, &[], Fallback::Silent),
            doh,
            bootstrap.clone(),
            PROBE_EVERY,
        );
        let failed = lookup(&dns, "a.test", Purpose::Page).await;
        assert!(
            matches!(&failed, Err(ResolveError::Upstream(e)) if e.starts_with("the certificate of dns.test was rejected")),
            "doh {doh}: {failed:?}"
        );
        *bootstrap.ips.lock() = vec![IpAddr::V6(Ipv6Addr::LOCALHOST)];
        let source = if doh { Source::Doh } else { Source::Dot };
        for host in ["a.test", "v4.test"] {
            let answer = lookup(&dns, host, Purpose::Page).await;
            assert_eq!(answer.map(|a| a.source), Ok(source), "doh {doh}, {host}");
        }
        assert_eq!(bootstrap.asked(), ["dns.test", "dns.test"], "doh {doh}");
        assert!(fallback.asked().is_empty(), "{:?}", fallback.asked());
    }
}

/// The same when what answers at the old address does not speak TLS.
#[tokio::test]
async fn the_server_name_is_looked_up_again_after_a_failed_handshake() {
    for doh in [true, false] {
        let Some((v4, v6)) = both_loopbacks().await else { return };
        tokio::spawn(async move {
            while let Ok((mut tcp, _)) = v4.accept().await {
                let mut hello = [0; 1024];
                let _ = tcp.read(&mut hello).await;
                let _ = tcp.write_all(b"HTTP/1.1 400 Bad Request\r\n\r\n").await;
            }
        });
        let server = serve_on(v6, doh, &["dns.test"], Behaviour::Answer);
        let bootstrap = Fake::new(IpAddr::V4(Ipv4Addr::LOCALHOST));
        let (dns, _) = secure_over(
            &remote(server.port, &server.ca, doh, &[], Fallback::Off),
            doh,
            bootstrap.clone(),
            PROBE_EVERY,
        );
        assert!(lookup(&dns, "a.test", Purpose::Page).await.is_err());
        assert!(dns.inner.outage.lock().is_none(), "doh {doh}: an outage");
        *bootstrap.ips.lock() = vec![IpAddr::V6(Ipv6Addr::LOCALHOST)];
        let answer = lookup(&dns, "a.test", Purpose::Page).await;
        let source = if doh { Source::Doh } else { Source::Dot };
        assert_eq!(answer.map(|a| a.source), Ok(source), "doh {doh}");
    }
}

/// Bootstrap addresses are the user's: a rejected certificate does not make the name looked
/// up.
#[tokio::test]
async fn bootstrap_addresses_stay_after_a_rejected_certificate() {
    let server = serve(true, &["dns.test"], Behaviour::Answer).await;
    let (stranger, _) = certificates(&["dns.test"], true);
    let bootstrap = Fake::new(SYSTEM_IP);
    let (dns, _) = secure_over(
        &remote(server.port, &stranger, true, LOOPBACK, Fallback::Off),
        true,
        bootstrap.clone(),
        PROBE_EVERY,
    );
    for _ in 0..2 {
        assert!(lookup(&dns, "a.test", Purpose::Page).await.is_err());
    }
    assert!(bootstrap.asked().is_empty(), "{:?}", bootstrap.asked());
}

/// The cache does not keep what the system resolver answers during an outage, with a TTL
/// override or without: once the server is back, it is asked.
#[tokio::test]
async fn a_fallback_answer_is_not_kept_past_the_outage() {
    for doh in [true, false] {
        for ttl_override in [None, Some(Duration::from_secs(86400))] {
            let server = serve(doh, &["dns.test"], Behaviour::Silent).await;
            let (dns, fallback) = secure(
                &remote(server.port, &server.ca, doh, LOOPBACK, Fallback::Silent),
                doh,
                Duration::ZERO,
            );
            let inner = Arc::clone(&dns.inner);
            let rules = CacheRules {
                ttl_override,
                ..CacheRules::default()
            };
            let cache = Cache::new(Arc::new(dns), rules);
            for _ in 0..2 {
                let answer = lookup(&cache, "a.test", Purpose::Page).await.unwrap();
                assert_eq!((answer.source, answer.cached), (Source::System, false), "doh {doh}");
            }
            assert_eq!(fallback.asked(), ["a.test", "a.test"]);

            server.set(Behaviour::Answer);
            for _ in 0..100 {
                if inner.outage.lock().is_none() {
                    break;
                }
                let _ = lookup(&cache, "nx.test", Purpose::Page).await;
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
            let source = if doh { Source::Doh } else { Source::Dot };
            for cached in [false, true] {
                let answer = lookup(&cache, "a.test", Purpose::Page).await.unwrap();
                assert_eq!(
                    (answer.source, answer.cached),
                    (source, cached),
                    "doh {doh}, {ttl_override:?}"
                );
            }
        }
    }
}

/// A listener on 127.0.0.1 and one on ::1, on the same port: a server has one port. `None`
/// without IPv6 loopback.
async fn both_loopbacks() -> Option<(TcpListener, TcpListener)> {
    for _ in 0..20 {
        let v4 = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
        let port = v4.local_addr().unwrap().port();
        match TcpListener::bind((Ipv6Addr::LOCALHOST, port)).await {
            Ok(v6) => return Some((v4, v6)),
            Err(e) if e.kind() == std::io::ErrorKind::AddrInUse => continue,
            Err(e) => {
                eprintln!("skipped: no IPv6 loopback ({e})");
                return None;
            }
        }
    }
    panic!("no port free on both loopback addresses");
}

/// A name the server is slow on, while it answers the rest: a timeout for that name, not
/// an outage for every name.
#[tokio::test]
async fn one_slow_name_is_not_an_outage() {
    // Answered with addresses, without, and with one query answered at once and the other
    // never: that one answer counts from when it came in.
    for other in ["a.test", "empty.test", "half.test"] {
        for doh in [true, false] {
            let server = serve(doh, &["dns.test"], Behaviour::Answer).await;
            let (dns, fallback) = secure(
                &remote(server.port, &server.ca, doh, LOOPBACK, Fallback::Silent),
                doh,
                PROBE_EVERY,
            );
            let dns = Arc::new(dns);
            let slow = tokio::spawn({
                let dns = Arc::clone(&dns);
                async move { lookup(&*dns, "slow.test", Purpose::Page).await }
            });
            tokio::time::sleep(Duration::from_millis(100)).await;
            let _ = lookup(&*dns, other, Purpose::Page).await;
            assert_eq!(slow.await.unwrap(), Err(ResolveError::Timeout), "{other}, doh {doh}");
            let answer = lookup(&*dns, "a.test", Purpose::Page).await.unwrap();
            assert_eq!(answer.source, if doh { Source::Doh } else { Source::Dot });
            assert!(fallback.asked().is_empty(), "{other}: {:?}", fallback.asked());
        }
    }
}

/// A reply that is no DNS message is no answer: it does not show the server is there for
/// a name that gets nothing.
#[tokio::test]
async fn a_reply_that_is_no_answer_does_not_keep_a_slow_name_from_an_outage() {
    let server = serve(true, &["dns.test"], Behaviour::Answer).await;
    let (dns, fallback) = secure(
        &remote(server.port, &server.ca, true, LOOPBACK, Fallback::Silent),
        true,
        PROBE_EVERY,
    );
    let dns = Arc::new(dns);
    let slow = tokio::spawn({
        let dns = Arc::clone(&dns);
        async move { lookup(&*dns, "slow.test", Purpose::Page).await }
    });
    tokio::time::sleep(Duration::from_millis(100)).await;
    let garbage = lookup(&*dns, "garbage.test", Purpose::Page).await;
    assert!(matches!(garbage, Err(ResolveError::Upstream(_))), "{garbage:?}");
    assert_eq!(slow.await.unwrap().map(|a| a.source), Ok(Source::System));
    assert_eq!(fallback.asked(), ["slow.test"]);
}

/// One query of a lookup answered, the other not: the server is there, so it is no
/// outage, whichever of the two went unanswered.
#[tokio::test]
async fn one_query_answered_is_not_an_outage() {
    for doh in [true, false] {
        let server = serve(doh, &["dns.test"], Behaviour::Answer).await;
        let (dns, fallback) = secure(
            &remote(server.port, &server.ca, doh, LOOPBACK, Fallback::Silent),
            doh,
            PROBE_EVERY,
        );
        for name in ["mixed.test", "mixed2.test", "half.test"] {
            let failed = lookup(&dns, name, Purpose::Page).await;
            assert!(failed.is_err(), "doh {doh}, {name}: {failed:?}");
        }
        assert!(fallback.asked().is_empty(), "doh {doh}: {:?}", fallback.asked());
        lookup(&dns, "a.test", Purpose::Page).await.unwrap();
    }
}

/// Any answer from the server ends an outage, an error included: the next lookup gets
/// what the server says.
#[tokio::test]
async fn an_error_answer_ends_an_outage() {
    let server = serve(true, &["dns.test"], Behaviour::Silent).await;
    let probe_every = Duration::from_millis(1000);
    let (dns, _) = secure(
        &remote(server.port, &server.ca, true, LOOPBACK, Fallback::Off),
        true,
        probe_every,
    );
    assert_eq!(lookup(&dns, "a.test", Purpose::Page).await, Err(ResolveError::Timeout));
    server.set(Behaviour::Answer);
    tokio::time::sleep(probe_every).await;
    // The probe, with a name that does not exist.
    assert_eq!(lookup(&dns, "nx.test", Purpose::Page).await, Err(ResolveError::Timeout));
    // Well before the next probe would be due.
    let mut answer = Err(ResolveError::Timeout);
    for _ in 0..25 {
        tokio::time::sleep(Duration::from_millis(20)).await;
        answer = lookup(&dns, "a.test", Purpose::Page).await;
        if answer.is_ok() {
            break;
        }
    }
    assert_eq!(answer.map(|a| a.source), Ok(Source::Doh));
}

/// An answer is an answer, even when another address of the server presented a
/// certificate that was rejected on the way.
#[tokio::test]
async fn an_answer_next_to_a_rejected_certificate_is_used() {
    for doh in [true, false] {
        let Some((v4, v6)) = both_loopbacks().await else { return };
        let good = serve_on(v4, doh, &["dns.test"], Behaviour::Answer);
        // Its CA is not trusted.
        let _bad = serve_on(v6, doh, &["dns.test"], Behaviour::Answer);
        let (dns, _) = secure(
            &remote(good.port, &good.ca, doh, BOTH_LOOPBACKS, Fallback::Off),
            doh,
            PROBE_EVERY,
        );
        for _ in 0..6 {
            let answer = lookup(&dns, "a.test", Purpose::Page).await;
            assert!(answer.is_ok(), "doh {doh}: {answer:?}");
        }
    }
}

/// An outage is logged when it starts, not for each lookup in it.
#[tokio::test]
async fn an_outage_is_logged_once() {
    let server = serve(false, &["dns.test"], Behaviour::Silent).await;
    let (dns, _) = secure(
        &remote(server.port, &server.ca, false, LOOPBACK, Fallback::Off),
        false,
        PROBE_EVERY,
    );
    // At once, so all five find the server unreachable.
    let dns = Arc::new(dns);
    let lookups: Vec<_> = (0..5)
        .map(|_| {
            let dns = Arc::clone(&dns);
            tokio::spawn(async move { lookup(&*dns, "a.test", Purpose::Page).await })
        })
        .collect();
    for lookup in lookups {
        assert_eq!(lookup.await.unwrap(), Err(ResolveError::Timeout));
    }
    assert_eq!(lookup(&*dns, "a.test", Purpose::Page).await, Err(ResolveError::Timeout));
    assert_eq!(dns.inner.logged.load(Ordering::SeqCst), 1);
}

/// A system resolver that takes `delay` to say a name does not resolve.
struct SlowFailing {
    delay: Duration,
    asked: AtomicUsize,
}

impl Resolver for SlowFailing {
    fn resolve(&self, _name: &Name, _purpose: Purpose) -> Resolving {
        self.asked.fetch_add(1, Ordering::SeqCst);
        let delay = self.delay;
        Box::pin(async move {
            tokio::time::sleep(delay).await;
            Err(ResolveError::Timeout)
        })
    }

    fn blocks(&self, _name: &Name) -> bool {
        false
    }

    fn flush(&self) {}
}

/// Lookups that come in together while the server's name does not resolve wait for one
/// lookup of the name, not each for one of their own.
#[tokio::test]
async fn lookups_at_once_share_the_failed_server_name_lookup() {
    for fallback in [Fallback::Off, Fallback::Silent] {
        let bootstrap = Arc::new(SlowFailing {
            delay: Duration::from_millis(300),
            asked: AtomicUsize::new(0),
        });
        let (ca, _) = certificates(&["dns.test"], true);
        let dns = Arc::new(
            secure_over(
                &remote(1, &ca, true, &[], fallback),
                true,
                bootstrap.clone(),
                PROBE_EVERY,
            )
            .0,
        );
        let started = Instant::now();
        let lookups: Vec<_> = (0..10)
            .map(|i| {
                let dns = Arc::clone(&dns);
                tokio::spawn(async move { lookup(&*dns, &format!("n{i}.test"), Purpose::Page).await })
            })
            .collect();
        for lookup in lookups {
            let answer = lookup.await.unwrap();
            assert_eq!(answer.is_ok(), fallback == Fallback::Silent, "{fallback:?}: {answer:?}");
        }
        assert!(
            started.elapsed() < Duration::from_millis(900),
            "{:?}",
            started.elapsed()
        );
        assert_eq!(bootstrap.asked.load(Ordering::SeqCst), 1, "{fallback:?}");
    }
}

/// An error answer is the server's answer, even when another address of the server
/// presented a certificate that was rejected on the way.
#[tokio::test]
async fn an_error_answer_next_to_a_rejected_certificate_is_the_answer() {
    for doh in [true, false] {
        let Some((v4, v6)) = both_loopbacks().await else { return };
        let good = serve_on(v4, doh, &["dns.test"], Behaviour::Answer);
        // Its CA is not trusted.
        let _bad = serve_on(v6, doh, &["dns.test"], Behaviour::Answer);
        let (dns, _) = secure(
            &remote(good.port, &good.ca, doh, BOTH_LOOPBACKS, Fallback::Off),
            doh,
            PROBE_EVERY,
        );
        for _ in 0..3 {
            let missing = lookup(&dns, "nx.test", Purpose::Page).await;
            assert_eq!(missing, Err(ResolveError::NotFound), "doh {doh}");
            let empty = lookup(&dns, "empty.test", Purpose::Page).await;
            assert_eq!(empty, Err(ResolveError::NoAddresses), "doh {doh}");
            let failed = lookup(&dns, "fail.test", Purpose::Page).await;
            assert!(
                matches!(&failed, Err(ResolveError::Upstream(e)) if !e.contains("certificate")),
                "doh {doh}: {failed:?}"
            );
        }
    }
}

/// The same name asked again while the first lookup of it waits shares its try, and its
/// verdict: a rejected certificate next to a silent address stays a certificate failure.
#[tokio::test]
async fn a_name_asked_again_while_it_is_asked_gets_the_certificate_failure() {
    for doh in [true, false] {
        for fallback_mode in [Fallback::Silent, Fallback::Off] {
            let Some((v4, v6)) = both_loopbacks().await else { return };
            // Its CA is not trusted.
            let bad = serve_on(v4, doh, &["dns.test"], Behaviour::Answer);
            let silent = serve_on(v6, doh, &["dns.test"], Behaviour::Silent);
            let (dns, fallback) = secure(
                &remote(bad.port, &silent.ca, doh, BOTH_LOOPBACKS, fallback_mode),
                doh,
                PROBE_EVERY,
            );
            let dns = Arc::new(dns);
            let first = tokio::spawn({
                let dns = Arc::clone(&dns);
                async move { lookup(&*dns, "a.test", Purpose::Page).await }
            });
            tokio::time::sleep(Duration::from_millis(150)).await;
            let second = lookup(&*dns, "a.test", Purpose::Page).await;
            for (which, result) in [("first", first.await.unwrap()), ("second", second)] {
                assert!(
                    matches!(&result, Err(ResolveError::Upstream(e)) if e.contains("certificate")),
                    "doh {doh}, {fallback_mode:?}, {which}: {result:?}"
                );
            }
            assert!(fallback.asked().is_empty(), "{:?}", fallback.asked());
            assert_eq!(dns.inner.logged.load(Ordering::SeqCst), 0);
        }
    }
}

/// A slow name asked again after the server answered another name: the try it joins was
/// sent before that answer, so it is no outage.
#[tokio::test]
async fn a_slow_name_asked_again_after_another_answer_is_not_an_outage() {
    for doh in [true, false] {
        for fallback_mode in [Fallback::Silent, Fallback::Off] {
            let server = serve(doh, &["dns.test"], Behaviour::Answer).await;
            let (dns, fallback) = secure(
                &remote(server.port, &server.ca, doh, LOOPBACK, fallback_mode),
                doh,
                PROBE_EVERY,
            );
            let dns = Arc::new(dns);
            let slow = || {
                let dns = Arc::clone(&dns);
                tokio::spawn(async move { lookup(&*dns, "slow.test", Purpose::Page).await })
            };
            let first = slow();
            tokio::time::sleep(Duration::from_millis(100)).await;
            lookup(&*dns, "a.test", Purpose::Page).await.unwrap();
            tokio::time::sleep(Duration::from_millis(100)).await;
            let second = slow();
            for result in [first.await.unwrap(), second.await.unwrap()] {
                assert_eq!(result, Err(ResolveError::Timeout), "doh {doh}, {fallback_mode:?}");
            }
            let answer = lookup(&*dns, "a.test", Purpose::Page).await.unwrap();
            assert_eq!(answer.source, if doh { Source::Doh } else { Source::Dot });
            assert!(fallback.asked().is_empty(), "{:?}", fallback.asked());
            assert_eq!(dns.inner.logged.load(Ordering::SeqCst), 0);
        }
    }
}

/// A system resolver that panics the first time it is asked.
struct PanicsOnce {
    panicked: AtomicBool,
    then: Arc<Fake>,
}

impl Resolver for PanicsOnce {
    fn resolve(&self, name: &Name, purpose: Purpose) -> Resolving {
        if !self.panicked.swap(true, Ordering::SeqCst) {
            panic!("the first lookup panics");
        }
        self.then.resolve(name, purpose)
    }

    fn blocks(&self, _name: &Name) -> bool {
        false
    }

    fn flush(&self) {}
}

/// A lookup that takes the result of a shared try only after a newer outage began does
/// not end that outage: the reply ended an outage when it came in, not when it is read.
#[tokio::test]
async fn an_answer_read_late_does_not_end_a_newer_outage() {
    let server = serve(false, &["dns.test"], Behaviour::Answer).await;
    let (dns, _) = secure(
        &remote(server.port, &server.ca, false, LOOPBACK, Fallback::Off),
        false,
        PROBE_EVERY,
    );
    let crate::Host::Name(name) = crate::Host::parse("a.test").unwrap() else {
        panic!("a.test is a name")
    };
    // Starts the try, and is not polled again until the end.
    let mut late = Box::pin({
        let inner = Arc::clone(&dns.inner);
        let name = name.clone();
        async move { inner.resolve(&name, Purpose::Page).await }
    });
    assert!((&mut late).now_or_never().is_none());
    // Shares the try and drives it to the answer.
    let inner = Arc::clone(&dns.inner);
    let first = tokio::spawn(async move { inner.resolve(&name, Purpose::Page).await });
    assert_eq!(first.await.unwrap().map(|a| a.source), Ok(Source::Dot));

    server.set(Behaviour::Silent);
    assert_eq!(lookup(&dns, "b.test", Purpose::Page).await, Err(ResolveError::Timeout));
    assert!(dns.inner.outage.lock().is_some());

    assert_eq!(late.await.map(|a| a.source), Ok(Source::Dot));
    assert!(dns.inner.outage.lock().is_some(), "the late reader ended the outage");
}

/// A certificate rejected by the probe ends an outage: the lookups after it fail on the
/// certificate instead of going to the system resolver.
#[tokio::test]
async fn a_rejected_certificate_ends_an_outage() {
    for doh in [true, false] {
        // Bound but not listening: connections are refused.
        let closed = tokio::net::TcpSocket::new_v4().unwrap();
        closed.set_reuseaddr(true).unwrap();
        closed.bind((Ipv4Addr::LOCALHOST, 0).into()).unwrap();
        let port = closed.local_addr().unwrap().port();
        let (trusted, _) = certificates(&["dns.test"], doh);
        let probe_every = Duration::from_millis(200);
        let (dns, fallback) = secure(
            &remote(port, &trusted, doh, LOOPBACK, Fallback::Silent),
            doh,
            probe_every,
        );
        let answer = lookup(&dns, "a.test", Purpose::Page).await.unwrap();
        assert_eq!(answer.source, Source::System, "doh {doh}");
        assert!(dns.inner.outage.lock().is_some());

        // The same port now has a server whose CA is not trusted.
        drop(closed);
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, port)).await.unwrap();
        let _stranger = serve_on(listener, doh, &["dns.test"], Behaviour::Answer);
        tokio::time::sleep(probe_every).await;
        // Falls back, and probes the server on the side.
        assert_eq!(
            lookup(&dns, "a.test", Purpose::Page).await.unwrap().source,
            Source::System
        );
        for _ in 0..50 {
            if dns.inner.outage.lock().is_none() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        assert!(dns.inner.outage.lock().is_none(), "doh {doh}: the outage did not end");
        let asked = fallback.asked().len();
        let failed = lookup(&dns, "a.test", Purpose::Page).await;
        assert!(
            matches!(&failed, Err(ResolveError::Upstream(e)) if e.starts_with("the certificate of dns.test was rejected")),
            "doh {doh}: {failed:?}"
        );
        assert_eq!(fallback.asked().len(), asked);
    }
}

/// A try that panics costs that lookup, not every later lookup of the name.
#[tokio::test]
async fn a_try_that_panics_is_taken_off_the_list() {
    let server = serve(false, &["dns.test"], Behaviour::Answer).await;
    let bootstrap = Arc::new(PanicsOnce {
        panicked: AtomicBool::new(false),
        then: Fake::new(IpAddr::V4(Ipv4Addr::LOCALHOST)),
    });
    let (dns, _) = secure_over(
        &remote(server.port, &server.ca, false, &[], Fallback::Off),
        false,
        bootstrap,
        PROBE_EVERY,
    );
    let first = lookup(&dns, "a.test", Purpose::Page).await;
    assert!(
        matches!(&first, Err(ResolveError::Upstream(e)) if e.contains("the lookup stopped")),
        "{first:?}"
    );
    assert!(dns.inner.asking.lock().is_empty());
    let answer = lookup(&dns, "a.test", Purpose::Page).await.unwrap();
    assert_eq!(answer.source, Source::Dot);
}

/// A try still running when the runtime stops does not keep the resolver alive.
#[test]
fn a_try_cut_short_by_the_runtime_lets_the_resolver_go() {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let inner = runtime.block_on(async {
        let server = serve(false, &["dns.test"], Behaviour::Silent).await;
        let (dns, _) = secure(
            &remote(server.port, &server.ca, false, LOOPBACK, Fallback::Off),
            false,
            PROBE_EVERY,
        );
        let inner = Arc::downgrade(&dns.inner);
        tokio::spawn(async move { lookup(&dns, "a.test", Purpose::Page).await });
        tokio::time::sleep(Duration::from_millis(100)).await;
        inner
    });
    drop(runtime);
    assert_eq!(inner.strong_count(), 0);
}

/// An error answer that a retry then gets no answer for is still an answer: hickory
/// returns the last error, a timeout, but the server was there.
#[tokio::test]
async fn an_error_answer_before_a_retry_times_out_is_not_an_outage() {
    for doh in [true, false] {
        let server = serve(doh, &["dns.test"], Behaviour::Answer).await;
        let mut remote = remote(server.port, &server.ca, doh, LOOPBACK, Fallback::Silent);
        remote.retries = 1;
        let (dns, fallback) = secure(&remote, doh, PROBE_EVERY);
        let failed = lookup(&dns, "once.test", Purpose::Page).await;
        assert!(failed.is_err(), "doh {doh}: {failed:?}");
        assert!(fallback.asked().is_empty(), "doh {doh}: {:?}", fallback.asked());
        assert_eq!(dns.inner.logged.load(Ordering::SeqCst), 0);
    }
}

/// A SERVFAIL from one address of the server next to an address that is silent: hickory
/// ranks the timeout above the SERVFAIL, but the server answered.
#[tokio::test]
async fn an_error_answer_next_to_a_silent_address_is_not_an_outage() {
    for doh in [true, false] {
        let Some((v4, v6)) = both_loopbacks().await else { return };
        let answering = serve_on(v4, doh, &["dns.test"], Behaviour::Answer);
        let silent = serve_on(v6, doh, &["dns.test"], Behaviour::Silent);
        let mut remote = remote(answering.port, &answering.ca, doh, BOTH_LOOPBACKS, Fallback::Silent);
        remote.test_roots.push(silent.ca.clone());
        let (dns, fallback) = secure(&remote, doh, PROBE_EVERY);
        let failed = lookup(&dns, "fail.test", Purpose::Page).await;
        assert!(failed.is_err(), "doh {doh}: {failed:?}");
        assert!(fallback.asked().is_empty(), "doh {doh}: {:?}", fallback.asked());
        assert_eq!(dns.inner.logged.load(Ordering::SeqCst), 0);
    }
}

/// One probe at a time: a probe that waits for its answer is not joined by another one
/// for the next name.
#[tokio::test]
async fn one_probe_runs_at_a_time() {
    let server = serve(false, &["dns.test"], Behaviour::Silent).await;
    let (dns, _) = secure(
        &remote(server.port, &server.ca, false, LOOPBACK, Fallback::Off),
        false,
        Duration::from_millis(50),
    );
    assert_eq!(lookup(&dns, "a.test", Purpose::Page).await, Err(ResolveError::Timeout));
    for i in 0..6 {
        tokio::time::sleep(Duration::from_millis(60)).await;
        let _ = lookup(&dns, &format!("p{i}.test"), Purpose::Page).await;
    }
    let probes: std::collections::BTreeSet<String> = server
        .asked()
        .into_iter()
        .filter(|name| name.starts_with('p'))
        .collect();
    assert_eq!(probes.len(), 1, "{probes:?}");
}

/// A probe that gets a reply that is no DNS message does not end the outage.
#[tokio::test]
async fn a_probe_with_a_reply_that_is_no_answer_does_not_end_the_outage() {
    let server = serve(true, &["dns.test"], Behaviour::Silent).await;
    let probe_every = Duration::from_millis(300);
    let (dns, fallback) = secure(
        &remote(server.port, &server.ca, true, LOOPBACK, Fallback::Silent),
        true,
        probe_every,
    );
    let answer = lookup(&dns, "a.test", Purpose::Page).await.unwrap();
    assert_eq!(answer.source, Source::System);
    server.set(Behaviour::Answer);
    tokio::time::sleep(probe_every).await;
    // The probe.
    lookup(&dns, "garbage.test", Purpose::Page).await.unwrap();
    tokio::time::sleep(Duration::from_millis(200)).await;
    let answer = lookup(&dns, "a.test", Purpose::Page).await.unwrap();
    assert_eq!(answer.source, Source::System);
    assert_eq!(fallback.asked(), ["a.test", "garbage.test", "a.test"]);
}

/// A probe answered with an error, whose retry then gets no answer: hickory returns the
/// timeout, but the server answered, and that ends the outage.
#[tokio::test]
async fn a_probe_answered_with_an_error_before_a_silent_retry_ends_the_outage() {
    for doh in [true, false] {
        let server = serve(doh, &["dns.test"], Behaviour::Silent).await;
        let mut remote = remote(server.port, &server.ca, doh, LOOPBACK, Fallback::Off);
        remote.retries = 1;
        let probe_every = Duration::from_millis(2500);
        let (dns, _) = secure(&remote, doh, probe_every);
        assert_eq!(lookup(&dns, "a.test", Purpose::Page).await, Err(ResolveError::Timeout));
        assert!(dns.inner.outage.lock().is_some());
        server.set(Behaviour::Answer);
        tokio::time::sleep(probe_every).await;
        // The probe: SERVFAIL for both queries at once, then each retry gets no answer.
        let _ = lookup(&dns, "once.test", Purpose::Page).await;
        tokio::time::sleep(Duration::from_millis(1200)).await;
        let heard = dns.inner.answered.lock().is_some();
        let outage = dns.inner.outage.lock().is_some();
        assert!(heard, "doh {doh}: the probe was not answered");
        assert!(
            !outage,
            "doh {doh}: the server answered the probe, the outage is still on"
        );
    }
}

/// A probe answered with an error by one address while the other stays silent: hickory
/// returns the timeout, but the server answered, and that ends the outage.
#[tokio::test]
async fn a_probe_answered_with_an_error_next_to_a_silent_address_ends_the_outage() {
    for doh in [true, false] {
        let Some((v4, v6)) = both_loopbacks().await else { return };
        let back = serve_on(v4, doh, &["dns.test"], Behaviour::Silent);
        let silent = serve_on(v6, doh, &["dns.test"], Behaviour::Silent);
        let mut remote = remote(back.port, &back.ca, doh, BOTH_LOOPBACKS, Fallback::Silent);
        remote.test_roots.push(silent.ca.clone());
        let probe_every = Duration::from_millis(1500);
        let (dns, fallback) = secure(&remote, doh, probe_every);
        let first = lookup(&dns, "a.test", Purpose::Page).await.unwrap();
        assert_eq!(first.source, Source::System);
        back.set(Behaviour::Answer);
        tokio::time::sleep(probe_every).await;
        let _ = lookup(&dns, "fail.test", Purpose::Page).await;
        tokio::time::sleep(Duration::from_millis(900)).await;
        let heard = dns.inner.answered.lock().is_some();
        let outage = dns.inner.outage.lock().is_some();
        let answer = lookup(&dns, "a.test", Purpose::Page).await.unwrap();
        assert_eq!(answer.source, if doh { Source::Doh } else { Source::Dot });
        assert_eq!(fallback.asked(), ["a.test", "fail.test"]);
        assert!(heard, "doh {doh}: the probe was not answered");
        assert!(
            !outage,
            "doh {doh}: the server answered the probe, the outage is still on"
        );
    }
}

/// A handshake signature that does not verify (the server has the certificate but not its
/// key) next to a silent address: a certificate failure, not an outage.
#[tokio::test]
async fn a_bad_handshake_signature_next_to_a_silent_address_is_a_certificate_failure() {
    for doh in [true, false] {
        let Some((v4, v6)) = both_loopbacks().await else { return };
        // A valid chain for dns.test, served with another key.
        let (ca, cert, _) = issue(&["dns.test"]);
        let config = server_config(cert, &KeyPair::generate().unwrap(), doh);
        let acceptor = tokio_rustls::TlsAcceptor::from(config);
        let port = v4.local_addr().unwrap().port();
        tokio::spawn(async move {
            while let Ok((tcp, _)) = v4.accept().await {
                let acceptor = acceptor.clone();
                tokio::spawn(async move {
                    let _ = acceptor.accept(tcp).await;
                });
            }
        });
        let silent = serve_on(v6, doh, &["dns.test"], Behaviour::Silent);
        let mut remote = remote(port, &ca, doh, BOTH_LOOPBACKS, Fallback::Silent);
        remote.test_roots.push(silent.ca.clone());
        let (dns, fallback) = secure(&remote, doh, PROBE_EVERY);
        let failed = lookup(&dns, "a.test", Purpose::Page).await;
        assert!(
            matches!(&failed, Err(ResolveError::Upstream(e)) if e.starts_with("the certificate of dns.test was rejected")),
            "doh {doh}: {failed:?}"
        );
        assert!(fallback.asked().is_empty(), "{:?}", fallback.asked());
    }
}

/// A try that fails late, on the addresses the server had before, leaves the client another
/// lookup built since for the new ones.
#[tokio::test]
async fn a_late_failure_does_not_drop_a_newer_client() {
    let (_closed, port) = closed_port().unwrap();
    let (ca, _) = certificates(&["dns.test"], false);
    let bootstrap = Fake::new(IpAddr::V4(Ipv4Addr::LOCALHOST));
    let (dns, _) = secure_over(
        &remote(port, &ca, false, &[], Fallback::Off),
        false,
        bootstrap.clone(),
        PROBE_EVERY,
    );
    let build = || async { dns.inner.client().await.unwrap_or_else(|e| panic!("{e:?}")) };
    let old = build().await;
    dns.inner.forget_addresses(&old);
    let new = build().await;
    assert_eq!(bootstrap.asked().len(), 2);
    dns.inner.forget_addresses(&old);
    let flushes = dns.inner.flushes.load(Ordering::SeqCst);
    assert!(dns
        .inner
        .started(Instant::now(), flushes, &ResolveError::Timeout, Some(&old)));
    assert!(Arc::ptr_eq(&build().await, &new), "the newer client was dropped");
    dns.inner.forget_addresses(&new);
    build().await;
    assert_eq!(bootstrap.asked().len(), 3);
}

/// The cache does not keep a name the system resolver knows no addresses for either: the server
/// may know it.
#[tokio::test]
async fn a_failed_fallback_is_not_kept() {
    let (_closed, port) = closed_port().unwrap();
    let (ca, _) = certificates(&["dns.test"], false);
    for not_found in [true, false] {
        let (dns, fallback) = secure(
            &remote(port, &ca, false, LOOPBACK, Fallback::Silent),
            false,
            PROBE_EVERY,
        );
        fallback.ips.lock().clear();
        fallback.fail.store(not_found, Ordering::SeqCst);
        let cache = Cache::new(Arc::new(dns), CacheRules::default());
        for _ in 0..2 {
            let failed = lookup(&cache, "a.test", Purpose::Page).await;
            assert!(matches!(failed, Err(ResolveError::Upstream(_))), "{failed:?}");
        }
        assert_eq!(fallback.asked(), ["a.test", "a.test"], "not found {not_found}");
    }
}

/// A lookup after a flush does not join a query from before it, and that query's end does not
/// take the newer one off the list. Without a bootstrap address the server's name is looked up
/// again too.
#[tokio::test]
async fn a_lookup_after_a_flush_asks_again() {
    for bootstrap_ips in [LOOPBACK, &[]] {
        let server = serve(false, &["dns.test"], Behaviour::Silent).await;
        let mut settings = remote(server.port, &server.ca, false, bootstrap_ips, Fallback::Off);
        settings.timeout = Duration::from_secs(3);
        let bootstrap = Fake::new(IpAddr::V4(Ipv4Addr::LOCALHOST));
        let (dns, _) = secure_over(&settings, false, bootstrap.clone(), PROBE_EVERY);
        let dns = Arc::new(dns);
        let start = || {
            let dns = Arc::clone(&dns);
            tokio::spawn(async move { lookup(&*dns, "a.test", Purpose::Page).await })
        };
        let queries = || server.asked().len();
        let first = start();
        while queries() < 2 {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        dns.flush();
        server.set(Behaviour::Answer);
        let answer = lookup(&*dns, "a.test", Purpose::Page).await;
        assert_eq!(answer.map(|a| a.source), Ok(Source::Dot));
        assert_eq!(queries(), 4, "A and AAAA, twice");
        let looked_up = if bootstrap_ips.is_empty() { 2 } else { 0 };
        assert_eq!(bootstrap.asked().len(), looked_up);
        first.abort();
    }
}

/// A lookup after a flush tries the server again, in an outage and when a try from before the
/// flush fails after it.
#[tokio::test]
async fn a_flush_ends_an_outage() {
    for fallback in [Fallback::Off, Fallback::Silent] {
        for known in [true, false] {
            let case = format!("{fallback:?}, known {known}");
            let server = serve(false, &["dns.test"], Behaviour::Silent).await;
            let mut settings = remote(server.port, &server.ca, false, LOOPBACK, fallback);
            settings.timeout = Duration::from_millis(500);
            let (dns, _) = secure(&settings, false, PROBE_EVERY);
            let dns = Arc::new(dns);
            let first = {
                let dns = Arc::clone(&dns);
                tokio::spawn(async move { lookup(&*dns, "a.test", Purpose::Page).await })
            };
            while server.asked().len() < 2 {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
            if !known {
                dns.flush();
            }
            let failed = first.await.unwrap();
            assert_eq!(failed.is_ok(), fallback == Fallback::Silent, "{case}: {failed:?}");
            assert_eq!(dns.inner.outage.lock().is_some(), known, "{case}");
            if known {
                dns.flush();
            }
            server.set(Behaviour::Answer);
            let answer = lookup(&*dns, "a.test", Purpose::Page).await;
            assert_eq!(answer.map(|a| a.source), Ok(Source::Dot), "{case}");
        }
    }
}

/// A flush while the server's name is looked up: the client that lookup gives is only for the
/// try that started it, the next one looks the name up again.
#[tokio::test]
async fn a_flush_while_the_server_name_is_looked_up_counts() {
    let server = serve(false, &["dns.test"], Behaviour::Answer).await;
    let wait = Arc::new(tokio::sync::Notify::new());
    let bootstrap = Fake::waiting(IpAddr::V4(Ipv4Addr::LOCALHOST), Arc::clone(&wait));
    let (dns, _) = secure_over(
        &remote(server.port, &server.ca, false, &[], Fallback::Off),
        false,
        bootstrap.clone(),
        PROBE_EVERY,
    );
    let dns = Arc::new(dns);
    let start = || {
        let dns = Arc::clone(&dns);
        tokio::spawn(async move { lookup(&*dns, "a.test", Purpose::Page).await })
    };
    let first = start();
    while bootstrap.asked().is_empty() {
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    dns.flush();
    let second = start();
    let go = tokio::spawn(async move {
        loop {
            wait.notify_one();
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    });
    for lookup in [first, second] {
        assert_eq!(lookup.await.unwrap().map(|a| a.source), Ok(Source::Dot));
    }
    go.abort();
    assert_eq!(bootstrap.asked().len(), 2, "the client from before the flush was kept");
    assert_eq!(server.asked().len(), 4, "A and AAAA, twice");
}

/// A lookup of the server's name that fails after a flush, but started before it, is not the
/// answer for a lookup after the flush.
#[tokio::test]
async fn a_failed_server_name_lookup_is_not_shared_across_a_flush() {
    let bootstrap = Arc::new(SlowFailing {
        delay: Duration::from_millis(300),
        asked: AtomicUsize::new(0),
    });
    let (ca, _) = certificates(&["dns.test"], false);
    let settings = remote(1, &ca, false, &[], Fallback::Off);
    let dns = Arc::new(secure_over(&settings, false, bootstrap.clone(), PROBE_EVERY).0);
    let start = || {
        let dns = Arc::clone(&dns);
        tokio::spawn(async move { lookup(&*dns, "a.test", Purpose::Page).await })
    };
    let first = start();
    while bootstrap.asked.load(Ordering::SeqCst) == 0 {
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    dns.flush();
    let second = start();
    for lookup in [first, second] {
        assert!(lookup.await.unwrap().is_err());
    }
    assert_eq!(bootstrap.asked.load(Ordering::SeqCst), 2);
}

/// The end of a try from before a flush leaves the newer one for its name on the list.
#[tokio::test]
async fn an_old_try_does_not_take_a_newer_one_off_the_list() {
    let (_closed, port) = closed_port().unwrap();
    let (ca, _) = certificates(&["dns.test"], false);
    let (dns, _) = secure(&remote(port, &ca, false, LOOPBACK, Fallback::Off), false, PROBE_EVERY);
    let attempt = || -> Attempt { async { Err(Failure::outage(ResolveError::Timeout)) }.boxed().shared() };
    let (old, new) = (attempt(), attempt());
    let started = |attempt: &Attempt| Asking {
        inner: Arc::clone(&dns.inner),
        key: "a.test".to_string(),
        attempt: attempt.clone(),
    };
    dns.inner.asking.lock().insert("a.test".to_string(), new.clone());
    drop(started(&old));
    assert_eq!(dns.inner.asking.lock().len(), 1);
    drop(started(&new));
    assert!(dns.inner.asking.lock().is_empty());
}

/// An A record in the answer to an AAAA query is not an address of the name.
#[tokio::test]
async fn a_record_of_another_type_is_not_used() {
    for doh in [true, false] {
        let server = serve(doh, &["dns.test"], Behaviour::Answer).await;
        let (dns, _) = secure(
            &remote(server.port, &server.ca, doh, LOOPBACK, Fallback::Off),
            doh,
            PROBE_EVERY,
        );
        let answer = lookup(&dns, "wrong.test", Purpose::Page).await.unwrap();
        assert_eq!(ips(&answer), [IpAddr::V4(Ipv4Addr::new(192, 0, 2, 1))], "doh {doh}");
    }
}

/// With `silent`, a lookup whose try found no server while another lookup heard it since: the
/// outage is over, so the name does not go to the system resolver.
#[tokio::test]
async fn a_failure_read_after_the_server_answered_does_not_fall_back() {
    let (_closed, port) = closed_port().unwrap();
    let (ca, _) = certificates(&["dns.test"], false);
    let (dns, fallback) = secure(
        &remote(port, &ca, false, LOOPBACK, Fallback::Silent),
        false,
        PROBE_EVERY,
    );
    let tried = Instant::now();
    let name = crate::testing::name("a.test");
    let read = || {
        dns.inner.fall_back(
            ResolveError::Timeout,
            &name,
            Purpose::Page,
            FallbackReason::Unreachable,
            Some(tried),
        )
    };
    assert_eq!(read().await.map(|a| a.source), Ok(Source::System));
    *dns.inner.answered.lock() = Some(Instant::now());
    assert_eq!(read().await, Err(ResolveError::Timeout));
    assert_eq!(fallback.asked(), ["a.test"]);
}
