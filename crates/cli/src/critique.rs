//! `sanic-review critique`: asks the agent of a review what in its environment
//! got in the way, to improve sanic-review. Only in builds with the `critique`
//! feature, which no release has; see Critiques in `docs/DESIGN.md`.
//!
//! It posts nothing, only reads your `serve`'s data directory, and keeps what
//! it finds in a directory of its own.

mod ask;
mod dirs;
mod report;
mod review;
mod session;

use std::{io::Write as _, path::PathBuf};

use color_eyre::{
    Report,
    eyre::{Result, WrapErr, eyre},
};
use sanic_core::{
    config::{Config, default_config_path, default_data_dir},
    pr::PrKey,
};
use sanic_runner::vcs::VcsResolver;
use tokio::sync::watch;

use dirs::Critiques;
use report::{Critique, Outcome, Source, Status};
use review::Review;
use session::Transcript;

#[derive(Debug, clap::Args)]
pub struct CritiqueArgs {
    /// Runs of `serve`'s, by id, whose agents to ask.
    #[arg(required = true, value_parser = Target::parse)]
    targets: Vec<Target>,

    /// Print a line of JSON for each target rather than text to read.
    #[arg(long)]
    json: bool,

    /// Config file; defaults to ~/.config/sanic-review/config.toml.
    #[arg(long)]
    config: Option<PathBuf>,

    /// Where your `serve` has its database, which is only read; defaults to
    /// ~/.local/share/sanic-review.
    #[arg(long)]
    data_dir: Option<PathBuf>,

    /// Where critiques are kept until you delete them; defaults to
    /// ~/.local/share/sanic-review-critique.
    #[arg(long)]
    critiques_dir: Option<PathBuf>,
}

/// What to critique.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Target {
    Run(i64),
}

impl Target {
    fn parse(text: &str) -> Result<Self, String> {
        if let Ok(id) = text.parse() {
            return Ok(Self::Run(id));
        }
        match PrKey::parse_url(text) {
            Ok(_) => Err("a new review of a PR can't be critiqued yet".into()),
            Err(err) => Err(format!("neither a run id nor a PR's URL: {err}")),
        }
    }

    fn said(&self) -> String {
        match self {
            Self::Run(id) => id.to_string(),
        }
    }

    fn source(&self) -> Source {
        match self {
            Self::Run(_) => Source::Run,
        }
    }
}

/// Why a target wasn't critiqued.
enum Failure {
    /// It may not be, or can't, and nothing was started.
    Refused(String),
    Failed(Report),
    Interrupted,
}

impl<E: Into<Report>> From<E> for Failure {
    fn from(err: E) -> Self {
        Self::Failed(err.into())
    }
}

/// Whether to stop: Ctrl-C, or a request to end.
#[derive(Clone)]
struct Stop(watch::Receiver<bool>);

impl Stop {
    fn listen() -> Result<Self> {
        use tokio::signal::unix::{SignalKind, signal};
        let mut interrupt = signal(SignalKind::interrupt()).wrap_err("listening for Ctrl-C")?;
        let mut end = signal(SignalKind::terminate()).wrap_err("listening for SIGTERM")?;
        let (stop, stopped) = watch::channel(false);
        tokio::spawn(async move {
            tokio::select! {
                _ = interrupt.recv() => {}
                _ = end.recv() => {}
            }
            stop.send_replace(true);
            // Dropped, it would look as though it never comes.
            std::future::pending::<()>().await;
        });
        Ok(Self(stopped))
    }

    fn has(&self) -> bool {
        *self.0.borrow()
    }

    async fn stopped(&self) {
        let _ = self.0.clone().wait_for(|stop| *stop).await;
    }
}

/// Where things are, and what's used throughout.
struct Setup {
    config: Config,
    data_dir: PathBuf,
    critiques: Critiques,
    stop: Stop,
}

/// Critiques each target in turn, and gives the exit code.
pub async fn run(args: CritiqueArgs) -> Result<i32> {
    let usual = default_data_dir();
    let absolute = |given: Option<PathBuf>, default: Result<PathBuf>| {
        Ok::<_, Report>(std::path::absolute(match given {
            Some(path) => path,
            None => default?,
        })?)
    };
    let beside = default_data_dir().map(|dir| dir.with_file_name("sanic-review-critique"));
    let config = absolute(args.config, default_config_path())?;
    let data_dir = absolute(args.data_dir, usual)?;
    let critiques_dir = absolute(args.critiques_dir, beside)?;
    let setup = Setup {
        config: Config::load(&config, &VcsResolver)?,
        critiques: Critiques::open(&critiques_dir, &data_dir)?,
        data_dir,
        stop: Stop::listen()?,
    };
    let (mut done, mut items) = (0, 0);
    for target in &args.targets {
        if setup.stop.has() {
            break;
        }
        eprintln!("critiquing {}", target.said());
        let critique = setup.critique(target).await;
        done += usize::from(critique.status == Status::Done);
        items += critique.feedback.items.as_ref().map_or(0, Vec::len);
        let text = if args.json {
            critique.line()? + "\n"
        } else {
            critique.readable() + "\n"
        };
        let mut stdout = std::io::stdout().lock();
        stdout
            .write_all(text.as_bytes())
            .and_then(|()| stdout.flush())
            .wrap_err("writing the result")?;
    }
    let asked = args.targets.len();
    if !args.json {
        println!("{done} of {asked} critiqued, {items} items");
    }
    Ok(if setup.stop.has() {
        130
    } else {
        i32::from(done < asked)
    })
}

impl Setup {
    /// Critiques `target`. Whatever comes of it is in what this gives, and in
    /// its directory if it got one.
    async fn critique(&self, target: &Target) -> Critique {
        let mut critique = Critique::new(target.said(), target.source());
        let ended = match target {
            Target::Run(id) => self.past(*id, &mut critique).await,
        };
        let (status, error) = match ended {
            Ok(()) => (Status::Done, None),
            Err(Failure::Refused(why)) => (Status::Refused, Some(why)),
            Err(Failure::Failed(err)) => {
                let url = critique.pr.as_deref();
                tracing::error!(url, target = critique.target, "critiquing failed: {err:?}");
                (Status::Failed, Some(format!("{err:#}")))
            }
            Err(Failure::Interrupted) => (Status::Interrupted, Some("interrupted".into())),
        };
        critique.status = status;
        critique.error = error;
        if let Some(dir) = &critique.dir
            && let Err(err) = critique.write(dir)
        {
            critique.status = Status::Failed;
            critique.error = Some(format!("{err:#}"));
        }
        critique
    }

    /// Asks the agent of `serve`'s run `id`.
    async fn past(&self, id: i64, critique: &mut Critique) -> Result<(), Failure> {
        critique.run = Some(id);
        let (review, chatted) = review::past(&self.data_dir, id)?;
        critique.chatted = Some(chatted);
        let dir = self.critiques.next()?;
        critique.dir = Some(dir.path.clone());
        let asked = self.ask(review, critique).await;
        dir.close()?;
        asked
    }

    /// Asks `review`'s agent, and records it all in `critique`, whose
    /// directory it uses.
    async fn ask(&self, review: Review, critique: &mut Critique) -> Result<(), Failure> {
        let request = &review.run.request;
        let mut profiles = self.config.profiles.iter();
        let profile = profiles.find(|p| p.name == request.profile);
        let effort = review.effort(profile.map(|p| p.effort));
        critique.pr = Some(request.key.url());
        critique.head = Some(request.head_sha.clone());
        critique.profile = Some(request.profile.clone());
        critique.effort = Some(effort.name());
        let session = review.session.as_deref();
        let transcript = session.and_then(|id| review.material.session(id));
        critique.model = transcript.and_then(Transcript::model).map(str::to_owned);
        critique.claude_code = transcript
            .and_then(Transcript::claude_code)
            .map(str::to_owned);
        critique.review = Some(Outcome {
            status: review.record.status.clone(),
            error: review.record.error.clone(),
            verdict: review.record.suggested_verdict.clone(),
            drafts: review.drafts.into_iter().map(Into::into).collect(),
        });

        let dir = critique.dir.as_deref().map(|dir| dir.join("question"));
        let dir = dir.ok_or_else(|| eyre!("there's nowhere to ask from"))?;
        let answer = match (session, &review.system_prompt) {
            (Some(id), Some(system_prompt)) => {
                let session = ask::Session {
                    claude: self.config.runner.claude.clone(),
                    id,
                    model: critique.model.as_deref(),
                    effort,
                    system_prompt,
                };
                tracing::info!(url = %request.key.url(), "asking the agent");
                tokio::select! {
                    answer = ask::ask(&session, &dir) => answer.map_err(Failure::from),
                    () = self.stop.stopped() => Err(Failure::Interrupted),
                }
            }
            _ => Err(eyre!("the review left no session to ask").into()),
        };
        let (items, ended) = match answer {
            Ok(answer) => (Some(review.material.check(answer.items)), Ok(())),
            Err(failure) => (None, Err(failure)),
        };
        let mut measured = review.material.measure(&review.context, items.as_deref());
        if let Some(check) = &review.record.procedure_check {
            measured.procedure_misses.clone_from(&check.misses);
        }
        let question = Transcript::of_question(&dir)?;
        measured.question =
            (review.material).usage_of(question.as_ref(), review.session.as_deref());
        critique.measured = Some(measured);
        critique.feedback.items = items;
        ended
    }
}
