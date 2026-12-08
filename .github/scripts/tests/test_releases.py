"""Release cadence and release-PR scenarios on synthetic data; CI only."""
import base64
from datetime import datetime, timedelta, timezone
from pathlib import Path
import sys
import unittest

sys.path.insert(0, str(Path(__file__).resolve().parents[1]))
from github import APIError

import releases

AT = datetime(2026, 10, 16, 12, 0, tzinfo=timezone.utc)
POLICY = {"minimum_interval_days": 7, "urgent_label": "release-now"}
LATEST = {"tag": "v0.22.34", "published_at": AT - timedelta(days=8)}
BASE = "b" * 40
HEAD = "a" * 40
NOTES = ("## Fixed: One fix\nA sentence.\n\n## Added: One thing\nFirst paragraph.\n\n"
         "Second paragraph, see [the guide](/docs/macos.md#configure-mynou).\n\n## Removed: Old thing.\nGone.\n")


def text_file(text):
    return {"encoding": "base64", "content": base64.b64encode(text.encode()).decode()}


def manifest(version="0.22.34", lto="thin"):
    return f'[package]\nname = "mynou"\nversion = "{version}"\n\n[profile.release]\nlto = "{lto}"\n'


def toml(version="0.22.34", lto="thin"):
    return {"encoding": "base64", "content": base64.b64encode(manifest(version, lto).encode()).decode()}


def lock(version="0.22.34"):
    return f'version = 4\n\n[[package]]\nname = "mynou"\nversion = "{version}"\n'


def release_files(version="0.23.0"):
    return {"Cargo.toml": "modified", "Cargo.lock": "modified", "UNRELEASED.md": "removed"}


class ReleasePullRequests(unittest.TestCase):
    def check(self, **overrides):
        values = dict(base=manifest(), head=manifest("0.23.0"), files=release_files(), labels={"release"},
                      latest=LATEST, shipped_change=True, tag_exists=False, now=AT, policy=POLICY, commits=1)
        values.update(overrides)
        return releases.check(**values)

    def test_work_prs_keep_the_version_and_pass(self):
        self.assertEqual(self.check(head=manifest(), files={"src/lib.rs": "modified"}, labels=set()), [])

    def test_a_weekly_release_with_shipped_changes_passes(self):
        self.assertEqual(self.check(), [])
        self.assertEqual(self.check(lock=lock("0.23.0")), [])

    def test_the_locked_version_follows_the_manifest(self):
        self.assertIn("Cargo.lock records mynou 0.22.34; a release PR raises it to 0.23.0",
                      " ".join(self.check(lock=lock())))
        self.assertIn("no mynou package version", " ".join(self.check(lock="version = 4\n")))
        other = '[[package]]\nname = "other"\nversion = "0.23.0"\n\n[[package]]\nname = "mynou"\nversion = "0.23.0"\n'
        self.assertEqual(releases.lock_version(other), "0.23.0")
        self.assertEqual(releases.lock_version('[[package]]\nversion = "0.23.0"\nname = "mynou"\n'), "0.23.0")
        twice = lock("0.23.0") + '\n[[package]]\nname = "mynou"\nversion = "0.24.0"\n'
        with self.assertRaisesRegex(ValueError, "twice"):
            releases.lock_version(twice)

    def test_only_a_release_pr_changes_the_version(self):
        errors = self.check(labels=set(), files={"src/lib.rs": "modified", "Cargo.toml": "modified"})
        self.assertEqual(len(errors), 1)
        self.assertIn("labeled `release`", errors[0])
        self.assertIn("UNRELEASED.md", errors[0])

    def test_a_release_pr_bumps_the_version(self):
        self.assertEqual(self.check(head=manifest()), ["A PR labeled `release` must bump the package version."])
        self.assertIn("must increase", self.check(base=manifest("0.23.0"), head=manifest("0.22.35"),
                                                  files=release_files("0.22.35"))[0])

    def test_a_release_pr_changes_only_the_version_and_notes(self):
        files = dict(release_files(), **{"src/lib.rs": "modified", ".github/scripts/releases.py": "added"})
        self.assertIn("move these to their own PRs: .github/scripts/releases.py, src/lib.rs", " ".join(self.check(files=files)))
        # A rename's old path counts: moving product code into the notes is not a release.
        renamed = dict(release_files(), **{"src/old.rs": "removed"})
        self.assertIn("src/old.rs", " ".join(self.check(files=renamed)))
        self.assertIn("nothing in Cargo.toml but the package version",
                      " ".join(self.check(head=manifest("0.23.0", lto="fat"))))

    def test_a_release_pr_consumes_the_unreleased_notes_in_one_commit_with_a_new_tag(self):
        for files in ({"Cargo.toml": "modified", "Cargo.lock": "modified"},
                      dict(release_files(), **{"UNRELEASED.md": "modified"}),
                      dict(release_files(), **{"UNRELEASED.md": "added"})):
            self.assertIn("deletes UNRELEASED.md", " ".join(self.check(files=files)))
        # No per-version notes file may appear: the release ships the deleted notes.
        extra = dict(release_files(), **{"docs/releases/0.23.0.md": "added"})
        self.assertIn("docs/releases/0.23.0.md", " ".join(self.check(files=extra)))
        self.assertIn("single commit", " ".join(self.check(commits=2)))
        self.assertIn("v0.23.0 already exists", " ".join(self.check(tag_exists=True)))

    def test_releases_are_weekly_unless_urgent(self):
        recent = dict(LATEST, published_at=AT - timedelta(days=2))
        errors = self.check(latest=recent)
        self.assertEqual(len(errors), 1)
        self.assertIn("Releases are weekly: the next one may merge from 2026-10-21T12:00:00Z", errors[0])
        self.assertEqual(self.check(latest=recent, labels={"release", "release-now"}), [])
        self.assertEqual(self.check(latest=dict(LATEST, published_at=AT - timedelta(days=7))), [])
        self.assertEqual(self.check(latest=None, shipped_change=False), [])

    def test_engineering_only_changes_are_not_released(self):
        errors = self.check(shipped_change=False)
        self.assertEqual(len(errors), 1)
        self.assertIn("Nothing shipped changed since v0.22.34", errors[0])
        self.assertEqual(self.check(shipped_change=False, labels={"release", "release-now"}), [])

    def test_the_package_version_is_read_from_the_package_table_only(self):
        other = '[package]\nname = "mynou"\nversion = "0.22.34"\n\n[lib]\nversion = "9.9.9"\n'
        self.assertEqual(releases.version(other), (0, 22, 34))
        self.assertEqual(releases.unversioned(other), releases.unversioned(other.replace("0.22.34", "0.23.0")))

    def test_malformed_versions_fail_closed(self):
        for version in ["0.23", "v0.23.0", "0.23.0-rc1", "01.2.3"]:
            with self.subTest(version=version), self.assertRaises(ValueError):
                releases.version(manifest(version))
        for text in ['[package]\nname = "mynou"\n', '[lib]\nversion = "0.22.34"\n',
                     '[package]\nversion = 0.22\n', '[package]\nversion = "0.22.34" # pinned\n']:
            with self.subTest(text=text), self.assertRaises(ValueError):
                releases.version(text)


class Cadence(unittest.TestCase):
    def test_shipped_inputs(self):
        same = manifest()
        for path in ["src/main.rs", "src/ui/app.css", "rust-toolchain.toml"]:
            self.assertTrue(releases.shipped({path}, False, same, same), path)
        docs = {"docs/ci.md", ".github/scripts/releases.py", ".github/workflows/ci.yml", "AGENTS.md", "Cargo.lock"}
        self.assertFalse(releases.shipped(docs, False, same, manifest("0.22.35")))
        self.assertTrue(releases.shipped(docs, True, same, same))
        self.assertTrue(releases.shipped(docs, False, same, manifest(lto="fat")))

    def test_a_release_is_due_weekly_with_shipped_changes(self):
        self.assertTrue(releases.due(LATEST, True, AT, POLICY))
        self.assertFalse(releases.due(LATEST, False, AT, POLICY))
        self.assertFalse(releases.due(dict(LATEST, published_at=AT - timedelta(days=6)), True, AT, POLICY))
        self.assertTrue(releases.due(None, True, AT, POLICY))


class FakeAPI:
    def __init__(self, files, labels=("release",), head_version="0.23.0", notes=NOTES, lock_version=None):
        self.cfg = {"release_policy": POLICY, "default_branch": "trunk", "repository": "alecerf/mynou"}
        self.files, self.labels, self.head_version, self.notes = files, labels, head_version, notes
        self.lock_version = lock_version or head_version
        self.paths = []

    def rest(self, method, path, value=None):
        self.paths.append(path)
        if method != "GET":
            raise AssertionError("The release policy only reads")
        if path == "pulls/5":
            return {"labels": [{"name": n} for n in self.labels], "base": {"sha": BASE}, "head": {"sha": HEAD},
                    "commits": 1}
        if path in ("contents/Cargo.toml?ref=" + BASE, "contents/Cargo.toml?ref=v0.22.34"):
            return toml()
        if path == "contents/Cargo.toml?ref=" + HEAD:
            return toml(self.head_version)
        if path == "contents/Cargo.lock?ref=" + HEAD:
            return text_file(lock(self.lock_version))
        if path in ("contents/UNRELEASED.md?ref=" + BASE, "contents/UNRELEASED.md?ref=" + HEAD):
            return text_file(self.notes)
        if path == "releases/latest":
            return {"tag_name": "v0.22.34", "published_at": releases.stamp(AT - timedelta(days=8))}
        if path == "git/ref/tags/v0.23.0":
            raise APIError(404)
        if path == "compare/v0.22.34..." + HEAD:
            return {"files": [{"filename": "src/par2.rs"}, {"filename": "Cargo.toml"}]}
        raise AssertionError(path)

    def pages(self, path, key=None):
        if path == "pulls/5/files":
            return self.files
        raise AssertionError(path)


class ReleasePolicyCheck(unittest.TestCase):
    def test_the_check_reads_native_state_and_passes_a_compliant_release(self):
        api = FakeAPI([{"filename": "Cargo.toml", "status": "modified"},
                       {"filename": "Cargo.lock", "status": "modified"},
                       {"filename": "UNRELEASED.md", "status": "removed"}])
        self.assertEqual(releases.check_pr(api, 5, AT), [])
        self.assertIn("git/ref/tags/v0.23.0", api.paths)

    def test_a_release_must_raise_the_locked_version_too(self):
        # A release PR builds nothing, so the tag build's --locked must not be
        # the first to find a stale Cargo.lock.
        files = [{"filename": "Cargo.toml", "status": "modified"},
                 {"filename": "Cargo.lock", "status": "modified"},
                 {"filename": "UNRELEASED.md", "status": "removed"}]
        stale = FakeAPI(files, lock_version="0.22.34")
        self.assertIn("Cargo.lock records mynou 0.22.34", " ".join(releases.check_pr(stale, 5, AT)))
        self.assertIn("contents/Cargo.lock?ref=" + HEAD, stale.paths)

    def test_renamed_product_code_is_caught_and_work_prs_skip_release_lookups(self):
        api = FakeAPI([{"filename": "Cargo.toml", "status": "modified"},
                       {"filename": "UNRELEASED.md", "status": "renamed",
                        "previous_filename": "src/old.rs"}])
        self.assertIn("src/old.rs", " ".join(releases.check_pr(api, 5, AT)))
        work = FakeAPI([{"filename": "src/par2.rs", "status": "modified"}], labels=(), head_version="0.22.34")
        self.assertEqual(releases.check_pr(work, 5, AT), [])
        self.assertNotIn("releases/latest", work.paths)
        self.assertNotIn("contents/Cargo.lock?ref=" + HEAD, work.paths)

    def test_malformed_notes_fail_in_the_work_pr_that_writes_them_and_in_the_release_that_ships_them(self):
        notes = [{"filename": "UNRELEASED.md", "status": "modified"}]
        good = FakeAPI(notes, labels=(), head_version="0.22.34")
        self.assertEqual(releases.check_pr(good, 5, AT), [])
        bad = FakeAPI(notes, labels=(), head_version="0.22.34", notes="## Oops\ntext\n")
        self.assertIn("UNRELEASED.md: Line 1", " ".join(releases.check_pr(bad, 5, AT)))
        release = FakeAPI([{"filename": "Cargo.toml", "status": "modified"},
                           {"filename": "Cargo.lock", "status": "modified"},
                           {"filename": "UNRELEASED.md", "status": "removed"}], notes="plain text\n")
        self.assertIn("text before the first", " ".join(releases.check_pr(release, 5, AT)))


class Changelog(unittest.TestCase):
    def test_notes_become_a_changelog_grouped_by_category_with_absolute_links(self):
        text = releases.changelog(NOTES, "alecerf/mynou", "v0.23.0")
        self.assertEqual(text, "\n".join([
            "### Added", "", "- **One thing.** First paragraph.", "",
            "  Second paragraph, see [the guide](https://github.com/alecerf/mynou/blob/v0.23.0/docs/macos.md#configure-mynou).",
            "", "### Removed", "", "- **Old thing.** Gone.", "", "### Fixed", "", "- **One fix.** A sentence.", ""]))

    def test_malformed_notes_fail_closed_with_their_line(self):
        for text, message in (("## Fixed one\nx\n", "Line 1"), ("text\n## Fixed: a\nx\n", "Line 1: text before"),
                              ("## Fixed: a\n### sub\nx\n", "Line 2"), ("## Fixed: a\n\n", "has no text"),
                              ("## Broken: a\nx\n", "Line 1"), ("", "holds no notes")):
            with self.subTest(text=text):
                with self.assertRaises(ValueError) as error:
                    releases.changelog(text, "alecerf/mynou", "v0.23.0")
                self.assertIn(message, str(error.exception))

    def test_a_link_longer_than_the_bound_is_left_alone_and_oversized_notes_are_refused(self):
        far = "/" + "a" * 600
        self.assertIn(f"]({far})", releases.changelog(f"## Added: A\nSee [x]({far}).\n", "alecerf/mynou", "v1.0.0"))
        big = FakeAPI([{"filename": "UNRELEASED.md", "status": "modified"}], labels=(),
                      head_version="0.22.34", notes="## Added: A\n" + "x" * releases.NOTES_LIMIT)
        self.assertIn("exceeds its bound", " ".join(releases.check_pr(big, 5, AT)))

    def test_a_changelog_that_would_not_fit_a_release_page_is_refused_before_a_tag_exists(self):
        # About 88,000 raw characters, under the notes limit, but each short link grows by 58
        # characters at render time, far past what a release page holds.
        notes = "## Added: Dense\n" + ("[x](/d) " * 100 + "\n") * 110
        self.assertLess(len(notes), releases.NOTES_LIMIT)
        with self.assertRaises(ValueError) as error:
            releases.changelog(notes, "alecerf/mynou", releases.LONGEST_TAG)
        self.assertIn("too many for a release page", str(error.exception))
        work = FakeAPI([{"filename": "UNRELEASED.md", "status": "modified"}], labels=(),
                       head_version="0.22.34", notes=notes)
        self.assertIn("too many for a release page", " ".join(releases.check_pr(work, 5, AT)))

    def test_only_repository_root_links_are_rewritten(self):
        text = releases.changelog("## Added: A\nSee [x](https://example.org/a), [y](docs/y.md), [z](/docs/z.md).\n",
                                  "alecerf/mynou", "v1.2.3")
        self.assertIn("[x](https://example.org/a), [y](docs/y.md), [z](https://github.com/alecerf/mynou/blob/v1.2.3/docs/z.md)", text)


MERGED = "c" * 40
PARENT = "d" * 40


class TagAPI:
    """A merged release PR whose merge commit carries `merged_version`."""
    def __init__(self, merged_version="0.23.0", head_version="0.23.0", base_version="0.22.34", merged=True,
                 labels=("release",), exists=False, relation="behind", commit=MERGED, parent_version="0.22.34",
                 parents=(PARENT,), notes=NOTES, latest=LATEST):
        self.cfg = {"release_policy": POLICY, "default_branch": "trunk", "repository": "alecerf/mynou"}
        self.versions = {MERGED: merged_version, HEAD: head_version, BASE: base_version, PARENT: parent_version}
        self.merged, self.labels, self.exists, self.relation, self.commit = merged, labels, exists, relation, commit
        self.parents, self.notes, self.latest = parents, notes, latest
        self.calls = []

    def rest(self, method, path, value=None):
        self.calls.append((method, path, value))
        if method == "POST":
            return {"ref": value["ref"]}
        if path == "pulls/7":
            return {"labels": [{"name": n} for n in self.labels], "merged": self.merged,
                    "merge_commit_sha": self.commit, "base": {"sha": BASE}, "head": {"sha": HEAD}}
        if path.startswith("contents/Cargo.toml?ref="):
            return toml(self.versions[path.rsplit("=", 1)[1]])
        if path == "git/commits/" + MERGED:
            return {"parents": [{"sha": sha} for sha in self.parents]}
        if path == "contents/UNRELEASED.md?ref=" + PARENT:
            if self.notes is None:
                raise APIError(404)
            return text_file(self.notes)
        if path == "releases/latest":
            return {"tag_name": self.latest["tag"], "published_at": releases.stamp(self.latest["published_at"])}
        if path == "git/ref/tags/v0.23.0":
            if self.exists:
                return {"ref": "refs/tags/v0.23.0"}
            raise APIError(404)
        if path == "compare/trunk..." + MERGED:
            return {"status": self.relation}
        raise AssertionError(path)


class ReleaseTags(unittest.TestCase):
    def plan(self, **overrides):
        api = TagAPI(**overrides)
        return api, releases.plan_tag(api, 7)

    def test_a_merged_release_pr_is_tagged_at_its_merge_commit_with_the_manifest_version(self):
        api, plan = self.plan()
        self.assertEqual(plan, {"pr": 7, "tag": "v0.23.0", "commit": MERGED})
        self.assertTrue(all(method == "GET" for method, _, _ in api.calls))
        self.assertEqual(releases.plan_tag(TagAPI(relation="identical"), 7)["tag"], "v0.23.0")

    def test_creating_the_tag_pushes_one_lightweight_ref_at_the_planned_commit(self):
        api, plan = self.plan()
        releases.create_tag(api, plan)
        self.assertEqual(api.calls[-1], ("POST", "git/refs", {"ref": "refs/tags/v0.23.0", "sha": MERGED}))

    def test_anything_that_ci_would_refuse_is_refused_before_a_tag_exists(self):
        refusals = [dict(merged=False), dict(labels=()), dict(commit=None), dict(commit="not-a-sha"),
                    dict(merged_version="0.23.1"), dict(head_version="0.22.34", merged_version="0.22.34"),
                    dict(base_version="0.23.0"), dict(exists=True), dict(relation="ahead"),
                    dict(relation="diverged"), dict(parents=()), dict(parents=(PARENT, "e" * 40)),
                    dict(parent_version="0.23.0"), dict(notes=None), dict(notes="## Oops\ntext\n"),
                    dict(latest=dict(LATEST, tag="v0.23.0")), dict(latest=dict(LATEST, tag="v1.0.0"))]
        for overrides in refusals:
            with self.subTest(overrides=overrides):
                api = TagAPI(**overrides)
                with self.assertRaises(ValueError):
                    releases.plan_tag(api, 7)
                self.assertFalse([call for call in api.calls if call[0] == "POST"])


if __name__ == "__main__":
    unittest.main()
