//! Block-pinned position previews, close capacity and collateral totals.

use alloy::hex;
use alloy::primitives::{Bytes, U256};
use alloy::sol_types::{SolCall, SolError};
use alloy::transports::RpcError;

use crate::client::chain::row_revert;
use crate::contracts::v1;
use crate::errors::Result;
use crate::math::capacity::Capacity;
use crate::storage::v1_perp_physical_cap_slots;
use crate::transport::fault::{ExecutionEvidence, execution_evidence};
use crate::units::{PerSide, PerpAtoms, UsdcAtoms};

use super::{RowOutcome, StateAt, decode_exact, decode_exact_row, pinned_read_error};

/// Preview calls accrue and can walk utilization ticks for each maker.
pub(super) const MAX_PREVIEW_BATCH: usize = 32;

/// V1 collateral cap and accounted collateral, in USDC atoms at one block.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub struct TvlCap {
    /// Maximum accounted collateral.
    pub cap: U256,
    /// Collateral already counted against the cap.
    pub accounted: U256,
}

impl TvlCap {
    /// Whether the resulting accounted TVL fits the cap.
    pub fn allows_deposit(&self, amount: UsdcAtoms) -> bool {
        self.accounted
            .checked_add(U256::from(amount.atoms()))
            .is_some_and(|total| total <= self.cap)
    }
}

/// A reverted preview: `None` for the missing-position revert, else the
/// typed revert with its selector and transience.
fn preview_revert(data: &Bytes) -> Result<Option<v1::PositionPreview>> {
    if data[..] == v1::Perp::PositionDoesNotExist::SELECTOR {
        return Ok(None);
    }
    Err(row_revert(data))
}

impl StateAt {
    /// Read the liquidation preview at this block. `None` for a
    /// position that is not open, as in [`Self::preview_positions`]; any
    /// other revert keeps its selector and transience, as a batch row does.
    pub async fn preview_position(&self, pos_id: U256) -> Result<Option<v1::PositionPreview>> {
        self.served().await?;
        let call = v1::Perp::new(self.market.perp, self.market.chain.provider())
            .previewPosition(pos_id)
            .block(self.id())
            .call_raw()
            .await;
        let revert = match &call {
            Err(alloy::contract::Error::TransportError(RpcError::ErrorResp(payload))) => {
                execution_evidence(payload)
            }
            _ => None,
        };
        if let Some(ExecutionEvidence::Revert(data)) = revert {
            let bytes = data.map_or_else(Vec::new, |data| {
                hex::decode(data).expect("execution evidence contains validated hex")
            });
            return preview_revert(&bytes.into());
        }
        let bytes = call.map_err(|e| self.read_error(e))?;
        decode_exact::<v1::Perp::previewPositionCall>(pos_id, &bytes, "previewPosition").map(Some)
    }

    /// Read previews in input order, with up to 32 positions per multicall:
    /// exactly one [`RowOutcome`] per id, each row read as
    /// [`Self::preview_position`] reads it. An identity read that fails, or
    /// a market this crate does not serve, marks every id failed.
    pub async fn preview_positions(
        &self,
        pos_ids: &[U256],
    ) -> Vec<RowOutcome<v1::PositionPreview>> {
        match self.batch_served(pos_ids).await {
            Err(outcomes) => outcomes,
            Ok(()) => {
                self.rows(
                    pos_ids,
                    MAX_PREVIEW_BATCH,
                    |pos_id| [v1::Perp::previewPositionCall { posId: pos_id }.abi_encode()],
                    |id, [row]| {
                        if !row.success {
                            return preview_revert(&row.returnData);
                        }
                        decode_exact_row::<v1::Perp::previewPositionCall>(
                            id,
                            row,
                            "previewPosition",
                        )
                        .map(Some)
                    },
                )
                .await
            }
        }
    }

    /// Physical long-close and short-close depth at this block, in perp atoms.
    pub async fn physical_close_capacity(&self) -> Result<Capacity> {
        self.served().await?;
        let depth = v1::Perp::new(self.market.perp, self.market.chain.provider())
            .physicalCloseCapacity()
            .block(self.id())
            .call()
            .await
            .map_err(|e| self.read_error(e))?;
        Ok(Capacity::new(
            PerpAtoms::new(depth.longClose),
            PerpAtoms::new(depth.shortClose),
        ))
    }

    /// Physical close depth at this block in X64 perp atoms, from the
    /// `physicalCap` storage words (slots 21 and 22). The input
    /// [`MarketCapacity::fits_maker_removal`](crate::MarketCapacity::fits_maker_removal)
    /// needs: the public view rounds down and caps at `u128::MAX`, so the
    /// whole-atom depth shifted left 64 bits is only a conservative lower
    /// limit there.
    pub async fn physical_close_capacity_x64(&self) -> Result<PerSide<U256>> {
        self.served().await?;
        let chain = &self.market.chain;
        let [long, short] = v1_perp_physical_cap_slots();
        let context = "physical close capacity at the market's slots";
        let (perp, block) = (self.market.perp, self.id());
        let pinned = |e| pinned_read_error(e, self.block.number);
        let (long, short) = tokio::try_join!(
            chain.storage_word_at(perp, long, block, context),
            chain.storage_word_at(perp, short, block, context)
        )
        .map_err(pinned)?;
        Ok(PerSide::new(long, short))
    }

    /// Raw perp balances, fractional maker inventory and total maker liquidity
    /// used for funding at this block. [`crate::funding_inventory_x96`] gives
    /// each band's contribution to `inventoryX96`.
    pub async fn funding_state(&self) -> Result<v1::FundingState> {
        self.served().await?;
        v1::Perp::new(self.market.perp, self.market.chain.provider())
            .fundingState()
            .block(self.id())
            .call()
            .await
            .map_err(|e| self.read_error(e))
    }

    /// Total outstanding maker liquidity at this block,
    /// `fundingState().makerLiquidity`. A removal of exactly this much is
    /// the last one, the `last` argument of
    /// [`MarketCapacity::fits_maker_removal`](crate::MarketCapacity::fits_maker_removal).
    pub async fn maker_liquidity(&self) -> Result<U256> {
        Ok(self.funding_state().await?.makerLiquidity)
    }

    /// Read the two collateral totals at this block.
    pub async fn tvl_cap(&self) -> Result<TvlCap> {
        self.served().await?;
        let perp = v1::Perp::new(self.market.perp, self.market.chain.provider());
        let (cap, accounted) = self
            .market
            .chain
            .multicall_at(self.id())
            .add(perp.tvlCap())
            .add(perp.accountedTvl())
            .aggregate()
            .await
            .map_err(|e| self.multicall_read_error(e))?;
        Ok(TvlCap { cap, accounted })
    }
}
