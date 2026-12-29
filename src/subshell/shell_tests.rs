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
use dekopon_provider_sdk_testkit::{ChildInput, ChildScript, Harness, Native, Run};
use dekopon_shell::{
    CapabilityInvoker, Interpreter, JobControl, JobRefusal, JobResult, JobRoom, JobSeed, JobWait,
    Kept, RunCall, RunResult, Streams, render_command,
};
use serde_json::{Value, json};

use super::{Child, REPLACED, side_by_side::gather};
use crate::limits::{SCRIPT_BYTES, STDOUT_BYTES};

const PATIENCE: Duration = Duration::from_secs(20);

#[derive(Default)]
struct Seen {
    started: usize,
    /// The words of `last` and `hold` that have ended, in that order.
    ended: Vec<String>,
    results: BTreeMap<JobId, Option<Arc<JobResult>>>,
}

impl Seen {
    fn running(&self) -> usize {
        self.results.values().filter(|done| done.is_none()).count()
    }
}

/// A shell with `slots` background slots, each job on a thread of its own.
#[derive(Clone)]
struct Shell {
    slots: usize,
    /// What is left of the turn, for every script and every job together.
    calls: CallBudget,
    stop: CancelSignal,
    seen: Arc<(Mutex<Seen>, Condvar)>,
}

impl Shell {
    fn new(slots: usize) -> Self {
        Self {
            slots,
            calls: CallBudget::new(1000),
            stop: CancelSignal::never(),
            seen: Arc::default(),
        }
    }

    /// A busy machine must not end a script before the limit that its test is about.
    fn limits() -> Limits {
        Limits {
            timeout: 10 * PATIENCE,
            ..Limits::default()
        }
    }

    fn interpreter() -> Interpreter {
        Interpreter::new(Self::limits(), threads())
    }

    fn update<R>(&self, change: impl FnOnce(&mut Seen) -> R) -> R {
        let changed = change(&mut self.seen.0.lock().unwrap());
        self.seen.1.notify_all();
        changed
    }

    /// Whether `ready` came true before `stop` did or patience ran out.
    fn until(&self, ready: impl Fn(&Seen) -> bool, stop: impl Fn() -> bool) -> bool {
        let deadline = Instant::now() + PATIENCE;
        self.unless(ready, || stop() || Instant::now() > deadline)
    }

    /// Whether `ready` came true before `stop` did.
    fn unless(&self, ready: impl Fn(&Seen) -> bool, stop: impl Fn() -> bool) -> bool {
        let mut seen = self.seen.0.lock().unwrap();
        while !ready(&seen) {
            if stop() {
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

    fn with_calls(slots: usize, calls: u32) -> Self {
        Self {
            calls: CallBudget::new(calls),
            ..Self::new(slots)
        }
    }

    /// Limits of its own, as each script has and as each job has.
    fn tree(&self) -> TreeContext {
        TreeContext::new(Self::limits(), self.calls.clone(), threads())
            .with_cancel(vec![self.stop.clone()])
    }

    fn child(&self, script: &str) -> ChildScript {
        let mut child = Self::interpreter().run_child(script, None, self, &self.tree());
        // As the host does.
        if child.output.last().is_some_and(|last| *last != b'\n') {
            child.output.push(b'\n');
        }
        ChildScript {
            script: script.to_owned(),
            status: child.exit_code.get(),
            stdout: child.output,
            stderr: child.stderr,
            ..ChildScript::default()
        }
    }

    /// Every child that `run_all(scripts)` runs, in order.
    fn children(&self, scripts: &[&str]) -> Vec<ChildScript> {
        children(scripts, |script| self.child(script))
    }

    /// `run_all(scripts)` as Python sees it, with this shell running its children.
    fn run_all(&self, scripts: &[&str]) -> Value {
        python(scripts, self.children(scripts))
    }
}

fn children(scripts: &[&str], mut run: impl FnMut(&str) -> ChildScript) -> Vec<ChildScript> {
    let mut children = Vec::new();
    gather(scripts, |script, limit| {
        let child = run(script);
        let kept = child.stdout.len().min(limit + 1);
        let answer = Child {
            status: child.status,
            stdout: child.stdout[..kept].to_vec(),
            stderr: child.stderr.clone(),
        };
        children.push(child);
        Ok(answer)
    })
    .unwrap();
    children
}

fn threads() -> ShellThreads {
    static RUNTIME: LazyLock<tokio::runtime::Runtime> = LazyLock::new(|| {
        let tests = std::env::current_exe().unwrap();
        let worker = tests
            .ancestors()
            .find(|dir| dir.ends_with("build"))
            .expect("Cargo test build directory")
            .with_file_name("examples")
            .join("script-process");
        assert!(worker.exists(), "run cargo build --example script-process");
        dekopon_shell::set_worker_executable(worker).unwrap();
        tokio::runtime::Runtime::new().unwrap()
    });
    ShellThreads::new(64, RUNTIME.handle().clone())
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
        ["meet", "after", "hold", "big", "fs"]
            .map(str::to_owned)
            .to_vec()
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
            "fs" => {
                assert_eq!(words, ["put", "NAME"]);
                let input =
                    std::fs::File::from(streams.stdin.as_ref().unwrap().try_clone().unwrap());
                (true, std::io::read_to_string(input).unwrap())
            }
            _ => return dekopon_shell::render_run(call, None, streams),
        };
        match render_command(streams, &text, String::new(), u8::from(!met)) {
            // The shell gives back the call of a command that only returned text.
            RunResult::Returned(result) => RunResult::Uncertain(result),
            result => result,
        }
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
            if seen.running() >= self.slots {
                return Err(JobRefusal::Full {
                    maximum: self.slots,
                });
            }
            let id = JobId::new(seen.results.len() as u64 + 1);
            seen.results.insert(id, None);
            Ok(id)
        })?;
        let shell = self.clone();
        let tree = self.tree();
        let started = Self::interpreter()
            .start_seed(seed, &tree)
            .inspect_err(|_| {
                self.update(|seen| seen.results.remove(&id));
            })?;
        std::thread::spawn(move || {
            let completion = started.seed().completion.clone();
            let ran = started.run(&shell, &tree);
            let result = Arc::new(JobResult {
                failed_commands: ran.failed_commands.continued,
                subagents: Vec::new(),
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

    fn room(&self, tree: &TreeContext) -> JobRoom {
        let running = self.update(|seen| seen.running());
        JobRoom {
            helpers: String::new(),
            free: self.slots - running,
            maximum: self.slots,
            runtime: tree.remaining(),
            calls_left: tree.calls().left(),
        }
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
                // As the host does: only the script's own limits end a wait, however slow the job.
                Ok(
                    if self.unless(|seen| ended(seen).is_some(), || !keep_waiting()) {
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

/// How many of `ran` came back whole with this output.
fn count(ran: &Value, output: &str) -> usize {
    let whole = json!([0, output, "", false]);
    ran.as_array()
        .unwrap()
        .iter()
        .filter(|one| **one == whole)
        .count()
}

#[test]
fn three_that_wait_for_each_other_all_finish() {
    let shell = Shell::new(6);
    let scripts = ["meet 3 a", "meet 3 b", "meet 3 c"];
    let children = shell.children(&scripts);
    assert_eq!(children.len(), 1);
    assert_eq!(
        python(&scripts, children),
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
        "printf '3\\n3 3 0 3 0\\n'",
        "nosuchword",
        "cat <<'X'\n$HOME `x`\nX",
        "set -e; false; echo never",
        "echo $((1/0))",
        // A file is the script's own, and so is a name that `run_all` would use.
        "echo x >>file; cat file",
        "echo x >>file; cat file",
        "echo x >run_all_out_0; cat run_all_out_0",
    ];
    let small = [
        (3, "one\n", ""),
        (0, "", ""),
        (0, "", ""),
        (0, "no newline\n", ""),
        (1, "out\n", "err\n"),
        (0, "3\n3 3 0 3 0\n", ""),
        (127, "", "dekopon-shell: nosuchword: command not found\n"),
        (0, "$HOME `x`\n", ""),
        (
            1,
            "",
            "dekopon-shell: command failed with status 1 and `set -e` is on\n",
        ),
        (1, "", "dekopon-shell: arithmetic division by zero\n"),
        (0, "x\n", ""),
        (0, "x\n", ""),
        (0, "x\n", ""),
    ];
    std::thread::scope(|scope| {
        for slots in [20, 6, 1, 0] {
            let scripts = &scripts;
            scope.spawn(move || {
                // Joined jobs redirect stderr into stdout. A standalone child keeps it separate.
                let mut room = STDOUT_BYTES;
                let mut expected = Vec::new();
                for (status, out, err) in small {
                    let (stdout, stderr) = if slots == 0 {
                        (out.to_owned(), err)
                    } else {
                        (format!("{out}{err}"), "")
                    };
                    room -= stdout.len();
                    expected.push(json!([status, stdout, stderr, false]));
                }
                expected.insert(1, json!([0, room, "", true]));
                assert_eq!(
                    Shell::new(slots).run_all(scripts),
                    Value::Array(expected),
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
        let shell = Shell::new(slots);
        let scripts = ["echo a; exit 3", "echo 'b", &big, "echo c"];
        let children = shell.children(&scripts);
        // The two after it still share one child.
        assert!(slots == 0 || children.last().unwrap().script.contains("echo c\n"));
        let ran = python(&scripts, children);
        let error = ran[1][2].as_str().unwrap();
        assert!(error.starts_with("dekopon-shell: syntax error:"), "{ran}");
        let room = STDOUT_BYTES - "a\nc\n".len();
        assert_eq!(
            ran,
            json!([
                [3, "a\n", "", false],
                [2, "", error, false],
                [0, room, "", true],
                [0, "c\n", "", false]
            ])
        );
    }
}

#[test]
fn a_stray_quote_does_not_close_in_another_script() {
    let shell = Shell::new(6);
    for quote in ["'", "\""] {
        let (open, close) = (format!("echo {quote}a"), format!("echo c{quote}"));
        let ran = shell.run_all(&[&open, "echo b", &close]);
        for (n, one) in [(0, &ran[0]), (2, &ran[2])] {
            assert_eq!(one[0], 2, "{quote} {n}: {one}");
            let error = one[2].as_str().unwrap();
            assert!(error.starts_with("dekopon-shell: syntax error:"), "{ran}");
        }
        assert_eq!(ran[1], json!([0, "b\n", "", false]), "{quote}");
    }
}

#[test]
fn a_here_document_left_open_does_not_run_another_script_twice() {
    // The body of the second lacks its last newline, so its `EOF` is not on a line of its own.
    let post = |n: usize, end: &str| format!("cat <<'EOF' >body\ntext {n}{end}EOF\nmeet 0 {n}");
    let scripts = [post(1, "\n"), post(2, ""), post(3, "\n"), post(4, "\n")];
    let scripts = scripts.each_ref().map(String::as_str);
    for slots in [6, 1, 0] {
        let shell = Shell::new(slots);
        let ran = shell.run_all(&scripts);
        let error = ran[1][2].as_str().unwrap();
        assert!(error.contains("unterminated here-document"), "{ran}");
        assert_eq!(
            ran,
            json!([
                [0, "met 1\n", "", false],
                [2, "", error, false],
                [0, "met 3\n", "", false],
                [0, "met 4\n", "", false]
            ]),
            "{slots} slots"
        );
        assert_eq!(shell.update(|seen| seen.started), 3, "{slots} slots");
    }
}

#[test]
fn here_documents_that_end_run_side_by_side() {
    let shell = Shell::new(6);
    let scripts = [
        "cat <<EOF >/dev/null\na\nEOF\nmeet 2 a",
        "cat <<EOF >/dev/null\nb\nEOF\nmeet 2 b",
    ];
    let children = shell.children(&scripts);
    assert_eq!(children.len(), 1);
    assert_eq!(
        python(&scripts, children),
        json!([[0, "met a\n", "", false], [0, "met b\n", "", false]])
    );
}

#[test]
fn nothing_one_script_leaves_open_ends_in_another() {
    let pairs = [
        ("cat <<EOF", ": <<EOF\nEOF"),
        ("cat <<-EOF", ": <<-EOF\n\tEOF"),
        // These could end at a line of the joined script itself.
        ("cat <<true", "true"),
        ("cat <<'}'", "}"),
        ("cat <<done", "done"),
        ("echo 'a", "'"),
        ("echo \"a", "\""),
        ("echo `echo a", "`"),
        ("echo $(echo a", ")"),
        ("echo \"$(echo 'a", "')\""),
        ("echo ${a", "}"),
        ("echo $((1", "))"),
        ("a=(1", ")"),
        ("[[ a", "]]"),
        ("{", "}"),
        ("f() {", "}"),
        ("if true; then", "fi"),
        ("while true; do", "done"),
        ("case a in", "esac"),
        ("echo a \\", ""),
    ];
    std::thread::scope(|scope| {
        for (open, close) in pairs {
            scope.spawn(move || {
                let close = format!("meet 0 x\n{close}\nmeet 0 y");
                let scripts = [open, "meet 0 b", &close, "meet 0 d"];
                let [many, none] = [6, 0].map(|slots| {
                    let shell = Shell::new(slots);
                    (shell.run_all(&scripts), shell.update(|seen| seen.started))
                });
                assert_eq!(many, none, "{open:?} {close:?}");
            });
        }
    });
}

#[test]
fn a_call_budget_that_runs_out_keeps_every_result_that_finished() {
    // Slots, scripts and calls left. A loop over `run` gets as many results as there are calls.
    for (slots, scripts, calls) in [(0, 10, 8), (6, 7, 6), (6, 30, 20), (1, 5, 3), (20, 10, 8)] {
        let shell = Shell::with_calls(slots, calls);
        let ran = shell.run_all(&vec!["meet 0 x"; scripts]);
        let calls = calls as usize;
        assert_eq!(count(&ran, "met x\n"), calls, "{slots} slots: {ran}");
        let spent =
            format!("dekopon-shell: the turn's capability-call budget of {calls} is spent\n");
        let joined = json!([2, spent, "", false]);
        let alone = json!([2, "", spent, false]);
        let others = ran
            .as_array()
            .unwrap()
            .iter()
            .filter(|one| **one == joined || **one == alone);
        assert_eq!(others.count(), scripts - calls, "{slots} slots: {ran}");
        // None ran twice.
        assert_eq!(shell.update(|seen| seen.started), calls, "{slots} slots");
    }
}

#[test]
fn a_script_the_shell_ends_early_says_why_and_leaves_the_others_whole() {
    let mut scripts = vec!["echo b"; 6];
    scripts.push("echo a; while true; do true; done");
    scripts.push("echo b");
    std::thread::scope(|scope| {
        for slots in [20, 6, 0] {
            let scripts = &scripts;
            scope.spawn(move || {
                let ran = Shell::new(slots).run_all(scripts);
                assert_eq!(count(&ran, "b\n"), 7, "{slots} slots: {ran}");
                let error = if slots == 0 {
                    assert_eq!(ran[6][1], "a\n");
                    ran[6][2].as_str().unwrap()
                } else {
                    assert_eq!(ran[6][2], "");
                    ran[6][1].as_str().unwrap().strip_prefix("a\n").unwrap()
                };
                assert!(
                    error.starts_with("dekopon-shell: step budget exhausted"),
                    "{slots} slots: {ran}"
                );
                assert_eq!(ran[6][0], 2);
                assert_eq!(ran[6][3], false);
            });
        }
    });
}

#[test]
fn big_outputs_that_together_pass_what_the_shell_holds_leave_the_others_whole() {
    // Four of 10 MiB. Each job cuts its own to a little over 4.
    let big = format!("big {}", 10 * 1024 * 1024);
    let ran = Shell::new(6).run_all(&["echo a", &big, &big, &big, &big, "echo b; exit 3"]);
    assert_eq!(ran[0], json!([0, "a\n", "", false]));
    assert_eq!(ran[5], json!([3, "b\n", "", false]));
    let room = STDOUT_BYTES - "a\nb\n".len();
    let kept: Vec<&Value> = (1..5).map(|n| &ran[n][1]).collect();
    assert_eq!(kept.iter().filter(|kept| ***kept == room).count(), 1);
    assert_eq!(kept.iter().filter(|kept| ***kept == "").count(), 3);
    assert!((1..5).all(|n| ran[n][0] == 0 && ran[n][3] == true), "{ran}");
}

#[test]
fn a_shell_that_runs_out_of_room_keeps_what_it_had_printed_and_runs_nothing_twice() {
    // Five of 60 MiB, and the shell holds 256.
    let big = format!("meet 0 x; big {}", 60 * 1024 * 1024);
    let shell = Shell::new(6);
    let ran = shell.run_all(&["echo a", &big, &big, &big, &big, &big]);
    // The parent shell's stderr accompanies every result, even one it finished printing.
    let error = ran[0][2].as_str().unwrap();
    assert!(
        error.starts_with("dekopon-shell: the script needed more than 256 MiB of memory"),
        "{ran}"
    );
    assert_eq!(ran[0], json!([0, "a\n", error, false]));
    for n in 1..6 {
        assert_eq!(ran[n][0], 2, "{ran}");
        assert!(
            ran[n][2]
                .as_str()
                .unwrap()
                .strip_prefix(error)
                .unwrap()
                .starts_with("run_all: the shell stopped")
        );
    }
    assert_eq!(shell.update(|seen| seen.started), 5);
}

#[test]
fn a_script_that_needs_too_much_memory_says_why_and_leaves_the_others_whole() {
    let hungry = format!("meet 0 x; x=$(big {})", 300 * 1024 * 1024);
    let shell = Shell::new(6);
    let ran = shell.run_all(&["echo a", &hungry, "echo b; exit 3"]);
    let error = ran[1][1].as_str().unwrap();
    // The shell may first name the command that was still writing when the script was stopped.
    let reason = error.lines().last().unwrap_or_default();
    assert!(
        reason.starts_with("dekopon-shell: the script needed more than 256 MiB of memory"),
        "{ran}"
    );
    assert_eq!(
        ran,
        json!([
            [0, "a\n", "", false],
            [2, error, "", false],
            [3, "b\n", "", false]
        ])
    );
    assert_eq!(shell.update(|seen| seen.started), 1);
}

#[test]
fn a_stop_ends_every_script() {
    let scripts = ["hold a", "hold b", "hold c"];
    for (slots, started) in [(6, 3), (0, 1)] {
        let (handle, stop) = CancelSignal::pair();
        let shell = Shell {
            stop,
            ..Shell::new(slots)
        };
        std::thread::scope(|scope| {
            let children = scope.spawn(|| shell.children(&scripts));
            assert!(shell.until(|seen| seen.started == started, || false));
            handle.cancel();
            assert_ne!(children.join().unwrap().last().unwrap().status, 0);
        });
        assert!(shell.until(|seen| seen.ended.len() == started, || false));
        assert_eq!(
            shell.update(|seen| seen.started),
            started,
            "one started late"
        );
    }
}

/// `run_all(scripts)` where the first child prints this and each later one echoes its script.
fn fixed(scripts: &[&str], status: u8, stdout: &[u8]) -> Value {
    let mut first = Some(stdout.to_vec());
    let children = children(scripts, |script| {
        let (status, stdout) = first.take().map_or_else(
            || (0, format!("{script}\n").into_bytes()),
            |stdout| (status, stdout),
        );
        ChildScript {
            script: script.to_owned(),
            status,
            stdout,
            ..ChildScript::default()
        }
    });
    python(scripts, children)
}

#[test]
fn a_shell_that_stops_early_fails_only_the_scripts_it_had_started() {
    let scripts = ["echo a", "echo b", "echo c"];
    let why = "run_all: the shell stopped before this script's result came back. It may have run; stdout is the shell's last output.\n";
    let held = "dekopon-shell: script tried to hold more than 9 bytes\n";
    for (status, stdout, expected) in [
        // The third never started, so it still runs.
        (
            2,
            format!("0\n1\n2 2 0 1 0\nb\n{held}"),
            json!([
                [2, held, why, false],
                [0, "b\n", "", false],
                [0, "echo c\n", "", false]
            ]),
        ),
        // A result cut off by the end of the output is not a result.
        (
            0,
            "0\n1\n2\n2 2 0 1 0\nb\n2 2 0 2 0\nc\n9 9 0 0 0\na".to_owned(),
            json!([
                [1, "9 9 0 0 0\na", why, false],
                [0, "b\n", "", false],
                [0, "c\n", "", false]
            ]),
        ),
        // What the shell says when it ends one job follows what that job wrote.
        (
            0,
            "0\n1\n2\n2 2 5 2 124\nc\nlate\n2 2 0 0 0\na\n0 0 0 1 0\n".to_owned(),
            json!([
                [0, "a\n", "", false],
                [0, "", "", false],
                [124, "c\nlate\n", "", false]
            ]),
        ),
    ] {
        assert_eq!(fixed(&scripts, status, stdout.as_bytes()), expected);
    }
}

#[test]
fn a_shell_that_stops_without_a_word_runs_nothing_again() {
    let scripts = ["echo a", "echo b", "echo c"];
    let why = "the shell panicked\nrun_all: the shell stopped before this script's result came back. It may have run; stdout is the shell's last output.\n";
    for status in [70, 1, 124, 130] {
        let failed = json!([status, "", why, false]);
        // With one slot the first script has its result before the shell stops.
        for (before, expected) in [
            (vec![], json!([failed, failed, failed])),
            (
                vec![(0, "0\n2 2 0 0 0\na\n", "")],
                json!([[0, "a\n", "", false], failed, failed]),
            ),
        ] {
            let mut answers = before;
            answers.push((status, "", "the shell panicked"));
            let count = answers.len();
            let mut answers = answers.into_iter();
            let children = children(&scripts, |script| {
                let (status, stdout, stderr) = answers.next().expect("no further child");
                ChildScript {
                    script: script.to_owned(),
                    status,
                    stdout: stdout.into(),
                    stderr: stderr.to_owned(),
                    ..ChildScript::default()
                }
            });
            assert_eq!(children.len(), count);
            assert_eq!(python(&scripts, children), expected);
        }
    }
}

#[test]
fn replaced_bytes_are_reported_for_their_own_script_and_a_cut_character_is_not() {
    // Three bytes a character, so the cut does not fall on a character's edge.
    let long = "€".repeat(STDOUT_BYTES / 3 + 1).into_bytes();
    let sent = STDOUT_BYTES + 1 - 2;
    let mut stdout = b"0\n1\n2\n2 2 0 1 0\n\xff\n".to_vec();
    stdout.extend(format!("{sent} {} 4 0 0\n", long.len()).bytes());
    stdout.extend(&long[..sent]);
    stdout.extend(b"end\n");
    stdout.extend(format!("0 {} 0 2 0\n", long.len()).bytes());
    // A byte that is not UTF-8 is three bytes of text, and the text is what has to fit.
    let left = STDOUT_BYTES - "\u{fffd}\n".len();
    assert_eq!(
        fixed(&["echo a", "echo b", "echo c"], 0, &stdout),
        json!([
            [0, left / 3, "", true],
            [0, "\u{fffd}\n", REPLACED, false],
            [0, "", "", true]
        ])
    );
}

#[test]
fn a_long_list_shares_children_and_a_long_script_runs_alone() {
    let long = format!("echo {}", "x".repeat(SCRIPT_BYTES / 2));
    let longest = format!("echo {}", "x".repeat(SCRIPT_BYTES - 5));
    for (scripts, python, children) in [
        // Two do not fit in one script.
        (vec![&long[..]; 2], "['echo ' + 'x' * 32768] * 2", 2),
        // One of its own, then the other two together.
        (
            vec![&longest[..], "true", "true"],
            "['echo ' + 'x' * 65531, 'true', 'true']",
            2,
        ),
        (vec!["true"; 257], "['true'] * 257", 0),
        (vec!["true"], "(script for script in ['true'])", 1),
        (vec![], "[]", 0),
    ] {
        let ran = Shell::new(300).children(&scripts);
        if children > 0 {
            assert_eq!(ran.len(), children, "{python}");
        } else {
            assert!(ran.len() <= 3, "{python}: {}", ran.len());
        }
        let body = format!("import dekopon_subshell as s\nprint(len(s.run_all({python})))");
        let printed = native(json!({"script": body}), ran);
        assert_eq!(printed, format!("{}\n", scripts.len()).into_bytes());
    }
}

#[test]
fn the_component_shares_4_mib_among_more_big_answers_than_its_memory_holds() {
    let component = std::env::var_os("DEKOPON_PROVIDER_COMPONENT")
        .expect("DEKOPON_PROVIDER_COMPONENT must point at freshly built component");
    let big = format!("big {}", STDOUT_BYTES + 1000);
    let three = format!("big {}", 3 * 1024 * 1024);
    let mut scripts = vec![&big[..]; 16];
    scripts.extend(["echo a", "echo 'b", &three, "exit 3"]);
    for slots in [6, 0] {
        let children = Shell::new(slots).children(&scripts);
        let expected = python(&scripts, children.clone());
        let real = children
            .into_iter()
            .fold(
                Harness::<crate::PythonProvider>::get(std::path::PathBuf::from(&component)),
                Run::child,
            )
            .call("python.eval", program(&scripts))
            .unwrap();
        assert_eq!(real.status, 0, "{slots} slots: {}", real.stderr);
        let real: Value = serde_json::from_slice(&real.stdout).unwrap();
        assert_eq!(real, expected, "{slots} slots");
        let results = real.as_array().unwrap();
        let sizes = results.iter().map(|one| match &one[1] {
            Value::String(text) => text.len(),
            length => usize::try_from(length.as_u64().unwrap()).unwrap(),
        });
        assert_eq!(sizes.sum::<usize>(), STDOUT_BYTES, "{slots} slots");
        assert!(results[..16].iter().all(|one| one[3] == true), "{slots}");
        assert_eq!(real[16], json!([0, "a\n", "", false]));
        assert_eq!(real[18], json!([0, 3 * 1024 * 1024 + 1, "", false]));
        assert_eq!(real[19], json!([3, "", "", false]));
    }
}

fn help() -> String {
    let CommandRunOutcome::Rendered { stdout, .. } =
        command::<crate::PythonProvider>(&["--help".to_owned()], false)
    else {
        panic!("help is rendered")
    };
    stdout
}

#[test]
fn stdin_examples_in_errors_and_help_pass_the_text() {
    let component = std::env::var_os("DEKOPON_PROVIDER_COMPONENT").unwrap();
    let python = || Harness::<crate::PythonProvider>::get(std::path::PathBuf::from(&component));
    let refused = |script: &str| {
        let output = python()
            .call("python.eval", json!({"script": script}))
            .unwrap();
        assert_eq!(output.status, 1);
        assert!(output.children.is_empty());
        output.stderr
    };
    let put = r#"run("fs put NAME <<'END'\n" + text + "\nEND")"#;
    let cat = "dekopon_subshell.run('cat', stdin=dekopon_subshell.INHERIT).stdout";
    assert_eq!(
        refused("from dekopon_subshell import run\nrun('fs put notes.md', stdin='text')"),
        format!(
            "TypeError: stdin must be None or dekopon_subshell.INHERIT. To give a command text, put it in the script: {put}\n"
        )
    );
    assert_eq!(
        refused("import sys; sys.stdin.read()"),
        format!(
            "AttributeError: module 'sys' has no attribute 'stdin' here, only exit, stdout and stderr. {cat} reads what was piped in\n"
        )
    );
    let help = help();
    assert!(help.contains(put) && help.contains(cat));

    let pipe = b"piped rows\n".to_vec();
    let script = format!(
        "import dekopon_subshell\nfrom dekopon_subshell import run\ntext = '$HOME\\ncafé'\n{put}\nprint({cat}, end='')"
    );
    let output = python()
        .stdin(pipe.clone())
        .child(ChildScript {
            script: "fs put NAME <<'END'\n$HOME\ncafé\nEND".into(),
            ..ChildScript::default()
        })
        .child(ChildScript {
            script: "cat".into(),
            stdout: pipe.clone(),
            ..ChildScript::default()
        })
        .call("python.eval", json!({"script": script}))
        .unwrap();
    assert_eq!(output.status, 0, "{}", output.stderr);
    assert_eq!(output.stdout, pipe);
    assert_eq!(output.children[1].stdin, ChildInput::Inherit(pipe));
    // Replay the actual child script with an fs put that echoes its input.
    let saved = Shell::new(0).child(&output.children[0].script);
    assert_eq!(saved.status, 0);
    assert_eq!(saved.stdout, "$HOME\ncafé\n".as_bytes());
}

#[test]
fn the_example_in_help_runs() {
    let help = help();
    let example: Vec<&str> = help
        .lines()
        .skip_while(|line| *line != "  import json, dekopon_subshell")
        .map_while(|line| line.strip_prefix("  "))
        .collect();
    let stdout = b"0\n1\n8 8 0 0 0\n[1,2,3]\n12 12 0 1 1\nno such file".to_vec();
    let children = children(&["fs cat a.json", "fs cat b.json"], |script| ChildScript {
        script: script.to_owned(),
        stdout: stdout.clone(),
        ..ChildScript::default()
    });
    let printed = native(json!({"script": example.join("\n")}), children);
    assert_eq!(String::from_utf8(printed).unwrap(), "3\nno such file\n\n");
}
