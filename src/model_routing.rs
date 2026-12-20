use std::fmt::Write as _;
use std::sync::OnceLock;

use fancy_regex::Regex;
use sha2::{Digest, Sha256};

pub const BRIEF_MAX: usize = 16000;

static ROUTE_LINE: OnceLock<Regex> = OnceLock::new();

pub fn route_label(prompt: &str) -> Option<String> {
    let regex = ROUTE_LINE
        .get_or_init(|| {
            Regex::new(r"(?:^|(?<=[\n\r\u2028\u2029]))Route: ([^\u0009-\u000d\u0020\u00a0\u1680\u2000-\u200a\u2028\u2029\u202f\u205f\u3000\ufeff]+)[\u0009-\u000d\u0020\u00a0\u1680\u2000-\u200a\u2028\u2029\u202f\u205f\u3000\ufeff]*(?=[\n\r\u2028\u2029]|(?![\s\S]))").expect("route regex compiles")
        });
    let captures = regex.captures(prompt).ok()??;
    Some(captures.get(1)?.as_str().to_owned())
}

pub fn brief_sha(brief: &str) -> String {
    let mut units = 0;
    let mut end = brief.len();
    let mut ends_with_half_surrogate = false;
    for (index, character) in brief.char_indices() {
        let width = character.len_utf16();
        if units + width > BRIEF_MAX {
            end = index;
            ends_with_half_surrogate = width == 2;
            break;
        }
        units += width;
        if units == BRIEF_MAX {
            end = index + character.len_utf8();
            break;
        }
    }

    let mut hasher = Sha256::new();
    hasher.update(&brief.as_bytes()[..end]);
    if ends_with_half_surrogate {
        hasher.update("\u{fffd}".as_bytes());
    }
    let digest = hasher.finalize();
    let mut hex = String::with_capacity(64);
    for byte in digest.iter() {
        write!(&mut hex, "{byte:02x}").expect("writing to a String cannot fail");
    }
    hex
}

#[cfg(test)]
mod tests {
    use super::{brief_sha, route_label, BRIEF_MAX};

    #[test]
    fn brief_sha_hashes_a_brief_over_brief_max_at_the_cut_length() {
        let brief = format!("{}tail past the cut", "x".repeat(BRIEF_MAX));
        assert_eq!(
            brief_sha(&brief),
            "f2c32edd8089280cd019e200d960185ddcb53876d1fcf3941edc728a53530572"
        );
    }

    #[test]
    fn route_label_is() {
        let cases = [
            ("Route: bounded", Some("bounded")),
            ("intro\nRoute: mechanical\nbody", Some("mechanical")),
            ("Route: sonnet-review  ", Some("sonnet-review")),
            ("route: bounded", None),
            ("  Route: bounded", None),
            ("Route:bounded", None),
            ("no route here", None),
        ];
        for (prompt, label) in cases {
            assert_eq!(route_label(prompt), label.map(str::to_owned));
        }
    }
}
