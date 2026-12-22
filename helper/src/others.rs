//! VMs and containers the console did not make, such as one made by hand for a test. The page can stop and
//! delete them, but never one of the console's own (those have their own buttons), and never delete the
//! instance the runners are copied from.

use std::collections::BTreeSet;

use anyhow::{Result, anyhow, bail, ensure};

use crate::{
    agents, cmd, gpu,
    host::{Settings, State, plain_name, read_text},
    sandbox,
    sys::Host,
};

impl Host {
    /// Whether the console made it: a slot's job VM, the GPU VM, the sandbox or an AI session's VM.
    pub fn ours(&self, name: &str, slots: &[String], gpu: bool) -> bool {
        let job = name
            .strip_prefix("job-")
            .is_some_and(|s| slots.iter().any(|slot| slot == s));
        job || (gpu && name == gpu::VM)
            || (name == sandbox::VM && self.sandbox_status()["state"] != "none")
            || name.starts_with(agents::PREFIX)
    }

    /// The instances runner VMs are copied from: `GOLDEN`, such as "base/golden", names "base".
    pub fn templates(&self, slots: &[String]) -> BTreeSet<String> {
        let shared = Settings::parse(&read_text(&self.paths.etc.join("config.env")));
        slots
            .iter()
            .map(|slot| self.settings(slot))
            .chain([shared])
            .filter_map(|set| {
                let golden = set.get("GOLDEN");
                let name = golden.split('/').next().unwrap_or_default();
                (!name.is_empty()).then(|| name.to_owned())
            })
            .collect()
    }

    /// One the page may stop or delete, and its state.
    fn other(&self, name: &str, slots: &[String]) -> Result<State> {
        ensure!(plain_name(name), "not a proper name: {name:?}");
        if self.ours(name, slots, self.gpu_slot().is_some()) {
            bail!("{name} is one of the console's own VMs: use its own buttons");
        }
        self.vm(name)
            .ok_or_else(|| anyhow!("there is no VM or container named {name} on this machine"))
    }

    pub fn other_stop(&self, name: &str) -> Result<String> {
        if self.other(name, &self.slots())? != State::Stopped {
            self.vm_stop(name, 30)?;
        }
        Ok(format!("{name} is stopped"))
    }

    /// For good, with its snapshots.
    pub fn other_delete(&self, name: &str) -> Result<String> {
        let slots = self.slots();
        self.other(name, &slots)?;
        ensure!(
            !self.templates(&slots).contains(name),
            "{name} is what the runner VMs are copied from, so it is not deleted from the console"
        );
        self.must(
            &cmd!["incus", "delete", "-f", name],
            &format!("{name} could not be deleted"),
        )?;
        Ok(format!("{name} is deleted"))
    }
}

#[cfg(test)]
mod tests {
    use crate::fake::{Pretend, Vm};

    fn with(host: &Pretend, name: &str, state: &str) {
        host.world().vms.insert(
            name.into(),
            Vm {
                state: state.into(),
                ..Vm::default()
            },
        );
    }

    #[test]
    fn one_made_by_hand_can_be_stopped_and_deleted() {
        let host = Pretend::new(&["a"]);
        with(&host, "perf", "RUNNING");
        assert_eq!(host.other_stop("perf").expect("stopped"), "perf is stopped");
        assert_eq!(host.world().vms["perf"].state, "STOPPED");
        assert_eq!(
            host.other_stop("perf").expect("still stopped"),
            "perf is stopped"
        );
        assert_eq!(
            host.other_delete("perf").expect("deleted"),
            "perf is deleted"
        );
        assert!(!host.world().vms.contains_key("perf"));
    }

    #[test]
    fn a_running_one_is_deleted_too() {
        let host = Pretend::new(&["a"]);
        with(&host, "perf", "RUNNING");
        host.other_delete("perf").expect("deleted");
        assert_eq!(host.ran("incus delete -f perf"), 1);
    }

    #[test]
    fn the_runners_base_is_never_deleted() {
        let host = Pretend::new(&["a"]);
        let no = host.other_delete("base").expect_err("refused");
        assert!(no.to_string().contains("copied from"), "{no}");
        assert!(host.world().vms.contains_key("base"));
    }

    #[test]
    fn the_consoles_own_vms_are_left_to_their_own_buttons() {
        let host = Pretend::new(&["a"]);
        with(&host, "agent-fix", "RUNNING");
        for name in ["job-a", "agent-fix"] {
            let no = host.other_stop(name).expect_err("refused");
            assert!(no.to_string().contains("its own buttons"), "{no}");
            host.other_delete(name).expect_err("refused");
        }
        assert_eq!(host.world().vms["job-a"].state, "RUNNING");
        assert_eq!(host.ran("incus stop"), 0);
        assert_eq!(host.ran("incus delete"), 0);
    }

    #[test]
    fn a_name_that_is_not_there_or_not_proper_is_refused() {
        let host = Pretend::new(&["a"]);
        host.other_stop("nothing").expect_err("not there");
        host.other_delete("-f").expect_err("not a name");
        host.other_delete("a b").expect_err("not a name");
        assert_eq!(host.ran("incus delete"), 0);
    }
}
