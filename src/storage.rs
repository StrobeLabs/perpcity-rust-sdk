//! Storage-slot derivation for the deployed contract layouts — state the
//! contracts expose no getter for.
//!
//! Solidity stores the value for `key` in a mapping at slot `p` at
//! `keccak256(abi.encode(key, p))`. These helpers compute those slots for
//! the two layouts the SDK reads raw:
//!
//! - the Perp's `PerpStorage` — the stored EMA pair (slot 23), the
//!   close depth in X64 (`physicalCap`, slots 21 and 22), whose view
//!   rounds down to whole atoms, and the per-tick records (`ticks`, the
//!   mapping at slot 16), all read via `eth_getStorageAt`, and
//! - the Uniswap V4 `PoolManager`'s `_pools[poolId]` `Pool.State` — the
//!   tick map and its bitmap (read via `extsload`).
//!
//! The Perp offsets are the `v1.0.0` layout file's, which a test here
//! holds them against; the pool's are locked at the call site, where the
//! pool snapshot verifies its tick map against the pool's reported
//! liquidity.

use alloy::primitives::{B256, I256, U256, keccak256};

use crate::math::pricing::PricePair;

/// `v1.0.0`'s `emas` slot: `_s` (the `PerpStorage` struct) at 7, field
/// `emas` at 16 (`perpcity-contracts@v1.0.0:script/storage-layout/Perp.json`).
const V1_PERP_EMAS_SLOT: u64 = 23;

/// `v1.0.0`'s `physicalCap`: `_s` at 7, field `physicalCap` at 14, two
/// whole words, `longCloseX64` then `shortCloseX64`.
const V1_PERP_PHYSICAL_CAP_SLOT: u64 = 21;

/// `PoolManager._pools` mapping slot.
const POOL_MANAGER_POOLS_SLOT: u64 = 6;

/// Offset of the `ticks` mapping inside `Pool.State`.
const TICKS_OFFSET: u8 = 4;

/// Offset of the `tickBitmap` mapping inside `Pool.State`.
const TICK_BITMAP_OFFSET: u8 = 5;

/// Slot of `mapping[key]` for a mapping stored at `base`.
pub(crate) fn mapping_slot(key: B256, base: U256) -> U256 {
    let mut buf = [0u8; 64];
    buf[..32].copy_from_slice(key.as_slice());
    buf[32..].copy_from_slice(&base.to_be_bytes::<32>());
    U256::from_be_bytes(keccak256(buf).0)
}

/// Slot of `mapping[key]` for a signed integer key (two's-complement,
/// sign-extended to 32 bytes).
pub(crate) fn mapping_slot_signed(key: i32, base: U256) -> U256 {
    let key = I256::unchecked_from(key).into_raw();
    mapping_slot(B256::from(key), base)
}

/// Slot of the stored EMA pair on a `v1.0.0` market.
pub(crate) fn v1_perp_emas_slot() -> U256 {
    U256::from(V1_PERP_EMAS_SLOT)
}

/// Slots of `longCloseX64` and `shortCloseX64` on a `v1.0.0` market.
pub(crate) fn v1_perp_physical_cap_slots() -> [U256; 2] {
    [
        U256::from(V1_PERP_PHYSICAL_CAP_SLOT),
        U256::from(V1_PERP_PHYSICAL_CAP_SLOT + 1),
    ]
}

/// The stored EMA pair from its storage word: `(ammPrice, index)`, each a
/// `uint128` Q96 price, packed low then high.
pub(crate) fn stored_emas(word: U256) -> PricePair {
    PricePair {
        amm: (word & U256::from(u128::MAX)).to::<u128>(),
        index: (word >> 128u32).to::<u128>(),
    }
}

/// Base slot of a pool's `Pool.State` inside the V4 PoolManager.
pub(crate) fn pool_state_slot(pool_id: B256) -> U256 {
    mapping_slot(pool_id, U256::from(POOL_MANAGER_POOLS_SLOT))
}

/// Base slot of `state.ticks[tick]` inside a pool's state.
pub(crate) fn v4_tick_slot(pool_id: B256, tick: i32) -> U256 {
    mapping_slot_signed(tick, pool_state_slot(pool_id) + U256::from(TICKS_OFFSET))
}

/// Slot of `state.tickBitmap[word]` inside a pool's state.
pub(crate) fn v4_tick_bitmap_slot(pool_id: B256, word: i32) -> U256 {
    mapping_slot_signed(
        word,
        pool_state_slot(pool_id) + U256::from(TICK_BITMAP_OFFSET),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The pair is packed low then high: `ammPrice` in the low half of
    /// the word, `index` in the high half.
    #[test]
    fn stored_emas_unpacks_amm_low_index_high() {
        let word = U256::from_be_bytes(alloy::primitives::hex!(
            "000000260932b0391630af1d2acfd3780000002a0de14e947109ae26a0796896"
        ));
        assert_eq!(
            stored_emas(word),
            PricePair {
                amm: 0x2a0de14e947109ae26a0796896,
                index: 0x260932b0391630af1d2acfd378,
            }
        );
    }

    /// The `v1.0.0` layout the contracts repository checks its deploys
    /// against: `emas` is field 16 of `_s` at slot 7, one word with
    /// `ammPrice` in the low half and `index` in the high half, as
    /// [`stored_emas`] unpacks it.
    #[test]
    fn the_v1_emas_slot_is_the_tagged_layout() {
        let layout: serde_json::Value =
            serde_json::from_str(include_str!("contracts/v1/storage-layout/Perp.json")).unwrap();
        let slot =
            |entry: &serde_json::Value| -> u64 { entry["slot"].as_str().unwrap().parse().unwrap() };
        let storage = layout["storage"].as_array().unwrap();
        let perp_storage = storage.iter().find(|e| e["label"] == "_s").unwrap();
        assert_eq!(slot(perp_storage), 7);
        let types = &layout["types"];
        let struct_type = perp_storage["type"].as_str().unwrap();
        let emas = types[struct_type]["members"]
            .as_array()
            .unwrap()
            .iter()
            .find(|m| m["label"] == "emas")
            .unwrap();
        assert_eq!(slot(perp_storage) + slot(emas), V1_PERP_EMAS_SLOT);
        assert_eq!(v1_perp_emas_slot(), U256::from(23u8));

        let pair = types[emas["type"].as_str().unwrap()]["members"]
            .as_array()
            .unwrap();
        let fields: Vec<(&str, u64, u64)> = pair
            .iter()
            .map(|m| {
                (
                    m["label"].as_str().unwrap(),
                    slot(m),
                    m["offset"].as_u64().unwrap(),
                )
            })
            .collect();
        assert_eq!(fields, [("ammPrice", 0, 0), ("index", 0, 16)]);
        assert_eq!(types[emas["type"].as_str().unwrap()]["numberOfBytes"], "32");
    }

    /// `physicalCap` is field 14 of `_s` at slot 7: two whole words,
    /// long-close depth first.
    #[test]
    fn the_v1_physical_cap_slots_are_the_tagged_layout() {
        let layout: serde_json::Value =
            serde_json::from_str(include_str!("contracts/v1/storage-layout/Perp.json")).unwrap();
        let slot =
            |entry: &serde_json::Value| -> u64 { entry["slot"].as_str().unwrap().parse().unwrap() };
        let storage = layout["storage"].as_array().unwrap();
        let perp_storage = storage.iter().find(|e| e["label"] == "_s").unwrap();
        let types = &layout["types"];
        let physical = types[perp_storage["type"].as_str().unwrap()]["members"]
            .as_array()
            .unwrap()
            .iter()
            .find(|m| m["label"] == "physicalCap")
            .unwrap();
        assert_eq!(
            slot(perp_storage) + slot(physical),
            V1_PERP_PHYSICAL_CAP_SLOT
        );
        let fields: Vec<(&str, u64, &str)> = types[physical["type"].as_str().unwrap()]["members"]
            .as_array()
            .unwrap()
            .iter()
            .map(|m| {
                (
                    m["label"].as_str().unwrap(),
                    slot(m),
                    m["type"].as_str().unwrap(),
                )
            })
            .collect();
        assert_eq!(
            fields,
            [
                ("longCloseX64", 0, "t_uint256"),
                ("shortCloseX64", 1, "t_uint256")
            ]
        );
        assert_eq!(
            v1_perp_physical_cap_slots(),
            [U256::from(21u8), U256::from(22u8)]
        );
    }

    #[test]
    fn signed_keys_sign_extend() {
        let base = U256::from(6u8);
        let positive = mapping_slot_signed(1, base);
        let negative = mapping_slot_signed(-1, base);
        assert_ne!(positive, negative);
        assert_eq!(negative, mapping_slot(B256::repeat_byte(0xff), base));
    }
}
