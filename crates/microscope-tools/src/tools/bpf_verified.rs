use std::collections::BTreeMap;

use anyhow::{Result, anyhow};

use microscope_data::syscalls::filter::Filter;
use microscope_engine::backend::bpf::sampler;
use microscope_engine::backend::syscall_engines::bpf;

pub fn measure(filter: &str) -> Result<BTreeMap<String, u64>> {
    let calls = Filter::parse(&[filter.to_owned()], &|_| None)
        .map_err(|error| anyhow!(error.0))?
        .calls;
    let mut verified: BTreeMap<String, u64> =
        bpf::verified_instructions(calls)?.into_iter().collect();
    verified.insert(
        "thin_sample".to_owned(),
        sampler::verified_thin_instructions()?,
    );
    verified.insert(
        "python_sample".to_owned(),
        sampler::verified_instructions(false)?,
    );
    verified.insert(
        "python_sample with kernel samples".to_owned(),
        sampler::verified_instructions(true)?,
    );
    Ok(verified)
}
