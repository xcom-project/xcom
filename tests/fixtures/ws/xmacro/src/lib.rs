use proc_macro::{TokenStream, TokenTree};

/// Derives `fn type_name() -> &'static str` without syn, so the fixture
/// builds offline with no registry crates.
#[proc_macro_derive(Named)]
pub fn derive_named(input: TokenStream) -> TokenStream {
    let name = type_name(input);
    format!("impl {name} {{ pub fn type_name() -> &'static str {{ \"{name}\" }} }}")
        .parse()
        .expect("generated impl parses")
}

fn type_name(input: TokenStream) -> String {
    let mut tokens = input.into_iter();
    while let Some(token) = tokens.next() {
        if let TokenTree::Ident(ident) = &token {
            if matches!(ident.to_string().as_str(), "struct" | "enum") {
                return tokens.next().expect("a name follows struct").to_string();
            }
        }
    }
    panic!("Named derives only on a struct or enum");
}
