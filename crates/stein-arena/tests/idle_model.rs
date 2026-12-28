//! `take_idle` and `take` against a plain model that looks at every chunk.
#![allow(clippy::unwrap_used)]
use stein_arena::{Chunks, Run};

fn naive_idle(used: &[bool], taken: &[bool], keep: u32) -> Option<Run> {
    let idle = |at: usize| used[at] && !taken[at];
    let count = (0..used.len()).filter(|at| idle(*at)).count() as u32;
    let most = count.checked_sub(keep).filter(|most| *most > 0)?;
    let last = (0..used.len()).rev().find(|at| idle(*at))?;
    let run = (0..=last)
        .rev()
        .take(most as usize)
        .take_while(|at| idle(*at))
        .count();
    Some(Run {
        at: (last + 1 - run) as u32,
        count: run as u32,
    })
}

fn naive_take(taken: &[bool], count: usize) -> Option<Run> {
    let at = (0..=taken.len().checked_sub(count)?)
        .find(|at| !taken[*at..*at + count].contains(&true))?;
    Some(Run {
        at: at as u32,
        count: count as u32,
    })
}

#[test]
fn runs_match_a_plain_scan() {
    let mut seed = 0x1234_5678_9abc_def1u64;
    let mut next = move |below: u64| {
        seed ^= seed << 13;
        seed ^= seed >> 7;
        seed ^= seed << 17;
        seed % below
    };
    for total in [1usize, 63, 64, 65, 200] {
        let mut chunks = Chunks::reserve(total << 12, 4096).unwrap();
        let total = chunks.total() as usize;
        let (mut used, mut taken) = (vec![false; total], vec![false; total]);
        let mut out: Vec<Run> = Vec::new();
        for _ in 0..if cfg!(miri) { 200 } else { 40_000 } {
            match next(5) {
                0 | 1 => {
                    let count = 1 + next(90) as usize;
                    let got = chunks.take(count as u32);
                    assert_eq!(got, naive_take(&taken, count));
                    if let Some(run) = got {
                        for at in run.at..run.at + run.count {
                            (used[at as usize], taken[at as usize]) = (true, true);
                        }
                        out.push(run);
                    }
                }
                2 | 3 if !out.is_empty() => {
                    let run = out.swap_remove(next(out.len() as u64) as usize);
                    chunks.give(run).unwrap();
                    taken[run.at as usize..(run.at + run.count) as usize].fill(false);
                }
                _ => {
                    let keep = next(70) as u32;
                    let got = chunks.take_idle(keep);
                    assert_eq!(got, naive_idle(&used, &taken, keep));
                    if let Some(run) = got {
                        chunks.give_discarded(run);
                        used[run.at as usize..(run.at + run.count) as usize].fill(false);
                    }
                }
            }
        }
    }
}
