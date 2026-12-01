//! Guesses nixpkgs attributes from tokens in build files. The matching is deliberately
//! simple: the result is a list of suggestions to review, and is only applied on request.

use crate::plan::DepHint;

/// (needle in lowercase build-file text, nixpkgs attribute, is a build tool)
const TABLE: &[(&str, &str, bool)] = &[
    ("pkg_check_modules", "pkg-config", true),
    ("pkg-config", "pkg-config", true),
    ("pkg_prog_pkg_config", "pkg-config", true),
    ("gettext", "gettext", true),
    ("zlib", "zlib", false),
    ("openssl", "openssl", false),
    ("libcurl", "curl", false),
    ("find_package(curl", "curl", false),
    ("sqlite3", "sqlite", false),
    ("ncurses", "ncurses", false),
    ("curses.h", "ncurses", false),
    ("readline", "readline", false),
    ("libpng", "libpng", false),
    ("libjpeg", "libjpeg", false),
    ("pcre2", "pcre2", false),
    ("libevent", "libevent", false),
    ("libxml-2.0", "libxml2", false),
    ("libxml2", "libxml2", false),
    ("boost", "boost", false),
    ("sdl2", "SDL2", false),
    ("protobuf", "protobuf", false),
    ("liblzma", "xz", false),
    ("libzstd", "zstd", false),
    ("bzip2", "bzip2", false),
    ("glib-2.0", "glib", false),
    ("libffi", "libffi", false),
];

pub fn scan(texts: &[String]) -> Vec<DepHint> {
    let mut hints: Vec<DepHint> = Vec::new();
    for text in texts {
        let lower = text.to_lowercase();
        for (needle, attr, native) in TABLE {
            if lower.contains(needle) && !hints.iter().any(|h| h.attr == *attr) {
                hints.push(DepHint {
                    attr: (*attr).to_string(),
                    native: *native,
                    reason: format!("build files mention `{needle}`"),
                });
            }
        }
    }
    hints
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn finds_and_dedupes() {
        let h = scan(&[
            "find_package(ZLIB REQUIRED)\npkg_check_modules(FOO foo)".to_string(),
            "target_link_libraries(x zlib)".to_string(),
        ]);
        let attrs: Vec<&str> = h.iter().map(|h| h.attr.as_str()).collect();
        assert_eq!(attrs, vec!["pkg-config", "zlib"]);
        assert!(h[0].native && !h[1].native);
    }

    #[test]
    fn nothing_found_in_plain_text() {
        assert!(scan(&["all: main.o\n\tcc -o app main.o".to_string()]).is_empty());
    }
}
