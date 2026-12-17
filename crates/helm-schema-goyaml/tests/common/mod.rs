//! Resident pinned-Go oracle and canonical comparison helpers.

use color_eyre::eyre::{self, OptionExt as _};

mod wire;
pub(super) use wire::{compare, encoded};

pub(super) const STRUCTURAL: &[u8] = b" \n-?:,[]{}#|>'\"\\";

pub(super) const WIDE: &[u8] = b" \n-?:,[]{}#|>'\"\\\t\r0123456789&*!%@.~`anux";

pub(super) fn words(
    alphabet: &[u8],
    max: usize,
    mut visit: impl FnMut(&[u8]) -> eyre::Result<()>,
) -> eyre::Result<u64> {
    let mut count = 0;
    for length in 0..=max {
        let mut digits = vec![0; length];
        loop {
            let input: Vec<_> = digits
                .iter()
                .map(|index| {
                    alphabet
                        .get(*index)
                        .copied()
                        .ok_or_eyre("invalid exhaustive alphabet index")
                })
                .collect::<eyre::Result<_>>()?;
            visit(&input)?;
            count += 1;
            let mut carry = true;
            for digit in digits.iter_mut().rev() {
                *digit += 1;
                if *digit < alphabet.len() {
                    carry = false;
                    break;
                }
                *digit = 0;
            }
            if carry {
                break;
            }
        }
    }
    Ok(count)
}

mod control;
mod reader_oracle;
