// Copyright Motia LLC and/or licensed to Motia LLC under one or more
// contributor license agreements. Licensed under the Elastic License 2.0;
// you may not use this file except in compliance with the Elastic License 2.0.
// This software is patent protected. We welcome discussions - reach out at team@iii.dev
// See LICENSE and PATENTS files for details.

//! The boundary that the workers of a check run in: a microVM, or a jail on a
//! Linux host without KVM. The request asks (`sandbox`); the host and the
//! `adapter::info` of the adapter answer, once the adapter is up:
//!
//! ```text
//! sandbox=vm|jail ──────────────────────────────────────► that one, or FX_NO_SANDBOX: the reason
//! sandbox=auto (default)
//!   the host runs VMs and the adapter makes them ───────► vm
//!   else the adapter offers a jail ─────────────────────► jail
//!   else ───────────────────────────────────────────────► FX_NO_SANDBOX: the reasons, the root step
//! ```
//!
//! `interface.json` does not name the boundary: its bytes are the same in both.

use std::path::Path;

use iii_sandbox_contract::{AdapterInfo, BOUNDARY_JAIL, BOUNDARY_VM};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use super::builder::slash_target;
use super::error::FxError;
use super::stack::{ADAPTER, ADAPTER_ENV};
use super::vm::quote;

/// The iii door: on a host that restricts unprivileged user namespaces, it runs the jail's
/// launcher and the VMM of a sealed VM. The adapter writes it beside its binary, and the root
/// step installs that copy once per machine.
pub const DOOR: &str = "iii-door";
/// The first adapter version with a jail (contract 1.7).
const JAIL_ADAPTER: &str = "0.5.4";

/// The `sandbox` of a request: where its workers run.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Deserialize, Serialize, JsonSchema)]
#[serde(rename_all = "lowercase")]
pub enum SandboxChoice {
    /// A VM when the host runs one, else a jail when the adapter offers one.
    #[default]
    Auto,
    /// A microVM: KVM on Linux, Hypervisor.framework on a Mac.
    Vm,
    /// A jail: Linux namespaces on the host's kernel.
    Jail,
}

impl SandboxChoice {
    fn as_str(self) -> &'static str {
        match self {
            SandboxChoice::Auto => "auto",
            SandboxChoice::Vm => BOUNDARY_VM,
            SandboxChoice::Jail => BOUNDARY_JAIL,
        }
    }
}

/// Where the workers of a check ran.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, JsonSchema)]
#[serde(rename_all = "lowercase")]
pub enum Boundary {
    Vm,
    Jail,
}

impl Boundary {
    /// Its name in the sandbox contract.
    pub fn as_str(self) -> &'static str {
        match self {
            Boundary::Vm => BOUNDARY_VM,
            Boundary::Jail => BOUNDARY_JAIL,
        }
    }
}

/// The boundary of a check, and why.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Chosen {
    pub boundary: Boundary,
    pub why: String,
}

impl Chosen {
    /// Its line in the report.
    pub fn line(&self) -> String {
        format!("== boundary: {} ({})", self.boundary.as_str(), self.why)
    }
}

/// What the host says of the two boundaries.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HostProbe {
    /// Why the host runs no VM; `None` when it runs them.
    pub no_vm: Option<String>,
    /// A jail runs on Linux only.
    pub linux: bool,
}

impl HostProbe {
    /// This host.
    pub fn current() -> HostProbe {
        HostProbe {
            no_vm: host_vm().err(),
            linux: cfg!(target_os = "linux"),
        }
    }
}

/// Why this host cannot run a VM: no KVM, or no Hypervisor.framework.
pub fn host_vm() -> Result<(), String> {
    #[cfg(target_os = "linux")]
    {
        std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open("/dev/kvm")
            .map(drop)
            .map_err(|error| {
                format!("this host has no KVM for the VMs of the check (/dev/kvm: {error})")
            })
    }
    #[cfg(target_os = "macos")]
    {
        let found = std::process::Command::new("sysctl")
            .args(["-n", "kern.hv_support"])
            .output()
            .ok()
            .filter(|out| out.status.success())
            .is_some_and(|out| String::from_utf8_lossy(&out.stdout).trim() == "1");
        if found {
            Ok(())
        } else {
            Err(
                "this Mac has no Hypervisor.framework for the VMs of the check \
                 (kern.hv_support is not 1)"
                    .into(),
            )
        }
    }
    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    {
        Err("the VMs of the check run on Linux with KVM or on a Mac with Apple Silicon".into())
    }
}

/// The root step of the jail: the command that runs the iii door beside the
/// adapter binary to install it, with its AppArmor profile. A Linux command:
/// its path is joined with `/` on each host, and quoted for `sh` when it has a
/// character out of a plain path.
pub fn root_step(adapter: &Path) -> String {
    let folder = slash_target(adapter.parent().unwrap_or(Path::new("")));
    let folder = if folder.is_empty() { "." } else { &folder };
    let door = format!("{folder}/{DOOR}");
    let plain = door
        .bytes()
        .all(|byte| byte.is_ascii_alphanumeric() || b"/._-+,:@%=".contains(&byte));
    let door = if plain { door } else { quote(&door) };
    format!("sudo {door} install")
}

/// The boundary of a check: what the request asks, against the host and the
/// adapter (`adapter` is its binary, for the root step).
pub fn choose(
    asked: SandboxChoice,
    host: &HostProbe,
    info: &AdapterInfo,
    adapter: &Path,
) -> Result<Chosen, FxError> {
    let vm = || match &host.no_vm {
        Some(why) => Err(why.clone()),
        None if !info.offers(BOUNDARY_VM) => Err(format!(
            "the sandbox adapter {} {} makes no VM on this host",
            info.adapter, info.adapter_version
        )),
        None => Ok(()),
    };
    let jail = || {
        if info.offers(BOUNDARY_JAIL) {
            Ok(())
        } else {
            Err(no_jail(host, info, adapter))
        }
    };
    let chosen = |boundary, why: String| Chosen { boundary, why };
    let refused = |why: String| FxError::NoSandbox(format!("sandbox={}: {why}", asked.as_str()));
    match asked {
        SandboxChoice::Vm => vm()
            .map(|()| chosen(Boundary::Vm, "sandbox=vm".into()))
            .map_err(refused),
        SandboxChoice::Jail => jail()
            .map(|()| chosen(Boundary::Jail, "sandbox=jail".into()))
            .map_err(refused),
        SandboxChoice::Auto => match vm() {
            Ok(()) => Ok(chosen(
                Boundary::Vm,
                "sandbox=auto: the host runs VMs".into(),
            )),
            Err(no_vm) => match jail() {
                Ok(()) => Ok(chosen(Boundary::Jail, format!("sandbox=auto: {no_vm}"))),
                Err(no_jail) => Err(FxError::NoSandbox(format!("{no_vm}, and {no_jail}"))),
            },
        },
    }
}

/// Why the adapter makes no jail here, and what makes one.
fn no_jail(host: &HostProbe, info: &AdapterInfo, adapter: &Path) -> String {
    let named = format!(
        "the sandbox adapter {} {}",
        info.adapter, info.adapter_version
    );
    if !host.linux {
        "a jail runs on Linux only".into()
    } else if info.boundaries.is_none() {
        format!(
            "{named} (contract {}.{}) makes no jail: a jail needs {ADAPTER} {JAIL_ADAPTER} or \
             later; set {ADAPTER_ENV} to such a build.",
            info.contract.major, info.contract.minor
        )
    } else {
        // The adapter knows which form of the step its build needs (a dev key, a pin), or
        // another cause; its reasons follow the plain step.
        // `install` replaces the door's trust file, which other adapters on the host may need.
        let mut why = format!(
            "{named} offers no jail on this host. On Ubuntu 24.04 and later, a jail needs the \
             iii door, installed once per machine as root: {} (it replaces the door's trust \
             file: repeat the --trust-* options in use)",
            root_step(adapter)
        );
        let said = info.seal_unavailable.as_deref().unwrap_or_default();
        if let Some(said) = super::seal::run::unavailable_reasons(said) {
            why.push_str("; the adapter says: ");
            why.push_str(&said);
        }
        why
    }
}

/// The boundary that `sandbox::create` made, against the one the check asked
/// for. A reply with no `boundary` is a VM (an adapter before contract 1.7).
pub fn made(created: &serde_json::Value, asked: Boundary) -> Result<(), String> {
    let made = created
        .get("boundary")
        .and_then(serde_json::Value::as_str)
        .unwrap_or(BOUNDARY_VM);
    if made == asked.as_str() {
        Ok(())
    } else {
        Err(format!(
            "the adapter made a {made}, not the {} that the check asked for",
            asked.as_str()
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    const KVM: &str = "this host has no KVM for the VMs of the check (/dev/kvm: No such file)";
    const ROOT: &str = "offers no jail on this host. On Ubuntu 24.04 and later, a jail needs the \
                        iii door, installed once per machine as root: sudo /pkg/iii-door install \
                        (it replaces the door's trust file: repeat the --trust-* options in use)";
    const OLD: &str = "(contract 1.6) makes no jail: a jail needs sandbox-libkrun 0.5.4 or later; \
                       set III_FX_SANDBOX_ADAPTER to such a build.";
    const NO_VM: &str = "the sandbox adapter sandbox-libkrun 0.5.4 makes no VM on this host";

    fn info(boundaries: Option<&[&str]>) -> AdapterInfo {
        let mut info = json!({
            "adapter": "sandbox-libkrun",
            "adapter_version": if boundaries.is_some() { "0.5.4" } else { "0.5.3" },
            "contract": { "major": 1, "minor": if boundaries.is_some() { 7 } else { 6 } },
            "features": ["network.policy"],
        });
        if let Some(boundaries) = boundaries {
            info["boundaries"] = json!(boundaries);
        }
        serde_json::from_value(info).expect("info")
    }

    fn linux(kvm: bool) -> HostProbe {
        HostProbe {
            no_vm: (!kvm).then(|| KVM.to_string()),
            linux: true,
        }
    }

    /// What a choice gives: the boundary, or the message of `FX_NO_SANDBOX`.
    fn outcome(
        asked: SandboxChoice,
        host: &HostProbe,
        info: &AdapterInfo,
    ) -> Result<Boundary, String> {
        choose(asked, host, info, Path::new("/pkg/sandbox-libkrun"))
            .map(|chosen| chosen.boundary)
            .map_err(|error| {
                assert_eq!(error.code(), "FX_NO_SANDBOX");
                error.to_string()
            })
    }

    /// An adapter's `boundaries` (none: before contract 1.7), KVM on the host,
    /// the request, and what the check gets.
    type Case = (
        Option<&'static [&'static str]>,
        bool,
        SandboxChoice,
        Result<Boundary, String>,
    );

    /// Each adapter (vm only, jail only, both, none, an adapter before 1.7),
    /// with and without KVM, for each request.
    #[test]
    fn the_boundary_of_each_adapter_host_and_request() {
        use Boundary::{Jail, Vm};
        use SandboxChoice::{Auto, Jail as AskJail, Vm as AskVm};
        let root = format!("the sandbox adapter sandbox-libkrun 0.5.4 {ROOT}");
        let old = format!("the sandbox adapter sandbox-libkrun 0.5.3 {OLD}");
        let vm_no_kvm = Err(format!("sandbox=vm: {KVM}"));
        let vm_not_made = Err(format!("sandbox=vm: {NO_VM}"));
        let jail_root = Err(format!("sandbox=jail: {root}"));
        let jail_old = Err(format!("sandbox=jail: {old}"));
        let auto_kvm_root = Err(format!("{KVM}, and {root}"));
        let auto_vm_root = Err(format!("{NO_VM}, and {root}"));
        let auto_kvm_old = Err(format!("{KVM}, and {old}"));
        let (vm, jail, both, none): (&[&str], &[&str], &[&str], &[&str]) =
            (&["vm"], &["jail"], &["vm", "jail"], &[]);
        let cases: Vec<Case> = vec![
            (Some(vm), true, Auto, Ok(Vm)),
            (Some(vm), true, AskVm, Ok(Vm)),
            (Some(vm), true, AskJail, jail_root.clone()),
            (Some(vm), false, Auto, auto_kvm_root.clone()),
            (Some(vm), false, AskVm, vm_no_kvm.clone()),
            (Some(vm), false, AskJail, jail_root.clone()),
            (Some(jail), true, Auto, Ok(Jail)),
            (Some(jail), true, AskVm, vm_not_made.clone()),
            (Some(jail), true, AskJail, Ok(Jail)),
            (Some(jail), false, Auto, Ok(Jail)),
            (Some(jail), false, AskVm, vm_no_kvm.clone()),
            (Some(jail), false, AskJail, Ok(Jail)),
            (Some(both), true, Auto, Ok(Vm)),
            (Some(both), true, AskVm, Ok(Vm)),
            (Some(both), true, AskJail, Ok(Jail)),
            (Some(both), false, Auto, Ok(Jail)),
            (Some(both), false, AskVm, vm_no_kvm.clone()),
            (Some(both), false, AskJail, Ok(Jail)),
            (Some(none), true, Auto, auto_vm_root),
            (Some(none), true, AskVm, vm_not_made),
            (Some(none), true, AskJail, jail_root.clone()),
            (Some(none), false, Auto, auto_kvm_root),
            (Some(none), false, AskVm, vm_no_kvm.clone()),
            (Some(none), false, AskJail, jail_root),
            (None, true, Auto, Ok(Vm)),
            (None, true, AskVm, Ok(Vm)),
            (None, true, AskJail, jail_old.clone()),
            (None, false, Auto, auto_kvm_old),
            (None, false, AskVm, vm_no_kvm),
            (None, false, AskJail, jail_old),
        ];
        for (boundaries, kvm, asked, wanted) in cases {
            assert_eq!(
                outcome(asked, &linux(kvm), &info(boundaries)),
                wanted,
                "boundaries {boundaries:?}, kvm {kvm}, sandbox={}",
                asked.as_str()
            );
        }
    }

    /// The adapter knows why its door cannot run the jail (a dev build whose key the door does
    /// not trust, a pinned build that differs, ...): its reasons follow the plain root step.
    #[test]
    fn no_jail_gives_the_adapter_reasons() {
        let mut adapter = info(Some(&["vm"]));
        adapter.seal_unavailable = Some(vec![
            "root step needed again: the door does not trust this adapter's key: sudo \
             /pkg/iii-door install --trust-dev-key"
                .into(),
            "cgroup: no delegated cgroup v2 parent\nwith cpu".into(),
        ]);
        assert_eq!(
            outcome(SandboxChoice::Jail, &linux(true), &adapter),
            Err(format!(
                "sandbox=jail: the sandbox adapter sandbox-libkrun 0.5.4 {ROOT}; the adapter \
                 says: root step needed again: the door does not trust this adapter's key: sudo \
                 /pkg/iii-door install --trust-dev-key; cgroup: no delegated cgroup v2 parent \
                 with cpu"
            ))
        );
    }

    /// A Mac runs VMs only: no jail, and no root step to name.
    #[test]
    fn a_mac_has_no_jail() {
        let mac = |vm: bool| HostProbe {
            no_vm: (!vm).then(|| "this Mac has no Hypervisor.framework".to_string()),
            linux: false,
        };
        let adapter = info(Some(&["vm"]));
        assert_eq!(
            outcome(SandboxChoice::Auto, &mac(true), &adapter),
            Ok(Boundary::Vm)
        );
        assert_eq!(
            outcome(SandboxChoice::Auto, &mac(false), &adapter),
            Err("this Mac has no Hypervisor.framework, and a jail runs on Linux only".into())
        );
        assert_eq!(
            outcome(SandboxChoice::Jail, &mac(true), &info(None)),
            Err("sandbox=jail: a jail runs on Linux only".into())
        );
    }

    #[test]
    fn the_report_line_says_why() {
        let chosen = |asked, kvm| {
            choose(
                asked,
                &linux(kvm),
                &info(Some(&["vm", "jail"])),
                Path::new("/a/b"),
            )
            .expect("chosen")
            .line()
        };
        assert_eq!(
            chosen(SandboxChoice::Auto, true),
            "== boundary: vm (sandbox=auto: the host runs VMs)"
        );
        assert_eq!(
            chosen(SandboxChoice::Auto, false),
            format!("== boundary: jail (sandbox=auto: {KVM})")
        );
        assert_eq!(
            chosen(SandboxChoice::Jail, true),
            "== boundary: jail (sandbox=jail)"
        );
    }

    #[test]
    fn the_request_names_the_choice_in_lower_case() {
        let parse = |value| serde_json::from_value::<SandboxChoice>(json!(value));
        assert_eq!(parse("auto").expect("auto"), SandboxChoice::Auto);
        assert_eq!(parse("vm").expect("vm"), SandboxChoice::Vm);
        assert_eq!(parse("jail").expect("jail"), SandboxChoice::Jail);
        assert!(parse("VM").is_err() && parse("container").is_err());
        assert_eq!(SandboxChoice::default(), SandboxChoice::Auto);
        assert_eq!(
            serde_json::to_value(Boundary::Jail).expect("json"),
            json!("jail")
        );
    }

    #[test]
    fn the_root_step_names_the_door_beside_the_adapter() {
        assert_eq!(
            root_step(Path::new(
                "/home/u/.iii/cache/sandbox-libkrun/0.5.4/sandbox-libkrun"
            )),
            "sudo /home/u/.iii/cache/sandbox-libkrun/0.5.4/iii-door install"
        );
        assert_eq!(
            root_step(Path::new("target/release/sandbox-libkrun")),
            "sudo target/release/iii-door install"
        );
        assert_eq!(
            root_step(Path::new("sandbox-libkrun")),
            "sudo ./iii-door install"
        );
    }

    /// A path with a space or a `'` is quoted: the command copies into a shell
    /// as three words.
    #[test]
    fn the_root_step_quotes_a_path_that_needs_it() {
        let step = root_step(Path::new("/tmp/my adapter/it's/sandbox-libkrun"));
        assert_eq!(step, r"sudo '/tmp/my adapter/it'\''s/iii-door' install");
        #[cfg(unix)]
        {
            let words = step.replacen("sudo", "printf '%s\\n'", 1);
            let out = std::process::Command::new("sh")
                .args(["-c", &words])
                .output()
                .expect("sh");
            assert_eq!(
                String::from_utf8_lossy(&out.stdout),
                "/tmp/my adapter/it's/iii-door\ninstall\n"
            );
        }
    }

    #[test]
    fn the_adapter_must_make_the_boundary_it_was_asked_for() {
        let old = json!({ "sandbox_id": "s", "image": "node" });
        assert_eq!(made(&old, Boundary::Vm), Ok(()));
        assert_eq!(
            made(&old, Boundary::Jail),
            Err("the adapter made a vm, not the jail that the check asked for".into())
        );
        let jail = json!({ "sandbox_id": "s", "image": "node", "boundary": "jail" });
        assert_eq!(made(&jail, Boundary::Jail), Ok(()));
        assert!(made(&jail, Boundary::Vm).is_err());
    }
}
