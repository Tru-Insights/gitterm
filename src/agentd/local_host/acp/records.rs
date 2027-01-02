use super::*;
use std::collections::hash_map::Entry;
use std::ops::Deref;

/// Index ACP provider identities alongside the registry's primary chat IDs.
/// Reads can resolve a provider ID without holding the registry over a scan
/// or any filesystem I/O. Rollbacks use the same insert/remove operations.
#[derive(Default)]
pub(in crate::agentd::local_host) struct Records {
    rows: HashMap<String, Record>,
    #[cfg(target_os = "macos")]
    providers: HashMap<AcpAgent, HashMap<String, HashSet<String>>>,
}

impl Deref for Records {
    type Target = HashMap<String, Record>;

    fn deref(&self) -> &Self::Target {
        &self.rows
    }
}

impl Records {
    pub(in crate::agentd::local_host) fn insert(
        &mut self,
        id: String,
        row: Record,
    ) -> Option<Record> {
        let old = self.remove(&id);
        #[cfg(target_os = "macos")]
        if let Some((acp, provider)) = row.acp.as_ref().zip(row.start.resume.as_deref()) {
            self.providers
                .entry(acp.agent)
                .or_default()
                .entry(provider.to_owned())
                .or_default()
                .insert(id.clone());
        }
        self.rows.insert(id, row);
        old
    }

    pub(in crate::agentd::local_host) fn remove(&mut self, id: &str) -> Option<Record> {
        let row = self.rows.remove(id)?;
        #[cfg(target_os = "macos")]
        if let Some((acp, provider)) = row.acp.as_ref().zip(row.start.resume.as_deref()) {
            let providers = self
                .providers
                .get_mut(&acp.agent)
                .expect("indexed ACP agent");
            let ids = providers.get_mut(provider).expect("indexed ACP provider");
            ids.remove(id);
            if ids.is_empty() {
                providers.remove(provider);
            }
        }
        Some(row)
    }

    #[cfg(target_os = "macos")]
    pub(super) fn provider(
        &self,
        agent: AcpAgent,
        provider: &str,
    ) -> impl Iterator<Item = &Record> {
        self.providers
            .get(&agent)
            .and_then(|providers| providers.get(provider))
            .into_iter()
            .flatten()
            .map(|id| &self.rows[id])
    }

    pub(in crate::agentd::local_host) fn claude_entry(
        &mut self,
        id: String,
    ) -> Entry<'_, String, Record> {
        self.rows.entry(id)
    }

    // Callers editing ACP provider identity must use insert/remove above.
    pub(in crate::agentd::local_host) fn get_mut(&mut self, id: &str) -> Option<&mut Record> {
        self.rows.get_mut(id)
    }

    pub(in crate::agentd::local_host) fn values_mut(
        &mut self,
    ) -> std::collections::hash_map::ValuesMut<'_, String, Record> {
        self.rows.values_mut()
    }
}
