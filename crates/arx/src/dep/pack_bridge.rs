use super::{package_manifest, recipe::BuildPlan, runner::BuildResult};
use anyhow::Result;
use arx_pack::Format;
use std::path::{Path, PathBuf};

pub fn package_outputs(
    plan: &BuildPlan,
    result: &BuildResult,
    out_dir: &Path,
    formats: &[Format],
) -> Result<Vec<PathBuf>> {
    let manifest = package_manifest(plan, result)?;
    std::fs::create_dir_all(out_dir)?;
    formats
        .iter()
        .map(|f| match f {
            Format::Deb => arx_pack::build_deb(&manifest, out_dir),
            Format::Rpm => arx_pack::build_rpm(&manifest, out_dir),
            Format::Apk => arx_pack::build_apk(&manifest, out_dir),
            Format::Arch => arx_pack::build_arch_pkg(&manifest, out_dir),
        })
        .collect()
}
