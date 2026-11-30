//! The `shell` fence. The body is the command, kept verbatim (it may span
//! several lines like a small script); the info string carries the options:
//!
//! ```text
//! ```shell alias=pods cwd=~/infra timeout=60000 output=json display=split
//! kubectl get pods -n {{NAMESPACE}} -o json
//! ```
//! ```
//!
//! Canonical write order: alias → cwd → timeout → output → display. Info
//! tokens split on whitespace, so a `cwd` can't contain spaces.

use std::collections::HashMap;

use crate::blocks::parser::ParsedBlock;

pub(crate) const SHELL_BLOCK_TYPE: &str = "shell";

/// `{command, cwd?, timeout_ms?, output?}` from the body and the info
/// string. Options are emitted only when the fence carries them, so callers
/// can tell "unset" from "set".
pub(crate) fn parse_shell_body(body: &str, attrs: &HashMap<String, String>) -> serde_json::Value {
    let mut obj = serde_json::Map::new();
    obj.insert("command".into(), body.into());
    if let Some(cwd) = attrs.get("cwd").filter(|s| !s.is_empty()) {
        obj.insert("cwd".into(), cwd.as_str().into());
    }
    if let Some(ms) = attrs.get("timeout").and_then(|s| s.parse::<u64>().ok()) {
        obj.insert("timeout_ms".into(), ms.into());
    }
    if let Some(output) = attrs.get("output").filter(|s| !s.is_empty()) {
        obj.insert("output".into(), output.as_str().into());
    }
    serde_json::Value::Object(obj)
}

pub(crate) fn serialize_shell_block(block: &ParsedBlock) -> String {
    let params = block.params.as_object();
    let text = |key: &str| {
        params
            .and_then(|o| o.get(key))
            .and_then(|v| v.as_str())
            .filter(|s| !s.is_empty())
    };
    let mut info = String::from(SHELL_BLOCK_TYPE);
    if let Some(alias) = block.alias.as_deref().filter(|s| !s.is_empty()) {
        push_token(&mut info, "alias", alias);
    }
    if let Some(cwd) = text("cwd") {
        push_token(&mut info, "cwd", cwd);
    }
    if let Some(ms) = params
        .and_then(|o| o.get("timeout_ms"))
        .and_then(|v| v.as_u64())
    {
        push_token(&mut info, "timeout", &ms.to_string());
    }
    if let Some(output) = text("output") {
        push_token(&mut info, "output", output);
    }
    if let Some(display) = block.display_mode.as_deref().filter(|s| !s.is_empty()) {
        push_token(&mut info, "display", display);
    }
    let command = params
        .and_then(|o| o.get("command"))
        .and_then(|v| v.as_str())
        .unwrap_or("");
    format!("```{info}\n{command}\n```")
}

fn push_token(info: &mut String, key: &str, value: &str) {
    info.push(' ');
    info.push_str(key);
    info.push('=');
    info.push_str(value);
}

#[cfg(test)]
mod tests {
    use crate::blocks::{parse_blocks, serialize_block};

    #[test]
    fn a_shell_fence_parses_its_command_and_options() {
        let md = "```shell alias=pods cwd=~/infra timeout=60000 output=json display=split\nkubectl get pods \\\n  -n {{NS}}\n```\n";
        let blocks = parse_blocks(md);
        assert_eq!(blocks.len(), 1);
        let b = &blocks[0];
        assert_eq!(b.block_type, "shell");
        assert_eq!(b.alias.as_deref(), Some("pods"));
        assert_eq!(b.display_mode.as_deref(), Some("split"));
        assert_eq!(b.params["command"], "kubectl get pods \\\n  -n {{NS}}");
        assert_eq!(b.params["cwd"], "~/infra");
        assert_eq!(b.params["timeout_ms"], 60000);
        assert_eq!(b.params["output"], "json");
    }

    #[test]
    fn unset_options_stay_out_of_params() {
        let blocks = parse_blocks("```shell\necho hi\n```\n");
        let params = blocks[0].params.as_object().unwrap();
        assert_eq!(params.len(), 1, "{params:?}");
        assert_eq!(params["command"], "echo hi");
        let bad = parse_blocks("```shell timeout=soon cwd=\nls\n```\n");
        assert!(bad[0].params.get("timeout_ms").is_none());
        assert!(bad[0].params.get("cwd").is_none());
    }

    #[test]
    fn serializing_writes_the_canonical_fence_and_round_trips() {
        let md = "```shell display=output output=text timeout=5000 cwd=. alias=a\nls -la\npwd\n```";
        let block = &parse_blocks(md)[0];
        let out = serialize_block(block);
        assert_eq!(
            out,
            "```shell alias=a cwd=. timeout=5000 output=text display=output\nls -la\npwd\n```"
        );
        let again = serialize_block(&parse_blocks(&out)[0]);
        assert_eq!(again, out, "idempotent");
    }

    #[test]
    fn an_empty_command_round_trips() {
        let out = serialize_block(&parse_blocks("```shell cwd=.\n```\n")[0]);
        assert_eq!(out, "```shell cwd=.\n\n```");
        assert_eq!(parse_blocks(&out)[0].params["command"], "");
    }
}
