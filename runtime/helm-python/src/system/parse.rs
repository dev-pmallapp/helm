use helm_devices::DeviceParams;
use helm_engine::{ExecMode, TimingChoice, TimingMemModelConfig};
use pyo3::prelude::*;

// ── Shared parsing helpers ───────────────────────────────────────────────────

pub(crate) fn parse_mode(s: &str) -> PyResult<ExecMode> {
    match s {
        "se" | "syscall" => Ok(ExecMode::Syscall),
        "functional" | "fe" => Ok(ExecMode::Functional),
        "fs" | "system" => Ok(ExecMode::System),
        other => Err(pyo3::exceptions::PyValueError::new_err(format!(
            "unknown mode '{other}'"
        ))),
    }
}

pub(crate) fn parse_gic_version(
    s: &str,
) -> PyResult<helm_engine::platform::arm_virt::ArmVirtGicVersion> {
    match s {
        "v2" => Ok(helm_engine::platform::arm_virt::ArmVirtGicVersion::V2),
        "v3" => Ok(helm_engine::platform::arm_virt::ArmVirtGicVersion::V3),
        other => Err(pyo3::exceptions::PyValueError::new_err(format!(
            "unknown gic_version '{other}' (expected 'v2' or 'v3')"
        ))),
    }
}

pub(crate) fn parse_timing(s: &str, ipc: f64) -> PyResult<TimingChoice> {
    match s.strip_prefix("interval") {
        Some("") => Ok(TimingChoice::IntervalTiming {
            ipc,
            interval_len: 10_000,
            mem_model: TimingMemModelConfig::default(),
        }),
        Some(rest) => parse_interval_timing(rest, ipc),
        None => match s {
            "virtual" => Ok(TimingChoice::VirtualTiming { ipc }),
            "accurate" => Ok(TimingChoice::AccurateTiming),
            other => Err(pyo3::exceptions::PyValueError::new_err(format!(
                "unknown timing '{other}'"
            ))),
        },
    }
}

pub(super) fn parse_interval_timing(rest: &str, ipc: f64) -> PyResult<TimingChoice> {
    let Some(params) = rest.strip_prefix(':') else {
        return Err(pyo3::exceptions::PyValueError::new_err(format!(
            "invalid interval timing suffix '{rest}'"
        )));
    };

    let mut interval_len = 10_000;
    let mut mem_model = TimingMemModelConfig::default();

    for entry in params.split(',') {
        let entry = entry.trim();
        if entry.is_empty() {
            continue;
        }
        let Some((key, value)) = entry.split_once('=') else {
            return Err(pyo3::exceptions::PyValueError::new_err(format!(
                "invalid interval timing option '{entry}'"
            )));
        };
        let key = key.trim();
        let value = value.trim();
        match key {
            "interval_len" => interval_len = parse_u64_option(key, value)?,
            "l1d_size" => mem_model.l1d.size_bytes = parse_size_option(key, value)?,
            "l1d_assoc" => mem_model.l1d.assoc = parse_usize_option(key, value)?,
            "l1d_line" | "l1d_line_size" => {
                mem_model.l1d.line_size = parse_usize_option(key, value)?
            }
            "l2_size" => mem_model.l2.size_bytes = parse_size_option(key, value)?,
            "l2_assoc" => mem_model.l2.assoc = parse_usize_option(key, value)?,
            "l2_line" | "l2_line_size" => mem_model.l2.line_size = parse_usize_option(key, value)?,
            other => {
                return Err(pyo3::exceptions::PyValueError::new_err(format!(
                    "unknown interval timing option '{other}'"
                )));
            }
        }
    }

    Ok(TimingChoice::IntervalTiming {
        ipc,
        interval_len,
        mem_model,
    })
}

pub(super) fn parse_u64_option(key: &str, value: &str) -> PyResult<u64> {
    value.parse::<u64>().map_err(|e| {
        pyo3::exceptions::PyValueError::new_err(format!(
            "invalid interval timing value for {key}: '{value}' ({e})"
        ))
    })
}

pub(super) fn parse_usize_option(key: &str, value: &str) -> PyResult<usize> {
    let parsed = value.parse::<usize>().map_err(|e| {
        pyo3::exceptions::PyValueError::new_err(format!(
            "invalid interval timing value for {key}: '{value}' ({e})"
        ))
    })?;
    Ok(parsed.max(1))
}

pub(super) fn parse_size_option(key: &str, value: &str) -> PyResult<usize> {
    let bytes = DeviceParams::parse_memory_size(value).map_err(|e| {
        pyo3::exceptions::PyValueError::new_err(format!(
            "invalid interval timing size for {key}: '{value}' ({e})"
        ))
    })?;
    usize::try_from(bytes).map_err(|_| {
        pyo3::exceptions::PyValueError::new_err(format!(
            "interval timing size for {key} exceeds host usize capacity: '{value}'"
        ))
    })
}
