//! What a `v1.0.0` transaction paid out, and by which route.
//!
//! A payout is one outgoing claim: a margin withdrawal, a close's equity,
//! a liquidation fee, or a fee collection. The market says the gross claim
//! (`MarginTransferred`, or a fees-collected event) and any haircut taken
//! to repay bad debt (`LossSocialized`); its withdrawal controller says
//! whether the rest was paid at once (`InstantPayout`) or escrowed as a
//! claim (`ClaimCreated`). No single event carries all three.

use std::result::Result as StdResult;

use alloy::primitives::{Address, B256, U256};
use alloy::rpc::types::{Log, TransactionReceipt};
use alloy::sol_types::SolEvent;

use crate::contracts::IERC20;
use crate::contracts::v1::{Perp, WithdrawalController};
use crate::errors::{ContractError, Result, ValidationError};
use crate::units::UsdcAtoms;

use super::super::decode_raw;
use super::V1Emitters;

/// How a payout's net amount left the market.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum V1Settlement {
    /// Sent to the recipient in the transaction with no controller in the
    /// way: the market routes through none, or the haircut left nothing to
    /// send.
    Direct,
    /// Sent to the recipient in the transaction, inside the controller's
    /// rate limit, of which `available_after` is left.
    Instant {
        /// The controller that accepted the payout.
        controller: Address,
        /// The rate limit left after it.
        available_after: UsdcAtoms,
    },
    /// Not sent: escrowed in the controller as a claim, which anyone can
    /// release to the recipient once its challenge window has passed
    /// ([`PerpClient::release_claim`](crate::PerpClient::release_claim)).
    Escrowed {
        /// The controller holding the USDC.
        controller: Address,
        /// The claim to release.
        claim_id: U256,
    },
}

/// One outgoing claim of a `v1.0.0` transaction. Read-only, so the
/// haircut never exceeds the gross claim.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct V1Payout {
    gross: UsdcAtoms,
    haircut: UsdcAtoms,
    recipient: Option<Address>,
    settlement: V1Settlement,
}

impl V1Payout {
    /// The claim before any haircut.
    pub const fn gross(&self) -> UsdcAtoms {
        self.gross
    }

    /// What was taken from it to repay bad debt; zero while the market has
    /// none.
    pub const fn haircut(&self) -> UsdcAtoms {
        self.haircut
    }

    /// The amount paid or escrowed: the gross claim less the haircut.
    pub fn net(&self) -> UsdcAtoms {
        UsdcAtoms::new(self.gross.atoms() - self.haircut.atoms())
    }

    /// Who it is for: from the controller's event, the fees-collected
    /// event, or the USDC transfer. `None` only when nothing was sent and
    /// no event named a recipient.
    pub const fn recipient(&self) -> Option<Address> {
        self.recipient
    }

    /// How the net amount left the market.
    pub const fn settlement(&self) -> V1Settlement {
        self.settlement
    }
}

/// What the logs since the last payout have said about the next one.
#[derive(Default)]
struct Pending {
    /// `LossSocialized`: the claim it cut, and the cut.
    haircut: Option<(U256, U256)>,
    /// The controller's event: who emitted it, for whom, how much, how.
    route: Option<(Address, u128, V1Settlement)>,
    /// The USDC the market sent: to whom, how much.
    transfer: Option<(Address, U256)>,
}

/// Every payout `receipt` made out of the market, in the order the
/// transaction made them.
///
/// The contract emits a payout's logs together: the haircut, the
/// controller's event, the USDC transfer, then the event that states the
/// claim. A swap's own `LossSocialized`, which cuts fees and pays no one,
/// is followed by other market events and is not read as a payout's. A
/// controller event counts only from `emitters.controller` and a transfer
/// only from `emitters.usdc`, so a contract the transaction also called
/// cannot invent a route or a recipient. Every payout with a net sends it
/// in USDC from the market: to the recipient when paid, to the controller
/// when escrowed.
///
/// # Errors
///
/// [`ContractError::MinedEventInvalid`] for a log of these shapes that will
/// not decode, a route or transfer whose amount is not the claim's net, a
/// missing controller route for a positive net when a controller was
/// bound, or a transfer or route with an inconsistent recipient. The
/// receipt is final.
pub fn parse_v1_payouts(
    receipt: &TransactionReceipt,
    emitters: V1Emitters,
) -> Result<Vec<V1Payout>> {
    parse_payouts(receipt, emitters, None)
}

/// Read the payout tied to the expected fee collection event.
pub(crate) fn parse_collection<E: SolEvent>(
    receipt: &TransactionReceipt,
    emitters: V1Emitters,
) -> Result<V1Payout> {
    let payouts = parse_payouts(receipt, emitters, Some(E::SIGNATURE_HASH))?;
    let tx_hash = receipt.transaction_hash;
    match payouts.as_slice() {
        [payout] => Ok(*payout),
        [] => Err(ContractError::MinedEventMissing {
            tx_hash,
            event: E::SIGNATURE,
        }
        .into()),
        _ => Err(ContractError::MinedEventInvalid {
            tx_hash,
            reason: format!("more than one {} in a fee collection receipt", E::SIGNATURE),
        }
        .into()),
    }
}

fn parse_payouts(
    receipt: &TransactionReceipt,
    mut emitters: V1Emitters,
    expected: Option<B256>,
) -> Result<Vec<V1Payout>> {
    let perp = emitters.perp;
    let tx_hash = receipt.transaction_hash;
    let invalid = |reason: String| ContractError::MinedEventInvalid { tx_hash, reason };
    let decode_failed = |e: ValidationError| invalid(e.to_string());
    let mut payouts = Vec::new();
    let mut pending = Pending::default();
    for log in receipt.inner.logs() {
        let Some(&topic) = log.topics().first() else {
            continue;
        };
        if log.address() != perp {
            pending.note_outside(log, emitters).map_err(decode_failed)?;
            continue;
        }
        if topic == Perp::SetWithdrawalController::SIGNATURE_HASH {
            let change = decode_raw::<Perp::SetWithdrawalController>(log).map_err(decode_failed)?;
            emitters.controller = (!change.controller.is_zero()).then_some(change.controller);
            pending = Pending::default();
            continue;
        }
        let (gross, named) = if topic == Perp::LossSocialized::SIGNATURE_HASH {
            let event = decode_raw::<Perp::LossSocialized>(log).map_err(decode_failed)?;
            pending = Pending {
                haircut: Some((event.originalAmount, event.feeCharged)),
                ..Pending::default()
            };
            continue;
        } else if topic == Perp::MarginTransferred::SIGNATURE_HASH {
            let event = decode_raw::<Perp::MarginTransferred>(log).map_err(decode_failed)?;
            if event.marginDelta >= 0 {
                pending = Pending::default();
                continue;
            }
            (U256::from(event.marginDelta.unsigned_abs()), None)
        } else if topic == Perp::CreatorFeesCollected::SIGNATURE_HASH {
            let event = decode_raw::<Perp::CreatorFeesCollected>(log).map_err(decode_failed)?;
            (event.amount, Some(event.recipient))
        } else if topic == Perp::ProtocolFeesCollected::SIGNATURE_HASH {
            let event = decode_raw::<Perp::ProtocolFeesCollected>(log).map_err(decode_failed)?;
            (event.amount, Some(event.recipient))
        } else {
            // Any other market event ends what came before it: a swap's
            // haircut on its fees belongs to no payout.
            pending = Pending::default();
            continue;
        };
        let payout = std::mem::take(&mut pending)
            .payout(gross, named, emitters.controller)
            .map_err(invalid)?;
        if expected.is_none_or(|expected| topic == expected) {
            payouts.push(payout);
        }
    }
    Ok(payouts)
}

/// Whether any USDC left the market, so the parser may need its route.
pub(crate) fn has_market_transfer(
    receipt: &TransactionReceipt,
    perp: Address,
    usdc: Address,
) -> bool {
    receipt
        .inner
        .logs()
        .iter()
        .any(|log| is_market_transfer(log, perp, usdc))
}

fn is_market_transfer(log: &Log, perp: Address, usdc: Address) -> bool {
    log.address() == usdc
        && matches!(log.topics(), [topic, from, ..]
            if *topic == IERC20::Transfer::SIGNATURE_HASH && *from == perp.into_word())
}

impl Pending {
    /// A log from outside the market: the bound controller's route or the
    /// USDC the market sent.
    fn note_outside(&mut self, log: &Log, emitters: V1Emitters) -> StdResult<(), ValidationError> {
        let topics = log.topics();
        let from = log.address();
        let routed = emitters.controller == Some(from);
        let route = if routed && topics[0] == WithdrawalController::InstantPayout::SIGNATURE_HASH {
            let event = decode_raw::<WithdrawalController::InstantPayout>(log)?;
            let settlement = V1Settlement::Instant {
                controller: from,
                available_after: UsdcAtoms::new(event.availableAfter),
            };
            (event.recipient, event.amount, settlement)
        } else if routed && topics[0] == WithdrawalController::ClaimCreated::SIGNATURE_HASH {
            let event = decode_raw::<WithdrawalController::ClaimCreated>(log)?;
            let settlement = V1Settlement::Escrowed {
                controller: from,
                claim_id: event.claimId,
            };
            (event.recipient, event.amount, settlement)
        } else {
            if is_market_transfer(log, emitters.perp, emitters.usdc) {
                let event = decode_raw::<IERC20::Transfer>(log)?;
                if self.transfer.replace((event.to, event.value)).is_some() {
                    return Err(ValidationError::DecodeFailed {
                        context: "more than one USDC transfer for a payout".into(),
                    });
                }
            }
            return Ok(());
        };
        if self.route.replace(route).is_some() {
            return Err(ValidationError::DecodeFailed {
                context: "more than one controller route for a payout".into(),
            });
        }
        Ok(())
    }

    /// The payout these logs describe for a claim of `gross`, to `named`
    /// when the claim's own event names its recipient.
    fn payout(
        self,
        gross: U256,
        named: Option<Address>,
        controller: Option<Address>,
    ) -> StdResult<V1Payout, String> {
        let narrow = |value: U256, what: &str| {
            u128::try_from(value).map_err(|_| format!("{what} {value} exceeds uint128"))
        };
        // A haircut is this claim's only when it cut exactly this claim.
        let haircut = match self.haircut {
            Some((original, fee)) if original == gross => fee,
            _ => U256::ZERO,
        };
        let net = gross
            .checked_sub(haircut)
            .ok_or_else(|| format!("haircut {haircut} exceeds the claim {gross}"))?;
        let (recipient, settlement) = if net.is_zero() {
            // `releasePayout` sends nothing and asks no controller.
            if self.route.is_some() {
                return Err("the controller routed a claim with no net".into());
            }
            if let Some((to, sent)) = self.transfer {
                return Err(format!(
                    "the market sent {sent} USDC to {to} for a claim with no net"
                ));
            }
            (named, V1Settlement::Direct)
        } else {
            let Some((to, sent)) = self.transfer else {
                return Err(format!("no USDC left the market for the claim's net {net}"));
            };
            if sent != net {
                return Err(format!(
                    "the market sent {sent} USDC, the claim's net is {net}"
                ));
            }
            match (self.route, controller) {
                (Some((recipient, amount, settlement)), _) => {
                    if U256::from(amount) != net {
                        return Err(format!(
                            "the controller routed {amount}, the claim's net is {net}"
                        ));
                    }
                    let destination = match settlement {
                        V1Settlement::Escrowed { controller, .. } => controller,
                        _ => recipient,
                    };
                    if to != destination {
                        return Err(format!("USDC sent to {to}, the route pays {destination}"));
                    }
                    (Some(recipient), settlement)
                }
                (None, Some(controller)) => {
                    return Err(format!(
                        "no payout route from the market's controller {controller}"
                    ));
                }
                (None, None) => (Some(to), V1Settlement::Direct),
            }
        };
        if let (Some(named), Some(recipient)) = (named, recipient)
            && named != recipient
        {
            return Err(format!("payout to {recipient}, the claim names {named}"));
        }
        Ok(V1Payout {
            gross: UsdcAtoms::new(narrow(gross, "claim")?),
            haircut: UsdcAtoms::new(narrow(haircut, "haircut")?),
            recipient,
            settlement,
        })
    }
}
