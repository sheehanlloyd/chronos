//! Facts about the machine and toolchain a benchmark ran on. A number
//! without these is not comparable with anything.

use std::process::Command;

use serde::Serialize;

/// Whether the machine looks like a virtual or emulated one.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Virtualization {
    /// `emulated` (a software CPU model was recognised), `virtual-machine`
    /// (a hypervisor or emulator, cannot tell which), or `none-detected`.
    pub verdict: String,
    /// What the verdict is based on.
    pub evidence: Vec<String>,
}

/// Host and toolchain description stored with every benchmark report.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct HostMeta {
    /// `uname` system name.
    pub uname_sysname: String,
    /// `uname` machine (`aarch64`, `x86_64`).
    pub uname_machine: String,
    /// `uname` kernel release.
    pub uname_release: String,
    /// CPU model as far as `/proc/cpuinfo` tells.
    pub cpu_model: String,
    /// Logical CPUs available to this process.
    pub cores: usize,
    /// C library version.
    pub glibc_version: String,
    /// First line of `gcc --version`.
    pub gcc_version: String,
    /// The Rust compiler this tool was built with.
    pub rustc_version: String,
    /// Best-effort virtualisation or emulation detection.
    pub virtualization: Virtualization,
    /// One plain sentence on what kind of machine the numbers come from,
    /// derived from the detection above: whether this is real AArch64
    /// hardware, a virtual machine, or a software-emulated CPU.
    pub measured_on: String,
    /// What the person running the benchmark said about the machine
    /// (`--environment`), verbatim. The tool cannot see through an
    /// emulator to the machine underneath; this is where that is stated.
    pub declared_environment: Option<String>,
    /// Git commit of the working tree, if available.
    pub git_commit: Option<String>,
    /// True when the working tree has uncommitted changes.
    pub git_dirty: Option<bool>,
}

/// The CPU model from `/proc/cpuinfo` text.
///
/// x86 kernels print a `model name`. AArch64 kernels usually print only
/// numeric identification, so the implementer, part, variant and
/// revision of the first CPU are joined instead.
pub fn parse_cpu_model(cpuinfo: &str) -> String {
    let field = |name: &str| -> Option<String> {
        cpuinfo.lines().find_map(|line| {
            let (key, value) = line.split_once(':')?;
            (key.trim() == name).then(|| value.trim().to_string())
        })
    };
    if let Some(model) = field("model name").or_else(|| field("Model")) {
        return model;
    }
    match (field("CPU implementer"), field("CPU part")) {
        (Some(implementer), Some(part)) => {
            let mut text = format!("implementer {implementer} part {part}");
            if let Some(variant) = field("CPU variant") {
                text.push_str(&format!(" variant {variant}"));
            }
            if let Some(revision) = field("CPU revision") {
                text.push_str(&format!(" revision {revision}"));
            }
            text
        }
        _ => "unknown".to_string(),
    }
}

/// Decide whether the machine is virtual or emulated from `/proc/cpuinfo`
/// text and the DMI vendor and product strings.
///
/// This is best effort. Software emulation is only recognised when the
/// CPU identifies as QEMU's own model (implementer `0x00` on AArch64);
/// an emulator that imitates a real CPU, or hardware virtualisation that
/// hides itself, is reported as `none-detected`.
pub fn detect_virtualization(cpuinfo: &str, dmi_vendor: &str, dmi_product: &str) -> Virtualization {
    let mut evidence = Vec::new();
    let mut emulated = false;
    let mut virtual_machine = false;

    let implementer = cpuinfo.lines().find_map(|line| {
        let (key, value) = line.split_once(':')?;
        (key.trim() == "CPU implementer").then(|| value.trim().to_string())
    });
    if implementer.as_deref() == Some("0x00") {
        emulated = true;
        evidence.push("cpuinfo: CPU implementer 0x00 (QEMU software CPU model)".to_string());
    }
    let has_hypervisor_flag = cpuinfo.lines().any(|line| {
        line.starts_with("flags") && line.split_whitespace().any(|w| w == "hypervisor")
    });
    if has_hypervisor_flag {
        virtual_machine = true;
        evidence.push("cpuinfo: hypervisor flag".to_string());
    }
    for (label, text) in [("sys_vendor", dmi_vendor), ("product_name", dmi_product)] {
        let lower = text.to_lowercase();
        if [
            "qemu",
            "kvm",
            "vmware",
            "virtualbox",
            "xen",
            "bochs",
            "firecracker",
        ]
        .iter()
        .any(|needle| lower.contains(needle))
        {
            virtual_machine = true;
            evidence.push(format!("dmi {label}: {}", text.trim()));
        }
    }
    let verdict = if emulated {
        "emulated"
    } else if virtual_machine {
        "virtual-machine"
    } else {
        "none-detected"
    };
    Virtualization {
        verdict: verdict.to_string(),
        evidence,
    }
}

fn read_trimmed(path: &str) -> String {
    std::fs::read_to_string(path)
        .map(|s| s.trim().to_string())
        .unwrap_or_default()
}

fn first_line_of(cmd: &str, args: &[&str]) -> Option<String> {
    let out = Command::new(cmd).args(args).output().ok()?;
    if !out.status.success() {
        return None;
    }
    String::from_utf8_lossy(&out.stdout)
        .lines()
        .next()
        .map(|l| l.trim().to_string())
}

fn uname() -> (String, String, String) {
    // SAFETY: `utsname` is plain data; `uname` fills it in on success and
    // the fields are NUL-terminated C strings inside the struct.
    unsafe {
        let mut uts: libc::utsname = std::mem::zeroed();
        if libc::uname(&mut uts) != 0 {
            let unknown = || "unknown".to_string();
            return (unknown(), unknown(), unknown());
        }
        let text = |field: &[libc::c_char]| {
            std::ffi::CStr::from_ptr(field.as_ptr())
                .to_string_lossy()
                .to_string()
        };
        (text(&uts.sysname), text(&uts.machine), text(&uts.release))
    }
}

#[cfg(all(target_os = "linux", target_env = "gnu"))]
fn glibc_version() -> String {
    // SAFETY: gnu_get_libc_version returns a pointer to a static string.
    unsafe {
        std::ffi::CStr::from_ptr(libc::gnu_get_libc_version())
            .to_string_lossy()
            .to_string()
    }
}

#[cfg(not(all(target_os = "linux", target_env = "gnu")))]
fn glibc_version() -> String {
    "not glibc".to_string()
}

/// The sentence stored as [`HostMeta::measured_on`].
pub fn measured_on(machine: &str, virtualization: &Virtualization) -> String {
    match virtualization.verdict.as_str() {
        "emulated" => format!(
            "SOFTWARE EMULATION: the {machine} CPU is a QEMU software model (TCG), not real \
             {machine} hardware. Timings here are those of an emulator and say nothing about \
             real hardware."
        ),
        "virtual-machine" => format!(
            "VIRTUAL MACHINE: a hypervisor or emulator was detected on this {machine} machine; \
             whether the CPU is emulated could not be determined. Not a bare-metal measurement."
        ),
        _ => format!(
            "No virtualisation or emulation was detected on this {machine} machine (detection \
             is best effort)."
        ),
    }
}

/// Collect the description of this machine.
pub fn collect(declared_environment: Option<String>) -> HostMeta {
    let cpuinfo = std::fs::read_to_string("/proc/cpuinfo").unwrap_or_default();
    let (uname_sysname, uname_machine, uname_release) = uname();
    let git_commit = first_line_of("git", &["rev-parse", "HEAD"]);
    let git_dirty = Command::new("git")
        .args(["status", "--porcelain"])
        .output()
        .ok()
        .filter(|o| o.status.success())
        .map(|o| !o.stdout.is_empty());
    let virtualization = detect_virtualization(
        &cpuinfo,
        &read_trimmed("/sys/class/dmi/id/sys_vendor"),
        &read_trimmed("/sys/class/dmi/id/product_name"),
    );
    HostMeta {
        measured_on: measured_on(&uname_machine, &virtualization),
        declared_environment,
        uname_sysname,
        uname_machine,
        uname_release,
        cpu_model: parse_cpu_model(&cpuinfo),
        cores: std::thread::available_parallelism().map_or(0, |n| n.get()),
        glibc_version: glibc_version(),
        gcc_version: first_line_of("gcc", &["--version"]).unwrap_or_else(|| "unknown".to_string()),
        rustc_version: crate::RUSTC_VERSION.to_string(),
        virtualization,
        git_commit,
        git_dirty,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const X86: &str = "processor\t: 0\nvendor_id\t: GenuineIntel\nmodel name\t: Intel(R) Xeon(R) Platinum 8375C CPU @ 2.90GHz\nflags\t\t: fpu vme hypervisor sse\n";
    const ARM_QEMU: &str = "processor\t: 0\nBogoMIPS\t: 125.00\nFeatures\t: fp asimd\nCPU implementer\t: 0x00\nCPU architecture: 8\nCPU variant\t: 0x0\nCPU part\t: 0x051\nCPU revision\t: 0\n";
    const ARM_REAL: &str = "processor\t: 0\nCPU implementer\t: 0x41\nCPU architecture: 8\nCPU variant\t: 0x1\nCPU part\t: 0xd0c\nCPU revision\t: 1\n";

    #[test]
    fn cpu_model_from_x86_and_arm_cpuinfo() {
        assert_eq!(
            parse_cpu_model(X86),
            "Intel(R) Xeon(R) Platinum 8375C CPU @ 2.90GHz"
        );
        assert_eq!(
            parse_cpu_model(ARM_REAL),
            "implementer 0x41 part 0xd0c variant 0x1 revision 1"
        );
        assert_eq!(parse_cpu_model(""), "unknown");
    }

    #[test]
    fn qemu_software_cpu_is_reported_as_emulated() {
        let v = detect_virtualization(ARM_QEMU, "QEMU", "QEMU Virtual Machine");
        assert_eq!(v.verdict, "emulated");
        assert_eq!(v.evidence.len(), 3);
    }

    #[test]
    fn hypervisor_without_a_software_cpu_is_a_virtual_machine() {
        let v = detect_virtualization(X86, "", "");
        assert_eq!(v.verdict, "virtual-machine");
        let v = detect_virtualization(ARM_REAL, "Amazon EC2", "KVM guest");
        assert_eq!(v.verdict, "virtual-machine");
    }

    #[test]
    fn bare_metal_has_nothing_detected() {
        let v = detect_virtualization(ARM_REAL, "Ampere(R)", "Altra");
        assert_eq!(v.verdict, "none-detected");
        assert!(v.evidence.is_empty());
    }

    #[test]
    fn an_emulated_cpu_is_never_described_as_hardware() {
        let emulated = Virtualization {
            verdict: "emulated".to_string(),
            evidence: Vec::new(),
        };
        let text = measured_on("aarch64", &emulated);
        assert!(text.starts_with("SOFTWARE EMULATION"), "{text}");
        assert!(text.contains("not real aarch64 hardware"), "{text}");
        let vm = Virtualization {
            verdict: "virtual-machine".to_string(),
            evidence: Vec::new(),
        };
        assert!(measured_on("aarch64", &vm).starts_with("VIRTUAL MACHINE"));
        let none = Virtualization {
            verdict: "none-detected".to_string(),
            evidence: Vec::new(),
        };
        assert!(measured_on("aarch64", &none).contains("best effort"));
    }

    #[test]
    fn collected_metadata_is_filled_in() {
        // Runs git and gcc; keep clear of tests that watch child processes.
        let _guard = chronos_tests::process_test_guard();
        let m = collect(Some("a test machine".to_string()));
        assert_eq!(m.declared_environment.as_deref(), Some("a test machine"));
        assert!(m.measured_on.contains(&m.uname_machine));
        assert_eq!(m.uname_sysname, "Linux");
        assert_eq!(m.uname_machine, std::env::consts::ARCH);
        assert!(!m.uname_release.is_empty());
        assert!(m.cores >= 1);
        assert!(m.rustc_version.starts_with("rustc "));
        assert!(m
            .glibc_version
            .chars()
            .next()
            .is_some_and(|c| c.is_ascii_digit()));
        assert_ne!(m.cpu_model, "");
        assert!(["emulated", "virtual-machine", "none-detected"]
            .contains(&m.virtualization.verdict.as_str()));
        // Serialises with every key present.
        let json = serde_json::to_value(&m).unwrap();
        for key in [
            "uname_machine",
            "uname_release",
            "cpu_model",
            "cores",
            "glibc_version",
            "gcc_version",
            "rustc_version",
            "virtualization",
            "git_commit",
        ] {
            assert!(json.get(key).is_some(), "missing {key}");
        }
    }
}
