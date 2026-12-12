//! Reconstruct `solvencyState` from the collateral flows and finalized fees.

use alloy::primitives::{B256, U256};
use serde::{Deserialize, Serialize};

use crate::client::SolvencyState;
use crate::errors::ValidationError;
use crate::events::{MarketEvent, V1Event, V1Swap};
use crate::history::tape::TapeEvent;
use crate::units::UsdcAtoms;

use super::{gap, overflow};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
enum Pending {
    Swap(B256),
    Payout(B256),
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub(super) struct SolvencyReplay {
    // A terminal liquidation books a new loss before its trade states how
    // much outstanding debt its swap already repaid. The interim sum can
    // exceed uint128 even though both on-chain balances fit.
    debt: U256,
    margin: u128,
    pending: Option<Pending>,
}

impl SolvencyReplay {
    pub(super) fn settled(self) -> Option<SolvencyState> {
        if self.pending.is_some() {
            return None;
        }
        Some(SolvencyState {
            bad_debt: UsdcAtoms::new(u128::try_from(self.debt).ok()?),
            total_margin: UsdcAtoms::new(self.margin),
        })
    }

    pub(super) fn after(mut self, at: &TapeEvent) -> Result<Self, ValidationError> {
        if let Some(Pending::Swap(tx) | Pending::Payout(tx)) = self.pending
            && tx != at.tx_hash
        {
            return Err(gap(
                at,
                "missing final solvency event in the preceding transaction",
            ));
        }
        match at.event {
            MarketEvent::PoolSwapped { .. } => self.pending = Some(Pending::Swap(at.tx_hash)),
            MarketEvent::V1(event) => match event {
                V1Event::LossSocialized { .. } => {
                    // A swap's haircuts are included in its final fee word.
                    // A withdrawal's haircut is gross minus the USDC paid.
                    self.pending.get_or_insert(Pending::Payout(at.tx_hash));
                }
                V1Event::MarginTransferred {
                    margin_delta,
                    total_margin,
                } => {
                    let after = total_margin.atoms();
                    if margin_delta.is_negative() {
                        let haircut = self
                            .margin
                            .checked_sub(after)
                            .and_then(|paid| margin_delta.atoms().unsigned_abs().checked_sub(paid))
                            .ok_or_else(|| {
                                gap(at, "payout exceeds its gross claim or active margin")
                            })?;
                        self.repay(at, U256::from(haircut))?;
                        if matches!(self.pending, Some(Pending::Payout(_))) {
                            self.pending = None;
                        }
                    } else if self.margin.checked_add(margin_delta.atoms().unsigned_abs())
                        != Some(after)
                    {
                        return Err(gap(at, "deposit disagrees with total margin"));
                    }
                    self.margin = after;
                }
                V1Event::SwapFeesRemovedFromMargin {
                    fee_amount: amount,
                    total_margin,
                }
                | V1Event::UtilizationReserveRemovedFromMargin {
                    amount,
                    total_margin,
                } => {
                    if self.margin.checked_sub(amount.atoms()) != Some(total_margin.atoms()) {
                        return Err(gap(at, "fee removal disagrees with total margin"));
                    }
                    self.margin = total_margin.atoms();
                }
                V1Event::UtilizationReserveRealized {
                    bad_debt_repaid, ..
                } => {
                    self.repay(at, U256::from(bad_debt_repaid.atoms()))?;
                }
                V1Event::BadDebtAccounted {
                    bad_debt,
                    insurance_consumed,
                    bad_debt_after,
                    ..
                } => {
                    let uncovered = bad_debt
                        .atoms()
                        .checked_sub(insurance_consumed.atoms())
                        .ok_or_else(|| gap(at, "insurance coverage exceeds the booked loss"))?;
                    self.debt = self
                        .debt
                        .checked_add(U256::from(uncovered))
                        .ok_or_else(|| overflow("booked debt"))?;
                    self.credit_margin(insurance_consumed.atoms())?;
                    if self.pending.is_none() && self.debt != U256::from(bad_debt_after.atoms()) {
                        return Err(gap(at, "booked loss disagrees with bad debt"));
                    }
                }
                V1Event::Donated {
                    amount, bad_debt, ..
                } => {
                    let payment = self.debt.min(U256::from(amount.atoms()));
                    self.repay(at, payment)?;
                    if self.debt != U256::from(bad_debt.atoms()) {
                        return Err(gap(at, "donation disagrees with bad debt"));
                    }
                    self.credit_margin(payment.to::<u128>())?;
                }
                V1Event::TakerOpened { swap, .. } => self.settle_swap(at, swap)?,
                V1Event::TakerAdjusted(change) | V1Event::TakerClosed(change) => {
                    self.settle_swap(at, change.swap)?;
                }
                _ => {}
            },
            _ => {}
        }
        if self.pending.is_none() && self.debt > U256::from(u128::MAX) {
            return Err(overflow("settled bad debt"));
        }
        Ok(self)
    }

    fn settle_swap(&mut self, at: &TapeEvent, swap: V1Swap) -> Result<(), ValidationError> {
        let nominal = U256::from(swap.protocol_fee.atoms())
            + U256::from(swap.creator_fee.atoms())
            + U256::from(swap.insurance_fee.atoms());
        let repaid = nominal
            .checked_sub(U256::from(swap.fee_fund_fee.atoms()))
            .ok_or_else(|| gap(at, "finalized swap fees exceed nominal fees"))?;
        self.repay(at, repaid)?;
        self.pending = None;
        Ok(())
    }

    fn repay(&mut self, at: &TapeEvent, amount: U256) -> Result<(), ValidationError> {
        self.debt = self
            .debt
            .checked_sub(amount)
            .ok_or_else(|| gap(at, "debt repayment exceeds outstanding debt"))?;
        Ok(())
    }

    fn credit_margin(&mut self, amount: u128) -> Result<(), ValidationError> {
        self.margin = self
            .margin
            .checked_add(amount)
            .ok_or_else(|| overflow("total margin"))?;
        Ok(())
    }
}
