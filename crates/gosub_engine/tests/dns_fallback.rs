//! `dns.remote.fallback = ask`: a navigation that failed waiting for the user's answer is
//! started again once the user allows the system's resolver, and only then.

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)] // a test that cannot set up must fail loudly

use std::sync::Arc;
use std::time::Duration;

use gosub_config::settings::Setting;
use gosub_dns::test_server::{closed_port, ClosedPort};
use gosub_engine::cookies::DefaultCookieJar;
use gosub_engine::events::{DnsFallbackAnswer, DnsFallbackReason, EngineEvent, NavigationEvent, TabCommand};
use gosub_engine::tab::TabId;
use gosub_engine::zone::ZoneServices;
use gosub_engine::{EngineConfig, GosubEngine, NavigationId};
use gosub_render_pipeline::render::backends::null::NullBackend;
use gosub_render_pipeline::render::DefaultCompositor;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::sync::broadcast::{error::RecvError, Receiver};

fn services() -> ZoneServices {
    ZoneServices {
        cookie_jar: Some(DefaultCookieJar::new().into()),
        ..ZoneServices::default()
    }
}

/// An engine in `doh` mode, with `ask`, at a server whose port refuses the connection, held
/// by the `ClosedPort`.
fn engine() -> (GosubEngine, ClosedPort) {
    let (closed, port) = closed_port().unwrap();
    (engine_at(port), closed)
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

/// A started engine with its events and a zone.
struct Asking {
    engine: GosubEngine,
    task: tokio::task::JoinHandle<()>,
    events: Receiver<EngineEvent>,
    zone: gosub_engine::zone::Zone,
    /// Holds the port the DoH server is at.
    _closed: Option<ClosedPort>,
}

impl Asking {
    async fn stop(mut self) {
        let _ = self.engine.shutdown().await;
        self.task.abort();
    }
}

/// `engine()`, started, with the prompt on.
async fn asking() -> Asking {
    let (engine, closed) = engine();
    started(engine, Some(closed), true).await
}

/// Starts `engine`, with the prompt on if `prompt`, and makes a zone.
async fn started(mut engine: GosubEngine, closed: Option<ClosedPort>, prompt: bool) -> Asking {
    let task = tokio::spawn(engine.start().expect("engine start"));
    if prompt {
        engine.set_dns_fallback_prompt(true).await;
    }
    let events = engine.subscribe_events();
    let zone = engine.zone_builder().services(services()).create().expect("zone");
    Asking {
        engine,
        task,
        events,
        zone,
        _closed: closed,
    }
}

/// Answers the question out, as an embedder that saw its event does.
fn answer(engine: &GosubEngine, answer: DnsFallbackAnswer) {
    let token = engine.dns_fallback_question().expect("a question is out").token;
    engine.answer_dns_fallback(token, answer);
}

/// A server on `addr` that answers every request with `reply` (status line, headers, blank line
/// and body). Gives its port.
async fn serve(addr: std::net::SocketAddr, reply: String) -> u16 {
    serve_recording(addr, Duration::ZERO, move |_| reply.clone()).await.0
}

/// A server on `addr` that answers each request with what `reply` makes of its request line and
/// headers, `delay` after it came in. Gives its port, and the requests it got.
async fn serve_recording(
    addr: std::net::SocketAddr,
    delay: Duration,
    reply: impl Fn(&str) -> String + Send + Sync + 'static,
) -> (u16, Arc<parking_lot::Mutex<Vec<String>>>) {
    let listener = tokio::net::TcpListener::bind(addr).await.unwrap();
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
                tokio::time::sleep(delay).await;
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

/// HTML titled `title`, shown at `base_url`, as a shell shows its own pages.
fn load_html(title: &str, base_url: &str) -> TabCommand {
    TabCommand::LoadHtml {
        html: format!("<title>{title}</title>"),
        base_url: base_url.to_string(),
        failed_nav_id: None,
    }
}

/// The shell's page for a failure at `base_url`.
fn failure_page(base_url: &str) -> TabCommand {
    load_html("Could not load", base_url)
}

/// `page`, sent as the shell's page for the failed navigation `nav_id`.
fn for_failure(mut page: TabCommand, nav_id: Option<NavigationId>) -> TabCommand {
    if let TabCommand::LoadHtml { failed_nav_id, .. } = &mut page {
        *failed_nav_id = nav_id;
    }
    page
}

/// Waits for `tab` to fail, waiting for the answer if `waits`, and gives the id of the
/// navigation that did.
async fn failed_navigation(events: &mut Receiver<EngineEvent>, tab: TabId, waits: bool) -> Option<NavigationId> {
    let seen = std::cell::Cell::new(None);
    wait_for(events, "the navigation to fail", |event| match event {
        EngineEvent::Navigation {
            tab_id,
            event: NavigationEvent::Failed { nav_id, error, .. },
        } if *tab_id == tab => {
            assert_eq!(
                format!("{error:?}").contains("waits for your answer"),
                waits,
                "{error:?}"
            );
            seen.set(*nav_id);
            true
        }
        _ => false,
    })
    .await;
    assert!(seen.get().is_some(), "a failure without an id");
    seen.get()
}

/// Focuses the first link on the tab's page and follows it once it has the focus.
async fn follow_first_link(tab: &gosub_engine::tab::TabHandle, events: &mut Receiver<EngineEvent>) {
    let key = |key: &str| TabCommand::KeyDown {
        key: key.to_string(),
        code: String::new(),
        modifiers: gosub_engine::events::Modifiers::empty(),
    };
    tab.send(key("Tab")).await.unwrap();
    let focused = |event: &EngineEvent| match event {
        EngineEvent::FocusChanged { tab_id, focused, .. } => *focused && *tab_id == tab.tab_id,
        _ => false,
    };
    wait_for(events, "the link to be focused", focused).await;
    tab.send(key("Enter")).await.unwrap();
}

/// Waits up to 10 s for an event `done` holds for; the others go by.
async fn wait_for(events: &mut Receiver<EngineEvent>, what: &str, done: impl Fn(&EngineEvent) -> bool) {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    loop {
        match tokio::time::timeout_at(deadline, events.recv()).await {
            Err(_) => panic!("timed out waiting for {what}"),
            Ok(Err(RecvError::Lagged(_))) => continue,
            Ok(Err(RecvError::Closed)) => panic!("event bus closed"),
            Ok(Ok(event)) if done(&event) => return,
            Ok(Ok(_)) => {}
        }
    }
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
            EngineEvent::DnsFallbackAsked(question) => seen.push(Told::Asked(question.host, question.reason)),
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
    let mut t = asking().await;

    let a = t.zone.tab_builder().create().await.expect("tab");
    a.navigate("http://a.test/").await.unwrap();
    let got = told_until(&mut t.events, failed(a.tab_id)).await;
    assert_eq!(
        got,
        [
            Told::Started(a.tab_id, "http://a.test/".into()),
            Told::Asked("a.test".into(), DnsFallbackReason::Unreachable),
            Told::Failed(a.tab_id, true),
        ]
    );
    let b = t.zone.tab_builder().create().await.expect("tab");
    b.navigate("http://b.test/").await.unwrap();
    // The question about a.test is still out: b.test waits behind it.
    let got = told_until(&mut t.events, failed(b.tab_id)).await;
    assert_eq!(
        got,
        [
            Told::Started(b.tab_id, "http://b.test/".into()),
            Told::Failed(b.tab_id, true)
        ]
    );

    answer(&t.engine, DnsFallbackAnswer::ThisName);
    let got = told_until(&mut t.events, failed(a.tab_id)).await;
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

    answer(&t.engine, DnsFallbackAnswer::Deny);
    assert_eq!(told_within(&mut t.events, Duration::from_secs(1)).await, []);
    // Denied for the rest of the outage: no question, and the lookup fails as with `off`.
    b.navigate("http://b.test/").await.unwrap();
    let got = told_until(&mut t.events, failed(b.tab_id)).await;
    assert_eq!(
        got,
        [
            Told::Started(b.tab_id, "http://b.test/".into()),
            Told::Failed(b.tab_id, false)
        ]
    );

    t.stop().await;
}

/// A navigation and a subresource fail on the same name in one outage: the allow starts the
/// navigation again, and not the page whose subresource failed. A tab that navigated
/// elsewhere since is not sent back either.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn only_a_failed_navigation_is_started_again() {
    let mut t = asking().await;

    let navigation = t.zone.tab_builder().create().await.expect("tab");
    navigation.navigate("http://n.test/").await.unwrap();
    let got = told_until(&mut t.events, failed(navigation.tab_id)).await;
    assert!(got.contains(&Told::Failed(navigation.tab_id, true)), "{got:?}");

    let page = t.zone.tab_builder().create().await.expect("tab");
    page.navigate("data:text/html,<title>P</title><img src='http://n.test/x.png'>")
        .await
        .unwrap();
    told_until(&mut t.events, finished(page.tab_id)).await;

    let moved = t.zone.tab_builder().create().await.expect("tab");
    moved.navigate("http://n.test/").await.unwrap();
    let got = told_until(&mut t.events, failed(moved.tab_id)).await;
    assert!(got.contains(&Told::Failed(moved.tab_id, true)), "{got:?}");
    moved.navigate("data:text/html,<title>Q</title>").await.unwrap();
    told_until(&mut t.events, finished(moved.tab_id)).await;

    answer(&t.engine, DnsFallbackAnswer::UntilRecovered);
    let mut got = told_until(&mut t.events, failed(navigation.tab_id)).await;
    got.extend(told_within(&mut t.events, Duration::from_secs(1)).await);
    assert!(
        got.contains(&Told::Started(navigation.tab_id, "http://n.test/".into())),
        "{got:?}"
    );
    let others = |t: &Told| matches!(t, Told::Started(tab, _) if *tab != navigation.tab_id);
    assert!(!got.iter().any(others), "{got:?}");

    t.stop().await;
}

/// A tab that moved on since its navigation failed is not sent back: not after a local load at
/// another address, nor after a move within its document. The shell's page for the failure, at
/// the failed address, is not a move: that tab is.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_tab_that_moved_on_is_not_sent_back() {
    let mut t = asking().await;

    let page = "data:text/html,<title>P</title><p id=x>x";
    let local = t.zone.tab_builder().create().await.expect("tab");
    let fragment = t.zone.tab_builder().create().await.expect("tab");
    let error_page = t.zone.tab_builder().create().await.expect("tab");
    fragment.navigate(page).await.unwrap();
    told_until(&mut t.events, finished(fragment.tab_id)).await;
    for tab in [&local, &fragment, &error_page] {
        tab.navigate("http://a.test/").await.unwrap();
        let got = told_until(&mut t.events, failed(tab.tab_id)).await;
        assert!(got.contains(&Told::Failed(tab.tab_id, true)), "{got:?}");
    }

    let elsewhere = load_html("Other", "http://127.0.0.1:9/other");
    local.send(elsewhere).await.unwrap();
    told_until(&mut t.events, finished(local.tab_id)).await;
    fragment.navigate(format!("{page}#x")).await.unwrap();
    told_until(&mut t.events, finished(fragment.tab_id)).await;
    let shown = failure_page("http://a.test/");
    error_page.send(shown).await.unwrap();
    told_until(&mut t.events, finished(error_page.tab_id)).await;

    answer(&t.engine, DnsFallbackAnswer::UntilRecovered);
    let mut got = told_until(&mut t.events, failed(error_page.tab_id)).await;
    got.extend(told_within(&mut t.events, Duration::from_secs(1)).await);
    assert!(
        got.contains(&Told::Started(error_page.tab_id, "http://a.test/".into())),
        "{got:?}"
    );
    let others = |t: &Told| matches!(t, Told::Started(tab, _) if *tab != error_page.tab_id);
    assert!(!got.iter().any(others), "{got:?}");

    t.stop().await;
}

/// Nor is a page that moved to one of its fragments by script: `location.hash` moves the tab
/// on as the user's fragment navigation does.
#[cfg(feature = "js")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_page_that_moved_to_a_fragment_by_script_is_not_sent_back() {
    let mut t = asking().await;
    let config = gosub_engine::zone::ZoneConfig::builder()
        .javascript_enabled(true)
        .build()
        .expect("zone config");
    let mut zone = t
        .engine
        .zone_builder()
        .config(config)
        .services(services())
        .create()
        .expect("zone");
    let tab = zone.tab_builder().create().await.expect("tab");
    let page = "data:text/html,<title>P</title><p id=x>x";
    tab.navigate(page).await.unwrap();
    told_until(&mut t.events, finished(tab.tab_id)).await;
    tab.navigate("http://a.test/").await.unwrap();
    let got = told_until(&mut t.events, failed(tab.tab_id)).await;
    assert!(got.contains(&Told::Failed(tab.tab_id, true)), "{got:?}");

    tab.send(TabCommand::ExecuteScript {
        source: "location.hash = 'x'".into(),
    })
    .await
    .unwrap();
    let moved = |told: &[Told]| {
        told.iter()
            .any(|t| matches!(t, Told::Started(id, url) if *id == tab.tab_id && url.ends_with("#x")))
    };
    let got = told_until(&mut t.events, moved).await;
    assert!(moved(&got), "{got:?}");

    answer(&t.engine, DnsFallbackAnswer::UntilRecovered);
    let got = told_within(&mut t.events, Duration::from_secs(1)).await;
    assert!(
        !got.contains(&Told::Started(tab.tab_id, "http://a.test/".into())),
        "{got:?}"
    );

    t.stop().await;
}

/// The same for a navigation over gemini, which the engine resolves itself.
#[cfg(feature = "gemini")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_gemini_navigation_is_started_again() {
    let mut t = asking().await;

    let tab = t.zone.tab_builder().create().await.expect("tab");
    tab.navigate("gemini://g.test/").await.unwrap();
    let got = told_until(&mut t.events, failed(tab.tab_id)).await;
    assert!(
        got.contains(&Told::Asked("g.test".into(), DnsFallbackReason::Unreachable)),
        "{got:?}"
    );
    assert!(got.contains(&Told::Failed(tab.tab_id, true)), "{got:?}");

    answer(&t.engine, DnsFallbackAnswer::UntilRecovered);
    let got = told_until(&mut t.events, failed(tab.tab_id)).await;
    assert_eq!(
        got,
        [
            Told::Started(tab.tab_id, "gemini://g.test/".into()),
            Told::Failed(tab.tab_id, false)
        ]
    );

    t.stop().await;
}

/// An embedder that answers from its event handler, before the lookup that asked is back:
/// the navigation ends on the system resolver, by that lookup or by a second start. Over
/// gemini, which sonar does not retry on its own. Which of the two it is depends on timing;
/// the second start alone is tested in `net::dns_fallback`.
#[cfg(feature = "gemini")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_answer_at_once_starts_the_navigation_again() {
    let mut t = asking().await;
    let mut asked = t.engine.subscribe_events();
    let answering = Arc::new(t.engine);
    let answerer = tokio::spawn(async move {
        while let Ok(event) = asked.recv().await {
            if let EngineEvent::DnsFallbackAsked(question) = event {
                answering.answer_dns_fallback(question.token, DnsFallbackAnswer::UntilRecovered);
            }
        }
    });

    let tab = t.zone.tab_builder().create().await.expect("tab");
    tab.navigate("gemini://g.test/").await.unwrap();
    let got = told_until(&mut t.events, |told| told.contains(&Told::Failed(tab.tab_id, false))).await;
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
    t.task.abort();
}

/// A navigation redirected to a name that waits is started again from where it started, though
/// the name it waited on is not its own.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_navigation_redirected_to_a_waiting_name_is_started_again() {
    let port = serve(
        (std::net::Ipv4Addr::LOCALHOST, 0).into(),
        "HTTP/1.1 302 Found\r\nLocation: http://r.test/\r\nContent-Length: 0\r\nConnection: close\r\n\r\n".into(),
    )
    .await;
    let mut t = asking().await;

    let start = format!("http://127.0.0.1:{port}/");
    let tab = t.zone.tab_builder().create().await.expect("tab");
    tab.navigate(start.clone()).await.unwrap();
    let got = told_until(&mut t.events, failed(tab.tab_id)).await;
    assert!(
        got.contains(&Told::Asked("r.test".into(), DnsFallbackReason::Unreachable)),
        "{got:?}"
    );
    assert!(got.contains(&Told::Failed(tab.tab_id, true)), "{got:?}");

    answer(&t.engine, DnsFallbackAnswer::UntilRecovered);
    let got = told_until(&mut t.events, failed(tab.tab_id)).await;
    assert_eq!(got, [Told::Started(tab.tab_id, start), Told::Failed(tab.tab_id, false)]);

    t.stop().await;
}

/// The machine's own name, and an address the system's resolver gives for it that a server can
/// listen on. `None` where it has none.
async fn own_name() -> Option<(String, std::net::SocketAddr)> {
    let name = gethostname::gethostname().into_string().ok()?;
    let answer = gosub_dns::lookup(&gosub_dns::System, &name, gosub_dns::Purpose::Page)
        .await
        .ok()?;
    // A machine named `localhost`: no resolver is asked for that name, so nothing would wait.
    if answer.source != gosub_dns::Source::System {
        return None;
    }
    let listens = |addr: &std::net::SocketAddr| std::net::TcpListener::bind(addr).is_ok();
    let addr = answer.addrs.into_iter().find(listens)?;
    Some((name, addr))
}

/// A restored history whose load failed waiting is loaded again in place once allowed: the
/// entry it was on, no new one.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_failed_restore_is_loaded_again_in_place() {
    let Some((name, addr)) = own_name().await else {
        eprintln!("skipped: the system's resolver gives no address of this machine for its name");
        return;
    };
    let port = serve(addr, html("<title>T</title>")).await;
    let mut t = asking().await;
    let tab = t.zone.tab_builder().create().await.expect("tab");

    let target = format!("http://{name}:{port}/");
    let mut history = gosub_engine::tab::History::default();
    history.push(
        url::Url::parse("data:text/html,<title>A</title>").unwrap(),
        Some("A".into()),
    );
    history.push(url::Url::parse(&target).unwrap(), Some("T".into()));
    tab.send(TabCommand::RestoreHistory { history }).await.unwrap();
    let got = told_until(&mut t.events, failed(tab.tab_id)).await;
    assert!(got.contains(&Told::Failed(tab.tab_id, true)), "{got:?}");
    let before = tab.history().snapshot();

    answer(&t.engine, DnsFallbackAnswer::UntilRecovered);
    let got = told_until(&mut t.events, finished(tab.tab_id)).await;
    assert!(got.contains(&Told::Finished(tab.tab_id)), "{got:?}");
    let after = tab.history().snapshot();
    assert_eq!(
        after.entries.len(),
        before.entries.len(),
        "the allow added a history entry"
    );
    assert_eq!(after.current, before.current);
    assert_eq!(tab.url(), Some(url::Url::parse(&target).unwrap()));

    t.stop().await;
}

/// A link leads to a name that waits. Started again, the navigation adds its entry as it
/// would have; with the shell's page for the failure shown at the address, which took an entry
/// of its own, it takes that entry's place instead of adding a second one.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_followed_link_is_started_again_without_a_second_entry() {
    let Some((name, addr)) = own_name().await else {
        eprintln!("skipped: the system's resolver gives no address of this machine for its name");
        return;
    };
    let port = serve(addr, html("<title>T</title>")).await;
    let target = format!("http://{name}:{port}/");
    for error_page in [false, true] {
        let mut t = asking().await;
        let page = format!("data:text/html,<title>P</title><a href='{target}'>go</a>");
        let tab = drawn(&mut t.zone, &mut t.events, &page).await;
        follow_first_link(&tab, &mut t.events).await;
        let got = told_until(&mut t.events, failed(tab.tab_id)).await;
        assert!(
            got.contains(&Told::Failed(tab.tab_id, true)),
            "error page {error_page}: {got:?}"
        );
        if error_page {
            let shown = failure_page(&target);
            tab.send(shown).await.unwrap();
            told_until(&mut t.events, finished(tab.tab_id)).await;
        }
        let before = tab.history().snapshot().entries.len();

        answer(&t.engine, DnsFallbackAnswer::UntilRecovered);
        let got = told_until(&mut t.events, finished(tab.tab_id)).await;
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

        t.stop().await;
    }
}

/// A settings change while the question is out replaces the resolver that asked: its question
/// is taken back, and the next name is asked about at once rather than waiting behind it.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_question_of_a_replaced_resolver_does_not_hold_the_next_back() {
    let mut t = asking().await;

    let a = t.zone.tab_builder().create().await.expect("tab");
    a.navigate("http://a.test/").await.unwrap();
    let got = told_until(&mut t.events, failed(a.tab_id)).await;
    assert!(
        got.contains(&Told::Asked("a.test".into(), DnsFallbackReason::Unreachable)),
        "{got:?}"
    );
    let first = t.engine.dns_fallback_question().expect("a question is out");

    t.engine
        .settings()
        .set_transient("dns.remote.timeout", Setting::UInt(3))
        .unwrap();
    // The change reaches the resolver on the I/O thread; ask until the new one has it.
    let b = t.zone.tab_builder().create().await.expect("tab");
    let mut asked = false;
    for _ in 0..20 {
        b.navigate("http://b.test/").await.unwrap();
        let got = told_until(&mut t.events, failed(b.tab_id)).await;
        if got.contains(&Told::Asked("b.test".into(), DnsFallbackReason::Unreachable)) {
            asked = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    assert!(asked, "b.test was never asked about");

    // Meant for the question about a.test, which is gone: it does not answer the one about
    // b.test.
    t.engine.answer_dns_fallback(first.token, DnsFallbackAnswer::ThisName);
    assert_eq!(told_within(&mut t.events, Duration::from_secs(1)).await, []);
    assert_eq!(t.engine.dns_fallback_question().map(|q| q.host), Some("b.test".into()));
    answer(&t.engine, DnsFallbackAnswer::ThisName);
    let got = told_until(&mut t.events, failed(b.tab_id)).await;
    assert!(
        got.contains(&Told::Started(b.tab_id, "http://b.test/".into())),
        "{got:?}"
    );

    t.stop().await;
}

/// Without an embedder that answers, `ask` acts as `off`: no question, no waiting.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn without_the_prompt_nothing_is_asked() {
    let (engine, closed) = engine();
    let mut t = started(engine, Some(closed), false).await;

    let tab = t.zone.tab_builder().create().await.expect("tab");
    tab.navigate("http://a.test/").await.unwrap();
    let got = told_until(&mut t.events, failed(tab.tab_id)).await;
    assert_eq!(
        got,
        [
            Told::Started(tab.tab_id, "http://a.test/".into()),
            Told::Failed(tab.tab_id, false)
        ]
    );

    t.stop().await;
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
        let mut t = started(engine_at(port), None, true).await;

        let tab = t.zone.tab_builder().create().await.expect("tab");
        tab.navigate("http://a.test/").await.unwrap();
        let got = told_until(&mut t.events, failed(tab.tab_id)).await;
        assert_eq!(
            got,
            [
                Told::Started(tab.tab_id, "http://a.test/".into()),
                Told::Asked("a.test".into(), DnsFallbackReason::Unreachable),
                Told::Failed(tab.tab_id, true),
            ],
            "accepting {accepting}"
        );
        answer(&t.engine, DnsFallbackAnswer::UntilRecovered);
        let got = told_until(&mut t.events, failed(tab.tab_id)).await;
        assert_eq!(
            got,
            [
                Told::Started(tab.tab_id, "http://a.test/".into()),
                Told::Failed(tab.tab_id, false)
            ],
            "accepting {accepting}"
        );

        t.stop().await;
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
    let mut t = asking().await;

    let page =
        "data:text/html,<title>F</title><form method=post action='http://p.test/'><input name=q autofocus></form>";
    let tab = drawn(&mut t.zone, &mut t.events, page).await;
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
        got = told_within(&mut t.events, Duration::from_millis(500)).await;
        if got.contains(&sent) {
            break;
        }
    }
    // Once sent, no more Enter: the lookup may take longer than the wait above, and a second
    // submission would cancel this one.
    let waiting = Told::Failed(tab.tab_id, true);
    if !got.contains(&waiting) {
        got.extend(told_until(&mut t.events, |told| told.contains(&waiting)).await);
    }
    assert!(got.contains(&sent), "{got:?}");
    assert!(got.contains(&waiting), "{got:?}");

    answer(&t.engine, DnsFallbackAnswer::UntilRecovered);
    assert_eq!(told_within(&mut t.events, Duration::from_secs(1)).await, []);

    t.stop().await;
}

/// A navigation to an address with a fragment, with the shell's page for the failure shown at
/// that address, is fetched when started again, not taken for a move within that page.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_failed_address_with_a_fragment_is_fetched_again() {
    let Some((name, addr)) = own_name().await else {
        eprintln!("skipped: the system's resolver gives no address of this machine for its name");
        return;
    };
    let (port, seen) = serve_recording(addr, Duration::ZERO, |_| html("<title>T</title>")).await;
    let mut t = asking().await;
    let tab = t.zone.tab_builder().create().await.expect("tab");

    let target = format!("http://{name}:{port}/#part");
    tab.navigate(target.clone()).await.unwrap();
    let got = told_until(&mut t.events, failed(tab.tab_id)).await;
    assert!(got.contains(&Told::Failed(tab.tab_id, true)), "{got:?}");
    let shown = failure_page(&target);
    tab.send(shown).await.unwrap();
    told_until(&mut t.events, finished(tab.tab_id)).await;

    answer(&t.engine, DnsFallbackAnswer::UntilRecovered);
    let got = told_until(&mut t.events, finished(tab.tab_id)).await;
    assert!(got.contains(&Told::Finished(tab.tab_id)), "{got:?}");
    assert_eq!(page_requests(&seen).len(), 1, "the page was not fetched once");

    t.stop().await;
}

/// A followed link started again goes out with the referrer policy of the page it was followed
/// from, not that of the shell's page for the failure shown since.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_followed_link_keeps_its_referrer_policy() {
    let Some((name, addr)) = own_name().await else {
        eprintln!("skipped: the system's resolver gives no address of this machine for its name");
        return;
    };
    let (target_port, seen) = serve_recording(addr, Duration::ZERO, |_| html("<title>T</title>")).await;
    let target = format!("http://{name}:{target_port}/");
    let link = html(&format!(
        "<meta name=referrer content=unsafe-url><title>P</title><a href='{target}'>go</a>"
    ));
    let (page_port, _) = serve_recording((std::net::Ipv4Addr::LOCALHOST, 0).into(), Duration::ZERO, move |_| {
        link.clone()
    })
    .await;
    let page = format!("http://127.0.0.1:{page_port}/page");

    let mut t = asking().await;
    let tab = drawn(&mut t.zone, &mut t.events, &page).await;
    follow_first_link(&tab, &mut t.events).await;
    let got = told_until(&mut t.events, failed(tab.tab_id)).await;
    assert!(got.contains(&Told::Failed(tab.tab_id, true)), "{got:?}");
    let shown = failure_page(&target);
    tab.send(shown).await.unwrap();
    told_until(&mut t.events, finished(tab.tab_id)).await;

    answer(&t.engine, DnsFallbackAnswer::UntilRecovered);
    let got = told_until(&mut t.events, finished(tab.tab_id)).await;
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

    t.stop().await;
}

/// Who starts a navigation, for the test below.
#[derive(Debug, Clone, Copy, PartialEq)]
enum Starter {
    /// A link on a page served from this machine.
    LocalPage,
    /// A link on a page the engine has no address for, which makes it public.
    PublicPage,
    User,
}

/// A gemini server on loopback that answers every request with `reply`. Gives its port.
#[cfg(feature = "gemini")]
async fn serve_gemini(reply: String) -> u16 {
    let (_, config) = gosub_dns::test_server::certificates(&["127.0.0.1"], false);
    let acceptor = tokio_rustls::TlsAcceptor::from(config);
    let listener = tokio::net::TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0))
        .await
        .unwrap();
    let port = listener.local_addr().unwrap().port();
    tokio::spawn(async move {
        while let Ok((stream, _)) = listener.accept().await {
            let (acceptor, reply) = (acceptor.clone(), reply.clone());
            tokio::spawn(async move {
                let Ok(mut stream) = acceptor.accept(stream).await else {
                    return;
                };
                let _ = stream.read(&mut [0u8; 2048]).await;
                let _ = stream.write_all(reply.as_bytes()).await;
                let _ = stream.shutdown().await;
            });
        }
    });
    port
}

/// A page over `scheme` on loopback with a link to `name` at `port`. Gives its address.
async fn serve_link(scheme: &str, name: &str, port: u16) -> String {
    let localhost = (std::net::Ipv4Addr::LOCALHOST, 0).into();
    let page = match scheme {
        "gopher" => serve(localhost, format!("1go\t/\t{name}\t{port}\r\n.\r\n")).await,
        #[cfg(feature = "gemini")]
        "gemini" => serve_gemini(format!("20 text/gemini\r\n=> gemini://{name}:{port}/ go\n")).await,
        _ => serve(localhost, html(&format!("<a href='{scheme}://{name}:{port}/'>go</a>"))).await,
    };
    format!("{scheme}://127.0.0.1:{page}/")
}

/// Whether a navigation to a server on this machine, failed waiting and started again, gets
/// to it. With `error_page` the shell shows its page for the failure before the allow.
async fn reached_when_started_again(
    (name, addr): (&str, std::net::SocketAddr),
    scheme: &str,
    starter: Starter,
    error_page: bool,
) -> bool {
    let (port, seen) = serve_recording(addr, Duration::ZERO, |_| html("<title>T</title>")).await;
    let target = format!("{scheme}://{name}:{port}/");
    let case = format!("{scheme}, {starter:?}, error page {error_page}");

    let mut t = asking().await;
    let shown = match starter {
        Starter::LocalPage => serve_link(scheme, name, port).await,
        _ => "data:text/html,<title>P</title>".to_string(),
    };
    let tab = drawn(&mut t.zone, &mut t.events, &shown).await;
    if starter == Starter::PublicPage {
        let page = TabCommand::LoadHtml {
            html: format!("<title>P</title><a href='{target}'>go</a>"),
            base_url: format!("{scheme}://public.test/"),
            failed_nav_id: None,
        };
        tab.send(page).await.unwrap();
        told_until(&mut t.events, finished(tab.tab_id)).await;
    }
    match starter {
        Starter::User => tab.navigate(target).await.unwrap(),
        _ => follow_first_link(&tab, &mut t.events).await,
    }
    let got = told_until(&mut t.events, failed(tab.tab_id)).await;
    assert!(got.contains(&Told::Failed(tab.tab_id, true)), "{case}: {got:?}");
    let address = got.iter().find_map(|told| match told {
        Told::Started(_, url) => Some(url.clone()),
        _ => None,
    });
    if error_page {
        tab.send(failure_page(&address.expect("a start"))).await.unwrap();
        told_until(&mut t.events, finished(tab.tab_id)).await;
    }
    assert!(seen.lock().is_empty(), "{case}: reached before the allow");

    answer(&t.engine, DnsFallbackAnswer::UntilRecovered);
    let over = |told: &[Told]| finished(tab.tab_id)(told) || failed(tab.tab_id)(told);
    let got = told_until(&mut t.events, over).await;
    assert!(over(&got), "{case}: {got:?}");
    t.stop().await;
    let reached = !seen.lock().is_empty();
    reached
}

/// A navigation over one of the engine's own protocols reaches, started again, what it could
/// the first time: this machine from a page on it or for the user, and not from a public
/// page, with or without the shell's page for the failure in between. An http one reaches it
/// from anywhere. A finger page has no links, so none starts from a local one.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_navigation_started_again_reaches_what_it_could_the_first_time() {
    let Some((name, addr)) = own_name().await else {
        eprintln!("skipped: the system's resolver gives no address of this machine for its name");
        return;
    };
    let schemes = [
        "http",
        #[cfg(feature = "gopher")]
        "gopher",
        #[cfg(feature = "gemini")]
        "gemini",
        #[cfg(feature = "finger")]
        "finger",
    ];
    let mut wrong = Vec::new();
    for scheme in schemes {
        for starter in [Starter::LocalPage, Starter::PublicPage, Starter::User] {
            if scheme == "finger" && starter == Starter::LocalPage {
                continue;
            }
            for error_page in [false, true] {
                let reached = reached_when_started_again((&name, addr), scheme, starter, error_page).await;
                println!("{scheme}, {starter:?}, error page {error_page}: reached {reached}");
                if reached != (scheme == "http" || starter != Starter::PublicPage) {
                    wrong.push((scheme, starter, error_page, reached));
                }
            }
        }
    }
    assert!(wrong.is_empty(), "{wrong:?}");
}

/// HTML that comes in while the navigation started again still loads: the shell's page for the
/// failure is dropped, and the tab ends on the page it started again for. Any other HTML
/// replaces the navigation, also at its address.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn only_the_shells_page_for_the_failure_is_dropped_while_it_loads_again() {
    let Some((name, addr)) = own_name().await else {
        eprintln!("skipped: the system's resolver gives no address of this machine for its name");
        return;
    };
    // Slow, so the navigation started again is still loading when the HTML comes in.
    let (port, seen) = serve_recording(addr, Duration::from_millis(1500), |_| html("<title>T</title>")).await;
    let target = format!("http://{name}:{port}/");
    let elsewhere = "http://127.0.0.1:9/other";
    let mut wrong = Vec::new();
    for (case, address, want) in [
        ("the failure's", target.as_str(), "T"),
        ("no id", target.as_str(), "Shown"),
        ("another navigation's", target.as_str(), "Shown"),
        ("no id, elsewhere", elsewhere, "Shown"),
    ] {
        seen.lock().clear();
        let mut t = asking().await;
        let tab = t.zone.tab_builder().create().await.expect("tab");

        tab.navigate(target.clone()).await.unwrap();
        let first = failed_navigation(&mut t.events, tab.tab_id, true).await;
        answer(&t.engine, DnsFallbackAnswer::UntilRecovered);
        let started = |told: &[Told]| told.iter().any(|t| matches!(t, Told::Started(..)));
        told_until(&mut t.events, started).await;

        let id = match case {
            "the failure's" => first,
            "another navigation's" => Some(NavigationId::new()),
            _ => None,
        };
        tab.send(for_failure(load_html("Shown", address), id)).await.unwrap();
        told_until(&mut t.events, finished(tab.tab_id)).await;
        told_within(&mut t.events, Duration::from_secs(2)).await;
        println!("{case}: {}", tab.title());
        if tab.title() != want {
            wrong.push((case, tab.title()));
        }
        if want == "T" {
            assert!(!page_requests(&seen).is_empty());
            assert_eq!(tab.url(), Some(url::Url::parse(&target).unwrap()));
        }

        t.stop().await;
    }
    assert!(wrong.is_empty(), "{wrong:?}");
}

/// HTML that comes in once the navigation started again has committed, or after the user went
/// on to another page: the shell's page for the failure is still dropped, and any other HTML at
/// its address is shown.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn only_the_shells_page_for_the_failure_is_dropped_once_it_loaded() {
    let Some((name, addr)) = own_name().await else {
        eprintln!("skipped: the system's resolver gives no address of this machine for its name");
        return;
    };
    let port = serve(addr, html("<title>T</title>")).await;
    let target = format!("http://{name}:{port}/");
    let mut wrong = Vec::new();
    for (case, moved_on, want) in [
        ("the failure's", false, "T"),
        ("the failure's", true, "Next"),
        ("no id", false, "Shown"),
        ("another navigation's", false, "Shown"),
    ] {
        let mut t = asking().await;
        let tab = t.zone.tab_builder().create().await.expect("tab");

        tab.navigate(target.clone()).await.unwrap();
        let first = failed_navigation(&mut t.events, tab.tab_id, true).await;
        answer(&t.engine, DnsFallbackAnswer::UntilRecovered);
        told_until(&mut t.events, finished(tab.tab_id)).await;
        assert_eq!(tab.title(), "T");
        if moved_on {
            tab.navigate("data:text/html,<title>Next</title>").await.unwrap();
            told_until(&mut t.events, finished(tab.tab_id)).await;
            assert_eq!(tab.title(), "Next");
        }

        let id = match case {
            "the failure's" => first,
            "another navigation's" => Some(NavigationId::new()),
            _ => None,
        };
        tab.send(for_failure(load_html("Shown", &target), id)).await.unwrap();
        if want == "Shown" {
            told_until(&mut t.events, finished(tab.tab_id)).await;
        } else {
            told_within(&mut t.events, Duration::from_secs(1)).await;
        }
        println!("{case}, moved on {moved_on}: {}", tab.title());
        if tab.title() != want {
            wrong.push((case, moved_on, tab.title()));
        }

        t.stop().await;
    }
    assert!(wrong.is_empty(), "{wrong:?}");
}

/// The shell's page for the failure comes in before the allow: it is shown, and the allow still
/// starts the navigation again. Sent once more after that, it is dropped.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_shells_page_for_the_failure_is_shown_until_the_allow() {
    let Some((name, addr)) = own_name().await else {
        eprintln!("skipped: the system's resolver gives no address of this machine for its name");
        return;
    };
    let port = serve(addr, html("<title>T</title>")).await;
    let target = format!("http://{name}:{port}/");
    let mut t = asking().await;
    let tab = t.zone.tab_builder().create().await.expect("tab");

    tab.navigate(target.clone()).await.unwrap();
    let first = failed_navigation(&mut t.events, tab.tab_id, true).await;
    let page = for_failure(failure_page(&target), first);
    tab.send(page.clone()).await.unwrap();
    told_until(&mut t.events, finished(tab.tab_id)).await;
    assert_eq!(tab.title(), "Could not load");

    answer(&t.engine, DnsFallbackAnswer::UntilRecovered);
    told_until(&mut t.events, finished(tab.tab_id)).await;
    assert_eq!(tab.title(), "T");

    tab.send(page).await.unwrap();
    assert_eq!(told_within(&mut t.events, Duration::from_secs(1)).await, []);
    assert_eq!(tab.title(), "T");

    t.stop().await;
}

/// The user stops the navigation started again: the shell's page for the first failure is
/// still dropped, and the tab stays as it was. HTML without an id is shown, and that page does
/// not replace it either.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_shells_page_for_the_failure_is_dropped_after_a_stop() {
    let Some((name, addr)) = own_name().await else {
        eprintln!("skipped: the system's resolver gives no address of this machine for its name");
        return;
    };
    // Slow, so the navigation started again is still loading when it is stopped.
    let (port, _) = serve_recording(addr, Duration::from_secs(5), |_| html("<title>T</title>")).await;
    let target = format!("http://{name}:{port}/");
    let mut t = asking().await;
    let tab = t.zone.tab_builder().create().await.expect("tab");

    tab.navigate(target.clone()).await.unwrap();
    let first = failed_navigation(&mut t.events, tab.tab_id, true).await;
    answer(&t.engine, DnsFallbackAnswer::UntilRecovered);
    let started = |told: &[Told]| told.iter().any(|t| matches!(t, Told::Started(..)));
    told_until(&mut t.events, started).await;
    tab.send(TabCommand::CancelNavigation).await.unwrap();
    failed_navigation(&mut t.events, tab.tab_id, false).await;

    tab.send(for_failure(failure_page(&target), first)).await.unwrap();
    assert_eq!(told_within(&mut t.events, Duration::from_secs(1)).await, []);

    tab.send(load_html("Shown", &target)).await.unwrap();
    told_until(&mut t.events, finished(tab.tab_id)).await;
    assert_eq!(tab.title(), "Shown");

    tab.send(for_failure(failure_page(&target), first)).await.unwrap();
    assert_eq!(told_within(&mut t.events, Duration::from_secs(1)).await, []);
    assert_eq!(tab.title(), "Shown");

    t.stop().await;
}

/// The navigation started again fails too: the shell's page for that failure is shown, and the
/// one for the first failure is not, whichever comes in first.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_shells_page_for_a_second_failure_is_shown() {
    for first_comes_last in [false, true] {
        let mut t = asking().await;
        let tab = t.zone.tab_builder().create().await.expect("tab");

        tab.navigate("http://a.test/").await.unwrap();
        let first = failed_navigation(&mut t.events, tab.tab_id, true).await;
        answer(&t.engine, DnsFallbackAnswer::UntilRecovered);
        // a.test is not a name the system resolver knows either.
        let second = failed_navigation(&mut t.events, tab.tab_id, false).await;
        assert_ne!(first, second);

        let mut pages = vec![("First", first), ("Second", second)];
        if first_comes_last {
            pages.reverse();
        }
        for (title, id) in pages {
            tab.send(for_failure(load_html(title, "http://a.test/"), id))
                .await
                .unwrap();
        }
        let mut got = told_until(&mut t.events, finished(tab.tab_id)).await;
        got.extend(told_within(&mut t.events, Duration::from_secs(1)).await);
        let shown = got.iter().filter(|told| **told == Told::Finished(tab.tab_id)).count();
        assert_eq!(shown, 1, "first last {first_comes_last}: {got:?}");
        assert_eq!(tab.title(), "Second", "first last {first_comes_last}: {got:?}");

        t.stop().await;
    }
}

/// A history restored over a navigation that failed waiting: the allow does not start the old
/// navigation again, also when nothing in the new history can be shown.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_restored_history_drops_the_failure_it_replaced() {
    let mut t = asking().await;
    let tab = t.zone.tab_builder().create().await.expect("tab");

    tab.navigate("http://a.test/").await.unwrap();
    let got = told_until(&mut t.events, failed(tab.tab_id)).await;
    assert!(got.contains(&Told::Failed(tab.tab_id, true)), "{got:?}");
    let history = gosub_engine::tab::History::default();
    tab.send(TabCommand::RestoreHistory { history }).await.unwrap();
    // Nothing in the new history can be shown: the restore ends in a cancel.
    let tab_id = tab.tab_id;
    let restored = |event: &EngineEvent| match event {
        EngineEvent::Navigation { tab_id: id, event } => {
            *id == tab_id && matches!(event, NavigationEvent::Cancelled { .. })
        }
        _ => false,
    };
    wait_for(&mut t.events, "the restore", restored).await;

    answer(&t.engine, DnsFallbackAnswer::UntilRecovered);
    assert_eq!(told_within(&mut t.events, Duration::from_secs(1)).await, []);

    t.stop().await;
}

/// A navigation cancelled after it failed waiting for the answer is not started again; another
/// tab's is.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_cancelled_navigation_is_not_started_again() {
    let mut t = asking().await;
    let cancelled = t.zone.tab_builder().create().await.expect("tab");
    let kept = t.zone.tab_builder().create().await.expect("tab");
    for tab in [&cancelled, &kept] {
        tab.navigate("http://a.test/").await.unwrap();
        let got = told_until(&mut t.events, failed(tab.tab_id)).await;
        assert!(got.contains(&Told::Failed(tab.tab_id, true)), "{got:?}");
    }
    cancelled.send(TabCommand::CancelNavigation).await.unwrap();
    // Shown after the cancel, so the cancel is taken once this is.
    cancelled.send(failure_page("http://a.test/")).await.unwrap();
    told_until(&mut t.events, finished(cancelled.tab_id)).await;

    answer(&t.engine, DnsFallbackAnswer::UntilRecovered);
    let mut got = told_until(&mut t.events, failed(kept.tab_id)).await;
    got.extend(told_within(&mut t.events, Duration::from_secs(1)).await);
    assert!(
        got.contains(&Told::Started(kept.tab_id, "http://a.test/".into())),
        "{got:?}"
    );
    assert!(
        !got.iter()
            .any(|t| matches!(t, Told::Started(tab, _) if *tab == cancelled.tab_id)),
        "{got:?}"
    );

    t.stop().await;
}
