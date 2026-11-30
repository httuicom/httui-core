//! Turning a shell block into something safe to run: `{{refs}}` become
//! environment variables instead of text spliced into the command, so a
//! value carrying `;`, `$(...)` or quotes is never parsed by the shell.
//! Same principle as the DB block's bind parameters.

use std::collections::HashMap;
use std::path::{Path, PathBuf};

/// The command with every `{{ref}}` replaced by an env-var expansion, plus
/// the variables to set.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PreparedScript {
    pub script: String,
    pub env: Vec<(String, String)>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Quote {
    None,
    Single,
    Double,
}

/// Rewrite each `{{ref}}` in `command` to `${HTTUI_REF_<n>}` and ask
/// `resolve` for its value (the trimmed text between the braces). The
/// expansion is quoted so the value always arrives as one word:
/// `"${V}"` outside quotes, `${V}` inside double quotes and `'"${V}"'`
/// inside single quotes, which would otherwise not expand. The same ref
/// written twice shares one variable. An unclosed `{{` stays literal.
pub fn rewrite_refs<F>(command: &str, mut resolve: F) -> Result<PreparedScript, String>
where
    F: FnMut(&str) -> Result<String, String>,
{
    let mut script = String::with_capacity(command.len());
    let mut env: Vec<(String, String)> = Vec::new();
    let mut vars: HashMap<String, String> = HashMap::new();
    let mut quote = Quote::None;
    let mut rest = command;
    while let Some(c) = rest.chars().next() {
        if rest.starts_with("{{") {
            if let Some(end) = rest[2..].find("}}") {
                let name = rest[2..2 + end].trim();
                let var = match vars.get(name) {
                    Some(v) => v.clone(),
                    None => {
                        let value = resolve(name)?;
                        let var = format!("HTTUI_REF_{}", env.len() + 1);
                        env.push((var.clone(), value));
                        vars.insert(name.to_string(), var.clone());
                        var
                    }
                };
                script.push_str(&match quote {
                    Quote::None => format!("\"${{{var}}}\""),
                    Quote::Double => format!("${{{var}}}"),
                    Quote::Single => format!("'\"${{{var}}}\"'"),
                });
                rest = &rest[2 + end + 2..];
                continue;
            }
        }
        let len = c.len_utf8();
        match (quote, c) {
            (Quote::None, '\'') => quote = Quote::Single,
            (Quote::Single, '\'') => quote = Quote::None,
            (Quote::None, '"') => quote = Quote::Double,
            (Quote::Double, '"') => quote = Quote::None,
            (Quote::None | Quote::Double, '\\') => {
                // Keep the escaped char as is so `\"` doesn't flip the state.
                let escaped = rest[len..].chars().next().map_or(0, char::len_utf8);
                script.push_str(&rest[..len + escaped]);
                rest = &rest[len + escaped..];
                continue;
            }
            _ => {}
        }
        script.push(c);
        rest = &rest[len..];
    }
    Ok(PreparedScript { script, env })
}

/// Where a block runs: `~` / `~/x` under the home directory, an absolute
/// path as is, anything else relative to the vault root.
pub fn resolve_cwd(cwd: &str, vault_root: &Path) -> PathBuf {
    if cwd == "~" {
        return dirs::home_dir().unwrap_or_else(|| vault_root.to_path_buf());
    }
    if let Some(rest) = cwd.strip_prefix("~/") {
        if let Some(home) = dirs::home_dir() {
            return home.join(rest);
        }
    }
    let path = Path::new(cwd);
    if path.is_absolute() {
        path.to_path_buf()
    } else {
        vault_root.join(path)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rewrite(command: &str) -> PreparedScript {
        rewrite_refs(command, |name| Ok(format!("<{name}>"))).unwrap()
    }

    #[test]
    fn a_bare_ref_becomes_one_quoted_word() {
        let p = rewrite("ls {{DIR}} -la");
        assert_eq!(p.script, "ls \"${HTTUI_REF_1}\" -la");
        assert_eq!(p.env, vec![("HTTUI_REF_1".into(), "<DIR>".into())]);
    }

    #[test]
    fn refs_inside_quotes_still_expand() {
        let p =
            rewrite(r#"curl -H "Authorization: Bearer {{ TOKEN }}" '{{login.response.body.id}}'"#);
        assert_eq!(
            p.script,
            r#"curl -H "Authorization: Bearer ${HTTUI_REF_1}" ''"${HTTUI_REF_2}"''"#
        );
        assert_eq!(p.env[0], ("HTTUI_REF_1".into(), "<TOKEN>".into()));
        assert_eq!(
            p.env[1],
            ("HTTUI_REF_2".into(), "<login.response.body.id>".into())
        );
    }

    #[test]
    fn a_repeated_ref_shares_its_variable() {
        let p = rewrite("echo {{A}} {{A}} {{B}}");
        assert_eq!(
            p.script,
            "echo \"${HTTUI_REF_1}\" \"${HTTUI_REF_1}\" \"${HTTUI_REF_2}\""
        );
        assert_eq!(p.env.len(), 2);
    }

    #[test]
    fn escaped_quotes_and_unclosed_braces_are_left_alone() {
        let p = rewrite(r#"echo "a \" {{X}}" {{open"#);
        assert_eq!(p.script, r#"echo "a \" ${HTTUI_REF_1}" {{open"#);
        let p = rewrite("printf 'é' {{Y}}");
        assert_eq!(p.script, "printf 'é' \"${HTTUI_REF_1}\"");
    }

    #[test]
    fn a_ref_that_fails_to_resolve_stops_the_run() {
        let err =
            rewrite_refs("echo {{missing}}", |n| Err(format!("unknown ref {n}"))).unwrap_err();
        assert_eq!(err, "unknown ref missing");
    }

    #[test]
    fn cwd_resolves_home_absolute_and_vault_relative_paths() {
        let vault = Path::new("/vault");
        assert_eq!(resolve_cwd(".", vault), PathBuf::from("/vault/."));
        assert_eq!(
            resolve_cwd("infra/k8s", vault),
            PathBuf::from("/vault/infra/k8s")
        );
        assert_eq!(resolve_cwd("/tmp", vault), PathBuf::from("/tmp"));
        let home = dirs::home_dir().unwrap();
        assert_eq!(resolve_cwd("~", vault), home);
        assert_eq!(resolve_cwd("~/x", vault), home.join("x"));
    }
}
