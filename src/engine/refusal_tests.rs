//! How a request's error about its .torrent link decides its next attempt.
use super::{RATE_LIMIT_SECS, SOURCE_RATE_LIMITED, link_refused, rate_limit_wait};
use crate::requesters::engine::regression_tests::HttpNetwork;
use std::{
    sync::Arc,
    time::{Duration, Instant},
};

fn rejected(status: u16) -> String {
    format!("{} (HTTP {status})", crate::torrent::METADATA_REJECTED)
}

#[test]
fn only_a_final_status_refuses_a_link_for_good() {
    for status in [401, 403, 404, 410] {
        assert!(link_refused(&rejected(status)), "{status}");
    }
    for status in [400, 408, 429, 500, 502, 503] {
        assert!(!link_refused(&rejected(status)), "{status}");
    }
    assert!(!link_refused(crate::torrent::METADATA_REJECTED));
    assert!(!link_refused(SOURCE_RATE_LIMITED));
    assert!(!link_refused("Indexer: response rejected"));
}

#[test]
fn a_rate_limit_waits_for_the_source_cooldown_else_a_few_minutes() {
    let url = "http://indexer.fixture/torrent";
    let mut options = crate::indexers::Options::default();
    options.protection = crate::source_network::Protection::Protected;
    options.network = Some(Arc::new(HttpNetwork(|_| (429, String::new()))));
    let source = crate::config::Source {
        name: "Synthetic tracker".into(),
        kind: "torznab".into(),
        url: url.into(),
        api_key_env: String::new(),
        options,
    };
    let deadline = Instant::now() + Duration::from_secs(3);
    let accept = crate::indexers::ACCEPT_METAINFO;
    let (error, status) = crate::indexers::fetch_link(&source, url, accept, deadline).unwrap_err();
    assert_eq!(error, SOURCE_RATE_LIMITED);
    // A 429's cooldown says more than its status.
    assert_eq!(status, None);
    let id = crate::indexers::feed::source_id(&source);
    let sources = [source];
    // The runtime rests the source a minute without a Retry-After.
    for error in [SOURCE_RATE_LIMITED.to_owned(), rejected(429)] {
        let wait = rate_limit_wait(&sources, Some(&id), &error).unwrap();
        assert!((55..=61).contains(&wait), "{wait}");
    }
    // A source that does not say, or is unknown, waits a few minutes.
    let unknown = Some("another-source");
    assert_eq!(
        rate_limit_wait(&sources, unknown, &rejected(429)),
        Some(RATE_LIMIT_SECS)
    );
    assert_eq!(
        rate_limit_wait(&sources, None, SOURCE_RATE_LIMITED),
        Some(RATE_LIMIT_SECS)
    );
    // Nothing else waits so.
    for error in [
        rejected(403),
        rejected(500),
        "Indexer: source unavailable".into(),
    ] {
        assert_eq!(rate_limit_wait(&sources, Some(&id), &error), None);
    }
}
