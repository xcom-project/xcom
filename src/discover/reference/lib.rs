//! The reference crate `xcom doctor` compiles on home and on a worker. Its
//! cost is monomorphised std code, like the crates xcom places: every
//! module below instantiates its own collections and iterators.

use std::collections::{BTreeMap, HashMap};
use std::fmt::Write;

macro_rules! family {
    ($($module:ident: $num:ty),* $(,)?) => {$(
        pub mod $module {
            use super::*;

            #[derive(Debug, Clone, PartialEq)]
            pub struct Item {
                pub id: $num,
                pub label: String,
                pub weights: Vec<$num>,
            }

            pub fn build(count: $num) -> Vec<Item> {
                (0..count)
                    .map(|id| Item {
                        id,
                        label: format!("{}-{id}", stringify!($module)),
                        weights: (0..8).map(|k| id.wrapping_mul(k as $num)).collect(),
                    })
                    .collect()
            }

            pub fn groups(items: &[Item]) -> BTreeMap<$num, Vec<String>> {
                let mut groups: BTreeMap<$num, Vec<String>> = BTreeMap::new();
                for item in items {
                    let key = item.weights.iter().fold(0 as $num, |a, w| a.wrapping_add(*w)) % 7;
                    groups.entry(key).or_default().push(item.label.clone());
                }
                groups
            }

            pub fn tally(items: &[Item]) -> HashMap<String, $num> {
                items
                    .iter()
                    .map(|i| (i.label.clone(), i.weights.iter().copied().max().unwrap_or(0)))
                    .collect()
            }

            pub fn report(items: &[Item]) -> String {
                let mut out = String::new();
                for (key, labels) in groups(items) {
                    let _ = writeln!(out, "{key}: {}", labels.join(","));
                }
                let mut counts: Vec<_> = tally(items).into_iter().collect();
                counts.sort();
                let _ = write!(out, "{counts:?}");
                out
            }
        }
    )*};
}

family!(m01: u32, m02: i64);

pub fn everything() -> usize {
    m01::report(&m01::build(9)).len() + m02::report(&m02::build(9)).len()
}
