//! Block-pinned reads of a `v1.0.0` market's payout route: its withdrawal
//! controller, the controller's rate limit and challenge window, and the
//! claims escrowed in it.

use std::result::Result as StdResult;

use alloy::primitives::{Address, U256};
use serde::{Deserialize, Serialize};

use crate::contracts::v1;
use crate::errors::{Result, ValidationError};
use crate::math::BlockContext;
use crate::units::UsdcAtoms;

use super::StateAt;

/// Where an escrowed claim stands. A claim that was never created is no
/// claim: [`StateAt::claim`] answers `None` for it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum ClaimStatus {
    /// Escrowed: it may be released, reduced or paused.
    Pending,
    /// Released in full to its recipient.
    Completed,
    /// Reduced to zero by the guardian.
    Cancelled,
}

/// One escrowed payout, as its controller stores it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[non_exhaustive]
pub struct WithdrawalClaim {
    /// What was escrowed at creation.
    pub original_amount: UsdcAtoms,
    /// What a release pays now; only the guardian lowers it.
    pub current_amount: UsdcAtoms,
    /// Who a release pays. Fixed at creation.
    pub recipient: Address,
    /// When it was created, in Unix seconds.
    pub created_at: u64,
    /// Where it stands.
    pub status: ClaimStatus,
    /// Whether the guardian has paused this claim.
    pub paused: bool,
}

impl WithdrawalClaim {
    /// The first block timestamp a release accepts, under a challenge
    /// window of `challenge_window` seconds. The controller checks its
    /// window at the release, not the one in force at creation, so read
    /// the window again when it may have changed. Maturity alone: a
    /// release also needs the claim pending and neither it nor the
    /// controller's releases paused.
    pub fn ready_at(&self, challenge_window: u64) -> u64 {
        self.created_at.saturating_add(challenge_window)
    }
}

/// The token bucket that bounds a controller's instant payouts, as stored:
/// `available` is as of `last_updated`, before the refill since.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[non_exhaustive]
pub struct ExitRateLimit {
    /// The most the bucket holds.
    pub capacity: UsdcAtoms,
    /// What it held at `last_updated`.
    pub available: UsdcAtoms,
    /// What it regains each second, up to `capacity`.
    pub refill_per_second: UsdcAtoms,
    /// When `available` was last stored, in Unix seconds.
    pub last_updated: u64,
}

impl ExitRateLimit {
    /// What the bucket holds at block timestamp `timestamp`: the stored
    /// amount plus the refill since, capped at the capacity, as the
    /// controller computes it before each payout
    /// (`WithdrawalController._refresh`). While releases are not paused, a
    /// payout at most this large is paid at once and a larger one is
    /// escrowed whole; while they are, every payout is escrowed.
    pub fn available_at(&self, timestamp: u64) -> UsdcAtoms {
        let elapsed = U256::from(timestamp.saturating_sub(self.last_updated));
        let refilled = U256::from(self.available.atoms())
            + elapsed * U256::from(self.refill_per_second.atoms());
        let capped = refilled.min(U256::from(self.capacity.atoms()));
        UsdcAtoms::new(capped.to::<u128>())
    }
}

/// A withdrawal controller's state at one block.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[non_exhaustive]
pub struct WithdrawalControllerState {
    /// The block it was read at.
    pub block: BlockContext,
    /// The controller.
    pub controller: Address,
    /// Seconds a claim waits before a release accepts it.
    pub challenge_window: u64,
    /// The instant-payout bucket, as stored.
    pub rate_limit: ExitRateLimit,
    /// Whether the guardian has paused every release; while it has, every
    /// payout is escrowed too.
    pub releases_paused: bool,
    /// USDC escrowed in claims not yet released.
    pub total_reserved: U256,
    /// The id the next claim takes; ids start at one.
    pub next_claim_id: U256,
}

/// Refuse `controller` unless the `perp()` it answered is `market`. A
/// controller fixes its market at initialization, so one the market has
/// since replaced still serves it and still releases its claims.
pub(crate) fn check_serves(
    controller: Address,
    perp: Address,
    market: Address,
) -> StdResult<(), ValidationError> {
    if perp == market {
        return Ok(());
    }
    Err(ValidationError::InvalidConfig {
        reason: format!("withdrawal controller {controller} serves {perp}, not {market}"),
    })
}

impl StateAt {
    /// The controller the market routes payouts through at this block, or
    /// `None` when it routes none: every payout is then sent straight to
    /// its recipient. The governor can replace it; claims stay with the
    /// controller that escrowed them.
    pub async fn withdrawal_controller(&self) -> Result<Option<Address>> {
        self.served().await?;
        let controller = v1::Perp::new(self.market.perp, self.market.chain.provider())
            .withdrawalController()
            .block(self.id())
            .call()
            .await
            .map_err(|e| self.read_error(e))?;
        Ok((!controller.is_zero()).then_some(controller))
    }

    /// The state of `controller` at this block, in one multicall. Name the
    /// controller a payout was escrowed in
    /// ([`V1Settlement::Escrowed`](crate::events::receipt::V1Settlement::Escrowed)),
    /// which after a replacement is not [`Self::withdrawal_controller`].
    ///
    /// # Errors
    ///
    /// [`ValidationError::InvalidConfig`] when `controller` serves another
    /// market; the pinned read's error.
    pub async fn withdrawal_controller_state(
        &self,
        controller: Address,
    ) -> Result<WithdrawalControllerState> {
        self.served().await?;
        let chain = &self.market.chain;
        let bound = v1::WithdrawalController::new(controller, chain.provider());
        let (perp, challenge_window, rate_limit, releases_paused, total_reserved, next_claim_id) =
            chain
                .multicall_at(self.id())
                .add(bound.perp())
                .add(bound.challengeWindow())
                .add(bound.rateLimit())
                .add(bound.releasesPaused())
                .add(bound.totalReserved())
                .add(bound.nextClaimId())
                .aggregate()
                .await
                .map_err(|e| self.multicall_read_error(e))?;
        check_serves(controller, perp, self.market.perp)?;
        Ok(WithdrawalControllerState {
            block: self.block(),
            controller,
            challenge_window: challenge_window.to::<u64>(),
            rate_limit: ExitRateLimit {
                capacity: UsdcAtoms::new(rate_limit.capacity),
                available: UsdcAtoms::new(rate_limit.available),
                refill_per_second: UsdcAtoms::new(rate_limit.refillPerSecond),
                last_updated: rate_limit.lastUpdated.to::<u64>(),
            },
            releases_paused,
            total_reserved,
            next_claim_id,
        })
    }

    /// Claim `claim_id` of `controller` at this block, or `None` for an id
    /// no claim was created under, read in one multicall with the market
    /// the controller serves.
    ///
    /// # Errors
    ///
    /// [`ValidationError::InvalidConfig`] when `controller` serves another
    /// market; [`ValidationError::DecodeFailed`] for a status the build
    /// does not have; the pinned read's error.
    pub async fn claim(
        &self,
        controller: Address,
        claim_id: U256,
    ) -> Result<Option<WithdrawalClaim>> {
        self.served().await?;
        let chain = &self.market.chain;
        let bound = v1::WithdrawalController::new(controller, chain.provider());
        let (perp, claim) = chain
            .multicall_at(self.id())
            .add(bound.perp())
            .add(bound.claims(claim_id))
            .aggregate()
            .await
            .map_err(|e| self.multicall_read_error(e))?;
        check_serves(controller, perp, self.market.perp)?;
        let status = match claim.status {
            v1::ClaimStatus::None => return Ok(None),
            v1::ClaimStatus::Pending => ClaimStatus::Pending,
            v1::ClaimStatus::Completed => ClaimStatus::Completed,
            v1::ClaimStatus::Cancelled => ClaimStatus::Cancelled,
            v1::ClaimStatus::__Invalid => {
                return Err(ValidationError::DecodeFailed {
                    context: format!("claim {claim_id} has a status v1.0.0 does not"),
                }
                .into());
            }
        };
        Ok(Some(WithdrawalClaim {
            original_amount: UsdcAtoms::new(claim.originalAmount),
            current_amount: UsdcAtoms::new(claim.currentAmount),
            recipient: claim.recipient,
            created_at: claim.createdAt.to::<u64>(),
            status,
            paused: claim.paused,
        }))
    }
}

#[cfg(test)]
mod tests {
    use alloy::primitives::{Address, U256, Uint};

    use super::{ClaimStatus, ExitRateLimit, WithdrawalClaim};
    use crate::client::mock;
    use crate::contracts::v1;
    use crate::errors::{PerpCityError, ValidationError};
    use crate::units::UsdcAtoms;

    const CONTROLLER: Address = Address::repeat_byte(0xc7);

    fn bucket(available: u128, last_updated: u64) -> ExitRateLimit {
        ExitRateLimit {
            capacity: UsdcAtoms::new(1_000),
            available: UsdcAtoms::new(available),
            refill_per_second: UsdcAtoms::new(7),
            last_updated,
        }
    }

    /// `_refresh`: the stored amount plus the refill since, capped.
    #[test]
    fn the_bucket_refills_per_second_up_to_its_capacity() {
        let limit = bucket(100, 50);
        assert_eq!(limit.available_at(50), UsdcAtoms::new(100));
        assert_eq!(limit.available_at(60), UsdcAtoms::new(170));
        assert_eq!(limit.available_at(178), UsdcAtoms::new(996));
        assert_eq!(limit.available_at(179), UsdcAtoms::new(1_000), "capped");
        assert_eq!(limit.available_at(u64::MAX), UsdcAtoms::new(1_000));
        assert_eq!(limit.available_at(49), UsdcAtoms::new(100), "no time back");
        let full = ExitRateLimit {
            refill_per_second: UsdcAtoms::new(u128::MAX),
            ..bucket(u128::MAX, 0)
        };
        assert_eq!(full.available_at(u64::MAX), UsdcAtoms::new(1_000));
    }

    fn stored(status: v1::ClaimStatus) -> v1::WithdrawalController::claimsReturn {
        v1::WithdrawalController::claimsReturn {
            originalAmount: 40,
            currentAmount: 30,
            recipient: Address::repeat_byte(0x0a),
            createdAt: Uint::from(1_000u64),
            status,
            paused: true,
        }
    }

    /// An id no claim was created under is `None`; a claim keeps the
    /// guardian's reduction and pause, and is ready a window after its
    /// creation.
    #[tokio::test]
    async fn a_claim_reads_as_stored_and_an_unused_id_as_none() {
        let (client, rpc) = mock::client();
        rpc.block(92, 1_000);
        let state = client.market().state_at(92).await.unwrap();
        rpc.immutables();
        let answers = |perp: Address, status| {
            [
                mock::returns::<v1::WithdrawalController::perpCall>(&perp),
                mock::returns::<v1::WithdrawalController::claimsCall>(&stored(status)),
            ]
        };
        rpc.aggregate(92, answers(mock::PERP, v1::ClaimStatus::None));
        assert_eq!(state.claim(CONTROLLER, U256::from(9)).await.unwrap(), None);
        rpc.aggregate(92, answers(mock::PERP, v1::ClaimStatus::Pending));
        let claim: WithdrawalClaim = state
            .claim(CONTROLLER, U256::from(1))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(claim.status, ClaimStatus::Pending);
        assert_eq!(
            (claim.original_amount.atoms(), claim.current_amount.atoms()),
            (40, 30)
        );
        assert!(claim.paused);
        assert_eq!(claim.ready_at(3_600), 4_600);

        // A controller of another market is refused, not read as this one's.
        rpc.aggregate(
            92,
            answers(Address::repeat_byte(0x99), v1::ClaimStatus::Pending),
        );
        let err = state.claim(CONTROLLER, U256::from(1)).await.unwrap_err();
        assert!(matches!(
            err,
            PerpCityError::Validation(ValidationError::InvalidConfig { .. })
        ));
        assert!(rpc.is_drained());
    }

    /// The market's controller is `None` when it routes none, and a
    /// controller of another market is refused, not read as this one's.
    #[tokio::test]
    async fn a_controller_is_read_only_as_this_market_s() {
        let (client, rpc) = mock::client();
        rpc.block(92, 1_000);
        let state = client.market().state_at(92).await.unwrap();
        rpc.immutables();
        rpc.call::<v1::Perp::withdrawalControllerCall>(&Address::ZERO);
        assert_eq!(state.withdrawal_controller().await.unwrap(), None);
        rpc.call::<v1::Perp::withdrawalControllerCall>(&CONTROLLER);
        assert_eq!(
            state.withdrawal_controller().await.unwrap(),
            Some(CONTROLLER)
        );

        let answers = |perp: Address| {
            [
                mock::returns::<v1::WithdrawalController::perpCall>(&perp),
                mock::returns::<v1::WithdrawalController::challengeWindowCall>(&Uint::from(
                    3_600u64,
                )),
                mock::returns::<v1::WithdrawalController::rateLimitCall>(
                    &v1::WithdrawalController::rateLimitReturn {
                        capacity: 1_000,
                        available: 100,
                        refillPerSecond: 7,
                        lastUpdated: Uint::from(50u64),
                    },
                ),
                mock::returns::<v1::WithdrawalController::releasesPausedCall>(&false),
                mock::returns::<v1::WithdrawalController::totalReservedCall>(&U256::from(70u8)),
                mock::returns::<v1::WithdrawalController::nextClaimIdCall>(&U256::from(3u8)),
            ]
        };
        rpc.aggregate(92, answers(mock::PERP));
        let read = state.withdrawal_controller_state(CONTROLLER).await.unwrap();
        assert_eq!(read.block, state.block());
        assert_eq!(read.controller, CONTROLLER);
        assert_eq!(read.challenge_window, 3_600);
        assert_eq!(read.rate_limit.available_at(60), UsdcAtoms::new(170));
        assert!(!read.releases_paused);
        assert_eq!(
            (read.total_reserved, read.next_claim_id),
            (U256::from(70u8), U256::from(3u8))
        );

        rpc.aggregate(92, answers(Address::repeat_byte(0x99)));
        let err = state
            .withdrawal_controller_state(CONTROLLER)
            .await
            .unwrap_err();
        assert!(
            matches!(
                err,
                PerpCityError::Validation(ValidationError::InvalidConfig { .. })
            ),
            "{err}"
        );
        assert!(rpc.is_drained());
    }
}
