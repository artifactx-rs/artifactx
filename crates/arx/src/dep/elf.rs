use anyhow::{Context, Result};
use goblin::Object;
use std::path::Path;

pub fn scan_binary_deps(path: &Path) -> Result<Vec<String>> {
    let bytes =
        std::fs::read(path).with_context(|| format!("reading binary {}", path.display()))?;
    let mut deps = match Object::parse(&bytes) {
        Ok(Object::Elf(e)) => e.libraries.into_iter().map(str::to_owned).collect(),
        Ok(Object::Mach(goblin::mach::Mach::Binary(m))) => {
            m.libs.into_iter().map(str::to_owned).collect()
        }
        Ok(Object::Mach(goblin::mach::Mach::Fat(m))) => m
            .iter_arches()
            .filter_map(|a| a.ok())
            .filter_map(|a| goblin::mach::MachO::parse(&bytes, a.offset as usize).ok())
            .flat_map(|m| m.libs.into_iter().map(str::to_owned).collect::<Vec<_>>())
            .collect(),
        _ => Vec::new(),
    };
    deps.sort();
    deps.dedup();
    Ok(deps)
}

pub fn detect_binary_arch(path: &Path) -> Result<Option<String>> {
    use goblin::{
        elf::header::{EM_AARCH64, EM_ARM, EM_RISCV, EM_X86_64},
        mach::Mach,
    };
    let bytes =
        std::fs::read(path).with_context(|| format!("reading binary {}", path.display()))?;
    let arch = match Object::parse(&bytes) {
        Ok(Object::Elf(binary)) => match binary.header.e_machine {
            EM_X86_64 => Some("amd64"),
            EM_AARCH64 => Some("arm64"),
            EM_ARM => Some("armhf"),
            EM_RISCV => Some("riscv64"),
            _ => None,
        },
        Ok(Object::Mach(Mach::Binary(binary))) => mach_arch(binary.header.cputype),
        Ok(Object::Mach(Mach::Fat(binary))) => binary
            .iter_arches()
            .filter_map(std::result::Result::ok)
            .find_map(|arch| mach_arch(arch.cputype)),
        _ => None,
    };
    Ok(arch.map(str::to_owned))
}

fn mach_arch(cputype: u32) -> Option<&'static str> {
    use goblin::mach::cputype::{CPU_TYPE_ARM64, CPU_TYPE_X86_64};
    match cputype {
        CPU_TYPE_X86_64 => Some("amd64"),
        CPU_TYPE_ARM64 => Some("arm64"),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn text_is_not_binary() {
        let d = tempfile::tempdir().unwrap();
        let p = d.path().join("x");
        std::fs::write(&p, "plain text").unwrap();
        assert!(scan_binary_deps(&p).unwrap().is_empty());
    }

    #[test]
    fn scans_current_executable_without_error() {
        let deps = scan_binary_deps(&std::env::current_exe().unwrap()).unwrap();
        assert!(deps.iter().all(|dep| !dep.is_empty()));
    }

    #[test]
    fn detects_current_executable_architecture() {
        assert!(matches!(
            detect_binary_arch(&std::env::current_exe().unwrap())
                .unwrap()
                .as_deref(),
            Some("amd64" | "arm64")
        ));
    }

    #[test]
    fn text_has_no_detectable_architecture() {
        let d = tempfile::tempdir().unwrap();
        let p = d.path().join("text");
        std::fs::write(&p, "not a binary").unwrap();
        assert_eq!(detect_binary_arch(&p).unwrap(), None);
    }
}
