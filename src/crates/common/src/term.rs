//! Makes text from a build safe to print.

/// Drops terminal escape sequences and control characters. With `colors`, the sequences
/// that only style text are kept.
pub fn printable(line: &str, colors: bool) -> String {
    let mut out = String::with_capacity(line.len());
    let mut styled = false;
    let mut chars = line.chars();
    while let Some(c) = chars.next() {
        if c != '\x1b' {
            if c == '\t' || !c.is_control() {
                out.push(c);
            }
            continue;
        }
        match chars.next() {
            Some('[') => {
                let mut params = String::new();
                for c in chars.by_ref() {
                    if ('\x40'..='\x7e').contains(&c) {
                        if colors
                            && c == 'm'
                            && params.bytes().all(|b| b.is_ascii_digit() || b == b';')
                        {
                            out.push_str(&format!("\x1b[{params}m"));
                            styled = true;
                        }
                        break;
                    }
                    params.push(c);
                }
            }
            // OSC and the other string sequences end with BEL or `ESC \`.
            Some(']' | 'P' | '^' | '_') => {
                while let Some(c) = chars.next() {
                    if c == '\x07' || (c == '\x1b' && chars.next() == Some('\\')) {
                        break;
                    }
                }
            }
            _ => {}
        }
    }
    if styled {
        out.push_str("\x1b[0m");
    }
    out
}

#[cfg(test)]
mod tests {
    use super::printable;

    #[test]
    fn keeps_only_styling() {
        let line = "\x1b[31;1merror:\x1b[0m bad\x1b[2J\x1b]0;title\x07\r\x08\there";
        assert_eq!(
            printable(line, true),
            "\x1b[31;1merror:\x1b[0m bad\there\x1b[0m"
        );
        assert_eq!(printable(line, false), "error: bad\there");
        assert_eq!(printable("cut \x1b[3", true), "cut ");
    }
}
