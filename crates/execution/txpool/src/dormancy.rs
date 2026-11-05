//! Bookkeeping for dormant validity transactions: those the validity pool keeps out of the
//! best-transactions snapshot until a state change or block advance can satisfy them.

use std::{
    collections::{BTreeMap, VecDeque},
    fmt,
    str::FromStr,
};

use alloy_primitives::{
    B256, TxHash, U256,
    map::{B256Set, HashMap},
};
use revm::Database;

use crate::{
    AccountTransition, ParkedPredicateIndex, PredicateContext, ValidityConditions,
    ValidityOperator, ValidityPredicate, ValidityPredicateEvaluation, ValidityPredicateKey,
    two_d_nonce_pool::LaneId,
};

/// Most state locations builder reports fence before parking stops altogether until the
/// canonical chain catches up.
pub const DORMANCY_FENCE_CAPACITY: usize = 65_536;

/// Dormant transactions the canary re-evaluates per canonical block.
pub const DORMANCY_CANARY_BUDGET: usize = 64;

/// Most unsatisfied-transaction reports kept between canonical blocks; later ones are dropped,
/// leaving those transactions ready.
pub const DORMANCY_UNSATISFIED_CAPACITY: usize = 65_536;

/// Whether the validity pool keeps transactions whose predicates cannot hold yet out of the
/// best-transactions snapshot.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum ValidityDormancyMode {
    /// Classify nothing; every validity transaction is offered to builds.
    #[default]
    Off,
    /// Keep dormant transactions out of the best-transactions snapshot.
    Enforce,
}

impl fmt::Display for ValidityDormancyMode {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(match self {
            Self::Off => "off",
            Self::Enforce => "enforce",
        })
    }
}

impl FromStr for ValidityDormancyMode {
    type Err = &'static str;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        match value {
            "off" => Ok(Self::Off),
            "enforce" => Ok(Self::Enforce),
            _ => Err("expected off or enforce"),
        }
    }
}

/// The outcome of evaluating a validity transaction for dormancy against one state.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DormancyClassification {
    /// Every predicate holds.
    Matched,
    /// Dormancy does not apply: the state could not be read, the block bounds have passed, or
    /// only a flashblock-index predicate fails.
    Undetermined,
    /// The transaction cannot run in the next block.
    Dormant {
        /// The predicate that blocks it.
        predicate: ValidityPredicate,
        /// For a block-number blocker, the first block that can satisfy it.
        release_block: Option<u64>,
    },
}

impl DormancyClassification {
    /// Evaluates `conditions` against `db` for the block `context` describes.
    pub fn of<DB: Database>(
        conditions: &ValidityConditions,
        db: &mut DB,
        context: &PredicateContext,
    ) -> Self {
        let Ok(evaluation) = ValidityPredicateEvaluation::evaluate(conditions, db, context) else {
            return Self::Undetermined;
        };
        let predicate = match evaluation {
            ValidityPredicateEvaluation::Matched => return Self::Matched,
            ValidityPredicateEvaluation::Unsatisfied { expired: true, .. }
            | ValidityPredicateEvaluation::Unsatisfied {
                blocker: ValidityPredicateKey::FlashblockIndex,
                ..
            } => return Self::Undetermined,
            ValidityPredicateEvaluation::Unsatisfied { predicate, .. } => predicate,
        };
        let release_block = match &predicate {
            ValidityPredicate::BlockNumber { op, value } => {
                match Self::release_block(*op, *value, context.block_number) {
                    Some(block) => Some(block),
                    None => return Self::Undetermined,
                }
            }
            _ => None,
        };
        Self::Dormant { predicate, release_block }
    }

    /// The first block after `block` that satisfies `block op value`, for the operators that
    /// can become true as blocks advance.
    fn release_block(op: ValidityOperator, value: U256, block: u64) -> Option<u64> {
        let value = value.saturating_to::<u64>();
        match op {
            ValidityOperator::GreaterThanOrEqual | ValidityOperator::Equal => Some(value),
            ValidityOperator::GreaterThan => Some(value.saturating_add(1)),
            ValidityOperator::NotEqual => Some(block.saturating_add(1)),
            ValidityOperator::LessThan | ValidityOperator::LessThanOrEqual => None,
        }
    }
}

/// Builder reports waiting to be applied to the validity pool off the build path.
#[derive(Debug, Default)]
pub(crate) struct PendingDormancyReports {
    built: Vec<(u64, Vec<AccountTransition>)>,
    unsatisfied: Vec<TxHash>,
}

impl PendingDormancyReports {
    pub(crate) fn push_built(&mut self, block: u64, accounts: Vec<AccountTransition>) {
        self.built.push((block, accounts));
    }

    pub(crate) fn push_unsatisfied(&mut self, hashes: impl IntoIterator<Item = TxHash>) {
        let room = DORMANCY_UNSATISFIED_CAPACITY.saturating_sub(self.unsatisfied.len());
        self.unsatisfied.extend(hashes.into_iter().take(room));
    }

    pub(crate) const fn has_built(&self) -> bool {
        !self.built.is_empty()
    }

    pub(crate) fn take_built(&mut self) -> Vec<(u64, Vec<AccountTransition>)> {
        std::mem::take(&mut self.built)
    }

    pub(crate) fn take_unsatisfied(&mut self) -> Vec<TxHash> {
        std::mem::take(&mut self.unsatisfied)
    }
}

/// Where a dormant transaction sits in the validity pool.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum DormantSlot {
    /// The anchored root of a lane.
    Lane(LaneId),
    /// A nonce-free transaction, by replay id.
    NonceFree(B256),
}

#[derive(Debug)]
pub(crate) struct DormantEntry {
    slot: DormantSlot,
    release_block: Option<u64>,
}

/// Dormant transactions, the queue awaiting classification, and the wake sources.
///
/// Owned by the pool it classifies, which keeps its ready indexes in step with every change.
#[derive(Debug)]
pub(crate) struct Dormancy {
    mode: ValidityDormancyMode,
    index: ParkedPredicateIndex<DormantEntry>,
    block_releases: BTreeMap<u64, B256Set>,
    lanes: HashMap<LaneId, TxHash>,
    queue: B256Set,
    canary: VecDeque<TxHash>,
    /// State locations builder reports wrote, with the last block that wrote each.
    fence: HashMap<ValidityPredicateKey, u64>,
    /// Parking is suspended until the canonical head reaches this block.
    fence_all_until: Option<u64>,
    head: Option<u64>,
    /// Highest block a builder reported building, which can run ahead of the canonical head.
    build_height: Option<u64>,
}

impl Dormancy {
    pub(crate) fn new(mode: ValidityDormancyMode) -> Self {
        Self {
            mode,
            index: ParkedPredicateIndex::default(),
            block_releases: BTreeMap::new(),
            lanes: HashMap::default(),
            queue: B256Set::default(),
            canary: VecDeque::new(),
            fence: HashMap::default(),
            fence_all_until: None,
            head: None,
            build_height: None,
        }
    }

    pub(crate) const fn is_enforced(&self) -> bool {
        matches!(self.mode, ValidityDormancyMode::Enforce)
    }

    pub(crate) fn len(&self) -> usize {
        self.index.len()
    }

    /// The block the next classification evaluates predicates for, once the head is known.
    pub(crate) fn next_block_context(&self) -> Option<PredicateContext> {
        Some(PredicateContext { block_number: self.head?.checked_add(1)?, flashblock_index: 0 })
    }

    pub(crate) fn enqueue(&mut self, hash: TxHash) {
        if self.is_enforced() {
            self.queue.insert(hash);
        }
    }

    pub(crate) fn take_queue(&mut self) -> B256Set {
        std::mem::take(&mut self.queue)
    }

    pub(crate) fn is_dormant(&self, hash: &TxHash) -> bool {
        self.index.transaction(*hash).is_some()
    }

    pub(crate) fn dormant_lane_root(&self, lane_id: &LaneId) -> Option<TxHash> {
        self.lanes.get(lane_id).copied()
    }

    /// Whether builder reports since the canonical head wrote the location `predicate` reads, or
    /// a builder already builds a block that satisfies its `release_block`.
    pub(crate) fn is_fenced(
        &self,
        predicate: &ValidityPredicate,
        release_block: Option<u64>,
    ) -> bool {
        self.fence_all_until.is_some()
            || release_block.is_some_and(|release| self.build_height >= Some(release))
            || self.fence.contains_key(&ValidityPredicateKey::for_predicate(predicate))
    }

    /// Returns the block-number blockers that block `block` satisfies.
    fn release_through(&mut self, block: u64) -> impl Iterator<Item = TxHash> {
        let pending = self.block_releases.split_off(&block.saturating_add(1));
        std::mem::replace(&mut self.block_releases, pending).into_values().flatten()
    }

    pub(crate) fn park(
        &mut self,
        hash: TxHash,
        slot: DormantSlot,
        predicate: ValidityPredicate,
        release_block: Option<u64>,
    ) {
        self.index.park(hash, DormantEntry { slot, release_block }, predicate);
        if let DormantSlot::Lane(lane_id) = slot {
            self.lanes.insert(lane_id, hash);
        }
        if let Some(block) = release_block {
            self.block_releases.entry(block).or_default().insert(hash);
        }
        self.canary.push_back(hash);
        if self.canary.len() > 2 * self.index.len() + DORMANCY_CANARY_BUDGET {
            let mut seen = B256Set::default();
            let index = &self.index;
            self.canary.retain(|hash| index.transaction(*hash).is_some() && seen.insert(*hash));
        }
    }

    /// Forgets a dormant transaction, returning where it sat.
    pub(crate) fn remove(&mut self, hash: TxHash) -> Option<DormantSlot> {
        let entry = self.index.remove(hash)?;
        if let DormantSlot::Lane(lane_id) = entry.slot {
            self.lanes.remove(&lane_id);
        }
        if let Some(block) = entry.release_block
            && let Some(hashes) = self.block_releases.get_mut(&block)
        {
            hashes.remove(&hash);
            if hashes.is_empty() {
                self.block_releases.remove(&block);
            }
        }
        Some(entry.slot)
    }

    /// Records canonical block `head` and returns the dormant transactions it wakes: those whose
    /// blocker `accounts` changed in a way that can satisfy it and those whose block-number
    /// bound the next block reaches.
    pub(crate) fn wakes_for_canonical(
        &mut self,
        head: u64,
        accounts: &[AccountTransition],
    ) -> Vec<TxHash> {
        self.head = Some(head);
        self.fence.retain(|_, block| *block > head);
        if self.fence_all_until.is_some_and(|block| block <= head) {
            self.fence_all_until = None;
        }
        let mut woken = self.index.affected_by_accounts(accounts).affected_transactions;
        woken.extend(self.release_through(head.saturating_add(1)));
        woken
    }

    /// Records the state a builder wrote for `block` and returns the dormant transactions it
    /// wakes, including those whose block-number bound `block` satisfies. Until canonical block
    /// `block` is applied, transactions blocked on a written location are not parked, and a
    /// block-number blocker `block` satisfies is never parked.
    pub(crate) fn wakes_for_builder(
        &mut self,
        block: u64,
        accounts: &[AccountTransition],
    ) -> Vec<TxHash> {
        for account in accounts {
            let Some(locations) = account.written_locations() else {
                self.fence_all_until = self.fence_all_until.max(Some(block));
                continue;
            };
            for location in locations {
                if self.fence.len() >= DORMANCY_FENCE_CAPACITY {
                    self.fence_all_until = self.fence_all_until.max(Some(block));
                    break;
                }
                let fenced = self.fence.entry(location).or_insert(block);
                *fenced = (*fenced).max(block);
            }
        }
        self.build_height = self.build_height.max(Some(block));
        let mut woken = self.index.affected_by_accounts(accounts).affected_transactions;
        woken.extend(self.release_through(block));
        woken
    }

    /// Returns every dormant transaction, for a wake that cannot be targeted.
    pub(crate) fn wake_all(&self) -> Vec<TxHash> {
        self.index.hashes().collect()
    }

    /// The next dormant transactions in the canary's rotation, at most
    /// [`DORMANCY_CANARY_BUDGET`] of them.
    pub(crate) fn take_canary(&mut self) -> Vec<TxHash> {
        let mut picked = Vec::new();
        while picked.len() < DORMANCY_CANARY_BUDGET.min(self.index.len()) {
            let Some(hash) = self.canary.pop_front() else { break };
            if self.is_dormant(&hash) && !picked.contains(&hash) {
                self.canary.push_back(hash);
                picked.push(hash);
            }
        }
        picked
    }
}
