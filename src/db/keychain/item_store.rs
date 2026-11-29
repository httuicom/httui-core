//! Raw access to single keychain items, addressed by `(service, account)`.
//!
//! Everything above this trait (vault layout, caching, migration) is
//! platform-independent and unit-tested against `MemoryItems`. Only
//! `KeyringItems` talks to the OS keychain, and it does not exist in
//! `cfg(test)` builds, so no test can reach the real keychain.

/// Get/set/delete of one keychain item.
pub(super) trait ItemStore: Send + Sync {
    /// `Ok(None)` when the item does not exist.
    fn get(&self, service: &str, account: &str) -> Result<Option<String>, String>;
    /// Create the item or replace its data.
    fn set(&self, service: &str, account: &str, value: &str) -> Result<(), String>;
    /// `Ok(())` when the item does not exist.
    fn delete(&self, service: &str, account: &str) -> Result<(), String>;
}

/// OS keychain via the `keyring` crate.
#[cfg(not(test))]
#[derive(Default)]
pub(super) struct KeyringItems;

#[cfg(not(test))]
impl KeyringItems {
    fn entry(service: &str, account: &str) -> Result<keyring::Entry, String> {
        keyring::Entry::new(service, account).map_err(|e| format!("Keychain error: {}", e))
    }
}

#[cfg(not(test))]
impl ItemStore for KeyringItems {
    fn get(&self, service: &str, account: &str) -> Result<Option<String>, String> {
        match Self::entry(service, account)?.get_password() {
            Ok(value) => Ok(Some(value)),
            Err(keyring::Error::NoEntry) => Ok(None),
            Err(e) => Err(format!("Failed to get secret: {}", e)),
        }
    }

    fn set(&self, service: &str, account: &str, value: &str) -> Result<(), String> {
        Self::entry(service, account)?
            .set_password(value)
            .map_err(|e| format!("Failed to store secret: {}", e))
    }

    fn delete(&self, service: &str, account: &str) -> Result<(), String> {
        match Self::entry(service, account)?.delete_credential() {
            Ok(()) | Err(keyring::Error::NoEntry) => Ok(()),
            Err(e) => Err(format!("Failed to delete secret: {}", e)),
        }
    }
}

/// In-memory keychain shared by every clone, with a log of backend calls
/// so tests can assert how often the keychain would be hit.
///
/// The `keyring` crate's own `mock` backend is `EntryOnly` (each
/// `Entry::new` returns a fresh credential with no shared store), so it
/// cannot back a store/get round-trip.
#[cfg(test)]
#[derive(Clone, Default)]
pub(super) struct MemoryItems {
    inner: std::sync::Arc<std::sync::Mutex<MemoryState>>,
}

#[cfg(test)]
#[derive(Default)]
struct MemoryState {
    items: std::collections::HashMap<(String, String), String>,
    calls: Vec<(Op, String)>,
}

#[cfg(test)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Op {
    Get,
    Set,
    Delete,
}

#[cfg(test)]
impl MemoryItems {
    fn state(&self) -> std::sync::MutexGuard<'_, MemoryState> {
        self.inner.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Seed an item without recording a call.
    pub(super) fn put(&self, service: &str, account: &str, value: &str) {
        self.state().items.insert(
            (service.to_string(), account.to_string()),
            value.to_string(),
        );
    }

    /// Inspect an item without recording a call.
    pub(super) fn peek(&self, service: &str, account: &str) -> Option<String> {
        self.state()
            .items
            .get(&(service.to_string(), account.to_string()))
            .cloned()
    }

    /// Number of recorded `op` calls against `account`.
    pub(super) fn calls(&self, op: Op, account: &str) -> usize {
        self.state()
            .calls
            .iter()
            .filter(|(o, a)| *o == op && a == account)
            .count()
    }

    fn record(&self, op: Op, account: &str) -> std::sync::MutexGuard<'_, MemoryState> {
        let mut state = self.state();
        state.calls.push((op, account.to_string()));
        state
    }
}

#[cfg(test)]
impl ItemStore for MemoryItems {
    fn get(&self, service: &str, account: &str) -> Result<Option<String>, String> {
        let state = self.record(Op::Get, account);
        Ok(state
            .items
            .get(&(service.to_string(), account.to_string()))
            .cloned())
    }

    fn set(&self, service: &str, account: &str, value: &str) -> Result<(), String> {
        self.record(Op::Set, account).items.insert(
            (service.to_string(), account.to_string()),
            value.to_string(),
        );
        Ok(())
    }

    fn delete(&self, service: &str, account: &str) -> Result<(), String> {
        self.record(Op::Delete, account)
            .items
            .remove(&(service.to_string(), account.to_string()));
        Ok(())
    }
}
