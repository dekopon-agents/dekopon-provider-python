use std::{
    collections::{BTreeMap, TryReserveError},
    fmt::Write,
};

use super::{Answer, Child, SpawnFailure};
use crate::limits::{SCRIPT_BYTES, STDOUT_BYTES};

// The shell remembers this many finished jobs. A script with more could lose the first ones.
const JOBS: usize = 256;

const NO_RESULT: &str = "run_all: the shell stopped before this script's result came back. It may have run; stdout is the shell's last output.\n";

// A script that was started, or may have been, is never run again.
pub(super) fn gather(
    scripts: &[&str],
    mut run: impl FnMut(&str, usize) -> Result<Child, SpawnFailure>,
) -> Result<Vec<Answer>, SpawnFailure> {
    let mut answers = Answers::default();
    let mut waiting: Vec<usize> = (0..scripts.len()).collect();
    while let Some(first) = waiting.first().copied() {
        let pieces: Vec<&str> = waiting.iter().map(|index| scripts[*index]).collect();
        if let Some(script) = joined(&pieces) {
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

// The largest output is cut first, so that one big answer leaves the others whole.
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

// Start jobs only while a slot is free: a job run in the foreground takes every result with it when
// it hits a limit. Each writes to a file, because the shell shows only part of what a job prints.
// Small results go out as soon as they are waited for, in case the shell stops; a job the shell had
// to stop leaves no file.
fn joined(scripts: &[&str]) -> Option<String> {
    let mut own = "run_all".to_owned();
    while scripts.iter().any(|script| script.contains(&own)) {
        own.push('_');
    }
    let room = STDOUT_BYTES + 1;
    // Cutting a file holds it twice in memory, so leave a larger one whole.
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
        // `true` is for a script that is empty or only a comment. Drop extra output in the job,
        // because the parent holds what every job wrote. Clear the shell's job announcement before
        // `wait` writes the job's diagnostics to the same file.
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

// Different for each script: a quote or here-document that one leaves open could end in a later
// one, whose lines would then run twice. With other brackets nothing parses.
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

#[derive(Debug, Eq, PartialEq)]
struct Piece<'a> {
    status: u8,
    sent: usize,
    written: usize,
    stdout: &'a [u8],
}

impl Piece<'_> {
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
