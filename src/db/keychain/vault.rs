//! All secrets in one keychain item (the "vault").
//!
//! macOS pins each keychain item's ACL to the code identity that created
//! it, and ad-hoc signed releases get a new identity per build, so a new
//! release prompts once per item it reads. One item bounds that to one
//! prompt per release, however many secrets exist.

use std::collections::BTreeMap;
use std::sync::{Mutex, MutexGuard};

use serde::{Deserialize, Serialize};

use super::item_store::ItemStore;
use super::{SecretStore, SERVICE};

/// Account of the vault item. Secret keys are namespaced (`conn:...`,
/// `env:...`) but `{{keychain:ADDRESS}}` lets users pick any address, so
/// this name is rejected as a secret key: the legacy fallback would
/// otherwise read or delete the vault item itself.
pub(super) const VAULT_ACCOUNT: &str = "__httui_vault__";

/// Readers refuse any other version (and unknown fields), so a vault
/// written by a newer layout is never rewritten, and truncated, by an
/// older build.
const VAULT_VERSION: u32 = 1;

type Secrets = BTreeMap<String, String>;

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct VaultDoc<S> {
    v: u32,
    secrets: S,
}

pub(super) struct VaultStore<I> {
    items: I,
    /// Held across each operation's keychain round-trips so a
    /// read-modify-write is serialized within the process. Every read
    /// goes to the keychain: another process (the desktop app, the TUI)
    /// may have changed a secret since.
    lock: Mutex<()>,
}

impl<I: ItemStore> VaultStore<I> {
    pub(super) fn new(items: I) -> Self {
        Self {
            items,
            lock: Mutex::new(()),
        }
    }

    fn lock(&self) -> MutexGuard<'_, ()> {
        // The lock guards no data, so a poisoned one is still usable.
        self.lock.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn read_vault(&self) -> Result<Secrets, String> {
        match self.items.get(SERVICE, VAULT_ACCOUNT)? {
            None => Ok(Secrets::new()),
            Some(raw) => parse_vault(&raw),
        }
    }

    /// Callers must have parsed the current vault successfully: an
    /// unreadable vault is never overwritten.
    fn write_vault(&self, secrets: &Secrets) -> Result<(), String> {
        let doc = VaultDoc {
            v: VAULT_VERSION,
            secrets,
        };
        let raw = serde_json::to_string(&doc)
            .map_err(|e| format!("Failed to encode keychain vault: {e}"))?;
        self.items.set(SERVICE, VAULT_ACCOUNT, &raw)
    }
}

impl<I: ItemStore> SecretStore for VaultStore<I> {
    fn store(&self, key: &str, value: &str) -> Result<(), String> {
        check_key(key)?;
        let _guard = self.lock();
        let mut secrets = self.read_vault()?;
        if secrets.get(key).map(String::as_str) != Some(value) {
            secrets.insert(key.to_string(), value.to_string());
            self.write_vault(&secrets)?;
        }
        Ok(())
    }

    fn get(&self, key: &str) -> Result<Option<String>, String> {
        check_key(key)?;
        let _guard = self.lock();
        if let Some(hit) = self.read_vault()?.remove(key) {
            return Ok(Some(hit));
        }

        // The keychain cannot be enumerated, so secrets stored one item per
        // key are migrated lazily, on the first read that misses the vault.
        // The legacy item is kept: deleting it can prompt.
        let Some(legacy) = self.items.get(SERVICE, key)? else {
            return Ok(None);
        };
        // The legacy read can block on a prompt; re-read before writing.
        let mut secrets = self.read_vault()?;
        if let Some(current) = secrets.get(key) {
            return Ok(Some(current.clone()));
        }
        secrets.insert(key.to_string(), legacy.clone());
        self.write_vault(&secrets)?;
        Ok(Some(legacy))
    }

    fn delete(&self, key: &str) -> Result<(), String> {
        check_key(key)?;
        let _guard = self.lock();
        // The legacy item goes first and a failure aborts: dropping the vault
        // entry while the legacy item survives would let the next `get`
        // migrate the stale value back.
        self.items.delete(SERVICE, key)?;
        let mut secrets = self.read_vault()?;
        if secrets.remove(key).is_some() {
            self.write_vault(&secrets)?;
        }
        Ok(())
    }
}

fn check_key(key: &str) -> Result<(), String> {
    if key == VAULT_ACCOUNT {
        return Err(format!(
            "`{VAULT_ACCOUNT}` is reserved and cannot name a secret"
        ));
    }
    Ok(())
}

fn parse_vault(raw: &str) -> Result<Secrets, String> {
    // serde_json messages can quote the offending value, which may be a
    // secret, so only the position is reported.
    let doc: VaultDoc<Secrets> = serde_json::from_str(raw).map_err(|e| {
        format!(
            "Keychain vault is unreadable (line {}, column {}); refusing to use it",
            e.line(),
            e.column()
        )
    })?;
    if doc.v != VAULT_VERSION {
        return Err(format!(
            "Keychain vault has unsupported version {}; refusing to use it",
            doc.v
        ));
    }
    Ok(doc.secrets)
}

#[cfg(test)]
mod tests {
    use super::super::item_store::{MemoryItems, Op};
    use super::*;

    const A: &str = "conn:a:password";
    const B: &str = "env:dev:TOKEN";
    const C: &str = "conn:c:password";

    fn vault() -> (VaultStore<MemoryItems>, MemoryItems) {
        let items = MemoryItems::default();
        (VaultStore::new(items.clone()), items)
    }

    fn seed_vault(items: &MemoryItems, pairs: &[(&str, &str)]) {
        let secrets: Secrets = pairs
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect();
        VaultStore::new(items.clone())
            .write_vault(&secrets)
            .unwrap();
    }

    fn stored(items: &MemoryItems) -> Secrets {
        parse_vault(&items.peek(SERVICE, VAULT_ACCOUNT).expect("vault item")).unwrap()
    }

    /// Delegates to `MemoryItems`, running `after_get` once a `get` has
    /// read its item: simulates another process acting while this one
    /// waits on the keychain.
    struct Hooked {
        items: MemoryItems,
        after_get: Box<dyn Fn(&str) + Send + Sync>,
        fail_delete: bool,
    }

    impl ItemStore for Hooked {
        fn get(&self, service: &str, account: &str) -> Result<Option<String>, String> {
            let value = self.items.get(service, account);
            (self.after_get)(account);
            value
        }
        fn set(&self, service: &str, account: &str, value: &str) -> Result<(), String> {
            self.items.set(service, account, value)
        }
        fn delete(&self, service: &str, account: &str) -> Result<(), String> {
            if self.fail_delete {
                return Err("denied".to_string());
            }
            self.items.delete(service, account)
        }
    }

    #[test]
    fn vault_item_layout() {
        let (store, items) = vault();
        store.store(A, "a").unwrap();
        assert_eq!(
            items.peek(SERVICE, VAULT_ACCOUNT).as_deref(),
            Some(r#"{"v":1,"secrets":{"conn:a:password":"a"}}"#)
        );
        assert_eq!(items.peek(SERVICE, A), None, "no per-secret item");
    }

    #[test]
    fn a_hit_reads_only_the_vault_item() {
        let (store, items) = vault();
        seed_vault(&items, &[(A, "a"), (B, "b")]);
        for _ in 0..5 {
            assert_eq!(store.get(A).unwrap().as_deref(), Some("a"));
            assert_eq!(store.get(B).unwrap().as_deref(), Some("b"));
        }
        assert_eq!(items.calls(Op::Get, VAULT_ACCOUNT), 10);
        assert_eq!(items.calls(Op::Set, VAULT_ACCOUNT), 1, "only the seed");
        assert_eq!(items.calls(Op::Get, A), 0, "no legacy lookup on a hit");
    }

    #[test]
    fn a_hit_sees_a_value_changed_by_another_process() {
        let items = MemoryItems::default();
        let desktop = VaultStore::new(items.clone());
        let tui = VaultStore::new(items.clone());
        tui.store(A, "old").unwrap();
        assert_eq!(desktop.get(A).unwrap().as_deref(), Some("old"));
        tui.store(A, "new").unwrap();
        assert_eq!(desktop.get(A).unwrap().as_deref(), Some("new"));
        tui.delete(A).unwrap();
        assert_eq!(desktop.get(A).unwrap(), None);
    }

    #[test]
    fn legacy_secret_is_returned_and_copied_into_the_vault() {
        let (store, items) = vault();
        seed_vault(&items, &[(B, "b")]);
        items.put(SERVICE, A, "legacy");

        assert_eq!(store.get(A).unwrap().as_deref(), Some("legacy"));
        let vault = stored(&items);
        assert_eq!(vault.get(A).map(String::as_str), Some("legacy"));
        assert_eq!(vault.get(B).map(String::as_str), Some("b"));
        assert_eq!(items.peek(SERVICE, A).as_deref(), Some("legacy"));
        assert_eq!(items.calls(Op::Delete, A), 0, "legacy item is kept");

        assert_eq!(store.get(A).unwrap().as_deref(), Some("legacy"));
        assert_eq!(items.calls(Op::Get, A), 1);
    }

    #[test]
    fn migration_keeps_a_value_stored_meanwhile_by_another_process() {
        let items = MemoryItems::default();
        items.put(SERVICE, A, "stale");
        let other = VaultStore::new(items.clone());
        let store = VaultStore::new(Hooked {
            items: items.clone(),
            after_get: Box::new(move |account| {
                if account == A {
                    other.store(A, "fresh").unwrap();
                }
            }),
            fail_delete: false,
        });

        assert_eq!(store.get(A).unwrap().as_deref(), Some("fresh"));
        assert_eq!(stored(&items).get(A).map(String::as_str), Some("fresh"));
        assert_eq!(
            items.calls(Op::Set, VAULT_ACCOUNT),
            1,
            "only the other write"
        );
    }

    #[test]
    fn missing_key_returns_none_without_writing() {
        let (store, items) = vault();
        assert_eq!(store.get(A).unwrap(), None);
        assert_eq!(items.peek(SERVICE, VAULT_ACCOUNT), None);

        seed_vault(&items, &[(B, "b")]);
        assert_eq!(store.get(C).unwrap(), None);
        assert_eq!(items.calls(Op::Set, VAULT_ACCOUNT), 1, "only the seed");
    }

    #[test]
    fn miss_sees_a_key_stored_by_another_process() {
        let items = MemoryItems::default();
        let desktop = VaultStore::new(items.clone());
        let tui = VaultStore::new(items.clone());
        assert_eq!(desktop.get(A).unwrap(), None);

        tui.store(A, "a").unwrap();
        assert_eq!(desktop.get(A).unwrap().as_deref(), Some("a"));
    }

    #[test]
    fn store_then_get_round_trips() {
        let (store, items) = vault();
        store.store(A, "one").unwrap();
        assert_eq!(store.get(A).unwrap().as_deref(), Some("one"));
        store.store(A, "two").unwrap();
        assert_eq!(store.get(A).unwrap().as_deref(), Some("two"));
        assert_eq!(stored(&items).get(A).map(String::as_str), Some("two"));

        let writes = items.calls(Op::Set, VAULT_ACCOUNT);
        store.store(A, "two").unwrap();
        assert_eq!(
            items.calls(Op::Set, VAULT_ACCOUNT),
            writes,
            "unchanged value"
        );
    }

    #[test]
    fn store_rereads_the_vault_before_writing() {
        let items = MemoryItems::default();
        let desktop = VaultStore::new(items.clone());
        let tui = VaultStore::new(items.clone());
        desktop.store(A, "a").unwrap();
        tui.store(B, "b").unwrap();
        desktop.store(C, "c").unwrap();

        let vault = stored(&items);
        assert_eq!(vault.get(A).map(String::as_str), Some("a"));
        assert_eq!(vault.get(B).map(String::as_str), Some("b"));
        assert_eq!(vault.get(C).map(String::as_str), Some("c"));
    }

    #[test]
    fn delete_removes_vault_entry_and_legacy_item() {
        let (store, items) = vault();
        items.put(SERVICE, A, "legacy");
        assert_eq!(store.get(A).unwrap().as_deref(), Some("legacy"));

        store.delete(A).unwrap();
        assert_eq!(stored(&items).get(A), None);
        assert_eq!(items.peek(SERVICE, A), None);
        assert_eq!(store.get(A).unwrap(), None);
    }

    #[test]
    fn delete_of_unmigrated_legacy_item_does_not_resurrect() {
        let (store, items) = vault();
        items.put(SERVICE, A, "legacy");

        store.delete(A).unwrap();
        assert_eq!(items.peek(SERVICE, A), None);
        assert_eq!(items.calls(Op::Set, VAULT_ACCOUNT), 0, "nothing to remove");
        assert_eq!(store.get(A).unwrap(), None);
    }

    #[test]
    fn failed_legacy_delete_keeps_the_vault_entry() {
        let items = MemoryItems::default();
        seed_vault(&items, &[(A, "a")]);
        let store = VaultStore::new(Hooked {
            items: items.clone(),
            after_get: Box::new(|_| {}),
            fail_delete: true,
        });

        assert!(store.delete(A).is_err());
        assert_eq!(stored(&items).get(A).map(String::as_str), Some("a"));
        assert_eq!(store.get(A).unwrap().as_deref(), Some("a"));
    }

    #[test]
    fn unreadable_vault_is_never_overwritten() {
        let cases = [
            "not json",
            r#"{"v":2,"secrets":{}}"#,
            r#"{"v":1,"secrets":{"conn:a:password":12345}}"#,
            r#"{"v":1,"secrets":{},"extra":true}"#,
        ];
        for raw in cases {
            let (store, items) = vault();
            items.put(SERVICE, VAULT_ACCOUNT, raw);
            items.put(SERVICE, A, "legacy");

            let errors = [
                store.get(A).expect_err(raw),
                store.store(A, "x").expect_err(raw),
                store.delete(A).expect_err(raw),
            ];
            for err in errors {
                assert!(!err.contains("12345"), "error leaks vault data: {err}");
            }
            assert_eq!(items.peek(SERVICE, VAULT_ACCOUNT).as_deref(), Some(raw));
            assert_eq!(items.calls(Op::Set, VAULT_ACCOUNT), 0);
        }
    }

    #[test]
    fn vault_account_is_reserved() {
        let (store, items) = vault();
        seed_vault(&items, &[(A, "a")]);
        let before = items.peek(SERVICE, VAULT_ACCOUNT);

        assert!(store.get(VAULT_ACCOUNT).is_err());
        assert!(store.store(VAULT_ACCOUNT, "x").is_err());
        assert!(store.delete(VAULT_ACCOUNT).is_err());
        assert_eq!(items.peek(SERVICE, VAULT_ACCOUNT), before);
    }
}
