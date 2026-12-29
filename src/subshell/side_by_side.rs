//! Several scripts at once, as background jobs of one child script, and what each one did.
use std::{
    collections::{BTreeMap, TryReserveError},
    fmt::Write,
};

use super::{Answer, Child, SpawnFailure};
use crate::limits::{SCRIPT_BYTES, STDOUT_BYTES};

/// The shell remembers this many finished jobs. A script with more could lose the first ones.
const JOBS: usize = 256;

/// Ends the `stderr` of a script whose result never came.
const NO_RESULT: &str = "run_all: the shell stopped before this script's result came back. It may have run; stdout is the shell's last output.\n";

/// Runs every script and returns the answers in the order given. `run` runs one child to its end
/// and keeps a number of bytes of its stdout.
///
/// Each child starts as many of the waiting scripts as there are free job slots. When it starts
/// none, because no slot is free or a script does not parse, the first runs as a child of its own.
/// A script that was started, or may have been, is never run again.
pub(super) fn gather(
    scripts: &[&str],
    mut run: impl FnMut(&str, usize) -> Result<Child, SpawnFailure>,
) -> Result<Vec<Answer>, SpawnFailure> {
    let mut answers = Answers::default();
    let mut waiting: Vec<usize> = (0..scripts.len()).collect();
    while let Some(first) = waiting.first().copied() {
        let pieces: Vec<&str> = waiting.iter().map(|index| scripts[*index]).collect();
        if let Some(script) = joined(&pieces) {
            // Past the scripts' own output there is a short header for each.
            let child = run(&script, STDOUT_BYTES + SCRIPT_BYTES)?;
            let (mut started, rest) = split(&child.stdout, pieces.len());
            // Only a script that found no free slot (0) or did not parse (2) surely started none.
            // A shell that panics loses what it printed, and its jobs go on.
            if started.is_empty() && !matches!(child.status, 0 | 2) {
                started = (0..pieces.len()).map(|n| (n, None)).collect();
            }
            for (n, piece) in &started {
                let (size, answer) = match piece {
                    Some(piece) => piece.answer(&child.stderr)?,
                    None => {
                        let mut stderr = child.stderr.clone();
                        if !stderr.is_empty() && !stderr.ends_with('\n') {
                            stderr.push('\n');
                        }
                        stderr.push_str(NO_RESULT);
                        let status = child.status.max(1);
                        let answer = Answer::read(status, rest, STDOUT_BYTES, &stderr)?;
                        (rest.len(), answer)
                    }
                };
                answers.add(waiting[*n], size, answer);
            }
            if !started.is_empty() {
                let mut n = 0..;
                waiting.retain(|_| n.next().is_some_and(|n| !started.contains_key(&n)));
                continue;
            }
        }
        let child = run(scripts[first], STDOUT_BYTES)?;
        let answer = Answer::read(child.status, &child.stdout, STDOUT_BYTES, &child.stderr)?;
        answers.add(first, child.stdout.len(), answer);
        waiting.remove(0);
    }
    Ok(answers
        .ran
        .into_values()
        .map(|(_, answer)| answer)
        .collect())
}

/// The answers so far, by index, each with the size its output had. Together they keep 4 MiB of
/// text: the largest is cut first, so one big answer leaves the others whole.
#[derive(Default)]
struct Answers {
    ran: BTreeMap<usize, (usize, Answer)>,
    bytes: usize,
}

impl Answers {
    fn add(&mut self, index: usize, size: usize, answer: Answer) {
        self.bytes += answer.stdout.len();
        let size = size.max(answer.stdout.len());
        self.ran.insert(index, (size, answer));
        while self.bytes > STDOUT_BYTES {
            let Some((_, largest)) = self
                .ran
                .values_mut()
                .filter(|(_, answer)| !answer.stdout.is_empty())
                .max_by_key(|(size, _)| *size)
            else {
                break;
            };
            self.bytes -= largest.cut(self.bytes - STDOUT_BYTES);
        }
    }
}

/// As many of the first `scripts` as fit in one script, or `None` for fewer than two.
///
/// It starts jobs until no slot is free, because a job that then ran in the foreground would take
/// every result with it if it hit a limit. Each writes to its own file, because the shell shows
/// only part of what a job prints. A second file gets what the shell says when it ends a job early.
///
/// It prints `<index>` on a line when it starts a job. For a job that has ended it prints `<bytes
/// sent> <bytes written> <end bytes> <index> <status>` on a line, then both files. A small one
/// goes out as soon as it is waited for, so it is safe if the shell then stops. The others follow,
/// smallest first, in what is left of 4 MiB and the one byte that shows a cut. A job that the shell
/// had to stop, for its time or its memory, hands no file back, so an empty one stands in.
fn joined(scripts: &[&str]) -> Option<String> {
    // No script may touch the files and variables used here.
    let mut own = "run_all".to_owned();
    while scripts.iter().any(|script| script.contains(&own)) {
        own.push('_');
    }
    let room = STDOUT_BYTES + 1;
    // Cutting a file holds it twice, so a larger one is left whole.
    let cuttable = 3 * STDOUT_BYTES;
    let finish = format!(
        r#"done
{own}_left={room}
{own}_print() {{
{own}_sent=$1
if [ $1 -gt ${own}_left ]; then {own}_sent=${own}_left; fi
{own}_left=$(({own}_left - {own}_sent))
echo ${own}_sent $1 $2 $3 $4
head -c ${own}_sent {own}_out_$3
cat {own}_end_$3
}}
{own}_ended() {{
if [ $1 -le $(({room} / {own}_count)) ]; then {own}_print $1 $2 $3 $4; else echo $1 $2 $3 $4 >>{own}_big; fi
}}
{own}_rest() {{
while [ $# -gt 3 ]; do
{own}_print $1 $2 $3 $4
shift 4
done
}}
: >{own}_big
{own}_next=0
while [ ${own}_next -lt ${own}_count ]; do
wait ${{{own}_jobs[${own}_next]}} 2>>{own}_end_${own}_next
{own}_status=$?
: >>{own}_out_${own}_next
{own}_ended $(wc -c {own}_out_${own}_next) $(wc -c {own}_end_${own}_next) ${own}_next ${own}_status
{own}_next=$(({own}_next + 1))
done
{own}_rest $(sort -n {own}_big)
"#
    );
    let mut script = format!("{own}_count=0\nfor {own}_once in x; do\n");
    let mut fitted = 0;
    for (n, piece) in scripts.iter().take(JOBS).enumerate() {
        let before = script.len();
        let (open, close) = brackets(n);
        // `true` is there for a script that is empty or only a comment. Output past the limit is
        // dropped in the job, because the parent holds what every job wrote. A script that ends
        // with `exit` skips that, and so does more than the job could copy. Clear the shell's
        // job announcement before wait delivers the job's diagnostics to the same file.
        _ = write!(
            script,
            r#"jobs 2>{own}_room >/dev/null
case $(cat {own}_room) in "0 of "*) break;; esac
echo {n}
{{ {{ {open}{{
true
{piece}
}} >{own}_out_{n} 2>&1
{own}_status=$?
{own}_size=$(wc -c {own}_out_{n})
if [ ${own}_size -gt {room} ] && [ ${own}_size -le {cuttable} ]; then
head -c {room} {own}_out_{n} >{own}_cut
cat {own}_cut >{own}_out_{n}
: >{own}_cut
fi
exit ${own}_status
{close}}} & }} >{own}_end_{n} 2>&1
: >{own}_end_{n}
{own}_jobs[{n}]=$!
{own}_count={}
"#,
            n + 1
        );
        if script.len() + finish.len() > SCRIPT_BYTES {
            script.truncate(before);
            break;
        }
        fitted += 1;
    }
    script.push_str(&finish);
    (fitted > 1).then_some(script)
}

/// What goes around the script at `index`, different for each. A here-document or a quote that one
/// script leaves open can end in a later one, whose lines would then run in the first one's job and
/// again in their own. The later one's brackets don't close the first one's, so nothing parses.
fn brackets(index: usize) -> (String, String) {
    let (mut open, mut close) = (String::new(), String::new());
    for bit in 0..JOBS.ilog2() {
        let (left, right) = if index >> bit & 1 == 0 {
            ("{ ", "}; ")
        } else {
            ("if true; then ", "fi; ")
        };
        open.push_str(left);
        close.insert_str(0, right);
    }
    (open, close)
}

/// What one job did.
#[derive(Debug, Eq, PartialEq)]
struct Piece<'a> {
    status: u8,
    /// How much of its output was sent, and how much there was.
    sent: usize,
    written: usize,
    /// The output that was sent, then what the shell said when it ended the job early.
    stdout: &'a [u8],
}

impl Piece<'_> {
    /// The answer, and the size its output had.
    fn answer(&self, stderr: &str) -> Result<(usize, Answer), TryReserveError> {
        if self.sent < self.written {
            // Without the last byte the text ends in a cut, never in a replacement.
            let (stdout, limit) = (&self.stdout[..self.sent], self.sent.saturating_sub(1));
            let mut answer = Answer::read(self.status, stdout, limit, stderr)?;
            answer.truncated = true;
            return Ok((self.written, answer));
        }
        let mut answer = Answer::read(self.status, self.stdout, STDOUT_BYTES, stderr)?;
        let text = &mut answer.stdout;
        if !answer.truncated && !text.is_empty() && !text.ends_with('\n') {
            text.try_reserve_exact(1)?;
            text.push('\n');
        }
        Ok((self.stdout.len(), answer))
    }
}

/// Those of `count` scripts that say they started, each with what it did if that came back, and whatever
/// follows the last result.
fn split(stdout: &[u8], count: usize) -> (BTreeMap<usize, Option<Piece<'_>>>, &[u8]) {
    let mut started = BTreeMap::new();
    let mut rest = stdout;
    while let Some((index, piece, after)) = next(rest) {
        let expected = match (&piece, started.get(&index)) {
            (None, None) => index < count,
            (Some(_), Some(None)) => true,
            (None, Some(_)) | (Some(_), None | Some(Some(_))) => false,
        };
        if !expected {
            break;
        }
        started.insert(index, piece);
        rest = after;
    }
    (started, rest)
}

fn next(stdout: &[u8]) -> Option<(usize, Option<Piece<'_>>, &[u8])> {
    let line = stdout.iter().position(|byte| *byte == b'\n')?;
    let words: Vec<usize> = str::from_utf8(&stdout[..line])
        .ok()?
        .split(' ')
        .map(|word| word.parse().ok())
        .collect::<Option<_>>()?;
    let rest = &stdout[line + 1..];
    match words[..] {
        [index] => Some((index, None, rest)),
        [sent, written, end, index, status] => {
            let (stdout, rest) = rest.split_at_checked(sent.checked_add(end)?)?;
            let piece = Piece {
                status: status.try_into().ok()?,
                sent,
                written,
                stdout,
            };
            Some((index, Some(piece), rest))
        }
        _ => None,
    }
}
