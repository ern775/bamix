//! Turns nix's `--log-format internal-json` into log lines. Read as plain text from a pipe,
//! nix strips every color from its output.

use std::collections::HashMap;

use common::printable;
use serde_json::Value;

const COPY_PATH: u64 = 100;
const BUILD: u64 = 105;
const SUBSTITUTE: u64 = 108;
const COPY_PATHS: u64 = 103;
const BUILDS: u64 = 104;
const PROGRESS: u64 = 105;
const BUILD_LOG_LINE: u64 = 101;
const POST_BUILD_LOG_LINE: u64 = 107;

const GREEN: &str = "\x1b[32;1m";
const CYAN: &str = "\x1b[36m";
const BLUE: &str = "\x1b[34;1m";
const RESET: &str = "\x1b[0m";

/// The log of one nix command.
#[derive(Default)]
pub(crate) struct NixLog {
    builds: HashMap<u64, Build>,
    building: Count,
    copying: Count,
    warned_of_retry: bool,
}

struct Build {
    name: String,
    /// It has announced a download, so curl's progress meter follows.
    downloads: bool,
}

/// How many of a kind have started, and how many nix expects.
#[derive(Default)]
struct Count {
    activity: Option<u64>,
    started: u64,
    expected: u64,
}

impl Count {
    fn next(&mut self) -> String {
        self.started += 1;
        if self.expected < self.started {
            return String::new();
        }
        let width = self.expected.to_string().len();
        format!("[{:>width$}/{}] ", self.started, self.expected)
    }
}

impl NixLog {
    /// The lines to show for one line of nix's stderr.
    pub(crate) fn lines(&mut self, raw: &str) -> Vec<String> {
        let event = raw
            .strip_prefix("@nix ")
            .and_then(|json| serde_json::from_str::<Value>(json).ok());
        let Some(event) = event else {
            return vec![raw.to_string()];
        };
        match event["action"].as_str() {
            Some("msg") => self.message(text(&event["msg"])),
            Some("start") => self.start(&event).into_iter().collect(),
            Some("result") => self.result(&event).into_iter().collect(),
            _ => Vec::new(),
        }
    }

    /// Leaves out the list of every path nix is about to build or fetch, and repeated
    /// notices of a download being retried.
    fn message(&mut self, message: &str) -> Vec<String> {
        let plain = printable(message, false);
        if plain.starts_with("  /nix/store/") {
            return Vec::new();
        }
        if plain.starts_with("warning:") && plain.contains("; retrying in ") {
            if self.warned_of_retry {
                return Vec::new();
            }
            self.warned_of_retry = true;
            return vec![message.to_string(), "(further retries not shown)".into()];
        }
        let header = (plain.starts_with("these ") || plain.starts_with("this "))
            && plain.contains(" will be ");
        let message = if header {
            message.trim_end_matches(':')
        } else {
            message
        };
        message.lines().map(str::to_string).collect()
    }

    fn start(&mut self, event: &Value) -> Option<String> {
        let fields = &event["fields"];
        match event["type"].as_u64()? {
            BUILD => {
                let name = store_name(text(&fields[0])).to_string();
                let line = format!("{GREEN}building{RESET} {}{name}", self.building.next());
                let build = Build {
                    name,
                    downloads: false,
                };
                self.builds.insert(event["id"].as_u64()?, build);
                Some(line)
            }
            COPY_PATH => Some(format!(
                "{BLUE}copying{RESET}  {}{} from {}",
                self.copying.next(),
                store_name(text(&fields[0])),
                text(&fields[1])
            )),
            BUILDS => {
                self.building.activity = event["id"].as_u64();
                None
            }
            COPY_PATHS => {
                self.copying.activity = event["id"].as_u64();
                None
            }
            SUBSTITUTE => None,
            _ => {
                let shown = event["level"].as_u64().is_some_and(|level| level <= 3);
                let text = text(&event["text"]);
                (shown && !text.is_empty()).then(|| text.to_string())
            }
        }
    }

    fn result(&mut self, event: &Value) -> Option<String> {
        let id = event["id"].as_u64()?;
        match event["type"].as_u64()? {
            PROGRESS => {
                let expected = event["fields"][1].as_u64()?;
                for count in [&mut self.building, &mut self.copying] {
                    if count.activity == Some(id) {
                        count.expected = expected;
                    }
                }
                None
            }
            BUILD_LOG_LINE | POST_BUILD_LOG_LINE => {
                let line = text(&event["fields"][0]);
                let build = self.builds.get_mut(&id)?;
                if line.trim().is_empty() {
                    return None;
                }
                if line.starts_with("trying http") {
                    build.downloads = true;
                    return None;
                }
                if build.downloads && is_curl_meter(line) {
                    return None;
                }
                Some(format!("{CYAN}{}>{RESET} {line}", build.name))
            }
            _ => None,
        }
    }
}

/// The header or a row of the table curl redraws while it downloads.
fn is_curl_meter(line: &str) -> bool {
    let words: Vec<&str> = line.split_whitespace().collect();
    match words.first() {
        Some(&"%" | &"Dload") => true,
        Some(first) => {
            words.len() >= 7
                && first.parse::<u8>().is_ok_and(|percent| percent <= 100)
                && line
                    .chars()
                    .all(|c| c.is_ascii_digit() || " .:-kMG".contains(c))
        }
        None => false,
    }
}

fn text(value: &Value) -> &str {
    value.as_str().unwrap_or_default()
}

/// `/nix/store/<hash>-hello-1.0.drv` -> `hello-1.0`
fn store_name(path: &str) -> &str {
    let base = path.rsplit('/').next().unwrap_or(path);
    let name = base.split_once('-').map_or(base, |(_, name)| name);
    name.strip_suffix(".drv").unwrap_or(name)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn lines(log: &mut NixLog, json: &str) -> Vec<String> {
        log.lines(&format!("@nix {json}"))
    }

    #[test]
    fn counts_builds_and_leaves_out_noise() {
        let mut log = NixLog::default();
        let msg = |log: &mut NixLog, text: &str| {
            lines(
                log,
                &format!(r#"{{"action":"msg","level":1,"msg":"{text}"}}"#),
            )
        };
        assert_eq!(
            msg(&mut log, "these 2 derivations will be built:"),
            ["these 2 derivations will be built"]
        );
        assert!(msg(&mut log, "  /nix/store/abc-a.drv").is_empty());
        let retry = "warning: unable to download 'u'; retrying in 5 ms";
        assert_eq!(msg(&mut log, retry).len(), 2);
        assert!(msg(&mut log, retry).is_empty());

        lines(&mut log, r#"{"action":"start","id":1,"type":104}"#);
        lines(
            &mut log,
            r#"{"action":"result","id":1,"type":105,"fields":[0,12,0,0]}"#,
        );
        let start = r#"{"action":"start","id":2,"type":105,"fields":["/nix/store/abc-a.tgz.drv"]}"#;
        assert_eq!(
            lines(&mut log, start),
            ["\x1b[32;1mbuilding\x1b[0m [ 1/12] a.tgz"]
        );
        let mut output = |line: &str| {
            let json = format!(r#"{{"action":"result","id":2,"type":101,"fields":["{line}"]}}"#);
            lines(&mut log, &json)
        };
        for noise in [
            "",
            "trying https://example.com/a.tgz",
            "  % Total    % Received % Xferd  Average Speed",
            "                                 Dload  Upload",
            "",
            "100   7677 100   7677   0      0  33857      0           0",
            "  9  8.71M   9 843.1k   0      0 734.5k      0   00:12   00:01",
        ] {
            let shown = output(noise);
            assert!(shown.is_empty(), "{shown:?}");
        }
        assert_eq!(output("curl: (22) error: 404").len(), 1);
    }

    #[test]
    fn keeps_colors_and_names_what_is_built() {
        let mut log = NixLog::default();
        let start = r#"{"action":"start","id":7,"type":105,"fields":["/nix/store/abc-hello-1.0.drv","",1,1]}"#;
        assert_eq!(
            lines(&mut log, start),
            ["\x1b[32;1mbuilding\x1b[0m hello-1.0"]
        );
        let output = r#"{"action":"result","id":7,"type":101,"fields":["\u001b[31mred"]}"#;
        assert_eq!(
            lines(&mut log, output),
            ["\x1b[36mhello-1.0>\x1b[0m \x1b[31mred"]
        );
        let msg = r#"{"action":"msg","level":0,"msg":"error: failed\n  exit 1"}"#;
        assert_eq!(lines(&mut log, msg), ["error: failed", "  exit 1"]);
        assert_eq!(log.lines("plain"), ["plain"]);
        assert!(lines(&mut log, r#"{"action":"stop","id":7}"#).is_empty());
    }
}
