//! What a shell would do with a command: find its program on PATH, and
//! write its words so that pasting the line gives the same argv. A word
//! with a character a person cannot see, such as a control or a bidi
//! override, is written `$'...'` with each such character as `\xHH` bytes,
//! which bash (3.2 and later), zsh and ksh read back.

use std::ffi::OsStr;
use std::os::unix::fs::PermissionsExt;
use std::path::PathBuf;

/// The first executable file called `name` in an absolute PATH directory.
/// Empty and relative entries are skipped, so the answer is always an
/// absolute path that does not depend on the current directory.
pub fn find(name: &str) -> Option<PathBuf> {
    find_in(&std::env::var_os("PATH")?, name)
}

fn find_in(path: &OsStr, name: &str) -> Option<PathBuf> {
    std::env::split_paths(path)
        .filter(|dir| dir.is_absolute())
        .map(|dir| dir.join(name))
        .find(|p| {
            p.metadata()
                .is_ok_and(|m| m.is_file() && m.permissions().mode() & 0o111 != 0)
        })
}

/// `words` as one line a shell reads back as the same words.
pub fn quote<S: AsRef<str>>(words: &[S]) -> String {
    let quoted: Vec<String> = words.iter().map(|w| quote_word(w.as_ref())).collect();
    quoted.join(" ")
}

fn quote_word(word: &str) -> String {
    let plain = |c: char| c.is_ascii_alphanumeric() || "@%+=:,./-_".contains(c);
    match () {
        _ if !word.is_empty() && word.chars().all(plain) => word.to_string(),
        _ if word.chars().any(unseen) => escaped(word),
        _ => format!("'{}'", word.replace('\'', r"'\''")),
    }
}

/// A character that shows as nothing, or that changes how the text around
/// it shows: a control (Cc), a format character (Cf, such as the bidi
/// overrides and zero-width spaces), or a line or paragraph separator.
fn unseen(c: char) -> bool {
    const FORMAT: &[(u32, u32)] = &[
        (0x00AD, 0x00AD),
        (0x0600, 0x0605),
        (0x061C, 0x061C),
        (0x06DD, 0x06DD),
        (0x070F, 0x070F),
        (0x0890, 0x0891),
        (0x08E2, 0x08E2),
        (0x180E, 0x180E),
        (0x200B, 0x200F),
        (0x2028, 0x202E),
        (0x2060, 0x2064),
        (0x2066, 0x206F),
        (0xFEFF, 0xFEFF),
        (0xFFF9, 0xFFFB),
        (0x110BD, 0x110BD),
        (0x110CD, 0x110CD),
        (0x13430, 0x1343F),
        (0x1BCA0, 0x1BCA3),
        (0x1D173, 0x1D17A),
        (0xE0001, 0xE0001),
        (0xE0020, 0xE007F),
    ];
    let code = u32::from(c);
    c.is_control() || FORMAT.iter().any(|&(lo, hi)| (lo..=hi).contains(&code))
}

/// `$'...'`, with every unseen character as its UTF-8 bytes in `\xHH`.
fn escaped(word: &str) -> String {
    let mut out = String::from("$'");
    for c in word.chars() {
        match c {
            '\'' => out.push_str(r"\'"),
            '\\' => out.push_str(r"\\"),
            c if unseen(c) => {
                let mut bytes = [0; 4];
                for b in c.encode_utf8(&mut bytes).bytes() {
                    out.push_str(&format!("\\x{b:02x}"));
                }
            }
            c => out.push(c),
        }
    }
    out.push('\'');
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn plain_words_stay_bare_and_the_rest_are_single_quoted() {
        assert_eq!(
            quote(&["apt-get", "install", "fuse3"]),
            "apt-get install fuse3"
        );
        assert_eq!(
            quote(&["sh", "-c", r#"echo 'a b' "c" $HOME"#, "x y", ""]),
            r#"sh -c 'echo '\''a b'\'' "c" $HOME' 'x y' ''"#
        );
    }

    #[test]
    fn an_unseen_character_is_written_as_its_bytes() {
        assert_eq!(
            quote(&["a\nb", "\u{1b}[2J", "x\u{202e}y", "z\u{200b}", "p\u{2029}"]),
            r"$'a\x0ab' $'\x1b[2J' $'x\xe2\x80\xaey' $'z\xe2\x80\x8b' $'p\xe2\x80\xa9'"
        );
        assert_eq!(quote(&["it's\u{feff}"]), r"$'it\'s\xef\xbb\xbf'");
        assert_eq!(quote(&["é ü"]), "'é ü'");
    }

    #[test]
    fn the_quoted_line_reads_back_as_the_same_words() {
        let words = ["a b", "it's", "*", "$x", "", "-c", r"back\slash"];
        let line = format!("printf '%s\\n' {}", quote(&words));
        let out = std::process::Command::new("sh")
            .args(["-c", &line])
            .output()
            .unwrap();
        let back: Vec<&str> = std::str::from_utf8(&out.stdout).unwrap().lines().collect();
        assert_eq!(back, words);
    }

    /// Tests run in the crate's root, where `scripts/` holds programs.
    #[test]
    fn a_path_entry_that_is_empty_or_relative_is_skipped() {
        let name = "check-test-isolation.sh";
        let relative = std::ffi::OsString::from(":scripts:.");
        assert_eq!(find_in(&relative, name), None);
        let root = std::env::current_dir().unwrap();
        let absolute = std::env::join_paths([root.join("scripts")]).unwrap();
        let found = find_in(&absolute, name).unwrap();
        assert!(found.is_absolute(), "{}", found.display());
    }
}
