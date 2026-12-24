//! One shell script that runs several at once as the shell's own background jobs, and how to read
//! back what each one did.
use std::fmt::Write;

use crate::limits::{SCRIPT_BYTES, STDOUT_BYTES};

/// The shell remembers this many finished jobs. A script with more could lose the first ones.
const JOBS: usize = 256;

/// `scripts` as one script, or `None` when they are better run one at a time.
///
/// Each runs in a job that writes to its own file, because the shell shows only part of what a job
/// prints. A second file gets what the shell says when it ends a job early. After the waits, the
/// script prints for each job `<bytes> <end bytes> <index> <status>` on a line, then both files.
/// The smallest go first, so one big answer is cut and the others stay whole. It has no pipeline of
/// its own: each stage takes 2 MiB of the memory that also holds the files.
pub(super) fn joined(scripts: &[&str]) -> Option<String> {
    if !(2..=JOBS).contains(&scripts.len()) {
        return None;
    }
    let mut starts = String::new();
    let mut waits = String::new();
    for (n, script) in scripts.iter().enumerate() {
        // `true` is there for a script that is empty or only a comment.
        _ = write!(
            starts,
            "{{ {{\ntrue\n{script}\n}} >run_all_out_{n} 2>&1 & }} >run_all_end_{n} 2>/dev/null\nrun_all_job_{n}=$!\n"
        );
        _ = write!(
            waits,
            "wait $run_all_job_{n} 2>>run_all_end_{n}
run_all_status=$?
echo $(wc -c run_all_out_{n}) $(wc -c run_all_end_{n}) {n} $run_all_status >>run_all_order
"
        );
    }
    let script = format!(
        "{starts}{waits}run_all_print() {{
left={STDOUT_BYTES}
while [ $# -gt 0 ]; do
echo $1 $2 $3 $4
head -c $((left + 1)) run_all_out_$3
cat run_all_end_$3
left=$((left - $1))
if [ $left -lt 0 ]; then left=0; fi
shift 4
done
}}
run_all_print $(sort -n run_all_order)
"
    );
    (script.len() <= SCRIPT_BYTES).then_some(script)
}

/// Whether the shell refused the script before running any of it. A spent call budget also ends
/// with status 2, after commands have run.
pub(super) fn would_not_parse(status: u8, stdout: &[u8]) -> bool {
    status == 2 && stdout.starts_with(b"dekopon-shell: syntax error:")
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub(super) struct Piece<'a> {
    pub(super) status: u8,
    /// One byte more than `limit` when there was more.
    pub(super) stdout: &'a [u8],
    /// What is left of the 4 MiB that the scripts share.
    pub(super) limit: usize,
    /// What the shell said when it ended the job early.
    pub(super) end: &'a [u8],
}

/// What each of `count` scripts did, by index, and whatever follows the last result.
pub(super) fn split(stdout: &[u8], count: usize) -> (Vec<Option<Piece<'_>>>, &[u8]) {
    let mut found = vec![None; count];
    let mut rest = stdout;
    let mut left = STDOUT_BYTES;
    while let Some((index, piece, after)) = next(rest, left) {
        let Some(slot @ None) = found.get_mut(index) else {
            break;
        };
        left = left.saturating_sub(piece.stdout.len());
        *slot = Some(piece);
        rest = after;
    }
    (found, rest)
}

fn next(stdout: &[u8], limit: usize) -> Option<(usize, Piece<'_>, &[u8])> {
    let line = stdout.iter().position(|byte| *byte == b'\n')?;
    let mut words = str::from_utf8(&stdout[..line]).ok()?.splitn(4, ' ');
    let bytes: usize = words.next()?.parse().ok()?;
    let end = words.next()?.parse().ok()?;
    let index = words.next()?.parse().ok()?;
    let status = words.next()?.parse().ok()?;
    let (stdout, rest) = stdout[line + 1..].split_at_checked(bytes.min(limit + 1))?;
    let (end, rest) = rest.split_at_checked(end)?;
    Some((
        index,
        Piece {
            status,
            stdout,
            limit,
            end,
        },
        rest,
    ))
}
