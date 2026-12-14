//! `v1.0.0` maker writes: open, adjust and close with a deadline, each
//! returning the receipt's parsed event. The send preflight checks removals
//! against the contract's close depth and margin rules.

use alloy::primitives::{Address, B256, Bytes, U256};
use alloy::rpc::types::TransactionReceipt;
use alloy::sol_types::SolCall;

use crate::contracts::v1::{AdjustMakerParams, OpenMakerParams, Perp};
use crate::errors::{ContractError, PerpCityError, Result, TransactionError};
use crate::events::receipt::{
    MakerExit, V1Emitters, V1TradeResult, parse_maker_exit, parse_v1_receipt_for,
};
use crate::hft::gas::Urgency;
use crate::units::{LUnits, PerpAtoms, UsdcAtoms, UsdcDelta};

use super::super::market::PositionRole;
use super::super::trades::{ExactAdjustMakerParams, ExactOpenMakerParams, check_opening_margin};
use super::super::{PerpClient, i32_to_i24, now_ms};
use super::{StuckCall, deadline_after, renewed_deadline};

/// What a `v1.0.0` maker adjustment mined as: the band still holding
/// liquidity, or the exit that removing all of it makes.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum V1MakerAdjustment {
    /// The band still holds liquidity.
    Adjusted(V1TradeResult<Perp::MakerAdjusted>),
    /// All liquidity removed: closed, or converted to a taker.
    Exit(MakerExit),
}

/// The mined outcome of a maker trade submitted for replacement.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum V1MakerReplacement {
    /// A new maker.
    Opened(V1TradeResult<Perp::MakerOpened>),
    /// An adjustment, close, or conversion to a taker.
    Adjustment(V1MakerAdjustment),
}

fn replacement_calldata(input: &[u8], now_secs: u64) -> Option<(StuckCall, Option<Bytes>)> {
    match input.get(..4)?.try_into().ok()? {
        Perp::openMakerCall::SELECTOR => {
            let mut call = Perp::openMakerCall::abi_decode(input).ok()?;
            let kind = StuckCall::Open {
                holder: call.params.holder,
            };
            let calldata = renewed_deadline(call.params.deadline, now_secs).map(|deadline| {
                call.params.deadline = deadline;
                call.abi_encode().into()
            });
            Some((kind, calldata))
        }
        Perp::adjustMakerCall::SELECTOR => {
            let mut call = Perp::adjustMakerCall::abi_decode(input).ok()?;
            let kind = StuckCall::Adjust {
                pos_id: call.params.posId,
            };
            let calldata = renewed_deadline(call.params.deadline, now_secs).map(|deadline| {
                call.params.deadline = deadline;
                call.abi_encode().into()
            });
            Some((kind, calldata))
        }
        _ => None,
    }
}

/// `openMaker` for `holder`.
fn open_call(holder: Address, params: &ExactOpenMakerParams, deadline: u64) -> Perp::openMakerCall {
    Perp::openMakerCall {
        params: OpenMakerParams {
            holder,
            margin: params.margin.atoms(),
            tickLower: i32_to_i24(params.range.lower()),
            tickUpper: i32_to_i24(params.range.upper()),
            liquidity: params.liquidity.units(),
            maxAmt0In: U256::from(params.max_amt0_in.atoms()),
            maxAmt1In: U256::from(params.max_amt1_in.atoms()),
            deadline,
        },
    }
}

/// `adjustMaker`.
fn adjust_call(params: &ExactAdjustMakerParams, deadline: u64) -> Perp::adjustMakerCall {
    Perp::adjustMakerCall {
        params: AdjustMakerParams {
            posId: params.pos_id,
            marginDelta: params.margin_delta.atoms(),
            liquidityDelta: params.liquidity_delta.units(),
            amt0Limit: U256::from(params.amt0_limit.atoms()),
            amt1Limit: U256::from(params.amt1_limit.atoms()),
            deadline,
        },
    }
}

impl PerpClient {
    /// Open a maker owned by `holder`, with a deadline
    /// [`V1_TRADE_DEADLINE`](super::V1_TRADE_DEADLINE) after now. This
    /// client pays the margin; only `holder` can adjust or close the
    /// position.
    ///
    /// Returns the receipt's `MakerOpened` for `holder` and the new id;
    /// the event reports no margin.
    ///
    /// # Errors
    ///
    /// [`crate::ValidationError::InvalidMargin`] below the opening minimum;
    /// the send's errors, with the contract's revert decoded at the
    /// preflight (`TvlCapExceeded`, `MaxAmtExceeded`, `ZeroAddress` for a
    /// zero `holder`, ...); [`ContractError::MinedEventMissing`] or
    /// [`ContractError::MinedEventInvalid`] for a mined receipt without a
    /// readable event, and [`ContractError::MinedControllerUnread`] when
    /// its payouts' controller cannot be read: the trade mined, so do not
    /// send it again.
    pub async fn open_maker(
        &self,
        holder: Address,
        params: &ExactOpenMakerParams,
        urgency: Urgency,
    ) -> Result<V1TradeResult<Perp::MakerOpened>> {
        self.served().await?;
        check_opening_margin(params.margin)?;
        let call = open_call(holder, params, deadline_after(now_ms() / 1_000));
        tracing::debug!(
            %holder,
            margin_atoms = params.margin.atoms(),
            tick_lower = params.range.lower(),
            tick_upper = params.range.upper(),
            liquidity = params.liquidity.units(),
            deadline = call.params.deadline,
            ?urgency,
            "opening v1 maker position"
        );
        let receipt = self
            .tx(self.market.perp(), call.abi_encode().into())
            .with_urgency(urgency)
            .send()
            .await?;
        let emitters = self.market.receipt_emitters(&receipt).await?;
        parse_v1_receipt_for(&receipt, emitters, None, Some(holder))
    }

    /// Adjust a maker, with a deadline
    /// [`V1_TRADE_DEADLINE`](super::V1_TRADE_DEADLINE) after now.
    ///
    /// Removing all of the band's liquidity exits the position:
    /// [`V1MakerAdjustment::Exit`].
    /// See [`Self::close_maker`] for how to identify a last-maker removal.
    ///
    /// # Errors
    ///
    /// The send's errors, including Uniswap V4's
    /// [`SafeCastOverflow`](crate::contracts::IPoolManagerState::SafeCastOverflow)
    /// when a removal exceeds the position's liquidity at preflight.
    pub async fn adjust_maker(
        &self,
        params: &ExactAdjustMakerParams,
        urgency: Urgency,
    ) -> Result<V1MakerAdjustment> {
        self.served().await?;
        let call = adjust_call(params, deadline_after(now_ms() / 1_000));
        let receipt = self.send_adjust_maker(&call, urgency).await?;
        maker_adjustment(
            &receipt,
            self.market.receipt_emitters(&receipt).await?,
            params.pos_id,
        )
    }

    /// Close a maker: all of its liquidity, read now,
    /// removed with no amount minimums (a market close; for minimums, call
    /// [`Self::adjust_maker`]).
    ///
    /// The send preflight checks the removal against the current close
    /// depth, margin and health rules.
    ///
    /// For removal planning, compare the amount to remove with
    /// [`StateAt::maker_liquidity`](crate::StateAt::maker_liquidity) at the
    /// same block as the band read. A removal of that total clears both
    /// depths. See [`MarketCapacity::fits_maker_removal`](crate::MarketCapacity::fits_maker_removal)
    /// for the depth check. The contract's close-depth reverts carry only
    /// the side.
    ///
    /// # Errors
    ///
    /// An id without maker liquidity returns [`ContractError::PositionNotFound`].
    /// The send errors are those of [`Self::adjust_maker`], including
    /// `SafeCastOverflow` if the band shrinks between sizing and preflight.
    /// A close that mines as an adjustment because the band gained liquidity
    /// after sizing returns transient [`TransactionError::MakerNotClosed`].
    pub async fn close_maker(&self, pos_id: U256, urgency: Urgency) -> Result<MakerExit> {
        self.served().await?;
        let liquidity = self
            .market
            .position_size(PositionRole::Maker, pos_id)
            .await?;
        let params = ExactAdjustMakerParams {
            pos_id,
            margin_delta: UsdcDelta::ZERO,
            liquidity_delta: LUnits::new(liquidity).negated()?,
            amt0_limit: PerpAtoms::ZERO,
            amt1_limit: UsdcAtoms::ZERO,
        };
        let call = adjust_call(&params, deadline_after(now_ms() / 1_000));
        let receipt = self.send_adjust_maker(&call, urgency).await?;
        match maker_adjustment(
            &receipt,
            self.market.receipt_emitters(&receipt).await?,
            pos_id,
        )? {
            V1MakerAdjustment::Exit(exit) => Ok(exit),
            V1MakerAdjustment::Adjusted(adjusted) => Err(TransactionError::MakerNotClosed {
                tx_hash: adjusted.tx_hash,
                pos_id,
            }
            .into()),
        }
    }

    /// Replace a pending [`Self::open_maker`], [`Self::adjust_maker`] or
    /// [`Self::close_maker`] at the same nonce with a new deadline and
    /// higher fees. If the original mines first, returns its parsed
    /// outcome. See [`Self::replace_taker`] for the send and receipt
    /// rules. A pending move or backstop is not replaced: poll its hash
    /// with [`Self::poll_receipt`].
    ///
    /// # Errors
    ///
    /// As [`Self::replace_taker`], for maker calls: any other call is
    /// `UnsupportedCall`, and the original may still land.
    pub async fn replace_maker(&self, stuck: B256, urgency: Urgency) -> Result<V1MakerReplacement> {
        let (call, receipt) = self
            .replace_trade(stuck, urgency, replacement_calldata)
            .await?;
        let emitters = self.market.receipt_emitters(&receipt).await?;
        match call {
            StuckCall::Open { holder } => {
                parse_v1_receipt_for(&receipt, emitters, None, Some(holder))
                    .map(V1MakerReplacement::Opened)
            }
            StuckCall::Adjust { pos_id } => {
                maker_adjustment(&receipt, emitters, pos_id).map(V1MakerReplacement::Adjustment)
            }
        }
    }

    /// Sign, send and wait for one `adjustMaker`.
    async fn send_adjust_maker(
        &self,
        call: &Perp::adjustMakerCall,
        urgency: Urgency,
    ) -> Result<TransactionReceipt> {
        tracing::debug!(
            pos_id = %call.params.posId,
            margin_delta_atoms = call.params.marginDelta,
            liquidity_delta = call.params.liquidityDelta,
            deadline = call.params.deadline,
            ?urgency,
            "adjusting v1 maker position"
        );
        self.tx(self.market.perp(), call.abi_encode().into())
            .with_urgency(urgency)
            .send()
            .await
    }
}

/// The adjustment `receipt` mined for `pos_id` on the market.
fn maker_adjustment(
    receipt: &TransactionReceipt,
    emitters: V1Emitters,
    pos_id: U256,
) -> Result<V1MakerAdjustment> {
    match parse_v1_receipt_for::<Perp::MakerAdjusted>(receipt, emitters, Some(pos_id), None) {
        Ok(adjusted) => Ok(V1MakerAdjustment::Adjusted(adjusted)),
        Err(PerpCityError::Contract(ContractError::MinedEventMissing { tx_hash, .. })) => {
            match parse_maker_exit(receipt, emitters, pos_id, None) {
                Ok(exit) => Ok(V1MakerAdjustment::Exit(exit)),
                Err(PerpCityError::Contract(ContractError::MinedEventMissing { .. })) => {
                    Err(ContractError::MinedEventMissing {
                        tx_hash,
                        event: "MakerAdjusted, MakerClosed or MakerConverted",
                    }
                    .into())
                }
                Err(error) => Err(error),
            }
        }
        Err(error) => Err(error),
    }
}

#[cfg(test)]
mod tests {
    use super::super::tests as taker;
    use super::*;
    use crate::client::mock;
    use crate::contracts::v1::MakerFunding;
    use crate::errors::NotReplaceableReason;
    use crate::errors::decode::revert_class;
    use crate::math::range::TickRange;
    use crate::units::LDelta;

    use alloy::consensus::Transaction as _;
    use alloy::consensus::transaction::Recovered;
    use alloy::eips::BlockId;
    use alloy::network::TransactionBuilder as _;
    use alloy::primitives::I256;
    use alloy::sol_types::SolError;

    fn open() -> ExactOpenMakerParams {
        ExactOpenMakerParams {
            margin: UsdcAtoms::new(100_000_000),
            range: TickRange::new(38_700, 39_540).unwrap(),
            liquidity: LUnits::new(335_000_000),
            max_amt0_in: PerpAtoms::new(979_407),
            max_amt1_in: UsdcAtoms::new(49_477_350),
        }
    }

    fn adjust() -> ExactAdjustMakerParams {
        ExactAdjustMakerParams {
            pos_id: U256::ONE,
            margin_delta: UsdcDelta::new(-5_000_000),
            liquidity_delta: LDelta::new(-50_000_000),
            amt0_limit: PerpAtoms::new(100),
            amt1_limit: UsdcAtoms::new(1_000),
        }
    }

    fn answer_close_size(rpc: &mock::Rpc) {
        rpc.immutables();
        rpc.call::<Perp::makerDetailsCall>(&mock::maker(38_700, 39_540, 335_000_000));
    }

    fn removal_call(calldata: &Bytes) -> AdjustMakerParams {
        Perp::adjustMakerCall::abi_decode(calldata).unwrap().params
    }

    #[tokio::test(start_paused = true)]
    async fn a_close_capacity_revert_surfaces_from_preflight() {
        let (client, rpc) = mock::client();
        client.chain().set_base_fee(100);
        client.gas_limit_cache.lock().unwrap().put(
            Perp::adjustMakerCall::SELECTOR,
            750_000,
            now_ms(),
        );
        answer_close_size(&rpc);
        let head = rpc.block(101, 1_795_141_002);
        rpc.reverts(&Perp::LongCloseCapacityExceeded::SELECTOR);
        rpc.reverts(&Perp::LongCloseCapacityExceeded::SELECTOR);
        let error = client
            .close_maker(U256::ONE, Urgency::Normal)
            .await
            .unwrap_err();
        assert!(
            matches!(&error, PerpCityError::Transaction(inner)
            if inner.is_revert::<Perp::LongCloseCapacityExceeded>()),
            "{error}"
        );
        assert_eq!(rpc.call_blocks().pop(), Some(BlockId::hash(head)));
        assert_eq!(
            removal_call(&rpc.calls().pop().unwrap()).liquidityDelta,
            -335_000_000
        );
        assert!(rpc.sent().is_empty());
        assert!(rpc.is_drained());
    }

    fn adjusted_receipt(client: &PerpClient, hash: B256, liquidity: u128) -> TransactionReceipt {
        let event = Perp::MakerAdjusted {
            posId: U256::ONE,
            owner: client.address(),
            marginDelta: 0,
            liquidityDelta: -335_000_000,
            funding: I256::ZERO,
            lpFees: U256::ZERO,
            delta: I256::ZERO,
            margin: 100_000_000,
            liquidity,
            lastCumlFundingX96: I256::ZERO,
            lastCumlFunding: MakerFunding {
                belowX96: I256::ZERO,
                withinInventoryX192: I256::ZERO,
            },
        };
        taker::mined_trade_receipt(client, hash, &event)
    }

    /// A close that mined as an adjustment, the band having gained
    /// liquidity after the read, is the transient `MakerNotClosed` with
    /// its hash. Its cached limit's preflight runs without the buffer.
    #[tokio::test(start_paused = true)]
    async fn a_close_that_mines_as_an_adjustment_is_not_closed() {
        let (client, rpc) = mock::client();
        client.chain().set_base_fee(100);
        client.gas_limit_cache.lock().unwrap().put(
            Perp::adjustMakerCall::SELECTOR,
            750_000,
            now_ms(),
        );
        answer_close_size(&rpc);
        let head = rpc.block(101, 1_795_141_002);
        rpc.response(&Bytes::new());
        rpc.response(&mock::SENT);
        rpc.response(&adjusted_receipt(&client, mock::SENT, 20_000_000));
        let err = client
            .close_maker(U256::ONE, Urgency::Normal)
            .await
            .unwrap_err();
        let hash = rpc.sent()[0];
        assert!(
            matches!(err, PerpCityError::Transaction(TransactionError::MakerNotClosed {
                tx_hash, pos_id,
            }) if tx_hash == hash && pos_id == U256::ONE),
            "{err}"
        );
        assert!(err.is_transient());
        assert_eq!(err.tx_hash(), Some(hash));
        assert_eq!(err.hash_to_replace(), None, "it mined");
        let preflight = rpc.calls().pop().unwrap();
        assert_eq!(removal_call(&preflight).liquidityDelta, -335_000_000);
        assert_eq!(rpc.call_blocks().pop(), Some(BlockId::hash(head)));
        assert_eq!(rpc.call_gas().pop(), Some(Some(750_000)));
        let sent = rpc.sent_txs();
        assert_eq!(sent.len(), 1);
        assert_eq!(sent[0].gas_limit(), 900_000, "the cached limit is sent");
        assert_eq!(sent[0].input(), &preflight);
        assert!(rpc.is_drained());
    }

    #[tokio::test(start_paused = true)]
    async fn an_exact_removal_sends_the_requested_amount_without_sizing_reads() {
        let (client, rpc) = mock::client();
        client.chain().set_base_fee(100);
        rpc.immutables();
        rpc.block(101, 1_795_141_002);
        rpc.quantity(400_000);
        rpc.response(&mock::SENT);
        rpc.response(&adjusted_receipt(&client, mock::SENT, 285_000_000));
        let adjustment = client
            .adjust_maker(&adjust(), Urgency::Normal)
            .await
            .unwrap();
        assert!(matches!(adjustment, V1MakerAdjustment::Adjusted(_)));
        let sent = rpc.sent_txs();
        let call = removal_call(sent[0].input());
        assert_eq!(call.liquidityDelta, -50_000_000);
        assert_eq!(
            (call.amt0Limit, call.amt1Limit),
            (U256::from(100), U256::from(1_000))
        );
        assert_eq!(
            rpc.methods(),
            [
                "eth_call",
                "eth_call",
                "eth_getBlockByNumber",
                "eth_estimateGas",
                "eth_sendRawTransaction",
                "eth_getTransactionReceipt",
            ]
        );
        assert!(rpc.is_drained());
    }

    #[test]
    fn maker_calls_encode_limits_and_deadline() {
        let holder = Address::repeat_byte(1);
        let deadline = deadline_after(1_795_141_000);
        let open = open_call(holder, &open(), deadline).abi_encode();
        assert_eq!(&open[..4], &[0xdb, 0xf6, 0x6c, 0xd6]);
        let open = Perp::openMakerCall::abi_decode(&open).unwrap().params;
        assert_eq!(open.holder, holder);
        assert_eq!(open.margin, 100_000_000);
        assert_eq!(open.tickLower.as_i32(), 38_700);
        assert_eq!(open.tickUpper.as_i32(), 39_540);
        assert_eq!(open.liquidity, 335_000_000);
        assert_eq!(open.maxAmt0In, U256::from(979_407u64));
        assert_eq!(open.maxAmt1In, U256::from(49_477_350u64));
        assert_eq!(open.deadline, 1_795_141_600);

        let adjust = adjust_call(&adjust(), deadline).abi_encode();
        assert_eq!(&adjust[..4], &[0x7b, 0xd0, 0x8a, 0x1a]);
        let adjust = Perp::adjustMakerCall::abi_decode(&adjust).unwrap().params;
        assert_eq!(adjust.posId, U256::ONE);
        assert_eq!(adjust.marginDelta, -5_000_000);
        assert_eq!(adjust.liquidityDelta, -50_000_000);
        assert_eq!(adjust.amt0Limit, U256::from(100u64));
        assert_eq!(adjust.amt1Limit, U256::from(1_000u64));
        assert_eq!(adjust.deadline, 1_795_141_600);
    }

    #[test]
    fn replacing_a_maker_write_changes_only_the_deadline() {
        let holder = Address::repeat_byte(1);
        let open = open_call(holder, &open(), 1_000);
        let (kind, bytes) = replacement_calldata(&open.abi_encode(), 1_000).unwrap();
        assert_eq!(kind, StuckCall::Open { holder });
        let mut expected = open;
        expected.params.deadline = 1_600;
        assert_eq!(bytes.unwrap().as_ref(), expected.abi_encode());

        let adjust = adjust_call(&adjust(), 1_600);
        let (kind, bytes) = replacement_calldata(&adjust.abi_encode(), 1_000).unwrap();
        assert_eq!(kind, StuckCall::Adjust { pos_id: U256::ONE });
        let mut expected = adjust;
        expected.params.deadline = 1_601;
        assert_eq!(bytes.unwrap().as_ref(), expected.abi_encode());
        expected.params.deadline = u64::MAX;
        assert_eq!(
            replacement_calldata(&expected.abi_encode(), 1_000),
            Some((kind, None))
        );
    }

    fn stuck_removal(deadline: u64) -> Vec<u8> {
        adjust_call(&adjust(), deadline).abi_encode()
    }

    /// A maker removal's preflight revert keeps the original's hash and
    /// nonce and the revert's selector and class.
    #[tokio::test]
    async fn a_maker_preflight_revert_keeps_its_class_and_the_original() {
        let (client, rpc) = mock::client();
        client.chain().set_base_fee(100);
        let (hash, tx) = taker::pending_trade(&client, stuck_removal(taker::NOW + 600)).await;
        rpc.immutables();
        rpc.response(&tx);
        rpc.block(taker::HEAD, taker::NOW);
        rpc.reverts(&Perp::ShortCloseCapacityExceeded::SELECTOR);
        rpc.reverts(&Perp::ShortCloseCapacityExceeded::SELECTOR);
        taker::nothing_settled(&rpc, taker::STUCK_NONCE, 1);
        let err = client
            .replace_maker(hash, Urgency::Normal)
            .await
            .unwrap_err();
        assert!(
            matches!(&err, PerpCityError::Transaction(TransactionError::ReplacementUnconfirmed {
                original, nonce: Some(taker::STUCK_NONCE), replacement: None, refused: false,
                source: Some(source),
            }) if *original == hash && source.is_simulation_revert()),
            "{err}"
        );
        assert_eq!(err.hash_to_replace(), Some(hash));
        let class = revert_class(Perp::ShortCloseCapacityExceeded::SELECTOR);
        assert_eq!(err.revert_class(), Some(class));
        assert_eq!(err.is_transient(), class.is_transient());
        assert!(err.is_unconfirmed());
        let PerpCityError::Transaction(inner) = &err else {
            unreachable!()
        };
        assert!(inner.is_revert::<Perp::ShortCloseCapacityExceeded>());
        assert!(rpc.is_drained());
    }

    /// A maker write's look-up answer is checked as a taker trade's: one
    /// signed by another key with the client's address as `from` is
    /// `WrongSender`, and one of the client's that hashes to another hash
    /// is `UnknownToNode`. Nothing is signed or sent after either.
    #[tokio::test]
    async fn a_maker_lookup_answer_is_checked_against_the_signature_and_the_hash() {
        let (client, _) = mock::client();
        let forged = taker::trade_request(&client, stuck_removal(taker::NOW + 600));
        let (forged_hash, forged) =
            taker::as_seen(&client, forged, taker::other_signer().address(), None).await;
        let mut forged = forged;
        forged.inner = Recovered::new_unchecked(forged.inner.into_inner(), client.address());
        let (_, own) = taker::pending_trade(&client, stuck_removal(taker::NOW + 600)).await;
        for (asked, answer, expected) in [
            (forged_hash, forged, NotReplaceableReason::WrongSender),
            (STUCK, own, NotReplaceableReason::UnknownToNode),
        ] {
            let (client, rpc) = mock::client();
            client.chain().set_base_fee(100);
            rpc.immutables();
            rpc.response(&answer);
            let err = client
                .replace_maker(asked, Urgency::Normal)
                .await
                .unwrap_err();
            assert_eq!(taker::refusal(&err), expected, "{err}");
            assert_eq!(err.tx_hash(), Some(asked));
            assert_eq!(err.hash_to_replace(), None);
            assert!(rpc.sent().is_empty(), "{expected}: nothing signed or sent");
            assert!(rpc.is_drained(), "{expected}: nothing after the look-up");
        }
    }

    /// The node failing the look-up leaves the original pending: its hash,
    /// unconfirmed and transient.
    #[tokio::test]
    async fn a_failed_maker_lookup_keeps_the_original() {
        let (client, rpc) = mock::client();
        let hash = B256::repeat_byte(0x5b);
        rpc.immutables();
        rpc.fails("upstream timeout");
        let err = client
            .replace_maker(hash, Urgency::Normal)
            .await
            .unwrap_err();
        assert!(
            matches!(err, PerpCityError::Transaction(TransactionError::ReplacementUnconfirmed {
                original, nonce: None, replacement: None, refused: false, source: Some(_),
            }) if original == hash),
            "{err}"
        );
        assert_eq!(err.hash_to_replace(), Some(hash));
        assert!(err.is_transient() && err.is_unconfirmed());
        assert_eq!(err.tx_hash(), Some(hash));
        assert!(rpc.is_drained());
    }

    /// A pending EIP-7702 maker write is not signed again; nothing follows
    /// the look-up.
    #[tokio::test]
    async fn a_pending_type_4_maker_write_is_refused() {
        let (client, rpc) = mock::client();
        client.chain().set_base_fee(100);
        let mut request = taker::trade_request(&client, stuck_removal(taker::NOW + 600));
        request.authorization_list = Some(Vec::new());
        let (hash, tx) = taker::as_seen(&client, request, client.address(), None).await;
        rpc.immutables();
        rpc.response(&tx);
        let err = client
            .replace_maker(hash, Urgency::Normal)
            .await
            .unwrap_err();
        assert_eq!(
            taker::refusal(&err),
            NotReplaceableReason::NotEip1559 { tx_type: 4 }
        );
        assert!(err.is_unconfirmed() && !err.is_transient());
        assert!(rpc.is_drained());
    }

    /// A maker write signed for another chain, or one that carried value,
    /// is refused before anything is preflighted, signed or sent, as a
    /// taker trade is: the call is not signed again on this chain, and the
    /// replacement carries no value.
    #[tokio::test]
    async fn a_maker_write_for_another_chain_or_with_value_is_refused() {
        let (client, _) = mock::client();
        let chain = client.chain().chain_id();
        let input = || stuck_removal(taker::NOW + 600);
        for (request, expected) in [
            (
                taker::trade_request(&client, input()).with_chain_id(chain + 1),
                NotReplaceableReason::OtherChain {
                    chain_id: Some(chain + 1),
                },
            ),
            (
                taker::trade_request(&client, input()).with_value(U256::from(1)),
                NotReplaceableReason::UnsupportedCall,
            ),
            (
                taker::trade_request(
                    &client,
                    open_call(client.address(), &open(), taker::NOW + 600).abi_encode(),
                )
                .with_value(U256::from(1)),
                NotReplaceableReason::UnsupportedCall,
            ),
        ] {
            let (client, rpc) = mock::client();
            client.chain().set_base_fee(100);
            let (hash, tx) = taker::as_seen(&client, request, client.address(), None).await;
            rpc.immutables();
            rpc.response(&tx);
            let err = client
                .replace_maker(hash, Urgency::Normal)
                .await
                .unwrap_err();
            assert_eq!(taker::refusal(&err), expected, "{err}");
            assert_eq!(err.tx_hash(), Some(hash));
            assert!(err.is_unconfirmed() && !err.is_transient());
            assert!(rpc.sent().is_empty(), "{expected}: nothing signed or sent");
            assert!(rpc.is_drained(), "{expected}: nothing after the look-up");
        }
    }

    /// A maker replacement is preflighted at the stuck limit in the block
    /// after the head, where it accrues as the mined replacement does. A
    /// revert at that limit that passes without the cap is a limit too
    /// low; that, a failed head read and a refusal of the block overrides
    /// twice (the preflight never runs without them) are checked against
    /// the original's receipt, and nothing is signed.
    #[tokio::test]
    async fn a_maker_replacement_preflights_the_stuck_limit_in_the_next_block() {
        let (client, rpc) = mock::client();
        client.chain().set_base_fee(100);
        let (hash, tx) = taker::pending_trade(&client, stuck_removal(taker::NOW + 600)).await;
        rpc.immutables();
        rpc.response(&tx);
        let head = rpc.block(taker::HEAD, taker::NOW);
        rpc.raw(&[]);
        rpc.fails("replacement transaction underpriced");
        taker::nothing_settled(&rpc, taker::STUCK_NONCE, 2);
        let err = client
            .replace_maker(hash, Urgency::Normal)
            .await
            .unwrap_err();
        assert!(err.is_unconfirmed(), "{err}");
        let calls = rpc.params("eth_call");
        let preflight = calls.last().unwrap();
        assert_eq!(preflight[1], serde_json::json!({"blockHash": head}));
        assert_eq!(
            preflight[3],
            serde_json::json!({
                "number": format!("{:#x}", taker::HEAD + 1),
                "time": format!("{:#x}", taker::NOW + 1),
            })
        );
        assert_eq!(rpc.call_gas().last(), Some(&Some(taker::STUCK_GAS)));
        assert_eq!(rpc.sent().len(), 1);
        assert!(rpc.is_drained());

        for case in [
            "head read fails",
            "too low",
            "empty revert",
            "overrides refused",
        ] {
            let (client, rpc) = mock::client();
            client.chain().set_base_fee(100);
            let (hash, tx) = taker::pending_trade(&client, stuck_removal(taker::NOW + 600)).await;
            rpc.immutables();
            rpc.response(&tx);
            match case {
                "head read fails" => {
                    rpc.fails("upstream timeout");
                    rpc.no_block();
                }
                "too low" | "empty revert" => {
                    rpc.block(taker::HEAD, taker::NOW);
                    if case == "empty revert" {
                        rpc.reverts(&[]);
                    } else {
                        rpc.reverts(&TRANSFER_FROM_FAILED);
                    }
                    rpc.raw(&[]);
                }
                _ => {
                    for _ in 0..2 {
                        rpc.block(taker::HEAD, taker::NOW);
                        rpc.node_error(-32602, "too many arguments, want at most 3");
                    }
                }
            }
            taker::nothing_settled(&rpc, taker::STUCK_NONCE, 1);
            let err = client
                .replace_maker(hash, Urgency::Normal)
                .await
                .unwrap_err();
            let PerpCityError::Transaction(TransactionError::ReplacementUnconfirmed {
                original,
                replacement: None,
                source: Some(source),
                ..
            }) = &err
            else {
                panic!("{err}");
            };
            assert_eq!(*original, hash);
            if case == "overrides refused" {
                assert!(
                    matches!(
                        source.as_ref(),
                        PerpCityError::Transaction(TransactionError::GasUnavailable { .. })
                    ),
                    "{source}"
                );
                let preflights: Vec<usize> = rpc
                    .params("eth_call")
                    .iter()
                    .filter(|call| call[0].get("gas").is_some())
                    .map(|call| call.as_array().map_or(0, Vec::len))
                    .collect();
                assert_eq!(preflights, [4, 4]);
            }
            if matches!(case, "head read fails" | "overrides refused") {
                assert!(err.is_transient(), "{err}");
            } else {
                assert!(
                    matches!(
                        source.as_ref(),
                        PerpCityError::Transaction(TransactionError::GasLimitTooLow {
                            gas_limit: taker::STUCK_GAS,
                            ..
                        })
                    ),
                    "{source}"
                );
                assert_eq!(
                    rpc.call_gas()[rpc.call_gas().len() - 2..],
                    [Some(taker::STUCK_GAS), None]
                );
            }
            assert!(rpc.sent().is_empty());
            assert!(rpc.is_drained());
        }
    }

    /// A receipt of another hash is no answer for the hash asked for, in a
    /// maker replacement's look after a refused broadcast.
    #[tokio::test]
    async fn a_maker_receipt_of_another_hash_is_no_answer() {
        let (client, rpc) = mock::client();
        client.chain().set_base_fee(100);
        let (hash, tx) = taker::pending_trade(&client, stuck_removal(taker::NOW + 600)).await;
        rpc.immutables();
        rpc.response(&tx);
        rpc.block(taker::HEAD, taker::NOW);
        rpc.raw(&[]);
        rpc.fails("replacement transaction underpriced");
        rpc.quantity(taker::STUCK_NONCE + 1);
        rpc.foreign_receipt(&adjusted_receipt(&client, B256::repeat_byte(0x0e), 0));
        rpc.response(&None::<TransactionReceipt>);
        let err = client
            .replace_maker(hash, Urgency::Normal)
            .await
            .unwrap_err();
        assert!(
            matches!(
                err,
                PerpCityError::Transaction(TransactionError::ReplacementUnconfirmed {
                    original,
                    refused: true,
                    ..
                }) if original == hash
            ),
            "{err:?}"
        );
        assert!(rpc.is_drained());
    }

    /// A maker close whose receipt poll first gets another hash's receipt
    /// waits for its own: the outcome, `MakerNotClosed` here, names the
    /// close's own hash.
    #[tokio::test(start_paused = true)]
    async fn a_maker_close_waits_for_its_own_receipt() {
        let (client, rpc) = mock::client();
        client.chain().set_base_fee(100);
        answer_close_size(&rpc);
        rpc.block(101, 1_795_141_002);
        rpc.quantity(600_000);
        rpc.response(&mock::SENT);
        rpc.foreign_receipt(&adjusted_receipt(&client, B256::repeat_byte(0x0e), 0));
        rpc.response(&adjusted_receipt(&client, mock::SENT, 20_000_000));
        let err = client
            .close_maker(U256::ONE, Urgency::Normal)
            .await
            .unwrap_err();
        let hash = rpc.sent()[0];
        assert!(
            matches!(err, PerpCityError::Transaction(TransactionError::MakerNotClosed {
                tx_hash, ..
            }) if tx_hash == hash),
            "{err}"
        );
        assert!(rpc.is_drained());
    }

    /// A mined maker write that used its whole limit is out of gas, and the
    /// `adjustMaker` estimate is evicted.
    #[tokio::test]
    async fn a_mined_maker_write_out_of_gas_evicts_its_estimate() {
        let selector = Perp::adjustMakerCall::SELECTOR;
        let (client, rpc) = mock::client();
        client
            .gas_limit_cache
            .lock()
            .unwrap()
            .put(selector, 150_000, now_ms());
        let request = taker::trade_request(&client, stuck_removal(taker::NOW + 600));
        let (hash, tx) = taker::as_seen(&client, request, client.address(), Some(92)).await;
        rpc.immutables();
        rpc.response(&tx);
        rpc.response(&taker::failed_receipt(&client, hash, taker::STUCK_GAS));
        let err = client
            .replace_maker(hash, Urgency::Normal)
            .await
            .unwrap_err();
        assert!(
            matches!(err, PerpCityError::Transaction(TransactionError::OutOfGas {
                tx_hash, gas_used: taker::STUCK_GAS, gas_limit: taker::STUCK_GAS,
            }) if tx_hash == hash),
            "{err}"
        );
        assert_eq!(
            client
                .gas_limit_cache
                .lock()
                .unwrap()
                .get(&selector, now_ms()),
            None
        );
        assert!(rpc.is_drained());
    }

    const STUCK: B256 = B256::repeat_byte(0x5a);

    /// Solady's `TransferFromFailed()`, which a transfer that runs out of
    /// gas inside the token reverts with.
    const TRANSFER_FROM_FAILED: [u8; 4] = [0x79, 0x39, 0xf4, 0x24];
}
