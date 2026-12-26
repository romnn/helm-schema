//! Which arm of a laid-out chunk stops the YAML reader.
//!
//! All optional arms of a file are read together, so one arm the reader refuses hides the whole
//! chunk. The arm to blame is found by reading the chunk again without it: an arm is to blame only
//! if the reader then accepts the text that stopped it.

use std::cell::Cell;
use std::cmp::Reverse;
use std::rc::Rc;

use helm_schema_syntax::{Skeleton, Span, first_document_ownership_with_error_line};

use super::super::FrozenTest;

/// The bytes one outcome of a decision prints in a chunk.
pub(super) struct LaidArm {
    pub(super) span: Span,
    pub(super) decision: Rc<FrozenTest>,
    pub(super) taken: bool,
    /// Whether a placeholder stands for the texts of both outcomes.
    pub(super) stand_in: bool,
}

pub(super) struct Blame {
    pub(super) decision: Rc<FrozenTest>,
    pub(super) taken: bool,
    /// Both outcomes need a layout of their own: the chunk also reads without another arm, so the
    /// two exclude each other, or the text that is refused is not the arm's own. Otherwise no
    /// reading of the chunk holds the arm.
    pub(super) fork: bool,
}

/// How many arms before the problem are tried one by one when leaving out all of them together
/// does not help.
const SINGLE_TRIALS: usize = 16;

/// A chunk the reader refuses, with every arm laid out in it.
pub(super) struct RefusedChunk<'a> {
    text: &'a str,
    /// The byte offset of the token the reader refused.
    problem: usize,
    arms: Vec<LaidArm>,
    reads: Cell<usize>,
}

impl<'a> RefusedChunk<'a> {
    pub(super) fn new(text: &'a str, problem: usize, arms: Vec<LaidArm>) -> Self {
        Self {
            text,
            problem: problem.min(text.len()),
            arms,
            reads: Cell::new(0),
        }
    }

    /// The arm to blame, searched from the problem backwards. A search reads the chunk at most
    /// `2 log2(n) + 2` times for the `n` arms before the problem, [`SINGLE_TRIALS`] times for
    /// single arms, and up to as often again for each arm around the problem; blaming takes two
    /// searches, and [`SINGLE_TRIALS`] reads for each block it goes into.
    pub(super) fn blame(&self) -> Option<Blame> {
        let Some((index, arm)) = self.search() else {
            tracing::debug!(
                target: "helm_schema_ir::value::yaml::superpose",
                arms = self.arms.len(),
                reads = self.reads.get(),
                bytes = self.text.len(),
                refused = ?self.text.get(self.problem..).map(|rest| rest.lines().next()),
                "no arm stops the reader"
            );
            return None;
        };
        let fork = arm.stand_in
            || self
                .sufficient(&|other| {
                    encloses(other.span, arm.span)
                        || encloses(arm.span, other.span)
                        || (Rc::ptr_eq(&other.decision, &arm.decision) && other.taken == arm.taken)
                })
                .is_some();
        tracing::debug!(
            target: "helm_schema_ir::value::yaml::superpose",
            index,
            arms = self.arms.len(),
            decision_id = arm.decision.id,
            taken = arm.taken,
            fork,
            reads = self.reads.get(),
            bytes = self.text.len(),
            arm = ?self.text.get(arm.span.start..arm.span.end.min(arm.span.start + 120)),
            refused = ?self.text.get(self.problem..).map(|rest| rest.lines().next()),
            "arm stops the reader"
        );
        Some(Blame {
            decision: Rc::clone(&arm.decision),
            taken: arm.taken,
            fork,
        })
    }

    /// The innermost arm without which the reader gets on. A block can end behind the block
    /// inside it that is to blame, so the arms inside the one found first are tried as well.
    fn search(&self) -> Option<(usize, &LaidArm)> {
        let mut found = self.sufficient(&|_| false)?;
        loop {
            let mut inside: Vec<(usize, &LaidArm)> = self
                .arms
                .iter()
                .enumerate()
                .filter(|(_, arm)| {
                    arm.span.start < arm.span.end
                        && arm.span != found.1.span
                        && encloses(found.1.span, arm.span)
                })
                .collect();
            inside.sort_by_key(|(index, arm)| {
                (Reverse(arm.span.end), Reverse(arm.span.start), *index)
            });
            let Some(inner) = inside
                .into_iter()
                .take(SINGLE_TRIALS)
                .find(|arm| self.accepted_without(std::slice::from_ref(arm)))
            else {
                return Some(found);
            };
            found = inner;
        }
    }

    fn sufficient(&self, excluded: &dyn Fn(&LaidArm) -> bool) -> Option<(usize, &LaidArm)> {
        let candidates = || {
            self.arms
                .iter()
                .enumerate()
                .filter(|(_, arm)| arm.span.start < arm.span.end && !excluded(arm))
        };
        // Text before the problem is unchanged up to the nearest arm that is left out, so leaving
        // out more arms only moves the first difference further back.
        let mut before: Vec<(usize, &LaidArm)> = candidates()
            .filter(|(_, arm)| arm.span.end <= self.problem)
            .collect();
        before.sort_by_key(|(index, arm)| (Reverse(arm.span.end), Reverse(arm.span.start), *index));
        let accepts = |count: usize| {
            before
                .get(..count)
                .is_some_and(|nearest| self.accepted_without(nearest))
        };
        let mut refused = 0_usize;
        let mut count = 1_usize;
        while count <= before.len() {
            if accepts(count) {
                while count - refused > 1 {
                    let middle = refused + (count - refused) / 2;
                    if accepts(middle) {
                        count = middle;
                    } else {
                        refused = middle;
                    }
                }
                return before.get(count - 1).copied();
            }
            refused = count;
            if count == before.len() {
                break;
            }
            count = (count * 2).min(before.len());
        }
        if let Some(found) = before
            .iter()
            .skip(1)
            .take(SINGLE_TRIALS)
            .find(|arm| self.accepted_without(std::slice::from_ref(*arm)))
        {
            return Some(*found);
        }
        let mut around: Vec<(usize, &LaidArm)> = candidates()
            .filter(|(_, arm)| arm.span.start <= self.problem && self.problem < arm.span.end)
            .collect();
        around.sort_by_key(|(index, arm)| (arm.span.end - arm.span.start, *index));
        around.into_iter().find(|arm| {
            // Another arm may print the text that then stands in its place, and be refused for the
            // same reason: a run of entries whose parent is not printed.
            let mut left_out = vec![*arm];
            while left_out.len() <= SINGLE_TRIALS {
                let Some(refused) = self.refused_without(&left_out) else {
                    return true;
                };
                let Some(next) = candidates()
                    .filter(|(_, next)| {
                        arm.1.span.end <= next.span.start
                            && next.span.start <= refused
                            && refused < next.span.end
                            && !left_out.iter().any(|(_, out)| std::ptr::eq(*out, *next))
                    })
                    .min_by_key(|(index, next)| (next.span.end - next.span.start, *index))
                else {
                    return false;
                };
                left_out.push(next);
            }
            false
        })
    }

    fn accepted_without(&self, arms: &[(usize, &LaidArm)]) -> bool {
        self.refused_without(arms).is_none()
    }

    /// The token the reader refuses once `arms` print nothing, or `None` where it gets past the
    /// refused one. When an arm prints that token itself, it must accept the text that then stands
    /// in its place.
    fn refused_without(&self, arms: &[(usize, &LaidArm)]) -> Option<usize> {
        self.reads.set(self.reads.get() + 1);
        let mut removed: Vec<Span> = self
            .arms
            .iter()
            .filter(|laid| {
                arms.iter().any(|(_, arm)| {
                    Rc::ptr_eq(&laid.decision, &arm.decision) && laid.taken == arm.taken
                })
            })
            .map(|laid| laid.span)
            .collect();
        removed.sort_by_key(|span| (span.start, span.end));
        let mut text = String::with_capacity(self.text.len());
        // Where each kept run starts in the shortened text and in the chunk.
        let mut runs = Vec::with_capacity(removed.len() + 1);
        let mut at = 0_usize;
        let mut must_accept = self.problem;
        for span in removed {
            if span.end <= at {
                continue;
            }
            if at < span.start {
                runs.push((text.len(), at));
                text.push_str(self.text.get(at..span.start).unwrap_or_default());
            }
            if span.start <= must_accept && must_accept < span.end {
                must_accept = next_content(self.text, span.end);
            }
            at = span.end;
        }
        runs.push((text.len(), at));
        text.push_str(self.text.get(at..).unwrap_or_default());
        let refusal = first_document_ownership_with_error_line(Skeleton {
            text,
            segments: Vec::new(),
        })
        .err()?;
        // An error without a position says nothing about the text before it.
        let refused = refusal.offset.map_or(must_accept, |offset| {
            runs.iter()
                .rev()
                .find(|(start, _)| *start <= offset)
                .map_or(must_accept, |(start, origin)| origin + (offset - start))
        });
        (refused <= must_accept).then_some(refused)
    }
}

fn encloses(outer: Span, inner: Span) -> bool {
    outer.start <= inner.start && inner.end <= outer.end
}

/// The offset of the first byte at or after `from` that is neither blank nor in a comment line.
fn next_content(text: &str, from: usize) -> usize {
    let mut offset = from;
    for line in text.get(from..).unwrap_or_default().split_inclusive('\n') {
        let blank = line.len() - line.trim_start().len();
        if blank < line.len() && !line.trim_start().starts_with('#') {
            return offset + blank;
        }
        offset += line.len();
    }
    text.len()
}
