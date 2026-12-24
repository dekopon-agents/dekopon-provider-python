//! `run_all` against the real shell. The testkit answers a child script with fixed output, so the
//! joined script runs here first, and what the shell printed is then the testkit's answer.
use std::{
    collections::BTreeMap,
    sync::{Arc, Condvar, LazyLock, Mutex},
    time::{Duration, Instant},
};

use dekopon_process::{
    CallBudget, CancelSignal, ExitCode, JobId, JobOutcome, JobSummary, Limits, ShellThreads,
    TreeContext,
};
use dekopon_provider_sdk::{CommandRunOutcome, provider::command};
use dekopon_provider_sdk_testkit::{ChildInput, ChildScript, Harness, Native};
use dekopon_shell::{
    CapabilityInvoker, ChildOutcome, Interpreter, JobControl, JobRefusal, JobResult, JobSeed,
    JobWait, Kept, RunCall, RunResult, Streams, render_command,
};
use serde_json::{Value, json};

use super::side_by_side::{joined, would_not_parse};
use crate::limits::{SCRIPT_BYTES, STDOUT_BYTES};

const PATIENCE: Duration = Duration::from_secs(20);

#[derive(Default)]
struct Seen {
    started: usize,
    /// The words of `last` and `hold` that have ended, in that order.
    ended: Vec<String>,
    results: BTreeMap<JobId, Option<Arc<JobResult>>>,
}

/// A shell with `slots` background slots, each job on a thread of its own.
#[derive(Clone)]
struct Shell {
    slots: usize,
    stop: CancelSignal,
    seen: Arc<(Mutex<Seen>, Condvar)>,
}

impl Shell {
    fn new(slots: usize) -> Self {
        Self {
            slots,
            stop: CancelSignal::never(),
            seen: Arc::default(),
        }
    }

    fn interpreter() -> Interpreter {
        Interpreter::new(Limits::default(), threads())
    }

    fn update<R>(&self, change: impl FnOnce(&mut Seen) -> R) -> R {
        let changed = change(&mut self.seen.0.lock().unwrap());
        self.seen.1.notify_all();
        changed
    }

    /// Whether `ready` came true before `stop` did or patience ran out.
    fn until(&self, ready: impl Fn(&Seen) -> bool, stop: impl Fn() -> bool) -> bool {
        let deadline = Instant::now() + PATIENCE;
        let mut seen = self.seen.0.lock().unwrap();
        while !ready(&seen) {
            if stop() || Instant::now() > deadline {
                return false;
            }
            seen = self
                .seen
                .1
                .wait_timeout(seen, Duration::from_millis(5))
                .unwrap()
                .0;
        }
        true
    }

    /// A budget of its own, as the script has and as each job has.
    fn tree(&self, calls: CallBudget) -> TreeContext {
        TreeContext::new(Limits::default(), calls, threads()).with_cancel(vec![self.stop.clone()])
    }

    fn child(&self, script: &str) -> ChildOutcome {
        Self::interpreter().run_child(script, None, self, &self.tree(CallBudget::new(32)))
    }

    /// `run_all(scripts)` as Python sees it, with this shell running the joined script and, if
    /// that will not parse, each script after it.
    fn run_all(&self, scripts: &[&str]) -> Value {
        let script = joined(scripts).unwrap();
        let ran = |script: &str| answer(script, self.child(script));
        let mut children = vec![ran(&script)];
        if would_not_parse(children[0].status, &children[0].stdout) {
            children.extend(scripts.iter().map(|script| ran(script)));
        }
        python(scripts, children)
    }
}

fn threads() -> ShellThreads {
    static RUNTIME: LazyLock<tokio::runtime::Runtime> =
        LazyLock::new(|| tokio::runtime::Runtime::new().unwrap());
    ShellThreads::new(64, RUNTIME.handle().clone())
}

fn answer(script: &str, child: ChildOutcome) -> ChildScript {
    ChildScript {
        script: script.to_owned(),
        status: child.exit_code.get(),
        stdout: child.output,
        ..ChildScript::default()
    }
}

/// Prints `[returncode, stdout, stderr, truncated]` of each result, with long output as its length.
fn program(scripts: &[&str]) -> Value {
    let body = format!(
        "import json, dekopon_subshell as s
def text(t): return t if len(t) < 2000 else len(t)
print(json.dumps([[r.returncode, text(r.stdout), r.stderr, r.truncated] for r in s.run_all({})]))",
        json!(scripts)
    );
    json!({"script": body})
}

fn python(scripts: &[&str], children: impl IntoIterator<Item = ChildScript>) -> Value {
    serde_json::from_slice(&native(program(scripts), children)).unwrap()
}

fn native(program: Value, children: impl IntoIterator<Item = ChildScript>) -> Vec<u8> {
    let native = children
        .into_iter()
        .fold(Native::<crate::PythonProvider>::new(), Native::child);
    std::thread::Builder::new()
        .stack_size(32 * 1024 * 1024)
        .spawn(move || {
            let output = native.call("python.eval", &program.to_string());
            assert_eq!(output.status, 0, "{}", output.stderr);
            assert!(
                native
                    .children()
                    .iter()
                    .all(|child| child.stdin == ChildInput::None)
            );
            output.stdout
        })
        .unwrap()
        .join()
        .unwrap()
}

impl CapabilityInvoker for Shell {
    fn granted(&self) -> Vec<String> {
        Vec::new()
    }

    fn job_control(&self) -> Option<&dyn JobControl> {
        // Without control the shell runs every job in the foreground, as it does with no slots.
        (self.slots > 0).then_some(self)
    }

    fn command_words(&self) -> Vec<String> {
        ["meet", "after", "hold", "big"].map(str::to_owned).to_vec()
    }

    fn run(&self, call: RunCall, streams: Streams, tree: &TreeContext) -> RunResult {
        let words: Vec<String> = call.argv.iter().map(ToString::to_string).collect();
        let number = || words[0].parse::<usize>().unwrap();
        let cancelled = || tree.is_cancelled();
        let (met, text) = match call.word.as_str() {
            // Ends once this many have started.
            "meet" => {
                self.update(|seen| seen.started += 1);
                (
                    self.until(|seen| seen.started >= number(), cancelled),
                    format!("met {}\n", words[1]),
                )
            }
            // Ends once this many others have ended.
            "after" => {
                let met = self.until(|seen| seen.ended.len() >= number(), cancelled);
                self.update(|seen| seen.ended.push(words[1].clone()));
                (met, format!("{}\n", words[1]))
            }
            // Ends only when it is stopped.
            "hold" => {
                self.update(|seen| seen.started += 1);
                self.until(|_| false, cancelled);
                self.update(|seen| seen.ended.push(words[0].clone()));
                (false, "stopped\n".to_owned())
            }
            "big" => (true, "x".repeat(number())),
            _ => return dekopon_shell::render_run(call, None, streams),
        };
        render_command(streams, &text, String::new(), u8::from(!met))
    }

    fn invoke(
        &self,
        _: dekopon_shell::CommandProposal,
        _: Streams,
        _: &TreeContext,
    ) -> dekopon_shell::CapabilityCallResult {
        dekopon_shell::CapabilityCallResult::NotFound
    }
}

impl JobControl for Shell {
    fn start(&self, seed: JobSeed) -> Result<JobId, JobRefusal> {
        let id = self.update(|seen| {
            let running = seen.results.values().filter(|done| done.is_none()).count();
            if running >= self.slots {
                return Err(JobRefusal::Full {
                    maximum: self.slots,
                });
            }
            let id = JobId::new(seen.results.len() as u64 + 1);
            seen.results.insert(id, None);
            Ok(id)
        })?;
        let shell = self.clone();
        std::thread::spawn(move || {
            let tree = shell.tree(seed.tree().calls().clone());
            let completion = seed.completion.clone();
            let ran = Self::interpreter().run_seed(seed, &shell, &tree);
            let result = Arc::new(JobResult {
                outcome: if ran.exit_code == ExitCode::SUCCESS {
                    JobOutcome::Succeeded
                } else {
                    JobOutcome::Failed
                },
                exit: ran.exit_code,
                output: ran.output.settle_job(|_| Kept::Nowhere),
                assets: Vec::new(),
                asset_errors: Vec::new(),
            });
            completion.publish(&result);
            shell.update(|seen| seen.results.insert(id, Some(result)));
        });
        Ok(id)
    }

    fn file(&self, _: Arc<str>, _: Instant, result: Arc<JobResult>) -> Result<JobId, JobRefusal> {
        Ok(self.update(|seen| {
            let id = JobId::new(seen.results.len() as u64 + 1);
            seen.results.insert(id, Some(result));
            id
        }))
    }

    fn list(&self) -> Vec<JobSummary> {
        Vec::new()
    }

    fn wait(
        &self,
        ids: &[JobId],
        keep_waiting: &dyn Fn() -> bool,
    ) -> Vec<Result<JobWait, JobRefusal>> {
        ids.iter()
            .map(|id| {
                let ended = |seen: &Seen| seen.results.get(id).cloned().flatten();
                Ok(
                    if self.until(|seen| ended(seen).is_some(), || !keep_waiting()) {
                        JobWait::Exited(self.update(|seen| ended(seen).unwrap()))
                    } else {
                        JobWait::Interrupted
                    },
                )
            })
            .collect()
    }

    fn kill(&self, id: JobId) -> Result<(), JobRefusal> {
        Err(JobRefusal::NotYours(id))
    }
}

#[test]
fn three_that_wait_for_each_other_all_finish() {
    let shell = Shell::new(6);
    assert_eq!(
        shell.run_all(&["meet 3 a", "meet 3 b", "meet 3 c"]),
        json!([
            [0, "met a\n", "", false],
            [0, "met b\n", "", false],
            [0, "met c\n", "", false]
        ])
    );
}

#[test]
fn results_keep_the_order_asked_when_the_scripts_end_in_reverse() {
    let shell = Shell::new(6);
    let big = format!("after 1 b >/dev/null; big {}", STDOUT_BYTES + 1000);
    assert_eq!(
        shell.run_all(&["after 2 a; exit 3", &big, "after 0 c"]),
        json!([
            [3, "a\n", "", false],
            [0, STDOUT_BYTES - "a\nc\n".len(), "", true],
            [0, "c\n", "", false]
        ])
    );
    assert_eq!(shell.seen.0.lock().unwrap().ended, ["c", "b", "a"]);
}

#[test]
fn each_script_keeps_its_own_result_with_many_slots_with_one_and_with_none() {
    let big = format!("big {}", STDOUT_BYTES + 1000);
    let scripts = [
        "echo one; exit 3",
        &big,
        "",
        "# only a comment",
        "printf 'no newline'",
        "echo out; echo err >&2; false",
        // Looks like the joined script's own lines.
        "printf '3 0 0 0\\n3 0 1 0\\n'",
        "nosuchword",
        "cat <<'X'\n$HOME `x`\nX",
        "set -e; false; echo never",
        "echo $((1/0))",
    ];
    let small = [
        "one\n",
        "no newline",
        "out\nerr\n",
        "3 0 0 0\n3 0 1 0\n",
        "dekopon-shell: nosuchword: command not found\n",
        "$HOME `x`\n",
        // As with "no newline", `run_all` ends this line.
        "dekopon-shell: command failed with status 1 and `set -e` is on",
        "dekopon-shell: arithmetic division by zero\n",
    ];
    let room = STDOUT_BYTES - small.map(str::len).iter().sum::<usize>();
    let expected = json!([
        [3, small[0], "", false],
        [0, room, "", true],
        [0, "", "", false],
        [0, "", "", false],
        [0, "no newline\n", "", false],
        [1, small[2], "", false],
        [0, small[3], "", false],
        [127, small[4], "", false],
        [0, small[5], "", false],
        [1, format!("{}\n", small[6]), "", false],
        [1, small[7], "", false]
    ]);
    std::thread::scope(|scope| {
        for slots in [6, 1, 0] {
            let (scripts, expected) = (&scripts, &expected);
            scope.spawn(move || {
                assert_eq!(
                    Shell::new(slots).run_all(scripts),
                    *expected,
                    "{slots} slots"
                );
            });
        }
    });
}

#[test]
fn a_script_that_does_not_parse_fails_alone() {
    let big = format!("big {}", STDOUT_BYTES + 1000);
    for slots in [6, 0] {
        let ran = Shell::new(slots).run_all(&["echo a; exit 3", "echo 'b", &big, "echo c"]);
        let error = ran[1][1].as_str().unwrap();
        assert!(error.starts_with("dekopon-shell: syntax error:"), "{error}");
        assert_eq!(
            ran,
            json!([
                [3, "a\n", "", false],
                [2, error, "", false],
                [0, STDOUT_BYTES, "", true],
                [0, "c\n", "", false]
            ])
        );
    }
}

#[test]
fn a_job_the_shell_ends_early_says_why_and_leaves_the_others_whole() {
    let ran = Shell::new(6).run_all(&["echo a; while true; do true; done", "echo b"]);
    let error = ran[0][1].as_str().unwrap();
    assert!(
        error.starts_with("a\ndekopon-shell: step budget exhausted"),
        "{error}"
    );
    assert_eq!(ran, json!([[2, error, "", false], [0, "b\n", "", false]]));
}

#[test]
fn a_stop_ends_every_script() {
    let scripts = ["hold a", "hold b", "hold c"];
    let script = joined(&scripts).unwrap();
    for (slots, started) in [(6, 3), (0, 1)] {
        let (handle, stop) = CancelSignal::pair();
        let shell = Shell {
            stop,
            ..Shell::new(slots)
        };
        std::thread::scope(|scope| {
            let child = scope.spawn(|| shell.child(&script));
            assert!(shell.until(|seen| seen.started == started, || false));
            handle.cancel();
            let child = child.join().unwrap();
            assert_ne!(child.exit_code, ExitCode::SUCCESS);
        });
        assert!(shell.until(|seen| seen.ended.len() == started, || false));
        assert_eq!(
            shell.update(|seen| seen.started),
            started,
            "one started late"
        );
    }
}

#[test]
fn a_shell_that_stops_early_fails_the_scripts_it_had_not_reported() {
    let scripts = ["echo a", "echo b", "echo c"];
    let script = joined(&scripts).unwrap();
    let why = "run_all: the shell stopped before this script's result came back. It may have run; stdout is the shell's last output.\n";
    let spent = "dekopon-shell: the turn's capability-call budget of 2 is spent\n";
    for (status, stdout, expected) in [
        // The same status as a script that does not parse, and nothing is run a second time.
        (
            2,
            spent.to_owned(),
            json!([
                [2, spent, why, false],
                [2, spent, why, false],
                [2, spent, why, false]
            ]),
        ),
        (
            0,
            format!("2 0 1 0\nb\n{spent}"),
            json!([
                [1, spent, why, false],
                [0, "b\n", "", false],
                [1, spent, why, false]
            ]),
        ),
        // What the shell says when it ends one job follows what that job wrote.
        (
            0,
            "2 5 2 124\nc\nlate\n2 0 0 0\na\n0 0 1 0\n".to_owned(),
            json!([
                [0, "a\n", "", false],
                [0, "", "", false],
                [124, "c\nlate\n", "", false]
            ]),
        ),
    ] {
        let child = ChildScript {
            script: script.clone(),
            status,
            stdout: stdout.into_bytes(),
            ..ChildScript::default()
        };
        assert_eq!(python(&scripts, [child]), expected);
    }
}

#[test]
fn replaced_bytes_are_reported_for_their_own_script_and_a_cut_character_is_not() {
    let scripts = ["echo a", "echo b", "echo c"];
    // Three bytes a character, so the cut does not fall on a character's edge.
    let long = "€".repeat(STDOUT_BYTES / 3 + 1).into_bytes();
    let (raw, left) = (b"\xff\n", STDOUT_BYTES - 2);
    let mut stdout = [&b"2 0 1 0\n"[..], raw].concat();
    stdout.extend(format!("{} 4 0 0\n", long.len()).bytes());
    stdout.extend(&long[..left + 1]);
    stdout.extend(b"end\n");
    stdout.extend(format!("{} 0 2 0\nx", long.len()).bytes());
    let child = ChildScript {
        script: joined(&scripts).unwrap(),
        stdout,
        ..ChildScript::default()
    };
    assert_eq!(
        python(&scripts, [child]),
        json!([
            [0, left / 3, "", true],
            [0, "\u{fffd}\n", super::REPLACED, false],
            [0, "", "", true]
        ])
    );
}

#[test]
fn scripts_too_long_or_too_many_to_join_run_one_at_a_time() {
    let long = format!("echo {}", "x".repeat(SCRIPT_BYTES / 2));
    for (scripts, python) in [
        (vec![&long[..]; 2], "['echo ' + 'x' * 32768] * 2"),
        (vec!["true"; 257], "['true'] * 257"),
        (vec!["true"], "(script for script in ['true'])"),
        (vec![], "[]"),
    ] {
        assert_eq!(joined(&scripts), None, "{python}");
        let children = scripts.iter().map(|script| ChildScript {
            script: (*script).to_owned(),
            ..ChildScript::default()
        });
        let body = format!("import dekopon_subshell as s\nprint(len(s.run_all({python})))");
        let printed = native(json!({"script": body}), children);
        assert_eq!(printed, format!("{}\n", scripts.len()).into_bytes());
    }
}

#[test]
fn the_component_reads_a_full_answer_as_the_native_build_does() {
    let component = std::env::var_os("DEKOPON_PROVIDER_COMPONENT")
        .expect("DEKOPON_PROVIDER_COMPONENT must point at freshly built component");
    let big = format!("big {}", STDOUT_BYTES + 1000);
    let scripts = ["echo a", &big, "exit 3"];
    let script = joined(&scripts).unwrap();
    let child = Shell::new(6).child(&script);
    let child = answer(&script, child);
    let real = Harness::<crate::PythonProvider>::get(std::path::PathBuf::from(component))
        .child(child.clone())
        .call("python.eval", program(&scripts))
        .unwrap();
    assert_eq!(real.status, 0, "{}", real.stderr);
    let real: Value = serde_json::from_slice(&real.stdout).unwrap();
    assert_eq!(real, python(&scripts, [child]));
    assert_eq!(real[1], json!([0, STDOUT_BYTES - 2, "", true]));
}

#[test]
fn the_example_in_help_runs() {
    let CommandRunOutcome::Rendered { stdout: help, .. } =
        command::<crate::PythonProvider>(&["--help".to_owned()], false)
    else {
        panic!("help is rendered")
    };
    let example: Vec<&str> = help
        .lines()
        .skip_while(|line| *line != "  import json, dekopon_subshell")
        .map_while(|line| line.strip_prefix("  "))
        .collect();
    let script = joined(&["fs cat a.json", "fs cat b.json"]).unwrap();
    let printed = native(
        json!({"script": example.join("\n")}),
        [ChildScript {
            script,
            stdout: b"8 0 0 0\n[1,2,3]\n12 0 1 1\nno such file".to_vec(),
            ..ChildScript::default()
        }],
    );
    assert_eq!(String::from_utf8(printed).unwrap(), "3\nno such file\n\n");
}
