//! Turns nix's `--log-format internal-json` into log lines. Read as plain text from a pipe,
//! nix strips every color from its output.

use std::collections::HashMap;

use serde_json::Value;

const COPY_PATH: u64 = 100;
const BUILD: u64 = 105;
const SUBSTITUTE: u64 = 108;
const BUILD_LOG_LINE: u64 = 101;
const POST_BUILD_LOG_LINE: u64 = 107;

const GREEN: &str = "\x1b[32;1m";
const CYAN: &str = "\x1b[36m";
const BLUE: &str = "\x1b[34;1m";
const RESET: &str = "\x1b[0m";

/// The log of one nix command.
#[derive(Default)]
pub(crate) struct NixLog {
    builds: HashMap<u64, String>,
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
            Some("msg") => text(&event["msg"]).lines().map(str::to_string).collect(),
            Some("start") => self.start(&event).into_iter().collect(),
            Some("result") => self.result(&event).into_iter().collect(),
            _ => Vec::new(),
        }
    }

    fn start(&mut self, event: &Value) -> Option<String> {
        let fields = &event["fields"];
        match event["type"].as_u64()? {
            BUILD => {
                let name = store_name(text(&fields[0]));
                self.builds.insert(event["id"].as_u64()?, name.to_string());
                Some(format!("{GREEN}building{RESET} {name}"))
            }
            COPY_PATH => Some(format!(
                "{BLUE}copying{RESET}  {} from {}",
                store_name(text(&fields[0])),
                text(&fields[1])
            )),
            SUBSTITUTE => None,
            _ => {
                let shown = event["level"].as_u64().is_some_and(|level| level <= 3);
                let text = text(&event["text"]);
                (shown && !text.is_empty()).then(|| text.to_string())
            }
        }
    }

    fn result(&mut self, event: &Value) -> Option<String> {
        if !matches!(
            event["type"].as_u64()?,
            BUILD_LOG_LINE | POST_BUILD_LOG_LINE
        ) {
            return None;
        }
        let line = text(&event["fields"][0]);
        let name = self.builds.get(&event["id"].as_u64()?)?;
        Some(format!("{CYAN}{name}>{RESET} {line}"))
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
