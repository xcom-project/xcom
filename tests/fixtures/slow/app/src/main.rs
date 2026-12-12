fn main() {
    let all = spin1::early() ^ spin2::early() ^ spin3::early() ^ spin4::early();
    println!("{all:x}");
}
