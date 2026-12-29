//! Pure CLI proposals: code is proposal data; a script from stdin is read after authorization.
use crate::{COMMAND_WORD, Eval, EvalInput, PythonProvider, SqliteEval};
use clap::{Parser, Subcommand};
use dekopon_provider_sdk::provider::{Proposal, Usage};

#[cfg(feature = "http")]
const AFTER_HELP: &str = "Proposes python.eval; python sql proposes python.sqlite-eval with sqlite3.connect() (pathless). Pure scripts need no HTTP grant.
Imports random, secrets, datetime (UTC; no strptime), statistics, json, re, yaml, time (wall/monotonic; UTC gmtime/localtime/strftime/struct_time),
math, collections, itertools, functools, decimal, fractions, csv, io (memory only), base64,
sys (exit, stdout, stderr only), dekopon_numeric,
dekopon_requests (GET/HEAD only), and dekopon_subshell.
Each GET or HEAD uses one granted HTTP call. Bodies over 128 KiB are refused.
A host refusal or exhausted HTTP budget fails the whole invocation even if caught.
For r = dekopon_requests.get(url), check r.headers.get(\"Link\") for another page.
r.raise_for_status() reports unfollowed redirects and errors, including any wait.
No credentials, automatic redirects or retries, sockets, filesystem, or input().
dekopon_subshell.run(script, stdin=None|INHERIT) runs a child Dekopon shell
script under this invocation's grants and returns CompletedRun(returncode,
stdout, stderr, truncated). stdout is capped at 4 MiB (4,194,304 bytes) and
truncated says when there was more; stderr is capped at 65,536 bytes.
run_all([script, ...]) runs scripts side by side, as many at a time as there are free
job slots, and one after another when none is. It takes as long as the slowest, not all
of them in turn, and returns their CompletedRun list in the order given, for example
  import json, dekopon_subshell
  for r in dekopon_subshell.run_all([\"fs cat a.json\", \"fs cat b.json\"]):
      whole = r.returncode == 0 and not r.truncated
      print(len(json.loads(r.stdout)) if whole else r.stderr[:500] + r.stdout[:500])
Check each returncode and truncated first. A failed script does not raise.
A failed child command's error text is in stderr or stdout, depending on the gateway's release, so show both.
The scripts share the 4 MiB, and the largest output
is cut first. Each call a script makes counts against the call budget; when it runs out,
finished results still come back. If this script's time runs out first, scripts already
started go on as background jobs.
There is no open(): read a saved file with run(\"fs cat PATH\").stdout. It needs the
same fs grant as fs cat in the shell. Print only what you need from it.
To give a command text, use a quoted here-document. This adds a newline.
Choose a delimiter (here END) that never appears on a line by itself in text.
  from dekopon_subshell import run
  run(\"fs put NAME <<'END'\\n\" + text + \"\\nEND\")
To read piped data, supply the script with python -c.
  import dekopon_subshell
  dekopon_subshell.run('cat', stdin=dekopon_subshell.INHERIT).stdout
INHERIT hands the child the rest of this invocation's stdin; do not read parent
stdin afterwards. Non-empty child stdout ends in a newline. Child stderr says when the host
dropped output past 8 MiB, and when output was not UTF-8 and some bytes were replaced:
do not save that text back. A child panic returns status 70, and nonzero status is returned, not raised.
No input= bytes or OS subprocess is available.
`random` and `secrets` draw from the broker's OS entropy. No hashlib, hmac or ssl: do cryptography with credentials in a provider, not a script. Anything a script prints reaches the model and the trace.";
#[cfg(not(feature = "http"))]
const AFTER_HELP: &str = "Proposes python.eval; python sql proposes python.sqlite-eval with sqlite3.connect() (pathless). Imports random, secrets, datetime (UTC; no strptime), statistics, json, re, yaml, time (wall/monotonic; UTC gmtime/localtime/strftime/struct_time), math, collections, itertools, functools, decimal, fractions, csv, io (memory only), base64, sys (exit, stdout, stderr only), and dekopon_numeric; no filesystem or network authority.
`random` and `secrets` draw from the broker's OS entropy. No hashlib, hmac or ssl: do cryptography with credentials in a provider, not a script. Anything a script prints reaches the model and the trace.";

#[cfg(feature = "tables")]
const TABLES_HELP: &str = "dekopon_tables is available for bounded in-memory SQL.";
#[cfg(not(feature = "tables"))]
const TABLES_HELP: &str = "dekopon_tables is not built into this component.";

macro_rules! describe {
    ($modules:literal) => {
        concat!(
            $modules,
            ". Use print() for plain stdout (4 MiB, then a truncation notice on stderr and exit 1). ",
            "Uncaught errors keep earlier output, write TypeName: message to stderr and exit 1."
        )
    };
}

pub(crate) const SQL_DESCRIPTION: &str =
    describe!("Separately authorized Python SQL over broker-owned durable files");

const OUTPUT_HELP: &str =
    "Use print() for plain stdout, up to 4 MiB (4,194,304 bytes). Longer output is cut there, with
a truncation notice on stderr and exit 1. A script and what it writes to sys.stderr each
allow 65,536 UTF-8 bytes. sys.exit(status or message) works as in python3. Uncaught
errors keep earlier output, write one line (TypeName: message) to stderr and exit 1.";

#[cfg(all(feature = "http", feature = "tables"))]
pub(crate) const CAPABILITY_DESCRIPTION: &str = describe!(
    "Evaluate bounded Python with in-memory dekopon_tables SQL, dekopon_numeric, invocation time, UTC datetime, statistics, broker-entropy random and secrets, broker-granted dekopon_requests GET/HEAD and dekopon_subshell child scripts"
);
#[cfg(all(feature = "http", not(feature = "tables")))]
pub(crate) const CAPABILITY_DESCRIPTION: &str = describe!(
    "Evaluate bounded Python with dekopon_numeric, invocation time, UTC datetime, statistics, broker-entropy random and secrets, broker-granted dekopon_requests GET/HEAD and dekopon_subshell child scripts"
);
#[cfg(all(not(feature = "http"), feature = "tables"))]
pub(crate) const CAPABILITY_DESCRIPTION: &str = describe!(
    "Evaluate bounded Python with in-memory dekopon_tables SQL, dekopon_numeric and invocation time, UTC datetime, statistics, broker-entropy random and secrets"
);
#[cfg(all(not(feature = "http"), not(feature = "tables")))]
pub(crate) const CAPABILITY_DESCRIPTION: &str = describe!(
    "Evaluate bounded Python with dekopon_numeric and invocation time, UTC datetime, statistics, broker-entropy random and secrets"
);

#[cfg(not(feature = "http"))]
pub(crate) const ABOUT: &str =
    "Run one Python 3 script in a fresh, constrained RustPython 0.5.0 VM";
#[cfg(feature = "http")]
pub(crate) const ABOUT: &str =
    "Run one Python 3 script with broker-granted HTTP in a fresh RustPython 0.5.0 VM";

#[derive(Parser)]
#[command(
    name = COMMAND_WORD,
    version,
    about = ABOUT,
    override_usage = "python -c <CODE>\n       python - <<'EOF'\n       python <<'EOF'\n       python sql -c <CODE>",
    after_help = format!("Starts in a few milliseconds. Good for joining the answers of several commands, JSON with conditions, counting, dates and tables.\nExample: python -c 'print(6 * 7)'\n\n{OUTPUT_HELP}\n\n{AFTER_HELP}\n{TABLES_HELP}"),
    args_conflicts_with_subcommands = true,
    group = clap::ArgGroup::new("script").args(["code", "piped"]),
)]
pub struct Python {
    /// Run CODE as the script
    #[arg(short = 'c', value_name = "CODE", allow_hyphen_values = true)]
    code: Option<String>,
    /// Read the script from the value piped into the word
    #[arg(value_name = "-", value_parser = ["-"], hide_possible_values = true)]
    piped: Option<String>,
    /// Propose a separately authorized persistent-SQL script
    #[command(subcommand)]
    command: Option<PythonCommand>,
}

#[derive(Subcommand)]
enum PythonCommand {
    /// Persistent SQL (requires python.sqlite-eval)
    #[command(
        after_help = format!("{OUTPUT_HELP}\nExample: python sql -c 'import sqlite3; print(sqlite3.connect().execute(\"SELECT 42\").fetchone())'\n\nsqlite3 subset: connect() is pathless; execute(sql, tuple) runs one statement; executemany(sql, list of tuples) runs one INSERT/UPDATE/DELETE/REPLACE per tuple, at most 256 tuples, all or nothing; fetchone()/fetchall() return at most 256 rows / 128 KiB per statement; commit(), rollback(), close() manage pending writes.\nCatch sqlite3.IntegrityError for constraints, sqlite3.OperationalError for other engine errors and sqlite3.ProgrammingError for a closed connection. All derive from sqlite3.Error (a ValueError). dekopon_requests and dekopon_subshell import when built but calls raise 'http not granted' / 'spawn not granted' under this capability.")
    )]
    Sql {
        /// Run CODE as the SQL-capable Python script
        #[arg(short = 'c', value_name = "CODE", allow_hyphen_values = true)]
        code: Option<String>,
        /// Read the SQL-capable script from stdin
        #[arg(value_name = "-", value_parser = ["-"], hide_possible_values = true)]
        piped: Option<String>,
    },
}

pub(crate) fn propose(args: Python, stdin_piped: bool) -> Result<Proposal<PythonProvider>, Usage> {
    let sql = args.command.is_some();
    let (code, piped) = match args.command {
        Some(PythonCommand::Sql { code, piped }) => (code, piped),
        None => (args.code, args.piped),
    };
    let (script, stdin_script) = match (code, piped) {
        (Some(code), None) => (code, false),
        (None, Some(_)) if stdin_piped => (String::new(), true),
        (None, Some(_)) => {
            return Err(Usage::new(if sql {
                "python sql -: nothing was piped in"
            } else {
                "python -: nothing was piped in"
            }));
        }
        (None, None) if stdin_piped => (String::new(), true),
        _ => {
            return Err(Usage::new(if sql {
                "python sql takes `-c <CODE>` or `-`"
            } else {
                "python takes `-c <CODE>` or `-`"
            }));
        }
    };
    let input = EvalInput {
        script,
        stdin_script,
    };
    Ok(if sql {
        Proposal::to::<SqliteEval>(input)
    } else {
        Proposal::to::<Eval>(input)
    })
}

#[cfg(test)]
mod tests {
    use super::TABLES_HELP;
    use crate::PythonProvider;
    use dekopon_provider_sdk::{CommandRunOutcome, provider};
    use serde_json::json;
    fn command(args: &[&str], piped: bool) -> CommandRunOutcome {
        provider::command::<PythonProvider>(
            &args.iter().map(|s| (*s).to_owned()).collect::<Vec<_>>(),
            piped,
        )
    }
    fn proposed(args: &[&str], piped: bool) -> serde_json::Value {
        let CommandRunOutcome::Proposed {
            capability,
            input,
            secret_use,
            memory,
        } = command(args, piped)
        else {
            panic!("expected proposal")
        };
        assert_eq!(capability.as_str(), "python.eval");
        assert!(secret_use.is_none());
        assert!(memory.is_none());
        input
    }
    #[test]
    fn pure_proposal_does_not_consume_script_and_preserves_piped_data_for_dash_c() {
        assert_eq!(
            proposed(&["-"], true),
            json!({"script":"", "stdin_script":true})
        );
        assert_eq!(proposed(&[], true), proposed(&["-"], true));
        assert_eq!(
            proposed(&["-c", "print(42)"], true),
            json!({"script":"print(42)"})
        );
        assert_eq!(proposed(&["-c", "-1"], true), json!({"script":"-1"}));
        let CommandRunOutcome::Proposed {
            capability, input, ..
        } = command(&["sql", "-c", "import sqlite3"], false)
        else {
            panic!("sql must propose")
        };
        assert_eq!(capability.as_str(), "python.sqlite-eval");
        assert_eq!(input, json!({"script":"import sqlite3"}));
        let CommandRunOutcome::Proposed {
            capability, input, ..
        } = command(&["sql", "-"], true)
        else {
            panic!("sql stdin must propose")
        };
        assert_eq!(capability.as_str(), "python.sqlite-eval");
        assert_eq!(input, json!({"script":"", "stdin_script":true}));
    }
    #[test]
    fn declined_inputs_and_help_are_safe() {
        for args in [
            &["-c"][..],
            &["script.py"],
            &["-c", "x", "-"],
            &["sql", "file.py"],
            &["-c", "x", "sql", "-c", "print(1)"],
        ] {
            assert!(
                matches!(
                    command(args, false),
                    CommandRunOutcome::Rendered { status: 2, .. }
                ),
                "{args:?}: {:?}",
                command(args, false)
            );
        }
        assert!(matches!(
            command(&["sql", "-c", "x", "-"], false),
            CommandRunOutcome::Failed { .. }
        ));
        assert!(matches!(
            command(&["-"], false),
            CommandRunOutcome::Failed { .. }
        ));
        let CommandRunOutcome::Rendered {
            status: 0, stdout, ..
        } = command(&["--help"], false)
        else {
            panic!("expected safe help")
        };
        assert!(
            stdout.starts_with(
                "Run one Python 3 script with broker-granted HTTP in a fresh RustPython 0.5.0 VM"
            ) || stdout
                .starts_with("Run one Python 3 script in a fresh, constrained RustPython 0.5.0 VM"),
            "{stdout}"
        );
        let CommandRunOutcome::Rendered {
            status: 0,
            stdout: sql_help,
            ..
        } = command(&["sql", "--help"], false)
        else {
            panic!("expected safe SQL help")
        };
        for phrase in [
            "sqlite3.Error",
            "sqlite3.OperationalError",
            "sqlite3.ProgrammingError",
            "sqlite3.IntegrityError",
            "connect()",
            "execute(sql, tuple)",
            "executemany(sql, list of tuples)",
            "at most 256 tuples, all or nothing",
            "fetchone()",
            "fetchall()",
            "commit()",
            "rollback()",
            "close()",
            "256 rows / 128 KiB",
            "http not granted",
            "spawn not granted",
        ] {
            assert!(sql_help.contains(phrase), "{phrase}: {sql_help}");
        }
        for phrase in [
            "Starts in a few milliseconds.",
            "Good for joining the answers of several commands, JSON with conditions, counting, dates and tables.",
            "sql",
            "RustPython 0.5.0",
            "dekopon_numeric",
            "time (wall/monotonic; UTC gmtime/localtime/strftime/struct_time)",
            TABLES_HELP,
            "math",
            "collections",
            "itertools",
            "functools",
            "decimal",
            "fractions",
            "csv",
            "io (memory only)",
            "base64",
            "sys (exit, stdout, stderr only)",
        ] {
            assert!(stdout.contains(phrase), "{phrase}");
        }
        assert!(stdout.contains("`random` and `secrets` draw from the broker's OS entropy. No hashlib, hmac or ssl: do cryptography with credentials in a provider, not a script. Anything a script prints reaches the model and the trace."));
        for module in ["random", "secrets", "datetime", "statistics"] {
            assert!(stdout.contains(module));
        }
        let description = <crate::Eval as provider::Capability>::DESCRIPTION;
        for text in [
            &stdout[..],
            &sql_help,
            description,
            <crate::SqliteEval as provider::Capability>::DESCRIPTION,
        ] {
            for phrase in [
                "print()",
                "plain stdout",
                "4 MiB",
                "truncation notice on stderr",
                "TypeName: message",
                "stderr",
                "exit 1",
            ] {
                assert!(text.contains(phrase), "{phrase}: {text}");
            }
        }
        for text in [&stdout, &sql_help] {
            for phrase in ["4,194,304", "65,536", "sys.exit(status or message)"] {
                assert!(text.contains(phrase), "{phrase}: {text}");
            }
        }
        assert!(stdout.contains("python -c 'print(6 * 7)'"));
        assert!(sql_help.contains("python sql -c 'import sqlite3; print("));
        for phrase in [
            "dekopon_numeric",
            "invocation time, UTC datetime, statistics, broker-entropy random and secrets",
        ] {
            assert!(description.contains(phrase), "{phrase}: {description}");
        }
        assert_eq!(
            description.contains("dekopon_tables"),
            cfg!(feature = "tables")
        );
        for phrase in ["dekopon_requests", "dekopon_subshell"] {
            assert_eq!(
                description.contains(phrase),
                cfg!(feature = "http"),
                "{phrase}: {description}"
            );
        }
        #[cfg(feature = "http")]
        for phrase in [
            "r.headers",
            "128 KiB",
            "fails the whole invocation even if caught",
            "error text is in stderr or stdout",
            "dekopon_subshell.run",
            "INHERIT",
            "status 70",
            "No input= bytes",
            "stdout is capped at 4 MiB (4,194,304 bytes)",
            "stderr is capped at 65,536 bytes",
            "There is no open()",
            "read a saved file with run(\"fs cat PATH\").stdout",
            "run_all([script, ...])",
            "in the order given",
            "Check each returncode and truncated first",
            "go on as background jobs",
            "some bytes were replaced",
        ] {
            assert!(stdout.contains(phrase), "{phrase}");
        }
    }
}
