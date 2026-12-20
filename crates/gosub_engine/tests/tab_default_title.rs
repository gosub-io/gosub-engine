//! A tab created without a title takes `useragent.tab.default_title`, and keeps it for a page
//! that has none.

#![allow(clippy::unwrap_used, clippy::expect_used)] // a test that cannot set up must fail loudly

use std::sync::Arc;
use std::time::Duration;

use gosub_config::settings::Setting;
use gosub_engine::cookies::DefaultCookieJar;
use gosub_engine::events::{EngineEvent, NavigationEvent, TabCommand};
use gosub_engine::storage::{InMemoryLocalStore, InMemorySessionStore, PartitionPolicy, StorageService};
use gosub_engine::zone::{DnsCache, ZoneServices};
use gosub_engine::{EngineConfig, GosubEngine};
use gosub_render_pipeline::render::backends::null::NullBackend;
use gosub_render_pipeline::render::DefaultCompositor;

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

#[tokio::test]
async fn an_untitled_tab_takes_the_default_title_setting() {
    let mut engine: GosubEngine = GosubEngine::new(
        Some(EngineConfig::default()),
        Arc::new(NullBackend::new()),
        Arc::new(DefaultCompositor::default()),
    );
    engine
        .settings()
        .set("useragent.tab.default_title", Setting::String("Blank".into()))
        .unwrap();
    let task = tokio::spawn(engine.start().expect("engine start"));
    let mut events = engine.subscribe_events();
    let mut zone = engine.zone_builder().services(services()).create().expect("zone");
    let tab = zone.tab_builder().create().await.expect("tab");

    tab.send(TabCommand::LoadHtml {
        html: "<p>no title".to_string(),
        base_url: "https://example.test/page".to_string(),
    })
    .await
    .unwrap();
    tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            match events.recv().await {
                Ok(EngineEvent::Navigation {
                    tab_id,
                    event: NavigationEvent::Finished { .. },
                }) if tab_id == tab.tab_id => return,
                Ok(_) | Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => {}
                Err(_) => panic!("event bus closed"),
            }
        }
    })
    .await
    .expect("the navigation finishes");
    let title = tab.title();

    let _ = engine.shutdown().await;
    task.abort();

    assert_eq!(title, "Blank");
}
