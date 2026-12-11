//! Custody: who held each position, folded from the tape's owner updates;
//! and
//! the wallet set a question is scoped to, which custody answers for.

use std::collections::{BTreeMap, BTreeSet};

use alloy::primitives::{Address, U256};
use serde::{Deserialize, Serialize};

use crate::events::{MarketEvent, V1Event};
use crate::history::fold::Fold;

use super::{ChainPoint, TapeEvent};

/// The wallets a question is scoped to: one agent's, a cohort's, or
/// anyone's. A market series filtered by a set is a cohort series; by one
/// wallet, an agent's. The set is addresses alone; how it was drawn, from
/// a file or a walk of the master's transfers, is the caller's.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Wallets(BTreeSet<Address>);

impl Wallets {
    /// One wallet: an agent's own scope.
    pub fn one(wallet: Address) -> Self {
        Self(BTreeSet::from([wallet]))
    }

    /// Whether `wallet` is in the set.
    pub fn contains(&self, wallet: Address) -> bool {
        self.0.contains(&wallet)
    }

    /// Add `wallet`; whether it was new.
    pub fn insert(&mut self, wallet: Address) -> bool {
        self.0.insert(wallet)
    }

    /// The wallets, ascending.
    pub fn iter(&self) -> impl Iterator<Item = Address> + '_ {
        self.0.iter().copied()
    }

    /// Wallets in the set.
    pub fn len(&self) -> usize {
        self.0.len()
    }

    /// Whether the set names no wallet.
    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }
}

impl FromIterator<Address> for Wallets {
    fn from_iter<I: IntoIterator<Item = Address>>(wallets: I) -> Self {
        Self(wallets.into_iter().collect())
    }
}

impl Extend<Address> for Wallets {
    fn extend<I: IntoIterator<Item = Address>>(&mut self, wallets: I) {
        self.0.extend(wallets);
    }
}

impl<'a> IntoIterator for &'a Wallets {
    type Item = &'a Address;
    type IntoIter = std::collections::btree_set::Iter<'a, Address>;

    fn into_iter(self) -> Self::IntoIter {
        self.0.iter()
    }
}

/// A mark about one position, which custody can attribute to a holder:
/// what the custody filter on arrivals is written against.
pub trait Positioned {
    /// The position the mark is about.
    fn pos_id(&self) -> U256;
}

/// Who held each of a market's positions, over time: the custody
/// timeline folded from a tape's ownership events.
///
/// A position is not a token: it has one recorded owner, and the event
/// is [`V1Event::PositionOwnerUpdated`], whose new owner is zero on a
/// close and changes otherwise only through a backstop. Custody is `None`
/// before a position opens and after it closes.
///
/// ```
/// use perpcity_sdk::history::OwnershipLog;
///
/// # fn main() -> Result<(), Box<dyn std::error::Error>> {
/// # let tape: Vec<perpcity_sdk::history::TapeEvent> = Vec::new();
/// let custody = OwnershipLog::fold(&tape);
/// for pos_id in custody.positions() {
///     let _owner = custody.latest_owner(pos_id);
/// }
/// # Ok(())
/// # }
/// ```
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct OwnershipLog {
    /// Position id → `(from this point on, this address holds it)`, in
    /// chain order. The zero address marks a close.
    spans: BTreeMap<U256, Vec<(ChainPoint, Address)>>,
}

impl Fold for OwnershipLog {
    fn apply(&mut self, event: &TapeEvent) {
        let (pos_id, owner) = match event.event {
            MarketEvent::V1(
                V1Event::MakerOpened { pos_id, owner, .. }
                | V1Event::TakerOpened { pos_id, owner, .. },
            ) => (pos_id, owner),
            MarketEvent::V1(V1Event::PositionOwnerUpdated {
                pos_id, new_owner, ..
            }) => (pos_id, new_owner),
            _ => return,
        };
        self.record(pos_id, event.point(), owner);
    }

    fn combine(&mut self, later: Self) {
        for (pos_id, timeline) in later.spans {
            for (point, owner) in timeline {
                self.record(pos_id, point, owner);
            }
        }
    }
}

impl OwnershipLog {
    fn record(&mut self, pos_id: U256, point: ChainPoint, owner: Address) {
        let timeline = self.spans.entry(pos_id).or_default();
        if let Some(&(last, holder)) = timeline.last() {
            debug_assert!(last < point, "tape out of chain order at {point:?}");
            if holder == owner {
                return;
            }
        }
        timeline.push((point, owner));
    }

    /// Fold the custody timeline from position opens and owner updates.
    ///
    /// `events` must be in chain order, as every reader in this module
    /// returns them. The same as [`Fold::fold`], kept inherent so the fold
    /// is reachable without importing the trait.
    pub fn fold<'a>(events: impl IntoIterator<Item = &'a TapeEvent>) -> Self {
        <Self as Fold>::fold(events)
    }

    /// Who held `pos_id` at `at`: the new owner of its latest update at or
    /// before that point, including the opening trade itself.
    /// `None` when the tape holds no update of it at or before `at` (before
    /// its open, or before the first update a tape that starts later saw)
    /// and after its close.
    ///
    /// This is the attribution a measurement over past events wants: a
    /// position backstopped mid-life has more than one owner, and only a
    /// point-in-time read credits each event to the wallet that held it
    /// then. A trade is its holder's, since the contract logs an owner
    /// change after the trade that causes it.
    pub fn owner_at(&self, pos_id: U256, at: ChainPoint) -> Option<Address> {
        let timeline = self.spans.get(&pos_id)?;
        let held = timeline.partition_point(|&(point, _)| point <= at);
        let (_, owner) = timeline[..held].last()?;
        (!owner.is_zero()).then_some(*owner)
    }

    /// The last wallet that held `pos_id`, ignoring its close — the
    /// position's final owner, for a caller that wants one address per
    /// position rather than a timeline. `None` when the tape holds no
    /// update naming an owner for it.
    pub fn latest_owner(&self, pos_id: U256) -> Option<Address> {
        self.spans
            .get(&pos_id)?
            .iter()
            .rev()
            .map(|&(_, owner)| owner)
            .find(|owner| !owner.is_zero())
    }

    /// Whether one of `wallets` held `pos_id` at `at`: the attribution of
    /// an event to a scope. An opening trade is its holder's, though the
    /// contract logs the owner after it.
    pub fn held_by_at(&self, pos_id: U256, wallets: &Wallets, at: ChainPoint) -> bool {
        self.owner_at(pos_id, at)
            .is_some_and(|holder| wallets.contains(holder))
    }

    /// Who holds `pos_id` now: the new owner of its last update, `None`
    /// once it is closed or when the tape holds no update of it. Unlike
    /// [`latest_owner`](Self::latest_owner), a close ends the holding.
    pub fn holder(&self, pos_id: U256) -> Option<Address> {
        let (_, holder) = self.spans.get(&pos_id)?.last()?;
        (!holder.is_zero()).then_some(*holder)
    }

    /// Whether one of `wallets` holds `pos_id` now; false once it is closed.
    pub fn held_by(&self, pos_id: U256, wallets: &Wallets) -> bool {
        self.holder(pos_id)
            .is_some_and(|holder| wallets.contains(holder))
    }

    /// Every owner update of `pos_id`, oldest first, as
    /// `(point, new owner)`: an open's point is its trade, and
    /// the zero address ends the position.
    pub fn owner_updates(&self, pos_id: U256) -> impl Iterator<Item = (ChainPoint, Address)> + '_ {
        self.spans.get(&pos_id).into_iter().flatten().copied()
    }

    /// Every position id with custody history, ascending.
    pub fn positions(&self) -> impl Iterator<Item = U256> + '_ {
        self.spans.keys().copied()
    }

    /// Positions with custody history.
    pub fn len(&self) -> usize {
        self.spans.len()
    }

    /// Whether the tape held no owner updates at all.
    pub fn is_empty(&self) -> bool {
        self.spans.is_empty()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::history::test_support::tape::{assert_combine_law, price, row, swap};
    use crate::units::{Funding, UsdcAtoms};

    /// Position `pos`'s owner moving from `old_owner` to `new_owner` in
    /// `block`.
    fn update(block: u64, pos: u64, old_owner: Address, new_owner: Address) -> TapeEvent {
        TapeEvent {
            emitter: Address::ZERO,
            block_number: block,
            block_hash: Default::default(),
            log_index: 0,
            timestamp: block,
            tx_hash: Default::default(),
            event: MarketEvent::V1(V1Event::PositionOwnerUpdated {
                pos_id: U256::from(pos),
                old_owner,
                new_owner,
            }),
        }
    }

    #[test]
    fn a_wallet_set_is_a_set() {
        let a = Address::repeat_byte(0x0A);
        let b = Address::repeat_byte(0x0B);
        let mut ours = Wallets::one(a);
        assert!(ours.contains(a));
        assert!(!ours.contains(b));
        assert!(ours.insert(b));
        assert!(!ours.insert(b), "already in");
        assert_eq!(ours.len(), 2);
        assert_eq!(ours.iter().collect::<Vec<_>>(), vec![a, b], "ascending");
        let same: Wallets = [b, a, a].into_iter().collect();
        assert_eq!(same, ours);
        assert!(Wallets::default().is_empty());
    }

    /// A close ends a holding: the position's final owner is still named,
    /// but nobody holds it now.
    #[test]
    fn a_closed_position_has_a_final_owner_and_no_holder() {
        let a = Address::repeat_byte(0x0A);
        let pos = U256::from(7);
        let opened = OwnershipLog::fold(&[update(1, 7, Address::ZERO, a)]);
        assert_eq!(opened.holder(pos), Some(a));
        assert!(opened.held_by(pos, &Wallets::one(a)));

        let closed = OwnershipLog::fold(&[
            update(1, 7, Address::ZERO, a),
            update(2, 7, a, Address::ZERO),
        ]);
        assert_eq!(
            closed.latest_owner(pos),
            Some(a),
            "the final owner, for attribution"
        );
        assert_eq!(closed.holder(pos), None, "held by nobody now");
        assert!(!closed.held_by(pos, &Wallets::one(a)));
        assert_eq!(closed.holder(U256::from(8)), None, "never opened");
    }

    /// The contract logs an open's owner after the opening trade in the
    /// same transaction; the trade is still the holder's.
    #[test]
    fn an_opening_trade_is_its_holders() {
        let a = Address::repeat_byte(0x0A);
        let pos = U256::from(7);
        let mut open = update(5, 7, Address::ZERO, a);
        open.log_index = 3;
        let trade = row(
            5,
            2,
            MarketEvent::V1(V1Event::TakerOpened {
                pos_id: pos,
                owner: a,
                margin: UsdcAtoms::new(200_000),
                swap: swap(1, price(1), 0),
                last_cuml_funding: Funding::ZERO,
            }),
        );
        let point = trade.point();
        let tape = [trade, open];
        let custody = OwnershipLog::fold(&tape);
        assert!(custody.held_by_at(pos, &Wallets::one(a), point));
        assert_eq!(
            custody.owner_at(
                pos,
                ChainPoint {
                    block: 5,
                    log_index: 1
                }
            ),
            None
        );
        assert_eq!(
            custody.owner_updates(pos).collect::<Vec<_>>(),
            vec![(point, a)]
        );
        assert_combine_law(OwnershipLog::default(), &tape);
        assert_eq!(OwnershipLog::fold(&tape[1..]).owner_at(pos, point), None);
    }

    /// Custody folded over a tape cut anywhere is the combination of the
    /// two segments' folds.
    #[test]
    fn custody_combines_to_the_one_pass_fold_at_every_cut() {
        let (a, b) = (Address::repeat_byte(0x0A), Address::repeat_byte(0x0B));
        let tape = [
            update(1, 7, Address::ZERO, a),
            update(2, 8, Address::ZERO, b),
            update(3, 7, a, b),
            update(4, 7, b, Address::ZERO),
        ];
        assert_combine_law(OwnershipLog::default(), &tape);
    }
}
