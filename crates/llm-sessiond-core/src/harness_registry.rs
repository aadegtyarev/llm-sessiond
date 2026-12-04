use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};

use crate::core::HarnessPort;

/// Trusted composition supplies opaque IDs and the default, never Core or HTTP imports.
///
/// `resolve` runs inside [`SessionCore::create`](crate::SessionCore::create) while the core's
/// state mutex is held: it must stay synchronous and must not call back into the Core.
pub trait HarnessRegistry: Send + Sync {
    fn resolve(&self, harness: Option<&str>) -> Option<Arc<dyn HarnessPort>>;
}

/// Harness ports by opaque ID, shared with the composition so that later map changes affect
/// future creates only.
pub type HarnessPorts = Arc<Mutex<BTreeMap<String, Arc<dyn HarnessPort>>>>;

pub fn create_harness_registry(
    ports: HarnessPorts,
    default_harness: &str,
) -> Arc<dyn HarnessRegistry> {
    Arc::new(MapRegistry {
        ports,
        default_harness: default_harness.to_owned(),
    })
}

struct MapRegistry {
    ports: HarnessPorts,
    default_harness: String,
}

impl HarnessRegistry for MapRegistry {
    fn resolve(&self, harness: Option<&str>) -> Option<Arc<dyn HarnessPort>> {
        let harness = harness.unwrap_or(&self.default_harness);
        self.ports
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .get(harness)
            .cloned()
    }
}

/// The legacy single-port constructor: only the implicit default resolves to the port.
pub(crate) struct SinglePort {
    pub(crate) port: Arc<dyn HarnessPort>,
}

impl HarnessRegistry for SinglePort {
    fn resolve(&self, harness: Option<&str>) -> Option<Arc<dyn HarnessPort>> {
        match harness {
            None => Some(Arc::clone(&self.port)),
            Some(_) => None,
        }
    }
}
