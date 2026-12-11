//! Market admission and USDC approval on a local Arbitrum Sepolia fork.
//! The factory registers a new proxy, and the SDK checks its implementation
//! before granting the allowance asked for. Two earlier deployments exercise the hook refusal.
//!
//! Requires `anvil` (from Foundry) and an Arbitrum Sepolia endpoint in
//! `SEPOLIA_FORK_URL` (default: the public RPC).
//!
//! ```bash
//! cargo test --test v1_build_fork -- --ignored --nocapture
//! ```

mod v1_fork;

use alloy::primitives::{Address, U256, address, keccak256};
use alloy::providers::Provider;
use alloy::sol_types::SolValue;

use perpcity_sdk::client::PositionRole;
use perpcity_sdk::constants::SNAPSHOT_BLOCK_LAG;
use perpcity_sdk::contracts::IERC20;
use perpcity_sdk::contracts::v1::{Perp, PerpFactory};
use perpcity_sdk::{
    ARBITRUM_CHAIN_ID, ChainDeployments, ChainReader, ContractError, HftTransport, PerpCityError,
    PerpClient, TransportConfig,
};

use v1_fork::{HOOK, SepoliaFork, V1Fork, index_1};

/// A market behind another guard hook, from the factory `0x4C9D…87e0`.
const OTHER_HOOK_PERP: Address = address!("9A499A8d1798aD1146EB5E37F26d701702D684d4");

/// A hookless market, from the factory `0xa54F…E7a7`.
const HOOKLESS_PERP: Address = address!("6d4051Ffb71f391a5B4D8643a29Ec6F66F67df50");

fn reader(url: &str) -> HftTransport {
    HftTransport::new(
        TransportConfig::builder()
            .shared_endpoint(url)
            .build()
            .unwrap(),
    )
    .unwrap()
}

#[tokio::test]
#[ignore] // Requires `anvil` and an Arbitrum Sepolia endpoint.
async fn a_market_is_served_by_its_hook_on_a_sepolia_fork() {
    let fork = SepoliaFork::start().await;
    let mut w = V1Fork::new(&fork);
    w.check_deploy().await;
    let verifier = w.create_verifier().await;
    let beacon = w.create_beacon(verifier).await;
    w.bind(verifier, beacon).await;
    w.push_index("update-1", verifier, beacon, index_1()).await;
    let v1_perp = w.create_perp(beacon).await;
    println!("v1 market {v1_perp}");

    let chain = ChainReader::arbitrum_sepolia(reader(&fork.url))
        .checked()
        .await
        .unwrap();
    assert_eq!(chain.deployments().v1_perp_guard_hook, HOOK);
    assert_eq!(
        chain.deployments(),
        &ChainDeployments::ARBITRUM_SEPOLIA,
        "the fork reader carries the Sepolia deployments"
    );

    let sepolia = ChainDeployments::ARBITRUM_SEPOLIA;
    let factory = PerpFactory::new(sepolia.v1_perp_factory, &w.provider);
    let hook = factory.PERP_GUARD_HOOK().call().await.unwrap();
    assert_eq!(hook, sepolia.v1_perp_guard_hook);
    let controller_impl = factory.WITHDRAWAL_CONTROLLER_IMPL().call().await.unwrap();
    assert_eq!(controller_impl, sepolia.v1_withdrawal_controller_impl);

    let market = chain.market(v1_perp);
    let perp = Perp::new(v1_perp, &w.provider);
    let key = perp.poolKey().call().await.unwrap();
    assert_eq!(key.hooks, HOOK);
    let pool_id = perp.poolId().call().await.unwrap();
    assert_eq!(pool_id, keccak256(key.abi_encode()));
    let tape = market.tape_addresses().await.unwrap();
    assert_eq!(tape.perp, v1_perp);
    assert_eq!(tape.pool_id, pool_id);
    assert_eq!(tape.beacon, beacon);
    assert_eq!(
        tape.withdrawal_controller,
        Some(perp.withdrawalController().call().await.unwrap())
    );
    assert_eq!(market.get_guard_hook_perp().await.unwrap(), v1_perp);
    let implementation = market
        .state_at_head()
        .await
        .unwrap()
        .implementation()
        .await
        .unwrap();
    assert_eq!(implementation, sepolia.v1_perp_impl);
    let other = ChainDeployments {
        v1_perp_impl: Address::repeat_byte(0x44),
        ..sepolia
    };
    let other_chain = ChainReader::new(reader(&fork.url), other, chain.chain_id());
    let unchecked = PerpClient::new(other_chain.market(v1_perp), w.signer.clone());
    let error = unchecked.ensure_approval(U256::ONE).await.unwrap_err();
    assert!(
        matches!(error, PerpCityError::Contract(ContractError::UnexpectedImplementation {
        actual, expected, ..
    }) if actual == implementation && expected == other.v1_perp_impl)
    );

    let client = PerpClient::new(market.clone(), w.signer.clone());
    client.sync_nonce().await.unwrap();
    chain.refresh_gas().await.unwrap();
    let amount = U256::from(5_000_000u64);
    assert!(client.ensure_approval(amount).await.unwrap().is_some());
    assert_eq!(client.ensure_approval(amount).await.unwrap(), None);
    let usdc = IERC20::new(sepolia.usdc, &w.provider);
    assert_eq!(
        usdc.allowance(w.me, v1_perp).call().await.unwrap(),
        amount,
        "the amount asked for, not an unlimited allowance"
    );
    println!("v1: served, pool id {pool_id}");

    // The liquidation path reads the rows and finds no position 1.
    let recipient = Address::repeat_byte(0x44);
    let err = market
        .liquidation_calldata(PositionRole::Taker, U256::from(1u8), recipient)
        .await
        .unwrap_err();
    assert!(
        matches!(
            err,
            PerpCityError::Contract(ContractError::PositionNotFound { .. })
        ),
        "{err}"
    );
    let err = market
        .simulate_liquidate_maker(w.me, U256::from(1u8), recipient)
        .await
        .unwrap_err();
    assert!(
        matches!(
            err,
            PerpCityError::Contract(ContractError::PositionNotFound { .. })
        ),
        "{err}"
    );
    // The two block-pinned reads read the head less SNAPSHOT_BLOCK_LAG: mine
    // past it, so the pinned block holds the market's code.
    let lag = U256::from(SNAPSHOT_BLOCK_LAG + 2);
    let _: serde_json::Value = w
        .provider
        .raw_request("anvil_mine".into(), (lag,))
        .await
        .unwrap();
    let state = market.state().await.unwrap();
    let pinned = state.block().number;
    let code = w
        .provider
        .get_code_at(v1_perp)
        .block_id(pinned.into())
        .await
        .unwrap();
    assert!(
        !code.is_empty(),
        "the pinned block {pinned} holds the v1 market"
    );
    let snapshot = market.get_pool_snapshot().await.unwrap();
    let raw = perp
        .poolState()
        .block(snapshot.block.number.into())
        .call()
        .await
        .unwrap();
    assert_eq!(snapshot.sqrt_price.x96(), raw.sqrtPrice.to::<U256>());
    assert!(state.preview_positions(&[]).await.is_empty());

    // A market of another build is refused by the hook its pool key
    // names, hookless included, before anything else is read.
    for other in [OTHER_HOOK_PERP, HOOKLESS_PERP] {
        let named = Perp::new(other, &w.provider)
            .poolKey()
            .call()
            .await
            .unwrap()
            .hooks;
        assert_ne!(named, HOOK, "{other}");
        let err = chain.market(other).tape_addresses().await.unwrap_err();
        assert!(
            matches!(
                err,
                PerpCityError::Contract(ContractError::UnknownBuild { perp, hook })
                    if perp == other && hook == named
            ),
            "{other}: {err}"
        );
        assert!(!err.is_transient());
        println!("{other}: hook {named}, refused");
    }

    // A hook is one chain's: under Arbitrum One's deployments the Sepolia
    // hook names no build, so the market is refused, never guessed.
    let wrong = ChainReader::new(
        reader(&fork.url),
        ChainDeployments::ARBITRUM,
        ARBITRUM_CHAIN_ID,
    );
    let err = wrong.market(v1_perp).tape_addresses().await.unwrap_err();
    assert!(
        matches!(
            err,
            PerpCityError::Contract(ContractError::UnknownBuild { perp, hook })
                if perp == v1_perp && hook == HOOK
        ),
        "{err}"
    );
    assert!(!err.is_transient());
    println!("under Arbitrum One's deployments: refused");
}
