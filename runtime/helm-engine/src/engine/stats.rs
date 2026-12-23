//! Performance counters and the stats registry for `HelmEngine`.

use super::HelmEngine;
use crate::session;
use crate::session::Aarch64Core;
use helm_hw_rtc::Pl031;
use helm_stats::{JitPerfStats, StatsProducer, StatsRegistry, StatsScope};
use helm_timing::TimingModel;

impl<T: TimingModel> HelmEngine<T> {
    pub fn jit_perf_stats(&self) -> JitPerfStats {
        #[allow(unused_mut)]
        let mut stats = self.jit_stats.clone();
        #[cfg(feature = "jit")]
        {
            if let Some(cache) = &self.jit_cache {
                stats.cache_entries = cache.len();
                stats.cache_promotions = cache.promotions();
                stats.cache_evictions = cache.evictions();
            }
            #[cfg(feature = "jit")]
            if let Some(cache) = &self.jit_trace_cache {
                stats.trace_cache_entries = cache.len();
            }
        }
        stats
    }

    /// Register a durable `StatsProducer` at `path`. The producer is
    /// walked exactly once on the first `stats_registry()` call after
    /// registration. Producers whose handles are interior-mutable
    /// (`PerfCounter`, `LabelCounter`) need this path; producers that
    /// snapshot from a foreign struct each call should be hooked
    /// through the engine's snapshot pass below instead.
    ///
    /// No-op (apart from storing the box) when `helm-stats/stats` is
    /// off, since `StatsScope`'s methods all collapse.
    ///
    /// See `docs/research/gem5-stats-helm-adaptation.md` § 3.7
    /// (Slice S4.5 follow-up).
    pub fn register_producer(
        &mut self,
        path: impl Into<String>,
        producer: Box<dyn StatsProducer + Send + Sync + 'static>,
    ) {
        self.durable_producers.push((path.into(), producer));
        // Force a re-walk on the next stats_registry() call so the
        // newly added producer is visible.
        self.stats_registered = false;
    }

    /// Borrow the engine's hierarchical stats registry. Idempotently
    /// walks every registered durable producer (JIT counters under
    /// `system.cpu.jit.*`, plus anything passed to
    /// `register_producer`). On every call, also refreshes the
    /// snapshot-style engine + MMU gauges from the latest engine
    /// state -- those values come from foreign structs (timing model,
    /// `Aarch64Tlb::stats()`) that aren't `PerfCounter`-backed yet.
    ///
    /// With `helm-stats/stats` off, the registry is a ZST and this
    /// method has no observable side effect.
    pub fn stats_registry(&mut self) -> &mut StatsRegistry {
        if !self.stats_registered {
            // Wire the JIT producer at `system.cpu.jit`. JIT counters
            // are interior-mutable, so a single registration is
            // enough -- subsequent reads see live updates.
            {
                let mut jit_scope = StatsScope::new(&mut self.stats_registry, "system.cpu.jit");
                self.jit_stats.register_stats(&mut jit_scope);
            }
            // Wire the CPU producer per vCPU. Counters are
            // interior-mutable; we collapse to `system.cpu.*` on
            // single-vCPU systems for test stability and fan out to
            // `system.cpu<N>.*` otherwise.
            self.ensure_cpu_stats_sized();
            let single_cpu = self.cpu_stats.len() <= 1;
            for (idx, cs) in self.cpu_stats.iter().enumerate() {
                let prefix = if single_cpu {
                    "system.cpu".to_string()
                } else {
                    format!("system.cpu{idx}")
                };
                let mut cpu_scope = StatsScope::new(&mut self.stats_registry, prefix);
                cs.register_stats(&mut cpu_scope);
            }
            // Wire the memory backend's stats producer at
            // `system.mem`. FlatMem is interior-mutable, so a
            // single registration is enough.
            {
                let mem_stats = self.memory.stats.clone();
                let mut mem_scope = StatsScope::new(&mut self.stats_registry, "system.mem");
                mem_stats.register_stats(&mut mem_scope);
            }
            // Per-region MemStats fan-out at
            // `system.mem.region<N>.*`. region_stats is sized to
            // match the regions vec, so this iterates every mapped
            // FlatMemRegion's PerfCounter slots.
            {
                let region_count = self.memory.region_stats.len();
                for idx in 0..region_count {
                    let rs = self.memory.region_stats[idx].clone();
                    let prefix = format!("system.mem.region{idx}");
                    let mut scope = StatsScope::new(&mut self.stats_registry, prefix);
                    rs.register_stats(&mut scope);
                }
            }
            // Wire the GIC stats producer at `system.gic` if an
            // arm-virt-style board is installed. The GIC state lives
            // behind an Arc<Mutex<...>>; clone the IntcStats handle
            // out of the lock and register against it. The handle
            // itself shares storage via Arc<AtomicU64> so subsequent
            // hot-path increments inside the GIC remain visible.
            if let Some(intc) = self.gic_intc_stats() {
                let mut gic_scope = StatsScope::new(&mut self.stats_registry, "system.gic");
                intc.register_stats(&mut gic_scope);
            }
            // Wire the SMMUv3 IommuStats producer at
            // `system.iommu.smmu` if an arm-virt-style board has one
            // installed. Cloning the handle is cheap (the underlying
            // PerfCounter slots share Arc storage) so subsequent
            // hot-path increments inside translate() remain visible.
            if let Some(iommu) = self.smmu_iommu_stats() {
                let mut iommu_scope =
                    StatsScope::new(&mut self.stats_registry, "system.iommu.smmu");
                iommu.register_stats(&mut iommu_scope);
            }
            // Wire the RTC's `RtcStats` producer at `system.rtc` if
            // the arm-virt board has a PL031 installed. Counters are
            // interior-mutable; cloning the handle is cheap.
            if let Some(rtc) = self.rtc_stats() {
                let mut rtc_scope = StatsScope::new(&mut self.stats_registry, "system.rtc");
                rtc.register_stats(&mut rtc_scope);
            }
            // Wire the fw_cfg `FwCfgStats` producer at
            // `system.fw_cfg` if the arm-virt board has a
            // FwCfgMmio installed (always true today, but the
            // accessor is `Option`-typed for symmetry).
            if let Some(fw_cfg) = self.fw_cfg_stats() {
                let mut fw_cfg_scope = StatsScope::new(&mut self.stats_registry, "system.fw_cfg");
                fw_cfg.register_stats(&mut fw_cfg_scope);
            }
            // Wire the PCI host bridge `PciBusStats` producer at
            // `system.pci.<name>` if any `PciBus` is mapped on the
            // arm-virt board. Bus name comes from the device
            // itself (e.g. "pci0").
            if let Some((name, pci)) = self.pci_bus_stats() {
                let path = format!("system.pci.{name}");
                let mut pci_scope = StatsScope::new(&mut self.stats_registry, path);
                pci.register_stats(&mut pci_scope);
            }
            // Walk every caller-registered durable producer.
            for (path, producer) in &self.durable_producers {
                let mut scope = StatsScope::new(&mut self.stats_registry, path.as_str());
                producer.register_stats(&mut scope);
            }
            self.stats_registered = true;
        }
        self.refresh_engine_snapshot();
        &mut self.stats_registry
    }

    /// Snapshot pass for foreign-struct gauges. Called from
    /// `stats_registry()` on every borrow so cold-path readers see
    /// the latest values without forcing the producing struct to be
    /// `PerfCounter`-backed.
    ///
    /// Today this covers:
    /// - `system.cpu.cycles` (from `TimingModel::current_cycles`)
    /// - `system.cpu.insns_retired` (from the inner-loop accumulator)
    /// - `system.cpu.mmu.tlb_hits` / `_misses` /
    ///   `stage1_walks` / `stage2_walks` (aggregated from per-vcpu
    ///   `TlbStats` snapshots)
    pub(crate) fn refresh_engine_snapshot(&mut self) {
        // Engine-level scalar gauges.
        let cycles = helm_stats::PerfCounter::new();
        cycles.add(self.timing.current_cycles());
        self.stats_registry
            .adopt_counter("system.cpu.cycles", "Simulated cycles", cycles);
        let insns = helm_stats::PerfCounter::new();
        insns.add(self.insns_retired);
        self.stats_registry.adopt_counter(
            "system.cpu.insns_retired",
            "Instructions retired",
            insns,
        );
        // FlatMem inventory snapshot: number of mapped regions and
        // total bytes mapped. Cold-path; cheap to recompute.
        let region_count = helm_stats::PerfCounter::new();
        region_count.add(self.memory.region_count() as u64);
        self.stats_registry.adopt_counter(
            "system.mem.regions",
            "Distinct mapped memory regions",
            region_count,
        );
        let bytes_mapped = helm_stats::PerfCounter::new();
        bytes_mapped.add(self.memory.bytes_mapped());
        self.stats_registry.adopt_counter(
            "system.mem.bytes_mapped",
            "Total bytes mapped across regions",
            bytes_mapped,
        );
        // MMU TLB counters: borrow the live PerfCounter handles
        // straight off each vCPU's `Tlb` and adopt them under
        // `system.cpu<N>.mmu.<leaf>`. This shares the underlying
        // Arc<AtomicU64> with the hot path so subsequent
        // counter_value() reads return live values without a fresh
        // snapshot each call.
        //
        // Per-vCPU paths follow the gem5 convention of one section
        // per CPU. With more than one vCPU we publish each
        // independently; with one vCPU the path collapses to
        // `system.cpu.mmu.*` so single-CPU tests stay stable.
        self.adopt_per_vcpu_mmu_counters();
    }

    /// Clone the GIC's `IntcStats` handle out of its `Arc<Mutex<...>>`
    /// when an arm-virt-style board is installed. Returns `None`
    /// otherwise. Lets the producer registry register against a
    /// `Clone`-cheap handle without holding the GIC lock across the
    /// walk.
    pub(crate) fn gic_intc_stats(&self) -> Option<helm_stats::IntcStats> {
        let machine = self.session.aarch64().and_then(Aarch64Core::machine)?;
        match machine.gic.as_ref()? {
            session::HelmGic::V2(shared) => {
                let guard = shared.lock().ok()?;
                Some(guard.stats.clone())
            }
            session::HelmGic::V3(shared) => {
                let guard = shared.lock().ok()?;
                Some(guard.stats.clone())
            }
        }
    }

    /// Clone the SMMUv3 `IommuStats` handle when an arm-virt-style
    /// board has one installed. Returns `None` when no SMMU is
    /// configured or no aarch64 board exists. Mirrors
    /// `gic_intc_stats` -- delegates the device-table lookup to the
    /// platform module so the live `LiveFlatMemByteMem` adapter
    /// type stays private.
    pub(crate) fn smmu_iommu_stats(&self) -> Option<helm_stats::IommuStats> {
        let machine = self.session.aarch64().and_then(Aarch64Core::machine)?;
        let smmu_idx = machine.devs.smmu_idx?;
        crate::platform::arm_virt::smmu_iommu_stats(&machine.sys_mem, smmu_idx)
    }

    /// Clone the PL031 `RtcStats` handle when an arm-virt-style
    /// board has a PL031 installed. Returns `None` when no RTC is
    /// configured or no aarch64 board exists. The clone shares
    /// storage via `Arc<AtomicU64>` so subsequent hot-path
    /// increments inside the device remain visible.
    pub(crate) fn rtc_stats(&self) -> Option<helm_stats::RtcStats> {
        let machine = self.session.aarch64().and_then(Aarch64Core::machine)?;
        let rtc_idx = machine.devs.rtc_idx?;
        machine
            .sys_mem
            .device_as::<Pl031>(rtc_idx)
            .map(|r| r.stats.clone())
    }

    /// Clone the fw_cfg device's `FwCfgStats` handle when an
    /// arm-virt-style board has a `FwCfgMmio` installed.
    /// Returns `None` only if no aarch64 board exists. The clone
    /// shares storage via `Arc<AtomicU64>` so subsequent hot-path
    /// increments inside the device remain visible.
    pub(crate) fn fw_cfg_stats(&self) -> Option<helm_stats::FwCfgStats> {
        let machine = self.session.aarch64().and_then(Aarch64Core::machine)?;
        let fw_cfg_idx = machine.devs.fw_cfg_idx;
        machine
            .sys_mem
            .device_as::<helm_hw_firmware::FwCfgMmio>(fw_cfg_idx)
            .map(|f| f.stats.clone())
    }

    /// Locate the (first) `PciBus` mapped on the arm-virt board
    /// and clone its `PciBusStats` handle along with the bus's
    /// name. Returns `None` when no aarch64 board exists or no
    /// `PciBus` is installed. The clone shares storage via
    /// `Arc<AtomicU64>` so subsequent hot-path increments inside
    /// `Device::{read,write}` remain visible.
    pub(crate) fn pci_bus_stats(&self) -> Option<(String, helm_stats::PciBusStats)> {
        let machine = self.session.aarch64().and_then(Aarch64Core::machine)?;
        let sys_mem = &machine.sys_mem;
        for idx in 0..sys_mem.devices.len() {
            if let Some(bus) = sys_mem.device_as::<helm_hw_pci::PciBus>(idx) {
                return Some((bus.name().to_string(), bus.stats.clone()));
            }
        }
        None
    }

    /// Walk every aarch64 vCPU's `Tlb` and adopt its
    /// `PerfCounter` slots into the registry. Used by
    /// `refresh_engine_snapshot` to wire MMU stats without a
    /// snapshot copy.
    pub(crate) fn adopt_per_vcpu_mmu_counters(&mut self) {
        let Some(machine) = self.session.aarch64().and_then(Aarch64Core::machine) else {
            return;
        };
        let single = machine.vcpus.len() <= 1;
        // Collect (path, counter_clone, desc) first to avoid holding
        // an immutable borrow on `session` across `adopt_counter`.
        let mut adoptions: Vec<(String, helm_stats::PerfCounter, &'static str)> = Vec::new();
        for (idx, vcpu) in machine.vcpus.iter().enumerate() {
            let prefix = if single {
                "system.cpu.mmu".to_string()
            } else {
                format!("system.cpu{idx}.mmu")
            };
            for (leaf, counter, desc) in vcpu.fs.tlb.perf_counters() {
                adoptions.push((format!("{prefix}.{leaf}"), counter.clone(), desc));
            }
        }
        for (path, counter, desc) in adoptions {
            self.stats_registry.adopt_counter(&path, desc, counter);
        }
    }

    pub fn aarch64_mmu_stats(&self) -> Option<helm_arch::aarch64::mmu::TlbStats> {
        let machine = self.session.aarch64().and_then(Aarch64Core::machine)?;
        let mut stats = helm_arch::aarch64::mmu::TlbStats::default();
        for vcpu in &machine.vcpus {
            let vcpu_stats = vcpu.fs.tlb.stats();
            stats.hits = stats.hits.saturating_add(vcpu_stats.hits);
            stats.misses = stats.misses.saturating_add(vcpu_stats.misses);
            stats.stage1_walks = stats.stage1_walks.saturating_add(vcpu_stats.stage1_walks);
            stats.stage2_walks = stats.stage2_walks.saturating_add(vcpu_stats.stage2_walks);
        }
        Some(stats)
    }
}
