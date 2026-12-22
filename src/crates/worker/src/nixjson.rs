//! Parsers for the output of `nix build --json`, `nix path-info --json` and a few text
//! outputs. The JSON shapes differ between nix releases, so unknown fields are ignored and
//! both known path-info shapes are accepted.

use std::collections::BTreeMap;

use anyhow::{Context, Result, anyhow};
use serde::Deserialize;
use serde_json::Value;

pub use common::ClosureEntry;

#[derive(Deserialize)]
struct BuildEntry {
    #[serde(rename = "drvPath")]
    drv_path: Option<String>,
    #[serde(default)]
    outputs: BTreeMap<String, String>,
}

/// `nix build --json` -> (out path, drv path).
pub fn parse_build_json(s: &str) -> Result<(String, Option<String>)> {
    let entries: Vec<BuildEntry> =
        serde_json::from_str(s).context("`nix build --json` output is not the expected array")?;
    let first = entries
        .into_iter()
        .next()
        .ok_or_else(|| anyhow!("`nix build --json` returned no entries"))?;
    let out = first
        .outputs
        .get("out")
        .cloned()
        .ok_or_else(|| anyhow!("build result has no `out` output"))?;
    Ok((out, first.drv_path))
}

fn normalize_store_path(p: &str) -> String {
    if p.starts_with('/') {
        p.to_string()
    } else {
        format!("/nix/store/{p}")
    }
}

fn strings<'a>(v: &'a Value, key: &str) -> impl Iterator<Item = &'a str> {
    v.get(key)
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
}

fn entry_from(path: &str, v: &Value) -> ClosureEntry {
    ClosureEntry {
        path: normalize_store_path(path),
        nar_size: v.get("narSize").and_then(Value::as_u64),
        references: strings(v, "references").map(normalize_store_path).collect(),
        signatures: strings(v, "signatures").map(str::to_owned).collect(),
    }
}

/// `nix path-info -r --json` -> closure entries, sorted by path.
///
/// Two shapes exist: an array of objects with a `path` field (older nix), and an object
/// keyed by store path (`--json-format 1` on newer nix).
pub fn parse_path_info(s: &str) -> Result<Vec<ClosureEntry>> {
    let v: Value = serde_json::from_str(s).context("path-info output is not JSON")?;
    let mut out = match &v {
        Value::Array(items) => items
            .iter()
            .filter_map(|it| {
                it.get("path")
                    .and_then(Value::as_str)
                    .map(|p| entry_from(p, it))
            })
            .collect::<Vec<_>>(),
        Value::Object(map) => map
            .iter()
            .filter(|(_, val)| val.is_object())
            .map(|(k, val)| entry_from(k, val))
            .collect(),
        _ => return Err(anyhow!("unexpected path-info JSON shape")),
    };
    out.sort_by(|a, b| a.path.cmp(&b.path));
    if out.is_empty() {
        return Err(anyhow!("path-info returned an empty closure"));
    }
    Ok(out)
}

/// `nix path-info --json` of one path -> its `.narinfo` text and NAR size.
pub fn parse_narinfo(s: &str, url: &str, path: &str) -> Result<(String, u64)> {
    let v: Value = serde_json::from_str(s).context("path-info output is not JSON")?;
    let info = match &v {
        Value::Array(items) => items.first(),
        Value::Object(map) => map.values().next(),
        _ => None,
    }
    .ok_or_else(|| anyhow!("path-info returned nothing for {path}"))?;
    let hash = info.get("narHash").and_then(Value::as_str);
    let size = info.get("narSize").and_then(Value::as_u64);
    let (Some(hash), Some(size)) = (hash, size) else {
        return Err(anyhow!("path-info has no NAR hash or size for {path}"));
    };
    let base = |p: &str| p.rsplit('/').next().unwrap_or(p).to_string();
    let references: Vec<String> = strings(info, "references").map(base).collect();
    let mut text = format!(
        "StorePath: {path}\nURL: {url}\nCompression: none\nNarHash: {hash}\nNarSize: {size}\n\
         References: {}\n",
        references.join(" ")
    );
    if let Some(deriver) = info.get("deriver").and_then(Value::as_str) {
        text += &format!("Deriver: {}\n", base(deriver));
    }
    for signature in strings(info, "signatures") {
        text += &format!("Sig: {signature}\n");
    }
    if let Some(ca) = info.get("ca").and_then(Value::as_str) {
        text += &format!("CA: {ca}\n");
    }
    Ok((text, size))
}

/// Value of `sandbox` from `nix config show` / `nix show-config` text.
pub fn parse_sandbox_setting(config: &str) -> Option<String> {
    config.lines().find_map(|l| {
        let (k, v) = l.split_once('=')?;
        (k.trim() == "sandbox").then(|| v.trim().to_string())
    })
}

/// The last `/nix/store/...drv` path mentioned in `lines`, if any.
pub fn find_drv_path(lines: &[String]) -> Option<String> {
    lines.iter().rev().find_map(|line| {
        let start = line.find("/nix/store/")?;
        let rest = &line[start..];
        let end = rest.find(".drv")? + 4;
        let cand = &rest[..end];
        (!cand.chars().any(char::is_whitespace)).then(|| cand.to_string())
    })
}

/// Splits nix's stderr into the build log and nix's own error block, which starts at the
/// first line beginning with `error:`. Build log lines carry a `name> ` prefix, so a
/// compiler's `error:` does not match.
pub fn split_error_block(lines: &[String]) -> (&[String], &[String]) {
    match lines.iter().position(|l| l.starts_with("error:")) {
        Some(i) => lines.split_at(i),
        None => (lines, &[]),
    }
}

/// `nix log` output contains `@nix { ... }` marker lines; drop them.
pub fn strip_nix_markers(text: &str) -> Vec<String> {
    text.lines()
        .filter(|l| !l.starts_with("@nix "))
        .map(str::to_owned)
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn build_json() {
        let j = r#"[{"drvPath":"/nix/store/a-x.drv","outputs":{"out":"/nix/store/b-x"},"startTime":1}]"#;
        let (out, drv) = parse_build_json(j).unwrap();
        assert_eq!(out, "/nix/store/b-x");
        assert_eq!(drv.as_deref(), Some("/nix/store/a-x.drv"));
        assert!(parse_build_json("[]").is_err());
        assert!(parse_build_json(r#"[{"outputs":{"dev":"/nix/store/c"}}]"#).is_err());
    }

    #[test]
    fn path_info_array_and_object_shapes() {
        let arr = r#"[{"path":"/nix/store/b-x","narSize":10,"references":["/nix/store/c-glibc"]},
                      {"path":"/nix/store/c-glibc","narSize":5,"references":[]}]"#;
        let a = parse_path_info(arr).unwrap();
        assert_eq!(a.len(), 2);
        assert_eq!(a[0].path, "/nix/store/b-x");
        assert_eq!(a[0].references, vec!["/nix/store/c-glibc"]);

        let obj = r#"{"/nix/store/b-x":{"narSize":10,"references":[]},"/nix/store/c-glibc":{"narSize":5,"references":[]}}"#;
        assert_eq!(
            parse_path_info(obj).unwrap(),
            a.iter()
                .map(|e| ClosureEntry {
                    references: vec![],
                    ..e.clone()
                })
                .collect::<Vec<_>>()
        );

        assert!(parse_path_info("[]").is_err());
    }

    #[test]
    fn real_nix_path_info_v1_output() {
        // Captured from a real `nix path-info -r --json --json-format 1` run on NixOS.
        let c = parse_path_info(include_str!("../tests/fixtures/path-info-v1.json")).unwrap();
        assert_eq!(c.len(), 5);
        let hello = c.iter().find(|e| e.path.ends_with("-hello-c")).unwrap();
        assert_eq!(hello.nar_size, Some(16176));
        assert_eq!(hello.references.len(), 1);
        assert_eq!(c.iter().filter_map(|e| e.nar_size).sum::<u64>(), 38_252_104);
        // only the locally built path lacks a signature
        let unsigned: Vec<&str> = c
            .iter()
            .filter(|e| e.signatures.is_empty())
            .map(|e| e.path.as_str())
            .collect();
        assert_eq!(unsigned.len(), 1);
        assert!(unsigned[0].ends_with("-hello-c"));
    }

    #[test]
    fn real_nix_failure_text() {
        // A failed build as printed by a real nix (exit status 1).
        let lines: Vec<String> = [
            "error: Cannot build '/nix/store/vdrs0kmcjk0rzxnxnai2rzgylk8lwgw0-hello-c.drv'.",
            "       Reason: builder failed with exit code 1.",
            "       For full logs, run:",
            "         nix log /nix/store/vdrs0kmcjk0rzxnxnai2rzgylk8lwgw0-hello-c.drv",
        ]
        .map(String::from)
        .to_vec();
        assert_eq!(
            find_drv_path(&lines).as_deref(),
            Some("/nix/store/vdrs0kmcjk0rzxnxnai2rzgylk8lwgw0-hello-c.drv")
        );
    }

    #[test]
    fn error_block_starts_at_the_first_error_line() {
        let lines: Vec<String> = [
            "hello-c> make: *** [all] Error 2",
            "hello-c> error: expected ';' before '}'",
            "error: Cannot build '/nix/store/x-hello-c.drv'.",
            "       Reason: builder failed with exit code 2.",
        ]
        .map(String::from)
        .to_vec();
        let (log, err) = split_error_block(&lines);
        assert_eq!(log.len(), 2);
        assert_eq!(err.len(), 2);
        assert!(err[0].starts_with("error: Cannot build"));
        let (log, err) = split_error_block(&lines[..2]);
        assert_eq!((log.len(), err.len()), (2, 0));
    }

    #[test]
    fn strips_markers() {
        let log = "Running phase: buildPhase\n@nix { \"action\": \"setPhase\" }\nmake: error\n";
        assert_eq!(
            strip_nix_markers(log),
            vec!["Running phase: buildPhase", "make: error"]
        );
    }

    #[test]
    fn sandbox_and_drv() {
        assert_eq!(
            parse_sandbox_setting("cores = 0\nsandbox = true\nfoo = bar\n").as_deref(),
            Some("true")
        );
        assert_eq!(parse_sandbox_setting("cores = 0\n"), None);
        let lines = vec![
            "error: builder for '/nix/store/abc-hello.drv' failed with exit code 2;".to_string(),
        ];
        assert_eq!(
            find_drv_path(&lines).as_deref(),
            Some("/nix/store/abc-hello.drv")
        );
    }
}
