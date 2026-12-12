//! The rest of what a `v1.0.0` market lets a signer do: move a maker's
//! range, backstop a position, touch, donate, sync the protocol fee,
//! collect fees, and release an escrowed claim. Governance setters stay
//! with [`PerpClient::tx`] and the bindings.

use alloy::primitives::{Address, B256, U256};
use alloy::rpc::types::TransactionReceipt;
use alloy::sol_types::{SolCall, SolEvent};

use crate::contracts::v1::{MoveMakerParams, Perp, WithdrawalController};
use crate::errors::{ContractError, Result, ValidationError};
use crate::events::decode_raw;
use crate::events::receipt::{V1Payout, V1TradeResult, parse_collection, parse_v1_receipt_for};
use crate::hft::gas::Urgency;
use crate::math::range::TickRange;
use crate::units::{LUnits, PerpAtoms, UsdcAtoms, UsdcDelta};

use super::super::market::market_read_error;
use super::super::state::check_serves;
use super::super::{PerpClient, i32_to_i24, now_ms};
use super::deadline_after;

/// A maker's range replaced on the same position id, in the chain's units.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ExactMoveMakerParams {
    /// The maker to move.
    pub pos_id: U256,
    /// The range it moves to.
    pub range: TickRange,
    /// The liquidity the new range holds; not zero.
    pub liquidity: LUnits,
    /// The least perp removing the old range may return.
    pub remove_amt0_min: PerpAtoms,
    /// The least USDC removing the old range may return.
    pub remove_amt1_min: UsdcAtoms,
    /// The most perp adding the new range may use.
    pub add_amt0_max: PerpAtoms,
    /// The most USDC adding the new range may use.
    pub add_amt1_max: UsdcAtoms,
    /// Margin deposited (positive) or withdrawn (negative) with the move.
    pub margin_delta: UsdcDelta,
}

/// A fee collection, mined: its transaction and the payout it made.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub struct V1Collection {
    /// Mined transaction hash.
    pub tx_hash: B256,
    /// The fees, and whether they were paid at once or escrowed.
    pub payout: V1Payout,
}

/// A claim released from a withdrawal controller.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub struct V1ClaimRelease {
    /// Mined transaction hash.
    pub tx_hash: B256,
    /// The claim.
    pub claim_id: U256,
    /// Who was paid.
    pub recipient: Address,
    /// What was paid: the claim's amount at the release.
    pub amount: UsdcAtoms,
}

impl PerpClient {
    /// Replace maker `pos_id`'s range in one transaction, with a deadline
    /// [`V1_TRADE_DEADLINE`](super::V1_TRADE_DEADLINE) after now. Only the
    /// position's owner can.
    ///
    /// # Errors
    ///
    /// [`ValidationError::InvalidAmount`] for zero liquidity.
    /// The send's errors, with the contract's revert decoded at the
    /// preflight; [`ContractError::MinedEventMissing`] or
    /// [`ContractError::MinedEventInvalid`] for a mined receipt without a
    /// readable event, and [`ContractError::MinedControllerUnread`] when
    /// its payouts' controller cannot be read: the move mined, so do not
    /// send it again.
    pub async fn move_maker(
        &self,
        params: &ExactMoveMakerParams,
        urgency: Urgency,
    ) -> Result<V1TradeResult<Perp::MakerMoved>> {
        if params.liquidity.is_zero() {
            return Err(ValidationError::InvalidAmount {
                text: "0".into(),
                reason: "moveMaker requires positive liquidity",
            }
            .into());
        }
        self.served().await?;
        let call = Perp::moveMakerCall {
            params: MoveMakerParams {
                posId: params.pos_id,
                tickLower: i32_to_i24(params.range.lower()),
                tickUpper: i32_to_i24(params.range.upper()),
                liquidity: params.liquidity.units(),
                removeAmt0Min: U256::from(params.remove_amt0_min.atoms()),
                removeAmt1Min: U256::from(params.remove_amt1_min.atoms()),
                addAmt0Max: U256::from(params.add_amt0_max.atoms()),
                addAmt1Max: U256::from(params.add_amt1_max.atoms()),
                marginDelta: params.margin_delta.atoms(),
                deadline: deadline_after(now_ms() / 1_000),
            },
        };
        let receipt = self.send_to_market(call.abi_encode(), urgency).await?;
        let emitters = self.market.receipt_emitters(&receipt).await?;
        parse_v1_receipt_for(&receipt, emitters, Some(params.pos_id), None)
    }

    /// Take over taker `pos_id`, which has fallen below its backstop
    /// threshold, by adding `margin_in` from this client; the position is
    /// reassigned to `position_recipient`. Anyone can. The deadline is
    /// [`V1_TRADE_DEADLINE`](super::V1_TRADE_DEADLINE) after now.
    ///
    /// # Errors
    ///
    /// As [`Self::move_maker`]; a position above the threshold reverts at
    /// the preflight.
    pub async fn backstop_taker(
        &self,
        pos_id: U256,
        margin_in: UsdcAtoms,
        position_recipient: Address,
        urgency: Urgency,
    ) -> Result<V1TradeResult<Perp::TakerBackstopped>> {
        self.served().await?;
        let call = Perp::backstopTakerCall {
            posId: pos_id,
            marginIn: margin_in.atoms(),
            positionRecipient: position_recipient,
            deadline: deadline_after(now_ms() / 1_000),
        };
        let receipt = self.send_to_market(call.abi_encode(), urgency).await?;
        let emitters = self.market.receipt_emitters(&receipt).await?;
        parse_v1_receipt_for(&receipt, emitters, Some(pos_id), None)
    }

    /// [`Self::backstop_taker`], for a maker.
    ///
    /// # Errors
    ///
    /// As [`Self::backstop_taker`].
    pub async fn backstop_maker(
        &self,
        pos_id: U256,
        margin_in: UsdcAtoms,
        position_recipient: Address,
        urgency: Urgency,
    ) -> Result<V1TradeResult<Perp::MakerBackstopped>> {
        self.served().await?;
        let call = Perp::backstopMakerCall {
            posId: pos_id,
            marginIn: margin_in.atoms(),
            positionRecipient: position_recipient,
            deadline: deadline_after(now_ms() / 1_000),
        };
        let receipt = self.send_to_market(call.abi_encode(), urgency).await?;
        let emitters = self.market.receipt_emitters(&receipt).await?;
        parse_v1_receipt_for(&receipt, emitters, Some(pos_id), None)
    }

    /// Settle the market's funding, utilization and EMAs up to now
    /// (`touch()`). Anyone can.
    ///
    /// # Errors
    ///
    /// The send's errors.
    pub async fn touch(&self, urgency: Urgency) -> Result<B256> {
        self.served().await?;
        let receipt = self
            .send_to_market(Perp::touchCall {}.abi_encode(), urgency)
            .await?;
        Ok(receipt.transaction_hash)
    }

    /// Give `amount` to the market for good: it repays bad debt first and
    /// credits the rest to insurance. The owner can; anyone can once the
    /// owner allows it
    /// ([`V1Authority::permissionless_donations`](crate::V1Authority::permissionless_donations)).
    ///
    /// # Errors
    ///
    /// The send's errors; `DonationsRestricted` at the preflight otherwise.
    pub async fn donate(&self, amount: UsdcAtoms, urgency: Urgency) -> Result<B256> {
        self.served().await?;
        let call = Perp::donateCall {
            amount: amount.atoms(),
        };
        let receipt = self.send_to_market(call.abi_encode(), urgency).await?;
        Ok(receipt.transaction_hash)
    }

    /// Refresh the market's cached protocol fee from its fee manager
    /// (`syncProtocolFee()`). Anyone can; the new fee applies to later
    /// swaps.
    ///
    /// # Errors
    ///
    /// The send's errors.
    pub async fn sync_protocol_fee(&self, urgency: Urgency) -> Result<B256> {
        self.served().await?;
        let receipt = self
            .send_to_market(Perp::syncProtocolFeeCall {}.abi_encode(), urgency)
            .await?;
        Ok(receipt.transaction_hash)
    }

    /// Collect the creator's finalized fees to `recipient`. Only the
    /// market's owner can. The fees leave by the payout route, so they can
    /// be escrowed: read the result's payout.
    ///
    /// # Errors
    ///
    /// The send's errors; [`ContractError::MinedEventMissing`] or
    /// [`ContractError::MinedEventInvalid`] for a mined receipt that does
    /// not state the collection, and
    /// [`ContractError::MinedControllerUnread`] when its payout's
    /// controller cannot be read.
    pub async fn collect_creator_fees(
        &self,
        recipient: Address,
        urgency: Urgency,
    ) -> Result<V1Collection> {
        self.served().await?;
        let call = Perp::collectCreatorFeesCall { recipient };
        self.collect::<Perp::CreatorFeesCollected>(call.abi_encode(), urgency)
            .await
    }

    /// Collect the protocol's finalized fees to `recipient`. Only an
    /// address the market's fee manager allows can.
    ///
    /// # Errors
    ///
    /// As [`Self::collect_creator_fees`].
    pub async fn collect_protocol_fees(
        &self,
        recipient: Address,
        urgency: Urgency,
    ) -> Result<V1Collection> {
        self.served().await?;
        let call = Perp::collectProtocolFeesCall { recipient };
        self.collect::<Perp::ProtocolFeesCollected>(call.abi_encode(), urgency)
            .await
    }

    /// Release claim `claim_id` from `controller` to its recipient
    /// (`release(uint256)`). Anyone can, once the claim's challenge window
    /// has passed and neither it nor releases are paused; the recipient is
    /// the claim's, whoever sends.
    ///
    /// `controller` is the one that escrowed the payout
    /// ([`V1Settlement::Escrowed`](crate::events::receipt::V1Settlement::Escrowed)),
    /// which after a replacement is not the market's current one. It must
    /// serve this market, by its `perp()`, before anything is sent.
    ///
    /// # Errors
    ///
    /// [`ValidationError::InvalidConfig`]
    /// when `controller` serves another market, and the read's error,
    /// transient when the node gave no execution answer; the send's errors, with the controller's revert decoded at the
    /// preflight (`ClaimNotReady`, `ClaimIsPaused`, `ReleasesArePaused`,
    /// `ClaimNotPending`); [`ContractError::MinedEventMissing`] or
    /// [`ContractError::MinedEventInvalid`] for a mined receipt without a
    /// readable `ClaimReleased`.
    pub async fn release_claim(
        &self,
        controller: Address,
        claim_id: U256,
        urgency: Urgency,
    ) -> Result<V1ClaimRelease> {
        self.served().await?;
        let perp = WithdrawalController::new(controller, self.chain().provider())
            .perp()
            .call()
            .await
            .map_err(|e| market_read_error(e.into()))?;
        check_serves(controller, perp, self.market.perp())?;
        let call = WithdrawalController::releaseCall { claimId: claim_id };
        let receipt = self
            .tx(controller, call.abi_encode().into())
            .with_urgency(urgency)
            .send()
            .await?;
        let tx_hash = receipt.transaction_hash;
        let released = WithdrawalController::ClaimReleased::SIGNATURE_HASH;
        for log in receipt.inner.logs() {
            if log.address() != controller || log.topics().first() != Some(&released) {
                continue;
            }
            let event = decode_raw::<WithdrawalController::ClaimReleased>(log).map_err(|e| {
                ContractError::MinedEventInvalid {
                    tx_hash,
                    reason: e.to_string(),
                }
            })?;
            if event.claimId == claim_id {
                return Ok(V1ClaimRelease {
                    tx_hash,
                    claim_id,
                    recipient: event.recipient,
                    amount: UsdcAtoms::new(event.amount),
                });
            }
        }
        Err(ContractError::MinedEventMissing {
            tx_hash,
            event: WithdrawalController::ClaimReleased::SIGNATURE,
        }
        .into())
    }

    /// Sign, send and wait for one call to the market.
    async fn send_to_market(
        &self,
        calldata: Vec<u8>,
        urgency: Urgency,
    ) -> Result<TransactionReceipt> {
        self.tx(self.market.perp(), calldata.into())
            .with_urgency(urgency)
            .send()
            .await
    }

    /// Send a fee collection and read the payout it made, which the
    /// market's `E` event states; a receipt without that event from the
    /// market is not the collection, whatever else it paid.
    async fn collect<E: SolEvent>(
        &self,
        calldata: Vec<u8>,
        urgency: Urgency,
    ) -> Result<V1Collection> {
        let receipt = self.send_to_market(calldata, urgency).await?;
        let tx_hash = receipt.transaction_hash;
        if !receipt.inner.logs().iter().any(|log| {
            log.address() == self.market.perp() && log.topic0() == Some(&E::SIGNATURE_HASH)
        }) {
            return Err(ContractError::MinedEventMissing {
                tx_hash,
                event: E::SIGNATURE,
            }
            .into());
        }
        let emitters = self.market.receipt_emitters(&receipt).await?;
        let payout = parse_collection::<E>(&receipt, emitters)?;
        Ok(V1Collection { tx_hash, payout })
    }
}

#[cfg(test)]
mod tests {
    use alloy::consensus::Transaction as ConsensusTransaction;
    use alloy::eips::BlockId;
    use alloy::primitives::{Address, B256, U256};
    use alloy::rpc::types::Log;
    use alloy::sol_types::{SolCall, SolEvent};

    use super::super::tests as taker;
    use super::{ExactMoveMakerParams, V1ClaimRelease};
    use crate::client::{PerpClient, mock, now_ms};
    use crate::contracts::IERC20;
    use crate::contracts::v1::{Perp, PerpFactory, WithdrawalController};
    use crate::errors::{ContractError, PerpCityError, ValidationError};
    use crate::events::receipt::V1Settlement;
    use crate::hft::gas::Urgency;
    use crate::history::test_support::mined_event_log;
    use crate::math::range::TickRange;
    use crate::units::{LUnits, PerpAtoms, UsdcAtoms, UsdcDelta};

    const CONTROLLER: Address = Address::repeat_byte(0xc7);
    const ALICE: Address = Address::repeat_byte(0x0a);

    /// A `v1.0.0` client whose next send is answered: the head for the
    /// pinned preflight, a gas estimate, the broadcast, then a receipt
    /// with `logs`, each given as its emitter and its event.
    fn answer_send(rpc: &mock::Rpc, client: &PerpClient, logs: Vec<Log>) {
        answer_send_at(rpc, client, logs, 0);
    }

    /// The same, for a transaction at `index` in its block.
    fn answer_send_at(rpc: &mock::Rpc, client: &PerpClient, logs: Vec<Log>, index: u64) {
        answer_identity(rpc, client);
        answer_broadcast(rpc, client, logs, index);
    }

    /// The market's identity read before a send.
    fn answer_identity(rpc: &mock::Rpc, client: &PerpClient) {
        client.chain().set_base_fee(100);
        rpc.immutables();
    }

    /// The send itself: the head, a gas estimate, the broadcast and its
    /// receipt, at `index` in its block.
    fn answer_broadcast(rpc: &mock::Rpc, client: &PerpClient, logs: Vec<Log>, index: u64) {
        rpc.block(101, taker::NOW + 2);
        rpc.quantity(600_000);
        rpc.response(&mock::SENT);
        let mut receipt = taker::receipt(client, mock::SENT, true, 123_000, logs);
        receipt.transaction_index = Some(index);
        rpc.response(&receipt);
    }

    /// With no rotations, read the controller at the receipt's block.
    fn answer_controller(rpc: &mock::Rpc, controller: Address) {
        rpc.response(&Vec::<Log>::new());
        rpc.call::<Perp::withdrawalControllerCall>(&controller);
    }

    /// A `SetWithdrawalController` to `controller` by the market, in the
    /// transaction at `index` of the receipt's block.
    fn rotation(perp: Address, controller: Address, index: u64, event: u64) -> Log {
        let mut log = log_at(perp, &Perp::SetWithdrawalController { controller }, event);
        log.transaction_index = Some(index);
        log
    }

    fn answer_later_rotation(rpc: &mock::Rpc, perp: Address) -> B256 {
        let parent = B256::with_last_byte(91);
        let mut block = mock::block(92, taker::NOW);
        block.header.hash = B256::with_last_byte(1);
        block.header.inner.parent_hash = parent;
        rpc.response(&vec![rotation(perp, Address::repeat_byte(0xdd), 3, 10)]);
        rpc.response(&block);
        parent
    }

    fn log_at(address: Address, event: &impl SolEvent, index: u64) -> Log {
        mined_event_log(event, address, 92, index, Some(taker::NOW))
    }

    /// A release goes to the controller that holds the claim, not to the
    /// market, and reports who was paid from the controller's own event.
    #[tokio::test]
    async fn a_release_is_sent_to_the_controller_and_read_from_its_event() {
        let (client, rpc) = mock::client();
        let released = WithdrawalController::ClaimReleased {
            claimId: U256::from(4),
            recipient: ALICE,
            amount: 40_000_000,
        };
        answer_identity(&rpc, &client);
        rpc.call::<WithdrawalController::perpCall>(&client.market().perp());
        answer_broadcast(&rpc, &client, vec![log_at(CONTROLLER, &released, 0)], 0);
        let release = client
            .release_claim(CONTROLLER, U256::from(4), Urgency::Normal)
            .await
            .unwrap();
        assert_eq!(
            release,
            V1ClaimRelease {
                tx_hash: rpc.sent()[0],
                claim_id: U256::from(4),
                recipient: ALICE,
                amount: UsdcAtoms::new(40_000_000),
            }
        );
        let sent = &rpc.sent_txs()[0];
        assert_eq!(sent.to(), Some(CONTROLLER));
        let call = WithdrawalController::releaseCall::abi_decode(sent.input()).unwrap();
        assert_eq!(call.claimId, U256::from(4));
        assert_eq!(
            rpc.methods()[..4],
            ["eth_call", "eth_call", "eth_call", "eth_getBlockByNumber"]
        );
        assert!(rpc.is_drained());
    }

    /// A controller of another market is refused before anything is sent;
    /// one this market replaced still serves it, by its `perp()`.
    #[tokio::test]
    async fn a_release_from_another_market_s_controller_is_refused() {
        let (client, rpc) = mock::client();
        answer_identity(&rpc, &client);
        rpc.call::<WithdrawalController::perpCall>(&Address::repeat_byte(0x99));
        let err = client
            .release_claim(CONTROLLER, U256::from(4), Urgency::Normal)
            .await
            .unwrap_err();
        assert!(matches!(
            err,
            PerpCityError::Validation(ValidationError::InvalidConfig { .. })
        ));
        assert!(rpc.sent().is_empty());
        assert!(rpc.is_drained());
    }

    /// Creator fees escrowed as a claim: the controller's event, the USDC
    /// it took, and the market's collection event.
    fn escrowed_fees(perp: Address) -> Vec<Log> {
        vec![
            log_at(
                CONTROLLER,
                &WithdrawalController::ClaimCreated {
                    claimId: U256::from(9),
                    recipient: ALICE,
                    amount: 7_000_000,
                },
                0,
            ),
            log_at(
                mock::USDC,
                &IERC20::Transfer {
                    from: perp,
                    to: CONTROLLER,
                    value: U256::from(7_000_000u64),
                },
                1,
            ),
            log_at(
                perp,
                &Perp::CreatorFeesCollected {
                    amount: U256::from(7_000_000u64),
                    recipient: ALICE,
                },
                2,
            ),
        ]
    }

    /// Collected fees leave by the payout route: here escrowed as a claim,
    /// which the result says rather than a balance check. The controller
    /// is read at the receipt's block when no rotations occurred.
    #[tokio::test]
    async fn a_fee_collection_says_whether_it_was_paid_or_escrowed() {
        let (client, rpc) = mock::client();
        let perp = client.market().perp();
        let mut logs = escrowed_fees(perp);
        logs.push(log_at(
            perp,
            &Perp::ProtocolFeesCollected {
                amount: U256::ZERO,
                recipient: ALICE,
            },
            3,
        ));
        answer_send(&rpc, &client, logs);
        answer_controller(&rpc, CONTROLLER);
        let collected = client
            .collect_creator_fees(ALICE, Urgency::Normal)
            .await
            .unwrap();
        assert_eq!(collected.payout.net(), UsdcAtoms::new(7_000_000));
        assert_eq!(collected.payout.recipient(), Some(ALICE));
        assert_eq!(
            collected.payout.settlement(),
            V1Settlement::Escrowed {
                controller: CONTROLLER,
                claim_id: U256::from(9)
            }
        );
        assert_eq!(
            rpc.call_blocks().last(),
            Some(&BlockId::hash(B256::with_last_byte(1)))
        );
        let filter = &rpc.params("eth_getLogs")[0][0];
        assert_eq!(
            filter["blockHash"],
            serde_json::json!(B256::with_last_byte(1))
        );
        assert_eq!(filter["address"], serde_json::json!(perp));
        let sent = &rpc.sent_txs()[0];
        assert_eq!(sent.to(), Some(perp));
        let call = Perp::collectCreatorFeesCall::abi_decode(sent.input()).unwrap();
        assert_eq!(call.recipient, ALICE);
        assert!(rpc.is_drained());
    }

    /// A creator collection is read only from the market's
    /// `CreatorFeesCollected`: a receipt that states another payout is
    /// missing it, and no controller is read for it.
    #[tokio::test]
    async fn a_collection_is_read_only_from_its_own_event() {
        let (client, rpc) = mock::client();
        let perp = client.market().perp();
        let mut logs = escrowed_fees(perp);
        logs[2] = log_at(
            perp,
            &Perp::ProtocolFeesCollected {
                amount: U256::from(7_000_000u64),
                recipient: ALICE,
            },
            2,
        );
        answer_send(&rpc, &client, logs);
        let error = client
            .collect_creator_fees(ALICE, Urgency::Normal)
            .await
            .unwrap_err();
        assert!(
            matches!(
                error,
                PerpCityError::Contract(ContractError::MinedEventMissing { event, .. })
                    if event == Perp::CreatorFeesCollected::SIGNATURE
            ),
            "{error:?}"
        );
        assert!(rpc.is_drained());
    }

    /// A rotation earlier in the receipt's block names the controller that
    /// served the transaction; one later in the block, which a read at the
    /// block itself would see, does not.
    #[tokio::test]
    async fn the_controller_is_the_one_in_force_when_the_transaction_ran() {
        let (client, rpc) = mock::client();
        let perp = client.market().perp();
        answer_send_at(&rpc, &client, escrowed_fees(perp), 2);
        rpc.response(&vec![
            rotation(perp, CONTROLLER, 1, 4),
            rotation(perp, Address::repeat_byte(0xdd), 3, 10),
            rotation(perp, Address::repeat_byte(0xee), 1, 3),
        ]);
        let collected = client
            .collect_creator_fees(ALICE, Urgency::Normal)
            .await
            .unwrap();
        assert!(matches!(
            collected.payout.settlement(),
            V1Settlement::Escrowed {
                controller: CONTROLLER,
                ..
            }
        ));
        assert!(rpc.is_drained());
    }

    #[tokio::test]
    async fn a_later_rotation_uses_the_receipt_blocks_parent_hash() {
        let (client, rpc) = mock::client();
        let perp = client.market().perp();
        answer_send_at(&rpc, &client, escrowed_fees(perp), 2);
        let parent = answer_later_rotation(&rpc, perp);
        rpc.call::<Perp::withdrawalControllerCall>(&CONTROLLER);

        let collected = client
            .collect_creator_fees(ALICE, Urgency::Normal)
            .await
            .unwrap();
        assert!(matches!(
            collected.payout.settlement(),
            V1Settlement::Escrowed {
                controller: CONTROLLER,
                ..
            }
        ));
        assert_eq!(rpc.call_blocks().last(), Some(&BlockId::hash(parent)));
        assert!(rpc.is_drained());
    }

    #[tokio::test]
    async fn creation_and_later_rotation_in_one_block_use_the_initial_controller() {
        let (client, rpc) = mock::client();
        let perp = client.market().perp();
        answer_send_at(&rpc, &client, escrowed_fees(perp), 2);
        let parent = answer_later_rotation(&rpc, perp);
        rpc.raw(&[]);
        let creation = log_at(
            client.chain().deployments().v1_perp_factory,
            &PerpFactory::PerpCreated {
                perp,
                poolId: B256::ZERO,
                modules: mock::modules(),
                initialIndex: U256::ZERO,
                emaWindow: Default::default(),
                latency: 0,
                protocolFee: U256::ZERO,
                sqrtPriceX96: Default::default(),
                tick: Default::default(),
                owner: ALICE,
            },
            2,
        );
        let initialized = WithdrawalController::ControllerInitialized {
            perp,
            capacity: 0,
            refillPerSecond: 0,
            challengeWindow: Default::default(),
        };
        let mut unrelated = log_at(Address::repeat_byte(0xdd), &initialized, 3);
        unrelated.transaction_index = Some(1);
        rpc.response(&vec![
            unrelated,
            creation,
            log_at(CONTROLLER, &initialized, 1),
        ]);

        let collected = client
            .collect_creator_fees(ALICE, Urgency::Normal)
            .await
            .unwrap();
        assert!(matches!(
            collected.payout.settlement(),
            V1Settlement::Escrowed {
                controller: CONTROLLER,
                ..
            }
        ));
        assert_eq!(rpc.call_blocks().last(), Some(&BlockId::hash(parent)));
        assert!(rpc.is_drained());
    }

    /// A claim at a controller the market did not route through is not a
    /// direct payment: its USDC went to that controller, which the receipt
    /// cannot explain, so the result is final rather than `Direct`.
    #[tokio::test]
    async fn a_claim_at_a_controller_the_market_did_not_name_is_invalid() {
        let (client, rpc) = mock::client();
        answer_send(&rpc, &client, escrowed_fees(client.market().perp()));
        answer_controller(&rpc, Address::repeat_byte(0xee));
        let error = client
            .collect_creator_fees(ALICE, Urgency::Normal)
            .await
            .unwrap_err();
        assert!(matches!(
            error,
            PerpCityError::Contract(ContractError::MinedEventInvalid { .. })
        ));
        assert!(!error.is_transient());
        assert!(rpc.is_drained());
    }

    /// The collection mined, so a controller read that fails after it is
    /// not transient: a retry must not send the collection again. The
    /// read's own failure is kept, transient here, and reading the receipt
    /// again succeeds.
    #[tokio::test]
    async fn a_failed_controller_read_after_mining_keeps_its_cause() {
        let (client, rpc) = mock::client();
        let logs = escrowed_fees(client.market().perp());
        let receipt = taker::receipt(&client, mock::SENT, true, 123_000, logs.clone());
        answer_send(&rpc, &client, logs);
        rpc.fails("connection reset");
        let error = client
            .collect_creator_fees(ALICE, Urgency::Normal)
            .await
            .unwrap_err();
        let PerpCityError::Contract(ContractError::MinedControllerUnread { tx_hash, source }) =
            &error
        else {
            panic!("{error:?}");
        };
        assert_eq!(*tx_hash, rpc.sent()[0]);
        assert!(source.is_transient());
        assert!(!error.is_transient());
        assert_eq!(error.tx_hash(), Some(*tx_hash));
        assert!(rpc.is_drained());

        answer_controller(&rpc, CONTROLLER);
        let emitters = client.market().receipt_emitters(&receipt).await.unwrap();
        assert_eq!(emitters.controller, Some(CONTROLLER));
        assert!(rpc.is_drained());
    }

    #[tokio::test]
    async fn a_permanent_log_refusal_after_mining_retains_the_hash_and_cause() {
        let (client, rpc) = mock::client();
        answer_send(&rpc, &client, escrowed_fees(client.market().perp()));
        rpc.node_error(-32_601, "eth_getLogs unsupported");
        let error = client
            .collect_creator_fees(ALICE, Urgency::Normal)
            .await
            .unwrap_err();
        let PerpCityError::Contract(ContractError::MinedControllerUnread { tx_hash, source }) =
            &error
        else {
            panic!("{error:?}")
        };
        assert_eq!(error.tx_hash(), Some(*tx_hash));
        assert!(matches!(
            source.as_ref(),
            PerpCityError::Contract(ContractError::LogsRejected { .. })
        ));
        assert!(!source.is_transient());
        assert!(!error.is_transient());
        assert!(rpc.is_drained());
    }

    #[tokio::test]
    async fn a_rotation_in_the_collection_transaction_uses_its_entry_state() {
        let (client, rpc) = mock::client();
        let perp = client.market().perp();
        let rotation = rotation(perp, CONTROLLER, 2, 0);
        let mut logs = vec![rotation.clone()];
        logs.extend(escrowed_fees(perp));
        answer_send_at(&rpc, &client, logs, 2);
        rpc.response(&vec![rotation]);
        rpc.block(92, taker::NOW);
        rpc.call::<Perp::withdrawalControllerCall>(&Address::ZERO);
        let collection = client
            .collect_creator_fees(ALICE, Urgency::Normal)
            .await
            .unwrap();
        assert!(matches!(
            collection.payout.settlement(),
            V1Settlement::Escrowed {
                controller: CONTROLLER,
                ..
            }
        ));
        assert!(rpc.is_drained());
    }

    /// A move carries the new range, both pairs of limits, the margin
    /// change and a deadline after now, and returns the market's
    /// `MakerMoved` with the withdrawal it paid.
    #[tokio::test]
    async fn a_move_carries_its_limits_and_reports_the_withdrawal() {
        let (client, rpc) = mock::client();
        let perp = client.market().perp();
        let params = ExactMoveMakerParams {
            pos_id: U256::from(3),
            range: TickRange::new(38_400, 39_840).unwrap(),
            liquidity: LUnits::new(150_000_000),
            remove_amt0_min: PerpAtoms::new(1),
            remove_amt1_min: UsdcAtoms::new(2),
            add_amt0_max: PerpAtoms::new(3),
            add_amt1_max: UsdcAtoms::new(4),
            margin_delta: UsdcDelta::new(-5_000_000),
        };
        let zero = ExactMoveMakerParams {
            liquidity: LUnits::new(0),
            ..params
        };
        assert!(matches!(
            client.move_maker(&zero, Urgency::Normal).await,
            Err(PerpCityError::Validation(
                ValidationError::InvalidAmount { .. }
            ))
        ));
        assert!(rpc.methods().is_empty());
        let moved = Perp::MakerMoved {
            posId: U256::from(3),
            owner: client.address(),
            oldTickLower: mock_tick(38_700),
            oldTickUpper: mock_tick(39_540),
            newTickLower: mock_tick(38_400),
            newTickUpper: mock_tick(39_840),
            oldLiquidity: 335_000_000,
            newLiquidity: 150_000_000,
            marginDelta: -5_000_000,
            funding: Default::default(),
            lpFees: U256::ZERO,
        };
        let logs = vec![
            log_at(
                mock::USDC,
                &IERC20::Transfer {
                    from: perp,
                    to: client.address(),
                    value: U256::from(5_000_000u64),
                },
                0,
            ),
            log_at(
                perp,
                &Perp::MarginTransferred {
                    marginDelta: -5_000_000,
                    totalMargin: 95_000_000,
                },
                1,
            ),
            log_at(perp, &moved, 2),
        ];
        answer_send(&rpc, &client, logs);
        answer_controller(&rpc, Address::ZERO);
        let before = now_ms() / 1_000;
        let result = client.move_maker(&params, Urgency::Normal).await.unwrap();
        assert_eq!(result.pos_id, U256::from(3));
        assert_eq!(result.event.newLiquidity, 150_000_000);
        assert_eq!(result.payouts.len(), 1);
        assert_eq!(result.payouts[0].net(), UsdcAtoms::new(5_000_000));
        assert_eq!(result.payouts[0].settlement(), V1Settlement::Direct);
        assert_eq!(result.payouts[0].recipient(), Some(client.address()));

        let call = Perp::moveMakerCall::abi_decode(rpc.sent_txs()[0].input())
            .unwrap()
            .params;
        assert_eq!(call.posId, U256::from(3));
        assert_eq!(
            (call.tickLower, call.tickUpper),
            (mock_tick(38_400), mock_tick(39_840))
        );
        assert_eq!(call.liquidity, 150_000_000);
        assert_eq!(
            (
                call.removeAmt0Min,
                call.removeAmt1Min,
                call.addAmt0Max,
                call.addAmt1Max
            ),
            (U256::from(1), U256::from(2), U256::from(3), U256::from(4))
        );
        assert_eq!(call.marginDelta, -5_000_000);
        assert!(call.deadline >= before + super::super::V1_TRADE_DEADLINE.as_secs());
        assert!(rpc.is_drained());
    }

    fn mock_tick(tick: i32) -> alloy::primitives::Signed<24, 1> {
        alloy::primitives::Signed::<24, 1>::try_from(tick).unwrap()
    }
}
