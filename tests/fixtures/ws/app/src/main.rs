fn main() {
    let ledger = gamma::Ledger::build(5);
    println!("{}", gamma::Ledger::type_name());
    ledger.lines.iter().for_each(|line| println!("{line}"));
}
