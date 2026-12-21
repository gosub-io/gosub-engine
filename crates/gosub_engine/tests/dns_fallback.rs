//! `dns.remote.fallback = ask`: a navigation that failed waiting for the user's answer is
//! started again once the user allows the system's resolver, and only then.

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)] // a test that cannot set up must fail loudly

use std::sync::Arc;
use std::time::Duration;

use gosub_config::settings::Setting;
use gosub_engine::cookies::DefaultCookieJar;
use gosub_engine::events::{DnsFallbackAnswer, DnsFallbackReason, EngineEvent, NavigationEvent, TabCommand};
use gosub_engine::storage::{InMemoryLocalStore, InMemorySessionStore, PartitionPolicy, StorageService};
use gosub_engine::tab::TabId;
use gosub_engine::zone::{DnsCache, ZoneServices};
use gosub_engine::{EngineConfig, GosubEngine};
use gosub_render_pipeline::render::backends::null::NullBackend;
use gosub_render_pipeline::render::DefaultCompositor;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::sync::broadcast::{error::RecvError, Receiver};

fn services() -> ZoneServices {
    ZoneServices {
        storage: Arc::new(StorageService::new(
            Arc::new(InMemoryLocalStore::new()),
            Arc::new(InMemorySessionStore::new()),
        )),
        cookie_store: None,
        cookie_jar: Some(DefaultCookieJar::new().into()),
        partition_policy: PartitionPolicy::None,
        places: None,
        dns_cache: DnsCache::Shared,
    }
}

/// An engine in `doh` mode, with `ask`, at a server whose port refuses the connection. The
/// socket holds the port.
fn engine() -> (GosubEngine, tokio::net::TcpSocket) {
    let closed = tokio::net::TcpSocket::new_v4().unwrap();
    closed.bind((std::net::Ipv4Addr::LOCALHOST, 0).into()).unwrap();
    let engine = engine_at(closed.local_addr().unwrap().port());
    (engine, closed)
}

/// An engine in `doh` mode, with `ask`, at a server on `port` on loopback.
fn engine_at(port: u16) -> GosubEngine {
    let engine = GosubEngine::new(
        Some(EngineConfig::default()),
        Arc::new(NullBackend::new()),
        Arc::new(DefaultCompositor::default()),
    );
    let url = format!("https://dns.test:{port}/q");
    let cfg = engine.settings();
    // In process: the network process's half is the isolation harness's.
    cfg.set_transient("security.network_process", Setting::Bool(false))
        .unwrap();
    for (key, value) in [
        ("dns.mode", "doh"),
        ("dns.remote.doh.url", &url),
        ("dns.remote.fallback", "ask"),
    ] {
        cfg.set_transient(key, Setting::String(value.to_string())).unwrap();
    }
    cfg.set_transient("dns.remote.bootstrap", Setting::Map(vec!["127.0.0.1".into()]))
        .unwrap();
    // The system's resolver reads the hosts file, not the DoH resolver.
    cfg.set_transient("dns.remote.use_hosts_file", Setting::Bool(false))
        .unwrap();
    engine
}

/// Answers the question out, as an embedder that saw its event does.
fn answer(engine: &GosubEngine, answer: DnsFallbackAnswer) {
    let token = engine.dns_fallback_question().expect("a question is out").token;
    engine.answer_dns_fallback(token, answer);
}

/// A server on `ip` that answers every request with `reply` (status line, headers, blank line
/// and body). Gives its port.
async fn serve(ip: std::net::IpAddr, reply: &'static str) -> u16 {
    serve_recording(ip, move |_| reply.to_string()).await.0
}

/// A server on `ip` that answers each request with what `reply` makes of its request line and
/// headers. Gives its port, and the requests it got.
async fn serve_recording(
    ip: std::net::IpAddr,
    reply: impl Fn(&str) -> String + Send + Sync + 'static,
) -> (u16, Arc<parking_lot::Mutex<Vec<String>>>) {
    let listener = tokio::net::TcpListener::bind((ip, 0)).await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let seen = Arc::new(parking_lot::Mutex::new(Vec::new()));
    let reply = Arc::new(reply);
    let requests = Arc::clone(&seen);
    tokio::spawn(async move {
        loop {
            let Ok((mut stream, _)) = listener.accept().await else {
                return;
            };
            let (reply, requests) = (Arc::clone(&reply), Arc::clone(&requests));
            tokio::spawn(async move {
                let mut buf = [0u8; 4096];
                let n = stream.read(&mut buf).await.unwrap_or(0);
                let request = String::from_utf8_lossy(&buf[..n]).to_string();
                let answer = reply(&request);
                requests.lock().push(request);
                let _ = stream.write_all(answer.as_bytes()).await;
                let _ = stream.shutdown().await;
            });
        }
    });
    (port, seen)
}

/// The requests among `seen` for the page at `/`: not the icon the engine asks for once the
/// page is in.
fn page_requests(seen: &parking_lot::Mutex<Vec<String>>) -> Vec<String> {
    seen.lock()
        .iter()
        .filter(|request| request.starts_with("GET / "))
        .cloned()
        .collect()
}

/// A 200 with `body` as HTML.
fn html(body: &str) -> String {
    format!(
        "HTTP/1.1 200 OK\r\nContent-Type: text/html\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    )
}

/// What the engine told, as far as these tests care.
#[derive(Debug, Clone, PartialEq)]
enum Told {
    Asked(String, DnsFallbackReason),
    Started(TabId, String),
    /// The tab, and whether the error says the lookup waits for the answer.
    Failed(TabId, bool),
    Finished(TabId),
}

/// What is told until `done` holds for it, for up to 10 s.
async fn told_until(events: &mut Receiver<EngineEvent>, done: impl Fn(&[Told]) -> bool) -> Vec<Told> {
    collect(events, Duration::from_secs(10), done).await
}

/// What is told within `wait`: for what must not happen.
async fn told_within(events: &mut Receiver<EngineEvent>, wait: Duration) -> Vec<Told> {
    collect(events, wait, |_| false).await
}

async fn collect(events: &mut Receiver<EngineEvent>, wait: Duration, done: impl Fn(&[Told]) -> bool) -> Vec<Told> {
    let mut seen = Vec::new();
    let deadline = tokio::time::Instant::now() + wait;
    while !done(&seen) {
        let event = match tokio::time::timeout_at(deadline, events.recv()).await {
            Err(_) => break,
            Ok(Err(RecvError::Lagged(_))) => continue,
            Ok(Err(RecvError::Closed)) => panic!("event bus closed"),
            Ok(Ok(event)) => event,
        };
        match event {
            EngineEvent::DnsFallbackAsked { host, reason, .. } => seen.push(Told::Asked(host, reason)),
            EngineEvent::Navigation {
                tab_id,
                event: NavigationEvent::Started { url, .. },
            } => seen.push(Told::Started(tab_id, url.to_string())),
            EngineEvent::Navigation {
                tab_id,
                event: NavigationEvent::Failed { error, .. },
            } => seen.push(Told::Failed(
                tab_id,
                format!("{error:?}").contains("waits for your answer"),
            )),
            EngineEvent::Navigation {
                tab_id,
                event: NavigationEvent::Finished { .. },
            } => seen.push(Told::Finished(tab_id)),
            _ => {}
        }
    }
    seen
}

/// Whether `tab` failed among what was told.
fn failed(tab: TabId) -> impl Fn(&[Told]) -> bool {
    move |told| told.iter().any(|t| matches!(t, Told::Failed(id, _) if *id == tab))
}

/// Whether `tab` finished a page among what was told.
fn finished(tab: TabId) -> impl Fn(&[Told]) -> bool {
    move |told| told.contains(&Told::Finished(tab))
}

/// Each tab fails waiting for the answer and the first name is asked about; `ThisName` starts
/// that tab's navigation again and asks about the next name; `Deny` starts nothing and asks no
/// more.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_allow_starts_the_failed_navigation_again_and_a_deny_does_not() {
    let (mut engine, _closed) = engine();
    let task = tokio::spawn(engine.start().expect("engine start"));
    engine.set_dns_fallback_prompt(true).await;
    let mut events = engine.subscribe_events();
    let mut zone = engine.zone_builder().services(services()).create().expect("zone");

    let a = zone.tab_builder().create().await.expect("tab");
    a.navigate("http://a.test/").await.unwrap();
    let got = told_until(&mut events, failed(a.tab_id)).await;
    assert_eq!(
        got,
        [
            Told::Started(a.tab_id, "http://a.test/".into()),
            Told::Asked("a.test".into(), DnsFallbackReason::Unreachable),
            Told::Failed(a.tab_id, true),
        ]
    );
    let b = zone.tab_builder().create().await.expect("tab");
    b.navigate("http://b.test/").await.unwrap();
    // The question about a.test is still out: b.test waits behind it.
    let got = told_until(&mut events, failed(b.tab_id)).await;
    assert_eq!(
        got,
        [
            Told::Started(b.tab_id, "http://b.test/".into()),
            Told::Failed(b.tab_id, true)
        ]
    );

    answer(&engine, DnsFallbackAnswer::ThisName);
    let got = told_until(&mut events, failed(a.tab_id)).await;
    assert!(
        got.contains(&Told::Asked("b.test".into(), DnsFallbackReason::Unreachable)),
        "{got:?}"
    );
    assert!(
        got.contains(&Told::Started(a.tab_id, "http://a.test/".into())),
        "{got:?}"
    );
    // a.test is not a name the system resolver knows either: started again, it fails on that.
    assert!(got.contains(&Told::Failed(a.tab_id, false)), "{got:?}");
    assert!(
        !got.iter()
            .any(|t| matches!(t, Told::Started(tab, _) if *tab == b.tab_id)),
        "{got:?}"
    );

    answer(&engine, DnsFallbackAnswer::Deny);
    assert_eq!(told_within(&mut events, Duration::from_secs(1)).await, []);
    // Denied for the rest of the outage: no question, and the lookup fails as with `off`.
    b.navigate("http://b.test/").await.unwrap();
    let got = told_until(&mut events, failed(b.tab_id)).await;
    assert_eq!(
        got,
        [
            Told::Started(b.tab_id, "http://b.test/".into()),
            Told::Failed(b.tab_id, false)
        ]
    );

    let _ = engine.shutdown().await;
    task.abort();
}

/// A navigation and a subresource fail on the same name in one outage: the allow starts the
/// navigation again, and not the page whose subresource failed. A tab that navigated
/// elsewhere since is not sent back either.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn only_a_failed_navigation_is_started_again() {
    let (mut engine, _closed) = engine();
    let task = tokio::spawn(engine.start().expect("engine start"));
    engine.set_dns_fallback_prompt(true).await;
    let mut events = engine.subscribe_events();
    let mut zone = engine.zone_builder().services(services()).create().expect("zone");

    let navigation = zone.tab_builder().create().await.expect("tab");
    navigation.navigate("http://n.test/").await.unwrap();
    let got = told_until(&mut events, failed(navigation.tab_id)).await;
    assert!(got.contains(&Told::Failed(navigation.tab_id, true)), "{got:?}");

    let page = zone.tab_builder().create().await.expect("tab");
    page.navigate("data:text/html,<title>P</title><img src='http://n.test/x.png'>")
        .await
        .unwrap();
    told_until(&mut events, finished(page.tab_id)).await;

    let moved = zone.tab_builder().create().await.expect("tab");
    moved.navigate("http://n.test/").await.unwrap();
    let got = told_until(&mut events, failed(moved.tab_id)).await;
    assert!(got.contains(&Told::Failed(moved.tab_id, true)), "{got:?}");
    moved.navigate("data:text/html,<title>Q</title>").await.unwrap();
    told_until(&mut events, finished(moved.tab_id)).await;

    answer(&engine, DnsFallbackAnswer::UntilRecovered);
    let mut got = told_until(&mut events, failed(navigation.tab_id)).await;
    got.extend(told_within(&mut events, Duration::from_secs(1)).await);
    assert!(
        got.contains(&Told::Started(navigation.tab_id, "http://n.test/".into())),
        "{got:?}"
    );
    let others = |t: &Told| matches!(t, Told::Started(tab, _) if *tab != navigation.tab_id);
    assert!(!got.iter().any(others), "{got:?}");

    let _ = engine.shutdown().await;
    task.abort();
}

/// A tab that moved on since its navigation failed is not sent back: not after a local load at
/// another address, nor after a move within its document. The shell's page for the failure, at
/// the failed address, is not a move: that tab is.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_tab_that_moved_on_is_not_sent_back() {
    let (mut engine, _closed) = engine();
    let task = tokio::spawn(engine.start().expect("engine start"));
    engine.set_dns_fallback_prompt(true).await;
    let mut events = engine.subscribe_events();
    let mut zone = engine.zone_builder().services(services()).create().expect("zone");

    let page = "data:text/html,<title>P</title><p id=x>x";
    let local = zone.tab_builder().create().await.expect("tab");
    let fragment = zone.tab_builder().create().await.expect("tab");
    let error_page = zone.tab_builder().create().await.expect("tab");
    fragment.navigate(page).await.unwrap();
    told_until(&mut events, finished(fragment.tab_id)).await;
    for tab in [&local, &fragment, &error_page] {
        tab.navigate("http://a.test/").await.unwrap();
        let got = told_until(&mut events, failed(tab.tab_id)).await;
        assert!(got.contains(&Told::Failed(tab.tab_id, true)), "{got:?}");
    }

    let html = |title: &str, base_url: &str| TabCommand::LoadHtml {
        html: format!("<title>{title}</title>"),
        base_url: base_url.to_string(),
    };
    let elsewhere = html("Other", "http://127.0.0.1:9/other");
    local.send(elsewhere).await.unwrap();
    told_until(&mut events, finished(local.tab_id)).await;
    fragment.navigate(format!("{page}#x")).await.unwrap();
    told_until(&mut events, finished(fragment.tab_id)).await;
    let shown = html("Could not load", "http://a.test/");
    error_page.send(shown).await.unwrap();
    told_until(&mut events, finished(error_page.tab_id)).await;

    answer(&engine, DnsFallbackAnswer::UntilRecovered);
    let mut got = told_until(&mut events, failed(error_page.tab_id)).await;
    got.extend(told_within(&mut events, Duration::from_secs(1)).await);
    assert!(
        got.contains(&Told::Started(error_page.tab_id, "http://a.test/".into())),
        "{got:?}"
    );
    let others = |t: &Told| matches!(t, Told::Started(tab, _) if *tab != error_page.tab_id);
    assert!(!got.iter().any(others), "{got:?}");

    let _ = engine.shutdown().await;
    task.abort();
}

/// The same for a navigation over gemini, which the engine resolves itself.
#[cfg(feature = "gemini")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_gemini_navigation_is_started_again() {
    let (mut engine, _closed) = engine();
    let task = tokio::spawn(engine.start().expect("engine start"));
    engine.set_dns_fallback_prompt(true).await;
    let mut events = engine.subscribe_events();
    let mut zone = engine.zone_builder().services(services()).create().expect("zone");

    let tab = zone.tab_builder().create().await.expect("tab");
    tab.navigate("gemini://g.test/").await.unwrap();
    let got = told_until(&mut events, failed(tab.tab_id)).await;
    assert!(
        got.contains(&Told::Asked("g.test".into(), DnsFallbackReason::Unreachable)),
        "{got:?}"
    );
    assert!(got.contains(&Told::Failed(tab.tab_id, true)), "{got:?}");

    answer(&engine, DnsFallbackAnswer::UntilRecovered);
    let got = told_until(&mut events, failed(tab.tab_id)).await;
    assert_eq!(
        got,
        [
            Told::Started(tab.tab_id, "gemini://g.test/".into()),
            Told::Failed(tab.tab_id, false)
        ]
    );

    let _ = engine.shutdown().await;
    task.abort();
}

/// An embedder that answers from its event handler, before the lookup that asked is back:
/// the navigation ends on the system resolver, by that lookup or by a second start. Over
/// gemini, which sonar does not retry on its own. Which of the two it is depends on timing;
/// the second start alone is tested in `net::dns_fallback`.
#[cfg(feature = "gemini")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_answer_at_once_starts_the_navigation_again() {
    let (mut engine, _closed) = engine();
    let task = tokio::spawn(engine.start().expect("engine start"));
    engine.set_dns_fallback_prompt(true).await;
    let mut events = engine.subscribe_events();
    let mut zone = engine.zone_builder().services(services()).create().expect("zone");
    let engine = Arc::new(engine);
    let mut asked = engine.subscribe_events();
    let answering = Arc::clone(&engine);
    let answerer = tokio::spawn(async move {
        while let Ok(event) = asked.recv().await {
            if let EngineEvent::DnsFallbackAsked { token, .. } = event {
                answering.answer_dns_fallback(token, DnsFallbackAnswer::UntilRecovered);
            }
        }
    });

    let tab = zone.tab_builder().create().await.expect("tab");
    tab.navigate("gemini://g.test/").await.unwrap();
    let got = told_until(&mut events, |told| told.contains(&Told::Failed(tab.tab_id, false))).await;
    let started = Told::Started(tab.tab_id, "gemini://g.test/".into());
    let asked = Told::Asked("g.test".into(), DnsFallbackReason::Unreachable);
    // The answer can be taken before the lookup that asked looks at it again: then that lookup
    // goes to the system resolver at once. Else the navigation fails waiting and starts again.
    // Either way it ends on the system resolver's answer, not on the wait.
    let at_once = [started.clone(), asked.clone(), Told::Failed(tab.tab_id, false)];
    let again = [
        started.clone(),
        asked,
        Told::Failed(tab.tab_id, true),
        started,
        Told::Failed(tab.tab_id, false),
    ];
    assert!(got == at_once || got == again, "{got:?}");

    answerer.abort();
    task.abort();
}

/// A navigation redirected to a name that waits is started again from where it started, though
/// the name it waited on is not its own.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_navigation_redirected_to_a_waiting_name_is_started_again() {
    let port = serve(
        std::net::Ipv4Addr::LOCALHOST.into(),
        "HTTP/1.1 302 Found\r\nLocation: http://r.test/\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
    )
    .await;
    let (mut engine, _closed) = engine();
    let task = tokio::spawn(engine.start().expect("engine start"));
    engine.set_dns_fallback_prompt(true).await;
    let mut events = engine.subscribe_events();
    let mut zone = engine.zone_builder().services(services()).create().expect("zone");

    let start = format!("http://127.0.0.1:{port}/");
    let tab = zone.tab_builder().create().await.expect("tab");
    tab.navigate(start.clone()).await.unwrap();
    let got = told_until(&mut events, failed(tab.tab_id)).await;
    assert!(
        got.contains(&Told::Asked("r.test".into(), DnsFallbackReason::Unreachable)),
        "{got:?}"
    );
    assert!(got.contains(&Told::Failed(tab.tab_id, true)), "{got:?}");

    answer(&engine, DnsFallbackAnswer::UntilRecovered);
    let got = told_until(&mut events, failed(tab.tab_id)).await;
    assert_eq!(got, [Told::Started(tab.tab_id, start), Told::Failed(tab.tab_id, false)]);

    let _ = engine.shutdown().await;
    task.abort();
}

/// The machine's own name, and an address the system's resolver gives for it. `None` where it
/// has none.
async fn own_name() -> Option<(String, std::net::IpAddr)> {
    let name = std::fs::read_to_string("/proc/sys/kernel/hostname").ok()?;
    let name = name.trim().to_string();
    let answer = gosub_dns::lookup(&gosub_dns::System, &name, gosub_dns::Purpose::Page).await;
    let ip = answer.ok()?.addrs.first()?.ip();
    Some((name, ip))
}

/// A restored history whose load failed waiting is loaded again in place once allowed: the
/// entry it was on, no new one.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_failed_restore_is_loaded_again_in_place() {
    let Some((name, ip)) = own_name().await else {
        eprintln!("skipped: the system's resolver knows no name for this machine");
        return;
    };
    let port = serve(
        ip,
        "HTTP/1.1 200 OK\r\nContent-Type: text/html\r\nContent-Length: 16\r\nConnection: close\r\n\r\n<title>T</title>",
    )
    .await;
    let (mut engine, _closed) = engine();
    let task = tokio::spawn(engine.start().expect("engine start"));
    engine.set_dns_fallback_prompt(true).await;
    let mut events = engine.subscribe_events();
    let mut zone = engine.zone_builder().services(services()).create().expect("zone");
    let tab = zone.tab_builder().create().await.expect("tab");

    let target = format!("http://{name}:{port}/");
    let mut history = gosub_engine::tab::History::default();
    history.push(
        url::Url::parse("data:text/html,<title>A</title>").unwrap(),
        Some("A".into()),
    );
    history.push(url::Url::parse(&target).unwrap(), Some("T".into()));
    tab.send(TabCommand::RestoreHistory { history }).await.unwrap();
    let got = told_until(&mut events, failed(tab.tab_id)).await;
    assert!(got.contains(&Told::Failed(tab.tab_id, true)), "{got:?}");
    let before = tab.history().snapshot();

    answer(&engine, DnsFallbackAnswer::UntilRecovered);
    let got = told_until(&mut events, finished(tab.tab_id)).await;
    assert!(got.contains(&Told::Finished(tab.tab_id)), "{got:?}");
    let after = tab.history().snapshot();
    assert_eq!(
        after.entries.len(),
        before.entries.len(),
        "the allow added a history entry"
    );
    assert_eq!(after.current, before.current);
    assert_eq!(tab.url(), Some(url::Url::parse(&target).unwrap()));

    let _ = engine.shutdown().await;
    task.abort();
}

/// A link leads to a name that waits. Started again, the navigation adds its entry as it
/// would have; with the shell's page for the failure shown at the address, which took an entry
/// of its own, it takes that entry's place instead of adding a second one.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_followed_link_is_started_again_without_a_second_entry() {
    use gosub_engine::events::Modifiers;
    let Some((name, ip)) = own_name().await else {
        eprintln!("skipped: the system's resolver knows no name for this machine");
        return;
    };
    let port = serve(
        ip,
        "HTTP/1.1 200 OK\r\nContent-Type: text/html\r\nContent-Length: 16\r\nConnection: close\r\n\r\n<title>T</title>",
    )
    .await;
    let target = format!("http://{name}:{port}/");
    for error_page in [false, true] {
        let (mut engine, _closed) = engine();
        let task = tokio::spawn(engine.start().expect("engine start"));
        engine.set_dns_fallback_prompt(true).await;
        let mut events = engine.subscribe_events();
        let mut zone = engine.zone_builder().services(services()).create().expect("zone");
        let tab = zone.tab_builder().create().await.expect("tab");
        let viewport = TabCommand::SetViewport {
            x: 0,
            y: 0,
            width: 800,
            height: 600,
        };
        tab.send(viewport).await.unwrap();
        tab.navigate(format!("data:text/html,<title>P</title><a href='{target}'>go</a>"))
            .await
            .unwrap();
        told_until(&mut events, finished(tab.tab_id)).await;
        let key = |key: &str| TabCommand::KeyDown {
            key: key.to_string(),
            code: String::new(),
            modifiers: Modifiers::empty(),
        };
        // Focus the link, then follow it.
        tab.send(key("Tab")).await.unwrap();
        tokio::time::sleep(Duration::from_millis(300)).await;
        tab.send(key("Enter")).await.unwrap();
        let got = told_until(&mut events, failed(tab.tab_id)).await;
        assert!(
            got.contains(&Told::Failed(tab.tab_id, true)),
            "error page {error_page}: {got:?}"
        );
        if error_page {
            let shown = TabCommand::LoadHtml {
                html: "<title>Could not load</title>".into(),
                base_url: target.clone(),
            };
            tab.send(shown).await.unwrap();
            told_until(&mut events, finished(tab.tab_id)).await;
        }
        let before = tab.history().snapshot().entries.len();

        answer(&engine, DnsFallbackAnswer::UntilRecovered);
        let got = told_until(&mut events, finished(tab.tab_id)).await;
        assert!(
            got.contains(&Told::Finished(tab.tab_id)),
            "error page {error_page}: {got:?}"
        );
        let urls: Vec<String> = tab
            .history()
            .snapshot()
            .entries
            .iter()
            .map(|e| e.url.to_string())
            .collect();
        let want = if error_page { before } else { before + 1 };
        assert_eq!(urls.len(), want, "error page {error_page}: {urls:?}");
        assert_eq!(tab.url(), Some(url::Url::parse(&target).unwrap()));

        let _ = engine.shutdown().await;
        task.abort();
    }
}

/// A settings change while the question is out replaces the resolver that asked: its question
/// is taken back, and the next name is asked about at once rather than waiting behind it.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_question_of_a_replaced_resolver_does_not_hold_the_next_back() {
    let (mut engine, _closed) = engine();
    let task = tokio::spawn(engine.start().expect("engine start"));
    engine.set_dns_fallback_prompt(true).await;
    let mut events = engine.subscribe_events();
    let mut zone = engine.zone_builder().services(services()).create().expect("zone");

    let a = zone.tab_builder().create().await.expect("tab");
    a.navigate("http://a.test/").await.unwrap();
    let got = told_until(&mut events, failed(a.tab_id)).await;
    assert!(
        got.contains(&Told::Asked("a.test".into(), DnsFallbackReason::Unreachable)),
        "{got:?}"
    );
    let first = engine.dns_fallback_question().expect("a question is out");

    engine
        .settings()
        .set_transient("dns.remote.timeout", Setting::UInt(3))
        .unwrap();
    // The change reaches the resolver on the I/O thread; ask until the new one has it.
    let b = zone.tab_builder().create().await.expect("tab");
    let mut asked = false;
    for _ in 0..20 {
        b.navigate("http://b.test/").await.unwrap();
        let got = told_until(&mut events, failed(b.tab_id)).await;
        if got.contains(&Told::Asked("b.test".into(), DnsFallbackReason::Unreachable)) {
            asked = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    assert!(asked, "b.test was never asked about");

    // Meant for the question about a.test, which is gone: it does not answer the one about
    // b.test.
    engine.answer_dns_fallback(first.token, DnsFallbackAnswer::ThisName);
    assert_eq!(told_within(&mut events, Duration::from_secs(1)).await, []);
    assert_eq!(engine.dns_fallback_question().map(|q| q.host), Some("b.test".into()));
    answer(&engine, DnsFallbackAnswer::ThisName);
    let got = told_until(&mut events, failed(b.tab_id)).await;
    assert!(
        got.contains(&Told::Started(b.tab_id, "http://b.test/".into())),
        "{got:?}"
    );

    let _ = engine.shutdown().await;
    task.abort();
}

/// Without an embedder that answers, `ask` acts as `off`: no question, no waiting.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn without_the_prompt_nothing_is_asked() {
    let (mut engine, _closed) = engine();
    let task = tokio::spawn(engine.start().expect("engine start"));
    let mut events = engine.subscribe_events();
    let mut zone = engine.zone_builder().services(services()).create().expect("zone");

    let tab = zone.tab_builder().create().await.expect("tab");
    tab.navigate("http://a.test/").await.unwrap();
    let got = told_until(&mut events, failed(tab.tab_id)).await;
    assert_eq!(
        got,
        [
            Told::Started(tab.tab_id, "http://a.test/".into()),
            Told::Failed(tab.tab_id, false)
        ]
    );

    let _ = engine.shutdown().await;
    task.abort();
}

/// A DoH server that takes the connection and never finishes the TLS handshake, and one whose
/// connection is never taken off the listen queue: the lookup gives up within
/// `dns.remote.timeout`, before the navigation's own connect timeout, so the navigation fails
/// waiting for the answer and starts again on an allow.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_server_that_never_finishes_the_handshake_asks() {
    for accepting in [true, false] {
        let listener = std::net::TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0)).unwrap();
        let port = listener.local_addr().unwrap().port();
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
        let mut engine = engine_at(port);
        let task = tokio::spawn(engine.start().expect("engine start"));
        engine.set_dns_fallback_prompt(true).await;
        let mut events = engine.subscribe_events();
        let mut zone = engine.zone_builder().services(services()).create().expect("zone");

        let tab = zone.tab_builder().create().await.expect("tab");
        tab.navigate("http://a.test/").await.unwrap();
        let got = told_until(&mut events, failed(tab.tab_id)).await;
        assert_eq!(
            got,
            [
                Told::Started(tab.tab_id, "http://a.test/".into()),
                Told::Asked("a.test".into(), DnsFallbackReason::Unreachable),
                Told::Failed(tab.tab_id, true),
            ],
            "accepting {accepting}"
        );
        answer(&engine, DnsFallbackAnswer::UntilRecovered);
        let got = told_until(&mut events, failed(tab.tab_id)).await;
        assert_eq!(
            got,
            [
                Told::Started(tab.tab_id, "http://a.test/".into()),
                Told::Failed(tab.tab_id, false)
            ],
            "accepting {accepting}"
        );

        let _ = engine.shutdown().await;
        task.abort();
    }
}

/// A tab that shows a page and is laid out, so keys reach it.
async fn drawn(
    zone: &mut gosub_engine::zone::Zone,
    events: &mut Receiver<EngineEvent>,
    url: &str,
) -> gosub_engine::tab::TabHandle {
    let tab = zone.tab_builder().create().await.expect("tab");
    let viewport = TabCommand::SetViewport {
        x: 0,
        y: 0,
        width: 800,
        height: 600,
    };
    tab.send(viewport).await.unwrap();
    tab.send(TabCommand::ResumeDrawing { fps: 60 }).await.unwrap();
    tab.navigate(url).await.unwrap();
    told_until(events, finished(tab.tab_id)).await;
    tab
}

/// A form submission that failed waiting for the answer is not sent again on an allow: the
/// user did not ask to send it twice.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_failed_form_submission_is_not_sent_again() {
    use gosub_engine::events::Modifiers;
    let (mut engine, _closed) = engine();
    let task = tokio::spawn(engine.start().expect("engine start"));
    engine.set_dns_fallback_prompt(true).await;
    let mut events = engine.subscribe_events();
    let mut zone = engine.zone_builder().services(services()).create().expect("zone");

    let page =
        "data:text/html,<title>F</title><form method=post action='http://p.test/'><input name=q autofocus></form>";
    let tab = drawn(&mut zone, &mut events, page).await;
    let sent = Told::Started(tab.tab_id, "http://p.test/".into());
    let mut got = Vec::new();
    for _ in 0..20 {
        tab.send(TabCommand::TextInput { text: "x".into() }).await.unwrap();
        let enter = TabCommand::KeyDown {
            key: "Enter".into(),
            code: "Enter".into(),
            modifiers: Modifiers::empty(),
        };
        tab.send(enter).await.unwrap();
        got = told_within(&mut events, Duration::from_millis(500)).await;
        if got.contains(&sent) {
            break;
        }
    }
    // Once sent, no more Enter: the lookup may take longer than the wait above, and a second
    // submission would cancel this one.
    let waiting = Told::Failed(tab.tab_id, true);
    if !got.contains(&waiting) {
        got.extend(told_until(&mut events, |told| told.contains(&waiting)).await);
    }
    assert!(got.contains(&sent), "{got:?}");
    assert!(got.contains(&waiting), "{got:?}");

    answer(&engine, DnsFallbackAnswer::UntilRecovered);
    assert_eq!(told_within(&mut events, Duration::from_secs(1)).await, []);

    let _ = engine.shutdown().await;
    task.abort();
}

/// A navigation to an address with a fragment, with the shell's page for the failure shown at
/// that address, is fetched when started again, not taken for a move within that page.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_failed_address_with_a_fragment_is_fetched_again() {
    let Some((name, ip)) = own_name().await else {
        eprintln!("skipped: the system's resolver knows no name for this machine");
        return;
    };
    let (port, seen) = serve_recording(ip, |_| html("<title>T</title>")).await;
    let (mut engine, _closed) = engine();
    let task = tokio::spawn(engine.start().expect("engine start"));
    engine.set_dns_fallback_prompt(true).await;
    let mut events = engine.subscribe_events();
    let mut zone = engine.zone_builder().services(services()).create().expect("zone");
    let tab = zone.tab_builder().create().await.expect("tab");

    let target = format!("http://{name}:{port}/#part");
    tab.navigate(target.clone()).await.unwrap();
    let got = told_until(&mut events, failed(tab.tab_id)).await;
    assert!(got.contains(&Told::Failed(tab.tab_id, true)), "{got:?}");
    let shown = TabCommand::LoadHtml {
        html: "<title>Could not load</title>".into(),
        base_url: target.clone(),
    };
    tab.send(shown).await.unwrap();
    told_until(&mut events, finished(tab.tab_id)).await;

    answer(&engine, DnsFallbackAnswer::UntilRecovered);
    let got = told_until(&mut events, finished(tab.tab_id)).await;
    assert!(got.contains(&Told::Finished(tab.tab_id)), "{got:?}");
    assert_eq!(page_requests(&seen).len(), 1, "the page was not fetched once");

    let _ = engine.shutdown().await;
    task.abort();
}

/// A followed link started again goes out with the referrer policy of the page it was followed
/// from, not that of the shell's page for the failure shown since.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_followed_link_keeps_its_referrer_policy() {
    use gosub_engine::events::Modifiers;
    let Some((name, ip)) = own_name().await else {
        eprintln!("skipped: the system's resolver knows no name for this machine");
        return;
    };
    let (target_port, seen) = serve_recording(ip, |_| html("<title>T</title>")).await;
    let target = format!("http://{name}:{target_port}/");
    let link = html(&format!(
        "<meta name=referrer content=unsafe-url><title>P</title><a href='{target}'>go</a>"
    ));
    let (page_port, _) = serve_recording(std::net::Ipv4Addr::LOCALHOST.into(), move |_| link.clone()).await;
    let page = format!("http://127.0.0.1:{page_port}/page");

    let (mut engine, _closed) = engine();
    let task = tokio::spawn(engine.start().expect("engine start"));
    engine.set_dns_fallback_prompt(true).await;
    let mut events = engine.subscribe_events();
    let mut zone = engine.zone_builder().services(services()).create().expect("zone");
    let tab = drawn(&mut zone, &mut events, &page).await;
    let key = |key: &str| TabCommand::KeyDown {
        key: key.to_string(),
        code: String::new(),
        modifiers: Modifiers::empty(),
    };
    tab.send(key("Tab")).await.unwrap();
    tokio::time::sleep(Duration::from_millis(300)).await;
    tab.send(key("Enter")).await.unwrap();
    let got = told_until(&mut events, failed(tab.tab_id)).await;
    assert!(got.contains(&Told::Failed(tab.tab_id, true)), "{got:?}");
    let shown = TabCommand::LoadHtml {
        html: "<title>Could not load</title>".into(),
        base_url: target.clone(),
    };
    tab.send(shown).await.unwrap();
    told_until(&mut events, finished(tab.tab_id)).await;

    answer(&engine, DnsFallbackAnswer::UntilRecovered);
    let got = told_until(&mut events, finished(tab.tab_id)).await;
    assert!(got.contains(&Told::Finished(tab.tab_id)), "{got:?}");
    let requests = page_requests(&seen);
    assert_eq!(requests.len(), 1, "{requests:?}");
    let referer = requests[0]
        .lines()
        .find_map(|line| {
            line.strip_prefix("referer: ")
                .or_else(|| line.strip_prefix("Referer: "))
        })
        .map(str::to_string);
    assert_eq!(referer.as_deref(), Some(page.as_str()), "{}", requests[0]);

    let _ = engine.shutdown().await;
    task.abort();
}

/// A server on `ip` that answers each request with a page titled "T" after `delay`. Gives its
/// port and how many requests it got.
async fn serve_slowly(ip: std::net::IpAddr, delay: Duration) -> (u16, Arc<parking_lot::Mutex<usize>>) {
    let listener = tokio::net::TcpListener::bind((ip, 0)).await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let seen = Arc::new(parking_lot::Mutex::new(0usize));
    let requests = Arc::clone(&seen);
    tokio::spawn(async move {
        loop {
            let Ok((mut stream, _)) = listener.accept().await else {
                return;
            };
            let requests = Arc::clone(&requests);
            tokio::spawn(async move {
                let mut buf = [0u8; 4096];
                let _ = stream.read(&mut buf).await;
                *requests.lock() += 1;
                tokio::time::sleep(delay).await;
                let _ = stream.write_all(html("<title>T</title>").as_bytes()).await;
                let _ = stream.shutdown().await;
            });
        }
    });
    (port, seen)
}

/// The shell's page for the failure comes in after the allow started the navigation again
/// (the allow came first, or the shell was slow): it is dropped, and the tab ends on the page
/// it started again for. HTML for another address in that time still replaces the navigation.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_shells_page_for_the_failure_does_not_stop_the_navigation_started_again() {
    let Some((name, ip)) = own_name().await else {
        eprintln!("skipped: the system's resolver knows no name for this machine");
        return;
    };
    // Slow, so the navigation started again is still loading when the HTML comes in.
    let (port, seen) = serve_slowly(ip, Duration::from_millis(1500)).await;
    let target = format!("http://{name}:{port}/");
    for other in [false, true] {
        *seen.lock() = 0;
        let (mut engine, _closed) = engine();
        let task = tokio::spawn(engine.start().expect("engine start"));
        engine.set_dns_fallback_prompt(true).await;
        let mut events = engine.subscribe_events();
        let mut zone = engine.zone_builder().services(services()).create().expect("zone");
        let tab = zone.tab_builder().create().await.expect("tab");

        tab.navigate(target.clone()).await.unwrap();
        let got = told_until(&mut events, failed(tab.tab_id)).await;
        assert!(got.contains(&Told::Failed(tab.tab_id, true)), "{got:?}");
        answer(&engine, DnsFallbackAnswer::UntilRecovered);
        let started = |told: &[Told]| told.iter().any(|t| matches!(t, Told::Started(..)));
        told_until(&mut events, started).await;

        let (title, base_url) = if other {
            ("Other", "http://127.0.0.1:9/other".to_string())
        } else {
            ("Could not load", target.clone())
        };
        let shown = TabCommand::LoadHtml {
            html: format!("<title>{title}</title>"),
            base_url,
        };
        tab.send(shown).await.unwrap();
        let mut got = told_until(&mut events, finished(tab.tab_id)).await;
        got.extend(told_within(&mut events, Duration::from_secs(2)).await);
        let want = if other { "Other" } else { "T" };
        assert_eq!(tab.title(), want, "other {other}: {got:?}");
        if !other {
            // The page asked for, and maybe its icon.
            assert!(*seen.lock() >= 1);
            assert_eq!(tab.url(), Some(url::Url::parse(&target).unwrap()));
        }

        let _ = engine.shutdown().await;
        task.abort();
    }
}

/// A shell that shows no page for the failure that waited, and one when the navigation started
/// again fails too: that page is shown.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_shells_page_for_a_second_failure_is_shown() {
    let (mut engine, _closed) = engine();
    let task = tokio::spawn(engine.start().expect("engine start"));
    engine.set_dns_fallback_prompt(true).await;
    let mut events = engine.subscribe_events();
    let mut zone = engine.zone_builder().services(services()).create().expect("zone");
    let tab = zone.tab_builder().create().await.expect("tab");

    tab.navigate("http://a.test/").await.unwrap();
    let got = told_until(&mut events, failed(tab.tab_id)).await;
    assert!(got.contains(&Told::Failed(tab.tab_id, true)), "{got:?}");
    answer(&engine, DnsFallbackAnswer::UntilRecovered);
    // a.test is not a name the system resolver knows either.
    let got = told_until(&mut events, failed(tab.tab_id)).await;
    assert!(got.contains(&Told::Failed(tab.tab_id, false)), "{got:?}");

    let shown = TabCommand::LoadHtml {
        html: "<title>Could not load</title>".into(),
        base_url: "http://a.test/".into(),
    };
    tab.send(shown).await.unwrap();
    let got = collect(&mut events, Duration::from_secs(3), finished(tab.tab_id)).await;
    assert!(got.contains(&Told::Finished(tab.tab_id)), "{got:?}");
    assert_eq!(tab.title(), "Could not load");

    let _ = engine.shutdown().await;
    task.abort();
}

/// A history restored over a navigation that failed waiting: the allow does not start the old
/// navigation again, also when nothing in the new history can be shown.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_restored_history_drops_the_failure_it_replaced() {
    let (mut engine, _closed) = engine();
    let task = tokio::spawn(engine.start().expect("engine start"));
    engine.set_dns_fallback_prompt(true).await;
    let mut events = engine.subscribe_events();
    let mut zone = engine.zone_builder().services(services()).create().expect("zone");
    let tab = zone.tab_builder().create().await.expect("tab");

    tab.navigate("http://a.test/").await.unwrap();
    let got = told_until(&mut events, failed(tab.tab_id)).await;
    assert!(got.contains(&Told::Failed(tab.tab_id, true)), "{got:?}");
    let history = gosub_engine::tab::History::default();
    tab.send(TabCommand::RestoreHistory { history }).await.unwrap();
    // Give the tab its turn with the restore.
    let _ = told_within(&mut events, Duration::from_millis(300)).await;

    answer(&engine, DnsFallbackAnswer::UntilRecovered);
    assert_eq!(told_within(&mut events, Duration::from_secs(1)).await, []);

    let _ = engine.shutdown().await;
    task.abort();
}
