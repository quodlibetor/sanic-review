//! What a PR's required checks say, which its summary leaves out: whether a
//! check is required is asked of one PR at a time.

use std::collections::{HashMap, HashSet};

use sanic_core::{pr::PrSnapshot, state::RequiredChecks};
use serde::Deserialize;
use serde_json::json;

use super::{GqlError, Response, messages};
use crate::client::{ApiError, Client};

/// A PR's checks, each with whether it's required, and the checks its base
/// asks for by name: a required one that hasn't reported isn't among the
/// first. Branch protection has its names in `refUpdateRule`, and rulesets
/// in `rules`.
pub(super) const REQUIRED_CHECKS_QUERY: &str = r"
query($owner: String!, $name: String!, $number: Int!, $after: String) {
  repository(owner: $owner, name: $name) {
    pullRequest(number: $number) {
      headRefOid mergeStateStatus
      baseRef {
        refUpdateRule { requiredStatusCheckContexts }
        rules(first: 100) {
          pageInfo { hasNextPage }
          nodes {
            type
            parameters {
              ... on RequiredStatusChecksParameters { requiredStatusChecks { context integrationId } }
            }
          }
        }
      }
      statusCheckRollup {
        contexts(first: 100, after: $after) {
          pageInfo { hasNextPage endCursor }
          nodes {
            __typename
            ... on CheckRun {
              databaseId name status conclusion
              isRequired(pullRequestNumber: $number)
              checkSuite { id app { databaseId } workflowRun { event workflow { id } } }
            }
            ... on StatusContext {
              context state
              isRequired(pullRequestNumber: $number)
            }
          }
        }
      }
    }
  }
}";

/// The most pages of a PR's checks read. One with more has its required
/// checks taken as not known.
const MAX_PAGES: usize = 10;

#[derive(Deserialize)]
struct Data {
    repository: Option<Repository>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Repository {
    pull_request: Option<Pull>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Pull {
    head_ref_oid: String,
    merge_state_status: Option<String>,
    base_ref: Option<Base>,
    status_check_rollup: Option<Rollup>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Base {
    ref_update_rule: Option<UpdateRule>,
    rules: Option<Page<Rule>>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct UpdateRule {
    required_status_check_contexts: Option<Vec<Option<String>>>,
}

#[derive(Deserialize)]
struct Rule {
    #[serde(rename = "type")]
    kind: String,
    parameters: Option<Parameters>,
}

/// Empty for a rule of another type.
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Parameters {
    #[serde(default)]
    required_status_checks: Vec<Required>,
}

/// A check that a base requires.
#[derive(Debug, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "camelCase")]
struct Required {
    context: String,
    /// The id of the app it has to come from, if it can't be any.
    #[serde(default)]
    integration_id: Option<i64>,
}

impl Required {
    /// The app it has to come from. No app's id is negative, as the one that
    /// stands for any app is in places.
    fn app(&self) -> Option<i64> {
        self.integration_id.filter(|&id| id > 0)
    }

    /// Whether `check` may be it: one whose app isn't known may be any's.
    fn may_be(&self, check: &Check) -> bool {
        let apps = self.app().zip(check.app);
        self.context == check.name && apps.is_none_or(|(asked, app)| asked == app)
    }
}

#[derive(Deserialize)]
struct Rollup {
    contexts: Page<Context>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Page<T> {
    page_info: PageInfo,
    /// `None` when GitHub couldn't answer with them.
    nodes: Option<Vec<Option<T>>>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct PageInfo {
    has_next_page: bool,
    #[serde(default)]
    end_cursor: Option<String>,
}

#[derive(Deserialize)]
#[serde(tag = "__typename")]
enum Context {
    CheckRun(CheckRun),
    StatusContext(StatusContext),
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct CheckRun {
    /// Higher for a later run, a re-run of an older suite included.
    database_id: Option<u64>,
    name: String,
    status: String,
    conclusion: Option<String>,
    is_required: bool,
    check_suite: Suite,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Suite {
    id: String,
    app: Option<App>,
    workflow_run: Option<WorkflowRun>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct App {
    database_id: Option<i64>,
}

#[derive(Deserialize)]
struct WorkflowRun {
    event: String,
    workflow: Workflow,
}

#[derive(Deserialize)]
struct Workflow {
    id: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct StatusContext {
    context: String,
    state: String,
    is_required: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Outcome {
    Passed,
    Pending,
    Failing,
}

/// A check as its latest run left it.
struct Check {
    name: String,
    /// The app that ran it. GitHub doesn't say which one set a status.
    app: Option<i64>,
    required: bool,
    outcome: Outcome,
}

/// What makes two runs the same check. Two apps or workflows can each have
/// one by the same name, as can one workflow for a push and for a pull
/// request, and GitHub lists those side by side.
#[derive(PartialEq, Eq, Hash)]
struct Identity {
    app: Option<i64>,
    /// GitHub Actions' workflow, and the event it ran for.
    workflow: Option<(String, String)>,
    name: String,
}

/// The runs of a check in one suite. All of them count: GitHub Actions'
/// are only the last attempt's, so any that share a name are jobs of their
/// own. Whether GitHub leaves out an older run that another app made isn't
/// known, and counting it can only make the check look worse.
#[derive(Default)]
struct InSuite {
    /// Its newest run's id.
    newest: u64,
    runs: Vec<Check>,
}

/// The checks read so far.
#[derive(Default)]
struct Checks {
    /// Each check's runs, by the id of their suite. Which suite is the latest
    /// is known only once every run has been read, as they come in no order.
    suites: HashMap<Identity, HashMap<String, InSuite>>,
    /// Statuses, which GitHub lists only the latest of, and runs with no id
    /// to order them by, which all count.
    rest: Vec<Check>,
}

impl Checks {
    fn add(&mut self, context: Context) {
        let run = match context {
            Context::StatusContext(status) => {
                self.rest.push(Check {
                    outcome: status_outcome(&status.state),
                    name: status.context,
                    app: None,
                    required: status.is_required,
                });
                return;
            }
            Context::CheckRun(run) => run,
        };
        let app = run.check_suite.app.and_then(|app| app.database_id);
        let check = Check {
            name: run.name.clone(),
            app,
            required: run.is_required,
            outcome: run_outcome(&run.status, run.conclusion.as_deref()),
        };
        let Some(id) = run.database_id else {
            self.rest.push(check);
            return;
        };
        let identity = Identity {
            app,
            workflow: run
                .check_suite
                .workflow_run
                .map(|run| (run.workflow.id, run.event)),
            name: run.name,
        };
        let suites = self.suites.entry(identity).or_default();
        let suite = suites.entry(run.check_suite.id).or_default();
        suite.newest = suite.newest.max(id);
        suite.runs.push(check);
    }

    /// Those that count: of each check, the runs in the suite with its newest
    /// one.
    fn iter(&self) -> impl Iterator<Item = &Check> {
        self.suites
            .values()
            .filter_map(|suites| suites.values().max_by_key(|suite| suite.newest))
            .flat_map(|suite| &suite.runs)
            .chain(&self.rest)
    }
}

fn run_outcome(status: &str, conclusion: Option<&str>) -> Outcome {
    match conclusion {
        _ if status != "COMPLETED" => Outcome::Pending,
        Some("SUCCESS" | "NEUTRAL" | "SKIPPED") => Outcome::Passed,
        // GitHub gave up waiting for it to finish.
        Some("STALE") | None => Outcome::Pending,
        Some(_) => Outcome::Failing,
    }
}

fn status_outcome(state: &str) -> Outcome {
    match state {
        "SUCCESS" => Outcome::Passed,
        "PENDING" | "EXPECTED" => Outcome::Pending,
        _ => Outcome::Failing,
    }
}

/// The checks a base requires by name.
struct Asked {
    checks: Vec<Required>,
    /// GitHub listed every rule, and none requires checks without naming
    /// them, as one that requires a workflow does.
    whole: bool,
}

impl Asked {
    /// From `base`, `read` in full or with errors.
    fn of(base: Option<Base>, read: bool) -> Self {
        let Some(base) = base else {
            return Self {
                checks: Vec::new(),
                whole: false,
            };
        };
        let mut checks: Vec<Required> = base
            .ref_update_rule
            .and_then(|rule| rule.required_status_check_contexts)
            .into_iter()
            .flatten()
            .flatten()
            .map(|context| Required {
                context,
                integration_id: None,
            })
            .collect();
        let mut whole = read;
        match base.rules {
            Some(Page {
                page_info,
                nodes: Some(rules),
            }) => {
                whole &= !page_info.has_next_page;
                for rule in rules {
                    let Some(rule) = rule else {
                        whole = false;
                        continue;
                    };
                    whole &= !matches!(
                        rule.kind.as_str(),
                        "WORKFLOWS" | "REQUIRED_WORKFLOW_STATUS_CHECKS"
                    );
                    checks.extend(
                        rule.parameters
                            .into_iter()
                            .flat_map(|p| p.required_status_checks),
                    );
                }
            }
            _ => whole = false,
        }
        Self { checks, whole }
    }

    /// Whether each of them is among `required`, the required checks that
    /// reported.
    fn reported(&self, required: &[&Check]) -> Reported {
        let mut all = Reported::Yes;
        for asked in &self.checks {
            let named = || required.iter().filter(|check| check.name == asked.context);
            if asked.app().is_none() {
                if named().next().is_none() {
                    return Reported::No;
                }
                continue;
            }
            let missing: HashSet<i64> = self
                .checks
                .iter()
                .filter(|other| other.context == asked.context)
                .filter_map(Required::app)
                .filter(|&app| !named().any(|check| check.app == Some(app)))
                .collect();
            // One whose app isn't known may be one missing app's at most.
            if missing.len() > named().filter(|check| check.app.is_none()).count() {
                return Reported::No;
            }
            if !missing.is_empty() {
                all = Reported::Maybe;
            }
        }
        all
    }
}

/// Whether every check that a base names has reported.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Reported {
    Yes,
    /// Only if one whose app isn't known, as a status's isn't, came from the
    /// app that has yet to report.
    Maybe,
    No,
}

/// What the required ones of `checks`, every one the head has, come to.
/// `None` when none is required, or when one that hasn't reported may be:
/// GitHub saying that it `would_merge` the PR rules that out.
fn required(checks: &Checks, asked: &Asked, would_merge: bool) -> Option<RequiredChecks> {
    let required: Vec<&Check> = checks.iter().filter(|check| check.required).collect();
    let any = |outcome| required.iter().any(|check| check.outcome == outcome);
    if any(Outcome::Failing) {
        return Some(RequiredChecks::Failing);
    }
    let reported = asked.reported(&required);
    if any(Outcome::Pending) || reported == Reported::No {
        return Some(RequiredChecks::Pending);
    }
    if required.is_empty() {
        return None;
    }
    // One that's required and wasn't named says that the names aren't all.
    let whole = asked.whole
        && reported == Reported::Yes
        && required
            .iter()
            .all(|check| asked.checks.iter().any(|asked| asked.may_be(check)));
    (whole || would_merge).then(|| RequiredChecks::Passed {
        optional_failing: checks
            .iter()
            .any(|check| !check.required && check.outcome == Outcome::Failing),
    })
}

/// Whether what `snapshot` says of its checks leaves it open how its required
/// ones stand. When those that reported all pass, or none has, GitHub says so
/// by its merge state: `UNSTABLE` is its word that some don't pass, and a
/// required one that hasn't reported may be why a PR is `BLOCKED`.
fn is_open_question(snapshot: &PrSnapshot) -> bool {
    match snapshot.checks.as_deref() {
        None | Some("SUCCESS") => {
            matches!(
                snapshot.merge_state.as_deref(),
                Some("UNSTABLE" | "BLOCKED")
            )
        }
        Some(_) => true,
    }
}

impl Client {
    /// Fills in [`PrSnapshot::required_checks`] of an open PR, unless its
    /// checks pass and GitHub doesn't call it blocked or unstable. It stays
    /// `None`, so that every check counts, when they can't be read, when there
    /// are more of them than are read, and when GitHub answers for another
    /// head than the snapshot's.
    ///
    /// # Errors
    ///
    /// Only a [`Halt`](crate::client::Halt), which stops the requests after
    /// it too.
    pub(super) async fn add_required_checks(
        &self,
        snapshot: &mut PrSnapshot,
    ) -> Result<(), ApiError> {
        if !is_open_question(snapshot) {
            return Ok(());
        }
        snapshot.required_checks = match self.required_checks(snapshot).await {
            Err(err) if err.halt().is_none() => {
                tracing::warn!(
                    url = %snapshot.key.url(),
                    "counting every check as required: {err:?}"
                );
                None
            }
            read => read?,
        };
        Ok(())
    }

    async fn required_checks(
        &self,
        snapshot: &PrSnapshot,
    ) -> Result<Option<RequiredChecks>, ApiError> {
        let key = &snapshot.key;
        let url = key.url();
        let what = format!("the required checks of {url}");
        let mut checks = Checks::default();
        let mut after: Option<String> = None;
        for _ in 0..MAX_PAGES {
            let variables = json!({
                "owner": key.repo.owner,
                "name": key.repo.name,
                "number": key.number,
                "after": after,
            });
            let Response { data, errors }: Response<Data> = self
                .graphql_raw(REQUIRED_CHECKS_QUERY, variables, &what)
                .await?;
            // A token that can't read the base's rules can still read which
            // checks are required.
            let (on_base, errors): (Vec<&GqlError>, Vec<&GqlError>) =
                errors.iter().partition(|e| e.is_under("baseRef"));
            if !errors.is_empty() {
                tracing::warn!(
                    %url,
                    "counting every check as required: GraphQL errors for {what}: {}",
                    messages(&errors)
                );
                return Ok(None);
            }
            let pull = data
                .and_then(|data| data.repository)
                .and_then(|repository| repository.pull_request)
                .filter(|pull| pull.head_ref_oid == snapshot.head_sha);
            let Some(pull) = pull else {
                tracing::debug!(%url, "counting every check as required: its head moved");
                return Ok(None);
            };
            let Page { page_info, nodes } = match pull.status_check_rollup {
                Some(rollup) => rollup.contexts,
                // Nothing has reported, so every one its base names is to come.
                None if after.is_none() => Page {
                    page_info: PageInfo {
                        has_next_page: false,
                        end_cursor: None,
                    },
                    nodes: Some(Vec::new()),
                },
                None => {
                    tracing::debug!(%url, "counting every check as required: its checks moved");
                    return Ok(None);
                }
            };
            let Some(nodes) = nodes else {
                tracing::warn!(%url, "counting every check as required: GitHub left them out");
                return Ok(None);
            };
            for context in nodes {
                let Some(context) = context else {
                    tracing::warn!(%url, "counting every check as required: GitHub left one out");
                    return Ok(None);
                };
                checks.add(context);
            }
            if !page_info.has_next_page {
                let asked = Asked::of(pull.base_ref, on_base.is_empty());
                let would_merge = matches!(
                    pull.merge_state_status.as_deref(),
                    Some("CLEAN" | "HAS_HOOKS" | "UNSTABLE")
                );
                return Ok(required(&checks, &asked, would_merge));
            }
            // Without a cursor there's no reading on.
            after = page_info.end_cursor;
            if after.is_none() {
                break;
            }
        }
        tracing::warn!(%url, "counting every check as required: it has more than are read");
        Ok(None)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const PASSED: Option<RequiredChecks> = Some(RequiredChecks::Passed {
        optional_failing: false,
    });
    const OPTIONAL: Option<RequiredChecks> = Some(RequiredChecks::Passed {
        optional_failing: true,
    });

    /// A run with the id `id` of `name` in the workflow `workflow`, for a
    /// pull request.
    fn run(id: u64, workflow: &str, name: &str, conclusion: &str, is_required: bool) -> CheckRun {
        let done = conclusion != "RUNNING";
        CheckRun {
            database_id: Some(id),
            name: name.into(),
            status: if done { "COMPLETED" } else { "IN_PROGRESS" }.into(),
            conclusion: done.then(|| conclusion.into()),
            is_required,
            check_suite: Suite {
                id: format!("suite of {id}"),
                app: Some(App {
                    database_id: Some(1),
                }),
                workflow_run: Some(WorkflowRun {
                    event: "pull_request".into(),
                    workflow: Workflow {
                        id: workflow.into(),
                    },
                }),
            },
        }
    }

    fn all(runs: impl IntoIterator<Item = CheckRun>) -> Checks {
        let mut checks = Checks::default();
        for run in runs {
            checks.add(Context::CheckRun(run));
        }
        checks
    }

    /// `context`, from the app `app` if it can't be any.
    fn asked(context: &str, app: Option<i64>) -> Required {
        Required {
            context: context.into(),
            integration_id: app,
        }
    }

    fn named(names: &[&str]) -> Asked {
        Asked {
            checks: names.iter().map(|name| asked(name, None)).collect(),
            whole: true,
        }
    }

    #[test]
    fn required_checks_decide_and_optional_ones_are_told_apart() {
        for (required_one, optional_one, expected) in [
            ("FAILURE", "SUCCESS", Some(RequiredChecks::Failing)),
            ("CANCELLED", "FAILURE", Some(RequiredChecks::Failing)),
            ("RUNNING", "FAILURE", Some(RequiredChecks::Pending)),
            ("STALE", "SUCCESS", Some(RequiredChecks::Pending)),
            ("SUCCESS", "FAILURE", OPTIONAL),
            ("SKIPPED", "TIMED_OUT", OPTIONAL),
            ("SUCCESS", "RUNNING", PASSED),
            ("NEUTRAL", "SUCCESS", PASSED),
        ] {
            let checks = all([
                run(1, "ci", "build", required_one, true),
                run(2, "ci", "flaky", optional_one, false),
            ]);
            assert_eq!(
                required(&checks, &named(&["build"]), false),
                expected,
                "{required_one}, {optional_one}"
            );
        }
        // Failing outranks pending.
        let checks = all([
            run(1, "ci", "build", "FAILURE", true),
            run(2, "ci", "test", "RUNNING", true),
        ]);
        assert_eq!(
            required(&checks, &named(&["build", "test"]), false),
            Some(RequiredChecks::Failing)
        );
    }

    #[test]
    fn only_a_checks_latest_run_counts() {
        let old = || run(1, "ci", "build", "CANCELLED", true);
        let new = || run(2, "ci", "build", "SUCCESS", true);
        for runs in [[old(), new()], [new(), old()]] {
            assert_eq!(required(&all(runs), &named(&["build"]), false), PASSED);
        }
        // A re-run under way counts over the pass before it.
        let again = run(3, "ci", "build", "RUNNING", true);
        assert_eq!(
            required(&all([new(), again]), &named(&["build"]), false),
            Some(RequiredChecks::Pending)
        );
        // Nor does an optional one's older run fail anything.
        let checks = all([
            new(),
            run(3, "ci", "flaky", "FAILURE", false),
            run(4, "ci", "flaky", "SUCCESS", false),
        ]);
        assert_eq!(required(&checks, &named(&["build"]), false), PASSED);
    }

    /// A suite's older run can come after a newer suite's, and its newest after
    /// both.
    #[test]
    fn the_latest_suite_is_the_same_in_whatever_order_its_runs_come() {
        let in_suite = |id, suite: &str, conclusion| {
            let mut run = run(id, "ci", "build", conclusion, true);
            run.check_suite.id = suite.into();
            run
        };
        let runs = [
            (1, "a", "FAILURE"),
            (3, "b", "SUCCESS"),
            (5, "a", "SUCCESS"),
        ];
        for order in [
            [0, 1, 2],
            [0, 2, 1],
            [1, 0, 2],
            [1, 2, 0],
            [2, 0, 1],
            [2, 1, 0],
        ] {
            let checks = all(order.map(|at: usize| {
                let (id, suite, conclusion) = runs[at];
                in_suite(id, suite, conclusion)
            }));
            assert_eq!(
                required(&checks, &named(&["build"]), false),
                Some(RequiredChecks::Failing),
                "{order:?}"
            );
        }
    }

    #[test]
    fn a_check_required_from_an_app_is_reported_only_by_that_app() {
        let from = |id, app: Option<i64>| {
            let mut run = run(id, "ci", "build", "SUCCESS", true);
            run.check_suite.app = app.map(|id| App {
                database_id: Some(id),
            });
            run
        };
        let status = || {
            Context::StatusContext(StatusContext {
                context: "build".into(),
                state: "SUCCESS".into(),
                is_required: true,
            })
        };
        let both = || vec![asked("build", Some(1)), asked("build", Some(2))];
        let pending = Some(RequiredChecks::Pending);
        for (what, apps, with_status, wanted, expected) in [
            ("one of two apps", &[1][..], false, both(), pending),
            ("both apps", &[1, 2], false, both(), PASSED),
            // GitHub doesn't say whose a status is, so it may be either's.
            ("one app and a status", &[1], true, both(), None),
            ("both apps and a status", &[1, 2], true, both(), PASSED),
            (
                "a status for any app",
                &[],
                true,
                vec![asked("build", None)],
                PASSED,
            ),
            ("a status for two apps", &[], true, both(), pending),
            (
                "another app",
                &[1],
                false,
                vec![asked("build", Some(2))],
                pending,
            ),
            (
                "any app",
                &[1],
                false,
                vec![asked("build", None), asked("build", Some(-1))],
                PASSED,
            ),
        ] {
            let mut checks = all((1..).zip(apps).map(|(id, &app)| from(id, Some(app))));
            if with_status {
                checks.add(status());
            }
            let wanted = Asked {
                checks: wanted,
                whole: true,
            };
            assert_eq!(required(&checks, &wanted, false), expected, "{what}");
            // GitHub's word that it would merge the PR settles whose it is.
            let settled = expected.or(PASSED);
            assert_eq!(required(&checks, &wanted, true), settled, "{what}");
        }
        // One known to fail or to be under way still says so.
        for (conclusion, expected) in [
            ("FAILURE", Some(RequiredChecks::Failing)),
            ("RUNNING", pending),
        ] {
            let mut checks = all([from(1, Some(1)), run(2, "ci", "test", conclusion, true)]);
            checks.add(status());
            let mut wanted = both();
            wanted.push(asked("test", None));
            let wanted = Asked {
                checks: wanted,
                whole: true,
            };
            assert_eq!(required(&checks, &wanted, false), expected);
        }
        // One required from an app that isn't asked for says that not all are
        // named.
        let checks = all([from(1, Some(1)), from(2, Some(2))]);
        let one = Asked {
            checks: vec![asked("build", Some(1))],
            whole: true,
        };
        assert_eq!(required(&checks, &one, false), None);
        assert_eq!(required(&checks, &one, true), PASSED);
    }

    #[test]
    fn checks_that_share_a_name_are_each_their_own() {
        let failed = || run(1, "ci", "build", "FAILURE", true);
        let passed = || run(2, "ci", "build", "SUCCESS", true);
        let mut workflow = passed();
        workflow
            .check_suite
            .workflow_run
            .as_mut()
            .unwrap()
            .workflow
            .id = "release".into();
        let mut event = passed();
        event.check_suite.workflow_run.as_mut().unwrap().event = "push".into();
        let mut job = passed();
        job.check_suite.id = failed().check_suite.id;
        let mut app = passed();
        app.check_suite.app.as_mut().unwrap().database_id = Some(2);
        // With nothing to order them by, both count.
        let mut unordered = passed();
        unordered.database_id = None;
        for (what, other) in [
            ("workflow", workflow),
            ("event", event),
            ("job", job),
            ("app", app),
            ("no id", unordered),
        ] {
            assert_eq!(
                required(&all([failed(), other]), &named(&["build"]), false),
                Some(RequiredChecks::Failing),
                "{what}"
            );
        }
        assert_eq!(
            required(&all([failed(), passed()]), &named(&["build"]), false),
            PASSED
        );
    }

    #[test]
    fn a_required_check_that_hasnt_reported_is_pending() {
        let checks = all([
            run(1, "ci", "build", "SUCCESS", true),
            run(2, "ci", "flaky", "FAILURE", false),
        ]);
        let pending = Some(RequiredChecks::Pending);
        assert_eq!(
            required(&checks, &named(&["build", "test"]), false),
            pending
        );
        // One by its name that doesn't count, as another app's, isn't it.
        assert_eq!(
            required(&checks, &named(&["build", "flaky"]), false),
            pending
        );
        // None of them has reported.
        let checks = all([run(2, "ci", "flaky", "FAILURE", false)]);
        assert_eq!(required(&checks, &named(&["build"]), false), pending);
        // And with none asked for, none is required.
        assert_eq!(required(&checks, &named(&[]), false), None);
    }

    /// What GitHub requires without naming it can't be missed, so only its
    /// word that it would merge the PR says that all passed.
    #[test]
    fn required_checks_that_may_be_missing_havent_passed() {
        let checks = all([
            run(1, "ci", "build", "SUCCESS", true),
            run(2, "ci", "flaky", "FAILURE", false),
        ]);
        let not_whole = Asked {
            whole: false,
            ..named(&["build"])
        };
        for asked in [not_whole, named(&[])] {
            assert_eq!(required(&checks, &asked, false), None);
            assert_eq!(required(&checks, &asked, true), OPTIONAL);
        }
    }

    #[test]
    fn the_names_a_base_asks_for_come_from_its_protection_and_its_rulesets() {
        let base = |rules: serde_json::Value| -> Option<Base> {
            serde_json::from_value(json!({
                "refUpdateRule": { "requiredStatusCheckContexts": ["build"] },
                "rules": rules,
            }))
            .unwrap()
        };
        let checks = json!({
            "type": "REQUIRED_STATUS_CHECKS",
            "parameters": { "requiredStatusChecks": [
                { "context": "test", "integrationId": 7 },
                { "context": "lint", "integrationId": null },
            ] },
        });
        let rules = |more: bool, nodes: serde_json::Value| json!({ "pageInfo": { "hasNextPage": more }, "nodes": nodes });
        let other = json!({ "type": "PULL_REQUEST", "parameters": {} });
        let deletion = json!({ "type": "DELETION", "parameters": null });
        let workflows = json!({ "type": "WORKFLOWS", "parameters": {} });
        let named_workflows =
            json!({ "type": "REQUIRED_WORKFLOW_STATUS_CHECKS", "parameters": {} });
        for (what, rules, read, whole) in [
            (
                "all of them",
                rules(false, json!([other, checks, deletion])),
                true,
                true,
            ),
            (
                "a workflow",
                rules(false, json!([checks, workflows])),
                true,
                false,
            ),
            (
                "a workflow's checks",
                rules(false, json!([checks, named_workflows])),
                true,
                false,
            ),
            ("more rules", rules(true, json!([checks])), true, false),
            ("an error", rules(false, json!([checks])), false, false),
        ] {
            let found = Asked::of(base(rules), read);
            assert_eq!(
                found.checks,
                [
                    asked("build", None),
                    asked("test", Some(7)),
                    asked("lint", None),
                ],
                "{what}"
            );
            assert_eq!(found.whole, whole, "{what}");
        }
        assert!(!Asked::of(base(rules(false, json!(null))), true).whole);
        assert!(!Asked::of(base(json!(null)), true).whole);
        assert!(!Asked::of(None, true).whole);
    }
}
