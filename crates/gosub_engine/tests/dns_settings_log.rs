//! Its own test binary: `testing_logger` installs the process-wide logger, and the lib tests
//! already install one of their own.

use gosub_config::settings::Setting;

#[test]
fn reading_the_dns_settings_logs_no_type_warning() {
    let cfg = gosub_engine::default_settings();
    cfg.set("dns.local.table", Setting::Map(vec!["a.test=127.0.0.1".into()]))
        .unwrap();
    testing_logger::setup();
    let dns = gosub_engine::net::FetcherSettings::from_config(&cfg).dns;
    assert!(!dns.overrides.is_empty());
    testing_logger::validate(|logs| {
        let warned: Vec<_> = logs
            .iter()
            .filter(|l| l.body.contains("not a string"))
            .map(|l| &l.body)
            .collect();
        assert!(warned.is_empty(), "{warned:?}");
    });
}
