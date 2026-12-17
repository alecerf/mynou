//! Origins, stories, search summaries and the activity lists, on synthetic
//! jobs.
use super::*;

const DAY: u64 = 86_400;
const NOW: u64 = 2_000_000_000;

fn request(kind: &str, number: u64) -> Request {
    Request {
        kind: kind.into(),
        title: format!("Synthetic title {number}"),
        year: 2026,
        season: if kind == "episode" { 1 } else { 0 },
        episode: if kind == "episode" { number as u32 } else { 0 },
        source_path: None,
        source_url: None,
        tmdb_id: Some(9_000 + number),
        runtime_minutes: None,
        source_numbering: None,
        original_language: None,
    }
}

/// A queued job, created a day before [`NOW`].
fn job(kind: &str, number: u64) -> Job {
    let request = request(kind, number);
    Job {
        id: format!("{number:032x}"),
        key: request.canonical_key(),
        request,
        state: "queued".into(),
        progress: 0.0,
        files: Vec::new(),
        imports: Vec::new(),
        attempts: 0,
        last_error: None,
        created_at: NOW - DAY,
        updated_at: NOW - DAY,
        next_attempt_at: 0,
        acquisition_url: None,
        download_id: None,
        lease_id: None,
        lease_until: 0,
        release: None,
        upgrade_parent: None,
        replacement: false,
        monitored: true,
        monitor_checked_at: 0,
        pack_file: None,
        pack_origin: None,
        shared_file: None,
        shared_upgrade: None,
        requester: None,
        irc_origin: None,
        retiring_transfers: Vec::new(),
        subtitles: Vec::new(),
        import_notes: Vec::new(),
        rejected_releases: Vec::new(),
        searched_at: 0,
        availability: None,
        origin: None,
        search: None,
    }
}

fn release(title: &str) -> RecordedRelease {
    RecordedRelease {
        title: title.into(),
        profile: "hd".into(),
        source_id: Some("synthetic-indexer".into()),
        size_bytes: Some(4_000_000_000),
    }
}

fn provenance(account: &str, request: &Request) -> crate::requesters::Provenance {
    let profile = json::parse(r#"{"resolutions":[1080]}"#).unwrap();
    crate::requesters::Provenance {
        account_id: account.into(),
        demand_id: crate::requesters::Demand::identity(account, request),
        policy_revision: 1,
        capture: crate::requesters::Capture {
            profile_name: "hd".into(),
            profile: crate::selection::Profile::from_json(&profile).unwrap(),
            destination: "default".into(),
            movies_root: "/library/movies".into(),
            series_root: "/library/series".into(),
        },
    }
}

fn summary(found: u64, accepted: u64) -> SearchSummary {
    let reason = "Release is smaller than the profile minimum size";
    SearchSummary {
        at: NOW - 60,
        found,
        accepted,
        indexers: 2,
        answered: 2,
        refusals: vec![(reason.into(), found)],
    }
}

static NULL: Value = Value::Null;

/// The value at a dotted path of object keys and array indexes.
fn at<'a>(value: &'a Value, path: &str) -> &'a Value {
    path.split('.').fold(value, |value, part| {
        let found = match part.parse::<usize>() {
            Ok(index) => value.as_array().and_then(|items| items.get(index)),
            Err(_) => value.get(part),
        };
        found.unwrap_or(&NULL)
    })
}

#[test]
fn a_recorded_origin_wins_over_what_the_job_suggests() {
    let mut episode = job("episode", 1);
    assert_eq!(origin_of(&episode), (Origin::new("series"), true));
    episode.origin = Some(Origin::new("manual"));
    assert_eq!(origin_of(&episode), (Origin::new("manual"), false));
}

#[test]
fn older_jobs_get_an_origin_from_their_provenance() {
    let film = job("movie", 2);
    assert_eq!(origin_of(&film), (Origin::new("manual"), true));
    let mut asked = job("movie", 3);
    asked.requester = Some(provenance("friend", &asked.request));
    assert_eq!(origin_of(&asked), (Origin::new("watchlist"), true));
    // Provenance fields that never change make the origin certain, before
    // any requester the version inherited.
    let mut upgrade = asked.clone();
    upgrade.upgrade_parent = Some(format!("{:032x}", 3));
    assert_eq!(origin_of(&upgrade), (Origin::new("upgrade"), false));
    upgrade.replacement = true;
    assert_eq!(origin_of(&upgrade), (Origin::new("replacement"), false));
    let mut packed = job("episode", 4);
    packed.pack_file = Some("Season 01/Synthetic.S01E04.mkv".into());
    // A request that took its file of a pack was there before it.
    assert_eq!(origin_of(&packed), (Origin::new("series"), true));
    packed.request.source_url = Some("http://127.0.0.1/season.torrent".into());
    assert_eq!(origin_of(&packed), (Origin::new("pack"), false));
    let mut adopted = job("movie", 5);
    adopted.request.source_path = Some("/library/movies/Synthetic.mkv".into());
    assert_eq!(origin_of(&adopted), (Origin::new("import"), false));
}

#[test]
fn a_requester_demand_comes_from_irc_only_when_no_watchlist_asks() {
    let irc = BTreeSet::from(["irc:announces:rule-1".to_owned()]);
    assert_eq!(demand_origin(&irc), Origin::from_source("irc", "announces"));
    let both = BTreeSet::from(["irc:announces:rule-1".to_owned(), "watchlist".to_owned()]);
    assert_eq!(demand_origin(&both), Origin::new("watchlist"));
    assert_eq!(demand_origin(&BTreeSet::new()), Origin::new("watchlist"));
}

#[test]
fn origins_and_searches_survive_the_job_record_and_bad_ones_are_dropped() {
    let mut wanted = job("movie", 6);
    wanted.origin = Some(Origin::from_source("feed", "synthetic-indexer"));
    wanted.search = Some(summary(12, 0));
    let read = Job::from_json(&wanted.to_json()).unwrap();
    assert_eq!(read, wanted);
    // A record from before either field still reads.
    let mut older = wanted.to_json();
    if let Value::Object(map) = &mut older {
        map.remove("origin");
        map.remove("search");
    }
    let read = Job::from_json(&older).unwrap();
    assert_eq!((read.origin, read.search), (None, None));
    // An origin or summary this version cannot read is dropped, not fatal.
    let mut unknown = wanted.to_json();
    let mut strange = Value::object();
    strange.insert("kind", "telepathy");
    unknown.insert("origin", strange);
    unknown.insert("search", "not a summary");
    let read = Job::from_json(&unknown).unwrap();
    assert_eq!((read.origin, read.search), (None, None));
}

#[test]
fn refusal_reasons_are_tallied_within_bounds_and_ranked() {
    let mut refusals = BTreeMap::new();
    for reason in 0..40 {
        let reasons = vec![format!("Reason {reason:02}")];
        for _ in 0..=reason % 3 {
            tally(&mut refusals, &reasons);
        }
    }
    assert_eq!(refusals.len(), MAX_TALLY + 1);
    assert!(refusals[OTHER_REASONS] > 0);
    let summary = SearchSummary::tallied(NOW, [100, 0, 3, 2], &refusals);
    assert_eq!(summary.refusals.len(), MAX_REFUSALS);
    assert_eq!(summary.refusals[0].0, OTHER_REASONS);
    assert!(
        summary
            .refusals
            .windows(2)
            .all(|pair| pair[0].1 >= pair[1].1)
    );
    assert_eq!(SearchSummary::from_json(&summary.to_json()), Some(summary));
}

#[test]
fn a_story_tells_milestones_and_nothing_of_leases() {
    let mut created = job("movie", 7);
    created.origin = Some(Origin::new("manual"));
    let steps = milestones(None, &created, "request recorded");
    assert_eq!(steps.len(), 1);
    assert_eq!(steps[0].step, "requested");
    assert_eq!(steps[0].via.as_deref(), Some("manual"));
    let mut leased = created.clone();
    leased.state = "processing".into();
    leased.lease_id = Some("lease".into());
    assert!(milestones(Some(&created), &leased, "processing lease acquired").is_empty());
    let mut wanted = leased.clone();
    wanted.state = "wanted".into();
    wanted.last_error = Some(crate::integrations::NO_RELEASE.into());
    wanted.search = Some(summary(9, 0));
    let steps = milestones(Some(&leased), &wanted, crate::integrations::NO_RELEASE);
    assert_eq!(steps.len(), 1);
    assert_eq!(steps[0].step, "searched");
    assert_eq!((steps[0].found, steps[0].accepted), (Some(9), Some(0)));
    let mut grabbed = wanted.clone();
    grabbed.state = "queued".into();
    grabbed.release = Some(release("Synthetic.Title.2026.1080p"));
    let steps = milestones(Some(&wanted), &grabbed, FEED_RELEASE);
    assert_eq!(steps[0].step, "grabbed");
    assert_eq!(steps[0].via.as_deref(), Some("feed"));
    assert_eq!(steps[0].source.as_deref(), Some("synthetic-indexer"));
    let mut imported = grabbed.clone();
    imported.state = "ready".into();
    imported.imports = vec!["/library/movies/Synthetic.mkv".into()];
    let steps = milestones(Some(&grabbed), &imported, "state updated");
    assert_eq!(steps[0].step, "imported");
    assert_eq!(steps[0].note.as_deref(), Some("Synthetic.Title.2026.1080p"));
}

#[test]
fn a_story_folds_repeats_and_keeps_its_beginning() {
    let mut story = Vec::new();
    extend(&mut story, Step::new("requested", 1));
    for at in 2..5 {
        extend(&mut story, Step::noted("searched", at, Some("nothing")));
    }
    assert_eq!(story.len(), 2);
    assert_eq!((story[1].count, story[1].since, story[1].at), (3, 2, 4));
    for at in 10..100 {
        let name = if at % 2 == 0 { "downloading" } else { "failed" };
        extend(&mut story, Step::new(name, at));
    }
    assert_eq!(story.len(), MAX_STEPS);
    assert_eq!(story[0].step, "requested");
    assert_eq!(story.last().unwrap().at, 99);
    assert_eq!(decode_story(&encode_story(&story)), story);
    assert!(decode_story(b"not json").is_empty());
    assert!(decode_story(br#"[{"step":"unknown","at":"1"}]"#).is_empty());
}

#[test]
fn an_older_job_tells_its_story_from_its_history() {
    let mut film = job("movie", 8);
    film.state = "ready".into();
    film.imports = vec!["/library/movies/Synthetic.mkv".into()];
    film.release = Some(release("Synthetic.Title.2026.1080p"));
    let event = |id: u64, state: &str, message: &str, at: u64| Event {
        id,
        job_id: film.id.clone(),
        state: state.into(),
        message: message.into(),
        at,
    };
    let events = [
        event(1, "queued", "request recorded", 10),
        event(2, "processing", "processing lease acquired", 11),
        event(3, "wanted", crate::integrations::NO_RELEASE, 12),
        event(4, "queued", "wanted title searched again", 20),
        event(5, "wanted", crate::integrations::NO_RELEASE, 21),
        event(6, "downloading", "state updated", 30),
        event(7, "ready", "state updated", 40),
    ];
    let story = derived_story(&film, &events);
    let steps: Vec<_> = story.iter().map(|step| step.step.as_str()).collect();
    assert_eq!(steps, ["requested", "searched", "downloading", "imported"]);
    assert_eq!(story[1].count, 2);
    assert_eq!(story[0].via.as_deref(), Some("manual"));
}

#[test]
fn stuck_requests_are_grouped_by_what_holds_them_back() {
    let wanted = |number: u64, error: &str| {
        let mut wanted = job("movie", number);
        wanted.state = "wanted".into();
        wanted.last_error = Some(error.into());
        wanted
    };
    let nothing = wanted(10, crate::integrations::NO_RELEASE);
    assert_eq!(classify(&nothing, NOW), ("attention", "no_release"));
    let mut refused = nothing.clone();
    refused.search = Some(summary(5, 0));
    assert_eq!(classify(&refused, NOW), ("attention", "all_refused"));
    let unreachable = wanted(11, crate::integrations::NO_INDEXER_ANSWER);
    assert_eq!(classify(&unreachable, NOW), ("attention", "unreachable"));
    let mut later = nothing.clone();
    later.availability = Some(crate::wanted::Availability {
        at: NOW + 30 * DAY,
        checked_at: NOW,
        basis: "digital".into(),
        theatrical_at: None,
    });
    assert_eq!(classify(&later, NOW), ("attention", "not_released"));
    let mut failed = job("episode", 12);
    failed.state = "failed".into();
    failed.download_id = Some("ab".repeat(20));
    assert_eq!(classify(&failed, NOW), ("attention", "download_failed"));
    failed.files = vec!["/downloads/Synthetic.mkv".into()];
    assert_eq!(classify(&failed, NOW), ("attention", "import_failed"));
    failed.next_attempt_at = NOW + 60;
    assert_eq!(classify(&failed, NOW), ("attention", "retrying"));
    let mut disk = job("movie", 13);
    disk.last_error = Some(format!(
        "{} for the synthetic download",
        crate::disk::WAITING
    ));
    assert_eq!(classify(&disk, NOW), ("attention", "disk"));
    let mut downloading = job("movie", 14);
    downloading.state = "downloading".into();
    assert_eq!(classify(&downloading, NOW), ("progress", "downloading"));
}

/// Five jobs: a friend's two films, one wanted and one imported today, the
/// owner's episode on its way, an adopted file and an upgrade.
fn digest() -> Digest {
    let mut asked = job("movie", 20);
    asked.requester = Some(provenance("plex-1001", &asked.request));
    asked.origin = Some(Origin::new("watchlist"));
    asked.state = "wanted".into();
    asked.last_error = Some(crate::integrations::NO_RELEASE.into());
    let mut arrived = job("movie", 21);
    arrived.requester = Some(provenance("plex-1001", &arrived.request));
    arrived.state = "ready".into();
    arrived.imports = vec!["/library/movies/Synthetic 21.mkv".into()];
    arrived.release = Some(release("Synthetic.Title.21.2026.720p"));
    arrived.updated_at = NOW - 3_600;
    let mut episode = job("episode", 22);
    episode.origin = Some(Origin::new("manual"));
    episode.state = "downloading".into();
    let mut adopted = job("movie", 23);
    adopted.origin = Some(Origin::new("import"));
    adopted.state = "ready".into();
    adopted.imports = vec!["/library/movies/Synthetic 23.mkv".into()];
    let mut upgrade = job("movie", 24);
    upgrade.request = arrived.request.clone();
    upgrade.key = format!("{}-upgrade", arrived.key);
    upgrade.upgrade_parent = Some(arrived.id.clone());
    upgrade.state = "queued".into();
    let mut rows: Vec<_> = [asked, arrived, episode, adopted, upgrade]
        .iter()
        .map(|job| Row::new(job, NOW))
        .collect();
    rows[4].previous = rows[1].release.clone();
    Digest {
        rows,
        computed_at: NOW,
        partial: false,
    }
}

fn names() -> Names {
    let mut names = Names::default();
    names
        .requesters
        .insert("plex-1001".into(), ("Synthetic friend".into(), false));
    names
        .indexers
        .insert("synthetic-indexer".into(), "Synthetic indexer".into());
    names
}

/// The number of a job, as its identifier ends.
fn number(item: &Value) -> String {
    let id = at(item, "id").as_str().unwrap();
    id.trim_start_matches('0').to_owned()
}

fn ids(answer: &Value) -> Vec<String> {
    let items = at(answer, "items").as_array().unwrap();
    items.iter().map(number).collect()
}

fn ask(text: &str) -> Value {
    respond(&digest(), &Query::parse(text).unwrap(), &names())
}

#[test]
fn the_activity_lists_filter_and_count_on_the_server() {
    let attention = ask("");
    assert_eq!(ids(&attention), ["14"]);
    let text = |path: &str| at(&attention, path).as_str();
    assert_eq!(text("items.0.group"), Some("no_release"));
    assert_eq!(text("items.0.origin.kind"), Some("watchlist"));
    assert_eq!(text("items.0.requester.name"), Some("Synthetic friend"));
    let count = |path: &str| at(&attention, path).as_u64();
    assert_eq!(count("counts.attention"), Some(1));
    assert_eq!(count("counts.progress"), Some(2));
    assert_eq!(count("counts.arrived"), Some(1));
    // The adopted file is bookkeeping: shown only when asked for.
    assert_eq!(count("counts.all"), Some(4));
    let total = |query: &str| at(&ask(query), "total").as_u64();
    assert_eq!(total("view=all&internal=1"), Some(5));
    let arrived = ask("view=arrived");
    assert_eq!(ids(&arrived), ["15"]);
    let indexer = at(&arrived, "items.0.release.indexer").as_str();
    assert_eq!(indexer, Some("Synthetic indexer"));
    let progress = ask("view=progress");
    assert_eq!(ids(&progress), ["16", "18"]);
    let kind = at(&progress, "items.1.origin.kind").as_str();
    assert_eq!(kind, Some("upgrade"));
    let previous = at(&progress, "items.1.previous.title").as_str();
    assert_eq!(previous, Some("Synthetic.Title.21.2026.720p"));
    assert_eq!(ids(&ask("view=all&origin=manual")), ["16"]);
    assert_eq!(ids(&ask("view=all&kind=episode")), ["16"]);
    assert_eq!(total("view=all&requester=plex-1001"), Some(2));
    assert_eq!(ids(&ask("view=all&q=TITLE%2021")), ["15", "18"]);
    assert_eq!(ids(&ask("view=all&state=wanted")), ["14"]);
    assert!(ids(&ask("view=attention&group=all_refused")).is_empty());
    assert_eq!(total(&format!("view=all&since={NOW}")), Some(0));
    let page = ask("view=all&limit=2&offset=1");
    assert_eq!(ids(&page).len(), 2);
    assert_eq!(at(&page, "next").as_u64(), Some(3));
}

#[test]
fn requesters_are_summed_by_title_with_the_owner_apart() {
    let answer = ask("view=all");
    let friend = at(&answer, "requesters.0");
    assert_eq!(at(friend, "id").as_str(), Some("plex-1001"));
    assert_eq!(at(friend, "name").as_str(), Some("Synthetic friend"));
    // The upgrade of the friend's film is no new request.
    assert_eq!(at(friend, "requested").as_u64(), Some(2));
    assert_eq!(at(friend, "ready").as_u64(), Some(1));
    assert_eq!(at(friend, "pending").as_u64(), Some(1));
    assert_eq!(at(&answer, "you.requested").as_u64(), Some(1));
    assert_eq!(at(&answer, "you.pending").as_u64(), Some(1));
    let origins = at(&answer, "origins").as_array().unwrap();
    let upgrade = |entry: &Value| at(entry, "origin").as_str() == Some("upgrade");
    assert!(origins.iter().any(upgrade));
}

#[test]
fn activity_queries_are_strict() {
    let query = Query::parse("").unwrap();
    assert_eq!(query, Query::default());
    let fields = [
        "view=arrived",
        "origin=irc",
        "requester=plex-1001",
        "kind=movie",
        "state=ready",
        "since=10",
        "until=20",
        "q=Some%20Title",
        "internal=1",
        "limit=500",
        "offset=3",
        "group=imported",
    ];
    let query = Query::parse(&fields.join("&")).unwrap();
    assert_eq!(query.view, "arrived");
    assert_eq!(query.text.as_deref(), Some("some title"));
    assert_eq!((query.since, query.until), (Some(10), Some(20)));
    assert!(query.internal);
    for invalid in [
        "view=everything",
        "origin=telepathy",
        "kind=series",
        "state=sleeping",
        "limit=0",
        "limit=501",
        "since=-1",
        "since=20&until=10",
        "internal=yes",
        "requester=bad%20id",
        "unknown=1",
        "view=all&view=arrived",
        "q=%ZZ",
        "novalue",
    ] {
        assert!(Query::parse(invalid).is_err(), "{invalid}");
    }
}

#[test]
fn a_timeline_names_a_job_or_a_title() {
    let id = "0123456789abcdef0123456789ABCDEF";
    assert_eq!(
        Subject::parse(&format!("job={id}")).unwrap(),
        Subject::Job(id.to_ascii_lowercase())
    );
    let episode = Subject::parse("kind=episode&tmdb_id=9001&season=1&episode=1").unwrap();
    assert_eq!(episode.media_key(), Some(request("episode", 1).media_key()));
    let series = Subject::parse("kind=series&tmdb_id=9001").unwrap();
    assert_eq!(series.media_key(), None);
    for invalid in [
        "",
        "job=12",
        "job=0123456789abcdef0123456789abcdef&kind=movie",
        "kind=movie",
        "kind=movie&tmdb_id=0",
        "kind=episode&tmdb_id=9001&season=1",
        "kind=movie&tmdb_id=9001&season=1",
        "kind=series&tmdb_id=9001&extra=1",
        "kind=movie&kind=movie&tmdb_id=1",
    ] {
        assert!(Subject::parse(invalid).is_err(), "{invalid}");
    }
}

#[test]
fn a_timeline_tells_each_version_of_a_title() {
    let mut original = job("movie", 30);
    original.state = "ready".into();
    original.imports = vec!["/library/movies/Synthetic 30.mkv".into()];
    original.release = Some(release("Synthetic.Title.30.2026.720p"));
    let mut upgrade = job("movie", 31);
    upgrade.created_at = original.created_at + 10;
    upgrade.upgrade_parent = Some(original.id.clone());
    upgrade.release = Some(release("Synthetic.Title.30.2026.1080p"));
    let told = vec![
        Told {
            story: milestones(None, &upgrade, "library upgrade recorded"),
            job: upgrade,
            derived: false,
        },
        Told {
            story: vec![Step::new("requested", original.created_at)],
            job: original,
            derived: true,
        },
    ];
    let answer = timeline(told, &names(), false);
    let text = |path: &str| at(&answer, path).as_str();
    assert_eq!(text("jobs.0.role"), Some("original"));
    assert_eq!(at(&answer, "jobs.0.story_derived").as_bool(), Some(true));
    assert_eq!(text("jobs.1.role"), Some("upgrade"));
    assert_eq!(text("jobs.1.steps.0.step"), Some("requested"));
    assert_eq!(text("jobs.1.steps.1.step"), Some("grabbed"));
    assert_eq!(text("jobs.1.steps.1.indexer"), Some("Synthetic indexer"));
    assert_eq!(at(&answer, "truncated").as_bool(), Some(false));
}

#[test]
fn the_upcoming_window_is_a_bounded_range_of_days() {
    let window = Upcoming::parse("from=2026-12-28&days=7").unwrap();
    assert_eq!(
        (window.from.as_str(), window.to.as_str()),
        ("2026-12-28", "2027-01-03")
    );
    let one = Upcoming::parse("days=1&from=2024-02-29").unwrap();
    assert_eq!(one.to, "2024-02-29");
    let default = Upcoming::parse("").unwrap();
    assert_eq!(default.from, crate::date::today());
    assert_eq!(
        default.to,
        crate::date::add(&default.from, UPCOMING_DAYS - 1).unwrap()
    );
    for invalid in [
        "days=0",
        "days=63",
        "days=-1",
        "days=",
        "from=2026-02-30",
        "from=tomorrow",
        "from=2026-12-01&from=2026-12-02",
        "to=2026-12-31",
        "days",
    ] {
        assert!(Upcoming::parse(invalid).is_err(), "{invalid}");
    }
}

#[test]
fn upcoming_films_are_wanted_films_by_their_release_day() {
    let from = crate::date::from_day((NOW / DAY) as i64).unwrap();
    let window = Upcoming::parse(&format!("from={from}&days=14")).unwrap();
    let out_in = |number: u64, days: u64| {
        let mut film = job("movie", number);
        film.state = "wanted".into();
        film.availability = Some(crate::wanted::Availability {
            at: NOW + days * DAY,
            checked_at: NOW,
            basis: "digital".into(),
            theatrical_at: None,
        });
        film
    };
    let soon = out_in(40, 3);
    let mut first = out_in(41, 1);
    first.request.title = "another synthetic title".into();
    // A second request for the same film counts once.
    let mut again = out_in(41, 1);
    again.id = format!("{:032x}", 141);
    again.request.title = first.request.title.clone();
    let later = out_in(42, 40);
    let mut out = job("movie", 43);
    out.state = "wanted".into();
    let mut episode = out_in(44, 2);
    episode.request = request("episode", 44);
    let mut imported = out_in(45, 2);
    imported.origin = Some(Origin::new("import"));
    let rows: Vec<Row> = [soon, first, again, later, out, episode, imported]
        .iter()
        .map(|job| Row::new(job, NOW))
        .collect();
    let (films, after) = upcoming_films(&rows, &window).unwrap();
    let days: Vec<_> = films.iter().map(|(day, _)| day.as_str()).collect();
    let tomorrow = crate::date::add(&from, 1).unwrap();
    let in_three = crate::date::add(&from, 3).unwrap();
    assert_eq!(days, [tomorrow.as_str(), in_three.as_str()]);
    let film = &films[0].1;
    let text = |path: &str| at(film, path).as_str();
    assert_eq!(text("kind"), Some("movie"));
    assert_eq!(text("title"), Some("another synthetic title"));
    assert_eq!(text("date"), Some(tomorrow.as_str()));
    assert_eq!(text("state"), Some("not_released"));
    assert_eq!(at(film, "tmdb_id").as_u64(), Some(9_041));
    assert_eq!(
        at(&films[1].1, "title").as_str(),
        Some("Synthetic title 40")
    );
    assert_eq!(after, 1);
}
