//! Process isolation, exercised for real: the network stack and the image
//! decoder each running in their own sandboxed process, plus the font property a
//! future renderer process depends on.

// Nothing here exists without the machinery it drives; the single-process build
// has no child roles to test.
#![cfg(feature = "process-isolation")]
#![allow(clippy::expect_used)] // a harness that will not start must fail the test loudly

use std::process::Command;

fn harness() -> &'static str {
    env!("CARGO_BIN_EXE_isolation-harness")
}

fn run(scenario: &str) -> std::process::Output {
    Command::new(harness())
        .arg(scenario)
        .output()
        .expect("spawn isolation-harness")
}

fn run_with_backend(scenario: &str, backend: &str) -> std::process::Output {
    Command::new(harness())
        .args([scenario, backend])
        .output()
        .expect("spawn isolation-harness")
}

/// Runs the harness with `args` and fails with what it printed unless it succeeds.
fn expect_ok(args: &[&str]) {
    let out = Command::new(harness())
        .args(args)
        .output()
        .expect("spawn isolation-harness");
    assert!(
        out.status.success(),
        "isolation-harness {} failed:\n{}\n{}",
        args.join(" "),
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
}

/// The boundary itself: a request crosses into a separate, sandboxed process and
/// the response comes back byte-for-byte.
///
/// This is also the sandbox's own regression test. A real network stack needs
/// syscalls the synthetic one in the proof of concept never made - reading the
/// trust store, resolving names, driving an async reactor - so a filter that is
/// too tight shows up here as a `SIGSYS` rather than as a mysteriously failing
/// page much later.
#[test]
fn a_request_completes_through_the_network_process() {
    let out = run("direct");
    assert!(
        out.status.success(),
        "fetch through the network process failed:\n{}",
        String::from_utf8_lossy(&out.stderr)
    );
}

/// A request through the network process reports the events an in-process
/// fetch would - start, request, headers, connection, end - in order, and ends
/// exactly once however it ends. One that joins another's fetch names it by
/// the engine's id.
#[test]
fn a_request_through_the_network_process_reports_its_events() {
    let out = run("net-events");
    assert!(
        out.status.success(),
        "the network process did not report a request's events as expected:\n{}",
        String::from_utf8_lossy(&out.stderr)
    );
}

/// A navigation through the network process shows up on the embedder's
/// resource stream: the document request starts, reports the HTTP version and
/// address it was answered over, and finishes.
#[cfg(target_os = "linux")]
#[test]
fn a_navigation_through_the_network_process_reports_its_requests() {
    let out = run("engine-net-events");
    assert!(
        out.status.success(),
        "the document request was not reported:\n{}",
        String::from_utf8_lossy(&out.stderr)
    );
}

/// The same navigation fetched in process reports the same.
#[cfg(target_os = "linux")]
#[test]
fn an_in_process_navigation_reports_its_requests() {
    let out = run_with_backend("engine-net-events", "in-process");
    assert!(
        out.status.success(),
        "the document request was not reported:\n{}",
        String::from_utf8_lossy(&out.stderr)
    );
}

/// The network process builds its fetchers from the engine's `net.*`
/// settings, not from sonar's defaults: `variant` picks which one is checked.
#[cfg(target_os = "linux")]
fn expect_net_settings(variant: &str) {
    let out = run_with_backend("engine-net-settings", variant);
    assert!(
        out.status.success(),
        "the settings did not reach the network process ({variant}):\n{}",
        String::from_utf8_lossy(&out.stderr)
    );
}

/// Nothing set: requests leave with the computed compat UA, not
/// `gosub-sonar/<version>`.
#[cfg(target_os = "linux")]
#[test]
fn the_network_process_sends_the_compat_user_agent() {
    expect_net_settings("default");
}

/// The network process resolves names from dns.local.table.
#[cfg(target_os = "linux")]
#[test]
fn the_network_process_answers_from_the_override_table() {
    expect_net_settings("dns-override");
}

/// `net.user_agent` set to "" is the same as unset.
#[cfg(target_os = "linux")]
#[test]
fn the_network_process_sends_the_compat_user_agent_for_an_empty_setting() {
    expect_net_settings("empty");
}

#[cfg(target_os = "linux")]
#[test]
fn the_network_process_sends_the_user_agent_from_the_settings() {
    expect_net_settings("custom");
}

/// A setting other than the UA: `net.timeout.request_secs` ends a request
/// the server never answers.
#[cfg(target_os = "linux")]
#[test]
fn the_network_process_keeps_the_request_timeout_from_the_settings() {
    expect_net_settings("timeout");
}

/// A gopher navigation is served from the network process, not the broker, a link falls
/// back on its menu's mirror there, and `net.gopher.enabled` off refuses it before it
/// reaches the server.
#[cfg(feature = "gopher")]
#[test]
fn a_gopher_navigation_is_served_from_the_network_process() {
    let out = run("engine-gopher");
    assert!(
        out.status.success(),
        "gopher scenario failed:\n{}\n{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
}

/// The network process resolves a gopher host from dns.local.table.
#[cfg(feature = "gopher")]
#[test]
fn a_gopher_navigation_resolves_from_the_override_table() {
    expect_ok(&["engine-gopher-override"]);
}

/// A tab's security state with the network process fetching: an http page, a failed
/// handshake and its error page, which keeps the failure, one failed on a redirect hop,
/// which the state names, and a page's mixed content, listed as blocked and upgraded.
#[test]
fn a_tabs_security_state_through_the_network_process() {
    let out = run("engine-security");
    assert!(
        out.status.success(),
        "security scenario failed:\n{}\n{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
}

/// A gemini navigation is served over TLS from the network process, the certificate it
/// showed is pinned in the zone, and another certificate on the same port is refused.
#[cfg(feature = "gemini")]
#[test]
fn a_gemini_navigation_is_served_from_the_network_process_and_pinned() {
    let out = run("engine-gemini");
    assert!(
        out.status.success(),
        "gemini scenario failed:\n{}\n{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
}

/// A body too large for one IPC frame crosses whole as a sealed memfd on Linux
/// (and is refused, promptly, elsewhere), and the network process keeps serving.
#[test]
fn an_oversized_body_is_refused_without_stalling_the_link() {
    let out = run("oversized");
    assert!(
        out.status.success(),
        "oversized body scenario failed:\n{}\n{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
}

/// A zone whose local store is a `FileLocalStore` is routed through the
/// storage process by default.
#[cfg(target_os = "linux")]
#[test]
fn a_zones_file_local_store_is_routed_through_the_storage_service() {
    let out = run("engine-storage-service");
    assert!(
        out.status.success(),
        "engine storage service scenario failed:\n{}\n{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
}

#[cfg(target_os = "linux")]
#[test]
fn local_storage_is_served_by_the_storage_service() {
    let out = run("storage");
    assert!(
        out.status.success(),
        "storage scenario failed:\n{}\n{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
}

/// The cookie vault on its own: jar that forwards, HttpOnly split, zone
/// partitioning, persistence brokered through a real SQLite store.
#[cfg(target_os = "linux")]
#[test]
fn the_cookie_vault_holds_partitioned_jars_and_persists_through_the_broker() {
    let out = run("vault");
    assert!(
        out.status.success(),
        "vault scenario failed:\n{}\n{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
}

/// The escape audit inside every process of a running engine: nothing a
/// compromised child would try - files, sockets, fork, exec, signals, the
/// broker's memory - comes out other than the role's design says.
#[cfg(target_os = "linux")]
#[test]
fn no_process_finds_a_way_out_of_its_sandbox() {
    let out = run_with_backend("escape-audit", "parley");
    assert!(
        out.status.success(),
        "escape audit failed:\n{}\n{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
}

/// A vault that dies is respawned on the next use: the zone comes back from
/// its store and the network process gets a new line, so the cookie still
/// reaches the next request.
#[cfg(target_os = "linux")]
#[test]
fn a_dead_cookie_vault_is_respawned_with_its_zones() {
    for mode in [
        &["engine-cookie-vault", "respawn"][..],
        &["engine-cookie-vault", "respawn", "in-process"][..],
    ] {
        let out = Command::new(harness())
            .args(mode)
            .output()
            .expect("spawn isolation-harness");
        assert!(
            out.status.success(),
            "{mode:?} failed:\n{}\n{}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
    }
}

/// A network process that dies is respawned on the next request, and given
/// a new line to the same vault: the cookie it held still reaches that request.
#[cfg(target_os = "linux")]
#[test]
fn a_dead_network_process_is_respawned_with_its_vault_line() {
    let out = Command::new(harness())
        .args(["engine-cookie-vault", "net-respawn"])
        .output()
        .expect("spawn isolation-harness");
    assert!(
        out.status.success(),
        "net-respawn failed:\n{}\n{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
}

/// With the vault and the network process on, a cookie a page sets reaches the
/// page's next request without the engine process ever attaching it.
#[cfg(target_os = "linux")]
#[test]
fn a_cookie_flows_from_the_vault_through_the_network_process() {
    let out = run("engine-cookie-vault");
    assert!(
        out.status.success(),
        "engine cookie vault scenario failed:\n{}\n{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
}

/// `SameSite` follows who asked, with the jars in the vault: a link from
/// another site sends `Lax` cookies only, an image another site embeds sends
/// neither, the user's own navigation sends both. Through the network process,
/// which asks under the broker's grant, and in process.
#[cfg(target_os = "linux")]
#[test]
fn samesite_follows_the_initiator_through_the_vault() {
    for mode in [
        &["engine-cookie-vault", "cross-site"][..],
        &["engine-cookie-vault", "cross-site", "in-process"][..],
    ] {
        let out = Command::new(harness())
            .args(mode)
            .output()
            .expect("spawn isolation-harness");
        assert!(
            out.status.success(),
            "{mode:?} failed:\n{}\n{}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
    }
}

/// A zone from the bare `zone_builder()` keeps its jar in the vault too, not
/// only one whose services name no jar.
#[cfg(target_os = "linux")]
#[test]
fn a_builder_zone_keeps_its_cookies_in_the_vault() {
    let out = run_with_backend("engine-cookie-vault", "builder");
    assert!(
        out.status.success(),
        "engine cookie vault (builder) scenario failed:\n{}\n{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
}

/// A cookie a redirect sets rides on the hop it redirects to: asked of the
/// vault by the network process hop by hop, or of the tab's jar by the
/// fetcher in process. Through the network process the vault's audit finds
/// the hop among the redirects reported, and the process lives on.
#[cfg(target_os = "linux")]
#[test]
fn a_redirects_cookie_rides_on_its_next_hop() {
    for mode in [
        &["engine-cookie-vault", "redirect"][..],
        &["engine-cookie-vault", "redirect", "in-process"][..],
    ] {
        let out = Command::new(harness())
            .args(mode)
            .output()
            .expect("spawn isolation-harness");
        assert!(
            out.status.success(),
            "{mode:?} failed:\n{}\n{}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
    }
}

/// Without the vault the broker attaches the cookies; the network process
/// must send them as they came.
#[cfg(target_os = "linux")]
#[test]
fn a_broker_attached_cookie_crosses_the_network_process() {
    let out = run_with_backend("engine-cookie-vault", "no-vault");
    assert!(
        out.status.success(),
        "engine cookie (no vault) scenario failed:\n{}\n{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
}

/// The same with in-process fetching: the broker's forwarding jar asks the vault.
#[cfg(target_os = "linux")]
#[test]
fn a_cookie_flows_from_the_vault_with_in_process_fetching() {
    let out = run_with_backend("engine-cookie-vault", "in-process");
    assert!(
        out.status.success(),
        "engine cookie vault (in-process) scenario failed:\n{}\n{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
}

/// A streamed body crosses the network-process boundary through a
/// shared-memory ring: head in-band, ring fd right behind it, bytes intact.
#[cfg(target_os = "linux")]
#[test]
fn a_body_streams_through_the_network_process() {
    let out = run("stream");
    assert!(
        out.status.success(),
        "streaming scenario failed:\n{}\n{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
}

/// Resolving a real hostname inside the sandboxed network process: a
/// reserved `.invalid` name must fail to resolve without taking the process
/// down (the NSS `dlopen` and resolver syscalls that `127.0.0.1` never
/// exercises), the strict fetcher must refuse loopback, and the process must
/// still serve afterwards.
#[test]
fn the_network_process_survives_hostname_resolution() {
    let out = run("resolve");
    assert!(
        out.status.success(),
        "hostname resolution scenario failed:\n{}\n{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
}

/// Starting the network process sends no DNS query: it loads the resolver's modules without
/// a lookup, which would go out unencrypted also when the user chose DoH or DoT.
#[test]
#[cfg(target_os = "linux")]
fn the_network_process_starts_without_a_dns_query() {
    expect_ok(&["quiet-start"]);
}

/// In `system` mode the sandboxed network process resolves a name that exists, this machine's own,
/// on its first lookup: what the system's resolver opens or loads then is there already.
#[test]
#[cfg(any(target_os = "macos", target_os = "windows"))]
fn the_network_process_resolves_an_existing_name() {
    // The name macOS answers for over mDNS; its host name can be one the network gave it.
    #[cfg(target_os = "macos")]
    let name = {
        let out = Command::new("scutil")
            .args(["--get", "LocalHostName"])
            .output()
            .expect("run scutil");
        assert!(out.status.success(), "this Mac has no local host name: {out:?}");
        format!("{}.local", String::from_utf8_lossy(&out.stdout).trim())
    };
    #[cfg(target_os = "windows")]
    let name = gethostname::gethostname().into_string().expect("a host name in UTF-8");
    expect_ok(&["resolve-existing", &name]);
}

/// http and gopher go through the SOCKS proxy the environment names, which the network process
/// cannot see itself, and the proxy gets the host's name to resolve, unless the user blocked it.
#[cfg(feature = "gopher")]
#[test]
fn the_network_process_goes_through_the_socks_proxy() {
    expect_ok(&["engine-proxy", "socks"]);
}

/// The same in process: `socks5://` leaves the names to the proxy here too.
#[cfg(feature = "gopher")]
#[test]
fn the_engine_leaves_names_to_the_socks_proxy() {
    expect_ok(&["engine-proxy", "socks-in-process"]);
}

/// A proxy given by a name that leads to this machine carries what a public page loads too, and
/// does not let the page get to another server by that name.
#[cfg(feature = "gopher")]
#[test]
fn a_proxy_given_by_a_local_name_carries_subresources() {
    expect_ok(&["engine-proxy", "socks-localhost"]);
    expect_ok(&["engine-proxy", "socks-short-address"]);
    expect_ok(&["engine-proxy", "http-named"]);
}

/// The same in process.
#[cfg(feature = "gopher")]
#[test]
fn a_proxy_given_by_a_local_name_carries_subresources_in_process() {
    expect_ok(&["engine-proxy", "socks-localhost-in-process"]);
}

/// An http proxy carries http only: gopher connects directly.
#[cfg(feature = "gopher")]
#[test]
fn the_network_process_goes_through_the_http_proxy() {
    expect_ok(&["engine-proxy", "http"]);
    expect_ok(&["engine-proxy", "http-user"]);
}

/// The http proxy in the system's settings, which the sandbox keeps the network process from
/// reading on macOS. A name for it that leads to this machine carries subresources too, an
/// address in its exceptions goes direct, and a proxy variable goes before it.
#[cfg(feature = "gopher")]
#[test]
fn the_network_process_goes_through_the_system_s_proxy() {
    expect_ok(&["engine-proxy", "system"]);
    expect_ok(&["engine-proxy", "system-set-aside"]);
    expect_ok(&["engine-proxy", "unusable-system"]);
}

/// The same in process.
#[cfg(feature = "gopher")]
#[test]
fn the_engine_goes_through_the_system_s_proxy() {
    expect_ok(&["engine-proxy", "system-in-process"]);
    expect_ok(&["engine-proxy", "system-set-aside-in-process"]);
    expect_ok(&["engine-proxy", "unusable-system-in-process"]);
}

/// A proxy variable that names no usable proxy fails what the proxy would have carried,
/// rather than letting it go out directly, and the network process stays.
#[cfg(feature = "gopher")]
#[test]
fn the_network_process_does_not_go_around_an_unusable_proxy() {
    expect_ok(&["engine-proxy", "unusable"]);
    expect_ok(&["engine-proxy", "unusable-host"]);
    expect_ok(&["engine-proxy", "unusable-http"]);
    expect_ok(&["engine-proxy", "unusable-placeholder"]);
}

/// The same in process, where gopher does not wait for the http(s) fetchers.
#[cfg(feature = "gopher")]
#[test]
fn the_engine_does_not_go_around_an_unusable_proxy() {
    expect_ok(&["engine-proxy", "unusable-in-process"]);
    expect_ok(&["engine-proxy", "unusable-host-in-process"]);
    expect_ok(&["engine-proxy", "unusable-http-in-process"]);
    expect_ok(&["engine-proxy", "unusable-placeholder-in-process"]);
}

/// The sandboxed network process asks a nameserver itself, over UDP.
#[test]
fn the_network_process_asks_a_nameserver_over_udp() {
    expect_ok(&["nameservers", "udp"]);
}

/// A truncated answer is asked again over TCP, from inside the sandbox.
#[test]
fn the_network_process_asks_a_nameserver_over_tcp_after_a_truncated_answer() {
    expect_ok(&["nameservers", "tcp"]);
}

/// The hosts file comes from the broker: the child answers from contents it could not have
/// read itself, and the nameserver is not asked.
#[test]
fn the_network_process_answers_from_the_hosts_file_the_broker_sent() {
    expect_ok(&["nameservers", "hosts"]);
}

/// A name moved in the DNS settings is looked up again by the running network process, and
/// the connection pooled to its old address is not reused.
#[test]
fn the_network_process_follows_a_name_moved_in_the_dns_settings() {
    expect_ok(&["dns-live", "moved"]);
}

/// A name blocked in the DNS settings fails in the running network process.
#[test]
fn the_network_process_stops_loading_a_name_blocked_in_the_dns_settings() {
    expect_ok(&["dns-live", "blocked"]);
}

/// An override table and a hosts file of more text than fits in one message do not keep the
/// network process from starting, or from taking a change to them.
#[test]
fn the_network_process_starts_with_an_override_table_over_the_message_limit() {
    expect_ok(&["dns-live", "large"]);
}

/// A fetcher of the network process that could not drop its connections when the DNS settings
/// changed does it before a later request. Its sandbox lets it read only the system's trust
/// store, so the one taken away is a symlink to that.
#[cfg(target_os = "linux")]
#[test]
fn the_network_process_tries_a_failed_connection_reset_again() {
    let Some(bundle) = [
        "/etc/ssl/certs/ca-certificates.crt",
        "/etc/pki/tls/certs/ca-bundle.crt",
        "/etc/ssl/cert.pem",
    ]
    .into_iter()
    .find(|path| std::path::Path::new(path).exists()) else {
        eprintln!("skipped: no CA bundle in the places looked at");
        return;
    };
    let dir = tempfile::tempdir().expect("a temporary directory");
    let link = dir.path().join("ca.pem");
    std::os::unix::fs::symlink(bundle, &link).expect("link the CA bundle");
    let out = Command::new(harness())
        .args(["dns-live", "reset-fails"])
        .arg(&link)
        .env("SSL_CERT_FILE", &link)
        .env_remove("SSL_CERT_DIR")
        .output()
        .expect("spawn isolation-harness");
    assert!(
        out.status.success(),
        "{}\n{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
}

/// A `dns.*` change made through the settings store reaches the running network process: an
/// http and a gopher navigation follow a moved name, and clearing the DNS cache leaves it
/// working.
#[cfg(feature = "gopher")]
#[test]
fn a_dns_settings_change_reaches_the_network_process() {
    expect_ok(&["engine-dns-live"]);
}

/// With the network process on, a zone without the DNS cache asks the nameserver every time
/// and leaves nothing for a zone with it; `clear_dns_cache` empties the network process's.
#[test]
fn the_network_process_caches_lookups_only_for_zones_with_the_dns_cache() {
    expect_ok(&["engine-dns-cache", "net"]);
}

/// The same in process.
#[test]
fn the_engine_caches_lookups_only_for_zones_with_the_dns_cache() {
    expect_ok(&["engine-dns-cache", "in-process"]);
}

/// A `dns.*` change made while the engine starts, before the I/O thread listens for changes,
/// is not lost.
#[cfg(feature = "gopher")]
#[test]
fn a_dns_settings_change_made_while_the_engine_starts_applies() {
    expect_ok(&["engine-dns-live", "early"]);
}

/// `dns.remote.fallback = ask` with the network process on: its resolver's question reaches
/// the embedder and says a proxy is in use, the name it failed on reaches the engine, a
/// question its replaced resolver no longer waits for is taken back, and the allow goes back.
#[test]
fn the_network_process_asks_before_falling_back() {
    expect_ok(&["engine-dns-ask"]);
}

/// A respawned network process resolves by the DNS settings last sent, not those it was
/// first started with.
#[test]
fn a_respawned_network_process_keeps_the_changed_dns_settings() {
    expect_ok(&["dns-live", "respawn"]);
}

/// A DoH server on loopback, for `dns.test`, in a thread of its own: it answers every A
/// query with 127.0.0.1 and every other query with no records. Gives its port, the CA that
/// signed its certificate (DER) and the names it was asked.
fn doh_server() -> (u16, Vec<u8>, std::sync::Arc<parking_lot::Mutex<Vec<String>>>) {
    use std::sync::Arc;

    // localhost too, for a page fetched from it over HTTPS.
    let (ca, config) = gosub_dns::test_server::certificates(&["dns.test", "localhost"], true);
    let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind the DoH server");
    listener.set_nonblocking(true).expect("nonblocking");
    let port = listener.local_addr().expect("local address").port();
    let asked: Arc<parking_lot::Mutex<Vec<String>>> = Arc::default();
    let log = Arc::clone(&asked);
    std::thread::spawn(move || {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("runtime");
        runtime.block_on(async move {
            let listener = tokio::net::TcpListener::from_std(listener).expect("listener");
            gosub_dns::test_server::serve_doh(listener, config, move |query| {
                let (name, reply) = dns_reply(query)?;
                log.lock().push(name);
                Some((200, reply))
            })
            .await;
        });
    });
    (port, ca, asked)
}

/// The name asked in `query`, and the answer: 127.0.0.1 for an A query, no records for any
/// other.
fn dns_reply(query: &[u8]) -> Option<(String, Vec<u8>)> {
    let mut labels = Vec::new();
    let mut at = 12;
    loop {
        let len = usize::from(*query.get(at)?);
        at += 1;
        if len == 0 {
            break;
        }
        labels.push(String::from_utf8_lossy(query.get(at..at + len)?).into_owned());
        at += len;
    }
    let question = query.get(12..at + 4)?;
    let is_a = query.get(at..at + 2)? == [0, 1];
    let mut reply = query.get(..2)?.to_vec();
    // A response to a recursive query, recursion available, no error; one question.
    reply.extend_from_slice(&[0x81, 0x80, 0, 1, 0, u8::from(is_a), 0, 0, 0, 0]);
    reply.extend_from_slice(question);
    if is_a {
        // The name by pointer to the question, A, IN, TTL 60, 127.0.0.1.
        reply.extend_from_slice(&[0xc0, 12, 0, 1, 0, 1, 0, 0, 0, 60, 0, 4, 127, 0, 0, 1]);
    }
    Some((labels.join("."), reply))
}

/// `doh` mode inside the sandbox: the network process asks a DoH server over HTTPS, checks
/// its certificate against the test's CA alone, and loads the page. The platform's verifier is
/// `the_network_process_checks_a_doh_certificate_with_the_platform_verifier`'s.
#[test]
fn the_network_process_asks_a_doh_server() {
    let (port, ca, asked) = doh_server();
    let ca: String = ca.iter().map(|byte| format!("{byte:02x}")).collect();
    expect_ok(&["doh", &port.to_string(), &ca]);
    assert!(asked.lock().iter().any(|name| name == "doh.test"), "{:?}", asked.lock());
}

/// [`doh_server`] over TLS instead.
fn dot_server() -> (u16, Vec<u8>, std::sync::Arc<parking_lot::Mutex<Vec<String>>>) {
    use std::sync::Arc;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    let (ca, config) = gosub_dns::test_server::certificates(&["dns.test"], false);
    let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind the DoT server");
    listener.set_nonblocking(true).expect("nonblocking");
    let port = listener.local_addr().expect("local address").port();
    let asked: Arc<parking_lot::Mutex<Vec<String>>> = Arc::default();
    let log = Arc::clone(&asked);
    std::thread::spawn(move || {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("runtime");
        runtime.block_on(async move {
            let listener = tokio::net::TcpListener::from_std(listener).expect("listener");
            let acceptor = tokio_rustls::TlsAcceptor::from(config);
            while let Ok((stream, _)) = listener.accept().await {
                let (acceptor, log) = (acceptor.clone(), Arc::clone(&log));
                tokio::spawn(async move {
                    let Ok(mut stream) = acceptor.accept(stream).await else {
                        return;
                    };
                    while let Ok(len) = stream.read_u16().await {
                        let mut query = vec![0; usize::from(len)];
                        if stream.read_exact(&mut query).await.is_err() {
                            return;
                        }
                        let Some((name, reply)) = dns_reply(&query) else {
                            return;
                        };
                        log.lock().push(name);
                        let mut framed = (reply.len() as u16).to_be_bytes().to_vec();
                        framed.extend(reply);
                        if stream.write_all(&framed).await.is_err() || stream.flush().await.is_err() {
                            return;
                        }
                    }
                });
            }
        });
    });
    (port, ca, asked)
}

fn expect_dns_through_proxy(mode: &str, proxy: &str, names: &[&str]) {
    let (port, ca, asked) = if mode == "doh" { doh_server() } else { dot_server() };
    let ca: String = ca.iter().map(|byte| format!("{byte:02x}")).collect();
    expect_ok(&["dns-proxy", mode, proxy, &port.to_string(), &ca]);
    let mut asked = asked.lock().clone();
    asked.sort();
    asked.dedup();
    assert_eq!(asked, names, "{mode}, {proxy}");
}

/// DoH from inside the sandbox goes through the proxy the broker names, which gets the
/// server's address and not the names.
#[test]
fn the_network_process_asks_a_doh_server_through_the_proxy() {
    expect_dns_through_proxy("doh", "socks", &["page.test"]);
    expect_dns_through_proxy("doh", "http", &["page.test"]);
}

/// The same for DoT.
#[test]
fn the_network_process_asks_a_dot_server_through_the_proxy() {
    expect_dns_through_proxy("dot", "socks", &["page.test"]);
    expect_dns_through_proxy("dot", "http", &["page.test"]);
}

/// A proxy given by a name only the DoH server knows: the name is looked up directly, and
/// pages load through the proxy.
#[test]
fn the_network_process_finds_the_proxy_by_name_over_doh() {
    expect_dns_through_proxy("doh", "named", &["page.test", "proxy.test"]);
}

/// Plain DNS goes over TCP through the proxy, never over UDP, and still does after a settings
/// change.
#[test]
fn the_network_process_asks_a_nameserver_through_the_proxy() {
    expect_ok(&["engine-dns-proxy", "net"]);
}

/// The same in process.
#[test]
fn the_engine_asks_a_nameserver_through_the_proxy() {
    expect_ok(&["engine-dns-proxy", "in-process"]);
}

fn expect_untrusted(variant: &str) {
    let (port, _, asked) = doh_server();
    expect_ok(&["untrusted", variant, &port.to_string()]);
    assert!(asked.lock().is_empty(), "{:?}", asked.lock());
}

/// The platform's verifier checks a DoH server's certificate inside the sandbox: one that no
/// trust store has is refused. On macOS Security.framework needs trustd for that.
#[test]
fn the_network_process_checks_a_doh_certificate_with_the_platform_verifier() {
    expect_untrusted("doh");
}

/// The same for a page over HTTPS.
#[test]
fn the_network_process_checks_an_https_certificate_with_the_platform_verifier() {
    expect_untrusted("https");
}

/// A *spawned* child must run under the restricted token, not fall back to
/// the inherited one: `gosub_sandbox::spawn` reports the fallback on stderr,
/// which the harness (spawning the network process) inherits.
#[cfg(target_os = "windows")]
#[test]
fn spawned_children_get_a_restricted_token() {
    let out = run("direct");
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        out.status.success(),
        "the direct scenario failed before it could prove anything about the token:\n{stderr}"
    );
    assert!(
        !stderr.contains("using inherited token"),
        "a child fell back to the inherited token - restricted_token() failed:\n{stderr}"
    );
}

/// A reload asks past the cache and a body limit holds in the network process too: the
/// request's cache mode and `max_bytes` cross the link.
#[test]
fn a_cache_mode_and_a_body_limit_cross_the_network_process() {
    let out = run("engine-cache-mode");
    assert!(
        out.status.success(),
        "cache mode / body limit scenario failed:\n{}\n{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
}

/// A tab's disabled cache holds in the network process: its requests reach the server
/// although the page is fresh in the cache.
#[test]
fn a_disabled_cache_holds_in_the_network_process() {
    let out = run("engine-cache-disabled");
    assert!(
        out.status.success(),
        "disabled cache scenario failed:\n{}\n{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
}

/// The wiring: an ordinary navigation with `security.network_process` on resolves
/// through the child rather than an in-process fetcher.
#[test]
fn a_navigation_resolves_with_process_isolation_enabled() {
    let out = run("engine");
    assert!(
        out.status.success(),
        "navigation under process isolation failed:\n{}",
        String::from_utf8_lossy(&out.stderr)
    );
}

/// Image bytes cross into a throwaway, fully locked-down process and the exact
/// pixels come back.
#[test]
fn an_image_decodes_in_a_separate_process() {
    let out = run("decode");
    assert!(
        out.status.success(),
        "decoding in a separate process failed:\n{}",
        String::from_utf8_lossy(&out.stderr)
    );
}

/// Malformed input comes back as a refusal, not an image and not a hang.
#[test]
fn a_malformed_image_is_refused_rather_than_decoded() {
    let out = run("decode-garbage");
    assert!(
        out.status.success(),
        "malformed image handling failed:\n{}",
        String::from_utf8_lossy(&out.stderr)
    );
}

/// A renderer process must be able to lay out text, and this pins the one
/// arrangement under which it can.
///
/// A renderer denies `openat` - that is most of what makes it a renderer - but
/// font stacks read font files lazily, on first use of a family. Measurement
/// showed the laziness is per family, not per shape: a family resolved and
/// shaped before the sandbox is applied goes on shaping new text at new sizes
/// afterwards, while one first touched under the sandbox dies on `SIGSYS`.
#[test]
fn a_warmed_font_system_can_shape_under_the_renderer_lockdown() {
    let out = run("fonts-under-lockdown");
    expect_full_lockdown(&out, "a warmed font system should still shape once confined");
}

/// Judge a full-lockdown font scenario. Exit 2 means the host has no fonts to
/// test with, which is a skip rather than a failure: the property is about the
/// sandbox, not the machine. Exit 3 means the font system no longer answers
/// `Confinement::Full`; these scenarios only run the backends that promise it
/// (Pango and Skia are covered by the font-readable ones), so that is a
/// failure on purpose, never a skip.
fn expect_full_lockdown(out: &std::process::Output, what: &str) {
    let stderr = String::from_utf8_lossy(&out.stderr);
    if out.status.code() == Some(2) {
        eprintln!("skipping: {}", stderr.trim());
        return;
    }
    assert_ne!(
        out.status.code(),
        Some(3),
        "this backend no longer answers Confinement::Full:\n{stderr}"
    );
    assert!(out.status.success(), "{what}:\n{stderr}");
}

/// A font that arrives *after* the sandbox is applied still works, as long as it
/// arrives as bytes.
#[test]
fn a_web_font_can_be_registered_under_the_renderer_lockdown() {
    let out = run("webfont-under-lockdown");
    expect_full_lockdown(&out, "registering a web font once confined should work");
}

/// The same confinement property, for the *other* always-compiled font system -
/// because the engine is generic over font systems, the property is per
/// implementation, not per engine.
///
/// cosmic-text loads face data lazily per (face, weight), and shaping consults
/// fallback faces a family-by-family warm-up never touches; such a warm-up
/// measurably left it dying on `openat` under the sandbox. This pins its
/// override, which loads every face in the database.
#[test]
fn cosmic_text_can_shape_under_the_renderer_lockdown() {
    let out = run_with_backend("fonts-under-lockdown", "cosmic");
    expect_full_lockdown(
        &out,
        "a prepared cosmic-text font system should still shape once confined",
    );
}

/// Web fonts after lockdown, for cosmic-text - the sequence a renderer actually
/// runs is prepare, confine, then let content register fonts, and for
/// cosmic-text the preparation is load-bearing even for a font that arrives as
/// bytes, because shaping it still consults fallback faces.
#[test]
fn a_web_font_can_be_registered_with_cosmic_text_under_the_renderer_lockdown() {
    let out = run_with_backend("webfont-under-lockdown", "cosmic");
    expect_full_lockdown(
        &out,
        "registering a web font once confined should work with cosmic-text",
    );
}

/// The middle sandbox tier: a renderer allowed to *read font paths and nothing
/// else* (plus one private writable scratch), for font systems that consult
/// the filesystem while shaping and so can never satisfy full confinement.
#[cfg(target_os = "linux")]
#[test]
fn a_font_system_can_shape_under_the_font_readable_lockdown() {
    let out = run("fonts-under-font-readable-lockdown");

    if out.status.code() == Some(2) {
        eprintln!("skipping: {}", String::from_utf8_lossy(&out.stderr).trim());
        return;
    }
    assert!(
        out.status.success(),
        "shaping under the font-readable renderer profile failed:\n{}",
        String::from_utf8_lossy(&out.stderr)
    );
}

/// Web fonts under the middle tier, including the writable-scratch arrangement
/// some backends need (Pango stages a web font as a file; fontconfig's
/// app-font API takes a path, not memory).
#[cfg(target_os = "linux")]
#[test]
fn a_web_font_can_be_registered_under_the_font_readable_lockdown() {
    let out = run("webfont-under-font-readable-lockdown");

    if out.status.code() == Some(2) {
        eprintln!("skipping: {}", String::from_utf8_lossy(&out.stderr).trim());
        return;
    }
    assert!(
        out.status.success(),
        "registering a web font under the font-readable renderer profile failed:\n{}",
        String::from_utf8_lossy(&out.stderr)
    );
}

/// The fork server consumes the confinement answer end to end: for a
/// `Full`-tier font system it warms once, confines itself, and forks a
/// renderer that shapes under the strictest sandbox using only inherited,
/// copy-on-write font state.
#[cfg(target_os = "linux")]
#[test]
fn the_fork_server_forks_a_confined_renderer_for_a_full_tier_font_system() {
    let out = run("fork-server");

    if out.status.code() == Some(2) {
        eprintln!("skipping: {}", String::from_utf8_lossy(&out.stderr).trim());
        return;
    }
    assert!(
        out.status.success(),
        "the fork-server roundtrip failed:\n{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(
        stdout.contains("tier: Full"),
        "expected the default font system to announce the Full tier:\n{stdout}"
    );
}

/// The same roundtrip for the other always-compiled font system, whose warmed
/// state is the per-face override - a forked renderer shaping proves the
/// override's work really crosses the fork.
#[cfg(target_os = "linux")]
#[test]
fn the_fork_server_forks_a_confined_renderer_with_cosmic_text() {
    let out = run_with_backend("fork-server", "cosmic");

    if out.status.code() == Some(2) {
        eprintln!("skipping: {}", String::from_utf8_lossy(&out.stderr).trim());
        return;
    }
    assert!(
        out.status.success(),
        "the cosmic fork-server roundtrip failed:\n{}",
        String::from_utf8_lossy(&out.stderr)
    );
}

/// Resident renderers: one process per (zone, site) shared by its tabs, a
/// cross-site navigation moving a tab to another process, and the last tab
/// leaving shutting the process down.
#[cfg(target_os = "linux")]
#[test]
fn resident_renderers_are_keyed_by_site_and_live_with_their_tabs() {
    let out = run("renderer-lifecycle");

    if out.status.code() == Some(2) {
        eprintln!("skipping: {}", String::from_utf8_lossy(&out.stderr).trim());
        return;
    }
    assert!(
        out.status.success(),
        "the resident renderer lifecycle failed:\n{}",
        String::from_utf8_lossy(&out.stderr)
    );
}

/// A resident renderer keeps a document's decoded images for that document, not for the tab's
/// next document at the same URL, and lets go of them when the tab closes. A tab that leaves
/// while the renderer is busy and comes back keeps its new page.
#[cfg(target_os = "linux")]
#[test]
fn a_resident_renderer_keeps_images_per_document() {
    let out = run("renderer-document-media");

    if out.status.code() == Some(2) {
        eprintln!("skipping: {}", String::from_utf8_lossy(&out.stderr).trim());
        return;
    }
    assert!(
        out.status.success(),
        "images per document in the resident renderer failed:\n{}\n{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
}

/// A resident renderer rasterizes around the viewport, extends on scroll and
/// evicts what falls far behind - the tile budget, out of process.
#[cfg(target_os = "linux")]
#[test]
fn a_resident_renderer_rasterizes_a_viewport_window_and_extends_on_scroll() {
    let out = run("renderer-scroll-window");

    if out.status.code() == Some(2) {
        eprintln!("skipping: {}", String::from_utf8_lossy(&out.stderr).trim());
        return;
    }
    assert!(
        out.status.success(),
        "the resident renderer's scroll window failed:\n{}",
        String::from_utf8_lossy(&out.stderr)
    );
}

/// Hover on a retained page repaints the hovered element's tiles without a
/// parse or layout, and does nothing when the pointer stays put.
#[cfg(target_os = "linux")]
#[test]
fn a_resident_renderer_repaints_hover_without_relayout() {
    let out = run("renderer-hover");

    if out.status.code() == Some(2) {
        eprintln!("skipping: {}", String::from_utf8_lossy(&out.stderr).trim());
        return;
    }
    assert!(
        out.status.success(),
        "the resident renderer's hover repaint failed:\n{}",
        String::from_utf8_lossy(&out.stderr)
    );
}

/// Input on a retained page: a click focuses a field and typing paints into it
/// without a layout; Tab and Space reach a checkbox, which lays the page out
/// again and ships it by hash; Enter submits the form as a navigation request.
#[cfg(target_os = "linux")]
#[test]
fn a_resident_renderer_takes_input_where_its_dom_is() {
    let out = run("renderer-input");

    if out.status.code() == Some(2) {
        eprintln!("skipping: {}", String::from_utf8_lossy(&out.stderr).trim());
        return;
    }
    assert!(
        out.status.success(),
        "the resident renderer's input pass failed:\n{}\n{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
}

/// Input through the engine: the tab worker forwards a press, text and keys to
/// the resident renderer retaining the page, and its focus and submission come
/// back as events; the firehose shows the passes went out of process.
#[cfg(target_os = "linux")]
#[test]
fn input_through_the_engine_reaches_the_resident_renderer() {
    let out = run("engine-remote-input");

    if out.status.code() == Some(2) {
        eprintln!("skipping: {}", String::from_utf8_lossy(&out.stderr).trim());
        return;
    }
    assert!(
        out.status.success(),
        "input through the engine failed:\n{}\n{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
}

/// Scripts through the engine: a page's own scripts and `ExecuteScript` run in the
/// resident renderer, under its confinement, and report back as events; a script that
/// does not end is ended there without taking the renderer down.
#[cfg(target_os = "linux")]
#[test]
fn scripts_run_in_the_resident_renderer() {
    let out = run("engine-remote-scripts");

    if out.status.code() == Some(2) {
        eprintln!("skipping: {}", String::from_utf8_lossy(&out.stderr).trim());
        return;
    }
    assert!(
        out.status.success(),
        "scripts in the resident renderer failed:\n{}\n{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
}

/// Every control through the engine: a text burst, a toggle, a select changed
/// closed and scrolled open, a date from the picker round trip and a slider
/// dragged through the broker, proved by one submission; scroll keys with
/// nothing focused scroll locally.
#[cfg(target_os = "linux")]
#[test]
fn input_through_the_engine_covers_every_control() {
    let out = run("engine-remote-controls");

    if out.status.code() == Some(2) {
        eprintln!("skipping: {}", String::from_utf8_lossy(&out.stderr).trim());
        return;
    }
    assert!(
        out.status.success(),
        "engine-remote-controls failed:\n{}\n{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
}

/// Two tabs in one renderer process style the same page each under its own media overrides,
/// and new overrides style the pages the renderer retains again.
#[cfg(target_os = "linux")]
#[test]
fn two_tabs_in_one_renderer_style_the_same_page_each_under_its_own_media() {
    let out = run("engine-remote-media");

    if out.status.code() == Some(2) {
        eprintln!("skipping: {}", String::from_utf8_lossy(&out.stderr).trim());
        return;
    }
    assert!(
        out.status.success(),
        "engine-remote-media failed:\n{}\n{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
}

/// A retained page scrolled far down that printing makes shorter than the offset is shown at
/// an offset on the page, with its tiles there.
#[cfg(target_os = "linux")]
#[test]
fn a_retained_page_made_shorter_than_its_scroll_offset_is_shown_on_the_page() {
    let out = run("engine-remote-scroll-clamp");

    if out.status.code() == Some(2) {
        eprintln!("skipping: {}", String::from_utf8_lossy(&out.stderr).trim());
        return;
    }
    assert!(
        out.status.success(),
        "engine-remote-scroll-clamp failed:\n{}\n{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
}

/// The same for a page the renderer let go of before it was printed: the full render that
/// brings it back is shorter than the offset.
#[cfg(target_os = "linux")]
#[test]
fn a_page_let_go_of_and_rendered_shorter_than_its_scroll_offset_is_shown_on_the_page() {
    let out = run("engine-remote-scroll-clamp-lost");

    if out.status.code() == Some(2) {
        eprintln!("skipping: {}", String::from_utf8_lossy(&out.stderr).trim());
        return;
    }
    assert!(
        out.status.success(),
        "engine-remote-scroll-clamp-lost failed:\n{}\n{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
}

/// An input that lays a tall page out again far down: the window comes back
/// by hash and the changed tile is evicted, with the exchange completing.
#[cfg(target_os = "linux")]
#[test]
fn an_input_that_lays_a_tall_page_out_again_ships_its_window_by_hash() {
    let out = run("renderer-input-tall");

    if out.status.code() == Some(2) {
        eprintln!("skipping: {}", String::from_utf8_lossy(&out.stderr).trim());
        return;
    }
    assert!(
        out.status.success(),
        "renderer-input-tall failed:\n{}\n{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
}

/// A resize lays the retained page out again at the new width - a wrapping
/// paragraph grows and a `@media (max-width)` rule flips - and ships the
/// window by hash; resizing back restores the first geometry.
#[cfg(target_os = "linux")]
#[test]
fn a_resize_lays_the_retained_page_out_again_at_the_new_width() {
    let out = run("renderer-resize");

    if out.status.code() == Some(2) {
        eprintln!("skipping: {}", String::from_utf8_lossy(&out.stderr).trim());
        return;
    }
    assert!(
        out.status.success(),
        "renderer-resize failed:\n{}\n{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
}

/// A page the renderer let go of under its retention cap answers input with
/// no_page and no effects, and the renderer serves the tabs it still holds.
#[cfg(target_os = "linux")]
#[test]
fn a_page_let_go_of_under_the_retention_cap_answers_input_with_no_page() {
    let out = run("renderer-input-retained");

    if out.status.code() == Some(2) {
        eprintln!("skipping: {}", String::from_utf8_lossy(&out.stderr).trim());
        return;
    }
    assert!(
        out.status.success(),
        "renderer-input-retained failed:\n{}\n{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
}

/// A renderer that lies: over the effect cap ends the exchange and marks the
/// handle dead; a long URL and a NaN rectangle are dropped on the way in.
#[cfg(target_os = "linux")]
#[test]
fn a_renderer_that_lies_about_its_effects_is_bounded_or_ended() {
    let out = run("renderer-input-hostile");

    if out.status.code() == Some(2) {
        eprintln!("skipping: {}", String::from_utf8_lossy(&out.stderr).trim());
        return;
    }
    assert!(
        out.status.success(),
        "renderer-input-hostile failed:\n{}\n{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
}

/// A resident renderer that dies is replaced on the next request, and the
/// tab renders again in the replacement.
#[cfg(target_os = "linux")]
#[test]
fn a_dead_resident_renderer_is_replaced() {
    let out = run("renderer-crash");

    if out.status.code() == Some(2) {
        eprintln!("skipping: {}", String::from_utf8_lossy(&out.stderr).trim());
        return;
    }
    assert!(
        out.status.success(),
        "renderer crash recovery failed:\n{}",
        String::from_utf8_lossy(&out.stderr)
    );
}

/// Through the engine: a renderer crash reaches the embedder as
/// `RendererCrashed`, and the tab comes back in a fresh process.
#[cfg(target_os = "linux")]
#[test]
fn a_renderer_crash_is_announced_and_the_tab_recovers() {
    let out = run("engine-renderer-crash");

    if out.status.code() == Some(2) {
        eprintln!("skipping: {}", String::from_utf8_lossy(&out.stderr).trim());
        return;
    }
    assert!(
        out.status.success(),
        "engine-level renderer crash handling failed:\n{}",
        String::from_utf8_lossy(&out.stderr)
    );
}

/// A remote render never waits for an image download: the page paints without
/// it and paints again once it has arrived.
/// A tab whose backend presents a GPU texture renders in-process, so it
/// parses its documents itself even with the renderer process on.
#[cfg(target_os = "linux")]
#[test]
fn a_gpu_texture_tab_parses_its_own_documents() {
    let out = run("engine-gpu-backend-parses");
    if out.status.code() == Some(2) {
        eprintln!("skipping: {}", String::from_utf8_lossy(&out.stderr).trim());
        return;
    }
    assert!(
        out.status.success(),
        "GPU-texture tab parsing failed:\n{}\n{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
}

/// The engine's own pages are drawn in the broker, with the forked rasterizer on a null
/// backend, and never reach a renderer; a tab leaving a web page for one leaves its renderer.
/// `LoadHtml` at an `about:` address is the embedder's page and goes to a renderer.
#[cfg(target_os = "linux")]
#[test]
fn internal_pages_render_in_the_broker_and_load_html_does_not() {
    let out = run("engine-internal-pages");
    if out.status.code() == Some(2) {
        eprintln!("skipping: {}", String::from_utf8_lossy(&out.stderr).trim());
        return;
    }
    assert!(
        out.status.success(),
        "internal pages under isolation failed:\n{}\n{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
}

/// A remotely rendered page's history entry is titled by the renderer and
/// published, also when its title equals the last page's.
#[cfg(target_os = "linux")]
#[test]
fn a_remote_page_titles_its_history_entry() {
    let out = run("engine-remote-title");
    if out.status.code() == Some(2) {
        eprintln!("skipping: {}", String::from_utf8_lossy(&out.stderr).trim());
        return;
    }
    assert!(
        out.status.success(),
        "remote history title failed:\n{}\n{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
}

/// The shell's error page standing in for a restored entry, rendered remotely, leaves the
/// entry's title and the failed load's security state alone.
#[cfg(target_os = "linux")]
#[test]
fn a_remote_stand_in_keeps_its_entrys_title() {
    let out = run("engine-remote-stand-in-title");
    if out.status.code() == Some(2) {
        eprintln!("skipping: {}", String::from_utf8_lossy(&out.stderr).trim());
        return;
    }
    assert!(
        out.status.success(),
        "remote stand-in title failed:\n{}\n{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
}

/// An image past the 16 MiB frame cap reaches the confined renderer through a
/// sealed memfd, read under the renderer's own sandbox, and the renderer lives.
#[cfg(target_os = "linux")]
#[test]
fn an_image_larger_than_a_frame_reaches_the_renderer() {
    let out = run("engine-renderer-large-image");

    if out.status.code() == Some(2) {
        eprintln!("skipping: {}", String::from_utf8_lossy(&out.stderr).trim());
        return;
    }
    assert!(
        out.status.success(),
        "large image through the renderer failed:\n{}\n{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
}

/// A tab's disabled cache holds for an image a renderer process loads through the broker.
#[cfg(target_os = "linux")]
#[test]
fn a_disabled_cache_holds_for_a_renderers_loads() {
    let out = run("engine-renderer-cache-disabled");

    if out.status.code() == Some(2) {
        eprintln!("skipping: {}", String::from_utf8_lossy(&out.stderr).trim());
        return;
    }
    assert!(
        out.status.success(),
        "disabled cache through the renderer failed:\n{}\n{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
}

/// A renderer process asks for a page's images again on the tab's next load of it, so the HTTP
/// cache decides, as in process: a disabled cache and a `no-store` image reach the server.
#[cfg(target_os = "linux")]
#[test]
fn a_reload_in_a_renderer_loads_its_images_again() {
    let out = run("engine-renderer-reload-media");

    if out.status.code() == Some(2) {
        eprintln!("skipping: {}", String::from_utf8_lossy(&out.stderr).trim());
        return;
    }
    assert!(
        out.status.success(),
        "a reload through the renderer failed:\n{}\n{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
}

#[cfg(target_os = "linux")]
#[test]
fn a_remote_render_does_not_wait_for_images() {
    let out = run("engine-renderer-slow-image");

    if out.status.code() == Some(2) {
        eprintln!("skipping: {}", String::from_utf8_lossy(&out.stderr).trim());
        return;
    }
    assert!(
        out.status.success(),
        "deferred image loading failed:\n{}",
        String::from_utf8_lossy(&out.stderr)
    );
}

/// A resident renderer over a long session: memory levels off across many
/// navigations, and tabs coming and going leave no zombies.
#[cfg(target_os = "linux")]
#[test]
fn a_resident_renderer_survives_a_long_session_without_growing() {
    let out = run("renderer-soak");

    if out.status.code() == Some(2) {
        eprintln!("skipping: {}", String::from_utf8_lossy(&out.stderr).trim());
        return;
    }
    assert!(
        out.status.success(),
        "the renderer soak failed:\n{}",
        String::from_utf8_lossy(&out.stderr)
    );
}

/// The render pipeline - parse, style, layout, layering, tiling, paint -
/// under the strictest renderer sandbox, in-process (no fork machinery), so a
/// pipeline-vs-sandbox regression is directly attributable.
#[cfg(target_os = "linux")]
#[test]
fn the_render_pipeline_runs_under_the_renderer_lockdown() {
    let out = run("render-under-lockdown");

    if out.status.code() == Some(2) {
        eprintln!("skipping: {}", String::from_utf8_lossy(&out.stderr).trim());
        return;
    }
    assert!(
        out.status.success(),
        "the pipeline under the renderer lockdown failed:\n{}",
        String::from_utf8_lossy(&out.stderr)
    );
}

/// The engine-side wiring: with `security.renderer_process` on, `start()`
/// spawns the fork server, announces its tier, renders through the
/// engine-held handle, and `shutdown()` tears it down cleanly.
#[cfg(target_os = "linux")]
#[test]
fn the_engine_spawns_the_renderer_fork_server_behind_its_setting() {
    let out = run("engine-renderer-process");

    if out.status.code() == Some(2) {
        eprintln!("skipping: {}", String::from_utf8_lossy(&out.stderr).trim());
        return;
    }
    assert!(
        out.status.success(),
        "the engine's renderer-process wiring failed:\n{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(
        stdout.contains("tier: Full"),
        "expected the default font system to announce the Full tier through the engine:\n{stdout}"
    );
    assert!(
        stdout.contains("zoomed to 1.5 through a remote resize"),
        "a zoomed remote page was not laid out again at its scale:\n{stdout}"
    );
}

/// The exec-fresh renderer: one throwaway, font-readable-confined process
/// renders one page - the `FontPathsReadable` tier's whole render path,
/// driven directly. Runs with the default (Full-tier) font system here,
/// which the weaker profile also serves; the tier-2 backends exercise the
/// same path behind their features.
#[cfg(target_os = "linux")]
#[test]
fn an_exec_fresh_renderer_renders_one_page_confined() {
    let out = run("exec-renderer");

    if out.status.code() == Some(2) {
        eprintln!("skipping: {}", String::from_utf8_lossy(&out.stderr).trim());
        return;
    }
    assert!(
        out.status.success(),
        "the exec'd renderer roundtrip failed:\n{}",
        String::from_utf8_lossy(&out.stderr)
    );
}

/// An embedder that enables isolation without dispatching must be stopped, not
/// merely warned.
#[test]
fn an_undispatched_embedder_cannot_spawn_further_processes() {
    let out = Command::new(harness())
        .args(["guard", gosub_engine::child_process::ROLE_FLAG, "net"])
        .env("GOSUB_HARNESS_SKIP_DISPATCH", "1")
        .output()
        .expect("spawn isolation-harness");

    assert!(
        out.status.success(),
        "spawning should have been refused with a message naming dispatch():\n{}",
        String::from_utf8_lossy(&out.stderr)
    );
}

/// An embedder that does not dispatch child roles must not silently run the
/// engine's startup in what was supposed to be a network process.
#[test]
fn an_unknown_child_role_is_refused() {
    let out = Command::new(harness())
        .args([gosub_engine::child_process::ROLE_FLAG, "no-such-role"])
        .output()
        .expect("spawn isolation-harness");

    assert!(
        !out.status.success(),
        "an unknown role should not be treated as success"
    );
    assert!(
        String::from_utf8_lossy(&out.stderr).contains("unknown child role"),
        "expected the refusal to name the problem, got: {}",
        String::from_utf8_lossy(&out.stderr)
    );
}
