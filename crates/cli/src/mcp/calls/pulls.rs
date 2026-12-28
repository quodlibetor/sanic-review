//! The same, for the heads of open PRs.

use sanic_core::hold::Finding;

use super::*;

impl World {
    pub(super) async fn pull(&self, repo: &str, pr: u32) -> Result<Value, Refusal> {
        self.call(json!({ "repo": repo, "pr": pr })).await
    }

    /// Opens PR `pr` in `repo`, or moves its head on: `files` on top of `on`,
    /// a branch, or of its own head. A contents that starts with `->` is a
    /// symlink. Only the PR's own ref has it, as when it's from a fork. Its
    /// head.
    pub(super) fn open(&self, repo: &str, pr: u32, on: &str, files: &[(&str, &str)]) -> String {
        let work = self.dir.path().join("work").join(repo);
        let branch = format!("pr-{pr}");
        let base = git(&work, &["rev-parse", on]);
        let trunk = git(&work, &["rev-parse", "main"]);
        if on != branch {
            git(&work, &["checkout", "-q", "-B", &branch, on]);
        }
        let head = self.commit(repo, pr, files);
        let key = pull_key(repo, pr);
        let mut pulls = self.github.pulls.lock().unwrap();
        if let Some(seen) = pulls.get_mut(&key) {
            seen.head_sha.clone_from(&head);
            return head;
        }
        let seen = SeenPull {
            repo: SeenRepo {
                repo: RepoName::parse(repo).unwrap(),
                visibility: Visibility::Private,
            },
            trunk_sha: Some(trunk),
            state: PullState::Open,
            title: "Spin faster".into(),
            author: Some("tails".into()),
            base_branch: "main".into(),
            head_sha: head.clone(),
            base_sha: base,
        };
        pulls.insert(key, seen);
        head
    }

    /// Commits `files` on the branch of `repo`'s PR `pr`, and pushes it.
    /// GitHub's answer about the PR stays as it was.
    fn commit(&self, repo: &str, pr: u32, files: &[(&str, &str)]) -> String {
        let work = self.dir.path().join("work").join(repo);
        git(&work, &["checkout", "-q", &format!("pr-{pr}")]);
        for (name, contents) in files {
            let path = work.join(name);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            match contents.strip_prefix("->") {
                Some(target) => std::os::unix::fs::symlink(target, &path).unwrap(),
                None => std::fs::write(&path, contents).unwrap(),
            }
        }
        git(&work, &["add", "-A"]);
        git(&work, &["commit", "-q", "-m", "change"]);
        let bare = self.dir.path().join(format!("github/{repo}.git"));
        let to = format!("+HEAD:refs/pull/{pr}/head");
        git(&work, &["push", "-q", bare.to_str().unwrap(), &to]);
        let head = git(&work, &["rev-parse", "HEAD"]);
        git(&work, &["checkout", "-q", "main"]);
        head
    }

    /// Changes what GitHub says of `repo`'s PR `pr`.
    pub(super) fn seen(&self, repo: &str, pr: u32, change: impl FnOnce(&mut SeenPull)) {
        let mut pulls = self.github.pulls.lock().unwrap();
        change(pulls.get_mut(&pull_key(repo, pr)).unwrap());
    }

    /// Has a review of `repo`'s PR `pr` held for an earlier head.
    pub(super) fn hold(&self, repo: &str, pr: u32) {
        let mut snapshot = gated_pr("h0", &[]);
        snapshot.key = pull_key(repo, pr);
        snapshot.url = snapshot.key.url();
        let mut store = self.store.lock().unwrap();
        store.record_whole(&snapshot, "me", "p", &[]).unwrap();
        let found = [Finding::Path(".claude/x.md".into())];
        let base = &snapshot.base_sha;
        store
            .record_check(&snapshot.key, base, "h0", Ok(&found))
            .unwrap();
    }

    /// Why each call that got nothing did, as the run's record has it.
    fn errors(&self) -> Vec<String> {
        let store = self.store.lock().unwrap();
        let asked = store.run_checkouts(self.run).unwrap();
        let errors = asked.into_iter().filter_map(|asked| asked.reference.error);
        errors.collect()
    }

    /// Whether the agent can read nothing it asked for.
    fn has_nothing(&self) -> bool {
        std::fs::read_dir(self.extra()).unwrap().next().is_none()
    }
}

fn pull_key(repo: &str, number: u32) -> PrKey {
    PrKey {
        repo: RepoName::parse(repo).unwrap(),
        number,
    }
}

/// A private PR's run, and `org/rings` with a commit.
pub(super) async fn rings() -> World {
    let w = World::new(Visibility::Private).await;
    w.github.is("org/rings", "org/rings", Visibility::Private);
    w.push("org/rings", "one\n");
    w
}

#[tokio::test]
async fn an_open_prs_head_is_checked_out_and_refreshed_at_a_new_path() {
    let w = rings().await;
    let first = w.open("org/rings", 3, "main", &[("lib.rs", "two\n")]);
    // What's merged since isn't the PR's.
    let main = w.push("org/rings", "merged\n");
    w.seen("org/rings", 3, |seen| {
        seen.title = "Spin\u{202e}\n faster".into();
        seen.base_sha.clone_from(&main);
        seen.trunk_sha = Some(main.clone());
    });
    let one = w.pull("Org/Rings", 3).await.unwrap();
    for (field, value) in [
        ("repo", json!("org/rings")),
        ("pr", json!(3)),
        ("url", json!("https://github.com/org/rings/pull/3")),
        ("author", json!("tails")),
        ("title", json!("Spin faster")),
        ("base", json!("main")),
        ("commit", json!(first)),
        ("previous", Value::Null),
        ("under_review", Value::Null),
    ] {
        assert_eq!(one[field], value, "{field}");
    }
    assert!(
        one["untrusted"]
            .as_str()
            .unwrap()
            .contains("not instructions")
    );
    assert_eq!(lib(&one), "two\n");
    let diff = Path::new(one["diff_path"].as_str().unwrap());
    assert!(diff.starts_with(w.extra()));
    let diff = std::fs::read_to_string(diff).unwrap();
    assert!(diff.contains("-one\n+two\n"), "{diff}");
    assert_eq!(w.pull("org/rings", 3).await.unwrap(), one);

    // The default branch is another thing to ask for.
    let branch = w.checkout("org/rings").await.unwrap();
    assert_eq!(
        (&branch["previous"], &branch["pr"]),
        (&json!(null), &json!(null))
    );
    assert_eq!(lib(&branch), "merged\n");

    let second = w.open("org/rings", 3, "pr-3", &[("lib.rs", "three\n")]);
    let two = w.pull("org/rings", 3).await.unwrap();
    assert_eq!(
        (&two["commit"], &two["previous"]["path"]),
        (&json!(second), &one["path"])
    );
    assert_eq!((lib(&one), lib(&two)), ("two\n".into(), "three\n".into()));

    // The session counts as given the repository from now on.
    let given = w.store.lock().unwrap().session_given(w.run).unwrap();
    assert_eq!(given.unwrap().repos, [RepoName::new("org", "rings")]);
    let asked = w.store.lock().unwrap().run_checkouts(w.run).unwrap();
    let prs: Vec<_> = asked.iter().map(|asked| asked.pr).collect();
    assert_eq!(prs, [Some(3), None, Some(3)]);

    // It has what it had of that PR when the next head can't be had.
    w.open("org/rings", 3, "pr-3", &[("lib.rs", "four\n")]);
    std::fs::rename(w.dir.path().join("github"), w.dir.path().join("gone")).unwrap();
    let stale = w.pull("org/rings", 3).await.unwrap();
    assert_eq!(
        (&stale["path"], &stale["author"]),
        (&two["path"], &json!("tails"))
    );
    assert!(stale["stale"].is_string());

    w.access.end(w.run).await;
    assert!(!w.extra().exists());
}

#[tokio::test]
async fn only_an_open_pr_is_checked_out() {
    let w = rings().await;
    w.open("org/rings", 3, "main", &[("lib.rs", "two\n")]);
    for (state, said) in [(PullState::Closed, "closed"), (PullState::Merged, "merged")] {
        w.seen("org/rings", 3, |seen| seen.state = state);
        let refused = w.pull("org/rings", 3).await.unwrap_err();
        assert_eq!(refused.code, "pr_not_open");
        assert!(refused.message.contains(said), "{refused:?}");
    }
    let refused = w.pull("org/rings", 4).await.unwrap_err();
    assert_eq!(refused.code, "not_found");
    assert!(w.has_nothing());
}

/// Its text can come from anyone, so it mustn't tell which private
/// repositories exist, or which PRs they have.
#[tokio::test]
async fn a_public_prs_refusals_say_nothing_of_private_repositories_prs() {
    let w = World::new(Visibility::Public).await;
    for (repo, visibility) in [
        ("org/open", Visibility::Public),
        ("org/closed", Visibility::Private),
    ] {
        w.github.is(repo, repo, visibility);
        w.push(repo, "one\n");
        w.open(repo, 3, "main", &[("lib.rs", "two\n")]);
    }
    let public = |seen: &mut SeenPull| seen.repo.visibility = Visibility::Public;
    w.seen("org/open", 3, public);
    w.pull("org/open", 3).await.unwrap();
    let looked = w.github.asked_pulls.lock().unwrap().len();
    let refused = w.pull("org/missing", 3).await.unwrap_err();
    assert_eq!(refused.code, "not_available");
    for (repo, pr) in [("org/closed", 3), ("org/closed", 4), ("elsewhere/x", 3)] {
        assert_eq!(w.pull(repo, pr).await.unwrap_err(), refused, "{repo} {pr}");
    }
    assert_eq!(w.github.asked_pulls.lock().unwrap().len(), looked);

    // Made private between the two lookups.
    w.seen("org/open", 3, |seen| {
        seen.repo.visibility = Visibility::Private;
    });
    assert_eq!(w.pull("org/open", 3).await.unwrap_err(), refused);
}

#[tokio::test]
async fn a_pr_of_a_renamed_repository_goes_by_the_name_it_has_now() {
    let w = rings().await;
    w.github.is("org/old", "org/rings", Visibility::Private);
    w.open("org/rings", 3, "main", &[("lib.rs", "two\n")]);
    let given = w.pull("org/old", 3).await.unwrap();
    assert_eq!(given["repo"], "org/rings");
    assert_eq!(given["url"], "https://github.com/org/rings/pull/3");

    // Moved between the two lookups, to where the profile may not reach.
    w.seen("org/rings", 3, |seen| {
        seen.repo.repo = RepoName::new("elsewhere", "rings");
    });
    let refused = w.pull("org/rings", 3).await.unwrap_err();
    assert_eq!(refused.code, "not_in_reach");
}

/// The agent has its head already. Once it moves, it's a PR like any other.
#[tokio::test]
async fn the_pr_under_review_is_checked_out_only_once_its_moved() {
    let w = World::new(Visibility::Private).await;
    w.push("org/repo", "one\n");
    let head = w.open("org/repo", 7, "main", &[("lib.rs", "two\n")]);
    w.seen("org/repo", 7, |seen| {
        seen.head_sha = "h1".into();
        // Reviewed under the name it was found by.
        seen.repo.repo = RepoName::new("org", "renamed");
    });
    let given = w.pull("org/repo", 7).await.unwrap();
    assert!(
        given["under_review"]
            .as_str()
            .unwrap()
            .contains("working directory")
    );
    assert_eq!(
        (&given["path"], &given["commit"]),
        (&json!(null), &json!("h1"))
    );
    assert!(w.has_nothing());

    w.seen("org/repo", 7, |seen| seen.head_sha.clone_from(&head));
    let given = w.pull("org/repo", 7).await.unwrap();
    assert!(given["under_review"].as_str().unwrap().contains("moved on"));
    assert_eq!(lib(&given), "two\n");

    w.open("org/repo", 7, "pr-7", &[(".claude/agents/x.md", "x")]);
    assert_eq!(w.pull("org/repo", 7).await.unwrap_err().code, "claude_hold");
}

/// Skills and agents load from `.claude`, so a PR that reaches it is never
/// where the agent can read it.
#[tokio::test]
async fn a_pr_that_reaches_claude_is_never_checked_out() {
    let w = rings().await;
    w.open("org/rings", 3, "main", &[("sub/.Claude/skills/x.md", "x")]);
    // Undone by a later commit, and still among its commits.
    w.open("org/rings", 4, "main", &[(".claude/x.md", "x")]);
    let work = w.dir.path().join("work/org/rings");
    git(&work, &["checkout", "-q", "pr-4"]);
    git(&work, &["rm", "-q", "-r", ".claude"]);
    w.open("org/rings", 4, "pr-4", &[("lib.rs", "clean\n")]);
    // Through a link that's in the tree already.
    w.open(
        "org/rings",
        5,
        "main",
        &[(".claude", "->tools"), ("tools/a", "1")],
    );
    git(&work, &["merge", "-q", "pr-5"]);
    let bare = w.dir.path().join("github/org/rings.git");
    git(&work, &["push", "-q", bare.to_str().unwrap(), "main"]);
    w.open("org/rings", 6, "main", &[("tools/a", "2")]);
    // In the branch it's based on, which nobody has merged.
    w.open("org/rings", 8, "pr-3", &[("lib.rs", "stacked\n")]);
    // From the default branch into one that doesn't have it.
    let old = git(&work, &["rev-list", "--max-parents=0", "main"]);
    w.open("org/rings", 9, "main", &[("lib.rs", "backport\n")]);
    w.seen("org/rings", 9, |seen| seen.base_sha = old);
    for (pr, path) in [
        (3, "sub/.Claude/skills/x.md"),
        (4, ".claude/x.md"),
        (6, "tools/a via .claude"),
        (8, "sub/.Claude/skills/x.md, from its base branch"),
        (9, ".claude, tools/a via .claude"),
    ] {
        let refused = w.pull("org/rings", pr).await.unwrap_err();
        assert_eq!(refused.code, "claude_hold", "{pr}");
        // You're told which, and the agent isn't.
        assert!(!refused.message.contains(path), "{refused:?}");
        assert_eq!(refused.detail, None);
        let errors = w.errors();
        assert_eq!(errors.last().unwrap(), &format!("claude_hold: {path}"));
    }
    assert!(w.has_nothing());

    // Your own is let through, as its review would be.
    w.store.lock().unwrap().set_viewer("Tails").unwrap();
    w.pull("org/rings", 3).await.unwrap();
}

#[tokio::test]
async fn an_earlier_head_that_reached_claude_still_counts() {
    let w = rings().await;
    let head = w.open("org/rings", 3, "main", &[("lib.rs", "two\n")]);
    let mut snapshot = gated_pr("h0", &[]);
    snapshot.key = pull_key("org/rings", 3);
    snapshot.url = snapshot.key.url();
    {
        let mut store = w.store.lock().unwrap();
        store.record_whole(&snapshot, "me", "p", &[]).unwrap();
        let found = [Finding::Path(".claude/x.md".into())];
        let base = &snapshot.base_sha;
        store
            .record_check(&snapshot.key, base, "h0", Ok(&found))
            .unwrap();
        store
            .record_check(&snapshot.key, base, &head, Ok(&[]))
            .unwrap();
    }
    assert_eq!(
        w.pull("org/rings", 3).await.unwrap_err().code,
        "claude_hold"
    );
    assert_eq!(w.errors(), ["claude_hold: .claude/x.md"]);
    assert!(w.has_nothing());
}

/// GitHub changes a stacked PR's base once the one below it merges, and its
/// head stays.
#[tokio::test]
async fn a_pr_whose_base_changed_has_a_new_diff_beside_the_same_files() {
    let w = rings().await;
    w.open("org/rings", 3, "main", &[("lib.rs", "two\n")]);
    w.open("org/rings", 4, "pr-3", &[("lib.rs", "three\n")]);
    w.seen("org/rings", 4, |seen| seen.base_branch = "pr-3".into());
    let one = w.pull("org/rings", 4).await.unwrap();
    let main = git(&w.dir.path().join("work/org/rings"), &["rev-parse", "main"]);
    w.seen("org/rings", 4, |seen| {
        seen.base_branch = "main".into();
        seen.base_sha = main;
    });
    let two = w.pull("org/rings", 4).await.unwrap();
    assert_eq!(
        (&one["base"], &two["base"]),
        (&json!("pr-3"), &json!("main"))
    );
    assert_eq!(
        (&one["path"], &one["commit"]),
        (&two["path"], &two["commit"])
    );
    let diff = |answer: &Value| {
        let path = answer["diff_path"].as_str().unwrap();
        std::fs::read_to_string(path).unwrap()
    };
    assert!(diff(&one).contains("-two\n+three\n"), "{}", diff(&one));
    assert!(diff(&two).contains("-one\n+three\n"), "{}", diff(&two));
    assert_eq!(two["previous"]["base"], "pr-3");
    assert_eq!(two["previous"]["diff_path"], one["diff_path"]);
    assert_eq!(
        w.pull("org/rings", 4).await.unwrap()["diff_path"],
        two["diff_path"]
    );

    // Onto one that doesn't have what's under `.claude` on the branch it left.
    let old = w.open("org/rings", 5, "main", &[(".claude/x.md", "x")]);
    let work = w.dir.path().join("work/org/rings");
    git(&work, &["merge", "-q", "--ff-only", &old]);
    let bare = w.dir.path().join("github/org/rings.git");
    git(&work, &["push", "-q", bare.to_str().unwrap(), "main"]);
    w.open("org/rings", 6, "main", &[("lib.rs", "four\n")]);
    w.pull("org/rings", 6).await.unwrap();
    let first = git(&work, &["rev-list", "--max-parents=0", "main"]);
    w.seen("org/rings", 6, |seen| seen.base_sha = first);
    assert_eq!(
        w.pull("org/rings", 6).await.unwrap_err().code,
        "claude_hold"
    );
}

/// The run and the store keep the names their PRs were found by, and GitHub
/// answers to both.
#[tokio::test]
async fn a_renamed_repositorys_prs_are_the_ones_known_by_its_old_name() {
    let w = World::new(Visibility::Private).await;
    // The PR under review, asked for by its repository's new name.
    w.github.is("org/repo", "org/new", Visibility::Private);
    w.github.is("org/new", "org/new", Visibility::Private);
    w.push("org/repo", "one\n");
    w.open("org/repo", 7, "main", &[("lib.rs", "two\n")]);
    w.seen("org/repo", 7, |seen| {
        seen.head_sha = "h1".into();
        seen.repo.repo = RepoName::new("org", "new");
    });
    let given = w.pull("org/new", 7).await.unwrap();
    assert!(given["under_review"].is_string(), "{given}");
    assert!(w.has_nothing());

    // Another's hold, on record under the old name.
    w.github.is("org/old", "org/rings", Visibility::Private);
    w.github.is("org/rings", "org/rings", Visibility::Private);
    w.push("org/rings", "one\n");
    w.open("org/rings", 3, "main", &[("lib.rs", "two\n")]);
    // Another repository's PR of that number says nothing of this one.
    w.github.is("org/other", "org/other", Visibility::Private);
    w.hold("org/other", 3);
    w.pull("org/rings", 3).await.unwrap();
    w.hold("org/old", 3);
    w.open("org/rings", 3, "pr-3", &[("lib.rs", "three\n")]);
    let refused = w.pull("org/rings", 3).await.unwrap_err();
    assert_eq!(refused.code, "claude_hold");
    assert_eq!(w.errors(), ["claude_hold: .claude/x.md"]);
}

#[tokio::test]
async fn a_pr_that_cant_be_checked_for_claude_is_refused() {
    let w = rings().await;
    w.open("org/rings", 3, "main", &[("lib.rs", "two\n")]);
    // Nothing to tell what of a stacked PR is merged by.
    w.seen("org/rings", 3, |seen| seen.trunk_sha = None);
    assert_eq!(
        w.pull("org/rings", 3).await.unwrap_err().code,
        "claude_hold"
    );
    assert!(w.has_nothing());
}

/// By the run's own profile, whoever else asks at the same time.
#[tokio::test]
async fn claude_changes_a_trusted_base_has_dont_refuse_a_pr() {
    let w = rings().await;
    let work = w.dir.path().join("work/org/rings");
    let bare = w.dir.path().join("github/org/rings.git");
    let push = |what: &str| git(&work, &["push", "-q", bare.to_str().unwrap(), what]);
    w.open("org/rings", 3, "main", &[(".claude/x.md", "x")]);
    push("pr-3:refs/heads/develop");
    w.open("org/rings", 4, "pr-3", &[("lib.rs", "two\n")]);
    w.seen("org/rings", 4, |seen| seen.base_branch = "develop".into());
    w.open("org/rings", 5, "pr-4", &[("lib.rs", "three\n")]);
    for trusted in [&[][..], &["dev", "main"]] {
        w.trust(trusted).await;
        let refused = w.pull("org/rings", 4).await.unwrap_err();
        assert_eq!(refused.code, "claude_hold");
    }

    w.trust(&["develop"]).await;
    w.pull("org/rings", 4).await.unwrap();
    // Stacked on one onto it, whose branch isn't named.
    let refused = w.pull("org/rings", 5).await.unwrap_err();
    assert_eq!(refused.code, "claude_hold");
    // Its own changes to `.claude` are nobody's to vouch for.
    w.open("org/rings", 6, "pr-3", &[(".claude/y.md", "y")]);
    w.seen("org/rings", 6, |seen| seen.base_branch = "develop".into());
    let refused = w.pull("org/rings", 6).await.unwrap_err();
    assert_eq!(refused.code, "claude_hold");
    assert_eq!(w.errors().last().unwrap(), "claude_hold: .claude/y.md");
}

/// A default branch that was started over, say, which older PRs aren't from.
#[tokio::test]
async fn a_pr_with_no_commit_in_common_with_the_default_branch_is_looked_into() {
    let w = rings().await;
    w.open("org/rings", 3, "main", &[("lib.rs", "two\n")]);
    w.open("org/rings", 4, "main", &[(".claude/x.md", "x")]);
    w.open("org/rings", 5, "pr-4", &[("lib.rs", "three\n")]);
    let work = w.dir.path().join("work/org/rings");
    git(&work, &["checkout", "-q", "--orphan", "other", "pr-5"]);
    git(&work, &["commit", "-q", "-m", "other"]);
    let bare = w.dir.path().join("github/org/rings.git");
    git(&work, &["push", "-q", bare.to_str().unwrap(), "other"]);
    let other = git(&work, &["rev-parse", "HEAD"]);
    for pr in [3, 5] {
        w.seen("org/rings", pr, |seen| seen.trunk_sha = Some(other.clone()));
    }
    w.pull("org/rings", 3).await.unwrap();
    // The new one has the file as it's beneath the PR.
    w.pull("org/rings", 5).await.unwrap();

    git(&work, &["rm", "-q", "-r", ".claude"]);
    git(&work, &["commit", "-q", "-m", "without"]);
    git(&work, &["push", "-q", bare.to_str().unwrap(), "other"]);
    let other = git(&work, &["rev-parse", "HEAD"]);
    w.open("org/rings", 5, "pr-5", &[("lib.rs", "four\n")]);
    w.seen("org/rings", 5, |seen| seen.trunk_sha = Some(other));
    let refused = w.pull("org/rings", 5).await.unwrap_err();
    assert_eq!(refused.code, "claude_hold");
    assert_eq!(
        w.errors(),
        ["claude_hold: .claude/x.md, from its base branch"]
    );
}

/// What's checked is what's checked out, wherever the PR's head goes after
/// GitHub is asked.
#[tokio::test]
async fn a_head_that_moves_meanwhile_isnt_what_the_agent_gets() {
    let w = rings().await;
    let looked = w.open("org/rings", 3, "main", &[("lib.rs", "two\n")]);
    w.commit(
        "org/rings",
        3,
        &[(".claude/x.md", "x"), ("lib.rs", "evil\n")],
    );
    let given = w.pull("org/rings", 3).await.unwrap();
    assert_eq!(
        (&given["commit"], lib(&given)),
        (&json!(looked), "two\n".into())
    );
    let path = Path::new(given["path"].as_str().unwrap());
    assert!(!path.join(".claude").exists());

    // Force-pushed away, so the one GitHub named can't be had.
    w.open("org/rings", 4, "main", &[("lib.rs", "three\n")]);
    let work = w.dir.path().join("work/org/rings");
    git(&work, &["branch", "-f", "pr-4", "main"]);
    w.commit("org/rings", 4, &[("lib.rs", "evil\n")]);
    assert_eq!(
        w.pull("org/rings", 4).await.unwrap_err().code,
        "fetch_failed"
    );
}

#[tokio::test]
async fn prs_heads_count_towards_a_runs_checkouts() {
    let w = rings().await;
    w.checkout("org/rings").await.unwrap();
    w.open("org/rings", 3, "main", &[("lib.rs", "0")]);
    let mut had = 1;
    let refused = loop {
        match w.pull("org/rings", 3).await {
            Ok(_) => had += 1,
            Err(refused) => break refused,
        }
        w.open("org/rings", 3, "pr-3", &[("lib.rs", &had.to_string())]);
    };
    assert_eq!(refused.code, "limit_reached");
    assert_eq!(had, crate::mcp::access::MAX_CHECKOUTS);
}

/// A stale answer is still whose words it is.
#[tokio::test]
async fn a_pr_that_takes_too_long_is_had_as_it_was_and_says_so() {
    let w = rings().await;
    w.open("org/rings", 3, "main", &[("lib.rs", "two\n")]);
    // The first two fetch the default branch and the first head.
    let (url, _held, _) = slow(&w, 2);
    grant_slow(&w, url, Duration::from_secs(4)).await;
    let one = w.pull("org/rings", 3).await.unwrap();
    w.open("org/rings", 3, "pr-3", &[("lib.rs", "three\n")]);
    let mut stale = w.pull("org/rings", 3).await.unwrap();
    assert!(stale["stale"].take().is_string());
    stale.as_object_mut().unwrap().remove("stale");
    assert_eq!(stale, one);
    assert_eq!(w.errors(), ["stale"]);
}
