// M10 sweep kernel: one seed in, one 64-bit hash out, integer arithmetic only,
// so the answer is the same on every x86_64 CPU. A dependent chain through a
// 256 KiB table keeps it to one thread and out of SIMD, so a process is one
// thread of work whatever the box. Usage: m10_kernel SEED [ROUNDS].
fn main() {
    let mut args = std::env::args().skip(1);
    let seed: u64 = args.next().and_then(|s| s.parse().ok()).expect("usage: m10_kernel SEED [ROUNDS]");
    let rounds: u64 = args.next().and_then(|s| s.parse().ok()).unwrap_or(450_000_000);
    let mut table = vec![0u64; 32 * 1024];
    let mut x = seed ^ 0x9E37_79B9_7F4A_7C15;
    for t in table.iter_mut() {
        x = x.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = x;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        *t = z ^ (z >> 31);
    }
    let mask = table.len() - 1;
    let mut acc = seed;
    for _ in 0..rounds {
        let i = (acc as usize) & mask;
        acc = (acc ^ table[i]).wrapping_mul(0xD6E8_FEB8_6659_FD93).rotate_left(29) ^ (acc >> 17);
        table[i] = acc;
    }
    println!("{seed} {acc:016x}");
}
