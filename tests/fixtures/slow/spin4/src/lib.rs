//! Takes seconds to compile, so a placed rustc is still running when the
//! M6 bench kills its worker. The lint on `early` is emitted before the
//! const evaluation, so cargo has read part of the output by then.
#![allow(long_running_const_eval)]

pub static SPIN: u64 = {
    let mut i = 0u64;
    let mut acc = 0x9e37_79b9_7f4a_7c15u64 ^ 4;
    while i < 400_000 {
        acc = acc.rotate_left(5) ^ i.wrapping_mul(0x2545_f491_4f6c_dd1d);
        i += 1;
    }
    acc
};

#[rustfmt::skip]
pub fn early() -> u64 { (SPIN) }
