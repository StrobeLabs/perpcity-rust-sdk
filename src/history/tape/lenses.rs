//! Typed views over a run of a tape, as `str` has `lines`: the swaps, the
//! prints, and the rows about one position, each a filtering iterator that
//! yields a record with its point.

use alloy::primitives::U256;

use crate::events::{MarketEvent, V1Event, V1Swap};
use crate::history::fold::Arrival;
use crate::units::Price;

use super::{Positioned, TapeEvent, TapeSlice};

/// What a taker's swap was for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SwapAction {
    /// The position's opening trade.
    Opened,
    /// A change of size on an open position.
    Adjusted,
    /// The closing trade, a liquidation's included.
    Closed,
}

/// A taker's swap, as the event settled it.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Swap {
    /// The position that swapped.
    pub pos_id: U256,
    /// What the swap was for.
    pub action: SwapAction,
    /// What moved, at what price, for what fees.
    pub info: V1Swap,
}

impl Swap {
    /// The swap an event carries, if it is a taker's trade.
    pub fn of(event: &MarketEvent) -> Option<Self> {
        let (pos_id, action, info) = match *event {
            MarketEvent::V1(V1Event::TakerOpened { pos_id, swap, .. }) => {
                (pos_id, SwapAction::Opened, swap)
            }
            MarketEvent::V1(V1Event::TakerAdjusted(change)) => {
                (change.pos_id, SwapAction::Adjusted, change.swap)
            }
            MarketEvent::V1(V1Event::TakerClosed(change)) => {
                (change.pos_id, SwapAction::Closed, change.swap)
            }
            _ => return None,
        };
        Some(Self {
            pos_id,
            action,
            info,
        })
    }
}

impl Positioned for Swap {
    fn pos_id(&self) -> U256 {
        self.pos_id
    }
}

/// The position an event is about, for the kinds that are about one.
fn position_of(event: &MarketEvent) -> Option<U256> {
    match event {
        MarketEvent::V1(event) => event.pos_id(),
        _ => None,
    }
}

impl TapeSlice {
    /// Every taker swap, with the position it moved and what it was for.
    pub fn swaps(&self) -> impl Iterator<Item = Arrival<Swap>> + '_ {
        self.iter()
            .filter_map(|row| Some(row.arrival(Swap::of(&row.event)?)))
    }

    /// Every print of the beacon's index.
    pub fn prints(&self) -> impl Iterator<Item = Arrival<Price>> + '_ {
        self.iter().filter_map(|row| match row.event {
            MarketEvent::IndexUpdated { index } => Some(row.arrival(index)),
            _ => None,
        })
    }

    /// Every market event about position `pos_id`: its trades,
    /// settlements, liquidations and owner updates, in chain order. The
    /// PoolManager's `ModifyLiquidity` rows, whose salt carries a maker's
    /// id, are not among them.
    pub fn of_position(&self, pos_id: U256) -> impl Iterator<Item = &TapeEvent> + '_ {
        self.iter()
            .filter(move |row| position_of(&row.event) == Some(pos_id))
    }
}

#[cfg(test)]
mod tests {
    use alloy::primitives::Address;

    use super::*;
    use crate::events::{V1PositionState, V1TakerChange};
    use crate::history::tape::Tape;
    use crate::history::test_support::tape::{price, row, swap};
    use crate::units::{Funding, PerpDelta, UsdcAtoms, UsdcDelta};

    const OWNER: Address = Address::repeat_byte(0x0A);

    /// Position 1 swapping, with nothing else settled.
    fn change(swap: V1Swap) -> V1TakerChange {
        V1TakerChange {
            pos_id: U256::from(1),
            owner: OWNER,
            margin_delta: UsdcDelta::ZERO,
            swap,
            funding: UsdcDelta::ZERO,
            util_fees: UsdcAtoms::ZERO,
            position: V1PositionState {
                perp: PerpDelta::ZERO,
                usd: UsdcDelta::ZERO,
                margin: UsdcAtoms::ZERO,
                last_cuml_funding: Funding::ZERO,
            },
        }
    }

    fn owner_updated(pos_id: u64) -> MarketEvent {
        MarketEvent::V1(V1Event::PositionOwnerUpdated {
            pos_id: U256::from(pos_id),
            old_owner: Address::ZERO,
            new_owner: OWNER,
        })
    }

    fn tape() -> Tape {
        Tape::new(vec![
            row(1, 0, MarketEvent::IndexUpdated { index: price(40) }),
            row(
                2,
                0,
                MarketEvent::V1(V1Event::TakerOpened {
                    pos_id: U256::from(1),
                    owner: OWNER,
                    margin: UsdcAtoms::new(10_000_000),
                    swap: swap(1_000, price(41), 0),
                    last_cuml_funding: Funding::ZERO,
                }),
            ),
            row(2, 1, owner_updated(1)),
            row(
                3,
                0,
                MarketEvent::V1(V1Event::TakerAdjusted(change(swap(500, price(42), 0)))),
            ),
            row(3, 1, owner_updated(2)),
            row(4, 0, MarketEvent::IndexUpdated { index: price(43) }),
            row(
                5,
                0,
                MarketEvent::V1(V1Event::TakerClosed(change(swap(-1_500, price(44), 0)))),
            ),
        ])
        .unwrap()
    }

    #[test]
    fn the_swaps_lens_yields_each_taker_trade_with_what_it_was_for() {
        let tape = tape();
        let swaps: Vec<Arrival<Swap>> = tape.swaps().collect();
        assert_eq!(
            swaps
                .iter()
                .map(|a| (a.point.block, a.mark.action, a.mark.info.pool_price))
                .collect::<Vec<_>>(),
            vec![
                (2, SwapAction::Opened, price(41)),
                (3, SwapAction::Adjusted, price(42)),
                (5, SwapAction::Closed, price(44)),
            ]
        );
        assert_eq!(
            swaps[0].tx, tape[1].tx_hash,
            "the arrival carries the row's transaction"
        );
        assert_eq!(tape[..2].len(), 2);
        assert_eq!(tape.in_blocks(3..).swaps().count(), 2, "a lens over a run");
    }

    #[test]
    fn the_prints_lens_yields_the_index_at_each_print() {
        let prints: Vec<Price> = tape().prints().map(|a| a.mark).collect();
        assert_eq!(prints, vec![price(40), price(43)]);
    }

    #[test]
    fn a_positions_rows_are_its_trades_and_owner_updates_and_no_one_elses() {
        let tape = tape();
        let blocks: Vec<(u64, u64)> = tape
            .of_position(U256::from(1))
            .map(|row| (row.block_number, row.log_index))
            .collect();
        assert_eq!(blocks, vec![(2, 0), (2, 1), (3, 0), (5, 0)]);
        assert_eq!(tape.of_position(U256::from(2)).count(), 1);
        assert_eq!(tape.of_position(U256::from(9)).count(), 0);
    }
}
