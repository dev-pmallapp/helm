//! Set-associative JIT block cache with tiered compilation support.

#![allow(missing_docs)]

use crate::arena::CodeArena;
use crate::block::{CompiledBlock, JitBlockFn};
use std::collections::HashMap;
use std::sync::Arc;

/// Total number of cache entries (must be a power-of-two multiple of `CACHE_WAYS`).
///
/// Sized for a booting Linux kernel, which runs some tens of thousands of
/// distinct blocks: with 4096 entries it recompiled most of them repeatedly.
const CACHE_SIZE: usize = 65536;
/// Number of ways per set.
const CACHE_WAYS: usize = 2;
// The probe finds the other way of a set as `way ^ 1`, and one `recent` flag
// per way is the whole LRU order: both hold only for two ways.
const _: () = assert!(CACHE_WAYS == 2);
/// Number of cache sets.
const CACHE_SETS: usize = CACHE_SIZE / CACHE_WAYS;

/// Entries in the direct-mapped table of rejected block starts.
const REJECT_SIZE: usize = 1024;

/// Guest page size that bounds a tagged block.
const PAGE_SHIFT: u32 = 12;

/// Execution count at which a stencil block is promoted to dynasm.
pub const PROMOTE_THRESHOLD: u32 = 64;

/// Which JIT tier compiled a cached block.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum JitTier {
    /// Fast-compile baseline (stencil copy-and-patch).
    Stencil,
    /// Optimized hot-tier (dynasm runtime code generation).
    Dynasm,
}

/// What identifies a cached block: where it runs and what it was compiled from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BlockKey {
    /// Guest virtual PC of the first instruction.
    pub pc: u64,
    /// Guest physical page the block was read from, or [`BlockKey::UNTAGGED`]
    /// when guest addresses are not translated.
    pub page: u64,
}

impl BlockKey {
    /// `page` value for code that runs without address translation (SE mode).
    pub const UNTAGGED: u64 = u64::MAX;

    /// Key for a block read from physical page number `page`. Such a block must
    /// not extend past the end of that page.
    pub const fn tagged(pc: u64, page: u64) -> Self {
        Self { pc, page }
    }

    /// Whether the block at `self` may jump straight to the block at `target`.
    ///
    /// A chained jump skips the dispatcher, and with it the check that the
    /// target PC still maps to the page it was compiled from. Staying on one
    /// virtual page keeps the check already made for `self` valid.
    fn may_chain_to(self, target: Self) -> bool {
        self.page == target.page
            && (self.page == Self::UNTAGGED || (self.pc ^ target.pc) >> PAGE_SHIFT == 0)
    }
}

impl From<u64> for BlockKey {
    fn from(pc: u64) -> Self {
        Self {
            pc,
            page: Self::UNTAGGED,
        }
    }
}

/// A block start that no backend could compile.
#[derive(Clone, Copy)]
pub struct RejectedStart {
    key: BlockKey,
    /// Why the backend refused it, if it said.
    pub reason: Option<&'static str>,
    /// Name of the refused opcode, for the reject histogram. Interned (see
    /// [`intern_opcode_name`]), so that the probe every interpreted block
    /// start makes copies it without allocating (#111) or touching a
    /// reference count (#126).
    pub opcode: Option<&'static str>,
}

/// One entry of the reject table, aligned so that the lookup a missed probe
/// makes reads a single host cache line (#126).
#[derive(Clone, Copy)]
#[repr(align(64))]
struct RejectSlot(Option<RejectedStart>);

/// `name` as a string that lives for the rest of the run, allocated once per
/// distinct name.
///
/// Opcode names are a small fixed set, and a name is interned only when a
/// block start is refused, never on the dispatch path; the probe then copies
/// the reference instead of cloning an `Arc<str>`, an atomic on every
/// interpreted block start (#126).
pub fn intern_opcode_name(name: &str) -> &'static str {
    use std::collections::HashSet;
    use std::sync::{Mutex, OnceLock};
    static NAMES: OnceLock<Mutex<HashSet<&'static str>>> = OnceLock::new();
    let mut names = NAMES
        .get_or_init(Default::default)
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    if let Some(&interned) = names.get(name) {
        return interned;
    }
    let interned: &'static str = Box::leak(name.into());
    names.insert(interned);
    interned
}

/// Cached entry: the block itself, for everything but the dispatch probe.
struct CacheEntry {
    /// PC and physical page of the cached block.
    key: BlockKey,
    /// The compiled block (shared ownership so the cache can be cleared
    /// without invalidating in-flight block references).
    block: Arc<CompiledBlock>,
}

/// One way of a set as the dispatch probe sees it: what running the block
/// needs, kept inline so that a probe reads a single host cache line and
/// never the block (#126). [`JitCache::entries`] holds the block; the two
/// are always updated together.
#[derive(Clone, Copy)]
#[repr(C)]
struct HotWay {
    /// Guest PC of the block; meaningless while `entry` is `None`.
    pc: u64,
    /// Physical page of the block (see [`BlockKey::page`]).
    page: u64,
    /// Entry point of the block's code; `None` marks an empty way.
    entry: Option<JitBlockFn>,
    /// Number of times this block has been executed.
    exec_count: u32,
    /// Guest instructions the block holds. Blocks hold at most
    /// [`crate::block::MAX_BLOCK_INSNS`] and traces
    /// [`crate::trace::TRACE_MAX_INSNS`], far below `u16::MAX`.
    insn_count: u16,
    /// Which tier compiled this block.
    tier: JitTier,
    /// Whether this way was used more recently than the other way of its
    /// set. With two ways that is the whole LRU order: the victim is the way
    /// without it, exactly the one a per-entry touch clock would pick.
    recent: bool,
}

impl HotWay {
    const EMPTY: Self = Self {
        pc: 0,
        page: 0,
        entry: None,
        exec_count: 0,
        insn_count: 0,
        tier: JitTier::Stencil,
        recent: false,
    };

    fn holds(&self, key: BlockKey) -> bool {
        self.entry.is_some() && self.pc == key.pc && self.page == key.page
    }
}

/// The probe side of one set, aligned so that it is exactly one host cache
/// line (#126).
#[derive(Clone, Copy)]
#[repr(C, align(64))]
struct HotSet {
    ways: [HotWay; CACHE_WAYS],
}

impl HotSet {
    const EMPTY: Self = Self {
        ways: [HotWay::EMPTY; CACHE_WAYS],
    };
}

const _: () = assert!(std::mem::size_of::<HotSet>() == 64);

/// Result of a cache lookup with heat tracking.
///
/// It carries what running the block needs rather than a reference to the
/// block: taking one would cost an atomic on the block's own cache line on
/// every dispatch (#126). The block cannot be dropped while it runs, because
/// only `&mut JitCache` can drop it and the caller holds that borrow across
/// execution; [`JitCache::block_of`] reaches the block itself.
pub struct CacheLookup {
    entry: JitBlockFn,
    insn_count: u32,
    /// Number of executions (after incrementing).
    pub exec_count: u32,
    /// Which tier compiled this block.
    pub tier: JitTier,
    /// Index of the entry, for [`JitCache::block_of`].
    index: usize,
}

impl CacheLookup {
    /// Entry point of the block's code.
    pub fn entry(&self) -> JitBlockFn {
        self.entry
    }

    /// Guest instructions the block holds.
    pub fn insn_count(&self) -> u32 {
        self.insn_count
    }
}

/// A 2-way set-associative cache for compiled translation blocks.
///
/// Indexed by the guest PC in instructions, mixed with the physical page for
/// tagged blocks, so that processes sharing an address do not share a set.
/// Each set keeps two candidate blocks and evicts the least-recently used entry
/// only after both ways are occupied.
///
/// Tracks execution counts per entry for tiered JIT promotion: stencil-compiled
/// blocks that exceed `PROMOTE_THRESHOLD` executions can be recompiled with
/// dynasm for better code quality.
pub struct JitCache {
    /// Arena the blocks live in; created on first use unless given.
    arena: Option<Arc<CodeArena>>,
    /// The cached blocks, `CACHE_WAYS` consecutive entries per set.
    entries: Vec<Option<CacheEntry>>,
    /// What the dispatch probe reads, one cache line per set: a copy of each
    /// entry's key and run-time fields plus the heat and LRU state (#126).
    /// Derived like the rest of the cache (none of it is checkpointed: a
    /// restored machine starts with an empty cache), and kept in step with
    /// `entries` by `store` and `remove`.
    hot: Vec<HotSet>,
    /// Number of blocks currently cached.
    count: usize,
    /// Number of blocks promoted from stencil to dynasm.
    promotions: u64,
    /// Number of cache entries evicted due to index collisions.
    evictions: u64,
    /// Entry indices of the cached blocks of each tagged physical page.
    page_blocks: HashMap<u64, Vec<usize>>,
    /// For each guest PC, the entry indices of the blocks with an exit that
    /// jumps there. Chaining runs on every insert and eviction, so it must not
    /// visit the whole cache.
    callers: HashMap<u64, Vec<usize>>,
    /// Direct-mapped memory of block starts that cannot be compiled, so that
    /// the dispatcher does not decode and retry them on every visit. A stale
    /// entry only costs speed: its instruction is interpreted.
    rejects: Vec<RejectSlot>,
}

/// Remove `idx` from the list stored under `key`, and the list once it is empty.
fn remove_index(index: &mut HashMap<u64, Vec<usize>>, key: u64, idx: usize) {
    if let Some(list) = index.get_mut(&key) {
        list.retain(|&i| i != idx);
        if list.is_empty() {
            index.remove(&key);
        }
    }
}

impl JitCache {
    /// An empty cache whose blocks are compiled into `arena`.
    pub fn with_arena(arena: Arc<CodeArena>) -> Self {
        let mut cache = Self::new();
        cache.arena = Some(arena);
        cache
    }

    /// The arena the cache's blocks live in. Without one given at
    /// construction a default-capacity arena is created on first use.
    ///
    /// # Panics
    /// Panics if that default arena cannot be mapped.
    pub fn arena(&mut self) -> &Arc<CodeArena> {
        self.arena.get_or_insert_with(|| {
            CodeArena::with_default_capacity().expect("CodeArena: mmap failed")
        })
    }

    /// Create an empty JIT cache.
    pub fn new() -> Self {
        let mut entries = Vec::with_capacity(CACHE_SIZE);
        entries.resize_with(CACHE_SIZE, || None);
        Self {
            arena: None,
            entries,
            hot: vec![HotSet::EMPTY; CACHE_SETS],
            count: 0,
            promotions: 0,
            evictions: 0,
            page_blocks: HashMap::new(),
            callers: HashMap::new(),
            rejects: vec![RejectSlot(None); REJECT_SIZE],
        }
    }

    /// Hash a key; the high bits select a set.
    #[inline]
    fn hash(key: BlockKey) -> u64 {
        let page = if key.page == BlockKey::UNTAGGED {
            0
        } else {
            key.page
        };
        // Multiply to spread the keys: blocks start several instructions apart,
        // so the low bits of the PC alone leave most sets unused.
        ((key.pc >> 2) ^ page).wrapping_mul(0x9E37_79B9_7F4A_7C15)
    }

    /// Compute the cache set index for a given key.
    #[inline]
    fn set_index(key: BlockKey) -> usize {
        (Self::hash(key) >> (u64::BITS - CACHE_SETS.ilog2())) as usize
    }

    #[inline]
    fn set_range(set_idx: usize) -> std::ops::Range<usize> {
        let base = set_idx * CACHE_WAYS;
        base..(base + CACHE_WAYS)
    }

    /// Make `idx` the most recently used way of its set.
    #[inline]
    fn touch(&mut self, idx: usize) {
        for (way, hot) in self.hot[idx / CACHE_WAYS].ways.iter_mut().enumerate() {
            hot.recent = way == idx % CACHE_WAYS;
        }
    }

    fn find_entry_index(&self, key: BlockKey) -> Option<usize> {
        let set_idx = Self::set_index(key);
        self.hot[set_idx]
            .ways
            .iter()
            .position(|way| way.holds(key))
            .map(|pos| set_idx * CACHE_WAYS + pos)
    }

    /// Host addresses a probe of `key` may read: the probe side of its set.
    #[cfg(all(test, feature = "backend-dynasm"))]
    fn probe_footprint(&self, key: BlockKey) -> std::ops::Range<usize> {
        let set = &self.hot[Self::set_index(key)];
        let base = std::ptr::from_ref::<HotSet>(set) as usize;
        base..base + std::mem::size_of::<HotSet>()
    }

    /// Host addresses the reject lookup of `key` reads.
    #[cfg(all(test, feature = "backend-dynasm"))]
    fn reject_footprint(&self, key: BlockKey) -> std::ops::Range<usize> {
        let slot = &self.rejects[Self::reject_index(key)];
        let base = std::ptr::from_ref(slot) as usize;
        base..base + std::mem::size_of_val(slot)
    }

    /// Look up a compiled block (immutable, no heat tracking).
    pub fn lookup(&self, key: impl Into<BlockKey>) -> Option<Arc<CompiledBlock>> {
        self.find_entry_index(key.into())
            .and_then(|idx| self.entries[idx].as_ref().map(|e| Arc::clone(&e.block)))
    }

    /// Look up a compiled block for running it: count the execution and make
    /// it the most recently used way of its set.
    ///
    /// Returns what running the block needs, the updated execution count and
    /// the compilation tier. It reads one host cache line and takes no
    /// reference on the block (#126).
    pub fn lookup_hot(&mut self, key: impl Into<BlockKey>) -> Option<CacheLookup> {
        let key = key.into();
        let set_idx = Self::set_index(key);
        let set = &mut self.hot[set_idx];
        let way = set.ways.iter().position(|w| w.holds(key))?;
        set.ways[way ^ 1].recent = false;
        let hot = &mut set.ways[way];
        hot.recent = true;
        hot.exec_count = hot.exec_count.saturating_add(1);
        Some(CacheLookup {
            entry: hot.entry?,
            insn_count: u32::from(hot.insn_count),
            exec_count: hot.exec_count,
            tier: hot.tier,
            index: set_idx * CACHE_WAYS + way,
        })
    }

    /// Start loading the host cache line a probe of `key` reads, so that a
    /// probe made a little later finds it in cache (#126). Has no effect on
    /// what any lookup returns; a wrong guess only costs a wasted load.
    #[inline]
    #[allow(unsafe_code)]
    pub fn prefetch(&self, key: BlockKey) {
        #[cfg(target_arch = "x86_64")]
        {
            use core::arch::x86_64::{_mm_prefetch, _MM_HINT_T0};
            let line = (&raw const self.hot[Self::set_index(key)]).cast::<i8>();
            // A probe that misses goes on to the reject table; a third of the
            // probes of an idle guest do (#126).
            let reject = (&raw const self.rejects[Self::reject_index(key)]).cast::<i8>();
            // SAFETY: a prefetch reads nothing architecturally and cannot
            // fault; both pointers point into the cache's own tables anyway.
            // SSE is part of the x86-64 baseline.
            #[allow(unused_unsafe)]
            unsafe {
                _mm_prefetch::<_MM_HINT_T0>(line);
                _mm_prefetch::<_MM_HINT_T0>(reject);
            };
        }
        #[cfg(not(target_arch = "x86_64"))]
        let _ = key;
    }

    /// The block a [`Self::lookup_hot`] hit refers to, while it is cached.
    pub fn block_of(&self, hit: &CacheLookup) -> Option<&CompiledBlock> {
        self.entries
            .get(hit.index)?
            .as_ref()
            .map(|e| &*e.block)
            .filter(|block| block.entry as usize == hit.entry as usize)
    }

    /// Insert a compiled block into the cache.
    ///
    /// On collision, the previous entry at this index is silently evicted.
    pub fn insert(&mut self, block: CompiledBlock) {
        self.insert_with_tier(block, JitTier::Stencil);
    }

    /// Insert a compiled block with an explicit tier tag.
    pub fn insert_with_tier(&mut self, block: CompiledBlock, tier: JitTier) {
        self.insert_tagged(block, tier, BlockKey::UNTAGGED);
    }

    /// Insert a block compiled from physical page number `page`.
    pub fn insert_tagged(&mut self, block: CompiledBlock, tier: JitTier, page: u64) {
        let key = BlockKey::tagged(block.guest_pc, page);
        let set = Self::set_range(Self::set_index(key));

        let idx = self
            .find_entry_index(key)
            .or_else(|| set.clone().find(|&idx| self.entries[idx].is_none()))
            .or_else(|| {
                // Both ways are full: evict the least recently used one.
                self.evictions += 1;
                let hot = &self.hot[set.start / CACHE_WAYS].ways;
                set.clone()
                    .find(|&idx| !hot[idx % CACHE_WAYS].recent)
                    .or(Some(set.start))
            })
            .expect("a set has at least one way");

        self.remove(idx);

        self.add_callers(idx, &block);
        self.hot[idx / CACHE_WAYS].ways[idx % CACHE_WAYS] = HotWay {
            pc: key.pc,
            page: key.page,
            entry: Some(block.entry),
            exec_count: 0,
            insn_count: Self::hot_insn_count(&block),
            tier,
            recent: false,
        };
        self.touch(idx);
        self.entries[idx] = Some(CacheEntry {
            key,
            block: Arc::new(block),
        });
        self.count += 1;
        if page != BlockKey::UNTAGGED {
            self.page_blocks.entry(page).or_default().push(idx);
        }
    }

    /// `block.insn_count` as [`HotWay::insn_count`] holds it. Blocks are far
    /// shorter than `u16::MAX` instructions; a longer one would make a release
    /// build clamp the count (the debug assertion catches it), so that the
    /// budget check and the retired count of a block that does not report its
    /// own would see fewer instructions than the block holds.
    fn hot_insn_count(block: &CompiledBlock) -> u16 {
        debug_assert!(u16::try_from(block.insn_count).is_ok());
        u16::try_from(block.insn_count).unwrap_or(u16::MAX)
    }

    /// Index the exits of `block`, which is about to be stored at `idx`.
    fn add_callers(&mut self, idx: usize, block: &CompiledBlock) {
        for site in &block.patch_sites {
            let callers = self.callers.entry(site.target_pc).or_default();
            if !callers.contains(&idx) {
                callers.push(idx);
            }
        }
    }

    /// Undo [`Self::add_callers`] for the block stored at `idx`.
    fn remove_callers(&mut self, idx: usize) {
        let Some(entry) = &self.entries[idx] else {
            return;
        };
        for site in &entry.block.patch_sites {
            remove_index(&mut self.callers, site.target_pc, idx);
        }
    }

    /// Drop the block at `idx`, if any, first detaching every chained jump into
    /// it: its code may be freed as soon as this returns.
    fn remove(&mut self, idx: usize) {
        let Some(key) = self.entries[idx].as_ref().map(|e| e.key) else {
            return;
        };
        self.unlink_block(key);
        self.remove_callers(idx);
        self.entries[idx] = None;
        self.hot[idx / CACHE_WAYS].ways[idx % CACHE_WAYS] = HotWay::EMPTY;
        self.count -= 1;
        remove_index(&mut self.page_blocks, key.page, idx);
    }

    fn remove_matching(&mut self, matches: impl Fn(&CacheEntry) -> bool) -> usize {
        let doomed: Vec<usize> = (0..self.entries.len())
            .filter(|&idx| self.entries[idx].as_ref().is_some_and(&matches))
            .collect();
        for &idx in &doomed {
            self.remove(idx);
        }
        doomed.len()
    }

    /// Drop every block compiled from physical page number `page`, because the
    /// guest may have changed its contents. Returns how many were dropped.
    pub fn invalidate_page(&mut self, page: u64) -> usize {
        let doomed = self.page_blocks.get(&page).cloned().unwrap_or_default();
        for &idx in &doomed {
            self.remove(idx);
        }
        doomed.len()
    }

    /// Drop every untagged block that overlaps the guest address range.
    /// Returns how many were dropped.
    pub fn invalidate_range(&mut self, start: u64, len: u64) -> usize {
        let end = start.saturating_add(len);
        self.remove_matching(|e| {
            let block_end = e.key.pc + u64::from(e.block.insn_count) * 4;
            e.key.page == BlockKey::UNTAGGED && e.key.pc < end && start < block_end
        })
    }

    /// Remember that no backend can compile a block starting at `key`.
    pub fn note_rejected(
        &mut self,
        key: impl Into<BlockKey>,
        reason: Option<&'static str>,
        opcode: Option<&'static str>,
    ) {
        let key = key.into();
        self.rejects[Self::reject_index(key)].0 = Some(RejectedStart {
            key,
            reason,
            opcode,
        });
    }

    /// The remembered rejection of a block start, if there is one.
    pub fn rejected(&self, key: impl Into<BlockKey>) -> Option<&RejectedStart> {
        let key = key.into();
        self.rejects[Self::reject_index(key)]
            .0
            .as_ref()
            .filter(|rejected| rejected.key == key)
    }

    fn reject_index(key: BlockKey) -> usize {
        (Self::hash(key) >> (u64::BITS - REJECT_SIZE.ilog2())) as usize
    }

    /// Replace a cached block with a promoted version (e.g. dynasm).
    /// Preserves the execution count. Returns true if replaced.
    ///
    /// Callers chained to the old block are redirected to the new one.
    pub fn promote(
        &mut self,
        key: impl Into<BlockKey>,
        block: CompiledBlock,
        tier: JitTier,
    ) -> bool {
        let key = key.into();
        let Some(idx) = self.find_entry_index(key) else {
            return false;
        };

        // Detach callers before the old block's code can be freed.
        self.unlink_block(key);
        self.remove_callers(idx);
        self.add_callers(idx, &block);

        let insn_count = Self::hot_insn_count(&block);
        let entry_fn = block.entry;
        let Some(entry) = &mut self.entries[idx] else {
            return false;
        };
        entry.block = Arc::new(block);
        let hot = &mut self.hot[idx / CACHE_WAYS].ways[idx % CACHE_WAYS];
        hot.entry = Some(entry_fn);
        hot.insn_count = insn_count;
        hot.tier = tier;
        self.touch(idx);
        self.promotions += 1;

        self.link_waiters(key);
        self.link_exits(key);
        true
    }

    /// Number of blocks currently in the cache.
    pub fn len(&self) -> usize {
        self.count
    }

    /// Returns `true` if the cache is empty.
    pub fn is_empty(&self) -> bool {
        self.count == 0
    }

    /// Number of blocks promoted from one tier to another.
    pub fn promotions(&self) -> u64 {
        self.promotions
    }

    /// Number of cache entries evicted due to index collisions.
    pub fn evictions(&self) -> u64 {
        self.evictions
    }

    /// Flush all entries from the cache.
    pub fn flush(&mut self) {
        for entry in &mut self.entries {
            *entry = None;
        }
        self.hot.fill(HotSet::EMPTY);
        self.count = 0;
        self.page_blocks.clear();
        self.callers.clear();
        self.rejects.fill(RejectSlot(None));
    }

    // ── Block chaining (Phase 2-B) ───────────────────────────────────────────

    /// After inserting the block at `new_block`, scan all cached blocks for
    /// unlinked patch sites that target `new_block` and patch them with
    /// `jmp rel32` pointing at the new block's entry.
    ///
    /// Called immediately after `insert` / `insert_with_tier` in `run_jit`.
    pub fn link_waiters(&mut self, new_block: impl Into<BlockKey>) {
        let new_block = new_block.into();

        // Resolve the target entry pointer first.
        let Some(target_rx) = self
            .find_entry_index(new_block)
            .and_then(|idx| self.chain_target(idx))
        else {
            return;
        };

        // Patch all cached blocks that have an unlinked exit targeting new_block_pc.
        for idx in self.callers.get(&new_block.pc).cloned().unwrap_or_default() {
            let Some(entry) = &mut self.entries[idx] else {
                continue;
            };
            if !entry.key.may_chain_to(new_block) {
                continue;
            }
            // Collect indices of patch sites that need linking.
            let sites_to_link: Vec<usize> = entry
                .block
                .patch_sites
                .iter()
                .enumerate()
                .filter(|(_, s)| !s.linked && s.target_pc == new_block.pc)
                .map(|(i, _)| i)
                .collect();

            for site_idx in sites_to_link {
                Self::patch_site(entry, site_idx, target_rx);
            }
        }
    }

    /// After inserting the block at `new_block`, patch each of its own unlinked
    /// exits whose target is already cached: the direction `link_waiters`
    /// does not cover. Eviction of the target still finds these jumps, because
    /// `add_callers` indexed the new block under every exit's target PC.
    ///
    /// Called immediately after `link_waiters` in `compile_block_on_miss`.
    pub fn link_exits(&mut self, new_block: impl Into<BlockKey>) {
        let new_block = new_block.into();
        let Some(idx) = self.find_entry_index(new_block) else {
            return;
        };
        let targets: Vec<(usize, u64)> = match self.entries[idx].as_ref() {
            Some(e) => e
                .block
                .patch_sites
                .iter()
                .enumerate()
                .filter(|(_, s)| !s.linked)
                .map(|(i, s)| (i, s.target_pc))
                .collect(),
            None => return,
        };
        for (site_idx, target_pc) in targets {
            let target = BlockKey::tagged(target_pc, new_block.page);
            if !new_block.may_chain_to(target) {
                continue;
            }
            let Some(target_idx) = self.find_entry_index(target) else {
                continue;
            };
            let Some(target_rx) = self.chain_target(target_idx) else {
                continue;
            };
            if let Some(entry) = self.entries[idx].as_mut() {
                Self::patch_site(entry, site_idx, target_rx);
            }
        }
    }

    /// Entry pointer of the block at `idx` if a chained jump may enter it.
    fn chain_target(&self, idx: usize) -> Option<*const u8> {
        match self.entries[idx].as_ref() {
            // A chained-to block must count its own retired instructions,
            // which only patchable (dynasm) blocks do on every exit.
            Some(e) if e.block.is_patchable() => Some(e.block.entry as *const u8),
            _ => None,
        }
    }

    /// Overwrite patch site `site_idx` of `entry` with a `jmp rel32` to
    /// `target_rx`. Leaves the exit alone if the block is shared or the target
    /// is out of `rel32` reach.
    fn patch_site(entry: &mut CacheEntry, site_idx: usize, target_rx: *const u8) {
        use crate::arena::CodeArena;

        let byte_offset = entry.block.patch_sites[site_idx].byte_offset;
        let Some(block_mut) = Arc::get_mut(&mut entry.block) else {
            return; // block is shared — skip
        };
        let (Some(arena), Some(code)) = (block_mut.arena().cloned(), block_mut.code_rx()) else {
            return; // not in an arena — cannot be patched
        };
        let site_rx = code.wrapping_add(byte_offset);
        // Out of reach: leave the exit returning to the dispatcher.
        let Some(rel) = CodeArena::jmp_rel32(site_rx, target_rx) else {
            return;
        };
        arena.write_jmp_rel32(site_rx, rel);
        block_mut.patch_sites[site_idx].linked = true;
    }

    /// Unlink all blocks that have a `jmp rel32` pointing at `evicted`.
    ///
    /// Called before evicting a block to restore `ret+nop×4` at all callers.
    #[allow(unsafe_code)]
    pub fn unlink_block(&mut self, evicted: impl Into<BlockKey>) {
        let evicted = evicted.into();
        for idx in self.callers.get(&evicted.pc).cloned().unwrap_or_default() {
            let Some(entry) = &mut self.entries[idx] else {
                continue;
            };
            if !entry.key.may_chain_to(evicted) {
                continue;
            }
            let sites_to_unlink: Vec<usize> = entry
                .block
                .patch_sites
                .iter()
                .enumerate()
                .filter(|(_, s)| s.linked && s.target_pc == evicted.pc)
                .map(|(i, _)| i)
                .collect();

            for site_idx in sites_to_unlink {
                let byte_offset = entry.block.patch_sites[site_idx].byte_offset;
                let block_mut = match Arc::get_mut(&mut entry.block) {
                    Some(b) => b,
                    None => continue,
                };
                if let (Some(arena), Some(code)) = (block_mut.arena().cloned(), block_mut.code_rx())
                {
                    arena.write_ret_nop4(code.wrapping_add(byte_offset));
                    block_mut.patch_sites[site_idx].linked = false;
                }
            }
        }
    }
}

impl Default for JitCache {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
#[cfg(feature = "backend-dynasm")]
mod tests {
    use super::*;
    use crate::block::JitBlockFn;
    use crate::dynasm::compile_block as compile_dynasm_block;
    use dynasm::dynasm;
    use helm_arch::aarch64::insn::{Instruction, Opcode};

    /// Create a minimal compiled block (just a `ret`) for testing.
    fn make_test_block(pc: u64) -> CompiledBlock {
        let arena = crate::arena::private_arena(4096);
        let base = arena.next_alloc_addr();
        let mut ops = crate::dynasm::Assembler::new(base as usize);
        dynasm!(ops
            ; xor rax, rax
            ; ret
        );
        let bytes = ops.finalize().unwrap();
        let rx = arena.install(base, &bytes).unwrap();
        // Opaque on purpose: most tests use it as a non-patchable (stencil
        // style) block. The arena is its "buffer", keeping the code mapped.
        #[allow(unsafe_code)]
        unsafe {
            let entry: JitBlockFn = std::mem::transmute(rx);
            CompiledBlock::new(arena, entry, pc, 1)
        }
    }

    fn make_add_imm(pc: u64, rd: u32, rn: u32, imm: i64) -> Instruction {
        let mut insn = Instruction::zeroed();
        insn.opcode = Opcode::AddImm;
        insn.pc = pc;
        insn.rd = rd;
        insn.rn = rn;
        insn.imm = imm;
        insn.sf = true;
        insn
    }

    fn make_cbnz(pc: u64, rt: u32, imm: i64) -> Instruction {
        let mut insn = Instruction::zeroed();
        insn.opcode = Opcode::Cbnz;
        insn.pc = pc;
        insn.rd = rt;
        insn.imm = imm;
        insn.sf = true;
        insn
    }

    #[test]
    fn insert_and_lookup() {
        let mut cache = JitCache::new();
        assert!(cache.is_empty());

        cache.insert(make_test_block(0x4000_0000));
        assert_eq!(cache.len(), 1);

        let hit = cache.lookup(0x4000_0000);
        assert!(hit.is_some());
        assert_eq!(hit.unwrap().guest_pc, 0x4000_0000);

        // Miss for different PC
        assert!(cache.lookup(0x4000_0004).is_none());
    }

    /// Three PCs that map to the same set.
    fn three_colliding_pcs() -> [u64; 3] {
        let set = |pc| JitCache::set_index(BlockKey::from(pc));
        let first = 0x4000_0000u64;
        let mut same_set = (first..).step_by(4).filter(|&pc| set(pc) == set(first));
        std::array::from_fn(|_| same_set.next().unwrap())
    }

    #[test]
    fn two_way_set_keeps_two_colliding_entries() {
        let mut cache = JitCache::new();
        let [pc_a, pc_b, _] = three_colliding_pcs();

        cache.insert(make_test_block(pc_a));
        cache.insert(make_test_block(pc_b));

        assert!(cache.lookup(pc_a).is_some());
        assert!(cache.lookup(pc_b).is_some());
        assert_eq!(cache.evictions(), 0);
        assert_eq!(cache.len(), 2);
    }

    #[test]
    fn third_collision_evicts_lru_way() {
        let mut cache = JitCache::new();
        let [pc_a, pc_b, pc_c] = three_colliding_pcs();

        cache.insert(make_test_block(pc_a));
        cache.insert(make_test_block(pc_b));
        cache.insert(make_test_block(pc_c));

        // `pc_a` was inserted least recently, so it should be the victim.
        assert!(cache.lookup(pc_a).is_none());
        assert!(cache.lookup(pc_b).is_some());
        assert!(cache.lookup(pc_c).is_some());
        assert_eq!(cache.evictions(), 1);
        assert_eq!(cache.len(), 2);
    }

    #[test]
    fn flush_clears_all() {
        let mut cache = JitCache::new();
        cache.insert(make_test_block(0x1000));
        cache.insert(make_test_block(0x2000));
        assert_eq!(cache.len(), 2);

        cache.flush();
        assert!(cache.is_empty());
        assert!(cache.lookup(0x1000).is_none());
    }

    #[test]
    fn heat_tracking() {
        let mut cache = JitCache::new();
        cache.insert(make_test_block(0x1000));

        for i in 1..=PROMOTE_THRESHOLD {
            let hit = cache.lookup_hot(0x1000).unwrap();
            assert_eq!(hit.exec_count, i);
            assert_eq!(hit.tier, JitTier::Stencil);
        }
    }

    #[test]
    fn promote_replaces_block() {
        let mut cache = JitCache::new();
        cache.insert(make_test_block(0x1000));

        // Simulate some executions
        for _ in 0..10 {
            cache.lookup_hot(0x1000);
        }

        // Promote
        let new_block = make_test_block(0x1000);
        assert!(cache.promote(0x1000, new_block, JitTier::Dynasm));
        assert_eq!(cache.promotions(), 1);

        // After promotion, tier is Dynasm and count is preserved
        let hit = cache.lookup_hot(0x1000).unwrap();
        assert_eq!(hit.tier, JitTier::Dynasm);
        assert_eq!(hit.exec_count, 11); // 10 + 1 from this lookup
    }

    #[test]
    fn conditional_taken_patch_site_links_to_compiled_target() {
        let source_insns = [make_cbnz(0x1000, 0, 0x10), make_add_imm(0x1004, 1, 1, 1)];
        let target_insns = [make_add_imm(0x1010, 2, 2, 1)];
        let source = compile_dynasm_block(0x1000, &source_insns).unwrap();
        let target = compile_dynasm_block(0x1010, &target_insns).unwrap();

        let mut cache = JitCache::new();
        cache.insert(source);
        cache.insert(target);
        cache.link_waiters(0x1010);

        let source = cache.lookup(0x1000).unwrap();
        let taken_site = source
            .patch_sites
            .iter()
            .find(|site| site.target_pc == 0x1010)
            .expect("conditional taken patch site");
        assert!(taken_site.linked, "taken conditional edge should be linked");
        let fallthrough_site = source
            .patch_sites
            .iter()
            .find(|site| site.target_pc == 0x1008)
            .expect("fallthrough patch site");
        assert!(
            !fallthrough_site.linked,
            "sequential fallthrough patch site should remain untouched"
        );

        let mut regs = [0u64; crate::regs::REG_COUNT];
        regs[0] = 1;
        regs[1] = 5;
        regs[2] = 7;
        #[allow(unsafe_code)]
        let exit = unsafe { (source.entry)(regs.as_mut_ptr(), std::ptr::null_mut()) };
        assert_eq!(exit, crate::block::EXIT_END_OF_BLOCK);
        assert_eq!(
            regs[1], 5,
            "source fallthrough work should not run on taken path"
        );
        assert_eq!(
            regs[2], 8,
            "target block should execute through chained edge"
        );
        assert_eq!(regs[crate::regs::REG_PC], 0x1014);
    }

    /// Issue #77: every block has its own mapping, and guest RAM can lie
    /// between two of them, so a target may be more than 2 GiB from the exit.
    /// The `jmp rel32` offset used to be truncated to 32 bits, and the guest
    /// jumped 4 GiB away from the target. Such an exit must stay unlinked and
    /// return to the dispatcher. (The neighbouring case, a target in reach, is
    /// `conditional_taken_patch_site_links_to_compiled_target`.)
    #[test]
    #[allow(unsafe_code)]
    fn exit_to_a_block_beyond_jmp_reach_returns_to_the_dispatcher() {
        for distance in [3i64 << 30, -(3i64 << 30)] {
            let source_insns = [make_cbnz(0x1000, 0, 0x10), make_add_imm(0x1004, 1, 1, 1)];
            let target_insns = [make_add_imm(0x1010, 2, 2, 1)];
            let source = compile_dynasm_block(0x1000, &source_insns).unwrap();
            let mut target = compile_dynasm_block(0x1010, &target_insns).unwrap();
            // Only the address matters: the entry is never called.
            let far = (source.entry as usize as i64 + distance) as usize;
            target.entry = unsafe { std::mem::transmute::<usize, JitBlockFn>(far) };

            let mut cache = JitCache::new();
            cache.insert(source);
            cache.insert(target);
            cache.link_waiters(0x1010);

            let source = cache.lookup(0x1000).unwrap();
            assert!(
                source.patch_sites.iter().all(|site| !site.linked),
                "an exit {distance} bytes from its target must not be linked"
            );

            let mut regs = [0u64; crate::regs::REG_COUNT];
            regs[0] = 1;
            let exit = unsafe { (source.entry)(regs.as_mut_ptr(), std::ptr::null_mut()) };
            assert_eq!(exit, crate::block::EXIT_END_OF_BLOCK);
            assert_eq!(regs[crate::regs::REG_PC], 0x1010);
        }
    }

    #[test]
    fn unlink_block_restores_conditional_taken_exit() {
        let source_insns = [make_cbnz(0x1000, 0, 0x10), make_add_imm(0x1004, 1, 1, 1)];
        let target_insns = [make_add_imm(0x1010, 2, 2, 1)];
        let source = compile_dynasm_block(0x1000, &source_insns).unwrap();
        let target = compile_dynasm_block(0x1010, &target_insns).unwrap();

        let mut cache = JitCache::new();
        cache.insert(source);
        cache.insert(target);
        cache.link_waiters(0x1010);
        cache.unlink_block(0x1010);

        let source = cache.lookup(0x1000).unwrap();
        let taken_site = source
            .patch_sites
            .iter()
            .find(|site| site.target_pc == 0x1010)
            .expect("conditional taken patch site");
        assert!(
            !taken_site.linked,
            "unlink should restore the taken conditional exit"
        );

        let mut regs = [0u64; crate::regs::REG_COUNT];
        regs[0] = 1;
        regs[1] = 5;
        regs[2] = 7;
        #[allow(unsafe_code)]
        let exit = unsafe { (source.entry)(regs.as_mut_ptr(), std::ptr::null_mut()) };
        assert_eq!(exit, crate::block::EXIT_END_OF_BLOCK);
        assert_eq!(regs[1], 5);
        assert_eq!(
            regs[2], 7,
            "target block should no longer execute after unlink"
        );
        assert_eq!(regs[crate::regs::REG_PC], 0x1010);
    }

    /// Chain `cbnz x0, 0x1010` at 0x1000 into a block at 0x1010 that adds
    /// `target_imm` to X2, then return the cache holding both.
    fn cache_with_chained_pair(target_imm: i64) -> JitCache {
        let source = compile_dynasm_block(0x1000, &[make_cbnz(0x1000, 0, 0x10)]).unwrap();
        let target = compile_dynasm_block(0x1010, &[make_add_imm(0x1010, 2, 2, target_imm)]);
        let mut cache = JitCache::new();
        cache.insert(source);
        cache.insert(target.unwrap());
        cache.link_waiters(0x1010);
        cache
    }

    /// Run the block at 0x1000 with X0=1 (branch taken) and return X2.
    #[allow(unsafe_code)]
    fn run_chained_pair(cache: &JitCache) -> u64 {
        let source = cache.lookup(0x1000).unwrap();
        let mut regs = [0u64; crate::regs::REG_COUNT];
        regs[0] = 1;
        let exit = unsafe { (source.entry)(regs.as_mut_ptr(), std::ptr::null_mut()) };
        assert_eq!(exit, crate::block::EXIT_END_OF_BLOCK);
        regs[2]
    }

    /// Insert the target at 0x1010 first, then the source at 0x1000 whose taken
    /// exit goes there, the order the runtime sees for a second call site of an
    /// already compiled function, and run the runtime's post-insert linking.
    fn cache_with_target_compiled_first(page: u64, target_page: u64) -> JitCache {
        let source = compile_dynasm_block(0x1000, &[make_cbnz(0x1000, 0, 0x10)]).unwrap();
        let target = compile_dynasm_block(0x1010, &[make_add_imm(0x1010, 2, 2, 1)]).unwrap();
        let mut cache = JitCache::new();
        cache.insert_tagged(target, JitTier::Dynasm, target_page);
        cache.link_waiters(BlockKey::tagged(0x1010, target_page));
        cache.insert_tagged(source, JitTier::Dynasm, page);
        let key = BlockKey::tagged(0x1000, page);
        cache.link_waiters(key);
        cache.link_exits(key);
        cache
    }

    /// Issue #104: only `link_waiters` patched sites, so a block's own exits to
    /// targets compiled before it kept returning to the dispatcher.
    #[test]
    fn block_inserted_after_its_exit_target_is_linked_to_it() {
        let cache = cache_with_target_compiled_first(BlockKey::UNTAGGED, BlockKey::UNTAGGED);
        let source = cache.lookup(0x1000).unwrap();
        assert!(
            source
                .patch_sites
                .iter()
                .any(|s| s.target_pc == 0x1010 && s.linked),
            "exit to an already cached target must be chained"
        );
        assert_eq!(run_chained_pair(&cache), 1, "the chained target must run");
    }

    /// The neighbouring order, target compiled last, keeps working. Issue #104.
    #[test]
    fn block_inserted_before_its_exit_target_is_still_linked() {
        let cache = cache_with_chained_pair(1);
        let source = cache.lookup(0x1000).unwrap();
        assert!(source
            .patch_sites
            .iter()
            .any(|s| s.target_pc == 0x1010 && s.linked));
        assert_eq!(run_chained_pair(&cache), 1);
    }

    /// A jump patched in at insert time must still be undone when its target
    /// is evicted, or the caller jumps into freed code. Issue #104.
    #[test]
    fn evicting_a_target_unlinks_a_caller_that_was_linked_on_insert() {
        let mut cache = cache_with_target_compiled_first(BlockKey::UNTAGGED, BlockKey::UNTAGGED);
        assert_eq!(run_chained_pair(&cache), 1);

        let _old = cache.lookup(0x1010).unwrap();
        assert_eq!(cache.invalidate_range(0x1010, 4), 1);

        let source = cache.lookup(0x1000).unwrap();
        assert!(
            source.patch_sites.iter().all(|s| !s.linked),
            "site must be unlinked"
        );
        drop(source);
        assert_eq!(run_chained_pair(&cache), 0, "must return to the dispatcher");
    }

    /// A chained jump skips the page check, so an exit whose cached target is
    /// on another physical page stays unlinked. Issue #104.
    #[test]
    fn exit_to_a_cached_target_on_another_page_is_not_linked() {
        let cache = cache_with_target_compiled_first(0x80, 0x90);
        let source = cache.lookup(BlockKey::tagged(0x1000, 0x80)).unwrap();
        assert!(source.patch_sites.iter().all(|s| !s.linked));
    }

    /// A Linux boot runs tens of thousands of distinct blocks. The cache held
    /// 4096, so it compiled 640,000 blocks for 270M instructions and the JIT
    /// was slower than the interpreter. Issue #31.
    #[test]
    fn cache_keeps_the_blocks_of_a_booting_kernel() {
        let mut cache = JitCache::new();
        let pcs = || (0..20_000u64).map(|i| 0x10_0000 + i * 16);
        for pc in pcs() {
            cache.insert(make_test_block(pc));
        }
        let kept = pcs().filter(|&pc| cache.lookup(pc).is_some()).count();
        assert!(
            kept >= 18_000,
            "only {kept} of 20000 blocks are still cached"
        );
    }

    /// Chained callers are found through an index; a stale or missing entry in
    /// it would leave a jump into freed code. Issue #31.
    #[test]
    fn caller_index_is_empty_once_every_block_is_gone() {
        let mut cache = cache_with_chained_pair(1);
        let promoted = compile_dynasm_block(0x1000, &[make_cbnz(0x1000, 0, 0x20)]).unwrap();
        assert!(cache.promote(0x1000, promoted, JitTier::Dynasm));
        assert!(!cache.callers.contains_key(&0x1010), "old exit forgotten");
        assert!(cache.callers.contains_key(&0x1020), "new exit indexed");

        assert_eq!(cache.invalidate_range(0x1000, 0x1000), 2);
        assert!(cache.callers.is_empty());
        assert!(cache.page_blocks.is_empty());
    }

    /// Promotion swaps the block out from under any caller already chained to
    /// it. The callers' `jmp rel32` used to be left pointing at the old block,
    /// whose mapping is freed with its last reference: tiered SE runs
    /// segfaulted on the next chained jump. The old block is kept alive here so
    /// that the stale jump is observable as a wrong result, not as a crash.
    /// Issue #25.
    #[test]
    fn promoting_a_block_redirects_callers_already_chained_to_it() {
        let mut cache = cache_with_chained_pair(1);
        assert_eq!(run_chained_pair(&cache), 1, "chained to the original block");

        let _old = cache.lookup(0x1010).unwrap();
        let promoted = compile_dynasm_block(0x1010, &[make_add_imm(0x1010, 2, 2, 100)]).unwrap();
        assert!(cache.promote(0x1010, promoted, JitTier::Dynasm));

        assert_eq!(run_chained_pair(&cache), 100, "must reach the new block");
    }

    /// Same hazard through the other replacement path: re-inserting a block for
    /// a PC that is already cached. Issue #25.
    #[test]
    fn reinserting_a_block_unlinks_callers_chained_to_the_old_one() {
        let mut cache = cache_with_chained_pair(1);

        let _old = cache.lookup(0x1010).unwrap();
        let replacement = compile_dynasm_block(0x1010, &[make_add_imm(0x1010, 2, 2, 100)]).unwrap();
        cache.insert(replacement);
        assert_eq!(run_chained_pair(&cache), 0, "must return to the dispatcher");

        cache.link_waiters(0x1010);
        assert_eq!(run_chained_pair(&cache), 100, "relinks to the new block");
    }

    /// A stencil terminator does not add to the retired count; it relies on the
    /// dispatcher falling back to `insn_count` when the count is zero. Entered
    /// through a chained jump the count is already non-zero, so the block's
    /// instructions went missing: tiered SE runs reached the right final state
    /// but retired 684692 instructions where the interpreter retires 688332.
    /// Issue #6.
    #[test]
    fn blocks_that_do_not_count_their_own_retirement_are_never_chain_targets() {
        let source = compile_dynasm_block(0x1000, &[make_cbnz(0x1000, 0, 0x10)]).unwrap();
        let mut cache = JitCache::new();
        cache.insert(source);
        cache.insert(make_test_block(0x1010)); // opaque, like a stencil block
        cache.link_waiters(0x1010);

        let source = cache.lookup(0x1000).unwrap();
        assert!(source.patch_sites.iter().all(|site| !site.linked));
    }

    /// Blocks used to be found by virtual PC alone, so a process could run the
    /// translation of another process's code at the same address. Issue #26.
    #[test]
    fn same_pc_on_another_physical_page_is_a_different_block() {
        let mut cache = JitCache::new();
        let a = BlockKey::tagged(0x1000, 0x80);
        let b = BlockKey::tagged(0x1000, 0x90);
        cache.insert_tagged(make_test_block(0x1000), JitTier::Dynasm, a.page);

        assert!(cache.lookup(a).is_some());
        assert!(cache.lookup(b).is_none(), "other page must miss");

        cache.insert_tagged(make_test_block(0x1000), JitTier::Dynasm, b.page);
        assert!(cache.lookup(a).is_some(), "both mappings stay cached");
        assert!(cache.lookup(b).is_some());
    }

    /// Nothing invalidated translations, so patched guest code kept running its
    /// old version. Issue #26.
    #[test]
    fn invalidating_a_page_drops_its_blocks_and_no_others() {
        let mut cache = JitCache::new();
        for pc in [0x1000u64, 0x1040] {
            cache.insert_tagged(make_test_block(pc), JitTier::Dynasm, 0x80);
        }
        cache.insert_tagged(make_test_block(0x2000), JitTier::Dynasm, 0x81);

        assert_eq!(cache.invalidate_page(0x80), 2);
        assert!(cache.lookup(BlockKey::tagged(0x1000, 0x80)).is_none());
        assert!(cache.lookup(BlockKey::tagged(0x1040, 0x80)).is_none());
        assert!(cache.lookup(BlockKey::tagged(0x2000, 0x81)).is_some());
        assert_eq!(cache.len(), 1);
        assert_eq!(cache.invalidate_page(0x80), 0);
    }

    /// Issue #26.
    #[test]
    fn invalidating_a_virtual_range_unlinks_callers_outside_it() {
        let mut cache = cache_with_chained_pair(1);
        let _old = cache.lookup(0x1010).unwrap();

        assert_eq!(cache.invalidate_range(0x1010, 4), 1);
        assert!(
            cache.lookup(0x1000).is_some(),
            "caller is outside the range"
        );
        assert_eq!(run_chained_pair(&cache), 0, "must return to the dispatcher");
    }

    /// The physical page is checked when a block is dispatched. A chained jump
    /// skips that check, so it may only stay on the page already checked.
    /// Issue #26.
    #[test]
    fn tagged_blocks_chain_within_a_page_but_not_across_pages() {
        let link = |source_pc: u64, target_pc: u64, target_page: u64| {
            let insn = make_cbnz(source_pc, 0, target_pc as i64 - source_pc as i64);
            let source = compile_dynasm_block(source_pc, &[insn]).unwrap();
            let target = compile_dynasm_block(target_pc, &[make_add_imm(target_pc, 2, 2, 1)]);
            let mut cache = JitCache::new();
            cache.insert_tagged(source, JitTier::Dynasm, 0x80);
            cache.insert_tagged(target.unwrap(), JitTier::Dynasm, target_page);
            cache.link_waiters(BlockKey::tagged(target_pc, target_page));
            let source = cache.lookup(BlockKey::tagged(source_pc, 0x80)).unwrap();
            source.patch_sites.iter().any(|site| site.linked)
        };
        assert!(link(0x1000, 0x1010, 0x80), "same page");
        assert!(!link(0x1000, 0x2010, 0x81), "next virtual page");
        assert!(
            !link(0x1000, 0x2010, 0x80),
            "two mappings of one physical page"
        );
        assert!(!link(0x1000, 0x1010, 0x90), "same address, other mapping");
    }

    /// Issue #30.
    #[test]
    fn rejected_start_is_remembered_per_mapping_until_flush() {
        let mut cache = JitCache::new();
        let key = BlockKey::tagged(0x1000, 0x80);
        assert!(cache.rejected(key).is_none());
        cache.note_rejected(key, None, None);
        assert!(cache.rejected(key).is_some());
        assert!(cache.rejected(BlockKey::tagged(0x1000, 0x90)).is_none());
        cache.flush();
        assert!(cache.rejected(key).is_none());
    }

    // ── #126: the dispatcher's probe ─────────────────────────────────────────
    //
    // Every block dispatch probes this cache, and on an idle L4Re guest the
    // probe was 12.6-18% of host time. Sampling put it on two loads: the set's
    // entries (a 2-way set spanned 80 bytes of a 2.5 MiB table, so it could
    // straddle two host cache lines), and the `Arc` refcount the hit bumped
    // (an atomic on the separately allocated block, another line). The block
    // cannot be freed while it runs -- the engine holds `&mut JitCache`
    // across execution -- so the reference bought nothing. The tests below
    // pin that a probe reads one line and takes no reference, and that the
    // hot path never hands out a block that is gone.

    fn entry_addr(block: &CompiledBlock) -> usize {
        block.entry as usize
    }

    /// #126: a set's ways straddled host cache lines, so a probe could miss twice.
    #[test]
    fn a_probe_reads_one_host_cache_line() {
        let cache = JitCache::new();
        for pc in (0x4000_0000u64..).step_by(4).take(4096) {
            for key in [BlockKey::from(pc), BlockKey::tagged(pc, 0x1234)] {
                let span = cache.probe_footprint(key);
                assert_eq!(
                    span.start / 64,
                    (span.end - 1) / 64,
                    "probe of {key:?} reads {span:x?}, more than one 64-byte line"
                );
            }
        }
    }

    /// #126: a hit cloned the block's `Arc`, an atomic on another cache line.
    /// #126: a probe that misses reads the reject table next, and on an idle
    /// guest a third of the probes do. Its 56-byte entries were packed back to
    /// back, so most of them straddled two host cache lines.
    #[test]
    fn a_reject_lookup_reads_one_host_cache_line() {
        let cache = JitCache::new();
        for pc in (0x4000_0000u64..).step_by(4).take(4096) {
            for key in [BlockKey::from(pc), BlockKey::tagged(pc, 0x1234)] {
                let span = cache.reject_footprint(key);
                assert_eq!(
                    span.start / 64,
                    (span.end - 1) / 64,
                    "reject lookup of {key:?} reads {span:x?}, more than one 64-byte line"
                );
            }
        }
    }

    #[test]
    fn a_cache_hit_takes_no_reference_on_the_block() {
        let mut cache = JitCache::new();
        cache.insert(make_test_block(0x1000));
        let before = Arc::strong_count(&cache.lookup(0x1000).unwrap());

        let _hit = cache.lookup_hot(0x1000).unwrap();
        let during = Arc::strong_count(&cache.lookup(0x1000).unwrap());
        assert_eq!(during, before, "the hit holds a reference to the block");
    }

    /// #126 guard: a block evicted from its set is never returned by the hot
    /// path, and the way evicted is the one not hit most recently.
    #[test]
    fn the_hot_path_never_returns_an_evicted_block_and_evicts_the_way_not_hit_last() {
        for a_hit_last in [true, false] {
            let mut cache = JitCache::new();
            let [pc_a, pc_b, pc_c] = three_colliding_pcs();
            cache.insert(make_test_block(pc_a));
            cache.insert(make_test_block(pc_b));
            let (kept, evicted) = if a_hit_last {
                cache.lookup_hot(pc_b).unwrap();
                cache.lookup_hot(pc_a).unwrap();
                (pc_a, pc_b)
            } else {
                cache.lookup_hot(pc_a).unwrap();
                cache.lookup_hot(pc_b).unwrap();
                (pc_b, pc_a)
            };
            let c = make_test_block(pc_c);
            let c_entry = entry_addr(&c);
            cache.insert(c);

            assert!(cache.lookup_hot(evicted).is_none(), "evicted block hit");
            assert!(cache.lookup_hot(kept).is_some());
            assert_eq!(cache.lookup_hot(pc_c).unwrap().entry() as usize, c_entry);
            assert_eq!(cache.evictions(), 1);
        }
    }

    /// #126 guard: a block whose page was invalidated (the guest may have
    /// written its code) is never returned by the hot path; neither is one
    /// dropped by a range invalidation or a flush.
    #[test]
    fn the_hot_path_never_returns_an_invalidated_or_flushed_block() {
        let mut cache = JitCache::new();
        let gone = BlockKey::tagged(0x1000, 0x80);
        let kept = BlockKey::tagged(0x2000, 0x81);
        cache.insert_tagged(make_test_block(0x1000), JitTier::Dynasm, 0x80);
        cache.insert_tagged(make_test_block(0x2000), JitTier::Dynasm, 0x81);
        cache.lookup_hot(gone).unwrap();
        cache.invalidate_page(0x80);
        assert!(cache.lookup_hot(gone).is_none());
        assert!(cache.lookup_hot(kept).is_some());

        cache.insert(make_test_block(0x3000));
        cache.lookup_hot(0x3000).unwrap();
        cache.invalidate_range(0x3000, 4);
        assert!(cache.lookup_hot(0x3000).is_none());

        cache.flush();
        assert!(cache.lookup_hot(kept).is_none());
    }

    /// #126 guard: after a promotion or a reinsertion the hot path runs the
    /// new code, keeps the execution count across the promotion, and reports
    /// the new tier and length.
    #[test]
    fn the_hot_path_runs_the_newest_code_for_a_key() {
        let mut cache = JitCache::new();
        cache.insert(make_test_block(0x1000));
        for _ in 0..3 {
            cache.lookup_hot(0x1000).unwrap();
        }
        let promoted = make_test_block(0x1000);
        let promoted_entry = entry_addr(&promoted);
        assert!(cache.promote(0x1000, promoted, JitTier::Dynasm));
        let hit = cache.lookup_hot(0x1000).unwrap();
        assert_eq!(hit.entry() as usize, promoted_entry);
        assert_eq!(hit.tier, JitTier::Dynasm);
        assert_eq!(hit.exec_count, 4);
        assert_eq!(hit.insn_count(), 1);

        let mut replacement = make_test_block(0x1000);
        replacement.insn_count = 7;
        let replacement_entry = entry_addr(&replacement);
        cache.insert(replacement);
        let hit = cache.lookup_hot(0x1000).unwrap();
        assert_eq!(hit.entry() as usize, replacement_entry);
        assert_eq!(hit.tier, JitTier::Stencil);
        assert_eq!(hit.exec_count, 1, "a reinserted block starts cold");
        assert_eq!(hit.insn_count(), 7);
    }
}
