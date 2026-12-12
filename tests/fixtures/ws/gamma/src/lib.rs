use xmacro::Named;

#[derive(Named)]
pub struct Ledger {
    pub lines: Vec<String>,
}

impl Ledger {
    pub fn build(upto: u64) -> Self {
        Ledger { lines: (1..=upto).map(beta::report).collect() }
    }
}
