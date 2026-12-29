//! One constrained RustPython capability; the broker authorizes each invocation before the VM runs.
mod capture;
mod commands;
mod entropy;
mod eval;
mod exception;
mod limits;
mod numeric;
mod policy;
mod random;
#[cfg(feature = "http")]
mod requests;
mod sqlite;
#[cfg(feature = "http")]
mod subshell;
#[cfg(feature = "tables")]
mod tables;
mod time;
mod value;
mod yaml;

use dekopon_provider_sdk::provider::{
    self, Capability, Clock, Code, DurableFiles, Failure, Http, Monotonic, Proposal, Provider,
    Random, Spawn, Stdout, Storage, Usage,
};
use dekopon_provider_sdk::{EffectKind, RiskLevel};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use std::{
    borrow::Cow,
    fmt,
    io::{Read, Write},
};

use crate::limits::{DIAGNOSTIC_BYTES, SCRIPT_BYTES, STDERR_BYTES, STDOUT_BYTES};

pub(crate) const COMMAND_WORD: &str = "python";

/// The Python command provider.
pub struct PythonProvider;
/// Execute one script in a fresh constrained interpreter.
pub struct Eval;
/// Separately authorized persistent SQL evaluation.
pub struct SqliteEval;

/// An exact, bounded script or an authorized request to read the script from stdin.
#[derive(Clone, Debug, Deserialize, Serialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct EvalInput {
    #[schemars(length(max = 65_536))]
    script: String,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    stdin_script: bool,
}

#[derive(Debug)]
pub struct PythonError {
    code: Code,
    message: Cow<'static, str>,
}
impl PythonError {
    fn new(code: Code, message: impl Into<Cow<'static, str>>) -> Self {
        Self {
            code,
            message: message.into(),
        }
    }
}
impl fmt::Display for PythonError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.message)
    }
}
impl Failure for PythonError {
    fn code(&self) -> Code {
        self.code
    }
}

impl Provider for PythonProvider {
    const ID: &'static str = "python";
    const COMMAND_WORDS: &'static [&'static str] = &[COMMAND_WORD];
    const DESCRIPTION: &'static str = commands::ABOUT;
    type Args = commands::Python;
    type Capabilities = (Eval, SqliteEval);

    fn propose(args: Self::Args, stdin_piped: bool) -> Result<Proposal<Self>, Usage> {
        commands::propose(args, stdin_piped)
    }
}

impl Capability for Eval {
    type Provider = PythonProvider;
    const NAME: &'static str = "eval";
    const DESCRIPTION: &'static str = commands::CAPABILITY_DESCRIPTION;
    const EFFECT: EffectKind = EffectKind::ReadOnly;
    const RISK: RiskLevel = RiskLevel::High;
    type Input = EvalInput;
    type Needs = (Http, Clock, Monotonic, Random, Spawn);
    type Error = PythonError;

    fn run(
        input: Self::Input,
        (http, clock, monotonic, random, spawn): Self::Needs,
        out: &mut Stdout,
    ) -> Result<(), Self::Error> {
        let pipe = if input.stdin_script {
            provider::stdin()
        } else {
            None
        };
        let script = read_script(input, pipe, false)?;
        let _entropy = entropy::EntropyScope::install(random);
        let result = time::with_clocks(clock, monotonic, || {
            #[cfg(feature = "http")]
            {
                requests::with_http(http, || {
                    subshell::with_spawn(spawn, || eval::evaluate(&script))
                })
            }
            #[cfg(not(feature = "http"))]
            {
                let _ = (http, spawn);
                eval::evaluate(&script)
            }
        });
        write_evaluation(result, out)
    }
}

impl Capability for SqliteEval {
    type Provider = PythonProvider;
    const NAME: &'static str = "sqlite-eval";
    const DESCRIPTION: &'static str = commands::SQL_DESCRIPTION;
    const EFFECT: EffectKind = EffectKind::LocalWrite;
    const RISK: RiskLevel = RiskLevel::High;
    type Input = EvalInput;
    type Needs = (Storage<DurableFiles>, Clock, Monotonic, Random);
    type Error = PythonError;

    fn run(
        input: Self::Input,
        (storage, clock, monotonic, random): Self::Needs,
        out: &mut Stdout,
    ) -> Result<(), Self::Error> {
        let pipe = if input.stdin_script {
            provider::stdin()
        } else {
            None
        };
        let script = read_script(input, pipe, true)?;
        let _entropy = entropy::EntropyScope::install(random);
        #[cfg(target_arch="wasm32")]
        std::panic::set_hook(Box::new(|info| {
            let _ = dekopon_provider_sdk::export_bindings::dekopon::stdio::streams::stdout().write(format!("panic {info}").as_bytes());
        }));
        let evaluation = std::cell::Cell::new(None);
        let output = std::cell::RefCell::new(out);
        let failure = |stage: &str, detail: String| {
            database_error(stage, &detail, evaluation.take(), &mut **output.borrow_mut())
        };
        time::with_clocks(clock, monotonic, || {
            dekopon_turso_sql_io::with_database(
                storage,
                |stage, detail| {let _ = writeln!(output.borrow_mut(), "stage {stage}"); failure(stage, detail.to_string())},
                |connection, engine| {
                    sqlite::with_connection(connection, engine, || {
                        let _ = writeln!(output.borrow_mut(), "entered");
                        let result = eval::evaluate_sql(&script);
                        let _ = writeln!(output.borrow_mut(), "evaluated {:?} {:?}", result.completion, result.streams.stdout);
                        evaluation.set(Some(result));
                    })
                    .map_err(|detail| failure("rollback", detail.to_string()))
                },
            )
        })?;
        let _ = writeln!(output.borrow_mut(), "returned");
        let evaluation = evaluation.take().ok_or_else(|| {
            PythonError::new(Code::new("sql-error"), "sqlite did not run the script")
        })?;
        write_evaluation(evaluation, output.into_inner())
    }
}

fn database_error(stage: &str, detail: &str, evaluation: Option<eval::Evaluation>, out: &mut impl Write) -> PythonError {
    let mut message = format!("sqlite {stage} failed: {detail}");
    let _ = writeln!(out, "callback {message}");
    // A storage refusal replaces stderr. Only stdout can tell the caller not to retry.
    if matches!(stage, "checkpoint" | "rollback") && let Some(evaluation) = evaluation {
        let text = evaluation.streams.stdout.text;
        let newline = if text.is_empty() || text.ends_with('\n') { "" } else { "\n" };
        if let Err(cause) = out.write_all(text.as_bytes()).and_then(|()| writeln!(out, "{newline}[python sql: the script ran, and every commit() that returned is saved. Sending those writes again would do them twice.]")) {
            message.push_str(&format!("; writing output failed: {cause}"));
        }
    }
    PythonError::new(Code::new("sql-error"), message)
}

fn write_evaluation(evaluation: eval::Evaluation, out: &mut Stdout) -> Result<(), PythonError> {
    let write_error = |error| {
        PythonError::new(
            Code::new("write-failed"),
            format!("python output could not be written: {error}"),
        )
    };
    let capture::Streams { stdout, stderr } = evaluation.streams;
    let mut message = capture::Captured::default();
    let (mut failure, mut ending) = match evaluation.completion {
        Ok(eval::Completion::Done) => (None, String::new()),
        Ok(eval::Completion::SilentResult) => (
            None,
            "nothing was printed; result is no longer returned, so use print(result)\n".to_owned(),
        ),
        Ok(eval::Completion::Exited(status)) => (
            Some(Code::new("script-exit").exiting(status.get())),
            String::new(),
        ),
        Ok(eval::Completion::ExitedSaying(text)) => {
            message = text;
            (Some(Code::new("script-exit")), String::new())
        }
        Err(error) => (Some(error.code), format!("{error}\n")),
    };
    if stdout.cut {
        let advice = if failure.is_none() {
            "the script ran to its end, so running it again repeats its writes. Another python call can print the rest"
        } else {
            "print the rest from another python call"
        };
        failure = Some(Code::new("output-truncated"));
        ending.insert_str(
            0,
            &format!("[stdout truncated at {STDOUT_BYTES} bytes; {advice}]\n"),
        );
    }
    // Only a redirect address can exceed the normal diagnostic limit. Never print part of it.
    if ending.len() > STDERR_BYTES
        && let Some((status, _)) = ending.split_once(": the redirect to ")
    {
        ending = format!("{status}: the redirect was not followed; see r.headers[\"Location\"]\n");
    }
    let mut stderr = stderr_text(stderr, &message, &ending, failure.is_some());

    let written = out.write_all(stdout.text.as_bytes());
    if let (Some(code), Ok(())) = (failure, &written) {
        // The SDK writes a failure's message and a newline.
        if stderr.ends_with('\n') {
            stderr.pop();
        }
        return Err(PythonError::new(code, stderr));
    }
    // Nor does it write one for a success, or once the reader of stdout has gone.
    #[cfg(target_arch = "wasm32")]
    dekopon_provider_sdk::export_bindings::dekopon::stdio::streams::write_stderr(&stderr);
    #[cfg(not(target_arch = "wasm32"))]
    std::io::stderr()
        .write_all(stderr.as_bytes())
        .map_err(write_error)?;
    written.map_err(write_error)
}

/// What the script wrote to standard error, then the message it exited with, then `ending` on lines
/// of its own. The host cuts standard error at the same size, so when they do not all fit, what the
/// script wrote gives way to the reason it failed.
fn stderr_text(
    script: capture::Captured,
    message: &capture::Captured,
    ending: &str,
    failed: bool,
) -> String {
    const CUT: &str = "[stderr truncated]\n";
    let finish_line = |text: &mut String| {
        if !text.is_empty() && !text.ends_with('\n') {
            text.push('\n');
        }
    };
    let shorten = |text: &mut String, room: usize| {
        if room < CUT.len() {
            text.clear();
            return;
        }
        text.truncate(text.floor_char_boundary(room.saturating_sub(CUT.len() + 1)));
        finish_line(text);
        text.push_str(CUT);
    };
    let capture::Captured { mut text, cut } = script;
    let room = STDERR_BYTES - ending.len();
    // A longer message shares the room, but always has as much of it as an error line.
    let script_room = room - message.text.len().min(DIAGNOSTIC_BYTES);
    if cut || text.len() > script_room {
        shorten(&mut text, script_room);
    }
    text.push_str(&message.text);
    if failed || !ending.is_empty() {
        finish_line(&mut text);
    }
    if message.cut || text.len() > room {
        shorten(&mut text, room);
    }
    text.push_str(ending);
    text
}

// Validation is deliberately independent of the storage handle: even an ungranted
// storage host must see the input error before any durable-files import is called.
fn read_script(
    mut input: EvalInput,
    pipe: Option<impl Read>,
    sql: bool,
) -> Result<String, PythonError> {
    let usage = Code::USAGE;
    let too_large = if sql {
        Code::INVALID_INPUT
    } else {
        Code::new("input-too-large")
    };
    let command = if sql { "python sql -" } else { "python -" };
    if input.stdin_script {
        if !input.script.is_empty() {
            return Err(PythonError::new(
                Code::INVALID_INPUT,
                "stdin script cannot contain inline code",
            ));
        }
        let mut raw = Vec::new();
        pipe.ok_or_else(|| PythonError::new(usage, format!("{command}: nothing was piped in")))?
            .take((SCRIPT_BYTES + 1) as u64)
            .read_to_end(&mut raw)
            .map_err(|_| PythonError::new(usage, format!("{command}: invalid piped script")))?;
        if raw.len() > SCRIPT_BYTES {
            return Err(PythonError::new(
                too_large,
                format!("script exceeds {SCRIPT_BYTES} UTF-8 bytes"),
            ));
        }
        input.script = String::from_utf8(raw)
            .map_err(|_| PythonError::new(usage, format!("{command}: invalid UTF-8 script")))?;
    }
    if input.script.len() > SCRIPT_BYTES {
        return Err(PythonError::new(
            too_large,
            format!("script exceeds {SCRIPT_BYTES} UTF-8 bytes"),
        ));
    }
    Ok(input.script)
}

#[cfg(test)]
mod sql_input_tests {
    use super::{EvalInput, read_script};
    use dekopon_provider_sdk::provider::{Code, Failure};
    use std::io::Cursor;

    #[test]
    fn only_database_cleanup_warns_about_saved_writes() {
        for stage in ["checkpoint", "rollback", "open"] {
            let mut out = Vec::new();
            let evaluation = super::eval::Evaluation { streams: Default::default(), completion: Ok(super::eval::Completion::Done) };
            let error = super::database_error(stage, "reason", Some(evaluation), &mut out);
            assert_eq!(error.to_string(), format!("sqlite {stage} failed: reason"));
            let expected = if stage == "open" { "" } else { "[python sql: the script ran, and every commit() that returned is saved. Sending those writes again would do them twice.]\n" };
            assert_eq!(out, expected.as_bytes());
        }
    }

    #[test]
    fn piped_sql_errors_match_eval_usage_and_bound_input_before_storage() {
        let input = || EvalInput {
            script: String::new(),
            stdin_script: true,
        };
        assert_eq!(
            read_script(input(), None::<Cursor<Vec<u8>>>, false)
                .unwrap_err()
                .code(),
            read_script(input(), None::<Cursor<Vec<u8>>>, true)
                .unwrap_err()
                .code(),
        );
        for (pipe, code) in [
            (None, Code::USAGE),
            (Some(vec![b'x'; 65_537]), Code::INVALID_INPUT),
            (Some(vec![0xff]), Code::USAGE),
        ] {
            let result = read_script(input(), pipe.map(Cursor::new), true);
            assert_eq!(result.unwrap_err().code(), code);
        }
    }
}

#[allow(unsafe_code)]
mod export {
    dekopon_provider_sdk::export!(super::PythonProvider);
}

#[cfg(all(test, feature = "http"))]
mod tests {
    #[test]
    fn outside_invocation_get_has_no_handle() {
        std::thread::Builder::new()
            .stack_size(32 * 1024 * 1024)
            .spawn(|| {
                let result = crate::eval::evaluate(
                    "import dekopon_requests as r\nr.get('https://example.test/api/v1/crates/serde')",
                );
                assert_eq!(result.completion.unwrap_err().to_string(), "RequestException: http not granted");
                let native = dekopon_provider_sdk_testkit::Native::<crate::PythonProvider>::new()
                    .http(dekopon_provider_sdk_testkit::HttpScript::new("example.test", "GET", dekopon_provider_sdk::provider::Response { status: 200, headers: vec![], body: b"ok".to_vec() }));
                let first = native.call("python.eval", &serde_json::json!({"script":"import dekopon_requests as r\nprint(r.get('https://example.test/').status_code)"}).to_string());
                assert_eq!(first.status, 0, "{}", first.stderr);
                assert_eq!(first.stdout, b"200\n");
                let pure = dekopon_provider_sdk_testkit::Native::<crate::PythonProvider>::new()
                    .call("python.eval", &serde_json::json!({"script":"pass"}).to_string());
                assert_eq!(pure.status, 0, "{}", pure.stderr);
                let after = crate::eval::evaluate("import dekopon_requests as r\nr.get('https://example.test/api/v1/crates/serde')");
                assert_eq!(after.completion.unwrap_err().to_string(), "RequestException: http not granted");
            })
            .unwrap()
            .join()
            .unwrap();
    }
}
