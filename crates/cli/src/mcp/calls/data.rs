//! Data tools, whose commands here are small scripts.

use std::{process::Command, sync::Arc};

use sanic_core::data_tools::{DataTool, parse_block};
use sanic_runner::outputs::Outputs;
use sanic_store::DataCall;

use super::*;
use crate::mcp::access::data::MAX_DATA_CALLS;

impl World {
    /// A data tool `log` that runs `script`, which gets its `text`, with `more`
    /// in its table.
    fn tool(&self, script: &str, more: &str) -> Arc<DataTool> {
        let path = self.dir.path().join("log.sh");
        // Another process writes it, and not in place: a program that anything
        // still has open for writing, such as one that another test starts just
        // then, can't be run.
        let write = "printf '#!/bin/sh\\n%s\\n' \"$2\" > \"$1.new\" && chmod 755 \"$1.new\" && \
                     mv \"$1.new\" \"$1\"";
        let mut writing = Command::new("sh");
        writing.args(["-c", write, "sh"]).arg(&path).arg(script);
        assert!(writing.status().unwrap().success());
        let block = format!(
            "[data_tools.log]\ndescription = \"d\"\ncommand = [\"./log.sh\", \"--grep={{text}}\"]\n\
             env = {{ API_TOKEN = \"ring-ring\" }}\n{more}\n\
             [data_tools.log.args]\ntext = {{ type = \"string\" }}"
        );
        parse_block(&block, self.dir.path()).unwrap().remove(0)
    }

    /// Starts the run over with that tool, and with other repositories or not.
    pub(super) async fn grant_data(&self, script: &str, repositories: bool, lifted: bool) {
        let tool = self.tool(script, "");
        let _ = self.grant_tool(tool, repositories, lifted).await;
    }

    async fn grant_tool(
        &self,
        tool: Arc<DataTool>,
        repositories: bool,
        lifted: bool,
    ) -> sanic_runner::review::AgentTools {
        let terms = Terms {
            key: queued(0).request.key,
            repositories,
            data_tools: vec![tool],
            reach: reach(),
            private_from_public: lifted,
            trusted_bases: vec![],
            references: vec![],
            dependency_source: DependencySource::Never,
            git_url: self.dir.path().join("github").display().to_string(),
            head_sha: "h1".into(),
            base_sha: "b1".into(),
            timeout: Duration::from_mins(1),
        };
        let tools = self.access.grant(self.run, terms, &[]).await.unwrap();
        assert_eq!((tools.repositories, tools.data.len()), (repositories, 1));
        tools
    }

    pub(super) async fn log(&self, text: &str) -> Result<Value, Refusal> {
        self.ask("log", json!({ "text": text })).await
    }

    pub(super) fn data_calls(&self) -> Vec<DataCall> {
        let store = self.store.lock().unwrap();
        store.run_data_calls(self.run).unwrap()
    }

    fn data_errors(&self) -> Vec<Option<String>> {
        self.data_calls().into_iter().map(|c| c.error).collect()
    }
}

#[tokio::test]
async fn a_data_tool_answers_with_what_its_command_says() {
    let w = World::new(Visibility::Private).await;
    w.grant_data("printf '%s %s' \"$1\" \"$API_TOKEN\"", true, false)
        .await;
    let hostile = "'; $(id) \"";
    let answer = w.log(hostile).await.unwrap();
    assert_eq!(answer["output"], format!("--grep={hostile} [masked]"));
    assert!(answer["note"].as_str().unwrap().contains("data"));
    assert!(answer["cut"].is_null());
    let [call] = &w.data_calls()[..] else {
        panic!("not on record");
    };
    assert_eq!((&*call.tool, call.chat, &call.error), ("log", None, &None));
    assert_eq!(call.arguments, json!({ "text": hostile }).to_string());
}

#[tokio::test]
async fn only_a_private_prs_agent_gets_data_whatever_else_is_lifted() {
    for lifted in [false, true] {
        let w = World::new(Visibility::Private).await;
        w.grant_data("echo ran >> ran; echo out", true, lifted)
            .await;
        w.log("x").await.unwrap();
        // It was made public while it's reviewed.
        w.github.is("org/repo", "org/repo", Visibility::Public);
        assert_eq!(w.log("x").await.unwrap_err().code, "public_pr");
        w.github.fails(1);
        assert_eq!(w.log("x").await.unwrap_err().code, "github_unavailable");
        w.github.repos.lock().unwrap().clear();
        assert_eq!(w.log("x").await.unwrap_err().code, "public_pr");
        w.github.is("org/repo", "org/repo", Visibility::Private);
        w.log("x").await.unwrap();
        let ran = std::fs::read_to_string(w.dir.path().join("ran")).unwrap();
        assert_eq!(ran.lines().count(), 2, "lifted: {lifted}");
    }
}

#[tokio::test]
async fn a_run_has_the_tools_its_profile_does_and_no_others() {
    let w = World::new(Visibility::Private).await;
    // Without a data tool of the name.
    assert_eq!(w.log("x").await.unwrap_err().code, "invalid_request");
    w.push("org/lib", "rings");
    w.github.is("org/lib", "org/lib", Visibility::Private);
    w.grant_data("echo out", false, false).await;
    assert_eq!(w.code("org/lib").await, "not_configured");
    let search = w.search(json!({ "query": "rings" })).await;
    assert_eq!(search.unwrap_err().code, "not_configured");
    w.log("x").await.unwrap();
    w.access.end(w.run).await;
    assert_eq!(w.log("x").await.unwrap_err().code, "run_over");
}

#[tokio::test]
async fn what_goes_wrong_is_told_and_on_record_without_the_output() {
    let w = World::new(Visibility::Private).await;
    w.grant_data("echo half; echo \"no $API_TOKEN\" >&2; exit 3", true, false)
        .await;
    let failed = w.log("x").await.unwrap_err();
    assert_eq!(failed.code, "command_failed");
    assert!(failed.message.contains("no [masked]"), "{failed:?}");
    assert!(!failed.message.contains("half"));
    for bad in [
        json!({}),
        json!({ "text": "a\0" }),
        json!({ "text": 1 }),
        json!([]),
    ] {
        let refused = w.ask("log", bad).await.unwrap_err();
        assert_eq!(refused.code, "invalid_arguments");
    }
    std::fs::remove_file(w.dir.path().join("log.sh")).unwrap();
    let gone = w.log("x").await.unwrap_err();
    assert_eq!(gone.code, "tool_unavailable");
    assert!(!gone.message.contains("log.sh"), "{gone:?}");
    let errors: Vec<_> = w.data_errors().into_iter().flatten().collect();
    assert_eq!(errors[0], "command_failed: exit status: 3");
    assert_eq!(errors.last().unwrap(), "tool_unavailable");
}

/// The answer is JSON twice over by then, where each quote takes more.
#[tokio::test]
async fn an_endless_output_is_cut_to_what_an_answer_holds() {
    let w = World::new(Visibility::Private).await;
    w.grant_data("yes '\"\\\"'", true, false).await;
    let answer = w.log("x").await.unwrap();
    assert!(answer["cut"].is_string());
    assert!(answer["output"].as_str().unwrap().len() > 10_000);
}

#[tokio::test]
async fn calls_are_limited_and_refused_ones_count() {
    let w = World::new(Visibility::Private).await;
    w.grant_data("echo out", true, false).await;
    for n in 0..MAX_DATA_CALLS {
        let asked = if n % 2 == 0 {
            json!({})
        } else {
            json!({ "text": "x" })
        };
        assert_eq!(w.ask("log", asked).await.is_ok(), n % 2 == 1);
    }
    // The first of the rest is on record, and none after it, so they can't take
    // the place of the others there.
    for _ in 0..3 {
        assert_eq!(w.log("x").await.unwrap_err().code, "limit_reached");
    }
    let past = |error: &Option<String>| error.as_deref() == Some("limit_reached");
    let errors = w.data_errors();
    assert_eq!(errors.len(), MAX_DATA_CALLS as usize + 1);
    assert_eq!(errors.iter().filter(|error| past(error)).count(), 1);
}

#[tokio::test]
async fn a_command_ends_with_its_call_and_its_run() {
    let w = World::new(Visibility::Private).await;
    let pid = w.dir.path().join("pid");
    let script = "sleep 300 & echo $! > pid.new; mv pid.new pid; wait";
    let started = async || {
        while !pid.exists() {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        let id = std::fs::read_to_string(&pid).unwrap();
        std::fs::remove_file(&pid).unwrap();
        id.trim().to_owned()
    };
    let gone = async |id: String| {
        for _ in 0..250 {
            let alive = Command::new("kill").args(["-0", &id]).output().unwrap();
            if !alive.status.success() {
                return true;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        false
    };
    w.grant_data(script, true, false).await;
    // Claude Code cancels a call by closing its connection.
    let id = tokio::select! {
        answer = w.log("x") => panic!("{answer:?}"),
        id = started() => id,
    };
    assert!(gone(id).await);
    assert_eq!(w.data_errors(), [Some("cut_short".to_owned())]);

    let (answer, id) = tokio::join!(w.log("x"), async {
        let id = started().await;
        w.access.end(w.run).await;
        id
    });
    assert_eq!(answer.unwrap_err().code, "run_over");
    assert!(gone(id).await);
}

/// A chat's bridge is still there then, so nothing else would end it.
#[test]
fn stopping_serve_ends_a_command_whose_caller_goes_on() {
    use std::io::Write as _;

    /// Those of which process a command is.
    fn notes(w: &World) -> usize {
        let kept = std::fs::read_dir(w.data.join(format!("tool-outputs/{}", w.run)));
        let paths = kept.into_iter().flatten().flatten().map(|file| file.path());
        paths
            .filter(|path| path.extension().is_some_and(|ext| ext == "pid"))
            .count()
    }

    let runtime = tokio::runtime::Runtime::new().unwrap();
    let (w, _caller, id) = runtime.block_on(async {
        let w = World::new(Visibility::Private).await;
        w.grant_data(
            "sleep 300 & echo $! > pid.new; mv pid.new pid; wait",
            true,
            false,
        )
        .await;
        let path = socket_dir(&w.data).join(SOCKET);
        let mut caller = std::os::unix::net::UnixStream::connect(path).unwrap();
        let request = json!({
            "protocol": crate::mcp::PROTOCOL, "caller": w.caller(),
            "tool": "log", "arguments": { "text": "x" }
        });
        writeln!(caller, "{request}").unwrap();
        let pid = w.dir.path().join("pid");
        while !pid.exists() || notes(&w) == 0 {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        (w, caller, std::fs::read_to_string(pid).unwrap())
    });
    drop(runtime);
    let gone = (0..250).any(|_| {
        std::thread::sleep(Duration::from_millis(20));
        let alive = Command::new("kill").args(["-0", id.trim()]).output();
        !alive.unwrap().status.success()
    });
    assert!(gone);
    // So the next `serve` has nothing to end.
    assert_eq!(notes(&w), 0);
    drop(w);
}

/// So that each doesn't open a login of its own.
#[tokio::test]
async fn calls_of_one_tool_run_one_at_a_time_and_waiting_isnt_timed() {
    let w = World::new(Visibility::Private).await;
    let script = "mkdir running || exit 1; sleep 0.7; rmdir running; echo out";
    let tool = w.tool(script, "timeout_secs = 1");
    let tools = w.grant_tool(tool, true, false).await;
    let (one, two, three) = tokio::join!(w.log("1"), w.log("2"), w.log("3"));
    for answer in [one, two, three] {
        assert_eq!(answer.unwrap()["output"], "out\n");
    }
    // Nor does the review's own time run meanwhile.
    let waited = tools.waits.total();
    assert!(waited >= Duration::from_millis(1200), "{waited:?}");
    w.log("4").await.unwrap();
    assert!(tools.waits.total() < waited + Duration::from_millis(500));
}

#[tokio::test]
async fn a_call_waits_as_long_as_its_tool_may_take_and_no_longer() {
    let w = World::new(Visibility::Private).await;
    let tool = w.tool("sleep 300", "timeout_secs = 1");
    w.grant_tool(tool, true, false).await;
    let log = async || w.log("x").await.unwrap_err().code;
    let codes: [_; 6] = tokio::join!(log(), log(), log(), log(), log(), log()).into();
    // One behind another that takes all of its time still gets its turn.
    let count = |code| codes.iter().filter(|had| **had == code).count();
    assert!(count("timed_out") >= 2, "{codes:?}");
    assert!(count("busy") >= 1, "{codes:?}");
    assert_eq!(count("timed_out") + count("busy"), codes.len());
}

#[tokio::test]
async fn an_agent_whose_call_waits_for_a_login_is_told_so_and_nothing_of_it() {
    let w = World::new(Visibility::Private).await;
    let script = "printf 'Log in at https://sso.example/?code=RING' >&2; sleep 300";
    w.grant_tool(w.tool(script, "timeout_secs = 1"), true, false)
        .await;
    let late = w.log("x").await.unwrap_err();
    assert_eq!(late.code, "timed_out");
    assert!(late.message.contains("the user to log in"), "{late:?}");
    // Nor anything else of what it said: some logins have a code to type.
    for said in ["Log in at", "sso.example", "RING"] {
        assert!(!late.message.contains(said), "{late:?}");
    }
    assert_eq!(w.data_errors(), [Some("timed_out: 1 seconds".to_owned())]);
}

/// Which is when a login's URL is of use.
#[tokio::test]
async fn what_a_command_says_is_kept_for_the_user_while_it_runs() {
    let w = World::new(Visibility::Private).await;
    let outputs = Outputs::in_data_dir(&w.data);
    let told = "no $API_TOKEN yet, log in at https://sso.example/?code=RING";
    let script = format!("printf \"{told}\" >&2; until [ -e go ]; do sleep 0.02; done; exit 1");
    w.grant_data(&script, true, false).await;
    let told = told.replace("$API_TOKEN", "[masked]");
    let seen = async {
        let (going, said) = loop {
            if let [going] = &outputs.going()[..]
                && let Some(said) = outputs.read(w.run, going.call).unwrap()
                && !said.is_empty()
            {
                break (going.clone(), said);
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        };
        assert_eq!(said.stderr.text, told);
        assert_eq!((going.run, &*going.tool), (w.run, "log"));
        assert_eq!(going.key, queued(0).request.key);
        assert!(going.stage.running().is_some());
        std::fs::write(w.dir.path().join("go"), "").unwrap();
        going.call
    };
    let (answer, call) = tokio::join!(w.log("x"), seen);
    assert!(!answer.unwrap_err().message.contains("sso.example"));
    assert!(outputs.going().is_empty());
    let kept = outputs.read(w.run, call).unwrap().unwrap();
    assert_eq!(kept.stderr.text, told);
}
