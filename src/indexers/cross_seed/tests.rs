//! Discovery matching, mapping, requests and storage.
use super::{Numbered, Run, map_every_file, map_files, normalize, numbered, season_query, store};
use crate::{
    json::{self, Value},
    torrent::{CandidateLayout, ReuseSource},
};
use std::path::PathBuf;

fn source(files: &[(&str, u64)]) -> ReuseSource {
    ReuseSource {
        id: "a".repeat(40),
        name: "Show".into(),
        root: PathBuf::new(),
        files: files
            .iter()
            .enumerate()
            // Odd original indices: padding files leave gaps in real metadata.
            .map(|(i, (path, length))| (2 * i + 1, PathBuf::from(path), *length))
            .collect(),
        total: files.iter().map(|f| f.1).sum(),
        ready: true,
        paused: false,
    }
}
fn layout(files: &[(&str, u64)]) -> CandidateLayout {
    CandidateLayout {
        id: "b".repeat(40),
        files: files
            .iter()
            .map(|(path, length)| (PathBuf::from(path), *length))
            .collect(),
    }
}

#[test]
fn names_compare_without_case_separators_or_video_extension() {
    assert_eq!(
        normalize("Some.Movie.2020.1080p.BluRay.x264-GRP.mkv"),
        "some movie 2020 1080p bluray x264 grp"
    );
    assert_eq!(
        normalize(" Some Movie 2020 1080p BluRay x264-GRP "),
        normalize("some_movie_2020_1080p_bluray_x264_grp")
    );
    assert_eq!(normalize("Pack.S01.nfo"), "pack s01 nfo");
    assert_eq!(normalize("Épisode.S01E02"), "épisode s01e02");
    assert_eq!(normalize("..."), "");
}

#[test]
fn mapping_uses_lengths_then_names_then_paths_and_refuses_guesses() {
    let src = source(&[("Show/a.mkv", 10), ("Show/b.nfo", 3), ("Show/c.srt", 3)]);
    // Renamed root, reordered files and a subset of the source.
    assert_eq!(
        map_files(&src, &layout(&[("Other/c.srt", 3), ("Other/a.mkv", 10)]), 0),
        Ok(vec![Some(5), Some(1)])
    );
    assert_eq!(
        map_files(&src, &layout(&[("Other/a.mkv", 11)]), 0),
        Err("layout_mismatch")
    );
    // Two equal lengths without a distinguishing name.
    assert_eq!(
        map_files(&src, &layout(&[("Other/x.txt", 3)]), 0),
        Err("ambiguous_layout")
    );
    // One source file can back only one candidate file.
    assert_eq!(
        map_files(
            &src,
            &layout(&[("Other/a.mkv", 10), ("Other/z.mkv", 10)]),
            0
        ),
        Err("layout_mismatch")
    );
    let nested = source(&[("Show/s1/e.mkv", 4), ("Show/s2/e.mkv", 4)]);
    assert_eq!(
        map_files(
            &nested,
            &layout(&[("Pack/s2/e.mkv", 4), ("Pack/s1/e.mkv", 4)]),
            0
        ),
        Ok(vec![Some(3), Some(1)])
    );
    assert_eq!(map_files(&src, &layout(&[]), 0), Err("layout_mismatch"));
}

#[test]
fn missing_small_files_are_downloaded_within_the_bound_but_never_video() {
    let src = source(&[("Show/a.mkv", 10)]);
    let candidate = layout(&[
        ("Other/a.mkv", 10),
        ("Other/a.nfo", 5),
        ("Other/Sample/a-sample.mkv", 3),
    ]);
    assert_eq!(
        map_files(&src, &candidate, 8),
        Ok(vec![Some(1), None, None])
    );
    assert_eq!(map_files(&src, &candidate, 7), Err("too_much_missing"));
    // Without the bound nothing is missing: the old exact matching.
    assert_eq!(map_files(&src, &candidate, 0), Err("too_much_missing"));
    // A missing video, even small, is never downloaded.
    assert_eq!(
        map_files(
            &src,
            &layout(&[("Other/a.mkv", 10), ("Other/b.mkv", 1)]),
            100
        ),
        Err("layout_mismatch")
    );
    // Something must be reused.
    assert_eq!(
        map_files(&src, &layout(&[("Other/a.nfo", 5)]), 100),
        Err("layout_mismatch")
    );
}

#[test]
fn a_source_that_never_downloads_lends_only_candidates_it_holds_whole() {
    let src = source(&[
        ("Show/a.mkv", 10),
        ("Show/a.nfo", 5),
        ("Show/empty-file.txt", 0),
    ]);
    // Every file is here, renamed and reordered: nothing to download.
    let whole = layout(&[
        ("Other/a.nfo", 5),
        ("Other/a.mkv", 10),
        ("Other/empty-file.txt", 0),
    ]);
    assert_eq!(
        map_every_file(&src, &whole),
        Ok(vec![Some(3), Some(1), Some(5)])
    );
    // A missing extra is refused, however small, even empty.
    let bare = source(&[("Show/a.mkv", 10)]);
    for missing in [("Other/b.srt", 1), ("Other/empty.txt", 0)] {
        let candidate = layout(&[("Other/a.mkv", 10), missing]);
        assert_eq!(map_every_file(&bare, &candidate), Err("downloads_off"));
        assert!(map_files(&bare, &candidate, 1).is_ok());
    }
    // Other refusals keep their reason.
    let video = layout(&[("Other/a.mkv", 10), ("Other/b.mkv", 1)]);
    assert_eq!(map_every_file(&bare, &video), Err("layout_mismatch"));
}

#[test]
fn episodes_and_season_packs_parse_with_the_episode_markers() {
    let episode = |series: &str, season, episode| {
        Some(Numbered {
            series: series.into(),
            season,
            episode,
        })
    };
    assert_eq!(
        numbered("Show.Name.S01E02.1080p.WEB-GRP.mkv"),
        episode("show name", 1, Some(2))
    );
    assert_eq!(
        numbered("Show Name 1x02 HDTV"),
        episode("show name", 1, Some(2))
    );
    // A year kept in one name and dropped in the other still matches.
    assert_eq!(
        numbered("Show.Name.2019.S01.1080p.WEB-GRP"),
        episode("show name", 1, None)
    );
    assert_eq!(
        numbered("Show Name Season 2 1080p"),
        episode("show name", 2, None)
    );
    assert_eq!(numbered("Série.Saison.3.FRENCH"), episode("serie", 3, None));
    for several in [
        "Show.S01E01E02.1080p",
        "Show.S01E01-E02.1080p",
        "Show.S01-S02.1080p",
        "Show.S01.S01E03",
        "S01E01.1080p",
        "Movie.2020.1080p.BluRay",
    ] {
        assert_eq!(numbered(several), None, "{several}");
    }
    assert_eq!(
        season_query("Show.Name.2019.S01.1080p.WEB-GRP").as_deref(),
        Some("Show Name 2019 S01")
    );
    assert_eq!(season_query("Show.Name.S01E02.1080p.WEB-GRP"), None);
}

#[test]
fn titles_survive_a_rename_but_not_another_numbering_or_year() {
    let titled = |name| super::titled(name).unwrap();
    let episode = titled("Show.Name.S01E02.1080p.WEB.H264-GRP.mkv");
    assert_eq!(
        episode,
        super::Titled {
            title: "show name".into(),
            year: None,
            season: Some(1),
            episode: Some(2),
        }
    );
    // Another source adds the year and spells the codec otherwise.
    let renamed = titled("Show Name 2019 S01E02 MULTi 1080p WEB x265-GRP");
    assert_eq!(renamed.year, Some(2019));
    assert!(super::resembles(&episode, &renamed));
    for other in [
        "Show.Name.S01E03.1080p.WEB-GRP",
        "Show.Name.S01.1080p.WEB-GRP",
    ] {
        assert!(!super::resembles(&episode, &titled(other)), "{other}");
    }
    let movie = titled("Some.Movie.2020.1080p.BluRay.x264-GRP");
    assert_eq!(movie.title, "some movie");
    assert_eq!((movie.year, movie.season), (Some(2020), None));
    let dubbed = titled("Some Movie (2020) MULTi VFF 1080p BluRay AC3 x264-GRP");
    assert!(super::resembles(&movie, &dubbed));
    let remake = titled("Some.Movie.1998.1080p.BluRay-GRP");
    assert!(!super::resembles(&movie, &remake));
    // A number first belongs to the title.
    assert_eq!(titled("1917.2019.2160p.WEB").title, "1917");
    for unparsed in ["Movie", "S01E01.1080p", "Show.S01E01E02.1080p"] {
        assert_eq!(super::titled(unparsed), None, "{unparsed}");
    }
}

#[test]
fn a_movie_or_episode_is_also_searched_by_its_title() {
    let query = super::title_query;
    assert_eq!(
        query("Show.Name.S01E02.1080p.WEB-GRP").as_deref(),
        Some("Show Name S01E02")
    );
    assert_eq!(
        query("Show.Name.2019.S01E02.1080p.WEB-GRP").as_deref(),
        Some("Show Name S01E02")
    );
    assert_eq!(
        query("Some.Movie.2020.1080p.BluRay-GRP.mkv").as_deref(),
        Some("Some Movie 2020")
    );
    // A season pack has its season query; a bare title needs no other.
    for none in [
        "Show.Name.S01.1080p.WEB-GRP",
        "Some Movie 2020",
        "Some Movie 1080p",
    ] {
        assert_eq!(query(none), None, "{none}");
    }
}

#[test]
fn a_name_is_searched_by_its_words_without_search_syntax() {
    let query = super::name_query;
    // Dots and underscores separate words; a hyphen inside a word stays.
    assert_eq!(
        query("Show.Name.S01E02.1080p.WEB-DL.H.264-GRP.mkv").as_deref(),
        Some("Show Name S01E02 1080p WEB-DL H 264-GRP")
    );
    // Brackets, quotes and the other ASCII punctuation only separate words.
    assert_eq!(
        query("[GRP] Show Name - 01 (1080p) [ABCD1234].mkv").as_deref(),
        Some("GRP Show Name 01 1080p ABCD1234")
    );
    assert_eq!(
        query("Some \"Movie\" & Co + 100% #1 (2020) {x}").as_deref(),
        Some("Some Movie Co 100 1 2020 x")
    );
    // No word starts or ends with a hyphen, and no word is empty.
    assert_eq!(
        query("_Some..Movie_._2020.-GRP-").as_deref(),
        Some("Some Movie 2020 GRP")
    );
    // Other letters stay as they are, decomposed accents too.
    assert_eq!(query("Café.Movie.2020").as_deref(), Some("Café Movie 2020"));
    assert_eq!(
        query("Cafe\u{301}.Movie.2020").as_deref(),
        Some("Cafe\u{301} Movie 2020")
    );
    for none in ["", "...", "[ - ]", ".mkv"] {
        assert_eq!(query(none), None, "{none}");
    }
}

#[test]
fn a_long_query_keeps_its_leading_words_within_the_bound() {
    let cut = |query: &str, max| super::shortened(query.into(), max);
    // Without a bound, or within it, a query is sent whole.
    let query = "Show Name S01E02";
    assert_eq!(cut(query, None).as_deref(), Some(query));
    assert_eq!(cut(query, Some(16)).as_deref(), Some(query));
    // Past it, the query ends with the last whole word that fits.
    for max in [9, 10, 15] {
        assert_eq!(cut(query, Some(max)).as_deref(), Some("Show Name"));
    }
    assert_eq!(cut(query, Some(8)).as_deref(), Some("Show"));
    // Characters count, not bytes.
    let accented = "Café Crème S01";
    assert_eq!(cut(accented, Some(10)).as_deref(), Some("Café Crème"));
    assert_eq!(cut(accented, Some(9)).as_deref(), Some("Café"));
    // A first word longer than the bound leaves nothing to send.
    assert_eq!(cut("Showname S01", Some(7)), None);
    assert_eq!(cut("Show", Some(0)), None);
    // A long release name keeps its title, numbering and first tags.
    let name = "Show.Name.S01E02.Some.Long.Synthetic.Episode.Title.With.Many.Words.\
                MULTi.1080p.WEB-DL.DDP5.1.Atmos.H.264-GROUP.mkv";
    let whole = super::name_query(name).unwrap();
    assert_eq!(whole.chars().count(), 110);
    let sent = super::shortened(whole.clone(), Some(100)).unwrap();
    assert_eq!(
        sent,
        "Show Name S01E02 Some Long Synthetic Episode Title With Many Words \
         MULTi 1080p WEB-DL DDP5 1 Atmos H"
    );
    assert!(whole.starts_with(&format!("{sent} ")));
    let sent = super::shortened(whole, Some(99)).unwrap();
    assert!(sent.ends_with(" Atmos"), "{sent}");
    // Its title search is short already.
    let title = super::title_query(name).and_then(|q| super::shortened(q, Some(100)));
    assert_eq!(title.as_deref(), Some("Show Name S01E02"));
}

#[test]
fn a_refused_query_is_held_back_for_every_key_that_would_send_it() {
    use std::time::{Duration, Instant};
    let now = Instant::now();
    let mut runtime = super::Runtime::default();
    let text = "Show Name S01E02 1080p";
    runtime.refuse("tracker-a", text, now);
    // Another transfer of the same name sends the same text.
    assert!(runtime.refuses("tracker-a", text, now));
    // Another text, or another source, is asked.
    assert!(!runtime.refuses("tracker-a", "Show Name S01E02", now));
    assert!(!runtime.refuses("tracker-b", text, now));
    // Until the window ends.
    let later = now + super::REFUSED_RETRY;
    assert!(!runtime.refuses("tracker-a", text, later));
    // Past the bound, the refusal that ends first is forgotten.
    let mut runtime = super::Runtime::default();
    for n in 0..=super::MAX_REFUSALS {
        let at = now + Duration::from_secs(n as u64);
        runtime.refuse("tracker-a", &format!("Show {n}"), at);
    }
    assert_eq!(runtime.refusals.len(), super::MAX_REFUSALS);
    assert!(!runtime.refuses("tracker-a", "Show 0", now));
    assert!(runtime.refuses("tracker-a", "Show 1", now));
    // A query refused again takes no other's place.
    runtime.refuse("tracker-a", "Show 1", now);
    assert_eq!(runtime.refusals.len(), super::MAX_REFUSALS);
    assert!(runtime.refuses("tracker-a", "Show 2", now));
}

#[test]
fn a_link_refused_for_good_is_not_fetched_again_for_a_while() {
    use std::time::Instant;
    let now = Instant::now();
    let mut runtime = super::Runtime::default();
    let link = "https://tracker.example/download/1?passkey=fixture-passkey";
    runtime.refuse_link("tracker-a", link, now);
    assert!(runtime.refuses_link("tracker-a", link, now));
    // Another link, or the same one on another source, is fetched.
    let other = "https://tracker.example/download/2?passkey=fixture-passkey";
    assert!(!runtime.refuses_link("tracker-a", other, now));
    assert!(!runtime.refuses_link("tracker-b", link, now));
    // Until the window ends.
    assert!(!runtime.refuses_link("tracker-a", link, now + super::REFUSED_RETRY));
    // Neither the link nor its key is kept.
    let kept = format!("{:?}", runtime.links);
    assert!(!kept.contains("passkey") && !kept.contains("tracker.example"));
    // Refused queries are held apart.
    assert!(!runtime.refuses("tracker-a", link, now));
}

#[test]
fn a_refused_query_is_logged_as_sent_with_its_kind_and_length_only() {
    let id = "a".repeat(40);
    let line = |key: &str, query| super::refusal_line("fixture", "response_rejected", key, query);
    assert_eq!(
        line(&id, "Show Name S01E02 1080p WEB-GRP"),
        "Cross-seed search refused (fixture, response_rejected): \
         name query \"Show Name S01E02 1080p WEB-GRP\", 30 characters"
    );
    assert_eq!(
        line(&format!("{id}#season"), "Show Name S01"),
        "Cross-seed search refused (fixture, response_rejected): \
         season query \"Show Name S01\", 13 characters"
    );
    assert_eq!(
        line(&format!("{id}#title"), "Café S01E02"),
        "Cross-seed search refused (fixture, response_rejected): \
         title query \"Café S01E02\", 11 characters"
    );
    // Quotes and decomposed accents are shown as they were sent.
    let scanned = line("scan/kept/Some.Movie.2020", "Some \"Movie\" Cafe\u{301}");
    assert_eq!(
        scanned,
        "Cross-seed search refused (fixture, response_rejected): \
         scanned entry query \"Some \\\"Movie\\\" Cafe\\u{301}\", 18 characters"
    );
    // The query only: never the request, its URL or its API key.
    for text in [line(&id, "Show"), scanned] {
        for leak in ["apikey", "t=search", "q=", "http", "/api"] {
            assert!(!text.contains(leak), "{text}");
        }
    }
}

#[test]
fn a_renamed_release_must_be_within_five_percent_of_the_size() {
    assert!(super::near(1_000, 1_000));
    assert!(super::near(1_050, 1_000) && super::near(950, 1_000));
    assert!(!super::near(1_051, 1_000) && !super::near(949, 1_000));
    assert!(!super::near(u64::MAX, 1 << 40));
}

#[test]
fn run_requests_are_strict() {
    let parse = |text: &str| Run::from_json(&json::parse(text).unwrap());
    let run = parse(&format!(
        r#"{{"dry_run":true,"force":true,"indexer":"tracker-a","transfer":"{}"}}"#,
        "A".repeat(40)
    ))
    .unwrap();
    assert!(run.dry_run && run.force);
    assert_eq!(run.indexer.as_deref(), Some("tracker-a"));
    assert_eq!(run.transfer, Some("a".repeat(40)));
    assert!(parse("{}").unwrap().transfer.is_none());
    for bad in [
        r#"{"dry_run":"yes"}"#,
        r#"{"transfer":"abc"}"#,
        r#"{"indexer":""}"#,
        r#"{"unknown":true}"#,
    ] {
        assert!(parse(bad).is_err(), "{bad}");
    }
}

#[test]
fn configuration_requires_a_feed_or_a_torznab_or_json_search() {
    let parse = |section: &str, kind: &str| {
        let value = json::parse(&format!(
            r#"{{"kind":"{kind}","url":"http://127.0.0.1/api","cross_seed":{section}}}"#
        ))
        .unwrap();
        crate::indexers::Options::from_json(&value, "http://127.0.0.1/api").map(|o| o.cross_seed)
    };
    let torznab = parse(r#"{"enabled":true}"#, "torznab").unwrap();
    assert!(torznab.enabled && torznab.feed && torznab.search);
    assert_eq!(
        (torznab.interval_secs, torznab.search_interval_secs),
        (3_600, None)
    );
    let rss = parse(r#"{"enabled":true}"#, "rss").unwrap();
    assert!(rss.feed && !rss.search);
    let custom = parse(
        r#"{"enabled":true,"feed":false,"interval_secs":60,"search_interval_secs":86400}"#,
        "torznab",
    )
    .unwrap();
    assert_eq!(
        (custom.feed, custom.search_interval_secs),
        (false, Some(86_400))
    );
    let mapped = parse(r#"{"enabled":true}"#, "json").unwrap();
    assert!(mapped.enabled && mapped.feed && mapped.search);
    for (bad, kind) in [
        (r#"{"enabled":true,"feed":false,"search":false}"#, "json"),
        (r#"{"enabled":true,"search":true}"#, "rss"),
        (r#"{"enabled":true,"feed":false,"search":false}"#, "torznab"),
        (r#"{"interval_secs":59}"#, "torznab"),
        (r#"{"search_interval_secs":60}"#, "torznab"),
        (r#"{"enabled":"yes"}"#, "torznab"),
        (r#"{"cooldown":1}"#, "torznab"),
    ] {
        assert!(parse(bad, kind).is_err(), "{bad} {kind}");
    }
    // Disabled sections are validated but never require a capable source.
    assert!(!parse(r#"{"enabled":false}"#, "rss").unwrap().enabled);
    // A source may bound its searches' length; none is bounded by default.
    let bound = |value: &str| {
        let section = format!(r#"{{"enabled":true,"max_query_chars":{value}}}"#);
        parse(&section, "torznab").map(|settings| settings.max_query_chars)
    };
    assert_eq!(torznab.max_query_chars, None);
    assert_eq!(bound("null"), Ok(None));
    for chars in [10, 100, 1_000] {
        assert_eq!(bound(&chars.to_string()), Ok(Some(chars)));
    }
    for bad in ["9", "1001", "-1", "100.5", r#""100""#, "true"] {
        assert!(bound(bad).is_err(), "{bad}");
    }
}

struct Dir(PathBuf);
impl Drop for Dir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}
fn dir(name: &str) -> Dir {
    let path = std::env::temp_dir().join(format!(
        "mynou-cross-seed-discovery-{name}-{}-{}",
        std::process::id(),
        crate::store::now()
    ));
    let _ = std::fs::remove_dir_all(&path);
    std::fs::create_dir(&path).unwrap();
    let path = path.canonicalize().unwrap();
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o700)).unwrap();
    }
    Dir(path)
}
fn outcome(n: u64, reason: &str) -> store::Outcome {
    store::Outcome {
        at: n,
        indexer: "tracker-a".into(),
        trigger: "feed".into(),
        result: "rejected".into(),
        reason: reason.into(),
        source_transfer_id: Some("a".repeat(40)),
        candidate_id: None,
    }
}

#[test]
fn storage_is_created_on_first_write_bounded_and_durable() {
    let d = dir("storage");
    let mut s = store::DiscoveryStore::open(&d.0, true).unwrap();
    assert!(s.seen("tracker-a").unwrap().is_empty());
    assert!(s.commit(store::Batch::default()).is_ok());
    let mut batch = store::Batch::default();
    batch.seen.insert("x".into(), vec!["1".into()]);
    assert!(s.commit(batch).is_err(), "read-only stores never write");
    assert!(!d.0.join("cross-seed.idx").exists());

    let mut s = store::DiscoveryStore::open(&d.0, false).unwrap();
    let mut batch = store::Batch::default();
    batch.seen.insert(
        "tracker-a".into(),
        (0..store::MAX_SEEN + 5)
            .map(|n| format!("{n:032x}"))
            .collect(),
    );
    batch
        .searched
        .push(("tracker-a".into(), "a".repeat(40), 77));
    batch.added.push(store::Provenance {
        candidate_id: "b".repeat(40),
        source_transfer_id: Some("a".repeat(40)),
        indexer: "tracker-a".into(),
        trigger: "completion".into(),
        at: 78,
    });
    batch.outcomes = (0..store::MAX_RECENT as u64 + 3)
        .map(|n| {
            outcome(
                n,
                if n % 2 == 0 {
                    "layout_mismatch"
                } else {
                    "unsupported_metadata"
                },
            )
        })
        .collect();
    s.commit(batch).unwrap();
    drop(s);

    let mut s = store::DiscoveryStore::open(&d.0, false).unwrap();
    let seen = s.seen("tracker-a").unwrap();
    assert_eq!(seen.len(), store::MAX_SEEN);
    assert_eq!(seen.front().unwrap(), &format!("{:032x}", 5));
    assert!(s.seen("tracker-b").unwrap().is_empty());
    assert_eq!(s.searched("tracker-a", &"a".repeat(40)).unwrap(), Some(77));
    assert_eq!(s.searched("tracker-b", &"a".repeat(40)).unwrap(), None);
    let (added, total) = s.added_page(50).unwrap();
    assert_eq!((added.len(), total), (1, 1));
    assert_eq!(added[0].trigger, "completion");
    let recent = s.recent().unwrap();
    assert_eq!(recent.len(), store::MAX_RECENT);
    assert_eq!(recent[0].at, 3);
    let stats = s.stats().unwrap();
    let rejected = stats.get("rejected").unwrap();
    assert_eq!(
        rejected.get("layout_mismatch").and_then(Value::as_str),
        Some("52")
    );
    assert_eq!(
        rejected.get("unsupported_metadata").and_then(Value::as_str),
        Some("51")
    );
    // Re-adding remembered identities keeps them once and in place.
    let mut batch = store::Batch::default();
    batch
        .seen
        .insert("tracker-a".into(), vec![format!("{:032x}", 5)]);
    s.commit(batch).unwrap();
    assert_eq!(s.seen("tracker-a").unwrap().len(), store::MAX_SEEN);
}

#[test]
fn temporary_metainfo_http_failure_is_retryable() {
    use crate::requesters::engine::regression_tests::HttpNetwork;
    use std::{
        sync::Arc,
        time::{Duration, Instant},
    };
    let url = "http://indexer.fixture/torrent".to_owned();
    let source = crate::config::Source {
        name: "Synthetic tracker".into(),
        kind: "torznab".into(),
        url: url.clone(),
        api_key_env: String::new(),
        options: crate::indexers::Options {
            protection: crate::source_network::Protection::Protected,
            network: Some(Arc::new(HttpNetwork(|_| (503, String::new())))),
            ..Default::default()
        },
    };
    let error = crate::integrations::indexer_metainfo_before(
        &source,
        &url,
        Instant::now() + Duration::from_secs(3),
    )
    .unwrap_err();
    assert_ne!(error, "Indexer: response rejected");
    assert_ne!(error, "Indexer: invalid download");
}

fn offers(count: usize) -> Vec<crate::integrations::Offer> {
    (0..count)
        .map(|n| crate::integrations::Offer {
            id: n.to_string(),
            title: "Synthetic show".into(),
            url: format!("http://127.0.0.1/torrent/{n}"),
            size: Some(u64::MAX),
            info_hash: None,
        })
        .collect()
}

#[test]
fn completion_search_resumes_after_budget_exhaustion_and_restart() {
    for already_fetched in [0, super::MAX_FETCHES] {
        let d = dir(&format!("pending-{already_fetched}"));
        let mut fetched = already_fetched;
        let (pending, stopped) = super::unfinished_offers(offers(9), |_| {
            if fetched == super::MAX_FETCHES {
                return Some(false);
            }
            fetched += 1;
            Some(true)
        });
        assert!(!stopped);
        assert_eq!(pending.len(), 9 - (super::MAX_FETCHES - already_fetched));
        let mut batch = store::Batch::default();
        batch.finish_search("tracker", "transfer", pending, 7);
        let mut s = store::DiscoveryStore::open(&d.0, false).unwrap();
        s.commit(batch).unwrap();
        drop(s);
        let mut s = store::DiscoveryStore::open(&d.0, false).unwrap();
        assert_eq!(s.searched("tracker", "transfer").unwrap(), None);
        let mut processed = Vec::new();
        for at in 8..=9 {
            let Some(pending) = s.pending("tracker", "transfer").unwrap() else {
                break;
            };
            fetched = 0;
            let (pending, stopped) = super::unfinished_offers(pending, |offer| {
                if fetched == super::MAX_FETCHES {
                    return Some(false);
                }
                fetched += 1;
                processed.push(offer.id.clone());
                Some(true)
            });
            assert!(!stopped);
            let mut batch = store::Batch::default();
            batch.finish_search("tracker", "transfer", pending, at);
            s.commit(batch).unwrap();
        }
        assert!(s.searched("tracker", "transfer").unwrap().is_some());
        assert!(s.pending("tracker", "transfer").unwrap().is_none());
        assert_eq!(processed.last().map(String::as_str), Some("8"));
        assert_eq!(processed.len(), 9 - (super::MAX_FETCHES - already_fetched));
    }
}

#[test]
fn completion_search_retains_the_failed_offer_and_unexamined_tail() {
    let (pending, stopped) =
        super::unfinished_offers(
            offers(4),
            |offer| {
                if offer.id == "1" { None } else { Some(true) }
            },
        );
    assert!(stopped);
    assert_eq!(
        pending
            .iter()
            .map(|offer| offer.id.as_str())
            .collect::<Vec<_>>(),
        ["1", "2", "3"]
    );
}

/// A source answering every request with `status`, on a synthetic network.
fn answering(status: u16) -> crate::config::Source {
    use crate::requesters::engine::regression_tests::HttpNetwork;
    let options = crate::indexers::Options {
        protection: crate::source_network::Protection::Protected,
        network: Some(std::sync::Arc::new(HttpNetwork(match status {
            403 => |_| (403, String::new()),
            404 => |_| (404, String::new()),
            429 => |_| (429, String::new()),
            _ => |_| (503, String::new()),
        }))),
        ..Default::default()
    };
    crate::config::Source {
        name: "Synthetic tracker".into(),
        kind: "torznab".into(),
        url: "http://indexer.fixture/api".into(),
        api_key_env: String::new(),
        options,
    }
}

#[test]
fn a_refused_download_gives_its_status_and_a_403_only_waits() {
    use std::time::{Duration, Instant};
    let link = "http://indexer.fixture/download/1?passkey=fixture-passkey";
    for (status, refused, given) in [
        (403, true, Some(403)),
        (404, true, Some(404)),
        // A 429's cooldown says more; a server error is the source's.
        (429, false, None),
        (503, false, Some(503)),
    ] {
        let source = answering(status);
        let deadline = Instant::now() + Duration::from_secs(3);
        let (error, answered) =
            crate::integrations::indexer_metainfo_answer(&source, link, deadline).unwrap_err();
        assert_eq!(
            super::refused_download(&error),
            refused,
            "{status}: {error}"
        );
        assert_eq!(answered, given, "{status}");
        assert!(!error.contains("passkey"), "{error}");
    }
    // A link that is no download gives no status.
    let source = answering(403);
    let deadline = Instant::now() + Duration::from_secs(3);
    let refusal = crate::integrations::indexer_metainfo_answer(&source, "magnet:?x", deadline);
    assert_eq!(
        refusal.unwrap_err(),
        ("Indexer: invalid download".to_owned(), None)
    );
}

fn retry(url: &str, attempts: u32, first_at: u64) -> store::Retry {
    store::Retry {
        indexer: "tracker-a".into(),
        offer: crate::integrations::Offer {
            id: "fixture-guid".into(),
            title: "Fixture.Show.S01E01.1080p.WEB-GRP".into(),
            url: url.into(),
            size: Some(1_234),
            info_hash: Some("c".repeat(40)),
        },
        trigger: "completion".into(),
        only: Some("a".repeat(40)),
        scanned: None,
        source_transfer_id: Some("a".repeat(40)),
        attempts,
        first_at,
        next_at: first_at + super::RETRY_EVERY,
    }
}

#[test]
fn a_403_waits_six_hours_while_others_and_those_past_the_bound_are_given_up() {
    let source = answering(403);
    let url = "http://indexer.fixture/download/1?passkey=fixture-passkey";
    let outcome = |verdict: super::Verdict| match verdict {
        super::Verdict::Done { result, reason, .. } => (result, reason),
        _ => panic!("an outcome is expected"),
    };
    let check = |run: &Run, total: usize, previous: Option<store::Retry>, status| {
        let mut cx = super::Context {
            source: &source,
            indexer: "tracker-a".into(),
            trigger: "completion",
            run,
            fetches: 0,
            searches: 0,
            last_request: None,
            nominated: Default::default(),
            kept: Default::default(),
            waiting: Default::default(),
            retry_total: total,
            retrying: previous,
        };
        let mut batch = store::Batch::default();
        let fresh = *super::retry_of(&cx, &retry(url, 1, 0).offer, Some("x"), None, None);
        let verdict = super::refused(&mut cx, status, fresh, &mut batch);
        let waiting = cx.waiting.contains(&crate::crypto::sha1(url.as_bytes()));
        (outcome(verdict), batch, cx.retry_total, waiting)
    };
    let run = Run::default();
    let deferred = ("deferred", "link_refused_retry");
    let given_up = ("rejected", "metainfo_unavailable");
    let link = ("tracker-a".to_owned(), url.to_owned());

    // A first 403 waits six hours, and its link with it.
    let before = crate::store::now();
    let (verdict, batch, total, waiting) = check(&run, 0, None, Some(403));
    assert_eq!((verdict, total, waiting), (deferred, 1, true));
    let kept = batch.retries.get(&link).unwrap().as_ref().unwrap();
    assert_eq!(kept.attempts, 1);
    assert!(kept.first_at >= before && kept.first_at <= crate::store::now());
    assert_eq!(kept.next_at, kept.first_at + 6 * 3_600);
    assert_eq!(kept.trigger, "completion");
    assert_eq!(kept.only.as_deref(), Some("x"));
    // Past the bound, or with any other status, it is given up at once.
    for (total, status) in [(super::MAX_RETRIES, Some(403)), (0, Some(404)), (0, None)] {
        let (verdict, batch, after, waiting) = check(&run, total, None, status);
        assert_eq!((verdict, after, waiting), (given_up, total, false));
        assert!(batch.is_empty());
    }
    // A dry run says what would happen and keeps nothing.
    let dry = Run {
        dry_run: true,
        ..Run::default()
    };
    let (verdict, batch, _, _) = check(&dry, 0, None, Some(403));
    assert_eq!(verdict, deferred);
    assert!(batch.is_empty());

    // Refused again, a waiting candidate waits six more hours, even past the
    // bound, and counts its refusals from the first.
    let previous = retry(url, 3, 1_000);
    let (verdict, batch, total, _) = check(&run, super::MAX_RETRIES, Some(previous), Some(403));
    assert_eq!((verdict, total), (deferred, super::MAX_RETRIES));
    let kept = batch.retries.get(&link).unwrap().as_ref().unwrap();
    assert_eq!((kept.attempts, kept.first_at), (4, 1_000));
    assert!(kept.next_at >= before + 6 * 3_600);
    // Refused otherwise, it stops waiting.
    let previous = retry(url, 3, 1_000);
    let (verdict, batch, total, waiting) = check(&run, 5, Some(previous), Some(410));
    assert_eq!((verdict, total, waiting), (given_up, 5, false));
    assert!(batch.retries.get(&link).unwrap().is_none());
}

#[test]
fn the_log_of_a_retry_that_ends_names_how_never_the_link() {
    assert_eq!(
        super::retry_line("tracker-a", "added", "verification_queued", 3),
        "Cross-seed candidate added (tracker-a, verification_queued) \
         after 3 downloads refused with HTTP 403"
    );
    assert_eq!(
        super::retry_line("tracker-a", "given up", "HTTP 404", 1),
        "Cross-seed candidate given up (tracker-a, HTTP 404) \
         after 1 download refused with HTTP 403"
    );
}

#[test]
fn waiting_candidates_are_durable_and_reported_without_their_link() {
    let d = dir("retries");
    let mut s = store::DiscoveryStore::open(&d.0, false).unwrap();
    assert!(s.retries().unwrap().is_empty());
    // More than a page of the index, on two indexers, one of them scanned.
    let mut batch = store::Batch::default();
    for n in 0..205 {
        let url = format!("https://indexer.fixture/download/{n}?passkey=fixture-passkey");
        let mut waiting = retry(&url, 1 + n, 10_000 + u64::from(n));
        if n % 2 == 1 {
            waiting.indexer = "tracker-b".into();
            waiting.trigger = "scan".into();
            waiting.only = None;
            waiting.source_transfer_id = None;
            waiting.offer.info_hash = None;
            waiting.offer.size = None;
            waiting.scanned = Some(("kept".into(), "Fixture.Film.2020".into(), 42));
        }
        batch
            .retries
            .insert((waiting.indexer.clone(), url), Some(waiting));
    }
    s.commit(batch).unwrap();
    drop(s);

    let mut s = store::DiscoveryStore::open(&d.0, false).unwrap();
    let retries = s.retries().unwrap();
    assert_eq!(retries.len(), 205);
    let first = retries
        .iter()
        .find(|r| r.offer.url.contains("/download/0?"))
        .unwrap();
    assert_eq!(first.indexer, "tracker-a");
    assert_eq!(first.offer.title, "Fixture.Show.S01E01.1080p.WEB-GRP");
    assert_eq!(first.offer.id, "fixture-guid");
    assert_eq!(first.offer.size, Some(1_234));
    assert_eq!(first.only.as_deref(), Some("a".repeat(40).as_str()));
    assert_eq!((first.attempts, first.first_at), (1, 10_000));
    assert_eq!(first.next_at, 10_000 + 6 * 3_600);
    let scanned = retries
        .iter()
        .find(|r| r.offer.url.contains("/download/1?"))
        .unwrap();
    assert_eq!(scanned.indexer, "tracker-b");
    assert_eq!(
        scanned.scanned,
        Some(("kept".into(), "Fixture.Film.2020".into(), 42))
    );
    assert_eq!((scanned.only.as_ref(), scanned.offer.size), (None, None));

    // A report names neither the link, its key, the title nor the entry.
    let report = json::stringify(&Value::Array(
        retries.iter().map(store::Retry::to_json).collect(),
    ));
    for leak in [
        "passkey",
        "indexer.fixture",
        "Fixture",
        "fixture-guid",
        "kept",
    ] {
        assert!(!report.contains(leak), "{leak}");
    }
    let shown = first.to_json();
    assert_eq!(
        shown.get("next_retry_at").and_then(Value::as_str),
        Some("31600")
    );
    assert_eq!(shown.get("attempts").and_then(Value::as_u64), Some(1));
    assert_eq!(
        shown.get("candidate_id").and_then(Value::as_str),
        Some("c".repeat(40).as_str())
    );

    // Time moved back, as if it had passed; a settled one stops waiting.
    s.age_retries(6 * 3_600).unwrap();
    let mut batch = store::Batch::default();
    batch.retries.insert(
        (
            "tracker-a".into(),
            "https://indexer.fixture/download/0?passkey=fixture-passkey".into(),
        ),
        None,
    );
    s.commit(batch).unwrap();
    drop(s);
    let mut s = store::DiscoveryStore::open(&d.0, false).unwrap();
    let retries = s.retries().unwrap();
    assert_eq!(retries.len(), 204);
    let second = retries
        .iter()
        .find(|r| r.offer.url.contains("/download/2?"))
        .unwrap();
    assert_eq!((second.first_at, second.next_at), (0, 10_002));
}
