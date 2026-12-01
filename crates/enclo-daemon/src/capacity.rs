//! What the host gives sandboxes, and admission against it.
//!
//! The budgets are computed from the machine when the daemon starts, as
//! [Operations](../../../docs/design/06-operations.md#budgets-come-from-the-machine)
//! says, and only what runs holds any of them. A stopped sandbox is a disk
//! and costs nothing here, so admission happens when a VM is about to boot:
//! on `start`, and on a command sent to a stopped sandbox.
//!
//! - vCPUs: four per core. A vCPU is a thread, and an idle guest's threads
//!   sleep, so a laptop runs many more than it has cores.
//! - Memory: as much as the machine has, by the size each guest was given.
//!   A guest takes host memory only as it touches it, so this is an upper
//!   bound that idle guests never reach. `ENCLO_MEMORY_OVERCOMMIT` scales
//!   it, for a host that wants more guests or fewer.
//!
//! A boot that would go past either budget is refused with `host_full`.
//! Boots that are under way hold a reservation, so two that arrive
//! together cannot both take the last of the memory.
//!
//! What this file leaves out: project quotas, which arrive in milestone 3,
//! and cgroup limits, which a per-user daemon does not set.

use std::collections::HashMap;
use std::sync::Mutex;

use anyhow::Result;

use crate::error::{Code, coded};
use crate::store;

/// vCPUs per core that running sandboxes may hold together.
pub const CPU_OVERCOMMIT: u32 = 4;
/// The variable that scales the memory budget.
pub const MEMORY_OVERCOMMIT_VAR: &str = "ENCLO_MEMORY_OVERCOMMIT";

/// The host and the budgets taken from it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Budget {
    pub host_cpus: u32,
    pub host_memory_mib: u64,
    pub cpus: u32,
    pub memory_mib: u64,
}

impl Budget {
    /// The budgets of this machine.
    pub fn measure() -> Budget {
        let host_cpus = u32::from(store::max_cpus());
        // `max_memory_mib` is half of what the machine has.
        let host_memory_mib = u64::from(store::max_memory_mib()) * 2;
        let overcommit = std::env::var(MEMORY_OVERCOMMIT_VAR)
            .ok()
            .and_then(|v| v.parse::<f64>().ok())
            .filter(|v| v.is_finite() && *v > 0.0)
            .unwrap_or(1.0);
        Budget::of(host_cpus, host_memory_mib, overcommit)
    }

    pub fn of(host_cpus: u32, host_memory_mib: u64, memory_overcommit: f64) -> Budget {
        Budget {
            host_cpus,
            host_memory_mib,
            cpus: host_cpus.saturating_mul(CPU_OVERCOMMIT),
            memory_mib: (host_memory_mib as f64 * memory_overcommit) as u64,
        }
    }
}

/// What one VM holds.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Size {
    pub cpus: u32,
    pub memory_mib: u64,
}

impl std::ops::Add for Size {
    type Output = Size;
    fn add(self, other: Size) -> Size {
        Size {
            cpus: self.cpus + other.cpus,
            memory_mib: self.memory_mib + other.memory_mib,
        }
    }
}

/// Reservations of boots under way, by sandbox id.
#[derive(Debug, Default)]
pub struct Admission {
    booting: Mutex<HashMap<String, Size>>,
}

/// A reservation, released when dropped.
pub struct Reserved<'a> {
    admission: &'a Admission,
    id: String,
}

impl Drop for Reserved<'_> {
    fn drop(&mut self) {
        self.admission
            .booting
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .remove(&self.id);
    }
}

impl Admission {
    /// Admits a boot of `id` with `size`, given what the VMs that run hold
    /// now, or refuses it with `host_full`. `running` must not count `id`.
    pub fn admit(
        &self,
        budget: &Budget,
        id: &str,
        size: Size,
        running: Size,
    ) -> Result<Reserved<'_>> {
        let mut booting = self.booting.lock().unwrap_or_else(|p| p.into_inner());
        let reserved = booting
            .iter()
            .filter(|(other, _)| *other != id)
            .fold(Size::default(), |sum, (_, size)| sum + *size);
        let committed = running + reserved;
        let after = committed + size;
        if after.memory_mib > budget.memory_mib {
            return Err(coded(
                Code::HostFull,
                format!(
                    "this machine cannot boot sandbox {id}: it asks for {} MiB of memory, and the \
                     running sandboxes hold {} of the {} MiB they may have together. Stop one \
                     with `enclo stop`, or give this one less memory",
                    size.memory_mib, committed.memory_mib, budget.memory_mib
                ),
            ));
        }
        if after.cpus > budget.cpus {
            return Err(coded(
                Code::HostFull,
                format!(
                    "this machine cannot boot sandbox {id}: it asks for {} vCPUs, and the running \
                     sandboxes hold {} of the {} they may have together. Stop one with `enclo stop`",
                    size.cpus, committed.cpus, budget.cpus
                ),
            ));
        }
        booting.insert(id.to_owned(), size);
        Ok(Reserved {
            admission: self,
            id: id.to_owned(),
        })
    }

    /// What boots under way hold, for the node's report.
    pub fn reserved(&self) -> Size {
        self.booting
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .values()
            .fold(Size::default(), |sum, size| sum + *size)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::error::code_of;

    fn size(cpus: u32, memory_mib: u64) -> Size {
        Size { cpus, memory_mib }
    }

    #[test]
    fn the_budgets_follow_the_machine() {
        let budget = Budget::of(10, 32768, 1.0);
        assert_eq!((budget.cpus, budget.memory_mib), (40, 32768));
        assert_eq!(Budget::of(2, 2048, 1.5).memory_mib, 3072);
    }

    #[test]
    fn a_boot_that_fits_is_admitted_and_one_that_does_not_is_host_full() {
        let admission = Admission::default();
        let budget = Budget::of(4, 8192, 1.0);
        let held = admission
            .admit(&budget, "sb_a", size(2, 4096), size(2, 2048))
            .unwrap();
        // The reservation counts against the next boot.
        let err = admission
            .admit(&budget, "sb_b", size(2, 4096), size(2, 2048))
            .err()
            .unwrap();
        assert_eq!(code_of(&err), Code::HostFull);
        assert!(format!("{err}").contains("hold 6144 of the 8192"), "{err}");
        drop(held);
        admission
            .admit(&budget, "sb_b", size(2, 4096), size(2, 2048))
            .unwrap();
    }

    #[test]
    fn vcpus_are_admitted_four_to_a_core() {
        let admission = Admission::default();
        let budget = Budget::of(2, 1 << 20, 1.0);
        assert!(
            admission
                .admit(&budget, "sb_a", size(4, 1), size(4, 1))
                .is_ok()
        );
        let err = admission
            .admit(&budget, "sb_b", size(1, 1), size(8, 1))
            .err()
            .unwrap();
        assert_eq!(code_of(&err), Code::HostFull);
    }
}
