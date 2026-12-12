pub fn report(n: u64) -> String {
    let total = alpha::sum_of_squares(n);
    let sum = alpha::checksum(total.to_string().as_bytes());
    format!("{n} -> {total} ({sum:08x})")
}
